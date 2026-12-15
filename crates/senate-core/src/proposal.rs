//! Proposals (议案), v1: an agent (or anyone on the committee) proposes; a
//! person approves or rejects one exact revision.
//!
//! # On the wire
//!
//! A proposal is a root `note` whose [`meta::PROPOSAL`] is a JSON object,
//! a [`ProposalPayload`] with `v: 1`. The older form, the string
//! `"decision"` ([`crate::PROPOSAL_DECISION`]), is still read
//! ([`ProposalRecord::legacy`]); readers of that form compare the value to
//! the string, so they pass an object by (fail closed). The event's `body`
//! is the long-form Markdown (explanation, diff, evidence), at most
//! [`MAX_PROPOSAL_BODY_BYTES`]; the payload's `resolution` is the short
//! line a decision records.
//!
//! # Lifecycle
//!
//! - A root `note` carrying a valid payload opens a proposal: its
//!   `revision` is the event's id.
//! - A `note` in its thread carrying a valid payload, while it is open,
//!   replaces the whole snapshot and becomes the current revision. Who may
//!   revise is the server's to check (the opener, the chair, or a person).
//! - The server's governance endpoint resolves it with one event in its
//!   thread carrying [`meta::PROPOSAL_VOTE`] ([`ProposalVote`]) for the
//!   revision the person saw. A vote for any other revision is ignored.
//!   An approval is also the effect itself: a `decision` (its body the
//!   resolution), an agenda ([`meta::AGENDA`]) or a standing order
//!   ([`meta::STANDING_ORDER`]). An action ([`ProposalEffect::Action`]) is
//!   approved by the vote and handed over by a second event, the server's
//!   dispatch ([`crate::action`]).
//!
//! # Learning from rejections
//!
//! A rejected proposal that a standing order's run opened
//! (`origin_order`, `origin_order_rev`) is kept as an
//! [`OrderRejectionNote`]; [`ProposalFold::recent_rejections`] hands the
//! latest of them to the order's next runs, until the order is amended.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::action::ActionSpec;
use crate::address::Address;
use crate::agenda::AgendaSpec;
use crate::event::{Event, Kind, NewEvent, meta};
use crate::governance::{check_block, check_line};
use crate::ids::{EventId, Name, Seq};
use crate::standing_order::StandingOrderSpec;

/// The payload version this build writes and reads.
pub const PROPOSAL_V1: u8 = 1;
/// Most bytes of a proposal's Markdown body.
pub const MAX_PROPOSAL_BODY_BYTES: usize = 128 * 1024;
/// Most characters of a proposal's title.
pub const MAX_PROPOSAL_TITLE_CHARS: usize = 200;
/// Most characters of a proposal's resolution.
pub const MAX_RESOLUTION_CHARS: usize = 1_000;
/// Most characters of a rejection's reason.
pub const MAX_REJECTION_REASON_CHARS: usize = 1_000;
/// Most matters one proposal names.
pub const MAX_PROPOSAL_MATTERS: usize = 25;
/// Most characters of a matter key.
pub const MAX_MATTER_CHARS: usize = 128;
/// Rejections [`ProposalFold::recent_rejections`] returns.
pub const MAX_ORDER_REJECTIONS: usize = 5;

/// What approving a proposal does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProposalEffect {
    /// Record a `decision` whose body is the resolution.
    Decision,
    /// Set an agenda.
    Agenda { spec: AgendaSpec },
    /// Enact (or amend) a standing order.
    StandingOrder { spec: StandingOrderSpec },
    /// Hand one exact, structured action to one seat
    /// ([`crate::action`]).
    Action { spec: ActionSpec },
}

impl ProposalEffect {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Agenda { .. } => "agenda",
            Self::StandingOrder { .. } => "standing_order",
            Self::Action { .. } => "action",
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Decision => Ok(()),
            Self::Agenda { spec } => spec.validate().map_err(|e| format!("effect.spec: {e}")),
            Self::StandingOrder { spec } => {
                spec.validate().map_err(|e| format!("effect.spec: {e}"))
            }
            Self::Action { spec } => spec.validate().map_err(|e| format!("effect.spec: {e}")),
        }
    }
}

/// [`meta::PROPOSAL`] as an object: a v1 proposal's snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalPayload {
    /// Must be [`PROPOSAL_V1`].
    pub v: u8,
    /// One line, 1..=200 characters.
    pub title: String,
    /// What a decision records if approved: 1..=1000 characters.
    pub resolution: String,
    pub effect: ProposalEffect,
    /// The standing order whose run opened it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_order: Option<Name>,
    /// That order's revision when the run was dispatched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_order_rev: Option<u64>,
    /// The intake matters it answers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matters: Vec<String>,
    /// The decision it would replace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<Seq>,
}

impl ProposalPayload {
    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Check the payload and the `body` it is carried with.
    pub fn validate(&self, body: &str) -> Result<(), String> {
        if self.v != PROPOSAL_V1 {
            return Err(format!(
                "proposal version {} is not supported; write v {PROPOSAL_V1}",
                self.v
            ));
        }
        check_line("title", &self.title, MAX_PROPOSAL_TITLE_CHARS)?;
        check_block("resolution", &self.resolution, MAX_RESOLUTION_CHARS)?;
        self.effect.validate()?;
        if self.origin_order_rev.is_some() && self.origin_order.is_none() {
            return Err("origin_order_rev needs origin_order".into());
        }
        if self.matters.len() > MAX_PROPOSAL_MATTERS {
            return Err(format!(
                "a proposal names at most {MAX_PROPOSAL_MATTERS} matters"
            ));
        }
        if let Some(bad) = self
            .matters
            .iter()
            .find(|m| !valid_key(m, MAX_MATTER_CHARS))
        {
            return Err(format!(
                "matter {bad:?} must be 1..={MAX_MATTER_CHARS} printable ASCII characters"
            ));
        }
        if body.len() > MAX_PROPOSAL_BODY_BYTES {
            return Err(format!(
                "a proposal's body is at most {MAX_PROPOSAL_BODY_BYTES} bytes; this one is {}",
                body.len()
            ));
        }
        Ok(())
    }

    /// The v1 payload `meta` carries, when it carries an object: `None`
    /// when [`meta::PROPOSAL`] is absent or not an object (the legacy
    /// string), `Some(Err)` when the object is not a valid payload.
    pub fn parse_meta(
        meta: &serde_json::Map<String, Value>,
        body: &str,
    ) -> Option<Result<Self, String>> {
        let value = meta.get(meta::PROPOSAL).filter(|v| v.is_object())?;
        Some(
            serde_json::from_value::<Self>(value.clone())
                .map_err(|e| format!("meta.{} is not a v1 proposal: {e}", meta::PROPOSAL))
                .and_then(|p| p.validate(body).map(|()| p)),
        )
    }

    /// The valid v1 payload of a `note`.
    pub fn of(event: &Event) -> Option<Self> {
        if event.kind != Kind::Note {
            return None;
        }
        Self::parse_meta(&event.meta, &event.body)?.ok()
    }

    /// [`Self::parse_meta`] of an event not yet stored.
    pub fn of_new(event: &NewEvent) -> Option<Result<Self, String>> {
        Self::parse_meta(&event.meta, &event.body)
    }
}

/// An intake id or a matter key: 1..=`max` printable ASCII characters.
pub fn valid_key(key: &str, max: usize) -> bool {
    !key.is_empty() && key.len() <= max && key.bytes().all(|b| b.is_ascii_graphic())
}

/// Whether `event` opens a proposal in the older form
/// (`meta.proposal == "decision"`).
pub fn is_legacy_proposal(event: &Event) -> bool {
    event.thread.is_none()
        && event.meta.get(meta::PROPOSAL).and_then(Value::as_str) == Some(crate::PROPOSAL_DECISION)
}

/// [`meta::PROPOSAL_VOTE`]: a person's resolution of one revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "vote", rename_all = "snake_case")]
pub enum ProposalVote {
    Approved {
        by: Name,
        revision: EventId,
    },
    Rejected {
        by: Name,
        revision: EventId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl ProposalVote {
    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    pub fn of(event: &Event) -> Option<Self> {
        serde_json::from_value(event.meta.get(meta::PROPOSAL_VOTE)?.clone()).ok()
    }

    pub fn of_new(event: &NewEvent) -> Option<Result<Self, String>> {
        let value = event.meta.get(meta::PROPOSAL_VOTE)?;
        Some(serde_json::from_value(value.clone()).map_err(|e| e.to_string()))
    }

    pub fn revision(&self) -> &EventId {
        match self {
            Self::Approved { revision, .. } | Self::Rejected { revision, .. } => revision,
        }
    }

    pub fn by(&self) -> &Name {
        match self {
            Self::Approved { by, .. } | Self::Rejected { by, .. } => by,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalState {
    #[default]
    Open,
    Approved,
    Rejected,
}

impl ProposalState {
    pub fn is_terminal(self) -> bool {
        self != Self::Open
    }
}

/// A proposal as it stands: its current snapshot and how it ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalRecord {
    pub root_seq: Seq,
    pub root_id: EventId,
    /// Who opened it.
    pub author: Address,
    /// Opened in the older string form: no snapshot, revisions or votes;
    /// the Speaker asks people to confirm it.
    #[serde(default)]
    pub legacy: bool,
    pub title: String,
    pub resolution: String,
    pub effect: ProposalEffect,
    /// The current revision's Markdown body.
    pub body: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matters: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_order: Option<Name>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_order_rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<Seq>,
    /// The current revision: the id of the event that carried it.
    pub revision: EventId,
    /// Snapshots so far, the opening one included.
    pub revision_count: u32,
    pub state: ProposalState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vote: Option<ProposalVote>,
    /// The event that resolved it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_seq: Option<Seq>,
    pub opened_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl ProposalRecord {
    fn apply_snapshot(&mut self, payload: ProposalPayload, body: &str) {
        self.title = payload.title;
        self.resolution = payload.resolution;
        self.effect = payload.effect;
        self.body = body.to_owned();
        self.matters = payload.matters;
        self.origin_order = payload.origin_order;
        self.origin_order_rev = payload.origin_order_rev;
        self.supersedes = payload.supersedes;
    }

    pub fn summary(&self) -> ProposalSummary {
        ProposalSummary {
            root_seq: self.root_seq,
            title: self.title.clone(),
            effect: self.effect.kind().to_owned(),
            author: self.author.clone(),
            state: self.state,
            legacy: self.legacy,
            revision: self.revision.clone(),
            revision_count: self.revision_count,
            origin_order: self.origin_order.clone(),
            vote: self.vote.clone(),
            opened_at: self.opened_at,
            updated_at: self.updated_at,
        }
    }
}

/// A proposal in a list: no body.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalSummary {
    pub root_seq: Seq,
    pub title: String,
    /// `decision`, `agenda`, `standing_order` or `action`.
    pub effect: String,
    pub author: Address,
    pub state: ProposalState,
    #[serde(default)]
    pub legacy: bool,
    pub revision: EventId,
    pub revision_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_order: Option<Name>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vote: Option<ProposalVote>,
    pub opened_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A person's rejection of a proposal a standing order's run opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderRejectionNote {
    pub proposal_seq: Seq,
    pub title: String,
    pub rejected_by: Name,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct Rejection {
    order: Name,
    order_rev: Option<u64>,
    note: OrderRejectionNote,
}

/// Proposals folded from a committee's log, by root seq.
#[derive(Debug, Clone, Default)]
pub struct ProposalFold {
    proposals: BTreeMap<Seq, ProposalRecord>,
    /// Rejections of order-opened proposals, oldest first.
    rejections: Vec<Rejection>,
}

/// The first line of `text`, at most `max` characters.
fn first_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    line.chars().take(max).collect()
}

impl ProposalFold {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one event (in seq order).
    pub fn observe(&mut self, event: &Event) {
        let Some(root) = event.thread else {
            if let Some(payload) = ProposalPayload::of(event) {
                let mut record = ProposalRecord {
                    root_seq: event.seq,
                    root_id: event.id.clone(),
                    author: event.from.clone(),
                    legacy: false,
                    title: String::new(),
                    resolution: String::new(),
                    effect: ProposalEffect::Decision,
                    body: String::new(),
                    matters: Vec::new(),
                    origin_order: None,
                    origin_order_rev: None,
                    supersedes: None,
                    revision: event.id.clone(),
                    revision_count: 1,
                    state: ProposalState::Open,
                    vote: None,
                    resolved_seq: None,
                    opened_at: event.ts,
                    updated_at: event.ts,
                };
                record.apply_snapshot(payload, &event.body);
                self.proposals.insert(event.seq, record);
            } else if is_legacy_proposal(event) {
                self.proposals.insert(
                    event.seq,
                    ProposalRecord {
                        root_seq: event.seq,
                        root_id: event.id.clone(),
                        author: event.from.clone(),
                        legacy: true,
                        title: first_line(&event.body, MAX_PROPOSAL_TITLE_CHARS),
                        resolution: event.body.chars().take(MAX_RESOLUTION_CHARS).collect(),
                        effect: ProposalEffect::Decision,
                        body: event.body.clone(),
                        matters: Vec::new(),
                        origin_order: None,
                        origin_order_rev: None,
                        supersedes: None,
                        revision: event.id.clone(),
                        revision_count: 1,
                        state: ProposalState::Open,
                        vote: None,
                        resolved_seq: None,
                        opened_at: event.ts,
                        updated_at: event.ts,
                    },
                );
            }
            return;
        };
        let Some(record) = self.proposals.get_mut(&root) else {
            return;
        };
        if record.state.is_terminal() {
            return;
        }
        if record.legacy {
            // Confirmed the older way: a decision in its thread.
            if event.kind == Kind::Decision {
                record.state = ProposalState::Approved;
                record.resolved_seq = Some(event.seq);
                record.updated_at = event.ts;
            }
            return;
        }
        if let Some(vote) = ProposalVote::of(event) {
            if vote.revision() != &record.revision {
                return;
            }
            record.state = match vote {
                ProposalVote::Approved { .. } => ProposalState::Approved,
                ProposalVote::Rejected { .. } => ProposalState::Rejected,
            };
            record.resolved_seq = Some(event.seq);
            record.updated_at = event.ts;
            if let (ProposalVote::Rejected { by, reason, .. }, Some(order)) =
                (&vote, &record.origin_order)
            {
                self.rejections.push(Rejection {
                    order: order.clone(),
                    order_rev: record.origin_order_rev,
                    note: OrderRejectionNote {
                        proposal_seq: record.root_seq,
                        title: record.title.clone(),
                        rejected_by: by.clone(),
                        reason: reason.clone(),
                        at: event.ts,
                    },
                });
            }
            record.vote = Some(vote);
            return;
        }
        if let Some(payload) = ProposalPayload::of(event) {
            record.apply_snapshot(payload, &event.body);
            record.revision = event.id.clone();
            record.revision_count += 1;
            record.updated_at = event.ts;
        }
    }

    pub fn get(&self, root: Seq) -> Option<&ProposalRecord> {
        self.proposals.get(&root)
    }

    /// Every proposal, oldest first.
    pub fn all(&self) -> impl DoubleEndedIterator<Item = &ProposalRecord> {
        self.proposals.values()
    }

    /// Open proposals, oldest first.
    pub fn open(&self) -> impl DoubleEndedIterator<Item = &ProposalRecord> {
        self.proposals
            .values()
            .filter(|p| p.state == ProposalState::Open)
    }

    /// The latest [`MAX_ORDER_REJECTIONS`] rejections of proposals that
    /// `order`'s runs opened at `current_order_rev` (one that named no
    /// revision counts as current), newest first.
    pub fn recent_rejections(
        &self,
        order: &Name,
        current_order_rev: u64,
    ) -> Vec<OrderRejectionNote> {
        self.rejections
            .iter()
            .rev()
            .filter(|r| {
                &r.order == order && r.order_rev.unwrap_or(current_order_rev) == current_order_rev
            })
            .take(MAX_ORDER_REJECTIONS)
            .map(|r| r.note.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CommitteeId;
    use crate::agenda::AgendaState;
    use serde_json::json;

    fn c() -> CommitteeId {
        CommitteeId::new("c").unwrap()
    }

    fn addr(s: &str) -> Address {
        s.parse().unwrap()
    }

    fn payload(title: &str) -> ProposalPayload {
        ProposalPayload {
            v: 1,
            title: title.into(),
            resolution: format!("Resolve: {title}"),
            effect: ProposalEffect::Decision,
            origin_order: None,
            origin_order_rev: None,
            matters: Vec::new(),
            supersedes: None,
        }
    }

    struct Log(Vec<Event>, ProposalFold);

    impl Log {
        fn new() -> Self {
            Self(Vec::new(), ProposalFold::new())
        }
        fn push(&mut self, e: NewEvent) -> Event {
            let seq = Seq(self.0.len() as u64 + 1);
            let event = e.into_event(seq, Utc::now());
            self.1.observe(&event);
            self.0.push(event.clone());
            event
        }
    }

    fn open(log: &mut Log, p: &ProposalPayload) -> Event {
        log.push(
            NewEvent::new(
                c(),
                Kind::Note,
                addr("senator::claude"),
                "## Why\n\nlong form",
            )
            .with_meta(meta::PROPOSAL, p.value()),
        )
    }

    fn vote(root: Seq, v: ProposalVote) -> NewEvent {
        NewEvent::new(c(), Kind::Note, addr("senator::wendell"), "")
            .in_thread(root)
            .with_meta(meta::PROPOSAL_VOTE, v.value())
    }

    #[test]
    fn an_object_payload_is_not_the_legacy_string() {
        let mut log = Log::new();
        let root = open(&mut log, &payload("Adopt X"));
        assert!(!is_legacy_proposal(&root));
        assert_ne!(
            root.meta.get(meta::PROPOSAL).and_then(Value::as_str),
            Some(crate::PROPOSAL_DECISION)
        );
        let p = log.1.get(root.seq).unwrap();
        assert_eq!(p.state, ProposalState::Open);
        assert_eq!(p.revision, root.id);
        assert_eq!(p.revision_count, 1);
        assert_eq!(p.body, "## Why\n\nlong form");
    }

    #[test]
    fn legacy_proposals_fold_too() {
        let mut log = Log::new();
        let root = log.push(
            NewEvent::new(
                c(),
                Kind::Note,
                addr("senator::claude"),
                "Use Postgres\nbecause",
            )
            .with_meta(meta::PROPOSAL, json!(crate::PROPOSAL_DECISION)),
        );
        let p = log.1.get(root.seq).unwrap();
        assert!(p.legacy);
        assert_eq!(p.title, "Use Postgres");
        log.push(
            NewEvent::new(
                c(),
                Kind::Decision,
                addr("senator::wendell"),
                "Use Postgres",
            )
            .in_thread(root.seq),
        );
        assert_eq!(log.1.get(root.seq).unwrap().state, ProposalState::Approved);
    }

    #[test]
    fn a_revision_replaces_the_snapshot_and_a_stale_vote_is_ignored() {
        let mut log = Log::new();
        let root = open(&mut log, &payload("Adopt X"));
        let rev = log.push(
            NewEvent::new(c(), Kind::Note, addr("senator::claude"), "v2 body")
                .in_thread(root.seq)
                .with_meta(meta::PROPOSAL, payload("Adopt Y").value()),
        );
        let p = log.1.get(root.seq).unwrap();
        assert_eq!((p.title.as_str(), p.revision_count), ("Adopt Y", 2));
        assert_eq!(p.revision, rev.id);
        // A vote for the first revision no longer counts.
        log.push(vote(
            root.seq,
            ProposalVote::Approved {
                by: Name::new("wendell").unwrap(),
                revision: root.id.clone(),
            },
        ));
        assert_eq!(log.1.get(root.seq).unwrap().state, ProposalState::Open);
        log.push(vote(
            root.seq,
            ProposalVote::Approved {
                by: Name::new("wendell").unwrap(),
                revision: rev.id.clone(),
            },
        ));
        assert_eq!(log.1.get(root.seq).unwrap().state, ProposalState::Approved);
        // Terminal: a later revision changes nothing.
        log.push(
            NewEvent::new(c(), Kind::Note, addr("senator::claude"), "v3")
                .in_thread(root.seq)
                .with_meta(meta::PROPOSAL, payload("Adopt Z").value()),
        );
        assert_eq!(log.1.get(root.seq).unwrap().title, "Adopt Y");
    }

    #[test]
    fn rejections_feed_the_order_until_it_is_amended() {
        let mut log = Log::new();
        let order = Name::new("site-sync").unwrap();
        for (i, rev) in [(0, Some(1)), (1, Some(1)), (2, None), (3, Some(2))] {
            let mut p = payload(&format!("Fix {i}"));
            p.origin_order = Some(order.clone());
            p.origin_order_rev = rev;
            let root = open(&mut log, &p);
            log.push(vote(
                root.seq,
                ProposalVote::Rejected {
                    by: Name::new("wendell").unwrap(),
                    revision: root.id.clone(),
                    reason: Some(format!("no {i}")),
                },
            ));
        }
        let at_1 = log.1.recent_rejections(&order, 1);
        assert_eq!(
            at_1.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(),
            ["Fix 2", "Fix 1", "Fix 0"]
        );
        let at_2 = log.1.recent_rejections(&order, 2);
        assert_eq!(
            at_2.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(),
            ["Fix 3", "Fix 2"]
        );
        assert!(
            log.1
                .recent_rejections(&Name::new("other").unwrap(), 1)
                .is_empty()
        );
    }

    #[test]
    fn at_most_five_rejections_are_returned() {
        let mut log = Log::new();
        let order = Name::new("o").unwrap();
        for i in 0..7 {
            let mut p = payload(&format!("P{i}"));
            p.origin_order = Some(order.clone());
            let root = open(&mut log, &p);
            log.push(vote(
                root.seq,
                ProposalVote::Rejected {
                    by: Name::new("wendell").unwrap(),
                    revision: root.id.clone(),
                    reason: None,
                },
            ));
        }
        let notes = log.1.recent_rejections(&order, 1);
        assert_eq!(notes.len(), MAX_ORDER_REJECTIONS);
        assert_eq!(notes[0].title, "P6");
    }

    #[test]
    fn validation_bounds_every_field() {
        payload("ok").validate("body").unwrap();
        let mut p = payload("ok");
        p.v = 2;
        assert!(p.validate("").is_err());
        assert!(payload("two\nlines").validate("").is_err());
        assert!(payload(&"t".repeat(201)).validate("").is_err());
        let mut p = payload("ok");
        p.resolution = "r".repeat(1001);
        assert!(p.validate("").is_err());
        let mut p = payload("ok");
        p.origin_order_rev = Some(1);
        assert!(p.validate("").is_err());
        let mut p = payload("ok");
        p.matters = vec!["has space".into()];
        assert!(p.validate("").is_err());
        assert!(
            payload("ok")
                .validate(&"x".repeat(MAX_PROPOSAL_BODY_BYTES))
                .is_ok()
        );
        assert!(
            payload("ok")
                .validate(&"x".repeat(MAX_PROPOSAL_BODY_BYTES + 1))
                .is_err()
        );
        let mut p = payload("ok");
        p.effect = ProposalEffect::Agenda {
            spec: AgendaSpec {
                name: Name::new("a").unwrap(),
                title: String::new(),
                state: AgendaState::Active,
                body: String::new(),
            },
        };
        assert!(p.validate("").is_err());
    }

    #[test]
    fn parse_meta_tells_absent_legacy_and_invalid_apart() {
        let mut m = serde_json::Map::new();
        assert!(ProposalPayload::parse_meta(&m, "").is_none());
        m.insert(meta::PROPOSAL.into(), json!("decision"));
        assert!(ProposalPayload::parse_meta(&m, "").is_none());
        m.insert(meta::PROPOSAL.into(), json!({"v": 1}));
        assert!(ProposalPayload::parse_meta(&m, "").unwrap().is_err());
        m.insert(meta::PROPOSAL.into(), payload("ok").value());
        assert!(ProposalPayload::parse_meta(&m, "").unwrap().is_ok());
    }

    #[test]
    fn effects_round_trip_tagged_by_kind() {
        let value = json!({"kind": "decision"});
        assert_eq!(
            serde_json::from_value::<ProposalEffect>(value).unwrap(),
            ProposalEffect::Decision
        );
        let vote = ProposalVote::Rejected {
            by: Name::new("wendell").unwrap(),
            revision: EventId::new(),
            reason: None,
        };
        assert_eq!(vote.value()["vote"], "rejected");
    }
}
