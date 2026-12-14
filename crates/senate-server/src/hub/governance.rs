//! What the governance endpoints and the order engine read and write
//! through the hub: the committee's [`GovernanceFold`] and who may enact
//! what.

use senate_core::api::OFFICE_COMMITTEE;
use senate_core::{
    Appended, CommitteeId, GovernanceFold, HubError, Name, NewEvent, ProposalEffect,
};

use super::ServerHub;

impl ServerHub {
    /// Read the committee's proposals, agendas and standing orders, folded
    /// up to its head.
    pub(crate) async fn with_governance<R>(
        &self,
        committee: &CommitteeId,
        read: impl FnOnce(&GovernanceFold) -> R,
    ) -> Result<R, HubError> {
        let cached = self.folded(&self.governance, committee).await?;
        Ok(read(&cached.fold))
    }

    /// Commit an event the server itself writes (a resolution, an agenda,
    /// an order's run): straight to the committee's writer, past the rules
    /// that keep these keys from everyone else.
    pub(crate) async fn commit_server(&self, event: NewEvent) -> Result<Appended, HubError> {
        self.commit(event).await
    }

    /// Whether `person` is a person who owns this Senate: a configured
    /// owner, or the Speaker in person.
    pub(crate) fn may_govern_senate(&self, person: &Name) -> bool {
        let roster = self.seats.snapshot();
        if !roster.principal(person).is_some_and(|p| p.kind.is_person()) {
            return false;
        }
        self.owners.contains(person)
            || roster.office().is_some_and(|office| {
                office.kind == senate_core::SenatorKind::Person
                    && office.speaker.name().name() == person
            })
    }

    /// Whether `person` may set agendas and standing orders on
    /// `committee`: on `office`, a Senate owner alone; elsewhere, whoever
    /// governs the committee.
    pub(crate) async fn may_enact_rules(
        &self,
        person: &Name,
        committee: &CommitteeId,
    ) -> Result<bool, HubError> {
        if committee.as_str() == OFFICE_COMMITTEE {
            return Ok(self.may_govern_senate(person));
        }
        self.may_govern_committee(person, committee).await
    }

    /// Whether `person` (a person, checked by the caller) may approve or
    /// reject a proposal with `effect`: a decision is any person's who may
    /// write to the committee; an agenda or a standing order is
    /// [`ServerHub::may_enact_rules`].
    pub(crate) async fn may_resolve(
        &self,
        person: &Name,
        committee: &CommitteeId,
        effect: &ProposalEffect,
    ) -> Result<bool, HubError> {
        match effect {
            ProposalEffect::Decision => self.can_access_committee(person, committee, None).await,
            ProposalEffect::Agenda { .. } | ProposalEffect::StandingOrder { .. } => {
                self.may_enact_rules(person, committee).await
            }
        }
    }
}
