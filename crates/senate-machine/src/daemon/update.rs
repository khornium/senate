//! Updating Senate from the daemon: the `[update]` scheduler, the person's
//! `update_apply` here and on compute nodes, and the restart onto an
//! installed update without pausing anything.
//!
//! The engine ([`crate::update::engine`]) installs; this module decides
//! when, and when the daemon may restart onto what it installed:
//!
//! - **At start**, a pending swap to the version now running settles
//!   ([`crate::update::engine::settle_after_restart`]): the new daemon is
//!   up, so the high water mark moves to it.
//! - **The scheduler** ([`schedule`]), one per daemon, follows the policy
//!   in force ([`crate::update::policy`]). `off` looks nothing up. `notify`
//!   looks for the latest official release once a day and records it.
//!   `auto` (only an official Developer ID signed macOS install whose
//!   person confirmed it) looks every six hours and, once a release has
//!   been the latest for a day, installs it and restarts onto it when the
//!   machine has been idle for [`AUTO_IDLE`].
//! - **`update_apply`** is the person's: it installs at once (no soak),
//!   and with `restart` waits up to [`PERSON_WAIT`] for a quiet moment of
//!   [`PERSON_QUIET`], never stopping work to make one. Busy past that, it
//!   answers with what is busy and restarts by itself once it is quiet.
//!   With `machines` it updates compute nodes too, this control plane
//!   first: a node is never asked for a version its control plane does
//!   not run yet.
//! - **On a compute node**, a control plane's `update_apply` is obeyed
//!   only under the node's own confirmed `[update] remote = true` on an
//!   official install, for the person, for no other machine, and for a
//!   release no newer than the latest the node finds itself. Only a
//!   version string crosses the tunnel.
//!
//! **Idle** ([`Front::update_blockers`]) means: the Speaker has nothing in
//! flight; no standing order run is launching or finishing its report (and
//! none is claimed while draining); no drop is being received; no
//! confirmation waits for the person; no write is being served on the
//! socket or for the control plane; no call or stream waits on a compute
//! node. Hosted `senate host` sessions are not waited for: they run apart
//! from the daemon and keep running across its restart.
//!
//! **The restart** is an exit: the daemon stops without pausing a single
//! hosted session (as SIGTERM's `pause_on_shutdown` would) and exits 0,
//! and the service manager (launchd `KeepAlive`, systemd
//! `Restart=always`) starts the swapped program in its place. Without such
//! a service the swap waits for the person to restart it.
//!
//! Without the `updater` feature (the native apps' `senate-app-core`)
//! nothing installs, so nothing drains or restarts: the bookkeeping is
//! compiled all the same, unused.
#![cfg_attr(not(any(feature = "updater", test)), allow(dead_code))]

use super::*;
use crate::update::{
    InstallFacts, UpdateApplyReply, UpdateMode, UpdatePhase, UpdatePolicyStatus, UpdateStateRecord,
    newer_release, policy,
};
use std::sync::atomic::{AtomicBool, AtomicUsize};

/// How long the machine must have been idle, without a break, before an
/// unattended update restarts the daemon.
pub(crate) const AUTO_IDLE: Duration = Duration::from_secs(60);
/// How long a person's restart waits for the machine to stay idle.
pub(crate) const PERSON_QUIET: Duration = Duration::from_secs(2);
/// How long a person's `update_apply` waits for that before it answers and
/// leaves the restart to the background.
pub(crate) const PERSON_WAIT: Duration = Duration::from_secs(60);
/// `notify`: how often the latest release is looked up.
pub(crate) const NOTIFY_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// `auto`: how often.
pub(crate) const AUTO_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// How often the policy in force is read again (a local read).
const POLICY_EVERY: Duration = Duration::from_secs(10 * 60);
/// After a failed lookup or install, before the next try.
const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);
/// How often a drain looks at what is busy.
const DRAIN_SAMPLE: Duration = Duration::from_millis(250);
/// Between deciding to restart and stopping: the reply that said so is
/// written first.
const RESTART_GRACE: Duration = Duration::from_secs(1);
/// The least time between two control-plane updates a node accepts.
const REMOTE_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// How long the Speaker has to say it is idle.
pub const SPEAKER_PROBE: Duration = Duration::from_millis(300);

/// Whether the built-in session (the Speaker) has nothing in flight; given
/// to the daemon by whoever runs one ([`super::DaemonHandle::set_idle_probe`]).
pub type IdleProbe =
    Arc<dyn Fn() -> std::pin::Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

/// The daemon decided to restart onto an installed update
/// ([`super::DaemonHandle::update_restart`]).
pub struct UpdateRestart(watch::Receiver<bool>);

impl UpdateRestart {
    /// Returns once the daemon asks to be restarted; never when it does
    /// not.
    pub async fn requested(&mut self) {
        if self.0.wait_for(|wanted| *wanted).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Whether it asked already.
    pub fn is_requested(&self) -> bool {
        *self.0.borrow()
    }
}

/// What keeps the daemon from restarting now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Blocker {
    /// The Speaker has a model call, a fallback or a work run in flight.
    Speaker,
    /// Standing order runs being launched (no session yet).
    OrderRunsLaunching(usize),
    /// Standing order runs that reported and are being retired.
    OrderRunsReporting(usize),
    /// Drops being received for sessions.
    SessionDrops(usize),
    /// Requests waiting for the person's confirmation.
    Confirmations(usize),
    /// Writes being served.
    Writes(usize),
    /// Calls waiting on compute nodes.
    NodeCalls(usize),
    /// Streams waiting for compute nodes to open them.
    NodeStreams(usize),
}

impl std::fmt::Display for Blocker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Speaker => write!(f, "the Speaker is working (a model call or work run)"),
            Self::OrderRunsLaunching(n) => write!(f, "{n} standing order run(s) launching"),
            Self::OrderRunsReporting(n) => write!(f, "{n} standing order run(s) reporting"),
            Self::SessionDrops(n) => write!(f, "{n} drop(s) being received"),
            Self::Confirmations(n) => write!(f, "{n} request(s) waiting for confirmation"),
            Self::Writes(n) => write!(f, "{n} request(s) being served"),
            Self::NodeCalls(n) => write!(f, "{n} call(s) waiting on compute nodes"),
            Self::NodeStreams(n) => write!(f, "{n} stream(s) opening on compute nodes"),
        }
    }
}

/// This machine's update, as `machines` and a node's hello say it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LocalUpdateInfo {
    /// An official install: it may update unattended or on its control
    /// plane's word, if its policy says so.
    pub capable: bool,
    /// Its `[update] remote` is in force.
    pub remote: bool,
    /// A newer release it knows of.
    pub available: Option<String>,
    /// Where its update stands, unless idle.
    pub phase: Option<String>,
}

impl LocalUpdateInfo {
    pub(crate) fn of(
        policy: &UpdatePolicyStatus,
        record: &UpdateStateRecord,
        current: &str,
    ) -> Self {
        Self {
            capable: policy.capable,
            remote: policy.capable && policy.effective.remote,
            available: record
                .first_seen
                .as_ref()
                .map(|seen| seen.version.clone())
                .filter(|latest| newer_release(latest, current)),
            phase: (record.phase != UpdatePhase::Idle).then(|| record.phase.name().to_owned()),
        }
    }
}

/// The daemon's side of updating: what is in flight, whether it drains,
/// and the restart it asks for.
pub(crate) struct UpdateRuntime {
    home: PathBuf,
    locale: Locale,
    facts: std::sync::OnceLock<InstallFacts>,
    /// Draining toward a restart: no standing order run is claimed. Shared
    /// with the Senate's half ([`Shared::update_draining`]).
    draining: Arc<AtomicBool>,
    /// The restart is decided: new writes are refused.
    restarting: AtomicBool,
    /// A drain toward a restart runs (one at a time).
    drain_running: AtomicBool,
    writes: AtomicUsize,
    confirmations: AtomicUsize,
    speaker: Mutex<Option<IdleProbe>>,
    restart: watch::Sender<bool>,
    /// One local install at a time ([`crate::update::engine::UpdateLock`]
    /// guards the files; this, the daemon's own bookkeeping).
    apply: Arc<tokio::sync::Mutex<()>>,
    /// When a control plane's update was last accepted here.
    remote_accepted: Mutex<Option<Instant>>,
    info: Mutex<LocalUpdateInfo>,
}

/// Counts one request in flight while it lives.
pub(crate) struct InFlight<'a>(&'a AtomicUsize);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl UpdateRuntime {
    pub(crate) fn new(home: PathBuf, locale: Locale, draining: Arc<AtomicBool>) -> Self {
        Self {
            home,
            locale,
            facts: std::sync::OnceLock::new(),
            draining,
            restarting: AtomicBool::new(false),
            drain_running: AtomicBool::new(false),
            writes: AtomicUsize::new(0),
            confirmations: AtomicUsize::new(0),
            speaker: Mutex::new(None),
            restart: watch::channel(false).0,
            apply: Arc::default(),
            remote_accepted: Mutex::new(None),
            info: Mutex::default(),
        }
    }

    /// What the install is, read once.
    pub(crate) fn facts(&self) -> InstallFacts {
        *self.facts.get_or_init(|| InstallFacts::current(&self.home))
    }

    #[cfg(test)]
    pub(crate) fn set_facts(&self, facts: InstallFacts) {
        let _ = self.facts.set(facts);
    }

    /// The `[update]` policy in force now.
    pub(crate) fn policy(&self) -> anyhow::Result<UpdatePolicyStatus> {
        policy::update_policy_status(&self.home, &self.facts())
    }

    pub(crate) fn set_speaker_probe(&self, probe: IdleProbe) {
        *lock(&self.speaker) = Some(probe);
    }

    pub(crate) fn restart_requested(&self) -> UpdateRestart {
        UpdateRestart(self.restart.subscribe())
    }

    /// Whether the daemon is draining toward a restart.
    pub(crate) fn draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// Whether the restart is decided.
    pub(crate) fn restarting(&self) -> bool {
        self.restarting.load(Ordering::SeqCst)
    }

    /// Count a write being served, for as long as the guard lives.
    pub(crate) fn write(&self) -> InFlight<'_> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        InFlight(&self.writes)
    }

    /// Count a request waiting for the person's confirmation.
    pub(crate) fn confirmation(&self) -> InFlight<'_> {
        self.confirmations.fetch_add(1, Ordering::SeqCst);
        InFlight(&self.confirmations)
    }

    async fn speaker_idle(&self) -> bool {
        let probe = lock(&self.speaker).clone();
        match probe {
            Some(probe) => probe().await,
            None => true,
        }
    }

    /// This machine's update, as last read.
    pub(crate) fn local_info(&self) -> LocalUpdateInfo {
        lock(&self.info).clone()
    }

    /// Read this machine's update again (`policy` when already read).
    pub(crate) fn refresh_info(&self, policy: Option<&UpdatePolicyStatus>) {
        let read;
        let policy = match policy {
            Some(policy) => policy,
            None => match self.policy() {
                Ok(policy) => {
                    read = policy;
                    &read
                }
                Err(error) => {
                    tracing::debug!(%error, "the update policy did not read");
                    return;
                }
            },
        };
        let record = UpdateStateRecord::load(&self.home).unwrap_or_default();
        *lock(&self.info) = LocalUpdateInfo::of(policy, &record, env!("CARGO_PKG_VERSION"));
    }

    /// Decide the restart: refuse new writes, and ask for it once the
    /// reply that said so is out.
    pub(crate) fn begin_restart(self: &Arc<Self>) {
        if self.restarting.swap(true, Ordering::SeqCst) {
            return;
        }
        tracing::info!(
            "restarting senated onto the installed update; hosted sessions keep running"
        );
        let runtime = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(RESTART_GRACE).await;
            let _ = runtime.restart.send(true);
        });
    }
}

/// Whether `request` is a write the daemon must finish before it
/// restarts: anything but a stream, a read, or the update requests
/// themselves.
pub(crate) fn counts_as_write(request: &Request) -> bool {
    !matches!(
        request,
        // Streams: their own connections, which a restart ends.
        Request::Watch { .. }
            | Request::SessionDrop { .. }
            | Request::SessionTerminal { .. }
            | Request::SessionFileRead { .. }
            | Request::ActivityWatch { .. }
            | Request::TimelineWatch { .. }
            // The update's own.
            | Request::UpdateApply { .. }
            | Request::UpdateStatus
            // Reads.
            | Request::Ping
            | Request::Status
            | Request::Profiles
            | Request::Machines
            | Request::Sessions
            | Request::Stats { .. }
            | Request::SessionHistory { .. }
            | Request::SessionSearch { .. }
            | Request::Timeline { .. }
            | Request::CommitteeThreads { .. }
            | Request::ArchivedCommittees
            | Request::DefaultSecretary
            | Request::Roster
            | Request::Aliases
            | Request::Approvals
            | Request::Inbox { .. }
            | Request::Docket { .. }
            | Request::DeskItem { .. }
            | Request::Search { .. }
            | Request::Brief { .. }
            | Request::ChatThread { .. }
            | Request::Directory { .. }
            | Request::Memory { .. }
            | Request::Thread {
                mark_seen: false,
                ..
            }
            | Request::Proposals { .. }
            | Request::ProposalGet { .. }
            | Request::Agendas { .. }
            | Request::Orders { .. }
            | Request::OrderMatters { .. }
            | Request::CallerSession
            | Request::Whoami { .. }
            | Request::VerifyHostOperator
    )
}

/// The refusal of a write once the restart is decided.
pub(crate) fn restarting_refusal() -> IpcError {
    IpcError::new(
        codes::MACHINE_OFFLINE,
        "senated is restarting onto an installed Senate update; try again in a few seconds",
    )
}

/// Watches the machine go idle for a window without a break.
#[derive(Debug, Default)]
pub(crate) struct IdleWindow {
    since: Option<Instant>,
}

impl IdleWindow {
    /// What was busy at `now` (nothing: idle). Returns whether the
    /// machine has now been idle for `window`.
    pub(crate) fn observe(&mut self, blockers: &[Blocker], now: Instant, window: Duration) -> bool {
        if !blockers.is_empty() {
            self.since = None;
            return false;
        }
        let since = *self.since.get_or_insert(now);
        now.duration_since(since) >= window
    }
}

/// Which machines an `update_apply` names: this one, and which nodes;
/// `*` is this machine and every connected node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FleetPlan {
    pub local: bool,
    pub nodes: Vec<String>,
}

pub(crate) fn plan_fleet(machines: &[String], local: &str, online: &[String]) -> FleetPlan {
    if machines.is_empty() {
        return FleetPlan {
            local: true,
            nodes: Vec::new(),
        };
    }
    let every = machines.iter().any(|name| name == "*");
    let mut nodes: Vec<String> = if every {
        online
            .iter()
            .filter(|name| *name != local)
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    for name in machines {
        if name != "*" && name != local && !nodes.contains(name) {
            nodes.push(name.clone());
        }
    }
    FleetPlan {
        local: every || machines.iter().any(|name| name == local),
        nodes,
    }
}

/// What to do about one compute node for target `target`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NodeStep {
    /// Send it `update_apply`.
    Send,
    /// Not connected.
    Offline,
    /// An older Senate that does not serve update calls: never sent one.
    Older,
    /// Runs `target` or newer.
    UpToDate,
    /// This control plane does not run `target` yet: the node waits.
    Queued,
}

#[cfg(any(feature = "updater", test))]
pub(crate) fn node_step(
    target: &semver::Version,
    control_plane: &semver::Version,
    node: Option<(&str, bool)>,
) -> NodeStep {
    let Some((version, update)) = node else {
        return NodeStep::Offline;
    };
    if !update {
        return NodeStep::Older;
    }
    if semver::Version::parse(version).is_ok_and(|running| running >= *target) {
        return NodeStep::UpToDate;
    }
    if control_plane < target {
        return NodeStep::Queued;
    }
    NodeStep::Send
}

/// A node's own checks before it obeys its control plane's
/// `update_apply`: its own policy, the person, and no other machine.
pub(crate) fn node_gate(
    policy: &UpdatePolicyStatus,
    user_verified: bool,
    caller_is_agent: bool,
    machines: &[String],
) -> Result<(), String> {
    if !(policy.capable && policy.effective.remote) {
        let why = match policy.clamp_reason {
            Some(reason) if !policy.capable => format!(" ({})", reason.describe()),
            _ => String::new(),
        };
        return Err(format!(
            "this machine does not take updates from its control plane{why}: set [update] remote = true in its senate.toml and confirm it there with `senate update policy --confirm`"
        ));
    }
    if caller_is_agent || !user_verified {
        return Err(
            "only the person, confirmed with Face ID or Touch ID, updates a compute node".into(),
        );
    }
    if !machines.is_empty() {
        return Err("a compute node updates only itself; it names no other machine".into());
    }
    Ok(())
}

/// The version a node installs for its control plane: the one asked
/// (`requested`), or its own latest; newer than what runs, and never newer
/// than the latest the node found itself.
#[cfg(any(feature = "updater", test))]
pub(crate) fn remote_target(
    current: &semver::Version,
    requested: Option<&str>,
    latest: &semver::Version,
) -> Result<semver::Version, String> {
    let target = match requested {
        Some(text) => {
            let bare = text.trim();
            let bare = bare.strip_prefix('v').unwrap_or(bare);
            semver::Version::parse(bare).map_err(|_| format!("not a release version: {text:?}"))?
        }
        None => latest.clone(),
    };
    if !target.pre.is_empty() {
        return Err(format!(
            "{target} is a prerelease; a control plane never asks for one"
        ));
    }
    if target <= *current {
        return Err(format!("{target} is not newer than the running {current}"));
    }
    if target > *latest {
        return Err(format!(
            "{target} is newer than the latest release this machine finds ({latest})"
        ));
    }
    Ok(target)
}

/// Seconds until a lookup made last at `last` (Unix seconds) is due again
/// every `every`, at `now`.
pub(crate) fn due_in(last: Option<i64>, now: i64, every: Duration) -> Duration {
    let Some(last) = last else {
        return Duration::ZERO;
    };
    let every = i64::try_from(every.as_secs()).unwrap_or(i64::MAX);
    let left = last.saturating_add(every).saturating_sub(now);
    Duration::from_secs(u64::try_from(left.clamp(0, every)).unwrap_or_default())
}

/// Whether a service manager runs this daemon and starts it again when it
/// exits 0: launchd's `KeepAlive` or systemd's `Restart=always`, the
/// service's own copy (`<home>/bin/senated`) running. Task Scheduler only
/// restarts a failed task, so never on Windows.
pub(crate) fn service_restarts_on_exit(home: &Path) -> bool {
    use crate::service::{Platform, Spec};
    let Some(platform) = Platform::current().filter(|p| *p != Platform::Windows) else {
        return false;
    };
    let (Some(user_home), Ok(senate_home)) = (dirs::home_dir(), std::path::absolute(home)) else {
        return false;
    };
    let spec = Spec {
        platform,
        user_home,
        config: senate_home.join("senate.toml"),
        senate_home,
        uid: crate::service::current_uid(),
        windows_user: None,
        path: None,
    };
    let running = std::env::current_exe().and_then(|exe| exe.canonicalize());
    let managed = spec.managed_senated().canonicalize();
    spec.file().is_file() && matches!((running, managed), (Ok(a), Ok(b)) if a == b)
}

impl Front {
    /// What keeps the daemon from restarting now; empty when idle.
    pub(crate) async fn update_blockers(&self) -> Vec<Blocker> {
        let mut blockers = Vec::new();
        if !self.update.speaker_idle().await {
            blockers.push(Blocker::Speaker);
        }
        let (mut launching, mut reporting) = (0, 0);
        for shared in self.senates() {
            let (l, r) = shared.order_run_blockers();
            launching += l;
            reporting += r;
        }
        if launching > 0 {
            blockers.push(Blocker::OrderRunsLaunching(launching));
        }
        if reporting > 0 {
            blockers.push(Blocker::OrderRunsReporting(reporting));
        }
        let drops = super::front::SESSION_DROP_PERMITS
            .saturating_sub(self.session_drops.available_permits());
        if drops > 0 {
            blockers.push(Blocker::SessionDrops(drops));
        }
        let confirmations = self.update.confirmations.load(Ordering::SeqCst);
        if confirmations > 0 {
            blockers.push(Blocker::Confirmations(confirmations));
        }
        let writes = self.update.writes.load(Ordering::SeqCst);
        if writes > 0 {
            blockers.push(Blocker::Writes(writes));
        }
        let (calls, streams) = self.machines.in_flight();
        if calls > 0 {
            blockers.push(Blocker::NodeCalls(calls));
        }
        if streams > 0 {
            blockers.push(Blocker::NodeStreams(streams));
        }
        blockers
    }

    /// Wait until the machine has been idle for `quiet` without a break,
    /// at most `deadline` (none: as long as it takes). While it waits,
    /// no standing order run is claimed. The blockers seen last when it
    /// gives up.
    pub(crate) async fn drain(
        &self,
        quiet: Duration,
        deadline: Option<Duration>,
    ) -> Result<(), Vec<Blocker>> {
        self.update.draining.store(true, Ordering::SeqCst);
        let started = Instant::now();
        let mut window = IdleWindow::default();
        let mut last = Vec::new();
        loop {
            let blockers = self.update_blockers().await;
            let now = Instant::now();
            if window.observe(&blockers, now, quiet) {
                return Ok(());
            }
            if !blockers.is_empty() {
                last = blockers;
            }
            if deadline.is_some_and(|deadline| now.duration_since(started) >= deadline) {
                return Err(last);
            }
            tokio::time::sleep(DRAIN_SAMPLE).await;
        }
    }

    /// Drain in the background for as long as it takes, then restart. One
    /// at a time.
    pub(crate) fn drain_then_restart(self: &Arc<Self>, quiet: Duration) {
        if self.update.drain_running.swap(true, Ordering::SeqCst) {
            return;
        }
        let front = self.clone();
        tokio::spawn(async move {
            if front.drain(quiet, None).await.is_ok() {
                front.update.begin_restart();
            }
        });
    }

    /// A person's restart onto what was installed: at once when the machine
    /// stays quiet for [`PERSON_QUIET`] within [`PERSON_WAIT`]; else the
    /// blockers, and the restart left to the background.
    async fn restart_when_quiet(self: &Arc<Self>) -> Result<(), Vec<Blocker>> {
        if self.update.restarting() {
            return Ok(());
        }
        if self.update.drain_running.load(Ordering::SeqCst) {
            // A background drain is already on it.
            return Err(self.update_blockers().await);
        }
        match self.drain(PERSON_QUIET, Some(PERSON_WAIT)).await {
            Ok(()) => {
                self.update.begin_restart();
                Ok(())
            }
            Err(blockers) => {
                self.drain_then_restart(PERSON_QUIET);
                Err(blockers)
            }
        }
    }
}

/// The scheduler: follow the policy in force until shutdown.
pub(crate) async fn schedule(front: Arc<Front>, mut shutdown: watch::Receiver<bool>) {
    loop {
        let wait = Box::pin(front.update_tick()).await;
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            _ = shutdown.changed() => return,
        }
    }
}

impl Front {
    /// One look at the policy and, when due, at the latest release.
    /// Returns how long until the next.
    async fn update_tick(self: &Arc<Self>) -> Duration {
        let policy = match self.update.policy() {
            Ok(policy) => policy,
            Err(error) => {
                tracing::warn!(%error, "reading the [update] policy");
                return POLICY_EVERY;
            }
        };
        self.update.refresh_info(Some(&policy));
        let mode = policy.effective.mode;
        // Off looks nothing up; draining, what was installed waits.
        if mode == UpdateMode::Off || self.update.restarting() || self.update.draining() {
            return POLICY_EVERY;
        }
        let auto = mode == UpdateMode::Auto && policy.capable;
        let every = if auto { AUTO_EVERY } else { NOTIFY_EVERY };
        let record = UpdateStateRecord::load(&self.update.home).unwrap_or_default();
        let due = due_in(
            record.last_checked_at,
            chrono::Utc::now().timestamp(),
            every,
        );
        if !due.is_zero() {
            return due.min(POLICY_EVERY);
        }
        #[cfg(any(feature = "updater", test))]
        {
            let looked = if auto {
                Box::pin(self.auto_update(&record)).await
            } else {
                Box::pin(self.notify_check()).await
            };
            self.update.refresh_info(Some(&policy));
            match looked {
                Ok(()) => every.min(POLICY_EVERY),
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "looking for a Senate update");
                    RETRY_AFTER
                }
            }
        }
        #[cfg(not(any(feature = "updater", test)))]
        {
            let _ = record;
            POLICY_EVERY
        }
    }
}

#[cfg(any(feature = "updater", test))]
mod engine_side {
    use super::*;
    use crate::update::engine::{self, Trigger, UnifiedOptions, UnifiedOutcome};
    use crate::update::{Source, Target};
    use semver::Version;

    fn current() -> anyhow::Result<Version> {
        Ok(Version::parse(env!("CARGO_PKG_VERSION"))?)
    }

    /// The person's `senate` command: `~/.local/bin` when it is there.
    fn cli_dir() -> Option<PathBuf> {
        dirs::home_dir()
            .map(|home| home.join(".local").join("bin"))
            .filter(|dir| dir.is_dir())
    }

    /// `/Applications/Senate.app` when it is there.
    fn app_path() -> Option<PathBuf> {
        let app = PathBuf::from("/Applications/Senate.app");
        (cfg!(target_os = "macos") && app.is_dir()).then_some(app)
    }

    fn own_cdhash() -> Option<[u8; 20]> {
        #[cfg(target_os = "macos")]
        {
            crate::app_confirmation::macos::own_daemon_cdhash()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    /// The latest official release.
    pub(super) async fn latest(locale: Locale) -> anyhow::Result<Version> {
        let tag = crate::update::latest_tag(&Source::official(), locale).await?;
        Ok(crate::update::normalize_tag(&tag, locale)?.1)
    }

    impl Front {
        /// The new daemon is up: settle a pending swap to it.
        pub(crate) fn settle_update(&self) {
            let home = &self.update.home;
            let record = match UpdateStateRecord::load(home) {
                Ok(record) => record,
                Err(error) => {
                    tracing::warn!(%error, "reading the update record");
                    return;
                }
            };
            let UpdatePhase::Swapped { version, .. } = &record.phase else {
                return;
            };
            let Ok(current) = current() else {
                return;
            };
            match engine::settle_after_restart(home, &current) {
                Ok(true) => tracing::info!(version = %current, "the Senate update is in place"),
                Ok(false) => tracing::warn!(
                    installed = %version,
                    running = %current,
                    "a Senate update is installed but this senated runs another version; restart the service (senate setup service restart)"
                ),
                Err(error) => tracing::warn!(%error, "settling the Senate update"),
            }
        }

        /// Install a release on this machine, `trigger` asking.
        pub(super) async fn install(
            &self,
            trigger: Trigger,
            version: Option<String>,
        ) -> anyhow::Result<UnifiedOutcome> {
            let facts = self.update.facts();
            let reason = facts.clamp_reason();
            if let Some(reason) = reason.filter(|reason| {
                !matches!(reason, crate::update::ClampReason::NotMacos)
                    || trigger.requires_official()
            }) {
                anyhow::bail!("{}; nothing was changed", reason.describe());
            }
            let locale = self.update.locale;
            let options = UnifiedOptions {
                home: self.update.home.clone(),
                trigger,
                version,
                current: current()?,
                source: Source::official(),
                target: Target::current(locale)?,
                cli_dir: cli_dir(),
                app_path: app_path(),
                app_running: None,
                running_daemon_cdhash: own_cdhash(),
                official_macos: reason.is_none(),
                now: chrono::Utc::now().timestamp(),
                locale,
            };
            // The engine's future is not `Send` (its progress callback):
            // it runs on a thread of its own, on this runtime.
            let runtime = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                runtime.block_on(engine::apply_unified_release(&options, &mut |_| {}))
            })
            .await
            .map_err(|error| anyhow::anyhow!("the update stopped: {error}"))?
        }

        /// `notify`: look for the latest release and record it.
        pub(super) async fn notify_check(&self) -> anyhow::Result<()> {
            let home = self.update.home.clone();
            let record = engine::check_latest(
                &home,
                &Source::official(),
                &current()?,
                chrono::Utc::now().timestamp(),
                self.update.locale,
            )
            .await?;
            if let UpdatePhase::Available { version } = &record.phase {
                tracing::info!(%version, "a newer Senate release is available (senate update)");
            }
            Ok(())
        }

        /// `auto`: install the latest release once it soaked, and restart
        /// onto it once the machine has been idle a minute.
        pub(super) async fn auto_update(
            self: &Arc<Self>,
            record: &UpdateStateRecord,
        ) -> anyhow::Result<()> {
            if let UpdatePhase::Swapped { version, .. } = &record.phase {
                // Installed by this daemon and waiting: the drain is on it.
                let running = current()?;
                if Version::parse(version).is_ok_and(|v| v > running)
                    && service_restarts_on_exit(&self.update.home)
                {
                    self.drain_then_restart(AUTO_IDLE);
                }
                return Ok(());
            }
            let Ok(_apply) = self.update.apply.clone().try_lock_owned() else {
                return Ok(());
            };
            match Box::pin(self.install(Trigger::Auto, None)).await? {
                UnifiedOutcome::UpToDate { .. } => {}
                UnifiedOutcome::Soaking {
                    version,
                    remaining_secs,
                } => {
                    tracing::info!(%version, remaining_secs, "a Senate release waits out its day before it installs");
                }
                UnifiedOutcome::Swapped(reply) => {
                    tracing::info!(version = %reply.version, "installed a Senate update");
                    if service_restarts_on_exit(&self.update.home) {
                        self.drain_then_restart(AUTO_IDLE);
                    } else {
                        tracing::warn!("no service restarts senated: restart it to run the update");
                    }
                }
            }
            Ok(())
        }

        /// `update_apply` from this machine's person (its socket, its app,
        /// or a paired device).
        pub(crate) async fn on_update_apply(
            self: &Arc<Self>,
            version: Option<String>,
            restart: bool,
            machines: Vec<String>,
        ) -> Result<UpdateApplyReply, IpcError> {
            let bad = |error: anyhow::Error| IpcError::bad_request(format!("{error:#}"));
            if self.hub.is_some() && !machines.is_empty() {
                return Err(IpcError::bad_request(
                    "a compute node updates only itself; update other machines from the control plane",
                ));
            }
            let running = current().map_err(bad)?;
            let plan = plan_fleet(
                &machines,
                self.machines.local(),
                &self.machines.online_names(),
            );
            let mut notes = Vec::new();
            let mut phase = UpdatePhase::Idle;
            let mut restart_required = false;
            let mut staged_app_path = None;
            let mut installed: Option<Version> = None;

            // This machine first.
            if plan.local {
                let Ok(_apply) = self.update.apply.clone().try_lock_owned() else {
                    return Err(IpcError::bad_request(
                        "a Senate update is already in progress here",
                    ));
                };
                let record = UpdateStateRecord::load(&self.update.home).map_err(bad)?;
                if let UpdatePhase::Swapped {
                    version: waiting, ..
                } = &record.phase
                {
                    // Installed already; only the restart is left.
                    installed = Version::parse(waiting).ok();
                    restart_required = true;
                    phase = record.phase.clone();
                    notes.push(format!(
                        "Senate {waiting} is installed and waits for senated to restart"
                    ));
                } else {
                    match Box::pin(self.install(Trigger::Manual, version.clone()))
                        .await
                        .map_err(bad)?
                    {
                        UnifiedOutcome::UpToDate { latest } => {
                            notes.push(format!(
                                "this machine runs {running}, the latest release ({latest})"
                            ));
                        }
                        UnifiedOutcome::Soaking { version, .. } => {
                            // A person's update does not soak; never here.
                            notes.push(format!("{version} was not installed"));
                        }
                        UnifiedOutcome::Swapped(reply) => {
                            installed = Version::parse(&reply.version).ok();
                            restart_required = reply.restart_required;
                            phase = reply.phase;
                            staged_app_path = reply.staged_app_path;
                            notes.extend(reply.notes);
                        }
                    }
                }
                self.update.refresh_info(None);
            }

            // The version the fleet goes to.
            let target = match (&installed, &version, plan.nodes.is_empty()) {
                (_, _, true) => installed.clone(),
                (Some(installed), _, false) => Some(installed.clone()),
                (None, Some(asked), false) => Some(
                    crate::update::normalize_tag(asked, self.update.locale)
                        .map_err(bad)?
                        .1,
                ),
                (None, None, false) => Some(latest(self.update.locale).await.map_err(bad)?),
            };

            if let Some(target) = &target {
                for node in &plan.nodes {
                    let facts = self.machines.update_facts(node);
                    let step = node_step(
                        target,
                        &running,
                        facts.as_ref().map(|(v, update)| (v.as_str(), *update)),
                    );
                    notes.push(match step {
                        NodeStep::Offline => format!("{node}: not connected; not updated"),
                        NodeStep::Older => format!(
                            "{node}: node is on older Senate; update once locally first (senate update on {node})"
                        ),
                        NodeStep::UpToDate => format!("{node}: already runs {target} or newer"),
                        NodeStep::Queued => format!(
                            "{node}: queued next; it is updated once this control plane runs {target} (ask again after it restarts)"
                        ),
                        NodeStep::Send => self.update_node(node, target, restart).await,
                    });
                }
            }

            // The restart, once quiet.
            if plan.local && restart && restart_required {
                if !service_restarts_on_exit(&self.update.home) {
                    notes.push(
                        "no service runs this senated (senate setup service install): restart it yourself to run the update".into(),
                    );
                } else {
                    match self.restart_when_quiet().await {
                        Ok(()) => notes.push(
                            "senated restarts onto it now; hosted sessions keep running".into(),
                        ),
                        Err(blockers) => {
                            notes.push(format!(
                                "senated restarts by itself once this machine is quiet; waiting for: {}",
                                blockers
                                    .iter()
                                    .map(ToString::to_string)
                                    .collect::<Vec<_>>()
                                    .join("; ")
                            ));
                        }
                    }
                }
            }
            Ok(UpdateApplyReply {
                version: target
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| running.to_string()),
                phase,
                restart_required,
                staged_app_path,
                notes,
            })
        }

        /// Ask node `node` to install `target`: one line for the reply.
        async fn update_node(&self, node: &str, target: &Version, restart: bool) -> String {
            let request = Request::UpdateApply {
                version: Some(target.to_string()),
                restart,
                machines: Vec::new(),
            };
            let reply = self
                .forward(node, request, false, Duration::from_secs(90))
                .await;
            if !reply.ok {
                let why = reply
                    .error
                    .map(|error| error.message)
                    .unwrap_or_else(|| "no answer".into());
                return format!("{node}: not updated: {why}");
            }
            match reply
                .result
                .and_then(|value| serde_json::from_value::<UpdateApplyReply>(value).ok())
            {
                Some(answer) => {
                    let mut line = format!("{node}: installing {}", answer.version);
                    for note in answer.notes {
                        line.push_str("; ");
                        line.push_str(&note);
                    }
                    line
                }
                None => format!("{node}: accepted {target}"),
            }
        }

        /// A control plane's `update_apply` on this compute node: checked
        /// here ([`node_gate`], [`remote_target`]), then installed in the
        /// background, so the node answers before it restarts.
        pub(crate) async fn on_node_update_apply(
            self: &Arc<Self>,
            version: Option<String>,
            restart: bool,
            machines: &[String],
            (user_verified, caller_is_agent): (bool, bool),
        ) -> Result<Reply, String> {
            let policy = self.update.policy().map_err(|error| format!("{error:#}"))?;
            node_gate(&policy, user_verified, caller_is_agent, machines)?;
            if let Some(last) = *lock(&self.update.remote_accepted)
                && last.elapsed() < REMOTE_INTERVAL
            {
                return Err(
                    "an update from the control plane was accepted here a moment ago; try again later"
                        .into(),
                );
            }
            let Ok(apply) = self.update.apply.clone().try_lock_owned() else {
                return Err("a Senate update is already in progress here".into());
            };
            let running = current().map_err(|error| error.to_string())?;
            let latest = latest(self.update.locale)
                .await
                .map_err(|error| format!("looking up the latest release here: {error:#}"))?;
            let target = remote_target(&running, version.as_deref(), &latest)?;
            let record =
                UpdateStateRecord::load(&self.update.home).map_err(|error| error.to_string())?;
            record
                .ensure_can_stage()
                .map_err(|error| error.to_string())?;
            record
                .check_target(&target, &running, Trigger::Remote)
                .map_err(|error| error.to_string())?;
            *lock(&self.update.remote_accepted) = Some(Instant::now());
            tracing::info!(version = %target, "installing a Senate update for the control plane");
            let front = self.clone();
            let version = target.to_string();
            tokio::spawn(async move {
                let _apply = apply;
                match Box::pin(front.install(Trigger::Remote, Some(version))).await {
                    Ok(UnifiedOutcome::Swapped(reply)) => {
                        tracing::info!(version = %reply.version, "installed a Senate update for the control plane");
                        front.update.refresh_info(None);
                        if restart && service_restarts_on_exit(&front.update.home) {
                            front.drain_then_restart(PERSON_QUIET);
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(error = %format!("{error:#}"), "the control plane's update failed here");
                        front.update.refresh_info(None);
                    }
                }
            });
            Ok(Reply::ok(&UpdateApplyReply {
                version: target.to_string(),
                phase: UpdatePhase::Available {
                    version: target.to_string(),
                },
                restart_required: true,
                staged_app_path: None,
                notes: vec![format!(
                    "{} installs {target} now{}",
                    self.machines.local(),
                    if restart {
                        " and restarts once quiet"
                    } else {
                        ""
                    }
                )],
            }))
        }
    }
}

#[cfg(not(any(feature = "updater", test)))]
impl Front {
    pub(crate) fn settle_update(&self) {}

    pub(crate) async fn on_update_apply(
        self: &Arc<Self>,
        _version: Option<String>,
        _restart: bool,
        _machines: Vec<String>,
    ) -> Result<UpdateApplyReply, IpcError> {
        Err(IpcError::bad_request(
            "this senated was built without the updater; run `senate update` from your own terminal",
        ))
    }

    pub(crate) async fn on_node_update_apply(
        self: &Arc<Self>,
        _version: Option<String>,
        _restart: bool,
        _machines: &[String],
        _caller: (bool, bool),
    ) -> Result<Reply, String> {
        Err("this senated was built without the updater".into())
    }
}

#[cfg(test)]
#[path = "update_tests.rs"]
mod tests;
