//! Server-authored links, receipts and execution decisions for mailbox threads.

use senate_core::api::{AppendResponse, Resolved, ThreadOperation};
use senate_core::{
    Address, Appended, CommitteeId, Event, EventId, ExecutionAuthMode, ExecutionAuthPayload, Hub,
    Kind, Locator, NewEvent, Origin, Roster, SenatorName, StatusPayload, StatusState, meta,
};

use super::{ApiFailure, AppState, Person, asked_it, is_current_chair};

pub(super) async fn execute(
    state: &AppState,
    person: &Person,
    caller: Option<&CommitteeId>,
    command: NewEvent,
) -> Result<AppendResponse, ApiFailure> {
    let actor = command
        .from
        .as_senator()
        .ok_or_else(|| ApiFailure::forbidden("thread operations require a senator"))?;
    let seq = command
        .thread
        .filter(|_| {
            command.kind == Kind::Status
                && command.meta.keys().all(|key| {
                    matches!(key.as_str(), ThreadOperation::META_KEY | "verified_origin")
                })
                && command.on_behalf_of.is_none()
                && command.to.is_empty()
                && command.refs.is_none()
                && command.source.is_none()
                && command.mirror.is_none()
                && command.body.is_empty()
        })
        .ok_or_else(|| ApiFailure::bad_request("invalid thread operation envelope"))?;
    let operation: ThreadOperation =
        serde_json::from_value(command.meta[ThreadOperation::META_KEY].clone())
            .map_err(|e| ApiFailure::bad_request(format!("invalid thread operation: {e}")))?;
    state
        .require_committee_access(person, &command.committee, caller)
        .await?;
    state.act_as(person, actor).await?;
    let roster = state.hub.roster().await?;
    let human = actor.name() == &person.0
        && roster
            .principal(&person.0)
            .is_some_and(|p| p.kind.is_person());
    let auth = operation
        .requires_execution_authority()
        .then(|| execution_authority(&roster, person, actor, human))
        .transpose()?;
    let root = state
        .hub
        .get(&command.committee, seq)
        .await?
        .ok_or_else(|| ApiFailure::bad_request(format!("no thread at #{}", seq)))?;
    let root = match root.thread {
        Some(seq) => state
            .hub
            .get(&root.committee, seq)
            .await?
            .filter(|event| event.thread.is_none())
            .ok_or_else(|| ApiFailure::bad_request("thread root does not exist"))?,
        None => root,
    };
    let from = command.from;
    let result = match operation {
        ThreadOperation::Forward { to, note, .. } => {
            if let Some(there) = to.committee() {
                state
                    .require_committee_access(person, there, caller)
                    .await?;
                state
                    .check_cross_committee_privacy(&root.committee, there)
                    .await?;
            }
            let (there, to) = resolve_forward(state, &root.committee, &to).await?;
            state
                .require_committee_access(person, &there, caller)
                .await?;
            state
                .check_cross_committee_privacy(&root.committee, &there)
                .await?;
            forward(state, &root, command.id, from, (there, to), auth, note).await?
        }
        ThreadOperation::Authorize { refuse } => {
            let auth = auth.ok_or_else(|| ApiFailure::forbidden("execution authority required"))?;
            decide_execution(state, &roster, &root, from, auth, refuse).await?
        }
        ThreadOperation::ReplyTo { to, body } => {
            if body.trim().is_empty() {
                return Err(ApiFailure::bad_request("reply body is empty"));
            }
            let (there, to) = resolve(state, &root.committee, &to).await?;
            if there != root.committee {
                return Err(ApiFailure::bad_request("a reply stays in its committee"));
            }
            let kind = if human { Kind::Note } else { Kind::Answer };
            let event = NewEvent::new(root.committee.clone(), kind, from, body)
                .in_thread(root.seq)
                .with_id(command.id)
                .to(to);
            super::roles::append_routed(state, &roster, super::Sender::Senator, event).await?
        }
        ThreadOperation::Assign { to } => {
            require_thread_editor(state, &roster, &root, &from, human).await?;
            let (there, to) = resolve(state, &root.committee, &to).await?;
            if there != root.committee || to.as_senator().is_none() {
                return Err(ApiFailure::bad_request(
                    "assign to a senator on this committee",
                ));
            }
            let mut status = StatusPayload::new(StatusState::Processing);
            status.next_owner = Some(to.clone());
            state
                .hub
                .append(
                    status_event(&root, from, command.id, &status)
                        .with_meta(meta::THREAD_ASSIGNEE, serde_json::json!(to))
                        .to(to),
                )
                .await?
        }
        ThreadOperation::Close {
            hold,
            decision,
            reason,
        } => {
            // A plain close (no hold, no decision) is also the committee's
            // current chair's to make: it inherits what a former chair left
            // open. The envelope already rules out a proxy or a source.
            let chair = !hold
                && decision.is_none()
                && is_current_chair(state, &root.committee, &from).await?;
            if !chair {
                require_thread_editor(state, &roster, &root, &from, human).await?;
            } else if root.is_hosted_approval(&roster.people()) {
                return Err(ApiFailure::forbidden(
                    "use the hosted approval workflow for this thread",
                ));
            }
            if let Some(summary) = decision {
                if !human {
                    return Err(ApiFailure::forbidden("only people record decisions"));
                }
                if summary.trim().is_empty() {
                    return Err(ApiFailure::bad_request("decision summary is empty"));
                }
                let decision = NewEvent::new(
                    root.committee.clone(),
                    Kind::Decision,
                    from.clone(),
                    summary,
                )
                .in_thread(root.seq)
                .with_id(derived_id(&root, "thread-close-decision", &command.id));
                state.hub.append(decision).await?;
            }
            let mut status = StatusPayload::new(if hold {
                StatusState::Suspended
            } else {
                StatusState::Archived
            });
            status.reason = reason;
            state
                .hub
                .append(status_event(&root, from, command.id, &status))
                .await?
        }
    };
    Ok(AppendResponse {
        event: result.event,
        duplicate: result.duplicate,
    })
}

async fn require_thread_editor(
    state: &AppState,
    roster: &Roster,
    root: &Event,
    from: &Address,
    human: bool,
) -> Result<(), ApiFailure> {
    if root.is_hosted_approval(&roster.people()) {
        return Err(ApiFailure::forbidden(
            "use the hosted approval workflow for this thread",
        ));
    }
    if human || asked_it(root, from) || root.to.contains(from) {
        return Ok(());
    }
    if state
        .hub
        .thread(&root.committee, root.seq)
        .await?
        .iter()
        .rev()
        .find_map(senate_core::task::mailbox_assignee)
        .as_ref()
        == Some(from)
    {
        return Ok(());
    }
    Err(ApiFailure::forbidden(
        "only a participant or a person can update this thread",
    ))
}

fn execution_authority(
    roster: &Roster,
    person: &Person,
    actor: &SenatorName,
    human: bool,
) -> Result<ExecutionAuthPayload, ApiFailure> {
    let (authorized_by, mode) = if human {
        (person.0.clone(), ExecutionAuthMode::Direct)
    } else {
        let owner = roster
            .office()
            .and_then(|office| office.desk_owner().cloned())
            .filter(|owner| {
                roster
                    .principal(owner.name())
                    .is_some_and(|p| p.kind.is_person())
            })
            .filter(|_| roster.is_active_execution_proxy(actor, chrono::Utc::now()));
        let owner = owner.ok_or_else(|| {
            ApiFailure::forbidden(
                "execution authority requires a person or an active Desk Secretary proxy",
            )
        })?;
        (
            owner.name().clone(),
            ExecutionAuthMode::SecretaryProxy {
                secretary: actor.clone(),
            },
        )
    };
    Ok(ExecutionAuthPayload {
        authorized_by,
        mode,
        note: None,
        target_event_id: None,
    })
}

/// Recheck proxy authority after routing and thread reads, before writing.
fn require_current_proxy(state: &AppState, auth: &ExecutionAuthPayload) -> Result<(), ApiFailure> {
    let ExecutionAuthMode::SecretaryProxy { secretary } = &auth.mode else {
        return Ok(());
    };
    let roster = state.hub.roster_now();
    let owner = roster
        .office()
        .and_then(|office| office.desk_owner().cloned());
    if owner
        .as_ref()
        .is_some_and(|owner| owner.name() == &auth.authorized_by)
        && roster.is_active_execution_proxy(secretary, chrono::Utc::now())
    {
        return Ok(());
    }
    Err(ApiFailure::forbidden(
        "the Desk Secretary execution proxy is no longer active",
    ))
}

async fn resolve_forward(
    state: &AppState,
    from: &CommitteeId,
    target: &Locator,
) -> Result<(CommitteeId, Address), ApiFailure> {
    match state.hub.resolve(target, Some(from)).await? {
        Resolved::Unknown { .. } if target.is_here() && target.address().as_senator().is_some() => {
            let name = target
                .address()
                .as_senator()
                .ok_or_else(|| ApiFailure::bad_request("name a destination"))?;
            let committee: CommitteeId = name
                .as_str()
                .parse()
                .map_err(|_| ApiFailure::bad_request("name a destination committee or seat"))?;
            resolve(state, from, &Locator::on(committee, Address::Chair)).await
        }
        result => resolved_seat(state, target, result).await,
    }
}

async fn resolve(
    state: &AppState,
    from: &CommitteeId,
    target: &Locator,
) -> Result<(CommitteeId, Address), ApiFailure> {
    let result = state.hub.resolve(target, Some(from)).await?;
    resolved_seat(state, target, result).await
}

async fn resolved_seat(
    state: &AppState,
    target: &Locator,
    result: Resolved,
) -> Result<(CommitteeId, Address), ApiFailure> {
    match result {
        Resolved::Here {
            committee,
            address: Address::Chair,
            ..
        } => {
            let chair = state.hub.chair(&committee).await?.chair.ok_or_else(|| {
                ApiFailure::bad_request(format!(
                    "{committee} has no chair; name a destination seat"
                ))
            })?;
            Ok((committee, Address::senator(&chair)))
        }
        Resolved::Here {
            committee, address, ..
        } if matches!(address, Address::Senator(_) | Address::Speaker) => Ok((committee, address)),
        Resolved::Ambiguous { candidates } => Err(ApiFailure::ambiguous_name(
            format!("{} names several seats", target.in_text()),
            candidates,
        )),
        Resolved::Unknown { reason } => Err(ApiFailure::bad_request(reason)),
        _ => Err(ApiFailure::bad_request(format!(
            "{} does not resolve to one seat in this Senate",
            target.in_text()
        ))),
    }
}

fn derived_id(root: &Event, purpose: &str, key: &EventId) -> EventId {
    EventId::derived(
        root.ts.timestamp_millis().cast_unsigned(),
        &format!("{purpose}:{}:{key}", root.id),
    )
}

async fn forward(
    state: &AppState,
    root: &Event,
    id: EventId,
    from: Address,
    (committee, to): (CommitteeId, Address),
    auth: Option<ExecutionAuthPayload>,
    note: Option<String>,
) -> Result<Appended, ApiFailure> {
    if auth.is_some() && to.as_senator().is_none() {
        return Err(ApiFailure::bad_request(
            "authorize execution for one named senator",
        ));
    }
    let path = state.hub.senate_path();
    let origin = Origin {
        locator: Locator::at(path.clone(), root.committee.clone(), root.from.clone()),
        thread: root.seq,
    };
    let summary: String = senate_core::task::summarize_line(&root.body)
        .chars()
        .filter(|ch| !ch.is_control())
        .collect();
    let mut body = format!(
        "Forwarded from {} #{}\n\n{summary}",
        root.committee, root.seq
    );
    let note = note
        .as_deref()
        .map(str::trim)
        .filter(|note| !note.is_empty());
    if let Some(note) = note {
        body.push_str("\n\n");
        body.push_str(note);
    }
    let kind = if auth.is_some() {
        Kind::Request
    } else {
        Kind::Question
    };
    let mut event = NewEvent::new(committee, kind, from.clone(), body)
        .with_id(id)
        .to(to.clone())
        .with_meta(meta::ORIGIN, origin.value())
        .with_meta(meta::THREAD_FORWARD, serde_json::Value::Bool(true));
    let auth = auth.map(|mut auth| {
        auth.note = note.map(str::to_owned);
        auth
    });
    if let Some(auth) = &auth {
        event = event.with_meta(meta::EXECUTION_AUTH, auth.value());
    }
    let receipt_id = derived_id(root, "thread-forward-receipt", &event.id);
    let expected = event.clone();
    if let Some(auth) = &auth {
        require_current_proxy(state, auth)?;
    }
    let delivered = state.hub.append(event).await?;
    let stored = &delivered.event;
    if stored.thread.is_some()
        || stored.from != expected.from
        || stored.to != expected.to
        || stored.kind != expected.kind
        || stored.body != expected.body
        || Origin::of(stored).as_ref() != Some(&origin)
        || stored.meta.get(meta::THREAD_FORWARD) != Some(&serde_json::Value::Bool(true))
        || ExecutionAuthPayload::of(stored) != auth
    {
        return Err(ApiFailure::conflict(
            "forward id already names a different event",
        ));
    }

    let destination = Locator::at(path, stored.committee.clone(), to);
    let mut receipt = NewEvent::new(
        root.committee.clone(),
        Kind::Note,
        from.clone(),
        format!("Forwarded to {} #{}.", destination.in_text(), stored.seq),
    )
    .with_id(receipt_id)
    .in_thread(root.seq)
    .with_meta(
        meta::FORWARDED_TO,
        serde_json::json!(destination.to_string()),
    );
    if root.from.as_senator().is_some() && root.from != from {
        receipt.to.push(root.from.clone());
    }
    let audit = state.hub.append(receipt.clone()).await.map_err(|error| {
        ApiFailure::conflict(format!(
            "Delivered to {destination} #{}, but the receipt could not be written: {error}",
            stored.seq
        ))
    })?;
    if audit.event.thread != receipt.thread
        || audit.event.kind != receipt.kind
        || audit.event.from != receipt.from
        || audit.event.body != receipt.body
        || audit.event.meta.get(meta::FORWARDED_TO) != receipt.meta.get(meta::FORWARDED_TO)
    {
        return Err(ApiFailure::conflict(format!(
            "Delivered to {destination} #{}, but the receipt id already names another event",
            stored.seq
        )));
    }
    Ok(delivered)
}

async fn decide_execution(
    state: &AppState,
    roster: &Roster,
    root: &Event,
    from: Address,
    mut auth: ExecutionAuthPayload,
    refuse: bool,
) -> Result<Appended, ApiFailure> {
    let pending = root.kind == Kind::Request
        || (root.kind == Kind::Question && root.meta.contains_key(meta::THREAD_FORWARD));
    if !pending
        || root.is_hosted_approval(&roster.people())
        || root.to.len() != 1
        || root.to[0].as_senator().is_none()
    {
        return Err(ApiFailure::bad_request(
            "execution decisions require a request or forward to one named senator",
        ));
    }
    if ExecutionAuthPayload::of(root).is_some() {
        return Err(ApiFailure::conflict(
            "the request already carries execution authorization",
        ));
    }
    let id = ExecutionAuthPayload::grant_id(root);
    let history = state.hub.thread(&root.committee, root.seq).await?;
    if let Some(prior) = history.iter().find(|event| {
        ExecutionAuthPayload::grant_of(event).is_some()
            || event.meta.contains_key(meta::EXECUTION_REFUSED)
    }) {
        if matches_decision(prior, root, refuse) {
            return Ok(Appended {
                event: prior.clone(),
                duplicate: true,
            });
        }
        return Err(ApiFailure::conflict(
            "the request already has a different execution decision",
        ));
    }
    if history
        .iter()
        .filter(|event| senate_core::task::mailbox_assignee(event).is_none())
        .filter_map(StatusPayload::of)
        .next_back()
        .is_some_and(|status| status.state == StatusState::Archived)
    {
        return Err(ApiFailure::conflict("the thread is closed"));
    }
    let mut event = NewEvent::new(
        root.committee.clone(),
        Kind::Note,
        from,
        if refuse {
            "Execution authorization refused."
        } else {
            "Execution authorized for this request."
        },
    )
    .with_id(id)
    .in_thread(root.seq)
    .with_to(root.to.clone());
    if refuse {
        event = event.with_meta(meta::EXECUTION_REFUSED, serde_json::json!(root.id));
    } else {
        auth.target_event_id = Some(root.id.clone());
        event = event.with_meta(meta::EXECUTION_AUTH, auth.value());
    }
    require_current_proxy(state, &auth)?;
    let result = state.hub.append(event).await?;
    if !matches_decision(&result.event, root, refuse) {
        return Err(ApiFailure::conflict(
            "the request already has a different execution decision",
        ));
    }
    Ok(result)
}

fn matches_decision(event: &Event, root: &Event, refuse: bool) -> bool {
    if event.thread != Some(root.seq) {
        return false;
    }
    if refuse {
        return event.meta.get(meta::EXECUTION_REFUSED) == Some(&serde_json::json!(root.id));
    }
    ExecutionAuthPayload::grant_of(event)
        .is_some_and(|auth| auth.target_event_id.as_ref() == Some(&root.id))
}

fn status_event(root: &Event, from: Address, id: EventId, status: &StatusPayload) -> NewEvent {
    NewEvent::new(root.committee.clone(), Kind::Status, from, "")
        .in_thread(root.seq)
        .with_id(id)
        .with_meta(meta::STATUS, status.value())
}
