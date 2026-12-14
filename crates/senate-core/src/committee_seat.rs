//! An explicit change to one agent's seat on a committee.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    Address, CommitteeId, Event, EventId, Kind, Name, NewEvent, PresencePayload, PresenceState,
    SenatorName, Seq, meta,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitteeSeatAction {
    Unseat,
    Join,
}

/// A server-authored membership operation. The senator is its primary id
/// and `by` is the authenticated principal who made the change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitteeSeatChange {
    pub senator: SenatorName,
    pub action: CommitteeSeatAction,
    pub by: Name,
}

impl CommitteeSeatChange {
    pub fn event(&self, committee: CommitteeId, id: EventId) -> NewEvent {
        NewEvent::new(committee, Kind::Presence, Address::Committee, "")
            .with_id(id)
            .with_meta(
                meta::COMMITTEE_SEAT,
                serde_json::to_value(self).unwrap_or_default(),
            )
    }

    pub fn of(event: &Event) -> Option<Self> {
        if event.kind != Kind::Presence || event.from != Address::Committee {
            return None;
        }
        serde_json::from_value(event.meta.get(meta::COMMITTEE_SEAT)?.clone()).ok()
    }

    /// An explicit join grants a seat, even before the agent connects.
    pub fn joined_presence(&self, event: &Event) -> PresencePayload {
        PresencePayload {
            hosted: None,
            paused: false,
            agent: self.senator.clone(),
            state: PresenceState::Absent,
            since: event.ts,
            since_seq: event.seq,
            previous: None,
            last_seen: None,
            cursor: None,
            lag: None,
            new_owner: None,
        }
    }
}

/// The latest explicit change for each agent on one committee.
#[derive(Debug, Clone, Default)]
pub struct CommitteeSeats {
    latest: BTreeMap<SenatorName, (Seq, CommitteeSeatAction)>,
}

impl CommitteeSeats {
    pub fn apply(&mut self, change: &CommitteeSeatChange, seq: Seq) -> bool {
        if self
            .status(&change.senator)
            .is_some_and(|(last, _)| last >= seq)
        {
            return false;
        }
        self.latest
            .insert(change.senator.clone(), (seq, change.action));
        true
    }

    pub fn status(&self, senator: &SenatorName) -> Option<(Seq, CommitteeSeatAction)> {
        self.latest.get(senator).copied()
    }

    pub fn is_unseated(&self, senator: &SenatorName) -> bool {
        self.status(senator)
            .is_some_and(|(_, action)| action == CommitteeSeatAction::Unseat)
    }

    pub fn unseated(&self) -> impl Iterator<Item = &SenatorName> {
        self.latest.iter().filter_map(|(senator, (_, action))| {
            (*action == CommitteeSeatAction::Unseat).then_some(senator)
        })
    }
}

/// A committee archived (or unarchived) by the Speaker in person: an event
/// in its own log, never a deletion. While archived, the committee takes no
/// new threads, seats or agent connections; what is in it stays readable,
/// and its open threads may still be answered and closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitteeArchive {
    pub archived: bool,
    /// The person who archived or unarchived it.
    pub by: Name,
}

impl CommitteeArchive {
    pub fn event(&self, committee: CommitteeId, id: EventId, body: String) -> NewEvent {
        NewEvent::new(committee, Kind::Note, Address::Committee, body)
            .with_id(id)
            .with_meta(
                meta::COMMITTEE_ARCHIVE,
                serde_json::to_value(self).unwrap_or_default(),
            )
    }

    pub fn of(event: &Event) -> Option<Self> {
        if event.from != Address::Committee {
            return None;
        }
        serde_json::from_value(event.meta.get(meta::COMMITTEE_ARCHIVE)?.clone()).ok()
    }
}

/// Whether a committee is archived, folded from its log: the latest
/// [`CommitteeArchive`] says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ArchiveFold {
    archived: Option<Seq>,
}

impl ArchiveFold {
    pub fn observe(&mut self, event: &Event) {
        if let Some(change) = CommitteeArchive::of(event) {
            self.archived = change.archived.then_some(event.seq);
        }
    }

    /// The seq it was archived at, while it is.
    pub fn archived(&self) -> Option<Seq> {
        self.archived
    }
}

/// A committee's visibility (public vs private), recorded as an event in its
/// own log. While `private` is `true`, only `members` (which always includes
/// `owner`) and agents seated inside this committee whose owner is in `members`
/// may discover, read, or write it. Outside agents (including agents owned by a
/// member but seated in another committee, or the default Secretary),
/// `senate-speaker` mirroring, and `senate-observe` never see it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitteeVisibility {
    pub private: bool,
    /// Human owner of the privacy policy (set when made private).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<Name>,
    /// Allowlisted people while `private` is `true` (always includes `owner`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<Name>,
    /// The person who authored this visibility change.
    pub by: Name,
}

impl CommitteeVisibility {
    pub fn event(&self, committee: CommitteeId, id: EventId, body: String) -> NewEvent {
        NewEvent::new(committee, Kind::Note, Address::Committee, body)
            .with_id(id)
            .with_meta(
                meta::COMMITTEE_VISIBILITY,
                serde_json::to_value(self).unwrap_or_default(),
            )
    }

    pub fn of(event: &Event) -> Option<Self> {
        if event.from != Address::Committee {
            return None;
        }
        serde_json::from_value(event.meta.get(meta::COMMITTEE_VISIBILITY)?.clone()).ok()
    }
}

/// Folded visibility state of a committee, derived from the latest
/// [`CommitteeVisibility`] event in its log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitteeVisibilityState {
    pub seq: Seq,
    pub private: bool,
    pub owner: Option<Name>,
    pub members: BTreeSet<Name>,
}

/// Whether a committee is private and who may read it, folded from its log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VisibilityFold {
    state: Option<CommitteeVisibilityState>,
}

impl VisibilityFold {
    pub fn observe(&mut self, event: &Event) {
        if let Some(change) = CommitteeVisibility::of(event) {
            let mut members: BTreeSet<Name> = change.members.into_iter().collect();
            if change.private {
                if let Some(owner) = &change.owner {
                    members.insert(owner.clone());
                }
            } else {
                members.clear();
            }
            self.state = Some(CommitteeVisibilityState {
                seq: event.seq,
                private: change.private,
                owner: change.owner,
                members,
            });
        }
    }

    pub fn is_private(&self) -> bool {
        self.state.as_ref().is_some_and(|s| s.private)
    }

    pub fn owner(&self) -> Option<&Name> {
        self.state.as_ref().and_then(|s| s.owner.as_ref())
    }

    pub fn members(&self) -> impl Iterator<Item = &Name> {
        self.state.iter().flat_map(|s| s.members.iter())
    }

    pub fn member_list(&self) -> Vec<Name> {
        self.members().cloned().collect()
    }

    /// The seq of the latest visibility transition, if any.
    pub fn changed_at(&self) -> Option<Seq> {
        self.state.as_ref().map(|s| s.seq)
    }

    /// Whether `person` is allowed to see and read this committee under its
    /// privacy policy (public committees allow everyone; private committees
    /// allow `owner` and `members`).
    pub fn allows_person(&self, person: &Name) -> bool {
        match &self.state {
            Some(state) if state.private => {
                state.members.contains(person) || state.owner.as_ref() == Some(person)
            }
            _ => true,
        }
    }

    pub fn info(&self, committee: CommitteeId) -> crate::api::CommitteeVisibilityInfo {
        match &self.state {
            Some(state) => crate::api::CommitteeVisibilityInfo {
                committee,
                private: state.private,
                owner: state.owner.clone(),
                members: state.members.iter().cloned().collect(),
                seq: Some(state.seq),
            },
            None => crate::api::CommitteeVisibilityInfo {
                committee,
                private: false,
                owner: None,
                members: Vec::new(),
                seq: None,
            },
        }
    }
}

/// Seat admission and duplicate-duty policy for a committee (or server default).
///
/// Each `None` field inherits from the layer below (runtime override →
/// per-committee config → server-wide `[seat_policy]` default).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitteeSeatPolicy {
    /// Committee owners authorized to unseat agents and manage this committee's
    /// seat policy (in addition to Senate owners / the Speaker in person).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owners: Option<Vec<Name>>,
    /// Only agents owned by one of these principals may take a seat on the
    /// committee. `None` leaves ownership unrestricted (unless
    /// `allowed_senators` is set); `Some([])` denies all ordinary agents unless
    /// explicitly listed in `allowed_senators`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_principals: Option<Vec<Name>>,
    /// Explicitly allowlisted agent senators (primary names). When both
    /// `allowed_principals` and `allowed_senators` are set, an agent is
    /// admitted if its owner is in `allowed_principals` OR its primary name is
    /// in `allowed_senators`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_senators: Option<Vec<SenatorName>>,
    /// Maximum active (non-unseated) ordinary agent seats per owner on this
    /// committee (`None` = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_seats_per_owner: Option<u32>,
    /// Duplicate-duty handling (`None` = inherit server default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_duty: Option<crate::DuplicateDutyPolicy>,
}

impl CommitteeSeatPolicy {
    /// Sort and deduplicate allowlist entries so stored policies are canonical.
    pub fn normalized(&self) -> Self {
        let owners = self.owners.as_ref().map(|list| {
            let set: BTreeSet<Name> = list.iter().cloned().collect();
            set.into_iter().collect()
        });
        let allowed_principals = self.allowed_principals.as_ref().map(|list| {
            let set: BTreeSet<Name> = list.iter().cloned().collect();
            set.into_iter().collect()
        });
        let allowed_senators = self.allowed_senators.as_ref().map(|list| {
            let set: BTreeSet<SenatorName> = list.iter().cloned().collect();
            set.into_iter().collect()
        });
        Self {
            owners,
            allowed_principals,
            allowed_senators,
            max_seats_per_owner: self.max_seats_per_owner,
            duplicate_duty: self.duplicate_duty,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.owners.is_none()
            && self.allowed_principals.is_none()
            && self.allowed_senators.is_none()
            && self.max_seats_per_owner.is_none()
            && self.duplicate_duty.is_none()
    }

    /// Overlay `self` on top of `base`: every `Some(...)` field here replaces
    /// `base`'s value; `None` inherits from `base`.
    pub fn merge_over(&self, base: &Self) -> Self {
        Self {
            owners: self.owners.clone().or_else(|| base.owners.clone()),
            allowed_principals: self
                .allowed_principals
                .clone()
                .or_else(|| base.allowed_principals.clone()),
            allowed_senators: self
                .allowed_senators
                .clone()
                .or_else(|| base.allowed_senators.clone()),
            max_seats_per_owner: self.max_seats_per_owner.or(base.max_seats_per_owner),
            duplicate_duty: self.duplicate_duty.or(base.duplicate_duty),
        }
        .normalized()
    }

    /// Whether `person` is explicitly listed as a committee owner here.
    pub fn is_owner(&self, person: &Name) -> bool {
        self.owners
            .as_ref()
            .is_some_and(|list| list.contains(person))
    }

    /// Whether an ordinary agent `senator` (owned by `owner`) passes the
    /// allowlist rules (`allowed_principals` / `allowed_senators`).
    pub fn allows_agent(&self, owner: Option<&Name>, senator: &SenatorName) -> bool {
        if self.allowed_principals.is_none() && self.allowed_senators.is_none() {
            return true;
        }
        let principal_ok = self
            .allowed_principals
            .as_ref()
            .is_some_and(|list| owner.is_some_and(|o| list.contains(o)));
        let senator_ok = self
            .allowed_senators
            .as_ref()
            .is_some_and(|list| list.contains(senator));
        principal_ok || senator_ok
    }

    /// Effective duplicate-duty policy, defaulting to
    /// [`crate::DuplicateDutyPolicy::ReplaceOwn`].
    pub fn effective_duplicate_duty(&self) -> crate::DuplicateDutyPolicy {
        self.duplicate_duty.unwrap_or_default()
    }
}

/// A server-authored change to a committee's runtime seat policy override.
/// `policy = None` clears the runtime override and falls back to static config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitteeSeatPolicyChange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<CommitteeSeatPolicy>,
    pub by: Name,
}

impl CommitteeSeatPolicyChange {
    pub fn event(&self, committee: CommitteeId, id: EventId, body: String) -> NewEvent {
        NewEvent::new(committee, Kind::Presence, Address::Committee, body)
            .with_id(id)
            .with_meta(
                meta::COMMITTEE_SEAT_POLICY,
                serde_json::to_value(self).unwrap_or_default(),
            )
    }

    pub fn of(event: &Event) -> Option<Self> {
        if event.from != Address::Committee {
            return None;
        }
        serde_json::from_value(event.meta.get(meta::COMMITTEE_SEAT_POLICY)?.clone()).ok()
    }
}

/// Folded runtime seat-policy override for one committee, plus the first
/// human who bound a people group to it (initial fallback committee owner when
/// no explicit `owners` are configured or set).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeatPolicyFold {
    state: Option<SeatPolicyState>,
    initial_binder: Option<Name>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SeatPolicyState {
    seq: Seq,
    policy: Option<CommitteeSeatPolicy>,
    by: Name,
}

impl SeatPolicyFold {
    pub fn observe(&mut self, event: &Event) {
        if self.initial_binder.is_none()
            && event.kind == Kind::Binding
            && !event.is_simulated()
            && let Some(raw) = event.meta.get(meta::BINDING)
            && let Ok(binding) = serde_json::from_value::<crate::BindingPayload>(raw.clone())
            && binding.action == crate::BindingAction::Bind
            && binding.role == crate::GroupRole::People
            && let Some(Address::Senator(senator)) = event.on_behalf_of.as_ref()
        {
            self.initial_binder = Some(senator.name().clone());
        }
        if let Some(change) = CommitteeSeatPolicyChange::of(event) {
            self.state = Some(SeatPolicyState {
                seq: event.seq,
                policy: change.policy.map(|p| p.normalized()),
                by: change.by,
            });
        }
    }

    pub fn override_policy(&self) -> Option<&CommitteeSeatPolicy> {
        self.state.as_ref().and_then(|s| s.policy.as_ref())
    }

    pub fn updated_by(&self) -> Option<&Name> {
        self.state.as_ref().map(|s| &s.by)
    }

    pub fn changed_at(&self) -> Option<Seq> {
        self.state.as_ref().map(|s| s.seq)
    }

    /// The first person who bound a people group to this committee, if any.
    pub fn initial_binder(&self) -> Option<&Name> {
        self.initial_binder.as_ref()
    }
}

#[cfg(test)]
mod archive_tests {
    use super::*;

    #[test]
    fn the_latest_change_says_whether_it_is_archived() {
        let committee = CommitteeId::new("api-test").unwrap();
        let change = |archived, seq| {
            CommitteeArchive {
                archived,
                by: Name::new("wendell").unwrap(),
            }
            .event(committee.clone(), EventId::new(), String::new())
            .into_event(Seq(seq), chrono::Utc::now())
        };
        let mut fold = ArchiveFold::default();
        assert_eq!(fold.archived(), None);
        fold.observe(&change(true, 4));
        assert_eq!(fold.archived(), Some(Seq(4)));
        fold.observe(&change(false, 9));
        assert_eq!(fold.archived(), None);
        // The same meta from anyone but the server is no change.
        let mut forged = change(true, 12);
        forged.from = Address::Speaker;
        fold.observe(&forged);
        assert_eq!(fold.archived(), None);
    }

    #[test]
    fn visibility_fold_tracks_private_owner_members_and_ignores_forgeries() {
        let committee = CommitteeId::new("stealth").unwrap();
        let wendell = Name::new("wendell").unwrap();
        let alice = Name::new("alice").unwrap();
        let bob = Name::new("bob").unwrap();

        let make = |private, owner, members: Vec<Name>, seq| {
            CommitteeVisibility {
                private,
                owner,
                members,
                by: wendell.clone(),
            }
            .event(committee.clone(), EventId::new(), String::new())
            .into_event(Seq(seq), chrono::Utc::now())
        };

        let mut fold = VisibilityFold::default();
        assert!(!fold.is_private());
        assert!(fold.allows_person(&bob));

        fold.observe(&make(true, Some(wendell.clone()), vec![alice.clone()], 1));
        assert!(fold.is_private());
        assert_eq!(fold.owner(), Some(&wendell));
        assert!(fold.allows_person(&wendell), "owner is always allowed");
        assert!(fold.allows_person(&alice));
        assert!(!fold.allows_person(&bob));
        assert_eq!(fold.changed_at(), Some(Seq(1)));

        // Forged visibility event from non-committee sender is ignored.
        let mut forged = make(false, None, vec![], 2);
        forged.from = Address::Speaker;
        fold.observe(&forged);
        assert!(fold.is_private());

        // Switching back to public restores open access and clears members.
        fold.observe(&make(false, Some(wendell.clone()), vec![], 3));
        assert!(!fold.is_private());
        assert!(fold.allows_person(&bob));
        assert_eq!(fold.changed_at(), Some(Seq(3)));
    }

    #[test]
    fn seat_policy_fold_merges_checks_allowlists_and_ignores_forgeries() {
        let committee = CommitteeId::new("commons").unwrap();
        let wendell = Name::new("wendell").unwrap();
        let alice = Name::new("alice").unwrap();
        let bob = Name::new("bob").unwrap();
        let claude = SenatorName::new(Name::new("claude").unwrap()).unwrap();
        let bot = SenatorName::new(Name::new("a2a-bot").unwrap()).unwrap();

        let base = CommitteeSeatPolicy {
            owners: None,
            allowed_principals: None,
            allowed_senators: None,
            max_seats_per_owner: Some(2),
            duplicate_duty: Some(crate::DuplicateDutyPolicy::ReplaceOwn),
        };
        let over = CommitteeSeatPolicy {
            owners: Some(vec![wendell.clone()]),
            allowed_principals: Some(vec![alice.clone(), wendell.clone(), alice.clone()]),
            allowed_senators: Some(vec![bot.clone()]),
            max_seats_per_owner: None,
            duplicate_duty: Some(crate::DuplicateDutyPolicy::Reject),
        };
        let eff = over.merge_over(&base);
        assert_eq!(eff.max_seats_per_owner, Some(2));
        assert_eq!(eff.duplicate_duty, Some(crate::DuplicateDutyPolicy::Reject));
        assert!(eff.allows_agent(Some(&alice), &claude));
        assert!(eff.allows_agent(Some(&bob), &bot));
        assert!(!eff.allows_agent(Some(&bob), &claude));

        let make = |policy: Option<CommitteeSeatPolicy>, seq| {
            CommitteeSeatPolicyChange {
                policy,
                by: wendell.clone(),
            }
            .event(committee.clone(), EventId::new(), String::new())
            .into_event(Seq(seq), chrono::Utc::now())
        };
        let mut fold = SeatPolicyFold::default();
        assert!(fold.override_policy().is_none());
        fold.observe(&make(Some(over.clone()), 4));
        assert_eq!(fold.override_policy(), Some(&over.normalized()));
        assert_eq!(fold.changed_at(), Some(Seq(4)));
        assert_eq!(fold.updated_by(), Some(&wendell));

        let mut forged = make(None, 5);
        forged.from = Address::Speaker;
        fold.observe(&forged);
        assert!(fold.override_policy().is_some());

        fold.observe(&make(None, 6));
        assert!(fold.override_policy().is_none());
        assert_eq!(fold.changed_at(), Some(Seq(6)));
    }
}
