//! Standing orders over HTTP (see `senate_core::api::governance`): the
//! orders and their runs for people, and the vendor-neutral intake
//! protocol for outside systems, which takes only an `so1.` capability
//! token.

use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use senate_core::api::{
    ClaimOrderRunRequest, ClaimOrderRunResponse, CompleteOrderRunRequest, CompleteOrderRunResponse,
    OrderIntakePayload, OrderStateChange, OrderTokenAdmin, OrderTokenResponse, OrdersPage,
    PendingMattersPage, PutOrderStateRequest, RunOrderRequest, RunOrderResponse, code,
};
use senate_core::standing_order::ORDER_TOKEN_PREFIX;
use senate_core::{
    Address, CommitteeId, EventId, Kind, Name, NewEvent, OrderState, StandingOrderRecord, meta,
};

use super::governance::require_person;
use super::{ApiFailure, AppState, CallerCommittee, Person, bearer_token, committee_id, json_body};
use crate::hub::orders::OrderError;

impl From<OrderError> for ApiFailure {
    fn from(error: OrderError) -> Self {
        match error {
            OrderError::NotFound(m) => Self::not_found(m),
            OrderError::Conflict(m) => Self::conflict(m),
            OrderError::BadRequest(m) => Self::bad_request(m),
            OrderError::Forbidden(m) => Self::forbidden(m),
            OrderError::Unauthorized => Self::new(
                StatusCode::UNAUTHORIZED,
                code::UNAUTHORIZED,
                "missing or unknown order intake token",
            ),
            OrderError::TooMany(m, _) => {
                Self::new(StatusCode::TOO_MANY_REQUESTS, code::RATE_LIMITED, m)
            }
            OrderError::Hub(e) => e.into(),
        }
    }
}

/// An [`OrderError`] as a response, with `Retry-After` on 429.
fn failure(error: OrderError) -> Response {
    let retry = match &error {
        OrderError::TooMany(_, secs) => Some(*secs),
        _ => None,
    };
    let mut response = ApiFailure::from(error).into_response();
    if let Some(secs) = retry
        && let Ok(value) = HeaderValue::from_str(&secs.to_string())
    {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

fn order_path(
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<(CommitteeId, Name), ApiFailure> {
    let Path((committee, name)) = path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    Ok((
        committee_id(&committee)?,
        Name::new(name).map_err(|e| ApiFailure::bad_request(e.to_string()))?,
    ))
}

pub(super) async fn list(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<OrdersPage>, ApiFailure> {
    let Path(raw) = path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    let committee = committee_id(&raw)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    Ok(Json(state.orders.page(&committee).await?))
}

pub(super) async fn run(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Result<Json<RunOrderRequest>, JsonRejection>,
) -> Result<Json<RunOrderResponse>, ApiFailure> {
    let (committee, name) = order_path(path)?;
    let request = json_body(body)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    require_person(&state, &person)?;
    Ok(Json(
        state
            .orders
            .run_now(&committee, &name, &person.0, request.matters)
            .await?,
    ))
}

/// Pause, resume or revoke: a note carrying the order's record with its
/// new state (same revision), by a person who governs the committee.
pub(super) async fn put_state(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Result<Json<PutOrderStateRequest>, JsonRejection>,
) -> Result<Json<StandingOrderRecord>, ApiFailure> {
    let (committee, name) = order_path(path)?;
    let request = json_body(body)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    require_person(&state, &person)?;
    if !state.hub.may_enact_rules(&person.0, &committee).await? {
        return Err(ApiFailure::forbidden(format!(
            "{} may not change standing orders on {committee}",
            person.0
        )));
    }
    let _gate = state.hub.governance_gate.lock().await;
    let current = state
        .hub
        .with_governance(&committee, |g| g.orders().get(&name).cloned())
        .await?
        .ok_or_else(|| ApiFailure::not_found(format!("no standing order {name} on {committee}")))?;
    let next = match (current.spec.state, request.change) {
        (OrderState::Revoked, _) => {
            return Err(ApiFailure::conflict(format!(
                "standing order {name} is revoked; a new proposal enacts it again"
            )));
        }
        (_, OrderStateChange::Pause) => OrderState::Paused,
        (_, OrderStateChange::Resume) => OrderState::Active,
        (_, OrderStateChange::Revoke) => OrderState::Revoked,
    };
    if next == current.spec.state {
        return Ok(Json(current));
    }
    let mut record = current.clone();
    record.spec.state = next;
    record.state_changed_by = Some(person.0.clone());
    let event = NewEvent::new(
        committee.clone(),
        Kind::Note,
        Address::senior(&person.0),
        format!("Standing order {name}: {next:?}"),
    )
    .in_thread(current.proposal)
    .with_meta(meta::STANDING_ORDER, record.value());
    let appended = state.hub.commit_server(event).await?;
    drop(_gate);
    state.orders.wake();
    StandingOrderRecord::of(&appended.event)
        .map(Json)
        .ok_or_else(|| ApiFailure::bad_request("the order did not read back"))
}

pub(super) async fn matters(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<Json<PendingMattersPage>, ApiFailure> {
    let (committee, name) = order_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    Ok(Json(state.orders.matters(&committee, &name).await?))
}

pub(super) async fn dismiss(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String, String)>, PathRejection>,
) -> Result<StatusCode, ApiFailure> {
    let Path((committee, name, matter)) =
        path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    let committee = committee_id(&committee)?;
    let name = Name::new(name).map_err(|e| ApiFailure::bad_request(e.to_string()))?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    require_person(&state, &person)?;
    state.orders.dismiss(&committee, &name, &matter).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn tokens(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Result<Json<OrderTokenAdmin>, JsonRejection>,
) -> Result<Json<OrderTokenResponse>, ApiFailure> {
    let (committee, name) = order_path(path)?;
    let admin = json_body(body)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    require_person(&state, &person)?;
    if !state.hub.may_enact_rules(&person.0, &committee).await? {
        return Err(ApiFailure::forbidden(format!(
            "{} may not manage intake tokens on {committee}",
            person.0
        )));
    }
    Ok(Json(
        state
            .orders
            .tokens(&committee, &name, &person.0, admin)
            .await?,
    ))
}

/// An outside system's delivery. Only an `so1.` token is taken here; a
/// person's token is not.
pub(super) async fn intake(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Result<Json<OrderIntakePayload>, JsonRejection>,
) -> Response {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_token)
        .filter(|token| token.starts_with(ORDER_TOKEN_PREFIX));
    let Some(token) = token else {
        return failure(OrderError::Unauthorized);
    };
    let (committee, name) = match order_path(path) {
        Ok(found) => found,
        Err(_) => return failure(OrderError::Unauthorized),
    };
    let payload = match json_body(body) {
        Ok(payload) => payload,
        Err(error) => return error.into_response(),
    };
    match state.orders.intake(token, &committee, &name, payload).await {
        Ok((created, receipt)) => {
            let status = if created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            (status, Json(receipt)).into_response()
        }
        Err(error) => failure(error),
    }
}

/// A machine claims the next worktree run meant for it, on a committee its
/// person may access.
pub(super) async fn claim(
    State(state): State<AppState>,
    person: Person,
    body: Result<Json<ClaimOrderRunRequest>, JsonRejection>,
) -> Result<Json<ClaimOrderRunResponse>, ApiFailure> {
    let request = json_body(body)?;
    let run = state.orders.claim(&request.machine, &person.0).await?;
    Ok(Json(ClaimOrderRunResponse { run }))
}

pub(super) async fn complete(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String, String)>, PathRejection>,
    body: Result<Json<CompleteOrderRunRequest>, JsonRejection>,
) -> Result<Json<CompleteOrderRunResponse>, ApiFailure> {
    let Path((committee, name, run_id)) =
        path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    let committee = committee_id(&committee)?;
    let name = Name::new(name).map_err(|e| ApiFailure::bad_request(e.to_string()))?;
    let run_id: EventId = run_id
        .parse()
        .map_err(|_| ApiFailure::bad_request("run_id is not an event id"))?;
    let request = json_body(body)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let may_override = state
        .hub
        .may_govern_committee(&person.0, &committee)
        .await?;
    Ok(Json(
        state
            .orders
            .complete(&committee, &name, &run_id, &person.0, may_override, request)
            .await?,
    ))
}
