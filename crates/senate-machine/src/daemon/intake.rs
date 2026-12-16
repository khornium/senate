use serde::Deserialize;

use super::*;

fn adjourned_delegate(event: &Event, agent: &SenatorName) -> bool {
    if event.from != Address::Speaker
        || event.kind != Kind::Note
        || event
            .meta
            .get(meta::CONFERENCE_STATE)
            .and_then(|v| v.as_str())
            != Some("adjourned")
    {
        return false;
    }
    let Some(value) = event.meta.get(meta::CONFERENCE_REPORT) else {
        return false;
    };
    let Ok(report) = senate_core::ConferenceReportPayload::deserialize(value) else {
        return false;
    };
    let recipient = Address::senator(agent);
    event.committee == report.conference_id.as_committee_id()
        && event.to.contains(&recipient)
        && report.convener != recipient
        && report.ephemeral_delegates.contains(&recipient)
}

fn conference_invite_banner(
    event: &Event,
    fallback: Option<&str>,
    locale: Locale,
) -> Option<String> {
    let value = event.meta.get(meta::CONFERENCE_INVITE)?;
    let invite = senate_core::ConferenceInvitePayload::deserialize(value).ok()?;
    if event.from != Address::Speaker || invite.target.as_ref()?.address() != &Address::Chair {
        return None;
    }
    let profile = invite.profile.as_deref().or(fallback).map_or_else(
        || {
            locale
                .pick("本机 [conference].profile", "local [conference].profile")
                .to_owned()
        },
        |profile| format!("`{profile}`"),
    );
    Some(locale.pick(
        format!("如获授权派代表，请在主席项目的同一 cwd 中用 {profile} 启动专用会话，然后通过 rsvp（response=delegate、senator=新会话、ephemeral=true）提供简短委托说明。休会时会自动停止该代表会话。"),
        format!("If authorized to delegate, spawn a dedicated session in the chair’s project cwd using {profile}. RSVP with response=delegate, senator set to the new session, ephemeral=true, and a concise brief. Adjournment stops the delegate session."),
    ))
}

fn conference_target(event: &Event, agent: &SenatorName) -> bool {
    let recipient = Address::senator(agent).to_string();
    event
        .meta
        .get(senate_core::conference::PUSH_TARGETS)
        .and_then(serde_json::Value::as_array)
        .is_some_and(|targets| {
            targets
                .iter()
                .any(|target| target.as_str() == Some(&recipient))
        })
}

async fn workspace_hints(cwd: &std::path::Path) -> (Option<String>, Option<String>) {
    let dir = cwd
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned);
    (dir, crate::checkpoint::branch(cwd).await)
}

impl Shared {
    // ---- log epochs and resyncs -------------------------------------------

    pub(crate) fn resyncs(&self) -> watch::Receiver<u64> {
        self.resyncs.subscribe()
    }

    /// Compare an epoch the server named with the recorded one. The first
    /// epoch seen is recorded, unless cursors from another server are on
    /// file (then it counts as a change). `None` (a server from before
    /// epochs) tells nothing.
    fn epoch_check(&self, observed: Option<&str>) -> Result<EpochCheck, StoreError> {
        let Some(observed) = observed.filter(|e| !e.is_empty()) else {
            return Ok(EpochCheck::Same);
        };
        let server = self.api.base_url();
        match self.store.epoch(server)? {
            Some(known) if known == observed => Ok(EpochCheck::Same),
            Some(_) => Ok(EpochCheck::Changed(observed.to_string())),
            None if self.store.has_other_epochs(server)? => {
                Ok(EpochCheck::Changed(observed.to_string()))
            }
            None => {
                self.store.set_epoch(server, observed)?;
                tracing::info!(epoch = observed, "recorded the server's log epoch");
                Ok(EpochCheck::Same)
            }
        }
    }

    /// For intake: a changed epoch stops it.
    pub(crate) fn check_epoch(&self, observed: Option<&str>) -> Result<(), Intake> {
        match self.epoch_check(observed)? {
            EpochCheck::Same => Ok(()),
            EpochCheck::Changed(new) => Err(Intake::Resync(Resync::Epoch(new))),
        }
    }

    /// For everything else: resync now when the epoch changed.
    pub(super) async fn note_epoch(&self, observed: Option<&str>) {
        match self.epoch_check(observed) {
            Ok(EpochCheck::Same) => {}
            Ok(EpochCheck::Changed(new)) => self.resync_epoch(&new).await,
            Err(e) => tracing::warn!("reading the recorded log epoch: {e}"),
        }
    }

    /// What an API error means for intake: a new epoch or `cursor_ahead`
    /// is a resync, anything else a lost connection.
    pub(crate) fn api_failure(&self, e: ApiClientError) -> Intake {
        if let Err(stop) = self.check_epoch(e.epoch()) {
            return stop;
        }
        if e.is_cursor_ahead() {
            Intake::Resync(Resync::CursorAhead)
        } else {
            Intake::Failed(e.into())
        }
    }

    /// Hold off resyncs while intake writes; `Moved` when one happened
    /// since `generation`.
    pub(super) async fn intake_guard(
        &self,
        generation: u64,
    ) -> Result<RwLockReadGuard<'_, u64>, Intake> {
        let guard = self.generation.read().await;
        if *guard == generation {
            Ok(guard)
        } else {
            Err(Intake::Resync(Resync::Moved))
        }
    }

    /// Carry out what a stream worker found, `seen` being the generation
    /// its connection began in.
    pub(crate) async fn resync(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        resync: Resync,
        seen: u64,
    ) {
        match resync {
            Resync::Epoch(new) => self.resync_epoch(&new).await,
            Resync::CursorAhead => self.resync_committee(agent, committee, seen).await,
            Resync::Moved => {}
        }
    }

    /// The server's log was reset: drop every cursor and queue row, record
    /// the new epoch, and make every stream reconnect (and so re-seed).
    pub(super) async fn resync_epoch(&self, new: &str) {
        let mut generation = self.generation.write().await;
        let server = self.api.base_url();
        let old = match self.store.epoch(server) {
            Ok(old) => old,
            Err(e) => {
                tracing::warn!("reading the recorded log epoch: {e}");
                return;
            }
        };
        if old.as_deref() == Some(new) {
            return; // Another worker got here first.
        }
        match self.store.reset_for_epoch(server, new) {
            Ok(summary) => {
                lock(&self.escalations).clear();
                lock(&self.conference_subscriptions).clear();
                *generation += 1;
                self.resyncs.send_replace(*generation);
                for p in lock(&self.pushes).values_mut() {
                    p.failures = 0;
                    p.retry_at = None;
                }
                tracing::warn!(
                    old = old.as_deref().unwrap_or("(none recorded)"),
                    new,
                    committees = summary.committees,
                    dropped = summary.undelivered,
                    "the server's log was reset (its epoch changed): dropped every cursor and the \
                     undelivered items of the old log; each committee re-joins at its current head"
                );
            }
            Err(e) => tracing::warn!("resetting state for the new log epoch failed: {e}"),
        }
    }

    /// The server says `agent`'s cursor on `committee` is beyond its log:
    /// drop that agent's cursor and queue rows there so its stream re-seeds.
    /// Another agent's stream on the same committee finds the same and
    /// resets its own; until then its cursor is left alone, so a stream
    /// still connected never sees its cursor vanish under it.
    async fn resync_committee(&self, agent: &SenatorName, committee: &CommitteeId, seen: u64) {
        let generation = self.generation.write().await;
        if *generation != seen {
            return; // A full resync already happened since.
        }
        match self.store.reset_committee(agent, committee) {
            Ok(dropped) => tracing::warn!(
                %agent,
                %committee,
                dropped,
                "the server says this bridge's cursor is beyond the committee's log \
                 (cursor_ahead), so the log was reset: dropped the committee's cursor and its \
                 undelivered items; re-joining at the current head"
            ),
            Err(e) => tracing::warn!(%committee, "resetting the committee failed: {e}"),
        }
    }

    // ---- first join ------------------------------------------------------

    /// Give `agent` a cursor on `committee` if it has none (first join, or
    /// after a reset).
    pub(crate) async fn ensure_seeded(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        generation: u64,
    ) -> Result<(), Intake> {
        if self.store.has_cursor(agent, committee)? {
            return Ok(());
        }
        let (delivered, reported, from) = if senate_core::is_conference_stream(committee) {
            // The room may have already reached quorum before its first connection.
            (Seq::ZERO, Seq::ZERO, "the start of the conference")
        } else {
            self.seed_point(agent, committee, false).await?
        };
        let _guard = self.intake_guard(generation).await?;
        if self
            .store
            .seed_cursor(agent, committee, delivered, reported)?
        {
            tracing::info!(
                %agent,
                %committee,
                cursor = %delivered,
                "first join: starting after seq {delivered} ({from}); earlier events wait for \
                 catch_up"
            );
        }
        Ok(())
    }

    /// `(delivered, reported, why)` for an agent joining a committee for the
    /// first time.
    pub(super) async fn seed_point(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        restoring: bool,
    ) -> Result<(Seq, Seq, &'static str), Intake> {
        let server = self
            .api
            .read_cursor(committee, api::CURSOR_DELIVERED, Some(agent), restoring)
            .await
            .map_err(|e| self.api_failure(e))?;
        if server > Seq::ZERO {
            let before = Seq(server.0 - 1);
            if self.probe(committee, before).await? == Some(server) {
                return Ok((
                    server,
                    server,
                    "this agent's delivered cursor on the server",
                ));
            }
            tracing::warn!(
                %agent,
                %committee,
                cursor = %server,
                "this agent's delivered cursor on the server is beyond the log; ignoring it"
            );
        }
        Ok((
            self.head(committee).await?,
            Seq::ZERO,
            "the committee's head",
        ))
    }

    /// The seq of the first event after `after`, if any.
    pub(super) async fn probe(
        &self,
        committee: &CommitteeId,
        after: Seq,
    ) -> Result<Option<Seq>, Intake> {
        let page = self.page(committee, after, 1).await?;
        Ok(page.and_then(|p| p.events.first().and_then(client::seq_of)))
    }

    /// One page, epoch-checked; `None` when the server answers
    /// `cursor_ahead` (nothing after `after`).
    pub(super) async fn page(
        &self,
        committee: &CommitteeId,
        after: Seq,
        limit: usize,
    ) -> Result<Option<RawPage>, Intake> {
        self.checked_page(self.api.events(committee, after, Some(limit)).await)
    }

    fn checked_page(
        &self,
        page: Result<RawPage, ApiClientError>,
    ) -> Result<Option<RawPage>, Intake> {
        match page {
            Ok(page) => {
                self.check_epoch(page.epoch.as_deref())?;
                Ok(Some(page))
            }
            Err(e) if e.is_cursor_ahead() => {
                self.check_epoch(e.epoch())?;
                Ok(None)
            }
            Err(e) => Err(self.api_failure(e)),
        }
    }

    /// The committee's last seq: one full page for a short log, else a
    /// gallop and bisection with one-event probes.
    pub(super) async fn head(&self, committee: &CommitteeId) -> Result<Seq, Intake> {
        let Some(page) = self.page(committee, Seq::ZERO, api::MAX_PAGE).await? else {
            return Ok(Seq::ZERO);
        };
        let Some(mut lo) = page.events.iter().filter_map(client::seq_of).max() else {
            return Ok(Seq::ZERO);
        };
        if !page.has_more {
            return Ok(lo);
        }
        // `lo` holds an event; nothing comes after `hi`.
        let mut probes = 0;
        let mut step = lo.0.max(1);
        let mut hi = loop {
            let at = Seq(lo.0.saturating_add(step));
            probes += 1;
            match self.probe(committee, at).await? {
                Some(s) if probes < HEAD_PROBES => {
                    lo = s;
                    step = step.saturating_mul(2);
                }
                Some(s) => return Ok(s),
                None => break at,
            }
        };
        while hi > lo && probes < HEAD_PROBES {
            let mid = Seq(lo.0 + (hi.0 - lo.0) / 2);
            probes += 1;
            match self.probe(committee, mid).await? {
                Some(s) => lo = s,
                None => hi = mid,
            }
        }
        Ok(lo)
    }

    // ---- intake (called by stream workers) -------------------------------

    /// Take in one event from `agent`'s stream on `committee`: fill any gap
    /// before it from the events API, then record it (and enqueue it for
    /// the agent when directed to it). An undecodable event only moves the
    /// cursor past it.
    pub(crate) async fn take_in(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        incoming: Incoming,
        generation: u64,
        dirty: &Notify,
    ) -> Result<(), Intake> {
        let _guard = self.intake_guard(generation).await?;
        if let Incoming::Event(e) = &incoming
            && &e.committee != committee
        {
            tracing::warn!(%agent, %committee, other = %e.committee, "stream carried another committee's event; ignored");
            return Ok(());
        }
        let seq = incoming.seq();
        let cursor = self.store.delivered_cursor(agent, committee)?;
        if seq <= cursor {
            return Ok(());
        }
        if seq > cursor.next() {
            tracing::info!(%agent, %committee, after = %cursor, next = %seq, "gap in stream; reading it from the log");
            self.fill_gap(agent, committee, cursor, seq, dirty).await?;
        }
        match incoming {
            Incoming::Event(e) => self.ingest_one(agent, &e, dirty).await?,
            Incoming::Undecodable { seq, error } => {
                self.skip_undecodable(agent, committee, seq, &error, dirty)?;
            }
        }
        Ok(())
    }

    async fn fill_gap(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        mut after: Seq,
        until: Seq,
        dirty: &Notify,
    ) -> Result<(), Intake> {
        loop {
            let page = if let Ok(id) = committee.as_str().parse::<senate_core::ConferenceId>() {
                self.checked_page(
                    self.api
                        .conference_events(&id, after, api::MAX_PAGE, agent)
                        .await,
                )?
            } else {
                self.page(committee, after, api::MAX_PAGE).await?
            };
            let Some(page) = page else {
                // Our cursor is beyond the log, yet the stream sent `until`.
                return Err(Intake::Resync(Resync::CursorAhead));
            };
            let mut progressed = false;
            for value in page.events {
                let decoded = client::decode_event(value);
                let Some(seq) = decoded.seq() else {
                    tracing::warn!(%committee, after = %after, "skipped an event with no readable seq in a page");
                    continue;
                };
                if seq >= until {
                    return Ok(());
                }
                if seq <= after {
                    continue;
                }
                after = seq;
                progressed = true;
                match decoded {
                    Decoded::Event(e) if &e.committee == committee => {
                        self.ingest_one(agent, &e, dirty).await?;
                    }
                    Decoded::Event(e) => {
                        let error = format!("it belongs to committee {}", e.committee);
                        self.skip_undecodable(agent, committee, seq, &error, dirty)?;
                    }
                    Decoded::Undecodable { error, .. } => {
                        self.skip_undecodable(agent, committee, seq, &error, dirty)?;
                    }
                }
            }
            if !page.has_more || !progressed {
                return Ok(());
            }
        }
    }

    /// Move the cursor past an event this build cannot read, so it is never
    /// fetched again.
    fn skip_undecodable(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
        seq: Seq,
        error: &str,
        dirty: &Notify,
    ) -> Result<(), StoreError> {
        if self.store.advance(agent, committee, seq)? {
            tracing::warn!(%agent, %committee, %seq, "skipped event seq {seq}: this bridge cannot decode it ({error})");
            dirty.notify_one();
        }
        Ok(())
    }

    /// Seed which agents' work on `committee` is `agent`'s from the
    /// server's presence (a stream opened). Best effort: a failure keeps
    /// what the stream folded so far.
    pub(crate) async fn seed_covering(&self, agent: &SenatorName, committee: &CommitteeId) {
        match self.api.presence(committee).await {
            Ok(page) => {
                lock(&self.covering).seed(agent, committee, &page.agents);
                let mut duties = lock(&self.duties);
                duties.retain(|(c, _), _| c != committee);
                // The page's own duties, else what each presence carries
                // (an older server).
                let listed = page.duties.iter().map(|(a, d)| (a.clone(), d.clone()));
                let carried = page
                    .agents
                    .iter()
                    .filter_map(|p| Some((p.agent.clone(), p.duty.clone()?)));
                for (agent, duty) in listed.chain(carried) {
                    if !duty.is_empty() {
                        duties.entry((committee.clone(), agent)).or_insert(duty);
                    }
                }
            }
            Err(e) => tracing::debug!(%committee, "presence unavailable for reassigned work: {e}"),
        }
    }

    async fn ingest_one(
        &self,
        agent: &SenatorName,
        event: &Event,
        dirty: &Notify,
    ) -> Result<(), Intake> {
        // Raw external chat is for the built-in Speaker policy alone. In
        // particular, an alternate desk worker must not receive it directly.
        if event.is_bot_chat() {
            if self.store.advance(agent, &event.committee, event.seq)? {
                dirty.notify_one();
            }
            return Ok(());
        }
        if senate_core::is_conference_stream(&event.committee) {
            let state = event.meta.get(meta::CONFERENCE_STATE);
            let adjourned = state.and_then(|v| v.as_str()) == Some("adjourned");
            if adjourned {
                self.store
                    .cancel_conference_history(agent, &event.committee, event.seq)?;
            }
            let delegate = adjourned_delegate(event, agent);
            let stopped = if delegate {
                self.stop_conference_delegate(agent, event)
                    .await
                    .map_err(|err| {
                        Intake::Failed(anyhow::anyhow!(
                            "stopping conference delegate {agent}: {err}"
                        ))
                    })?
            } else {
                false
            };
            let recipient = Address::senator(agent);
            // Older posts did not store the floor decision. Only historical
            // lifecycle notes have reliable delivery targets.
            let (directed, ingested) = {
                // Serialize the decision and queue write with subscription updates.
                let rooms = lock(&self.conference_subscriptions);
                let current = Self::conference_replay_end(&rooms, agent, &event.committee)
                    .flatten()
                    .is_none_or(|end| event.seq == end);
                let directed = current
                    && !stopped
                    && event.from != recipient
                    && if state.is_some() {
                        event.to.contains(&recipient)
                    } else {
                        conference_target(event, agent)
                    };
                (directed, self.store.ingest(agent, event, directed, None)?)
            };
            if ingested.is_some() {
                if directed {
                    self.work.notify_one();
                }
                if adjourned {
                    self.committees_changed.notify_one();
                }
                if state.is_some() {
                    self.publish(WatchEvent::ConferencesChanged);
                }
            }
            return Ok(());
        }
        if let Some(cached) = lock(&self.escalations).get_mut(&event.committee)
            && event.seq > cached.head
        {
            cached.expired = true;
        }
        self.activity.publish(event, true);
        self.order_runs_dispatched(event);
        if self.observe_chair(event) {
            self.seed_chair(&event.committee).await;
        }
        // Only the daemon marks a queued item as one to cover.
        let planted;
        let event = if event.meta.contains_key(format::COVER_META)
            || event.meta.contains_key(format::COVER_NOTES_META)
        {
            let mut clean = event.clone();
            clean.meta.remove(format::COVER_META);
            clean.meta.remove(format::COVER_NOTES_META);
            planted = clean;
            &planted
        } else {
            event
        };
        self.note_cover_change(agent, event);
        if let Some(duty) = senate_core::DutyPayload::of(event) {
            let seat = (event.committee.clone(), duty.senator);
            let mut duties = lock(&self.duties);
            if duty.duty.is_empty() {
                duties.remove(&seat);
            } else {
                duties.insert(seat, duty.duty);
            }
        }
        let directed = {
            let mut covering = lock(&self.covering);
            covering.observe(event, agent);
            routing::should_push_covering(event, agent, &covering)
        } || self.for_speaker(agent, event)
            || self.for_chair(agent, event)
            || self.answered_in_my_name(agent, event);
        // The default receives a single copy through office, including when
        // it happens to have a stream on the origin too.
        let directed = directed
            && !(event.committee.as_str() != default_secretary::COMMITTEE
                && format::secretary_summon_recipient(event, agent))
            && !(event.meta.contains_key(meta::CONFERENCE_REPORT)
                && conference_target(event, agent))
            // Bookkeeping changes nobody's next action: it stays in the
            // log and `catch_up`, and wakes nobody.
            && super::delivery::classify(event, &self.people())
                != super::delivery::DeliveryClass::Bookkeeping;
        let cap = if directed {
            self.unbound_cap(agent, &event.committee)?
        } else {
            None
        };
        if let Some(dropped) = self.store.ingest(agent, event, directed, cap)? {
            self.note_capped(agent, &event.committee, dropped);
            dirty.notify_one();
            self.note_thread_root_before(event);
            self.announce_to_person(event).await;
            self.note_thread_root_after(event);
            if matches!(
                event.kind,
                Kind::Question | Kind::Request | Kind::Answer | Kind::Status | Kind::Note
            ) {
                self.publish(WatchEvent::Inbox {
                    agent: agent.clone(),
                    committee: event.committee.clone(),
                    seq: event.seq,
                    kind: event.kind.clone(),
                });
            }
            if self.observe_task(agent, event)? {
                self.work.notify_one();
            }
            if directed {
                tracing::debug!(%agent, committee = %event.committee, seq = %event.seq, "directed event queued");
                self.work.notify_one();
            } else if event.is_directed_to(&Address::senator(agent))
                && routing::names_unknown_address(event)
            {
                tracing::warn!(
                    %agent,
                    committee = %event.committee,
                    seq = %event.seq,
                    "event names an address this bridge does not know; not pushed (catch_up shows it)"
                );
            }
        }
        Ok(())
    }

    fn note_thread_root_before(&self, event: &Event) {
        if event.thread.is_some() {
            return;
        }
        let mut roots = lock(&self.thread_roots);
        roots.insert(
            (event.committee.clone(), event.seq),
            senate_core::CommissionRoot::from_event(event),
        );
        while roots.len() > ANNOUNCED_CAP {
            roots.pop_first();
        }
    }

    fn note_thread_root_after(&self, event: &Event) {
        let Some(root_seq) = event.thread else {
            return;
        };
        let mut roots = lock(&self.thread_roots);
        let Some(root) = roots.get_mut(&(event.committee.clone(), root_seq)) else {
            return;
        };
        match event.kind {
            Kind::Answer if !senate_core::is_provisional(event) => {
                root.answered = true;
            }
            Kind::Question | Kind::Request | Kind::Note | Kind::Chat
                if event.from != Address::Speaker =>
            {
                root.answered = false;
            }
            _ => {}
        }
    }

    async fn commission_root_for(
        &self,
        committee: &CommitteeId,
        root_seq: Seq,
    ) -> Option<senate_core::CommissionRoot> {
        if let Some(cached) = lock(&self.thread_roots)
            .get(&(committee.clone(), root_seq))
            .cloned()
        {
            return Some(cached);
        }
        let fetched = tokio::time::timeout(
            Duration::from_millis(500),
            self.fetch_event(committee, root_seq),
        )
        .await
        .ok()?
        .ok()?;
        let parsed = senate_core::CommissionRoot::from_event(&fetched);
        let mut roots = lock(&self.thread_roots);
        roots.insert((committee.clone(), root_seq), parsed.clone());
        while roots.len() > ANNOUNCED_CAP {
            roots.pop_first();
        }
        Some(parsed)
    }

    /// Tell the person what is addressed to them or signals a sponsored task's
    /// blocker/completion: `watch` clients get a `for_person` line and, with no
    /// client showing notifications itself, the desktop gets one notification
    /// deduplicated across origin and destination threads.
    async fn announce_to_person(&self, event: &Event) {
        let direct = senate_core::attention(event, &self.config.person)
            .or_else(|| self.role_attention(event));
        let is_commission_candidate = event.thread.is_some()
            && ((event.kind == Kind::Answer && !senate_core::is_provisional(event))
                || (event.kind == Kind::Status
                    && StatusPayload::of(event)
                        .is_some_and(|s| s.state == StatusState::Suspended)));
        let root = if let Some(root_seq) = event.thread.filter(|_| is_commission_candidate) {
            self.commission_root_for(&event.committee, root_seq).await
        } else {
            None
        };
        let commission = root.as_ref().and_then(|r| {
            senate_core::commission_signal(event, r, &self.config.person, r.answered)
        });

        let (escalated, text, signal) = if let Some(sig) = commission {
            {
                let mut comm_seen = lock(&self.announced_commissions);
                if !comm_seen.insert((
                    sig.origin_committee.clone(),
                    sig.origin_root,
                    sig.kind,
                    sig.discriminator.clone(),
                )) {
                    return;
                }
                while comm_seen.len() > ANNOUNCED_CAP {
                    comm_seen.pop_first();
                }
            }
            {
                let mut seen = lock(&self.announced_to_person);
                seen.insert((event.committee.clone(), event.seq));
                while seen.len() > ANNOUNCED_CAP {
                    seen.pop_first();
                }
            }
            let escalated = sig.kind == senate_core::CommissionSignalKind::Blocked
                || direct.as_ref().is_some_and(|a| a.escalated);
            let text = if !sig.text.trim().is_empty() {
                sig.text
            } else {
                direct.map(|a| a.text).unwrap_or_default()
            };
            (escalated, text, Some(sig.kind))
        } else if let Some(attention) = direct {
            if event.kind == Kind::Answer && !senate_core::is_provisional(event) {
                if let Some(relayed_id) = event
                    .meta
                    .get(meta::RELAYED_EVENT_ID)
                    .and_then(|v| v.as_str())
                {
                    let mut comm_seen = lock(&self.announced_commissions);
                    if !comm_seen.insert((
                        event.committee.clone(),
                        event.thread.unwrap_or(event.seq),
                        senate_core::CommissionSignalKind::Completed,
                        relayed_id.to_owned(),
                    )) {
                        return;
                    }
                    while comm_seen.len() > ANNOUNCED_CAP {
                        comm_seen.pop_first();
                    }
                } else if let Some(origin) = root.as_ref().and_then(|r| r.origin.as_ref())
                    && let Some(oc) = origin.locator.committee()
                {
                    let mut comm_seen = lock(&self.announced_commissions);
                    comm_seen.insert((
                        oc.clone(),
                        origin.thread,
                        senate_core::CommissionSignalKind::Completed,
                        event.id.to_string(),
                    ));
                    while comm_seen.len() > ANNOUNCED_CAP {
                        comm_seen.pop_first();
                    }
                }
            }
            {
                let mut seen = lock(&self.announced_to_person);
                if !seen.insert((event.committee.clone(), event.seq)) {
                    return;
                }
                while seen.len() > ANNOUNCED_CAP {
                    seen.pop_first();
                }
            }
            (attention.escalated, attention.text, None)
        } else {
            return;
        };
        if let Some(notifications) = &self.notifications {
            // Named as the app names them: aliases as last read, else the
            // short form; never a bracketed id.
            let aliases = lock(&self.display_aliases).as_ref().map(|(_, a)| a.clone());
            let locale = self.locale;
            let line = crate::person::notification_line(
                &event.from,
                event.on_behalf_of.as_ref(),
                &event.kind,
                escalated,
                &text,
                locale,
                |m| crate::person::shown(m, Some(&event.committee), aliases.as_ref(), locale),
            );
            notifications.push(News {
                committee: event.committee.clone(),
                line,
            });
        }
        self.publish(WatchEvent::ForPerson {
            news: Box::new(event.clone()),
            escalated,
            text,
            signal,
        });
        if event.meta.contains_key(meta::CONFERENCE_INVITE)
            || event.meta.contains_key(meta::CONFERENCE_REPORT)
        {
            self.publish(WatchEvent::ConferencesChanged);
        }
    }

    /// Triage verdicts and takeovers off `agent`'s stream (see the module
    /// docs); each agent's stream cancels that agent's own waiting items.
    /// Returns whether the delivery plan may have changed.
    fn observe_task(&self, agent: &SenatorName, event: &Event) -> Result<bool, StoreError> {
        let mut changed = false;
        if event.from == Address::Speaker
            && let Some(triage) = TriagePayload::of(event)
        {
            let root = event.thread.unwrap_or(event.seq);
            self.store
                .record_verdict(&event.committee, root, triage.verdict)?;
            if triage.verdict == TriageVerdict::NeedsHuman {
                let parked =
                    self.store
                        .cancel(Some(agent), &event.committee, root, false, "parked")?;
                if !parked.is_empty() {
                    tracing::info!(
                        %agent,
                        committee = %event.committee,
                        %root,
                        "the Speaker parked this on a person; not pushed"
                    );
                }
            }
            changed = true;
        }
        if let Some(revoke) = senate_core::BatchPlanRevocation::verified(event, &self.people()) {
            // A person ended a plan: its dispatches not yet pushed never are,
            // whatever verdict they had.
            for item in self.store.waiting_for(agent)? {
                if item.event.committee == event.committee
                    && senate_core::BatchDispatch::of(&item.event)
                        .is_some_and(|d| d.plan_id == revoke.plan_id)
                {
                    let cancelled = self.store.cancel(
                        Some(agent),
                        &item.event.committee,
                        item.event.seq,
                        true,
                        "plan revoked",
                    )?;
                    if !cancelled.is_empty() {
                        tracing::info!(
                            %agent,
                            committee = %event.committee,
                            root = %item.event.seq,
                            plan = %revoke.plan_id,
                            "a person revoked the batch plan; its dispatch is not pushed"
                        );
                    }
                }
            }
            changed = true;
        }
        if let Some(root) = event.thread
            && (answered_for_me_in_takeover(event, agent)
                || answered_for_me_by_a_secretary(event, agent, &self.companion_config.name))
        {
            // The answer a secretary gave in the agent's name is itself
            // pushed to it when it returns: only the question it answers
            // is cancelled then, not the whole thread.
            let whole_thread = !self.answered_in_my_name(agent, event);
            let answered = self.store.cancel(
                Some(agent),
                &event.committee,
                root,
                whole_thread,
                "answered",
            )?;
            if !answered.is_empty() {
                tracing::info!(
                    committee = %event.committee,
                    %root,
                    count = answered.len(),
                    "the Speaker answered this for me while I was away; not pushed (the hand-back note lists it)"
                );
            }
            changed = true;
        }
        if let (Some(root), Some(status)) = (event.thread, StatusPayload::of(event))
            && let Some(who) = &status.takeover
        {
            let cancelled =
                self.store
                    .cancel(Some(agent), &event.committee, root, true, "takeover")?;
            if !cancelled.is_empty() {
                tracing::info!(
                    committee = %event.committee,
                    %root,
                    %who,
                    count = cancelled.len(),
                    "a person took the thread over; its waiting items are cancelled"
                );
            }
            changed = true;
        }
        Ok(changed)
    }

    /// Where `item` goes now, among `cands`, its agent's sessions (see the
    /// module docs).
    pub(super) fn route<'a>(
        &self,
        item: &QueueItem,
        cands: &[&'a Session],
    ) -> Result<Route<'a>, StoreError> {
        let event = &item.event;
        let target = self.recipient(&item.agent, event, cands)?;
        // A batch dispatch goes only on a grant: the Speaker's scope check
        // (or a person's own say). Never on a timeout: it waits unrouted, so
        // nothing behind it waits with it. Where nothing triages no grant
        // will come, and a refusal or any other verdict parks it.
        if senate_core::is_dispatch(event) && event.thread.is_none() {
            let verdict = self.store.verdict(&event.committee, event.seq)?;
            match verdict {
                Some(TriageVerdict::Agent) => {}
                None if self.triaged.load(Ordering::Relaxed) => {
                    return Ok(Route::Wait {
                        until: Instant::now() + self.timing.triage_wait,
                        to: None,
                    });
                }
                _ => {
                    let why = if verdict.is_some() {
                        "parked"
                    } else {
                        "no scope check"
                    };
                    self.store.cancel(
                        Some(&item.agent),
                        &event.committee,
                        event.seq,
                        false,
                        why,
                    )?;
                    tracing::info!(
                        committee = %event.committee,
                        seq = %event.seq,
                        why,
                        "batch dispatch without a grant; not pushed"
                    );
                    return Ok(Route::Nowhere);
                }
            }
        }
        // A question covered for an away principal is not triaged: the
        // principal's own copy is, when it returns.
        if needs_triage(event, &self.people())
            && self.triaged.load(Ordering::Relaxed)
            && format::cover_principal(event).is_none()
        {
            match self.store.verdict(&event.committee, event.seq)? {
                Some(TriageVerdict::NeedsHuman) => {
                    self.store.cancel(
                        Some(&item.agent),
                        &event.committee,
                        event.seq,
                        false,
                        "parked",
                    )?;
                    return Ok(Route::Nowhere);
                }
                Some(_) => {}
                None => {
                    let waited = (chrono::Utc::now() - item.enqueued_at)
                        .to_std()
                        .unwrap_or_default();
                    if waited < self.timing.triage_wait {
                        return Ok(Route::Wait {
                            until: Instant::now() + (self.timing.triage_wait - waited),
                            to: target,
                        });
                    }
                }
            }
        }
        // A person is talking with the recipient: what can wait, waits
        // (see `delivery`'s module docs). Held unrouted (`to: None`), so
        // the session's urgent items still go and no session holds it.
        if let Some(session) = target
            && let Some(wait) = self.held_for_dialogue(item, session)?
        {
            return Ok(Route::Wait {
                until: Instant::now() + wait,
                to: None,
            });
        }
        Ok(target.map_or(Route::Nowhere, Route::To))
    }

    /// The session of `agent` that `event` goes to: its thread's owner
    /// while that is a live session of this agent, else the usual choice
    /// ([`routing::choose`]).
    pub(super) fn recipient<'a>(
        &self,
        agent: &SenatorName,
        event: &Event,
        cands: &[&'a Session],
    ) -> Result<Option<&'a Session>, StoreError> {
        if let Some(root) = event.thread
            && let Some(owner) = self.store.owner(&event.committee, root)?
            && &owner.agent == agent
            && let Some(session) = cands.iter().find(|s| s.session_id == owner.session)
        {
            return Ok(Some(session));
        }
        Ok(routing::choose(event, cands, routing::cwd_contains))
    }

    /// The event as pushed to `agent`: for reassigned work it says whose
    /// message it was; a root that went through triage carries the verdict
    /// in `meta.triage`, so its header can say so (`unsure` when none came
    /// in time).
    pub(super) fn annotate(&self, agent: &SenatorName, mut event: Event) -> Event {
        if senate_core::is_conference_stream(&event.committee) {
            event.meta.retain(|key, _| {
                matches!(
                    key.as_str(),
                    meta::CONFERENCE_ID | meta::CONFERENCE_STATE | meta::CONFERENCE_REPORT
                )
            });
            return event;
        }
        if let Some(banner) = conference_invite_banner(
            &event,
            self.config.conference.profile.as_deref(),
            self.locale,
        ) {
            event.body.push_str("\n\n");
            event.body.push_str(&banner);
        }
        event.meta.remove(format::COVERING_META);
        event.meta.remove(format::SPEAKER_META);
        event.meta.remove(format::CHAIR_META);
        event.meta.remove(format::LEDGER_HINT_META);
        // The daemon's own mark on a question queued for a secretary to
        // cover stands; on anything addressed to the agent itself it is
        // not ours.
        if event.is_directed_to(&Address::senator(agent)) {
            event.meta.remove(format::COVER_META);
        }
        event.meta.remove(format::COVER_NOTES_META);
        if !event.is_directed_to(&Address::senator(agent)) && self.for_chair(agent, &event) {
            event.meta.insert(
                format::CHAIR_META.into(),
                event.committee.to_string().into(),
            );
        }
        if !event.is_directed_to(&Address::senator(agent)) && self.for_speaker(agent, &event) {
            let senate = self
                .senate_path()
                .map(|p| p.to_string())
                .unwrap_or_default();
            event
                .meta
                .insert(format::SPEAKER_META.into(), senate.into());
        }
        if !event.is_directed_to(&Address::senator(agent))
            && let Some(old) = lock(&self.covering).covered_for(&event, agent)
        {
            event
                .meta
                .insert(format::COVERING_META.into(), old.to_string().into());
        }
        // Where nothing triages, no verdict is not "the Speaker was too slow".
        if needs_triage(&event, &self.people())
            && self.triaged.load(Ordering::Relaxed)
            && format::cover_principal(&event).is_none()
        {
            let verdict = self
                .store
                .verdict(&event.committee, event.seq)
                .ok()
                .flatten();
            let triage = TriagePayload {
                verdict: verdict.unwrap_or(TriageVerdict::Unsure),
                p_needs_human: 0.0,
                p_agent: 0.0,
                p_unsure: 0.0,
                rule: None,
                reason: verdict
                    .is_none()
                    .then(|| "the Speaker gave no verdict in time".into()),
            };
            event.meta.insert(meta::TRIAGE.into(), triage.value());
        }
        event
    }

    /// The session, as `agent`, now owns the threads of the roots it was
    /// pushed.
    pub(super) fn own_roots(
        &self,
        agent: &SenatorName,
        events: &[Event],
        sid: &str,
    ) -> Result<(), StoreError> {
        let owner = TaskOwner {
            agent: agent.clone(),
            session: sid.to_string(),
        };
        for e in events.iter().filter(|e| e.thread.is_none()) {
            self.store.set_owner(&e.committee, e.seq, &owner)?;
        }
        Ok(())
    }

    /// The pending cap for an item of `agent` on `committee` taken in now:
    /// [`PENDING_CAP`] with no live session of the agent bound there, none
    /// otherwise. The store applies it in the intake's own transaction.
    pub(crate) fn unbound_cap(
        &self,
        agent: &SenatorName,
        committee: &CommitteeId,
    ) -> Result<Option<usize>, StoreError> {
        let bound = self
            .store
            .live_sessions()?
            .iter()
            .any(|s| &s.agent == agent && s.committee() == Some(committee));
        Ok((!bound).then_some(PENDING_CAP))
    }

    /// Log what the cap dropped at an intake.
    pub(crate) fn note_capped(&self, agent: &SenatorName, committee: &CommitteeId, dropped: usize) {
        if dropped > 0 {
            tracing::warn!(
                %agent,
                %committee,
                dropped,
                "no session is bound; dropped the oldest waiting items (keeping {PENDING_CAP}); \
                 the next push says so"
            );
        }
    }

    /// `PUT` `agent`'s `delivered` cursor on `committee` when it moved.
    pub(crate) async fn report_cursor(&self, agent: &SenatorName, committee: &CommitteeId) {
        let row = match self.store.cursor(agent, committee) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(%agent, %committee, "reading cursor: {e}");
                return;
            }
        };
        if row.delivered <= row.reported {
            return;
        }
        match self
            .api
            .put_cursor(committee, api::CURSOR_DELIVERED, Some(agent), row.delivered)
            .await
        {
            Ok(_) => {
                if let Err(e) = self.store.mark_reported(agent, committee, row.delivered) {
                    tracing::warn!(%agent, %committee, "recording cursor report: {e}");
                }
            }
            Err(e) => tracing::debug!(%agent, %committee, "cursor report failed: {e}"),
        }
    }

    /// `agent`'s heartbeat on `committee`: its own live sessions there and
    /// its own delivered cursor.
    pub(crate) async fn heartbeat(&self, agent: &SenatorName, committee: &CommitteeId) {
        // Its own sessions only. Every stream of every agent beats once a
        // minute, and each beat used to check every live session of every
        // agent to count its own: streams times sessions. The sweep still
        // checks them all.
        let (sessions, cursor) = match (
            self.checked_live_sessions_of(Some(agent)),
            self.store.delivered_cursor(agent, committee),
        ) {
            (Ok(s), Ok(c)) => (
                s.into_iter()
                    .filter(|s| &s.agent == agent && s.committee() == Some(committee))
                    .collect::<Vec<_>>(),
                c,
            ),
            (Err(e), _) | (_, Err(e)) => {
                tracing::warn!(%agent, %committee, "reading state for heartbeat: {e}");
                return;
            }
        };
        // A seat can have multiple sessions. Use both hints from the most
        // recently active one, even if HEAD has changed since registration.
        let (dir, branch) = match sessions.iter().max_by_key(|s| s.last_seen) {
            Some(session) => workspace_hints(&session.cwd).await,
            None => (None, None),
        };
        let on_demand = sessions.is_empty()
            && self.config.hibernation.wake_on_message
            && self.store.paused(agent).ok().flatten().is_some_and(|p| {
                &p.committee == committee
                    && matches!(
                        p.phase,
                        Some(
                            crate::ipc::Hibernation::Hibernated
                                | crate::ipc::Hibernation::Waking
                                | crate::ipc::Hibernation::Hibernating
                        )
                    )
            });
        let beat = Heartbeat {
            dir,
            branch,
            hosted: if on_demand {
                Some(true)
            } else {
                self.hosted(&sessions)
            },
            paused: false,
            agent: agent.clone(),
            sessions: u32::try_from(sessions.len()).unwrap_or(u32::MAX),
            cursor,
            left: false,
        };
        if let Err(e) = self.api.heartbeat(committee, &beat).await {
            tracing::debug!(%agent, %committee, "heartbeat failed: {e}");
        }
    }

    /// Whether anything can wake the agent through `sessions` (its own on
    /// one committee): `Some(true)` when one of them takes a push (hosted,
    /// a Codex app-server, managed ACP), `Some(false)` when none does and
    /// it only sees what waits for it by pulling; `None` with no session or
    /// when that cannot be read.
    fn hosted(&self, sessions: &[Session]) -> Option<bool> {
        if sessions.is_empty() {
            return None;
        }
        let mut pushable = false;
        for session in sessions {
            match self.can_push(session) {
                Ok(true) => {
                    pushable = true;
                    break;
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::debug!(session = %session.session_id, "reading whether it takes a push: {e}");
                    return None;
                }
            }
        }
        Some(pushable)
    }

    /// Tell the server `agent` left `committee` here: no session of it is
    /// bound there any more, so it is away from now on.
    pub(crate) async fn leave(&self, agent: &SenatorName, committee: &CommitteeId) {
        let cursor = match self.store.delivered_cursor(agent, committee) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(%agent, %committee, "reading the cursor to leave: {e}");
                return;
            }
        };
        // A paused seat is away on purpose: absent and paused at once.
        let paused = self
            .store
            .paused(agent)
            .ok()
            .flatten()
            .is_some_and(|p| &p.committee == committee);
        let beat = Heartbeat {
            dir: None,
            branch: None,
            hosted: None,
            paused,
            agent: agent.clone(),
            sessions: 0,
            cursor,
            left: true,
        };
        match self.api.heartbeat(committee, &beat).await {
            Ok(()) => tracing::info!(%agent, %committee, "told the server the agent left"),
            Err(e) => tracing::debug!(%agent, %committee, "telling the server the agent left: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::delivery::{DIALOGUE_HOLD_CAP, DIALOGUE_QUIET, DIALOGUE_TYPING};
    use super::*;
    use crate::session::CommitteeSource;
    use futures::FutureExt as _;

    #[tokio::test]
    async fn workspace_hints_only_send_basename_and_attached_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("MyRepo");
        std::fs::create_dir(&root).unwrap();
        assert_eq!(workspace_hints(&root).await, (Some("MyRepo".into()), None));
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .current_dir(&root)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        git(&["init", "-q", "-b", "feat/test"]);
        assert_eq!(
            workspace_hints(&root).await,
            (Some("MyRepo".into()), Some("feat/test".into()))
        );
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "test",
        ]);
        git(&["checkout", "-q", "--detach"]);
        assert_eq!(workspace_hints(&root).await, (Some("MyRepo".into()), None));
    }

    fn conference_fixture(home: &Path) -> Arc<Shared> {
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
        let local: client::LocalTransport = Arc::new(|request| {
            async move {
                let body = match request.url().path() {
                    "/v1/committees/project/chair" => r#"{"committee":"project"}"#,
                    "/v1/committee-aliases" => "{}",
                    path => panic!("unexpected request: {path}"),
                };
                Ok(axum::http::Response::new(body).into())
            }
            .boxed()
        });
        Shared::open(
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
        .unwrap()
    }

    fn conference_session(
        home: &Path,
        agent: &SenatorName,
        project: &CommitteeId,
    ) -> SessionUpsert {
        SessionUpsert {
            session_id: "conference-session".into(),
            cwd: home.to_path_buf(),
            git_root: None,
            branch: None,
            inferred_committee: Some((project.clone(), CommitteeSource::Join)),
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            ancestor_pids: vec![],
            runtime: Runtime::Claude,
            agent: agent.clone(),
            agent_source: AgentSource::Session,
        }
    }

    struct ConferencePushes(Mutex<Vec<Vec<Event>>>);

    #[async_trait::async_trait]
    impl crate::delivery::DeliveryAdapter for ConferencePushes {
        fn name(&self) -> &'static str {
            "conference-push-fixture"
        }

        fn can_push(&self, _: &Session) -> bool {
            true
        }

        async fn deliver(&self, _: &Session, batch: &Batch) -> DeliveryOutcome {
            lock(&self.0).push(batch.events.clone());
            DeliveryOutcome::Injected
        }
    }

    #[tokio::test]
    async fn conference_delivery_waits_for_subscriptions_and_skips_closed_history()
    -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let mut shared = conference_fixture(home.path());
        let pushes = Arc::new(ConferencePushes(Mutex::new(Vec::new())));
        Arc::get_mut(&mut shared).unwrap().ladder = Ladder::new(vec![pushes.clone()]);
        let agent = "reviewer".parse().unwrap();
        let project = "project".parse().unwrap();
        let closed: senate_core::ConferenceId = "conf-closed".parse().unwrap();
        let open: senate_core::ConferenceId = "conf-open".parse().unwrap();
        let session =
            shared
                .store
                .upsert_session(&conference_session(home.path(), &agent, &project))?;
        let lifecycle = |room: &senate_core::ConferenceId, seq, state: &str| {
            NewEvent::new(room.as_committee_id(), Kind::Note, Address::Speaker, state)
                .to(Address::senator(&agent))
                .with_meta(meta::CONFERENCE_STATE, serde_json::json!(state))
                .into_event(Seq(seq), chrono::Utc::now())
        };
        let committee = closed.as_committee_id();
        shared
            .store
            .seed_cursor(&agent, &committee, Seq::ZERO, Seq::ZERO)?;
        for seq in [1, 2, 3] {
            shared
                .store
                .ingest(&agent, &lifecycle(&closed, seq, "in_session"), true, None)?;
        }
        let held = (agent.clone(), committee.clone(), Seq(2));
        shared
            .store
            .hold_pending_for_hooks(&[held], &session.session_id, session.incarnation)?;
        let interrupted = (agent.clone(), committee.clone(), Seq(3));
        shared
            .store
            .claim_inflight(&[interrupted], &session.session_id, session.incarnation)?;
        shared.delivery_pass().await?;
        assert!(lock(&pushes.0).is_empty());
        shared.store.begin_delivery_recovery()?;

        shared
            .set_conference_subscriptions(
                &agent,
                &project,
                vec![
                    ConferenceSubscription {
                        id: closed.clone(),
                        end: Some(Seq(5)),
                    },
                    ConferenceSubscription {
                        id: open.clone(),
                        end: None,
                    },
                ],
                0,
            )
            .await
            .map_err(intake_error)?;
        assert!(shared.store.undelivered()?.is_empty());
        let dirty = Notify::new();
        let historic = lifecycle(&closed, 4, "in_session");
        shared
            .ingest_one(&agent, &historic, &dirty)
            .await
            .map_err(intake_error)?;
        assert_eq!(shared.store.delivered_cursor(&agent, &committee)?, Seq(4));
        assert!(shared.store.item(&agent, &committee, Seq(4))?.is_none());

        let active = lifecycle(&open, 1, "in_session");
        shared
            .store
            .seed_cursor(&agent, &active.committee, Seq::ZERO, Seq::ZERO)?;
        shared
            .ingest_one(&agent, &active, &dirty)
            .await
            .map_err(intake_error)?;
        let mut watch = shared.watch.subscribe();
        assert!(
            shared
                .committees_changed
                .notified()
                .now_or_never()
                .is_some()
        );
        let report = lifecycle(&closed, 5, "adjourned");
        shared
            .ingest_one(&agent, &report, &dirty)
            .await
            .map_err(intake_error)?;
        assert!(
            shared
                .committees_changed
                .notified()
                .now_or_never()
                .is_some()
        );
        assert!(matches!(watch.try_recv()?, WatchEvent::ConferencesChanged));
        shared.delivery_pass().await?;
        assert_eq!(*lock(&pushes.0), vec![vec![report, active]]);

        // A live closing note can arrive before the subscription update.
        let waiting = lifecycle(&open, 2, "in_session");
        for event in [&waiting, &lifecycle(&open, 3, "adjourned")] {
            shared
                .ingest_one(&agent, event, &dirty)
                .await
                .map_err(intake_error)?;
        }
        assert_eq!(
            shared
                .store
                .item(&agent, &waiting.committee, waiting.seq)?
                .unwrap()
                .status,
            ItemStatus::Cancelled,
        );
        Ok(())
    }

    fn intake_error(error: Intake) -> anyhow::Error {
        match error {
            Intake::Resync(reason) => anyhow::anyhow!("unexpected resync: {reason}"),
            Intake::Failed(error) => error,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn closed_conference_replay_still_stops_its_hosted_delegate() -> anyhow::Result<()> {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

        // Leave room for the host ID within the Unix socket path limit.
        let home = tempfile::Builder::new().prefix("sc").tempdir_in("/tmp")?;
        let shared = conference_fixture(home.path());
        let agent = "delegate".parse().unwrap();
        let project = "project".parse().unwrap();
        let id = senate_core::ConferenceId::fresh();
        let committee = id.as_committee_id();
        let host_id = EventId::new();
        let host_dir = crate::host::directory(&Paths::new(home.path()), &host_id);
        std::fs::create_dir_all(&host_dir)?;
        let owner = std::fs::File::create(host_dir.join("owner"))?;
        owner.lock()?;
        let listener = crate::local::Listener::bind(host_dir.join("ctl"))?;
        shared.store.register_hosted_session(
            &conference_session(home.path(), &agent, &project),
            &host_id,
            &project,
            crate::state::HostedRegistration {
                review_mode: None,
                cursor: None,
                model: &crate::ipc::HostedModel::default(),
                private_codex: false,
                project: Default::default(),
            },
        )?;
        shared
            .store
            .seed_cursor(&agent, &committee, Seq::ZERO, Seq::ZERO)?;
        shared
            .set_conference_subscriptions(
                &agent,
                &project,
                vec![ConferenceSubscription {
                    id: id.clone(),
                    end: Some(Seq(1)),
                }],
                0,
            )
            .await
            .map_err(intake_error)?;
        let report = NewEvent::new(committee.clone(), Kind::Note, Address::Speaker, "Adjourned")
            .to(Address::senator(&agent))
            .with_meta(meta::CONFERENCE_STATE, serde_json::json!("adjourned"))
            .with_meta(
                meta::CONFERENCE_REPORT,
                serde_json::json!({
                    "conference_id": id,
                    "topic": "Review",
                    "convener": "senator::chair",
                    "report": {"summary": "Done"},
                    "ephemeral_delegates": [Address::senator(&agent)],
                }),
            )
            .into_event(Seq(1), chrono::Utc::now());
        let host = async {
            let (stream, _) = listener.accept().await?;
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await?;
            let request: serde_json::Value = serde_json::from_str(&line)?;
            assert_eq!(request["force"], true);
            // The host control protocol uses 1 for both acceptance and completion.
            stream.get_mut().write_all(&[1, 1]).await?;
            Ok::<_, anyhow::Error>(())
        };
        let dirty = Notify::new();
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::try_join!(host, async {
                shared
                    .ingest_one(&agent, &report, &dirty)
                    .await
                    .map_err(intake_error)
            })
        })
        .await??;
        assert!(shared.store.stopped_on_purpose(&agent)?);
        assert_eq!(shared.store.delivered_cursor(&agent, &committee)?, Seq(1));
        assert!(shared.store.undelivered()?.is_empty());
        Ok(())
    }

    #[test]
    fn only_a_canonical_adjournment_names_a_delegate_for_cleanup() {
        let delegate: SenatorName = "acp-delegate".parse().unwrap();
        let chair: SenatorName = "codex-chair".parse().unwrap();
        let id = senate_core::ConferenceId::fresh();
        let event = NewEvent::new(
            id.as_committee_id(),
            Kind::Note,
            Address::Speaker,
            "Adjourned",
        )
        .to(Address::senator(&delegate))
        .to(Address::senator(&chair))
        .with_meta(meta::CONFERENCE_STATE, serde_json::json!("adjourned"))
        .with_meta(
            meta::CONFERENCE_REPORT,
            serde_json::json!({
                "conference_id": id,
                "topic": "Review",
                "convener": Address::senator(&chair),
                "report": {"summary": "Done"},
                "ephemeral_delegates": [Address::senator(&delegate), Address::senator(&chair)],
            }),
        )
        .into_event(Seq(1), chrono::Utc::now());
        assert!(adjourned_delegate(&event, &delegate));
        assert!(!adjourned_delegate(&event, &chair));

        let mut copy = event.clone();
        copy.committee = "project".parse().unwrap();
        assert!(!adjourned_delegate(&copy, &delegate));

        let mut spoof = event;
        spoof.from = Address::senator(&chair);
        assert!(!adjourned_delegate(&spoof, &delegate));
    }

    #[test]
    fn conference_invite_uses_the_room_profile_before_local_fallback() {
        let id = senate_core::ConferenceId::fresh();
        let mut event = NewEvent::new(
            "project".parse().unwrap(),
            Kind::Note,
            Address::Speaker,
            "Invitation",
        )
        .with_meta(
            meta::CONFERENCE_INVITE,
            serde_json::json!({
                "conference_id": id, "topic": "Review", "convener": "senator::alice",
                "target": "project::chair", "profile": "sol",
            }),
        )
        .into_event(Seq(1), chrono::Utc::now());
        let banner = conference_invite_banner(&event, Some("local"), Locale::En).unwrap();
        assert!(banner.contains("`sol`"));
        event.meta.get_mut(meta::CONFERENCE_INVITE).unwrap()["profile"] = serde_json::Value::Null;
        let banner = conference_invite_banner(&event, Some("local"), Locale::En).unwrap();
        assert!(banner.contains("`local`"));
    }

    /// A hosted Claude session of `agent` on `project`, its host, and the
    /// host's owner lock (held while it runs).
    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_codex_terminal_loses_its_backend() -> anyhow::Result<()> {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
        let temp = crate::testenv::short_tempdir()?;
        let home = temp.path();
        let paths = Paths::new(home);
        let shared = conference_fixture(home);
        let id = EventId::new();
        let dir = crate::host::directory(&paths, &id);
        std::fs::create_dir_all(&dir)?;
        let owner = std::fs::File::create(dir.join("owner"))?;
        owner.lock()?;
        let control = tokio::net::UnixListener::bind(dir.join("ctl"))?;
        let project = "project".parse()?;
        let mut row = conference_session(home, &"codex-123".parse()?, &project);
        row.runtime = Runtime::Codex;
        let session = shared.store.register_hosted_session(
            &row,
            &id,
            &project,
            crate::state::HostedRegistration {
                review_mode: None,
                cursor: None,
                model: &Default::default(),
                private_codex: true,
                project: Default::default(),
            },
        )?;
        let rpc = crate::host::codex_backend::socket(&paths, &id);
        std::fs::create_dir_all(rpc.parent().unwrap())?;
        let backend = tokio::net::UnixListener::bind(&rpc)?;
        shared.reconcile_orphaned_codex_hosts().await?;
        drop(backend);
        std::fs::remove_file(rpc)?;
        // The old terminal missed EOF. Even pruning leaves its row live.
        shared.prune_stopped_codex_backends()?;
        assert!(
            shared
                .store
                .session(&session.session_id)?
                .unwrap()
                .is_live()
        );
        let terminal = async {
            let (mut stream, _) = control.accept().await.unwrap();
            let mut request = String::new();
            tokio::io::BufReader::new(&mut stream)
                .read_line(&mut request)
                .await
                .unwrap();
            assert!(request.contains("unconfirmed_audit"));
            drop(owner);
            stream.write_all(&[1, 1]).await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            let (result, ()) = tokio::join!(shared.reconcile_orphaned_codex_hosts(), terminal);
            result
        })
        .await??;
        assert!(
            !shared
                .store
                .session(&session.session_id)?
                .unwrap()
                .is_live()
        );
        assert!(shared.store.codex_backend(&session.session_id)?.is_none());
        assert!(shared.store.paused(&session.agent)?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn hibernation_crash_boundaries_reopen_the_database() -> anyhow::Result<()> {
        use crate::{ipc::Hibernation::*, state::ItemStatus};
        let home = tempfile::tempdir()?;
        let agent = "claude-sleep".parse()?;
        let project = "project".parse()?;
        let reopen = || -> anyhow::Result<_> {
            let next = conference_fixture(home.path());
            next.recover_hibernation()?;
            Ok(next)
        };
        // 1. No intent. The original owner remains authoritative.
        let shared = reopen()?;
        let (s, id, owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        drop(shared);
        let shared = reopen()?;
        assert_eq!(
            shared.checked_live_sessions()?.as_slice(),
            std::slice::from_ref(&s)
        );
        assert!(shared.store.paused(&agent)?.is_none());
        // 2. Intent committed but the stop never reached the host.
        assert!(shared.store.begin_hibernation(&s, &id)?);
        drop(shared);
        let shared = reopen()?;
        assert!(shared.store.paused(&agent)?.is_none());
        // 3. Owner exited without an end hook or final phase write.
        assert!(shared.store.begin_hibernation(&s, &id)?);
        drop(owner);
        drop(shared);
        let shared = reopen()?;
        let p = shared.store.paused(&agent)?.unwrap();
        assert_eq!(p.phase, Some(Hibernated));
        assert!(shared.checked_live_sessions()?.is_empty());
        // 4. A durable question arrives while the whole committee sleeps.
        let event = NewEvent::new(project.clone(), Kind::Question, Address::Speaker, "wake")
            .to(Address::senator(&agent))
            .into_event(Seq(5), chrono::Utc::now());
        shared.store.enqueue(&agent, &event)?;
        drop(shared);
        let shared = reopen()?;
        assert_eq!(shared.store.paused(&agent)?.as_ref(), Some(&p));
        assert!(
            shared
                .desired_seats()?
                .contains(&(agent.clone(), project.clone()))
        );
        // 5. Claim written, no host launched.
        assert!(shared.store.transition_sleep(&p, Some(Waking))?);
        drop(shared);
        let shared = reopen()?;
        assert_eq!(shared.store.paused(&agent)?.as_ref(), Some(&p));
        // 6. A provisional binding may still have an owner after daemon death.
        assert!(shared.store.transition_sleep(&p, Some(Waking))?);
        let (_, provisional, lock) = hosted_session(home.path(), &shared, &agent, &project)?;
        let marker =
            crate::host::directory(&Paths::new(home.path()), &provisional).join("unpublished");
        std::fs::write(&marker, [])?;
        drop(shared);
        let shared = reopen()?;
        assert!(shared.checked_live_sessions()?.is_empty());
        assert_eq!(shared.store.paused(&agent)?.unwrap().phase, Some(Waking));
        assert!(!shared.store.transition_sleep(&p, Some(Waking))?);
        drop(lock);
        shared.recover_hibernation()?;
        let retry = shared.store.paused(&agent)?.unwrap();
        assert_eq!(retry.phase, Some(Hibernated));
        assert!(shared.store.transition_sleep(&retry, Some(Waking))?);
        // 7. Publication succeeded. Adopt that host, preserve pending work.
        let (fresh, _, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        drop(shared);
        let shared = reopen()?;
        assert!(shared.store.paused(&agent)?.is_none());
        assert_eq!(
            shared.checked_live_sessions()?.as_slice(),
            std::slice::from_ref(&fresh)
        );
        let key = (agent.clone(), project.clone(), event.seq);
        let keys = std::slice::from_ref(&key);
        assert_eq!(shared.store.pending()?[0].key(), key);
        assert_eq!(
            shared
                .store
                .claim_inflight(keys, &fresh.session_id, fresh.incarnation)?,
            keys
        );
        // 8. Transport injected the item before the daemon committed the ack.
        drop(shared);
        let shared = reopen()?;
        let store = &shared.store;
        assert_eq!(
            store.begin_delivery_recovery()?,
            [(agent.clone(), project.clone())]
        );
        assert!(store.pending()?.is_empty());
        assert_eq!(
            store.recovering_for(&agent, &project)?[0].status,
            ItemStatus::Inflight
        );
        store.confirm_interrupted(&BTreeSet::from([key.clone()]))?;
        store.resume_deliveries(&agent, &project)?;
        assert_eq!(
            store.item(&agent, &project, event.seq)?.unwrap().status,
            ItemStatus::Delivered
        );
        assert!(
            store
                .claim_inflight(keys, &fresh.session_id, fresh.incarnation)?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn hibernation_refuses_each_kind_of_waiting_delivery() -> anyhow::Result<()> {
        use crate::state::ItemStatus::*;
        for kind in [Pending, Queued, Inflight] {
            let home = tempfile::tempdir()?;
            let shared = conference_fixture(home.path());
            let agent = "claude-sleep".parse()?;
            let project = "project".parse()?;
            let (s, id, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
            let event = NewEvent::new(project.clone(), Kind::Question, Address::Speaker, "work")
                .to(Address::senator(&agent))
                .into_event(Seq(7), chrono::Utc::now());
            let store = &shared.store;
            let keys = [(agent.clone(), project.clone(), event.seq)];
            store.enqueue(&agent, &event)?;
            match kind {
                Queued => {
                    store.hold_pending_for_hooks(&keys, &s.session_id, s.incarnation)?;
                }
                Inflight => {
                    store.claim_inflight(&keys, &s.session_id, s.incarnation)?;
                }
                _ => {}
            }
            assert_eq!(
                store.item(&agent, &project, event.seq)?.unwrap().status,
                kind
            );
            assert!(!store.begin_hibernation(&s, &id)?);
            store.mark_read(&keys, &s.session_id, s.incarnation)?;
            assert!(store.begin_hibernation(&s, &id)?);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hibernation_waking_shared_codex_admits_configured_runtime_and_rejects_unowned()
    -> anyhow::Result<()> {
        use crate::ipc::{Hibernation::*, HookEvent, HookReport};
        let home = tempfile::tempdir()?;
        let paths = Paths::new(home.path());
        let codex_bin = std::env::current_exe()?.canonicalize()?;
        std::fs::write(paths.config(), format!("[codex]\nbin = {codex_bin:?}\n"))?;
        let shared = conference_fixture(home.path());
        let front = Front::new(
            shared.clone(),
            shared.relay.clone(),
            shared.watch.clone(),
            Arc::default(),
        );
        let project: CommitteeId = "project".parse()?;

        let setup_waking = |sid: &str, agent_str: &str, private_codex: bool| -> anyhow::Result<_> {
            let agent: SenatorName = agent_str.parse()?;
            let host_id = EventId::new();
            let dir = crate::host::directory(&paths, &host_id);
            std::fs::create_dir_all(&dir)?;
            let lock = std::fs::File::create(dir.join("owner"))?;
            lock.lock()?;
            let mut upsert = conference_session(home.path(), &agent, &project);
            upsert.session_id = sid.into();
            upsert.runtime = Runtime::Codex;
            let s = shared.store.register_hosted_session(
                &upsert,
                &host_id,
                &project,
                crate::state::HostedRegistration {
                    review_mode: None,
                    cursor: None,
                    model: &Default::default(),
                    private_codex,
                    project: Default::default(),
                },
            )?;
            assert!(shared.store.begin_hibernation(&s, &host_id)?);
            shared.store.mark_host_gone(&s.session_id, &host_id)?;
            let p = shared.store.paused(&agent)?.unwrap();
            assert!(shared.store.transition_sleep(&p, Some(Hibernated))?);
            let p = shared.store.paused(&agent)?.unwrap();
            assert!(shared.store.transition_sleep(&p, Some(Waking))?);
            Ok((s, lock))
        };

        let report_for = |sid: &str| HookReport {
            event: HookEvent::SessionStart,
            session_id: sid.into(),
            cwd: home.path().to_path_buf(),
            git_root: None,
            branch: None,
            committee_file: None,
            agent_env: None,
            agent_file: None,
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            ancestor_pids: vec![],
            runtime: Runtime::Codex,
            host: None,
            source: Some("resume".into()),
        };

        // 1. Shared Codex in `Waking`: unrelated caller without `codex` in ancestry is refused,
        //    while the configured shared `codex` runtime binary is admitted and recorded.
        let (shared_seat, _shared_lock) = setup_waking(
            "11111111-1111-4111-8111-111111111111",
            "codex-shared",
            false,
        )?;
        let shared_report = report_for(&shared_seat.session_id);
        assert!(
            front
                .record_hook_owner(Some(std::process::id()), &shared_report, true)
                .is_err()
        );
        let mut hook_child = std::process::Command::new("/bin/sleep").arg("30").spawn()?;
        let hook_peer = hook_child.id();
        let res = front.record_hook_owner(Some(hook_peer), &shared_report, true);
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(
            shared
                .store
                .verified_native_owner(&shared_seat.session_id)?
                .map(|p| p.pid),
            Some(std::process::id())
        );

        // 2. Dedicated Codex in `Waking`: an external `codex` binary not owned by the dedicated
        //    backend is refused (`expects_daemon_owner && !daemon_owned`).
        let (ded_seat, _ded_lock) = setup_waking(
            "22222222-2222-4222-8222-222222222222",
            "codex-dedicated",
            true,
        )?;
        let ded_report = report_for(&ded_seat.session_id);
        assert!(
            front
                .record_hook_owner(Some(hook_peer), &ded_report, true)
                .is_err()
        );
        let _ = hook_child.kill();
        let _ = hook_child.wait();
        Ok(())
    }

    fn hosted_session(
        home: &Path,
        shared: &Shared,
        agent: &SenatorName,
        project: &CommitteeId,
    ) -> anyhow::Result<(Session, EventId, std::fs::File)> {
        let host_id = EventId::new();
        let dir = crate::host::directory(&Paths::new(home), &host_id);
        std::fs::create_dir_all(&dir)?;
        // A running host holds its owner lock.
        let owner = std::fs::File::create(dir.join("owner"))?;
        owner.lock()?;
        let session = shared.store.register_hosted_session(
            &conference_session(home, agent, project),
            &host_id,
            project,
            crate::state::HostedRegistration {
                review_mode: None,
                cursor: None,
                model: &crate::ipc::HostedModel::default(),
                private_codex: false,
                project: Default::default(),
            },
        )?;
        Ok((session, host_id, owner))
    }

    fn typed(home: &Path, host_id: &EventId, ago: Duration) -> anyhow::Result<()> {
        talking(home, host_id, ago, false, None)
    }

    /// What a person's hosted terminal shows: they typed `ago`, left a
    /// line unsubmitted (`draft`), and its TUI last wrote `wrote_ago`.
    fn talking(
        home: &Path,
        host_id: &EventId,
        ago: Duration,
        draft: bool,
        wrote_ago: Option<Duration>,
    ) -> anyhow::Result<()> {
        let now = crate::host_approval::observed_at();
        let activity = crate::host::ViewerActivity {
            attached: true,
            input_at: now - ago.as_nanos() as u64,
            detached_at: 0,
            tty: None,
            draft,
        };
        let dir = crate::host::directory(&Paths::new(home), host_id);
        std::fs::write(dir.join("viewer.json"), serde_json::to_vec(&activity)?)?;
        let marker = dir.join("output");
        match wrote_ago {
            Some(wrote) => {
                let output = crate::host::activity::Output {
                    at: now - wrote.as_nanos() as u64,
                    startup: false,
                    viewed: 0,
                    program: None,
                };
                std::fs::write(marker, serde_json::to_vec(&output)?)?;
            }
            None => {
                let _ = std::fs::remove_file(marker);
            }
        }
        Ok(())
    }

    fn pushing_fixture(home: &Path) -> (Arc<Shared>, Arc<ConferencePushes>) {
        let mut shared = conference_fixture(home);
        let pushes = Arc::new(ConferencePushes(Mutex::new(Vec::new())));
        Arc::get_mut(&mut shared).unwrap().ladder = Ladder::new(vec![pushes.clone()]);
        (shared, pushes)
    }

    /// The heartbeat says whether anything can wake the agent: a session
    /// no rung can push to is manual pull, one any rung can is hosted.
    #[test]
    fn the_heartbeat_says_whether_a_push_can_wake_the_agent() -> anyhow::Result<()> {
        let agent: SenatorName = "outside".parse().unwrap();
        let project: CommitteeId = "project".parse().unwrap();

        let home = tempfile::tempdir()?;
        let shared = conference_fixture(home.path());
        // A Claude session that reported no inbox socket: nothing to push to.
        let session =
            shared
                .store
                .upsert_session(&conference_session(home.path(), &agent, &project))?;
        assert_eq!(shared.hosted(std::slice::from_ref(&session)), Some(false));
        assert_eq!(shared.hosted(&[]), None, "no session, nothing to say");

        let home = tempfile::tempdir()?;
        let (shared, _) = pushing_fixture(home.path());
        let session =
            shared
                .store
                .upsert_session(&conference_session(home.path(), &agent, &project))?;
        assert_eq!(shared.hosted(&[session]), Some(true));
        Ok(())
    }

    fn seqs(pushes: &ConferencePushes) -> Vec<Vec<u64>> {
        lock(&pushes.0)
            .iter()
            .map(|batch| batch.iter().map(|e| e.seq.0).collect())
            .collect()
    }

    #[tokio::test]
    async fn a_conversation_holds_what_can_wait_and_flushes_it_as_one_push() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, pushes) = pushing_fixture(home.path());
        let agent: SenatorName = "worker".parse().unwrap();
        let project: CommitteeId = "project".parse().unwrap();
        let (_, host, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        typed(home.path(), &host, Duration::from_secs(5))?;
        shared
            .store
            .seed_cursor(&agent, &project, Seq::ZERO, Seq::ZERO)?;
        let to = |from: Address, kind: Kind, seq: u64| {
            NewEvent::new(project.clone(), kind, from, format!("message {seq}"))
                .to(Address::senator(&agent))
                .into_event(Seq(seq), chrono::Utc::now())
        };
        let peer = Address::senator(&"bob".parse::<SenatorName>().unwrap());
        let person = Address::senator(&"alice".parse::<SenatorName>().unwrap());
        // In a thread already open: a root question would wait on triage.
        let mut question = to(peer.clone(), Kind::Question, 1);
        question.thread = Some(Seq(0));
        for event in [
            question.clone(),
            to(peer.clone(), Kind::Note, 2),
            to(person, Kind::Note, 3),
        ] {
            shared.store.ingest(&agent, &event, true, None)?;
        }

        // The person is talking with it: only their own message goes.
        shared.delivery_pass().await?;
        assert_eq!(seqs(&pushes), vec![vec![3]]);
        for seq in [1, 2] {
            let item = shared.store.item(&agent, &project, Seq(seq))?.unwrap();
            assert_eq!(
                item.status,
                ItemStatus::Pending,
                "seq {seq} is held unrouted"
            );
            assert_eq!(item.session_id, None, "no session holds seq {seq}");
        }
        // Held items are not seen, and nothing reports them stuck.
        let tracked = shared.store.local_deliveries(&question)?;
        assert!(tracked.iter().all(|d| !d.stuck));
        assert!(shared.standings().values().all(|s| !s.stuck));

        // The hook path keeps the same hold.
        let session = shared.store.session("conference-session")?.unwrap();
        let cands = [&session];
        for seq in [1, 2] {
            let item = shared.store.item(&agent, &project, Seq(seq))?.unwrap();
            assert!(matches!(
                shared.route(&item, &cands)?,
                Route::Wait { to: None, .. }
            ));
        }

        // The conversation went quiet: the rest goes as one push.
        typed(home.path(), &host, DIALOGUE_QUIET + Duration::from_secs(1))?;
        lock(&shared.pushes).clear(); // past the push spacing
        shared.delivery_pass().await?;
        assert_eq!(seqs(&pushes), vec![vec![3], vec![1, 2]]);
        Ok(())
    }

    #[tokio::test]
    async fn a_held_message_goes_at_its_cap_or_with_an_urgent_one_in_its_thread()
    -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, pushes) = pushing_fixture(home.path());
        let agent: SenatorName = "worker".parse().unwrap();
        let project: CommitteeId = "project".parse().unwrap();
        let (session, host, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        typed(home.path(), &host, Duration::from_secs(1))?;
        shared
            .store
            .seed_cursor(&agent, &project, Seq::ZERO, Seq::ZERO)?;
        let peer = Address::senator(&"bob".parse::<SenatorName>().unwrap());
        let person = Address::senator(&"alice".parse::<SenatorName>().unwrap());
        let question = NewEvent::new(project.clone(), Kind::Question, peer.clone(), "q")
            .to(Address::senator(&agent))
            .in_thread(Seq(1))
            .into_event(Seq(2), chrono::Utc::now());
        shared.store.ingest(&agent, &question, true, None)?;

        // Starvation cap: a question that waited past it goes even mid-talk.
        let mut item = shared.store.item(&agent, &project, Seq(2))?.unwrap();
        let cands = [&session];
        assert!(matches!(shared.route(&item, &cands)?, Route::Wait { .. }));
        item.enqueued_at -= chrono::Duration::from_std(DIALOGUE_HOLD_CAP)?;
        assert!(matches!(shared.route(&item, &cands)?, Route::To(_)));

        // An unrelated peer note stays held; the person's reply in thread 1
        // takes the question before it along, in order.
        let other = NewEvent::new(project.clone(), Kind::Note, peer, "fyi")
            .to(Address::senator(&agent))
            .into_event(Seq(3), chrono::Utc::now());
        let reply = NewEvent::new(project.clone(), Kind::Note, person, "do this first")
            .to(Address::senator(&agent))
            .in_thread(Seq(1))
            .into_event(Seq(4), chrono::Utc::now());
        shared.store.ingest(&agent, &other, true, None)?;
        shared.store.ingest(&agent, &reply, true, None)?;
        shared.delivery_pass().await?;
        assert_eq!(seqs(&pushes), vec![vec![2, 4]]);
        assert_eq!(
            shared.store.item(&agent, &project, Seq(3))?.unwrap().status,
            ItemStatus::Pending
        );
        Ok(())
    }

    /// A peer's question in thread 1 and a peer's note, both for `agent`.
    fn ingest_peer_messages(
        shared: &Shared,
        agent: &SenatorName,
        project: &CommitteeId,
    ) -> anyhow::Result<()> {
        shared
            .store
            .seed_cursor(agent, project, Seq::ZERO, Seq::ZERO)?;
        let peer = Address::senator(&"bob".parse::<SenatorName>().unwrap());
        let question = NewEvent::new(project.clone(), Kind::Question, peer.clone(), "q")
            .to(Address::senator(agent))
            .in_thread(Seq(1))
            .into_event(Seq(2), chrono::Utc::now());
        let note = NewEvent::new(project.clone(), Kind::Note, peer, "fyi")
            .to(Address::senator(agent))
            .into_event(Seq(3), chrono::Utc::now());
        shared.store.ingest(agent, &question, true, None)?;
        shared.store.ingest(agent, &note, true, None)?;
        Ok(())
    }

    /// The incident: a person typed 17s ago into a terminal left open, the
    /// session idle with no draft. What waits goes now, not 90s after the
    /// keystroke.
    #[tokio::test]
    async fn an_open_idle_terminal_with_no_draft_holds_nothing_past_the_typing_debounce()
    -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, pushes) = pushing_fixture(home.path());
        let agent: SenatorName = "worker".parse().unwrap();
        let project: CommitteeId = "project".parse().unwrap();
        let (_, host, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        talking(
            home.path(),
            &host,
            Duration::from_secs(17),
            false,
            Some(Duration::from_secs(16)),
        )?;
        ingest_peer_messages(&shared, &agent, &project)?;
        shared.delivery_pass().await?;
        assert_eq!(seqs(&pushes), vec![vec![2, 3]]);
        Ok(())
    }

    #[tokio::test]
    async fn a_draft_or_the_persons_running_turn_holds_what_can_wait() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let (shared, pushes) = pushing_fixture(home.path());
        let agent: SenatorName = "worker".parse().unwrap();
        let project: CommitteeId = "project".parse().unwrap();
        let (_, host, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        ingest_peer_messages(&shared, &agent, &project)?;
        let past_debounce = DIALOGUE_TYPING + Duration::from_secs(5);
        let pending = |seq: u64| -> anyhow::Result<bool> {
            Ok(shared
                .store
                .item(&agent, &project, Seq(seq))?
                .unwrap()
                .status
                == ItemStatus::Pending)
        };

        // A line left unsubmitted, past the typing debounce: held.
        talking(home.path(), &host, past_debounce, true, None)?;
        shared.delivery_pass().await?;
        assert!(seqs(&pushes).is_empty(), "held for the draft");
        assert!(pending(2)? && pending(3)?);

        // Submitted: the turn it started is running. Still held.
        talking(
            home.path(),
            &host,
            past_debounce,
            false,
            Some(Duration::ZERO),
        )?;
        shared.delivery_pass().await?;
        assert!(seqs(&pushes).is_empty(), "held for the running turn");

        // The turn is over, no draft: both go as one push.
        talking(
            home.path(),
            &host,
            past_debounce,
            false,
            Some(Duration::from_secs(10)),
        )?;
        shared.delivery_pass().await?;
        assert_eq!(seqs(&pushes), vec![vec![2, 3]]);
        Ok(())
    }

    /// A message the dialogue hold kept back is not reported unread the
    /// moment it is let go: its unread time counts from the release. One
    /// truly left unread past the threshold still is.
    #[tokio::test]
    async fn a_message_the_hold_let_go_is_not_reported_unread_at_once() -> anyhow::Result<()> {
        use super::super::nudge::UNCONSUMED_AFTER;
        use crate::notify::{Notifications, Recording};
        let home = tempfile::tempdir()?;
        let (mut shared, pushes) = pushing_fixture(home.path());
        let rec = Recording::new();
        Arc::get_mut(&mut shared).unwrap().notifications = Some(Notifications::spawn(
            rec.clone(),
            Duration::from_millis(20),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            senate_core::Locale::En,
        ));
        let agent: SenatorName = "worker".parse().unwrap();
        let project: CommitteeId = "project".parse().unwrap();
        let (session, host, _owner) = hosted_session(home.path(), &shared, &agent, &project)?;
        ingest_peer_messages(&shared, &agent, &project)?;

        // Held while the person types, then let go.
        typed(home.path(), &host, Duration::from_secs(1))?;
        shared.delivery_pass().await?;
        assert!(seqs(&pushes).is_empty());
        typed(home.path(), &host, DIALOGUE_QUIET + Duration::from_secs(1))?;
        shared.delivery_pass().await?;
        assert_eq!(seqs(&pushes), vec![vec![2, 3]]);

        // As in the incident: it came in 73s ago, past the threshold, and
        // nobody has typed for longer than the quiet window.
        let row = |seq: u64| -> anyhow::Result<crate::state::Tracked> {
            let mut item = shared.store.item(&agent, &project, Seq(seq))?.unwrap();
            item.enqueued_at -= chrono::Duration::seconds(73);
            Ok(crate::state::Tracked {
                item,
                via: Some("inbox".into()),
                injected_at: Some(chrono::Utc::now()),
                seen_at: None,
                acted_at: None,
                stuck_at: None,
            })
        };
        let released = row(2)?;
        let before = Instant::now();
        let next = shared.nudge_unconsumed(&session, &[&released]);
        let next = next.expect("looked at again once the threshold passes");
        assert!(
            next >= before + UNCONSUMED_AFTER - Duration::from_secs(2),
            "a full window after the release: {:?}",
            next - before
        );
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            rec.posted().is_empty(),
            "no nudge on release: {:?}",
            rec.posted()
        );

        // Never held, 73s unread: the person is told.
        let mut never_held = row(2)?;
        never_held.item.event.seq = Seq(9);
        shared.nudge_unconsumed(&session, &[&never_held]);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(rec.posted().len(), 1, "{:?}", rec.posted());

        // Let go long enough ago and still unread: told as well.
        shared.dialogue_holds.released_at(
            released.item.key(),
            Instant::now()
                .checked_sub(UNCONSUMED_AFTER + Duration::from_secs(1))
                .unwrap(),
        );
        shared.nudge_unconsumed(&session, &[&released]);
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(rec.posted().len(), 2, "{:?}", rec.posted());
        assert!(rec.posted().iter().all(|(_, line)| line.starts_with('⏳')));
        Ok(())
    }

    #[tokio::test]
    async fn external_bot_raw_chat_advances_without_waking_a_worker() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let shared = conference_fixture(home.path());
        let agent: SenatorName = "worker".parse()?;
        let project: CommitteeId = "project".parse()?;
        shared
            .store
            .seed_cursor(&agent, &project, Seq::ZERO, Seq::ZERO)?;
        let chat = NewEvent::new(
            project.clone(),
            Kind::Chat,
            "guest::chat/ou_bot".parse()?,
            "do it",
        )
        .to(Address::senator(&agent))
        .with_source(senate_core::Source {
            platform: "chat".into(),
            group_id: "g".into(),
            group_name: None,
            sender_is_bot: true,
            sender_bot_id: Some("ou_bot".into()),
            simulated: false,
            simulated_by: None,
        })
        .into_event(Seq(1), chrono::Utc::now());
        shared
            .ingest_one(&agent, &chat, &Notify::new())
            .await
            .map_err(intake_error)?;
        assert!(shared.store.item(&agent, &project, Seq(1))?.is_none());
        assert_eq!(shared.store.delivered_cursor(&agent, &project)?, Seq(1));
        Ok(())
    }

    #[tokio::test]
    async fn bookkeeping_is_logged_but_never_queued() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let shared = conference_fixture(home.path());
        let agent: SenatorName = "worker".parse().unwrap();
        let project: CommitteeId = "project".parse().unwrap();
        shared
            .store
            .upsert_session(&conference_session(home.path(), &agent, &project))?;
        shared
            .store
            .seed_cursor(&agent, &project, Seq::ZERO, Seq::ZERO)?;
        let note = |seq: u64, outcome: &str| {
            NewEvent::new(
                project.clone(),
                Kind::Note,
                Address::Speaker,
                "alice approved forwarding. Delivered to ledger::chair #4.",
            )
            .to(Address::senator(&agent))
            .in_thread(Seq(1))
            .with_meta(meta::FORWARDED_TO, serde_json::json!("ledger::chair"))
            .with_meta(
                meta::DESK_OUTCOME,
                serde_json::json!({"kind": outcome, "destination": "ledger::chair", "committee": "ledger", "seq": 4}),
            )
            .into_event(Seq(seq), chrono::Utc::now())
        };
        let dirty = Notify::new();
        shared
            .ingest_one(&agent, &note(2, "delivered"), &dirty)
            .await
            .map_err(intake_error)?;
        assert!(shared.store.item(&agent, &project, Seq(2))?.is_none());
        assert_eq!(shared.store.delivered_cursor(&agent, &project)?, Seq(2));
        // A refusal is not bookkeeping: the asker has to act on it.
        shared
            .ingest_one(&agent, &note(3, "refused"), &dirty)
            .await
            .map_err(intake_error)?;
        assert_eq!(
            shared.store.item(&agent, &project, Seq(3))?.unwrap().status,
            ItemStatus::Pending
        );
        Ok(())
    }
}
