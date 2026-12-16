//! The app on a phone or tablet: a paired Mac over the local network.
//!
//! Pairing ([`enroll_remote`]) makes a device key in memory and enrolls it
//! with the pairing code the Mac shows (`senate setup remote pair --ios --qr`):
//! the device shows a comparison code, the Mac's administrator types it
//! there, and the app gets a [`RemoteConfig`] to keep in its keychain. A
//! core made with [`AppCore::new_remote`] then reaches that Mac's daemon
//! through its remote listener, with the same calls as on the Mac itself,
//! within the grant the device was given. [`AppCore::update_endpoint`]
//! follows the Mac to a new address found on Bonjour.
//!
//! The terminal of a hosted session is a [`TerminalStream`]: watched
//! (frames of the session's own screen) or attached (keys and size from
//! the device, output to draw), its bytes for the app's terminal view.
//! On a Mac's own daemon it is a session another machine of its cluster
//! runs (a compute node's, or on a node its control plane's or a
//! sibling's), which the daemon relays ([`Request::SessionTerminal`]).

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};

use senate_core::Name;
use senate_machine::Paths;
use senate_machine::ipc::{
    HostedRuntime, MachineInfo, MachinesReply, NodeProfile, Request, SpawnProfile, SpawnReply,
};
use senate_machine::remote::{self, Credentials, viewer};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::ffi::{AppCore, CoreError};
use crate::link::Link;

/// A paired Mac, as the app keeps it: where it listens, its pinned
/// certificate, and this device's certificate and key (base64url DER).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RemoteConfig {
    /// `address:port`.
    pub at: String,
    pub host: String,
    pub cert: String,
    pub key: String,
}

impl RemoteConfig {
    fn credentials(&self) -> Result<Credentials, CoreError> {
        Ok(Credentials {
            at: endpoint(&self.at)?,
            host: self.host.clone(),
            cert: self.cert.clone(),
            key: self.key.clone(),
        })
    }
}

impl From<Credentials> for RemoteConfig {
    fn from(c: Credentials) -> Self {
        Self {
            at: c.at.to_string(),
            host: c.host,
            cert: c.cert,
            key: c.key,
        }
    }
}

fn endpoint(at: &str) -> Result<SocketAddr, CoreError> {
    at.trim().parse().map_err(|e| CoreError::Invalid {
        message: format!("address {at:?}: {e}"),
    })
}

fn failed(error: impl std::fmt::Display) -> CoreError {
    CoreError::Failed {
        message: error.to_string(),
    }
}

/// What a pairing code offers, before pairing.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PairingOfferView {
    /// The Mac's listener, `address:port`.
    pub at: String,
    /// Its key pin (64 hex digits); Bonjour names the first 16.
    pub host_pin: String,
}

/// What a device was granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct RemoteScopes {
    pub watch: bool,
    pub attach: bool,
    pub app_read: bool,
    pub app_control: bool,
    pub app_speaker: bool,
}

impl From<remote::Scopes> for RemoteScopes {
    fn from(s: remote::Scopes) -> Self {
        Self {
            watch: s.watch,
            attach: s.attach,
            app_read: s.app_read,
            app_control: s.app_control,
            app_speaker: s.app_speaker,
        }
    }
}

/// A finished pairing: what to keep, and what the Mac granted.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct EnrolledDevice {
    pub config: RemoteConfig,
    /// This device's id on the Mac (its key pin).
    pub device_id: String,
    pub name: String,
    pub host_pin: String,
    /// When the grant ends, Unix seconds; `None` for a permanent machine
    /// grant (`senate setup remote pair --expires never`), until revoked.
    pub expires: Option<i64>,
    pub scopes: RemoteScopes,
}

/// Told the comparison code to show while pairing waits for the Mac.
#[uniffi::export(foreign)]
pub trait EnrollListener: Send + Sync {
    /// Show `code` (`XXXX-XXXX-…`); the Mac's administrator types it there.
    /// `scopes` is what the Mac proposes to grant, until `expires` (Unix
    /// seconds; `None`: permanent, until revoked).
    fn on_comparison(&self, code: String, scopes: RemoteScopes, expires: Option<i64>);
}

/// A runtime for what runs before there is a core: pairing.
fn pairing_runtime() -> Result<&'static tokio::runtime::Runtime, CoreError> {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("senate-pairing")
        .enable_all()
        .build()
        .map_err(|e| CoreError::Setup {
            message: format!("starting the runtime: {e}"),
        })?;
    Ok(RUNTIME.get_or_init(|| runtime))
}

/// Read a pairing code, bare or as a `senate://pair?code=` link.
#[uniffi::export]
pub fn parse_offer_code(code: String) -> Result<PairingOfferView, CoreError> {
    let offer = remote::inspect_pairing_code(&code).map_err(|e| CoreError::Invalid {
        message: format!("{e:#}"),
    })?;
    Ok(PairingOfferView {
        at: offer.at.to_string(),
        host_pin: offer.host_pin,
    })
}

/// Pair this device with the Mac a pairing code offers, as `device_name`
/// (lowercase letters, digits and `-`). Returns once the Mac's
/// administrator confirmed the comparison code (two minutes at most).
#[uniffi::export]
pub async fn enroll_remote(
    code: String,
    device_name: String,
    listener: Arc<dyn EnrollListener>,
) -> Result<EnrolledDevice, CoreError> {
    let name = Name::new(&device_name).map_err(|e| CoreError::Invalid {
        message: format!("device name {device_name:?}: {e}"),
    })?;
    let task = pairing_runtime()?.spawn(async move {
        remote::enroll(&code, name, move |comparison, proposed| {
            listener.on_comparison(
                comparison.to_string(),
                proposed.scopes.into(),
                proposed.expires,
            );
        })
        .await
    });
    let (device, credentials) = task
        .await
        .map_err(failed)?
        .map_err(|e| failed(format!("{e:#}")))?;
    Ok(EnrolledDevice {
        host_pin: credentials.host_pin().map_err(failed)?,
        device_id: device.id,
        name: device.name,
        expires: device.expires,
        scopes: device.scopes.into(),
        config: credentials.into(),
    })
}

/// Hears a terminal stream, on the core's threads.
#[uniffi::export(foreign)]
pub trait TerminalListener: Send + Sync {
    /// The session's terminal is `rows` × `cols` now (a watch): draw the
    /// screen that follows at this size.
    fn on_size(&self, rows: u16, cols: u16);
    /// Forget what is shown: these bytes paint the whole screen.
    fn on_screen(&self, bytes: Vec<u8>);
    /// What the session wrote next.
    fn on_output(&self, bytes: Vec<u8>);
    /// The stream ended: closed, or failed (`error`, in English).
    fn on_end(&self, error: Option<String>);
}

/// An open terminal of a hosted session on a paired Mac. Dropping or
/// closing it ends the stream.
#[derive(uniffi::Object)]
pub struct TerminalStream {
    interactive: bool,
    input: Option<mpsc::UnboundedSender<Vec<u8>>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[uniffi::export]
impl TerminalStream {
    /// Attached (keys reach the session), not only watching.
    pub fn interactive(&self) -> bool {
        self.interactive
    }

    /// Type `bytes` into the session; false when watching or ended.
    pub fn send_keys(&self, bytes: Vec<u8>) -> bool {
        self.input
            .as_ref()
            .is_some_and(|input| input.send(viewer::keys(&bytes)).is_ok())
    }

    /// Size the session's terminal to the view (attached only).
    pub fn resize(&self, rows: u16, cols: u16) -> bool {
        self.input.as_ref().is_some_and(|input| {
            rows > 0 && cols > 0 && input.send(viewer::resize(rows, cols)).is_ok()
        })
    }

    /// End the stream.
    pub fn close(&self) {
        if let Some(task) = self.task.lock().unwrap_or_else(|e| e.into_inner()).take() {
            task.abort();
        }
    }
}

impl Drop for TerminalStream {
    fn drop(&mut self) {
        self.close();
    }
}

#[uniffi::export]
impl AppCore {
    /// A core for a paired Mac (from [`enroll_remote`], kept by the app).
    /// `language` as for [`AppCore::new`]. Connects nothing until
    /// [`AppCore::start`].
    #[uniffi::constructor]
    pub fn new_remote(
        config: RemoteConfig,
        language: Option<String>,
    ) -> Result<Arc<Self>, CoreError> {
        let link = Link::remote(&config.credentials()?).map_err(|e| CoreError::Setup {
            message: format!("{e:#}"),
        })?;
        // Nothing reads a Senate home on this device.
        let paths = Paths::new(std::env::temp_dir().join("senate"));
        Self::with_link(paths, link, language)
    }

    /// Whether this core reaches a paired Mac over the network.
    pub fn is_remote(&self) -> bool {
        matches!(self.link, Link::Remote(_))
    }

    /// Reach the paired Mac at `at` (`address:port`) from now on, found
    /// again on the network; reconnects at once when it changed. Its
    /// pinned key still decides whether it is the one.
    pub fn update_endpoint(&self, at: String) -> Result<bool, CoreError> {
        let changed = self.link.update_endpoint(endpoint(&at)?);
        if changed {
            self.restart_connection();
        }
        Ok(changed)
    }

    /// Drop the connection and make it again now, reading everything
    /// afresh: after the app comes back to the foreground, when the
    /// connection may have died without a word.
    pub fn restart_connection(&self) {
        if let Link::Remote(remote) = &self.link {
            remote.reset();
        }
        if let Ok(driver) = self.started() {
            driver.restart();
        }
    }

    /// Watch a hosted session's terminal on the paired Mac, or (on this
    /// Mac's daemon) on another machine of its cluster.
    pub fn open_watch(
        &self,
        session_id: String,
        listener: Arc<dyn TerminalListener>,
    ) -> Result<Arc<TerminalStream>, CoreError> {
        let via = self.terminal_via();
        let task = self.handle.spawn(async move {
            let result = async {
                let mut stream = BufReader::new(via.open(session_id, false, false).await?);
                viewer::watching(&mut stream).await?;
                while let Some(frame) = viewer::next_frame(&mut stream).await? {
                    match frame {
                        viewer::Frame::Size { rows, cols } => listener.on_size(rows, cols),
                        viewer::Frame::Screen(bytes) => listener.on_screen(bytes),
                        viewer::Frame::Output(bytes) => listener.on_output(bytes),
                    }
                }
                anyhow::Ok(())
            }
            .await;
            listener.on_end(result.err().map(|e| format!("{e:#}")));
        });
        Ok(Arc::new(TerminalStream {
            interactive: false,
            input: None,
            task: Mutex::new(Some(task)),
        }))
    }

    /// Attach to a hosted session's terminal on the paired Mac, sized
    /// `rows` × `cols`. `user_verified`: the person verified themselves on
    /// this device just before (Face ID, Touch ID); with the device's
    /// attach and Speaker grants the Mac takes that for its own
    /// confirmation and attaches at once. Otherwise (or on an older Mac)
    /// the Mac asks its person to allow it first, which may take a minute.
    /// On this Mac's daemon, a session another machine of its cluster runs:
    /// this Mac's person is proven on its socket. Someone else attached
    /// ends it at once.
    #[uniffi::method(default(user_verified = false))]
    pub fn open_attach(
        &self,
        session_id: String,
        rows: u16,
        cols: u16,
        listener: Arc<dyn TerminalListener>,
        user_verified: bool,
    ) -> Result<Arc<TerminalStream>, CoreError> {
        let via = self.terminal_via();
        let (input, mut keys) = mpsc::unbounded_channel::<Vec<u8>>();
        let task = self.handle.spawn(async move {
            let result = async {
                let stream = via.open(session_id, true, user_verified).await?;
                let (mut screen, mut out) = tokio::io::split(stream);
                if viewer::attached(&mut screen).await? == viewer::Attached::Busy {
                    anyhow::bail!("someone else is attached to this terminal");
                }
                out.write_all(&viewer::resize(rows.max(1), cols.max(1)))
                    .await?;
                out.flush().await?;
                let to_host = async {
                    while let Some(frame) = keys.recv().await {
                        out.write_all(&frame).await?;
                        out.flush().await?;
                    }
                    anyhow::Ok(())
                };
                let from_host = async {
                    let mut buf = vec![0; 16 * 1024];
                    loop {
                        let n = tokio::io::AsyncReadExt::read(&mut screen, &mut buf).await?;
                        if n == 0 {
                            return anyhow::Ok(());
                        }
                        listener.on_output(buf[..n].to_vec());
                    }
                };
                tokio::select! {
                    result = to_host => result,
                    result = from_host => result,
                }
            }
            .await;
            listener.on_end(result.err().map(|e| format!("{e:#}")));
        });
        Ok(Arc::new(TerminalStream {
            interactive: true,
            input: Some(input),
            task: Mutex::new(Some(task)),
        }))
    }
}

/// A launch profile from the Mac's `senate.toml` (`[profiles.<name>]`).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LaunchProfileView {
    pub name: String,
    /// `claude`, `codex` or `agy`.
    pub runtime: String,
    pub model: Option<String>,
    pub note: String,
}

/// One machine of the control plane the app reaches: the machine itself
/// first, then each compute node paired with it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MachineSummary {
    /// What [`SessionLine::machine`](crate::SessionLine::machine) and
    /// `spawn_session`'s `machine` name it by.
    pub name: String,
    /// The control plane (hub) itself. On a compute node (`senated --node`)
    /// this marks the hub, not the machine the app runs beside: see
    /// [`Self::is_here`].
    pub is_local: bool,
    /// The machine of the daemon the app talks to (`MachinesReply::local`):
    /// the control plane on a hub, the node itself on a node. A session
    /// whose [`SessionLine::machine`](crate::SessionLine::machine) names it
    /// runs beside that daemon.
    #[uniffi(default = false)]
    pub is_here: bool,
    /// Its node tunnel is up (the control plane always is).
    pub online: bool,
    pub os: String,
    pub arch: String,
    /// Its Senate's version.
    pub version: String,
    /// The hosted sessions it runs.
    pub session_count: u32,
    /// The launch profiles it offers (a node reports no model).
    pub profiles: Vec<LaunchProfileView>,
    /// Its kind of Mac: `macstudio`, `macmini`, `macpro`, `imac` or
    /// `macbook`; `None` when unknown (an older node, not a Mac).
    #[uniffi(default = None)]
    pub hardware: Option<String>,
    /// It may be updated on its control plane's word: an official install
    /// whose own `[update] remote` a local person confirmed. `false` for
    /// an older node, which says nothing.
    #[uniffi(default = false)]
    pub update_capable: bool,
    /// A newer Senate release it knows of.
    #[uniffi(default = None)]
    pub update_available: Option<String>,
    /// Where its update stands: `idle`, `available`, `staged`, `swapped`
    /// or `failed`.
    #[uniffi(default = None)]
    pub update_phase: Option<String>,
}

impl MachineSummary {
    fn from_info(m: MachineInfo, here: &str) -> Self {
        Self {
            is_here: m.name == here,
            name: m.name,
            is_local: m.is_local,
            online: m.online,
            os: m.os,
            arch: m.arch,
            version: m.version,
            session_count: u32::try_from(m.session_count).unwrap_or(u32::MAX),
            profiles: m.profiles.into_iter().map(Into::into).collect(),
            hardware: m.hardware,
            update_capable: m.update_capable,
            update_available: m.update_available,
            update_phase: m.update_phase,
        }
    }
}

/// The reply's machines, each marked [`MachineSummary::is_here`] against
/// `reply.local`.
fn machine_summaries(reply: MachinesReply) -> Vec<MachineSummary> {
    let here = reply.local;
    reply
        .machines
        .into_iter()
        .map(|m| MachineSummary::from_info(m, &here))
        .collect()
}

impl From<NodeProfile> for LaunchProfileView {
    fn from(p: NodeProfile) -> Self {
        Self {
            name: p.name,
            runtime: p.runtime,
            model: None,
            note: p.note,
        }
    }
}

/// A session just started.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SpawnedSession {
    pub session_id: String,
    pub senator: String,
    pub committee: String,
    pub display_name: Option<String>,
    pub model_warning: Option<String>,
}

#[uniffi::export]
impl AppCore {
    /// The launch profiles the daemon's machine has.
    pub async fn launch_profiles(&self) -> Result<Vec<LaunchProfileView>, CoreError> {
        let profiles: std::collections::BTreeMap<String, senate_machine::config::LaunchProfile> =
            self.on_runtime(|driver| async move { driver.read(&Request::Profiles).await })
                .await?;
        Ok(profiles
            .into_iter()
            .map(|(name, profile)| LaunchProfileView {
                name,
                runtime: runtime_name(profile.runtime),
                model: profile.model.model,
                note: profile.note,
            })
            .collect())
    }

    /// The machines the daemon's control plane knows: itself first, then
    /// its compute nodes, online or not.
    pub async fn machines(&self) -> Result<Vec<MachineSummary>, CoreError> {
        let reply: MachinesReply = self
            .on_runtime(|driver| async move { driver.read(&Request::Machines).await })
            .await?;
        Ok(machine_summaries(reply))
    }

    /// Start a hosted session on `committee` in `cwd` (a directory on the
    /// daemon's machine), as the person: with a launch `profile`, or a
    /// `runtime` (`claude`, `codex`, `agy`), and optionally an `alias` and a
    /// first `prompt`, on `machine` ([`MachineSummary::name`]; `None`: the
    /// daemon's own). It may take as long as the runtime takes to start.
    // One argument per field of the spawn sheet, as Swift calls it.
    #[allow(clippy::too_many_arguments)]
    #[uniffi::method(default(machine = None))]
    pub async fn spawn_session(
        &self,
        committee: String,
        profile: Option<String>,
        runtime: Option<String>,
        cwd: String,
        alias: Option<String>,
        prompt: Option<String>,
        machine: Option<String>,
    ) -> Result<SpawnedSession, CoreError> {
        let committee = self.committee_id(&committee)?;
        let runtime = runtime
            .filter(|r| !r.trim().is_empty())
            .map(|r| {
                serde_json::from_value::<HostedRuntime>(serde_json::Value::String(r.clone()))
                    .map_err(|_| CoreError::Invalid {
                        message: format!("runtime {r:?}: claude, codex or agy"),
                    })
            })
            .transpose()?;
        let alias = alias
            .filter(|a| !a.trim().is_empty())
            .map(|a| {
                a.trim().parse().map_err(|e| CoreError::Invalid {
                    message: format!("alias {a:?}: {e}"),
                })
            })
            .transpose()?;
        let machine = machine
            .filter(|m| !m.trim().is_empty())
            .map(|m| {
                Name::new(m.trim()).map_err(|e| CoreError::Invalid {
                    message: format!("machine {m:?}: {e}"),
                })
            })
            .transpose()?;
        let cwd = cwd.trim().to_string();
        if cwd.is_empty() {
            return Err(CoreError::Invalid {
                message: "a working directory on the Mac".into(),
            });
        }
        let request = Request::Spawn {
            remote_caller: None,
            attempt_id: None,
            session: Default::default(),
            runtime,
            profile: profile
                .filter(|p| !p.trim().is_empty())
                .map(|name| SpawnProfile {
                    name,
                    runtime: None,
                }),
            committee,
            chair: false,
            secretary: false,
            alias,
            duty: None,
            cwd: cwd.into(),
            prompt: prompt.filter(|p| !p.trim().is_empty()),
            model: Default::default(),
            machine,
        };
        let reply: SpawnReply = self
            .on_runtime(move |driver| async move {
                let reply = driver.read(&request).await?;
                driver.refresh(crate::model::Refresh::Sessions).await;
                Ok(reply)
            })
            .await?;
        Ok(SpawnedSession {
            session_id: reply.session_id,
            senator: reply.senator.to_string(),
            committee: reply.committee.to_string(),
            display_name: reply.display_name,
            model_warning: reply.model_warning,
        })
    }
}

fn runtime_name(runtime: HostedRuntime) -> String {
    serde_json::to_value(runtime)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

impl AppCore {
    /// Where a terminal stream is opened.
    fn terminal_via(&self) -> TerminalVia {
        match &self.link {
            Link::Remote(remote) => TerminalVia::Paired(remote.client()),
            Link::Local(socket) => TerminalVia::Daemon(socket.clone()),
        }
    }
}

/// Where a terminal stream is opened.
enum TerminalVia {
    /// A paired Mac.
    Paired(remote::Client),
    /// This Mac's daemon (its socket): it relays a session another machine
    /// of its cluster runs.
    Daemon(std::path::PathBuf),
}

/// A terminal stream, both ways.
trait TerminalBytes: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin> TerminalBytes for T {}

impl TerminalVia {
    /// Open session `session_id`'s terminal: writable when `attach`.
    async fn open(
        self,
        session_id: String,
        attach: bool,
        user_verified: bool,
    ) -> anyhow::Result<Box<dyn TerminalBytes>> {
        Ok(match self {
            Self::Paired(client) => {
                Box::new(client.terminal(session_id, attach, user_verified).await?)
            }
            Self::Daemon(socket) => Box::new(
                senate_machine::ipc::IpcClient::connect(&socket, LOCAL_CONNECT)
                    .await?
                    .session_terminal(session_id, attach, false)
                    .await?,
            ),
        })
    }
}

/// How long this Mac's daemon may take to take a connection.
const LOCAL_CONNECT: std::time::Duration = std::time::Duration::from_secs(2);

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &str, is_local: bool) -> MachineInfo {
        MachineInfo {
            name: name.into(),
            is_local,
            online: true,
            os: "macos".into(),
            arch: "aarch64".into(),
            version: "0.34.1".into(),
            connected_at: None,
            last_seen: None,
            profiles: vec![NodeProfile {
                name: "opus".into(),
                runtime: "claude".into(),
                note: String::new(),
            }],
            trusted_repos: Vec::new(),
            session_count: 2,
            hardware: (name == "studio").then(|| "macstudio".into()),
            update_capable: false,
            update_available: None,
            update_phase: None,
        }
    }

    #[test]
    fn on_the_hub_the_control_plane_is_both_local_and_here() {
        let machines = machine_summaries(MachinesReply {
            local: "studio".into(),
            machines: vec![info("studio", true), info("air", false)],
        });
        assert_eq!(
            machines
                .iter()
                .map(|m| (m.name.as_str(), m.is_local, m.is_here))
                .collect::<Vec<_>>(),
            [("studio", true, true), ("air", false, false)]
        );
        assert_eq!(machines[1].profiles[0].model, None);
        assert_eq!(machines[1].session_count, 2);
        assert_eq!(machines[0].hardware.as_deref(), Some("macstudio"));
        assert_eq!(machines[1].hardware, None);
    }

    #[test]
    fn on_a_node_here_is_the_node_and_local_stays_the_control_plane() {
        let machines = machine_summaries(MachinesReply {
            local: "air".into(),
            machines: vec![info("studio", true), info("air", false)],
        });
        assert_eq!(
            machines
                .iter()
                .map(|m| (m.name.as_str(), m.is_local, m.is_here))
                .collect::<Vec<_>>(),
            [("studio", true, false), ("air", false, true)]
        );
    }
}
