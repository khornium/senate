//! Versioned direct machine access. Local IPC controls enrollment. The
//! remote transport accepts only this module's wire types.
//!
//! Version 4 is pairing, the session list and the terminal streams; version
//! 5 adds the Senate app's own requests and streams (`app`), for a paired
//! phone or tablet; version 6 adds the app's multiplexed request session
//! and the keepalive of its long streams (`session`); version 7 adds the
//! compute nodes' persistent tunnel and their reverse streams ([`node`]);
//! version 8 adds a node's pooled, gzipped Senate API connections
//! ([`node_api`]) and its packed session listings; version 9 packs the
//! app's long lines; version 10 adds a session's drops and file reads
//! ([`crate::transfer`]), from a paired device and between a compute node
//! and its control plane; version 11 a compute node's person's terminal
//! of a session it does not run (`Call::NodeTerminal`); version 12 a
//! compute node's multiplexed connection (`Call::NodeApiMux`): its event
//! streams and its own requests share one connection, each response gzipped
//! when that saves anything. Version 13 adds hibernation to session listings.
//! A call is sent at its own version, so an older machine still serves the
//! calls it has.
mod app;
mod audit;
pub mod authority;
mod bonjour;
#[cfg(feature = "fake-proofs")]
#[doc(hidden)]
pub mod fake;
mod limits;
pub mod node;
pub mod node_api;
mod pack;
mod session;
mod telemetry;
mod terminal;
mod tls;
pub mod viewer;

use crate::fsmode::DirBuilderExt;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};

use crate::paths::Paths;
use senate_core::Name;

/// Version 13 permits the optional sleep phase on strict listing rows.
const SLEEP_LIST: u8 = 13;
const VERSION: u8 = SLEEP_LIST;
/// The enrollment protocol and the calls from before the app's: unchanged
/// since version 4, which both sides still speak for them.
const PAIRING: u8 = 4;
/// The app's requests and streams.
const APP: u8 = 5;
/// The app's multiplexed session, and keepalive lines on its streams.
const SESSION: u8 = 6;
/// A compute node's tunnel and reverse streams, and the machine of each
/// listed session.
const NODE: u8 = 7;
/// A compute node's pooled Senate API connections.
const POOL: u8 = 8;
/// The app's session and streams with their long lines gzipped
/// ([`pack::pack_line`]), when the call asks for it (`gzip`).
const PACK_APP: u8 = 9;
/// A session's drops and file reads ([`crate::transfer`]).
const DROP: u8 = 10;
/// A compute node's person's terminal of a session another machine runs.
const NODE_TERMINAL: u8 = 11;
/// A compute node's multiplexed connection: its event streams and its own
/// requests on one connection ([`node_api::serve_mux`]).
const NODE_MUX: u8 = 12;
/// How long a drop's or a read's head may take to be answered: the
/// machine may first ask a compute node for it.
const TRANSFER_HANDSHAKE: Duration = Duration::from_secs(45);
use authority::MAX_VALID_SECS;
pub use pack::unpack_line;
pub(crate) use session::Silence;
pub use session::{AppSession, KEEPALIVE, LEGACY_SILENCE_LIMIT, SILENCE_LIMIT};
pub use telemetry::LinkMetricsSnapshot;
const HANDSHAKE: Duration = Duration::from_secs(6);
/// How long one address may take to connect before the next is tried.
const CONNECT_ATTEMPT: Duration = Duration::from_millis(2500);
/// How long a dial waits on one address before it tries the next one too
/// (Happy Eyeballs): the first to finish TCP and TLS wins.
const DIAL_STAGGER: Duration = Duration::from_millis(250);
/// How long the machine takes to say a device's budget is spent before it
/// closes the connection.
const REFUSAL_WRITE: Duration = Duration::from_secs(1);
const ATTACH_HANDSHAKE: Duration = Duration::from_secs(70);
const OFFER_TTL: Duration = Duration::from_secs(authority::OFFER_SECONDS);
const MAX_REQUEST: usize = 4096;
/// An enrolled device's request: an app request carries a message body.
const MAX_APP_REQUEST: usize = 256 * 1024;
/// A reply: an app reply is as long as a local one may be, and its wrapper.
const MAX_REPLY: usize = crate::ipc::MAX_LINE + 4096;

pub use senate_remote_admin::{Device, Scopes};

/// The `senate://` link a phone's camera opens the app with: a pairing
/// code, as `senate setup remote pair --qr` shows it.
pub const PAIRING_LINK: &str = "senate://pair?code=";

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Control {
    PrepareEnable {
        listen: SocketAddr,
    },
    Pair {
        scopes: Scopes,
        /// The grant's lifetime from enrollment, at most 30 days; `null`
        /// is a permanent machine grant (until revoked). Always sent: an
        /// absent value is refused rather than read as permanent.
        #[serde(deserialize_with = "Option::deserialize")]
        valid_secs: Option<u64>,
    },
    Candidate,
    PrepareEnroll,
    Devices,
}

#[derive(Deserialize, Serialize)]
pub struct CandidateDetails {
    pub name: String,
    pub key_prefix: String,
    pub scopes: Scopes,
    /// `None`: a permanent grant.
    pub valid_secs: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OfferCode {
    v: u8,
    at: SocketAddr,
    host: String,
    secret: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u8,
    call: Call,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Call {
    Enroll {
        secret: String,
        name: Name,
    },
    List {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        attention: bool,
    },
    Watch {
        session: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        report_views: bool,
    },
    Attach {
        session: String,
        /// The device verified its user just before (Face ID / Touch
        /// ID). With the device's `attach` and `app_speaker` grants it
        /// stands for the hosting Mac's own confirmation. Sent only when
        /// true: an older machine refuses the field.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        user_verified: bool,
    },
    /// One of the app's requests ([`app`] admits it), `app_call`.
    #[serde(rename = "app_call")]
    App {
        request: Box<crate::ipc::Request>,
        /// The device verified its user just before (Face ID / Touch
        /// ID); a Speaker-level request needs it.
        #[serde(default)]
        user_verified: bool,
    },
    /// The app's `watch` stream. `gzip` (v9): its long lines packed
    /// ([`pack::pack_line`]); sent only when true, so the call is a v5
    /// one's, byte for byte, without it. So for the other app streams and
    /// the session.
    AppWatch {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        gzip: bool,
    },
    /// One session's timeline as it grows.
    TimelineWatch {
        session_id: String,
        after: u64,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        gzip: bool,
    },
    /// Committee activity as it happens.
    ActivityWatch {
        #[serde(default)]
        committees: Option<Vec<senate_core::CommitteeId>>,
        #[serde(default)]
        after: BTreeMap<senate_core::CommitteeId, senate_core::Seq>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        gzip: bool,
    },
    /// One long connection for many of the app's requests, each with its
    /// own id ([`session`]); `gzip` (v9): its long frames packed both ways.
    AppSession {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        gzip: bool,
    },
    /// A compute node's persistent tunnel to this machine ([`node`]).
    NodeSession {},
    /// A compute node's reverse stream, opened because this machine asked
    /// for it on the node's tunnel.
    NodeStream {
        stream_id: String,
    },
    /// One request of a compute node's daemon to this machine's Senate
    /// server ([`node_api`]): its head and body follow the `stream` reply,
    /// the response's after.
    NodeApi {},
    /// Many requests of a compute node's daemon to this machine's Senate
    /// server, one after another on one connection ([`node_api`]), each
    /// response's body whole and its length said; gzipped when `gzip` and
    /// that saves anything.
    NodeApiPool {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        gzip: bool,
    },
    /// One of a compute node's own requests this machine serves for it
    /// ([`crate::daemon`]'s node routing): the listing of every machine's
    /// sessions, its machines, a spawn on another machine, a request about
    /// a session the node does not have. `caller_is_agent`: one of the
    /// node's agents asked; `user_verified`: the node's person confirmed
    /// it there.
    NodeRequest {
        request: Box<crate::ipc::Request>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        user_verified: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        caller_is_agent: bool,
    },
    /// One connection for a compute node's event streams and its own
    /// requests (v12, [`node_api::serve_mux`]): after the `stream` reply,
    /// frames of many streams interleaved, each stream's flow bounded by
    /// the node's credit; `gzip`: long data frames gzipped when that saves
    /// anything. A machine from before it closes on the call, and the node
    /// goes back to a connection a stream ([`Call::NodeApi`]) and one a
    /// request ([`Call::NodeRequest`]).
    NodeApiMux {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        gzip: bool,
    },
    /// A drop for a session (v10): after a `stream` reply, `wire_size`
    /// bytes, then an `app` reply with the staged path on the machine that
    /// runs it. Granted by `app_control`, or by `attach` for a path pasted
    /// into a terminal (`from_terminal`).
    SessionDrop {
        session_id: String,
        name: String,
        #[serde(default)]
        kind: crate::transfer::DropKind,
        wire_size: u64,
        #[serde(default)]
        gzip: bool,
        #[serde(default)]
        from_terminal: bool,
    },
    /// A file of a session (v10): an `app` reply with its
    /// [`crate::transfer::FileHead`], then its bytes. Granted by `app_read`.
    SessionFileRead {
        session_id: String,
        path: String,
        #[serde(default)]
        max_bytes: Option<u64>,
        #[serde(default)]
        gzip: bool,
    },
    /// A compute node's person's drop for a session it does not run, as
    /// [`Call::SessionDrop`] (v10). Granted by `node`, for a person only.
    NodeSessionDrop {
        session_id: String,
        name: String,
        #[serde(default)]
        kind: crate::transfer::DropKind,
        wire_size: u64,
        #[serde(default)]
        gzip: bool,
        #[serde(default)]
        caller_is_agent: bool,
    },
    /// A compute node's person's read of a file of a session it does not
    /// run, as [`Call::SessionFileRead`] (v10). Granted by `node`, for a
    /// person only.
    NodeSessionFileRead {
        session_id: String,
        path: String,
        #[serde(default)]
        max_bytes: Option<u64>,
        #[serde(default)]
        gzip: bool,
        #[serde(default)]
        caller_is_agent: bool,
    },
    /// A compute node's person's terminal of a session it does not run
    /// (v11): its control plane's own, or a sibling node's through it. A
    /// `stream` reply, then the stream of [`Call::Attach`] (`attach`) or
    /// [`Call::Watch`]. Granted by `node`, for a person only.
    /// `user_verified`: the node's person was verified there; it counts as
    /// the hosting machine's own confirmation only for a device that also
    /// holds `attach` and `app_speaker`, as for a paired device.
    NodeTerminal {
        session_id: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        attach: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        report_views: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        user_verified: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        caller_is_agent: bool,
    },
}

impl Envelope {
    /// A version this side speaks, with a call that version has.
    fn supported(&self) -> bool {
        (PAIRING..=VERSION).contains(&self.version) && self.call.version() <= self.version
    }
}

impl Call {
    /// The oldest protocol version with this call.
    fn version(&self) -> u8 {
        match self {
            Self::Enroll { .. } | Self::List { .. } | Self::Watch { .. } | Self::Attach { .. } => {
                PAIRING
            }
            Self::AppWatch { gzip: true }
            | Self::TimelineWatch { gzip: true, .. }
            | Self::ActivityWatch { gzip: true, .. }
            | Self::AppSession { gzip: true } => PACK_APP,
            Self::App { .. }
            | Self::AppWatch { .. }
            | Self::TimelineWatch { .. }
            | Self::ActivityWatch { .. } => APP,
            Self::AppSession { .. } => SESSION,
            Self::NodeSession {}
            | Self::NodeStream { .. }
            | Self::NodeApi {}
            | Self::NodeRequest { .. } => NODE,
            Self::NodeApiPool { .. } => POOL,
            Self::SessionDrop { .. }
            | Self::SessionFileRead { .. }
            | Self::NodeSessionDrop { .. }
            | Self::NodeSessionFileRead { .. } => DROP,
            Self::NodeTerminal { .. } => NODE_TERMINAL,
            Self::NodeApiMux { .. } => NODE_MUX,
        }
    }
}

/// The machine closed the connection without answering the call: an
/// older machine that does not know it (or the device's budget or grant
/// ran out). A client may fall back to what that machine does know.
#[derive(Debug, thiserror::Error)]
#[error("the remote machine closed the connection without an answer")]
pub struct Closed;

fn closed_early(error: &anyhow::Error) -> bool {
    error.is::<Closed>()
        || error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
            .any(|io| {
                matches!(
                    io.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::BrokenPipe
                )
            })
}

/// Whether the machine closed a call cleanly without answering it: the end
/// of the stream (with or without TLS's close), not a reset, a timeout or
/// a dial that failed. Only that says it may not know the call.
fn closed_cleanly(error: &anyhow::Error) -> bool {
    error.is::<Closed>()
        || error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
            .any(|io| io.kind() == std::io::ErrorKind::UnexpectedEof)
}

/// A refusal's message, made safe to show.
fn refused(message: &str) -> Refused {
    Refused(
        message
            .chars()
            .filter(|ch| !authority::unsafe_display(*ch))
            .take(256)
            .collect(),
    )
}

/// One of the app's streams, opened with [`Client::app_stream`]. Its lines
/// are what the same request on the local socket writes.
#[derive(Clone, Debug)]
pub enum AppStream {
    /// `watch`: a reply, then [`crate::ipc::WatchEvent`]s.
    Watch,
    /// `timeline_watch`: [`crate::ipc::TimelineUpdate`]s, or a refusal.
    Timeline { session_id: String, after: u64 },
    /// `activity_watch`: [`crate::ipc::ActivityBatch`]es, or a refusal.
    Activity {
        committees: Option<Vec<senate_core::CommitteeId>>,
        after: BTreeMap<senate_core::CommitteeId, senate_core::Seq>,
    },
}

impl AppStream {
    /// Its name in the log.
    fn kind(&self) -> &'static str {
        match self {
            Self::Watch => "app_watch",
            Self::Timeline { .. } => "timeline_watch",
            Self::Activity { .. } => "activity_watch",
        }
    }

    /// The call that opens it; `gzip`: its long lines packed (v9).
    fn call(self, gzip: bool) -> Call {
        match self {
            Self::Watch => Call::AppWatch { gzip },
            Self::Timeline { session_id, after } => Call::TimelineWatch {
                session_id,
                after,
                gzip,
            },
            Self::Activity { committees, after } => Call::ActivityWatch {
                committees,
                after,
                gzip,
            },
        }
    }
}

/// How an app stream's lines come ([`Client::app_stream_packed`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamMode {
    /// As the daemon writes them (a machine from before v6).
    Plain,
    /// With a blank line while it is quiet (v6): it is dead after
    /// [`SILENCE_LIMIT`] of silence.
    KeptAlive,
    /// Kept alive, and each long line packed (v9): read with
    /// [`unpack_line`].
    Packed,
}

impl StreamMode {
    /// Whether the machine writes a blank line while the stream is quiet.
    pub fn kept_alive(self) -> bool {
        !matches!(self, Self::Plain)
    }

    /// Whether its long lines come packed.
    pub fn packed(self) -> bool {
        matches!(self, Self::Packed)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hibernation: Option<crate::ipc::Hibernation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_tier: Option<crate::ipc::AttentionTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_since: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chair: bool,
    pub session: String,
    pub label: String,
    pub alias: Option<String>,
    pub primary: String,
    pub runtime: String,
    pub running: bool,
    pub paused: bool,
    pub attached: bool,
    /// The compute node it runs on; `None`: the machine that answered.
    /// Only in a listing asked at version 7: an older reader refuses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

impl Row {
    pub(crate) fn for_listing(
        row: crate::ipc::SessionRow,
        watch: bool,
        attention: bool,
    ) -> Option<Self> {
        if watch && row.committee.is_none() {
            return None;
        }
        Some(Self {
            attention_tier: attention.then_some(row.attention_tier),
            attention_since: row.attention_since.filter(|_| attention),
            chair: attention && row.chair,
            label: row.label(),
            running: row.is_running(),
            session: row.session_id,
            alias: row.alias.map(|name| name.to_string()),
            primary: row.primary.to_string(),
            runtime: row.runtime.as_str().to_owned(),
            hibernation: row.hibernation,
            paused: row.paused,
            attached: row.attached,
            machine: row.machine,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    Compare {
        device: Device,
        proof: String,
    },
    Enrolled {
        device: Device,
    },
    Rows {
        rows: Vec<Row>,
    },
    Stream,
    Refused {
        message: String,
    },
    /// The daemon's reply to an app request, as the local socket gives it.
    App {
        reply: crate::ipc::Reply,
    },
}

#[derive(Clone, Deserialize, Serialize)]
struct Identity {
    cert: String,
    key: String,
    keychain: bool,
}

#[derive(Clone, Deserialize, Serialize)]
struct Machine {
    at: SocketAddr,
    host: String,
    identity: Identity,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn fingerprint(cert: &rustls::pki_types::CertificateDer<'_>) -> Result<String, rustls::Error> {
    let key = rustls::server::ParsedCertificate::try_from(cert)?.subject_public_key_info();
    Ok(hex::encode(Sha256::digest(key.as_ref())))
}

fn comparison_context(
    secret: &str,
    at: SocketAddr,
    host: &str,
    device: &Device,
) -> anyhow::Result<Vec<u8>> {
    Ok(serde_json::to_vec(&(
        PAIRING,
        secret,
        at,
        authority::digest(host, device)?,
    ))?)
}

fn binding(exporter: [u8; 32]) -> String {
    hex::encode(Sha256::digest(exporter))
}

fn verify_enrollment_proof(
    device: &Device,
    proof: &str,
    expected: &str,
    wall: i64,
) -> anyhow::Result<()> {
    ensure!(device.live(wall), "enrollment expiry is out of bounds");
    ensure!(
        bool::from(proof.as_bytes().ct_eq(expected.as_bytes())),
        "enrollment TLS binding did not match this connection"
    );
    Ok(())
}

fn verify_enrollment_identity(proposed: &Device, id: &str, name: &Name) -> anyhow::Result<()> {
    ensure!(
        proposed.id == id && proposed.name == name.as_str(),
        "enrollment identity changed"
    );
    Ok(())
}

fn approved_candidate(candidate: &Candidate, devices: &BTreeMap<String, Device>) -> Option<Device> {
    (candidate.prepared && devices.get(&candidate.device.id) == Some(&candidate.device))
        .then(|| candidate.device.clone())
}

async fn offer_expired((deadline, wall): (tokio::time::Instant, i64)) {
    while tokio::time::Instant::now() < deadline && now() < wall {
        tokio::time::sleep_until(
            deadline.min(tokio::time::Instant::now() + Duration::from_secs(1)),
        )
        .await;
    }
}

fn random() -> anyhow::Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| anyhow!("generate random credential: {error}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn create_private_dir(path: &Path) -> anyhow::Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {
            #[cfg(windows)]
            crate::win::OwnerOnly::current()?.apply(path)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = std::fs::symlink_metadata(path)?;
    ensure!(
        metadata.is_dir() && crate::fsmode::private(path, &metadata),
        "remote state directory must be private"
    );
    Ok(())
}

fn test_root(paths: &Paths) -> anyhow::Result<Option<PathBuf>> {
    test_root_for(
        paths,
        std::env::var_os(crate::testenv::CONFINE_ENV),
        cfg!(debug_assertions),
    )
}

fn test_root_for(
    paths: &Paths,
    root: Option<std::ffi::OsString>,
    debug_build: bool,
) -> anyhow::Result<Option<PathBuf>> {
    let Some(root) = root else { return Ok(None) };
    ensure!(
        debug_build,
        "remote test mode is disabled in release builds"
    );
    let root = PathBuf::from(root).canonicalize()?;
    #[cfg(unix)]
    let tmp = Path::new("/tmp").canonicalize()?;
    #[cfg(windows)]
    let tmp = std::env::temp_dir().canonicalize()?;
    let metadata = root.metadata()?;
    ensure!(
        root.parent() == Some(tmp.as_path())
            && metadata.is_dir()
            && owned_by_me(&root, &metadata)
            && crate::fsmode::private(&root, &metadata)
            && crate::testenv::confined(paths.home()),
        "remote test requires a private temp home and loopback"
    );
    Ok(Some(root))
}

#[cfg(unix)]
fn owned_by_me(_path: &Path, metadata: &std::fs::Metadata) -> bool {
    std::os::unix::fs::MetadataExt::uid(metadata) == crate::service::current_uid()
}

#[cfg(windows)]
fn owned_by_me(path: &Path, _metadata: &std::fs::Metadata) -> bool {
    crate::win::file_owner(path)
        .and_then(|owner| {
            Ok(owner == crate::win::current_user()?
                || owner == crate::win::current_default_owner()?)
        })
        .unwrap_or(false)
}

fn state_dir(paths: &Paths) -> PathBuf {
    paths.home().join("remote")
}

fn read<T: DeserializeOwned>(path: &Path) -> anyhow::Result<T> {
    let file = crate::fsmode::no_follow(std::fs::OpenOptions::new().read(true)).open(path)?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && crate::fsmode::private(path, &meta),
        "remote state file must be private"
    );
    Ok(serde_json::from_reader(file)?)
}

fn durable<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<tempfile::NamedTempFile> {
    let dir = path
        .parent()
        .context("remote state file has no directory")?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(file.as_file_mut(), value)?;
    file.as_file().sync_all()?;
    Ok(file)
}

fn save_new<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    durable(path, value)?.persist_noclobber(path)?;
    Ok(())
}

fn locked<T>(state: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    state.lock().unwrap_or_else(|error| error.into_inner())
}

impl Identity {
    fn create(dir: &Path, _isolated_test: bool) -> anyhow::Result<Self> {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec![tls::HOST.into(), tls::PAIR.into()])?;
        let id = uuid::Uuid::new_v4().to_string();
        let secret = signing_key.serialize_der();
        #[cfg(all(target_os = "macos", not(test)))]
        if !_isolated_test {
            match security_framework::passwords::set_generic_password(
                "dev.senate.remote",
                &id,
                &secret,
            ) {
                Ok(()) => {
                    return Ok(Self {
                        cert: URL_SAFE_NO_PAD.encode(cert.der()),
                        key: id,
                        keychain: true,
                    });
                }
                // errSecNotAvailable and errSecNoSuchKeychain. An ACL error
                // or an operator denying Keychain access is not a fallback.
                Err(error) if matches!(error.code(), -25291 | -25294) => {}
                Err(error) => {
                    return Err(error).context("store remote private key in macOS Keychain");
                }
            }
        }
        save_new(
            &dir.join(format!("key-{id}.json")),
            &URL_SAFE_NO_PAD.encode(secret),
        )?;
        Ok(Self {
            cert: URL_SAFE_NO_PAD.encode(cert.der()),
            key: id,
            keychain: false,
        })
    }

    fn secret(&self, dir: &Path) -> anyhow::Result<Vec<u8>> {
        ensure!(
            uuid::Uuid::parse_str(&self.key).is_ok(),
            "invalid key reference"
        );
        if self.keychain {
            #[cfg(target_os = "macos")]
            return security_framework::passwords::get_generic_password(
                "dev.senate.remote",
                &self.key,
            )
            .context("read Senate device key from Keychain");
            #[cfg(not(target_os = "macos"))]
            bail!("this key is in a macOS Keychain");
        }
        let encoded: String = read(&dir.join(format!("key-{}.json", self.key)))?;
        Ok(URL_SAFE_NO_PAD.decode(encoded)?)
    }

    fn remove(&self, dir: &Path) {
        if self.keychain {
            #[cfg(target_os = "macos")]
            let _ = security_framework::passwords::delete_generic_password(
                "dev.senate.remote",
                &self.key,
            );
        } else {
            let _ = std::fs::remove_file(dir.join(format!("key-{}.json", self.key)));
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Config {
    listen: Option<SocketAddr>,
    #[serde(default)]
    experimental: bool,
    /// The paired machine (`senate setup remote connect <name>`) that
    /// `senate watch`, `senate attach` and `senate session list` reach
    /// when no `--machine` (or `--local`) is given: a laptop that drives a
    /// Mac Studio.
    default_machine: Option<Name>,
    /// This machine's name among its compute nodes (`Request::Machines`);
    /// unset: its host name.
    machine_name: Option<Name>,
    /// The compute nodes an agent on this control plane may start a
    /// session on (`spawn` with `machine`). Empty, the default: none; a
    /// person starts them.
    #[serde(default)]
    allow_agent_spawn_from: Vec<Name>,
}

#[derive(Deserialize, Default)]
struct ConfigFile {
    #[serde(default)]
    remote: Config,
}

fn read_config(paths: &Paths) -> anyhow::Result<Config> {
    match std::fs::read_to_string(paths.config()) {
        Ok(text) => Ok(toml::from_str::<ConfigFile>(&text)
            .map_err(|_| anyhow!("invalid [remote] configuration"))?
            .remote),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(error) => Err(error.into()),
    }
}

/// This machine's name among its compute nodes: `[remote] machine_name`,
/// else its host name as a [`Name`] (lowercase, `.local` and anything not
/// a name's left out), else `local`.
pub fn local_machine_name(paths: &Paths) -> String {
    if let Ok(Config {
        machine_name: Some(name),
        ..
    }) = read_config(paths)
    {
        return name.to_string();
    }
    host_name()
        .and_then(|host| {
            let host = host.trim().trim_end_matches(".local").to_ascii_lowercase();
            let name: String = host
                .chars()
                .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
                .collect();
            Name::new(name.trim_matches('-')).ok()
        })
        .map_or_else(|| "local".to_owned(), |name| name.to_string())
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn host_name() -> Option<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is valid for its length; gethostname writes a
    // NUL-terminated name into it (truncated if longer).
    let result = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if result != 0 {
        return None;
    }
    let end = buffer.iter().position(|byte| *byte == 0)?;
    String::from_utf8(buffer[..end].to_vec()).ok()
}

#[cfg(not(unix))]
fn host_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

/// Whether an agent here may start a session on compute node `machine`:
/// `[remote] allow_agent_spawn_from` names it. A configuration that does
/// not read allows none.
pub fn agent_spawn_allowed(paths: &Paths, machine: &str) -> bool {
    read_config(paths).is_ok_and(|config| {
        config
            .allow_agent_spawn_from
            .iter()
            .any(|name| name.as_str() == machine)
    })
}

/// `[remote] default_machine` in senate.toml, if set.
pub fn default_machine(paths: &Paths) -> anyhow::Result<Option<Name>> {
    Ok(read_config(paths)?.default_machine)
}

/// Where a command that takes `--machine` goes: that machine, this one
/// with `--local`, else `[remote] default_machine` when `fallback` allows
/// it (`None`: this machine). A configured default must be paired here.
pub fn target_machine(
    paths: &Paths,
    machine: Option<Name>,
    local: bool,
    fallback: bool,
) -> anyhow::Result<Option<Name>> {
    if machine.is_some() || local || !fallback {
        return Ok(machine.filter(|_| !local));
    }
    let Some(name) = default_machine(paths)? else {
        return Ok(None);
    };
    ensure!(
        names(paths).contains(&name),
        "[remote] default_machine = \"{name}\" is not paired on this machine; pair it with `senate setup remote connect {name}`, or pass --local"
    );
    Ok(Some(name))
}

pub fn experimental_notice(paths: &Paths) -> Option<&'static str> {
    let config = match read_config(paths) {
        Ok(config) => config,
        Err(_) => {
            return Some("Remote access is disabled because its configuration could not be read.");
        }
    };
    if !config.experimental {
        return config.listen.map(
            |_| "Remote access is experimental and disabled without [remote] experimental = true.",
        );
    }
    Some(match authority_for(paths).and_then(|store| store.read()) {
        Ok(profile) if profile.policy.is_some() => {
            if cfg!(windows) {
                "Remote access is experimental. Advisory user-owned Windows remote authority policy is installed (warn: weaker than Unix root-owned /etc/senate)."
            } else {
                "Remote access is experimental. An administrator policy is installed."
            }
        }
        Ok(_) => "Remote access is experimental and disabled until an administrator enables it.",
        Err(_) => "Remote access is disabled because its administrator policy could not be read.",
    })
}

pub fn authority_for(paths: &Paths) -> anyhow::Result<authority::Store> {
    Ok(match test_root(paths)? {
        Some(root) => authority::Store::isolated(&root),
        None => {
            #[cfg(windows)]
            {
                authority::Store::user_owned(&authority::store_dir(paths))
            }
            #[cfg(not(windows))]
            {
                authority::Store::system(crate::service::current_uid())
            }
        }
    })
}

#[cfg(windows)]
pub fn authorize_user(paths: &Paths, args: &[String]) -> anyhow::Result<()> {
    paths.ensure_home()?;
    let store = match test_root(paths)? {
        Some(root) => authority::Store::isolated(&root),
        None => authority::Store::user_owned(&authority::store_dir(paths)),
    };
    authority::run_user(store, args)
}

#[doc(hidden)]
pub fn authorize_isolated_test(
    paths: &Paths,
    args: &[String],
    answer: &str,
) -> anyhow::Result<String> {
    let root = test_root(paths)?.context("missing remote test confinement")?;
    authority::test_authorize(authority::Store::isolated(&root), args, answer)
}

fn host_identity(dir: &Path, isolated: bool) -> anyhow::Result<Identity> {
    create_private_dir(dir)?;
    let path = dir.join("host.json");
    if path.exists() {
        return read(&path);
    }
    let identity = Identity::create(dir, isolated)?;
    if let Err(error) = save_new(&path, &identity) {
        identity.remove(dir);
        return Err(error);
    }
    Ok(identity)
}

pub(crate) fn prepare_enable(paths: &Paths, at: SocketAddr) -> anyhow::Result<String> {
    prepare_listener(paths, at, test_root(paths)?.is_some())
}

fn prepare_listener(paths: &Paths, at: SocketAddr, isolated: bool) -> anyhow::Result<String> {
    ensure!(
        !at.ip().is_unspecified()
            && !at.ip().is_multicast()
            && if isolated {
                at.ip().is_loopback()
            } else {
                at.port() > 0
            },
        "remote listen needs an exact unicast address and nonzero port"
    );
    paths.ensure_home()?;
    let identity = host_identity(&state_dir(paths), isolated)?;
    let host_pin = fingerprint(&URL_SAFE_NO_PAD.decode(&identity.cert)?.into())?;
    authority::encode(authority::Listener { at, host_pin })
}

struct Offer {
    secret: String,
    scopes: Scopes,
    valid_secs: Option<u64>,
    expires: tokio::time::Instant,
    expires_wall: i64,
    candidate: Option<Candidate>,
}

impl Offer {
    fn active(&self) -> bool {
        self.expires > tokio::time::Instant::now() && self.expires_wall > now()
    }
}

struct Candidate {
    device: Device,
    peer: SocketAddr,
    prepared: bool,
    accepted: oneshot::Sender<Device>,
}

struct PendingEnrollment {
    reply: Reply,
    deadline: (tokio::time::Instant, i64),
    accepted: oneshot::Receiver<Device>,
}

#[derive(Default)]
struct State {
    offer: Option<Offer>,
    devices: BTreeMap<String, Device>,
    generation: u64,
    enabled: bool,
}

pub(crate) struct Service {
    dir: PathBuf,
    at: SocketAddr,
    identity: Identity,
    authority: authority::Store,
    policy: authority::Policy,
    state: Mutex<State>,
    changes: watch::Sender<()>,
    audit: audit::Audit,
    /// The administrator profile is not read again (an in-process test's
    /// listener, whose devices it sets itself).
    fixed_authority: bool,
    /// The newest protocol version served: [`VERSION`], or an older one for
    /// a test that stands in for an older machine.
    speaks: std::sync::atomic::AtomicU8,
}

async fn accept_remote(listener: Option<&TcpListener>) -> std::io::Result<(TcpStream, SocketAddr)> {
    if let Some(listener) = listener {
        listener.accept().await
    } else {
        std::future::pending().await
    }
}

impl Service {
    pub(crate) async fn open(paths: &Paths) -> anyhow::Result<Option<(Arc<Self>, TcpListener)>> {
        let config = read_config(paths)?;
        if !config.experimental {
            if config.listen.is_some() {
                tracing::warn!(
                    "remote access is experimental; listener disabled without [remote] experimental = true"
                );
            }
            return Ok(None);
        }
        let authority = authority_for(paths)?;
        let profile = authority.read()?;
        let Some(policy) = profile.policy.clone() else {
            tracing::warn!("remote listener disabled; no administrator policy is installed");
            return Ok(None);
        };
        let generation = profile.generation;
        let devices = profile.live_devices(now());
        let at = policy.listener.at;
        let dir = state_dir(paths);
        let identity: Identity = read(&dir.join("host.json"))
            .context("prepare the approved host identity as the daemon user")?;
        identity.secret(&dir)?;
        let host_pin = fingerprint(&URL_SAFE_NO_PAD.decode(&identity.cert)?.into())?;
        ensure!(
            host_pin == policy.listener.host_pin,
            "local host key differs from the administrator policy"
        );
        tracing::warn!(
            "remote access is experimental; starting the administrator-approved listener"
        );
        let listener = TcpListener::bind(at)
            .await
            .context("bind the configured remote address")?;
        let audit = audit::Audit::open(&dir)?;
        let service = Arc::new(Self {
            dir,
            at: listener.local_addr()?,
            identity,
            authority,
            policy,
            state: Mutex::new(State {
                devices,
                offer: None,
                generation,
                enabled: true,
            }),
            changes: watch::channel(()).0,
            audit,
            fixed_authority: false,
            speaks: VERSION.into(),
        });
        Ok(Some((service, listener)))
    }

    /// Serve as a machine that speaks protocol `version` at most, as one
    /// from before the newer ones does.
    #[cfg(test)]
    pub(crate) fn speak_at_most(&self, version: u8) {
        self.speaks
            .store(version, std::sync::atomic::Ordering::Relaxed);
    }

    /// A listener on loopback with a fresh host key in `dir` and no
    /// administrator profile: the devices are the test's own
    /// ([`Self::grant_for_test`]).
    #[cfg(test)]
    pub(crate) async fn for_test(dir: &Path) -> anyhow::Result<(Arc<Self>, TcpListener)> {
        create_private_dir(dir)?;
        let identity = Identity::create(dir, true)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let at = listener.local_addr()?;
        let host_pin = fingerprint(&URL_SAFE_NO_PAD.decode(&identity.cert)?.into())?;
        let service = Arc::new(Self {
            dir: dir.to_path_buf(),
            at,
            identity,
            authority: authority::Store::isolated(dir),
            policy: authority::Policy {
                revision: 1,
                listener: authority::Listener { at, host_pin },
            },
            state: Mutex::new(State {
                enabled: true,
                ..State::default()
            }),
            changes: watch::channel(()).0,
            audit: audit::Audit::open(dir)?,
            fixed_authority: true,
            speaks: VERSION.into(),
        });
        Ok((service, listener))
    }

    /// Grant a new device key `scopes` on this test listener; the keys to
    /// reach it with.
    #[cfg(test)]
    pub(crate) fn grant_for_test(
        &self,
        name: &str,
        scopes: Scopes,
    ) -> anyhow::Result<(Device, Credentials)> {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec![tls::HOST.into(), tls::PAIR.into()])?;
        let credentials = Credentials {
            at: self.at,
            host: self.identity.cert.clone(),
            cert: URL_SAFE_NO_PAD.encode(cert.der()),
            key: URL_SAFE_NO_PAD.encode(signing_key.serialize_der()),
        };
        let device = Device {
            id: credentials.device_id()?,
            name: name.to_owned(),
            scopes,
            expires: None,
            deadline: now() + 60,
        };
        let mut state = locked(&self.state);
        state.devices.insert(device.id.clone(), device.clone());
        self.changes.send_replace(());
        Ok((device, credentials))
    }

    /// Take a device's grant away, as a revocation does.
    #[cfg(test)]
    pub(crate) fn revoke_for_test(&self, id: &str) {
        locked(&self.state).devices.remove(id);
        self.changes.send_replace(());
    }

    /// The devices granted the `node` scope: the compute nodes this
    /// machine may have, connected or not.
    pub(crate) fn node_devices(&self) -> Vec<Device> {
        let state = locked(&self.state);
        if !state.enabled {
            return Vec::new();
        }
        state
            .devices
            .values()
            .filter(|device| device.scopes.node && !device.expired(now()))
            .cloned()
            .collect()
    }

    /// Record an act this machine sent to compute node `node`: by whom
    /// (`person` or `agent`), what (`kind`), and what became of it.
    pub(crate) fn audit_node_act(
        &self,
        node: &str,
        kind: &str,
        caller: &'static str,
        user_verified: bool,
        outcome: &'static str,
    ) {
        self.audit
            .node_act(node, kind, caller, user_verified, outcome);
    }

    fn device(&self, id: &str) -> Option<Device> {
        let state = locked(&self.state);
        if !state.enabled {
            return None;
        }
        state.devices.get(id).filter(|d| !d.expired(now())).cloned()
    }

    pub(crate) fn control(&self, request: Control) -> anyhow::Result<serde_json::Value> {
        let mut state = locked(&self.state);
        ensure!(state.enabled, "remote authorization is disabled");
        match request {
            Control::PrepareEnable { .. } => bail!("prepare the listener through the local bridge"),
            Control::Pair { scopes, valid_secs } => {
                ensure!(
                    valid_secs.is_none_or(|secs| (1..=MAX_VALID_SECS).contains(&secs)),
                    "device validity must be 1 second to 30 days, or permanent"
                );
                let secret = random()?;
                let code = OfferCode {
                    v: PAIRING,
                    at: self.at,
                    host: self.identity.cert.clone(),
                    secret: secret.clone(),
                };
                state.offer = Some(Offer {
                    secret,
                    scopes,
                    valid_secs,
                    expires: tokio::time::Instant::now() + OFFER_TTL,
                    expires_wall: now() + OFFER_TTL.as_secs() as i64,
                    candidate: None,
                });
                Ok(serde_json::json!(
                    URL_SAFE_NO_PAD.encode(serde_json::to_vec(&code)?)
                ))
            }
            Control::Candidate => {
                let offer = state
                    .offer
                    .as_ref()
                    .filter(|offer| offer.active())
                    .context("no active pairing")?;
                let details = offer
                    .candidate
                    .as_ref()
                    .filter(|candidate| !candidate.accepted.is_closed())
                    .map(|candidate| CandidateDetails {
                        name: candidate.device.name.clone(),
                        key_prefix: candidate.device.id.chars().take(16).collect(),
                        scopes: offer.scopes,
                        valid_secs: offer.valid_secs,
                    });
                Ok(serde_json::to_value(details)?)
            }
            Control::PrepareEnroll => {
                let offer = state
                    .offer
                    .as_mut()
                    .filter(|offer| offer.active())
                    .context("no active pairing")?;
                let candidate = offer
                    .candidate
                    .as_mut()
                    .filter(|candidate| !candidate.accepted.is_closed())
                    .context("the client has not requested pairing")?;
                let request = authority::encode(authority::Enrollment {
                    policy: self.policy.clone(),
                    device: candidate.device.clone(),
                })?;
                candidate.prepared = true;
                Ok(serde_json::Value::String(request))
            }
            Control::Devices => Ok(serde_json::to_value(
                state.devices.values().collect::<Vec<_>>(),
            )?),
        }
    }

    fn deactivate(&self) {
        let mut state = locked(&self.state);
        if state.enabled {
            state.enabled = false;
            state.offer = None;
            state.devices.clear();
            self.changes.send_replace(());
        }
    }

    fn refresh_authority(&self) -> anyhow::Result<()> {
        let profile = self.authority.read()?;
        let mut state = locked(&self.state);
        let previous_generation = state.generation;
        ensure!(
            profile.generation >= previous_generation,
            "remote administrator profile rolled back"
        );
        // Even an explicit disable advances the floor. An older active
        // snapshot must not reopen the listener after the disable was seen.
        state.generation = profile.generation;
        ensure!(
            profile.policy.as_ref() == Some(&self.policy),
            "remote administrator policy removed or changed"
        );
        if state.enabled && profile.generation == previous_generation {
            return Ok(());
        }
        state.enabled = true;
        let devices = profile.live_devices(now());
        for (id, previous) in &state.devices {
            if !devices.contains_key(id) {
                self.audit.record(previous, "revoke", None, None);
            }
        }
        state.devices = devices;
        self.changes.send_replace(());
        let accepted = state
            .offer
            .as_ref()
            .filter(|offer| offer.active())
            .and_then(|offer| offer.candidate.as_ref())
            .and_then(|candidate| approved_candidate(candidate, &state.devices));
        if let Some(device) = accepted
            && let Some(candidate) = state.offer.take().and_then(|offer| offer.candidate)
        {
            self.audit
                .record(&device, "pair", Some(candidate.peer), None);
            let _ = candidate.accepted.send(device);
        }
        Ok(())
    }

    fn enroll(
        &self,
        id: String,
        secret: &str,
        name: Name,
        peer: SocketAddr,
        tls: &rustls::ServerConnection,
    ) -> anyhow::Result<PendingEnrollment> {
        let mut state = locked(&self.state);
        ensure!(!state.devices.contains_key(&id), "pairing unavailable");
        let offer = state
            .offer
            .as_mut()
            .filter(|offer| offer.active() && offer.candidate.is_none())
            .context("pairing unavailable")?;
        ensure!(
            bool::from(offer.secret.as_bytes().ct_eq(secret.as_bytes())),
            "pairing unavailable"
        );
        let device = Device {
            id,
            name: name.to_string(),
            scopes: offer.scopes,
            expires: offer.valid_secs.map(|secs| now() + secs as i64),
            deadline: offer.expires_wall,
        };
        let context = comparison_context(secret, self.at, &self.policy.listener.host_pin, &device)?;
        let proof = binding(tls.export_keying_material(
            [0; 32],
            b"EXPORTER-Senate-Pair-v4",
            Some(&context),
        )?);
        let (accepted, result) = oneshot::channel();
        offer.candidate = Some(Candidate {
            device: device.clone(),
            peer,
            prepared: false,
            accepted,
        });
        Ok(PendingEnrollment {
            reply: Reply::Compare { device, proof },
            deadline: (offer.expires, offer.expires_wall),
            accepted: result,
        })
    }

    async fn revoked(&self, approved: &Device, mut change: watch::Receiver<()>) {
        loop {
            let Some(device) = self
                .device(&approved.id)
                .filter(|device| device == approved)
            else {
                return;
            };
            let left = device
                .remaining(now())
                .map_or(Duration::MAX, Duration::from_secs);
            tokio::select! {
                _ = tokio::time::sleep(left.min(Duration::from_secs(1))) => {}
                result = change.changed() => if result.is_err() { return }
            }
        }
    }
}

/// Bounded NDJSON handshake followed by an existing PTY wire stream.
/// Unread bytes stay in the buffered stream when control switches to PTY.
type Pipe<S> = BufReader<S>;

async fn read_message<T: DeserializeOwned, S: AsyncRead + Unpin>(
    stream: &mut Pipe<S>,
    limit: usize,
) -> anyhow::Result<T> {
    Ok(serde_json::from_slice(&read_line(stream, limit).await?)?)
}

/// One whole line, its newline included, of at most `limit` bytes.
async fn read_line<S: AsyncRead + Unpin>(
    stream: &mut Pipe<S>,
    limit: usize,
) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let n = stream
        .take(u64::try_from(limit)? + 1)
        .read_until(b'\n', &mut bytes)
        .await?;
    if n == 0 {
        return Err(Closed.into());
    }
    ensure!(
        n <= limit && bytes.last() == Some(&b'\n'),
        "invalid remote message framing"
    );
    Ok(bytes)
}

async fn send<T: Serialize, S: AsyncWrite + Unpin>(
    stream: &mut S,
    value: &T,
) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() < MAX_REPLY, "remote message too large");
    bytes.push(b'\n');
    stream.write_all(&bytes).await?;
    stream.flush().await?;
    Ok(())
}

/// Forget paired machine `name` here: its address, pin and this device's
/// key for it. The machine keeps its grant until revoked there.
pub fn forget(paths: &Paths, name: &Name) -> anyhow::Result<()> {
    let dir = state_dir(paths);
    let path = dir.join("machines").join(format!("{name}.json"));
    let machine: Machine = read(&path).with_context(|| format!("paired machine {name}"))?;
    machine.identity.remove(&dir);
    let _ = std::fs::remove_file(reached_hint(&dir, name));
    std::fs::remove_file(&path)?;
    Ok(())
}

/// Whether machine `name` is paired here.
pub fn paired(paths: &Paths, name: &Name) -> bool {
    state_dir(paths)
        .join("machines")
        .join(format!("{name}.json"))
        .exists()
}

pub fn names(paths: &Paths) -> Vec<Name> {
    std::fs::read_dir(state_dir(paths).join("machines"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|item| {
            let name = item.file_name();
            Name::new(name.to_str()?.strip_suffix(".json")?).ok()
        })
        .collect()
}

/// A paired machine's address and keys, held by an app (in the device's
/// keychain) instead of in a Senate home.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    /// Where the machine listens.
    pub at: SocketAddr,
    /// The machine's certificate, pinned (base64url DER).
    pub host: String,
    /// This device's certificate (base64url DER).
    pub cert: String,
    /// This device's private key (base64url PKCS#8 DER).
    pub key: String,
}

impl Credentials {
    /// The machine's key pin: what its Bonjour record names (a prefix of
    /// it) and its administrator approved.
    pub fn host_pin(&self) -> anyhow::Result<String> {
        Ok(fingerprint(&URL_SAFE_NO_PAD.decode(&self.host)?.into())?)
    }

    /// This device's id on the machine (its key pin).
    pub fn device_id(&self) -> anyhow::Result<String> {
        Ok(fingerprint(&URL_SAFE_NO_PAD.decode(&self.cert)?.into())?)
    }
}

/// The machine refused a call (its reason, made safe to show). Every
/// other failure is the connection's.
#[derive(Debug, thiserror::Error)]
#[error("remote refused: {0}")]
pub struct Refused(pub String);

/// What a pairing code says, before pairing with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairingOffer {
    pub at: SocketAddr,
    pub host_pin: String,
}

/// Read a pairing code, bare or as a [`PAIRING_LINK`].
fn offer_code(code: &str) -> anyhow::Result<OfferCode> {
    let code = code.trim();
    let code = code.strip_prefix(PAIRING_LINK).unwrap_or(code);
    ensure!(code.len() <= 4096, "oversized pairing code");
    let offer: OfferCode = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(code)?)?;
    ensure!(offer.v == PAIRING, "unsupported pairing version");
    Ok(offer)
}

/// What `code` offers: the machine's address and key pin.
pub fn inspect_pairing_code(code: &str) -> anyhow::Result<PairingOffer> {
    let offer = offer_code(code)?;
    Ok(PairingOffer {
        at: offer.at,
        host_pin: fingerprint(&URL_SAFE_NO_PAD.decode(&offer.host)?.into())?,
    })
}

/// Pair a new device key, made and kept in memory, with the machine a
/// pairing code offers: an app's pairing. `compare` is told the comparison
/// code (and the grant proposed) to show while the machine's administrator
/// types it there; this returns once they did, with the keys to keep.
pub async fn enroll(
    code: &str,
    device: Name,
    compare: impl FnOnce(&str, &Device) + Send,
) -> anyhow::Result<(Device, Credentials)> {
    let offer = offer_code(code)?;
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec![tls::HOST.into(), tls::PAIR.into()])?;
    let credentials = Credentials {
        at: offer.at,
        host: offer.host,
        cert: URL_SAFE_NO_PAD.encode(cert.der()),
        key: URL_SAFE_NO_PAD.encode(signing_key.serialize_der()),
    };
    let client = Client::from_credentials(&credentials)?;
    let device = client
        .enroll(&offer.secret, &credentials.cert, device, compare)
        .await?;
    Ok((device, credentials))
}

#[derive(Clone)]
pub struct Client {
    at: SocketAddr,
    host: String,
    config: Arc<rustls::ClientConfig>,
    /// Until when this machine is taken for one from before protocol v6
    /// (it closed a v6 call unanswered): shared by the client's clones.
    legacy: Arc<Mutex<Option<tokio::time::Instant>>>,
    /// Until when this machine is taken for one from before protocol v7
    /// (it closed a v7 call unanswered).
    before_sleep: Arc<Mutex<Option<tokio::time::Instant>>>,
    before_node: Arc<Mutex<Option<tokio::time::Instant>>>,
    /// Until when this machine is taken for one from before protocol v9
    /// (it closed a packed app session or stream unanswered).
    before_pack_app: Arc<Mutex<Option<tokio::time::Instant>>>,
    /// Other addresses the machine may answer at (`host:port`), tried in
    /// order when `at` does not connect: a Mac Studio's mesh address when
    /// the laptop is away from its network.
    fallbacks: Arc<Vec<String>>,
    /// The address that last connected, tried first: shared by the
    /// client's clones.
    reached: Arc<Mutex<Option<SocketAddr>>>,
    /// Where the address that last connected is kept for the next process
    /// (a paired machine's, in a Senate home), best effort.
    hint: Option<Arc<PathBuf>>,
    /// The protocols this machine was seen to answer in this process.
    proven: Arc<Proven>,
    stats: Arc<telemetry::LinkStats>,
    /// A compute node's multiplexed connection to this machine, its
    /// control plane ([`node_api::MuxSlot`]): shared by the client's clones.
    node_mux: Arc<node_api::MuxSlot>,
}

/// What a machine was seen to answer: a v9 (packed) or v6 session or
/// stream. A machine that did is not taken for an older one when a later
/// call closes unanswered: that is the connection's failure.
#[derive(Debug, Default)]
struct Proven {
    v9: std::sync::atomic::AtomicBool,
    v6: std::sync::atomic::AtomicBool,
}

/// An app stream's connection, after the machine accepted it.
pub type RemoteStream = Pipe<tokio_rustls::client::TlsStream<TcpStream>>;

/// Where a paired machine's last working address is kept beside it.
fn reached_hint(dir: &Path, name: &Name) -> PathBuf {
    dir.join("machines").join(format!("{name}.reached"))
}

/// The last working address kept at `hint`, when it is one.
fn read_reached_hint(hint: &Path) -> Option<SocketAddr> {
    std::fs::read_to_string(hint).ok()?.trim().parse().ok()
}

/// What dialing a machine says of itself in the log.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DialKind {
    /// A session or a node's tunnel: logged when it connects.
    Link,
    /// A single call or stream: logged only when slow or failed.
    Routine,
}

impl Client {
    pub fn open(paths: &Paths, name: &Name) -> anyhow::Result<Self> {
        let dir = state_dir(paths);
        let machine: Machine = read(&dir.join("machines").join(format!("{name}.json")))
            .with_context(|| format!("paired machine {name}"))?;
        let config = tls::client(&dir, &machine)?;
        let hint = reached_hint(&dir, name);
        let reached = read_reached_hint(&hint);
        Ok(Self {
            at: machine.at,
            host: machine.host,
            config,
            legacy: Arc::default(),
            before_sleep: Arc::default(),
            before_node: Arc::default(),
            before_pack_app: Arc::default(),
            fallbacks: Arc::default(),
            reached: Arc::new(Mutex::new(reached)),
            hint: Some(Arc::new(hint)),
            proven: Arc::default(),
            stats: Arc::default(),
            node_mux: Arc::default(),
        })
    }

    /// A client with keys an app keeps itself.
    pub fn from_credentials(credentials: &Credentials) -> anyhow::Result<Self> {
        let config = tls::client_with(
            &credentials.host,
            &credentials.cert,
            URL_SAFE_NO_PAD.decode(&credentials.key)?,
        )?;
        Ok(Self {
            at: credentials.at,
            host: credentials.host.clone(),
            config,
            legacy: Arc::default(),
            before_sleep: Arc::default(),
            before_node: Arc::default(),
            before_pack_app: Arc::default(),
            fallbacks: Arc::default(),
            reached: Arc::default(),
            hint: None,
            proven: Arc::default(),
            stats: Arc::default(),
            node_mux: Arc::default(),
        })
    }

    /// Where the machine is reached.
    pub fn at(&self) -> SocketAddr {
        self.at
    }

    /// The address the machine last answered at (its paired one, or a
    /// fallback), else its paired address.
    pub fn reached_at(&self) -> SocketAddr {
        locked(&self.reached).unwrap_or(self.at)
    }

    /// The address the machine last answered at, when it answered.
    pub fn last_working(&self) -> Option<SocketAddr> {
        *locked(&self.reached)
    }

    /// The same machine, tried first at `at` (where it last answered, as
    /// an app kept it): its pinned key still decides whether it is the one.
    pub fn with_last_working(&self, at: SocketAddr) -> Self {
        Self {
            reached: Arc::new(Mutex::new(Some(at))),
            ..self.clone()
        }
    }

    pub(crate) fn stats(&self) -> &telemetry::LinkStats {
        &self.stats
    }

    /// The same machine at another address (found again on the network):
    /// its pinned key still decides whether it is the one.
    pub fn with_endpoint(&self, at: SocketAddr) -> Self {
        Self {
            at,
            legacy: Arc::default(),
            before_sleep: Arc::default(),
            before_node: Arc::default(),
            before_pack_app: Arc::default(),
            reached: Arc::default(),
            ..self.clone()
        }
    }

    /// The same machine, tried at `addresses` (`host:port`, in order) too
    /// when its paired address does not connect; the one that connected
    /// last is tried first after.
    pub fn with_fallbacks(&self, addresses: Vec<String>) -> Self {
        Self {
            fallbacks: Arc::new(addresses),
            reached: Arc::new(Mutex::new(*locked(&self.reached))),
            ..self.clone()
        }
    }

    /// A connection to the machine, its key checked: where it was reached
    /// last, its paired address, then each fallback, each started
    /// [`DIAL_STAGGER`] after the one before (or at once when that one
    /// failed), every TCP connect within [`CONNECT_ATTEMPT`]. The first to
    /// finish TCP and TLS wins; the others are dropped.
    async fn dial(
        &self,
        pairing: bool,
        kind: DialKind,
    ) -> anyhow::Result<tokio_rustls::client::TlsStream<TcpStream>> {
        use futures::stream::{FuturesUnordered, StreamExt};

        let started = tokio::time::Instant::now();
        let server =
            rustls::pki_types::ServerName::try_from(if pairing { tls::PAIR } else { tls::HOST })?
                .to_owned();
        let expected = URL_SAFE_NO_PAD.decode(&self.host)?;
        let attempt = |at: SocketAddr| {
            let connector = tokio_rustls::TlsConnector::from(self.config.clone());
            let (server, expected) = (server.clone(), expected.clone());
            async move {
                let begun = tokio::time::Instant::now();
                let result = async {
                    let socket = tokio::time::timeout(CONNECT_ATTEMPT, TcpStream::connect(at))
                        .await
                        .map_err(|_| anyhow!("connecting to {at} timed out"))??;
                    let tcp = begun.elapsed();
                    socket.set_nodelay(true)?;
                    let tls = connector.connect(server, socket).await?;
                    ensure!(
                        tls.get_ref()
                            .1
                            .peer_certificates()
                            .and_then(|chain| chain.first())
                            .is_some_and(|cert| cert.as_ref() == expected),
                        "remote host key changed"
                    );
                    Ok((tls, tcp, begun.elapsed().saturating_sub(tcp)))
                }
                .await;
                (at, result)
            }
        };
        let mut queue: std::collections::VecDeque<SocketAddr> = std::collections::VecDeque::new();
        for at in locked(&self.reached).iter().copied().chain([self.at]) {
            if !queue.contains(&at) {
                queue.push_back(at);
            }
        }
        let fallbacks = self.fallbacks.clone();
        let mut resolving = (!fallbacks.is_empty()).then(|| {
            Box::pin(async move {
                let found = futures::future::join_all(
                    fallbacks
                        .iter()
                        .map(|address| tokio::net::lookup_host(address.as_str())),
                )
                .await;
                found
                    .into_iter()
                    .flat_map(|found| found.into_iter().flatten())
                    .collect::<Vec<_>>()
            })
        });
        let mut tried: Vec<SocketAddr> = Vec::new();
        let mut attempts = FuturesUnordered::new();
        let mut next = tokio::time::Instant::now();
        let mut last = None;
        loop {
            if tokio::time::Instant::now() >= next
                && let Some(at) = queue.pop_front()
            {
                tried.push(at);
                attempts.push(attempt(at));
                next = tokio::time::Instant::now() + DIAL_STAGGER;
                continue;
            }
            if attempts.is_empty() && queue.is_empty() && resolving.is_none() {
                break;
            }
            tokio::select! {
                Some((at, result)) = attempts.next(), if !attempts.is_empty() => match result {
                    Ok((tls, tcp, handshake)) => {
                        self.reached_now(at);
                        self.stats.rtt_sample(tcp);
                        let took = started.elapsed();
                        self.stats.dialed(took);
                        let candidates = tried.len() + queue.len();
                        let (tcp_ms, tls_ms) = (telemetry::ms(tcp), telemetry::ms(handshake));
                        if took > telemetry::SLOW {
                            tracing::warn!(target: telemetry::TARGET, addr = %at, candidates, tcp_ms, tls_ms, total_ms = telemetry::ms(took), outcome = "slow", "dial");
                        } else if kind == DialKind::Link {
                            tracing::info!(target: telemetry::TARGET, addr = %at, candidates, tcp_ms, tls_ms, total_ms = telemetry::ms(took), outcome = "ok", "dial");
                        } else {
                            tracing::debug!(target: telemetry::TARGET, addr = %at, candidates, tcp_ms, tls_ms, total_ms = telemetry::ms(took), outcome = "ok", "dial");
                        }
                        return Ok(tls);
                    }
                    Err(error) => {
                        tracing::debug!(target: telemetry::TARGET, addr = %at, error = %format!("{error:#}"), "dial attempt failed");
                        last = Some(error);
                        // The next one need not wait out the stagger.
                        next = tokio::time::Instant::now();
                    }
                },
                found = async { resolving.as_mut().expect("resolving").await }, if resolving.is_some() => {
                    resolving = None;
                    for at in found {
                        if !tried.contains(&at) && !queue.contains(&at) {
                            queue.push_back(at);
                        }
                    }
                }
                () = tokio::time::sleep_until(next), if !queue.is_empty() => {}
            }
        }
        let error = last.unwrap_or_else(|| anyhow!("no address to reach the machine at"));
        tracing::warn!(
            target: telemetry::TARGET,
            addr = %self.at,
            candidates = tried.len(),
            total_ms = telemetry::ms(started.elapsed()),
            outcome = "failed",
            error = %format!("{error:#}"),
            "dial"
        );
        Err(error)
    }

    /// The machine answered at `at`: tried first from now on, and by the
    /// next process too when it is a paired machine of a Senate home.
    fn reached_now(&self, at: SocketAddr) {
        let changed = locked(&self.reached).replace(at) != Some(at);
        if changed && let Some(hint) = &self.hint {
            // Best effort: a read-only home just dials as before.
            let saved = hint.parent().map(|dir| -> std::io::Result<()> {
                let mut file = tempfile::NamedTempFile::new_in(dir)?;
                std::io::Write::write_all(&mut file, format!("{at}\n").as_bytes())?;
                file.persist(hint.as_path())?;
                Ok(())
            });
            if let Some(Err(error)) = saved {
                tracing::debug!(target: telemetry::TARGET, %error, "the machine's working address was not kept");
            }
        }
    }

    /// Note that the machine answered a v9 (`packed`) or v6 session or
    /// stream.
    fn proved(&self, packed: bool) {
        use std::sync::atomic::Ordering;
        self.proven.v6.store(true, Ordering::Release);
        if packed {
            self.proven.v9.store(true, Ordering::Release);
        }
    }

    /// Whether the machine answered a v9 (`packed`) or v6 session or
    /// stream in this process.
    fn proven(&self, packed: bool) -> bool {
        use std::sync::atomic::Ordering;
        if packed {
            self.proven.v9.load(Ordering::Acquire)
        } else {
            self.proven.v6.load(Ordering::Acquire)
        }
    }

    /// A machine that answered `mode` before closed a call of it
    /// unanswered: the connection failed (a budget, a restart, a network
    /// change), and the call is made again as it was.
    fn transient(&self, mode: &'static str) -> anyhow::Error {
        tracing::warn!(
            target: telemetry::TARGET,
            mode,
            addr = %self.reached_at(),
            "remote peer closed a call unanswered; keeping its protocol"
        );
        std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "the remote machine closed the connection without an answer",
        )
        .into()
    }

    /// Whether this machine is taken for one from before protocol v6 now.
    fn legacy(&self) -> bool {
        locked(&self.legacy).is_some_and(|until| tokio::time::Instant::now() < until)
    }

    /// Take this machine for one from before protocol v6 for a while; it
    /// is asked again after (it may have been upgraded, or the refusal was
    /// the device's budget).
    fn mark_legacy(&self) {
        tracing::warn!(target: telemetry::TARGET, mode = "v5", addr = %self.reached_at(), "remote peer downgraded");
        *locked(&self.legacy) = Some(tokio::time::Instant::now() + session::LEGACY_RETRY);
    }

    /// Whether this machine is taken for one from before protocol v9 now:
    /// its app session and streams go unpacked.
    fn before_pack_app(&self) -> bool {
        locked(&self.before_pack_app).is_some_and(|until| tokio::time::Instant::now() < until)
    }

    /// Take this machine for one from before protocol v9 for a while, as
    /// [`Self::mark_legacy`] does for v6.
    fn mark_before_pack_app(&self) {
        tracing::warn!(target: telemetry::TARGET, mode = "v6", addr = %self.reached_at(), "remote peer downgraded");
        *locked(&self.before_pack_app) = Some(tokio::time::Instant::now() + session::LEGACY_RETRY);
    }

    async fn call(
        &self,
        call: Call,
        pairing: bool,
        timeout: Duration,
    ) -> anyhow::Result<(RemoteStream, Reply)> {
        let version = call.version();
        self.call_at(call, version, pairing, timeout).await
    }

    /// `call` in an envelope of `version` (at least the call's own).
    async fn call_at(
        &self,
        call: Call,
        version: u8,
        pairing: bool,
        timeout: Duration,
    ) -> anyhow::Result<(RemoteStream, Reply)> {
        let kind = if matches!(call, Call::AppSession { .. } | Call::NodeSession {}) {
            DialKind::Link
        } else {
            DialKind::Routine
        };
        tokio::time::timeout(timeout, async {
            let tls = self.dial(pairing, kind).await?;
            let mut stream = Pipe::new(tls);
            send(
                &mut stream,
                &Envelope {
                    version: version.max(call.version()),
                    call,
                },
            )
            .await?;
            // Only a clean close right after the call says the machine may
            // not know it; a reset is the connection's.
            let reply = read_message(&mut stream, MAX_REPLY)
                .await
                .map_err(|error| {
                    if closed_cleanly(&error) {
                        Closed.into()
                    } else {
                        error
                    }
                })?;
            match reply {
                Reply::Refused { message } => Err(refused(&message).into()),
                reply => Ok((stream, reply)),
            }
        })
        .await
        .context("remote machine connection timed out")?
    }

    pub async fn list(&self) -> anyhow::Result<Vec<Row>> {
        self.rows(false).await
    }

    pub async fn watch_list(&self) -> anyhow::Result<Vec<Row>> {
        match self.rows(true).await {
            Ok(rows) => Ok(rows),
            // Older hosts reject any unknown request field.
            Err(_) => self.list().await,
        }
    }

    /// The listing, asked at version 7 when the machine speaks it, so its
    /// compute nodes' sessions are in it, each with its machine.
    async fn rows(&self, attention: bool) -> anyhow::Result<Vec<Row>> {
        if !locked(&self.before_sleep).is_some_and(|until| tokio::time::Instant::now() < until) {
            match self
                .call_at(Call::List { attention }, SLEEP_LIST, false, HANDSHAKE)
                .await
            {
                Ok((_, Reply::Rows { rows })) => return Ok(rows),
                Ok(_) => bail!("unexpected remote reply"),
                Err(e) if e.is::<Closed>() => {
                    *locked(&self.before_sleep) =
                        Some(tokio::time::Instant::now() + session::LEGACY_RETRY)
                }
                Err(e) => return Err(e),
            }
        }
        let before_node =
            locked(&self.before_node).is_some_and(|until| tokio::time::Instant::now() < until);
        if !before_node {
            match self
                .call_at(Call::List { attention }, NODE, false, HANDSHAKE)
                .await
            {
                Ok((_, Reply::Rows { rows })) => return Ok(rows),
                Ok(_) => bail!("unexpected remote reply"),
                Err(error) if error.is::<Closed>() => {
                    *locked(&self.before_node) =
                        Some(tokio::time::Instant::now() + session::LEGACY_RETRY);
                }
                Err(error) => return Err(error),
            }
        }
        match self
            .call(Call::List { attention }, false, HANDSHAKE)
            .await?
            .1
        {
            Reply::Rows { rows } => Ok(rows),
            _ => bail!("unexpected remote reply"),
        }
    }

    pub(crate) async fn watch_screen(
        &self,
        session: String,
    ) -> anyhow::Result<(RemoteStream, bool)> {
        let request = Call::Watch {
            session: session.clone(),
            report_views: true,
        };
        match self.call(request, false, HANDSHAKE).await {
            Ok((stream, Reply::Stream)) => Ok((stream, true)),
            Ok(_) => bail!("unexpected remote reply"),
            Err(e) if e.downcast_ref::<Refused>().is_some() => Err(e),
            Err(_) => self
                .stream(session, false)
                .await
                .map(|stream| (stream, false)),
        }
    }

    pub async fn stream(&self, session: String, attach: bool) -> anyhow::Result<RemoteStream> {
        self.terminal(session, attach, false).await
    }

    /// [`Self::stream`]; an attach `user_verified` on this device (Face ID
    /// / Touch ID) needs no confirmation on the hosting Mac when the
    /// device holds the `attach` and `app_speaker` grants. A machine from
    /// before that asks its own person, as it always did.
    pub async fn terminal(
        &self,
        session: String,
        attach: bool,
        user_verified: bool,
    ) -> anyhow::Result<RemoteStream> {
        if attach && user_verified {
            let call = Call::Attach {
                session: session.clone(),
                user_verified: true,
            };
            match self.call(call, false, ATTACH_HANDSHAKE).await {
                Ok((stream, Reply::Stream)) => return Ok(stream),
                Ok(_) => bail!("unexpected remote reply"),
                // An older machine refuses the field: ask as before.
                Err(error) if error.is::<Closed>() => {}
                Err(error) => return Err(error),
            }
        }
        let (call, timeout) = if attach {
            (
                Call::Attach {
                    session,
                    user_verified: false,
                },
                ATTACH_HANDSHAKE,
            )
        } else {
            (
                Call::Watch {
                    session,
                    report_views: false,
                },
                HANDSHAKE,
            )
        };
        let (stream, reply) = self.call(call, false, timeout).await?;
        ensure!(matches!(reply, Reply::Stream), "unexpected remote reply");
        Ok(stream)
    }

    /// One of the app's requests, answered as the local socket answers
    /// it. `user_verified`: the device verified its user for this call
    /// (a Speaker-level request needs it). `timeout` covers connecting
    /// and the daemon's work.
    pub async fn app_call(
        &self,
        request: &crate::ipc::Request,
        user_verified: bool,
        timeout: Duration,
    ) -> anyhow::Result<crate::ipc::Reply> {
        let call = Call::App {
            request: Box::new(request.clone()),
            user_verified,
        };
        match self.call(call, false, timeout.max(HANDSHAKE)).await?.1 {
            Reply::App { reply } => Ok(reply),
            _ => bail!("unexpected remote reply"),
        }
    }

    /// Open one of the app's streams; its lines follow on the connection.
    pub async fn app_stream(&self, stream: AppStream) -> anyhow::Result<RemoteStream> {
        let (stream, reply) = self.call(stream.call(false), false, HANDSHAKE).await?;
        ensure!(matches!(reply, Reply::Stream), "unexpected remote reply");
        Ok(stream)
    }

    /// [`Self::app_stream_kept_alive`], with its long lines packed (protocol
    /// v9) when the machine speaks it: read each with [`unpack_line`] when
    /// the mode says [`StreamMode::Packed`]. A machine from before closes
    /// the packed call unanswered and is asked as before.
    pub async fn app_stream_packed(
        &self,
        stream: AppStream,
    ) -> anyhow::Result<(RemoteStream, StreamMode)> {
        let started = tokio::time::Instant::now();
        let kind = stream.kind();
        let opened = self.open_stream_packed(stream).await;
        let open_ms = telemetry::ms(started.elapsed());
        match &opened {
            Ok((_, mode)) if started.elapsed() > telemetry::SLOW => {
                tracing::warn!(target: telemetry::TARGET, kind, via_node = false, open_ms, mode = ?mode, "stream_open");
            }
            Ok((_, mode)) => {
                tracing::debug!(target: telemetry::TARGET, kind, via_node = false, open_ms, mode = ?mode, "stream_open");
            }
            Err(error) => {
                tracing::warn!(target: telemetry::TARGET, kind, via_node = false, open_ms, error = %format!("{error:#}"), "stream_open");
            }
        }
        opened
    }

    async fn open_stream_packed(
        &self,
        stream: AppStream,
    ) -> anyhow::Result<(RemoteStream, StreamMode)> {
        if !self.legacy() && !self.before_pack_app() {
            match self.call(stream.clone().call(true), false, HANDSHAKE).await {
                Ok((opened, Reply::Stream)) => {
                    self.proved(true);
                    return Ok((opened, StreamMode::Packed));
                }
                Ok(_) => bail!("unexpected remote reply"),
                Err(error) if error.is::<Closed>() && self.proven(true) => {
                    return Err(self.transient("v9"));
                }
                Err(error) if error.is::<Closed>() => self.mark_before_pack_app(),
                Err(error) => return Err(error),
            }
        }
        let (opened, kept_alive) = self.app_stream_kept_alive(stream).await?;
        let mode = if kept_alive {
            StreamMode::KeptAlive
        } else {
            StreamMode::Plain
        };
        Ok((opened, mode))
    }

    /// [`Self::app_stream`] with the keepalive of protocol v6 when the
    /// machine speaks it: a blank line every [`KEEPALIVE`] while the stream
    /// is quiet, so a reader can call it dead after [`SILENCE_LIMIT`] of
    /// silence. The flag says whether it does.
    pub async fn app_stream_kept_alive(
        &self,
        stream: AppStream,
    ) -> anyhow::Result<(RemoteStream, bool)> {
        if !self.legacy() {
            match self
                .call_at(stream.clone().call(false), SESSION, false, HANDSHAKE)
                .await
            {
                Ok((opened, Reply::Stream)) => {
                    self.proved(false);
                    return Ok((opened, true));
                }
                Ok(_) => bail!("unexpected remote reply"),
                Err(error) if error.is::<Closed>() && self.proven(false) => {
                    return Err(self.transient("v6"));
                }
                Err(error) if error.is::<Closed>() => self.mark_legacy(),
                Err(error) => return Err(error),
            }
        }
        Ok((self.app_stream(stream).await?, false))
    }

    /// Open a transfer `call` (v10): the connection its bytes go on (a
    /// drop's) or come on (a read's), with the machine's first reply.
    async fn open_transfer(&self, call: Call) -> anyhow::Result<(RemoteStream, Reply)> {
        match self.call(call, false, TRANSFER_HANDSHAKE).await {
            Ok((_, Reply::App { reply })) if !reply.ok => Err(Refused(
                reply
                    .error
                    .map_or_else(|| "the machine refused".to_owned(), |error| error.message),
            )
            .into()),
            Ok(opened) => Ok(opened),
            Err(error) if error.is::<Closed>() => Err(Refused(
                "this machine's Senate is too old to transfer files; update it".into(),
            )
            .into()),
            Err(error) => Err(error),
        }
    }

    /// Open a drop for a session on this machine (or one of its compute
    /// nodes): `head.wire_size` bytes go on the returned connection, then
    /// [`Self::finish_upload`]. `from_terminal`: a path pasted into a
    /// terminal, which the `attach` grant allows too.
    pub async fn session_drop_open(
        &self,
        head: crate::transfer::DropHead,
        from_terminal: bool,
    ) -> anyhow::Result<RemoteStream> {
        let call = Call::SessionDrop {
            session_id: head.session_id,
            name: head.name,
            kind: head.kind,
            wire_size: head.wire_size,
            gzip: head.gzip,
            from_terminal,
        };
        match self.open_transfer(call).await? {
            (stream, Reply::Stream) => Ok(stream),
            _ => bail!("unexpected remote reply"),
        }
    }

    /// On a compute node: open a drop for a session its control plane (or
    /// a sibling node) runs, for the node's person.
    pub(crate) async fn node_session_drop_open(
        &self,
        head: crate::transfer::DropHead,
    ) -> anyhow::Result<RemoteStream> {
        let call = Call::NodeSessionDrop {
            session_id: head.session_id,
            name: head.name,
            kind: head.kind,
            wire_size: head.wire_size,
            gzip: head.gzip,
            caller_is_agent: false,
        };
        match self.open_transfer(call).await? {
            (stream, Reply::Stream) => Ok(stream),
            _ => bail!("unexpected remote reply"),
        }
    }

    /// On a compute node: the terminal of a session its control plane (or
    /// a sibling node) runs, for the node's person: writable when
    /// `attach`, else a watch. `user_verified`: the person was verified on
    /// this node.
    pub(crate) async fn node_terminal(
        &self,
        session_id: String,
        attach: bool,
        report_views: bool,
        user_verified: bool,
    ) -> anyhow::Result<RemoteStream> {
        self.node_terminal_as(session_id, (attach, report_views), user_verified, false)
            .await
    }

    pub(crate) async fn node_terminal_as(
        &self,
        session_id: String,
        (attach, report_views): (bool, bool),
        user_verified: bool,
        caller_is_agent: bool,
    ) -> anyhow::Result<RemoteStream> {
        let call = Call::NodeTerminal {
            session_id,
            attach,
            report_views,
            user_verified,
            caller_is_agent,
        };
        // Through the control plane to a sibling node, which may ask its
        // own person first.
        let timeout = if attach {
            ATTACH_HANDSHAKE + Duration::from_secs(10)
        } else {
            TRANSFER_HANDSHAKE
        };
        match self.call(call, false, timeout).await {
            Ok((stream, Reply::Stream)) => Ok(stream),
            Ok(_) => bail!("unexpected remote reply"),
            Err(error) if error.is::<Closed>() => Err(Refused(
                "the control plane's Senate is too old to relay terminals; update it".into(),
            )
            .into()),
            Err(error) => Err(error),
        }
    }

    /// [`Self::node_session_drop_open`] as one of the node's agents, which
    /// the control plane refuses.
    #[cfg(all(test, unix))]
    pub(crate) async fn node_session_drop_as_agent_for_test(
        &self,
        head: crate::transfer::DropHead,
    ) -> anyhow::Result<RemoteStream> {
        let call = Call::NodeSessionDrop {
            session_id: head.session_id,
            name: head.name,
            kind: head.kind,
            wire_size: head.wire_size,
            gzip: head.gzip,
            caller_is_agent: true,
        };
        Ok(self.open_transfer(call).await?.0)
    }

    /// The machine's last word on a drop whose bytes were sent: the
    /// daemon's reply, the staged path or why not.
    pub async fn finish_upload(stream: &mut RemoteStream) -> anyhow::Result<crate::ipc::Reply> {
        let reply = tokio::time::timeout(
            crate::ipc::SESSION_DROP_SETTLE,
            read_message::<Reply, _>(stream, MAX_REPLY),
        )
        .await
        .context("the machine did not answer the upload in time")??;
        match reply {
            Reply::App { reply } => Ok(reply),
            Reply::Refused { message } => Err(refused(&message).into()),
            _ => bail!("unexpected remote reply"),
        }
    }

    /// Drop `prepared` (a file or a folder made ready on this device) for
    /// session `session_id`: its bytes streamed, `progress` told the bytes
    /// sent of the total. The staged path on the machine that runs it.
    pub async fn session_drop_stream(
        &self,
        session_id: String,
        prepared: crate::transfer::Prepared,
        from_terminal: bool,
        progress: impl FnMut(u64, u64),
    ) -> anyhow::Result<String> {
        let mut stream = self
            .session_drop_open(prepared.head(session_id), from_terminal)
            .await?;
        crate::transfer::send_prepared(stream.get_mut(), prepared, progress).await?;
        Self::staged(Self::finish_upload(&mut stream).await?)
    }

    /// Drop one file's `bytes` as `name` for session `session_id`, gzipped
    /// when that is shorter.
    pub async fn session_drop_bytes(
        &self,
        session_id: String,
        name: String,
        bytes: &[u8],
        from_terminal: bool,
        mut progress: impl FnMut(u64, u64),
    ) -> anyhow::Result<String> {
        let (body, gzip) = crate::transfer::pack_bytes(bytes);
        let head = crate::transfer::DropHead {
            session_id,
            name,
            kind: crate::transfer::DropKind::File,
            wire_size: body.len() as u64,
            gzip,
        };
        let mut stream = self.session_drop_open(head, from_terminal).await?;
        let (total, wire) = (bytes.len() as u64, body.len() as u64);
        crate::transfer::copy_exact(&mut &body[..], stream.get_mut(), wire, |sent| {
            progress(sent * total / wire.max(1), total)
        })
        .await?;
        Self::staged(Self::finish_upload(&mut stream).await?)
    }

    fn staged(reply: crate::ipc::Reply) -> anyhow::Result<String> {
        match (reply.ok, reply.result, reply.error) {
            (true, Some(serde_json::Value::String(path)), _) => Ok(path),
            (false, _, Some(error)) => Err(Refused(error.message).into()),
            _ => bail!("unexpected remote reply"),
        }
    }

    fn file_head(
        opened: (RemoteStream, Reply),
    ) -> anyhow::Result<(crate::transfer::FileHead, RemoteStream)> {
        match opened {
            (stream, Reply::App { reply }) if reply.ok => {
                let head = serde_json::from_value(reply.result.unwrap_or_default())?;
                Ok((head, stream))
            }
            _ => bail!("unexpected remote reply"),
        }
    }

    /// Read `path` of session `session_id` (one of its drops, or a file in
    /// its workspace) on this machine or one of its compute nodes: its head
    /// and the connection its bytes follow on. Refused before any byte when
    /// it is larger than `max_bytes`; `gzip`: it may come gzipped.
    pub async fn session_file_read(
        &self,
        session_id: String,
        path: String,
        max_bytes: Option<u64>,
        gzip: bool,
    ) -> anyhow::Result<(crate::transfer::FileHead, RemoteStream)> {
        let call = Call::SessionFileRead {
            session_id,
            path,
            max_bytes,
            gzip,
        };
        Self::file_head(self.open_transfer(call).await?)
    }

    /// On a compute node: [`Self::session_file_read`] for a session its
    /// control plane (or a sibling node) runs, for the node's person.
    pub(crate) async fn node_session_file_read(
        &self,
        session_id: String,
        path: String,
        max_bytes: Option<u64>,
        gzip: bool,
    ) -> anyhow::Result<(crate::transfer::FileHead, RemoteStream)> {
        let call = Call::NodeSessionFileRead {
            session_id,
            path,
            max_bytes,
            gzip,
            caller_is_agent: false,
        };
        Self::file_head(self.open_transfer(call).await?)
    }

    /// Open the app's multiplexed session ([`session`]), packed (protocol
    /// v9) when the machine speaks it: the flag says whether it is. A
    /// machine from before v9 closes the packed call unanswered and gets a
    /// v6 session; one from before v6 closes that too ([`Closed`]).
    async fn open_session(&self) -> anyhow::Result<(RemoteStream, bool)> {
        if !self.before_pack_app() {
            match self
                .call(Call::AppSession { gzip: true }, false, HANDSHAKE)
                .await
            {
                Ok((stream, Reply::Stream)) => {
                    self.proved(true);
                    return Ok((stream, true));
                }
                Ok(_) => bail!("unexpected remote reply"),
                Err(error) if error.is::<Closed>() && self.proven(true) => {
                    return Err(self.transient("v9"));
                }
                Err(error) if error.is::<Closed>() => self.mark_before_pack_app(),
                Err(error) => return Err(error),
            }
        }
        let (stream, reply) = match self
            .call(Call::AppSession { gzip: false }, false, HANDSHAKE)
            .await
        {
            Err(error) if error.is::<Closed>() && self.proven(false) => {
                return Err(self.transient("v6"));
            }
            opened => opened?,
        };
        ensure!(matches!(reply, Reply::Stream), "unexpected remote reply");
        self.proved(false);
        Ok((stream, false))
    }

    /// Enroll this client's key with an offer's secret. `own` is its
    /// certificate; `compare` shows the comparison code while the
    /// machine's administrator confirms it.
    async fn enroll(
        &self,
        secret: &str,
        own: &str,
        device: Name,
        compare: impl FnOnce(&str, &Device) + Send,
    ) -> anyhow::Result<Device> {
        let (mut stream, reply) = self
            .call(
                Call::Enroll {
                    secret: secret.to_owned(),
                    name: device.clone(),
                },
                true,
                HANDSHAKE,
            )
            .await?;
        let Reply::Compare {
            device: proposed,
            proof,
        } = reply
        else {
            bail!("unexpected pairing reply")
        };
        let own = fingerprint(&URL_SAFE_NO_PAD.decode(own)?.into())?;
        let host = fingerprint(&URL_SAFE_NO_PAD.decode(&self.host)?.into())?;
        verify_enrollment_identity(&proposed, &own, &device)?;
        let context = comparison_context(secret, self.at, &host, &proposed)?;
        let expected = binding(stream.get_ref().get_ref().1.export_keying_material(
            [0; 32],
            b"EXPORTER-Senate-Pair-v4",
            Some(&context),
        )?);
        verify_enrollment_proof(&proposed, &proof, &expected, now())?;
        compare(
            &authority::grouped(&authority::comparison(&host, &proposed)?),
            &proposed,
        );
        let reply =
            tokio::time::timeout(OFFER_TTL, read_message::<Reply, _>(&mut stream, MAX_REPLY))
                .await
                .context("pairing expired")??;
        let Reply::Enrolled { device } = reply else {
            bail!("pairing was declined or expired")
        };
        ensure!(
            device == proposed && !device.expired(now()),
            "the enrollment grant does not match this device and connection"
        );
        // Before committing the local machine, verify that the enrolled
        // key can actually authenticate on the operational endpoint.
        self.list()
            .await
            .context("the paired endpoint did not accept the enrolled key")?;
        Ok(device)
    }

    pub async fn pair(
        paths: &Paths,
        machine_name: &Name,
        device: Name,
        code: &str,
    ) -> anyhow::Result<Device> {
        let offer = offer_code(code)?;
        let isolated_test = test_root(paths)?.is_some();
        ensure!(
            !isolated_test || offer.at.ip().is_loopback(),
            "remote test pairing must stay on loopback"
        );
        paths.ensure_home()?;
        let dir = state_dir(paths);
        create_private_dir(&dir)?;
        create_private_dir(&dir.join("machines"))?;
        let path = dir.join("machines").join(format!("{machine_name}.json"));
        ensure!(!path.exists(), "machine name already paired");
        let machine = Machine {
            at: offer.at,
            host: offer.host,
            identity: Identity::create(&dir, isolated_test)?,
        };
        let result = async {
            let client = Client {
                at: machine.at,
                host: machine.host.clone(),
                config: tls::client(&dir, &machine)?,
                legacy: Arc::default(),
                before_sleep: Arc::default(),
                before_node: Arc::default(),
                before_pack_app: Arc::default(),
                fallbacks: Arc::default(),
                reached: Arc::default(),
                hint: None,
                proven: Arc::default(),
                stats: Arc::default(),
                node_mux: Arc::default(),
            };
            let own = machine.identity.cert.clone();
            let device = client
                .enroll(&offer.secret, &own, device, |code, proposed| {
                    let expiry = proposed.expiry_text();
                    println!("Comparison code {code}. Confirm it on the target machine.");
                    println!(
                        "Candidate {} · key {} · {} · expires {expiry}",
                        proposed.name,
                        &proposed.id[..16],
                        proposed.scopes.describe(),
                    );
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                })
                .await?;
            save_new(&path, &machine)?;
            Ok(device)
        }
        .await;
        if result.is_err() {
            machine.identity.remove(&dir);
        }
        result
    }
}

impl Service {
    pub(crate) async fn serve(
        self: Arc<Self>,
        listener: TcpListener,
        front: Arc<crate::daemon::Front>,
        mut shutdown: watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        let ordinary = tls::server(&self, false)?;
        let pairing = tls::server(&self, true)?;
        let limits = Arc::new(limits::Limits::default());
        let mut backoff = limits::AcceptBackoff::default();
        let mut connections = tokio::task::JoinSet::new();
        let mut authority_refresh = tokio::time::interval(Duration::from_millis(250));
        authority_refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut listener = Some(listener);
        let advertise = || bonjour::advertise(self.at, &self.policy.listener.host_pin);
        let mut _advertised = advertise();
        loop {
            tokio::select! {
                biased;
                _ = shutdown.changed() => break,
                _ = authority_refresh.tick(), if !self.fixed_authority => match self.refresh_authority() {
                    Ok(()) if listener.is_none() => {
                        match TcpListener::bind(self.at).await {
                            Ok(bound) => {
                                listener = Some(bound);
                                _advertised = advertise();
                                tracing::info!("remote administrator policy recovered; listening again");
                            }
                            Err(_) => self.deactivate(),
                        }
                    }
                    Ok(()) => {}
                    Err(error) => {
                        self.deactivate();
                        _advertised = None;
                        if listener.take().is_some() {
                            tracing::warn!(%error, "remote listener paused; retrying administrator policy");
                            connections.shutdown().await;
                        }
                    }
                },
                _ = connections.join_next(), if !connections.is_empty() => {}
                _ = tokio::time::sleep_until(backoff.until()), if backoff.until() > tokio::time::Instant::now() => {}
                incoming = accept_remote(listener.as_ref()), if backoff.until() <= tokio::time::Instant::now() => {
                    let Some((socket, peer)) = backoff.accepted(incoming) else { continue };
                    let active_offer = locked(&self.state).offer.as_ref()
                        .is_some_and(|offer| offer.active() && offer.candidate.is_none());
                    let Some(admission) = limits.handshake(peer.ip(), active_offer) else { continue };
                    let limits = limits.clone();
                    let service = self.clone();
                    let front = front.clone();
                    let ordinary = ordinary.clone();
                    let pairing = pairing.clone();
                    connections.spawn(async move {
                        if service.connection((socket, peer), &front, (ordinary, pairing), (&limits, admission)).await.is_err() {
                            tracing::debug!("remote connection rejected or ended with a transport error");
                        }
                    });
                }
            }
        }
        connections.shutdown().await;
        Ok(())
    }

    async fn connection(
        &self,
        (socket, peer): (TcpStream, SocketAddr),
        front: &Arc<crate::daemon::Front>,
        (ordinary, enrollment): (Arc<rustls::ServerConfig>, Arc<rustls::ServerConfig>),
        (limits, admission): (&limits::Limits, limits::Handshake),
    ) -> anyhow::Result<()> {
        socket.set_nodelay(true)?;
        let pairing_only = admission.pairing_only();
        let timeout = if pairing_only {
            Duration::from_secs(1)
        } else {
            HANDSHAKE
        };
        let (pairing, mut wire, id, request) = tokio::time::timeout(timeout, async {
            let hello =
                tokio_rustls::LazyConfigAcceptor::new(rustls::server::Acceptor::default(), socket)
                    .await?;
            let pairing = tls::enrollment_name(hello.client_hello().server_name())?;
            ensure!(!pairing_only || pairing, "reserved for enrollment");
            let transport = hello
                .into_stream(if pairing { enrollment } else { ordinary })
                .await;
            if !pairing && transport.is_err() {
                self.audit.rejected(peer);
            }
            let transport = transport?;
            let cert = transport
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|certs| certs.first())
                .context("missing device certificate")?;
            let id = fingerprint(cert)?;
            let mut wire = Pipe::new(transport);
            let limit = if pairing {
                MAX_REQUEST
            } else {
                MAX_APP_REQUEST
            };
            let request = read_message::<Envelope, _>(&mut wire, limit).await?;
            ensure!(
                request.supported()
                    && request.version <= self.speaks.load(std::sync::atomic::Ordering::Relaxed),
                "unknown remote protocol version"
            );
            Ok::<_, anyhow::Error>((pairing, wire, id, request))
        })
        .await
        .context("remote handshake timed out")??;
        let Envelope {
            version,
            call: request,
        } = request;
        if pairing {
            let Call::Enroll { secret, name } = request else {
                bail!("enrollment connection only")
            };
            match self.enroll(id, &secret, name, peer, wire.get_ref().get_ref().1) {
                Ok(PendingEnrollment {
                    reply,
                    deadline,
                    accepted,
                }) => {
                    drop(admission);
                    tokio::time::timeout(HANDSHAKE, send(&mut wire, &reply)).await??;
                    tokio::select! {
                        _ = offer_expired(deadline) => {}
                        _ = wire.read_u8() => {}
                        device = accepted => {
                            if let Ok(device) = device {
                                tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Enrolled { device })).await??;
                            }
                        }
                    }
                }
                Err(error) => {
                    tokio::time::timeout(
                        HANDSHAKE,
                        send(
                            &mut wire,
                            &Reply::Refused {
                                message: error.to_string(),
                            },
                        ),
                    )
                    .await??;
                }
            }
            return Ok(());
        }
        let changes = self.changes.subscribe();
        let device = self.device(&id).context("device expired or revoked")?;
        let slot = match request {
            Call::NodeSession {} | Call::NodeStream { .. } => limits.node(id.clone()),
            Call::NodeApi {}
            | Call::NodeApiPool { .. }
            | Call::NodeApiMux { .. }
            | Call::NodeRequest { .. }
            | Call::NodeSessionDrop { .. }
            | Call::NodeSessionFileRead { .. }
            | Call::NodeTerminal { .. } => limits.node_api(id.clone()),
            _ => limits.device(id.clone()),
        };
        // A device past its budget is told so: a close would read as a
        // machine from before the call's protocol.
        let Some(_slot) = slot else {
            tracing::warn!(
                target: telemetry::TARGET,
                device = %device.name,
                %peer,
                "remote request budget exhausted; refused"
            );
            let message = "too many concurrent connections from this device".to_owned();
            let _ =
                tokio::time::timeout(REFUSAL_WRITE, send(&mut wire, &Reply::Refused { message }))
                    .await;
            bail!("remote request budget exhausted");
        };
        drop(admission);
        self.audit.record(&device, "connect", Some(peer), None);
        tokio::select! {
            biased;
            _ = self.revoked(&device, changes) => {},
            result = self.action(wire, front, &device, peer, (version, request)) => {
                self.audit.record(&device, "disconnect", Some(peer), None);
                return result;
            },
        }
        self.audit.record(&device, "disconnect", Some(peer), None);
        Ok(())
    }

    async fn action(
        &self,
        mut wire: Pipe<tokio_rustls::server::TlsStream<TcpStream>>,
        front: &Arc<crate::daemon::Front>,
        device: &Device,
        peer: SocketAddr,
        (version, request): (u8, Call),
    ) -> anyhow::Result<()> {
        async fn reply(wire: &mut (impl AsyncWrite + Unpin), value: Reply) -> anyhow::Result<()> {
            tokio::time::timeout(HANDSHAKE, send(wire, &value)).await?
        }

        // A v6 client reads the blank keepalive lines of a long stream.
        let keepalive = version >= SESSION;
        let stream = match request {
            Call::List { attention: watch } => {
                self.audit.record(device, "list", Some(peer), None);
                // A reader from before version 7 refuses a row's machine.
                let mut rows = front
                    .remote_sessions(watch, watch && device.scopes.watch, version >= NODE)
                    .await?;
                if version < SLEEP_LIST {
                    for row in &mut rows {
                        if row.hibernation.take().is_some() {
                            row.paused = !row.running;
                        }
                    }
                }
                return reply(&mut wire, Reply::Rows { rows }).await;
            }
            Call::Watch {
                session,
                report_views,
            } => (device.scopes.watch, false, session, report_views, false),
            Call::Attach {
                session,
                user_verified,
            } => (
                device.scopes.attach,
                true,
                session,
                false,
                verified_on_device(&device.scopes, user_verified),
            ),
            Call::Enroll { .. } => bail!("enrollment endpoint required"),
            Call::App {
                request,
                user_verified,
            } => {
                let kind = app::kind(&request);
                let answer = match app::admit(&request, &device.scopes, user_verified) {
                    Ok(scope) => {
                        let answer = front.remote_app_call(*request, user_verified).await;
                        let outcome = if answer.ok { "ok" } else { "failed" };
                        self.audit.app_call(
                            device,
                            peer,
                            &kind,
                            scope.as_str(),
                            user_verified,
                            outcome,
                        );
                        Reply::App { reply: answer }
                    }
                    Err(refusal) => {
                        self.audit.app_call(
                            device,
                            peer,
                            &kind,
                            refusal.scope(),
                            user_verified,
                            refusal.outcome(),
                        );
                        Reply::Refused {
                            message: refusal.message(),
                        }
                    }
                };
                return reply(&mut wire, answer).await;
            }
            Call::AppWatch { gzip } => {
                let framing = (keepalive, gzip);
                return self
                    .app_stream(wire, front, device, peer, (AppStream::Watch, framing))
                    .await;
            }
            Call::TimelineWatch {
                session_id,
                after,
                gzip,
            } => {
                let stream = AppStream::Timeline { session_id, after };
                return self
                    .app_stream(wire, front, device, peer, (stream, (keepalive, gzip)))
                    .await;
            }
            Call::ActivityWatch {
                committees,
                after,
                gzip,
            } => {
                let stream = AppStream::Activity { committees, after };
                return self
                    .app_stream(wire, front, device, peer, (stream, (keepalive, gzip)))
                    .await;
            }
            Call::AppSession { gzip } => {
                return self.app_session(wire, front, device, peer, gzip).await;
            }
            Call::NodeSession {} => return self.node_session(wire, front, device, peer).await,
            Call::NodeStream { stream_id } => {
                return self
                    .node_stream(wire, front, device, peer, &stream_id)
                    .await;
            }
            Call::NodeApi {} => return self.node_api(wire, front, device, peer, None).await,
            Call::NodeApiPool { gzip } => {
                return self.node_api(wire, front, device, peer, Some(gzip)).await;
            }
            Call::NodeApiMux { gzip } => {
                return self.node_api_mux(wire, front, device, peer, gzip).await;
            }
            Call::SessionDrop {
                session_id,
                name,
                kind,
                wire_size,
                gzip,
                from_terminal,
            } => {
                let scope = if device.scopes.app_control {
                    Ok("control")
                } else if from_terminal && device.scopes.attach {
                    Ok("attach")
                } else {
                    Err(("control", "device has no app_control grant"))
                };
                let head = crate::transfer::DropHead {
                    session_id,
                    name,
                    kind,
                    wire_size,
                    gzip,
                };
                let routes = crate::daemon::session_drop::Routes::ANY;
                return self
                    .session_drop(wire, front, (device, peer), head, (scope, routes))
                    .await;
            }
            Call::NodeSessionDrop {
                session_id,
                name,
                kind,
                wire_size,
                gzip,
                caller_is_agent,
            } => {
                let scope = match (device.scopes.node, caller_is_agent) {
                    (true, false) => Ok("node"),
                    (true, true) => Err(("node", "only a person may add attachments")),
                    (false, _) => Err(("node", "device has no node grant")),
                };
                let head = crate::transfer::DropHead {
                    session_id,
                    name,
                    kind,
                    wire_size,
                    gzip,
                };
                let routes = crate::daemon::session_drop::Routes::FROM_NODE;
                return self
                    .session_drop(wire, front, (device, peer), head, (scope, routes))
                    .await;
            }
            Call::SessionFileRead {
                session_id,
                path,
                max_bytes,
                gzip,
            } => {
                let scope = if device.scopes.app_read {
                    Ok("read")
                } else {
                    Err(("read", "device has no app_read grant"))
                };
                let read = (session_id, path, max_bytes, gzip);
                let routes = crate::daemon::session_drop::Routes::ANY;
                return self
                    .session_file_read(wire, front, (device, peer), read, (scope, routes))
                    .await;
            }
            Call::NodeSessionFileRead {
                session_id,
                path,
                max_bytes,
                gzip,
                caller_is_agent,
            } => {
                let scope = match (device.scopes.node, caller_is_agent) {
                    (true, false) => Ok("node"),
                    (true, true) => Err(("node", "only a person may read a session's files")),
                    (false, _) => Err(("node", "device has no node grant")),
                };
                let read = (session_id, path, max_bytes, gzip);
                let routes = crate::daemon::session_drop::Routes::FROM_NODE;
                return self
                    .session_file_read(wire, front, (device, peer), read, (scope, routes))
                    .await;
            }
            Call::NodeTerminal {
                session_id,
                attach,
                report_views,
                user_verified,
                caller_is_agent,
            } => {
                let open = (session_id, attach, report_views);
                return self
                    .node_terminal(
                        wire,
                        front,
                        (device, peer),
                        open,
                        (user_verified, caller_is_agent),
                    )
                    .await;
            }
            Call::NodeRequest {
                request,
                user_verified,
                caller_is_agent,
            } => {
                let answer = self
                    .node_request(
                        front,
                        (device, peer),
                        *request,
                        (user_verified, caller_is_agent),
                    )
                    .await;
                return reply(&mut wire, answer).await;
            }
        };
        let (allowed, attach, session, report_views, device_verified) = stream;
        let action = if attach { "attach" } else { "watch" };
        if !allowed {
            self.audit.record(
                device,
                if attach {
                    "attach_denied"
                } else {
                    "watch_denied"
                },
                Some(peer),
                None,
            );
            return reply(
                &mut wire,
                Reply::Refused {
                    message: format!("device has no {action} grant"),
                },
            )
            .await;
        }
        if let Some(node) = front.node_of_session(&session) {
            let target = if attach {
                node::NodeStreamTarget::Attach {
                    session: session.clone(),
                    user_verified: device_verified,
                }
            } else {
                node::NodeStreamTarget::Watch {
                    session: session.clone(),
                    report_views,
                }
            };
            let mut stream = match front.machines().open_node_stream(&node, target).await {
                Ok(stream) => stream,
                Err(message) => {
                    self.audit.record(
                        device,
                        if attach {
                            "attach_unavailable"
                        } else {
                            "watch_unavailable"
                        },
                        Some(peer),
                        None,
                    );
                    return reply(&mut wire, Reply::Refused { message }).await;
                }
            };
            let granted = if device_verified {
                "attach_device_verified"
            } else {
                action
            };
            self.audit
                .record(device, granted, Some(peer), Some(&session));
            self.audit_node_act(&node, action, "person", device_verified, "ok");
            reply(&mut wire, Reply::Stream).await?;
            // The node filters what reaches its terminal, as for a device
            // of its own; here the bytes only pass.
            let _ = tokio::io::copy_bidirectional(&mut wire, &mut stream).await;
            return Ok(());
        }
        let timeout = if attach { ATTACH_HANDSHAKE } else { HANDSHAKE };
        let host = match tokio::time::timeout(
            timeout,
            front.remote_terminal(&session, attach, &device.name, device_verified),
        )
        .await
        {
            Ok(Ok(host)) => host,
            refused => {
                let message = match refused {
                    Ok(Err(error)) => error.to_string(),
                    _ => "The terminal access request timed out".into(),
                };
                self.audit.record(
                    device,
                    if attach {
                        "attach_unavailable"
                    } else {
                        "watch_unavailable"
                    },
                    Some(peer),
                    None,
                );
                return reply(&mut wire, Reply::Refused { message }).await;
            }
        };
        // Writable access confirmed on the device itself, every one kept.
        let granted = if device_verified {
            "attach_device_verified"
        } else {
            action
        };
        self.audit
            .record(device, granted, Some(peer), Some(&session));
        reply(&mut wire, Reply::Stream).await?;
        terminal::relay(wire, host, attach, report_views).await
    }

    /// One of the app's streams, for a device with the app's read grant:
    /// with keepalive lines (v6) and its long lines packed (`gzip`, v9)
    /// when the call asked for them.
    async fn app_stream(
        &self,
        mut wire: Pipe<tokio_rustls::server::TlsStream<TcpStream>>,
        front: &Arc<crate::daemon::Front>,
        device: &Device,
        peer: SocketAddr,
        (stream, (keepalive, gzip)): (AppStream, (bool, bool)),
    ) -> anyhow::Result<()> {
        let kind = match stream {
            AppStream::Watch => "app_watch",
            AppStream::Timeline { .. } => "timeline_watch",
            AppStream::Activity { .. } => "activity_watch",
        };
        let read = app::AppScope::Read;
        // A compute node reads its control plane's sessions' timelines for
        // its own person, as `node_request` lists them.
        let node_reads = device.scopes.node && matches!(stream, AppStream::Timeline { .. });
        if !read.granted(&device.scopes) && !node_reads {
            let refusal = app::Refusal::NoGrant(read);
            self.audit
                .app_call(device, peer, kind, read.as_str(), false, refusal.outcome());
            let message = refusal.message();
            return tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Refused { message }))
                .await?;
        }
        self.audit
            .app_call(device, peer, kind, read.as_str(), false, "ok");
        tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Stream)).await??;
        let (reader, writer) = tokio::io::split(wire);
        // A packed call is a v9 one, which keeps its stream alive too.
        if !keepalive && !gzip {
            front
                .remote_app_stream(stream, BufReader::new(reader), writer)
                .await;
            return Ok(());
        }
        // The daemon writes its lines into a pipe; the relay passes them
        // on whole (packed when asked), with a blank line between them
        // while it is quiet.
        let (lines, relayed) = tokio::io::duplex(64 * 1024);
        let relay = session::relay(relayed, writer, KEEPALIVE, gzip);
        tokio::pin!(relay);
        tokio::select! {
            () = front.remote_app_stream(stream, BufReader::new(reader), lines) => {
                // What the daemon wrote last (a refusal) still goes out.
                let _ = relay.await;
            }
            _ = &mut relay => {}
        }
        Ok(())
    }

    /// A compute node's tunnel ([`node`]): only for a device with the
    /// `node` grant. Lasts until the node goes or this machine ends it.
    async fn node_session(
        &self,
        mut wire: Pipe<tokio_rustls::server::TlsStream<TcpStream>>,
        front: &Arc<crate::daemon::Front>,
        device: &Device,
        peer: SocketAddr,
    ) -> anyhow::Result<()> {
        if !device.scopes.node {
            self.audit.record(device, "node_denied", Some(peer), None);
            let message = "device has no node grant".to_owned();
            return tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Refused { message }))
                .await?;
        }
        self.audit.record(device, "node_connect", Some(peer), None);
        tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Stream)).await??;
        let (reader, writer) = tokio::io::split(wire);
        front
            .machines()
            .serve_tunnel(
                &device.id,
                &device.name,
                reader,
                writer,
                (KEEPALIVE, SILENCE_LIMIT),
            )
            .await;
        self.audit
            .record(device, "node_disconnect", Some(peer), None);
        Ok(())
    }

    /// A compute node's reverse stream: only the stream this machine
    /// asked of that very device, once and in time; spliced to the client
    /// waiting for it.
    async fn node_stream(
        &self,
        mut wire: Pipe<tokio_rustls::server::TlsStream<TcpStream>>,
        front: &Arc<crate::daemon::Front>,
        device: &Device,
        peer: SocketAddr,
        stream_id: &str,
    ) -> anyhow::Result<()> {
        let claimed = device
            .scopes
            .node
            .then(|| front.machines().claim_stream(stream_id, &device.id))
            .flatten();
        let Some((mut end, ready)) = claimed else {
            self.audit
                .record(device, "node_stream_denied", Some(peer), None);
            let message = if device.scopes.node {
                "no such node stream (unknown, already opened or expired)"
            } else {
                "device has no node grant"
            }
            .to_owned();
            return tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Refused { message }))
                .await?;
        };
        tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Stream)).await??;
        let _ = ready.send(());
        let _ = tokio::io::copy_bidirectional(&mut wire, &mut end).await;
        Ok(())
    }

    /// One of a compute node's own requests ([`Call::NodeRequest`], or a
    /// call on its multiplexed connection): answered for a device with the
    /// `node` grant, every one audited.
    async fn node_request(
        &self,
        front: &Arc<crate::daemon::Front>,
        (device, peer): (&Device, SocketAddr),
        request: crate::ipc::Request,
        (user_verified, caller_is_agent): (bool, bool),
    ) -> Reply {
        if device.scopes.node {
            let kind = app::kind(&request);
            match front
                .node_up_call(&device.name, request, user_verified, caller_is_agent)
                .await
            {
                Ok(reply) => {
                    let outcome = if reply.ok { "ok" } else { "failed" };
                    self.audit
                        .app_call(device, peer, &kind, "node", user_verified, outcome);
                    Reply::App { reply }
                }
                Err(message) => {
                    self.audit
                        .app_call(device, peer, &kind, "node", user_verified, "refused");
                    Reply::Refused { message }
                }
            }
        } else {
            self.audit.record(device, "node_denied", Some(peer), None);
            Reply::Refused {
                message: "device has no node grant".into(),
            }
        }
    }

    /// A compute node's multiplexed connection ([`Call::NodeApiMux`]): its
    /// event streams and other Senate API requests sent on to this
    /// machine's Senate server as [`Self::node_api`] sends them, its own
    /// requests answered as [`Call::NodeRequest`] is; only for a device
    /// with the `node` grant.
    async fn node_api_mux(
        &self,
        mut wire: Pipe<tokio_rustls::server::TlsStream<TcpStream>>,
        front: &Arc<crate::daemon::Front>,
        device: &Device,
        peer: SocketAddr,
        gzip: bool,
    ) -> anyhow::Result<()> {
        if !device.scopes.node {
            self.audit.record(device, "node_denied", Some(peer), None);
            let message = "device has no node grant".to_owned();
            return tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Refused { message }))
                .await?;
        }
        tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Stream)).await??;
        tracing::info!(target: telemetry::TARGET, device = %device.name, %peer, gzip, "node mux connected");
        let served = node_api::serve_mux(
            wire,
            gzip,
            node_api::MuxTiming::default(),
            |request| front.node_api(request),
            |request, user_verified, caller_is_agent| {
                self.node_request(
                    front,
                    (device, peer),
                    request,
                    (user_verified, caller_is_agent),
                )
            },
        )
        .await;
        tracing::info!(target: telemetry::TARGET, device = %device.name, %peer, "node mux closed");
        served
    }

    /// One of a compute node's requests to this machine's Senate server
    /// ([`node_api`]), or (`pooled`: `Some(gzip)`) many one after another:
    /// only for a device with the `node` grant, and only the Senate API;
    /// sent as this machine's own, its credential never leaving it.
    async fn node_api(
        &self,
        mut wire: Pipe<tokio_rustls::server::TlsStream<TcpStream>>,
        front: &Arc<crate::daemon::Front>,
        device: &Device,
        peer: SocketAddr,
        pooled: Option<bool>,
    ) -> anyhow::Result<()> {
        if !device.scopes.node {
            self.audit.record(device, "node_denied", Some(peer), None);
            let message = "device has no node grant".to_owned();
            return tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Refused { message }))
                .await?;
        }
        tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Stream)).await??;
        match pooled {
            Some(gzip) => {
                node_api::serve_pooled(&mut wire, gzip, |request| front.node_api(request)).await
            }
            None => node_api::serve(&mut wire, |request| front.node_api(request)).await,
        }
    }

    /// A compute node's person's terminal of a session it does not run:
    /// this machine's own, or a sibling node's (never back down to the
    /// node that asked, nor up). Granted by `node`, for a person only; the
    /// node's word that its person was verified stands for this machine's
    /// own confirmation only as a paired device's would
    /// ([`verified_on_device`]). Every one audited.
    async fn node_terminal(
        &self,
        mut wire: Pipe<tokio_rustls::server::TlsStream<TcpStream>>,
        front: &Arc<crate::daemon::Front>,
        (device, peer): (&Device, SocketAddr),
        (session_id, attach, report_views): (String, bool, bool),
        (user_verified, caller_is_agent): (bool, bool),
    ) -> anyhow::Result<()> {
        let kind = if attach { "node_attach" } else { "node_watch" };
        let refusal = match (device.scopes.node, caller_is_agent) {
            (true, false) => None,
            (true, true) => Some("only a person may open another machine's terminal"),
            (false, _) => Some("device has no node grant"),
        };
        if let Some(message) = refusal {
            self.audit
                .app_call(device, peer, kind, "node", user_verified, "no_grant");
            let message = message.to_owned();
            return tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Refused { message }))
                .await?;
        }
        let device_verified = verified_on_device(&device.scopes, user_verified);
        let asker = crate::daemon::session_terminal::Asker {
            name: &device.name,
            verified: device_verified,
        };
        let opened = front
            .open_session_terminal(
                &session_id,
                (attach, report_views),
                asker,
                crate::daemon::session_drop::Routes::FROM_NODE,
            )
            .await;
        let terminal = match opened {
            Ok(terminal) => terminal,
            Err(error) => {
                self.audit
                    .app_call(device, peer, kind, "node", device_verified, "failed");
                let message = error.message;
                return tokio::time::timeout(
                    HANDSHAKE,
                    send(&mut wire, &Reply::Refused { message }),
                )
                .await?;
            }
        };
        self.audit
            .app_call(device, peer, kind, "node", device_verified, "ok");
        self.audit
            .record(device, kind, Some(peer), Some(&session_id));
        tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Stream)).await??;
        terminal.relay(wire).await
    }

    /// A drop for a session, admitted by `scope` (its grant, or why it is
    /// refused) and sent on by `routes`: every one audited.
    async fn session_drop(
        &self,
        mut wire: Pipe<tokio_rustls::server::TlsStream<TcpStream>>,
        front: &Arc<crate::daemon::Front>,
        (device, peer): (&Device, SocketAddr),
        head: crate::transfer::DropHead,
        (scope, routes): (
            Result<&'static str, (&'static str, &'static str)>,
            crate::daemon::session_drop::Routes,
        ),
    ) -> anyhow::Result<()> {
        let scope = match scope {
            Ok(scope) => scope,
            Err((scope, message)) => {
                self.audit
                    .app_call(device, peer, "session_drop", scope, false, "no_grant");
                let message = message.to_owned();
                return tokio::time::timeout(
                    HANDSHAKE,
                    send(&mut wire, &Reply::Refused { message }),
                )
                .await?;
            }
        };
        let upload = match front.admit_drop(head, routes).await {
            Ok(upload) => upload,
            Err(error) => {
                self.audit
                    .app_call(device, peer, "session_drop", scope, false, "failed");
                let reply = crate::ipc::Reply::err(error);
                return tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::App { reply }))
                    .await?;
            }
        };
        tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Stream)).await??;
        let outcome = upload.receive(&mut wire).await;
        let audited = if outcome.is_ok() { "ok" } else { "failed" };
        self.audit
            .app_call(device, peer, "session_drop", scope, false, audited);
        let reply = match outcome {
            Ok(path) => crate::ipc::Reply::ok(&path),
            Err(error) => crate::ipc::Reply::err(error),
        };
        tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::App { reply })).await?
    }

    /// A read of a session's file, admitted by `scope` and sent on by
    /// `routes`: every one audited.
    async fn session_file_read(
        &self,
        mut wire: Pipe<tokio_rustls::server::TlsStream<TcpStream>>,
        front: &Arc<crate::daemon::Front>,
        (device, peer): (&Device, SocketAddr),
        (session_id, path, max_bytes, gzip): (String, String, Option<u64>, bool),
        (scope, routes): (
            Result<&'static str, (&'static str, &'static str)>,
            crate::daemon::session_drop::Routes,
        ),
    ) -> anyhow::Result<()> {
        let kind = "session_file_read";
        let scope = match scope {
            Ok(scope) => scope,
            Err((scope, message)) => {
                self.audit
                    .app_call(device, peer, kind, scope, false, "no_grant");
                let message = message.to_owned();
                return tokio::time::timeout(
                    HANDSHAKE,
                    send(&mut wire, &Reply::Refused { message }),
                )
                .await?;
            }
        };
        let download = match front
            .admit_read(session_id, path, max_bytes, gzip, routes)
            .await
        {
            Ok(download) => download,
            Err(error) => {
                self.audit
                    .app_call(device, peer, kind, scope, false, "failed");
                let reply = crate::ipc::Reply::err(error);
                return tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::App { reply }))
                    .await?;
            }
        };
        self.audit.app_call(device, peer, kind, scope, false, "ok");
        let reply = crate::ipc::Reply::ok(download.head());
        tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::App { reply })).await??;
        download.send(&mut wire).await?;
        wire.get_mut().shutdown().await?;
        Ok(())
    }

    /// The app's multiplexed session: many requests on one connection,
    /// each admitted and audited as a single `app_call` is; its long
    /// frames packed both ways when `gzip` (v9).
    async fn app_session(
        &self,
        mut wire: Pipe<tokio_rustls::server::TlsStream<TcpStream>>,
        front: &Arc<crate::daemon::Front>,
        device: &Device,
        peer: SocketAddr,
        gzip: bool,
    ) -> anyhow::Result<()> {
        let scopes = &device.scopes;
        if !(scopes.app_read || scopes.app_control || scopes.app_speaker) {
            self.audit
                .app_call(device, peer, "app_session", "none", false, "no_grant");
            let message = "device has no app grant".to_owned();
            return tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Refused { message }))
                .await?;
        }
        self.audit.record(device, "app_session", Some(peer), None);
        tokio::time::timeout(HANDSHAKE, send(&mut wire, &Reply::Stream)).await??;
        let (reader, writer) = tokio::io::split(wire);
        session::serve(
            reader,
            writer,
            (KEEPALIVE, SILENCE_LIMIT, gzip),
            |request, user_verified| async move {
                let kind = app::kind(&request);
                match app::admit(&request, scopes, user_verified) {
                    Ok(scope) => {
                        let answer = front.remote_app_call(*request, user_verified).await;
                        let outcome = if answer.ok { "ok" } else { "failed" };
                        self.audit.app_call(
                            device,
                            peer,
                            &kind,
                            scope.as_str(),
                            user_verified,
                            outcome,
                        );
                        Ok(answer)
                    }
                    Err(refusal) => {
                        self.audit.app_call(
                            device,
                            peer,
                            &kind,
                            refusal.scope(),
                            user_verified,
                            refusal.outcome(),
                        );
                        Err(refusal.message())
                    }
                }
            },
        )
        .await;
        Ok(())
    }
}

/// A paired device's terminal stream, relayed to `host` (the input frames
/// remote attach supports, and nothing else, reach it).
pub(crate) async fn terminal_relay(
    wire: impl AsyncRead + AsyncWrite + Unpin,
    host: crate::local::Stream,
    attach: bool,
    report_views: bool,
) -> anyhow::Result<()> {
    terminal::relay(wire, host, attach, report_views).await
}

/// A request's `op`, for an audit.
pub(crate) fn app_kind(request: &crate::ipc::Request) -> String {
    app::kind(request)
}

#[cfg_attr(not(test), allow(dead_code))]
/// Whether `request` is a Speaker-level act, which needs the person's own
/// verification (Face ID or Touch ID) when it comes from afar.
pub(crate) fn app_requires_verification(request: &crate::ipc::Request) -> bool {
    app::required_scope(request) == Some(app::AppScope::Speaker)
}

/// Whether an attach is confirmed on the device itself: it verified its
/// user (Face ID / Touch ID) and holds the grants that make that word
/// count, writable terminal access and the Speaker's. Without them the
/// hosting Mac asks its own person, as before.
fn verified_on_device(scopes: &Scopes, user_verified: bool) -> bool {
    user_verified && scopes.attach && scopes.app_speaker
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_checks_identity_and_daemon_requires_the_exact_pending_grant() -> anyhow::Result<()> {
        let device = Device {
            id: "a".repeat(64),
            name: "test-client".into(),
            scopes: Scopes {
                watch: true,
                attach: false,
                ..Default::default()
            },
            expires: Some(now() + 60),
            deadline: now() + 30,
        };
        let name: Name = "test-client".parse()?;
        verify_enrollment_identity(&device, &device.id, &name)?;
        assert!(verify_enrollment_identity(&device, &"b".repeat(64), &name).is_err());
        assert!(verify_enrollment_identity(&device, &device.id, &"other".parse()?).is_err());
        let candidate = Candidate {
            device: device.clone(),
            peer: "127.0.0.1:4000".parse()?,
            prepared: true,
            accepted: oneshot::channel().0,
        };
        let mut devices = BTreeMap::from([(device.id.clone(), device.clone())]);
        assert_eq!(
            approved_candidate(&candidate, &devices),
            Some(device.clone())
        );
        if let Some(altered) = devices.get_mut(&device.id) {
            altered.scopes.attach = true;
        }
        assert_eq!(approved_candidate(&candidate, &devices), None);
        Ok(())
    }

    #[test]
    fn client_rejects_a_mismatched_tls_exporter_proof() -> anyhow::Result<()> {
        let wall = now();
        let device = Device {
            id: "a".repeat(64),
            name: "test-client".into(),
            scopes: Scopes {
                watch: true,
                attach: false,
                ..Default::default()
            },
            expires: Some(wall + 60),
            deadline: wall + 30,
        };
        verify_enrollment_proof(&device, &"b".repeat(64), &"b".repeat(64), wall)?;
        assert!(verify_enrollment_proof(&device, &"b".repeat(64), &"c".repeat(64), wall).is_err());
        let context =
            comparison_context("offer", "127.0.0.1:4000".parse()?, &"d".repeat(64), &device)?;
        let mut altered = device;
        altered.scopes.attach = true;
        assert_ne!(
            context,
            comparison_context(
                "offer",
                "127.0.0.1:4000".parse()?,
                &"d".repeat(64),
                &altered
            )?
        );
        Ok(())
    }

    #[test]
    fn release_configuration_cannot_use_the_test_environment() -> anyhow::Result<()> {
        let paths = Paths::new("/tmp/isolated");
        assert!(test_root_for(&paths, Some("/tmp/isolated".into()), false).is_err());
        assert!(test_root_for(&paths, None, false)?.is_none());
        Ok(())
    }

    #[test]
    fn device_pin_is_stable_across_certificates_for_the_same_key() -> anyhow::Result<()> {
        let key = rcgen::KeyPair::generate()?;
        let mut params = rcgen::CertificateParams::new(vec![tls::PAIR.into()])?;
        params.serial_number = Some(1_u64.into());
        let first = params.self_signed(&key)?;
        params.serial_number = Some(2_u64.into());
        let second = params.self_signed(&key)?;
        let other = params.self_signed(&rcgen::KeyPair::generate()?)?;
        assert_ne!(first.der(), second.der());
        assert_eq!(fingerprint(first.der())?, fingerprint(second.der())?);
        assert_ne!(fingerprint(first.der())?, fingerprint(other.der())?);
        Ok(())
    }

    #[test]
    fn app_calls_need_version_five_and_older_calls_keep_version_four() -> anyhow::Result<()> {
        let parse = |text: &str| serde_json::from_str::<Envelope>(text);
        assert!(parse(r#"{"version":4,"call":{"op":"list"}}"#)?.supported());
        assert!(parse(r#"{"version":5,"call":{"op":"list"}}"#)?.supported());
        assert!(!parse(r#"{"version":3,"call":{"op":"list"}}"#)?.supported());
        assert!(parse(r#"{"version":6,"call":{"op":"list"}}"#)?.supported());
        assert!(parse(r#"{"version":7,"call":{"op":"list"}}"#)?.supported());
        assert!(parse(r#"{"version":8,"call":{"op":"list"}}"#)?.supported());
        assert!(parse(r#"{"version":9,"call":{"op":"list"}}"#)?.supported());
        assert!(parse(r#"{"version":10,"call":{"op":"list"}}"#)?.supported());
        assert!(parse(r#"{"version":11,"call":{"op":"list"}}"#)?.supported());
        assert!(parse(r#"{"version":12,"call":{"op":"list"}}"#)?.supported());
        assert!(parse(r#"{"version":13,"call":{"op":"list"}}"#)?.supported());
        assert!(!parse(r#"{"version":14,"call":{"op":"list"}}"#)?.supported());
        // A drop or a file read is a v10 call: a v9 envelope does not have it.
        let drop = r#"{"op":"session_drop","session_id":"s","name":"a.png","kind":"file","wire_size":1,"gzip":false,"from_terminal":true}"#;
        assert!(!parse(&format!(r#"{{"version":9,"call":{drop}}}"#))?.supported());
        assert!(parse(&format!(r#"{{"version":10,"call":{drop}}}"#))?.supported());
        for call in [
            r#"{"op":"session_file_read","session_id":"s","path":"/a"}"#,
            r#"{"op":"node_session_drop","session_id":"s","name":"a","wire_size":1}"#,
            r#"{"op":"node_session_file_read","session_id":"s","path":"/a"}"#,
        ] {
            let call: Call = serde_json::from_str(call)?;
            assert_eq!(call.version(), DROP);
        }
        let app = parse(r#"{"version":5,"call":{"op":"app_call","request":{"op":"status"}}}"#)?;
        assert!(app.supported());
        assert!(matches!(
            app.call,
            Call::App {
                user_verified: false,
                ..
            }
        ));
        assert!(!parse(r#"{"version":4,"call":{"op":"app_watch"}}"#)?.supported());
        assert!(
            parse(r#"{"version":5,"call":{"op":"timeline_watch","session_id":"s","after":0}}"#)?
                .supported()
        );
        // A client sends each call at its own version, so an older machine
        // still serves the calls it has.
        assert_eq!(Call::List { attention: false }.version(), 4);
        assert_eq!(Call::AppWatch { gzip: false }.version(), 5);
        assert!(parse(r#"{"version":5,"call":{"op":"app_watch","extra":1}}"#).is_err());
        // The session is version 6's, and so is a stream's keepalive.
        assert_eq!(Call::AppSession { gzip: false }.version(), 6);
        assert!(!parse(r#"{"version":5,"call":{"op":"app_session"}}"#)?.supported());
        assert!(parse(r#"{"version":6,"call":{"op":"app_session"}}"#)?.supported());
        assert!(parse(r#"{"version":6,"call":{"op":"app_watch"}}"#)?.supported());
        // A compute node's calls are version 7's; the older ones keep
        // their versions, so an older machine or client is unaffected.
        assert_eq!(Call::NodeSession {}.version(), 7);
        assert_eq!(
            Call::NodeStream {
                stream_id: "s".into()
            }
            .version(),
            7
        );
        assert!(!parse(r#"{"version":6,"call":{"op":"node_session"}}"#)?.supported());
        assert!(parse(r#"{"version":7,"call":{"op":"node_session"}}"#)?.supported());
        assert!(parse(r#"{"version":7,"call":{"op":"node_stream","stream_id":"x"}}"#)?.supported());
        assert!(parse(r#"{"version":7,"call":{"op":"node_session","extra":1}}"#).is_err());
        // Pooled `node_api` connections are version 8's: a v7 control plane
        // closes on the call, and its node falls back to `node_api`.
        assert_eq!(Call::NodeApiPool { gzip: true }.version(), 8);
        assert_eq!(Call::NodeApi {}.version(), 7);
        assert!(!parse(r#"{"version":7,"call":{"op":"node_api_pool","gzip":true}}"#)?.supported());
        assert!(parse(r#"{"version":8,"call":{"op":"node_api_pool","gzip":true}}"#)?.supported());
        assert!(parse(r#"{"version":8,"call":{"op":"node_api_pool"}}"#)?.supported());
        assert_eq!(Call::AppSession { gzip: false }.version(), 6);
        assert_eq!(Call::List { attention: true }.version(), 4);
        Ok(())
    }

    #[test]
    fn packed_app_calls_are_version_nine_and_unpacked_ones_unchanged() -> anyhow::Result<()> {
        let parse = |text: &str| serde_json::from_str::<Envelope>(text);
        let timeline = |gzip| Call::TimelineWatch {
            session_id: "s".into(),
            after: 3,
            gzip,
        };
        let activity = |gzip| Call::ActivityWatch {
            committees: None,
            after: BTreeMap::new(),
            gzip,
        };
        // Unpacked, each is the call it was, byte for byte, at its own
        // version: a v5, v6 or v8 machine serves it as before.
        let unpacked = [
            (Call::AppWatch { gzip: false }, r#"{"op":"app_watch"}"#, APP),
            (
                timeline(false),
                r#"{"op":"timeline_watch","session_id":"s","after":3}"#,
                APP,
            ),
            (
                activity(false),
                r#"{"op":"activity_watch","committees":null,"after":{}}"#,
                APP,
            ),
            (
                Call::AppSession { gzip: false },
                r#"{"op":"app_session"}"#,
                SESSION,
            ),
        ];
        for (call, wire, version) in unpacked {
            assert_eq!(serde_json::to_string(&call)?, wire);
            assert_eq!(call.version(), version, "{wire}");
        }
        // Packed, each is version 9's, and says so.
        for call in [
            Call::AppWatch { gzip: true },
            timeline(true),
            activity(true),
            Call::AppSession { gzip: true },
        ] {
            assert_eq!(call.version(), PACK_APP);
            let wire = serde_json::to_value(&call)?;
            assert_eq!(wire["gzip"], true, "{wire}");
            let envelope = Envelope {
                version: call.version(),
                call,
            };
            assert!(envelope.supported());
        }
        // A machine before v9 refuses it: the envelope's version, or (sent
        // at an older one) the call's.
        assert!(!parse(r#"{"version":8,"call":{"op":"app_session","gzip":true}}"#)?.supported());
        assert!(!parse(r#"{"version":6,"call":{"op":"app_watch","gzip":true}}"#)?.supported());
        assert!(parse(r#"{"version":9,"call":{"op":"app_session","gzip":true}}"#)?.supported());
        assert!(parse(r#"{"version":9,"call":{"op":"app_session"}}"#)?.supported());
        assert_eq!(VERSION, SLEEP_LIST);
        Ok(())
    }

    /// A node's multiplexed connection is version 12's, and only it: a
    /// machine from before refuses it (and closes), and the node's other
    /// calls are sent at their own versions, byte for byte as before.
    #[test]
    fn a_node_mux_is_version_twelve_and_older_node_calls_keep_theirs() -> anyhow::Result<()> {
        fn parse(text: &str) -> anyhow::Result<Envelope> {
            Ok(serde_json::from_str(text)?)
        }
        assert_eq!(Call::NodeApiMux { gzip: true }.version(), 12);
        assert_eq!(Call::NodeApiMux { gzip: false }.version(), 12);
        assert_eq!(
            serde_json::to_string(&Call::NodeApiMux { gzip: true })?,
            r#"{"op":"node_api_mux","gzip":true}"#
        );
        assert!(parse(r#"{"version":12,"call":{"op":"node_api_mux","gzip":true}}"#)?.supported());
        assert!(!parse(r#"{"version":11,"call":{"op":"node_api_mux","gzip":true}}"#)?.supported());
        assert_eq!(Call::NodeApi {}.version(), NODE);
        assert_eq!(Call::NodeApiPool { gzip: true }.version(), POOL);
        let request = Call::NodeRequest {
            request: Box::new(crate::ipc::Request::Sessions),
            user_verified: false,
            caller_is_agent: false,
        };
        assert_eq!(request.version(), NODE);
        assert_eq!(
            serde_json::to_string(&request)?,
            r#"{"op":"node_request","request":{"op":"sessions"}}"#
        );
        Ok(())
    }

    /// A compute node's terminal call is version 11's, and only it: the
    /// calls of older versions are sent as they were.
    #[test]
    fn a_node_terminal_is_version_eleven_and_older_calls_keep_theirs() -> anyhow::Result<()> {
        let call = Call::NodeTerminal {
            session_id: "s-1".into(),
            attach: true,
            report_views: false,
            user_verified: false,
            caller_is_agent: false,
        };
        assert_eq!(call.version(), 11);
        assert_eq!(
            serde_json::to_value(&call)?,
            serde_json::json!({"op": "node_terminal", "session_id": "s-1", "attach": true})
        );
        let parse = |text: &str| serde_json::from_str::<Envelope>(text);
        let line = r#"{"version":11,"call":{"op":"node_terminal","session_id":"s-1"}}"#;
        assert!(parse(line)?.supported());
        // A machine from before v11 is not asked it.
        let line = r#"{"version":10,"call":{"op":"node_terminal","session_id":"s-1"}}"#;
        assert!(!parse(line)?.supported());
        assert_eq!(
            Call::Attach {
                session: "s".into(),
                user_verified: false
            }
            .version(),
            PAIRING
        );
        assert_eq!(
            Call::NodeSessionFileRead {
                session_id: "s".into(),
                path: "p".into(),
                max_bytes: None,
                gzip: false,
                caller_is_agent: false,
            }
            .version(),
            DROP
        );
        Ok(())
    }

    #[test]
    fn an_attach_says_it_was_verified_only_when_it_was() -> anyhow::Result<()> {
        // Unverified, it is the version 4 call an older machine knows.
        let plain = serde_json::to_value(Call::Attach {
            session: "s".into(),
            user_verified: false,
        })?;
        assert_eq!(plain, serde_json::json!({"op": "attach", "session": "s"}));
        let verified = serde_json::to_value(Call::Attach {
            session: "s".into(),
            user_verified: true,
        })?;
        assert_eq!(verified["user_verified"], true);
        let parsed: Envelope = serde_json::from_str(
            r#"{"version":4,"call":{"op":"attach","session":"s","user_verified":true}}"#,
        )?;
        assert!(parsed.supported());
        assert!(matches!(
            parsed.call,
            Call::Attach {
                user_verified: true,
                ..
            }
        ));
        let old: Envelope =
            serde_json::from_str(r#"{"version":4,"call":{"op":"attach","session":"s"}}"#)?;
        assert!(matches!(
            old.call,
            Call::Attach {
                user_verified: false,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn remote_attach_is_confirmed_on_the_device_only_with_attach_and_speaker_grants() {
        let both = Scopes {
            attach: true,
            app_speaker: true,
            ..Default::default()
        };
        assert!(verified_on_device(&both, true));
        // Not verified: the hosting Mac asks, as before.
        assert!(!verified_on_device(&both, false));
        // Verified, but the word does not count without the Speaker grant.
        let attach_only = Scopes {
            attach: true,
            ..Default::default()
        };
        assert!(!verified_on_device(&attach_only, true));
        // Nor without the attach grant (which refuses the attach anyway).
        let speaker_only = Scopes {
            app_speaker: true,
            ..Default::default()
        };
        assert!(!verified_on_device(&speaker_only, true));
    }

    #[test]
    fn remote_closed_calls_are_told_apart_from_other_failures() {
        assert!(closed_early(&Closed.into()));
        assert!(closed_early(&anyhow::Error::from(std::io::Error::from(
            std::io::ErrorKind::UnexpectedEof
        ))));
        assert!(!closed_early(&Refused("no".into()).into()));
        assert!(!closed_early(&anyhow::Error::from(std::io::Error::from(
            std::io::ErrorKind::ConnectionRefused
        ))));
    }

    #[test]
    fn remote_only_a_clean_close_says_a_machine_may_not_know_a_call() {
        assert!(closed_cleanly(&Closed.into()));
        assert!(closed_cleanly(&anyhow::Error::from(std::io::Error::from(
            std::io::ErrorKind::UnexpectedEof
        ))));
        // A reset, a timeout or a dial that failed is the connection's.
        for kind in [
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::ConnectionAborted,
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::ConnectionRefused,
        ] {
            assert!(!closed_cleanly(&anyhow::Error::from(std::io::Error::from(
                kind
            ))));
        }
        assert!(!closed_cleanly(&Refused("no".into()).into()));
    }

    #[tokio::test]
    async fn remote_the_working_address_is_kept_for_the_next_process() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (service, _listener) = Service::for_test(&dir.path().join("remote")).await?;
        let (_, credentials) = service.grant_for_test("phone", Scopes::default())?;
        let machines = dir.path().join("home-remote").join("machines");
        std::fs::create_dir_all(&machines)?;
        let hint = machines.join("studio.reached");
        let client = Client {
            hint: Some(Arc::new(hint.clone())),
            ..Client::from_credentials(&credentials)?
        };
        let mesh: SocketAddr = "100.64.0.7:7000".parse()?;
        client.reached_now(mesh);
        assert_eq!(read_reached_hint(&hint), Some(mesh));
        assert_eq!(client.reached_at(), mesh);
        // A later process starts there; a garbled hint is no address.
        std::fs::write(&hint, "not an address")?;
        assert_eq!(read_reached_hint(&hint), None);
        // A home it cannot write to dials as before.
        let unwritable = Client {
            hint: Some(Arc::new(dir.path().join("missing").join("x.reached"))),
            ..Client::from_credentials(&credentials)?
        };
        unwritable.reached_now(mesh);
        assert_eq!(unwritable.reached_at(), mesh);
        Ok(())
    }

    #[tokio::test]
    async fn remote_read_message_says_closed_at_the_end_of_the_stream() {
        let (client, server) = tokio::io::duplex(64);
        drop(server);
        let mut pipe = Pipe::new(client);
        let error = read_message::<Reply, _>(&mut pipe, MAX_REPLY)
            .await
            .err()
            .expect("closed");
        assert!(error.is::<Closed>());
    }

    #[test]
    fn pairing_links_and_bare_codes_read_the_same() -> anyhow::Result<()> {
        let code = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&OfferCode {
            v: PAIRING,
            at: "192.168.1.5:9443".parse()?,
            host: URL_SAFE_NO_PAD.encode(
                rcgen::generate_simple_self_signed(vec![tls::HOST.into()])?
                    .cert
                    .der(),
            ),
            secret: "s".into(),
        })?);
        let bare = inspect_pairing_code(&code)?;
        assert_eq!(
            inspect_pairing_code(&format!("{PAIRING_LINK}{code}\n"))?,
            bare
        );
        assert_eq!(bare.at, "192.168.1.5:9443".parse()?);
        assert_eq!(bare.host_pin.len(), 64);
        assert!(inspect_pairing_code("senate://pair?code=%%%").is_err());
        Ok(())
    }

    #[test]
    fn the_wire_has_no_actor_paths_or_disclosure_operations() {
        for request in [
            r#"{"version":4,"call":{"op":"list","path":"/tmp/socket"}}"#,
            r#"{"version":4,"call":{"op":"attach","session":"abc","actor":"person"}}"#,
            r#"{"version":4,"call":{"op":"watch","session":"abc","selector":{"pid":1}}}"#,
            r#"{"version":4,"call":{"op":"timeline","session":"abc"}}"#,
            r#"{"version":4,"call":{"op":"approve","session":"abc"}}"#,
            r#"{"version":4,"call":{"op":"stop","session":"abc"}}"#,
        ] {
            assert!(
                serde_json::from_str::<Envelope>(request).is_err(),
                "{request}"
            );
        }
        assert!(serde_json::from_str::<Envelope>(r#"{"version":4,"call":{"op":"list"}}"#).is_ok());
    }

    #[test]
    fn remote_watch_lists_bound_sessions_even_without_an_alias() -> anyhow::Result<()> {
        let mut row: crate::ipc::SessionRow = serde_json::from_value(serde_json::json!({
            "host_id": senate_core::EventId::new(),
            "session_id": "session-1",
            "primary": "codex-seat",
            "runtime": "codex",
            "state": "running",
            "dir": "/fixture",
            "tty": "/fixture/tty"
        }))?;
        assert!(Row::for_listing(row.clone(), true, true).is_none());
        assert!(Row::for_listing(row.clone(), true, false).is_none());
        assert!(Row::for_listing(row.clone(), false, false).is_some());

        row.committee = Some(senate_core::CommitteeId::new("west")?);
        let listed = Row::for_listing(row, true, false).expect("bound seat");
        assert_eq!(listed.label, "codex-seat");
        assert!(listed.alias.is_none());
        assert!(listed.attention_tier.is_none());
        Ok(())
    }

    #[test]
    fn prepare_enable_creates_private_host_identity_in_custom_home() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths::new(dir.path().join("custom-home"));
        // This filesystem test must never create a password in the user's Keychain.
        let req = prepare_listener(&paths, "127.0.0.1:9443".parse()?, true)?;
        assert!(!req.is_empty());
        let host_dir = state_dir(&paths);
        assert!(crate::fsmode::private(
            &host_dir,
            &std::fs::symlink_metadata(&host_dir)?
        ));
        let host_json = host_dir.join("host.json");
        let identity: Identity = read(&host_json)?;
        assert!(!identity.keychain);
        assert!(!identity.secret(&host_dir)?.is_empty());
        assert!(crate::fsmode::private(
            &host_json,
            &std::fs::symlink_metadata(&host_json)?
        ));
        Ok(())
    }
}

#[cfg(test)]
mod experimental_tests {
    use super::*;

    #[tokio::test]
    async fn configured_listener_without_opt_in_leaves_no_remote_state() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths::new(dir.path());
        for opt_in in ["", "experimental = false\n"] {
            std::fs::write(
                paths.config(),
                format!("[remote]\nlisten = \"127.0.0.1:0\"\n{opt_in}"),
            )?;
            assert!(Service::open(&paths).await?.is_none());
            assert!(!state_dir(&paths).exists());
            assert!(experimental_notice(&paths).is_some_and(|note| note.contains("disabled")));
        }
        Ok(())
    }
}

#[cfg(test)]
mod default_machine_tests {
    use super::*;

    #[test]
    fn default_machine_routes_unflagged_commands_to_a_paired_machine() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths::new(dir.path());
        let studio: Name = "mac-studio".parse()?;
        let other: Name = "laptop".parse()?;
        // Unset: this machine, unless --machine says otherwise.
        assert_eq!(default_machine(&paths)?, None);
        assert_eq!(target_machine(&paths, None, false, true)?, None);
        assert_eq!(
            target_machine(&paths, Some(other.clone()), false, true)?,
            Some(other.clone())
        );
        std::fs::write(
            paths.config(),
            "[remote]\ndefault_machine = \"mac-studio\"\n",
        )?;
        assert_eq!(default_machine(&paths)?, Some(studio.clone()));
        // Configured but not paired: refused, not silently local.
        assert!(
            target_machine(&paths, None, false, true)
                .is_err_and(|error| error.to_string().contains("not paired"))
        );
        std::fs::create_dir_all(state_dir(&paths).join("machines"))?;
        std::fs::write(state_dir(&paths).join("machines/mac-studio.json"), "{}")?;
        assert_eq!(
            target_machine(&paths, None, false, true)?,
            Some(studio.clone())
        );
        // An explicit --machine wins; --local and commands without the
        // fallback stay here.
        assert_eq!(
            target_machine(&paths, Some(other.clone()), false, true)?,
            Some(other)
        );
        assert_eq!(target_machine(&paths, None, true, true)?, None);
        assert_eq!(target_machine(&paths, None, false, false)?, None);
        std::fs::write(
            paths.config(),
            "[remote]\ndefault_machine = \"Not A Name\"\n",
        )?;
        assert!(default_machine(&paths).is_err());
        Ok(())
    }
}
