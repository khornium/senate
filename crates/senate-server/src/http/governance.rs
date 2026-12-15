//! Proposals and agendas over HTTP (see `senate_core::api::governance`).

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use senate_core::api::{
    AgendasPage, ProposalDetail, ProposalStateFilter, ProposalsPage, ProposalsQuery,
    PutAgendaRequest, ResolveProposalRequest, ResolveProposalResponse,
};
use senate_core::{
    Address, AgendaRecord, AgendaSpec, CommitteeId, Kind, Name, NewEvent, ProposalState, Seq, meta,
};

use crate::hub::ResolveError;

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

/// Approve or reject one revision, as the person calling: the same
/// resolution as every other surface ([`ServerHub::resolve_governance`]),
/// its refusals answered 400, 403, 404 or 409.
///
/// [`ServerHub::resolve_governance`]: crate::hub::ServerHub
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
    let (resolved, enacted) = state
        .hub
        .resolve_governance(&person.0, &committee, root, request, chrono::Utc::now())
        .await?;
    if enacted {
        state.orders.wake();
    }
    Ok(Json(resolved))
}

impl From<ResolveError> for ApiFailure {
    fn from(error: ResolveError) -> Self {
        match error {
            ResolveError::BadRequest(message) => Self::bad_request(message),
            ResolveError::Forbidden(message) => Self::forbidden(message),
            ResolveError::NotFound(message) => Self::not_found(message),
            ResolveError::Conflict(message) => Self::conflict(message),
            ResolveError::Hub(error) => error.into(),
        }
    }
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
