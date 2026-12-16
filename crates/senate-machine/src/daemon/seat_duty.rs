//! The Senate's [`SeatDutyPolicy`] as this machine keeps it, and what it
//! does for a seat before the server is asked ([`crate::seat_duty`]).
//!
//! `/v1/me` says the policy; it is recorded with the rest of what `/v1/me`
//! says. Under `require` the server refuses an agent new to a committee
//! that has no duty there, so a seat's duty is in the committee's log
//! before its first contact: the machine's default (`[agent] duty`) is
//! posted first, and a seat whose duty a spawn or `senate join --duty` is
//! about to set waits a moment for it.

use std::time::Duration;

use senate_core::SeatDutyPolicy;

use super::*;

/// How long a new seat's first contact waits for the duty its spawn or
/// join sets. Past it the server answers: a seat with no duty is refused
/// there, and connects once it has one.
const DECLARE_WAIT: Duration = Duration::from_secs(10);

impl Shared {
    /// Whether this Senate asks its agents' seats for a duty, as `/v1/me`
    /// last said; until it has said, it asks for none.
    pub(crate) fn seat_duty_policy(&self) -> SeatDutyPolicy {
        *lock(&self.seat_duty_policy)
    }

    /// Record the policy `/v1/me` named.
    pub(super) fn note_seat_duty_policy(&self, policy: SeatDutyPolicy) {
        let mut current = lock(&self.seat_duty_policy);
        if *current != policy {
            tracing::info!(%policy, "the Senate's seat duty policy");
            *current = policy;
        }
    }

    /// Whether the policy leaves `agent` alone: a person, the Speaker, or
    /// a seat working the Speaker's desk.
    pub(super) fn seat_duty_exempt(&self, agent: &SenatorName) -> bool {
        senate_core::seat_duty_exempt(agent, &self.people(), self.office().as_ref())
    }

    /// An agent is about to be seated with `duty` (`senate spawn`, MCP
    /// `spawn` and `open_committee`): what the policy says of it
    /// ([`crate::seat_duty::gate`]), with the machine's default standing in
    /// for a duty not given. `Ok(Some(line))` is a reminder for the reply.
    pub(super) fn check_seat_duty(&self, duty: Option<&str>) -> Result<Option<String>, IpcError> {
        crate::seat_duty::gate(
            self.seat_duty_policy(),
            duty,
            self.config.agent.duty().as_deref(),
            self.locale,
        )
        .map_err(IpcError::bad_request)
    }

    /// A seat's duty was just set from here: its stream, waiting for one
    /// or refused for want of one, connects now.
    pub(super) fn seat_duty_declared(&self, agent: &SenatorName, committee: &CommitteeId) {
        self.duty_declared.notify_waiters();
        if let Some(worker) = lock(&self.streams).get(&(agent.clone(), committee.clone())) {
            worker.retry_now();
        }
    }

    /// Before `agent`'s first contact with `committee` (it has no cursor
    /// here yet): under `require`, see that its duty is in the log, since
    /// the server seats no new agent without one. A seat the committee
    /// already knows, or one with a duty, goes on at once. Else the
    /// machine's default duty is posted; with none, the duty a spawn or
    /// join is about to set is waited for, briefly. Whatever is missing
    /// after that the server says, in its refusal.
    pub(crate) async fn seat_duty_first(&self, agent: &SenatorName, committee: &CommitteeId) {
        if !self.seat_duty_policy().is_require()
            || senate_core::is_conference_stream(committee)
            || self.seat_duty_exempt(agent)
            || self.store.has_cursor(agent, committee).unwrap_or(true)
        {
            return;
        }
        let deadline = tokio::time::Instant::now() + DECLARE_WAIT;
        loop {
            // Created before the page is read: a duty set in between still
            // wakes it.
            let declared = self.duty_declared.notified();
            let page = match self.api.presence(committee).await {
                Ok(page) => page,
                Err(e) => {
                    tracing::debug!(%agent, %committee, "reading the seat's duty before joining: {e}");
                    return;
                }
            };
            if page.duties.contains_key(agent) || page.agents.iter().any(|p| &p.agent == agent) {
                return;
            }
            if let Some(duty) = self.config.agent.duty() {
                let event = DutyPayload {
                    senator: agent.clone(),
                    duty,
                }
                .note(committee.clone(), Address::senator(agent));
                match self.api.append(&event).await {
                    Ok(_) => tracing::info!(%agent, %committee, "posted the default duty"),
                    Err(e) => {
                        tracing::warn!(%agent, %committee, "posting the default duty: {e}");
                    }
                }
                return;
            }
            tokio::select! {
                () = declared => {}
                () = tokio::time::sleep_until(deadline) => {
                    tracing::info!(%agent, %committee, "no duty was set for the new seat; the server decides");
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use futures::FutureExt as _;

    use super::*;
    use crate::ipc::{HostedModel, HostedRuntime, Request, SpawnDirectory};
    use crate::session::CommitteeSource;

    const SOUND: &str = "senate-machine / seat duty gate";

    /// A Senate that says `policy` on `/v1/me` (alice's, with the committee
    /// `project`, chaired by `chair-bot`, and `desk-bot` working the
    /// Speaker's desk) and answers 503 to everything else: whatever a request asks past the gate fails
    /// there, and is counted.
    struct Senate {
        shared: Arc<Shared>,
        past_the_gate: Arc<AtomicUsize>,
        /// What was asked past the gate, as `METHOD path`.
        asked: Arc<Mutex<Vec<String>>>,
        /// The duties `project`'s presence page shows.
        duties: Arc<Mutex<BTreeMap<String, String>>>,
        _home: tempfile::TempDir,
    }

    fn senate(policy: SeatDutyPolicy, default_duty: Option<&str>) -> Senate {
        let home = tempfile::tempdir().unwrap();
        let past_the_gate = Arc::new(AtomicUsize::new(0));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let duties = Arc::new(Mutex::new(BTreeMap::new()));
        let (count, log, shown) = (past_the_gate.clone(), asked.clone(), duties.clone());
        let local: client::LocalTransport = Arc::new(move |request| {
            let (count, log, shown) = (count.clone(), log.clone(), shown.clone());
            async move {
                let (status, body) = match request.url().path() {
                    "/v1/me" => (
                        200,
                        serde_json::json!({
                            "person": "alice",
                            "people": ["alice"],
                            "committees": ["project"],
                            "office": {
                                "speaker": "senator::alice",
                                "kind": "person",
                                "desk": ["desk-bot"],
                            },
                            "seat_duty_policy": policy,
                        })
                        .to_string(),
                    ),
                    // Who may spawn there: chair-bot chairs `project`.
                    "/v1/committees/project/chair" => (
                        200,
                        r#"{"committee":"project","chair":"chair-bot"}"#.to_owned(),
                    ),
                    path => {
                        count.fetch_add(1, Ordering::SeqCst);
                        lock(&log).push(format!("{} {path}", request.method()));
                        if path == "/v1/committees/project/presence" {
                            let page = serde_json::json!({
                                "agents": [],
                                "head": 0,
                                "duties": *lock(&shown),
                            });
                            (200, page.to_string())
                        } else {
                            (
                                503,
                                r#"{"code":"unavailable","message":"past the gate"}"#.to_owned(),
                            )
                        }
                    }
                };
                let mut response = axum::http::Response::new(body);
                *response.status_mut() = axum::http::StatusCode::from_u16(status).unwrap();
                Ok(response.into())
            }
            .boxed()
        });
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
        let mut config = BridgeConfig::new("http://fixture.invalid", "", "alice".parse().unwrap());
        config.agent.duty = default_duty.map(str::to_owned);
        let shared = Shared::open(
            config,
            &home.path().join("state.db"),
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
                home: home.path().to_path_buf(),
                codex_sessions: Default::default(),
            },
            false,
        )
        .unwrap();
        Senate {
            shared,
            past_the_gate,
            asked,
            duties,
            _home: home,
        }
    }

    impl Senate {
        fn past_the_gate(&self) -> usize {
            self.past_the_gate.load(Ordering::SeqCst)
        }

        /// A live session of `agent` on `project`, by its id.
        fn session(&self, agent: &str) -> SessionSelector {
            let id = format!("session-{agent}");
            self.shared
                .store
                .upsert_session(&SessionUpsert {
                    session_id: id.clone(),
                    cwd: self._home.path().to_path_buf(),
                    git_root: None,
                    branch: None,
                    inferred_committee: Some(("project".parse().unwrap(), CommitteeSource::Join)),
                    socket: None,
                    token: None,
                    claude_pid: None,
                    transcript_path: None,
                    ancestor_pids: vec![],
                    runtime: Runtime::Claude,
                    agent: agent.parse().unwrap(),
                    agent_source: AgentSource::Session,
                })
                .unwrap();
            SessionSelector {
                session_id: Some(id),
                claude_pid: None,
            }
        }

        /// `senate spawn` as the person (the CLI), or as `session` (MCP
        /// `spawn`): the refusal, since no fixture launches anything.
        async fn spawn(
            &self,
            session: SessionSelector,
            duty: Option<&str>,
            secretary: bool,
        ) -> IpcError {
            let reply = self
                .shared
                .dispatch(Request::Spawn {
                    remote_caller: None,
                    attempt_id: None,
                    session,
                    runtime: Some(HostedRuntime::Claude),
                    profile: None,
                    committee: "project".parse().unwrap(),
                    alias: None,
                    duty: duty.map(str::to_owned),
                    cwd: SpawnDirectory::from(self._home.path().to_path_buf()),
                    chair: false,
                    secretary,
                    prompt: None,
                    model: HostedModel::default(),
                    machine: None,
                })
                .await;
            assert!(!reply.ok, "nothing launches in this fixture: {reply:?}");
            reply.error.unwrap()
        }

        /// MCP `open_committee` from `session`, for a committee not yet
        /// there.
        async fn open_committee(&self, session: SessionSelector, duty: Option<&str>) -> IpcError {
            let reply = self
                .shared
                .dispatch(Request::DeskOpenCommittee {
                    session,
                    committee: "newco".parse().unwrap(),
                    cwd: self._home.path().to_path_buf(),
                    runtime: Some(HostedRuntime::Claude),
                    profile: None,
                    alias: None,
                    duty: duty.map(str::to_owned),
                    prompt: None,
                    model: HostedModel::default(),
                })
                .await;
            assert!(!reply.ok, "nothing launches in this fixture: {reply:?}");
            reply.error.unwrap()
        }
    }

    fn refused_for_duty(error: &IpcError) -> bool {
        error.message.contains("seat_duty_policy = \"require\"")
    }

    #[tokio::test]
    async fn the_policy_me_says_is_kept() {
        for policy in [
            SeatDutyPolicy::Off,
            SeatDutyPolicy::Warn,
            SeatDutyPolicy::Require,
        ] {
            let senate = senate(policy, None);
            assert_eq!(
                senate.shared.seat_duty_policy(),
                SeatDutyPolicy::Off,
                "until /v1/me has said, none is asked"
            );
            assert!(senate.shared.refresh_me().await);
            assert_eq!(senate.shared.seat_duty_policy(), policy);
        }
    }

    #[tokio::test]
    async fn off_spawns_with_any_duty_or_none() {
        let senate = senate(SeatDutyPolicy::Off, None);
        for duty in [None, Some("abc"), Some(SOUND)] {
            let error = senate.spawn(SessionSelector::default(), duty, false).await;
            assert!(!refused_for_duty(&error), "{duty:?}: {}", error.message);
        }
        assert!(senate.past_the_gate() > 0, "each went on to launch");
        assert_eq!(senate.shared.check_seat_duty(None).unwrap(), None);
    }

    #[tokio::test]
    async fn warn_spawns_and_reminds() {
        let senate = senate(SeatDutyPolicy::Warn, None);
        for duty in [None, Some("abc")] {
            let error = senate.spawn(SessionSelector::default(), duty, false).await;
            assert!(!refused_for_duty(&error), "{duty:?}: {}", error.message);
            // The line the spawn's reply carries in `warnings`.
            let reminder = senate.shared.check_seat_duty(duty).unwrap().unwrap();
            assert!(
                reminder.contains("seat_duty_policy = \"warn\""),
                "{reminder}"
            );
            assert!(
                reminder.contains("<repo/module> + <specific work>"),
                "{reminder}"
            );
        }
        assert!(senate.past_the_gate() > 0, "each went on to launch");
        assert_eq!(senate.shared.check_seat_duty(Some(SOUND)).unwrap(), None);
    }

    #[tokio::test]
    async fn require_refuses_a_spawn_without_a_sound_duty_before_anything_starts() {
        let senate = senate(SeatDutyPolicy::Require, None);
        // The person's CLI, and a chair's MCP `spawn`: one gate.
        for session in [SessionSelector::default(), senate.session("chair-bot")] {
            for (duty, why) in [
                (None, "no duty was given"),
                (Some("  "), "no duty was given"),
                (Some("abc"), "too short"),
                (Some("todo"), "placeholder"),
                (Some("12345"), "punctuation or digits"),
            ] {
                let error = senate.spawn(session.clone(), duty, false).await;
                assert_eq!(error.code, codes::BAD_REQUEST, "{duty:?}");
                assert!(refused_for_duty(&error), "{duty:?}: {}", error.message);
                assert!(error.message.contains(why), "{duty:?}: {}", error.message);
                assert!(
                    error.message.contains("<repo/module> + <specific work>"),
                    "{}",
                    error.message
                );
            }
        }
        assert_eq!(senate.past_the_gate(), 0, "nothing was started or asked");

        // A sound duty goes on to launch.
        let error = senate
            .spawn(SessionSelector::default(), Some(SOUND), false)
            .await;
        assert!(!refused_for_duty(&error), "{}", error.message);
        assert!(senate.past_the_gate() > 0);
    }

    #[tokio::test]
    async fn require_asks_no_desk_secretary_and_takes_the_machines_default() {
        // `senate spawn --secretary`: a seat on the Speaker's desk.
        let senate_ = senate(SeatDutyPolicy::Require, None);
        let error = senate_.spawn(SessionSelector::default(), None, true).await;
        assert!(!refused_for_duty(&error), "{}", error.message);

        // `[agent] duty` stands in for a duty not given; a poor one does not.
        let with_default = senate(SeatDutyPolicy::Require, Some(SOUND));
        let error = with_default
            .spawn(SessionSelector::default(), None, false)
            .await;
        assert!(!refused_for_duty(&error), "{}", error.message);
        let poor_default = senate(SeatDutyPolicy::Require, Some("general"));
        let error = poor_default
            .spawn(SessionSelector::default(), None, false)
            .await;
        assert!(refused_for_duty(&error), "{}", error.message);
        assert_eq!(poor_default.past_the_gate(), 0);
    }

    #[tokio::test]
    async fn open_committee_passes_the_same_gate_before_it_opens_anything() {
        // desk-bot works the Speaker's desk: its session may open one.
        let require = senate(SeatDutyPolicy::Require, None);
        let desk = require.session("desk-bot");
        for duty in [None, Some("tbd")] {
            let error = require.open_committee(desk.clone(), duty).await;
            assert_eq!(error.code, codes::BAD_REQUEST, "{duty:?}");
            assert!(refused_for_duty(&error), "{duty:?}: {}", error.message);
        }
        assert_eq!(require.past_the_gate(), 0, "no committee was opened");
        let error = require.open_committee(desk, Some(SOUND)).await;
        assert!(!refused_for_duty(&error), "{}", error.message);
        assert!(
            require.past_the_gate() > 0,
            "it went on to open the committee"
        );

        for policy in [SeatDutyPolicy::Off, SeatDutyPolicy::Warn] {
            let senate = senate(policy, None);
            let desk = senate.session("desk-bot");
            let error = senate.open_committee(desk, None).await;
            assert!(!refused_for_duty(&error), "{policy}: {}", error.message);
            assert!(senate.past_the_gate() > 0, "{policy}");
        }
    }

    const PRESENCE: &str = "GET /v1/committees/project/presence";
    const EVENTS: &str = "POST /v1/committees/project/events";

    #[tokio::test]
    async fn only_an_ordinary_agents_new_seat_under_require_is_held_for_its_duty() {
        let (claude, project): (SenatorName, CommitteeId) =
            ("claude".parse().unwrap(), "project".parse().unwrap());
        // Off and warn: the first contact is not held up at all.
        for policy in [SeatDutyPolicy::Off, SeatDutyPolicy::Warn] {
            let senate = senate(policy, Some(SOUND));
            senate.shared.refresh_me().await;
            senate.shared.seat_duty_first(&claude, &project).await;
            assert_eq!(
                senate.past_the_gate(),
                0,
                "{policy}: nothing is read or posted"
            );
        }
        // Require: people and the desk's seats are not asked either.
        let require = senate(SeatDutyPolicy::Require, Some(SOUND));
        require.shared.refresh_me().await;
        for exempt in ["alice", "desk-bot"] {
            let exempt = exempt.parse().unwrap();
            require.shared.seat_duty_first(&exempt, &project).await;
        }
        assert_eq!(require.past_the_gate(), 0);
        // Nor is a seat this machine has already followed the committee as.
        let known: SenatorName = "codex".parse().unwrap();
        require
            .shared
            .store
            .seed_cursor(&known, &project, Seq::ZERO, Seq::ZERO)
            .unwrap();
        require.shared.seat_duty_first(&known, &project).await;
        assert_eq!(require.past_the_gate(), 0);
    }

    #[tokio::test]
    async fn a_new_seat_under_require_gets_the_machines_default_duty_first() {
        let (claude, project): (SenatorName, CommitteeId) =
            ("claude".parse().unwrap(), "project".parse().unwrap());
        let senate_ = senate(SeatDutyPolicy::Require, Some(SOUND));
        senate_.shared.refresh_me().await;
        senate_.shared.seat_duty_first(&claude, &project).await;
        assert_eq!(
            *lock(&senate_.asked),
            [PRESENCE, EVENTS],
            "the committee shows no duty for it, so the default is posted"
        );

        // One the committee already shows is left as it is.
        let shown = senate(SeatDutyPolicy::Require, Some(SOUND));
        shown.shared.refresh_me().await;
        lock(&shown.duties).insert("claude".into(), "reviews".into());
        shown.shared.seat_duty_first(&claude, &project).await;
        assert_eq!(*lock(&shown.asked), [PRESENCE]);
    }

    #[tokio::test]
    async fn a_new_seat_under_require_waits_for_the_duty_its_spawn_sets() {
        let (claude, project): (SenatorName, CommitteeId) =
            ("claude".parse().unwrap(), "project".parse().unwrap());
        let senate = senate(SeatDutyPolicy::Require, None);
        senate.shared.refresh_me().await;
        let shared = senate.shared.clone();
        let (agent, committee) = (claude.clone(), project.clone());
        let first = tokio::spawn(async move { shared.seat_duty_first(&agent, &committee).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!first.is_finished(), "it has no duty yet, and no default");
        assert_eq!(*lock(&senate.asked), [PRESENCE]);

        // The spawn (or `senate join --duty`) sets it: the seat goes on.
        lock(&senate.duties).insert("claude".into(), SOUND.into());
        senate.shared.seat_duty_declared(&claude, &project);
        tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .expect("the duty was declared")
            .unwrap();
        assert_eq!(
            *lock(&senate.asked),
            [PRESENCE, PRESENCE],
            "it read the duty and posted nothing of its own"
        );
    }
}
