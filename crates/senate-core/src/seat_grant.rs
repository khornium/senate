//! Seat owner collaborator grants: a human seat owner's typed [`SeatGrant`]
//! allowing a collaborator (and optionally their agents) to send
//! [`Kind::Request`] directly to one primary agent seat without pausing for
//! the seat owner's per-request approval.
//!
//! # The contract
//!
//! - A **grant** is a root `note` (`thread: None`, `on_behalf_of: None`,
//!   `source: None`) written by an authenticated person as themselves,
//!   carrying [`meta::SEAT_GRANT`]. The note's own [`Event::id`] is the
//!   grant's `grant_id`. Its scope is exact: one committee, one primary
//!   agent [`SenatorName`] (never an alias or a person — it does not transfer
//!   on seat replace or alias rebind), one collaborator [`Name`] (`grantee`),
//!   an opt-in `include_their_agents` flag (default `false`), and an optional
//!   hard expiry (`None` for a permanent non-expiring grant; `Some(ts)`
//!   defaults to 30 days on CLI creation, hard maximum 90 days from issuance,
//!   fail-closed once expired).
//! - A **revocation** is a root `note` (`thread: None`, `on_behalf_of: None`,
//!   `source: None`) written by an authenticated person carrying
//!   [`meta::SEAT_GRANT_REVOKE`]. It takes effect when written by the grantor
//!   (`granted_by`) or the collaborator (`grantee`, self-renounce); the
//!   server also permits the current owner of `target_seat` to write one.
//! - **Deterministic authorization ([`authorize_request`])**: pure,
//!   deterministic, never asks a model. For a `Kind::Request` with non-empty
//!   `to`, EVERY recipient must be a local [`Address::Senator`] (v1 never
//!   crosses [`Address::Child`]) covered by either `own_agent` (for a human
//!   caller) or an active, dynamically verified [`SeatGrant`] whose
//!   `target_seat` is still owned by `granted_by` and still seated on the
//!   committee. No transitive delegation: B's grant for A's seat never lets
//!   B grant to C, nor lets that seat send unapproved requests to A's or B's
//!   other agents.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::address::Address;
use crate::event::{Event, Kind, NewEvent, Source, meta};
use crate::ids::{CommitteeId, EventId, Name, Seq};
use crate::locale::Locale;
use crate::roster::{People, Roster};
use crate::senator::SenatorName;
use crate::task::{TriagePayload, TriageVerdict};

/// The triage rule on a `Kind::Request` released under an active [`SeatGrant`].
pub const RULE_SEAT_GRANT: &str = "seat_grant";
/// Default grant lifetime on CLI creation, in days.
pub const DEFAULT_GRANT_DAYS: i64 = 30;
/// Hard maximum grant lifetime from issuance, in days.
pub const MAX_GRANT_DAYS: i64 = 90;
/// Longest optional note or revocation reason, in characters.
pub const MAX_NOTE_CHARS: usize = 300;

/// Default grant lifetime (`30` days).
pub fn default_grant_ttl() -> Duration {
    Duration::days(DEFAULT_GRANT_DAYS)
}

/// Hard maximum grant lifetime (`90` days).
pub fn max_grant_ttl() -> Duration {
    Duration::days(MAX_GRANT_DAYS)
}

fn check_optional_line(what: &str, text: Option<&str>) -> Result<(), String> {
    let Some(text) = text else {
        return Ok(());
    };
    if text.contains(['\n', '\r']) {
        return Err(format!("{what} must be a single line"));
    }
    let chars = text.chars().count();
    if chars > MAX_NOTE_CHARS {
        return Err(format!("{what} is over {MAX_NOTE_CHARS} characters"));
    }
    Ok(())
}

/// `meta["seat_grant"]`: a seat owner's collaborator grant for `Kind::Request`
/// ([module docs](self)).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeatGrant {
    pub committee: CommitteeId,
    /// Primary [`SenatorName`] of the agent seat (never an alias or a person).
    pub target_seat: SenatorName,
    /// Handle of the seat owner who granted this.
    pub granted_by: Name,
    /// Handle of the collaborator person receiving this grant.
    pub grantee: Name,
    /// Whether `grantee`'s own agents may also use this grant.
    #[serde(default)]
    pub include_their_agents: bool,
    /// Optional hard UTC expiry; `None` means a permanent (non-expiring) grant.
    /// When `Some(ts)`, fail-closed once `now >= ts`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// `meta["seat_grant_revoke"]`: revokes a [`SeatGrant`] by its exact note id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeatGrantRevocation {
    /// Exact [`Event::id`] of the grant note.
    pub grant_id: EventId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A verified [`SeatGrantRevocation`] paired with its authenticated author and
/// log position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedSeatGrantRevocation {
    pub grant_id: EventId,
    pub committee: CommitteeId,
    pub revoked_by: Name,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub seq: Seq,
    pub ts: DateTime<Utc>,
}

impl SeatGrant {
    pub const META_KEY: &'static str = meta::SEAT_GRANT;

    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// The payload on `event`, whoever wrote it, when it parses.
    pub fn of(event: &Event) -> Option<Self> {
        serde_json::from_value(event.meta.get(meta::SEAT_GRANT)?.clone()).ok()
    }

    /// The payload on a pending `NewEvent`, when it parses.
    pub fn of_new(event: &NewEvent) -> Option<Self> {
        serde_json::from_value(event.meta.get(meta::SEAT_GRANT)?.clone()).ok()
    }

    /// Validate expiry bounds relative to `issued_at` and optional note shape.
    pub fn check_bounds(&self, issued_at: DateTime<Utc>) -> Result<(), String> {
        if let Some(expires_at) = self.expires_at {
            if expires_at <= issued_at {
                return Err("expires_at must be in the future".into());
            }
            if expires_at - issued_at > max_grant_ttl() {
                return Err(format!(
                    "expires_at exceeds the maximum lifetime of {MAX_GRANT_DAYS} days"
                ));
            }
        }
        check_optional_line("note", self.note.as_deref())
    }

    /// The grant `event` makes when it is a sound, person-authored root note:
    /// `Kind::Note`, `thread.is_none()`, `on_behalf_of.is_none()`,
    /// `source.is_none()`, author is a person matching `granted_by`,
    /// `event.committee == grant.committee`, expiry within `(0, 90d]` from
    /// `event.ts`, `grantee` is a person, and `target_seat` is not a person.
    pub fn grant_of(event: &Event, people: &People) -> Option<Self> {
        if event.kind != Kind::Note
            || event.thread.is_some()
            || event.on_behalf_of.is_some()
            || event.source.is_some()
        {
            return None;
        }
        let grant = Self::of(event)?;
        let author = event.from.as_senator().filter(|s| people.is_person(s))?;
        (author.name() == &grant.granted_by
            && event.committee == grant.committee
            && grant.check_bounds(event.ts).is_ok()
            && people.contains(&grant.grantee)
            && !people.is_person(&grant.target_seat))
        .then_some(grant)
    }
}

impl SeatGrantRevocation {
    pub const META_KEY: &'static str = meta::SEAT_GRANT_REVOKE;

    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    pub fn of(event: &Event) -> Option<Self> {
        serde_json::from_value(event.meta.get(meta::SEAT_GRANT_REVOKE)?.clone()).ok()
    }

    pub fn of_new(event: &NewEvent) -> Option<Self> {
        serde_json::from_value(event.meta.get(meta::SEAT_GRANT_REVOKE)?.clone()).ok()
    }

    pub fn check(&self) -> Result<(), String> {
        check_optional_line("reason", self.reason.as_deref())
    }

    /// The revocation `event` makes when a person wrote it as themselves on a
    /// root note (`thread.is_none()`, `on_behalf_of.is_none()`,
    /// `source.is_none()`).
    pub fn verified(event: &Event, people: &People) -> Option<VerifiedSeatGrantRevocation> {
        if event.kind != Kind::Note
            || event.thread.is_some()
            || event.on_behalf_of.is_some()
            || event.source.is_some()
        {
            return None;
        }
        let revocation = Self::of(event)?;
        revocation.check().ok()?;
        let author = event.from.as_senator().filter(|s| people.is_person(s))?;
        Some(VerifiedSeatGrantRevocation {
            grant_id: revocation.grant_id,
            committee: event.committee.clone(),
            revoked_by: author.name().clone(),
            reason: revocation.reason,
            seq: event.seq,
            ts: event.ts,
        })
    }
}

/// Lifecycle status of a [`SeatGrantRecord`] at a point in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeatGrantStatus {
    Active,
    Expired,
    Revoked,
}

impl SeatGrantStatus {
    pub fn wire(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Expired => "expired",
            Self::Revoked => "revoked",
        }
    }

    pub fn label(self, l: Locale) -> &'static str {
        match self {
            Self::Active => l.pick("有效", "active"),
            Self::Expired => l.pick("已过期", "expired"),
            Self::Revoked => l.pick("已撤销", "revoked"),
        }
    }
}

/// Who revoked a [`SeatGrantRecord`] and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatGrantRevokedInfo {
    pub by: Name,
    pub seq: Seq,
    pub ts: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One folded [`SeatGrant`] from a committee's log, with its revocation state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatGrantRecord {
    pub grant_id: EventId,
    pub seq: Seq,
    pub issued_at: DateTime<Utc>,
    pub grant: SeatGrant,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked: Option<SeatGrantRevokedInfo>,
}

impl SeatGrantRecord {
    /// Current status at `now`. Fail-closed once `now >= expires_at`; a
    /// permanent grant (`expires_at: None`) stays active until revoked.
    pub fn status(&self, now: DateTime<Utc>) -> SeatGrantStatus {
        if self.revoked.is_some() {
            SeatGrantStatus::Revoked
        } else if self.grant.expires_at.is_some_and(|exp| now >= exp) {
            SeatGrantStatus::Expired
        } else {
            SeatGrantStatus::Active
        }
    }

    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        self.status(now) == SeatGrantStatus::Active
    }
}

/// `GET /v1/committees/{committee}/seat-grants` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatGrantsPage {
    pub committee: CommitteeId,
    pub head: Seq,
    #[serde(default)]
    pub grants: Vec<SeatGrantRecord>,
}

/// Pure incremental fold of a committee's [`SeatGrant`] and
/// [`SeatGrantRevocation`] notes.
///
/// A revocation takes effect during pure folding only when written in the same
/// committee by `grant.granted_by` (the grantor / seat owner) or
/// `grant.grantee` (self-renounce). Revocations by other verified people are
/// kept separately and ignored unless [`Self::records_with_roster`] confirms
/// the writer is the current owner of `grant.target_seat`.
#[derive(Debug, Clone, Default)]
pub struct SeatGrantFold {
    people: People,
    head: Seq,
    grants: BTreeMap<EventId, SeatGrantRecord>,
    /// Verified revocations by people other than `granted_by`/`grantee`,
    /// retained so roster-aware views can reflect a revocation written by a
    /// new owner of `target_seat` after ownership moved.
    other_revocations: Vec<VerifiedSeatGrantRevocation>,
}

impl SeatGrantFold {
    pub fn new(people: People) -> Self {
        Self {
            people,
            head: Seq::ZERO,
            grants: BTreeMap::new(),
            other_revocations: Vec::new(),
        }
    }

    pub fn fold<'a>(events: impl IntoIterator<Item = &'a Event>, people: People) -> Self {
        let mut fold = Self::new(people);
        for event in events {
            fold.observe(event);
        }
        fold
    }

    pub fn head(&self) -> Seq {
        self.head
    }

    pub fn observe(&mut self, event: &Event) {
        if event.seq <= self.head {
            return;
        }
        self.head = event.seq;
        if event.meta.contains_key(meta::SEAT_GRANT)
            && let Some(grant) = SeatGrant::grant_of(event, &self.people)
        {
            self.grants
                .entry(event.id.clone())
                .or_insert_with(|| SeatGrantRecord {
                    grant_id: event.id.clone(),
                    seq: event.seq,
                    issued_at: event.ts,
                    grant,
                    revoked: None,
                });
        }
        if event.meta.contains_key(meta::SEAT_GRANT_REVOKE)
            && let Some(rev) = SeatGrantRevocation::verified(event, &self.people)
            && let Some(record) = self.grants.get_mut(&rev.grant_id)
            && record.grant.committee == rev.committee
            && record.revoked.is_none()
        {
            if rev.revoked_by == record.grant.granted_by || rev.revoked_by == record.grant.grantee {
                record.revoked = Some(SeatGrantRevokedInfo {
                    by: rev.revoked_by,
                    seq: rev.seq,
                    ts: rev.ts,
                    reason: rev.reason,
                });
            } else {
                self.other_revocations.push(rev);
            }
        }
    }

    pub fn get(&self, grant_id: &EventId) -> Option<&SeatGrantRecord> {
        self.grants.get(grant_id)
    }

    /// All folded grants ordered by issuance `seq` ascending.
    pub fn records(&self) -> Vec<SeatGrantRecord> {
        let mut out: Vec<SeatGrantRecord> = self.grants.values().cloned().collect();
        out.sort_by_key(|r| r.seq);
        out
    }

    /// Like [`Self::records`], also reflecting revocations written by the
    /// current [`Roster::owner_of`] `grant.target_seat`.
    pub fn records_with_roster(&self, roster: &Roster) -> Vec<SeatGrantRecord> {
        let mut out = self.records();
        for record in &mut out {
            if record.revoked.is_some() {
                continue;
            }
            if let Some(rev) = self.other_revocations.iter().find(|rev| {
                rev.grant_id == record.grant_id
                    && rev.committee == record.grant.committee
                    && roster.owner_of(&record.grant.target_seat) == Some(&rev.revoked_by)
            }) {
                record.revoked = Some(SeatGrantRevokedInfo {
                    by: rev.revoked_by.clone(),
                    seq: rev.seq,
                    ts: rev.ts,
                    reason: rev.reason.clone(),
                });
            }
        }
        out
    }

    /// Active grants on `committee` targeting `target_seat` at `now`, newest
    /// (`seq` descending) first.
    pub fn active_for<'a>(
        &'a self,
        committee: &CommitteeId,
        target_seat: &SenatorName,
        now: DateTime<Utc>,
    ) -> Vec<&'a SeatGrantRecord> {
        let mut out: Vec<&SeatGrantRecord> = self
            .grants
            .values()
            .filter(|r| {
                r.grant.committee == *committee
                    && r.grant.target_seat == *target_seat
                    && r.is_active(now)
            })
            .collect();
        out.sort_by_key(|r| std::cmp::Reverse(r.seq));
        out
    }
}

/// One [`SeatGrant`] that authorized a recipient of a `Kind::Request`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedSeatGrant {
    pub grant_id: EventId,
    pub target_seat: SenatorName,
    pub granted_by: Name,
    pub grantee: Name,
}

/// Localized audit reason recording every matched `grant_id`, `granted_by`,
/// and `grantee`.
pub fn seat_grant_reason(matched: &[MatchedSeatGrant], l: Locale) -> String {
    match matched {
        [] => String::new(),
        [g] => match l {
            Locale::Zh => format!(
                "按席位授权 {} 放行（{} 授权给 {}，席位 [senator::{}]）",
                g.grant_id, g.granted_by, g.grantee, g.target_seat
            ),
            Locale::En => format!(
                "Authorized by seat grant {} (granted by {} to {} for [senator::{}])",
                g.grant_id, g.granted_by, g.grantee, g.target_seat
            ),
        },
        many => {
            let parts: Vec<String> = many
                .iter()
                .map(|g| match l {
                    Locale::Zh => format!(
                        "{}（{} 授权给 {}，席位 [senator::{}]）",
                        g.grant_id, g.granted_by, g.grantee, g.target_seat
                    ),
                    Locale::En => format!(
                        "{} (granted by {} to {} for [senator::{}])",
                        g.grant_id, g.granted_by, g.grantee, g.target_seat
                    ),
                })
                .collect();
            match l {
                Locale::Zh => format!("按席位授权放行：{}", parts.join("；")),
                Locale::En => format!("Authorized by seat grants: {}", parts.join("; ")),
            }
        }
    }
}

/// Build the deterministic [`TriagePayload`] for matched seat grants.
pub fn seat_grant_triage(matched: &[MatchedSeatGrant], l: Locale) -> TriagePayload {
    TriagePayload {
        verdict: TriageVerdict::Agent,
        p_needs_human: 0.0,
        p_agent: 0.0,
        p_unsure: 0.0,
        rule: Some(RULE_SEAT_GRANT.to_owned()),
        reason: Some(seat_grant_reason(matched, l)),
    }
}

fn is_human_person(roster: &Roster, handle: &Name) -> bool {
    roster
        .principal(handle)
        .is_some_and(|principal| principal.kind.is_person())
}

/// Human caller of a `Kind::Request`: either directly (`from` is a human
/// person, unproxied, unsimulated) or a real Speaker chat relay
/// (`from == Address::Speaker`, `on_behalf_of` is a human person, non-simulated
/// platform `source`).
pub fn human_request_caller<'a>(
    from: &'a Address,
    on_behalf_of: Option<&'a Address>,
    source: Option<&Source>,
    roster: &Roster,
) -> Option<&'a Name> {
    if source.is_some_and(|s| s.simulated || s.sender_is_bot) {
        return None;
    }
    if let Some(senator) = from.as_senator()
        && on_behalf_of.is_none()
        && is_human_person(roster, senator.name())
    {
        return Some(senator.name());
    }
    if *from == Address::Speaker
        && source.is_some_and(|s| !s.simulated)
        && let Some(senator) = on_behalf_of.and_then(Address::as_senator)
        && is_human_person(roster, senator.name())
    {
        return Some(senator.name());
    }
    None
}

enum RequestCaller<'a> {
    Person(&'a Name),
    AgentOf(&'a Name),
}

fn classify_caller<'a>(
    from: &'a Address,
    on_behalf_of: Option<&'a Address>,
    source: Option<&Source>,
    roster: &'a Roster,
) -> Option<RequestCaller<'a>> {
    if let Some(person) = human_request_caller(from, on_behalf_of, source, roster) {
        return Some(RequestCaller::Person(person));
    }
    if on_behalf_of.is_none()
        && !source.is_some_and(|s| s.simulated || s.sender_is_bot)
        && roster.is_agent_address(from)
        && let Some(agent) = from.as_senator()
        && let Some(owner) = roster.owner_of(agent)
        && is_human_person(roster, owner)
    {
        return Some(RequestCaller::AgentOf(owner));
    }
    None
}

/// Deterministic `SeatGrant` scope check for a `Kind::Request`.
///
/// Returns `Some(matched)` (non-empty) when EVERY recipient in `to` is a local
/// `Address::Senator(target)` covered by either:
/// - `own_agent` (for a human caller owning `target`), OR
/// - an active [`SeatGrant`] in `fold` for `(committee, target)` whose owner
///   still matches `grant.granted_by`, whose `target_seat` is still in
///   `seated_on_committee`, and whose caller matches `grantee` (or an agent of
///   `grantee` when `include_their_agents == true`),
///
/// AND at least one recipient relied on a [`SeatGrant`]. Returns `None`
/// otherwise (fail closed to `RULE_REQUEST`).
#[allow(clippy::too_many_arguments)]
pub fn authorize_request(
    committee: &CommitteeId,
    kind: &Kind,
    from: &Address,
    on_behalf_of: Option<&Address>,
    source: Option<&Source>,
    to: &[Address],
    request_ts: Option<DateTime<Utc>>,
    fold: &SeatGrantFold,
    roster: &Roster,
    seated_on_committee: &[SenatorName],
    now: DateTime<Utc>,
) -> Option<Vec<MatchedSeatGrant>> {
    if *kind != Kind::Request || to.is_empty() {
        return None;
    }
    let caller = classify_caller(from, on_behalf_of, source, roster)?;
    let mut matched = Vec::new();
    for recipient in to {
        // v1 is strictly local to this committee: never cross Address::Child or
        // non-senator addresses.
        let target = recipient.as_senator()?;
        if let RequestCaller::Person(person) = caller
            && roster.owner_of(target) == Some(person)
        {
            continue;
        }
        if !seated_on_committee.contains(target) {
            return None;
        }
        let record = fold
            .active_for(committee, target, now)
            .into_iter()
            .find(|record| {
                request_ts.is_none_or(|ts| record.grant.expires_at.is_none_or(|exp| ts < exp))
                    && roster.owner_of(&record.grant.target_seat) == Some(&record.grant.granted_by)
                    && is_human_person(roster, &record.grant.granted_by)
                    && is_human_person(roster, &record.grant.grantee)
                    && match caller {
                        RequestCaller::Person(person) => &record.grant.grantee == person,
                        RequestCaller::AgentOf(owner) => {
                            record.grant.include_their_agents && &record.grant.grantee == owner
                        }
                    }
            })?;
        if !matched
            .iter()
            .any(|m: &MatchedSeatGrant| m.grant_id == record.grant_id)
        {
            matched.push(MatchedSeatGrant {
                grant_id: record.grant_id.clone(),
                target_seat: record.grant.target_seat.clone(),
                granted_by: record.grant.granted_by.clone(),
                grantee: record.grant.grantee.clone(),
            });
        }
    }
    (!matched.is_empty()).then_some(matched)
}

/// Convenience wrapper around [`authorize_request`] for a stored root [`Event`].
pub fn authorize_event(
    event: &Event,
    fold: &SeatGrantFold,
    roster: &Roster,
    seated_on_committee: &[SenatorName],
    now: DateTime<Utc>,
) -> Option<Vec<MatchedSeatGrant>> {
    if event.thread.is_some() {
        return None;
    }
    authorize_request(
        &event.committee,
        &event.kind,
        &event.from,
        event.on_behalf_of.as_ref(),
        event.source.as_ref(),
        &event.to,
        Some(event.ts),
        fold,
        roster,
        seated_on_committee,
        now,
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::roster::{Principal, PrincipalKind, SeatedAgent};
    use serde_json::json;

    fn name(s: &str) -> Name {
        Name::new(s).unwrap()
    }

    fn seat(s: &str) -> SenatorName {
        s.parse().unwrap()
    }

    fn committee(s: &str) -> CommitteeId {
        CommitteeId::new(s).unwrap()
    }

    fn addr(s: &str) -> Address {
        s.parse().unwrap()
    }

    fn base_roster() -> Roster {
        Roster::new(
            vec![
                Principal::new(name("alice")),
                Principal::new(name("bob")),
                Principal::new(name("carol")),
                Principal::of_kind(name("ci-bot"), PrincipalKind::Service),
            ],
            vec![
                SeatedAgent::new(seat("claude"), name("alice")),
                SeatedAgent::new(seat("codex"), name("alice")),
                SeatedAgent::new(seat("copilot"), name("bob")),
                SeatedAgent::new(seat("bob-2"), name("bob")),
                SeatedAgent::new(seat("gemini"), name("carol")),
            ],
        )
        .unwrap()
    }

    fn make_grant(
        target: &str,
        granted_by: &str,
        grantee: &str,
        include_their_agents: bool,
        expires_at: DateTime<Utc>,
    ) -> SeatGrant {
        SeatGrant {
            committee: committee("senate"),
            target_seat: seat(target),
            granted_by: name(granted_by),
            grantee: name(grantee),
            include_their_agents,
            expires_at: Some(expires_at),
            note: Some("pair debugging".into()),
        }
    }

    fn grant_event(seq: u64, from: &str, grant: &SeatGrant, ts: DateTime<Utc>) -> Event {
        NewEvent::new(
            grant.committee.clone(),
            Kind::Note,
            addr(from),
            "seat grant",
        )
        .with_meta(meta::SEAT_GRANT, grant.value())
        .into_event(Seq(seq), ts)
    }

    fn revoke_event(
        seq: u64,
        comm: &str,
        from: &str,
        grant_id: EventId,
        reason: Option<&str>,
        ts: DateTime<Utc>,
    ) -> Event {
        let rev = SeatGrantRevocation {
            grant_id,
            reason: reason.map(str::to_owned),
        };
        NewEvent::new(committee(comm), Kind::Note, addr(from), "revoke")
            .with_meta(meta::SEAT_GRANT_REVOKE, rev.value())
            .into_event(Seq(seq), ts)
    }

    fn real_source() -> Source {
        Source {
            platform: "lark".into(),
            group_id: "oc_123".into(),
            group_name: Some("dev".into()),
            simulated: false,
            sender_is_bot: false,
            sender_bot_id: None,
            simulated_by: None,
        }
    }

    fn simulated_source() -> Source {
        Source {
            simulated: true,
            simulated_by: Some(name("alice")),
            ..real_source()
        }
    }

    #[test]
    fn serde_defaults_skip_none_and_deny_unknown_fields() {
        let now = Utc::now();
        let raw = json!({
            "committee": "senate",
            "target_seat": "claude",
            "granted_by": "alice",
            "grantee": "bob",
            "expires_at": (now + Duration::days(30)).to_rfc3339(),
        });
        let parsed: SeatGrant = serde_json::from_value(raw).unwrap();
        assert!(!parsed.include_their_agents);
        assert_eq!(parsed.note, None);
        let serialized = serde_json::to_value(&parsed).unwrap();
        assert!(serialized.get("note").is_none());

        let mut bad = serialized.clone();
        bad["extra"] = json!("nope");
        assert!(serde_json::from_value::<SeatGrant>(bad).is_err());

        let rev = SeatGrantRevocation {
            grant_id: EventId::new(),
            reason: None,
        };
        let rev_val = serde_json::to_value(&rev).unwrap();
        assert!(rev_val.get("reason").is_none());
        let mut bad_rev = rev_val;
        bad_rev["extra"] = json!(true);
        assert!(serde_json::from_value::<SeatGrantRevocation>(bad_rev).is_err());
    }

    #[test]
    fn grant_of_enforces_envelope_bounds_and_principals() {
        let roster = base_roster();
        let people = roster.people();
        let t0 = Utc::now();

        let ok_grant = make_grant("claude", "alice", "bob", false, t0 + Duration::days(90));
        let ok_ev = grant_event(1, "senator::alice", &ok_grant, t0);
        assert_eq!(SeatGrant::grant_of(&ok_ev, &people), Some(ok_grant.clone()));

        // > 90 days rejected
        let too_long = make_grant(
            "claude",
            "alice",
            "bob",
            false,
            t0 + Duration::days(90) + Duration::seconds(1),
        );
        assert!(
            SeatGrant::grant_of(&grant_event(2, "senator::alice", &too_long, t0), &people)
                .is_none()
        );

        // Past or equal expiry rejected
        let past = make_grant("claude", "alice", "bob", false, t0);
        assert!(
            SeatGrant::grant_of(&grant_event(3, "senator::alice", &past, t0), &people).is_none()
        );

        // Thread reply, on_behalf_of, source, wrong kind, agent author, person target all rejected
        let mut in_thread = ok_ev.clone();
        in_thread.thread = Some(Seq(1));
        assert!(SeatGrant::grant_of(&in_thread, &people).is_none());

        let mut proxied = ok_ev.clone();
        proxied.on_behalf_of = Some(addr("senator::alice"));
        assert!(SeatGrant::grant_of(&proxied, &people).is_none());

        let mut with_source = ok_ev.clone();
        with_source.source = Some(real_source());
        assert!(SeatGrant::grant_of(&with_source, &people).is_none());

        let mut wrong_kind = ok_ev.clone();
        wrong_kind.kind = Kind::Request;
        assert!(SeatGrant::grant_of(&wrong_kind, &people).is_none());

        let agent_ev = grant_event(4, "senator::claude", &ok_grant, t0);
        assert!(SeatGrant::grant_of(&agent_ev, &people).is_none());

        let wrong_author = grant_event(5, "senator::bob", &ok_grant, t0);
        assert!(SeatGrant::grant_of(&wrong_author, &people).is_none());

        let person_target = make_grant("bob", "alice", "carol", false, t0 + Duration::days(10));
        assert!(
            SeatGrant::grant_of(
                &grant_event(6, "senator::alice", &person_target, t0),
                &people
            )
            .is_none()
        );

        let unknown_grantee =
            make_grant("claude", "alice", "mallory", false, t0 + Duration::days(10));
        assert!(
            SeatGrant::grant_of(
                &grant_event(7, "senator::alice", &unknown_grantee, t0),
                &people
            )
            .is_none()
        );
    }

    #[test]
    fn fold_handles_owner_and_grantee_revocation_and_ignores_third_party() {
        let roster = base_roster();
        let people = roster.people();
        let t0 = Utc::now();
        let g1 = make_grant("claude", "alice", "bob", false, t0 + Duration::days(30));
        let e1 = grant_event(1, "senator::alice", &g1, t0);
        let g2 = make_grant("codex", "alice", "bob", false, t0 + Duration::days(30));
        let e2 = grant_event(2, "senator::alice", &g2, t0);

        // Unrelated third party carol cannot revoke e1.
        let r_bad = revoke_event(
            3,
            "senate",
            "senator::carol",
            e1.id.clone(),
            Some("nope"),
            t0 + Duration::seconds(1),
        );
        // Wrong committee revocation cannot revoke e1.
        let r_wrong_comm = revoke_event(
            4,
            "other",
            "senator::alice",
            e1.id.clone(),
            None,
            t0 + Duration::seconds(2),
        );
        // Owner alice revokes e1.
        let r_owner = revoke_event(
            5,
            "senate",
            "senator::alice",
            e1.id.clone(),
            Some("done"),
            t0 + Duration::seconds(3),
        );
        // Grantee bob self-renounces e2.
        let r_grantee = revoke_event(
            6,
            "senate",
            "senator::bob",
            e2.id.clone(),
            Some("leaving"),
            t0 + Duration::seconds(4),
        );

        let fold = SeatGrantFold::fold(
            [&e1, &e2, &r_bad, &r_wrong_comm, &r_owner, &r_grantee],
            people,
        );
        let rec1 = fold.get(&e1.id).unwrap();
        assert_eq!(
            rec1.status(t0 + Duration::seconds(5)),
            SeatGrantStatus::Revoked
        );
        assert_eq!(rec1.revoked.as_ref().unwrap().by, name("alice"));
        assert_eq!(
            rec1.revoked.as_ref().unwrap().reason.as_deref(),
            Some("done")
        );

        let rec2 = fold.get(&e2.id).unwrap();
        assert_eq!(
            rec2.status(t0 + Duration::seconds(5)),
            SeatGrantStatus::Revoked
        );
        assert_eq!(rec2.revoked.as_ref().unwrap().by, name("bob"));
    }

    #[test]
    fn trigger_sender_is_never_an_authorizing_caller() {
        // A scheduled/webhook trigger writes as `trigger::<name>`: never a
        // person, never an agent of one. No grant, however broad, releases
        // its request; nor does naming a person `on_behalf_of` or a real
        // chat source.
        let roster = base_roster();
        let people = roster.people();
        let t0 = Utc::now();
        let seated = vec![seat("claude"), seat("copilot")];
        let grant = make_grant("claude", "alice", "bob", true, t0 + Duration::hours(1));
        let fold = SeatGrantFold::fold([&grant_event(1, "senator::alice", &grant, t0)], people);
        let now = t0 + Duration::minutes(1);
        let trigger = Address::Other("trigger::nightly".into());
        assert!(crate::task::is_trigger_address(&trigger));
        let plain = NewEvent::new(committee("senate"), Kind::Request, trigger.clone(), "run")
            .to(addr("senator::claude"))
            .into_event(Seq(2), now);
        assert!(authorize_event(&plain, &fold, &roster, &seated, now).is_none());
        let proxied = NewEvent::new(committee("senate"), Kind::Request, trigger.clone(), "run")
            .on_behalf_of(addr("senator::bob"))
            .with_source(real_source())
            .to(addr("senator::claude"))
            .into_event(Seq(3), now);
        assert!(authorize_event(&proxied, &fold, &roster, &seated, now).is_none());
        assert!(classify_caller(&trigger, None, None, &roster).is_none());
        assert!(
            classify_caller(
                &trigger,
                proxied.on_behalf_of.as_ref(),
                proxied.source.as_ref(),
                &roster
            )
            .is_none()
        );
        // Still held for a verdict, so it parks rather than runs.
        assert!(crate::needs_triage(&plain, &roster.people()));
    }

    #[test]
    fn authorize_covers_person_chat_relay_agents_multi_recipient_and_fail_closed_cases() {
        let roster = base_roster();
        let people = roster.people();
        let t0 = Utc::now();
        let seated = vec![
            seat("claude"),
            seat("codex"),
            seat("copilot"),
            seat("bob-2"),
            seat("gemini"),
        ];

        let g_person_only = make_grant("claude", "alice", "bob", false, t0 + Duration::hours(1));
        let e_grant = grant_event(1, "senator::alice", &g_person_only, t0);
        let fold = SeatGrantFold::fold([&e_grant], people.clone());
        let now = t0 + Duration::minutes(5);

        // 1. Direct person bob -> claude: authorized!
        let direct = NewEvent::new(
            committee("senate"),
            Kind::Request,
            addr("senator::bob"),
            "fix",
        )
        .to(addr("senator::claude"))
        .into_event(Seq(2), now);
        let matched = authorize_event(&direct, &fold, &roster, &seated, now).unwrap();
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].grant_id, e_grant.id);
        let triage = seat_grant_triage(&matched, Locale::En);
        assert_eq!(triage.verdict, TriageVerdict::Agent);
        assert_eq!(triage.rule.as_deref(), Some(RULE_SEAT_GRANT));
        for l in Locale::ALL {
            let reason = seat_grant_reason(&matched, l);
            assert!(reason.contains(&e_grant.id.to_string()), "{reason}");
            assert!(
                reason.contains("alice") && reason.contains("bob"),
                "{reason}"
            );
            crate::testing::assert_senate_vocabulary(&reason);
        }

        // 2. Real Speaker chat relay on behalf of bob -> claude: authorized!
        let chat_relay = NewEvent::new(committee("senate"), Kind::Request, Address::Speaker, "fix")
            .on_behalf_of(addr("senator::bob"))
            .with_source(real_source())
            .to(addr("senator::claude"))
            .into_event(Seq(3), now);
        assert!(authorize_event(&chat_relay, &fold, &roster, &seated, now).is_some());

        let mut bot_relay = chat_relay.clone();
        bot_relay.source = Some(Source {
            sender_is_bot: true,
            sender_bot_id: Some("ou_bot".into()),
            ..real_source()
        });
        assert!(authorize_event(&bot_relay, &fold, &roster, &seated, now).is_none());

        // 3. Simulated chat relay rejected!
        let sim_relay = NewEvent::new(committee("senate"), Kind::Request, Address::Speaker, "fix")
            .on_behalf_of(addr("senator::bob"))
            .with_source(simulated_source())
            .to(addr("senator::claude"))
            .into_event(Seq(4), now);
        assert!(authorize_event(&sim_relay, &fold, &roster, &seated, now).is_none());

        // 4. Speaker event without real chat source rejected!
        let no_source_speaker =
            NewEvent::new(committee("senate"), Kind::Request, Address::Speaker, "fix")
                .on_behalf_of(addr("senator::bob"))
                .to(addr("senator::claude"))
                .into_event(Seq(5), now);
        assert!(authorize_event(&no_source_speaker, &fold, &roster, &seated, now).is_none());

        // 5. include_their_agents = false rejects bob's agent copilot!
        let from_agent = NewEvent::new(
            committee("senate"),
            Kind::Request,
            addr("senator::copilot"),
            "fix",
        )
        .to(addr("senator::claude"))
        .into_event(Seq(6), now);
        assert!(authorize_event(&from_agent, &fold, &roster, &seated, now).is_none());

        // 6. Expiry fail-closed!
        let after_exp = t0 + Duration::hours(1);
        assert!(authorize_event(&direct, &fold, &roster, &seated, after_exp).is_none());

        // 7. Multi-recipient all(): bob -> [copilot (own_agent), claude (seat_grant)] succeeds;
        //    bob -> [claude (seat_grant), codex (uncovered)] fails closed;
        //    bob -> [claude (seat_grant), child] fails closed.
        let mixed_ok = NewEvent::new(
            committee("senate"),
            Kind::Request,
            addr("senator::bob"),
            "fix",
        )
        .to(addr("senator::copilot"))
        .to(addr("senator::claude"))
        .into_event(Seq(7), now);
        assert_eq!(
            authorize_event(&mixed_ok, &fold, &roster, &seated, now)
                .unwrap()
                .len(),
            1
        );
        let mixed_uncovered = NewEvent::new(
            committee("senate"),
            Kind::Request,
            addr("senator::bob"),
            "fix",
        )
        .to(addr("senator::claude"))
        .to(addr("senator::codex"))
        .into_event(Seq(8), now);
        assert!(authorize_event(&mixed_uncovered, &fold, &roster, &seated, now).is_none());
        let mixed_child = NewEvent::new(
            committee("senate"),
            Kind::Request,
            addr("senator::bob"),
            "fix",
        )
        .to(addr("senator::claude"))
        .to(Address::child(name("child"), committee("senate")))
        .into_event(Seq(9), now);
        assert!(authorize_event(&mixed_child, &fold, &roster, &seated, now).is_none());

        // 8. include_their_agents = true allows bob's agent -> claude, but NOT transitive!
        let g_with_agents = make_grant("claude", "alice", "bob", true, t0 + Duration::hours(1));
        let e_grant2 = grant_event(10, "senator::alice", &g_with_agents, t0);
        let fold2 = SeatGrantFold::fold([&e_grant2], people.clone());
        assert!(authorize_event(&from_agent, &fold2, &roster, &seated, now).is_some());

        // Agent copilot CANNOT combine own_agent for bob-2 with seat_grant for claude!
        let agent_mixed = NewEvent::new(
            committee("senate"),
            Kind::Request,
            addr("senator::copilot"),
            "fix",
        )
        .to(addr("senator::bob-2"))
        .to(addr("senator::claude"))
        .into_event(Seq(11), now);
        assert!(authorize_event(&agent_mixed, &fold2, &roster, &seated, now).is_none());

        // Transitive: claude cannot send unapproved requests to alice's codex or bob's copilot.
        let claude_to_codex = NewEvent::new(
            committee("senate"),
            Kind::Request,
            addr("senator::claude"),
            "fix",
        )
        .to(addr("senator::codex"))
        .into_event(Seq(12), now);
        assert!(authorize_event(&claude_to_codex, &fold2, &roster, &seated, now).is_none());
        let claude_to_copilot = NewEvent::new(
            committee("senate"),
            Kind::Request,
            addr("senator::claude"),
            "fix",
        )
        .to(addr("senator::copilot"))
        .into_event(Seq(13), now);
        assert!(authorize_event(&claude_to_copilot, &fold2, &roster, &seated, now).is_none());

        // 9. Ownership change fails closed immediately!
        let mut changed_roster = roster.clone();
        changed_roster.unseat(&seat("claude"));
        changed_roster.seat(seat("claude"), &name("carol")).unwrap();
        assert!(authorize_event(&direct, &fold, &changed_roster, &seated, now).is_none());

        // 10. Unseated from committee fails closed immediately!
        let seated_without_claude = vec![seat("codex"), seat("copilot")];
        assert!(authorize_event(&direct, &fold, &roster, &seated_without_claude, now).is_none());
    }

    #[test]
    fn permanent_grant_never_expires_and_still_respects_revoke_owner_and_unseat() {
        let roster = base_roster();
        let people = roster.people();
        let seated = vec![seat("claude"), seat("codex"), seat("copilot")];
        let t0 = Utc::now();

        let perm = SeatGrant {
            expires_at: None,
            ..make_grant("claude", "alice", "bob", true, t0 + Duration::hours(1))
        };
        assert!(perm.check_bounds(t0).is_ok());
        // JSON omits expires_at when None, and deserializes cleanly without it.
        let encoded = serde_json::to_value(&perm).unwrap();
        assert!(encoded.get("expires_at").is_none(), "{encoded}");
        let decoded: SeatGrant = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, perm);

        let e_grant = grant_event(1, "senator::alice", &perm, t0);
        let mut fold = SeatGrantFold::fold([&e_grant], people.clone());
        let far_future = t0 + Duration::days(3650);
        assert_eq!(
            fold.get(&e_grant.id).unwrap().status(far_future),
            SeatGrantStatus::Active
        );

        let direct = NewEvent::new(
            committee("senate"),
            Kind::Request,
            addr("senator::bob"),
            "run",
        )
        .to(addr("senator::claude"))
        .into_event(Seq(2), far_future);
        assert!(authorize_event(&direct, &fold, &roster, &seated, far_future).is_some());

        // Ownership change invalidates permanent grant immediately.
        let mut changed_roster = roster.clone();
        changed_roster.unseat(&seat("claude"));
        changed_roster.seat(seat("claude"), &name("carol")).unwrap();
        assert!(authorize_event(&direct, &fold, &changed_roster, &seated, far_future).is_none());

        // Unseating invalidates permanent grant immediately.
        let seated_without_claude = vec![seat("codex"), seat("copilot")];
        assert!(
            authorize_event(&direct, &fold, &roster, &seated_without_claude, far_future).is_none()
        );

        // Revocation invalidates permanent grant immediately.
        let e_rev = revoke_event(
            3,
            "senate",
            "senator::alice",
            e_grant.id.clone(),
            Some("done"),
            far_future,
        );
        fold.observe(&e_rev);
        assert_eq!(
            fold.get(&e_grant.id).unwrap().status(far_future),
            SeatGrantStatus::Revoked
        );
        assert!(authorize_event(&direct, &fold, &roster, &seated, far_future).is_none());
    }
}
