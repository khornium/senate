//! An in-person decision on a local cross-committee message awaiting the desk.
//! Only the socket handler can enter the mutation, after checking the peer.
use super::*;
use crate::ipc::{DeskAction, DeskDecision, DeskItemDetail, DeskOutcome};
use senate_core::{
    Origin, SenatorKind,
    api::{Me, Resolved},
};

pub(super) struct Destination {
    pub(super) committee: CommitteeId,
    pub(super) address: Address,
}

/// Where and under whose authority a desk item is forwarded: see
/// [`Shared::desk_forward`].
pub(super) struct DeskForward<'a> {
    pub(super) target: Destination,
    pub(super) id: &'a EventId,
    pub(super) auth: Option<senate_core::ExecutionAuthPayload>,
    pub(super) initiated_by: Option<&'a SenatorName>,
}

impl Destination {
    pub(super) fn name(&self) -> String {
        format!("{}::{}", self.committee, self.address)
    }
}

/// Who acts when the person writes for the Speaker's office in person: the
/// Speaker themself, or the agent holding the office that they run.
pub(super) fn actor(me: &Me) -> Option<SenatorName> {
    let office = me.office.as_ref()?;
    let named = office.speaker.name();
    match office.kind {
        SenatorKind::Person if named.name() == &me.person => Some(named.clone()),
        SenatorKind::Agent if office.speaker_here() == Some(named) && me.agents.contains(named) => {
            Some(named.clone())
        }
        _ => None,
    }
}

fn desk_actor(me: &Me, worker: Option<&SenatorName>) -> Option<SenatorName> {
    match worker {
        Some(worker) => me
            .office
            .as_ref()?
            .agent_workers()
            .find(|w| *w == worker)
            .cloned(),
        None => actor(me),
    }
}

fn origin_name(item: &Event) -> Option<String> {
    Origin::of(item).map(|origin| format!("{} #{}", origin.locator, origin.thread))
}

impl Shared {
    pub(super) fn desk_no_authority(&self) -> IpcError {
        IpcError::new(codes::NOT_PRESIDING, self.locale.pick(
            "只有 Speaker 本人或担任 Speaker 的智能体的所有者可以处理此请求。",
            "Only the Speaker or the owner of the agent serving as Speaker can decide this request.",
        ))
    }

    pub(super) async fn desk_destination(&self, item: &Event) -> Result<Destination, IpcError> {
        let unsupported = || {
            IpcError::bad_request(self.locale.pick(
                "这里只能处理本 Senate 内发往其他委员会的请求。",
                "This card can only decide requests for another committee in this Senate.",
            ))
        };
        let intended = item
            .meta
            .get(meta::INTENDED)
            .and_then(serde_json::Value::as_str)
            .and_then(|value| value.parse::<senate_core::Locator>().ok())
            .ok_or_else(unsupported)?;
        // A question goes through the desk as a request does (forward or
        // refuse); only a request can also carry execution authorization.
        if !matches!(item.kind, Kind::Request | Kind::Question)
            || item.thread.is_some()
            || !item.to.contains(&Address::Speaker)
        {
            return Err(unsupported());
        }
        let (committee, mut address) = match self
            .api
            .resolve(&intended, Some(&item.committee))
            .await
            .map_err(server_error)?
        {
            Resolved::Here {
                committee, address, ..
            } if committee != item.committee => (committee, address),
            Resolved::Ambiguous { .. } => {
                return Err(IpcError::bad_request(self.locale.pick(
                    "目标对应到多个席位。",
                    "The destination resolves to multiple seats.",
                )));
            }
            Resolved::Unknown { reason } => return Err(IpcError::bad_request(reason)),
            _ => return Err(unsupported()),
        };
        if address == Address::Chair {
            let chair = self.api.chair(&committee).await.map_err(server_error)?;
            address = Address::senator(&chair.chair.ok_or_else(|| {
                IpcError::bad_request(self.locale.pick(
                    "目标委员会尚未设立主席。",
                    "The destination committee has no chair.",
                ))
            })?);
        }
        if address.as_senator().is_none() {
            return Err(unsupported());
        }
        Ok(Destination { committee, address })
    }

    pub(super) async fn on_desk_item(
        &self,
        committee: CommitteeId,
        seq: Seq,
        worker: Option<&SenatorName>,
    ) -> Result<DeskItemDetail, IpcError> {
        let item = self.fetch_event(&committee, seq).await?;
        let root = match item.thread {
            Some(root) => self.fetch_event(&committee, root).await?,
            None => item.clone(),
        };
        let (_, events) = self.thread_events(&committee, root).await?;
        let me = self.api.me().await.map_err(server_error)?;
        let destination = self.desk_destination(&item).await;
        let docket = self.docket_item(&committee, seq).await;
        let actor = desk_actor(&me, worker);
        let blocked = if actor.is_none() {
            Some(self.desk_no_authority().message)
        } else if let Err(error) = &destination {
            Some(error.message.clone())
        } else {
            docket.as_ref().err().map(|error| error.message.clone())
        };
        let (actions, waits_on) = match (actor, &docket) {
            (None, _) => (Vec::new(), Some(self.desk_no_authority().message)),
            // Not reachable now: say only that.
            (Some(_), Err(error)) if error.code != codes::BAD_REQUEST => {
                (Vec::new(), Some(error.message.clone()))
            }
            (Some(_), Err(_)) => (
                Vec::new(),
                Some(
                    self.locale
                        .pick(
                            "它已不在 desk 上：已经有人处理了。",
                            "It is no longer on the desk: it has been settled.",
                        )
                        .to_owned(),
                ),
            ),
            (Some(_), Ok((on_desk, _))) => match self.desk_answerable(on_desk) {
                Err(why) => (Vec::new(), Some(why)),
                Ok(()) => {
                    let mut actions = Vec::new();
                    if destination.is_ok() {
                        if item.kind == Kind::Request {
                            actions.push(DeskAction::ForwardAndAuthorize);
                        }
                        actions.extend([DeskAction::Forward, DeskAction::Refuse]);
                    }
                    actions.extend([DeskAction::Answer, DeskAction::Close]);
                    (actions, None)
                }
            },
        };
        Ok(DeskItemDetail {
            origin: origin_name(&item),
            item,
            events,
            destination: destination.ok().map(|target| target.name()),
            blocked,
            actions,
            waits_on,
        })
    }

    /// Whether the Speaker in person may answer or close this desk item:
    /// one addressed to the Speaker, to an away agent, or put to it to
    /// pick; not a hosted approval (decided in Approvals), nor one held for
    /// an offline child Senate. Why not, ready to show.
    fn desk_answerable(&self, item: &senate_core::DocketItem) -> Result<(), String> {
        if item.event.is_hosted_approval(&self.people()) {
            return Err(self
                .locale
                .pick(
                    "这是一个权限请求：在「批准」里回答它。",
                    "A permission prompt: answer it from Approvals.",
                )
                .to_owned());
        }
        match &item.awaiting {
            senate_core::Awaiting::ChildOffline { child } => Err(self.locale.pick(
                format!("子 Senate {child} 离线；它在那里等着。"),
                format!("The child Senate {child} is offline; it is held for it."),
            )),
            senate_core::Awaiting::Addressed
            | senate_core::Awaiting::Away { .. }
            | senate_core::Awaiting::Pick { .. } => Ok(()),
        }
    }

    /// Forward and authorize each exact desk request of one batch the
    /// person confirmed once. Every item goes through [`Self::on_desk_decide`]
    /// on its own: its seal (`item_id`), its destination checked again, its
    /// own decision id and audit record. One that fails does not stop the
    /// rest; each comes back with its own result.
    pub(super) async fn on_desk_approve_batch(
        &self,
        items: Vec<crate::ipc::DeskBatchItem>,
        note: Option<String>,
    ) -> Result<crate::ipc::DeskBatchReply, IpcError> {
        let mut seen = std::collections::BTreeSet::new();
        if items.is_empty()
            || items.len() > crate::ipc::DESK_BATCH_MAX
            || !items
                .iter()
                .all(|i| seen.insert((i.committee.clone(), i.seq)))
            || items
                .iter()
                .map(|i| &i.id)
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != items.len()
        {
            return Err(IpcError::bad_request(self.locale.pick(
                "批量授权需要 1 到 20 个互不相同的桌面事项。",
                "A batched approval takes 1 to 20 distinct desk items.",
            )));
        }
        let mut results = Vec::with_capacity(items.len());
        for item in items {
            let decided = self
                .on_desk_decide(
                    item.committee.clone(),
                    item.seq,
                    item.item_id,
                    item.id,
                    DeskDecision::ForwardAndAuthorize { note: note.clone() },
                    None,
                )
                .await;
            tracing::info!(
                committee = %item.committee,
                seq = %item.seq,
                ok = decided.is_ok(),
                "batched desk approval item"
            );
            let (outcome, error) = match decided {
                Ok(outcome) => (Some(outcome), None),
                Err(error) => (None, Some(error.message)),
            };
            results.push(crate::ipc::DeskBatchResult {
                committee: item.committee,
                seq: item.seq,
                outcome,
                error,
            });
        }
        Ok(crate::ipc::DeskBatchReply { results })
    }

    pub(super) async fn on_desk_decide(
        &self,
        committee: CommitteeId,
        seq: Seq,
        item_id: EventId,
        id: EventId,
        decision: DeskDecision,
        worker: Option<&SenatorName>,
    ) -> Result<DeskOutcome, IpcError> {
        let _guard = self.desk_decisions.lock().await;
        let me = self.api.me().await.map_err(server_error)?;
        let actor = desk_actor(&me, worker).ok_or_else(|| self.desk_no_authority())?;
        let item = self.fetch_event(&committee, seq).await?;
        if item.id != item_id {
            return Err(IpcError::bad_request(self.locale.pick(
                "此请求已更改。请重新打开后再处理。",
                "This desk request has changed. Reopen it before deciding.",
            )));
        }
        let (_, events) = self.thread_events(&committee, item.clone()).await?;
        if let Some(existing) = events.iter().find(|event| event.id == id) {
            let mut recorded = existing
                .meta
                .get(meta::DESK_OUTCOME)
                .and_then(|value| serde_json::from_value::<DeskOutcome>(value.clone()).ok());
            if let Some(
                DeskOutcome::Refused { seq, .. }
                | DeskOutcome::Answered { seq, .. }
                | DeskOutcome::Closed { seq, .. },
            ) = &mut recorded
            {
                *seq = existing.seq;
            }
            let matches = match (&decision, &recorded) {
                (
                    DeskDecision::Forward | DeskDecision::ForwardAndAuthorize { .. },
                    Some(DeskOutcome::Delivered { committee, seq, .. }),
                ) => {
                    let delivered = self.fetch_event(committee, *seq).await?;
                    let authorized = senate_core::ExecutionAuthPayload::of(&delivered).is_some();
                    authorized == matches!(decision, DeskDecision::ForwardAndAuthorize { .. })
                }
                (DeskDecision::Refuse { reason }, Some(DeskOutcome::Refused { .. })) => {
                    existing.body == reason.trim()
                }
                (DeskDecision::Answer { body }, Some(DeskOutcome::Answered { .. })) => {
                    existing.body == body.trim()
                }
                (DeskDecision::Close { reason }, Some(DeskOutcome::Closed { reason: was, .. })) => {
                    reason.as_deref().map(str::trim).filter(|r| !r.is_empty()) == was.as_deref()
                }
                _ => false,
            };
            if existing.from == Address::Speaker
                && existing.thread == Some(seq)
                && existing
                    .meta
                    .get(meta::DESK_PERSON)
                    .and_then(serde_json::Value::as_str)
                    == worker.is_none().then_some(me.person.as_str())
                && worker.is_none_or(|w| {
                    existing
                        .meta
                        .get(meta::ACTED_BY)
                        .and_then(serde_json::Value::as_str)
                        == Some(w.as_str())
                })
                && matches
                && let Some(outcome) = recorded
            {
                return Ok(outcome);
            }
            return Err(IpcError::bad_request(
                "the desk action id already names a different event",
            ));
        }
        // Not on the docket: whichever decision landed first settled it.
        let (on_desk, _) = self.docket_item(&committee, seq).await.map_err(|error| {
            if error.code != codes::BAD_REQUEST {
                return error;
            }
            IpcError::bad_request(self.locale.pick(
                "它已不在 desk 上：已经有人处理了（也许是 desk 上的 secretary）。",
                "It is no longer on the desk: it has been settled already (perhaps by a secretary working the desk).",
            ))
        })?;
        let asker = item.on_behalf_of.clone().unwrap_or(item.from.clone());
        let office = |event: NewEvent| {
            let event = event.with_meta(meta::ACTED_BY, serde_json::json!(actor));
            if worker.is_none() {
                event.with_meta(meta::DESK_PERSON, serde_json::json!(me.person))
            } else {
                event
            }
        };
        let source = |kind, body| {
            office(
                NewEvent::new(committee.clone(), kind, Address::Speaker, body)
                    .to(asker.clone())
                    .in_thread(seq)
                    .with_id(id.clone()),
            )
        };
        match decision {
            DeskDecision::Answer { body } => {
                self.desk_answerable(&on_desk)
                    .map_err(IpcError::bad_request)?;
                let body = body.trim();
                if body.is_empty() {
                    return Err(IpcError::bad_request(
                        self.locale.pick("回答不能为空。", "The answer is empty."),
                    ));
                }
                let posted = self
                    .post(source(Kind::Answer, body.to_owned()).with_meta(
                        meta::DESK_OUTCOME,
                        serde_json::json!({"kind": "answered", "by": worker.map_or(&me.person, SenatorName::name), "committee": committee, "seq": 0}),
                    ))
                    .await?;
                Ok(DeskOutcome::Answered {
                    committee,
                    seq: posted.seq,
                })
            }
            DeskDecision::Close { reason } => {
                self.desk_answerable(&on_desk)
                    .map_err(IpcError::bad_request)?;
                let reason = reason
                    .map(|r| r.trim().to_owned())
                    .filter(|r| !r.is_empty());
                let mut status =
                    senate_core::StatusPayload::new(senate_core::StatusState::Archived);
                status.reason = reason.clone();
                let event = office(
                    NewEvent::new(committee.clone(), Kind::Status, Address::Speaker, "")
                        .in_thread(seq)
                        .with_id(id.clone())
                        .with_meta(meta::STATUS, status.value()),
                )
                .with_meta(
                    meta::DESK_OUTCOME,
                    serde_json::json!({"kind": "closed", "by": worker.map_or(&me.person, SenatorName::name), "reason": reason, "committee": committee, "seq": 0}),
                );
                let posted = self.post(event).await?;
                Ok(DeskOutcome::Closed {
                    committee,
                    seq: posted.seq,
                    reason,
                })
            }
            DeskDecision::Forward | DeskDecision::ForwardAndAuthorize { .. } => {
                if matches!(decision, DeskDecision::ForwardAndAuthorize { .. })
                    && item.kind != Kind::Request
                {
                    return Err(IpcError::bad_request(
                        "execution authorization can only be attached to a request",
                    ));
                }
                let auth = match decision {
                    DeskDecision::ForwardAndAuthorize { note } => {
                        let note = note
                            .as_deref()
                            .map(str::trim)
                            .filter(|n| !n.is_empty())
                            .map(str::to_owned);
                        Some(senate_core::ExecutionAuthPayload {
                            authorized_by: me.person.clone(),
                            mode: senate_core::ExecutionAuthMode::Direct,
                            note,
                            target_event_id: None,
                        })
                    }
                    _ => None,
                };
                let target = self.desk_destination(&item).await?;
                let (_, _, outcome) = self
                    .desk_forward(
                        &me,
                        &actor,
                        &item,
                        DeskForward {
                            target,
                            id: &id,
                            auth,
                            initiated_by: None,
                        },
                    )
                    .await?;
                Ok(outcome)
            }
            DeskDecision::Refuse { reason } => {
                self.desk_destination(&item).await?;
                let reason = reason.trim();
                if reason.is_empty() {
                    return Err(IpcError::bad_request(
                        self.locale
                            .pick("请填写拒绝原因。", "A refusal reason is required."),
                    ));
                }
                // The answer is both the outcome and the audit record. Its
                // event ID makes the returned sequence replayable on retry.
                let destination = format!("{committee}::{asker}");
                let posted = self.post(source(Kind::Answer, reason.to_owned())
                    .with_meta(meta::DESK_OUTCOME, serde_json::json!({"kind":"refused","destination":destination,"committee":committee}))).await?;
                Ok(DeskOutcome::Refused {
                    destination,
                    committee,
                    seq: posted.seq,
                })
            }
        }
    }

    /// Deliver a desk item to its resolved destination as the person in
    /// person (`acted_by` the Speaker's seat, `desk_person` the person),
    /// with their direct execution authorization when given, and record the
    /// receipt in the asker's thread. `initiated_by` names the secretary that
    /// asked for the person's one-shot confirmation: audit only.
    pub(super) async fn desk_forward(
        &self,
        me: &Me,
        actor: &SenatorName,
        item: &Event,
        forward: DeskForward<'_>,
    ) -> Result<(Posted, Posted, DeskOutcome), IpcError> {
        let DeskForward {
            target,
            id,
            auth,
            initiated_by,
        } = forward;
        let committee = item.committee.clone();
        let seq = item.seq;
        let asker = item.on_behalf_of.clone().unwrap_or(item.from.clone());
        let office = |event: NewEvent| {
            let event = event
                .with_meta(meta::ACTED_BY, serde_json::json!(actor))
                .with_meta(meta::DESK_PERSON, serde_json::json!(me.person));
            match initiated_by {
                Some(secretary) => {
                    event.with_meta(meta::INITIATED_BY, serde_json::json!(secretary))
                }
                None => event,
            }
        };
        let delivery_id = EventId::derived(
            item.ts.timestamp_millis().cast_unsigned(),
            &format!("person-desk-forward:{}:{id}", item.id),
        );
        let origin = Origin {
            locator: self.locator_of(&committee, asker.clone()),
            thread: seq,
        };
        let mut outbound = office(
            NewEvent::new(
                target.committee,
                item.kind.clone(),
                Address::Speaker,
                item.body.clone(),
            )
            .to(target.address)
            .with_id(delivery_id)
            .with_meta(meta::ORIGIN, origin.value()),
        );
        if let Some(ref auth) = auth {
            outbound = outbound.with_meta(meta::EXECUTION_AUTH, auth.value());
        }
        if let Some(refs) = item.refs.clone() {
            outbound = outbound.with_refs(refs);
        }
        let delivered = self.post(outbound).await?;
        if delivered.duplicate {
            let stored = self
                .fetch_event(&delivered.committee, delivered.seq)
                .await?;
            if senate_core::ExecutionAuthPayload::of(&stored).as_ref() != auth.as_ref() {
                return Err(IpcError::bad_request(
                    "This forward ID already belongs to a different authorization",
                ));
            }
        }
        let destination = delivered
            .to
            .first()
            .map(|address| format!("{}::{address}", delivered.committee))
            .ok_or_else(|| {
                IpcError::internal("the Senate returned a receipt without a destination")
            })?;
        let outcome = DeskOutcome::Delivered {
            destination: destination.clone(),
            committee: delivered.committee.clone(),
            seq: delivered.seq,
        };
        let mut body = if auth.is_some() {
            self.locale.pick(
                format!(
                    "{} 批准转发并签发执行授权；已送达 {destination} #{}。",
                    me.person, delivered.seq
                ),
                format!(
                    "{} approved forwarding with direct execution authorization. Delivered to {destination} #{}.",
                    me.person, delivered.seq
                ),
            )
        } else {
            self.locale.pick(
                format!(
                    "{} 批准转发；已送达 {destination} #{}。",
                    me.person, delivered.seq
                ),
                format!(
                    "{} approved forwarding. Delivered to {destination} #{}.",
                    me.person, delivered.seq
                ),
            )
        };
        if item.kind == Kind::Request && auth.is_none() {
            body.push(' ');
            body.push_str(&format::forwarded_request_status(
                &delivered.committee,
                delivered.seq,
                false,
                self.locale,
            ));
        }
        let note = self
            .post(
                office(
                    NewEvent::new(committee.clone(), Kind::Note, Address::Speaker, body)
                        .to(asker)
                        .in_thread(seq)
                        .with_id(id.clone()),
                )
                .with_meta(meta::FORWARDED_TO, serde_json::json!(destination))
                .with_meta(meta::DESK_OUTCOME, serde_json::json!(outcome)),
            )
            .await
            .map_err(|error| {
                IpcError::new(
                    &error.code,
                    self.locale.pick(
                        format!(
                            "已送达 {destination} #{}，但回执未能记录：{}",
                            delivered.seq, error.message
                        ),
                        format!(
                            "Delivered to {destination} #{}, but recording the receipt failed. {}",
                            delivered.seq, error.message
                        ),
                    ),
                )
            })?;
        Ok((delivered, note, outcome))
    }
}
