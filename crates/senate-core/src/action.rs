//! Structured action proposals (M3): a person approves one exact,
//! structured action for one seat, the server hands it over, and the seat
//! reports what came of it with typed receipts.
//!
//! # The contract
//!
//! - **The spec.** [`ActionSpec`] is the whole of what a person approves:
//!   which seat, which action (a slug), flat single-line string params, an
//!   optional full Git commit id and an optional expiry. No prose: the
//!   explanation belongs in the proposal's body. Its one rendering for
//!   people ([`ActionSpec::render_canonical`]) is the same bytes on every
//!   surface, in the dispatch's `body` and in an A2A text part.
//! - **The approval** is a proposal with [`ProposalEffect::Action`]
//!   (`crate::ProposalEffect`) resolved by a person who may enact rules on
//!   the committee. The server then writes two events under its governance
//!   gate: the vote in the proposal's thread, and the **dispatch**, a root
//!   `request` from the approver to exactly the seat, whose id is derived
//!   from the proposal's root id and the approved revision
//!   ([`ActionDispatchPayload::dispatch_id`]) and whose
//!   [`meta::ACTION_DISPATCH`] only the server writes. A retry, a second
//!   writer or the recovery sweep appends the same event, which the log
//!   stores once.
//! - **A reader counts a dispatch** for an approved proposal only if its id
//!   is the derived one and its spec equals the approved revision's
//!   ([`ActionDispatchPayload::counts_for`]).
//! - **Receipts.** The seat reports with an [`ActionReceipt`]
//!   ([`meta::ACTION_RECEIPT`]): `started` once, durably, before any side
//!   effect, keyed on the dispatch id; then `completed` or `failed`. Only a
//!   receipt the dispatch's one addressee wrote as itself, in the
//!   dispatch's thread, naming its id and action counts
//!   ([`ActionReceipt::verified`]). A seat never reports "uncertain": a
//!   reader derives *reconcile needed* from what is missing or
//!   inconsistent ([`action_progress`]), with the same fold batch
//!   dispatches use.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::address::Address;
use crate::batch_plan::{
    BatchDelivery, BatchProgress, BatchReceiptPhase, check_sha, is_sole_addressee, receipt_progress,
};
use crate::event::{Event, Kind, NewEvent, meta};
use crate::governance::check_line;
use crate::ids::{CommitteeId, EventId, Name, Seq};
use crate::proposal::{ProposalEffect, ProposalRecord, ProposalState};
use crate::senator::SenatorName;
use crate::standing_order::OrderRunPayload;

/// Most params one action carries.
pub const MAX_ACTION_PARAMS: usize = 32;
/// Longest param key, in bytes (ASCII).
pub const MAX_ACTION_PARAM_KEY_BYTES: usize = 64;
/// Most UTF-8 bytes across every param key and value together.
pub const MAX_ACTION_PARAMS_BYTES: usize = 16 * 1024;
/// Longest receipt `evidence_ref`, in characters.
pub const MAX_ACTION_EVIDENCE_CHARS: usize = 200;
/// Longest receipt `detail`, in characters.
pub const MAX_ACTION_DETAIL_CHARS: usize = 500;
/// Longest outcome memory point, in characters.
pub const MAX_OUTCOME_POINT_CHARS: usize = 200;

/// What a person approves: one exact action for one seat ([module
/// docs](self)).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionSpec {
    /// The executing seat, by primary name: a seated agent (or A2A seat) on
    /// the committee. Never a person, a guest or an alias; the server
    /// checks that at open, revise and approval.
    pub seat: SenatorName,
    /// What to do: a slug, `[a-z0-9-]+`.
    pub action: Name,
    /// Flat, single-line string params, rendered in key order.
    #[serde(default)]
    pub params: BTreeMap<String, String>,
    /// The exact commit the action is about: a full, lowercase Git object
    /// id (40 or 64 hex digits).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    /// Nothing is approved, dispatched or handed over at or after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
}

/// Whether `key` is a param key: 1..=64 ASCII `[A-Za-z0-9_.-]`.
fn valid_param_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_ACTION_PARAM_KEY_BYTES
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// A character [`ActionSpec::render_canonical`] shows as an escape: control
/// characters, Unicode bidi controls, zero-width and other invisible
/// format characters, and line or paragraph separators.
pub fn is_hidden_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            // Bidi embeddings, overrides and isolates; marks.
            '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{061C}'
                // Zero-width space, non-joiner, joiner; BOM.
                | '\u{200B}'..='\u{200D}'
                | '\u{FEFF}'
                // Word joiner and invisible operators; soft hyphen;
                // line and paragraph separators.
                | '\u{2060}'..='\u{2064}'
                | '\u{00AD}'
                | '\u{2028}'
                | '\u{2029}'
        )
}

/// `text` with every [hidden character](is_hidden_char) shown as
/// `\u{…}` (lowercase hex) and a backslash doubled, so the rendering is
/// one line and no two different texts render alike.
pub fn escape_visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\\' {
            out.push_str("\\\\");
        } else if is_hidden_char(c) {
            let _ = write!(out, "\\u{{{:x}}}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    out
}

impl ActionSpec {
    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// What is wrong with the spec's own shape, if anything. Whether the
    /// seat is seated, and whether it has expired, are the server's to
    /// check against the roster and the clock.
    pub fn validate(&self) -> Result<(), String> {
        // The type already refuses an address keyword (`guest`, `speaker`,
        // ...) and anything with `::` or `/`; check again for a value
        // built in code.
        SenatorName::new(self.seat.name().clone())
            .map_err(|e| format!("seat {:?}: {e}", self.seat.as_str()))?;
        if self.seat.as_str().is_empty() {
            return Err("seat is empty".into());
        }
        if !self.action.is_slug() {
            return Err(format!(
                "action {:?} must be a slug: [a-z0-9-]+",
                self.action.as_str()
            ));
        }
        if self.params.len() > MAX_ACTION_PARAMS {
            return Err(format!(
                "an action carries at most {MAX_ACTION_PARAMS} params; this one has {}",
                self.params.len()
            ));
        }
        let mut bytes = 0usize;
        for (key, value) in &self.params {
            if !valid_param_key(key) {
                return Err(format!(
                    "param key {:?} must be 1..={MAX_ACTION_PARAM_KEY_BYTES} ASCII characters of [A-Za-z0-9_.-]",
                    escape_visible(key)
                ));
            }
            if value.contains(['\n', '\r']) {
                return Err(format!("param {key} must be a single line"));
            }
            bytes += key.len() + value.len();
        }
        if bytes > MAX_ACTION_PARAMS_BYTES {
            return Err(format!(
                "params are {bytes} bytes; at most {MAX_ACTION_PARAMS_BYTES}"
            ));
        }
        if let Some(sha) = &self.commit_sha {
            check_sha(sha).map_err(|_| {
                "commit_sha must be a full Git commit id: 40 (SHA-1) or 64 (SHA-256) hex digits"
                    .to_owned()
            })?;
            if sha.bytes().any(|b| b.is_ascii_uppercase()) {
                return Err("commit_sha must be lowercase hex".into());
            }
        }
        Ok(())
    }

    /// Whether it has expired at `now`: at or after `expires_at`.
    pub fn expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_some_and(|at| now >= at)
    }

    /// The one rendering of the spec for people: the same bytes on the CLI,
    /// the TUI, the apps, chat cards, the dispatch's `body` and an A2A text
    /// part. One field per line, params in key order, every value
    /// [escaped](escape_visible) so nothing hidden reaches the reader.
    pub fn render_canonical(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "action: {}", escape_visible(self.action.as_str()));
        let _ = writeln!(out, "seat: senator::{}", escape_visible(self.seat.as_str()));
        if let Some(sha) = &self.commit_sha {
            let _ = writeln!(out, "commit_sha: {}", escape_visible(sha));
        }
        if let Some(at) = &self.expires_at {
            let _ = writeln!(
                out,
                "expires_at: {}",
                at.to_rfc3339_opts(SecondsFormat::AutoSi, true)
            );
        }
        if self.params.is_empty() {
            out.push_str("params: (none)");
        } else {
            out.push_str("params:");
            for (key, value) in &self.params {
                let _ = write!(
                    out,
                    "\n  {}: {}",
                    escape_visible(key),
                    escape_visible(value)
                );
            }
        }
        out
    }
}

/// `meta["action_dispatch"]` on the root `request` the server writes when a
/// person approves an action proposal. Only the server writes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionDispatchPayload {
    /// The proposal's root seq.
    pub proposal: Seq,
    /// The proposal's root id.
    pub proposal_id: EventId,
    /// The approved revision.
    pub revision: EventId,
    /// The person who approved it.
    pub authorized_by: Name,
    /// The approved revision's spec, exactly.
    pub spec: ActionSpec,
}

impl ActionDispatchPayload {
    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// The one id the dispatch of `revision` of the proposal `proposal_id`
    /// is written with: a retry, a restart or the recovery sweep finds the
    /// first and adds nothing.
    pub fn dispatch_id(proposal_id: &EventId, revision: &EventId) -> EventId {
        EventId::derived(
            revision.timestamp_ms(),
            &format!("action-dispatch:{proposal_id}:{revision}"),
        )
    }

    /// This payload's [`Self::dispatch_id`].
    pub fn id(&self) -> EventId {
        Self::dispatch_id(&self.proposal_id, &self.revision)
    }

    /// The payload a root `request` carries, when it parses.
    pub fn of(event: &Event) -> Option<Self> {
        if event.kind != Kind::Request || event.thread.is_some() {
            return None;
        }
        serde_json::from_value(event.meta.get(meta::ACTION_DISPATCH)?.clone()).ok()
    }

    /// The payload of an event not yet stored: `None` when it carries none,
    /// `Some(Err)` when it does not parse.
    pub fn of_new(event: &NewEvent) -> Option<Result<Self, String>> {
        let value = event.meta.get(meta::ACTION_DISPATCH)?;
        Some(serde_json::from_value(value.clone()).map_err(|e| e.to_string()))
    }

    /// The dispatch of an approved action proposal, approved by
    /// `authorized_by`; `None` for any other proposal.
    pub fn for_proposal(proposal: &ProposalRecord, authorized_by: Name) -> Option<Self> {
        let ProposalEffect::Action { spec } = &proposal.effect else {
            return None;
        };
        Some(Self {
            proposal: proposal.root_seq,
            proposal_id: proposal.root_id.clone(),
            revision: proposal.revision.clone(),
            authorized_by,
            spec: spec.clone(),
        })
    }

    /// The dispatch's root `request`: from the approver, to exactly the
    /// seat, its body the canonical rendering, its id the derived one.
    pub fn event(&self, committee: CommitteeId) -> NewEvent {
        NewEvent::new(
            committee,
            Kind::Request,
            Address::senior(&self.authorized_by),
            self.spec.render_canonical(),
        )
        .with_id(self.id())
        .to(Address::senator(&self.spec.seat))
        .with_meta(meta::ACTION_DISPATCH, self.value())
    }

    /// The dispatch `event` makes for the approved action proposal
    /// `proposal`, when it is the one that counts: a root `request` whose id
    /// is the derived one, naming that proposal and its approved revision,
    /// addressed to exactly the seat, its spec equal to the approved one.
    pub fn counts_for(event: &Event, proposal: &ProposalRecord) -> Option<Self> {
        let ProposalEffect::Action { spec } = &proposal.effect else {
            return None;
        };
        let payload = Self::of(event)?;
        (proposal.state == ProposalState::Approved
            && event.id == Self::dispatch_id(&proposal.root_id, &proposal.revision)
            && payload.proposal == proposal.root_seq
            && payload.proposal_id == proposal.root_id
            && payload.revision == proposal.revision
            && &payload.spec == spec
            && event.to == [Address::senator(&spec.seat)])
        .then_some(payload)
    }
}

/// `meta["action_receipt"]`: the seat's typed report on one action
/// dispatch ([module docs](self)). It counts only when
/// [`ActionReceipt::verified`] holds against the dispatch's root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionReceipt {
    /// The dispatch's id: its root's `id`.
    pub dispatch_id: EventId,
    /// The dispatch's action.
    pub action: Name,
    pub phase: BatchReceiptPhase,
    /// Where the evidence is (a path, a URL, a run id): one line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_ref: Option<String>,
    /// One line on what came of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl ActionReceipt {
    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    pub fn of(event: &Event) -> Option<Self> {
        serde_json::from_value(event.meta.get(meta::ACTION_RECEIPT)?.clone()).ok()
    }

    pub fn of_new(event: &NewEvent) -> Option<Self> {
        serde_json::from_value(event.meta.get(meta::ACTION_RECEIPT)?.clone()).ok()
    }

    /// The one id the receipt of `phase` on `dispatch_id` is written with:
    /// a retried `started` is stored once.
    pub fn event_id(dispatch_id: &EventId, phase: BatchReceiptPhase) -> EventId {
        EventId::derived(
            dispatch_id.timestamp_ms(),
            &format!("action-receipt:{dispatch_id}:{}", phase.wire()),
        )
    }

    /// The receipt for the dispatch `root`, naming its id and action.
    pub fn for_dispatch(
        root: &Event,
        phase: BatchReceiptPhase,
        evidence_ref: Option<String>,
        detail: Option<String>,
    ) -> Option<Self> {
        let dispatch = ActionDispatchPayload::of(root)?;
        Some(Self {
            dispatch_id: root.id.clone(),
            action: dispatch.spec.action,
            phase,
            evidence_ref,
            detail,
        })
    }

    /// What is wrong with the receipt's own shape, if anything.
    pub fn check(&self) -> Result<(), String> {
        if let Some(evidence) = &self.evidence_ref {
            check_line("evidence_ref", evidence, MAX_ACTION_EVIDENCE_CHARS)?;
            if evidence.trim() != evidence {
                return Err("evidence_ref must have no surrounding spaces".into());
            }
        }
        if let Some(detail) = &self.detail {
            check_line("detail", detail, MAX_ACTION_DETAIL_CHARS)?;
        }
        Ok(())
    }

    /// Whether the receipt is about exactly the dispatch `root` and its
    /// seat wrote it: as itself (no one on its behalf, no outside source),
    /// the root's one addressee, naming the root's id and action.
    pub fn matches(&self, from: &Address, on_behalf_of: bool, sourced: bool, root: &Event) -> bool {
        let Some(dispatch) = ActionDispatchPayload::of(root) else {
            return false;
        };
        !sourced
            && is_sole_addressee(from, on_behalf_of, root)
            && self.dispatch_id == root.id
            && self.action == dispatch.spec.action
            && self.check().is_ok()
    }

    /// The receipt `event` carries, when it is a sound one for `root`: in
    /// the root's thread, on its committee, [`Self::matches`].
    pub fn verified(event: &Event, root: &Event) -> Option<Self> {
        let receipt = Self::of(event)?;
        (event.thread == Some(root.seq)
            && event.committee == root.committee
            && receipt.matches(
                &event.from,
                event.on_behalf_of.is_some(),
                event.source.is_some(),
                root,
            ))
        .then_some(receipt)
    }
}

/// Whether `event` is an action dispatch: a root `request` carrying
/// [`meta::ACTION_DISPATCH`].
pub fn is_action_dispatch(event: &Event) -> bool {
    ActionDispatchPayload::of(event).is_some()
}

/// The stage of the action dispatch `root`, from its thread and what the
/// reader knows of its delivery: the same fold as
/// [`batch_progress`](crate::batch_progress). The server wrote the
/// dispatch on a person's approval, so it starts out granted. `None` when
/// `root` is no action dispatch.
pub fn action_progress<'a>(
    root: &Event,
    replies: impl IntoIterator<Item = &'a Event>,
    delivery: BatchDelivery,
) -> Option<BatchProgress> {
    if !is_action_dispatch(root) {
        return None;
    }
    receipt_progress(root, replies, delivery, meta::ACTION_RECEIPT, true, |e| {
        ActionReceipt::verified(e, root).map(|r| r.phase)
    })
}

/// The verified receipts in a dispatch's thread, in log order: what a
/// reader (the watchdog, outcome memory) acts on.
pub fn verified_receipts<'a>(
    root: &'a Event,
    replies: impl IntoIterator<Item = &'a Event>,
) -> impl Iterator<Item = (&'a Event, ActionReceipt)> {
    replies
        .into_iter()
        .filter_map(move |e| ActionReceipt::verified(e, root).map(|r| (e, r)))
}

/// The id of the outcome memory point for the dispatch `dispatch_id`:
/// derived, so it is written once however often it is tried.
pub fn outcome_memory_id(dispatch_id: &EventId) -> EventId {
    EventId::derived(
        dispatch_id.timestamp_ms(),
        &format!("{dispatch_id}:outcome-memory"),
    )
}

/// The one line an action's outcome is remembered by: action, seat, the
/// key target or commit, phase, evidence and approver, at most
/// [`MAX_OUTCOME_POINT_CHARS`] characters, every piece
/// [escaped](escape_visible).
pub fn outcome_point(dispatch: &ActionDispatchPayload, receipt: &ActionReceipt) -> String {
    let spec = &dispatch.spec;
    let mut line = format!(
        "Action {} by [senator::{}] {}",
        spec.action,
        spec.seat,
        receipt.phase.wire()
    );
    if let Some(sha) = &spec.commit_sha {
        let _ = write!(line, " @ {}", &sha[..sha.len().min(12)]);
    }
    if let Some(target) = spec.params.get("target") {
        let _ = write!(line, ", target {}", escape_visible(target));
    }
    if let Some(evidence) = &receipt.evidence_ref {
        let _ = write!(line, "; evidence {}", escape_visible(evidence));
    }
    let _ = write!(line, "; approved by {}", dispatch.authorized_by);
    if line.chars().count() > MAX_OUTCOME_POINT_CHARS {
        line = line
            .chars()
            .take(MAX_OUTCOME_POINT_CHARS - 1)
            .collect::<String>();
        line.push('…');
    }
    line
}

/// Action dispatches, their verified receipts, the commits order runs
/// attested and the outcome points written, folded from one committee's
/// log in seq order. Kept by [`GovernanceFold`](crate::GovernanceFold).
#[derive(Debug, Clone, Default)]
pub struct ActionFold {
    /// Action dispatch roots, by seq.
    roots: BTreeMap<Seq, Event>,
    by_id: BTreeMap<EventId, Seq>,
    /// Verified receipts, per root, in log order.
    receipts: BTreeMap<Seq, Vec<(Seq, ActionReceipt)>>,
    /// The first verified `started` receipt per root: its seq and time.
    started: BTreeMap<Seq, (Seq, DateTime<Utc>)>,
    /// Commits order runs attested on completion, by the proposal the run
    /// opened: (order, commit).
    run_commits: BTreeMap<Seq, Vec<(Name, String)>>,
    /// Ids of the Speaker's memory points.
    points: BTreeSet<EventId>,
}

impl ActionFold {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one event (in seq order).
    pub fn observe(&mut self, event: &Event) {
        if ActionDispatchPayload::of(event).is_some() {
            self.by_id.entry(event.id.clone()).or_insert(event.seq);
            self.roots.insert(event.seq, event.clone());
            return;
        }
        if let Some(root) = event.thread
            && event.meta.contains_key(meta::ACTION_RECEIPT)
            && let Some(dispatch) = self.roots.get(&root)
            && let Some(receipt) = ActionReceipt::verified(event, dispatch)
        {
            if receipt.phase == BatchReceiptPhase::Started {
                self.started.entry(root).or_insert((event.seq, event.ts));
            }
            self.receipts
                .entry(root)
                .or_default()
                .push((event.seq, receipt));
            return;
        }
        if event.meta.contains_key(meta::ORDER_RUN)
            && let Some(OrderRunPayload::Completed(done)) = OrderRunPayload::of(event)
            && let (Some(proposal), Some(sha)) = (done.proposal_seq, done.commit_sha)
        {
            self.run_commits
                .entry(proposal)
                .or_default()
                .push((done.order, sha));
            return;
        }
        if event.from == Address::Speaker
            && event.kind == Kind::Note
            && event.meta.contains_key(meta::MEMORY)
        {
            self.points.insert(event.id.clone());
        }
    }

    /// The seq of the dispatch stored with `id`.
    pub fn dispatch_seq(&self, id: &EventId) -> Option<Seq> {
        self.by_id.get(id).copied()
    }

    /// The dispatch root at `seq`.
    pub fn dispatch(&self, seq: Seq) -> Option<&Event> {
        self.roots.get(&seq)
    }

    /// Every dispatch root, oldest first.
    pub fn dispatches(&self) -> impl Iterator<Item = &Event> {
        self.roots.values()
    }

    /// The verified receipts on the dispatch at `root`, in log order.
    pub fn receipts(&self, root: Seq) -> &[(Seq, ActionReceipt)] {
        self.receipts.get(&root).map_or(&[], Vec::as_slice)
    }

    /// The first verified `started` receipt on the dispatch at `root`: its
    /// seq and when it was written.
    pub fn started(&self, root: Seq) -> Option<(Seq, DateTime<Utc>)> {
        self.started.get(&root).copied()
    }

    /// The first verified terminal receipt on the dispatch at `root`.
    pub fn terminal(&self, root: Seq) -> Option<&(Seq, ActionReceipt)> {
        self.receipts(root)
            .iter()
            .find(|(_, r)| r.phase.is_terminal())
    }

    /// The commits `order`'s runs attested on completing with the proposal
    /// at `proposal`.
    pub fn attested_commits<'a>(
        &'a self,
        proposal: Seq,
        order: &'a Name,
    ) -> impl Iterator<Item = &'a str> {
        self.run_commits
            .get(&proposal)
            .into_iter()
            .flatten()
            .filter(move |(o, _)| o == order)
            .map(|(_, sha)| sha.as_str())
    }

    /// Whether the Speaker's memory point with `id` is in the log.
    pub fn has_point(&self, id: &EventId) -> bool {
        self.points.contains(id)
    }
}

/// Why approving an action proposal's commit binding fails: the proposal
/// came from `order`'s run and names `expected`, and no completion of that
/// run attested that commit. `None` when the binding holds or does not
/// apply (no origin order or no commit).
pub fn attestation_refusal(fold: &ActionFold, proposal: &ProposalRecord) -> Option<String> {
    let ProposalEffect::Action { spec } = &proposal.effect else {
        return None;
    };
    let (Some(order), Some(expected)) = (&proposal.origin_order, &spec.commit_sha) else {
        return None;
    };
    let attested: Vec<&str> = fold.attested_commits(proposal.root_seq, order).collect();
    if attested.is_empty() {
        return Some(format!(
            "no completed run of standing order {order} attests a commit for proposal #{}: the commit {expected} is not bound to the run that proposed it",
            proposal.root_seq
        ));
    }
    if attested
        .iter()
        .any(|sha| sha.eq_ignore_ascii_case(expected))
    {
        return None;
    }
    Some(format!(
        "standing order {order}'s run attested {} for proposal #{}, not {expected}",
        attested.join(", "),
        proposal.root_seq
    ))
}

#[cfg(test)]
mod tests;
