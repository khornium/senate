//! A machine under a parent, at the daemon's level: `[local]` together with
//! `server_url` and `token` hosts the machine's Senate and registers it with
//! the Senate above as a child. A Senate above that does not answer at
//! start leaves the machine's Senate with no parent, and the machine says
//! so instead of failing.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use senate_core::{
    Address, CommitteeId, Event, Hub, Kind, Locale, NewEvent, Seq, StatusPayload, StatusState,
    TaskBoard, ThreadSummary, meta,
};
use senate_machine::client::ApiClient;
use senate_machine::config::Hosted;
use senate_machine::daemon::Timing;
use senate_machine::ipc::{Registration, UplinkStatus};
use senate_machine::{BridgeConfig, Paths};
use senate_server::ServerHub;
use senated::{Assembly, HostedSenate, Machine, Senated, SenatedConfig};

/// The Senate above: `acme`, alice and bob its people, no built-in session.
async fn acme() -> senated::Senated {
    let config = SenatedConfig::from_toml_str(
        r#"
listen = "127.0.0.1:0"
database_url = "memory:"
name = "acme"

[roster]
speaker = "senator::bob"

[[roster.principals]]
handle = "alice"

[[roster.principals]]
handle = "bob"

[[tokens]]
person = "alice"
token = "tok-alice"

[[tokens]]
person = "bob"
token = "tok-bob"
"#,
    )
    .unwrap();
    Assembly::new(config)
        .without_speaker()
        .start()
        .await
        .unwrap()
}

fn quick() -> Timing {
    Timing {
        sweep: Duration::from_millis(200),
        ..Timing::default()
    }
}

/// What the machine's uplink last wrote, once it is no longer pending.
async fn registration(paths: &Paths) -> UplinkStatus {
    let dir = paths.hosted("top");
    for _ in 0..200 {
        if let Some(status) = UplinkStatus::read(&dir)
            && status.registration != Registration::Pending
        {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the uplink never wrote where the registration stands");
}

async fn wait_for_event(
    hub: &dyn senate_core::Hub,
    committee: &senate_core::CommitteeId,
    body: &str,
) -> senate_core::Event {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if let Some(e) = hub
                .read(committee, senate_core::Seq::ZERO, 100)
                .await
                .unwrap()
                .into_iter()
                .find(|e| e.body == body)
            {
                return e;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing event {body}"))
}

/// `probe` until it finds what it looks for.
async fn eventually<T, F, Fut>(what: &str, mut probe: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(found) = probe().await {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never: {what}"))
}

/// The whole log of `committee`.
async fn all(hub: &dyn Hub, committee: &CommitteeId) -> Vec<Event> {
    let mut events = Vec::new();
    let mut after = Seq::ZERO;
    loop {
        let page = hub.read(committee, after, 100).await.unwrap();
        let Some(last) = page.last() else {
            return events;
        };
        after = last.seq;
        events.extend(page);
    }
}

/// The event that says `body`, once it is there.
async fn arrives(hub: &dyn Hub, committee: &CommitteeId, body: &str) -> Event {
    eventually(body, || async {
        all(hub, committee)
            .await
            .into_iter()
            .find(|event| event.body == body)
    })
    .await
}

/// The statuses a child Senate's desk wrote in the thread `root`.
async fn child_statuses(
    hub: &dyn Hub,
    committee: &CommitteeId,
    root: Seq,
) -> Vec<(Event, StatusPayload)> {
    hub.thread(committee, root)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == Kind::Status && event.from.as_child().is_some())
        .filter_map(|event| {
            let status = StatusPayload::of(&event)?;
            Some((event, status))
        })
        .collect()
}

/// The thread `root` as the task fold of its Senate sees it.
async fn folded(hub: &ServerHub, committee: &CommitteeId, root: Seq) -> ThreadSummary {
    let mut board = TaskBoard::new(hub.roster_now().people());
    for event in hub.thread(committee, root).await.unwrap() {
        board.observe(&event);
    }
    board
        .get(root)
        .unwrap_or_else(|| panic!("{root} is no task thread"))
        .clone()
}

fn person(handle: &str) -> Address {
    format!("senator::{handle}").parse().unwrap()
}

fn name(handle: &str) -> senate_core::Name {
    handle.parse().unwrap()
}

/// alice's machine under `above`, its Senate registered there.
async fn machine_under(above: &Senated, paths: &Paths) -> Machine {
    let text = format!(
        "person = \"alice\"\nserver_url = \"{}\"\ntoken = \"tok-alice\"\n[local]\nsecretaries = [\"claude\"]\n",
        above.base_url()
    );
    let config: BridgeConfig = toml::from_str(&text).unwrap();
    let hosted: Hosted = toml::from_str(&text).unwrap();
    let machine = Machine::start_with(paths.clone(), config, hosted, quick())
        .await
        .unwrap();
    assert_eq!(
        registration(paths).await.registration,
        Registration::Registered
    );
    machine
}

/// One committee of a Senate above and of alice's Senate below it, whose
/// desk there is `alice-desk::<committee>::speaker` and whose worker here
/// is claude.
struct Desk<'a> {
    above: &'a Senated,
    top: &'a HostedSenate,
    committee: CommitteeId,
}

impl Desk<'_> {
    fn address(&self) -> Address {
        format!("alice-desk::{}::speaker", self.committee)
            .parse()
            .unwrap()
    }

    fn claude() -> Address {
        person("claude")
    }

    fn here(&self) -> &ServerHub {
        &self.top.daemon.hub
    }

    /// `event` above, as the person `token` is for wrote it over HTTP.
    async fn says(&self, token: &str, event: NewEvent) -> Event {
        ApiClient::new(&self.above.base_url(), token)
            .unwrap()
            .append(&event)
            .await
            .unwrap()
            .event
    }

    /// A request above, from `handle`, put to this desk.
    async fn asked_by(&self, handle: &str, body: &str) -> Event {
        let request = NewEvent::new(self.committee.clone(), Kind::Request, person(handle), body)
            .to(self.address());
        self.says(&format!("tok-{handle}"), request).await
    }

    /// `root` above brought down here, and the task the desk here made of
    /// it for claude: (as it arrived, the task).
    async fn handed(&self, root: &Event) -> (Event, Event) {
        let incoming = arrives(self.here(), &self.committee, &root.body).await;
        assert_eq!(incoming.from, Address::Committee);
        let task = self
            .top
            .local_api()
            .unwrap()
            .append(
                &NewEvent::new(
                    self.committee.clone(),
                    Kind::Request,
                    Address::Speaker,
                    &root.body,
                )
                .with_meta(meta::ACTED_BY, serde_json::json!("alice"))
                .with_meta(meta::RELAYED_FROM, serde_json::json!(incoming.seq))
                .to(Self::claude()),
            )
            .await
            .unwrap()
            .event;
        (incoming, task)
    }

    /// claude parks its task `thread` on `handle`.
    async fn parks(&self, thread: Seq, handle: &str, reason: &str) -> Event {
        let mut status = StatusPayload::new(StatusState::Suspended);
        status.escalated_to = Some(name(handle));
        status.reason = Some(reason.into());
        self.here()
            .append(
                NewEvent::new(self.committee.clone(), Kind::Status, Self::claude(), "")
                    .in_thread(thread)
                    .with_meta(meta::STATUS, status.value()),
            )
            .await
            .unwrap()
            .event
    }

    /// The status above that parks the thread `root` there for `reason`.
    async fn passed_up(&self, root: Seq, reason: &str) -> (Event, StatusPayload) {
        eventually(reason, || async {
            child_statuses(self.above.hub.as_ref(), &self.committee, root)
                .await
                .into_iter()
                .find(|(_, status)| {
                    status.state == StatusState::Suspended
                        && status.reason.as_deref() == Some(reason)
                })
        })
        .await
    }

    /// The times this desk took an escalation back in the thread `root`
    /// above, once there are `count` of them.
    async fn taken_back(&self, root: Seq, count: usize) -> Vec<(Event, StatusPayload)> {
        eventually("the escalation is taken back above", || async {
            let back: Vec<_> = child_statuses(self.above.hub.as_ref(), &self.committee, root)
                .await
                .into_iter()
                .filter(|(_, status)| status.withdraw)
                .collect();
            (back.len() >= count).then_some(back)
        })
        .await
    }

    /// The task `thread` here, once it waits on nobody.
    async fn resumed(&self, thread: Seq) -> ThreadSummary {
        eventually("the seat no longer waits on a person", || async {
            let task = folded(self.here(), &self.committee, thread).await;
            task.escalation.is_none().then_some(task)
        })
        .await
    }

    async fn above_thread(&self, root: Seq) -> ThreadSummary {
        folded(&self.above.hub, &self.committee, root).await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_machine_under_a_parent_hosts_its_senate_and_registers_it_there() {
    let above = acme().await;
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let text = format!(
        "person = \"alice\"\nserver_url = \"{}\"\ntoken = \"tok-alice\"\n[local]\nsecretaries = [\"claude\"]\n",
        above.base_url()
    );
    let config: BridgeConfig = toml::from_str(&text).unwrap();
    let hosted: Hosted = toml::from_str(&text).unwrap();
    let machine = Machine::start_with(paths.clone(), config, hosted, quick())
        .await
        .unwrap();

    // Its own Senate, under acme.
    let top = machine.senate().unwrap();
    assert_eq!(top.daemon.hub.senate_path().to_string(), "/acme/alice-desk");
    let office = top.daemon.hub.office().unwrap();
    assert_eq!(office.speaker.to_string(), "/acme::senator::alice");
    assert_eq!(
        office.desk,
        ["claude".parse::<senate_core::SenatorName>().unwrap()]
    );
    // The developer-machine side serves it, with acme as its uplink.
    let bridge = machine.bridge_config();
    assert_eq!(bridge.server_url, top.url);
    let uplink = bridge.uplink.as_ref().expect("an uplink");
    assert_eq!(uplink.url, above.base_url());
    assert!(!format!("{bridge:?}").contains("tok-alice"), "redacted");

    // Registered above, alice its Speaker.
    let status = registration(&paths).await;
    assert_eq!(status.registration, Registration::Registered);
    assert_eq!(status.speaker.to_string(), "/acme::senator::alice");
    let children = ApiClient::new(&above.base_url(), "tok-bob")
        .unwrap()
        .children()
        .await
        .unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].name.as_str(), "alice-desk");
    assert_eq!(children[0].speaker.as_str(), "alice");
    // The hosted prompt for a child task travels as a note under the original request.
    {
        use senate_core::{Address, CommitteeId, Hub, Kind, NewEvent, Origin, Seq, meta};
        let committee = CommitteeId::new("demo").unwrap();
        let asked = above
            .hub
            .append(NewEvent::new(
                committee.clone(),
                Kind::Request,
                Address::Speaker,
                "check",
            ))
            .await
            .unwrap()
            .event;
        let worker = "claude".parse().unwrap();
        let origin = Origin {
            locator: "/acme::demo::speaker".parse().unwrap(),
            thread: asked.seq,
        };
        let local = top
            .daemon
            .hub
            .append(
                NewEvent::new(
                    committee.clone(),
                    Kind::Request,
                    Address::Committee,
                    "check",
                )
                .to(Address::senator(&worker))
                .with_meta(meta::ORIGIN, origin.value()),
            )
            .await
            .unwrap()
            .event;
        let client = top.local_api().unwrap();
        let forwarded = client
            .append(
                &NewEvent::new(committee.clone(), Kind::Request, Address::Speaker, "review")
                    .to(Address::senator(&worker))
                    .with_meta(meta::ACTED_BY, serde_json::json!("alice"))
                    .with_meta(meta::RELAYED_FROM, serde_json::json!(local.seq)),
            )
            .await
            .unwrap()
            .event;
        let unrelated_chat = top
            .daemon
            .hub
            .append(
                NewEvent::new(
                    committee.clone(),
                    Kind::Chat,
                    Address::Committee,
                    "unrelated chat",
                )
                .with_meta(meta::ORIGIN, origin.value()),
            )
            .await
            .unwrap()
            .event;
        let chat_relay = client
            .append(
                &NewEvent::new(
                    committee.clone(),
                    Kind::Request,
                    Address::Speaker,
                    "chat relay",
                )
                .to(Address::senator(&worker))
                .with_meta(meta::ACTED_BY, serde_json::json!("alice"))
                .with_meta(meta::RELAYED_FROM, serde_json::json!(unrelated_chat.seq)),
            )
            .await
            .unwrap()
            .event;
        let requester: Address = "senator::alice".parse().unwrap();
        let local_request = client
            .append(
                &NewEvent::new(
                    committee.clone(),
                    Kind::Request,
                    requester.clone(),
                    "local request",
                )
                .to(Address::senator(&worker)),
            )
            .await
            .unwrap()
            .event;
        for (root, label) in [
            (chat_relay.seq, "unrelated-chat-wait"),
            (local_request.seq, "local-only-wait"),
        ] {
            let notice = client
                .append(
                    &NewEvent::new(
                        committee.clone(),
                        Kind::Question,
                        Address::senator(&worker),
                        "prompt",
                    )
                    .to(requester.clone())
                    .in_thread(root)
                    .with_meta(meta::HOSTED_APPROVAL, serde_json::json!(true))
                    .with_meta(
                        meta::APPROVAL_WAIT,
                        serde_json::json!({"thread": root, "label": label}),
                    ),
                )
                .await
                .unwrap()
                .event;
            assert_eq!(notice.thread, Some(root));
        }
        for (decision, dismissed, expected) in [
            (Some("allow"), false, "Approved: "),
            (Some("allow_for_session"), false, "Approved: "),
            (Some("deny"), false, "Denied: "),
            (None, false, "No longer waiting: "),
            (None, true, "Prompt went away unanswered: "),
        ] {
            let root = if decision.is_some() {
                local.seq
            } else {
                forwarded.seq
            };
            let label = format!(
                "cargo test {}",
                decision.unwrap_or(if dismissed { "dismissed" } else { "gone" })
            );
            let actor = if decision.is_some() {
                " (by [senator::alice])"
            } else {
                ""
            };
            let notice = client
                .append(
                    &NewEvent::new(
                        committee.clone(),
                        Kind::Question,
                        Address::senator(&worker),
                        "permission prompt",
                    )
                    .to("senator::alice".parse().unwrap())
                    .in_thread(root)
                    .with_meta(meta::HOSTED_APPROVAL, serde_json::json!(true))
                    .with_meta(
                        meta::APPROVAL_WAIT,
                        serde_json::json!({"thread":root, "label":label}),
                    ),
                )
                .await
                .unwrap()
                .event;
            let mut archive = NewEvent::new(
                committee.clone(),
                Kind::Status,
                Address::senator(&worker),
                "",
            )
            .in_thread(notice.seq)
            .with_meta(
                meta::STATUS,
                senate_core::StatusPayload::new(senate_core::StatusState::Archived).value(),
            )
            .with_meta(meta::HOSTED_APPROVAL, serde_json::json!(notice.id));
            if let Some(decision) = decision {
                archive = archive.with_meta(
                    meta::APPROVAL_WAIT,
                    serde_json::json!({"decision":decision,"actor":"[senator::alice]"}),
                );
            } else if dismissed {
                archive =
                    archive.with_meta(meta::APPROVAL_WAIT, serde_json::json!({"dismissed":true}));
            }
            client.append(&archive).await.unwrap();
            let ended = wait_for_event(
                above.hub.as_ref(),
                &committee,
                &format!("{expected}{label}{actor}"),
            )
            .await;
            let notes: Vec<_> = above
                .hub
                .read(&committee, Seq::ZERO, 100)
                .await
                .unwrap()
                .into_iter()
                .filter(|e| e.body.contains(&label) && e.meta.contains_key(meta::APPROVAL_WAIT))
                .collect();
            assert_eq!(notes.len(), 2);
            assert_eq!(notes[0].body, format!("Waiting for approval: {label}"));
            assert_eq!(notes[1].seq, ended.seq);
            for note in notes {
                assert_eq!(note.thread, Some(asked.seq));
                assert_eq!(note.kind, Kind::Note);
                assert!(!note.meta.contains_key(meta::RELAY_ASKED_PERSON));
                assert_eq!(
                    note.meta[meta::ANSWERED_BY],
                    "/acme/alice-desk::demo::senator::claude"
                );
            }
        }
        // The valid waits above passed through the same ordered uplink,
        // so the two earlier notices have already been handled.
        let above_events = above.hub.read(&committee, Seq::ZERO, 100).await.unwrap();
        assert!(above_events.iter().all(|event| {
            !event.body.contains("unrelated-chat-wait") && !event.body.contains("local-only-wait")
        }));
    }
    // Exercise the two logs and their persisted thread mapping, including
    // the local desk routing the request before its recipient escalates.
    {
        use senate_core::{Address, Hub, Kind, NewEvent, Source, StatusPayload, StatusState, meta};
        let committee = senate_core::CommitteeId::new("relay").unwrap();
        let child: Address = "alice-desk::relay::speaker".parse().unwrap();
        let alice: Address = "senator::alice".parse().unwrap();
        let claude: Address = "senator::claude".parse().unwrap();
        let source = Source {
            platform: "chat".into(),
            group_id: "team".into(),
            group_name: None,
            simulated: false,
            sender_is_bot: false,
            sender_bot_id: None,
            simulated_by: None,
        };
        let parent_root = above
            .hub
            .append(
                NewEvent::new(committee.clone(), Kind::Request, Address::Speaker, "review")
                    .on_behalf_of(alice.clone())
                    .to(child.clone())
                    .with_source(source.clone()),
            )
            .await
            .unwrap()
            .event;
        let incoming = wait_for_event(top.daemon.hub.as_ref(), &committee, "review").await;
        assert_eq!(incoming.uplink_chat_sender(), Some(&alice));
        let local = top.local_api().unwrap();
        let forwarded = local
            .append(
                &NewEvent::new(committee.clone(), Kind::Request, Address::Speaker, "review")
                    .with_meta(meta::ACTED_BY, serde_json::json!("alice"))
                    .with_meta(meta::RELAYED_FROM, serde_json::json!(incoming.seq))
                    .to(claude.clone()),
            )
            .await
            .unwrap()
            .event;
        assert_eq!(forwarded.uplink_chat_sender(), Some(&alice));
        let mut status = StatusPayload::new(StatusState::Suspended);
        status.escalated_to = Some("alice".parse().unwrap());
        status.reason = Some("which branch?".into());
        top.daemon
            .hub
            .append(
                NewEvent::new(committee.clone(), Kind::Status, claude.clone(), "")
                    .in_thread(forwarded.seq)
                    .with_meta(meta::STATUS, status.value()),
            )
            .await
            .unwrap();
        // The seat parking the thread on alice goes up as the status it
        // is, in the thread above, from this Senate's desk there.
        let asked = wait_for_event(above.hub.as_ref(), &committee, "which branch?").await;
        assert_eq!(asked.kind, Kind::Status);
        assert_eq!(asked.thread, Some(parent_root.seq));
        assert_eq!(asked.from, child);
        assert!(!asked.meta.contains_key(meta::RELAY_ASKED_PERSON));
        assert_eq!(
            asked.meta[meta::ANSWERED_BY],
            "/acme/alice-desk::relay::senator::claude"
        );
        let parked = StatusPayload::of(&asked).unwrap();
        assert_eq!(parked.state, StatusState::Suspended);
        assert_eq!(parked.escalated_to, Some("alice".parse().unwrap()));
        assert_eq!(parked.reason.as_deref(), Some("which branch?"));
        above
            .hub
            .append(
                NewEvent::new(
                    committee.clone(),
                    Kind::Answer,
                    Address::Speaker,
                    "use main",
                )
                .in_thread(parent_root.seq)
                .on_behalf_of(alice.clone())
                .to(child.clone())
                .with_source(source.clone()),
            )
            .await
            .unwrap();
        let answer = wait_for_event(top.daemon.hub.as_ref(), &committee, "use main").await;
        assert_eq!(answer.thread, Some(forwarded.seq));
        assert_eq!(answer.to, std::slice::from_ref(&claude));
        assert_eq!(answer.uplink_chat_sender(), Some(&alice));
        // A reply the Speaker's office relayed leaves the thread above
        // parked, so the desk takes its escalation back there once the
        // reply has reached the seat.
        let taken_back = eventually("the escalation is taken back above", || async {
            child_statuses(above.hub.as_ref(), &committee, parent_root.seq)
                .await
                .into_iter()
                .find(|(_, status)| status.withdraw)
        })
        .await;
        assert_eq!(taken_back.1.state, StatusState::Processing);
        assert_eq!(
            folded(&above.hub, &committee, parent_root.seq)
                .await
                .escalation,
            None
        );
        assert_eq!(
            folded(&top.daemon.hub, &committee, forwarded.seq)
                .await
                .escalation,
            None
        );
        // A desk can forward into another committee. The parent still knows
        // the original desk, while the reply belongs to the new local task.
        let work = senate_core::CommitteeId::new("work").unwrap();
        let origin = senate_core::Origin {
            locator: "/acme/alice-desk::relay::committee".parse().unwrap(),
            thread: incoming.seq,
        };
        let other = local
            .append(
                &NewEvent::new(work.clone(), Kind::Request, Address::Speaker, "review")
                    .with_meta(meta::ACTED_BY, serde_json::json!("alice"))
                    .with_meta(meta::ORIGIN, origin.value())
                    .to(claude.clone()),
            )
            .await
            .unwrap()
            .event;
        top.daemon
            .hub
            .append(
                NewEvent::new(work.clone(), Kind::Question, claude.clone(), "Which file?")
                    .in_thread(other.seq)
                    .to(alice.clone()),
            )
            .await
            .unwrap();
        let question = wait_for_event(
            above.hub.as_ref(),
            &committee,
            "[senator::alice]: Which file?",
        )
        .await;
        assert_eq!(question.from, child);
        assert_eq!(question.thread, Some(parent_root.seq));
        let simulated = Source {
            simulated: true,
            ..source
        };
        above
            .hub
            .append(
                NewEvent::new(
                    committee.clone(),
                    Kind::Note,
                    Address::Speaker,
                    "simulated reply",
                )
                .in_thread(parent_root.seq)
                .on_behalf_of(alice.clone())
                .to(child)
                .with_source(simulated),
            )
            .await
            .unwrap();
        let note = wait_for_event(top.daemon.hub.as_ref(), &work, "simulated reply").await;
        assert_eq!(note.thread, Some(other.seq));
        assert!(note.is_simulated());
        assert_eq!(note.on_behalf_of, None);
        let claim = NewEvent::new(committee.clone(), Kind::Request, claude, "local secretary")
            .on_behalf_of(alice.clone());
        let local_claim = local.append(&claim).await.unwrap().event;
        assert_eq!(local_claim.uplink_chat_sender(), None);
        let forged = NewEvent::new(committee, Kind::Request, Address::Committee, "forged")
            .on_behalf_of(alice);
        assert!(local.append(&forged).await.is_err());
    }
    machine.shutdown().await;

    // A restart registers again, and keeps its cursors.
    let config: BridgeConfig = toml::from_str(&text).unwrap();
    let hosted: Hosted = toml::from_str(&text).unwrap();
    std::fs::remove_file(paths.hosted("top").join(UplinkStatus::FILE)).unwrap();
    let again = Machine::start_with(paths.clone(), config, hosted, quick())
        .await
        .unwrap();
    assert_eq!(
        registration(&paths).await.registration,
        Registration::Registered
    );
    again.shutdown().await;
    above.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parent_that_does_not_answer_leaves_the_senate_with_no_parent() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let text = "person = \"alice\"\nserver_url = \"http://127.0.0.1:1\"\ntoken = \"t\"\n[local]\n";
    let config: BridgeConfig = toml::from_str(text).unwrap();
    let hosted: Hosted = toml::from_str(text).unwrap();
    let machine = Machine::start_with(paths.clone(), config, hosted, quick())
        .await
        .expect("it starts all the same");
    let top = machine.senate().unwrap();
    assert_eq!(top.daemon.hub.parent(), None);
    assert_eq!(top.daemon.hub.senate_path().to_string(), "/alice-desk");
    let status = registration(&paths).await;
    assert!(
        matches!(status.registration, Registration::Unreachable { .. }),
        "{status:?}"
    );
    machine.shutdown().await;

    for locale in [Locale::En, Locale::Zh] {
        let text = senated::machine::parent_unreachable("http://127.0.0.1:1", "refused", locale);
        assert!(
            text.contains("http://127.0.0.1:1") && text.contains("Senate"),
            "{text}"
        );
    }
    assert!(senated::machine::parent_unreachable("u", "e", Locale::En).contains("did not answer"));
    assert!(senated::machine::parent_unreachable("u", "e", Locale::Zh).contains("没有应答"));
}

/// The wait between tries to register grows from the poll period and stops
/// at a ceiling.
#[test]
fn the_wait_between_tries_to_register_grows_to_a_ceiling() {
    use senated::machine::uplink::{MAX_BACKOFF, next_backoff};
    let poll = Duration::from_secs(2);
    let mut wait = Duration::ZERO;
    let mut seen = Vec::new();
    for _ in 0..8 {
        wait = next_backoff(wait, poll);
        seen.push(wait.as_secs());
    }
    assert_eq!(seen, [2, 4, 8, 16, 32, 60, 60, 60]);
    assert_eq!(next_backoff(MAX_BACKOFF, poll), MAX_BACKOFF);
    // A poll period longer than the ceiling is the wait.
    let slow = Duration::from_secs(90);
    assert_eq!(next_backoff(Duration::ZERO, slow), slow);
}

/// A parent that is not up when the machine starts: the machine's Senate
/// starts with no parent and keeps trying; when the parent comes up it
/// registers, and its `/v1/me` and `senate status` name the parent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parent_that_comes_up_after_the_child_is_learned_and_registered_with() {
    // A port nobody listens on yet.
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let text = format!(
        "person = \"alice\"\nserver_url = \"http://127.0.0.1:{port}\"\ntoken = \"tok-alice\"\n[local]\n"
    );
    let config: BridgeConfig = toml::from_str(&text).unwrap();
    let hosted: Hosted = toml::from_str(&text).unwrap();
    let machine = Machine::start_with(paths.clone(), config, hosted, quick())
        .await
        .expect("it starts all the same");
    let top = machine.senate().unwrap();
    assert_eq!(top.daemon.hub.parent(), None);
    assert!(matches!(
        registration(&paths).await.registration,
        Registration::Unreachable { .. }
    ));
    let me = |client: &ApiClient| {
        let client = client.clone();
        async move { client.me().await.unwrap() }
    };
    let here = top.local_api().unwrap();
    assert_eq!(me(&here).await.parent, None);

    // The Senate above comes up, on the address the child was told.
    let config = SenatedConfig::from_toml_str(&format!(
        r#"
listen = "127.0.0.1:{port}"
database_url = "memory:"
name = "acme"

[roster]
speaker = "senator::bob"

[[roster.principals]]
handle = "alice"

[[roster.principals]]
handle = "bob"

[[tokens]]
person = "alice"
token = "tok-alice"

[[tokens]]
person = "bob"
token = "tok-bob"
"#
    ))
    .unwrap();
    let above = Assembly::new(config)
        .without_speaker()
        .start()
        .await
        .unwrap();

    // Registered, with no restart and the local Senate never blocked.
    let mut registered = false;
    for _ in 0..200 {
        let status = registration(&paths).await;
        if status.registration == Registration::Registered {
            registered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(registered, "the uplink never registered");
    assert_eq!(top.daemon.hub.parent().unwrap().to_string(), "/acme");
    assert_eq!(top.daemon.hub.senate_path().to_string(), "/acme/alice-desk");
    let learned = me(&here).await;
    assert_eq!(learned.parent.clone().unwrap().to_string(), "/acme");
    assert_eq!(learned.senate_path().to_string(), "/acme/alice-desk");
    let children = ApiClient::new(&above.base_url(), "tok-bob")
        .unwrap()
        .children()
        .await
        .unwrap();
    assert_eq!(children.len(), 1);

    // `senate status` asks the daemon, which asks the Senate again.
    let mut senate = String::new();
    for _ in 0..100 {
        let view = senate_machine::status::collect(&paths).await;
        if let Some(path) = view.ok().and_then(|v| v.senate) {
            senate = path.to_string();
            if senate == "/acme/alice-desk" {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(senate, "/acme/alice-desk");
    machine.shutdown().await;
    above.shutdown().await.unwrap();
}

/// acme with a third person, carol, who is on `ledger` only.
fn acme_with_carol() -> SenatedConfig {
    SenatedConfig::from_toml_str(
        r#"
listen = "127.0.0.1:0"
database_url = "memory:"
name = "acme"

[roster]
speaker = "senator::bob"

[[roster.principals]]
handle = "alice"

[[roster.principals]]
handle = "bob"

[[roster.principals]]
handle = "carol"
committees = ["ledger"]

[[tokens]]
person = "alice"
token = "tok-alice"

[[tokens]]
person = "bob"
token = "tok-bob"

[[tokens]]
person = "carol"
token = "tok-carol"
"#,
    )
    .unwrap()
}

/// A seat below parking a thread that came from above on a person is
/// passed up as the status it is, to a person the Senate above has and
/// would ask; that person's own word there (an answer, a go-ahead, their
/// closing the thread), however they wrote it, comes back down to the seat
/// that waits and ends the wait on both sides. What ends it below ends it
/// above. Reading either log again stores nothing twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seat_waiting_on_a_person_waits_on_them_above_until_their_word_comes_down() {
    let above = Assembly::new(acme_with_carol())
        .without_speaker()
        .start()
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("h"));
    let machine = machine_under(&above, &paths).await;
    let desk = Desk {
        above: &above,
        top: machine.senate().unwrap(),
        committee: CommitteeId::new("desk").unwrap(),
    };
    let committee = desk.committee.clone();
    let (alice, bob, claude) = (person("alice"), person("bob"), Desk::claude());
    let seat = "/acme/alice-desk::desk::senator::claude";
    let in_thread = |kind: Kind, from: &Address, body: &str, root: Seq| {
        NewEvent::new(committee.clone(), kind, from.clone(), body).in_thread(root)
    };

    // ----- the person asked answers above, in their own name ----------------
    let root = desk.asked_by("bob", "review the parser").await;
    let (incoming, task) = desk.handed(&root).await;
    desk.parks(task.seq, "alice", "which branch?").await;
    let (up, status) = desk.passed_up(root.seq, "which branch?").await;
    assert_eq!(up.from, desk.address());
    assert_eq!(up.body, "which branch?");
    assert_eq!(up.thread, Some(root.seq));
    assert_eq!(status.escalated_to, Some(name("alice")));
    assert_eq!(status.takeover, None);
    assert_eq!(up.meta[meta::ANSWERED_BY], seat);
    assert!(!up.meta.contains_key(meta::RELAY_ASKED_PERSON));
    // Above it is a task thread parked on alice by the desk below, as an
    // agent of acme's own would have parked it.
    let parked = desk.above_thread(root.seq).await;
    assert_eq!(parked.state, StatusState::Suspended);
    let escalation = parked.escalation.expect("parked on alice above");
    assert_eq!(escalation.to, name("alice"));
    assert_eq!(escalation.by, desk.address());
    assert_eq!(escalation.reason.as_deref(), Some("which branch?"));

    // Somebody else's word reaches the seat and ends nothing.
    desk.says(
        "tok-bob",
        in_thread(Kind::Note, &bob, "fyi: CI is red", root.seq).to(desk.address()),
    )
    .await;
    let fyi = arrives(desk.here(), &committee, "fyi: CI is red").await;
    assert_eq!(fyi.thread, Some(task.seq));
    assert_eq!(fyi.to, std::slice::from_ref(&claude));
    // Nor is what a senator presiding as Speaker says for alice her word:
    // it goes to the desk, as it always did, and not to the seat.
    above
        .hub
        .append(
            in_thread(
                Kind::Answer,
                &Address::Speaker,
                "alice says: main",
                root.seq,
            )
            .on_behalf_of(alice.clone())
            .to(desk.address())
            .with_meta(meta::ACTED_BY, serde_json::json!("bob")),
        )
        .await
        .unwrap();
    let presided = arrives(desk.here(), &committee, "alice says: main").await;
    assert_eq!(presided.thread, Some(incoming.seq));
    assert_eq!(presided.on_behalf_of, None);
    let waiting = folded(desk.here(), &committee, task.seq).await;
    assert_eq!(waiting.escalation.map(|e| e.to), Some(name("alice")));
    assert_eq!(
        desk.above_thread(root.seq).await.escalation.map(|e| e.to),
        Some(name("alice"))
    );
    assert!(desk.taken_back(root.seq, 0).await.is_empty());

    // alice answers in an app or from a terminal: no chat platform, so no
    // `source`. It goes to the seat that waits, as from above (it claims
    // nobody's authority here), and the seat no longer waits.
    desk.says(
        "tok-alice",
        in_thread(Kind::Answer, &alice, "use main", root.seq).to(desk.address()),
    )
    .await;
    let word = arrives(desk.here(), &committee, "use main").await;
    assert_eq!(word.kind, Kind::Answer);
    assert_eq!(word.thread, Some(task.seq));
    assert_eq!(word.to, std::slice::from_ref(&claude));
    assert_eq!(word.from, Address::Committee);
    assert_eq!(word.on_behalf_of, None);
    assert!(word.source.is_none());
    assert_eq!(word.uplink_chat_sender(), None);
    assert_eq!(desk.resumed(task.seq).await.state, StatusState::Processing);
    let back = desk.taken_back(root.seq, 1).await;
    assert_eq!(back[0].0.from, desk.address());
    assert_eq!(back[0].1.state, StatusState::Processing);
    assert_eq!(back[0].0.meta[meta::ANSWERED_BY], seat);
    assert_eq!(desk.above_thread(root.seq).await.escalation, None);

    // ----- whom to ask above -------------------------------------------------
    // A person the Senate above does not have: whoever asked the thread.
    let ported = desk.asked_by("bob", "port the lexer").await;
    let (_, port) = desk.handed(&ported).await;
    desk.parks(port.seq, "zoe", "which target?").await;
    let (_, status) = desk.passed_up(ported.seq, "which target?").await;
    assert_eq!(status.escalated_to, Some(name("bob")));
    // bob's answer ends the wait here, though the seat named zoe.
    desk.says(
        "tok-bob",
        in_thread(Kind::Answer, &bob, "wasm", ported.seq).to(desk.address()),
    )
    .await;
    let wasm = arrives(desk.here(), &committee, "wasm").await;
    assert_eq!(wasm.thread, Some(port.seq));
    desk.resumed(port.seq).await;
    desk.taken_back(ported.seq, 1).await;
    // A person it has and will not ask on this committee (carol is on
    // `ledger` only): refused for her, asked of whoever asked the thread.
    let tidied = desk.asked_by("bob", "tidy the ledger").await;
    let (_, tidy) = desk.handed(&tidied).await;
    desk.parks(tidy.seq, "carol", "which entries?").await;
    let (_, status) = desk.passed_up(tidied.seq, "which entries?").await;
    assert_eq!(status.escalated_to, Some(name("bob")));
    // Nobody asked it in their own name: this Senate's owner above.
    let swept = above
        .hub
        .append(
            NewEvent::new(
                committee.clone(),
                Kind::Request,
                Address::Speaker,
                "sweep the cache",
            )
            .to(desk.address()),
        )
        .await
        .unwrap()
        .event;
    let (_, sweep) = desk.handed(&swept).await;
    desk.parks(sweep.seq, "zoe", "all of it?").await;
    let (_, status) = desk.passed_up(swept.seq, "all of it?").await;
    assert_eq!(status.escalated_to, Some(name("alice")));

    // ----- the person closes the thread above --------------------------------
    let doomed = desk.asked_by("bob", "delete the branch").await;
    let (_, delete) = desk.handed(&doomed).await;
    desk.parks(delete.seq, "alice", "sure?").await;
    desk.passed_up(doomed.seq, "sure?").await;
    let mut no = StatusPayload::new(StatusState::Archived);
    no.reason = Some("leave it".into());
    desk.says(
        "tok-alice",
        in_thread(Kind::Status, &alice, "", doomed.seq).with_meta(meta::STATUS, no.value()),
    )
    .await;
    let closed = eventually("the thread is closed below", || async {
        let task = folded(desk.here(), &committee, delete.seq).await;
        (task.state == StatusState::Archived).then_some(task)
    })
    .await;
    assert_eq!(closed.escalation, None);
    assert_eq!(closed.reason.as_deref(), Some("leave it"));

    // ----- a thread above that takes no status --------------------------------
    // A note is no task thread, there as in a Senate from before this: the
    // status is refused (400) and the escalation goes up as the note it
    // always was, answered by a relayed chat reply as before.
    let source = senate_core::Source {
        platform: "chat".into(),
        group_id: "team".into(),
        group_name: None,
        simulated: false,
        sender_is_bot: false,
        sender_bot_id: None,
        simulated_by: None,
    };
    let noted = above
        .hub
        .append(
            NewEvent::new(
                committee.clone(),
                Kind::Note,
                Address::Speaker,
                "deploy at five",
            )
            .on_behalf_of(alice.clone())
            .to(desk.address())
            .with_source(source.clone()),
        )
        .await
        .unwrap()
        .event;
    let (_, deploy) = desk.handed(&noted).await;
    desk.parks(deploy.seq, "alice", "which color?").await;
    let legacy = arrives(
        above.hub.as_ref(),
        &committee,
        "[senator::alice]: which color?",
    )
    .await;
    assert_eq!(legacy.kind, Kind::Note);
    assert_eq!(legacy.thread, Some(noted.seq));
    assert_eq!(legacy.from, desk.address());
    assert_eq!(legacy.meta[meta::RELAY_ASKED_PERSON], "alice");
    above
        .hub
        .append(
            in_thread(Kind::Answer, &Address::Speaker, "blue", noted.seq)
                .on_behalf_of(alice.clone())
                .to(desk.address())
                .with_source(source),
        )
        .await
        .unwrap();
    let blue = arrives(desk.here(), &committee, "blue").await;
    assert_eq!(blue.thread, Some(deploy.seq));
    assert_eq!(blue.uplink_chat_sender(), Some(&alice));
    desk.resumed(deploy.seq).await;

    // ----- a hosted session's permission prompt is never an escalation --------
    let suite = desk.asked_by("bob", "run the suite").await;
    let (_, run) = desk.handed(&suite).await;
    desk.top
        .local_api()
        .unwrap()
        .append(
            &in_thread(Kind::Question, &claude, "permission prompt", run.seq)
                .to(alice.clone())
                .with_meta(meta::HOSTED_APPROVAL, serde_json::json!(true))
                .with_meta(
                    meta::APPROVAL_WAIT,
                    serde_json::json!({"thread": run.seq, "label": "cargo test --all"}),
                ),
        )
        .await
        .unwrap();
    let prompt = arrives(
        above.hub.as_ref(),
        &committee,
        "Waiting for approval: cargo test --all",
    )
    .await;
    assert_eq!(prompt.kind, Kind::Note);
    assert_eq!(prompt.thread, Some(suite.seq));
    assert_eq!(prompt.meta[meta::APPROVAL_WAIT], true);
    assert!(!prompt.meta.contains_key(meta::RELAY_ASKED_PERSON));

    // ----- what ends the wait below ends it above ------------------------------
    let bumped = desk.asked_by("bob", "bump the deps").await;
    let (_, bump) = desk.handed(&bumped).await;
    // The seat takes its escalation back.
    desk.parks(bump.seq, "alice", "major too?").await;
    desk.passed_up(bumped.seq, "major too?").await;
    let mut resume = StatusPayload::new(StatusState::Processing);
    resume.withdraw = true;
    desk.here()
        .append(
            in_thread(Kind::Status, &claude, "", bump.seq).with_meta(meta::STATUS, resume.value()),
        )
        .await
        .unwrap();
    desk.taken_back(bumped.seq, 1).await;
    let free = desk.above_thread(bumped.seq).await;
    assert_eq!(free.escalation, None);
    assert_eq!(free.state, StatusState::Processing);
    // The person answers in the Senate below.
    desk.parks(bump.seq, "alice", "really?").await;
    desk.passed_up(bumped.seq, "really?").await;
    assert!(desk.above_thread(bumped.seq).await.escalation.is_some());
    desk.top
        .local_api()
        .unwrap()
        .append(&in_thread(Kind::Answer, &alice, "yes, all of them", bump.seq).to(claude.clone()))
        .await
        .unwrap();
    desk.taken_back(bumped.seq, 2).await;
    assert_eq!(desk.above_thread(bumped.seq).await.escalation, None);
    // The thread is closed below: above it stops waiting on the person,
    // and stays whoever's it is to close there.
    desk.parks(bump.seq, "alice", "once more?").await;
    desk.passed_up(bumped.seq, "once more?").await;
    desk.here()
        .append(in_thread(Kind::Status, &alice, "", bump.seq).with_meta(
            meta::STATUS,
            StatusPayload::new(StatusState::Archived).value(),
        ))
        .await
        .unwrap();
    let back = desk.taken_back(bumped.seq, 3).await;
    assert_eq!(
        back[2].1.reason.as_deref(),
        Some("Closed in the child Senate.")
    );
    let open = desk.above_thread(bumped.seq).await;
    assert_eq!(open.escalation, None);
    assert_eq!(open.state, StatusState::Processing);

    // ----- reading either log again stores nothing twice -----------------------
    // What the uplink wrote on each side, by id.
    let crossed = |events: Vec<Event>, up: bool| -> Vec<String> {
        events
            .into_iter()
            .filter(|event| !event.body.contains("sentinel"))
            .filter(|event| match up {
                true => event.from.as_child().is_some(),
                false => event.from == Address::Committee,
            })
            .map(|event| event.id.to_string())
            .collect()
    };
    // A round trip that only ends once the uplink has read both logs up
    // to it.
    async fn round_trip(desk: &Desk<'_>, label: &str) {
        let root = desk.asked_by("bob", label).await;
        let incoming = arrives(desk.here(), &desk.committee, label).await;
        let done = format!("{label} done");
        desk.top
            .local_api()
            .unwrap()
            .append(
                &NewEvent::new(
                    desk.committee.clone(),
                    Kind::Answer,
                    Address::Speaker,
                    &done,
                )
                .in_thread(incoming.seq)
                .with_meta(meta::ACTED_BY, serde_json::json!("alice")),
            )
            .await
            .unwrap();
        let answer = arrives(desk.above.hub.as_ref(), &desk.committee, &done).await;
        assert_eq!(answer.thread, Some(root.seq));
    }
    round_trip(&desk, "sentinel one").await;
    let went_up = crossed(all(above.hub.as_ref(), &committee).await, true);
    let came_down = crossed(all(desk.here(), &committee).await, false);
    // The uplink reads its cursors at every pass: without them it reads
    // both logs from the start. (Its pass ends by keeping the cursor above
    // it began with, so the forgetting is repeated to land between passes.)
    for _ in 0..12 {
        for key in ["uplink:cursor:desk", "uplink:child-cursor:desk"] {
            desk.here().put_registry(key, None).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(70)).await;
    }
    round_trip(&desk, "sentinel two").await;
    assert_eq!(
        crossed(all(above.hub.as_ref(), &committee).await, true),
        went_up
    );
    assert_eq!(
        crossed(all(desk.here(), &committee).await, false),
        came_down
    );
    // Nothing that was over is in force again, and what still waits does.
    assert_eq!(desk.above_thread(root.seq).await.escalation, None);
    assert_eq!(desk.above_thread(bumped.seq).await.escalation, None);
    assert_eq!(
        desk.above_thread(doomed.seq).await.state,
        StatusState::Archived
    );
    assert!(
        child_statuses(above.hub.as_ref(), &committee, noted.seq)
            .await
            .is_empty()
    );
    assert!(
        child_statuses(above.hub.as_ref(), &committee, suite.seq)
            .await
            .is_empty()
    );
    assert_eq!(desk.above_thread(suite.seq).await.escalation, None);
    assert_eq!(
        desk.above_thread(tidied.seq).await.escalation.map(|e| e.to),
        Some(name("bob"))
    );
    machine.shutdown().await;

    // ----- a restart keeps what waits above -------------------------------------
    let again = machine_under(&above, &paths).await;
    let desk = Desk {
        above: &above,
        top: again.senate().unwrap(),
        committee: committee.clone(),
    };
    desk.says(
        "tok-bob",
        NewEvent::new(committee.clone(), Kind::Note, bob.clone(), "the open ones")
            .in_thread(tidied.seq)
            .to(desk.address()),
    )
    .await;
    let go = arrives(desk.here(), &committee, "the open ones").await;
    assert_eq!(go.thread, Some(tidy.seq));
    assert_eq!(go.to, std::slice::from_ref(&claude));
    desk.resumed(tidy.seq).await;
    desk.taken_back(tidied.seq, 1).await;
    assert_eq!(desk.above_thread(tidied.seq).await.escalation, None);
    round_trip(&desk, "sentinel three").await;
    assert_eq!(desk.taken_back(tidied.seq, 1).await.len(), 1);
    again.shutdown().await;
    above.shutdown().await.unwrap();
}

/// A chat platform that can post to a person privately, and keeps what it
/// was asked to post there.
#[derive(Default)]
struct PrivateChat {
    /// (operation id, user, markdown), in order.
    direct: std::sync::Mutex<Vec<(String, String, String)>>,
}

impl PrivateChat {
    /// The reference of the private post that says `text`, once posted.
    async fn posted(&self, text: &str) -> String {
        eventually(text, || async {
            self.direct
                .lock()
                .unwrap()
                .iter()
                .find(|(_, _, markdown)| markdown.contains(text))
                .map(|(operation, ..)| format!("dm:{operation}"))
        })
        .await
    }
}

#[async_trait::async_trait]
impl senate_core::ChatSurface for PrivateChat {
    fn platform(&self) -> &str {
        "chat"
    }

    async fn post(
        &self,
        _target: senate_core::PostTarget,
        _markdown: &str,
        operation_id: &str,
    ) -> Result<senate_core::Posted, senate_core::SurfaceError> {
        Ok(senate_core::Posted {
            message_ref: format!("group:{operation_id}"),
            thread_ref: None,
            duplicate: false,
        })
    }

    async fn post_direct(
        &self,
        user: &str,
        markdown: &str,
        operation_id: &str,
    ) -> Result<senate_core::Posted, senate_core::SurfaceError> {
        let mut direct = self.direct.lock().unwrap();
        let duplicate = direct
            .iter()
            .any(|(operation, ..)| operation == operation_id);
        if !duplicate {
            direct.push((operation_id.into(), user.into(), markdown.into()));
        }
        Ok(senate_core::Posted {
            message_ref: format!("dm:{operation_id}"),
            thread_ref: None,
            duplicate,
        })
    }
}

/// Both Senates whole: the one above runs the built-in Speaker on a chat
/// platform where alice has an account. A seat below parks a thread on
/// her; the Speaker above offers it to her privately, as it would one of
/// its own agents' (yes or no, nothing else); her yes reaches the seat
/// that waits as her go-ahead, her no closes its thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_private_yes_or_no_to_the_speaker_above_reaches_the_seat_that_waits_below() {
    let config = SenatedConfig::from_toml_str(
        r#"
listen = "127.0.0.1:0"
database_url = "memory:"
name = "acme"

[[roster.principals]]
handle = "alice"

[[roster.principals.accounts]]
platform = "chat"
id = "u_alice"

[[roster.principals]]
handle = "bob"

[[tokens]]
person = "alice"
token = "tok-alice"

[[tokens]]
person = "bob"
token = "tok-bob"
"#,
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let chat = std::sync::Arc::new(PrivateChat::default());
    let (mut mount, _mentions) = senated::ChatMount::new(chat.clone());
    let (replies, direct) = tokio::sync::mpsc::channel(8);
    mount.direct = Some(direct);
    let above = Assembly::new(config)
        .speaker(senate_speaker::SpeakerConfig::new(
            dir.path().join("speaker"),
        ))
        .brain(senate_speaker::ScriptedBrain::new())
        .chat(mount)
        .start()
        .await
        .unwrap();
    assert!(above.has_speaker());
    let paths = Paths::new(dir.path().join("h"));
    let machine = machine_under(&above, &paths).await;
    let desk = Desk {
        above: &above,
        top: machine.senate().unwrap(),
        committee: CommitteeId::new("desk").unwrap(),
    };
    let committee = desk.committee.clone();
    let (alice, claude) = (person("alice"), Desk::claude());
    let reply = |to: String, text: &str| senate_core::DirectReply {
        platform: "chat".into(),
        message_ref: format!("reply-to:{to}"),
        reply_to: to,
        sender: person("alice"),
        sender_id: "u_alice".into(),
        text: text.into(),
    };

    // ----- yes -----------------------------------------------------------------
    let root = desk.asked_by("bob", "ship the release").await;
    let (_, task) = desk.handed(&root).await;
    desk.parks(task.seq, "alice", "tag v2 first?").await;
    desk.passed_up(root.seq, "tag v2 first?").await;
    let prompt = chat.posted("tag v2 first?").await;
    assert_eq!(chat.direct.lock().unwrap()[0].1, "u_alice");
    replies.send(reply(prompt, "yes")).await.unwrap();
    // Her yes is her own word in the thread above, to the desk below: no
    // agent of hers there is handed anything.
    let approval = eventually("alice's go-ahead above", || async {
        above
            .hub
            .thread(&committee, root.seq)
            .await
            .unwrap()
            .into_iter()
            .find(|event| event.from == alice && event.kind == Kind::Note)
    })
    .await;
    assert_eq!(approval.to, [desk.address()]);
    // It reaches the seat, which no longer waits, here or above.
    let word = arrives(desk.here(), &committee, &approval.body).await;
    assert_eq!(word.thread, Some(task.seq));
    assert_eq!(word.to, std::slice::from_ref(&claude));
    assert_eq!(desk.resumed(task.seq).await.state, StatusState::Processing);
    desk.taken_back(root.seq, 1).await;
    let free = desk.above_thread(root.seq).await;
    assert_eq!(free.escalation, None);
    assert_ne!(free.state, StatusState::Archived);
    // She is told so, privately.
    eventually("the acknowledgement", || async {
        (chat.direct.lock().unwrap().len() >= 2).then_some(())
    })
    .await;
    // The seat asks her something else in the same thread: asked again,
    // and that yes reaches it too.
    desk.parks(task.seq, "alice", "and the changelog?").await;
    desk.passed_up(root.seq, "and the changelog?").await;
    let prompt = chat.posted("and the changelog?").await;
    replies.send(reply(prompt, "yes")).await.unwrap();
    eventually("her second go-ahead reaches the seat", || async {
        let said = desk
            .here()
            .thread(&committee, task.seq)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.body == approval.body && event.to == [claude.clone()])
            .count();
        (said == 2).then_some(())
    })
    .await;
    desk.resumed(task.seq).await;
    desk.taken_back(root.seq, 2).await;
    assert_eq!(desk.above_thread(root.seq).await.escalation, None);

    // ----- no ------------------------------------------------------------------
    let root = desk.asked_by("bob", "drop the table").await;
    let (_, task) = desk.handed(&root).await;
    desk.parks(task.seq, "alice", "is it backed up?").await;
    desk.passed_up(root.seq, "is it backed up?").await;
    let prompt = chat.posted("is it backed up?").await;
    replies.send(reply(prompt, "no")).await.unwrap();
    // Her no closes the thread above (the Speaker's office writes it for
    // her), and that closes the seat's thread below.
    let closed = eventually("the thread is closed below", || async {
        let task = folded(desk.here(), &committee, task.seq).await;
        (task.state == StatusState::Archived).then_some(task)
    })
    .await;
    assert_eq!(closed.escalation, None);
    let declined = desk.above_thread(root.seq).await;
    assert_eq!(declined.state, StatusState::Archived);
    assert_eq!(declined.escalation, None);
    // Closed from above: the desk below has nothing to take back there.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(
        child_statuses(above.hub.as_ref(), &committee, root.seq)
            .await
            .iter()
            .all(|(_, status)| !status.withdraw)
    );
    assert_eq!(
        desk.above_thread(root.seq).await.state,
        StatusState::Archived
    );

    machine.shutdown().await;
    above.settle_speaker().await;
    above.shutdown().await.unwrap();
}
