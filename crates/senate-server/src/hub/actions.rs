//! Action proposals on the server ([`senate_core::action`]): who an action
//! may go to, the recovery sweep that writes a dispatch a crash left out,
//! and the outcome memory a verified terminal receipt leaves behind.

use chrono::{DateTime, Utc};
use senate_core::action::{ActionDispatchPayload, ActionSpec, outcome_memory_id, outcome_point};
use senate_core::{
    Address, CommitteeId, Hub as _, HubError, Kind, MemoryPayload, NewEvent, ProposalState,
    ProposalVote, SenatorName, meta,
};

use super::ServerHub;

/// Why a resolution was refused, by the HTTP status it answers with.
#[derive(Debug)]
pub(crate) enum ResolveError {
    /// 400: the request itself is malformed.
    BadRequest(String),
    /// 403: the caller may not resolve this proposal.
    Forbidden(String),
    /// 404: no such proposal.
    NotFound(String),
    /// 409: the proposal is not (or no longer) in a state to be resolved
    /// so: resolved already, another revision, legacy, an action whose
    /// seat is gone, that expired, or whose commit is not attested.
    Conflict(String),
    Hub(HubError),
}

impl From<HubError> for ResolveError {
    fn from(error: HubError) -> Self {
        Self::Hub(error)
    }
}

impl From<ResolveError> for HubError {
    fn from(error: ResolveError) -> Self {
        match error {
            ResolveError::BadRequest(message)
            | ResolveError::Forbidden(message)
            | ResolveError::Conflict(message) => HubError::Rejected(message),
            ResolveError::NotFound(message) => HubError::NotFound(message),
            ResolveError::Hub(error) => error,
        }
    }
}

/// What one [`ServerHub::sweep_actions`] wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActionSweep {
    /// Dispatches written for approved proposals that had none.
    pub dispatched: usize,
    /// Outcome memory points written.
    pub remembered: usize,
}

impl ServerHub {
    /// Why `seat` cannot take an action on `committee` now: a person, the
    /// built-in Speaker, an alias or unknown name, or an agent not seated
    /// there (gone: an action never moves to a replacement seat). `None`
    /// when it is a seated primary agent on the committee.
    pub(crate) async fn action_seat_refusal(
        &self,
        committee: &CommitteeId,
        seat: &SenatorName,
    ) -> Result<Option<String>, HubError> {
        let roster = self.roster_now();
        let at = Address::senator(seat);
        if roster.is_person(seat) {
            return Ok(Some(format!(
                "seat [{at}] is a person: an action goes to an agent's seat"
            )));
        }
        if roster.built_in() == Some(seat) {
            return Ok(Some(format!(
                "seat [{at}] is the built-in Speaker, not an agent's seat"
            )));
        }
        if !roster.is_agent(seat) {
            return Ok(Some(format!(
                "seat [{at}] is not a seated agent's primary name (an alias, a departed seat or an unknown name)"
            )));
        }
        if !self.committee_agents(committee).await?.contains(seat) {
            return Ok(Some(format!(
                "seat [{at}] is not seated on {committee}: an action never moves to another seat; propose it again for the seat there now"
            )));
        }
        Ok(None)
    }

    /// Why the action `spec` cannot be opened, revised, approved or
    /// dispatched on `committee` at `now`: it expired, or its seat
    /// ([`Self::action_seat_refusal`]).
    pub(crate) async fn action_refusal(
        &self,
        committee: &CommitteeId,
        spec: &ActionSpec,
        now: DateTime<Utc>,
    ) -> Result<Option<String>, HubError> {
        if let Some(at) = spec.expires_at.filter(|_| spec.expired(now)) {
            return Ok(Some(format!("the action expired at {}", at.to_rfc3339())));
        }
        self.action_seat_refusal(committee, &spec.seat).await
    }

    /// The recovery sweep of one committee, at startup and on the order
    /// engine's tick: an approved, unexpired action proposal whose derived
    /// dispatch is not in the log gets it (when its seat is still seated),
    /// and a dispatch with a verified terminal receipt gets its outcome
    /// point. Both are written with derived ids, so a racing writer or a
    /// second sweep stores nothing new.
    pub async fn sweep_actions(
        &self,
        committee: &CommitteeId,
        now: DateTime<Utc>,
    ) -> Result<ActionSweep, HubError> {
        let mut sweep = ActionSweep::default();
        {
            let _gate = self.governance_gate.lock().await;
            let missing = self
                .with_governance(committee, |g| {
                    g.proposals()
                        .all()
                        .filter(|p| p.state == ProposalState::Approved)
                        .filter_map(|p| {
                            let Some(ProposalVote::Approved { by, .. }) = &p.vote else {
                                return None;
                            };
                            ActionDispatchPayload::for_proposal(p, by.clone())
                        })
                        .filter(|d| {
                            !d.spec.expired(now) && g.actions().dispatch_seq(&d.id()).is_none()
                        })
                        .collect::<Vec<_>>()
                })
                .await?;
            for dispatch in missing {
                if let Some(why) = self
                    .action_seat_refusal(committee, &dispatch.spec.seat)
                    .await?
                {
                    tracing::warn!(%committee, proposal = %dispatch.proposal, %why, "approved action not dispatched");
                    continue;
                }
                let appended = self
                    .commit_server(dispatch.event(committee.clone()))
                    .await?;
                if !appended.duplicate {
                    tracing::info!(%committee, proposal = %dispatch.proposal, seq = %appended.event.seq, "recovered an action dispatch");
                    sweep.dispatched += 1;
                }
            }
        }
        sweep.remembered = self.remember_action_outcomes(committee).await?;
        Ok(sweep)
    }

    /// Write the outcome point of every action dispatch on `committee`
    /// that has a verified terminal receipt and no point yet: one `note`
    /// from the Speaker's office, its id derived from the dispatch, citing
    /// the proposal, the dispatch and the receipt. The number written.
    pub(crate) async fn remember_action_outcomes(
        &self,
        committee: &CommitteeId,
    ) -> Result<usize, HubError> {
        let points = self
            .with_governance(committee, |g| {
                let actions = g.actions();
                actions
                    .dispatches()
                    .filter_map(|root| {
                        let id = outcome_memory_id(&root.id);
                        if actions.has_point(&id) {
                            return None;
                        }
                        let (receipt_seq, receipt) = actions.terminal(root.seq)?;
                        let payload = ActionDispatchPayload::of(root)?;
                        let proposal = g.proposals().get(payload.proposal)?;
                        let dispatch = ActionDispatchPayload::counts_for(root, proposal)?;
                        let memory = MemoryPayload::Point {
                            refs: vec![dispatch.proposal, root.seq, *receipt_seq],
                            supersedes: Vec::new(),
                            digest: None,
                        };
                        Some(
                            NewEvent::new(
                                committee.clone(),
                                Kind::Note,
                                Address::Speaker,
                                outcome_point(&dispatch, receipt),
                            )
                            .with_id(id)
                            .with_meta(meta::MEMORY, memory.to_value()),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .await?;
        let mut written = 0;
        for point in points {
            if !self.commit_server(point).await?.duplicate {
                written += 1;
            }
        }
        Ok(written)
    }
}
