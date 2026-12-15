//! Replay the same chat turns during startup and live processing. A platform
//! thread can predate its first Speaker mirror, and a relayed question creates
//! a new log root for replies in that same conversation.

use super::*;
use senate_core::{EventId, ExternalBotSeat};

#[derive(Default)]
pub(super) struct BotTurns {
    log_roots: HashMap<Seq, Seq>,
    platform_roots: HashMap<(String, String), Seq>,
    counts: HashMap<Seq, u32>,
    last: Seq,
    current: u32,
    /// The root the last counted bot turn was charged to.
    counted: Option<Seq>,
}

impl BotTurns {
    pub(super) fn observe(&mut self, platform: &str, event: &Event) {
        if let Some(chat) = relayed_from(event)
            && let Some(&root) = self.log_roots.get(&chat)
        {
            self.log_roots.insert(event.seq, root);
        }
        if event.kind != Kind::Chat || event.seq <= self.last || event.is_simulated() {
            return;
        }
        let Some(source) = event.source.as_ref().filter(|s| s.platform == platform) else {
            return;
        };
        self.last = event.seq;
        self.current = 0;
        self.counted = None;
        if !source.sender_is_bot && self.counts.is_empty() {
            return;
        }
        let mirror = event.mirror.as_ref();
        let refs = [
            event.meta.get(meta::THREAD_ROOT).and_then(Value::as_str),
            mirror.and_then(|m| m.thread_ref.as_deref()),
            event.meta.get(meta::REPLY_TO).and_then(Value::as_str),
            mirror.map(|m| m.message_ref.as_str()),
        ];
        let keys = refs
            .into_iter()
            .flatten()
            .filter(|r| !r.is_empty())
            .map(|r| (source.group_id.clone(), r.to_owned()));
        let root = event
            .thread
            .and_then(|seq| self.log_roots.get(&seq).copied())
            .or_else(|| {
                keys.clone()
                    .find_map(|key| self.platform_roots.get(&key).copied())
            })
            .unwrap_or(event.thread.unwrap_or(event.seq));
        if !source.sender_is_bot {
            self.counts.remove(&root);
            return;
        }
        if !event.is_directed_to(&Address::Speaker) {
            return;
        }
        self.log_roots.insert(event.seq, root);
        if let Some(seq) = event.thread {
            self.log_roots.insert(seq, root);
        }
        for key in keys {
            self.platform_roots.insert(key, root);
        }
        let count = self.counts.entry(root).or_default();
        *count = count.saturating_add(1);
        self.current = *count;
        self.counted = Some(root);
    }

    /// The bot turn at `seq` was a solicited reply, not an unsolicited
    /// turn: it is not charged.
    pub(super) fn forget(&mut self, seq: Seq) {
        if self.last != seq {
            return;
        }
        if let Some(root) = self.counted.take()
            && let Some(count) = self.counts.get_mut(&root)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.counts.remove(&root);
            }
        }
        self.current = 0;
    }
}

#[derive(Default)]
pub(super) struct Cooldowns(HashMap<(String, String), (EventId, Instant)>);

impl Engine {
    pub(super) fn admit_bot(&mut self, chat: &Event, source: &Source) -> bool {
        let Some(id) = source.sender_bot_id.as_deref() else {
            return false;
        };
        let policy = &self.config.external_bots;
        // Allowed by the config, or seated on this committee by its owner
        // (for the group it asks in); never with external bots off.
        let allowed = policy.enabled
            && (policy.allows(&chat.committee, id)
                || self
                    .bot_seat_of(&chat.committee, &chat.from)
                    .is_some_and(|seat| seat.allows_group(&source.group_id)));
        if !chat.is_directed_to(&Address::Speaker)
            || chat.is_simulated()
            || source.platform != self.surface.platform()
            || !chat
                .from
                .as_guest()
                .is_some_and(|g| g.id() == id && g.platform() == source.platform)
            || !allowed
            || !self.committees.get(&chat.committee).is_some_and(|state| {
                let turns = &state.bot_turns;
                turns.last == chat.seq && (1..=policy.max_bot_hops).contains(&turns.current)
            })
            || !matches!(
                confirmation(&chat.body, &self.config.bot_name),
                Confirmation::Unclear
            )
        {
            return false;
        }
        // Interpretation and relay triage resume the same step. Charge that
        // event once, before starting any model call or posting to the group.
        let key = (source.group_id.clone(), id.to_owned());
        if let Some((event, at)) = self.bot_cooldowns.0.get(&key) {
            if event == &chat.id {
                return true;
            }
            if at.elapsed() < Duration::from_secs(policy.cooldown_secs) {
                return false;
            }
        }
        self.bot_cooldowns
            .0
            .insert(key, (chat.id.clone(), Instant::now()));
        true
    }
}

pub(super) fn read_only(decision: &Decision) -> bool {
    matches!(
        decision,
        Decision::Run {
            intent: Intent::None { .. }
                | Intent::Recall
                | Intent::Status
                | Intent::Remember { .. }
                | Intent::Relay {
                    kind: RelayKind::Question,
                    ..
                },
            ..
        }
    )
}

// ----- solicited calls to external bot seats ---------------------------------

/// One solicited call to an external bot seat: the Speaker's root
/// `question` to `guest::<platform>/<bot_id>` carrying
/// [`meta::BOT_CALL_ID`], folded from the log.
#[derive(Debug, Clone)]
pub(super) struct BotCall {
    pub(super) root: Seq,
    pub(super) call_id: String,
    pub(super) guest: senate_core::Guest,
    /// The group it was asked in, when it came from one.
    pub(super) group_id: Option<String>,
    /// The person's chat it serves, and the orchestration hop.
    pub(super) chat_seq: Seq,
    pub(super) hop: u32,
    pub(super) ts: DateTime<Utc>,
    /// Its answer is in the log.
    pub(super) answered: bool,
}

/// The chat a bot call serves and its hop: the orchestration's, else the
/// relay's chat at hop 1.
pub(super) fn call_step(event: &Event) -> Option<(Seq, u32)> {
    senate_core::OrchestrationMeta::of(event)
        .map(|step| (step.chat_seq, step.hop))
        .or_else(|| relayed_from(event).map(|chat| (chat, 1)))
}

/// The bot `event` calls, when it is the Speaker's root `question` to one
/// guest with a call id.
pub(super) fn call_of(event: &Event) -> Option<BotCall> {
    if event.from != Address::Speaker || event.kind != Kind::Question || event.thread.is_some() {
        return None;
    }
    let call_id = senate_core::bot_call_id_of(event)?;
    let [Address::Guest(guest)] = event.to.as_slice() else {
        return None;
    };
    let (chat_seq, hop) = call_step(event)?;
    Some(BotCall {
        root: event.seq,
        call_id: call_id.to_owned(),
        guest: guest.clone(),
        group_id: event.source.as_ref().map(|s| s.group_id.clone()),
        chat_seq,
        hop,
        ts: event.ts,
        answered: false,
    })
}

/// Every solicited bot call of a committee, folded from its log.
#[derive(Default)]
pub(super) struct BotCalls {
    by_root: BTreeMap<Seq, BotCall>,
}

impl BotCalls {
    pub(super) fn observe(&mut self, event: &Event) {
        if let Some(call) = call_of(event) {
            self.by_root.entry(call.root).or_insert(call);
            return;
        }
        if event.kind == Kind::Answer
            && event.from == Address::Speaker
            && let Some(root) = event.thread
            && let Some(id) = senate_core::bot_call_id_of(event)
            && let Some(call) = self.by_root.get_mut(&root)
            && call.call_id == id
        {
            call.answered = true;
        }
    }

    pub(super) fn get(&self, root: Seq) -> Option<&BotCall> {
        self.by_root.get(&root)
    }

    fn unanswered(&self) -> impl Iterator<Item = &BotCall> {
        self.by_root.values().filter(|call| !call.answered)
    }
}

/// What a bot's message is, against the calls the Speaker made.
enum CallMatch {
    /// The reply to this call.
    One(BotCall),
    /// It could be the reply to several: attributed to none.
    Ambiguous(usize),
    None,
}

/// The call id, as written under the Speaker's call so a bot may echo it.
fn call_token(call_id: &str) -> String {
    format!("(call {call_id})")
}

impl Engine {
    /// The bot seats a relay on `committee` may reach: seated, active, on
    /// this platform, with `[speaker.external_bots]` enabled. A seat is
    /// an owner's registration on this committee's log, confirmed by them:
    /// it needs no `allowed_bot_ids` entry as well. External bots off, no
    /// seat is reachable.
    pub(super) fn bot_seats_here(&self, committee: &CommitteeId) -> Vec<ExternalBotSeat> {
        if !self.config.external_bots.enabled {
            return Vec::new();
        }
        let now = Utc::now();
        let platform = self.surface.platform();
        self.committees
            .get(committee)
            .map(|state| {
                state
                    .bot_seats
                    .active(now)
                    .filter(|seat| seat.platform == platform && !seat.bot_id.trim().is_empty())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The reachable bot seat `target` names: its alias, its bot id, or its
    /// address written out.
    pub(super) fn bot_seat_named(
        &self,
        committee: &CommitteeId,
        target: &str,
    ) -> Option<ExternalBotSeat> {
        let target = target.trim().trim_start_matches('@');
        let target = target
            .strip_prefix('[')
            .and_then(|t| t.strip_suffix(']'))
            .unwrap_or(target);
        let address = target.parse::<Address>().ok();
        self.bot_seats_here(committee).into_iter().find(|seat| {
            seat.alias.as_str() == target
                || seat.bot_id == target
                || address.as_ref().is_some_and(|a| seat.is(a))
        })
    }

    /// The reachable bot seat of `address`.
    pub(super) fn bot_seat_of(
        &self,
        committee: &CommitteeId,
        address: &Address,
    ) -> Option<ExternalBotSeat> {
        self.bot_seats_here(committee)
            .into_iter()
            .find(|seat| seat.is(address))
    }

    /// How people are shown `address` on `committee`: a bot seat's name,
    /// else as any seat is.
    pub(super) fn shown_seat(&self, committee: &CommitteeId, address: &Address) -> String {
        if address.as_guest().is_some()
            && let Some(seat) = self.committees.get(committee).and_then(|state| {
                state
                    .bot_seats
                    .seats()
                    .find(|seat| seat.is(address))
                    .cloned()
            })
        {
            return seat.shown().to_owned();
        }
        self.seat_names().local(committee, address)
    }

    /// `relay` (a relay's template) as the call to `seat` for `chat_seq`'s
    /// hop `hop`: a query-only `question` to the bot alone, with its own id
    /// and its call id. Never a request, never a triage verdict.
    pub(super) fn bot_call(
        &self,
        relay: &NewEvent,
        seat: &ExternalBotSeat,
        chat_seq: Seq,
        hop: u32,
    ) -> Option<NewEvent> {
        let to = seat.address()?;
        let call_id = senate_core::bot_call_id(
            &relay.committee,
            chat_seq,
            hop,
            &seat.bot_id,
            seat.generation,
        );
        let mut call = relay.clone().with_to(vec![to]);
        call.kind = Kind::Question;
        call.meta.remove(meta::TRIAGE);
        call.meta.remove(meta::INTENDED);
        Some(
            call.with_id(derived_event_id(&["bot-call", &call_id]))
                .with_meta(meta::BOT_CALL_ID, json!(call_id)),
        )
    }

    /// The Speaker's call to a bot seat, when processed: posted where the
    /// person asked, natively mentioning the bot, with its call id written
    /// under it; then its reply deadline is watched.
    pub(super) async fn on_bot_call(&mut self, event: &Event) -> Result<Flow, Stall> {
        let Some(call) = call_of(event) else {
            return Ok(Flow::Done);
        };
        let address = Address::Guest(call.guest.clone());
        let Some(seat) = self.bot_seat_of(&event.committee, &address) else {
            debug!(committee = %event.committee, seq = %event.seq, "a bot call to a seat that is gone");
            return Ok(Flow::Done);
        };
        let platform = self.surface.platform().to_owned();
        let chat = self.hub.get(&event.committee, call.chat_seq).await?;
        let group = call
            .group_id
            .clone()
            .filter(|_| {
                event
                    .source
                    .as_ref()
                    .is_some_and(|s| s.platform == platform)
            })
            .or_else(|| seat.group_id.clone())
            .or_else(|| {
                self.committees
                    .get(&event.committee)
                    .and_then(CommitteeState::mirror_group)
                    .map(|g| g.group_id.clone())
            });
        let Some(group) = group.filter(|g| seat.allows_group(g)) else {
            debug!(committee = %event.committee, seq = %event.seq, "no group to call the bot in");
            return Ok(Flow::Done);
        };
        let to = match chat
            .and_then(|chat| chat.mirror)
            .filter(|m| m.platform == platform)
        {
            Some(mirror) => PostTarget::Reply {
                message_ref: mirror.message_ref,
                in_thread: true,
            },
            None => PostTarget::NewRoot {
                group_id: group.clone(),
            },
        };
        let text = format!("{}\n\n{}", event.body.trim(), call_token(&call.call_id));
        self.post_bot_call(event, to, group, &call.guest, &text)
            .await?;
        if let Some(chat) = senate_core::OrchestrationMeta::of(event).map(|s| s.chat_seq) {
            self.watch_bot_call(&event.committee, chat, event.seq);
        }
        Ok(Flow::Done)
    }

    /// Post the call `text` to `to`, natively mentioning `guest` (written
    /// out as `@<bot_id>` where the surface has no mentions), once,
    /// recorded as `event`'s copy `target` so the bot's reply to it is
    /// matched to the call.
    ///
    /// Not a reply to the person: any reply progress open on `to` stays
    /// open across the bot's hop, until the Speaker's own reply closes it.
    async fn post_bot_call(
        &self,
        event: &Event,
        to: PostTarget,
        target: String,
        guest: &senate_core::Guest,
        text: &str,
    ) -> Result<(), Stall> {
        if self.has_copy(&event.committee, event.seq, &target).await? {
            return Ok(());
        }
        let operation = self.op_id(&event.committee, event.seq, &target)?;
        let committee = Some(&event.committee);
        let plain = render::with_at(guest.id(), text);
        let posted = if guest.platform() == self.surface.platform() {
            match self
                .call(self.surface.post_bot_mention(
                    to.clone(),
                    &self.seat_names().display(committee, text),
                    guest.id(),
                    &operation,
                ))
                .await?
            {
                super::Outcome::Done(posted) => Some(posted),
                super::Outcome::Unsupported => {
                    self.post_closing(committee, to, &plain, &operation, false)
                        .await?
                }
                super::Outcome::Refused => None,
            }
        } else {
            self.post_closing(committee, to, &plain, &operation, false)
                .await?
        };
        if let Some(posted) = posted {
            self.record(event, target, posted).await?;
        }
        Ok(())
    }

    /// Check `root`'s reply deadline from the mailbox.
    pub(super) fn watch_bot_call(&self, committee: &CommitteeId, chat: Seq, root: Seq) {
        let due = SpeakerMsg::BotCallDue {
            committee: committee.clone(),
            chat,
            root,
            due: false,
        };
        if let Err(error) = self.myself.send_message(due) {
            warn!(%committee, %root, %error, "cannot watch a bot call's deadline");
        }
    }

    /// A bot call's deadline may have passed: once it has, with no reply,
    /// its hop stops waiting for that bot (the follow-up names it as still
    /// pending); before it, check again then.
    pub(crate) async fn on_bot_call_due(
        &mut self,
        committee: CommitteeId,
        chat: Seq,
        root: Seq,
        due: bool,
    ) {
        let Some(state) = self.committees.get(&committee) else {
            return;
        };
        let Some(call) = state.bot_calls.get(root).cloned() else {
            return;
        };
        if call.answered {
            return;
        }
        let address = Address::Guest(call.guest.clone());
        let timeout = self
            .bot_seat_of(&committee, &address)
            .filter(|seat| {
                senate_core::bot_call_id(
                    &committee,
                    call.chat_seq,
                    call.hop,
                    &seat.bot_id,
                    seat.generation,
                ) == call.call_id
            })
            // Unseated or re-registered since: its call is over now.
            .map_or(0, |seat| seat.effective_timeout_secs());
        let deadline = call.ts + chrono::Duration::seconds(timeout as i64);
        let left = (deadline - Utc::now()).to_std().unwrap_or_default();
        if !due && !left.is_zero() {
            let message = committee.clone();
            self.myself
                .send_after(left, move || SpeakerMsg::BotCallDue {
                    committee: message,
                    chat,
                    root,
                    due: true,
                });
            return;
        }
        if self.expire_bot_call(&committee, chat, root, &address) {
            self.queue_bot_hop(&committee, chat);
        }
    }

    /// Whether `chat` (a bot's message) is the reply to one of the calls the
    /// Speaker made, matched before any rule for unsolicited bots: by the
    /// message it replies to (the call's copy), by the call id echoed in
    /// it, else by being the only open call to that bot in its topic.
    async fn match_bot_call(&self, chat: &Event, source: &Source) -> Result<CallMatch, Stall> {
        let Some(bot_id) = source.sender_bot_id.as_deref() else {
            return Ok(CallMatch::None);
        };
        let committee = &chat.committee;
        let Some(state) = self.committees.get(committee) else {
            return Ok(CallMatch::None);
        };
        if source.platform != self.surface.platform()
            || chat.is_simulated()
            || !chat
                .from
                .as_guest()
                .is_some_and(|g| g.id() == bot_id && g.platform() == source.platform)
        {
            return Ok(CallMatch::None);
        }
        let now = Utc::now();
        let address = chat.from.clone();
        let seat = self.bot_seat_of(committee, &address);
        let open: Vec<BotCall> = state
            .bot_calls
            .unanswered()
            .filter(|call| {
                Address::Guest(call.guest.clone()) == address
                    && call
                        .group_id
                        .as_deref()
                        .is_none_or(|g| g == source.group_id)
                    && seat.as_ref().is_some_and(|seat| {
                        seat.allows_group(&source.group_id)
                            // The seat's current registration made this call.
                            && senate_core::bot_call_id(
                                committee,
                                call.chat_seq,
                                call.hop,
                                &seat.bot_id,
                                seat.generation,
                            ) == call.call_id
                            && now
                                < call.ts
                                    + chrono::Duration::seconds(
                                        seat.effective_timeout_secs() as i64,
                                    )
                    })
            })
            .cloned()
            .collect();
        if open.is_empty() {
            return Ok(CallMatch::None);
        }
        let platform = self.surface.platform();
        let reply_to = chat.meta.get(meta::REPLY_TO).and_then(Value::as_str);
        let mut topics = Vec::with_capacity(open.len());
        for call in &open {
            let mut refs: Vec<String> = Vec::new();
            for copy in self
                .hub
                .mirrors_of_seq(committee, call.root, platform)
                .await?
            {
                refs.push(copy.message_ref);
                refs.extend(copy.thread_ref);
            }
            if reply_to.is_some_and(|r| refs.iter().any(|m| m == r)) {
                return Ok(CallMatch::One(call.clone()));
            }
            if let Some(mirror) = self
                .hub
                .get(committee, call.chat_seq)
                .await?
                .and_then(|c| c.mirror)
                .filter(|m| m.platform == platform)
            {
                refs.push(mirror.message_ref);
                refs.extend(mirror.thread_ref);
            }
            topics.push(refs);
        }
        let echoed: Vec<&BotCall> = open
            .iter()
            .filter(|call| chat.body.contains(&call.call_id))
            .collect();
        if let [call] = echoed.as_slice() {
            return Ok(CallMatch::One((*call).clone()));
        }
        let topic: Vec<&str> = [
            chat.meta.get(meta::THREAD_ROOT).and_then(Value::as_str),
            chat.mirror.as_ref().and_then(|m| m.thread_ref.as_deref()),
            reply_to,
        ]
        .into_iter()
        .flatten()
        .filter(|r| !r.is_empty())
        .collect();
        let same_topic: Vec<&BotCall> = open
            .iter()
            .zip(&topics)
            .filter(|(call, refs)| {
                topic.is_empty()
                    || chat
                        .thread
                        .is_some_and(|t| t == call.root || t == call.chat_seq)
                    || topic.iter().any(|t| refs.iter().any(|r| r == t))
            })
            .map(|(call, _)| call)
            .collect();
        Ok(match same_topic.as_slice() {
            [] => CallMatch::None,
            [call] => CallMatch::One((*call).clone()),
            several => CallMatch::Ambiguous(several.len()),
        })
    }

    /// A bot's message that replies to a call the Speaker made is recorded
    /// as that bot's answer in the call's thread (`None`: it is no reply to
    /// any call, and the rules for unsolicited bots apply). A reply needs no
    /// `@Speaker`, may be a bare 「好的」, and costs no bot turn or cooldown.
    pub(super) async fn answer_bot_call(
        &mut self,
        chat: &Event,
        source: &Source,
    ) -> Result<Option<Flow>, Stall> {
        let call = match self.match_bot_call(chat, source).await? {
            CallMatch::None => return Ok(None),
            CallMatch::Ambiguous(open) => {
                warn!(
                    committee = %chat.committee,
                    seq = %chat.seq,
                    open,
                    "a bot reply that could answer several calls; attributed to none"
                );
                return Ok(Some(Flow::Done));
            }
            CallMatch::One(call) => call,
        };
        if let Some(state) = self.committees.get_mut(&chat.committee) {
            state.bot_turns.forget(chat.seq);
        }
        let answer = NewEvent::new(
            chat.committee.clone(),
            Kind::Answer,
            Address::Speaker,
            chat.body.clone(),
        )
        .with_id(derived_event_id(&[
            "bot-answer",
            chat.committee.as_str(),
            &chat.seq.to_string(),
        ]))
        .on_behalf_of(Address::Guest(call.guest.clone()))
        .in_thread(call.root)
        .with_source(source.clone())
        .with_meta(meta::BOT_CALL_ID, json!(call.call_id));
        self.append(answer).await?;
        Ok(Some(Flow::Done))
    }
}
