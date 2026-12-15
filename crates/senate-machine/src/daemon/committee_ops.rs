use super::*;

/// A question or request an agent asks: see [`Shared::on_ask`].
pub(super) struct AskMessage {
    pub(super) to: Vec<Address>,
    pub(super) body: String,
    pub(super) refs: Option<Refs>,
    pub(super) id: Option<EventId>,
    pub(super) request: bool,
    pub(super) thread: Option<Seq>,
}

/// What the person says, as themself: see [`Shared::on_say`].
pub(super) struct SayMessage {
    pub(super) committee: Option<CommitteeId>,
    pub(super) kind: SayKind,
    pub(super) to: Vec<Address>,
    pub(super) at: Option<Locator>,
    pub(super) body: String,
    pub(super) thread: Option<Seq>,
    pub(super) id: Option<EventId>,
}

impl Shared {
    pub(super) fn resolve(&self, selector: &SessionSelector) -> Result<Session, IpcError> {
        self.resolve_with_activity(selector, true)
    }

    pub(super) fn resolve_with_activity(
        &self,
        selector: &SessionSelector,
        touch: bool,
    ) -> Result<Session, IpcError> {
        if let Some(companion) = self.companion_session(selector) {
            return Ok(companion);
        }
        if let Some(managed) = self.managed_acp_session(selector) {
            return Ok(managed);
        }
        let mut sessions = self.store.sessions().map_err(internal)?;
        sessions.retain(|session| !self.hosts.unpublished(&session.session_id));
        let below = match selector.claude_pid {
            Some(pid) => self.store.sessions_below(pid).map_err(internal)?,
            None => Vec::new(),
        };
        let by_id = selector
            .session_id
            .as_ref()
            .and_then(|id| sessions.iter().find(|s| &s.session_id == id));
        // `sessions()` is most recent first, so `find` picks the latest: the
        // pid a hook reported as Claude's, else a pid above a hook.
        let by_pid = || {
            let pid = selector.claude_pid?;
            sessions
                .iter()
                .filter(|s| s.runtime == Runtime::Claude)
                .find(|s| s.claude_pid == Some(pid))
                .or_else(|| {
                    sessions
                        .iter()
                        .find(|s| s.runtime == Runtime::Claude && below.contains(&s.session_id))
                })
        };
        let Some(session) = by_id.or_else(by_pid) else {
            return Err(IpcError::new(
                codes::NO_SESSION,
                self.locale.pick(
                    "这个会话还没有在 Senate bridge 登记。Senate 只服务它托管的会话和主动加入的会话：\
                     调用 join(committee) 为这个会话登记并加入委员会。如果 join 也这样回答，说明 bridge \
                     还没有收到这个会话的 SessionStart / UserPromptSubmit 钩子。检查守护进程，\
                     裸终端还需用 `senate setup install --yes` 启用全局集成。发送一条消息后重试。",
                    "This session is not registered with the Senate bridge. Senate serves the \
                     sessions it hosts and the ones that join: call join(committee) to register \
                     this session and join a committee. If join answers the same, the bridge has \
                     not heard this session's SessionStart / UserPromptSubmit hooks. Check the daemon. \
                     For bare terminals, opt in with `senate setup install --yes`. Then send any prompt in this \
                     session and try again.",
                ),
            ));
        };
        if touch {
            self.store
                .touch_session(&session.session_id)
                .map_err(internal)?;
        }
        Ok(session.clone())
    }

    pub(super) fn bound(&self, session: &Session) -> Result<CommitteeId, IpcError> {
        session.committee().cloned().ok_or_else(|| {
            // The branch convention is a way to bind only when it is on.
            let branch = self.convention.as_ref().map(|naming| {
                naming
                    .developer(
                        &CommitteeId::new("committee")
                            .unwrap_or_else(|_| unreachable!("a valid id")),
                        &self.config.person,
                    )
                    .replace("/committee/", "/<committee>/")
            });
            IpcError::new(
                codes::NOT_JOINED,
                match self.locale {
                    Locale::Zh => format!(
                        "这个会话没有加入任何 Senate 委员会。请你的用户在这个工作区里运行 \
                         `senate join <committee>`（写入 `.senate/committee`）{}，\
                         或者调用 join(committee) 只为这个会话加入。",
                        branch
                            .map(|b| format!("，或者改在 `{b}` 分支上工作"))
                            .unwrap_or_default()
                    ),
                    Locale::En => format!(
                        "This session is not joined to a Senate committee. Ask your user to run \
                         `senate join <committee>` in this worktree (it writes \
                         `.senate/committee`){}, or call join(committee) to join for this \
                         session only.",
                        branch
                            .map(|b| format!(", or to work on a `{b}` branch"))
                            .unwrap_or_default()
                    ),
                },
            )
        })
    }

    /// Append, turning the server's `ambiguous_recipient` into an error that
    /// carries the candidates and tells the asker how to choose.
    pub(super) async fn post(&self, event: NewEvent) -> Result<Posted, IpcError> {
        self.post_receipt(event).await.map(|(posted, _)| posted)
    }

    pub(super) async fn post_receipt(
        &self,
        event: NewEvent,
    ) -> Result<(Posted, Option<senate_core::joint::JointProvenance>), IpcError> {
        approval_guard::check_person_author(
            event.from == self.person() || self.people().is_person_address(&event.from),
        )?;
        let event = if self.api.uses_local_transport() {
            approval_guard::annotate_origin(event)
        } else {
            event
        };
        let r = match self.api.append(&event).await {
            Ok(r) => r,
            Err(e) => {
                if let Some(candidates) = e.ambiguous_candidates() {
                    return Err(IpcError::ambiguous(
                        ambiguous_message(candidates, self.locale),
                        candidates.to_vec(),
                    ));
                }
                return Err(server_error(e));
            }
        };
        if !r.duplicate {
            // An agent that writes in a thread has acted on what it was
            // handed there.
            self.note_acted(&r.event);
            self.observe_route(
                &r.event.committee,
                r.event.seq,
                None,
                senate_observe_protocol::RoutePhase::Received,
                None,
            );
            self.observe_route(
                &r.event.committee,
                r.event.seq,
                None,
                senate_observe_protocol::RoutePhase::Filed,
                None,
            );
        }
        let joint = senate_core::joint::JointProvenance::of(&r.event);
        Ok((
            Posted {
                intended: senate_core::locator::intended(&r.event),
                notes: self.recipient_notes(&r.event).await,
                committee: r.event.committee,
                seq: r.event.seq,
                to: r.event.to,
                thread: r.event.thread,
                duplicate: r.duplicate,
                unseen_escalation: None,
            },
            joint,
        ))
    }

    /// The agents a message just sent is for that have no session open, so
    /// its receipt says that it waits ([`RecipientNote`]). Here those are
    /// the agents it is addressed to and the chair, when it is to `chair`;
    /// on another committee, the seat a cross-committee discussion is with.
    /// A person is left out: they read when they read. Best effort: when
    /// the server does not say in time, the receipt says nothing.
    pub(super) async fn recipient_notes(&self, event: &Event) -> Vec<RecipientNote> {
        if !matches!(
            event.kind,
            Kind::Question | Kind::Request | Kind::Answer | Kind::Note
        ) {
            return Vec::new();
        }
        let mut seats: Vec<(CommitteeId, SenatorName, Locator)> = Vec::new();
        for address in &event.to {
            let agent = match address {
                Address::Chair => self.current_chair(&event.committee).await,
                other => self.people().as_agent(other).cloned(),
            };
            if let Some(agent) = agent {
                let who = Locator::from(Address::senator(&agent));
                seats.push((event.committee.clone(), agent, who));
            }
        }
        // A cross-committee discussion's first message names the chair it
        // was pinned to; a reply in one, the seat it went to. Anything
        // else meant for a seat elsewhere is on the Speaker's desk, not
        // waiting on that seat.
        let peer = event
            .is_chair_discussion()
            .then(|| {
                event
                    .meta
                    .get(meta::CHAIR_DISCUSSION)
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<Locator>().ok())
                    .or_else(|| senate_core::locator::intended(event))
            })
            .flatten();
        if let Some(peer) = peer
            && let (Some(committee), Some(agent)) = (peer.committee(), peer.address().as_senator())
        {
            seats.push((committee.clone(), agent.clone(), peer.clone()));
        }
        let mut notes = Vec::new();
        let mut pages: HashMap<CommitteeId, Option<api::PresencePage>> = HashMap::new();
        for (committee, agent, who) in seats {
            if !pages.contains_key(&committee) {
                let page =
                    tokio::time::timeout(RECIPIENT_NOTE_TIMEOUT, self.api.presence(&committee))
                        .await
                        .ok()
                        .and_then(Result::ok);
                pages.insert(committee.clone(), page);
            }
            let Some(Some(page)) = pages.get(&committee) else {
                continue;
            };
            // Only what the server knows: a seat it has no presence for
            // is not claimed to be away. Every state but online is one
            // without a session: taken over (the Speaker may answer for it
            // within moments of the question) and reassigned too.
            let Some(presence) = page.agents.iter().find(|p| p.agent == agent) else {
                continue;
            };
            let away = presence.state != senate_core::PresenceState::Online;
            if away && !notes.iter().any(|n: &RecipientNote| n.who == who) {
                notes.push(RecipientNote {
                    who,
                    away: true,
                    last_seen: presence.last_seen,
                    paused: presence.paused,
                    chair_now: None,
                });
            }
        }
        notes
    }

    pub(super) async fn on_ask(
        &self,
        selector: &SessionSelector,
        ask: AskMessage,
    ) -> Result<Posted, IpcError> {
        let AskMessage {
            to,
            body,
            refs,
            id,
            request,
            thread,
        } = ask;
        let session = self.resolve(selector)?;
        let committee = self.bound(&session)?;
        routing::check_ask_recipients(&to, &self.people(), self.locale)
            .map_err(IpcError::bad_request)?;
        let me = Address::senator(&session.agent);
        if to.contains(&me) {
            return Err(IpcError::bad_request(match self.locale {
                Locale::Zh => format!("{} 就是这个会话自己；请问队友的 agent", me.in_text()),
                Locale::En => format!(
                    "{} is this session's own agent; ask a teammate's agent instead",
                    me.in_text()
                ),
            }));
        }
        if body.trim().is_empty() {
            return Err(IpcError::bad_request("`body` is empty"));
        }
        let mut to = to;
        self.check_senators(&mut to, &committee).await?;
        let mut refs = refs.unwrap_or_default();
        if refs.branch.is_none() {
            refs.branch = session.branch.clone();
        }
        let kind = if request {
            Kind::Request
        } else {
            Kind::Question
        };
        // A follow-up goes in its thread's root: it reopens an answered
        // thread, where an `answer` from its opener would settle it.
        let root = match thread {
            Some(seq) => Some(self.task_root(&committee, seq).await?.seq),
            None => None,
        };
        let mut event = NewEvent::new(committee, kind, me, body)
            .with_to(to)
            .with_refs(refs);
        if let Some(root) = root {
            event = event.in_thread(root);
        }
        if let Some(id) = id {
            event = event.with_id(id);
        }
        self.post(event).await
    }

    /// An API error from a page read, after noting the epoch it names.
    pub(super) async fn page_error(&self, e: ApiClientError) -> IpcError {
        self.note_epoch(e.epoch()).await;
        server_error(e)
    }

    /// Inspect the log and queue without performing intake, resetting an epoch,
    /// touching a session, or advancing either kind of read cursor.
    pub(super) async fn receipt(
        &self,
        committee: &CommitteeId,
        seq: Seq,
    ) -> Result<ipc::EventReceipt, IpcError> {
        let missing = || {
            IpcError::bad_request(match self.locale {
                Locale::Zh => format!("{committee} 没有 seq {seq} 的事件。"),
                Locale::En => format!("No event recorded at seq {seq} on {committee}."),
            })
        };
        let before = seq.0.checked_sub(1).ok_or_else(missing)?;
        let page = match self.api.events(committee, Seq(before), Some(1)).await {
            Ok(page) => page,
            Err(e) if e.is_cursor_ahead() => return Err(missing()),
            Err(e) => return Err(server_error(e)),
        };
        let value = page.events.into_iter().next().ok_or_else(missing)?;
        let event = match client::decode_event(value) {
            Decoded::Event(e) if e.seq == seq => e,
            Decoded::Undecodable { error, .. } => return Err(IpcError::bad_request(error)),
            _ => return Err(missing()),
        };
        let local_deliveries = self.store.local_deliveries(&event).map_err(internal)?;
        Ok(ipc::EventReceipt {
            committee: event.committee,
            seq,
            id: event.id,
            thread: event.thread.unwrap_or(seq),
            kind: event.kind,
            from: event.from,
            to: event.to,
            local_deliveries,
        })
    }

    /// One stored event, read as `GET .../events?after=<seq-1>&limit=1`.
    pub(super) async fn fetch_event(
        &self,
        committee: &CommitteeId,
        seq: Seq,
    ) -> Result<Event, IpcError> {
        let not_found =
            || IpcError::bad_request(format!("there is no event with seq {seq} in {committee}"));
        let Some(before) = seq.0.checked_sub(1) else {
            return Err(not_found());
        };
        let page = match self.api.events(committee, Seq(before), Some(1)).await {
            Ok(page) => page,
            // `seq - 1` is beyond the head: there is no such event.
            Err(e) if e.is_cursor_ahead() => {
                self.note_epoch(e.epoch()).await;
                return Err(not_found());
            }
            Err(e) => return Err(self.page_error(e).await),
        };
        self.note_epoch(page.epoch.as_deref()).await;
        let Some(value) = page.events.into_iter().next() else {
            return Err(not_found());
        };
        match client::decode_event(value) {
            Decoded::Event(e) if e.seq == seq => Ok(*e),
            Decoded::Undecodable {
                seq: Some(found),
                error,
            } if found == seq => Err(IpcError::bad_request(format!(
                "event {seq} in {committee} cannot be read by this bridge ({error})"
            ))),
            _ => Err(not_found()),
        }
    }

    /// The session a request names, if any, and the committee it acts on:
    /// `committee` when given (then no session is needed: the desktop app has
    /// none), else the session's bound one.
    pub(super) fn session_and_committee(
        &self,
        selector: &SessionSelector,
        committee: Option<CommitteeId>,
    ) -> Result<(Option<Session>, CommitteeId), IpcError> {
        match committee {
            Some(committee) => {
                let session = if selector.session_id.is_some() {
                    Some(self.resolve(selector)?)
                } else if selector.claude_pid.is_some() {
                    self.resolve(selector).ok()
                } else {
                    None
                };
                Ok((session, committee))
            }
            None => {
                let session = self.resolve(selector)?;
                let committee = self.bound(&session)?;
                Ok((Some(session), committee))
            }
        }
    }

    /// Who speaks in a request that may come without a session: the
    /// person (`as_person`), else the session's agent, else the agent the
    /// request names or the only one on the committee
    /// ([`Shared::agent_without_session`]).
    pub(super) fn speaker_for(
        &self,
        session: Option<&Session>,
        committee: &CommitteeId,
        acting: &Acting,
    ) -> Result<Address, IpcError> {
        if acting.as_person {
            if session.is_some_and(Self::is_managed_acp) {
                return Err(IpcError::bad_request(
                    "A managed ACP seat may only act as its configured senator.",
                ));
            }
            return Ok(self.person());
        }
        let agent = match session {
            Some(s) => s.agent.clone(),
            None => self.agent_without_session(committee, acting.agent.as_ref())?,
        };
        Ok(Address::senator(&agent))
    }

    pub(super) async fn on_answer(
        &self,
        selector: &SessionSelector,
        thread: Seq,
        body: String,
        id: Option<EventId>,
        acting: Acting,
    ) -> Result<Posted, IpcError> {
        let (session, committee) =
            self.session_and_committee(selector, acting.committee.clone())?;
        if body.trim().is_empty() {
            return Err(IpcError::bad_request("`body` is empty"));
        }
        let root = self.task_root(&committee, thread).await?;
        // A standing order's run, kept for [`Shared::settle_advisory_run`].
        let order_run = senate_core::standing_order::OrderRunPayload::of(&root)
            .is_some()
            .then(|| root.clone());
        let thread = root.seq;
        let asker = root
            .on_behalf_of
            .clone()
            .unwrap_or_else(|| root.from.clone());
        let companion = session.as_ref().is_some_and(Self::is_companion);
        if companion && acting.as_person {
            return Err(IpcError::bad_request(
                "a companion session answers as the agent",
            ));
        }
        if companion
            && lock(&self.companion)
                .as_ref()
                .is_some_and(|c| c.root != thread)
        {
            return Err(IpcError::bad_request(
                "a companion session answers only the question it was started for",
            ));
        }
        let from = self.speaker_for(session.as_ref(), &committee, &acting)?;
        // A discussion opened here with another committee's chair stays
        // with whoever chaired it then: which committee that is.
        let opened_with_chair_of = (root.is_chair_discussion() && root.from == from)
            .then(|| senate_core::locator::intended(&root))
            .flatten()
            .filter(|target| target.address() == &Address::Chair)
            .and_then(|target| target.committee().cloned());
        let seen = self.seen_before(&committee, &[thread])?;
        let to = if companion || from != asker {
            let mut to = vec![asker];
            // A person's reply also answers whoever put the thread to them
            // and is waiting on their word: the escalation in force, when
            // they had seen it (one written before it does not end it).
            if acting.as_person
                && let Some(by) = self
                    .escalated_to_person_by(&committee, &root, seen_in(&seen, thread))
                    .await?
                && !to.contains(&by)
            {
                to.push(by);
            }
            to
        } else if root.is_chair_discussion() && root.from == from {
            // A discussion started here has a server-pinned peer on the
            // other committee and no local recipient.
            Vec::new()
        } else {
            let (_, events) = self.thread_events(&committee, root).await?;
            let mut to = self.thread_participants(&events, &from, false);
            if acting.as_person
                && let Some(root_event) = events.first()
                && let Some(by) = self
                    .escalated_to_person_by(&committee, root_event, seen_in(&seen, thread))
                    .await?
                && !to.contains(&by)
            {
                to.push(by);
            }
            if to.contains(&Address::Chair)
                && self.current_chair(&committee).await.as_ref() == from.as_senator()
            {
                to.retain(|address| *address != Address::Chair);
            }
            if to.contains(&Address::Speaker) && self.desk_pusher().as_ref() == from.as_senator() {
                to.retain(|address| *address != Address::Speaker);
            }
            if to.is_empty() {
                return Err(IpcError::bad_request(self.locale.pick(
                    format!(
                        "委员会 `{committee}` 的 thread {thread} 中没有其他参与者可以接收回复。"
                    ),
                    format!(
                        "There is nobody else to reply to in thread {thread} on `{committee}`."
                    ),
                )));
            }
            to
        };
        // The companion is a secretary of the agent: its answer is the
        // agent's, given by its secretary.
        let (from, behalf) = match (companion, from) {
            (true, principal) => (
                Address::senator(&self.companion_config.name),
                Some(principal),
            ),
            (false, from) => (from, None),
        };
        // Delivered work handed over for acceptance says so to its owner
        // ([`format::ACCEPTANCE_META`]).
        let acceptance = match session.as_ref().filter(|_| !acting.as_person && !companion) {
            Some(s) => {
                self.awaiting_acceptance_by(&committee, thread, &s.agent, &to)
                    .await
            }
            None => None,
        };
        // A session's answer on an advisory standing-order run settles
        // the run ([`Shared::settle_advisory_run`]).
        let settles = (!acting.as_person && !companion && session.is_some() && order_run.is_some())
            .then(|| body.clone());
        let mut event = NewEvent::new(committee, Kind::Answer, from, body)
            .with_to(to)
            .in_thread(thread);
        if let Some(owner) = acceptance {
            event = event.with_meta(
                format::ACCEPTANCE_META,
                serde_json::json!(owner.to_string()),
            );
        }
        if acting.as_person {
            event = event.with_meta(meta::SEEN, serde_json::json!(seen_in(&seen, thread).0));
        }
        if let Some(principal) = behalf {
            // Registered before it speaks for the agent: the server takes
            // an answer on an agent's behalf only from its secretary.
            if let Address::Senator(agent) = &principal {
                lock(&self.companion_registered).remove(agent);
                self.register_companion(agent).await;
            }
            event = event
                .on_behalf_of(principal)
                .with_meta(meta::TAKEOVER, serde_json::json!(true));
        }
        if let Some(id) = id {
            event = event.with_id(id);
        }
        let mut posted = self.post(event).await?;
        if let (Some(answer), Some(run)) = (settles, order_run) {
            self.settle_advisory_run(&run, &answer).await;
        }
        if let Some(there) = opened_with_chair_of {
            self.note_chair_changed(&mut posted, &there).await;
        }
        if companion && let Some(c) = lock(&self.companion).as_mut() {
            c.answered = true;
        }
        if acting.as_person {
            posted.unseen_escalation = self.mark_after_speaking(&posted, &[thread], &seen).await?;
        }
        Ok(posted)
    }

    /// The acceptance owner among `to` when `agent`'s thread `root` waits
    /// on acceptance ([`senate_core::WaitsOn::Acceptance`]). Best effort:
    /// an answer is not held up, or refused, for want of it.
    async fn awaiting_acceptance_by(
        &self,
        committee: &CommitteeId,
        root: Seq,
        agent: &SenatorName,
        to: &[Address],
    ) -> Option<Address> {
        let page = tokio::time::timeout(
            RECIPIENT_NOTE_TIMEOUT,
            self.api.threads(committee, Some(agent)),
        )
        .await
        .ok()?
        .ok()?;
        let thread = page.threads.into_iter().find(|t| t.root == root)?;
        match thread.waits()? {
            senate_core::WaitsOn::Acceptance { owner }
                if owner == Address::Chair || to.contains(&owner) =>
            {
                Some(owner)
            }
            _ => None,
        }
    }

    /// The agent whose escalation to this bridge's person is in force on
    /// the thread of `root`, when the person has seen it (`seen` at or
    /// above it): their reply is the word that agent waits on. `None` when
    /// nothing is escalated to them, it came from the Speaker or a person,
    /// or the reply crossed it.
    async fn escalated_to_person_by(
        &self,
        committee: &CommitteeId,
        root: &Event,
        seen: Seq,
    ) -> Result<Option<Address>, IpcError> {
        let (_, mut events) = self.thread_events(committee, root.clone()).await?;
        events.sort_by_key(|e| e.seq);
        let people = self.people();
        let mut board = senate_core::TaskBoard::new(people.clone());
        for event in &events {
            board.observe(event);
        }
        let Some(escalation) = board.get(root.seq).and_then(|t| t.escalation.as_ref()) else {
            return Ok(None);
        };
        if escalation.to != self.config.person || escalation.seq > seen {
            return Ok(None);
        }
        Ok(people
            .as_agent(&escalation.by)
            .map(|_| escalation.by.clone()))
    }

    /// A reply in a discussion opened with the chair of `there` went to the
    /// senator who chaired it when it began. When someone else chairs it
    /// now, the receipt says so ([`RecipientNote::chair_now`]): the reply
    /// is delivered as before, and the sender knows to ask the chair
    /// afresh. Best effort, like the rest of the notes.
    async fn note_chair_changed(&self, posted: &mut Posted, there: &CommitteeId) {
        let Some(peer) = posted.intended.clone() else {
            return;
        };
        let Some(then) = peer.address().as_senator() else {
            return;
        };
        let chair = tokio::time::timeout(RECIPIENT_NOTE_TIMEOUT, self.api.chair(there))
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|info| info.chair);
        let Some(now) = chair.filter(|now| now != then) else {
            return;
        };
        match posted.notes.iter_mut().find(|note| note.who == peer) {
            Some(note) => note.chair_now = Some(now),
            None => posted.notes.push(RecipientNote {
                who: peer,
                away: false,
                last_seen: None,
                paused: false,
                chair_now: Some(now),
            }),
        }
    }

    /// The root of the thread `thread` is in (a message inside a thread
    /// names its root).
    pub(super) async fn task_root(
        &self,
        committee: &CommitteeId,
        thread: Seq,
    ) -> Result<Event, IpcError> {
        let event = self.fetch_event(committee, thread).await?;
        match event.thread {
            Some(root) if root != event.seq => self.fetch_event(committee, root).await,
            _ => Ok(event),
        }
    }

    pub(super) fn status_event(
        committee: CommitteeId,
        from: Address,
        root: Seq,
        status: &StatusPayload,
        id: Option<EventId>,
    ) -> NewEvent {
        let event = NewEvent::new(committee, Kind::Status, from, "")
            .in_thread(root)
            .with_meta(meta::STATUS, status.value());
        match id {
            Some(id) => event.with_id(id),
            None => event,
        }
    }

    pub(super) async fn on_task(
        &self,
        selector: &SessionSelector,
        thread: Seq,
        mut status: StatusPayload,
        id: Option<EventId>,
        acting: Acting,
        receipt: Option<crate::ipc::TaskReceipt>,
    ) -> Result<Posted, IpcError> {
        let (session, committee) =
            self.session_and_committee(selector, acting.committee.clone())?;
        if status.takeover.is_some() || status.escalated_to.is_some() {
            return Err(IpcError::bad_request(
                "use escalate to hand a thread to a person; only people take one over",
            ));
        }
        status.check().map_err(IpcError::bad_request)?;
        let root = self.task_root(&committee, thread).await?;
        // The asker archiving its own thread (not addressed to it) does not
        // take it on: it becomes no owner of it.
        let asker_only = session.as_ref().is_some_and(|s| {
            let me = Address::senator(&s.agent);
            !root.to.contains(&me) && (root.from == me || root.on_behalf_of.as_ref() == Some(&me))
        });
        let owner = session
            .as_ref()
            .filter(|_| !acting.as_person && !asker_only)
            .map(|session| {
                status.session = Some(session.session_id.clone());
                TaskOwner {
                    agent: session.agent.clone(),
                    session: session.session_id.clone(),
                }
            });
        let from = self.speaker_for(session.as_ref(), &committee, &acting)?;
        let mut event = Self::status_event(committee.clone(), from, root.seq, &status, id);
        if let Some(crate::ipc::TaskReceipt::Action(input)) = receipt {
            event = self.with_action_receipt(event, &root, input)?;
        } else if let Some(crate::ipc::TaskReceipt::Batch(input)) = receipt {
            // The runner's report names the dispatch exactly as its root
            // does; only the dispatch's execution seat makes one.
            let receipt = senate_core::BatchReceipt::for_dispatch(
                &root,
                input.phase,
                input.run_id,
                input.evidence_ref,
            )
            .filter(|r| r.matches(&event.from, event.on_behalf_of.is_some(), &root))
            .ok_or_else(|| {
                IpcError::bad_request(self.locale.pick(
                    "批次回执只能由该批次请求的执行席位本身在其 thread 里给出",
                    "a batch receipt is given only by the dispatch's own execution seat, in its thread",
                ))
            })?;
            receipt.check().map_err(IpcError::bad_request)?;
            event = event.with_meta(meta::BATCH_RECEIPT, receipt.value());
        }
        let posted = self.post(event).await?;
        if let Some(owner) = owner {
            self.store
                .set_owner(&committee, root.seq, &owner)
                .map_err(internal)?;
        }
        Ok(posted)
    }

    /// `event` (a status in the thread of `root`) carrying the seat's
    /// [`senate_core::ActionReceipt`] on the action dispatch `root`, under
    /// the receipt's derived id: refused unless `root` is an action
    /// dispatch and the event's sender is its one addressee.
    fn with_action_receipt(
        &self,
        event: NewEvent,
        root: &Event,
        input: crate::ipc::ActionReceiptInput,
    ) -> Result<NewEvent, IpcError> {
        let receipt = senate_core::ActionReceipt::for_dispatch(
            root,
            input.phase,
            input.evidence_ref,
            input.detail,
        )
        .ok_or_else(|| {
            IpcError::bad_request(self.locale.pick(
                "action_receipt 只能用在 action_dispatch 请求的 thread 上；这个 thread 的根不是",
                "action_receipt goes only on the thread of an action_dispatch request; this thread's root is not one",
            ))
        })?;
        receipt.check().map_err(IpcError::bad_request)?;
        if !receipt.matches(
            &event.from,
            event.on_behalf_of.is_some(),
            event.source.is_some(),
            root,
        ) {
            return Err(IpcError::bad_request(self.locale.pick(
                "动作回执只能由该派发请求指定的执行席位本身给出",
                "an action receipt is given only by the seat the dispatch is addressed to, as itself",
            )));
        }
        let id = senate_core::ActionReceipt::event_id(&root.id, receipt.phase);
        Ok(event
            .with_id(id)
            .with_meta(meta::ACTION_RECEIPT, receipt.value()))
    }

    /// The session's agent hands a thread on: to `to`, a person, or with
    /// no `to` one step up ([`Shared::escalate_up`]).
    pub(super) async fn on_escalate(
        &self,
        selector: &SessionSelector,
        thread: Seq,
        to: Option<Name>,
        reason: Option<String>,
        id: Option<EventId>,
    ) -> Result<EscalateReply, IpcError> {
        let session = self.resolve(selector)?;
        let committee = self.bound(&session)?;
        let root = self.task_root(&committee, thread).await?;
        let Some(to) = to else {
            return self
                .escalate_up(&session, committee, &root, reason, id)
                .await;
        };
        // A name is flat: whether it is a person is the Senate's people's
        // to say (once `/v1/me` has named them).
        let known = lock(&self.senate)
            .as_ref()
            .map(|(_, people)| people.handles().any(|h| h == &to));
        if known == Some(false) {
            return Err(IpcError::bad_request(not_a_person(&to, self.locale)));
        }
        self.escalate_to_person(&session, committee, &root, to, reason, id)
            .await
    }

    pub(super) async fn on_thread_mutate(
        &self,
        selector: &SessionSelector,
        committee: CommitteeId,
        thread: Seq,
        id: EventId,
        operation: api::ThreadOperation,
    ) -> Result<Posted, IpcError> {
        let from = if selector == &SessionSelector::default() {
            self.person()
        } else {
            let session = self.resolve(selector)?;
            let secretary = if operation.requires_execution_authority() {
                self.holds_execution_proxy(&session.agent).await
            } else {
                false
            };
            if operation.requires_execution_authority() && !secretary {
                return Err(IpcError::new(
                    codes::NOT_A_PERSON,
                    "execution authority requires a person or an active Desk Secretary proxy",
                ));
            }
            if !secretary && self.bound(&session)? != committee {
                return Err(IpcError::bad_request(
                    "operate on a thread in your bound committee",
                ));
            }
            Address::senator(&session.agent)
        };
        self.post(operation.append_command(committee, from, thread, id))
            .await
    }

    pub(super) async fn on_take(
        &self,
        selector: &SessionSelector,
        thread: Seq,
        id: Option<EventId>,
        committee: Option<CommitteeId>,
    ) -> Result<Posted, IpcError> {
        let (_, committee) = self.session_and_committee(selector, committee)?;
        let root = self.task_root(&committee, thread).await?;
        // A person takes a thread over; the takeover is the field, and the
        // log stores no words for it (they are rendered when shown).
        let mut status = StatusPayload::new(senate_core::StatusState::Suspended);
        status.takeover = Some(self.config.person.clone());
        let event = Self::status_event(committee.clone(), self.person(), root.seq, &status, id);
        let posted = self.post(event).await?;
        // The stream brings the same status back; cancelling now closes the
        // gap before it arrives, for every agent of this bridge.
        self.store
            .cancel(None, &committee, root.seq, true, "takeover")
            .map_err(internal)?;
        self.mark_seen_all(&committee, &[root.seq], posted.seq)?;
        Ok(posted)
    }

    /// The events of the thread `seq` is in, root first, in seq order, and
    /// the roots of the threads they are in. Pages the log from the root on
    /// and keeps the thread's own events, and those of a thread the Speaker
    /// relayed it into (`meta.relayed_from`: a question put to the Speaker
    /// to pick an agent is answered in the relay's thread).
    pub(super) async fn thread_events(
        &self,
        committee: &CommitteeId,
        root: Event,
    ) -> Result<(Vec<Seq>, Vec<Event>), IpcError> {
        let mut roots = vec![root.seq];
        let mut after = root.seq;
        let mut events = vec![root];
        loop {
            let page = match self.api.events(committee, after, Some(api::MAX_PAGE)).await {
                Ok(page) => page,
                Err(e) => return Err(self.page_error(e).await),
            };
            self.note_epoch(page.epoch.as_deref()).await;
            let Some(last) = page.events.iter().filter_map(client::seq_of).max() else {
                break;
            };
            for value in page.events {
                let Decoded::Event(e) = client::decode_event(value) else {
                    continue;
                };
                let relayed = e.thread.is_none()
                    && e.meta
                        .get(meta::RELAYED_FROM)
                        .and_then(serde_json::Value::as_u64)
                        .is_some_and(|from| roots.contains(&Seq(from)));
                if relayed {
                    roots.push(e.seq);
                    events.push(*e);
                } else if e.thread.is_some_and(|t| roots.contains(&t)) {
                    events.push(*e);
                }
            }
            after = last;
            if !page.has_more {
                break;
            }
        }
        Ok((roots, events))
    }

    /// Authors and addressees other than the speaker. A person's implicit
    /// reply includes addressees of earlier replies. An agent following up
    /// its own root includes only root addressees and authors.
    fn thread_participants(
        &self,
        events: &[Event],
        speaker: &Address,
        include_reply_addressees: bool,
    ) -> Vec<Address> {
        let mut out: Vec<Address> = Vec::new();
        for e in events {
            let addressees = if include_reply_addressees || e.thread.is_none() {
                e.to.as_slice()
            } else {
                &[]
            };
            let named = std::iter::once(&e.from)
                .chain(e.on_behalf_of.iter())
                .chain(addressees);
            for a in named {
                let routable = matches!(a, Address::Senator(_))
                    || (!include_reply_addressees
                        && (matches!(
                            a,
                            Address::Chair | Address::Child { .. } | Address::Guest(_)
                        ) || (*a == Address::Speaker && addressees.contains(a))));
                if routable && a != speaker && !out.contains(a) {
                    out.push(a.clone());
                }
            }
        }
        if out.is_empty()
            && events
                .iter()
                .any(|e| e.from == Address::Speaker || e.to.contains(&Address::Speaker))
        {
            out.push(Address::Speaker);
        }
        out
    }

    /// The person speaks, as themself: a question, note or request, in a
    /// thread of their choosing or a new one.
    pub(super) async fn on_say(
        &self,
        selector: &SessionSelector,
        say: SayMessage,
    ) -> Result<Posted, IpcError> {
        let SayMessage {
            committee,
            kind,
            mut to,
            at,
            body,
            thread,
            id,
        } = say;
        let (_, mut committee) = self.session_and_committee(selector, committee)?;
        if body.trim().is_empty() {
            return Err(IpcError::bad_request("`body` is empty"));
        }
        // A qualified name is resolved below; a bare one is checked after.
        let bare = at.is_none();
        if let Some(at) = at {
            // A person's message to a seat elsewhere is delivered directly,
            // on the committee the name resolves to.
            if thread.is_some() {
                return Err(IpcError::bad_request(
                    "a reply stays in its thread; a qualified name starts a new one",
                ));
            }
            let (level, there, address) = self.resolve_seat(&at, &committee).await?;
            if level > 0 {
                // A seat in the Senate above: posted there directly, as the
                // person (their token there).
                return self.say_above(there, kind, address, body, id).await;
            }
            committee = there;
            to = vec![address];
        }
        if let Some(bad) = to.iter().find(|a| {
            !matches!(
                a,
                Address::Senator(_) | Address::AnyAgent | Address::Speaker | Address::Chair
            )
        }) {
            return Err(IpcError::bad_request(format!(
                "a person writes to a senator, `senator::*`, `chair` or `speaker`, not {}",
                bad.in_text()
            )));
        }
        if bare {
            self.check_senators(&mut to, &committee).await?;
        }
        let mut spoke_in = Vec::new();
        let thread = match thread {
            Some(seq) => {
                let root = self.task_root(&committee, seq).await?;
                let (roots, events) = self.thread_events(&committee, root).await?;
                if to.is_empty() {
                    to = self.thread_participants(&events, &self.person(), true);
                }
                // Where the agent that took it works: the latest relay's
                // thread when the Speaker relayed it, else its own.
                let last = roots.last().copied();
                spoke_in = roots;
                last
            }
            None => None,
        };
        if to.is_empty() && kind != SayKind::Note {
            return Err(IpcError::bad_request(
                "a question or request needs someone to ask",
            ));
        }
        let seen = self.seen_before(&committee, &spoke_in)?;
        let mut event =
            NewEvent::new(committee, kind.event_kind(), self.person(), body).with_to(to);
        if let Some(root) = thread {
            // What they had been shown of this thread when they spoke: a
            // fact in the log, so an escalation they had not seen is not
            // ended by words written before it.
            event = event
                .in_thread(root)
                .with_meta(meta::SEEN, serde_json::json!(seen_in(&seen, root).0));
        }
        if let Some(id) = id {
            event = event.with_id(id);
        }
        let mut posted = self.post(event).await?;
        posted.unseen_escalation = self.mark_after_speaking(&posted, &spoke_in, &seen).await?;
        Ok(posted)
    }

    /// The person records a decision (the human's gavel): a `decision`
    /// event on `committee` in their own name, in the thread `thread`
    /// belongs to when given. Only the person writes one: the caller was
    /// checked to be no agent, [`Self::post`] checks the origin of a write
    /// in the person's name, and the server refuses a decision from an
    /// agent.
    pub(super) async fn on_record_decision(
        &self,
        committee: CommitteeId,
        thread: Option<Seq>,
        summary: String,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        let summary = summary.trim();
        if summary.is_empty() {
            return Err(IpcError::bad_request(
                self.locale
                    .pick("决定的内容为空", "the decision's summary is empty"),
            ));
        }
        let mut event = NewEvent::new(
            committee.clone(),
            Kind::Decision,
            self.person(),
            summary.to_owned(),
        );
        if let Some(seq) = thread {
            let root = self.task_root(&committee, seq).await?;
            event = event.in_thread(root.seq);
        }
        if let Some(id) = id {
            event = event.with_id(id);
        }
        self.post(event).await
    }

    /// Each senator named in `to`, written on `committee`, must be one: a
    /// person, a seated agent or an alias (resolved to the agent it stands
    /// for). Otherwise the message would wait for someone who does not
    /// exist (a mistyped name, or a prefix of a session's id); the server's
    /// refusal names the closest senators.
    async fn check_senators(
        &self,
        to: &mut [Address],
        committee: &CommitteeId,
    ) -> Result<(), IpcError> {
        for address in to.iter_mut() {
            if matches!(address, Address::Senator(_)) {
                let (level, there, resolved) = self
                    .resolve_seat(&Locator::here(address.clone()), committee)
                    .await?;
                if level == 0 && &there == committee {
                    *address = resolved;
                }
            }
        }
        Ok(())
    }

    /// Open `committee` on the server when it has no event there yet: one
    /// note from the person, with an id derived from the committee and the
    /// person, so a repeated join never posts it twice. When `private` is
    /// true, atomically creates the committee via `PUT .../visibility` so it
    /// is never briefly public.
    pub(super) async fn on_open_committee(
        &self,
        committee: CommitteeId,
        private: bool,
    ) -> Result<ipc::OpenCommitteeReply, IpcError> {
        let me = self.api.me().await.map_err(server_error)?;
        if me.committees.contains(&committee) {
            return Ok(ipc::OpenCommitteeReply { opened: None });
        }
        if me.archived.contains(&committee) {
            return Err(IpcError::bad_request(archived_refusal(
                &committee,
                self.locale,
            )));
        }
        if private {
            let id = EventId::derived(
                0,
                &format!(
                    "open-private-committee\0{committee}\0{}",
                    self.config.person
                ),
            );
            let request = senate_core::api::SetCommitteeVisibility {
                private: true,
                members: None,
                id,
            };
            let info = self
                .api
                .set_committee_visibility(&committee, &request)
                .await
                .map_err(|error| match error.status() {
                    Some(404 | 405) => IpcError::bad_request(self.locale.pick(
                        "这个 Senate 的服务器版本太旧，不支持私密委员会；请先升级它。",
                        "This Senate's server is too old to support private committees; upgrade it first.",
                    )),
                    _ => self.refusal(error),
                })?;
            self.refresh_me().await;
            return Ok(ipc::OpenCommitteeReply { opened: info.seq });
        }
        let person = &self.config.person;
        let body = self.locale.pick(
            format!("{person} 开设了委员会 {committee}"),
            format!("{person} opened committee {committee}"),
        );
        let id = EventId::derived(0, &format!("open-committee\0{committee}\0{person}"));
        let event = NewEvent::new(committee, Kind::Note, self.person(), body).with_id(id);
        let posted = self.post(event).await?;
        Ok(ipc::OpenCommitteeReply {
            opened: Some(posted.seq),
        })
    }

    /// `senate committees archive|unarchive`. Archiving is refused while a
    /// hosted session on the committee runs here, naming each and how to
    /// stop it; the server checks who may and that no agent is connected.
    pub(super) async fn on_archive_committee(
        &self,
        committee: CommitteeId,
        archived: bool,
        id: Option<EventId>,
    ) -> Result<senate_core::api::CommitteeArchiveInfo, IpcError> {
        if archived {
            let running: Vec<String> = self
                .on_sessions(false)
                .await?
                .rows
                .into_iter()
                .filter(|row| row.committee.as_ref() == Some(&committee) && row.is_running())
                .map(|row| row.label())
                .collect();
            if !running.is_empty() {
                let stop = running
                    .iter()
                    .map(|label| format!("`senate session stop {label}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(IpcError::bad_request(self.locale.pick(
                    format!("{committee} 还有在运行的托管会话：{}。先停止它们：{stop}。", running.join(", ")),
                    format!(
                        "{committee} still has hosted sessions running: {}. Stop them first: {stop}.",
                        running.join(", ")
                    ),
                )));
            }
        }
        let request = senate_core::api::SetCommitteeArchive {
            archived,
            id: id.unwrap_or_default(),
        };
        let info = self
            .api
            .set_committee_archive(&committee, &request)
            .await
            .map_err(|error| match error.status() {
                Some(404 | 405) => IpcError::bad_request(self.locale.pick(
                    "这个 Senate 的服务器版本太旧，不支持归档委员会；请先升级它。",
                    "This Senate's server is too old to archive committees; upgrade it first.",
                )),
                _ => self.refusal(error),
            })?;
        self.refresh_me().await;
        Ok(info)
    }

    pub(super) async fn on_committee_visibility(
        &self,
        committee: CommitteeId,
    ) -> Result<senate_core::api::CommitteeVisibilityInfo, IpcError> {
        self.api
            .committee_visibility(&committee)
            .await
            .map_err(|error| self.refusal(error))
    }

    pub(super) async fn on_committee_seat_policy(
        &self,
        committee: CommitteeId,
    ) -> Result<senate_core::api::CommitteeSeatPolicyInfo, IpcError> {
        self.api
            .committee_seat_policy(&committee)
            .await
            .map_err(|error| match error.status() {
                Some(404 | 405) => IpcError::bad_request(self.locale.pick(
                    "这个 Senate 的服务器版本太旧，不支持委员会席位策略；请先升级它。",
                    "This Senate's server is too old to support committee seat policies; upgrade it first.",
                )),
                _ => self.refusal(error),
            })
    }

    pub(super) async fn on_set_committee_seat_policy(
        &self,
        committee: CommitteeId,
        policy: Option<senate_core::CommitteeSeatPolicy>,
        id: Option<EventId>,
    ) -> Result<senate_core::api::CommitteeSeatPolicyInfo, IpcError> {
        let request = senate_core::api::SetCommitteeSeatPolicy {
            policy,
            id: id.unwrap_or_default(),
        };
        self.api
            .set_committee_seat_policy(&committee, &request)
            .await
            .map_err(|error| match error.status() {
                Some(404 | 405) => IpcError::bad_request(self.locale.pick(
                    "这个 Senate 的服务器版本太旧，不支持委员会席位策略；请先升级它。",
                    "This Senate's server is too old to support committee seat policies; upgrade it first.",
                )),
                _ => self.refusal(error),
            })
    }

    pub(super) async fn on_set_committee_visibility(
        &self,
        committee: CommitteeId,
        op: ipc::CommitteeVisibilityOp,
        id: Option<EventId>,
    ) -> Result<senate_core::api::CommitteeVisibilityInfo, IpcError> {
        let request = match op {
            ipc::CommitteeVisibilityOp::MakePrivate => senate_core::api::SetCommitteeVisibility {
                private: true,
                members: None,
                id: id.unwrap_or_default(),
            },
            ipc::CommitteeVisibilityOp::MakePublic => senate_core::api::SetCommitteeVisibility {
                private: false,
                members: None,
                id: id.unwrap_or_default(),
            },
            ipc::CommitteeVisibilityOp::AddMember { member } => {
                let current = self
                    .api
                    .committee_visibility(&committee)
                    .await
                    .map_err(|error| self.refusal(error))?;
                if !current.private {
                    return Err(IpcError::bad_request(self.locale.pick(
                        format!("委员会 {committee} 目前是公开的，请先设为私密再管理成员。"),
                        format!("Committee {committee} is currently public; make it private before managing members."),
                    )));
                }
                let mut members = current.members;
                if !members.contains(&member) {
                    members.push(member);
                }
                senate_core::api::SetCommitteeVisibility {
                    private: true,
                    members: Some(members),
                    id: id.unwrap_or_default(),
                }
            }
            ipc::CommitteeVisibilityOp::RemoveMember { member } => {
                let current = self
                    .api
                    .committee_visibility(&committee)
                    .await
                    .map_err(|error| self.refusal(error))?;
                if !current.private {
                    return Err(IpcError::bad_request(self.locale.pick(
                        format!("委员会 {committee} 目前是公开的。"),
                        format!("Committee {committee} is currently public."),
                    )));
                }
                if current.owner.as_ref() == Some(&member) {
                    return Err(IpcError::bad_request(self.locale.pick(
                        format!("不能移除私密委员会 {committee} 的所有者 {member}。"),
                        format!("Cannot remove owner {member} from private committee {committee}."),
                    )));
                }
                let members: Vec<Name> = current
                    .members
                    .into_iter()
                    .filter(|m| m != &member)
                    .collect();
                senate_core::api::SetCommitteeVisibility {
                    private: true,
                    members: Some(members),
                    id: id.unwrap_or_default(),
                }
            }
        };
        let info = self
            .api
            .set_committee_visibility(&committee, &request)
            .await
            .map_err(|error| match error.status() {
                Some(405) => IpcError::bad_request(self.locale.pick(
                    "这个 Senate 的服务器版本太旧，不支持私密委员会；请先升级它。",
                    "This Senate's server is too old to support private committees; upgrade it first.",
                )),
                _ => self.refusal(error),
            })?;
        self.refresh_me().await;
        Ok(info)
    }

    /// The Senates a qualified name is looked for in, nearest first: the
    /// one served, then the one above when it is a child.
    pub(crate) fn levels(&self) -> Vec<&ApiClient> {
        std::iter::once(&self.api).chain(&self.uplink).collect()
    }

    /// A person's message for a seat in the Senate above: a new root
    /// there, from the person, with their token there.
    async fn say_above(
        &self,
        committee: CommitteeId,
        kind: SayKind,
        to: Address,
        body: String,
        id: Option<EventId>,
    ) -> Result<Posted, IpcError> {
        approval_guard::check_person_author(true)?;
        let Some(above) = &self.uplink else {
            return Err(IpcError::internal("no Senate above"));
        };
        let mut event = NewEvent::new(committee, kind.event_kind(), self.person(), body).to(to);
        if let Some(id) = id {
            event = event.with_id(id);
        }
        let r = above.append(&event).await.map_err(server_error)?;
        Ok(Posted {
            intended: None,
            notes: Vec::new(),
            committee: r.event.committee,
            seq: r.event.seq,
            to: r.event.to,
            thread: r.event.thread,
            duplicate: r.duplicate,
            unseen_escalation: None,
        })
    }

    /// Where a qualified name written from `committee` is: which Senate
    /// (0: the one served; 1: the one above), the committee and the
    /// address there. Each Senate answers for itself, nearest first
    /// ([`crate::client::resolve_outward`]): a committee this Senate has
    /// wins over one of the same name above. Refused, in the person's
    /// language, when the name is in none of them, names something that
    /// does not exist, or is ambiguous.
    pub(crate) async fn resolve_seat(
        &self,
        at: &Locator,
        committee: &CommitteeId,
    ) -> Result<(usize, CommitteeId, Address), IpcError> {
        let (level, found) = crate::client::resolve_outward(&self.levels(), at, Some(committee))
            .await
            .map_err(server_error)?;
        match found {
            api::Resolved::Here {
                committee, address, ..
            } => Ok((level, committee, address)),
            api::Resolved::Elsewhere => Err(IpcError::bad_request(match self.locale {
                Locale::Zh => format!(
                    "{} 不在这个 Senate，也不在它知道的任何上一级 Senate 里。",
                    at.in_text()
                ),
                Locale::En => format!(
                    "{} is not in this Senate, nor in any Senate above it knows of.",
                    at.in_text()
                ),
            })),
            api::Resolved::Unknown { reason } => Err(IpcError::bad_request(match self.locale {
                Locale::Zh => format!("{} 无法送达：{reason}", at.in_text()),
                Locale::En => format!("{} cannot be reached: {reason}", at.in_text()),
            })),
            api::Resolved::Ambiguous { candidates } => {
                let list = candidates
                    .iter()
                    .map(Locator::in_text)
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(IpcError::bad_request(match self.locale {
                    Locale::Zh => format!("{} 指向不止一处：{list}。写明其中一个。", at.in_text()),
                    Locale::En => format!(
                        "{} names more than one place: {list}. Name one of them.",
                        at.in_text()
                    ),
                }))
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use futures::FutureExt as _;

    /// A daemon whose server keeps `log` and records what is appended.
    fn decision_fixture(home: &Path, log: Vec<Event>) -> (Arc<Shared>, Arc<Mutex<Vec<NewEvent>>>) {
        let codex = CodexAppServerAdapter {
            transport: CodexConfig::default().transport().unwrap(),
            routes: Default::default(),
            lookup: None,
            timeout: CODEX_PUSH_TIMEOUT,
        };
        let timing = Timing::default();
        let (watch, _) = broadcast::channel(WATCH_CAPACITY);
        let relay = Arc::new(Relay::new(
            codex.transport.clone(),
            (timing.backoff_base, timing.backoff_max),
            watch.clone(),
        ));
        let appended = Arc::new(Mutex::new(Vec::<NewEvent>::new()));
        let seen = Arc::clone(&appended);
        let local: client::LocalTransport = Arc::new(move |request| {
            let log = log.clone();
            let seen = Arc::clone(&seen);
            async move {
                let body = if request.method() == reqwest::Method::POST {
                    let bytes = request.body().and_then(|b| b.as_bytes()).unwrap();
                    let event: NewEvent = serde_json::from_slice(bytes).unwrap();
                    let stored = event.clone().into_event(Seq(9), chrono::Utc::now());
                    seen.lock().unwrap().push(event);
                    serde_json::to_string(&api::AppendResponse {
                        event: stored,
                        duplicate: false,
                    })
                    .unwrap()
                } else {
                    let after: u64 = request
                        .url()
                        .query_pairs()
                        .find(|(k, _)| k == "after")
                        .map(|(_, v)| v.parse().unwrap())
                        .unwrap();
                    let events: Vec<_> = log.iter().filter(|e| e.seq.0 == after + 1).collect();
                    serde_json::json!({"events": events, "has_more": false}).to_string()
                };
                Ok(axum::http::Response::new(body).into())
            }
            .boxed()
        });
        let shared = Shared::open(
            BridgeConfig::new("http://fixture.invalid", "", "alice".parse().unwrap()),
            &home.join("state.db"),
            0,
            &Common {
                scope_fixture: false,
                local: Some(local),
                owned_codex_backends: false,
                #[cfg(target_os = "macos")]
                protected_hosting: false,
                observe: None,
                host_binary: PathBuf::new(),
                timing,
                codex,
                relay,
                watch,
                notifications: None,
                companion_config: CompanionConfig::default(),
                home: home.to_path_buf(),
                codex_sessions: Default::default(),
            },
            false,
        )
        .unwrap();
        (shared, appended)
    }

    #[tokio::test]
    async fn the_person_records_a_decision_in_their_own_name_in_the_thread() {
        let home = tempfile::tempdir().unwrap();
        let committee = CommitteeId::new("senate").unwrap();
        let agent: Address = "senator::claude-1".parse().unwrap();
        let ts = chrono::Utc::now();
        let root = NewEvent::new(committee.clone(), Kind::Request, agent.clone(), "ship it?")
            .into_event(Seq(3), ts);
        let reply = NewEvent::new(committee.clone(), Kind::Answer, agent, "ready")
            .in_thread(Seq(3))
            .into_event(Seq(5), ts);
        let (shared, appended) = decision_fixture(home.path(), vec![root, reply]);

        // Named by any seq in the thread, it lands on the root.
        let id = EventId::new();
        let posted = shared
            .on_record_decision(
                committee.clone(),
                Some(Seq(5)),
                "  Ship v0.17 on Friday  ".into(),
                Some(id.clone()),
            )
            .await
            .unwrap();
        assert_eq!(posted.thread, Some(Seq(3)));
        // Without a thread, it stands on its own.
        shared
            .on_record_decision(committee.clone(), None, "Freeze the IPC".into(), None)
            .await
            .unwrap();

        let appended = appended.lock().unwrap().clone();
        assert_eq!(appended.len(), 2);
        let alice: Address = "senator::alice".parse().unwrap();
        for event in &appended {
            assert_eq!(event.kind, Kind::Decision);
            assert_eq!(event.from, alice);
            assert_eq!(event.committee, committee);
        }
        assert_eq!(appended[0].thread, Some(Seq(3)));
        assert_eq!(appended[0].body, "Ship v0.17 on Friday");
        assert_eq!(appended[0].id, id);
        assert_eq!(appended[1].thread, None);
        assert_eq!(appended[1].body, "Freeze the IPC");
    }

    #[tokio::test]
    async fn a_decision_is_refused_when_empty_or_written_from_a_session() {
        let home = tempfile::tempdir().unwrap();
        let committee = CommitteeId::new("senate").unwrap();
        let (shared, appended) = decision_fixture(home.path(), Vec::new());

        let empty = shared
            .on_record_decision(committee.clone(), None, "   ".into(), None)
            .await
            .unwrap_err();
        assert!(empty.message.contains("empty"), "{}", empty.message);

        // A write in the person's name from an agent's session is refused
        // before it reaches the server; from the person's terminal or the
        // app it stands.
        for (origin, allowed) in [
            ("session", false),
            ("unverified", false),
            ("person-terminal", true),
            ("app", true),
        ] {
            let result = approval_guard::VERIFIED_ORIGIN
                .scope(
                    origin,
                    shared.on_record_decision(committee.clone(), None, "Decide".into(), None),
                )
                .await;
            assert_eq!(result.is_ok(), allowed, "{origin}: {result:?}");
        }
        assert_eq!(appended.lock().unwrap().len(), 2);
    }
}
