use axum::Json;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use senate_core::api::{
    CommitteeArchiveInfo, CommitteeSeatInfo, CommitteeSeatPolicyInfo, CommitteeSeatStatus,
    CommitteeVisibilityInfo, ExternalBotSeatInfo, ExternalBotSeatsPage, SetCommitteeArchive,
    SetCommitteeSeat, SetCommitteeSeatPolicy, SetCommitteeVisibility, SetExternalBotSeat,
};
use senate_core::{
    Address, CommitteeArchive, CommitteeSeatChange, CommitteeSeatPolicyChange, CommitteeVisibility,
    ExternalBotSeatChange, Name, SenatorKind, SenatorName,
};
use serde::Deserialize;

use super::{ApiFailure, AppState, CallerCommittee, Person, committee_path, json_body, query};

#[derive(Deserialize)]
pub(super) struct SeatQuery {
    senator: SenatorName,
}

pub(super) async fn get_seat(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    params: Result<Query<SeatQuery>, QueryRejection>,
) -> Result<Json<CommitteeSeatStatus>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let senator = state
        .hub
        .primary_name(&query(params)?.senator, Some(&committee))
        .await?;
    let unseated = state
        .hub
        .is_explicitly_unseated(&committee, &senator)
        .await?;
    Ok(Json(CommitteeSeatStatus { unseated }))
}

pub(super) async fn put_seat(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<SetCommitteeSeat>, JsonRejection>,
) -> Result<Json<CommitteeSeatInfo>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let SetCommitteeSeat {
        senator,
        action,
        id,
        acted_by,
        duty,
        keep_alias,
    } = json_body(body)?;
    let mut senator = state.hub.primary_name(&senator, Some(&committee)).await?;
    let roster = state.hub.roster_now();
    // An unseat by alias releases that alias on the first call. If the client
    // retries with the same `id` and alias name, recover the primary senator
    // from the already-recorded event so idempotent replay still succeeds.
    if !roster.is_agent(&senator)
        && action == senate_core::CommitteeSeatAction::Unseat
        && let Some(existing) = state.hub.get_by_id(&committee, &id).await?
        && let Some(recorded) = CommitteeSeatChange::of(&existing)
        && recorded.action == action
    {
        senator = recorded.senator;
    }
    if !roster.is_agent(&senator) {
        return Err(ApiFailure::bad_request(format!(
            "{} must name an agent of this Senate",
            Address::senator(&senator)
        )));
    }
    let owns = roster.owner_of(&senator) == Some(&person.0);
    let office = acted_by.as_ref().is_some_and(|agent| {
        state.hub.built_in() != Some(agent) && roster.may_act_for_office(&person.0, agent)
    });
    let may_unseat_as_admin = action == senate_core::CommitteeSeatAction::Unseat
        && caller.0.is_none()
        && state
            .hub
            .may_govern_committee(&person.0, &committee)
            .await?;
    if !(owns || office || may_unseat_as_admin) {
        return Err(ApiFailure::forbidden(format!(
            "{} may change the committee seat of {} only as its owner, a committee/Senate owner, or for the Speaker's office",
            person.0,
            Address::senator(&senator)
        )));
    }
    if action == senate_core::CommitteeSeatAction::Join {
        // Only its owner says an agent's duty for it; the office seats one
        // whose duty is already set.
        let duty = duty.as_deref().filter(|_| owns);
        super::seat_duty::check_seat(&state, &committee, &senator, duty).await?;
    }
    let change = CommitteeSeatChange {
        senator,
        action,
        by: person.0,
    };
    Ok(Json(
        state
            .hub
            .set_committee_seat(&committee, change, id, keep_alias)
            .await?,
    ))
}

/// `GET /v1/committees/{committee}/seat-policy`: read the effective seat
/// admission and duplicate-duty policy for `committee`.
pub(super) async fn get_seat_policy(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<CommitteeSeatPolicyInfo>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    Ok(Json(state.hub.committee_seat_policy(&committee).await?))
}

/// `PUT /v1/committees/{committee}/seat-policy`: set or clear (`policy: None`)
/// a committee's runtime seat admission and duplicate-duty policy override.
///
/// Allowed for the Speaker in person or the committee owner (never agents).
pub(super) async fn put_seat_policy(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<SetCommitteeSeatPolicy>, JsonRejection>,
) -> Result<Json<CommitteeSeatPolicyInfo>, ApiFailure> {
    let committee = committee_path(path)?;
    if caller.0.is_some() {
        return Err(ApiFailure::forbidden(
            "agents may not change a committee's seat policy",
        ));
    }
    let roster = state.hub.roster_now();
    if !roster
        .principal(&person.0)
        .is_some_and(|p| p.kind.is_person())
    {
        return Err(ApiFailure::forbidden(
            "only a human principal may change a committee's seat policy",
        ));
    }
    state
        .require_committee_access(&person, &committee, None)
        .await?;
    if !state
        .hub
        .may_govern_committee(&person.0, &committee)
        .await?
    {
        return Err(ApiFailure::forbidden(format!(
            "only a Senate owner (or Speaker in person) or a committee owner may change the seat policy of `{committee}`; {} is not",
            person.0
        )));
    }
    let SetCommitteeSeatPolicy { policy, id } = json_body(body)?;
    let change = CommitteeSeatPolicyChange {
        policy,
        by: person.0,
    };
    Ok(Json(
        state
            .hub
            .set_committee_seat_policy(&committee, change, id)
            .await?,
    ))
}

/// `GET /v1/committees/{committee}/bot-seats`: the committee's seated
/// external bots ([`senate_core::ExternalBotSeat`]).
pub(super) async fn get_bot_seats(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<ExternalBotSeatsPage>, ApiFailure> {
    let committee = committee_path(path)?;
    state
        .require_committee_access(&person, &committee, caller.0.as_ref())
        .await?;
    let fold = state.hub.external_bot_seats(&committee).await?;
    Ok(Json(ExternalBotSeatsPage {
        committee,
        seats: fold.seats().cloned().collect(),
    }))
}

/// `PUT /v1/committees/{committee}/bot-seats`: register or unseat an
/// external bot seat. Only a person (never an agent) who may govern the
/// committee; the authenticated person is recorded as the one who answers
/// for it, whatever the body says.
pub(super) async fn put_bot_seat(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<SetExternalBotSeat>, JsonRejection>,
) -> Result<Json<ExternalBotSeatInfo>, ApiFailure> {
    let committee = committee_path(path)?;
    if caller.0.is_some() {
        return Err(ApiFailure::forbidden(
            "agents may not change a committee's external bot seats",
        ));
    }
    if !state
        .hub
        .roster_now()
        .principal(&person.0)
        .is_some_and(|p| p.kind.is_person())
    {
        return Err(ApiFailure::forbidden(
            "only a human principal may change a committee's external bot seats",
        ));
    }
    state
        .require_committee_access(&person, &committee, None)
        .await?;
    let SetExternalBotSeat { change, id } = json_body(body)?;
    let change = match change {
        ExternalBotSeatChange::Register(mut seat) => {
            seat.registered_by = person.0;
            ExternalBotSeatChange::Register(seat)
        }
        ExternalBotSeatChange::Unseat {
            platform, bot_id, ..
        } => ExternalBotSeatChange::Unseat {
            platform,
            bot_id,
            by: person.0,
        },
    };
    Ok(Json(
        state
            .hub
            .set_external_bot_seat(&committee, change, id)
            .await?,
    ))
}

/// Archive or unarchive a committee. Only the Speaker in person: the
/// authenticated person is the Speaker, a person, and no one acts for the
/// office here. (A person's agents hold the person's token too: the
/// machine refuses this request from inside a coding session, which is the
/// rest of the guard.)
pub(super) async fn put_archive(
    State(state): State<AppState>,
    person: Person,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<SetCommitteeArchive>, JsonRejection>,
) -> Result<Json<CommitteeArchiveInfo>, ApiFailure> {
    let committee = committee_path(path)?;
    let SetCommitteeArchive { archived, id } = json_body(body)?;
    let speaker_in_person = state.hub.roster_now().office().is_some_and(|office| {
        office.kind == SenatorKind::Person && office.speaker.name().name() == &person.0
    });
    if !speaker_in_person {
        return Err(ApiFailure::forbidden(format!(
            "only the Speaker in person archives or unarchives a committee; {} is not",
            person.0
        )));
    }
    let known = state.hub.committees_by_archive().await?;
    if !known.0.contains(&committee) && !known.1.contains(&committee) {
        return Err(ApiFailure::bad_request(format!(
            "unknown committee {committee}"
        )));
    }
    let change = CommitteeArchive {
        archived,
        by: person.0,
    };
    Ok(Json(
        state
            .hub
            .set_committee_archive(&committee, change, id)
            .await?,
    ))
}

fn is_speaker_in_person(state: &AppState, person: &Person) -> bool {
    state.hub.roster_now().office().is_some_and(|office| {
        office.kind == SenatorKind::Person && office.speaker.name().name() == &person.0
    })
}

/// `GET /v1/committees/{committee}/visibility`: read public vs private state.
/// Allowed for allowlisted members, the privacy owner, or the Speaker in person;
/// unauthorized callers receive 404 (anti-enumeration).
pub(super) async fn get_visibility(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
) -> Result<Json<CommitteeVisibilityInfo>, ApiFailure> {
    let committee = committee_path(path)?;
    if !state.hub.committee_exists(&committee).await? {
        return Err(ApiFailure::not_found(format!(
            "unknown committee {committee}"
        )));
    }
    let info = state.hub.committee_visibility(&committee).await?;
    if info.private {
        if let Some(src) = &caller.0
            && src != &committee
        {
            return Err(ApiFailure::not_found(format!(
                "unknown committee {committee}"
            )));
        }
        let is_member = info.members.contains(&person.0) || info.owner.as_ref() == Some(&person.0);
        let is_speaker = caller.0.is_none() && is_speaker_in_person(&state, &person);
        if !is_member && !is_speaker {
            return Err(ApiFailure::not_found(format!(
                "unknown committee {committee}"
            )));
        }
    } else {
        state.require_read_committee(&person, &committee)?;
    }
    Ok(Json(info))
}

/// `PUT /v1/committees/{committee}/visibility`: set public vs private state
/// and allowlisted members.
///
/// Rules:
/// - Agents (any caller carrying `X-Senate-Caller-Committee` or non-person
///   principal) are always refused.
/// - Opening a brand-new committee as private: any person may do so (becomes owner).
/// - Privatizing an existing public committee: Speaker in person only.
/// - Editing members of, or un-privatizing, a private committee: owner or Speaker in person.
pub(super) async fn put_visibility(
    State(state): State<AppState>,
    person: Person,
    caller: CallerCommittee,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<SetCommitteeVisibility>, JsonRejection>,
) -> Result<Json<CommitteeVisibilityInfo>, ApiFailure> {
    let committee = committee_path(path)?;
    let SetCommitteeVisibility {
        private,
        members,
        id,
    } = json_body(body)?;
    if caller.0.is_some() {
        return Err(ApiFailure::forbidden(
            "agents may not change committee visibility",
        ));
    }
    let roster = state.hub.roster_now();
    let is_human = roster
        .principal(&person.0)
        .is_some_and(|p| p.kind.is_person());
    if !is_human {
        return Err(ApiFailure::forbidden(format!(
            "only a person may change committee visibility; {} is not",
            person.0
        )));
    }
    let speaker_in_person = is_speaker_in_person(&state, &person);
    let exists = state.hub.committee_exists(&committee).await?;
    let current = state.hub.committee_visibility(&committee).await?;

    if let Some(ref list) = members {
        for member in list {
            if !roster.principal(member).is_some_and(|p| p.kind.is_person()) {
                return Err(ApiFailure::bad_request(format!(
                    "unknown person in private committee members: {member}"
                )));
            }
        }
    }

    let change = if !exists {
        if !private {
            return Err(ApiFailure::not_found(format!(
                "unknown committee {committee}"
            )));
        }
        let mut list: Vec<Name> = members.unwrap_or_default();
        if !list.contains(&person.0) {
            list.push(person.0.clone());
        }
        CommitteeVisibility {
            private: true,
            owner: Some(person.0.clone()),
            members: list,
            by: person.0,
        }
    } else if !current.private {
        if !private {
            state.require_read_committee(&person, &committee)?;
            return Ok(Json(CommitteeVisibilityInfo {
                seq: None,
                ..current
            }));
        }
        if !speaker_in_person {
            return Err(ApiFailure::forbidden(format!(
                "only the Speaker in person may make an existing public committee private; {} is not",
                person.0
            )));
        }
        let mut list: Vec<Name> = members.unwrap_or_default();
        if !list.contains(&person.0) {
            list.push(person.0.clone());
        }
        CommitteeVisibility {
            private: true,
            owner: Some(person.0.clone()),
            members: list,
            by: person.0,
        }
    } else {
        let is_owner = current.owner.as_ref() == Some(&person.0);
        if !is_owner && !speaker_in_person {
            return Err(ApiFailure::not_found(format!(
                "unknown committee {committee}"
            )));
        }
        if private {
            let owner = current.owner.clone().unwrap_or_else(|| person.0.clone());
            let mut list: Vec<Name> = members.unwrap_or_else(|| current.members.clone());
            if !list.contains(&owner) {
                list.push(owner.clone());
            }
            CommitteeVisibility {
                private: true,
                owner: Some(owner),
                members: list,
                by: person.0,
            }
        } else {
            CommitteeVisibility {
                private: false,
                owner: current.owner,
                members: Vec::new(),
                by: person.0,
            }
        }
    };

    Ok(Json(
        state
            .hub
            .set_committee_visibility(&committee, change, id)
            .await?,
    ))
}
