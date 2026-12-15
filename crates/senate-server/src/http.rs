//! The HTTP/SSE API, exactly as `senate_core::api` documents it.

mod chair_discussion;
mod chat_sim;
mod committee_seat;
mod compression;
mod conference;
mod discovery;
mod error;
mod governance;
mod joint;
mod orders;
mod roles;
mod seat_duty;
mod secretary_work;
mod sse;
mod thread_ops;
mod triggers;
pub(crate) mod worker;

use std::sync::Arc;
use std::time::Duration;

use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::map_response_with_state;
use axum::response::{IntoResponse, Response, Sse};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use senate_core::alias::CommitteeAliases;
use senate_core::api::{
    AppendResponse, CheckpointQuery, Cursor, CursorQuery, DEFAULT_PAGE, DEFAULT_SEARCH,
    EPOCH_HEADER, EventsPage, EventsQuery, Heartbeat, MAX_PAGE, MAX_SEARCH, Me, MemoryQuery,
    MemoryResults, PresencePage, ResolveQuery, Resolved, SearchQuery, SearchResults, StreamQuery,
    ThreadsPage, ThreadsQuery,
};
use senate_core::{
    Address, Brief, CheckpointPayload, CheckpointRecord, CommitteeId, DutyPayload, Hub, Kind,
    MemoryPayload, Name, NewEvent, Roster, SenatorName, Seq, StatusPayload, StatusState, meta,
};

use crate::auth::{Authenticate, bearer_token};
use crate::hub::ServerHub;
use crate::rules::SPEAKER_KEYS;
pub(crate) use error::ApiFailure;

#[derive(Clone)]
pub(crate) struct AppState {
    pub managed: senate_core::managed::Health,
    pub(crate) cards: Option<Arc<senate_observe::Registry>>,
    pub(crate) triggers: Arc<crate::hub::triggers::Triggers>,
    pub(crate) orders: Arc<crate::hub::orders::OrderEngine>,
    pub(crate) machine: bool,
    pub(crate) bound: std::net::SocketAddr,
    pub(crate) workers: Option<std::sync::Arc<worker::Book>>,
    pub hub: Arc<ServerHub>,
    pub auth: Arc<dyn Authenticate>,
    /// The log's epoch, stamped on every response.
    pub epoch: HeaderValue,
    pub ping_every: Duration,
    /// Whether a Speaker judges task roots here.
    pub triaged: bool,
    /// The chat gateway, for simulated chat.
    pub simulator: Option<Arc<dyn senate_core::chat_sim::ChatSimulator>>,
}

pub(crate) fn router(state: AppState) -> Router {
    let epoch = state.epoch.clone();
    let mut routes = Router::new();
    if !state.triggers.hooks.is_empty() {
        routes = routes.route(
            "/v1/webhooks/{name}",
            post(triggers::webhook).layer(axum::extract::DefaultBodyLimit::max(
                senate_core::trigger::BODY_LIMIT,
            )),
        );
    }
    routes
        .route(senate_core::trigger::ADMIN_PATH, post(triggers::admin))
        .route("/healthz", get(|| async { "ok" }))
        .route(senate_core::worker::ADMIN_PATH, post(worker::admin))
        .merge(worker::routes(state.bound))
        .route(senate_core::api::DIRECTORY_PATH, get(discovery::directory))
        .route(
            senate_core::api::FEDERATION_MEMORY_PATH,
            get(discovery::memory),
        )
        .route("/v1/me", get(me))
        .route("/v1/aliases", get(list_aliases))
        .route("/v1/committee-aliases", get(committee_aliases))
        .route("/v1/aliases/{primary}", put(set_alias))
        .route("/v1/aliases/{primary}/{alias}", delete(remove_alias))
        .route(
            "/v1/committees/{committee}/events",
            post(append).get(events),
        )
        .route("/v1/committees/{committee}/stream", get(stream))
        .route(
            "/v1/committees/{committee}/cursors/{name}",
            get(get_cursor).put(put_cursor),
        )
        .route("/v1/committees/{committee}/heartbeat", post(heartbeat))
        .route(
            "/v1/committees/{committee}/archive",
            axum::routing::put(committee_seat::put_archive),
        )
        .route(
            "/v1/committees/{committee}/visibility",
            get(committee_seat::get_visibility).put(committee_seat::put_visibility),
        )
        .route(
            "/v1/committees/{committee}/seat",
            get(committee_seat::get_seat).put(committee_seat::put_seat),
        )
        .route(
            "/v1/committees/{committee}/seat-policy",
            get(committee_seat::get_seat_policy).put(committee_seat::put_seat_policy),
        )
        .route(
            "/v1/committees/{committee}/bot-seats",
            get(committee_seat::get_bot_seats).put(committee_seat::put_bot_seat),
        )
        .route(
            "/v1/committees/{committee}/proposals",
            get(governance::list),
        )
        .route(
            "/v1/committees/{committee}/proposals/{root_seq}",
            get(governance::get),
        )
        .route(
            "/v1/committees/{committee}/proposals/{root_seq}/resolve",
            post(governance::resolve),
        )
        .route(
            "/v1/committees/{committee}/agendas",
            get(governance::agendas),
        )
        .route(
            "/v1/committees/{committee}/agendas/{name}",
            put(governance::put_agenda),
        )
        .route("/v1/committees/{committee}/orders", get(orders::list))
        .route(
            "/v1/committees/{committee}/orders/{name}/run",
            post(orders::run),
        )
        .route(
            "/v1/committees/{committee}/orders/{name}/state",
            put(orders::put_state),
        )
        .route(
            "/v1/committees/{committee}/orders/{name}/matters",
            get(orders::matters),
        )
        .route(
            "/v1/committees/{committee}/orders/{name}/matters/{matter}",
            delete(orders::dismiss),
        )
        .route(
            "/v1/committees/{committee}/orders/{name}/tokens",
            post(orders::tokens),
        )
        .route(
            "/v1/committees/{committee}/orders/{name}/intake",
            post(orders::intake),
        )
        .route(
            "/v1/committees/{committee}/orders/{name}/runs/{run_id}/complete",
            post(orders::complete),
        )
        .route("/v1/orders/runs/claim", post(orders::claim))
        .route("/v1/committees/{committee}/search", get(search))
        .route("/v1/committees/{committee}/brief", get(brief))
        .route("/v1/committees/{committee}/memory", get(memory))
        .route("/v1/committees/{committee}/threads", get(threads))
        .route("/v1/committees/{committee}/presence", get(presence))
        .route(
            "/v1/committees/{committee}/batch-context",
            get(batch_context),
        )
        .route("/v1/committees/{committee}/seat-grants", get(seat_grants))
        .route(
            "/v1/committees/{committee}/checkpoints/latest",
            get(latest_checkpoint),
        )
        .route("/v1/committees/{committee}/docket", get(roles::docket))
        .route(
            "/v1/committees/{committee}/chair",
            get(roles::get_chair).put(roles::put_chair),
        )
        .route("/v1/secretaries", get(roles::secretaries))
        .route(
            "/v1/secretaries/{senator}",
            put(roles::put_secretaries).post(roles::put_secretaries),
        )
        .route(
            "/v1/secretary-teams/{person}/session",
            put(secretary_work::put_session),
        )
        .route(
            senate_core::api::SECRETARY_WORK_PATH,
            post(secretary_work::work),
        )
        .route(
            senate_core::api::SECRETARY_REMINDERS_PATH,
            post(secretary_work::reminders).put(secretary_work::ack_reminder),
        )
        .route("/v1/children", get(roles::children))
        .route(
            "/v1/children/{name}",
            get(roles::get_child).put(roles::put_child),
        )
        .route("/v1/children/{name}/seats", put(roles::put_child_seats))
        .route("/v1/resolve", get(resolve))
        .route("/v1/joints", get(joint::list).post(joint::open))
        .route("/v1/joints/{name}/dissolve", post(joint::dissolve))
        .route(
            "/v1/conferences",
            get(conference::list).post(conference::create),
        )
        .route("/v1/conferences/{id}", get(conference::get))
        .route("/v1/conferences/{id}/signoff", post(conference::signoff))
        .route(
            "/v1/conferences/{id}/escalate-overdue",
            post(conference::escalate),
        )
        .route("/v1/conferences/{id}/rsvp", post(conference::rsvp))
        .route("/v1/conferences/{id}/start", post(conference::start))
        .route(
            "/v1/conferences/{id}/events",
            get(conference::events).post(conference::post_event),
        )
        .route("/v1/conferences/{id}/stream", get(conference::stream))
        .route("/v1/conferences/{id}/adjourn", post(conference::adjourn))
        .route(
            "/v1/committees/{committee}/chat/simulate",
            post(chat_sim::simulate),
        )
        .route(
            "/v1/committees/{committee}/chat/simulated",
            get(chat_sim::transcript),
        )
        .fallback(|| async { ApiFailure::not_found("no such route") })
        .method_not_allowed_fallback(|| async { ApiFailure::method_not_allowed() })
        // Outermost, so errors and fallbacks carry it too.
        .layer(map_response_with_state(epoch, stamp_epoch))
        // Outside even that: the epoch header is set before the body is
        // encoded, and a gzip request body is decoded before any handler.
        .layer(axum::middleware::from_fn(compression::gzip))
        .with_state(state)
}

/// Every response names the log's epoch ([`EPOCH_HEADER`]).
async fn stamp_epoch(State(epoch): State<HeaderValue>, mut response: Response) -> Response {
    response.headers_mut().insert(EPOCH_HEADER, epoch);
    response
}

/// The authenticated person. A token never names an agent; what the person
/// does as an agent names it in the request (see [`AppState::act_as`]).
struct Person(Name);

/// A capability installed only on the private router cloned by the server.
#[derive(Clone)]
pub(crate) struct LocalPerson(pub Name);

/// In-process agent seat. Authenticates its owner without granting machine-only routes.
#[derive(Clone)]
pub(crate) struct ManagedOwner(pub Name);

impl FromRequestParts<AppState> for Person {
    type Rejection = ApiFailure;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if let Some(person) = parts.extensions.get::<LocalPerson>() {
            return Ok(Person(person.0.clone()));
        }
        if let Some(owner) = parts.extensions.get::<ManagedOwner>() {
            return Ok(Person(owner.0.clone()));
        }
        let refused = || {
            if state.machine {
                ApiFailure::machine_unauthorized()
            } else {
                ApiFailure::unauthorized()
            }
        };
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(bearer_token)
            // An order intake capability is good for its intake alone.
            .filter(|token| !token.starts_with(senate_core::standing_order::ORDER_TOKEN_PREFIX))
            .ok_or_else(refused)?;
        state
            .auth
            .authenticate(token)
            .await
            .map(Person)
            .ok_or_else(refused)
    }
}

/// Optional caller committee id sent via `X-Senate-Caller-Committee` by agent
/// sessions so private committees stay isolated from outside-committee agents
/// owned by the same person.
pub(crate) struct CallerCommittee(pub(crate) Option<CommitteeId>);

impl FromRequestParts<AppState> for CallerCommittee {
    type Rejection = ApiFailure;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let Some(raw) = parts.headers.get(senate_core::api::CALLER_COMMITTEE_HEADER) else {
            return Ok(Self(None));
        };
        let text = raw
            .to_str()
            .map_err(|_| ApiFailure::bad_request("X-Senate-Caller-Committee is not ASCII"))?
            .trim();
        if text.is_empty() {
            return Ok(Self(None));
        }
        CommitteeId::new(text)
            .map(|c| Self(Some(c)))
            .map_err(|e| ApiFailure::bad_request(format!("X-Senate-Caller-Committee: {e}")))
    }
}

impl AppState {
    /// `person` acts as `senator`: themselves, or an agent under their own
    /// name that could sit in this Senate, which is seated if this is its
    /// first contact. Anyone else's, and the built-in session, is 403.
    fn can_read_committee(&self, person: &Person, committee: &CommitteeId) -> bool {
        self.hub
            .roster_now()
            .can_read_committee(&person.0, committee)
    }

    fn require_read_committee(
        &self,
        person: &Person,
        committee: &CommitteeId,
    ) -> Result<(), ApiFailure> {
        if self.can_read_committee(person, committee) {
            return Ok(());
        }
        Err(ApiFailure::forbidden(format!(
            "{} may not read committee {committee}",
            person.0
        )))
    }

    async fn require_committee_access(
        &self,
        person: &Person,
        committee: &CommitteeId,
        caller: Option<&CommitteeId>,
    ) -> Result<(), ApiFailure> {
        if self
            .hub
            .can_access_committee(&person.0, committee, caller)
            .await?
        {
            return Ok(());
        }
        // Anti-enumeration: unauthorized private committees respond 404.
        if self.hub.is_committee_private(committee).await? {
            return Err(ApiFailure::not_found(format!(
                "unknown committee {committee}"
            )));
        }
        Err(ApiFailure::forbidden(format!(
            "{} may not read committee {committee}",
            person.0
        )))
    }

    /// Enforce strict bidirectional cross-committee isolation for private
    /// committees: neither inbound nor outbound cross-committee routing is
    /// allowed when either endpoint is private.
    async fn check_cross_committee_privacy(
        &self,
        source: &CommitteeId,
        dest: &CommitteeId,
    ) -> Result<(), ApiFailure> {
        if source == dest {
            return Ok(());
        }
        if self.hub.is_committee_private(dest).await? {
            return Err(ApiFailure::not_found(format!("unknown committee {dest}")));
        }
        if self.hub.is_committee_private(source).await? {
            return Err(ApiFailure::forbidden(
                "private committees cannot communicate across committees",
            ));
        }
        Ok(())
    }

    async fn act_as(&self, person: &Person, senator: &SenatorName) -> Result<(), ApiFailure> {
        self.hub
            .act_as(&person.0, senator)
            .await
            .map(|_| ())
            .map_err(|e| ApiFailure::forbidden(e.to_string()))
    }

    /// `person` writes for the Speaker's office (`from: speaker`), naming
    /// who acts in [`meta::ACTED_BY`]: the Speaker itself (a principal
    /// Speaker, or an agent Speaker `person` runs) or one of the Speaker's
    /// secretaries that `person` runs. With no `acted_by` and exactly one
    /// desk worker run by `person`, it is that one, stamped on the event.
    /// The built-in session writes in process; nobody acts as it here.
    fn preside(&self, person: &Person, event: &mut NewEvent) -> Result<(), ApiFailure> {
        let roster = self.hub.roster_now();
        let Some(office) = roster.office() else {
            return Err(ApiFailure::forbidden(
                "this Senate has no Speaker; nobody writes as the Speaker",
            ));
        };
        let speaker = office.speaker.clone();
        let acted_by = match event.meta.get(meta::ACTED_BY) {
            Some(value) => value
                .as_str()
                .and_then(|s| s.parse::<SenatorName>().ok())
                .ok_or_else(|| {
                    ApiFailure::bad_request(format!(
                        "meta.{} names the senator acting for the Speaker's office, as a name",
                        meta::ACTED_BY
                    ))
                })?,
            None => {
                let mine: Vec<&SenatorName> = office
                    .agent_workers()
                    .filter(|w| roster.owner_of(w) == Some(&person.0))
                    .collect();
                match mine.as_slice() {
                    [one] => (*one).clone(),
                    _ => {
                        return Err(ApiFailure::forbidden(format!(
                            "{} writes for the office of the Speaker {speaker} only naming who acts in meta.{}: the Speaker, or one of the Speaker's secretaries {} runs",
                            person.0,
                            meta::ACTED_BY,
                            person.0
                        )));
                    }
                }
            }
        };
        if office.built_in.as_ref() == Some(&acted_by)
            || !roster.may_act_for_office(&person.0, &acted_by)
        {
            return Err(ApiFailure::forbidden(format!(
                "{} may not act for the office of the Speaker {speaker} as {}: only the Speaker, or a secretary of the Speaker that {} runs",
                person.0,
                Address::senator(&acted_by),
                person.0
            )));
        }
        if let Some(approved_by) = event.meta.get(meta::DESK_PERSON)
            && (!roster.principal(&person.0).is_some_and(|principal| {
                principal.kind == senate_core::roster::PrincipalKind::Person
            }) || approved_by.as_str() != Some(person.0.as_str()))
        {
            return Err(ApiFailure::forbidden(
                "desk_person must name the authenticated human principal",
            ));
        }
        if let Some(raw_auth) = event.meta.get(meta::EXECUTION_AUTH) {
            let auth: senate_core::ExecutionAuthPayload = serde_json::from_value(raw_auth.clone())
                .map_err(|e| {
                    ApiFailure::bad_request(format!(
                        "meta.{} is not an execution auth payload: {e}",
                        meta::EXECUTION_AUTH
                    ))
                })?;
            // On the forwarded root itself, or as a follow-up grant in the
            // thread of a root already forwarded (checked against that root
            // in `check_execution_auth_grant`).
            let on_root = event.kind == Kind::Request
                && event.thread.is_none()
                && senate_core::Origin::of_new(event).is_some()
                && auth.target_event_id.is_none();
            let grant = event.kind == Kind::Note
                && event.thread.is_some()
                && auth.target_event_id.is_some();
            if !on_root && !grant {
                return Err(ApiFailure::bad_request(format!(
                    "meta.{} is only valid on a cross-committee forwarded request root, or as a grant in its thread naming it",
                    meta::EXECUTION_AUTH
                )));
            }
            match &auth.mode {
                senate_core::ExecutionAuthMode::Joint { .. } => {
                    return Err(ApiFailure::forbidden(
                        "joint execution authorizations are issued by the server",
                    ));
                }
                senate_core::ExecutionAuthMode::Direct => {
                    let is_human = roster
                        .principal(&person.0)
                        .is_some_and(|p| p.kind.is_person());
                    let acted_by_allowed = acted_by.name() == &person.0
                        || (office.kind == senate_core::SenatorKind::Agent
                            && office.speaker_here() == Some(&acted_by)
                            && roster.owner_of(&acted_by) == Some(&person.0));
                    let desk_matches = event.meta.get(meta::DESK_PERSON).and_then(|v| v.as_str())
                        == Some(person.0.as_str());
                    if !is_human
                        || !acted_by_allowed
                        || auth.authorized_by != person.0
                        || !desk_matches
                    {
                        return Err(ApiFailure::forbidden(
                            "direct execution_auth must be issued by the authenticated human principal and match meta.desk_person",
                        ));
                    }
                }
                senate_core::ExecutionAuthMode::SecretaryProxy { secretary } => {
                    if &acted_by != secretary {
                        return Err(ApiFailure::forbidden(
                            "secretary_proxy execution_auth must be written by the named secretary",
                        ));
                    }
                    if !roster.is_active_execution_proxy(secretary, chrono::Utc::now()) {
                        return Err(ApiFailure::forbidden(format!(
                            "{} does not hold an active execution proxy grant",
                            Address::senator(secretary)
                        )));
                    }
                    let owner_person = office
                        .desk_owner()
                        .filter(|owner| {
                            roster
                                .principal(owner.name())
                                .is_some_and(|p| p.kind.is_person())
                        })
                        .map(|owner| owner.name());
                    if owner_person != Some(&auth.authorized_by) {
                        return Err(ApiFailure::forbidden(
                            "secretary_proxy authorized_by must match the Speaker's human principal",
                        ));
                    }
                }
            }
        }
        // Who asked for the person's in-person act: on that act only (its
        // `desk_person` was checked above to be this person).
        if let Some(initiated) = event.meta.get(meta::INITIATED_BY) {
            let in_person = event.meta.contains_key(meta::DESK_PERSON)
                && senate_core::ExecutionAuthPayload::of_new(event)
                    .is_none_or(|auth| auth.mode == senate_core::ExecutionAuthMode::Direct);
            let initiated = initiated
                .as_str()
                .and_then(|s| s.parse::<SenatorName>().ok())
                .filter(|secretary| {
                    office.works_desk(secretary) && roster.may_act_for_office(&person.0, secretary)
                });
            if !in_person || initiated.is_none() {
                return Err(ApiFailure::forbidden(format!(
                    "meta.{} names a desk secretary of the person acting in person (meta.desk_person, direct execution_auth)",
                    meta::INITIATED_BY
                )));
            }
        }
        event.meta.insert(
            meta::ACTED_BY.into(),
            serde_json::Value::String(acted_by.to_string()),
        );
        Ok(())
    }

    /// Like [`AppState::act_as`], for a connection rather than a write: a
    /// stream, a cursor, a heartbeat. Besides the senators `person` may act
    /// as, an agent working the Speaker's desk that `person` runs: the
    /// session working the desk follows this Senate's log with its own
    /// cursors and presence. Should the roster refuse it, it is still let
    /// in.
    async fn connect_as(&self, person: &Person, senator: &SenatorName) -> Result<(), ApiFailure> {
        let roster = self.hub.roster_now();
        let works_desk = roster.office().is_some_and(|office| {
            office.agent_workers().any(|w| w == senator)
                && roster.owner_of(senator) == Some(&person.0)
        });
        match self.act_as(person, senator).await {
            Err(_) if works_desk => Ok(()),
            result => result,
        }
    }

    /// Like [`AppState::connect_as`], for a request that may name no
    /// senator: it is then the person's own.
    async fn act_as_or_self(
        &self,
        person: &Person,
        senator: Option<SenatorName>,
    ) -> Result<SenatorName, ApiFailure> {
        let senator = match senator {
            Some(senator) => senator,
            None => SenatorName::new(person.0.clone())
                .map_err(|e| ApiFailure::forbidden(e.to_string()))?,
        };
        self.connect_as(person, &senator).await?;
        Ok(senator)
    }
}

fn committee_id(raw: &str) -> Result<CommitteeId, ApiFailure> {
    let id = CommitteeId::new(raw).map_err(|e| ApiFailure::bad_request(e.to_string()))?;
    if senate_core::is_conference_stream(&id) {
        return Err(ApiFailure::forbidden(
            "conference streams must be accessed via /v1/conferences/{id}",
        ));
    }
    Ok(id)
}

fn committee_path(path: Result<Path<String>, PathRejection>) -> Result<CommitteeId, ApiFailure> {
    let Path(raw) = path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    committee_id(&raw)
}

/// Cursor names are short slugs: `delivered`, `read`, ...
fn cursor_name(raw: &str) -> Result<&str, ApiFailure> {
    let valid = !raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if valid {
        Ok(raw)
    } else {
        Err(ApiFailure::bad_request(format!(
            "cursor name must be 1-64 chars of [A-Za-z0-9_-]: {raw:?}"
        )))
    }
}

fn cursor_path(
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<(CommitteeId, String), ApiFailure> {
    let Path((committee, name)) = path.map_err(|e| ApiFailure::bad_request(e.body_text()))?;
    let name = cursor_name(&name)?.to_string();
    Ok((committee_id(&committee)?, name))
}

fn json_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiFailure> {
    body.map(|Json(value)| value)
        .map_err(|e| ApiFailure::bad_request(e.body_text()))
}

fn query<T>(query: Result<Query<T>, QueryRejection>) -> Result<T, ApiFailure> {
    query
        .map(|Query(value)| value)
        .map_err(|e| ApiFailure::bad_request(e.body_text()))
}

/// The Senate-wide view older bridges read: each alias that stands for
/// one agent ([`CommitteeAliases::flat`]).
async fn list_aliases(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
) -> Result<Json<senate_core::api::SenatorAliases>, ApiFailure> {
    let aliases = filtered_aliases(&state, &person, caller.0.as_ref()).await?;
    Ok(Json(aliases.flat()))
}

/// Every committee's aliases visible to the caller.
async fn committee_aliases(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
) -> Result<Json<CommitteeAliases>, ApiFailure> {
    Ok(Json(
        filtered_aliases(&state, &person, caller.0.as_ref()).await?,
    ))
}

async fn filtered_aliases(
    state: &AppState,
    person: &Person,
    caller: Option<&CommitteeId>,
) -> Result<CommitteeAliases, ApiFailure> {
    let mut aliases = state.hub.aliases().await;
    let committees: Vec<CommitteeId> = aliases
        .iter()
        .map(|q| q.committee)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut allowed = std::collections::BTreeSet::new();
    for committee in committees {
        if state
            .hub
            .can_access_committee(&person.0, &committee, caller)
            .await?
        {
            allowed.insert(committee);
        }
    }
    aliases.retain_committees(|c| allowed.contains(c));
    Ok(aliases)
}

async fn set_alias(
    State(state): State<AppState>,
    person: Person,
    Path(primary): Path<SenatorName>,
    body: Result<Json<senate_core::api::SetAlias>, JsonRejection>,
) -> Result<Json<SenatorName>, ApiFailure> {
    let request = json_body(body)?;
    if !primary.is_session_name() || primary == person.0 {
        return Err(ApiFailure::bad_request(
            "an alias needs a coding session's primary senator ID",
        ));
    }
    let roster = state.hub.roster_now();
    let runs_it = roster.may_act_as(&person.0, &primary);
    let office = request.acted_by.as_ref().is_some_and(|agent| {
        state.hub.built_in() != Some(agent) && roster.may_act_for_office(&person.0, agent)
    });
    if let Err(error) = &runs_it
        && !office
    {
        return Err(ApiFailure::forbidden(error.to_string()));
    }
    let set = state
        .hub
        .set_alias(&person.0, &primary, request, runs_it.is_ok())
        .await?;
    Ok(Json(set.alias))
}

/// `DELETE /v1/aliases/{primary}/{alias}`: the alias while it stands for
/// `primary`, on `committee` or (an older bridge) on every committee.
async fn remove_alias(
    State(state): State<AppState>,
    person: Person,
    Path((primary, alias)): Path<(SenatorName, SenatorName)>,
    params: Result<Query<senate_core::api::RemoveAlias>, QueryRejection>,
) -> Result<StatusCode, ApiFailure> {
    let params = query(params)?;
    if !state
        .hub
        .may_remove_alias(&person.0, &primary, params.acted_by.as_ref())
    {
        return Err(ApiFailure::forbidden(format!(
            "{} cannot remove an alias for {primary}",
            person.0
        )));
    }
    state
        .hub
        .remove_alias(
            &person.0,
            &primary,
            &alias,
            params.committee.as_ref(),
            params.acted_by.as_ref(),
        )
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn me(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
) -> Result<Json<Me>, ApiFailure> {
    // Every person can join every committee in the log that is not archived
    // and that they have access to.
    let (all_committees, all_archived) = state.hub.committees_by_archive().await?;
    let mut committees = Vec::new();
    let mut archived = Vec::new();
    let mut private = Vec::new();
    for committee in all_committees {
        if !state
            .hub
            .can_access_committee(&person.0, &committee, caller.0.as_ref())
            .await?
        {
            continue;
        }
        let vis = state.hub.committee_visibility(&committee).await?;
        if vis.private {
            private.push(vis);
        }
        committees.push(committee);
    }
    for committee in all_archived {
        if !state
            .hub
            .can_access_committee(&person.0, &committee, caller.0.as_ref())
            .await?
        {
            continue;
        }
        let vis = state.hub.committee_visibility(&committee).await?;
        if vis.private {
            private.push(vis);
        }
        archived.push(committee);
    }
    let roster = state.hub.roster().await?;
    let office = roster.office();
    let mut managed_senators = Vec::new();
    for s in state.managed.snapshot() {
        if state
            .hub
            .can_access_committee(&person.0, &s.committee, caller.0.as_ref())
            .await?
        {
            managed_senators.push(s);
        }
    }
    let mut children = state.hub.children();
    for child in &mut children {
        let mut kept = Vec::new();
        for seat in child.seats.drain(..) {
            if state
                .hub
                .can_access_committee(&person.0, &seat.committee, caller.0.as_ref())
                .await?
            {
                kept.push(seat);
            }
        }
        child.seats = kept;
    }
    Ok(Json(Me {
        managed_senators,
        agents: roster.agents_of(&person.0).into_iter().cloned().collect(),
        senate: state.hub.senate_name().clone(),
        parent: state.hub.parent(),
        people: roster.people(),
        person_names: roster.person_names(),
        speaker: state.hub.desk_seat(),
        // Roots are judged where the built-in session works the desk.
        triaged: state.triaged || office.as_ref().is_some_and(|o| o.triages()),
        office,
        children,
        person: person.0,
        committees,
        archived,
        private,
        epoch: state.hub.epoch().await?,
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        seat_duty_policy: state.hub.seat_duty_policy(),
    }))
}

async fn append(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    local: Option<axum::Extension<LocalPerson>>,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<NewEvent>, JsonRejection>,
) -> Result<Json<AppendResponse>, ApiFailure> {
    let committee = committee_path(path)?;
    let event = json_body(body)?;
    crate::rules::check_bridge_origin(&event, local.is_some()).map_err(ApiFailure::forbidden)?;
    if event.committee != committee {
        return Err(ApiFailure::bad_request(format!(
            "body committee {} does not match path committee {committee}",
            event.committee
        )));
    }
    if state.hub.committee_exists(&committee).await? {
        state
            .require_committee_access(&person, &committee, caller.0.as_ref())
            .await?;
    }
    if let Some(src) = caller.0.as_ref()
        && src != &committee
    {
        state.check_cross_committee_privacy(src, &committee).await?;
    }
    if let Some(origin) = senate_core::Origin::of_new(&event)
        && let Some(origin_committee) = origin.locator.committee()
        && origin_committee != &committee
    {
        state
            .check_cross_committee_privacy(origin_committee, &committee)
            .await?;
    }
    if event
        .meta
        .contains_key(senate_core::api::ThreadOperation::META_KEY)
    {
        return thread_ops::execute(&state, &person, caller.0.as_ref(), event)
            .await
            .map(Json);
    }
    // Decoding keeps unknown address forms (`Address::Other`) so stored
    // events always read back; as input they are invalid.
    let unknown = std::iter::once(&event.from)
        .chain(&event.to)
        .chain(&event.on_behalf_of)
        .find(|a| matches!(a, Address::Other(_)));
    if let Some(unknown) = unknown {
        return Err(ApiFailure::bad_request(format!(
            "unknown address form \"{unknown}\""
        )));
    }
    // A request writes as a senator it may act as: the person, or one of
    // their own agents (seated now if this is its first contact); for the
    // Speaker's office, naming who acts; or for a child Senate's office,
    // as its registered Speaker. Not as the committee, a guest, or
    // somebody else.
    if [
        meta::EXECUTION_REFUSED,
        meta::THREAD_FORWARD,
        meta::THREAD_ASSIGNEE,
    ]
    .iter()
    .any(|key| event.meta.contains_key(*key))
    {
        return Err(ApiFailure::forbidden(
            "mailbox provenance is issued by the server",
        ));
    }
    if let Some(key) = crate::rules::GOVERNANCE_KEYS
        .iter()
        .find(|key| event.meta.contains_key(**key))
    {
        return Err(ApiFailure::forbidden(format!(
            "meta.{key} is written by the server's governance endpoints"
        )));
    }
    // A service principal runs automation: it may not hand anyone work.
    if event.kind == Kind::Request
        && state
            .hub
            .roster_now()
            .principal(&person.0)
            .is_some_and(|p| p.kind == senate_core::roster::PrincipalKind::Service)
    {
        return Err(ApiFailure::forbidden(format!(
            "{} is a service: it may not write requests",
            person.0
        )));
    }
    let mut event = event;
    let sender = match &event.from {
        Address::Senator(from) => {
            state.act_as(&person, from).await?;
            Sender::Senator
        }
        Address::Speaker => {
            state.preside(&person, &mut event)?;
            Sender::Speaker
        }
        Address::Child { senate, .. } => {
            roles::speak_for_child(&state, &person, senate)?;
            Sender::Child
        }
        Address::AnyAgent => {
            return Err(ApiFailure::bad_request(
                "from names one senator; senator::* is only for recipients",
            ));
        }
        other => {
            return Err(ApiFailure::forbidden(format!(
                "{} may only write as a senator it can act as, not as {other}",
                person.0
            )));
        }
    };
    roles::check_children_addressed(&state, &event)?;
    // A secretary answers on its principal's behalf: `from` itself (which
    // the caller may act as), `on_behalf_of` a senator it is registered as
    // a secretary of.
    let as_secretary = matches!(
        (&event.from, &event.on_behalf_of),
        (Address::Senator(from), Some(Address::Senator(principal)))
            if state.hub.roster_now().secretaries_of(principal).contains(from)
    );
    reject_server_provenance(&event, sender == Sender::Speaker || as_secretary)?;
    roles::reject_office_keys(&event, sender)?;
    let roster = state.hub.roster().await?;
    match sender {
        Sender::Speaker => {
            check_speaker_write(&event)?;
            check_execution_auth_grant(&state, &event).await?;
            inherit_uplink_source(&state, &mut event).await?;
        }
        Sender::Child => {
            roles::check_child_write(&event)?;
            reject_speaker_keys(&event)?;
        }
        Sender::Senator => {
            reject_brief_top_and_agent_decisions(&roster, &event)?;
            reject_speaker_keys(&event)?;
        }
    }
    check_memory(&roster, sender, &event)?;
    check_duty(&state, &roster, sender, &event).await?;
    check_batch_plan(&state, &roster, sender, &event).await?;
    let action_outcome = check_action_receipt(&state, sender, &event).await?;
    check_seat_grant(&state, &roster, sender, &event).await?;
    check_checkpoint(&roster, &event)?;
    check_companion(&roster, &event)?;
    check_status(&state, &roster, &event).await?;
    check_proposal(&state, &person, &event).await?;
    let appended = roles::append_routed(&state, &roster, sender, event).await?;
    if action_outcome {
        // A verified terminal receipt: remember the outcome now. The order
        // engine's sweep writes it later should this fail.
        if let Err(error) = state
            .hub
            .remember_action_outcomes(&appended.event.committee)
            .await
        {
            tracing::warn!(committee = %appended.event.committee, %error, "action outcome not remembered yet");
        }
    }
    Ok(Json(AppendResponse {
        event: appended.event,
        duplicate: appended.duplicate,
    }))
}

/// A v1 proposal ([`senate_core::ProposalPayload`], an object in
/// [`meta::PROPOSAL`]) is a `note` whose payload and body pass their
/// checks (the body at most
/// [`MAX_PROPOSAL_BODY_BYTES`](senate_core::MAX_PROPOSAL_BODY_BYTES)). In a
/// thread it revises the proposal at the thread's root: only while that is
/// open (409 once resolved), and only by its opener, the committee's chair,
/// or a person writing as themselves. The committee's writer checks the
/// thread again as it commits.
async fn check_proposal(
    state: &AppState,
    person: &Person,
    event: &NewEvent,
) -> Result<(), ApiFailure> {
    let Some(payload) = senate_core::ProposalPayload::of_new(event) else {
        return Ok(());
    };
    payload.map_err(ApiFailure::bad_request)?;
    if event.kind != Kind::Note {
        return Err(ApiFailure::bad_request(format!(
            "a proposal (meta.{}) is a note",
            meta::PROPOSAL
        )));
    }
    // An action names a seat that must be seated now, and must not have
    // expired: at open and at every revision (and again at approval).
    if let Some(Ok(senate_core::ProposalPayload {
        effect: senate_core::ProposalEffect::Action { spec },
        ..
    })) = senate_core::ProposalPayload::of_new(event)
        && let Some(why) = state
            .hub
            .action_refusal(&event.committee, &spec, chrono::Utc::now())
            .await?
    {
        return Err(ApiFailure::bad_request(format!(
            "this action proposal cannot be opened: {why}"
        )));
    }
    let Some(root) = event.thread else {
        return Ok(());
    };
    let proposal = state
        .hub
        .with_governance(&event.committee, |g| g.proposals().get(root).cloned())
        .await?
        .filter(|p| !p.legacy)
        .ok_or_else(|| {
            ApiFailure::bad_request(format!(
                "a revision belongs in the thread of a v1 proposal; seq {root} is not one"
            ))
        })?;
    if proposal.state.is_terminal() {
        return Err(ApiFailure::conflict(format!(
            "proposal #{root} is already {:?}; it takes no more revisions",
            proposal.state
        )));
    }
    let roster = state.hub.roster_now();
    let as_person = event
        .from
        .as_senator()
        .is_some_and(|s| s.name() == &person.0)
        && roster
            .principal(&person.0)
            .is_some_and(|p| p.kind.is_person());
    let chair = state.hub.chair(&event.committee).await?.chair;
    let as_chair = chair.is_some_and(|c| event.from.as_senator() == Some(&c));
    if event.from != proposal.author && !as_chair && !as_person {
        return Err(ApiFailure::forbidden(format!(
            "proposal #{root} is revised by its opener, the chair, or a person"
        )));
    }
    Ok(())
}

/// A follow-up execution grant ([`senate_core::ExecutionAuthPayload::grant_of`])
/// authorizes exactly one root: a request the Speaker's office forwarded here
/// from another committee, named by its id, that carries no authorization of
/// its own and has no other grant. The issuer was checked in
/// [`AppState::preside`]; a retry with the grant's own id passes here and is
/// answered as a duplicate.
async fn check_execution_auth_grant(state: &AppState, event: &NewEvent) -> Result<(), ApiFailure> {
    let Some(root_seq) = event.thread else {
        return Ok(());
    };
    let Some(auth) = senate_core::ExecutionAuthPayload::of_new(event) else {
        return Ok(());
    };
    let Some(target) = auth.target_event_id.as_ref() else {
        return Ok(());
    };
    let refused = |why: &str| {
        Err(ApiFailure::bad_request(format!(
            "meta.{}: {why}",
            meta::EXECUTION_AUTH
        )))
    };
    let Some(root) = state.hub.get(&event.committee, root_seq).await? else {
        return refused("the thread it names does not exist");
    };
    let forwarded = senate_core::Origin::of(&root).is_some_and(|origin| {
        origin.locator.committee() != Some(&root.committee)
            || origin
                .locator
                .senate()
                .is_some_and(|senate| senate != &state.hub.senate_path())
    });
    if root.thread.is_some()
        || root.kind != Kind::Request
        || root.from != Address::Speaker
        || !forwarded
    {
        return refused(
            "a grant authorizes a request the Speaker's office forwarded from another committee",
        );
    }
    if &root.id != target {
        return refused("target_event_id does not name the thread's root");
    }
    if senate_core::ExecutionAuthPayload::of(&root).is_some() {
        return refused("the forwarded request already carries an execution authorization");
    }
    let other_grant = state
        .hub
        .thread(&event.committee, root_seq)
        .await?
        .iter()
        .any(|e| {
            e.meta.contains_key(meta::EXECUTION_REFUSED)
                || (senate_core::ExecutionAuthPayload::grant_of(e).is_some() && event.id != e.id)
        });
    if other_grant {
        return refused("the forwarded request already has an execution decision");
    }
    Ok(())
}

/// When a presiding senator routes or forwards an incoming item, attest only
/// the unchanged message found in the local log. HTTP callers cannot submit
/// platform provenance themselves.
async fn inherit_uplink_source(state: &AppState, event: &mut NewEvent) -> Result<(), ApiFailure> {
    if event.thread.is_some() {
        return Ok(());
    }
    let routed = event
        .meta
        .get(meta::RELAYED_FROM)
        .and_then(|v| v.as_u64())
        .map(|seq| (event.committee.clone(), Seq(seq)));
    let forwarded = senate_core::Origin::of_new(event)
        .filter(|o| o.locator.senate() == Some(&state.hub.senate_path()))
        .and_then(|o| Some((o.locator.committee()?.clone(), o.thread)));
    if let Some((committee, seq)) = routed.or(forwarded)
        && let Some(root) = state.hub.get(&committee, seq).await?
        && root.from == Address::Committee
        && root.is_directed_to(&Address::Speaker)
        && senate_core::Origin::of(&root).is_some()
        && root.body == event.body
        && root.kind == event.kind
    {
        event.on_behalf_of = root.uplink_chat_sender().cloned();
        event.source = root.source;
        event.refs = root.refs;
        let origin = senate_core::Origin {
            locator: senate_core::Locator::at(
                state.hub.senate_path(),
                committee,
                Address::Committee,
            ),
            thread: seq,
        };
        event.meta.insert(meta::ORIGIN.into(), origin.value());
    }
    Ok(())
}

/// Who an append is written as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sender {
    /// A senator the caller may act as.
    Senator,
    /// The Speaker's office.
    Speaker,
    /// A child Senate's Speaker's office, as its registered Speaker.
    Child,
}

/// Some facts only the server's own components may state: which group a
/// committee is bound to (the gateway rebuilds its table from `binding`
/// events), presence, what a human said on a chat platform (`chat` is
/// platform-originated by definition: the Speaker interprets it as a person's
/// words and bridges present it as coming from the platform), speaking for
/// someone else, and platform provenance (`source`, `mirror`). A person's
/// bridge states none of them; an agent holding its person's token could
/// otherwise forge a human's instructions.
///
/// The Speaker speaks for others (`on_behalf_of`): when a senator holds its
/// seat, its writes may carry it ([`check_speaker_write`] says for whom).
/// [`meta::PICK`] is the server's own: it is set when a message is put to
/// the Speaker, never by a writer.
fn reject_server_provenance(event: &NewEvent, as_speaker: bool) -> Result<(), ApiFailure> {
    if [
        crate::hub::secretary::SUMMON,
        crate::hub::secretary::DELIVERY,
    ]
    .iter()
    .any(|key| event.meta.contains_key(*key))
    {
        return Err(ApiFailure::forbidden(
            "secretary summon provenance is issued by the server",
        ));
    }
    if event.meta.contains_key(meta::COMMITTEE_ARCHIVE) {
        return Err(ApiFailure::forbidden(format!(
            "meta.{} is set by the server when the Speaker archives a committee",
            meta::COMMITTEE_ARCHIVE
        )));
    }
    if event.meta.contains_key(meta::COMMITTEE_VISIBILITY) {
        return Err(ApiFailure::forbidden(format!(
            "meta.{} is set by the server when committee visibility changes",
            meta::COMMITTEE_VISIBILITY
        )));
    }
    if event.meta.contains_key(meta::COMMITTEE_SEAT) {
        return Err(ApiFailure::forbidden(format!(
            "meta.{} is set by the server for committee seat changes",
            meta::COMMITTEE_SEAT
        )));
    }
    if matches!(event.kind, Kind::Binding | Kind::Presence | Kind::Chat) {
        return Err(ApiFailure::forbidden(format!(
            "{} events are written by the server, not by senators",
            event.kind
        )));
    }
    if event.meta.contains_key(meta::PICK) {
        return Err(ApiFailure::forbidden(format!(
            "meta.{} is set by the server when it puts a message to the Speaker",
            meta::PICK
        )));
    }
    if [meta::JOINT, meta::JOINT_RECIPIENT, meta::JOINT_AUTHORIZER]
        .iter()
        .any(|key| event.meta.contains_key(*key))
    {
        return Err(ApiFailure::forbidden(
            "joint provenance is issued by the server",
        ));
    }
    if event.meta.contains_key(meta::CHAIR_DISCUSSION) {
        return Err(ApiFailure::forbidden(format!(
            "meta.{} is set by the server for cross-committee chair discussions",
            meta::CHAIR_DISCUSSION
        )));
    }
    let claimed = [
        ("on_behalf_of", event.on_behalf_of.is_some() && !as_speaker),
        ("source", event.source.is_some()),
        ("mirror", event.mirror.is_some()),
    ];
    if let Some((field, _)) = claimed.iter().find(|(_, set)| *set) {
        return Err(ApiFailure::forbidden(format!(
            "{field} is set by the server's own components, not by senators"
        )));
    }
    Ok(())
}

/// The rules about decisions and the brief. The "top three" header of the
/// brief is the Speaker's note ([`meta::BRIEF_TOP`]); a senator carrying the
/// key at all is refused, whatever its value, so no event in the log looks
/// like one that a bridge wrote. And agents only *propose* decisions (a
/// `note` with [`meta::PROPOSAL`]); a person confirms them, so a `decision`
/// from an agent is refused while one from a person stands.
fn reject_brief_top_and_agent_decisions(
    roster: &Roster,
    event: &NewEvent,
) -> Result<(), ApiFailure> {
    if event.meta.contains_key(meta::BRIEF_TOP) {
        return Err(ApiFailure::forbidden(format!(
            "meta.{} is written by the Speaker, not by senators",
            meta::BRIEF_TOP
        )));
    }
    if event.kind == Kind::Decision && roster.is_agent_address(&event.from) {
        return Err(ApiFailure::forbidden(format!(
            "agents propose decisions (a note with meta.{} = \"{}\"); people decide",
            meta::PROPOSAL,
            senate_core::PROPOSAL_DECISION
        )));
    }
    // Only a person confirms a decision: a team or a service principal
    // proposes, like an agent.
    if event.kind == Kind::Decision
        && let Some(from) = event.from.as_senator()
        && roster
            .principal(from.name())
            .is_some_and(|p| !p.kind.is_person())
    {
        return Err(ApiFailure::forbidden(format!(
            "{} is not a person: only a person confirms a decision",
            event.from
        )));
    }
    Ok(())
}

/// Triage verdicts and the output level are the Speaker's
/// ([`senate_core::task`]). A bridge holds a root until a verdict arrives,
/// so a senator able to write one could release its own question unjudged.
/// So are work runs ([`senate_core::work`]) and provisional answers; a
/// senator writing one could fake a run's card or its PR link.
fn reject_speaker_keys(event: &NewEvent) -> Result<(), ApiFailure> {
    for key in SPEAKER_KEYS {
        if event.meta.contains_key(key) {
            return Err(ApiFailure::forbidden(format!(
                "meta.{key} is written by the Speaker, not by senators"
            )));
        }
    }
    Ok(())
}

/// The committee's memory ([`senate_core::memory`]): a point is the
/// Speaker's; a correction or deletion is a person's, written by them or by
/// the Speaker on their behalf. Agents, teams, services, guests and child
/// Senates write none of it; they search it.
fn check_memory(roster: &Roster, sender: Sender, event: &NewEvent) -> Result<(), ApiFailure> {
    let Some(value) = event.meta.get(meta::MEMORY) else {
        return Ok(());
    };
    let payload: MemoryPayload = serde_json::from_value(value.clone()).map_err(|e| {
        ApiFailure::bad_request(format!(
            "meta.{} is not a memory payload: {e}",
            meta::MEMORY
        ))
    })?;
    if event.kind != Kind::Note {
        return Err(ApiFailure::bad_request(format!(
            "meta.{} goes on a note",
            meta::MEMORY
        )));
    }
    let is_person = |who: &Address| {
        who.as_senator()
            .and_then(|s| roster.principal(s.name()))
            .is_some_and(|p| p.kind.is_person())
    };
    let allowed = match (sender, payload.by_person()) {
        (Sender::Speaker, false) => event.on_behalf_of.is_none(),
        (Sender::Speaker, true) => event.on_behalf_of.as_ref().is_some_and(is_person),
        (Sender::Senator, true) => event.on_behalf_of.is_none() && is_person(&event.from),
        _ => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(ApiFailure::forbidden(format!(
            "the Speaker writes memory points; only a person corrects or deletes one \
             (meta.{} refused from {})",
            meta::MEMORY,
            event.from
        )))
    }
}

/// What a senator holding the Speaker's seat may not write as `speaker`:
/// work runs (the built-in Speaker's hands alone) and decisions (people
/// decide). It speaks `on_behalf_of` a senator of this Senate (a listed
/// person, or an agent: the away agent it covers, which need not have
/// connected yet; the person whose message it relays) or a guest; and, in
/// an answer for a child Senate that is offline
/// ([`meta::CHILD_OFFLINE`]), of that child's desk.
fn check_speaker_write(event: &NewEvent) -> Result<(), ApiFailure> {
    if event.meta.contains_key(meta::WORK) {
        return Err(ApiFailure::forbidden(format!(
            "meta.{} is the built-in Speaker's: a senator presiding does no work runs",
            meta::WORK
        )));
    }
    if event.kind == Kind::Decision {
        return Err(ApiFailure::forbidden(
            "the Speaker does not decide; people decide",
        ));
    }
    match &event.on_behalf_of {
        None | Some(Address::Guest(_)) | Some(Address::Senator(_)) => Ok(()),
        // The office answering for a child Senate that is offline.
        Some(Address::Child { .. })
            if event.kind == Kind::Answer && event.meta.contains_key(meta::CHILD_OFFLINE) =>
        {
            Ok(())
        }
        Some(other) => Err(ApiFailure::bad_request(format!(
            "the Speaker speaks on behalf of a senator or a guest, not {other}"
        ))),
    }
}

/// A checkpoint is one agent's own handover note, so only an agent writes
/// one (the caller is already known to be allowed to act as it), and it
/// carries a sound [`CheckpointPayload`].
fn check_checkpoint(roster: &Roster, event: &NewEvent) -> Result<(), ApiFailure> {
    if event.kind != Kind::Checkpoint {
        return Ok(());
    }
    if !roster.is_agent_address(&event.from) {
        return Err(ApiFailure::forbidden(format!(
            "a checkpoint is written by an agent's bridge, not by {}",
            event.from
        )));
    }
    let payload: CheckpointPayload = event
        .meta
        .get(meta::CHECKPOINT)
        .cloned()
        .ok_or_else(|| {
            ApiFailure::bad_request(format!("a checkpoint needs meta.{}", meta::CHECKPOINT))
        })
        .and_then(|v| {
            serde_json::from_value(v).map_err(|e| {
                ApiFailure::bad_request(format!(
                    "meta.{} is not a checkpoint: {e}",
                    meta::CHECKPOINT
                ))
            })
        })?;
    payload.check().map_err(ApiFailure::bad_request)
}

/// A seat's duty ([`meta::DUTY`]) rides on a `note` from a senator: the
/// senator itself, the person who owns it, or the committee's chair. The
/// Speaker's office, a child Senate and anyone else are refused.
async fn check_duty(
    state: &AppState,
    roster: &Roster,
    sender: Sender,
    event: &NewEvent,
) -> Result<(), ApiFailure> {
    let Some(value) = event.meta.get(meta::DUTY) else {
        return Ok(());
    };
    let (Sender::Senator, Some(from)) = (sender, event.from.as_senator()) else {
        return Err(ApiFailure::forbidden(format!(
            "meta.{} is set by the senator, its owner or the committee's chair, not by {}",
            meta::DUTY,
            event.from
        )));
    };
    if event.kind != Kind::Note {
        return Err(ApiFailure::bad_request(format!(
            "meta.{} rides on a note, not a {}",
            meta::DUTY,
            event.kind
        )));
    }
    let payload = DutyPayload::from_value(value).ok_or_else(|| {
        ApiFailure::bad_request(format!(
            "meta.{} is {{\"senator\": <name>, \"duty\": <text>}}",
            meta::DUTY
        ))
    })?;
    payload.check().map_err(ApiFailure::bad_request)?;
    let own = from == &payload.senator || roster.owner_of(&payload.senator) == Some(from.name());
    if !own {
        let chair = state
            .hub
            .chair(&event.committee)
            .await
            .map_err(ApiFailure::from)?
            .chair;
        if chair.as_ref() != Some(from) {
            return Err(ApiFailure::forbidden(format!(
                "{} may not set the duty of {}: only that senator, its owner or the committee's chair",
                event.from,
                Address::senator(&payload.senator)
            )));
        }
    }
    seat_duty::check_note(state, roster, &event.committee, &payload).await
}

/// An action receipt ([`meta::ACTION_RECEIPT`], [`senate_core::action`]):
/// a well-formed payload (400 otherwise), in the thread of an action
/// dispatch (400 otherwise), written as itself (no one on its behalf, no
/// outside source) by that dispatch's one senator addressee, naming
/// exactly its id and action (403 otherwise). `true` when it is a
/// terminal one (completed or failed), whose outcome the server then
/// remembers.
async fn check_action_receipt(
    state: &AppState,
    sender: Sender,
    event: &NewEvent,
) -> Result<bool, ApiFailure> {
    if !event.meta.contains_key(meta::ACTION_RECEIPT) {
        return Ok(false);
    }
    let receipt = senate_core::ActionReceipt::of_new(event).ok_or_else(|| {
        ApiFailure::bad_request(format!(
            "meta.{} is not an action receipt",
            meta::ACTION_RECEIPT
        ))
    })?;
    receipt.check().map_err(ApiFailure::bad_request)?;
    let root = match event.thread {
        Some(root) => state.hub.get(&event.committee, root).await?,
        None => None,
    };
    let Some(root) = root.filter(senate_core::is_action_dispatch) else {
        return Err(ApiFailure::bad_request(format!(
            "meta.{} belongs in the thread of an action dispatch",
            meta::ACTION_RECEIPT
        )));
    };
    if sender != Sender::Senator
        || !receipt.matches(
            &event.from,
            event.on_behalf_of.is_some(),
            event.source.is_some(),
            &root,
        )
    {
        return Err(ApiFailure::forbidden(format!(
            "meta.{}: an action receipt is the dispatch's own seat's, written as itself in the dispatch's thread, naming exactly its id and action",
            meta::ACTION_RECEIPT
        )));
    }
    Ok(receipt.phase.is_terminal())
}

/// Person-scoped batch authorization ([`senate_core::batch_plan`]).
///
/// - A plan ([`meta::BATCH_PLAN`]) and its revocation
///   ([`meta::BATCH_PLAN_REVOKE`]) are a person's own `note`, written as
///   themselves in the plan's thread: never an agent's, a team's, a
///   secretary's or the Speaker's office's. A plan names its author as
///   `authorized_by`, carries its own note's id, and names both seats by
///   their primary names as seated now (an alias is no seat).
/// - A dispatch ([`meta::BATCH_DISPATCH`]) is a claim, not a grant: a root
///   `request` with the id derived from (plan, batch, action), so a retry
///   is stored once. Only the Speaker's scope check grants it.
async fn check_batch_plan(
    state: &AppState,
    roster: &Roster,
    sender: Sender,
    event: &NewEvent,
) -> Result<(), ApiFailure> {
    use senate_core::{BatchDispatch, BatchPlan, BatchPlanRevocation};
    let plan = event.meta.get(meta::BATCH_PLAN);
    let revoke = event.meta.get(meta::BATCH_PLAN_REVOKE);
    if plan.is_some() || revoke.is_some() {
        let person = match (sender, event.from.as_senator()) {
            (Sender::Senator, Some(from))
                if event.on_behalf_of.is_none()
                    && roster
                        .principal(from.name())
                        .is_some_and(|p| p.kind.is_person()) =>
            {
                from.name()
            }
            _ => {
                return Err(ApiFailure::forbidden(format!(
                    "only a person, writing as themselves, grants or revokes a batch plan (refused from {})",
                    event.from
                )));
            }
        };
        let Some(root) = event.thread.filter(|_| event.kind == Kind::Note) else {
            return Err(ApiFailure::bad_request(
                "a batch plan or its revocation is a note in the plan's thread",
            ));
        };
        if let Some(raw) = plan {
            let plan: BatchPlan = serde_json::from_value(raw.clone()).map_err(|e| {
                ApiFailure::bad_request(format!(
                    "meta.{} is not a batch plan: {e}",
                    meta::BATCH_PLAN
                ))
            })?;
            plan.check().map_err(ApiFailure::bad_request)?;
            let refused = |why: String| {
                Err(ApiFailure::bad_request(format!(
                    "meta.{}: {why}",
                    meta::BATCH_PLAN
                )))
            };
            if &plan.authorized_by != person {
                return Err(ApiFailure::forbidden(format!(
                    "meta.{}: authorized_by must name the person writing it ({person})",
                    meta::BATCH_PLAN
                )));
            }
            if plan.plan_id != event.id {
                return refused("plan_id must be the note's own id".into());
            }
            if plan.committee != event.committee || plan.parent_root != root {
                return refused("committee and parent_root must be the note's own".into());
            }
            if plan.expires_at <= chrono::Utc::now() {
                return refused("expires_at is already past".into());
            }
            for (field, seat) in [
                ("authorized_caller", &plan.authorized_caller),
                ("execution_seat", &plan.execution_seat),
            ] {
                if !roster.is_agent(seat) {
                    return refused(format!(
                        "{field} must be a seated agent's primary name, not an alias or a person: {}",
                        Address::senator(seat)
                    ));
                }
            }
            if state.hub.get(&event.committee, root).await?.is_none() {
                return refused(format!("thread {root} does not exist"));
            }
        }
        if let Some(raw) = revoke {
            let revoke: BatchPlanRevocation = serde_json::from_value(raw.clone()).map_err(|e| {
                ApiFailure::bad_request(format!(
                    "meta.{} is not a batch plan revocation: {e}",
                    meta::BATCH_PLAN_REVOKE
                ))
            })?;
            if &revoke.revoked_by != person {
                return Err(ApiFailure::forbidden(format!(
                    "meta.{}: revoked_by must name the person writing it ({person})",
                    meta::BATCH_PLAN_REVOKE
                )));
            }
        }
    }
    if event.meta.contains_key(meta::BATCH_DISPATCH) {
        let dispatch = BatchDispatch::of_new(event).ok_or_else(|| {
            ApiFailure::bad_request(format!(
                "meta.{} is not a batch dispatch",
                meta::BATCH_DISPATCH
            ))
        })?;
        dispatch.check().map_err(ApiFailure::bad_request)?;
        if sender != Sender::Senator || event.on_behalf_of.is_some() {
            return Err(ApiFailure::forbidden(
                "a batch dispatch is sent by its calling seat itself",
            ));
        }
        if event.kind != Kind::Request || event.thread.is_some() {
            return Err(ApiFailure::bad_request(format!(
                "meta.{} goes on a root request, never on a reply in a thread",
                meta::BATCH_DISPATCH
            )));
        }
        if event.id != dispatch.event_id() {
            return Err(ApiFailure::bad_request(format!(
                "meta.{}: the request's id must be the one derived from (plan, batch, action): {}",
                meta::BATCH_DISPATCH,
                dispatch.event_id()
            )));
        }
    }
    if event.meta.contains_key(meta::BATCH_RECEIPT) {
        let receipt = senate_core::BatchReceipt::of_new(event).ok_or_else(|| {
            ApiFailure::bad_request(format!(
                "meta.{} is not a batch receipt",
                meta::BATCH_RECEIPT
            ))
        })?;
        receipt.check().map_err(ApiFailure::bad_request)?;
        let root = match event.thread {
            Some(root) => state.hub.get(&event.committee, root).await?,
            None => None,
        };
        if sender != Sender::Senator
            || !root.is_some_and(|root| {
                receipt.matches(&event.from, event.on_behalf_of.is_some(), &root)
            })
        {
            return Err(ApiFailure::forbidden(format!(
                "meta.{}: a batch receipt is the execution seat's own, in the dispatch's thread, naming exactly that dispatch's id, plan, batch and action",
                meta::BATCH_RECEIPT
            )));
        }
    }
    Ok(())
}

/// `GET .../batch-context`: what a bridge re-checks a granted batch
/// dispatch against just before it hands it over
/// ([`senate_core::delivery_check`]): the plan's thread and the dispatch's
/// own as stored now, the people and the agents seated now.
async fn batch_context(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<senate_core::BatchContextQuery>, QueryRejection>,
) -> Result<Json<senate_core::BatchContext>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let params = query(params)?;
    let roster = state.hub.roster().await?;
    Ok(Json(senate_core::BatchContext {
        plan_thread: state.hub.thread(&committee, params.plan_root).await?,
        dispatch_thread: state.hub.thread(&committee, params.dispatch).await?,
        people: roster.people(),
        agents: roster.agents(),
    }))
}

/// Seat owner collaborator grants ([`senate_core::seat_grant`]).
///
/// - `meta::SEAT_GRANT` and `meta::SEAT_GRANT_REVOKE` may ONLY be written by
///   an authenticated person on a root `note` (`thread.is_none()`,
///   `on_behalf_of.is_none()`, `source.is_none()`); agents, the Speaker's
///   office, child Senates, teams/services and proxied writes are refused
///   (403).
/// - `meta::SEAT_GRANT`: validates the typed payload (rejects unknown fields
///   and expiry outside `(now, now + 90d]`), requires
///   `event.committee == grant.committee`, `granted_by == person`,
///   `target_seat` is a seated non-person primary `SenatorName` owned by
///   `person` (rejects aliases and people), and `grantee` is a person on the
///   roster.
/// - `meta::SEAT_GRANT_REVOKE`: validates the typed payload, verifies
///   `grant_id` names an existing grant in the same committee, and requires
///   the revoking person to be `grant.granted_by`, the current owner of
///   `grant.target_seat`, or `grant.grantee` (403 otherwise).
async fn check_seat_grant(
    state: &AppState,
    roster: &Roster,
    sender: Sender,
    event: &NewEvent,
) -> Result<(), ApiFailure> {
    use senate_core::{SeatGrant, SeatGrantRevocation};
    let grant_raw = event.meta.get(meta::SEAT_GRANT);
    let revoke_raw = event.meta.get(meta::SEAT_GRANT_REVOKE);
    if grant_raw.is_none() && revoke_raw.is_none() {
        return Ok(());
    }
    let person = match (sender, event.from.as_senator()) {
        (Sender::Senator, Some(from))
            if event.on_behalf_of.is_none()
                && event.source.is_none()
                && roster
                    .principal(from.name())
                    .is_some_and(|p| p.kind.is_person()) =>
        {
            from.name()
        }
        _ => {
            return Err(ApiFailure::forbidden(format!(
                "only an authenticated person, writing as themselves, grants or revokes a seat grant (refused from {})",
                event.from
            )));
        }
    };
    if grant_raw.is_some() && revoke_raw.is_some() {
        return Err(ApiFailure::bad_request(
            "an event cannot carry both seat_grant and seat_grant_revoke",
        ));
    }
    if event.kind != Kind::Note || event.thread.is_some() {
        return Err(ApiFailure::bad_request(
            "a seat grant or its revocation must be a root note (kind = note, thread = none)",
        ));
    }
    if let Some(raw) = grant_raw {
        let grant: SeatGrant = serde_json::from_value(raw.clone()).map_err(|e| {
            ApiFailure::bad_request(format!(
                "meta.{} is not a seat grant: {e}",
                meta::SEAT_GRANT
            ))
        })?;
        let refused = |why: String| {
            Err(ApiFailure::bad_request(format!(
                "meta.{}: {why}",
                meta::SEAT_GRANT
            )))
        };
        if &grant.granted_by != person {
            return Err(ApiFailure::forbidden(format!(
                "meta.{}: granted_by must name the person writing it ({person})",
                meta::SEAT_GRANT
            )));
        }
        if grant.committee != event.committee {
            return refused(format!(
                "committee must match the event's committee ({})",
                event.committee
            ));
        }
        grant
            .check_bounds(chrono::Utc::now())
            .map_err(|why| ApiFailure::bad_request(format!("meta.{}: {why}", meta::SEAT_GRANT)))?;
        if !roster
            .principal(&grant.grantee)
            .is_some_and(|p| p.kind.is_person())
        {
            return refused(format!(
                "grantee must be a person on this Senate's roster: {}",
                grant.grantee
            ));
        }
        let aliases = state.hub.aliases().await;
        if roster.is_person(&grant.target_seat)
            || !roster.is_agent(&grant.target_seat)
            || aliases.get(&event.committee, &grant.target_seat).is_some()
        {
            return refused(format!(
                "target_seat must be a seated agent's primary name, not an alias or a person: {}",
                Address::senator(&grant.target_seat)
            ));
        }
        if roster.owner_of(&grant.target_seat) != Some(person) {
            return Err(ApiFailure::forbidden(format!(
                "meta.{}: only the owner of {} may grant collaborator access to it",
                meta::SEAT_GRANT,
                Address::senator(&grant.target_seat)
            )));
        }
    }
    if let Some(raw) = revoke_raw {
        let revoke: SeatGrantRevocation = serde_json::from_value(raw.clone()).map_err(|e| {
            ApiFailure::bad_request(format!(
                "meta.{} is not a seat grant revocation: {e}",
                meta::SEAT_GRANT_REVOKE
            ))
        })?;
        revoke.check().map_err(|why| {
            ApiFailure::bad_request(format!("meta.{}: {why}", meta::SEAT_GRANT_REVOKE))
        })?;
        let grants = state.hub.seat_grants(&event.committee).await?;
        let Some(record) = grants.get(&revoke.grant_id) else {
            return Err(ApiFailure::bad_request(format!(
                "meta.{}: no seat grant {} exists on committee {}",
                meta::SEAT_GRANT_REVOKE,
                revoke.grant_id,
                event.committee
            )));
        };
        let is_grantor = &record.grant.granted_by == person;
        let is_current_owner = roster.owner_of(&record.grant.target_seat) == Some(person);
        let is_grantee = &record.grant.grantee == person;
        if !(is_grantor || is_current_owner || is_grantee) {
            return Err(ApiFailure::forbidden(format!(
                "meta.{}: only the seat owner ({}) or grantee ({}) may revoke grant {}",
                meta::SEAT_GRANT_REVOKE,
                record.grant.granted_by,
                record.grant.grantee,
                revoke.grant_id
            )));
        }
    }
    Ok(())
}

/// `GET .../seat-grants`: folded seat grants on a committee.
async fn seat_grants(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<senate_core::SeatGrantsPage>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let roster = state.hub.roster().await?;
    let fold = state.hub.seat_grants(&committee).await?;
    Ok(Json(senate_core::SeatGrantsPage {
        committee,
        head: fold.head(),
        grants: fold.records_with_roster(&roster),
    }))
}

/// [`meta::COMPANION`] labels an agent's answer as its companion session's;
/// on anything else it would mislabel.
fn check_companion(roster: &Roster, event: &NewEvent) -> Result<(), ApiFailure> {
    if event.meta.contains_key(meta::COMPANION)
        && !(event.kind == Kind::Answer && roster.is_agent_address(&event.from))
    {
        return Err(ApiFailure::bad_request(format!(
            "meta.{} only marks an agent's answer",
            meta::COMPANION
        )));
    }
    Ok(())
}

/// A `status` is a step of a task thread: it must be in the thread of a root
/// `question` / `request` addressed to an agent or to a child Senate's
/// office, and carry a sound [`StatusPayload`]. An agent reports only on
/// threads addressed to that very agent (another agent of the same person
/// does not qualify), and never takes a thread over: only people do. A
/// child Senate's office reports only on threads addressed to it
/// ([`check_child_status`]).
async fn check_status(
    state: &AppState,
    roster: &Roster,
    event: &NewEvent,
) -> Result<(), ApiFailure> {
    if event.kind != Kind::Status {
        return Ok(());
    }
    let Some(thread) = event.thread else {
        return Err(ApiFailure::bad_request(
            "a status must name its task thread",
        ));
    };
    let payload: StatusPayload = event
        .meta
        .get(meta::STATUS)
        .cloned()
        .ok_or_else(|| ApiFailure::bad_request(format!("a status needs meta.{}", meta::STATUS)))
        .and_then(|v| {
            serde_json::from_value(v).map_err(|e| {
                ApiFailure::bad_request(format!("meta.{} is not a status: {e}", meta::STATUS))
            })
        })?;
    payload.check().map_err(ApiFailure::bad_request)?;
    let root = state.hub.get(&event.committee, thread).await?;
    if let Some(root) = root
        .as_ref()
        .filter(|r| r.is_hosted_approval(&roster.people()))
    {
        // Speaker writes have already passed AppState::preside.
        if (event.from == root.from || event.from == Address::Speaker)
            && payload == StatusPayload::new(StatusState::Archived)
            && event.meta.get(meta::HOSTED_APPROVAL) == Some(&serde_json::json!(root.id))
        {
            return Ok(());
        }
        return Err(ApiFailure::forbidden(
            "only the originating senator or the Speaker's office may archive this hosted approval notice",
        ));
    }
    // The Speaker's office closes what waits on its desk, whatever it is:
    // an archived status and nothing more, on a root of this committee.
    // (Speaker writes have already passed AppState::preside.)
    if event.from == Address::Speaker
        && payload.state == StatusState::Archived
        && payload.takeover.is_none()
        && payload.escalated_to.is_none()
        && root.as_ref().is_some_and(|r| r.thread.is_none())
    {
        return Ok(());
    }
    let root = root.filter(|r| r.thread.is_none());
    let task = root.as_ref().filter(|r| {
        matches!(r.kind, Kind::Question | Kind::Request)
            && r.to
                .iter()
                .any(|a| roster.is_agent_address(a) || a.as_child().is_some())
    });
    let not_a_task =
        || ApiFailure::bad_request(format!("seq {thread} is not the root of a task thread"));
    let Some(root) = task else {
        // A discussion root (a note, a cross-committee message, one held
        // for the desk) carries no task, but it can still go stale on the
        // chair's ledger: it may be archived, and only that.
        let Some(root) = root.as_ref() else {
            return Err(not_a_task());
        };
        if !is_bare_archive(&payload) {
            return Err(not_a_task());
        }
        return check_discussion_archive(state, roster, event, root).await;
    };
    if let Some((senate, _)) = event.from.as_child() {
        return check_child_status(state, roster, event, root, senate, &payload);
    }
    if roster.is_agent_address(&event.from) {
        let assigned = if root.to.contains(&event.from) {
            true
        } else {
            state
                .hub
                .thread(&event.committee, thread)
                .await?
                .iter()
                .rev()
                .find_map(senate_core::task::mailbox_assignee)
                .is_some_and(|assignee| assignee == event.from)
        };
        if !assigned {
            // The asker closes its own thread once the answer settles it:
            // `archived` and nothing else, exactly as the addressee could.
            // So does the committee's current chair, which inherits what a
            // former chair left open; it reports nothing else on it.
            if asked_it(root, &event.from) {
                return asker_archive(&payload, event);
            }
            if written_by_chair(state, event).await? {
                return chair_archive(&payload, event);
            }
            return Err(ApiFailure::forbidden(format!(
                "{} may only report on threads addressed to it, or archive a thread it asked",
                event.from
            )));
        }
        if payload.takeover.is_some() {
            return Err(ApiFailure::forbidden("only people take a thread over"));
        }
    }
    Ok(())
}

/// A child Senate's office reports on a thread put to it, as an agent
/// does on its own: its progress, that it waits on a person (an escalation
/// passed up from the child), that it no longer does. It never takes a
/// thread over (only people do), and the person it parks a thread on is
/// one this Senate would have asked anyway: whoever asked the thread, the
/// child's own owner here, or a person on the committee. Anyone else is
/// refused, so a child cannot summon an arbitrary person of this Senate.
fn check_child_status(
    state: &AppState,
    roster: &Roster,
    event: &NewEvent,
    root: &senate_core::Event,
    senate: &Name,
    payload: &StatusPayload,
) -> Result<(), ApiFailure> {
    if !root.to.contains(&event.from) {
        return Err(ApiFailure::forbidden(format!(
            "{} may only report on threads addressed to it",
            event.from
        )));
    }
    if payload.takeover.is_some() {
        return Err(ApiFailure::forbidden("only people take a thread over"));
    }
    let Some(person) = &payload.escalated_to else {
        return Ok(());
    };
    if !roster
        .principal(person)
        .is_some_and(|principal| principal.kind.is_person())
    {
        return Err(ApiFailure::bad_request(format!(
            "meta.{}: escalated_to names a person of this Senate, and {person} is not one",
            meta::STATUS
        )));
    }
    let asked = [Some(&root.from), root.on_behalf_of.as_ref()]
        .into_iter()
        .flatten()
        .any(|asker| asker.as_senator().is_some_and(|s| s.name() == person));
    let owns_child = state.hub.child(senate).is_some_and(|child| {
        if roster.is_person(&child.speaker) {
            child.speaker.name() == person
        } else {
            roster.owner_of(&child.speaker) == Some(person)
        }
    });
    if asked || owns_child || roster.can_read_committee(person, &event.committee) {
        return Ok(());
    }
    Err(ApiFailure::forbidden(format!(
        "{} may park this thread only on who asked it, on its own owner here, or on a person of {}; {person} is none of them",
        event.from, event.committee
    )))
}

/// Whether `who` asked the thread `root` opens: wrote it, or it was written
/// on `who`'s behalf.
fn asked_it(root: &senate_core::Event, who: &Address) -> bool {
    &root.from == who || root.on_behalf_of.as_ref() == Some(who)
}

/// A status that says only that its thread is archived: no other state, no
/// title, steps, links, phase, artifacts, next owner, acceptance,
/// escalation, takeover or withdrawal. Its writer's `reason` and the
/// bridge's `session` may come along.
fn is_bare_archive(payload: &StatusPayload) -> bool {
    let StatusPayload {
        state,
        title,
        steps,
        links,
        phase,
        artifacts,
        next_owner,
        awaiting_acceptance,
        session: _,
        escalated_to,
        takeover,
        reason: _,
        withdraw,
    } = payload;
    *state == StatusState::Archived
        && title.is_none()
        && steps.is_none()
        && links.is_none()
        && phase.is_none()
        && artifacts.is_empty()
        && next_owner.is_none()
        && !awaiting_acceptance
        && escalated_to.is_none()
        && takeover.is_none()
        && !withdraw
}

/// The envelope of an archive written by someone the thread is not
/// addressed to: the senator itself (no proxy, no source), to nobody, with
/// the status and nothing else that could change state on the way.
fn is_plain_archive_envelope(event: &NewEvent) -> bool {
    event.on_behalf_of.is_none()
        && event.source.is_none()
        && event.mirror.is_none()
        && event.to.is_empty()
        && event.meta.keys().all(|key| key == meta::STATUS)
}

/// What an asker may say of its own thread: that it is archived, and
/// nothing else ([`is_bare_archive`], [`is_plain_archive_envelope`]).
fn asker_archive(payload: &StatusPayload, event: &NewEvent) -> Result<(), ApiFailure> {
    if is_bare_archive(payload) && is_plain_archive_envelope(event) {
        Ok(())
    } else {
        Err(ApiFailure::forbidden(format!(
            "{} asked this thread: it may archive it, and report nothing else on it",
            event.from
        )))
    }
}

/// What the committee's chair may say of a thread neither addressed to it
/// nor asked by it: that it is archived, and nothing else.
fn chair_archive(payload: &StatusPayload, event: &NewEvent) -> Result<(), ApiFailure> {
    if is_bare_archive(payload) && is_plain_archive_envelope(event) {
        Ok(())
    } else {
        Err(ApiFailure::forbidden(format!(
            "{} chairs {}: it may archive this thread, and report nothing else on it",
            event.from, event.committee
        )))
    }
}

/// Whether `event` is written by the committee's current chair itself: a
/// senator writing as itself, not by proxy nor from a source. The chair is
/// read now, so a successor inherits what a former chair left open.
async fn written_by_chair(state: &AppState, event: &NewEvent) -> Result<bool, ApiFailure> {
    if event.on_behalf_of.is_some() || event.source.is_some() {
        return Ok(false);
    }
    is_current_chair(state, &event.committee, &event.from).await
}

/// Whether `who` is `committee`'s chair now.
pub(super) async fn is_current_chair(
    state: &AppState,
    committee: &CommitteeId,
    who: &Address,
) -> Result<bool, ApiFailure> {
    let Some(senator) = who.as_senator() else {
        return Ok(false);
    };
    let chair = state.hub.chair(committee).await?.chair;
    Ok(chair.as_ref() == Some(senator))
}

/// Whether `event` names a committee other than its own: it came from
/// another one ([`Origin`](senate_core::Origin)) or was meant for one
/// ([`meta::INTENDED`]).
fn crosses_committees(event: &senate_core::Event) -> bool {
    senate_core::Origin::of(event)
        .map(|origin| origin.locator)
        .into_iter()
        .chain(senate_core::locator::intended(event))
        .filter_map(|locator| locator.committee().cloned())
        .any(|committee| committee != event.committee)
}

/// A bare archive of a discussion root (no task thread). Its opener may
/// close it, as may a person writing as themselves; the committee's current
/// chair may close one that crosses committees or is addressed to the
/// chair, which is what its ledger lists as owed. Nobody else: an agent
/// archives no stranger's note.
async fn check_discussion_archive(
    state: &AppState,
    roster: &Roster,
    event: &NewEvent,
    root: &senate_core::Event,
) -> Result<(), ApiFailure> {
    let refused = || {
        ApiFailure::forbidden(format!(
            "{} may archive this discussion only as its opener, a person, or the chair of {}",
            event.from, event.committee
        ))
    };
    if event.from.as_senator().is_none() {
        return Err(refused());
    }
    if !is_plain_archive_envelope(event) {
        return Err(refused());
    }
    if asked_it(root, &event.from) {
        return Ok(());
    }
    let as_person = !roster.is_agent_address(&event.from)
        && event
            .from
            .as_senator()
            .and_then(|s| roster.principal(s.name()))
            .is_some_and(|p| p.kind.is_person());
    if as_person {
        return Ok(());
    }
    if !written_by_chair(state, event).await? {
        return Err(refused());
    }
    let chair_addressed = root
        .to
        .iter()
        .any(|a| *a == Address::Chair || *a == event.from);
    let crosses = chair_addressed
        || root.is_chair_discussion()
        || crosses_committees(root)
        || state
            .hub
            .thread(&event.committee, root.seq)
            .await?
            .iter()
            .any(crosses_committees);
    if crosses { Ok(()) } else { Err(refused()) }
}

async fn events(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<EventsQuery>, QueryRejection>,
) -> Result<Json<EventsPage>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let params = query(params)?;
    let limit = params.limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
    let mut events = state.hub.read(&committee, params.after, limit + 1).await?;
    if events.is_empty() {
        // Only an empty page can be a cursor from another epoch.
        reject_cursor_ahead(&state, &committee, params.after).await?;
    }
    let has_more = events.len() > limit;
    events.truncate(limit);
    for event in &mut events {
        state.hub.read_secretary_notice(&person.0, event).await?;
    }
    Ok(Json(EventsPage { events, has_more }))
}

/// 409 `cursor_ahead` when `after` is beyond the committee's head (a committee
/// with no events has head 0): the client's cursor belongs to another epoch
/// of the log.
async fn reject_cursor_ahead(
    state: &AppState,
    committee: &CommitteeId,
    after: Seq,
) -> Result<(), ApiFailure> {
    if after == Seq::ZERO {
        return Ok(());
    }
    let head = state.hub.head(committee).await?;
    if after > head {
        return Err(ApiFailure::cursor_ahead(after, head));
    }
    Ok(())
}

fn last_event_id(headers: &HeaderMap) -> Result<Option<Seq>, ApiFailure> {
    let Some(value) = headers.get("last-event-id") else {
        return Ok(None);
    };
    let text = value
        .to_str()
        .map_err(|_| ApiFailure::bad_request("Last-Event-ID is not ASCII"))?
        .trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse()
        .map(Some)
        .map_err(|_| ApiFailure::bad_request(format!("Last-Event-ID must be a seq: {text:?}")))
}

async fn stream(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<StreamQuery>, QueryRejection>,
    headers: HeaderMap,
) -> Result<Response, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let params = query(params)?;
    // The agent this stream is the connection of: its presence follows. A
    // stream naming a person, or nobody, only reads.
    let agent = match params.senator {
        Some(senator) => {
            state.connect_as(&person, &senator).await?;
            let roster = state.hub.roster_now();
            Some(senator).filter(|s| !roster.is_person(s))
        }
        None => None,
    };
    if let Some(agent) = &agent {
        seat_duty::check_seat(&state, &committee, agent, None).await?;
    }
    let after = last_event_id(&headers)?.unwrap_or(params.after);
    // Before attaching, so a refused stream never counts toward presence.
    reject_cursor_ahead(&state, &committee, after).await?;
    // Live first, so the backlog read cannot miss a commit.
    let live = state
        .hub
        .open_stream(&committee, agent.as_ref(), Some(&person.0))
        .await?;
    let watch_conferences = headers
        .get(senate_core::api::WATCH_CONFERENCES_HEADER)
        .is_some_and(|value| value == "1");
    let feed = sse::feed(
        state.hub.clone(),
        committee,
        live,
        after,
        state.ping_every,
        sse::Access::Committee {
            person: person.0,
            senator: agent.filter(|_| watch_conferences),
        },
    );
    let mut response = Sse::new(feed).into_response();
    // Ask reverse proxies not to buffer the stream.
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    Ok(response)
}

async fn get_cursor(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    params: Result<Query<CursorQuery>, QueryRejection>,
) -> Result<Json<Cursor>, ApiFailure> {
    let (committee, name) = cursor_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let params = query(params)?;
    let owner = if params.peek {
        let owner = params.senator.unwrap_or(
            SenatorName::new(person.0.clone()).map_err(|e| ApiFailure::forbidden(e.to_string()))?,
        );
        state
            .hub
            .roster_now()
            .may_act_as(&person.0, &owner)
            .map_err(|e| ApiFailure::forbidden(e.to_string()))?;
        owner
    } else {
        let owner = state.act_as_or_self(&person, params.senator).await?;
        seat_duty::check_seat(&state, &committee, &owner, None).await?;
        state.hub.take_seat(&committee, &owner).await;
        owner
    };
    let seq = state.hub.owned_cursor(&committee, &owner, &name).await?;
    Ok(Json(Cursor { seq }))
}

async fn put_cursor(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<(String, String)>, PathRejection>,
    params: Result<Query<CursorQuery>, QueryRejection>,
    body: Result<Json<Cursor>, JsonRejection>,
) -> Result<Json<Cursor>, ApiFailure> {
    let (committee, name) = cursor_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let owner = state
        .act_as_or_self(&person, query(params)?.senator)
        .await?;
    let cursor = json_body(body)?;
    seat_duty::check_seat(&state, &committee, &owner, None).await?;
    state.hub.take_seat(&committee, &owner).await;
    state
        .hub
        .set_owned_cursor(&committee, &owner, &name, cursor.seq)
        .await?;
    Ok(Json(cursor))
}

async fn heartbeat(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<Heartbeat>, JsonRejection>,
) -> Result<StatusCode, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let beat = json_body(body)?;
    if state.hub.roster_now().is_person(&beat.agent) {
        return Err(ApiFailure::bad_request(format!(
            "a heartbeat is an agent's, and {} is a person",
            beat.agent
        )));
    }
    state.connect_as(&person, &beat.agent).await?;
    if !beat.left {
        // Leaving takes no seat.
        seat_duty::check_seat(&state, &committee, &beat.agent, None).await?;
    }
    state.hub.record_heartbeat(&committee, beat).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn search(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<SearchQuery>, QueryRejection>,
) -> Result<Json<SearchResults>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let params = query(params)?;
    if params.q.trim().is_empty() {
        return Err(ApiFailure::bad_request("q must name at least one term"));
    }
    let limit = params.limit.unwrap_or(DEFAULT_SEARCH).clamp(1, MAX_SEARCH);
    let events = state.hub.search(&committee, &params.q, limit).await?;
    Ok(Json(SearchResults { events }))
}

async fn memory(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<MemoryQuery>, QueryRejection>,
) -> Result<Json<MemoryResults>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let params = query(params)?;
    let limit = params.limit.unwrap_or(DEFAULT_SEARCH).clamp(1, MAX_SEARCH);
    let points = state
        .hub
        .memory_search(&committee, &params.q, limit, params.all)
        .await?;
    Ok(Json(MemoryResults { points }))
}

async fn brief(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<Brief>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    Ok(Json(state.hub.brief(&committee).await?))
}

async fn presence(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<PresencePage>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    Ok(Json(state.hub.presence(&committee).await?))
}

async fn latest_checkpoint(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<CheckpointQuery>, QueryRejection>,
) -> Result<Json<CheckpointRecord>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let agent = state
        .hub
        .primary_name(&query(params)?.agent, Some(&committee))
        .await?;
    state
        .hub
        .latest_checkpoint(&committee, &agent)
        .await?
        .map(Json)
        .ok_or_else(|| {
            ApiFailure::not_found(format!(
                "{} has no checkpoint on {committee}",
                Address::senator(&agent)
            ))
        })
}

async fn threads(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<ThreadsQuery>, QueryRejection>,
) -> Result<Json<ThreadsPage>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let mut readable = std::collections::BTreeSet::new();
    for c in state.hub.committees().await? {
        if state
            .hub
            .can_access_committee(&person.0, &c, caller.0.as_ref())
            .await?
        {
            readable.insert(c);
        }
    }
    let params = query(params)?;
    if params.include_discussions && params.agent.is_none() {
        return Ok(Json(
            state
                .hub
                .committee_threads(&committee, &params, |dst| readable.contains(dst))
                .await?,
        ));
    }
    let board = state.hub.tasks(&committee).await?;
    let mut threads: Vec<senate_core::ThreadSummary> = match &params.agent {
        Some(agent) => board
            .threads_for(
                &state.hub.primary_name(agent, Some(&committee)).await?,
                params.state,
            )
            .into_iter()
            .cloned()
            .collect(),
        None => board.threads(params.state).into_iter().cloned().collect(),
    };
    state
        .hub
        .project_linked_downstream(&board, &mut threads, |dst| readable.contains(dst))
        .await;
    Ok(Json(ThreadsPage {
        threads,
        head: board.head(),
    }))
}

/// `GET /v1/resolve`: whether a qualified name is in this Senate, answered
/// for this Senate alone ([`ServerHub::resolve`]).
async fn resolve(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    params: Result<Query<ResolveQuery>, QueryRejection>,
) -> Result<Json<Resolved>, ApiFailure> {
    let params = query(params)?;
    let resolved = state
        .hub
        .resolve(&params.name, params.committee.as_ref())
        .await?;
    let resolved = match resolved {
        Resolved::Here { ref committee, .. }
            if !state
                .hub
                .can_access_committee(&person.0, committee, caller.0.as_ref())
                .await? =>
        {
            Resolved::Unknown {
                reason: format!("unknown committee {committee}"),
            }
        }
        other => other,
    };
    Ok(Json(resolved))
}
