//! The facade the native apps call, exported with UniFFI.
//!
//! [`AppCore`] owns a tokio runtime on background threads and, once
//! [`AppCore::start`]ed, a [`Driver`] holding the daemon's `watch` stream.
//! Every change reaches the app as a full [`AppState`] snapshot through its
//! [`CoreListener`]; the app keeps no state of its own beyond drafts.
//!
//! Every exported call returns quickly: actions are `async` (they run on
//! the core's runtime; the foreign side awaits them), the rest only spawn
//! work or read what is already in memory. Listener calls arrive on the
//! core's threads; the app hops to its UI thread itself.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::Utc;
use senate_core::alias::AliasName;
use senate_core::{Address, CommitteeId, EventId, Locale, Mention, Seq};
use senate_machine::Paths;
use senate_machine::approvals::{Approval, Decision};
use senate_machine::ipc::{
    DefaultSecretary, DefaultSecretaryState, DeskDecision, DeskItemDetail, DeskOutcome,
    EnsureAction, Request, SessionRow, SessionSelector, ThreadReply, TimelineDirection,
    TimelineReply,
};
use tokio::runtime::{Handle, Runtime};

use crate::activity::{ActivityListener, CommitteeThreadPage};
use crate::link::{Backoff, Driver, Link, Sink};
use crate::model::{self, Action, Failure, Model, Refresh};
use crate::names;
use crate::reads::{self, ConferenceDetailView, DeskItemView, DeskOutcomeView, ThreadView};
use crate::state::{
    AppState, ApprovalRequest, ConferenceSummaryView, HostedSession, conference_summary_view,
};
use crate::text;
use crate::timeline::{self, TimelineDelta, TimelinePage};

/// Why a call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum CoreError {
    /// An action before [`AppCore::start`]. The app words this itself.
    #[error("the core is not started")]
    NotStarted,
    /// [`AppCore::start`] a second time. The app words this itself.
    #[error("the core is already started")]
    AlreadyStarted,
    /// The arguments are wrong (an empty reply, a bad committee id);
    /// `message` is in the app's language.
    #[error("{message}")]
    Invalid { message: String },
    /// The daemon refused, or could not be reached; `message` is the
    /// daemon's own, or the core's in the app's language.
    #[error("{message}")]
    Failed { message: String },
    /// The Senate home or `senate.toml` cannot be read, or the runtime
    /// cannot start. These are diagnostics and stay in English.
    #[error("{message}")]
    Setup { message: String },
    /// What the person acted on changed before it was done (a proposal
    /// revised or resolved meanwhile): read it again. `message` is in the
    /// app's language.
    #[error("{message}")]
    Stale { message: String },
}

/// Told how a file transfer goes, on the core's threads: the bytes moved
/// so far of the total. Implementations should hand off to their UI thread
/// and return.
#[uniffi::export(callback_interface)]
pub trait TransferListener: Send + Sync {
    fn on_progress(&self, transferred_bytes: u64, total_bytes: u64);
}

/// A file fetched from a session's machine ([`AppCore::session_fetch_file`]).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FetchedSessionFile {
    /// Where it is on this device.
    pub local_path: String,
    /// Its name on the session's machine.
    pub name: String,
    pub size: u64,
}

/// A transfer's progress, told to its listener at most once a percent and
/// at its end.
struct Progress {
    listener: Option<Box<dyn TransferListener>>,
    last: Option<u64>,
}

impl Progress {
    fn new(listener: Option<Box<dyn TransferListener>>) -> Self {
        Self {
            listener,
            last: None,
        }
    }

    fn report(&mut self, transferred: u64, total: u64) {
        let Some(listener) = &self.listener else {
            return;
        };
        let percent = transferred.saturating_mul(100) / total.max(1);
        if self.last != Some(percent) || transferred == total {
            self.last = Some(percent);
            listener.on_progress(transferred, total);
        }
    }
}

/// A new file (0600) in `directory` for a fetched `name`: its own name when
/// that is free, else with a number added.
fn new_file(
    directory: &std::path::Path,
    name: &str,
) -> std::io::Result<(std::fs::File, std::path::PathBuf)> {
    let name = std::path::Path::new(name)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| senate_machine::transfer::valid_name(name))
        .unwrap_or("file");
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, Some(extension)),
        _ => (name, None),
    };
    for attempt in 0..1000 {
        let candidate = match (attempt, extension) {
            (0, _) => name.to_owned(),
            (n, Some(extension)) => format!("{stem} {n}.{extension}"),
            (n, None) => format!("{stem} {n}"),
        };
        let path = directory.join(&candidate);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // `create_new` (O_EXCL) never follows a link in its place.
            options.mode(0o600);
        }
        match options.open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no free name for the fetched file",
    ))
}

impl AppCore {
    async fn drop_bytes(
        &self,
        session_id: String,
        name: String,
        bytes: Vec<u8>,
        from_terminal: bool,
        listener: Option<Box<dyn TransferListener>>,
    ) -> Result<String, CoreError> {
        let mut progress = Progress::new(listener);
        self.on_runtime(move |driver| async move {
            driver
                .link()
                .session_drop(
                    session_id,
                    name,
                    &bytes,
                    from_terminal,
                    move |sent, total| progress.report(sent, total),
                )
                .await
                .map_err(|error| Failure::Daemon(model::message(&error)))
        })
        .await
    }
}

/// What the app implements to hear from the core. Called on the core's
/// threads; implementations should hand off to their UI thread and return.
#[uniffi::export(foreign)]
pub trait CoreListener: Send + Sync {
    /// Everything the app shows, after any change.
    fn on_state(&self, state: AppState);
    /// A Codex approval request seen for the first time (for a notification);
    /// it is in the next [`AppState::approvals`] too.
    fn on_approval_requested(&self, approval: ApprovalRequest);
    /// Something came back to the person (an answer, a note, an escalation
    /// addressed to them): post a notification. The daemon posts none while
    /// the app is connected, so this is the only one.
    fn on_for_person(&self, note: PersonNote);
    /// A permission prompt waits in a hosted terminal, seen for the first
    /// time (for a notification); it is in the next
    /// [`AppState::sessions`] too.
    fn on_prompt_waiting(&self, session: HostedSession);
}

/// A note the person sent a session from the app, as the committee log
/// took it: the session's conversation shows it as a card with this
/// committee and seq once delivered.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SentNote {
    pub committee: String,
    pub seq: u64,
}

/// What to notify when something comes back to the person.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PersonNote {
    pub committee: String,
    /// The thread's root seq.
    pub thread: u64,
    /// `Senate · refund-v2`.
    pub title: String,
    /// `[senator::claude] answered: the first line`, in the app's
    /// language.
    pub body: String,
}

/// An answer to an approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ApprovalDecision {
    Allow,
    /// Allow, and stop asking for the same thing this session.
    AllowForSession,
    /// Refuse; the turn goes on.
    Deny,
    /// Refuse and interrupt the turn.
    DenyAndStop,
}

impl From<ApprovalDecision> for Decision {
    fn from(d: ApprovalDecision) -> Self {
        match d {
            ApprovalDecision::Allow => Decision::Allow,
            ApprovalDecision::AllowForSession => Decision::AllowForSession,
            ApprovalDecision::Deny => Decision::Deny,
            ApprovalDecision::DenyAndStop => Decision::Cancel,
        }
    }
}

/// What to run in a terminal for a Codex thread. The app runs it (the core
/// does not drive other apps): `apple_script` for Terminal.app, or `argv`
/// in `cwd` for any other terminal.
#[cfg(feature = "desktop")]
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TerminalCommand {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    /// `cd <cwd> && <argv>`, shell-quoted.
    pub shell_line: String,
    /// Opens a Terminal.app window running `shell_line`.
    pub apple_script: String,
}

/// What a bracketed id in a text names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MentionKind {
    /// A person: `[senator::alice]`.
    Senior,
    /// An agent: `[senator::claude]`.
    Junior,
    /// Whichever of a person's agents, the wildcard form of an agent's id.
    /// (Written out in a comment this would open a nested one in the generated
    /// Swift, so the example lives in the tests.)
    AnyAgent,
    /// `[speaker]`.
    Speaker,
    /// The Speaker answering for a senator: `[speaker::claude]`.
    SpeakerFor,
    /// `[committee]`.
    Committee,
    /// Someone who is not a senator: `[guest::chat/u_8f3a]`.
    Guest,
}

/// A piece of a text: plain words, or one mention.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct TextPart {
    /// As written (a mention with its brackets).
    pub text: String,
    /// `None` for plain words.
    pub mention: Option<MentionKind>,
    /// A mention as people are shown it: `senate-chair`, `alice`,
    /// `copilot (Speaker)` ([`crate::names`]). `None` for plain words.
    pub display: Option<String>,
    /// A mention's id, without brackets: `senator::claude-a956…`, what a
    /// reader copies into a tool. `None` for plain words.
    pub id: Option<String>,
}

/// Split `text` into plain words and mentions, in order, each mention with
/// the name people are shown on `committee` (the one the text belongs to;
/// `None` when there is none). Brackets that hold anything else (`[1]`,
/// `[draft]`) stay plain. The pieces' `text` joined give `text` back.
#[uniffi::export]
pub fn split_mentions(text: String, committee: Option<String>) -> Vec<TextPart> {
    let names = names::current();
    let committee = committee.and_then(|c| CommitteeId::new(c).ok());
    let mut parts = Vec::new();
    let mut at = 0;
    let plain = |s: &str| TextPart {
        text: s.to_string(),
        mention: None,
        display: None,
        id: None,
    };
    for found in Mention::scan(&text) {
        if found.range.start > at {
            parts.push(plain(&text[at..found.range.start]));
        }
        let written = &text[found.range.clone()];
        parts.push(TextPart {
            text: written.to_string(),
            mention: Some(kind_of(&found.mention, &names.people)),
            display: Some(names.display(&found.mention, committee.as_ref())),
            id: Some(names::id_of(written)),
        });
        at = found.range.end;
    }
    if at < text.len() {
        parts.push(plain(&text[at..]));
    }
    parts
}

/// Changes whenever what [`split_mentions`] knows of names does: the app
/// keeps split texts until it moves.
#[uniffi::export]
pub fn mention_names_version() -> u64 {
    names::version()
}

/// The Senate-themed working verb the TUI shows for a working turn
/// (`Deliberating…`, `审议中…`), so the app says the same. `seed` names the
/// session or turn (the same seed keeps the same rotation); `step` starts
/// at zero and advances once per 15 seconds; `locale` is the app's language
/// tag (`zh-Hans`, `en`), English when it is neither.
#[uniffi::export]
pub fn working_verb(seed: String, step: u64, locale: String) -> String {
    senate_machine::status::working_verb(&seed, step, locale_of(Some(&locale))).to_string()
}

/// Canonical short session name inside a committee section (e.g. `main`
/// instead of `commons::main` when inside `commons`; falls back to
/// `display_name` when committee-less or when no matching prefix exists).
#[uniffi::export]
pub fn short_session_name(display_name: String, committee: Option<String>) -> String {
    crate::tree::short_session_name(&display_name, committee.as_deref())
}

/// Whether `committee` is the Secretary's underlying committee (defaults to
/// `"office"` when `secretary_committee` is `None` or empty).
pub fn is_secretary_committee(
    committee: Option<String>,
    secretary_committee: Option<String>,
) -> bool {
    crate::tree::is_secretary_committee(committee.as_deref(), secretary_committee.as_deref())
}

/// Filter out the Secretary's committee from a list of committee names.
#[uniffi::export]
pub fn non_secretary_committees(
    committees: Vec<String>,
    secretary_committee: Option<String>,
) -> Vec<String> {
    crate::tree::filter_non_secretary_committees(&committees, secretary_committee.as_deref())
}

/// Filter committee groups for the sidebar/Committees list: hides the
/// Secretary's underlying committee, filters inactive/search-non-matching
/// sessions, and hides empty inactive or empty committee-less groups.
#[uniffi::export]
pub fn visible_committee_groups(
    groups: Vec<crate::tree::SessionGroup>,
    secretary_committee: Option<String>,
    show_inactive: bool,
    query: Option<String>,
) -> Vec<crate::tree::SessionGroup> {
    crate::tree::visible_committee_groups(
        &groups,
        secretary_committee.as_deref(),
        show_inactive,
        query.as_deref(),
    )
}

/// Project a canonical, prioritized, deduplicated [`crate::state::InboxFeed`]
/// from an [`AppState`] snapshot, optionally narrowed by `agent_filter` and `query`.
#[uniffi::export]
pub fn project_inbox_feed(
    state: AppState,
    agent_filter: Option<String>,
    query: Option<String>,
) -> crate::state::InboxFeed {
    state.project_inbox(agent_filter.as_deref(), query.as_deref())
}

/// Return the items of `feed` matching `filter`.
#[uniffi::export]
pub fn filter_inbox_items(
    feed: crate::state::InboxFeed,
    filter: crate::state::InboxFilter,
) -> Vec<crate::state::InboxItem> {
    feed.filtered(filter)
}

fn kind_of(mention: &Mention, people: &senate_core::People) -> MentionKind {
    match mention {
        Mention::Senator(p) if people.is_person(p) => MentionKind::Senior,
        Mention::Senator(_) => MentionKind::Junior,
        Mention::AnyAgent => MentionKind::AnyAgent,
        // The chair is a link to a role, as the Speaker is.
        Mention::Speaker | Mention::Chair => MentionKind::Speaker,
        Mention::SpeakerFor(_) => MentionKind::SpeakerFor,
        Mention::Committee => MentionKind::Committee,
        Mention::Guest(_) => MentionKind::Guest,
        // A qualified name looks like what it names.
        Mention::Locator(l) => match Mention::of(l.address()) {
            Some(inner) => kind_of(&inner, people),
            None => MentionKind::Junior,
        },
    }
}

/// Told what a timeline watch sees, on the core's threads.
#[uniffi::export(foreign)]
pub trait TimelineListener: Send + Sync {
    fn on_delta(&self, delta: TimelineDelta);
    /// The watch ended: the daemon closed it, a `reset` asked for a fresh
    /// read, or it failed (`error`).
    fn on_end(&self, error: Option<String>);
}

/// The core: a runtime, the Senate home, and the driver once started.
#[derive(uniffi::Object)]
pub struct AppCore {
    paths: Paths,
    /// Where the daemon is: this machine's socket, or a paired Mac.
    pub(crate) link: Link,
    runtime: Mutex<Option<Runtime>>,
    pub(crate) handle: Handle,
    locale: Mutex<Locale>,
    driver: OnceLock<Arc<Driver<ListenerSink>>>,
    /// The timeline watches running, by session id.
    watches: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    activity_watches: Mutex<HashMap<u64, tokio::task::JoinHandle<()>>>,
    next_activity_watch: AtomicU64,
    /// Per-device demo/privacy mode: hides every private committee from state,
    /// read queries, and notifications.
    hide_private: Arc<std::sync::atomic::AtomicBool>,
    /// Latest private committee and session index for suppressing notifications
    /// and filtering on-demand reads while `hide_private` is enabled.
    privacy: Arc<Mutex<PrivacyIndex>>,
}

#[derive(Default)]
struct PrivacyIndex {
    committees: std::collections::BTreeSet<String>,
    sessions: std::collections::BTreeSet<String>,
}

impl PrivacyIndex {
    fn update_from_model(&mut self, model: &Model) {
        self.committees.clear();
        self.sessions.clear();
        if let Some(status) = model.status.as_ref().filter(|_| model.online) {
            for p in &status.private_committees {
                if p.private {
                    self.committees.insert(p.committee.to_string());
                }
            }
            for s in &status.sessions {
                if s.committee()
                    .is_some_and(|c| self.committees.contains(c.as_str()))
                {
                    self.sessions.insert(s.session_id.clone());
                }
            }
        }
        for r in &model.roster {
            if r.private {
                self.committees.insert(r.committee.to_string());
            }
        }
        for row in model.sessions.iter().flat_map(|s| &s.rows) {
            if row
                .committee
                .as_ref()
                .is_some_and(|c| self.committees.contains(c.as_str()))
            {
                self.sessions.insert(row.session_id.clone());
            }
        }
    }
}

impl AppCore {
    /// A core reaching the daemon through `link`. Starts the runtime;
    /// connects nothing until [`AppCore::start`].
    pub(crate) fn with_link(
        paths: Paths,
        link: Link,
        language: Option<String>,
    ) -> Result<Arc<Self>, CoreError> {
        init_logging();
        crate::perf::start();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("senate-core")
            .enable_all()
            .build()
            .map_err(|e| CoreError::Setup {
                message: format!("starting the runtime: {e}"),
            })?;
        let locale = locale_of(language.as_deref());
        names::update(|n| n.locale = locale);
        Ok(Arc::new(Self {
            paths,
            link,
            handle: runtime.handle().clone(),
            runtime: Mutex::new(Some(runtime)),
            locale: Mutex::new(locale),
            driver: OnceLock::new(),
            watches: Mutex::default(),
            activity_watches: Mutex::default(),
            next_activity_watch: AtomicU64::new(1),
            hide_private: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            privacy: Arc::new(Mutex::new(PrivacyIndex::default())),
        }))
    }
}

#[uniffi::export]
impl AppCore {
    /// A core for the Senate home `senate_home` (where `bridge.sock` and
    /// `senate.toml` live); `None` or empty means `$SENATE_HOME`, else
    /// `~/.senate`. `language` is the app's language as a tag (`zh-Hans`,
    /// `en-US`): Chinese or English, and anything else, or `None`, is
    /// English. Starts the runtime; connects nothing until
    /// [`AppCore::start`].
    #[uniffi::constructor]
    pub fn new(
        senate_home: Option<String>,
        language: Option<String>,
    ) -> Result<Arc<Self>, CoreError> {
        let paths = match senate_home.filter(|h| !h.trim().is_empty()) {
            Some(home) => Paths::new(home),
            None => Paths::from_env().map_err(|e| CoreError::Setup {
                message: e.to_string(),
            })?,
        };
        let link = Link::new(paths.socket());
        Self::with_link(paths, link, language)
    }

    /// The Senate home in use.
    pub fn senate_home(&self) -> String {
        self.paths
            .socket()
            .parent()
            .map_or_else(String::new, |p| p.display().to_string())
    }

    /// Connect to the daemon and keep connecting: from now on every change
    /// is a [`CoreListener::on_state`]. The first one (offline, or online)
    /// follows within a moment.
    pub fn start(&self, listener: Arc<dyn CoreListener>) -> Result<(), CoreError> {
        let driver = Driver::new(
            self.link.clone(),
            ListenerSink::new(
                listener,
                Arc::clone(&self.hide_private),
                Arc::clone(&self.privacy),
            ),
            Backoff::default(),
            self.locale(),
        );
        self.driver
            .set(Arc::clone(&driver))
            .map_err(|_| CoreError::AlreadyStarted)?;
        self.handle.spawn(driver.run());
        Ok(())
    }

    /// Enable or disable per-device demo/privacy mode (`Hide Private`).
    /// Immediately re-projects and pushes state to the listener when started.
    pub fn set_hide_private(&self, hide: bool) {
        self.hide_private
            .store(hide, std::sync::atomic::Ordering::Relaxed);
        if let Some(driver) = self.driver.get() {
            driver.changed();
        }
    }

    /// Whether per-device demo/privacy mode (`Hide Private`) is currently on.
    pub fn hide_private(&self) -> bool {
        self.hide_private.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The current state, without waiting for the listener.
    pub fn snapshot(&self) -> AppState {
        let hide = self.hide_private();
        match self.driver.get() {
            Some(d) => AppState::from_model_with_privacy(&d.model(), Utc::now(), hide),
            None => AppState::from_model_with_privacy(&Model::new(self.locale()), Utc::now(), hide),
        }
    }

    /// Re-read every inbox, the approvals and the docket; the result arrives
    /// as state.
    pub fn refresh(&self) -> Result<(), CoreError> {
        let driver = Arc::clone(self.driver()?);
        self.handle.spawn(async move {
            driver.refresh(Refresh::Approvals).await;
            driver.refresh(Refresh::AllInboxes).await;
            driver.refresh(Refresh::Docket).await;
            driver.refresh_aliases(true).await;
            driver.changed();
        });
        Ok(())
    }

    /// While the daemon is unreachable, try again now rather than after the
    /// current wait (0.5 s doubling to 10 s).
    pub fn reconnect(&self) -> Result<(), CoreError> {
        self.driver()?.reconnect_now();
        Ok(())
    }

    /// Reply in a thread as the person (`senator::<person>`).
    pub async fn reply(
        &self,
        committee: String,
        thread: u64,
        body: String,
    ) -> Result<(), CoreError> {
        let committee = self.committee_id(&committee)?;
        if body.trim().is_empty() {
            return Err(CoreError::Invalid {
                message: text::empty_reply(self.locale()),
            });
        }
        self.act(Action::Answer {
            committee,
            thread: Seq(thread),
            body,
        })
        .await
    }

    /// Take the thread over: the daemon cancels queued deliveries of it to
    /// the agent.
    pub async fn take(&self, committee: String, thread: u64) -> Result<(), CoreError> {
        let committee = self.committee_id(&committee)?;
        self.act(Action::Take {
            committee,
            thread: Seq(thread),
        })
        .await
    }

    /// The person has seen the thread up to `seen` (its `updated` seq, or the
    /// last event they were shown): read state on this machine, nothing is
    /// appended to the log. Replying and taking mark it too.
    pub async fn mark_read(
        &self,
        committee: String,
        thread: u64,
        seen: u64,
    ) -> Result<(), CoreError> {
        let committee = self.committee_id(&committee)?;
        self.act(Action::MarkRead {
            committee,
            thread: Seq(thread),
            seen: Seq(seen),
        })
        .await
    }

    /// Archive the thread, as the person.
    pub async fn close(&self, committee: String, thread: u64) -> Result<(), CoreError> {
        let committee = self.committee_id(&committee)?;
        self.act(Action::Close {
            committee,
            thread: Seq(thread),
        })
        .await
    }

    /// Accept a delivered task thread awaiting verification and archive/close it.
    pub async fn accept(&self, committee: String, thread: u64) -> Result<(), CoreError> {
        let committee = self.committee_id(&committee)?;
        self.act(Action::Accept {
            committee,
            thread: Seq(thread),
        })
        .await
    }

    /// Set a committee alias for a senator the person runs (`senate alias`).
    pub async fn set_alias(
        &self,
        senator: String,
        alias: String,
        committee: Option<String>,
    ) -> Result<(), CoreError> {
        let senator = senator.trim().parse().map_err(|e| CoreError::Invalid {
            message: format!("senator: {e}"),
        })?;
        let alias = alias.trim().parse().map_err(|e| CoreError::Invalid {
            message: format!("alias: {e}"),
        })?;
        let committee = committee
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(|c| self.committee_id(c))
            .transpose()?;
        self.act(Action::SetAlias {
            senator,
            alias,
            committee,
        })
        .await
    }

    /// Answer an approval request. The first answer wins across the TUI,
    /// the app and any chat platform; a late one fails with the daemon's
    /// reason.
    /// `user_verified`: the person verified themselves on this device just
    /// now (Face ID, Touch ID); a paired Mac needs it for this.
    #[uniffi::method(default(user_verified = false))]
    pub async fn approve(
        &self,
        id: String,
        decision: ApprovalDecision,
        user_verified: bool,
    ) -> Result<(), CoreError> {
        self.act_as(
            user_verified,
            Action::Approve {
                id,
                decision: decision.into(),
            },
        )
        .await
    }

    /// One thread, root first, read as the person: showing it marks it
    /// seen up to its last event, and the inboxes on its committee are read
    /// again afterwards (the result arrives as state).
    pub async fn thread(&self, committee: String, thread: u64) -> Result<ThreadView, CoreError> {
        let committee = self.committee_id(&committee)?;
        let request = Request::Thread {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
            thread: Seq(thread),
            mark_seen: true,
        };
        let locale = self.locale();
        let reply: ThreadReply = self
            .on_runtime(move |driver| async move {
                let reply = driver.read::<ThreadReply>(&request).await;
                if reply.is_ok() {
                    // Its read state changed: the inboxes follow, in the
                    // background, so the thread shows without waiting.
                    let again = Arc::clone(&driver);
                    tokio::spawn(async move { again.refresh_committee(&committee).await });
                }
                reply
            })
            .await?;
        let person = self
            .driver()?
            .model()
            .senates()
            .next()
            .map(|s| s.person.clone());
        Ok(reads::thread_view(reply, person.as_ref(), locale))
    }

    /// The thread as [`AppCore::thread`] shows it, without reading it: the
    /// read marker does not move. For a link resolving its target, and a
    /// thread shown by a link the person did not click.
    pub async fn thread_peek(
        &self,
        committee: String,
        thread: u64,
    ) -> Result<ThreadView, CoreError> {
        let committee = self.committee_id(&committee)?;
        let request = Request::Thread {
            session: SessionSelector::default(),
            committee: Some(committee),
            thread: Seq(thread),
            mark_seen: false,
        };
        let locale = self.locale();
        let reply: ThreadReply = self
            .on_runtime(move |driver| async move { driver.read::<ThreadReply>(&request).await })
            .await?;
        let person = self
            .driver()?
            .model()
            .senates()
            .next()
            .map(|s| s.person.clone());
        Ok(reads::thread_view(reply, person.as_ref(), locale))
    }

    pub async fn desk_item(&self, committee: String, seq: u64) -> Result<DeskItemView, CoreError> {
        let committee = self.committee_id(&committee)?;
        let request = Request::DeskItem {
            committee,
            seq: Seq(seq),
        };
        let detail: DeskItemDetail = self
            .on_runtime(move |driver| async move { driver.read(&request).await })
            .await?;
        let person = self
            .driver()?
            .model()
            .senates()
            .next()
            .map(|s| s.person.clone());
        Ok(reads::desk_item_view(
            detail,
            person.as_ref(),
            self.locale(),
        ))
    }

    /// Keep this ID across retries of a single decision.
    pub fn new_desk_action_id(&self) -> String {
        EventId::new().to_string()
    }

    /// Decide a desk item: forward, refuse with a reason, answer as the
    /// Speaker, or close it ([`crate::reads::DeskChoice`]); what is allowed
    /// is the item's `actions`. `user_verified` as for [`Self::approve`].
    #[uniffi::method(default(user_verified = false))]
    pub async fn desk_decide(
        &self,
        committee: String,
        seq: u64,
        item_id: String,
        id: String,
        decision: crate::reads::DeskChoice,
        user_verified: bool,
    ) -> Result<DeskOutcomeView, CoreError> {
        let committee = self.committee_id(&committee)?;
        let event_id = |value: &str| {
            value
                .parse::<EventId>()
                .map_err(|error| CoreError::Invalid {
                    message: error.to_string(),
                })
        };
        let item_id = event_id(&item_id)?;
        let id = event_id(&id)?;
        let decision = DeskDecision::from(decision);
        let request = Request::DeskDecide {
            committee,
            seq: Seq(seq),
            item_id,
            id,
            decision,
        };
        let outcome: DeskOutcome = self
            .on_runtime_as(user_verified, move |driver| async move {
                let outcome = driver.read(&request).await?;
                tokio::spawn(async move { driver.refresh_desk().await });
                Ok(outcome)
            })
            .await?;
        Ok(DeskOutcomeView::new(outcome, self.locale()))
    }

    /// Forward-and-authorize several desk requests at once, each sealed to
    /// the request event the person saw (`item_id`) with its own decision
    /// `id` (a retry is the same decision): one confirmation for all, at
    /// most [`senate_machine::ipc::DESK_BATCH_MAX`]. Each item comes back
    /// with its outcome or its error, in the order given. `user_verified`
    /// as for [`Self::approve`].
    #[uniffi::method(default(note = None, user_verified = false))]
    pub async fn desk_approve_batch(
        &self,
        items: Vec<DeskBatchItemInput>,
        note: Option<String>,
        user_verified: bool,
    ) -> Result<Vec<DeskBatchResultView>, CoreError> {
        if items.is_empty() || items.len() > senate_machine::ipc::DESK_BATCH_MAX {
            return Err(CoreError::Invalid {
                message: format!(
                    "a batched approval covers 1 to {} desk requests",
                    senate_machine::ipc::DESK_BATCH_MAX
                ),
            });
        }
        let event_id = |value: &str| {
            value
                .parse::<EventId>()
                .map_err(|error| CoreError::Invalid {
                    message: error.to_string(),
                })
        };
        let items = items
            .iter()
            .map(|item| {
                Ok(senate_machine::ipc::DeskBatchItem {
                    committee: self.committee_id(&item.committee)?,
                    seq: Seq(item.seq),
                    item_id: event_id(&item.item_id)?,
                    id: event_id(&item.id)?,
                })
            })
            .collect::<Result<Vec<_>, CoreError>>()?;
        let request = Request::DeskApproveBatch {
            items,
            note: note.filter(|n| !n.trim().is_empty()),
        };
        let reply: senate_machine::ipc::DeskBatchReply = self
            .on_runtime_as(user_verified, move |driver| async move {
                let reply = driver.read(&request).await?;
                tokio::spawn(async move { driver.refresh_desk().await });
                Ok(reply)
            })
            .await?;
        let locale = self.locale();
        Ok(reply
            .results
            .into_iter()
            .map(|result| DeskBatchResultView {
                committee: result.committee.to_string(),
                seq: result.seq.0,
                outcome: result
                    .outcome
                    .map(|outcome| DeskOutcomeView::new(outcome, locale)),
                error: result.error,
            })
            .collect())
    }

    /// The machine's default secretary, as it stands: where it sits, its
    /// senator once there is one, and its state. Changes nothing.
    pub async fn default_secretary(&self) -> Result<SecretaryView, CoreError> {
        let s: DefaultSecretary = self
            .on_runtime(|driver| async move { driver.read(&Request::DefaultSecretary).await })
            .await?;
        Ok(s.into())
    }

    /// Make sure the default secretary is running, as the person: start it
    /// (none yet), resume it (paused) or restore it (its terminal ended).
    /// It may take as long as a spawn. Refused, with the daemon's message,
    /// when it was stopped on purpose or its seat is someone else's.
    #[uniffi::method(default(user_verified = false))]
    pub async fn ensure_secretary(&self, user_verified: bool) -> Result<SecretaryView, CoreError> {
        let s: DefaultSecretary = self
            .on_runtime_as(user_verified, |driver| async move {
                driver.read(&Request::EnsureSecretary).await
            })
            .await?;
        Ok(s.into())
    }

    /// Enable or disable the local `[desk].unsafe_ignore_execution_auth` opt-in
    /// receiver bypass (enabling requires Touch ID / confirmed app call).
    #[uniffi::method(default(user_verified = false))]
    pub async fn set_unsafe_ignore_execution_auth(
        &self,
        enabled: bool,
        user_verified: bool,
    ) -> Result<bool, CoreError> {
        let reply: senate_machine::ipc::UnsafeModeReply = self
            .on_runtime_as(user_verified, move |driver| async move {
                let reply = driver.read(&Request::SetUnsafeMode { enabled }).await?;
                tokio::spawn(async move { driver.refresh_status().await });
                Ok(reply)
            })
            .await?;
        Ok(reply.enabled)
    }

    /// Replace the person's own profile card (`document` is a JSON object,
    /// or `null` to clear it), as the person: the app has already asked
    /// them. The daemon checks the caller and the card's limits.
    pub async fn set_profile_card(&self, document: String) -> Result<(), CoreError> {
        let request = Request::SetCard {
            session: SessionSelector::default(),
            target: senate_machine::ipc::CardTarget::Own,
            document,
        };
        self.on_runtime(
            move |driver| async move { driver.read::<serde_json::Value>(&request).await },
        )
        .await?;
        Ok(())
    }

    /// The archived committees, by name (`senate committees --archived`):
    /// what "Show archived" lists. The roster leaves them out.
    pub async fn archived_committees(&self) -> Result<Vec<String>, CoreError> {
        let list: Vec<senate_core::CommitteeId> = self
            .on_runtime(|driver| async move { driver.read(&Request::ArchivedCommittees).await })
            .await?;
        let hide = self.hide_private();
        let hidden = self
            .privacy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .committees
            .clone();
        Ok(list
            .into_iter()
            .map(|c| c.to_string())
            .filter(|c| !(hide && hidden.contains(c)))
            .collect())
    }

    /// Open a committee on the server (optionally directly as private).
    pub async fn open_committee(&self, committee: String, private: bool) -> Result<(), CoreError> {
        let committee = self.committee_id(&committee)?;
        self.on_runtime(move |driver| async move {
            let _: serde_json::Value = driver
                .read(&Request::OpenCommittee { committee, private })
                .await?;
            driver.refresh(crate::model::Refresh::Roster).await;
            Ok(())
        })
        .await
    }

    /// Read a committee's visibility (public vs private, owner, members).
    pub async fn committee_visibility(
        &self,
        committee: String,
    ) -> Result<crate::state::PrivateCommitteeInfo, CoreError> {
        let committee = self.committee_id(&committee)?;
        let info: senate_core::api::CommitteeVisibilityInfo = self
            .on_runtime(move |driver| async move {
                driver
                    .read(&Request::CommitteeVisibility { committee })
                    .await
            })
            .await?;
        Ok(info.into())
    }

    /// Make a committee private (tightening: immediate `Operator` level).
    pub async fn make_committee_private(
        &self,
        committee: String,
    ) -> Result<crate::state::PrivateCommitteeInfo, CoreError> {
        let committee = self.committee_id(&committee)?;
        let info: senate_core::api::CommitteeVisibilityInfo = self
            .on_runtime(move |driver| async move {
                let info = driver
                    .read(&Request::SetCommitteeVisibility {
                        committee,
                        action: senate_machine::ipc::CommitteeVisibilityOp::MakePrivate,
                        id: None,
                    })
                    .await?;
                driver.refresh(crate::model::Refresh::Roster).await;
                Ok(info)
            })
            .await?;
        Ok(info.into())
    }

    /// Make a private committee public (widening: `Presence` level, Touch ID / Face ID).
    #[uniffi::method(default(user_verified = false))]
    pub async fn make_committee_public(
        &self,
        committee: String,
        user_verified: bool,
    ) -> Result<crate::state::PrivateCommitteeInfo, CoreError> {
        let committee = self.committee_id(&committee)?;
        let info: senate_core::api::CommitteeVisibilityInfo = self
            .on_runtime_as(user_verified, move |driver| async move {
                let info = driver
                    .read(&Request::SetCommitteeVisibility {
                        committee,
                        action: senate_machine::ipc::CommitteeVisibilityOp::MakePublic,
                        id: None,
                    })
                    .await?;
                driver.refresh(crate::model::Refresh::Roster).await;
                Ok(info)
            })
            .await?;
        Ok(info.into())
    }

    /// Add a person to a private committee's allowlist (widening: `Presence` level).
    #[uniffi::method(default(user_verified = false))]
    pub async fn add_private_member(
        &self,
        committee: String,
        member: String,
        user_verified: bool,
    ) -> Result<crate::state::PrivateCommitteeInfo, CoreError> {
        let committee = self.committee_id(&committee)?;
        let member = senate_core::Name::new(member.trim()).map_err(|e| CoreError::Invalid {
            message: e.to_string(),
        })?;
        let info: senate_core::api::CommitteeVisibilityInfo = self
            .on_runtime_as(user_verified, move |driver| async move {
                let info = driver
                    .read(&Request::SetCommitteeVisibility {
                        committee,
                        action: senate_machine::ipc::CommitteeVisibilityOp::AddMember { member },
                        id: None,
                    })
                    .await?;
                driver.refresh(crate::model::Refresh::Roster).await;
                Ok(info)
            })
            .await?;
        Ok(info.into())
    }

    /// Remove a person from a private committee's allowlist (tightening: `Operator` level).
    pub async fn remove_private_member(
        &self,
        committee: String,
        member: String,
    ) -> Result<crate::state::PrivateCommitteeInfo, CoreError> {
        let committee = self.committee_id(&committee)?;
        let member = senate_core::Name::new(member.trim()).map_err(|e| CoreError::Invalid {
            message: e.to_string(),
        })?;
        let info: senate_core::api::CommitteeVisibilityInfo = self
            .on_runtime(move |driver| async move {
                let info = driver
                    .read(&Request::SetCommitteeVisibility {
                        committee,
                        action: senate_machine::ipc::CommitteeVisibilityOp::RemoveMember { member },
                        id: None,
                    })
                    .await?;
                driver.refresh(crate::model::Refresh::Roster).await;
                Ok(info)
            })
            .await?;
        Ok(info.into())
    }

    /// Remove `senator` from `committee` and release its aliases there
    /// (`senate senator unseat`).
    #[uniffi::method(default(user_verified = false))]
    pub async fn unseat_senator(
        &self,
        committee: String,
        senator: String,
        user_verified: bool,
    ) -> Result<(), CoreError> {
        let committee = self.committee_id(&committee)?;
        let senator: senate_core::SenatorName =
            senator
                .trim()
                .parse()
                .map_err(|e: senate_core::SenatorNameError| CoreError::Invalid {
                    message: e.to_string(),
                })?;
        let request = Request::SetCommitteeSeat {
            committee,
            request: senate_core::api::SetCommitteeSeat {
                senator,
                action: senate_core::CommitteeSeatAction::Unseat,
                id: senate_core::EventId::new(),
                acted_by: None,
                duty: None,
                keep_alias: false,
            },
        };
        self.on_runtime_as(user_verified, move |driver| async move {
            let _: senate_core::api::CommitteeSeatInfo = driver.read(&request).await?;
            driver.refresh(crate::model::Refresh::Sessions).await;
            driver.refresh(crate::model::Refresh::Roster).await;
            driver.refresh(crate::model::Refresh::Aliases).await;
            Ok(())
        })
        .await
    }

    /// Unarchive a committee, as the person (`senate committees unarchive
    /// <name>`): the Speaker in person only, which the server checks. The
    /// roster is read again after.
    pub async fn unarchive_committee(&self, committee: String) -> Result<(), CoreError> {
        let committee =
            senate_core::CommitteeId::new(committee.trim()).map_err(|e| CoreError::Invalid {
                message: e.to_string(),
            })?;
        self.on_runtime(|driver| async move {
            let _: serde_json::Value = driver
                .read(&Request::ArchiveCommittee {
                    committee,
                    archived: false,
                    id: None,
                })
                .await?;
            driver.refresh(crate::model::Refresh::Roster).await;
            Ok(())
        })
        .await
    }

    /// Force Stop: end a hosted session's terminal at once, as the person
    /// (no checkpoint wait; the daemon still records its zero-token
    /// snapshot). Never forced past typing: the daemon spares a terminal someone
    /// is typing in, and says so.
    pub async fn stop_session(&self, label: String) -> Result<(), CoreError> {
        let senator = self.session_label(&label)?;
        self.act(Action::StopSession { senator }).await
    }

    /// Resume a stopped hosted session in the background (`senate session
    /// restore <label>`), with the model it last had.
    pub async fn restore_session(&self, label: String) -> Result<(), CoreError> {
        let senator = self.session_label(&label)?;
        self.act(Action::RestoreSession { senator }).await
    }

    /// Answer the permission prompt waiting in a hosted session's terminal
    /// (`senate session approve <label>`), as the person: allow once,
    /// always (`AllowForSession`) or deny. The daemon answers it as they
    /// would at the terminal and notes it in the committee log; it refuses
    /// a prompt it only saw on the screen, which is answered by attaching.
    #[uniffi::method(default(user_verified = false))]
    pub async fn approve_session(
        &self,
        label: String,
        decision: ApprovalDecision,
        user_verified: bool,
    ) -> Result<(), CoreError> {
        let senator = self.session_label(&label)?;
        self.act_as(
            user_verified,
            Action::ApproveSession {
                senator,
                decision: decision.into(),
            },
        )
        .await
    }

    /// Resume a paused hosted session where it was (`senate session resume
    /// <label>`).
    pub async fn resume_session(&self, label: String) -> Result<(), CoreError> {
        let senator = self.session_label(&label)?;
        self.act(Action::ResumeSession { senator }).await
    }

    /// The graceful Stop of a hosted session (`senate session stop <label>`):
    /// with `auto_checkpoint` it is asked to checkpoint (the daemon waits up
    /// to 30 s), a zero-token snapshot is recorded when it leaves none, its
    /// terminal stops and it is recorded paused; Resume brings it back.
    pub async fn pause_session(&self, label: String) -> Result<(), CoreError> {
        let senator = self.session_label(&label)?;
        self.act(Action::PauseSession { senator }).await
    }

    /// Say something to the senator of a session, as the person: a note
    /// to it in its committee's log (`senate ask --note`), which the daemon
    /// delivers to the session. Nothing is typed into its terminal.
    pub async fn say(&self, session_id: String, body: String) -> Result<SentNote, CoreError> {
        self.say_as(session_id, body, false).await
    }

    /// [`Self::say`] as a question: the session is asked for an answer,
    /// which comes back to the person in their inbox.
    pub async fn ask_session(
        &self,
        session_id: String,
        body: String,
    ) -> Result<SentNote, CoreError> {
        self.say_as(session_id, body, true).await
    }
}

impl AppCore {
    async fn say_as(
        &self,
        session_id: String,
        body: String,
        question: bool,
    ) -> Result<SentNote, CoreError> {
        let (to, committee) = {
            let driver = self.driver()?;
            let model = driver.model();
            let reply = model.sessions.as_ref();
            let hosted = reply
                .and_then(|r| r.rows.iter().find(|x| x.session_id == session_id))
                .map(|x| (x.primary.clone(), x.committee.clone()));
            let local = || {
                reply
                    .and_then(|r| r.local_rows.iter().find(|x| x.session_id == session_id))
                    .map(|x| (x.primary.clone(), x.committee.clone()))
            };
            hosted.or_else(local).ok_or_else(|| CoreError::Invalid {
                message: text::no_session(self.locale(), &session_id),
            })?
        };
        let committee = committee.ok_or_else(|| CoreError::Invalid {
            message: text::say_needs_committee(self.locale()),
        })?;
        if body.trim().is_empty() {
            return Err(CoreError::Invalid {
                message: text::empty_reply(self.locale()),
            });
        }
        let posted = self
            .on_runtime(move |driver| async move {
                driver
                    .act(Action::Say {
                        committee,
                        to,
                        body,
                        question,
                    })
                    .await
            })
            .await?;
        let posted: senate_machine::ipc::Posted =
            serde_json::from_value(posted).map_err(|e| CoreError::Failed {
                message: e.to_string(),
            })?;
        Ok(SentNote {
            committee: posted.committee.to_string(),
            seq: posted.seq.0,
        })
    }
}

#[uniffi::export]
impl AppCore {
    /// Stage one attachment for a session, on whichever machine runs it
    /// (this Mac, a paired one, or one of its compute nodes), returning the
    /// path there that can be included in a note. A paused or stopped
    /// session takes it too. This does not post the note.
    pub async fn session_drop(
        &self,
        session_id: String,
        name: String,
        bytes: Vec<u8>,
    ) -> Result<String, CoreError> {
        self.drop_bytes(session_id, name, bytes, false, None).await
    }

    /// [`Self::session_drop`] for a paste into a session's terminal (a
    /// clipboard screenshot): a paired device's `attach` grant allows it
    /// too. `listener` hears the bytes sent.
    pub async fn session_drop_terminal_bytes(
        &self,
        session_id: String,
        name: String,
        bytes: Vec<u8>,
        listener: Option<Box<dyn TransferListener>>,
    ) -> Result<String, CoreError> {
        self.drop_bytes(session_id, name, bytes, true, listener)
            .await
    }

    /// Stage the file or folder at `local_path` on this device (a macOS
    /// package such as `.xcresult` too) for a session, streamed from disk
    /// and never whole in memory: a folder goes as a gzipped tar (its
    /// links left out, at most 100 MiB and 4,096 entries) and is unpacked
    /// there into a real folder. Returns its path on the machine that runs
    /// the session. `listener` hears the bytes sent.
    pub async fn session_drop_path(
        &self,
        session_id: String,
        local_path: String,
        from_terminal: bool,
        listener: Option<Box<dyn TransferListener>>,
    ) -> Result<String, CoreError> {
        let path = std::path::PathBuf::from(local_path);
        if !path.is_absolute() {
            return Err(CoreError::Invalid {
                message: "drop a file by its full path".into(),
            });
        }
        let mut progress = Progress::new(listener);
        self.on_runtime(move |driver| async move {
            driver
                .link()
                .session_drop_path(session_id, path, from_terminal, move |sent, total| {
                    progress.report(sent, total)
                })
                .await
                .map_err(|error| Failure::Daemon(model::message(&error)))
        })
        .await
    }

    /// Fetch `remote_path` (one of the session's drops, or a file in its
    /// workspace) from the machine that runs `session_id` into a new file
    /// (0600) in `destination_dir`, at most 100 MiB. `listener` hears the
    /// bytes received.
    pub async fn session_fetch_file(
        &self,
        session_id: String,
        remote_path: String,
        destination_dir: String,
        listener: Option<Box<dyn TransferListener>>,
    ) -> Result<FetchedSessionFile, CoreError> {
        let destination = std::path::PathBuf::from(destination_dir);
        if !destination.is_dir() {
            return Err(CoreError::Invalid {
                message: "fetch into an existing folder".into(),
            });
        }
        let mut progress = Progress::new(listener);
        self.on_runtime(move |driver| async move {
            let (head, mut body) = driver
                .link()
                .session_file_read(session_id, remote_path, None)
                .await
                .map_err(|error| Failure::Daemon(model::message(&error)))?;
            let failed = |error: std::io::Error| Failure::Daemon(error.to_string());
            let (file, local_path) = new_file(&destination, &head.name).map_err(failed)?;
            let total = head.size;
            let received = senate_machine::transfer::receive_file(&mut body, &head, file, |n| {
                progress.report(n.min(total), total)
            })
            .await;
            match received {
                Ok(size) => Ok(FetchedSessionFile {
                    local_path: local_path.display().to_string(),
                    name: head.name,
                    size,
                }),
                Err(error) => {
                    let _ = std::fs::remove_file(&local_path);
                    Err(failed(error))
                }
            }
        })
        .await
    }

    /// Read a small file of a session (a dropped image's bytes for its
    /// thumbnail) into memory: refused on the machine that has it, before
    /// any byte, when it is larger than `max_bytes`.
    pub async fn session_read_file_bytes(
        &self,
        session_id: String,
        remote_path: String,
        max_bytes: u64,
    ) -> Result<Vec<u8>, CoreError> {
        let max_bytes = max_bytes.min(senate_machine::transfer::MAX_SESSION_DROP_BYTES);
        self.on_runtime(move |driver| async move {
            let (head, mut body) = driver
                .link()
                .session_file_read(session_id, remote_path, Some(max_bytes))
                .await
                .map_err(|error| Failure::Daemon(model::message(&error)))?;
            if head.size > max_bytes {
                return Err(Failure::Daemon(format!(
                    "the file is {} bytes, more than {max_bytes}",
                    head.size
                )));
            }
            senate_machine::transfer::receive_bytes(&mut body, &head)
                .await
                .map_err(|error| Failure::Daemon(error.to_string()))
        })
        .await
    }

    /// A page of a session's conversation: the latest `limit` items (60 by
    /// default) when `before` is `None`, else the `limit` before that seq.
    pub async fn timeline(
        &self,
        session_id: String,
        before: Option<u64>,
        limit: Option<u32>,
    ) -> Result<TimelinePage, CoreError> {
        let request = Request::Timeline {
            session_id,
            direction: if before.is_some() {
                TimelineDirection::Before
            } else {
                TimelineDirection::Tail
            },
            cursor: before,
            limit: limit.map(|l| l as usize),
        };
        let locale = self.locale();
        let reply: TimelineReply = self
            .on_runtime(move |driver| async move { driver.read::<TimelineReply>(&request).await })
            .await?;
        Ok(timeline::page(reply, locale))
    }

    /// Follow a session's conversation from after `after` (the last seq
    /// read): each change is a [`TimelineListener::on_delta`] until
    /// [`AppCore::stop_timeline`], or [`TimelineListener::on_end`] says it
    /// ended (on a `reset` delta, read the tail again and watch anew). A
    /// second watch of the same session replaces the first.
    pub fn watch_timeline(
        &self,
        session_id: String,
        after: u64,
        listener: Arc<dyn TimelineListener>,
    ) -> Result<(), CoreError> {
        let key = session_id.clone();
        let link = self.driver()?.link().clone();
        let locale = self.locale();
        let task = self.handle.spawn(async move {
            let mut stream = match link.timeline_watch(&session_id, after).await {
                Ok(s) => s,
                Err(e) => {
                    listener.on_end(Some(model::message(&e)));
                    return;
                }
            };
            loop {
                match stream.next().await {
                    Ok(Some(update)) => {
                        let reset = update.reset;
                        listener.on_delta(timeline::delta(update, locale));
                        if reset {
                            listener.on_end(None);
                            return;
                        }
                    }
                    Ok(None) => {
                        listener.on_end(None);
                        return;
                    }
                    Err(e) => {
                        listener.on_end(Some(model::message(&e)));
                        return;
                    }
                }
            }
        });
        let old = self
            .watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, task);
        if let Some(old) = old {
            old.abort();
        }
        Ok(())
    }

    /// Stop following a session's conversation.
    pub fn stop_timeline(&self, session_id: String) {
        let task = self
            .watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&session_id);
        if let Some(task) = task {
            task.abort();
        }
    }

    /// Every readable work and discussion thread in the committee.
    pub async fn committee_threads(
        &self,
        committee: String,
        include_archived: bool,
        limit: Option<u32>,
        cursor: Option<String>,
    ) -> Result<CommitteeThreadPage, CoreError> {
        let request = Request::CommitteeThreads {
            committee: self.committee_id(&committee)?,
            include_archived,
            limit: limit.map(|limit| limit as usize),
            cursor,
        };
        let reply: senate_machine::ipc::CommitteeThreadPage = self
            .on_runtime(move |driver| async move { driver.read(&request).await })
            .await?;
        Ok(reply.into())
    }

    /// Watch selected committees, or all readable active ones when omitted.
    /// A committee with no cursor starts at its current head.
    pub fn watch_activity(
        &self,
        committees: Option<Vec<String>>,
        after: HashMap<String, u64>,
        listener: Arc<dyn ActivityListener>,
    ) -> Result<u64, CoreError> {
        let link = self.driver()?.link().clone();
        let committees = committees
            .map(|committees| {
                committees
                    .iter()
                    .map(|c| self.committee_id(c))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        let after = after
            .into_iter()
            .map(|(committee, seq)| Ok((self.committee_id(&committee)?, Seq(seq))))
            .collect::<Result<_, CoreError>>()?;
        let request = Request::ActivityWatch { committees, after };
        let task = self.handle.spawn(async move {
            let result = async {
                let mut stream = link.activity_watch(&request).await?;
                while let Some(batch) = stream.next().await? {
                    let reset = batch.reset;
                    listener.on_batch(batch.into());
                    if reset {
                        break;
                    }
                }
                Ok(())
            }
            .await;
            listener.on_end(result.err().as_ref().map(model::message));
        });
        let id = self.next_activity_watch.fetch_add(1, Ordering::Relaxed);
        let mut watches = self
            .activity_watches
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        watches.retain(|_, task| !task.is_finished());
        watches.insert(id, task);
        Ok(id)
    }

    pub fn stop_activity(&self, id: u64) {
        if let Some(task) = self
            .activity_watches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id)
        {
            task.abort();
        }
    }

    pub async fn conference_detail(&self, id: String) -> Result<ConferenceDetailView, CoreError> {
        let id = self.conference_id(&id)?;
        let locale = self.locale();
        let request = Request::Conference(senate_machine::ipc::ConferenceRequest::Get {
            session: SessionSelector::default(),
            id,
        });
        let detail: senate_core::ConferenceDetail = self
            .on_runtime(move |driver| async move { driver.read(&request).await })
            .await?;
        let person = self
            .driver()?
            .model()
            .senates()
            .next()
            .map(|s| s.person.clone());
        Ok(reads::conference_detail_view(
            detail,
            person.as_ref(),
            locale,
        ))
    }

    pub async fn start_conference(&self, id: String) -> Result<ConferenceSummaryView, CoreError> {
        let id = self.conference_id(&id)?;
        let locale = self.locale();
        let request = Request::Conference(senate_machine::ipc::ConferenceRequest::Start {
            session: SessionSelector::default(),
            id,
        });
        let summary: senate_core::ConferenceSummary = self
            .on_runtime(move |driver| async move { driver.read(&request).await })
            .await?;
        Ok(conference_summary_view(&summary, locale))
    }

    pub async fn post_conference_message(
        &self,
        id: String,
        body: String,
    ) -> Result<ConferenceDetailView, CoreError> {
        let conf_id = self.conference_id(&id)?;
        let post_req = Request::Conference(senate_machine::ipc::ConferenceRequest::Post {
            session: SessionSelector::default(),
            id: conf_id.clone(),
            body,
            to: Vec::new(),
        });
        let _: senate_core::PostConferenceEventResponse = self
            .on_runtime(move |driver| async move { driver.read(&post_req).await })
            .await?;
        self.conference_detail(conf_id.to_string()).await
    }

    pub async fn adjourn_conference(
        &self,
        id: String,
        summary: String,
        decisions: Vec<String>,
    ) -> Result<ConferenceSummaryView, CoreError> {
        let id = self.conference_id(&id)?;
        let locale = self.locale();
        let request = Request::Conference(senate_machine::ipc::ConferenceRequest::Adjourn {
            decision: Default::default(),
            session: SessionSelector::default(),
            id,
            summary,
            decisions,
            action_items: Vec::new(),
        });
        let res: senate_core::ConferenceSummary = self
            .on_runtime(move |driver| async move { driver.read(&request).await })
            .await?;
        Ok(conference_summary_view(&res, locale))
    }
}

/// What a paired phone or tablet reads too: activity, History and its
/// search, and forgetting a record (each needs its own grant there).
#[uniffi::export]
impl AppCore {
    /// Local personal activity for two inclusive ISO calendar dates and an
    /// IANA timezone. The report is local to this machine.
    pub async fn stats(
        &self,
        from: String,
        to: String,
        tz: String,
    ) -> Result<crate::stats::StatsReport, CoreError> {
        let date = |value: &str| {
            chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").map_err(|error| {
                CoreError::Invalid {
                    message: error.to_string(),
                }
            })
        };
        let request = Request::Stats {
            from: date(&from)?,
            to: date(&to)?,
            tz,
        };
        let data: senate_machine::stats::StatsReply = self
            .on_runtime(move |driver| async move { driver.read(&request).await })
            .await?;
        let mut report: crate::stats::StatsReport = data.into();
        if self.hide_private() {
            let hidden = self
                .privacy
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .committees
                .clone();
            report
                .top_committees
                .retain(|rank| !hidden.contains(&rank.name));
        }
        Ok(report)
    }

    /// A page of ended and stopped sessions, newest first, on `committee`
    /// (all when `None`), after the page `before` named.
    pub async fn history(
        &self,
        committee: Option<String>,
        before: Option<String>,
        limit: u32,
    ) -> Result<crate::history::HistoryPage, CoreError> {
        let hide = self.hide_private();
        let hidden = if hide {
            self.privacy
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .committees
                .clone()
        } else {
            Default::default()
        };
        if hide && committee.as_deref().is_some_and(|c| hidden.contains(c)) {
            return Ok(crate::history::HistoryPage {
                rows: Vec::new(),
                next: None,
            });
        }
        let committee =
            committee
                .map(CommitteeId::new)
                .transpose()
                .map_err(|e| CoreError::Invalid {
                    message: e.to_string(),
                })?;
        let request = Request::SessionHistory {
            committee,
            before,
            limit: Some(limit as usize),
        };
        let reply: senate_machine::ipc::SessionHistoryReply = self
            .on_runtime(move |driver| async move { driver.read(&request).await })
            .await?;
        Ok(crate::history::HistoryPage {
            rows: reply
                .rows
                .into_iter()
                .map(Into::into)
                .filter(|r: &crate::history::HistoryRow| {
                    !(hide && r.committee.as_deref().is_some_and(|c| hidden.contains(c)))
                })
                .collect(),
            next: reply.next_before,
        })
    }

    /// Search past and live conversations for `query`.
    pub async fn search_sessions(
        &self,
        query: String,
        committee: Option<String>,
        cursor: Option<String>,
        limit: u32,
    ) -> Result<crate::history::SearchPage, CoreError> {
        let hide = self.hide_private();
        let hidden = if hide {
            self.privacy
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .committees
                .clone()
        } else {
            Default::default()
        };
        if hide && committee.as_deref().is_some_and(|c| hidden.contains(c)) {
            return Ok(crate::history::SearchPage {
                hits: Vec::new(),
                next: None,
                indexing: false,
                indexed: None,
                total: None,
            });
        }
        let committee =
            committee
                .map(CommitteeId::new)
                .transpose()
                .map_err(|e| CoreError::Invalid {
                    message: e.to_string(),
                })?;
        let request = Request::SessionSearch {
            query,
            committee,
            limit: Some(limit as usize),
            cursor,
        };
        let reply: senate_machine::ipc::SessionSearchReply = self
            .on_runtime(move |driver| async move { driver.read(&request).await })
            .await?;
        let hidden_sessions = if hide {
            self.privacy
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .sessions
                .clone()
        } else {
            Default::default()
        };
        Ok(crate::history::SearchPage {
            hits: reply
                .hits
                .into_iter()
                .filter(|h| !(hide && hidden_sessions.contains(&h.session_id)))
                .map(Into::into)
                .collect(),
            next: reply.next_cursor,
            indexing: reply.indexing,
            indexed: reply.progress.map(|p| p.indexed as u64),
            total: reply.progress.map(|p| p.total as u64),
        })
    }

    /// Forget an ended or stopped session's record (not the agent's own
    /// transcript, which stays where its runtime keeps it).
    pub async fn forget_session(&self, session_id: String) -> Result<(), CoreError> {
        let request = Request::SessionForget { session_id };
        let _: serde_json::Value = self
            .on_runtime(move |driver| async move { driver.read(&request).await })
            .await?;
        Ok(())
    }
}

#[cfg(feature = "desktop")]
#[uniffi::export]
impl AppCore {
    /// A new observer grant for a scene the person allows in this app:
    /// metadata only, every committee now and later, this Senate's direct
    /// links (topology) only when the scene asks for them, for 30 days. The
    /// person-only path the `senate observe token create` command uses; the
    /// daemon checks the caller. The bearer comes back once: keep it in the
    /// Keychain.
    pub async fn observe_grant(
        &self,
        name: String,
        topology: bool,
    ) -> Result<ObserveGrant, CoreError> {
        let request = Request::ObserveAdmin {
            command: senate_observe::AdminRequest::Create {
                grant: senate_observe::CreateGrant {
                    name,
                    committees: None,
                    all_committees: true,
                    scope: senate_observe::Scope::Metadata,
                    lines: None,
                    origins: Vec::new(),
                    topology,
                    expires_in_days: Some(30),
                },
            },
        };
        let issued: senate_observe::IssuedGrant = self
            .on_runtime(move |driver| async move { driver.read(&request).await })
            .await?;
        Ok(ObserveGrant {
            url: issued.url,
            token: issued.token,
            id: issued.grant.id,
            expires_at: issued.grant.expires_at.to_rfc3339(),
        })
    }

    /// Where this machine's Observe is now, as the daemon says over the
    /// app's own IPC: its installation id and base URL. A scene's client
    /// asks on every (re)connect and sends its bearer nowhere else.
    pub async fn observe_endpoint(&self) -> Result<ObserveEndpoint, CoreError> {
        let request = Request::ObserveAdmin {
            command: senate_observe::AdminRequest::Identity,
        };
        let installation: senate_observe::Installation = self
            .on_runtime(move |driver| async move { driver.read(&request).await })
            .await?;
        Ok(ObserveEndpoint {
            id: installation.id,
            url: installation.url,
        })
    }

    /// The observer grants the daemon holds (ids, names, expiry; no secrets).
    pub async fn observe_grants(&self) -> Result<Vec<ObserveGrantInfo>, CoreError> {
        let request = Request::ObserveAdmin {
            command: senate_observe::AdminRequest::List,
        };
        let grants: Vec<senate_observe::GrantInfo> = self
            .on_runtime(move |driver| async move { driver.read(&request).await })
            .await?;
        Ok(grants
            .into_iter()
            .map(|g| ObserveGrantInfo {
                id: g.id,
                name: g.name,
                expires_at: g.expires_at.to_rfc3339(),
            })
            .collect())
    }

    /// Revoke an observer grant (its bearer stops working at once).
    pub async fn observe_revoke(&self, id: String) -> Result<(), CoreError> {
        let request = Request::ObserveAdmin {
            command: senate_observe::AdminRequest::Revoke { id },
        };
        self.on_runtime(
            move |driver| async move { driver.read::<serde_json::Value>(&request).await },
        )
        .await?;
        Ok(())
    }

    /// What to run to open a hosted session's terminal: `senate attach
    /// --local <label>` (Ctrl-] detaches). A prompt Senate cannot answer is
    /// decided there. `--local`: the app shows this Mac's sessions, whatever
    /// `[remote] default_machine` points the CLI at.
    pub fn attach_terminal(&self, label: String) -> Result<TerminalCommand, CoreError> {
        let senator = self.session_label(&label)?;
        Ok(self.senate_command(&["attach", "--local", &senator.to_string()]))
    }

    /// Open exactly this hosted session, even when its alias has changed.
    pub fn attach_terminal_for_session(&self, session_id: String) -> TerminalCommand {
        self.senate_command(&["attach", "--local", &format!("--session={session_id}")])
    }

    /// What to run to watch every hosted terminal side by side (`senate
    /// watch --local`).
    pub fn watch_terminal(&self) -> TerminalCommand {
        self.senate_command(&["watch", "--local"])
    }
}

impl AppCore {
    pub(crate) fn locale(&self) -> Locale {
        *self.locale.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn driver(&self) -> Result<&Arc<Driver<ListenerSink>>, CoreError> {
        self.driver.get().ok_or(CoreError::NotStarted)
    }

    pub(crate) fn started(&self) -> Result<&Arc<Driver<ListenerSink>>, CoreError> {
        self.driver()
    }

    fn session_label(&self, label: &str) -> Result<AliasName, CoreError> {
        label.parse().map_err(|e| CoreError::Invalid {
            message: match self.locale() {
                Locale::Zh => format!("会话 {label:?} 无效：{e}"),
                Locale::En => format!("session {label:?}: {e}"),
            },
        })
    }

    fn conference_id(&self, id: &str) -> Result<senate_core::ConferenceId, CoreError> {
        id.parse().map_err(|e| CoreError::Invalid {
            message: format!("conference {id:?}: {e}"),
        })
    }

    /// `senate <args>` in a terminal, with this app's Senate home. The
    /// program is the `senate` the service install copied beside its daemon
    /// (`<home>/bin/senate`, the same signed build) when there is one, else
    /// the one on the person's PATH: a signed daemon serves attach and watch
    /// only to a CLI that proves its caller, and the PATH may hold an older
    /// or an unsigned build.
    #[cfg(feature = "desktop")]
    fn senate_command(&self, args: &[&str]) -> TerminalCommand {
        let home = self.senate_home();
        let installed = std::path::Path::new(&home).join("bin").join("senate");
        let program = if installed.is_file() {
            installed.display().to_string()
        } else {
            "senate".to_string()
        };
        let mut argv = vec![program];
        argv.extend(args.iter().map(ToString::to_string));
        let words: Vec<String> = argv.iter().map(|a| model::shell_quote(a)).collect();
        let shell_line = format!(
            "SENATE_HOME={} {}",
            model::shell_quote(&home),
            words.join(" ")
        );
        TerminalCommand {
            argv,
            cwd: None,
            apple_script: model::terminal_script(&shell_line),
            shell_line,
        }
    }

    pub(crate) fn committee_id(&self, committee: &str) -> Result<CommitteeId, CoreError> {
        CommitteeId::new(committee).map_err(|e| CoreError::Invalid {
            message: match self.locale() {
                Locale::Zh => format!("committee {committee:?} 无效：{e}"),
                Locale::En => format!("committee {committee:?}: {e}"),
            },
        })
    }

    async fn act(&self, action: Action) -> Result<(), CoreError> {
        self.act_as(false, action).await
    }

    /// [`Self::act`], the person having verified themselves on this device
    /// or not ([`crate::link::USER_VERIFIED`]).
    async fn act_as(&self, user_verified: bool, action: Action) -> Result<(), CoreError> {
        self.on_runtime_as(user_verified, move |driver| async move {
            driver.act(action).await
        })
        .await
        .map(drop)
    }

    /// Run `op` with the driver on the core's runtime (the caller's
    /// executor is not tokio); a failure in the app's language.
    pub(crate) async fn on_runtime<T, F, Fut>(&self, op: F) -> Result<T, CoreError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Driver<ListenerSink>>) -> Fut,
        Fut: std::future::Future<Output = Result<T, Failure>> + Send + 'static,
    {
        self.on_runtime_as(false, op).await
    }

    /// [`Self::on_runtime`], with the requests `op` makes marked as made
    /// after the person verified themselves on this device, or not.
    pub(crate) async fn on_runtime_as<T, F, Fut>(
        &self,
        user_verified: bool,
        op: F,
    ) -> Result<T, CoreError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Driver<ListenerSink>>) -> Fut,
        Fut: std::future::Future<Output = Result<T, Failure>> + Send + 'static,
    {
        let driver = Arc::clone(self.driver()?);
        let locale = self.locale();
        self.handle
            .spawn(crate::link::USER_VERIFIED.scope(user_verified, op(driver)))
            .await
            .map_err(|e| CoreError::Failed {
                message: format!("the action did not finish: {e}"),
            })?
            .map_err(|failure: Failure| CoreError::Failed {
                message: failure.text(locale),
            })
    }
}

impl Drop for AppCore {
    fn drop(&mut self) {
        // Dropping a runtime blocks on its tasks, which panics inside
        // another runtime; let them go in the background instead.
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(rt) = runtime {
            rt.shutdown_background();
        }
    }
}

/// The app's language from a tag; English when there is none or it is not
/// Chinese or English.
fn locale_of(language: Option<&str>) -> Locale {
    language
        .and_then(|l| l.parse::<Locale>().ok())
        .unwrap_or_default()
}

/// The driver's [`Sink`]: snapshots to the foreign listener.
pub(crate) struct ListenerSink {
    listener: Arc<dyn CoreListener>,
    hide_private: Arc<std::sync::atomic::AtomicBool>,
    privacy: Arc<Mutex<PrivacyIndex>>,
    /// The snapshot the listener has, and the version of the names
    /// ([`names::version`]) it was given under.
    last: Mutex<Option<(u64, AppState)>>,
}

impl ListenerSink {
    fn new(
        listener: Arc<dyn CoreListener>,
        hide_private: Arc<std::sync::atomic::AtomicBool>,
        privacy: Arc<Mutex<PrivacyIndex>>,
    ) -> Self {
        Self {
            listener,
            hide_private,
            privacy,
            last: Mutex::new(None),
        }
    }

    fn hiding_private(&self) -> bool {
        self.hide_private.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl Sink for ListenerSink {
    /// The snapshot of `model`, unless the listener already has that very
    /// one: most of what the daemon says (a hook of a session, a status
    /// sweep) changes nothing the app shows, and writing a snapshot out and
    /// reading it in costs several times building it (ten times, with two
    /// thousand threads). The names count as part of it: the app drops its
    /// split mentions on the state after they change.
    fn changed(&self, model: &Model) {
        self.privacy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .update_from_model(model);
        let hide = self.hiding_private();
        let state =
            crate::perf::BUILD.time(|| AppState::from_model_with_privacy(model, Utc::now(), hide));
        let online = state.online;
        // Held to the end: what the listener has is what was kept.
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        // The baseline of the measure hands over every one.
        if !crate::perf::every_change() {
            let names = names::version();
            let same = crate::perf::COMPARE
                .time(|| matches!(&*last, Some((v, s)) if *v == names && *s == state));
            if same {
                crate::perf::UNCHANGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return;
            }
            *last = Some(crate::perf::COMPARE.time(|| (names, state.clone())));
        }
        crate::perf::DELIVER.time(|| self.listener.on_state(state));
        crate::perf::pushed(online);
    }

    fn approval_arrived(&self, approval: &Approval) {
        if self.hiding_private()
            && self
                .privacy
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .sessions
                .contains(&approval.session_id)
        {
            return;
        }
        self.listener.on_approval_requested(approval.into());
    }

    fn prompt_waiting(&self, row: &SessionRow) {
        if self.hiding_private()
            && row.committee.as_ref().is_some_and(|c| {
                self.privacy
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .committees
                    .contains(c.as_str())
            })
        {
            return;
        }
        self.listener.on_prompt_waiting(row.into());
    }

    fn for_person(&self, committee: &str, thread: u64, title: &str, body: &str) {
        if self.hiding_private()
            && self
                .privacy
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .committees
                .contains(committee)
        {
            return;
        }
        self.listener.on_for_person(PersonNote {
            committee: committee.to_string(),
            thread,
            title: title.to_string(),
            body: body.to_string(),
        });
    }
}

/// Logs to stderr, `RUST_LOG` or `senate_app_core=info`; once per process.
fn init_logging() {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| "senate_app_core=info,senate_machine=warn".into());
        // stderr for a run from a shell (`RUST_LOG`); the unified log for
        // every run, where Console and `log stream` find it.
        let stderr = tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()));
        let registry = tracing_subscriber::registry().with(filter).with(stderr);
        #[cfg(target_os = "macos")]
        let registry = registry.with(crate::oslog::OsLogLayer);
        let _ = registry.try_init();
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn working_verbs_are_the_tuis_in_the_apps_language() {
        let seed = "s-auditor".to_string();
        let en = working_verb(seed.clone(), 0, "en-US".into());
        assert_eq!(
            en,
            senate_machine::status::working_verb(&seed, 0, Locale::En)
        );
        assert!(senate_machine::status::EN_WORKING_VERBS.contains(&en.as_str()));
        let zh = working_verb(seed.clone(), 3, "zh-Hans".into());
        assert!(senate_machine::status::ZH_WORKING_VERBS.contains(&zh.as_str()));
        // Each step moves to the next verb; an unknown language is English.
        assert_ne!(working_verb(seed.clone(), 1, "en".into()), en);
        assert_eq!(working_verb(seed, 0, "fr".into()), en);
    }

    #[test]
    fn decisions_map_to_the_daemon() {
        assert_eq!(
            Decision::from(ApprovalDecision::DenyAndStop),
            Decision::Cancel
        );
        assert_eq!(
            Decision::from(ApprovalDecision::AllowForSession),
            Decision::AllowForSession
        );
    }

    #[test]
    fn offline_state_before_start_in_either_language() {
        let core =
            AppCore::new(Some("/nonexistent/senate".into()), Some("zh-Hans".into())).unwrap();
        let s = core.snapshot();
        assert!(!s.online);
        assert_eq!(s.menu.title, "Senate：离线");
        assert_eq!(s.counts.pending, 0);
        assert_eq!(core.senate_home(), "/nonexistent/senate");
        assert_eq!(core.refresh(), Err(CoreError::NotStarted));

        let en = AppCore::new(Some("/nonexistent/senate".into()), Some("en-US".into())).unwrap();
        assert_eq!(en.snapshot().menu.title, "Senate: offline");
        // Anything that is neither language is English.
        let fr = AppCore::new(Some("/nonexistent/senate".into()), Some("fr".into())).unwrap();
        assert_eq!(fr.snapshot().menu.title, "Senate: offline");
        let default = AppCore::new(Some("/nonexistent/senate".into()), None).unwrap();
        assert_eq!(default.snapshot().menu.title, "Senate: offline");
    }

    #[test]
    fn mentions_are_split_out_of_running_text() {
        // Names are flat: who is a person is what the daemon reported.
        names::update(|n| {
            n.people = senate_core::People::new([senate_core::Name::new("alice").unwrap()]);
        });
        let parts = split_mentions("请[senator::claude]看一下 [1] 和 [speaker]".into(), None);
        let shown: Vec<_> = parts.iter().map(|p| (p.text.as_str(), p.mention)).collect();
        assert_eq!(
            shown,
            vec![
                ("请", None),
                ("[senator::claude]", Some(MentionKind::Junior)),
                ("看一下 [1] 和 ", None),
                ("[speaker]", Some(MentionKind::Speaker)),
            ]
        );
        let joined: String = parts.iter().map(|p| p.text.as_str()).collect();
        assert_eq!(joined, "请[senator::claude]看一下 [1] 和 [speaker]");
        assert_eq!(split_mentions(String::new(), None), Vec::new());
        let kinds: Vec<_> = split_mentions(
            "[senator::alice] [senator::*] [speaker::claude] [committee] [guest::chat/u1] \
             [ledger::senator::codex]"
                .into(),
            None,
        )
        .into_iter()
        .filter_map(|p| p.mention)
        .collect();
        assert_eq!(
            kinds,
            vec![
                MentionKind::Senior,
                MentionKind::AnyAgent,
                MentionKind::SpeakerFor,
                MentionKind::Committee,
                MentionKind::Guest,
                MentionKind::Junior,
            ]
        );
    }
}

/// An observer grant issued to this app ([`AppCore::observe_grant`]): the
/// Observe base URL and the bearer, shown once.
#[cfg(feature = "desktop")]
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ObserveGrant {
    pub url: String,
    pub token: String,
    pub id: String,
    /// RFC 3339.
    pub expires_at: String,
}

/// Where this machine's Observe is ([`AppCore::observe_endpoint`]).
#[cfg(feature = "desktop")]
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ObserveEndpoint {
    /// The installation's public id (the grant is bound to it).
    pub id: String,
    pub url: String,
}

/// An observer grant as the daemon lists it ([`AppCore::observe_grants`]).
#[cfg(feature = "desktop")]
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ObserveGrantInfo {
    pub id: String,
    pub name: String,
    /// RFC 3339.
    pub expires_at: String,
}

/// One desk request in a batched approval ([`AppCore::desk_approve_batch`]).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DeskBatchItemInput {
    pub committee: String,
    pub seq: u64,
    /// The request's event id, as the person saw it.
    pub item_id: String,
    /// This decision's own id ([`AppCore::new_desk_action_id`]).
    pub id: String,
}

/// How one item of a batched approval came out: its outcome, or why not.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct DeskBatchResultView {
    pub committee: String,
    pub seq: u64,
    pub outcome: Option<DeskOutcomeView>,
    pub error: Option<String>,
}

/// A Secretary message and the thread to follow for its response.
#[derive(Debug, Clone, uniffi::Record)]
pub struct SecretaryReceipt {
    pub committee: String,
    pub root: u64,
    pub seq: u64,
    /// When addressed directly to a senator, accept activity from these recipients.
    pub recipients: Vec<String>,
}

/// Post through the same person-scoped daemon path as the TUI. The default
/// secretary is started first only when it is not running: starting it is
/// a Speaker-level act, which a paired Mac serves only with
/// `user_verified` (Face ID / Touch ID on this device just before).
#[uniffi::export(default(user_verified = false))]
pub async fn send_secretary_prompt(
    core: Arc<AppCore>,
    body: String,
    thread: Option<u64>,
    user_verified: bool,
) -> Result<SecretaryReceipt, CoreError> {
    if body.trim().is_empty() {
        return Err(CoreError::Invalid {
            message: text::empty_reply(core.locale()),
        });
    }
    core.on_runtime_as(user_verified, move |driver| async move {
        // A read: running already, there is nothing to ensure (or verify).
        let current: DefaultSecretary = driver.read(&Request::DefaultSecretary).await?;
        let secretary: DefaultSecretary = if current.state == DefaultSecretaryState::Running {
            current
        } else {
            driver.read(&Request::EnsureSecretary).await?
        };
        let recipient = secretary.senator.as_ref().unwrap_or(&secretary.alias);
        post_overlay_prompt(
            &driver,
            secretary.committee,
            Address::senator(recipient),
            body,
            thread,
            false,
        )
        .await
    })
    .await
}

/// Start or continue a quick-composer thread addressed to a specific senator.
#[uniffi::export]
pub async fn send_senator_overlay_prompt(
    core: Arc<AppCore>,
    committee: String,
    senator: String,
    body: String,
    thread: Option<u64>,
) -> Result<SecretaryReceipt, CoreError> {
    let committee = core.committee_id(&committee)?;
    let recipient = senator
        .parse()
        .ok()
        .filter(|address: &Address| address.as_senator().is_some())
        .ok_or(CoreError::Invalid { message: senator })?;
    if body.trim().is_empty() {
        return Err(CoreError::Invalid {
            message: text::empty_reply(core.locale()),
        });
    }
    core.on_runtime(move |driver| async move {
        post_overlay_prompt(&driver, committee, recipient, body, thread, true).await
    })
    .await
}

async fn post_overlay_prompt(
    driver: &Driver<ListenerSink>,
    committee: CommitteeId,
    recipient: Address,
    body: String,
    thread: Option<u64>,
    direct: bool,
) -> Result<SecretaryReceipt, Failure> {
    use senate_machine::ipc::{Posted, SayKind};

    let posted: Posted = driver
        .read(&Request::Say {
            session: SessionSelector::default(),
            committee: Some(committee),
            kind: if thread.is_some() {
                SayKind::Note
            } else {
                SayKind::Request
            },
            to: vec![recipient.clone()],
            at: None,
            body,
            thread: thread.map(Seq),
            id: Some(EventId::new()),
        })
        .await?;
    let recipients = if !direct {
        Vec::new()
    } else if posted.to.is_empty() {
        vec![recipient.to_string()]
    } else {
        posted.to.iter().map(ToString::to_string).collect()
    };
    Ok(SecretaryReceipt {
        committee: posted.committee.to_string(),
        root: posted.thread.or(thread.map(Seq)).unwrap_or(posted.seq).0,
        seq: posted.seq.0,
        recipients,
    })
}

/// Activity after one prompt. A provisional answer reports progress while
/// the thread is still waiting on the Secretary.
#[derive(Debug, Clone, Default, PartialEq, Eq, uniffi::Record)]
pub struct SecretaryActivity {
    pub progress: Option<String>,
    pub steps: Vec<reads::StatusStep>,
    pub reason: Option<String>,
    pub reply: Option<String>,
}

impl SecretaryActivity {
    fn after(events: &[senate_core::Event], receipt: &SecretaryReceipt) -> Self {
        let mut out = Self::default();
        for event in events.iter().filter(|event| event.seq.0 > receipt.seq) {
            if !receipt.recipients.is_empty()
                && !receipt.recipients.contains(&event.from.to_string())
                && !event
                    .on_behalf_of
                    .as_ref()
                    .is_some_and(|actor| receipt.recipients.contains(&actor.to_string()))
            {
                continue;
            }
            if event.kind == senate_core::Kind::Answer {
                if senate_core::is_provisional(event) {
                    out.progress = Some(event.body.clone());
                } else {
                    out.reply = Some(event.body.clone());
                }
            } else if let Some(status) = senate_core::StatusPayload::of(event) {
                if status.withdraw || status.takeover.is_some() {
                    out.reason = None;
                } else if status.escalated_to.is_some() {
                    out.reason = Some(status.reason.unwrap_or_default());
                }
                if let Some(progress) = status.phase.or(status.title) {
                    out.progress = Some(progress);
                }
                if let Some(steps) = status.steps {
                    out.steps = steps
                        .into_iter()
                        .map(|step| reads::StatusStep {
                            label: step.label,
                            done: step.done,
                        })
                        .collect();
                }
            }
        }
        out
    }
}

#[uniffi::export]
pub async fn secretary_activity(
    core: Arc<AppCore>,
    receipt: SecretaryReceipt,
) -> Result<SecretaryActivity, CoreError> {
    let committee = core.committee_id(&receipt.committee)?;
    core.on_runtime(move |driver| async move {
        let thread: ThreadReply = driver
            .read(&Request::Thread {
                session: SessionSelector::default(),
                committee: Some(committee),
                thread: Seq(receipt.root),
                mark_seen: false,
            })
            .await?;
        Ok(SecretaryActivity::after(&thread.events, &receipt))
    })
    .await
}

/// The machine's default secretary ([`AppCore::default_secretary`]).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SecretaryView {
    /// Where it sits: `office`.
    pub committee: String,
    /// Its alias there: `secretary`.
    pub alias: String,
    /// Its senator's name, once there is one.
    pub senator: Option<String>,
    pub state: SecretaryState,
    /// What an ensure did: `started`, `resumed`, `restored`,
    /// `already_running`; none for a plain read.
    pub action: Option<String>,
}

/// Where the default secretary stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum SecretaryState {
    /// None yet: the first message starts one.
    NotRecorded,
    Running,
    /// Paused: the next message resumes it.
    Paused,
    /// Its terminal ended (a restart): the next message restores it.
    Ended,
    /// Stopped on purpose: only a restore brings it back.
    Stopped,
    /// Its seat has no session on this machine.
    Elsewhere,
}

impl From<DefaultSecretary> for SecretaryView {
    fn from(s: DefaultSecretary) -> Self {
        Self {
            committee: s.committee.to_string(),
            alias: s.alias.to_string(),
            senator: s.senator.map(|n| n.to_string()),
            state: match s.state {
                DefaultSecretaryState::NotRecorded => SecretaryState::NotRecorded,
                DefaultSecretaryState::Running => SecretaryState::Running,
                DefaultSecretaryState::Paused => SecretaryState::Paused,
                DefaultSecretaryState::Ended => SecretaryState::Ended,
                DefaultSecretaryState::Stopped => SecretaryState::Stopped,
                DefaultSecretaryState::Elsewhere => SecretaryState::Elsewhere,
            },
            action: s.action.map(|a| {
                match a {
                    EnsureAction::Started => "started",
                    EnsureAction::Resumed => "resumed",
                    EnsureAction::Restored => "restored",
                    EnsureAction::AlreadyRunning => "already_running",
                }
                .to_string()
            }),
        }
    }
}

/// A CLI request waiting for an explicit action in the signed app.
#[cfg(feature = "desktop")]
#[derive(uniffi::Record)]
pub struct PersonApprovalPrompt {
    pub id: String,
    pub display: String,
    pub reason: String,
    pub age_seconds: u64,
}

#[cfg(feature = "desktop")]
#[uniffi::export]
pub fn person_approval_prompts(home: String) -> Vec<PersonApprovalPrompt> {
    senate_machine::app_confirmation::pending(&Paths::new(home))
        .into_iter()
        .map(|prompt| PersonApprovalPrompt {
            id: prompt.id.to_string(),
            display: prompt.display,
            reason: prompt.reason,
            age_seconds: prompt.age_seconds,
        })
        .collect()
}

#[cfg(feature = "desktop")]
#[uniffi::export]
pub fn resolve_person_approval(home: String, id: String, approved: bool) -> bool {
    id.parse()
        .is_ok_and(|id| senate_machine::app_confirmation::respond(&Paths::new(home), id, approved))
}

#[cfg(feature = "desktop")]
#[derive(uniffi::Record)]
pub struct PersonSecurityStatus {
    pub approval_touch_required: bool,
    pub notice: Option<String>,
}

#[cfg(feature = "desktop")]
#[uniffi::export]
pub fn person_security_status(home: String) -> PersonSecurityStatus {
    let paths = Paths::new(home);
    let (approval_touch_required, notice) =
        senate_machine::app_confirmation::security_status(&paths);
    PersonSecurityStatus {
        approval_touch_required,
        // A blocking notice first; otherwise the standing mixed-mode warning.
        notice: notice
            .or_else(|| senate_machine::app_confirmation::unsafe_mixed_app_status(&paths)),
    }
}

#[cfg(feature = "desktop")]
#[uniffi::export]
pub fn set_person_approval_touch(home: String, required: bool) -> bool {
    senate_machine::app_confirmation::set_approval_touch(&Paths::new(home), required)
}
