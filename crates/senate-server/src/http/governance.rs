//! Proposals and agendas over HTTP (see `senate_core::api::governance`).

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use senate_core::api::{
    AgendasPage, ProposalAction, ProposalDetail, ProposalStateFilter, ProposalsPage,
    ProposalsQuery, PutAgendaRequest, ResolveProposalRequest, ResolveProposalResponse,
};
use senate_core::proposal::MAX_REJECTION_REASON_CHARS;
use senate_core::{
    Address, AgendaRecord, AgendaSpec, CommitteeId, Kind, Name, NewEvent, ProposalEffect,
    ProposalState, ProposalVote, Seq, StandingOrderRecord, meta,
};
use serde_json::json;

use super::{ApiFailure, AppState, CallerCommittee, Person, committee_id, json_body, query};

/// A principal of kind person: never a team, a service, an agent or a
/// guest.
pub(super) fn require_person(state: &AppState, person: &Person) -> Result<(), ApiFailure> {
    if state
        .hub
        .roster_now()
        .principal(&person.0)
        .is_some_and(|p| p.kind.is_person())
    {
        return Ok(());
    }
    Err(ApiFailure::forbidden(format!(
        "{} is not a person: only a person does this",
        person.0
    )))
}

fn seq_path(raw: &str) -> Result<Seq, ApiFailure> {
    raw.parse::<u64>()
        .map(Seq)
        .map_err(|_| ApiFailure::bad_request(format!("{raw:?} is not a seq")))
}

fn name_path(raw: &str) -> Result<Name, ApiFailure> {
    Name::new(raw).map_err(|e| ApiFailure::bad_request(e.to_string()))
}

async fn detail(
    state: &AppState,
    committee: &CommitteeId,
    root: Seq,
) -> Result<ProposalDetail, ApiFailure> {
    state
        .hub
        .with_governance(committee, |g| g.proposals().get(root).cloned())
        .await?
        .ok_or_else(|| ApiFailure::not_found(format!("no proposal at seq {root} on {committee}")))
}

pub(super) async fn list(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<ProposalsQuery>, QueryRejection>,
) -> Result<Json<ProposalsPage>, ApiFailure> {
    let Path(raw) = path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    let committee = committee_id(&raw)?;
    let params = query(params)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let (head, proposals) = state
        .hub
        .with_governance(&committee, |g| {
            let proposals = g
                .proposals()
                .all()
                .rev()
                .filter(|p| match params.state {
                    ProposalStateFilter::All => true,
                    ProposalStateFilter::Open => p.state == ProposalState::Open,
                    ProposalStateFilter::Approved => p.state == ProposalState::Approved,
                    ProposalStateFilter::Rejected => p.state == ProposalState::Rejected,
                })
                .map(|p| p.summary())
                .collect();
            (g.head(), proposals)
        })
        .await?;
    Ok(Json(ProposalsPage {
        committee,
        head,
        proposals,
    }))
}

pub(super) async fn get(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<Json<ProposalDetail>, ApiFailure> {
    let Path((raw, root)) = path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    let committee = committee_id(&raw)?;
    let root = seq_path(&root)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    Ok(Json(detail(&state, &committee, root).await?))
}

/// Approve or reject one revision: one event in the proposal's thread,
/// checked and written under the governance gate, its revision checked
/// again by the committee's writer.
pub(super) async fn resolve(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Result<Json<ResolveProposalRequest>, JsonRejection>,
) -> Result<Json<ResolveProposalResponse>, ApiFailure> {
    let Path((raw, root)) = path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    let committee = committee_id(&raw)?;
    let root = seq_path(&root)?;
    let request = json_body(body)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    require_person(&state, &person)?;
    if let ProposalAction::Reject {
        reason: Some(reason),
    } = &request.action
    {
        senate_core::governance::check_block("reason", reason, MAX_REJECTION_REASON_CHARS)
            .map_err(ApiFailure::bad_request)?;
    }
    let hub = &state.hub;
    let _gate = hub.governance_gate.lock().await;
    let (proposal, next_rev) = hub
        .with_governance(&committee, |g| {
            g.proposals().get(root).cloned().map(|p| {
                let next = match &p.effect {
                    ProposalEffect::StandingOrder { spec } => g.orders().next_revision(&spec.name),
                    _ => 0,
                };
                (p, next)
            })
        })
        .await?
        .ok_or_else(|| {
            ApiFailure::not_found(format!("no proposal at seq {root} on {committee}"))
        })?;
    if proposal.legacy {
        return Err(ApiFailure::conflict(format!(
            "proposal #{root} is in the older form: the Speaker asks people to confirm it"
        )));
    }
    if proposal.state.is_terminal() {
        return Err(ApiFailure::conflict(format!(
            "proposal #{root} is already {:?}",
            proposal.state
        )));
    }
    if proposal.revision != request.expected_revision {
        return Err(ApiFailure::conflict(format!(
            "proposal #{root} is at revision {}, not {}: read it again",
            proposal.revision, request.expected_revision
        )));
    }
    if !hub
        .may_resolve(&person.0, &committee, &proposal.effect)
        .await?
    {
        return Err(ApiFailure::forbidden(format!(
            "{} may not resolve a {} proposal on {committee}",
            person.0,
            proposal.effect.kind()
        )));
    }
    let by = Address::senior(&person.0);
    let revision = request.expected_revision.clone();
    let mut event = match request.action {
        ProposalAction::Reject { reason } => {
            let mut body = format!("Rejected proposal #{root}: {}", proposal.title);
            if let Some(reason) = &reason {
                body.push_str("\n\n");
                body.push_str(reason.trim());
            }
            NewEvent::new(committee.clone(), Kind::Note, by.clone(), body).with_meta(
                meta::PROPOSAL_VOTE,
                ProposalVote::Rejected {
                    by: person.0.clone(),
                    revision,
                    reason,
                }
                .value(),
            )
        }
        ProposalAction::Approve => {
            let vote = ProposalVote::Approved {
                by: person.0.clone(),
                revision,
            }
            .value();
            match &proposal.effect {
                ProposalEffect::Decision => {
                    let mut event = NewEvent::new(
                        committee.clone(),
                        Kind::Decision,
                        by.clone(),
                        format!("{} (proposal #{root})", proposal.resolution.trim()),
                    )
                    .with_meta(meta::PROPOSAL_VOTE, vote)
                    .with_meta(meta::PROPOSED_BY, json!(proposal.author.to_string()));
                    if let Some(old) = proposal.supersedes {
                        event = event.with_meta(meta::SUPERSEDES, json!(old.0));
                    }
                    event
                }
                ProposalEffect::Agenda { spec } => {
                    let record = AgendaRecord::new(spec.clone(), person.0.clone(), Some(root));
                    NewEvent::new(
                        committee.clone(),
                        Kind::Note,
                        by.clone(),
                        format!("Agenda {}: {} (proposal #{root})", spec.name, spec.title),
                    )
                    .with_meta(meta::AGENDA, record.value())
                    .with_meta(meta::PROPOSAL_VOTE, vote)
                }
                ProposalEffect::StandingOrder { spec } => {
                    let record = StandingOrderRecord {
                        spec: spec.clone(),
                        revision: next_rev,
                        approved_by: person.0.clone(),
                        proposal: root,
                        state_changed_by: None,
                        seq: Seq::ZERO,
                        updated_at: chrono::DateTime::default(),
                    };
                    NewEvent::new(
                        committee.clone(),
                        Kind::Note,
                        by.clone(),
                        format!(
                            "Standing order {} enacted at revision {next_rev}: {} (proposal #{root})",
                            spec.name, spec.title
                        ),
                    )
                    .with_meta(meta::STANDING_ORDER, record.value())
                    .with_meta(meta::PROPOSAL_VOTE, vote)
                }
            }
        }
    };
    event = event.in_thread(root);
    if matches!(proposal.author, Address::Senator(_)) && proposal.author != by {
        event = event.to(proposal.author.clone());
    }
    let appended = hub.commit_server(event).await?;
    drop(_gate);
    if matches!(proposal.effect, ProposalEffect::StandingOrder { .. }) {
        state.orders.wake();
    }
    Ok(Json(ResolveProposalResponse {
        event_seq: appended.event.seq,
        proposal: detail(&state, &committee, root).await?,
    }))
}

pub(super) async fn agendas(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<AgendasPage>, ApiFailure> {
    let Path(raw) = path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    let committee = committee_id(&raw)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let agendas = state
        .hub
        .with_governance(&committee, |g| {
            g.agendas().all().into_iter().cloned().collect()
        })
        .await?;
    Ok(Json(AgendasPage { committee, agendas }))
}

/// Set an agenda directly: a person who governs the committee (on
/// `office`, a Senate owner).
pub(super) async fn put_agenda(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Result<Json<PutAgendaRequest>, JsonRejection>,
) -> Result<Json<AgendaRecord>, ApiFailure> {
    let Path((raw, name)) = path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    let committee = committee_id(&raw)?;
    let name = name_path(&name)?;
    let request = json_body(body)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    require_person(&state, &person)?;
    if !state.hub.may_enact_rules(&person.0, &committee).await? {
        return Err(ApiFailure::forbidden(format!(
            "{} may not set agendas on {committee}",
            person.0
        )));
    }
    let spec = AgendaSpec {
        name: name.clone(),
        title: request.title,
        state: request.state,
        body: request.body,
    };
    spec.validate().map_err(ApiFailure::bad_request)?;
    let record = AgendaRecord::new(spec, person.0.clone(), None);
    let event = NewEvent::new(
        committee.clone(),
        Kind::Note,
        Address::senior(&person.0),
        format!("Agenda {name}: {}", record.title),
    )
    .with_meta(meta::AGENDA, record.value());
    let _gate = state.hub.governance_gate.lock().await;
    let appended = state.hub.commit_server(event).await?;
    AgendaRecord::of(&appended.event)
        .map(Json)
        .ok_or_else(|| ApiFailure::bad_request("the agenda did not read back"))
}
