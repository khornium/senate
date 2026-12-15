use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, SubsecRound, Utc};
use senate_core::api::Heartbeat;
use senate_core::{Appended, CommitteeId, Event, EventId, MirrorRef, NewEvent, SenatorName, Seq};

use crate::error::LogError;
use crate::memory::MemoryStore;
use crate::sqlite::SqliteStore;

/// The `database_url` that selects [`MemoryStore`].
pub const MEMORY_URL: &str = "memory:";

/// The `database_url` prefix that selects [`SqliteStore`]: `sqlite:<path>`.
pub const SQLITE_PREFIX: &str = "sqlite:";

/// Headers carrying provider delivery ids are outside the signed webhook body.
/// Match the recorded id or the authenticated bytes within the replay window.
pub(crate) struct WebhookReceipt<'a> {
    pub delivery: &'a str,
    pub digest: &'a str,
    pub since: DateTime<Utc>,
}
impl<'a> WebhookReceipt<'a> {
    pub fn of(event: &'a NewEvent) -> Option<Self> {
        if !matches!(&event.from, senate_core::Address::Other(s) if s.starts_with("trigger::")) {
            return None;
        }
        let stamp = event.meta.get("trigger")?;
        Some(Self {
            delivery: stamp.get("delivery_id")?.as_str()?,
            digest: stamp.get("payload_sha256")?.as_str()?,
            since: now() - chrono::TimeDelta::hours(24),
        })
    }
}

/// The latest heartbeat one agent's bridge sent for a committee. It is kept
/// per agent ([`Heartbeat::agent`], the full path), so two agents of one
/// person each have their own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatRecord {
    pub committee: CommitteeId,
    pub agent: SenatorName,
    pub heartbeat: Heartbeat,
    pub at: DateTime<Utc>,
}

/// Whose a named cursor is.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CursorOwner {
    /// An in-process, server-side consumer (the Speaker, a gateway).
    Hub,
    /// One senator, by full path: `claude` and `codex` have
    /// separate cursors, and neither is `wendell`'s own.
    Senator(SenatorName),
}

impl CursorOwner {
    /// The text a store keeps. A senator's is prefixed so no path can equal
    /// the hub's.
    pub fn key(&self) -> String {
        match self {
            Self::Hub => "hub".to_string(),
            Self::Senator(path) => format!("senator::{path}"),
        }
    }
}

impl From<SenatorName> for CursorOwner {
    fn from(path: SenatorName) -> Self {
        Self::Senator(path)
    }
}

impl From<&SenatorName> for CursorOwner {
    fn from(path: &SenatorName) -> Self {
        Self::Senator(path.clone())
    }
}

/// Refuse what the log cannot hold: an event whose `to`, `from` or
/// `on_behalf_of` still names `senator::*`. A stored event always
/// names concrete senators, so whoever accepts the event resolves the
/// wildcard first. Every store calls this before it writes.
pub(crate) fn check_storable(event: &NewEvent) -> Result<(), LogError> {
    if event.is_resolved() {
        Ok(())
    } else {
        Err(LogError::Invalid(format!(
            "event {} still holds a senator::<person>/* address; resolve it before appending",
            event.id
        )))
    }
}

/// The log's storage seam. Object safe: the server holds `Arc<dyn LogStore>`.
///
/// See the crate docs for the semantics every implementation keeps.
#[async_trait]
pub trait LogStore: Send + Sync + 'static {
    /// Store `event` as the committee's next seq, stamped with [`now`]. A known
    /// `(committee, id)` returns the stored event with `duplicate: true`.
    /// An event that is not [`NewEvent::is_resolved`] is [`LogError::Invalid`].
    async fn append(&self, event: NewEvent) -> Result<Appended, LogError>;

    /// Events with `seq > after`, ascending, at most `limit`.
    async fn read(
        &self,
        committee: &CommitteeId,
        after: Seq,
        limit: usize,
    ) -> Result<Vec<Event>, LogError>;

    async fn get(&self, committee: &CommitteeId, seq: Seq) -> Result<Option<Event>, LogError>;

    /// Read the exact event occupying an idempotency key.
    async fn get_by_id(
        &self,
        committee: &CommitteeId,
        id: &EventId,
    ) -> Result<Option<Event>, LogError> {
        let mut after = Seq::ZERO;
        loop {
            let page = self.read(committee, after, 200).await?;
            let Some(last) = page.last() else {
                return Ok(None);
            };
            after = last.seq;
            if let Some(event) = page.into_iter().find(|event| &event.id == id) {
                return Ok(Some(event));
            }
        }
    }

    /// The committee's highest stored seq; [`Seq::ZERO`] when it has no events.
    async fn head(&self, committee: &CommitteeId) -> Result<Seq, LogError>;

    /// Committees with at least one event, sorted.
    async fn committees(&self) -> Result<Vec<CommitteeId>, LogError>;

    /// A named cursor. `owner` scopes it: the agent's full path for a
    /// bridge, [`CursorOwner::Hub`] for in-process consumers.
    async fn cursor(
        &self,
        committee: &CommitteeId,
        owner: &CursorOwner,
        name: &str,
    ) -> Result<Option<Seq>, LogError>;

    /// Overwrite a named cursor (not monotonic: a consumer may rewind).
    async fn set_cursor(
        &self,
        committee: &CommitteeId,
        owner: &CursorOwner,
        name: &str,
        seq: Seq,
    ) -> Result<(), LogError>;

    /// The log's identity: minted once when the log is created and constant
    /// for its life, so a reset log (a new `memory:` process, a recreated
    /// database) is told apart from the old one.
    async fn epoch(&self) -> Result<String, LogError>;

    /// The thread rooted at `root`: the root itself (if stored), then every
    /// event with `thread == root` and `seq > root`, ascending.
    async fn thread(&self, committee: &CommitteeId, root: Seq) -> Result<Vec<Event>, LogError>;

    /// Every `binding` event of every committee: committees in [`LogStore::committees`]
    /// order, each committee's in seq order.
    async fn bindings(&self) -> Result<Vec<Event>, LogError>;

    /// Up to `limit` of the committee's events matching `query`, best first:
    /// first the events whose body contains every term of
    /// [`senate_core::hub::search_terms`] (as
    /// [`senate_core::hub::matches_terms`] decides), newest first; then,
    /// from a store with a text index, near matches by similarity. Terms are
    /// literal text: `%` and `_` are not wildcards. A query with no terms
    /// matches nothing.
    async fn search(
        &self,
        committee: &CommitteeId,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Event>, LogError>;

    /// Record one outbound copy; first write wins on
    /// `(committee, seq, platform, target)`.
    async fn put_mirror(&self, mirror: MirrorRef) -> Result<(), LogError>;

    /// Every recorded copy of one event on `platform`, ordered by `target`.
    async fn mirrors_of_seq(
        &self,
        committee: &CommitteeId,
        seq: Seq,
        platform: &str,
    ) -> Result<Vec<MirrorRef>, LogError>;

    /// The copy that is this platform message (lowest `(committee, seq,
    /// target)` when several claim it).
    async fn mirror_of_message(
        &self,
        platform: &str,
        message_ref: &str,
    ) -> Result<Option<MirrorRef>, LogError>;

    /// Keep `heartbeat` as its agent's ([`Heartbeat::agent`]) latest for the
    /// committee.
    async fn record_heartbeat(
        &self,
        committee: &CommitteeId,
        heartbeat: Heartbeat,
        at: DateTime<Utc>,
    ) -> Result<(), LogError>;

    /// The latest heartbeat of every agent that has sent one for the
    /// committee, by agent path. A restarted server restores presence from
    /// these.
    async fn heartbeats(&self, committee: &CommitteeId) -> Result<Vec<HeartbeatRecord>, LogError>;

    /// The latest heartbeat of exactly this agent.
    async fn last_heartbeat(
        &self,
        committee: &CommitteeId,
        agent: &SenatorName,
    ) -> Result<Option<HeartbeatRecord>, LogError>;

    /// The registry: what the Senate keeps beside its log, facts that are
    /// no committee's events (a child Senate registered from below, the
    /// secretaries registered for a senator). Every entry whose key starts
    /// with `prefix`, by key. Keys are namespaced (`child:<name>`); values
    /// are JSON.
    ///
    /// The default keeps nothing (a store that wraps another for a test);
    /// every store Senate ships keeps it.
    async fn registry(&self, prefix: &str) -> Result<Vec<(String, serde_json::Value)>, LogError> {
        let _ = prefix;
        Ok(Vec::new())
    }

    /// Read one exact registry key.
    async fn registry_value(&self, key: &str) -> Result<Option<serde_json::Value>, LogError> {
        Ok(self
            .registry(key)
            .await?
            .into_iter()
            .find(|(k, _)| k == key)
            .map(|(_, value)| value))
    }

    /// Insert a registry entry only if its key has never been claimed. Returns
    /// false on conflict and preserves the first value, including under contention.
    async fn insert_registry(
        &self,
        key: &str,
        _value: serde_json::Value,
    ) -> Result<bool, LogError> {
        Err(LogError::Invalid(format!(
            "this store cannot reserve registry key {key}"
        )))
    }

    /// Set (`Some`) or remove (`None`) one registry entry. The default
    /// refuses: it keeps nothing.
    async fn put_registry(
        &self,
        key: &str,
        value: Option<serde_json::Value>,
    ) -> Result<(), LogError> {
        let _ = value;
        Err(LogError::Invalid(format!(
            "this store keeps no registry; cannot set {key}"
        )))
    }
}

/// The log's clock: now, truncated to microseconds, so values round-trip
/// exactly through every store.
pub fn now() -> DateTime<Utc> {
    Utc::now().trunc_subsecs(6)
}

/// A new epoch: a fresh ULID string (an [`EventId`] is one).
pub(crate) fn mint_epoch() -> String {
    EventId::new().to_string()
}

/// What a log at `database_url` is, found by reading only: it is neither
/// created nor migrated (`senated doctor`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inspection {
    /// `memory:`: a log that is gone when senated stops.
    Memory,
    /// No log there yet; senated creates it when it first starts.
    Missing,
    /// A Senate log. `epoch` is `None` before the first start minted one;
    /// `pending` when senated will migrate it when it next starts.
    Log {
        epoch: Option<String>,
        pending: bool,
    },
}

/// Look at the log `database_url` names, reading only. A database that is
/// not Senate's is refused with [`LogError::ForeignDatabase`], as opening
/// it would be.
pub async fn inspect(database_url: &str) -> Result<Inspection, LogError> {
    if database_url == MEMORY_URL {
        return Ok(Inspection::Memory);
    }
    if let Some(path) = database_url.strip_prefix(SQLITE_PREFIX) {
        return SqliteStore::inspect_path(std::path::Path::new(path)).await;
    }
    Err(LogError::Invalid(format!(
        "database_url must be {MEMORY_URL:?} or {SQLITE_PREFIX}<path>"
    )))
}

/// Open the store a `database_url` names:
///
/// - [`MEMORY_URL`] (`memory:`): a fresh [`MemoryStore`];
/// - `sqlite:<path>`: a [`SqliteStore`] on that file, created when missing.
pub async fn connect(database_url: &str) -> Result<Arc<dyn LogStore>, LogError> {
    if database_url == MEMORY_URL {
        return Ok(Arc::new(MemoryStore::new()));
    }
    if let Some(path) = database_url.strip_prefix(SQLITE_PREFIX) {
        return Ok(Arc::new(SqliteStore::open(path).await?));
    }
    Err(LogError::Invalid(format!(
        "database_url must be {MEMORY_URL:?} or {SQLITE_PREFIX}<path>"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_postgres_url_is_refused_as_invalid() {
        for url in [
            "postgres://senate:secret@127.0.0.1:5432/senate",
            "postgresql://senate@db/senate",
        ] {
            match inspect(url).await {
                Err(LogError::Invalid(detail)) => {
                    assert!(detail.contains("memory:"), "{detail}");
                    assert!(detail.contains("sqlite:<path>"), "{detail}");
                    assert!(!detail.contains("secret"), "{detail}");
                }
                other => panic!("inspect({url}) = {other:?}"),
            }
            match connect(url).await {
                Err(LogError::Invalid(detail)) => {
                    assert!(detail.contains("sqlite:<path>"), "{detail}");
                }
                Err(other) => panic!("connect({url}) = {other:?}"),
                Ok(_) => panic!("connect({url}) opened a store"),
            }
        }
    }
}
