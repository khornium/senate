//! The machine under a parent: its Senate registered with the Senate above
//! as a child, and what crosses between the two logs.
//!
//! The two logs stay apart: nothing of either is copied wholesale into the
//! other. Only what one addresses to the other crosses, each time as a new
//! event written where it lands (with an id derived from the one it came
//! from, so crossing again stores nothing new):
//!
//! - **Registration.** `PUT <parent>/v1/children/<name>` with the
//!   machine's Speaker (`/<parent>::senator::<person>`), authenticated with
//!   the person's token there; on every (re)connect: at start, and after
//!   the Senate above stopped answering. A refusal is logged once and kept
//!   for `senate status` ([`UplinkStatus`], in the hosted Senate's
//!   directory), beside how the link is faring ([`UplinkHealth`]): since
//!   when it has been down, how many tries in a row failed, and how many
//!   events here the uplink has not read yet.
//! - **Down: the parent's items for the desk.** An event above addressed
//!   to `<name>::<committee>::speaker` becomes, on that committee here, a
//!   message from `committee` to `speaker` (the desk) of the same kind and
//!   body, with `meta.origin` (the sender above, as a complete qualified
//!   name, and the thread there) and `meta.intended` (the seat it was
//!   meant for, as the parent completed it, else this desk). The first
//!   such item of a thread above is a new root here; later ones are
//!   replies in that root's thread. When the seat it is meant for (named
//!   by `meta.intended`, or the one its thread here was brought to) sits
//!   on that committee here and is online, the item goes to that seat
//!   directly (`to: senator::<seat>`), so its answer goes up as the
//!   seat's; an offline or unknown seat, or none named, leaves it to the
//!   desk.
//! - **Up: the desk's answers.** An `answer` here in a thread whose root
//!   came from above is posted above, in the origin thread, from
//!   `<name>::<committee>::speaker`, `meta.answered_by` naming who answered
//!   here (and `meta.acted_by` when the answer carries it). A provisional
//!   answer stays here.
//! - **Up and back down: forwards above.** The desk's forward of an item
//!   meant for a seat above is posted there by the bridge (from
//!   `<name>::<committee>::speaker`, `meta.origin` naming the asker here);
//!   an answer above in that root's thread is relayed down into the
//!   asker's thread here, from `speaker`, `meta.answered_by` naming who
//!   answered above.
//! - **Up: a thread that waits on a person.** A seat here that parks a
//!   thread from above on a person (`status`: `suspended`, `escalated_to`)
//!   has that passed up as the same structured `status`, from
//!   `<name>::<committee>::speaker`, so the Senate above asks the person
//!   its own way (its inbox, its app, a direct message, a mention). The
//!   person is the same handle when the Senate above has that person, else
//!   whoever asked the thread there, else this Senate's owner there; the
//!   Senate above refuses anyone else. One it cannot take as a `status` (a
//!   Senate from before this answers 400) goes up as the `note` it always
//!   was (`meta.relay_asked_person`). When the thread stops waiting here
//!   (the person answered here, the seat took it back, it was closed),
//!   that goes up too, as a `status` withdrawing it: one per escalation,
//!   under one id whatever ended it, and never an `archived` (a thread
//!   closed here stays whoever's it is to close above). A hosted
//!   session's permission prompt (`meta.approval_wait`) is never passed
//!   up this way: it stays a `note` for information, answered on this
//!   machine only.
//! - **Down: the person's word.** What the person asked says above in
//!   that thread (their own reply or status from an app or the CLI, an
//!   approval or a refusal the Speaker's office there records as theirs,
//!   a chat reply it relays for them) goes to the seat that waits on it,
//!   in its thread here; the escalation is withdrawn here and above. Only
//!   what they say after the escalation got there counts; anybody else's
//!   word reaches the seat and ends nothing, and what a senator presiding
//!   as Speaker says on a person's behalf is nobody's word. A
//!   thread archived above by a person is archived here, and nothing is
//!   said back.
//!
//! # Polling
//!
//! Every [`POLL`] (2 s), or the bridge's sweep period when that is shorter
//! (tests), the uplink reads what is new: above, every committee `/v1/me`
//! names (`GET .../events?after=`); here, every committee of the log. The
//! cursors are kept in the hosted Senate's store registry, so a restart
//! goes on where it stopped:
//!
//! | Key | Value |
//! | --- | --- |
//! | `uplink:cursor:<committee>` | the last seq read above |
//! | `uplink:child-cursor:<committee>` | the last seq read here |
//! | `uplink:down:<committee>:<thread>` | the root here a thread above was brought to (`{committee, seq}`) |
//! | `uplink:up:<committee>:<seq>` | a root above the desk forwarded, and where it was asked here ([`Origin`]) |
//! | `uplink:escalated:<committee>:<thread>` | a thread here whose escalation is in force above (`{above, thread, desk, seq, at, asked, resolve}`) |
//! | `uplink:epoch` | the epoch of the log above that the `cursor`, `down`, `up` and `escalated` entries belong to |
//!
//! # A log above that was reset
//!
//! A seq above means something within one epoch of that log only
//! ([`senate_core::api`]), and the cursor, `down`, `up` and `escalated`
//! entries are all seqs above. So the uplink follows the epoch the way the bridge daemon
//! does for its own cursors: every answer of the Senate above names its
//! epoch, and one that is not the recorded one means the log there was
//! reset. Everything kept about the old log is dropped, the new epoch is
//! recorded, and the uplink registers again (the registration went with
//! the log) and reads from the start. The first epoch seen is recorded as
//! it is, unless entries are already on file with no epoch beside them
//! (kept by a build from before this): nothing says which log those are
//! about, so that counts as a reset too. Reading a log again brings
//! nothing down twice, the ids being derived.
//!
//! A cursor beyond a committee's head (409 `cursor_ahead`) is the same
//! fact found from the other side, by a Senate above that names no epoch:
//! what is kept about that committee is dropped and it is read from the
//! start.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use senate_core::api::Me;
use senate_core::{
    Address, ChildSeat, ChildSeats, CommitteeId, Event, EventId, Hub, Kind, Locale, Locator, Name,
    NewEvent, Origin, People, PresenceState, SenatePath, SenatorId, SenatorName, Seq,
    StatusPayload, StatusState, TaskBoard, is_provisional, meta,
};
use senate_log::LogStore;
use senate_machine::client::{ApiClient, ApiClientError, Decoded, decode_event};
use senate_machine::ipc::{Registration, UplinkStatus};
use senate_server::ServerHub;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

pub use senate_core::api::{MAX_BACKOFF, UPLINK_POLL as POLL};

/// Bound on one request to the Senate above.
const TIMEOUT: Duration = Duration::from_secs(5);
/// Events read per page.
const PAGE: usize = 200;
/// The most events here [`UplinkHealth::pending_events`] counts.
const PENDING_CAP: usize = 10_000;

/// Registry key prefixes.
const CURSOR: &str = "uplink:cursor:";
const CHILD_CURSOR: &str = "uplink:child-cursor:";
const DOWN: &str = "uplink:down:";
const UP: &str = "uplink:up:";
const ESCALATED: &str = "uplink:escalated:";
/// The epoch of the log above that the [`CURSOR`], [`DOWN`], [`UP`] and
/// [`ESCALATED`] entries belong to.
const EPOCH: &str = "uplink:epoch";

/// What the uplink needs to run.
pub struct UplinkConfig {
    /// The Senate above: its address and the person's token there.
    pub url: String,
    pub token: String,
    /// The machine's Senate's name, which it registers under.
    pub name: Name,
    /// The Speaker's name as a senator of the Senate above (the person,
    /// unless `[local] speaker` names another principal there).
    pub speaker: senate_core::SenatorName,
    /// The parent's path, when it answered at start (the hosted Senate's
    /// `parent`). `None`: learned at the first answer, which registers and
    /// tells the hosted Senate ([`ServerHub::set_parent`]).
    pub parent: Option<SenatePath>,
    /// Where [`UplinkStatus`] is written.
    pub dir: std::path::PathBuf,
    pub poll: Duration,
    pub locale: Locale,
}

/// The uplink, running.
pub struct Uplink {
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl Uplink {
    /// Start the uplink of the hosted Senate `hub`.
    pub fn spawn(
        hub: Arc<ServerHub>,
        store: Arc<dyn LogStore>,
        config: UplinkConfig,
    ) -> Result<Self, ApiClientError> {
        let above = ApiClient::new(&config.url, &config.token)?;
        let stop = CancellationToken::new();
        let mut worker = Worker {
            hub,
            store,
            above,
            config,
            registered: false,
            shared: Vec::new(),
            last: None,
            backoff: Duration::ZERO,
            known: None,
            status: None,
            health: UplinkHealth::default(),
            written: None,
        };
        let token = stop.clone();
        let task = tokio::spawn(async move { worker.run(token).await });
        Ok(Self { stop, task })
    }

    /// Stop it and wait.
    pub async fn shutdown(self) {
        self.stop.cancel();
        let _ = self.task.await;
    }
}

/// How the link to the Senate above is faring, written into
/// [`UplinkStatus::FILE`] beside the [`UplinkStatus`] fields (a reader
/// from before these ignores them; `senate status` shows them). Every
/// field is left out while it says nothing, so a healthy link's file is
/// what it always was.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UplinkHealth {
    /// Since when the Senate above has not been reachable (or would not
    /// have this Senate): the first failure after the link was up, or the
    /// first try at start. Cleared once it registers and a pass succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disconnected_since: Option<chrono::DateTime<chrono::Utc>>,
    /// Tries in a row that failed since then.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub consecutive_failures: u32,
    /// Events here past the uplink's cursors (`uplink:child-cursor:*`)
    /// that it has not read yet: those that go up (answers, escalations,
    /// forwards) are among them. At most [`PENDING_CAP`].
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub pending_events: usize,
    /// When the oldest of them was written, when there are any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_pending_at: Option<chrono::DateTime<chrono::Utc>>,
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

impl UplinkHealth {
    /// One more try that did not get through, at `now`.
    fn failed(&mut self, now: chrono::DateTime<chrono::Utc>) {
        self.disconnected_since.get_or_insert(now);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
    }

    /// The Senate above took this Senate and a pass went through.
    fn connected(&mut self) {
        self.disconnected_since = None;
        self.consecutive_failures = 0;
    }
}

/// [`UplinkStatus::FILE`] as the uplink writes it: the registration, and
/// how the link fares.
#[derive(Serialize)]
struct UplinkRecord<'a> {
    #[serde(flatten)]
    status: &'a UplinkStatus,
    #[serde(flatten)]
    health: &'a UplinkHealth,
}

impl UplinkRecord<'_> {
    /// Write it to `dir` (best effort: status is informational), replacing
    /// the file whole so a reader never sees half of it.
    fn write(&self, dir: &std::path::Path) {
        let path = dir.join(UplinkStatus::FILE);
        let written = serde_json::to_string_pretty(self)
            .map_err(std::io::Error::other)
            .and_then(|text| {
                let staged = path.with_extension("json.tmp");
                std::fs::write(&staged, text)?;
                std::fs::rename(&staged, &path)
            });
        if let Err(e) = written {
            tracing::debug!("{}: {e}", path.display());
        }
    }
}

/// The wait after one more failed try to register: the poll period after
/// the first, then doubling, never above [`MAX_BACKOFF`] (or the poll
/// period, when that is longer).
pub fn next_backoff(previous: Duration, poll: Duration) -> Duration {
    (previous * 2).max(poll).min(MAX_BACKOFF.max(poll))
}

/// Where a thread above was brought to here.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Brought {
    committee: CommitteeId,
    seq: Seq,
    /// The currently routed local seat and task for subsequent chat replies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recipient: Option<(CommitteeId, Seq, Address)>,
}

/// A thread here whose escalation was passed up and is in force above:
/// kept by the thread here (`uplink:escalated:<committee>:<thread>`) until
/// it is withdrawn, from here or from above.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Escalated {
    /// The thread above it was passed up in.
    above: CommitteeId,
    thread: Seq,
    /// The committee here whose desk that thread was put to: who reports
    /// on it above (`<name>::<desk>::speaker`).
    desk: CommitteeId,
    /// The status here that parked the thread.
    seq: Seq,
    /// Where that status is stored above: only what is said there after
    /// it answers it.
    at: Seq,
    /// The person above it was passed to: only their word withdraws it.
    asked: Name,
    /// The id its withdrawal is appended above under, whatever ends it:
    /// one escalation is withdrawn there once, however often either log
    /// is read again.
    resolve: EventId,
}

/// What the uplink knows of the Senate above, from its last `/v1/me`.
#[derive(Debug, Clone)]
struct Above {
    people: People,
    /// Its built-in Speaker session, which nobody acts as over HTTP.
    built_in: Option<SenatorName>,
    /// The person whose token this Senate registers with: its owner there.
    person: Name,
}

impl Above {
    fn of(me: &Me) -> Self {
        Self {
            people: me.people.clone(),
            built_in: me.office.as_ref().and_then(|o| o.built_in.clone()),
            person: me.person.clone(),
        }
    }

    fn is_person(&self, name: &Name) -> bool {
        self.people.handles().any(|h| h == name)
    }

    /// The person above whose own word `event` there is, if it is one's:
    /// written by them (an app, the CLI, an approval recorded as theirs),
    /// relayed for them by the Speaker's office from a chat platform
    /// (`source`, which only the server sets), or written for them by its
    /// built-in session (a direct approval: nobody acts as that session
    /// over HTTP). Never a simulated message, nor what a senator presiding
    /// as Speaker says on somebody's behalf.
    fn word_of(&self, event: &Event) -> Option<Address> {
        if event.is_simulated() || event.source.as_ref().is_some_and(|s| s.sender_is_bot) {
            return None;
        }
        if self.people.is_person_address(&event.from) {
            return Some(event.from.clone());
        }
        let behalf = event
            .on_behalf_of
            .as_ref()
            .filter(|a| self.people.is_person_address(a))?;
        let by_built_in = self.built_in.as_ref().is_some_and(|built_in| {
            event.meta.get(meta::ACTED_BY).and_then(|v| v.as_str()) == Some(built_in.as_str())
        });
        (event.from == Address::Speaker && (event.source.is_some() || by_built_in))
            .then(|| behalf.clone())
    }
}

struct Worker {
    hub: Arc<ServerHub>,
    /// The hosted Senate's store: its registry keeps the cursors.
    store: Arc<dyn LogStore>,
    above: ApiClient,
    config: UplinkConfig,
    registered: bool,
    /// The committees the Senate above shares with this one, as its last
    /// `/v1/me` listed them: the ones whose seats are declared up.
    shared: Vec<CommitteeId>,
    /// The registration last written, to log a change once.
    last: Option<Registration>,
    /// How long to wait before the next try to register: the poll period
    /// after a first failure, doubled by each next one up to
    /// [`MAX_BACKOFF`]; zero once registered.
    backoff: Duration,
    /// The Senate above as its last `/v1/me` described it.
    known: Option<Above>,
    /// The registration last noted, and how the link fares: written
    /// together to [`UplinkStatus::FILE`].
    status: Option<UplinkStatus>,
    health: UplinkHealth,
    /// What was last written of `health`, to write only a change.
    written: Option<UplinkHealth>,
}

/// How many events here lie past the uplink's cursors
/// (`uplink:child-cursor:<committee>`), up to `cap`, and when the oldest
/// of them was written.
async fn pending_here(
    hub: &ServerHub,
    store: &dyn LogStore,
    cap: usize,
) -> Result<(usize, Option<chrono::DateTime<chrono::Utc>>), String> {
    let mut count = 0;
    let mut oldest: Option<chrono::DateTime<chrono::Utc>> = None;
    for committee in hub.committees().await.map_err(|e| e.to_string())? {
        let key = format!("{CHILD_CURSOR}{committee}");
        let mut cursor: Seq = store
            .registry_value(&key)
            .await
            .map_err(|e| e.to_string())?
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| e.to_string())?
            .unwrap_or(Seq::ZERO);
        while count < cap {
            let events = hub
                .read(&committee, cursor, PAGE.min(cap - count))
                .await
                .map_err(|e| e.to_string())?;
            let Some(last) = events.last() else {
                break;
            };
            cursor = last.seq;
            if let Some(first) = events.first() {
                oldest = Some(oldest.map_or(first.ts, |o| o.min(first.ts)));
            }
            count += events.len();
        }
    }
    Ok((count, oldest))
}

/// Why a pass stopped.
enum Pass {
    /// The Senate above did not answer: register again when it does.
    Lost(String),
    /// Anything else: logged, tried again next time.
    Failed(String),
}

impl Worker {
    async fn run(&mut self, stop: CancellationToken) {
        loop {
            let mut wait = self.config.poll;
            if !self.registered {
                self.register().await;
                if self.registered {
                    self.backoff = Duration::ZERO;
                } else {
                    // The Senate above is not there (or will not have us):
                    // ask less and less often, this Senate runs meanwhile.
                    self.backoff = next_backoff(self.backoff, self.config.poll);
                    wait = self.backoff;
                }
            }
            if self.registered {
                match self.pass().await {
                    Ok(()) => self.health.connected(),
                    Err(Pass::Lost(e)) => {
                        tracing::info!("the Senate above stopped answering: {e}");
                        self.registered = false;
                        self.health.failed(chrono::Utc::now());
                        self.note(Registration::Unreachable { error: e });
                    }
                    Err(Pass::Failed(e)) => tracing::warn!("uplink: {e}"),
                }
            } else {
                self.health.failed(chrono::Utc::now());
            }
            self.count_pending().await;
            self.write_status();
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// The parent's path: as it was at start, or as it answers now.
    fn parent(&self) -> Option<&SenatePath> {
        self.config.parent.as_ref()
    }

    /// The Speaker, as the Senate above knows it.
    fn speaker(&self) -> SenatorId {
        let name = self.config.speaker.clone();
        match self.parent() {
            Some(parent) => SenatorId::of(parent.clone(), name),
            None => SenatorId::here(name),
        }
    }

    /// Record where the registration stands, for `senate status`; a change
    /// is logged once.
    fn note(&mut self, registration: Registration) {
        let status = UplinkStatus::now(
            &self.config.url,
            self.parent().cloned(),
            self.config.name.clone(),
            self.speaker(),
            registration.clone(),
        );
        self.status = Some(status);
        self.written = None;
        self.write_status();
        if self.last.as_ref() != Some(&registration) {
            match &registration {
                Registration::Refused { reason } => tracing::warn!(
                    senate = %self.config.name,
                    "the Senate above refused this child Senate: {reason}"
                ),
                Registration::Registered => tracing::info!(
                    senate = %self.config.name,
                    above = %self.config.url,
                    "registered as a child Senate"
                ),
                _ => {}
            }
            self.last = Some(registration);
        }
    }

    /// Write the registration last noted with how the link fares, when
    /// either changed since the last write.
    fn write_status(&mut self) {
        let Some(status) = &self.status else {
            return;
        };
        if self.written.as_ref() == Some(&self.health) {
            return;
        }
        UplinkRecord {
            status,
            health: &self.health,
        }
        .write(&self.config.dir);
        self.written = Some(self.health.clone());
    }

    /// Count the events here the uplink has not read yet
    /// ([`UplinkHealth::pending_events`]) and when the oldest was written.
    /// A store that cannot be read leaves the last count.
    async fn count_pending(&mut self) {
        match pending_here(self.hub.as_ref(), self.store(), PENDING_CAP).await {
            Ok((count, oldest)) => {
                self.health.pending_events = count;
                self.health.oldest_pending_at = oldest;
            }
            Err(e) => tracing::debug!("uplink: counting what waits here: {e}"),
        }
    }

    /// Ask the Senate above who it is, and register there.
    async fn register(&mut self) {
        let me = match tokio::time::timeout(TIMEOUT, self.above.me()).await {
            Ok(Ok(me)) => me,
            Ok(Err(e)) if e.status().is_some() => {
                self.note(Registration::Refused {
                    reason: e.to_string(),
                });
                return;
            }
            Ok(Err(e)) => {
                self.note(Registration::Unreachable {
                    error: e.to_string(),
                });
                return;
            }
            Err(_) => {
                self.note(Registration::Unreachable {
                    error: "timed out".into(),
                });
                return;
            }
        };
        if self.config.parent.is_none() {
            let parent = me.senate_path();
            self.config.parent = Some(parent.clone());
            // This Senate started without it: what it reports (`Me`, and
            // so `senate status`) names its parent from now on.
            if self.hub.set_parent(parent.clone()) {
                tracing::info!(
                    senate = %self.hub.senate_path(),
                    parent = %parent,
                    "the Senate above answered; this Senate now knows its parent"
                );
            }
        }
        let speaker = self.speaker();
        match tokio::time::timeout(
            TIMEOUT,
            self.above.register_child(&self.config.name, &speaker),
        )
        .await
        {
            Ok(Ok(_)) => {
                self.registered = true;
                self.note(Registration::Registered);
            }
            Ok(Err(ApiClientError::Api { message, .. })) => {
                self.note(Registration::Refused { reason: message });
            }
            Ok(Err(e)) => self.note(Registration::Unreachable {
                error: e.to_string(),
            }),
            Err(_) => self.note(Registration::Unreachable {
                error: "timed out".into(),
            }),
        }
    }

    fn store(&self) -> &dyn LogStore {
        self.store.as_ref()
    }

    async fn get<T: for<'de> Deserialize<'de>>(&self, key: &str) -> Result<Option<T>, Pass> {
        let value = self
            .store()
            .registry_value(key)
            .await
            .map_err(|e| Pass::Failed(format!("reading {key}: {e}")))?;
        value
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| Pass::Failed(format!("decoding {key}: {e}")))
    }

    async fn put<T: Serialize>(&self, key: &str, value: &T) -> Result<(), Pass> {
        let value = serde_json::to_value(value).map_err(|e| Pass::Failed(e.to_string()))?;
        self.store()
            .put_registry(key, Some(value))
            .await
            .map_err(|e| Pass::Failed(format!("keeping {key}: {e}")))
    }

    async fn drop_key(&self, key: &str) -> Result<(), Pass> {
        self.store()
            .put_registry(key, None)
            .await
            .map_err(|e| Pass::Failed(format!("dropping {key}: {e}")))
    }

    /// Remove every registry entry whose key starts with `prefix`; how
    /// many there were.
    async fn forget(&self, prefix: &str) -> Result<usize, Pass> {
        let found = self
            .store()
            .registry(prefix)
            .await
            .map_err(|e| Pass::Failed(format!("reading {prefix}*: {e}")))?;
        for (key, _) in &found {
            self.store()
                .put_registry(key, None)
                .await
                .map_err(|e| Pass::Failed(format!("dropping {key}: {e}")))?;
        }
        Ok(found.len())
    }

    /// Compare an epoch the Senate above named with the recorded one, and
    /// when its log is another one now, drop what is kept about the old
    /// one. True when it was: this pass is over, and the next registers
    /// again and reads from the start.
    ///
    /// The first epoch seen is recorded, unless entries about the log
    /// above are on file with no epoch (then it counts as a change).
    /// `None` (a Senate from before epochs) tells nothing.
    async fn follow(&mut self, observed: Option<&str>) -> Result<bool, Pass> {
        let Some(observed) = observed.filter(|e| !e.is_empty()) else {
            return Ok(false);
        };
        let known = self
            .store()
            .registry_value(EPOCH)
            .await
            .map_err(|e| Pass::Failed(format!("reading {EPOCH}: {e}")))?
            .and_then(|v| v.as_str().map(String::from));
        if known.as_deref() == Some(observed) {
            return Ok(false);
        }
        // The entries go first and the epoch is recorded last: stopped in
        // between, the next pass finds entries with no epoch and finishes.
        let mut dropped = 0;
        for prefix in [CURSOR, DOWN, UP, ESCALATED] {
            dropped += self.forget(prefix).await?;
        }
        self.put(EPOCH, &observed).await?;
        if known.is_none() && dropped == 0 {
            tracing::info!(
                epoch = observed,
                "recorded the log epoch of the Senate above"
            );
            return Ok(false);
        }
        tracing::warn!(
            old = known.as_deref().unwrap_or("none recorded"),
            new = observed,
            dropped,
            "the log of the Senate above was reset (its epoch changed): dropped what was kept \
             about the old one; registering again and reading from the start"
        );
        // The registration there went with the log.
        self.registered = false;
        Ok(true)
    }

    /// The Senate above says the cursor on `committee` is beyond its log:
    /// drop what is kept about that committee.
    async fn forget_committee(&self, committee: &CommitteeId) -> Result<(), Pass> {
        let mut dropped = self.forget(&format!("{DOWN}{committee}:")).await?;
        dropped += self.forget(&format!("{UP}{committee}:")).await?;
        // What was passed up in that committee's threads went with its log.
        let escalated = self
            .store()
            .registry(ESCALATED)
            .await
            .map_err(|e| Pass::Failed(format!("reading {ESCALATED}*: {e}")))?;
        for (key, value) in escalated {
            if serde_json::from_value::<Escalated>(value).is_ok_and(|e| &e.above == committee) {
                self.drop_key(&key).await?;
                dropped += 1;
            }
        }
        let key = format!("{CURSOR}{committee}");
        self.store()
            .put_registry(&key, None)
            .await
            .map_err(|e| Pass::Failed(format!("dropping {key}: {e}")))?;
        tracing::warn!(
            %committee,
            dropped,
            "the Senate above says the uplink's cursor is beyond the committee's log \
             (cursor_ahead), so the log was reset: dropped the committee's cursor and what was \
             kept about its threads; reading it from the start"
        );
        Ok(())
    }

    /// One pass: down, then up. Nothing goes up to a Senate this one has
    /// to register with again first.
    async fn pass(&mut self) -> Result<(), Pass> {
        self.down().await?;
        if !self.registered {
            return Ok(());
        }
        self.declare().await?;
        self.up().await
    }

    /// Declare this Senate's seats above: every senator on each committee
    /// the Senate above shares with it, with its duty and presence here.
    /// The whole set every pass; it also tells the Senate above this one
    /// is online. Only seats cross, never content.
    async fn declare(&self) -> Result<(), Pass> {
        // An archived committee's seats are not declared: gone from above too.
        let (here, _) = self
            .hub
            .committees_by_archive()
            .await
            .map_err(|e| Pass::Failed(format!("listing the committees here: {e}")))?;
        let aliases = Hub::aliases(self.hub.as_ref())
            .await
            .map_err(|e| Pass::Failed(format!("reading the aliases here: {e}")))?;
        let mut seats = Vec::new();
        for committee in self.shared.iter().filter(|c| here.contains(c)) {
            let page =
                self.hub.presence(committee).await.map_err(|e| {
                    Pass::Failed(format!("reading the presence on {committee}: {e}"))
                })?;
            let duties = page.duties;
            seats.extend(page.agents.into_iter().map(|p| ChildSeat {
                dir: p.dir,
                branch: p.branch,
                committee: committee.clone(),
                duty: p.duty.or_else(|| duties.get(&p.agent).cloned()),
                alias: aliases.alias_of(committee, &p.agent).cloned(),
                senator: p.agent,
                presence: p.state,
                paused: p.paused,
            }));
        }
        tokio::time::timeout(
            TIMEOUT,
            self.above
                .put_child_seats(&self.config.name, &ChildSeats { seats }),
        )
        .await
        .map_err(|_| Pass::Lost("timed out".into()))?
        .map_err(|e| lost_or_failed(&e))?;
        Ok(())
    }

    /// This Senate's path.
    fn here(&self) -> SenatePath {
        self.hub.senate_path()
    }

    /// What is new above.
    async fn down(&mut self) -> Result<(), Pass> {
        let me = tokio::time::timeout(TIMEOUT, self.above.me())
            .await
            .map_err(|_| Pass::Lost("timed out".into()))?
            .map_err(|e| lost_or_failed(&e))?;
        if self.follow(Some(&me.epoch)).await? {
            return Ok(());
        }
        let Some(parent) = self.parent().cloned() else {
            return Ok(());
        };
        self.shared.clone_from(&me.committees);
        let above = Above::of(&me);
        self.known = Some(above.clone());
        for committee in me.committees {
            let key = format!("{CURSOR}{committee}");
            let mut cursor: Seq = self.get(&key).await?.unwrap_or(Seq::ZERO);
            let mut next_cursor = cursor;
            let mut pending = Vec::new();
            loop {
                let page = match tokio::time::timeout(
                    TIMEOUT,
                    self.above.events(&committee, next_cursor, Some(PAGE)),
                )
                .await
                {
                    Err(_) => return Err(Pass::Lost("timed out".into())),
                    Ok(Ok(page)) => page,
                    Ok(Err(e)) => {
                        if self.follow(e.epoch()).await? {
                            return Ok(());
                        }
                        if e.is_cursor_ahead() && cursor > Seq::ZERO {
                            self.forget_committee(&committee).await?;
                            pending.clear();
                            cursor = Seq::ZERO;
                            next_cursor = Seq::ZERO;
                            continue;
                        }
                        return Err(lost_or_failed(&e));
                    }
                };
                if self.follow(page.epoch.as_deref()).await? {
                    return Ok(());
                }
                for raw in page.events {
                    let seq = match decode_event(raw) {
                        Decoded::Event(event) => {
                            let seq = event.seq;
                            pending.push(event);
                            seq
                        }
                        Decoded::Undecodable { seq, error } => {
                            tracing::debug!(%committee, "an event above this build cannot read: {error}");
                            seq.unwrap_or(next_cursor)
                        }
                    };
                    next_cursor = next_cursor.max(seq);
                }
                if !page.has_more {
                    break;
                }
            }
            let settled = self.settled_above(&pending);
            for event in &pending {
                self.on_above(&parent, event, &above, &settled).await?;
            }
            self.put(&key, &next_cursor).await?;
        }
        Ok(())
    }

    /// For each parent thread in `events`, the latest seq at which this
    /// child Senate already gave a final answer (or the parent archived the
    /// thread). On a fresh or wiped local log, older messages in those
    /// threads are already settled and are not brought down again.
    fn settled_above(&self, events: &[Box<Event>]) -> HashMap<Seq, Seq> {
        let name = &self.config.name;
        let mut settled = HashMap::new();
        for event in events {
            let Some(thread) = event.thread else {
                continue;
            };
            let our_answer = matches!(&event.from, Address::Child { senate, .. } if senate == name)
                && event.kind == Kind::Answer
                && !is_provisional(event);
            let archived = senate_core::StatusPayload::of(event)
                .is_some_and(|s| s.state == senate_core::StatusState::Archived);
            if our_answer || archived {
                settled
                    .entry(thread)
                    .and_modify(|s: &mut Seq| *s = (*s).max(event.seq))
                    .or_insert(event.seq);
            }
        }
        settled
    }

    /// One event above.
    async fn on_above(
        &self,
        parent: &SenatePath,
        event: &Event,
        above: &Above,
        settled: &HashMap<Seq, Seq>,
    ) -> Result<(), Pass> {
        let name = &self.config.name;
        let ours = matches!(&event.from, Address::Child { senate, .. } if senate == name);
        if ours {
            // A root the desk forwarded up: remember where it was asked.
            if let Some(origin) = Origin::of(event)
                && event.thread.is_none()
                && origin
                    .locator
                    .senate()
                    .is_some_and(|s| self.here().ends_with(s))
            {
                let key = format!("{UP}{}:{}", event.committee, event.seq);
                self.put(&key, &origin).await?;
            } else if event.kind == Kind::Answer
                && !is_provisional(event)
                && let Some(thread) = event.thread
            {
                self.mirror_own_answer_down(parent, event, thread).await?;
            }
            return Ok(());
        }
        // An answer in a root the desk forwarded up goes to the asker's
        // thread, whoever it is addressed to above.
        if event.kind == Kind::Answer
            && let Some(root) = event.thread
        {
            let key = format!("{UP}{}:{root}", event.committee);
            if let Some(origin) = self.get::<Origin>(&key).await? {
                if is_provisional(event) {
                    return Ok(());
                }
                return self.relay_down(parent, event, &origin).await;
            }
        }
        // A status is a step of its thread, addressed to nobody: a
        // person's, in a thread brought down, closes or resumes it here.
        if event.kind == Kind::Status {
            return match event.thread {
                Some(thread) => self.bring_status_down(parent, event, thread, above).await,
                None => Ok(()),
            };
        }
        let for_us = event.to.iter().find_map(|a| match a {
            Address::Child { senate, committee } if senate == name => Some(committee.clone()),
            _ => None,
        });
        if let Some(committee) = for_us {
            let thread = event.thread.unwrap_or(event.seq);
            if settled
                .get(&thread)
                .is_some_and(|&settled_at| event.seq < settled_at)
            {
                let down_key = format!("{DOWN}{}:{thread}", event.committee);
                if self.get::<Brought>(&down_key).await?.is_none() {
                    return Ok(());
                }
            }
            return self.bring_down(parent, event, committee, above).await;
        }
        Ok(())
    }

    /// Our own final answer above in a thread already brought down here:
    /// normally the local thread already holds the answer that produced it
    /// (no-op). If it does not (for instance after restoring an older local
    /// log), mirror it down so the thread does not remain open on the desk;
    /// `meta::ORIGIN` above ensures `on_here` never echoes it back up.
    async fn mirror_own_answer_down(
        &self,
        parent: &SenatePath,
        event: &Event,
        thread: Seq,
    ) -> Result<(), Pass> {
        let down_key = format!("{DOWN}{}:{thread}", event.committee);
        let Some(brought) = self.get::<Brought>(&down_key).await? else {
            return Ok(());
        };
        let existing = self
            .hub
            .thread(&brought.committee, brought.seq)
            .await
            .map_err(|e| Pass::Failed(format!("reading local thread {}: {e}", brought.seq)))?;
        let down_id = derived(event, "uplink:down");
        if existing
            .iter()
            .any(|local| local.id == down_id || derived(local, "uplink:up") == event.id)
        {
            return Ok(());
        }
        let origin = Origin {
            locator: Locator::at(
                parent.clone().absolute(),
                event.committee.clone(),
                event.from.clone(),
            ),
            thread,
        };
        let answered_by = event
            .meta
            .get(meta::ANSWERED_BY)
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| origin.locator.to_string());
        let mut here = NewEvent::new(
            brought.committee,
            Kind::Answer,
            Address::Committee,
            &event.body,
        )
        .to(Address::Speaker)
        .in_thread(brought.seq)
        .with_id(down_id)
        .with_meta(meta::ORIGIN, origin.value())
        .with_meta(meta::ANSWERED_BY, serde_json::Value::String(answered_by));
        here.refs = event.refs.clone();
        self.hub
            .append(here)
            .await
            .map_err(|e| Pass::Failed(format!("mirroring answer {} down: {e}", event.id)))?;
        Ok(())
    }

    /// An item above for this Senate's desk: a message on `committee` here
    /// from `committee` to `speaker`.
    async fn bring_down(
        &self,
        parent: &SenatePath,
        event: &Event,
        committee: CommitteeId,
        above: &Above,
    ) -> Result<(), Pass> {
        let thread = event.thread.unwrap_or(event.seq);
        let origin = Origin {
            locator: Locator::at(
                parent.clone().absolute(),
                event.committee.clone(),
                event.from.clone(),
            ),
            thread,
        };
        let intended = senate_core::locator::intended(event)
            .unwrap_or_else(|| Locator::at(self.here(), committee.clone(), Address::Speaker));
        let down_key = format!("{DOWN}{}:{thread}", event.committee);
        let kept: Option<Brought> = self.get(&down_key).await?;
        // A new thread for a committee archived here: said above, in its
        // thread, and passed over (the committee takes no new threads).
        if kept.is_none() && self.archived_here(&committee).await? {
            return self.refuse_archived(event, &committee, thread).await;
        }
        let brought = kept.as_ref().filter(|b| b.committee == committee);
        // The seat it is for: the one named, else the one its thread here
        // was brought to.
        let seat = match self.seat_of(&intended, &committee) {
            Some(seat) => Some(seat),
            None => match brought {
                Some(b) => self.seat_of_root(&committee, b.seq).await?,
                None => None,
            },
        };
        let to = match seat {
            Some(seat) if self.online_here(&committee, &seat).await? => Address::Senator(seat),
            _ => Address::Speaker,
        };
        let mut here = NewEvent::new(
            committee.clone(),
            event.kind.clone(),
            Address::Committee,
            &event.body,
        )
        .to(to)
        .with_id(derived(event, "uplink:down"))
        .with_meta(meta::ORIGIN, origin.value())
        .with_meta(
            meta::INTENDED,
            serde_json::Value::String(intended.to_string()),
        );
        here.refs = event.refs.clone();
        if here.kind == Kind::Answer {
            here = here.with_meta(
                meta::ANSWERED_BY,
                serde_json::json!(origin.locator.to_string()),
            );
        }
        // Platform source is server-owned above. A local senator, including
        // one presiding as Speaker, cannot supply it through the append API.
        if event.from == Address::Speaker
            && matches!(
                event.kind,
                Kind::Question | Kind::Request | Kind::Note | Kind::Answer
            )
            && let Some(source) = &event.source
        {
            here.source = Some(source.clone());
            if !source.simulated {
                here.on_behalf_of = event
                    .on_behalf_of
                    .as_ref()
                    .filter(|a| {
                        a.as_guest().is_some()
                            || (!source.sender_is_bot && above.people.is_person_address(a))
                    })
                    .cloned();
            }
        }
        // A person's own word above, when it is one: it answers the seat
        // here that waits on a person, whoever carried it.
        let word = above
            .word_of(event)
            .filter(|_| matches!(event.kind, Kind::Answer | Kind::Note));
        let mut answered = None;
        if let Some(b) = brought {
            here = here.in_thread(b.seq);
            let relayed = event.from == Address::Speaker && event.source.is_some();
            if (relayed || word.is_some())
                && let Some((committee, seq, recipient)) = &b.recipient
            {
                here.committee = committee.clone();
                here.thread = Some(*seq);
                here.to = vec![recipient.clone()];
                answered = word.map(|person| (committee.clone(), *seq, recipient.clone(), person));
            }
        }
        let stored = self
            .hub
            .append(here)
            .await
            .map_err(|e| Pass::Failed(format!("bringing {} down: {e}", event.id)))?;
        if let Some((committee, seq, seat, person)) = answered {
            self.resume_below(parent, event, &committee, seq, &seat, &person)
                .await?;
        }
        if kept.is_none() {
            // Read again after a reset, it is stored already, and where it
            // was put then is where its thread stays.
            let b = Brought {
                committee,
                seq: stored.event.thread.unwrap_or(stored.event.seq),
                recipient: None,
            };
            self.put(&down_key, &b).await?;
        }
        Ok(())
    }

    /// Whether the thread `thread` on `committee` here is parked on a
    /// person, as of the event `upto`: an escalation is in force.
    async fn parked_here(
        &self,
        committee: &CommitteeId,
        thread: Seq,
        upto: Seq,
    ) -> Result<bool, Pass> {
        let events = self
            .hub
            .thread(committee, thread)
            .await
            .map_err(|e| Pass::Failed(format!("reading the thread {thread} here: {e}")))?;
        let mut board = TaskBoard::new(self.hub.roster_now().people());
        for event in events.iter().filter(|e| e.seq <= upto) {
            board.observe(event);
        }
        Ok(board.get(thread).is_some_and(|t| t.escalation.is_some()))
    }

    /// Append `up` above, and where it is stored there. `Err` when the
    /// Senate above did not answer (the pass is over); the inner error
    /// when it refused.
    async fn send_up(&self, up: &NewEvent) -> Result<Result<Seq, ApiClientError>, Pass> {
        match tokio::time::timeout(TIMEOUT, self.above.append(up)).await {
            Err(_) => Err(Pass::Lost("timed out".into())),
            Ok(Ok(stored)) => Ok(Ok(stored.event.seq)),
            Ok(Err(e)) => match lost_or_failed(&e) {
                lost @ Pass::Lost(_) => Err(lost),
                Pass::Failed(_) => Ok(Err(e)),
            },
        }
    }

    /// Say above that the thread no longer waits on a person: the child's
    /// own withdrawal of the escalation it passed up, after `cause`. Its
    /// id is the escalation's, so it is stored there once.
    async fn withdraw_above(
        &self,
        cause: &Event,
        pending: &Escalated,
        by: &Locator,
        reason: Option<String>,
    ) -> Result<(), Pass> {
        let mut status = StatusPayload::new(StatusState::Processing);
        status.withdraw = true;
        status.reason = reason;
        let up = NewEvent::new(
            pending.above.clone(),
            Kind::Status,
            Address::child(self.config.name.clone(), pending.desk.clone()),
            "",
        )
        .in_thread(pending.thread)
        .with_id(pending.resolve.clone())
        .with_meta(meta::STATUS, status.value())
        .with_meta(meta::ANSWERED_BY, serde_json::Value::String(by.to_string()));
        if let Err(why) = self.send_up(&up).await? {
            // Refused above: it will be refused again. Said, and passed over.
            tracing::warn!(id = %cause.id, "the Senate above refused the withdrawal of an escalation: {why}");
        }
        Ok(())
    }

    /// The person asked above has spoken (`event`, now delivered to `seat`
    /// in its thread `seq` on `committee` here): the escalation that was
    /// passed up is over. It is withdrawn here when the person's word did
    /// not end it by itself (it carries no platform source, or the person
    /// asked above is not the one named here), and above, where a reply
    /// relayed by the Speaker's office leaves it in force. Somebody else's
    /// word, or one said above before the escalation got there, is
    /// delivered and changes nothing: the thread still waits on whom it
    /// was passed to.
    async fn resume_below(
        &self,
        parent: &SenatePath,
        event: &Event,
        committee: &CommitteeId,
        seq: Seq,
        seat: &Address,
        person: &Address,
    ) -> Result<(), Pass> {
        let key = format!("{ESCALATED}{committee}:{seq}");
        let Some(pending) = self.get::<Escalated>(&key).await? else {
            return Ok(());
        };
        if event.seq <= pending.at
            || person.as_senator().map(SenatorName::name) != Some(&pending.asked)
        {
            return Ok(());
        }
        if self.parked_here(committee, seq, Seq(u64::MAX)).await? {
            let mut status = StatusPayload::new(StatusState::Processing);
            status.withdraw = true;
            self.status_below(parent, event, committee, seq, &status, "uplink:down-resume")
                .await?;
        }
        let by = Locator::at(self.here(), committee.clone(), seat.clone());
        self.withdraw_above(event, &pending, &by, None).await?;
        self.drop_key(&key).await
    }

    /// A `status` here in the thread `seq` on `committee`, written for the
    /// event above it follows from: `from: committee`, which the task fold
    /// lets withdraw an escalation, and which carries where it started so
    /// it is never sent back up.
    async fn status_below(
        &self,
        parent: &SenatePath,
        event: &Event,
        committee: &CommitteeId,
        seq: Seq,
        status: &StatusPayload,
        what: &str,
    ) -> Result<(), Pass> {
        let origin = Origin {
            locator: Locator::at(
                parent.clone().absolute(),
                event.committee.clone(),
                event.from.clone(),
            ),
            thread: event.thread.unwrap_or(event.seq),
        };
        let here = NewEvent::new(
            committee.clone(),
            Kind::Status,
            Address::Committee,
            status.reason.as_deref().unwrap_or_default(),
        )
        .in_thread(seq)
        .with_id(derived(event, what))
        .with_meta(meta::STATUS, status.value())
        .with_meta(meta::ORIGIN, origin.value())
        .with_meta(
            meta::ANSWERED_BY,
            serde_json::Value::String(origin.locator.to_string()),
        );
        self.hub
            .append(here)
            .await
            .map_err(|e| Pass::Failed(format!("bringing the status {} down: {e}", event.id)))?;
        Ok(())
    }

    /// A person's `status` above in a thread that was brought down and
    /// waits on a person here: archived there, it is archived here (their
    /// refusal, or their closing it); in progress again by the person who
    /// was asked, the escalation here is withdrawn. Anything else a status
    /// above says (progress, a takeover, somebody presiding) stays above.
    async fn bring_status_down(
        &self,
        parent: &SenatePath,
        event: &Event,
        thread: Seq,
        above: &Above,
    ) -> Result<(), Pass> {
        let Some(status) = StatusPayload::of(event) else {
            return Ok(());
        };
        if status.takeover.is_some()
            || status.escalated_to.is_some()
            || !matches!(
                status.state,
                StatusState::Processing | StatusState::Archived
            )
        {
            return Ok(());
        }
        let Some(person) = above.word_of(event) else {
            return Ok(());
        };
        let down_key = format!("{DOWN}{}:{thread}", event.committee);
        let Some((committee, seq, _)) = self
            .get::<Brought>(&down_key)
            .await?
            .and_then(|b| b.recipient)
        else {
            return Ok(());
        };
        let key = format!("{ESCALATED}{committee}:{seq}");
        // What was passed up after this status is not what it speaks of.
        let pending = self
            .get::<Escalated>(&key)
            .await?
            .filter(|p| event.seq > p.at);
        let archived = status.state == StatusState::Archived;
        let asked = pending
            .as_ref()
            .is_some_and(|p| person.as_senator().map(SenatorName::name) == Some(&p.asked));
        if !archived && !asked {
            return Ok(());
        }
        let mut here = StatusPayload::new(status.state);
        here.withdraw = !archived;
        here.reason = status.reason;
        self.status_below(parent, event, &committee, seq, &here, "uplink:down")
            .await?;
        if pending.is_some() {
            // Over above by the status itself: nothing to say back.
            self.drop_key(&key).await?;
        }
        Ok(())
    }

    /// The root of the thread `thread` above, read again.
    async fn root_above(
        &self,
        committee: &CommitteeId,
        thread: Seq,
    ) -> Result<Option<Event>, Pass> {
        let Some(before) = thread.0.checked_sub(1) else {
            return Ok(None);
        };
        let page =
            match tokio::time::timeout(TIMEOUT, self.above.events(committee, Seq(before), Some(1)))
                .await
            {
                Err(_) => return Err(Pass::Lost("timed out".into())),
                Ok(Ok(page)) => page,
                Ok(Err(e)) => {
                    return match lost_or_failed(&e) {
                        lost @ Pass::Lost(_) => Err(lost),
                        Pass::Failed(_) => Ok(None),
                    };
                }
            };
        Ok(page
            .events
            .into_iter()
            .next()
            .and_then(|raw| match decode_event(raw) {
                Decoded::Event(root) if root.seq == thread && root.thread.is_none() => Some(*root),
                _ => None,
            }))
    }

    /// Whom the Senate above may be asked for `person`, a person here, in
    /// the order tried: the same handle when it has that person; whoever
    /// asked the thread there; this Senate's owner there. Only people of
    /// the Senate above; none when it has none of them.
    async fn people_to_ask(&self, origin: &Origin, person: &Name) -> Result<Vec<Name>, Pass> {
        let Some(above) = &self.known else {
            return Ok(Vec::new());
        };
        let mut found: Vec<Name> = Vec::new();
        let mut add = |name: &Name| {
            if above.is_person(name) && !found.contains(name) {
                found.push(name.clone());
            }
        };
        add(person);
        let root = match origin.locator.committee() {
            Some(committee) => self.root_above(committee, origin.thread).await?,
            None => None,
        };
        let askers = root
            .iter()
            .flat_map(|root| [root.on_behalf_of.as_ref(), Some(&root.from)])
            .flatten()
            .chain([origin.locator.address()]);
        for asker in askers {
            if let Some(senator) = asker.as_senator() {
                add(senator.name());
            }
        }
        add(self.config.speaker.name());
        add(&above.person);
        Ok(found)
    }

    /// A seat here parked a thread from above on `person`: pass that up as
    /// the structured `status` it is, naming a person the Senate above
    /// has. One it refuses for that person (403: not theirs to be asked)
    /// is tried for the next; when it takes none as a status (a Senate
    /// from before this answers 400, as does a thread that is no task
    /// there), `legacy` goes up instead, the note it always was.
    async fn pass_escalation_up(
        &self,
        event: &Event,
        desk: &CommitteeId,
        origin: &Origin,
        person: &Name,
        reason: Option<&str>,
        legacy: NewEvent,
    ) -> Result<(), Pass> {
        let text = reason
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| self.config.locale.pick("请回复。", "Please reply."));
        for asked in self.people_to_ask(origin, person).await? {
            let mut status = StatusPayload::new(StatusState::Suspended);
            status.escalated_to = Some(asked.clone());
            status.reason = Some(text.to_owned());
            let mut up = NewEvent::new(
                legacy.committee.clone(),
                Kind::Status,
                legacy.from.clone(),
                text,
            )
            .in_thread(origin.thread)
            .with_id(derived(event, "uplink:escalate"))
            .with_meta(meta::STATUS, status.value());
            for key in [meta::ANSWERED_BY, meta::ACTED_BY] {
                if let Some(value) = legacy.meta.get(key) {
                    up = up.with_meta(key, value.clone());
                }
            }
            match self.send_up(&up).await? {
                Ok(at) => {
                    let pending = Escalated {
                        above: legacy.committee.clone(),
                        thread: origin.thread,
                        desk: desk.clone(),
                        seq: event.seq,
                        at,
                        asked,
                        resolve: derived(event, "uplink:resolve"),
                    };
                    // The status is a step of the thread it parks.
                    let thread = event.thread.unwrap_or(event.seq);
                    let key = format!("{ESCALATED}{}:{thread}", event.committee);
                    return self.put(&key, &pending).await;
                }
                Err(why) if why.status() == Some(403) => {
                    tracing::debug!(id = %event.id, %asked, "the Senate above will not ask this person: {why}");
                }
                Err(why) => {
                    tracing::info!(id = %event.id, "the Senate above takes no status for this thread; passing the escalation up as a note: {why}");
                    break;
                }
            }
        }
        if let Err(why) = self.send_up(&legacy).await? {
            tracing::warn!(id = %event.id, "the Senate above refused the thread update: {why}");
        }
        Ok(())
    }

    /// An event here in a thread whose escalation is in force above: when
    /// the thread no longer waits on a person here (they answered here,
    /// the seat took it back, it was closed), say so above, once.
    async fn settle_escalation(&self, event: &Event, thread: Seq) -> Result<(), Pass> {
        let key = format!("{ESCALATED}{}:{thread}", event.committee);
        let Some(pending) = self.get::<Escalated>(&key).await? else {
            return Ok(());
        };
        if event.seq <= pending.seq
            || self
                .parked_here(&event.committee, thread, event.seq)
                .await?
        {
            return Ok(());
        }
        let by = local_author(
            &self.here(),
            &event.committee,
            &event.from,
            event.meta.get(meta::ANSWERED_BY),
        );
        let closed = StatusPayload::of(event).is_some_and(|s| s.state == StatusState::Archived);
        // Closed by the Senate above itself (its person's `archived`,
        // brought down): it knows, and a withdrawal would open it again.
        let from_above = Origin::of(event)
            .and_then(|origin| origin.locator.senate().cloned())
            .is_some_and(|senate| !self.here().ends_with(&senate));
        if closed && from_above {
            return self.drop_key(&key).await;
        }
        let reason = closed.then(|| {
            self.config
                .locale
                .pick(
                    "该线程已在下级 Senate 关闭。",
                    "Closed in the child Senate.",
                )
                .to_owned()
        });
        self.withdraw_above(event, &pending, &by, reason).await?;
        self.drop_key(&key).await
    }

    async fn archived_here(&self, committee: &CommitteeId) -> Result<bool, Pass> {
        let (_, archived) = self
            .hub
            .committees_by_archive()
            .await
            .map_err(|e| Pass::Failed(format!("listing the committees here: {e}")))?;
        Ok(archived.contains(committee))
    }

    /// Tell the asker above that `committee` here is archived.
    async fn refuse_archived(
        &self,
        event: &Event,
        committee: &CommitteeId,
        thread: Seq,
    ) -> Result<(), Pass> {
        let name = &self.config.name;
        let body = format!(
            "The committee {committee} of {name} is archived and takes no new threads: \
             this was not delivered. Its Speaker can unarchive it (`senate committees unarchive {committee}`)."
        );
        let up = NewEvent::new(
            event.committee.clone(),
            Kind::Note,
            Address::child(name.clone(), committee.clone()),
            body,
        )
        .to(event.from.clone())
        .in_thread(thread)
        .with_id(derived(event, "uplink:archived"));
        match tokio::time::timeout(TIMEOUT, self.above.append(&up)).await {
            Err(_) => Err(Pass::Lost("timed out".into())),
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => match lost_or_failed(&e) {
                lost @ Pass::Lost(_) => Err(lost),
                Pass::Failed(why) => {
                    tracing::warn!(id = %event.id, "the Senate above refused the archived notice: {why}");
                    Ok(())
                }
            },
        }
    }

    /// The seat of this Senate on `committee` that `intended` names, if it
    /// names one.
    fn seat_of(&self, intended: &Locator, committee: &CommitteeId) -> Option<SenatorName> {
        let here = intended.senate().is_some_and(|s| self.here().ends_with(s));
        match intended.address() {
            Address::Senator(seat) if here && intended.committee() == Some(committee) => {
                Some(seat.clone())
            }
            _ => None,
        }
    }

    /// The seat the root `seq` on `committee` here was brought to, when it
    /// was brought to one rather than to the desk.
    async fn seat_of_root(
        &self,
        committee: &CommitteeId,
        seq: Seq,
    ) -> Result<Option<SenatorName>, Pass> {
        let root = self
            .hub
            .get(committee, seq)
            .await
            .map_err(|e| Pass::Failed(format!("reading the root {seq} here: {e}")))?;
        Ok(root.and_then(|r| match r.to.as_slice() {
            [Address::Senator(seat)] => Some(seat.clone()),
            _ => None,
        }))
    }

    /// Whether `seat` is connected on `committee` here now.
    async fn online_here(&self, committee: &CommitteeId, seat: &SenatorName) -> Result<bool, Pass> {
        let page = self
            .hub
            .presence(committee)
            .await
            .map_err(|e| Pass::Failed(format!("reading the presence on {committee}: {e}")))?;
        Ok(page
            .agents
            .iter()
            .any(|p| &p.agent == seat && p.state == PresenceState::Online))
    }

    /// An answer above in a root the desk forwarded up: into the asker's
    /// thread here.
    async fn relay_down(
        &self,
        parent: &SenatePath,
        event: &Event,
        origin: &Origin,
    ) -> Result<(), Pass> {
        let Some(committee) = origin.locator.committee().cloned() else {
            return Ok(());
        };
        let answered_by = Locator::at(
            parent.clone().absolute(),
            event.committee.clone(),
            event.from.clone(),
        );
        let mut here = NewEvent::new(committee, Kind::Answer, Address::Speaker, &event.body)
            .to(origin.locator.address().clone())
            .in_thread(origin.thread)
            .with_id(derived(event, "uplink:relay-down"))
            .with_meta(
                meta::ANSWERED_BY,
                serde_json::Value::String(answered_by.to_string()),
            );
        here.refs = event.refs.clone();
        self.hub
            .append(here)
            .await
            .map_err(|e| Pass::Failed(format!("relaying {} down: {e}", event.id)))?;
        Ok(())
    }

    /// What is new here.
    async fn up(&mut self) -> Result<(), Pass> {
        let committees = self
            .hub
            .committees()
            .await
            .map_err(|e| Pass::Failed(e.to_string()))?;
        for committee in committees {
            let key = format!("{CHILD_CURSOR}{committee}");
            let mut cursor: Seq = self.get(&key).await?.unwrap_or(Seq::ZERO);
            loop {
                let events = self
                    .hub
                    .read(&committee, cursor, PAGE)
                    .await
                    .map_err(|e| Pass::Failed(e.to_string()))?;
                let full = events.len() == PAGE;
                for event in events {
                    self.on_here(&event).await?;
                    cursor = cursor.max(event.seq);
                    self.put(&key, &cursor).await?;
                }
                if !full {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Attach the delivered seat to the existing mapping for this incoming
    /// task. Old log epochs and unrelated roots cannot redirect a reply.
    async fn link_recipient(
        &self,
        incoming: &Event,
        local: &Event,
        seq: Seq,
        seat: &Address,
    ) -> Result<bool, Pass> {
        let Some(origin) = Origin::of(incoming).filter(|_| incoming.from == Address::Committee)
        else {
            return Ok(false);
        };
        let Some(above) = origin.locator.committee() else {
            return Ok(false);
        };
        let key = format!("{DOWN}{above}:{}", origin.thread);
        let Some(mut brought) = self.get::<Brought>(&key).await? else {
            return Ok(false);
        };
        if brought.committee != incoming.committee || brought.seq != incoming.seq {
            return Ok(false);
        }
        brought.recipient = Some((local.committee.clone(), seq, seat.clone()));
        self.put(&key, &brought).await?;
        Ok(true)
    }

    /// One event here: an answer in a thread that came from above goes up,
    /// as does a seat parking that thread on a person, and the end of that.
    async fn on_here(&self, event: &Event) -> Result<(), Pass> {
        let Some(parent) = self.parent() else {
            return Ok(());
        };
        if let Some(thread) = event.thread {
            self.settle_escalation(event, thread).await?;
        }
        if event.thread.is_none()
            && event.from == Address::Speaker
            && event.source.is_some()
            && let Some(local) = Origin::of(event)
            && local.locator.senate() == Some(&self.here())
            && let Some(committee) = local.locator.committee()
            && let [seat @ Address::Senator(_)] = event.to.as_slice()
            && let Some(incoming) = self
                .hub
                .get(committee, local.thread)
                .await
                .map_err(|e| Pass::Failed(e.to_string()))?
        {
            self.link_recipient(&incoming, event, event.seq, seat)
                .await?;
        }
        // An archive names the notice by seq and stable ID. Follow the notice's
        // original link even if this worker has since started another task.
        let archived = if let Some(id) = event
            .meta
            .get(meta::HOSTED_APPROVAL)
            .and_then(|v| v.as_str())
            && let Some(seq) = event.thread
            && senate_core::StatusPayload::of(event)
                .is_some_and(|s| s.state == senate_core::StatusState::Archived)
        {
            self.hub
                .get(&event.committee, seq)
                .await
                .map_err(|e| Pass::Failed(e.to_string()))?
                .filter(|notice| {
                    notice.id.to_string() == id
                        && (notice.from == event.from || event.from == Address::Speaker)
                })
        } else {
            None
        };
        let notice = archived.as_ref().unwrap_or(event);
        let roster = self.hub.roster_now();
        let approval = notice
            .meta
            .get(meta::APPROVAL_WAIT)
            .filter(|_| notice.is_hosted_approval(&roster.people()));
        // A seat parking the thread on a person is passed up as that; a
        // hosted session's permission prompt never is (it stays a note),
        // and a plain question to a person goes up as the note it was.
        let escalation = senate_core::StatusPayload::of(event)
            .filter(|s| s.takeover.is_none() && s.state == senate_core::StatusState::Suspended)
            .and_then(|s| s.escalated_to.map(|person| (person, s.reason)));
        let escalated = escalation.is_some() && approval.is_none();
        let question = escalation.or_else(|| match event.to.as_slice() {
            [to] if approval.is_none()
                && event.kind == Kind::Question
                && roster.is_person_address(to) =>
            {
                Some((to.as_senator()?.name().clone(), Some(event.body.clone())))
            }
            _ => None,
        });
        let (root_seq, kind, body) = if let Some(wait) = approval {
            let (Some(root), Some(label)) = (wait["thread"].as_u64(), wait["label"].as_str())
            else {
                return Ok(());
            };
            let locale = self.config.locale;
            let outcome = event.meta.get(meta::APPROVAL_WAIT);
            let prefix = if archived.is_none() {
                locale.pick("等待授权：", "Waiting for approval: ")
            } else {
                match outcome.and_then(|v| v["decision"].as_str()) {
                    Some("allow" | "allow_for_session") => locale.pick("已授权：", "Approved: "),
                    Some("deny" | "cancel") => locale.pick("已拒绝：", "Denied: "),
                    _ if outcome.is_some_and(|v| v["dismissed"] == true) => {
                        locale.pick("提示已消失，未收到答复：", "Prompt went away unanswered: ")
                    }
                    _ => locale.pick("不再等待：", "No longer waiting: "),
                }
            };
            let mut body = format!("{prefix}{label}");
            if archived.is_some()
                && let Some(actor) = outcome.and_then(|v| v["actor"].as_str())
            {
                body.push_str(&match locale {
                    Locale::Zh => format!("（由 {actor} 决定）"),
                    Locale::En => format!(" (by {actor})"),
                });
            }
            (Seq(root), Kind::Note, body)
        } else if let Some((person, reason)) = &question {
            let Some(root) = event.thread else {
                return Ok(());
            };
            let text = reason
                .as_deref()
                .filter(|r| !r.is_empty())
                .unwrap_or_else(|| self.config.locale.pick("请回复。", "Please reply."));
            (
                root,
                Kind::Note,
                format!("{}: {text}", Address::senior(person).in_text()),
            )
        } else if event.kind == Kind::Answer && !is_provisional(event) {
            let Some(root) = event.thread else {
                return Ok(());
            };
            (root, Kind::Answer, event.body.clone())
        } else {
            return Ok(());
        };
        // What came down as an answer is not sent back up.
        let from_above = |key: &str| {
            event
                .meta
                .get(key)
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<Locator>().ok())
                .and_then(|l| l.senate().cloned())
                .is_some_and(|s| !self.here().ends_with(&s))
        };
        if from_above(meta::ANSWERED_BY) {
            return Ok(());
        }
        // Nor is anything the uplink itself brought down (it carries where
        // it started above): an answer given above in this Senate's name
        // while it was offline lands in the desk's thread as an answer,
        // and is not this Senate's to say again.
        let brought = Origin::of(event)
            .and_then(|origin| origin.locator.senate().cloned())
            .is_some_and(|senate| !self.here().ends_with(&senate));
        if brought {
            return Ok(());
        }
        let Some(mut root) = self
            .hub
            .get(&event.committee, root_seq)
            .await
            .map_err(|e| Pass::Failed(e.to_string()))?
        else {
            return Ok(());
        };
        if approval.is_some() || question.is_some() {
            // Accept a link only from the seat that received the task, or its desk worker.
            let at_desk = root.to.contains(&Address::Speaker)
                && self.hub.office().is_some_and(|o| {
                    o.agent_workers()
                        .any(|a| Some(a) == notice.from.as_senator())
                });
            if root.thread.is_some() || (!root.to.contains(&notice.from) && !at_desk) {
                return Ok(());
            }
            // A desk-forwarded task names the original incoming thread locally.
            let forwarded = Origin::of(&root)
                .filter(|origin| origin.locator.senate() == Some(&self.here()))
                .and_then(|origin| Some((origin.locator.committee()?.clone(), origin.thread)))
                .or_else(|| {
                    Some((
                        root.committee.clone(),
                        Seq(root.meta.get(meta::RELAYED_FROM)?.as_u64()?),
                    ))
                });
            if root.from == Address::Speaker
                && let Some((committee, seq)) = forwarded
            {
                let Some(incoming) = self
                    .hub
                    .get(&committee, seq)
                    .await
                    .map_err(|e| Pass::Failed(e.to_string()))?
                else {
                    return Ok(());
                };
                root = incoming;
            }
        }
        // A Speaker's chat relay can point at a chat event that also has
        // an origin. Only an incoming task can carry an approval wait up.
        if approval.is_some()
            && (root.thread.is_some() || !matches!(root.kind, Kind::Question | Kind::Request))
        {
            return Ok(());
        }
        let Some(origin) = Origin::of(&root) else {
            return Ok(());
        };
        let above = origin
            .locator
            .senate()
            .is_some_and(|s| parent.clone().absolute().ends_with(s) && !self.here().ends_with(s));
        if !above || root.from != Address::Committee {
            return Ok(());
        }
        let Some(asked_on) = origin.locator.committee().cloned() else {
            return Ok(());
        };
        let answered_by = local_author(
            &self.here(),
            &event.committee,
            &event.from,
            event.meta.get(meta::ANSWERED_BY),
        );
        let mut up = NewEvent::new(
            asked_on.clone(),
            kind,
            Address::child(self.config.name.clone(), root.committee.clone()),
            body,
        )
        .to(origin.locator.address().clone())
        .in_thread(origin.thread)
        .with_id(match &archived {
            Some(notice) => derived(notice, "uplink:approval-ended"),
            None => derived(event, "uplink:up"),
        })
        .with_meta(
            meta::ANSWERED_BY,
            serde_json::Value::String(answered_by.to_string()),
        );
        if approval.is_some() {
            up = up.with_meta(meta::APPROVAL_WAIT, serde_json::Value::Bool(true));
        }
        if let Some(acted_by) = event.meta.get(meta::ACTED_BY) {
            up = up.with_meta(meta::ACTED_BY, acted_by.clone());
        }
        up.refs = event.refs.clone();
        if let Some((person, reason)) = question {
            if !self
                .link_recipient(&root, event, root_seq, &event.from)
                .await?
            {
                return Ok(());
            }
            up = up.with_meta(meta::RELAY_ASKED_PERSON, serde_json::json!(person));
            if escalated {
                return self
                    .pass_escalation_up(
                        event,
                        &root.committee,
                        &origin,
                        &person,
                        reason.as_deref(),
                        up,
                    )
                    .await;
            }
        }
        if let Err(why) = self.send_up(&up).await? {
            // Refused above: it will be refused again. Said, and passed over.
            tracing::warn!(id = %event.id, "the Senate above refused the thread update: {why}");
        }
        Ok(())
    }
}

/// A desk-forwarded answer already carries the seat that wrote it.
fn local_author(
    here: &SenatePath,
    committee: &CommitteeId,
    sender: &Address,
    by: Option<&serde_json::Value>,
) -> Locator {
    if sender == &Address::Speaker
        && let Some(seat) = by
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<Locator>().ok())
        && seat.senate() == Some(here)
        && seat.address().as_senator().is_some()
    {
        return seat;
    }
    Locator::at(here.clone(), committee.clone(), sender.clone())
}

/// A connection failure (register again), or a refusal.
fn lost_or_failed(e: &ApiClientError) -> Pass {
    match e {
        ApiClientError::Http(_) => Pass::Lost(e.to_string()),
        ApiClientError::Api { status: 401, .. } => Pass::Lost(e.to_string()),
        _ => Pass::Failed(e.to_string()),
    }
}

/// The id of what `event` becomes on the other side: derived, so crossing
/// it again stores nothing new.
fn derived(event: &Event, what: &str) -> EventId {
    EventId::derived(
        u64::try_from(event.ts.timestamp_millis()).unwrap_or_default(),
        &format!("{what}:{}", event.id),
    )
}

#[cfg(test)]
mod attribution_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn desk_forwarded_answer_keeps_the_original_local_seat() {
        let here = "/senate/child".parse().unwrap();
        let committee = CommitteeId::new("desk").unwrap();
        let by = serde_json::json!("/senate/child::work::senator::agy");
        assert_eq!(
            local_author(&here, &committee, &Address::Speaker, Some(&by)).to_string(),
            by.as_str().unwrap()
        );
    }

    /// Whose word an event above is: only what a person there wrote, what
    /// the Speaker's office relayed for one from a chat platform, and what
    /// its built-in session wrote for one.
    #[test]
    fn only_a_persons_own_word_above_counts_as_theirs() {
        let above = Above {
            people: People::new(["alice".parse().unwrap(), "bob".parse().unwrap()]),
            built_in: Some("clerk".parse().unwrap()),
            person: "alice".parse().unwrap(),
        };
        let committee = CommitteeId::new("desk").unwrap();
        let alice: Address = "senator::alice".parse().unwrap();
        let source = |simulated: bool| senate_core::Source {
            platform: "chat".into(),
            group_id: "team".into(),
            group_name: None,
            simulated,
            sender_is_bot: false,
            sender_bot_id: None,
            simulated_by: None,
        };
        let event = |from: &str| {
            NewEvent::new(
                committee.clone(),
                Kind::Answer,
                from.parse().unwrap(),
                "use main",
            )
        };
        let word = |new: NewEvent| above.word_of(&new.into_event(Seq(7), chrono::Utc::now()));
        let acted = |by: &str| serde_json::json!(by);

        // Written by them: an app, the CLI.
        assert_eq!(word(event("senator::alice")), Some(alice.clone()));
        // Relayed for them from a chat platform (the server sets `source`).
        assert_eq!(
            word(
                event("speaker")
                    .on_behalf_of(alice.clone())
                    .with_source(source(false))
            ),
            Some(alice.clone())
        );
        // Even a contradictory human attribution gives a bot no authority.
        assert_eq!(
            word(
                event("speaker")
                    .on_behalf_of(alice.clone())
                    .with_source(senate_core::Source {
                        sender_is_bot: true,
                        sender_bot_id: Some("ou_bot".into()),
                        ..source(false)
                    })
            ),
            None
        );
        // Written for them by the built-in session (a direct approval).
        assert_eq!(
            word(
                event("speaker")
                    .on_behalf_of(alice.clone())
                    .with_meta(meta::ACTED_BY, acted("clerk"))
            ),
            Some(alice.clone())
        );

        // A senator presiding as Speaker speaks for nobody.
        assert_eq!(
            word(
                event("speaker")
                    .on_behalf_of(alice.clone())
                    .with_meta(meta::ACTED_BY, acted("bob"))
            ),
            None
        );
        assert_eq!(word(event("speaker").on_behalf_of(alice.clone())), None);
        // Nor does the office speak for itself, or for somebody the Senate
        // above does not have.
        assert_eq!(word(event("speaker").with_source(source(false))), None);
        assert_eq!(
            word(
                event("speaker")
                    .on_behalf_of("senator::zoe".parse().unwrap())
                    .with_source(source(false))
            ),
            None
        );
        // A simulated message is nobody's word, whoever it names.
        assert_eq!(
            word(
                event("speaker")
                    .on_behalf_of(alice.clone())
                    .with_source(source(true))
            ),
            None
        );
        // An agent's is its own, as is another Senate's desk's.
        assert_eq!(word(event("senator::claude")), None);
        assert_eq!(word(event("north-desk::desk::speaker")), None);
        assert_eq!(
            word(event("senator::claude").on_behalf_of(alice.clone())),
            None
        );
        // With no built-in session above, nothing is written "by" one.
        let presided = Above {
            built_in: None,
            ..above.clone()
        };
        assert_eq!(
            presided.word_of(
                &event("speaker")
                    .on_behalf_of(alice)
                    .with_meta(meta::ACTED_BY, acted("clerk"))
                    .into_event(Seq(7), chrono::Utc::now())
            ),
            None
        );
    }

    /// What crosses is stored under an id derived from what it came from,
    /// one per purpose: crossing again stores nothing new, and an
    /// escalation, its legacy note and its withdrawal never collide.
    #[test]
    fn what_crosses_is_keyed_to_what_it_came_from() {
        let committee = CommitteeId::new("desk").unwrap();
        let parked = NewEvent::new(
            committee,
            Kind::Status,
            "senator::claude".parse().unwrap(),
            "",
        )
        .into_event(Seq(3), chrono::Utc::now());
        let purposes = [
            "uplink:escalate",
            "uplink:up",
            "uplink:resolve",
            "uplink:down",
        ];
        let ids: Vec<EventId> = purposes.iter().map(|what| derived(&parked, what)).collect();
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(*id, derived(&parked, purposes[i]));
            assert!(ids[i + 1..].iter().all(|other| other != id));
        }
    }
}

#[cfg(test)]
mod health_tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use chrono::{TimeZone as _, Utc};

    fn status() -> UplinkStatus {
        UplinkStatus::now(
            "https://above.example",
            None,
            "studio".parse().unwrap(),
            SenatorId::here("alice".parse().unwrap()),
            Registration::Unreachable {
                error: "connection refused".into(),
            },
        )
    }

    /// Down from the first failure on, through every failure after it,
    /// until a pass goes through.
    #[test]
    fn the_link_is_down_from_its_first_failure_until_a_pass_goes_through() {
        let first = Utc.with_ymd_and_hms(2026, 12, 15, 9, 0, 0).unwrap();
        let later = Utc.with_ymd_and_hms(2026, 12, 15, 9, 5, 0).unwrap();
        let mut health = UplinkHealth::default();
        health.failed(first);
        health.failed(later);
        assert_eq!(health.disconnected_since, Some(first));
        assert_eq!(health.consecutive_failures, 2);
        health.connected();
        assert_eq!(health, UplinkHealth::default());
        health.failed(later);
        assert_eq!(
            (health.disconnected_since, health.consecutive_failures),
            (Some(later), 1)
        );
    }

    /// The file a healthy link writes is the one it always wrote, and one
    /// with the new fields still reads as an [`UplinkStatus`].
    #[test]
    fn uplink_json_stays_readable_by_readers_from_before() {
        let dir = tempfile::tempdir().unwrap();
        let status = status();
        let healthy = UplinkHealth::default();
        UplinkRecord {
            status: &status,
            health: &healthy,
        }
        .write(dir.path());
        let plain = std::fs::read_to_string(dir.path().join(UplinkStatus::FILE)).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&plain).unwrap(),
            serde_json::to_value(&status).unwrap()
        );

        let at = Utc.with_ymd_and_hms(2026, 12, 15, 9, 0, 0).unwrap();
        let down = UplinkHealth {
            disconnected_since: Some(at),
            consecutive_failures: 3,
            pending_events: 7,
            oldest_pending_at: Some(at),
        };
        UplinkRecord {
            status: &status,
            health: &down,
        }
        .write(dir.path());
        assert_eq!(UplinkStatus::read(dir.path()), Some(status));
        let text = std::fs::read_to_string(dir.path().join(UplinkStatus::FILE)).unwrap();
        assert_eq!(serde_json::from_str::<UplinkHealth>(&text).unwrap(), down);
        // A file from before the new fields reads as a healthy link.
        assert_eq!(
            serde_json::from_str::<UplinkHealth>(&plain).unwrap(),
            UplinkHealth::default()
        );
    }

    /// What lies past `uplink:child-cursor:<committee>` is counted, up to
    /// the cap, with when the oldest of it was written.
    #[tokio::test]
    async fn events_past_the_child_cursor_are_counted_as_pending() {
        use senate_core::{Principal, RosterConfig};
        use senate_log::MemoryStore;
        use senate_server::{Server, ServerConfig, TokenConfig};
        let alice: Name = "alice".parse().unwrap();
        let roster = RosterConfig {
            speaker: None,
            secretaries: Default::default(),
            execution_proxies: Default::default(),
            principals: vec![Principal::new(alice.clone())],
            agents: Vec::new(),
        };
        let store: Arc<dyn LogStore> = Arc::new(MemoryStore::new());
        let config = ServerConfig::new(roster, vec![TokenConfig::with_token(alice, "t")]);
        let running = Server::start(config, store.clone()).await.unwrap();
        let hub = running.hub.clone();
        let committee = CommitteeId::new("work").unwrap();
        let from: Address = "senator::alice".parse().unwrap();
        let mut seqs = Vec::new();
        for n in 0..5 {
            let event = NewEvent::new(committee.clone(), Kind::Note, from.clone(), format!("n{n}"));
            seqs.push(hub.append(event).await.unwrap().event.seq);
        }
        assert_eq!(pending_here(&hub, store.as_ref(), 100).await.unwrap().0, 5);
        // The uplink read the first two.
        store
            .put_registry(
                &format!("{CHILD_CURSOR}{committee}"),
                Some(serde_json::to_value(seqs[1]).unwrap()),
            )
            .await
            .unwrap();
        let (count, oldest) = pending_here(&hub, store.as_ref(), 100).await.unwrap();
        let third = hub.get(&committee, seqs[2]).await.unwrap().unwrap();
        assert_eq!((count, oldest), (3, Some(third.ts)));
        assert_eq!(pending_here(&hub, store.as_ref(), 2).await.unwrap().0, 2);
        // All read: nothing waits.
        store
            .put_registry(
                &format!("{CHILD_CURSOR}{committee}"),
                Some(serde_json::to_value(seqs[4]).unwrap()),
            )
            .await
            .unwrap();
        assert_eq!(
            pending_here(&hub, store.as_ref(), 100).await.unwrap(),
            (0, None)
        );
        running.shutdown().await.unwrap();
    }
}
