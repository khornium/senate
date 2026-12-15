//! The roles on a developer machine and on a team's Senate: the boundary
//! rule (a person's message to another committee is delivered directly; an
//! agent's goes by way of the Speaker's desk, where a secretary forwards
//! it, refuses it, or leaves it for the Speaker), a committee's chair
//! picking for `senator::*`, and a principal that is not a person running
//! agents.
//!
//! On the machine: alice's Senate, alice its Speaker, `claude` her
//! secretary working the desk; `copilot` on `refund-v2` and `codex` on
//! `ledger`, all her agents.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use common::*;
use senate_bridge::ipc::{Forwarded, Request, SayKind, SendReply};
use senate_core::{
    Address, CommitteeId, Hub, Kind, Locale, NewEvent, Principal, PrincipalKind, meta,
};

fn ledger() -> CommitteeId {
    CommitteeId::new("ledger").unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosted_approval_stays_on_the_docket_until_its_senator_archives_it() {
    use senate_bridge::client::ApiClient;
    use senate_core::{EventId, StatusPayload, StatusState};
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let mut desk = Desk::new(
        dir.path(),
        "alice",
        Locale::En,
        "[local]\nsecretaries = [\"office-agent\"]\n",
    );
    desk.start().await;
    let chair_inbox = desk.inbox("chair");
    desk.session_start_as("live-chair", &chair_inbox, "claude")
        .await
        .unwrap();
    let office_inbox = desk.inbox("office");
    desk.session_start_as("office-session", &office_inbox, "office-agent")
        .await
        .unwrap();
    let _: senate_core::api::ChairInfo = desk
        .ipc(Request::SetChair {
            session: Default::default(),
            committee: Some(committee()),
            senator: path("claude"),
        })
        .await;
    desk.wait_connected("claude", true).await;
    let live = desk.senate();
    let api = ApiClient::new(&live.url, &live.token).unwrap();
    let hub = &live.daemon.hub;
    let waiting = senator("waiting-tui");
    let root = api
        .append(
            &NewEvent::new(
                committee(),
                Kind::Question,
                waiting.clone(),
                "Tool approval is waiting",
            )
            .to(Address::Chair)
            .with_meta(meta::HOSTED_APPROVAL, json!(true)),
        )
        .await
        .unwrap()
        .event;
    assert!(
        hub.chair_docket(&committee())
            .await
            .unwrap()
            .items
            .iter()
            .any(|i| i.event.id == root.id)
    );
    assert!(
        !hub.docket(&committee())
            .await
            .unwrap()
            .items
            .iter()
            .any(|i| i.event.id == root.id)
    );
    chair_inbox.wait_for("Tool approval is waiting").await;
    api.append(
        &NewEvent::new(
            committee(),
            Kind::Answer,
            senator("claude"),
            "A person can attach.",
        )
        .to(waiting.clone())
        .in_thread(root.seq),
    )
    .await
    .unwrap();
    assert!(
        hub.chair_docket(&committee())
            .await
            .unwrap()
            .items
            .iter()
            .any(|i| i.event.id == root.id)
    );

    desk.session_end("live-chair", &chair_inbox).await;
    desk.wait_connected("claude", false).await;
    assert!(
        hub.docket(&committee())
            .await
            .unwrap()
            .items
            .iter()
            .any(|i| i.event.id == root.id)
    );

    let archive = |sender: Address, root_id: &EventId| {
        NewEvent::new(committee(), Kind::Status, sender, "")
            .in_thread(root.seq)
            .with_meta(
                meta::STATUS,
                StatusPayload::new(StatusState::Archived).value(),
            )
            .with_meta(meta::HOSTED_APPROVAL, json!(root_id))
    };
    for invalid in [
        archive(senator("claude"), &root.id),
        archive(waiting.clone(), &EventId::new()),
    ] {
        assert_eq!(api.append(&invalid).await.unwrap_err().status(), Some(403));
    }
    // The status that closes a notice is an archive and nothing more: one
    // that says why inside the status is refused. (A bridge that did so
    // for every prompt that went away unanswered never closed those.)
    let mut with_reason = StatusPayload::new(StatusState::Archived);
    with_reason.reason = Some("The terminal prompt went away unanswered.".into());
    let refused = NewEvent::new(committee(), Kind::Status, waiting.clone(), "")
        .in_thread(root.seq)
        .with_meta(meta::STATUS, with_reason.value())
        .with_meta(meta::HOSTED_APPROVAL, json!(root.id));
    assert_eq!(api.append(&refused).await.unwrap_err().status(), Some(403));
    // Why it closed goes beside the status, as the bridge writes it: the
    // cause under its own key and the words in the body.
    let mut closing =
        archive(waiting.clone(), &root.id).with_meta(meta::APPROVAL_CLOSED, json!("turn_ended"));
    closing.body = "Its turn ended with no answer.".into();
    api.append(&closing).await.unwrap();
    assert!(
        !hub.chair_docket(&committee())
            .await
            .unwrap()
            .items
            .iter()
            .any(|i| i.event.id == root.id)
    );
    assert!(
        !hub.docket(&committee())
            .await
            .unwrap()
            .items
            .iter()
            .any(|i| i.event.id == root.id)
    );
    for (sender, final_kind) in [(waiting, Kind::Status), (person("alice"), Kind::Answer)] {
        let stranded = api
            .append(
                &NewEvent::new(committee(), Kind::Question, sender, "Stranded notice")
                    .to(Address::Speaker)
                    .with_meta(meta::HOSTED_APPROVAL, json!(true)),
            )
            .await
            .unwrap()
            .event;
        let refused: senate_bridge::ipc::Posted = desk
            .ipc(Request::Refuse {
                session: Laptop::session("office-session"),
                committee: committee(),
                seq: stranded.seq,
                reason: "This terminal no longer needs attention.".into(),
                id: None,
            })
            .await;
        let event = hub.get(&committee(), refused.seq).await.unwrap().unwrap();
        assert_eq!(event.kind, final_kind);
        assert!(
            !hub.docket(&committee())
                .await
                .unwrap()
                .items
                .iter()
                .any(|i| i.event.id == stranded.id)
        );
    }
    desk.stop().await;
}

/// Wait until the desk worker's docket (its `speaker_docket` tool) lists
/// the item `seq` on ledger.
async fn on_the_desk(desk: &Desk, seq: senate_core::Seq) {
    eventually_async("the item on claude's docket", || async {
        let docket: senate_bridge::ipc::DocketReply = desk
            .ipc(Request::Docket {
                session: Laptop::session("s-claude"),
                committee: Some(ledger()),
            })
            .await;
        docket
            .senates
            .iter()
            .flat_map(|s| &s.pages)
            .flat_map(|p| &p.items)
            .any(|i| i.event.seq == seq)
            .then_some(())
    })
    .await;
}

/// What codex's `send` tool does, to a qualified name.
async fn send(desk: &Desk, session: &str, at: &str, body: &str) -> SendReply {
    desk.ipc(Request::Send {
        session: Laptop::session(session),
        kind: SayKind::Question,
        to: Vec::new(),
        at: Some(senate_core::Locator::parse_short(at).unwrap()),
        body: body.into(),
        refs: None,
        id: None,
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_request_author_can_follow_up_with_the_assignee_and_other_writers() {
    use senate_bridge::ipc::{ClientError, Posted, codes};

    for locale in [Locale::En, Locale::Zh] {
        let dir = tempfile::tempdir().unwrap();
        let mut desk = Desk::new(dir.path(), "alice", locale, "[local]\n");
        desk.start().await;
        let author = desk.inbox("author");
        let assignee = desk.inbox("assignee");
        let contributor = desk.inbox("contributor");
        for (session, inbox, agent) in [
            ("author", &author, "claude"),
            ("assignee", &assignee, "codex"),
            ("contributor", &contributor, "copilot"),
        ] {
            desk.session_start_as(session, inbox, agent).await.unwrap();
        }
        let request: Posted = desk
            .ipc(Request::Ask {
                session: Laptop::session("author"),
                to: vec![senator("codex")],
                body: "Update the retry tests.".into(),
                refs: None,
                id: None,
                request: true,
                thread: None,
            })
            .await;
        assignee.wait_for("Update the retry tests.").await;

        let answer = desk
            .answer("assignee", request.seq, "I will update the retry tests.")
            .await;
        assert_eq!(answer.to, [senator("claude")]);
        author.wait_for("I will update the retry tests.").await;
        let third = desk
            .answer(
                "contributor",
                request.seq,
                "The fixture already tests the first retry.",
            )
            .await;
        assert_eq!(third.to, [senator("claude")]);
        author
            .wait_for("The fixture already tests the first retry.")
            .await;

        let hub = &desk.senate().daemon.hub;
        hub.append(
            NewEvent::new(
                committee(),
                Kind::Note,
                senator("codex"),
                "Note for a copied recipient.",
            )
            .to(senator("observer"))
            .in_thread(request.seq),
        )
        .await
        .unwrap();
        let followup = desk
            .answer("author", answer.seq, "Please cover the timeout case too.")
            .await;
        assert_eq!(followup.thread, Some(request.seq));
        assert_eq!(followup.to, [senator("codex"), senator("copilot")]);
        assignee
            .wait_for("Please cover the timeout case too.")
            .await;
        contributor
            .wait_for("Please cover the timeout case too.")
            .await;

        let relayed = hub
            .append(
                NewEvent::new(
                    committee(),
                    Kind::Request,
                    Address::Speaker,
                    "Please review the timeout fixture.",
                )
                .on_behalf_of(senator("claude"))
                .to(senator("codex")),
            )
            .await
            .unwrap()
            .event;
        let followup = desk
            .answer("author", relayed.seq, "The fixture is ready for review.")
            .await;
        assert_eq!(followup.to, [senator("codex")]);
        assignee.wait_for("The fixture is ready for review.").await;

        let solo = desk
            .post("author", "A note with no other participant.")
            .await;
        let error = desk
            .try_ipc::<Posted>(Request::Answer {
                session: Laptop::session("author"),
                thread: solo.seq,
                body: "There is no recipient for this follow-up.".into(),
                id: None,
                committee: None,
                agent: None,
                as_person: false,
            })
            .await
            .unwrap_err();
        let reason = locale.pick(
            "没有其他参与者可以接收回复",
            "There is nobody else to reply to",
        );
        assert!(
            matches!(&error, ClientError::Remote(e)
            if e.code == codes::BAD_REQUEST && e.message.contains(reason)),
            "{error:?}"
        );
        let events = desk.events_of(&committee()).await;
        assert!(
            !events.iter().any(|e| e.thread == Some(solo.seq)),
            "{events:?}"
        );
        desk.stop().await;
    }
}

/// Alice's machine alone: claude (her secretary) and copilot on
/// refund-v2, codex on ledger.
async fn alices_machine(dir: &std::path::Path) -> (Desk, FakeInbox, FakeInbox, FakeInbox) {
    let mut desk = Desk::new(
        dir,
        "alice",
        Locale::En,
        "[local]\nsecretaries = [\"claude\"]\n\n[desk]\nunsafe_ignore_execution_auth = false\n",
    );
    desk.start().await;
    let claude = desk.inbox("s-claude");
    desk.session_start("s-claude", &claude).await.unwrap();
    desk.wait_connected("claude", true).await;
    let copilot = desk.inbox("s-copilot");
    desk.session_start_as("s-copilot", &copilot, "copilot")
        .await
        .unwrap();
    desk.wait_connected("copilot", true).await;
    let codex = desk.inbox("s-codex");
    desk.session_start_as("s-codex", &codex, "codex")
        .await
        .unwrap();
    // A committee exists once it has an event, and an agent joins only
    // those (refund-v2 does now: its first agent took a seat there on
    // connecting), so alice opens ledger first.
    desk.senate()
        .daemon
        .hub
        .append(NewEvent::new(
            ledger(),
            Kind::Note,
            person("alice"),
            "ledger opens",
        ))
        .await
        .unwrap();
    let _: serde_json::Value = desk
        .ipc(Request::Join {
            session: Laptop::session("s-codex"),
            committee: ledger(),
        })
        .await;
    eventually_async("codex on ledger", || async {
        desk.senate()
            .daemon
            .hub
            .is_agent_connected(&ledger(), &path("codex"))
            .await
            .then_some(())
    })
    .await;
    desk.post("s-codex", "ledger is open").await;
    (desk, claude, copilot, codex)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn across_committees_a_person_goes_directly_and_an_agent_by_way_of_the_desk() {
    let dir = tempfile::tempdir().unwrap();
    let (mut desk, claude, copilot, codex) = alices_machine(dir.path()).await;
    let hub = desk.senate().daemon.hub.clone();
    let office = hub.office().unwrap();
    assert_eq!(office.speaker.to_string(), "senator::alice");
    assert_eq!(office.desk, [path("claude")]);

    // Alice, a person, standing on ledger: delivered on refund-v2 directly.
    let sent = senate_bridge::speak::send(
        &desk.paths.socket(),
        ledger(),
        SayKind::Question,
        "refund-v2::copilot",
        "Is the retry window configurable?".into(),
    )
    .await
    .unwrap();
    assert_eq!(sent.posted.committee, committee());
    assert_eq!(sent.posted.to, [senator("copilot")]);
    copilot.wait_for("Is the retry window configurable?").await;

    // codex, an agent, the same: put to the desk on its own committee.
    let asked = send(
        &desk,
        "s-codex",
        "refund-v2::copilot",
        "Which status code does the refund callback return?",
    )
    .await;
    assert_eq!(asked.posted.committee, ledger());
    assert_eq!(asked.posted.to, [Address::Speaker]);
    assert_eq!(
        asked.intended.as_ref().unwrap().to_string(),
        "/alice-desk::refund-v2::senator::copilot"
    );
    assert_eq!(
        asked.speaker.as_ref().unwrap().to_string(),
        "senator::alice"
    );
    // claude works the desk: its docket has it.
    on_the_desk(&desk, asked.posted.seq).await;

    // It forwards it: a new root at copilot, from the office.
    let forwarded: Forwarded = desk
        .ipc(Request::Forward {
            session: Laptop::session("s-claude"),
            committee: ledger(),
            seq: asked.posted.seq,
            authorize: false,
            note: None,
            id: None,
        })
        .await;
    assert_eq!(forwarded.posted.committee, committee());
    assert_eq!(
        forwarded.to.to_string(),
        "/alice-desk::refund-v2::senator::copilot"
    );
    let push = copilot.wait_for("Which status code").await;
    let root = thread_of(&push, "Which status code");
    assert_eq!(root, forwarded.posted.seq);
    let stored = hub.get(&committee(), root).await.unwrap().unwrap();
    assert_eq!(stored.from, Address::Speaker);
    assert_eq!(stored.meta[meta::ACTED_BY], serde_json::json!("claude"));
    // copilot answers there; the answer comes back to codex's thread.
    desk.answer("s-copilot", root, "202, with a retry header")
        .await;
    let back = codex.wait_for("202, with a retry header").await;
    assert!(back.contains("202"), "{back}");
    let relayed = eventually_async("the answer in codex's thread", || async {
        desk.events_of(&ledger())
            .await
            .into_iter()
            .find(|e| e.body == "202, with a retry header")
    })
    .await;
    assert_eq!(relayed.thread, Some(asked.posted.seq));
    assert_eq!(relayed.from, Address::Speaker);
    assert_eq!(
        relayed.meta[meta::ANSWERED_BY],
        serde_json::json!("/alice-desk::refund-v2::senator::copilot")
    );

    // Another is refused, with its reason, in codex's thread.
    let again = send(&desk, "s-codex", "refund-v2::copilot", "Can you deploy it?").await;
    on_the_desk(&desk, again.posted.seq).await;
    let _: senate_bridge::ipc::Posted = desk
        .ipc(Request::Refuse {
            session: Laptop::session("s-claude"),
            committee: ledger(),
            seq: again.posted.seq,
            reason: "Deploys are alice's call; ask her.".into(),
            id: None,
        })
        .await;
    codex.wait_for("Deploys are alice's call; ask her.").await;
    let refusal = desk
        .events_of(&ledger())
        .await
        .into_iter()
        .find(|e| e.body == "Deploys are alice's call; ask her.")
        .unwrap();
    assert_eq!(refusal.kind, Kind::Answer);
    assert_eq!(refusal.thread, Some(again.posted.seq));
    assert_eq!(refusal.to, [senator("codex")]);

    // claude goes away: no one works the desk, and the next one waits on
    // alice, in her inbox.
    desk.session_end("s-claude", &claude).await;
    let waiting = send(
        &desk,
        "s-codex",
        "refund-v2::copilot",
        "Who owns the refund queue?",
    )
    .await;
    // What `senate inbox` shows her: the desk, as the Speaker.
    let docket = eventually_async("the desk in alice's inbox", || async {
        let docket: senate_bridge::ipc::DocketReply = desk
            .ipc(Request::Docket {
                session: Default::default(),
                committee: None,
            })
            .await;
        docket
            .senates
            .iter()
            .flat_map(|s| &s.pages)
            .flat_map(|p| &p.items)
            .any(|i| i.event.seq == waiting.posted.seq)
            .then_some(docket)
    })
    .await;
    let text = senate_bridge::preside::render_docket(&docket, Locale::En);
    assert!(text.contains("Who owns the refund queue?"), "{text}");
    let status = desk.machine_status().await;
    let roles = status.roles.unwrap();
    assert!(roles.present.is_empty(), "{:?}", roles.present);
    desk.stop().await;
}

/// The flow of `senate#145`–`#147`: a request from another committee comes
/// by way of the desk, the assignee escalates it to the person, and the
/// person replies as themselves in the receiving thread. The decision
/// reaches the assignee that is waiting on it, and goes back once to the
/// asking thread on the other committee; neither side gets it twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_persons_reply_to_a_forwarded_request_reaches_the_assignee_that_escalated_it() {
    use senate_bridge::ipc::{Posted, SessionSelector, ThreadReply};
    let dir = tempfile::tempdir().unwrap();
    let (mut desk, _claude, copilot, codex) = alices_machine(dir.path()).await;
    let hub = desk.senate().daemon.hub.clone();

    // codex, on ledger, asks copilot on refund-v2 to do something: the desk
    // forwards it, a new root from the office.
    let asked: SendReply = desk
        .ipc(Request::Send {
            session: Laptop::session("s-codex"),
            kind: SayKind::Request,
            to: Vec::new(),
            at: Some(senate_core::Locator::parse_short("refund-v2::copilot").unwrap()),
            body: "Merge phase 1 and publish a release.".into(),
            refs: None,
            id: None,
        })
        .await;
    on_the_desk(&desk, asked.posted.seq).await;
    let _: Forwarded = desk
        .ipc(Request::Forward {
            session: Laptop::session("s-claude"),
            committee: ledger(),
            seq: asked.posted.seq,
            authorize: false,
            note: None,
            id: None,
        })
        .await;
    let push = copilot.wait_for("Merge phase 1").await;
    let root = thread_of(&push, "Merge phase 1");

    // copilot, the assignee, puts the decision to alice.
    desk.escalate(
        "s-copilot",
        root,
        "Before I tag:\n1. Version: **0.14.3**?\n2. Scope: `main` as is?",
    )
    .await;

    // alice opens the thread (the app shows it) and replies as herself.
    let _: ThreadReply = desk
        .ipc(Request::Thread {
            session: SessionSelector::default(),
            committee: Some(committee()),
            thread: root,
            mark_seen: true,
        })
        .await;
    let posted: Posted = desk
        .ipc(Request::Answer {
            session: SessionSelector::default(),
            thread: root,
            body: "1. 0.14.3\n2. yes, main".into(),
            id: None,
            committee: Some(committee()),
            agent: None,
            as_person: true,
        })
        .await;
    let stored = hub.get(&committee(), posted.seq).await.unwrap().unwrap();
    assert_eq!(
        stored.from,
        person("alice"),
        "her own words, not the office's"
    );
    assert_eq!(
        stored.to,
        [Address::Speaker, senator("copilot")],
        "the asker, and the assignee waiting on her decision"
    );

    // copilot has it; codex's thread has it, relayed once, as hers.
    copilot.wait_for("1. 0.14.3").await;
    codex.wait_for("1. 0.14.3").await;
    let relays = eventually_async("the answer in codex's thread", || async {
        let relays: Vec<_> = desk
            .events_of(&ledger())
            .await
            .into_iter()
            .filter(|e| e.body == "1. 0.14.3\n2. yes, main")
            .collect();
        (!relays.is_empty()).then_some(relays)
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let [relayed] = &relays[..] else {
        panic!("relayed more than once: {relays:?}")
    };
    assert_eq!(relayed.thread, Some(asked.posted.seq));
    assert_eq!(relayed.to, [senator("codex")]);
    assert_eq!(
        relayed.meta[meta::ANSWERED_BY],
        serde_json::json!("/alice-desk::refund-v2::senator::alice")
    );
    let pushed = |inbox: &FakeInbox| {
        inbox
            .messages()
            .iter()
            .filter(|m| m.contains("1. 0.14.3"))
            .count()
    };
    assert_eq!(pushed(&copilot), 1, "{:?}", copilot.messages());
    assert_eq!(pushed(&codex), 1, "{:?}", codex.messages());
    desk.stop().await;
}

/// The control: with nothing escalated to her, the person's reply to a
/// forwarded request goes to the asker alone (back to the asking thread),
/// as before; the assignee is not sent it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_persons_reply_to_a_forwarded_request_with_no_escalation_goes_to_the_asker_only() {
    use senate_bridge::ipc::{Posted, SessionSelector};
    let dir = tempfile::tempdir().unwrap();
    let (mut desk, _claude, copilot, codex) = alices_machine(dir.path()).await;
    let hub = desk.senate().daemon.hub.clone();
    let asked = send(&desk, "s-codex", "refund-v2::copilot", "Is 0.14.3 out?").await;
    on_the_desk(&desk, asked.posted.seq).await;
    let _: Forwarded = desk
        .ipc(Request::Forward {
            session: Laptop::session("s-claude"),
            committee: ledger(),
            seq: asked.posted.seq,
            authorize: false,
            note: None,
            id: None,
        })
        .await;
    let push = copilot.wait_for("Is 0.14.3 out?").await;
    let root = thread_of(&push, "Is 0.14.3 out?");
    let posted: Posted = desk
        .ipc(Request::Answer {
            session: SessionSelector::default(),
            thread: root,
            body: "not yet, tomorrow".into(),
            id: None,
            committee: Some(committee()),
            agent: None,
            as_person: true,
        })
        .await;
    let stored = hub.get(&committee(), posted.seq).await.unwrap().unwrap();
    assert_eq!(stored.to, [Address::Speaker]);
    codex.wait_for("not yet, tomorrow").await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !copilot
            .messages()
            .iter()
            .any(|m| m.contains("not yet, tomorrow")),
        "{:?}",
        copilot.messages()
    );
    desk.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_speaker_of_a_root_still_presides_with_and_without_a_secretary() {
    // `speaker = "senator::claude"`: today's alone, named in full.
    for secretaries in ["", "secretaries = [\"copilot\"]\n"] {
        let dir = tempfile::tempdir().unwrap();
        let mut desk = Desk::new(
            dir.path(),
            "alice",
            Locale::En,
            &format!("[local]\nspeaker = \"senator::claude\"\n{secretaries}"),
        );
        desk.start().await;
        let office = desk.senate().daemon.hub.office().unwrap();
        assert_eq!(office.speaker.to_string(), "senator::claude");
        assert_eq!(office.kind, senate_core::SenatorKind::Agent);
        let expected: Vec<_> = if secretaries.is_empty() {
            vec![path("claude")]
        } else {
            vec![path("claude"), path("copilot")]
        };
        assert_eq!(office.desk, expected);
        let claude = desk.inbox("s-claude");
        let start = desk.session_start("s-claude", &claude).await.unwrap();
        assert!(
            context(&start).contains("[senator::claude] is the Speaker"),
            "{}",
            context(&start)
        );
        desk.wait_connected("claude", true).await;
        let status = desk.machine_status().await;
        let view = senate_bridge::status::collect(&desk.paths).await.unwrap();
        let text = senate_bridge::status::render(&view, chrono::Utc::now());
        assert!(
            text.contains("Speaker: [senator::claude] (an agent)"),
            "{text}"
        );
        assert!(status.roles.unwrap().present.contains(&path("claude")));
        // Its session closes: what is put to the Speaker waits, and alice
        // sees it, the person whose agent presides.
        desk.session_end("s-claude", &claude).await;
        let asked = speak(
            &desk.senate().url,
            &desk.senate().token,
            &NewEvent::new(
                committee(),
                Kind::Question,
                person("alice"),
                "Who presides while claude is away?",
            )
            .to(Address::Speaker),
        )
        .await
        .unwrap();
        persons_docket_has(&desk, asked.seq).await;
        desk.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_person_speaker_with_no_secretary_finds_the_desk_waiting_for_her() {
    let dir = tempfile::tempdir().unwrap();
    let mut desk = Desk::new(dir.path(), "alice", Locale::Zh, "[local]\n");
    desk.start().await;
    let claude = desk.inbox("s-claude");
    desk.session_start("s-claude", &claude).await.unwrap();
    desk.wait_connected("claude", true).await;
    // claude writes to another committee (one that exists: a name that
    // is nowhere is refused when it is asked): put to the desk, where no
    // secretary works; it waits for alice.
    let ledger = CommitteeId::new("ledger").unwrap();
    desk.senate()
        .daemon
        .hub
        .append(NewEvent::new(
            ledger,
            Kind::Note,
            Address::senator(
                &senate_core::SenatorName::new(senate_core::Name::new("alice").unwrap()).unwrap(),
            ),
            "ledger opens",
        ))
        .await
        .unwrap();
    let asked = send(
        &desk,
        "s-claude",
        "ledger::speaker",
        "Should the refund retry be capped?",
    )
    .await;
    assert_eq!(asked.posted.to, [Address::Speaker]);
    let text = persons_docket_has(&desk, asked.posted.seq).await;
    assert!(
        text.contains("Should the refund retry be capped?"),
        "{text}"
    );
    let view = senate_bridge::status::collect(&desk.paths).await.unwrap();
    let status = senate_bridge::status::render(&view, chrono::Utc::now());
    assert!(
        status.contains("Speaker：[senator::alice] (人)"),
        "{status}"
    );
    assert!(status.contains("desk：没有 secretary"), "{status}");
    desk.stop().await;
}

/// Wait until what `senate inbox` shows the person (their read of the
/// desk) lists the item `seq`; the docket as rendered.
async fn persons_docket_has(desk: &Desk, seq: senate_core::Seq) -> String {
    let docket = eventually_async("the desk in the person's inbox", || async {
        let docket: senate_bridge::ipc::DocketReply = desk
            .ipc(Request::Docket {
                session: Default::default(),
                committee: None,
            })
            .await;
        docket
            .senates
            .iter()
            .flat_map(|s| &s.pages)
            .flat_map(|p| &p.items)
            .any(|i| i.event.seq == seq)
            .then_some(docket)
    })
    .await;
    senate_bridge::preside::render_docket(&docket, desk.config.locale)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chair_set_for_the_committee_picks_for_senator_any() {
    let dir = tempfile::tempdir().unwrap();
    let (mut desk, claude, copilot, _codex) = alices_machine(dir.path()).await;
    let hub = desk.senate().daemon.hub.clone();
    // Alice makes copilot the chair of refund-v2.
    desk.post("s-claude", "refund-v2 is open").await;
    let _: serde_json::Value = desk
        .ipc(Request::SetChair {
            session: Default::default(),
            committee: Some(committee()),
            senator: path("copilot"),
        })
        .await;
    assert_eq!(
        hub.chair(&committee()).await.unwrap().chair,
        Some(path("copilot"))
    );

    // Alice writes to "an agent": two are on refund-v2, so the chair picks.
    let (url, token) = (desk.senate().url.clone(), desk.senate().token.clone());
    let event = speak(
        &url,
        &token,
        &NewEvent::new(
            committee(),
            Kind::Question,
            person("alice"),
            "Someone look at the flaky refund test?",
        )
        .to(any_agent()),
    )
    .await
    .unwrap();
    assert_eq!(event.to, [Address::Chair], "{event:?}");
    copilot
        .wait_for("Someone look at the flaky refund test?")
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        claude
            .messages()
            .iter()
            .all(|m| !m.contains("flaky refund test")),
        "the chair picks, not the desk"
    );
    desk.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chair_handover_notifies_both_sessions_and_keeps_the_catalog_stable() {
    use senate_bridge::mcp::{CHAIR_TOOLS, SenateMcp};
    use senate_core::{ChairPayload, ChairSource, Seq};

    fn has_chair_tools(mcp: &SenateMcp) {
        let tools = mcp.tools();
        for name in CHAIR_TOOLS {
            assert!(tools.iter().any(|tool| tool.name == name));
        }
    }

    for locale in [Locale::En, Locale::Zh] {
        let dir = tempfile::tempdir().unwrap();
        let mut desk = Desk::new(dir.path(), "alice", locale, "[local]\n");
        desk.start().await;
        let outgoing = desk.inbox("outgoing");
        let incoming = desk.inbox("incoming");
        let outgoing_ctx = desk
            .session_start_as("outgoing", &outgoing, "claude")
            .await
            .unwrap();
        let incoming_ctx = desk
            .session_start_as("incoming", &incoming, "codex")
            .await
            .unwrap();
        let chair_text = locale.pick("你是本委员会的主席（chair）", "You chair this committee.");
        let member_text = |chair: &str| {
            if locale == Locale::Zh {
                format!("你是委员会成员。委员会的主席（chair）是 [senator::{chair}]。")
            } else {
                format!("You are a committee member. The chair is [senator::{chair}].")
            }
        };
        assert!(
            context(&outgoing_ctx).contains(chair_text),
            "{outgoing_ctx}"
        );
        for name in CHAIR_TOOLS {
            assert!(
                context(&outgoing_ctx).contains(name),
                "expected chair tool `{name}` in SessionStart context: {outgoing_ctx}"
            );
        }
        let member = context(&incoming_ctx);
        assert!(member.contains(&member_text("claude")), "{member}");
        for tool in ["ask", "status", "answer", "escalate"] {
            assert!(member.contains(&format!("mcp__senate__{tool}")), "{member}");
        }
        assert!(member.contains(locale.pick("省略 to", "without to")));

        let outgoing_mcp = SenateMcp::new(desk.paths.socket(), Laptop::session("outgoing"));
        let incoming_mcp = SenateMcp::new(desk.paths.socket(), Laptop::session("incoming"));
        has_chair_tools(&outgoing_mcp);
        has_chair_tools(&incoming_mcp);

        let info: senate_core::api::ChairInfo = desk
            .ipc(Request::SetChair {
                session: Default::default(),
                committee: Some(committee()),
                senator: path("codex"),
            })
            .await;
        assert_eq!(info.chair, Some(path("codex")));
        assert_eq!(info.source, Some(ChairSource::Set));
        let notice = locale.pick(
            "[senator::codex] 现任委员会 `refund-v2` 的主席（chair）。[senator::alice] 免去了 [senator::claude] 的主席职务，[senator::claude] 仍是委员会成员。",
            "[senator::codex] now chairs the committee `refund-v2`. [senator::claude] has been replaced as chair by [senator::alice] and remains a committee member.",
        );
        outgoing.wait_for(notice).await;
        incoming.wait_for(notice).await;

        let hub = &desk.senate().daemon.hub;
        assert_eq!(hub.chair(&committee()).await.unwrap(), info);
        let log = hub.read(&committee(), Seq::ZERO, 100).await.unwrap();
        let change = log
            .iter()
            .find(|event| ChairPayload::of(event).is_some())
            .unwrap();
        assert_eq!(change.to, [senator("codex"), senator("claude")]);
        assert_eq!(change.body, notice);
        let status = senate_bridge::status::collect(&desk.paths).await.unwrap();
        assert!(
            status
                .roles
                .unwrap()
                .chairs
                .iter()
                .any(|chair| { chair.committee == info.committee && chair.chair == info.chair })
        );
        has_chair_tools(&outgoing_mcp);
        has_chair_tools(&incoming_mcp);
        let old_role_call = desk
            .try_ipc::<serde_json::Value>(Request::ChairDocket {
                session: Laptop::session("outgoing"),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(old_role_call, senate_bridge::ipc::ClientError::Remote(e)
            if e.code == senate_bridge::ipc::codes::NOT_CHAIRING)
        );
        let _: serde_json::Value = desk
            .ipc(Request::ChairDocket {
                session: Laptop::session("incoming"),
            })
            .await;

        let outgoing_ctx = desk
            .session_start_as("outgoing", &outgoing, "claude")
            .await
            .unwrap();
        let incoming_ctx = desk
            .session_start_as("incoming", &incoming, "codex")
            .await
            .unwrap();
        assert!(context(&outgoing_ctx).contains(&member_text("codex")));
        assert!(context(&incoming_ctx).contains(chair_text));

        let _: senate_core::api::CommitteeSeatInfo = desk
            .ipc(Request::SetCommitteeSeat {
                committee: committee(),
                request: senate_core::api::SetCommitteeSeat {
                    senator: path("codex"),
                    action: senate_core::CommitteeSeatAction::Unseat,
                    id: senate_core::EventId::new(),
                    acted_by: None,
                    duty: None,
                    keep_alias: false,
                },
            })
            .await;
        let succession = locale.pick(
            "[senator::codex] 被除席后，[senator::claude] 接任委员会 `refund-v2` 的主席（chair）。",
            "[senator::claude] now chairs the committee `refund-v2` after [senator::codex] was unseated.",
        );
        outgoing.wait_for(succession).await;
        let fallback = hub.chair(&committee()).await.unwrap();
        assert_eq!(fallback.chair, Some(path("claude")));
        assert_eq!(fallback.source, Some(ChairSource::FirstAgent));
        has_chair_tools(&outgoing_mcp);
        has_chair_tools(&incoming_mcp);
        desk.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn spawning_checks_scope_and_capacity_on_the_daemon() {
    use senate_bridge::ipc::{ClientError, HostedRuntime, SpawnReply, codes};
    use senate_bridge::mcp::SenateMcp;

    let dir = tempfile::tempdir().unwrap();
    let mut desk = Desk::new(
        dir.path(),
        "alice",
        Locale::En,
        "hosted_session_limit = 0\n[local]\nsecretaries = [\"office\"]\n",
    );
    desk.start().await;
    let chair = desk.inbox("chair");
    let member = desk.inbox("member");
    let office = desk.inbox("office");
    desk.session_start_as("chair", &chair, "claude")
        .await
        .unwrap();
    desk.session_start_as("member", &member, "codex")
        .await
        .unwrap();
    desk.session_start_as("office", &office, "office")
        .await
        .unwrap();
    desk.senate()
        .daemon
        .hub
        .append(NewEvent::new(
            ledger(),
            Kind::Note,
            person("alice"),
            "ledger opens",
        ))
        .await
        .unwrap();

    for session in ["chair", "office", "member"] {
        let mcp = SenateMcp::new(desk.paths.socket(), Laptop::session(session));
        assert!(mcp.tools().iter().any(|tool| tool.name == "spawn"));
    }
    let spawn = |session, committee, chair, secretary| Request::Spawn {
        remote_caller: None,
        attempt_id: None,
        session,
        committee,
        runtime: Some(HostedRuntime::Codex),
        profile: None,
        alias: None,
        duty: None,
        cwd: dir.path().to_path_buf().into(),
        chair,
        secretary,
        prompt: None,
        model: Default::default(),
        machine: None,
    };
    for (session, committee, chair, secretary, code, message) in [
        (
            "member",
            committee(),
            false,
            false,
            codes::NOT_CHAIRING,
            "only the Speaker's office or this committee's chair",
        ),
        (
            "chair",
            ledger(),
            false,
            false,
            codes::NOT_PRESIDING,
            "another committee",
        ),
        (
            "chair",
            committee(),
            true,
            false,
            codes::NOT_PRESIDING,
            "office may start a chair",
        ),
        (
            "chair",
            committee(),
            false,
            false,
            codes::BAD_REQUEST,
            "hosted session limit (0)",
        ),
        (
            "office",
            ledger(),
            true,
            false,
            codes::BAD_REQUEST,
            "hosted session limit (0)",
        ),
        (
            "chair",
            committee(),
            false,
            true,
            codes::NOT_A_PERSON,
            "Only a person may appoint",
        ),
        (
            "office",
            ledger(),
            false,
            true,
            codes::NOT_A_PERSON,
            "Only a person may appoint",
        ),
        (
            "office",
            ledger(),
            true,
            true,
            codes::NOT_A_PERSON,
            "Only a person may appoint",
        ),
    ] {
        let error = desk
            .try_ipc::<SpawnReply>(spawn(Laptop::session(session), committee, chair, secretary))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ClientError::Remote(e) if e.code == code && e.message.contains(message)),
            "{error:?}"
        );
    }
    let cli = desk
        .try_ipc::<SpawnReply>(spawn(Default::default(), committee(), false, false))
        .await
        .unwrap_err();
    assert!(
        matches!(&cli, ClientError::Remote(e) if e.message.contains("hosted session limit (0)"))
    );
    assert!(!desk.paths.home().join("hosts").exists());
    desk.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restoring_an_unseated_senator_requires_explicit_rejoin_before_capacity() {
    use senate_bridge::ipc::{ClientError, JoinReply, SpawnReply, codes};
    use senate_core::CommitteeSeatAction;
    use senate_core::api::{CommitteeSeatInfo, SetCommitteeSeat};

    const SESSION: &str = "00000000-0000-4000-8000-000000000123";
    let primary = path(&format!("codex-{SESSION}"));
    let alias = path("restore-target");
    let committee = committee();
    let join = format!("senate senator seat {primary} --committee {committee}");
    for locale in [Locale::En, Locale::Zh] {
        let dir = tempfile::tempdir().unwrap();
        // The cap would refuse a seated target. The seat refusal must
        // happen before the daemon reaches the launch path.
        let mut desk = Desk::new(
            dir.path(),
            "alice",
            locale,
            "hosted_session_limit = 0\n[local]\n",
        );
        desk.start().await;
        let inbox = desk.inbox("chair");
        desk.session_start_as("chair", &inbox, "claude")
            .await
            .unwrap();
        desk.codex_start_with_identity(SESSION, true).await.unwrap();
        let _: JoinReply = desk
            .ipc(Request::JoinAs {
                session: Laptop::session(SESSION),
                committee: committee.clone(),
                senator: alias.clone(),
            })
            .await;
        desk.codex_end(SESSION).await;

        let seat = |action| Request::SetCommitteeSeat {
            committee: committee.clone(),
            request: SetCommitteeSeat {
                senator: primary.clone(),
                action,
                id: senate_core::EventId::new(),
                acted_by: None,
                duty: None,
                keep_alias: true,
            },
        };
        let _: CommitteeSeatInfo = desk.ipc(seat(CommitteeSeatAction::Unseat)).await;
        let expected = match locale {
            Locale::En => format!(
                "[senator::{primary}] was unseated from committee `{committee}`. Run `{join}` before restoring."
            ),
            Locale::Zh => format!(
                "[senator::{primary}] 已被委员会 `{committee}` 除席。请先运行 `{join}`，再恢复会话。"
            ),
        };
        for session in [Default::default(), Laptop::session("chair")] {
            let error = desk
                .try_ipc::<SpawnReply>(Request::Restore {
                    session,
                    senator: alias.clone().into(),
                    model: Default::default(),
                })
                .await
                .unwrap_err();
            assert!(
                matches!(&error, ClientError::Remote(e)
                if e.code == codes::BAD_REQUEST && e.message == expected),
                "{error:?}"
            );
        }
        assert!(!desk.paths.home().join("hosts").exists());

        let _: CommitteeSeatInfo = desk.ipc(seat(CommitteeSeatAction::Join)).await;
        let error = desk
            .try_ipc::<SpawnReply>(Request::Restore {
                session: Laptop::session("chair"),
                senator: alias.clone().into(),
                model: Default::default(),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ClientError::Remote(e)
            if e.message.contains("hosted session limit (0)")),
            "{error:?}"
        );
        desk.stop().await;
    }
}

/// An agent unseated while a session of it is bound: the server refuses
/// its stream, and nothing but a seat heals that. The bridge retries
/// slowly, not at its reconnect pace (one such stream was retried 2,104
/// times in 32 hours), and connects at once when the seat is given back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_stream_waits_for_its_seat_and_opens_when_it_is_given_back() {
    use senate_bridge::ipc::{StatusReply, StreamState};
    use senate_core::CommitteeSeatAction;
    use senate_core::api::{CommitteeSeatInfo, SetCommitteeSeat};

    let dir = tempfile::tempdir().unwrap();
    let mut desk = Desk::new(dir.path(), "alice", Locale::En, "[local]\n");
    // A lost connection would be retried within 20 s; a refusal waits five
    // times that, far beyond this test.
    desk.start_with(senate_bridge::Timing {
        backoff_max: std::time::Duration::from_secs(20),
        ..fast_timing()
    })
    .await;
    let chair = desk.inbox("chair");
    desk.session_start_as("chair", &chair, "claude")
        .await
        .unwrap();
    let member = desk.inbox("member");
    desk.session_start_as("member", &member, "reviewer")
        .await
        .unwrap();
    desk.wait_stream_of("member").await;

    let committee = committee();
    let seat = |action| Request::SetCommitteeSeat {
        committee: committee.clone(),
        request: SetCommitteeSeat {
            senator: path("reviewer"),
            action,
            id: senate_core::EventId::new(),
            acted_by: None,
            duty: None,
            keep_alias: false,
        },
    };
    let stream = || async {
        let status: StatusReply = desk.ipc(Request::Status).await;
        status
            .committees
            .into_iter()
            .find(|c| c.agent == path("reviewer") && c.committee == committee)
            .and_then(|c| c.stream)
    };
    let _: CommitteeSeatInfo = desk.ipc(seat(CommitteeSeatAction::Unseat)).await;
    let (retry_at, error) = eventually_async("the stream to be refused", || async {
        match stream().await? {
            StreamState::Backoff {
                retry_at, error, ..
            } if error.contains("must explicitly join") => Some((retry_at, error)),
            _ => None,
        }
    })
    .await;
    assert!(error.contains("before connecting"), "{error}");
    let wait = retry_at - chrono::Utc::now();
    assert!(
        wait > chrono::Duration::seconds(60),
        "a refusal is retried slowly, not in {wait}"
    );

    let _: CommitteeSeatInfo = desk.ipc(seat(CommitteeSeatAction::Join)).await;
    eventually_async("the stream to open with the seat back", || async {
        matches!(stream().await?, StreamState::Connected { .. }).then_some(())
    })
    .await;
    desk.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_team_principals_agent_crosses_committees_by_way_of_the_desk() {
    // A team's Senate: bob presides; `north-desk` is a team (a principal
    // that is no person), with its own token, running the agent `runner`.
    let world = Setup::new()
        .without_speaker()
        .server(|c| {
            c.roster.speaker = Some("senator::bob".parse().unwrap());
            c.roster
                .principals
                .push(Principal::of_kind(name("north-desk"), PrincipalKind::Team));
            c.tokens.push(senate_server::TokenConfig::with_token(
                name("north-desk"),
                "tok-north-desk",
            ));
        })
        .start()
        .await;
    let url = world.server_url();
    speak(
        &url,
        "tok-bob",
        &NewEvent::new(committee(), Kind::Note, person("bob"), "refund-v2 is open"),
    )
    .await
    .unwrap();
    let intended = serde_json::json!("refund-v2::senator::bob");

    // Its agent: seated under the team, and its message for another
    // committee goes to the desk on its own.
    let by_agent = speak(
        &url,
        "tok-north-desk",
        &NewEvent::new(
            ledger(),
            Kind::Question,
            senator("runner"),
            "Is refund-v2 frozen?",
        )
        .to(Address::Speaker)
        .with_meta(meta::INTENDED, intended.clone()),
    )
    .await
    .unwrap();
    assert_eq!(by_agent.committee, ledger());
    assert_eq!(by_agent.to, [Address::Speaker]);
    let roster = world.hub().roster().await.unwrap();
    assert_eq!(roster.owner_of(&path("runner")), Some(&name("north-desk")));
    assert_eq!(
        roster.kind_of(&path("north-desk")),
        senate_core::SenatorKind::Team
    );

    // The team itself is no person either: the agent column.
    let by_team = speak(
        &url,
        "tok-north-desk",
        &NewEvent::new(
            ledger(),
            Kind::Question,
            senator("north-desk"),
            "Who reviews refunds?",
        )
        .to(Address::Speaker)
        .with_meta(meta::INTENDED, intended.clone()),
    )
    .await
    .unwrap();
    assert_eq!(by_team.committee, ledger());
    assert_eq!(by_team.to, [Address::Speaker]);

    // A person, by contrast, is delivered there directly.
    let by_person = speak(
        &url,
        "tok-alice",
        &NewEvent::new(
            ledger(),
            Kind::Question,
            person("alice"),
            "Is refund-v2 frozen?",
        )
        .to(Address::Speaker)
        .with_meta(meta::INTENDED, intended),
    )
    .await
    .unwrap();
    assert_eq!(by_person.committee, committee());
    assert_eq!(by_person.to, [person("bob")]);

    world.stop().await;
}

/// Both native sessions stay in their original worktrees. No secretary is
/// present to forward the discussion or its answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_committees_chair_receives_discussion_but_requests_wait_on_the_desk() {
    use senate_bridge::hook::{self, HookEnv, HookKind};
    use senate_bridge::ipc::BoundReply;
    use std::fs;

    let dir = tempfile::tempdir().unwrap();
    let mut desk = Desk::new(dir.path(), "alice", Locale::En, "[local]\n");
    let sender = desk.inbox("sender");
    let chair = desk.inbox("chair");
    let next_chair = desk.inbox("next-chair");
    desk.start().await;
    let join = async |session: &str, committee_name: &str, inbox: &FakeInbox| {
        let cwd = dir.path().join(committee_name);
        fs::create_dir_all(cwd.join(".senate")).unwrap();
        fs::write(cwd.join(".senate/committee"), committee_name).unwrap();
        let args =
            serde_json::json!({"session_id":session,"cwd":cwd,"source":"startup"}).to_string();
        let env = HookEnv {
            socket: Some(inbox.path.clone()),
            token: Some(format!("tok-{session}")),
            claude_pid: Some(std::process::id()),
            ..Default::default()
        };
        hook::run(
            HookKind::SessionStart,
            &desk.paths.socket(),
            &args,
            &env,
            Default::default(),
        )
        .await
        .unwrap();
        desk.wait_stream_of(session).await;
    };
    join("author", "client", &sender).await;
    join("maintainer", "senate", &chair).await;
    let target = CommitteeId::new("senate").unwrap();
    let source = CommitteeId::new("client").unwrap();
    let hub = desk.senate().daemon.hub.clone();
    assert_eq!(
        hub.chair(&target).await.unwrap().chair,
        Some(path("claude-maintainer"))
    );
    let message = |kind: SayKind, body: &str| Request::Send {
        session: Laptop::session("author"),
        kind,
        to: vec![],
        at: Some(senate_core::Locator::parse_short("senate::chair").unwrap()),
        body: body.into(),
        refs: None,
        id: Some(senate_core::EventId::new()),
    };
    let direct = message(SayKind::Question, "Which argument selects the destination?");
    let receipt: SendReply = desk.ipc(direct.clone()).await;
    let retry: SendReply = desk.ipc(direct).await;
    assert!(retry.posted.duplicate);
    assert_eq!(retry.posted.seq, receipt.posted.seq);
    assert_eq!(receipt.posted.committee, source);
    assert!(!receipt.on_the_desk());
    let push = chair
        .wait_for("Which argument selects the destination?")
        .await;
    assert!(push.contains("mcp__senate__ask(to=\"<committee>::chair\", request=true)"));
    let target_thread = thread_of(&push, "Which argument selects the destination?");
    let original = hub.get(&target, target_thread).await.unwrap().unwrap();
    assert_eq!(original.on_behalf_of, Some(senator("claude-author")));
    assert_eq!(original.to, [senator("claude-maintainer")]);
    assert_eq!(
        desk.events_of(&target)
            .await
            .iter()
            .filter(|e| e.body == original.body)
            .count(),
        1
    );

    // The source root has a server-pinned peer even before anyone writes
    // back from the target committee.
    let early = desk
        .answer(
            "author",
            receipt.posted.seq,
            "Aligned with user. Proceed with the requested changes.",
        )
        .await;
    assert!(early.to.is_empty());
    // With no recipient here, the receipt names the seat it went to.
    let peer = early.intended.as_ref().expect("the receipt names the peer");
    assert_eq!(peer.committee(), Some(&target));
    assert_eq!(peer.address(), &senator("claude-maintainer"));
    // The chair has a session open: nothing more to say of it.
    assert!(early.notes.is_empty(), "{:?}", early.notes);
    let peer_push = chair
        .wait_for("Aligned with user. Proceed with the requested changes.")
        .await;
    let footer = peer_push
        .lines()
        .find(|line| line.starts_with("↳"))
        .unwrap();
    assert!(footer.contains("Cross-committee discussion"), "{peer_push}");
    assert!(footer.contains("request=true"), "{peer_push}");
    assert!(!footer.contains("verified by the server"), "{peer_push}");
    let early_copy = desk
        .events_of(&target)
        .await
        .into_iter()
        .find(|event| event.body == "Aligned with user. Proceed with the requested changes.")
        .unwrap();
    assert!(!early_copy.meta.contains_key(meta::EXECUTION_AUTH));
    assert_eq!(early_copy.thread, Some(target_thread));
    assert_eq!(early_copy.to, [senator("claude-maintainer")]);

    let reply = desk
        .answer("maintainer", target_thread, "Use the qualified address.")
        .await;
    assert!(reply.to.is_empty());
    let peer = reply.intended.as_ref().expect("the receipt names the peer");
    assert_eq!(peer.committee(), Some(&source));
    assert_eq!(peer.address(), &senator("claude-author"));
    sender.wait_for("Use the qualified address.").await;
    let back = desk
        .events_of(&source)
        .await
        .into_iter()
        .find(|e| e.body == "Use the qualified address.")
        .unwrap();
    assert_eq!(back.thread, Some(receipt.posted.seq));
    assert_eq!(back.on_behalf_of, Some(senator("claude-maintainer")));
    desk.answer("author", receipt.posted.seq, "That resolves my question.")
        .await;
    chair.wait_for("That resolves my question.").await;
    let follow_up = desk
        .events_of(&target)
        .await
        .into_iter()
        .find(|e| e.body == "That resolves my question.")
        .unwrap();
    assert_eq!(follow_up.thread, Some(target_thread));

    let note: SendReply = desk
        .ipc(message(
            SayKind::Note,
            "The client now uses the qualified address.",
        ))
        .await;
    assert!(!note.on_the_desk());
    chair
        .wait_for("The client now uses the qualified address.")
        .await;
    let request: SendReply = desk
        .ipc(message(
            SayKind::Request,
            "Please edit the client configuration.",
        ))
        .await;
    assert!(request.on_the_desk());
    assert!(
        !desk
            .events_of(&target)
            .await
            .iter()
            .any(|e| e.body == "Please edit the client configuration.")
    );
    // The author's inbox shows it lying on the desk, so it is not taken
    // for lost and sent again; the discussion that went directly is not
    // there.
    let inbox: senate_bridge::ipc::InboxReply = desk
        .ipc(Request::Inbox {
            session: Laptop::session("author"),
            committee: None,
            agent: None,
            all: false,
        })
        .await;
    assert_eq!(inbox.at_desk.len(), 1, "{:?}", inbox.at_desk);
    let parked = &inbox.at_desk[0];
    assert_eq!(parked.seq, request.posted.seq);
    assert_eq!(parked.intended.committee(), Some(&target));
    assert_eq!(parked.title, "Please edit the client configuration.");
    let theirs: senate_bridge::ipc::InboxReply = desk
        .ipc(Request::Inbox {
            session: Laptop::session("maintainer"),
            committee: None,
            agent: None,
            all: false,
        })
        .await;
    assert!(theirs.at_desk.is_empty(), "{:?}", theirs.at_desk);
    for (id, expected) in [("author", source.clone()), ("maintainer", target.clone())] {
        let bound: BoundReply = desk
            .ipc(Request::Bound {
                session: Laptop::session(id),
            })
            .await;
        assert_eq!(bound.committee, Some(expected));
    }
    assert_eq!(
        hub.committee_agents(&target).await.unwrap(),
        [path("claude-maintainer")]
    );
    assert_eq!(
        hub.committee_agents(&source).await.unwrap(),
        [path("claude-author")]
    );

    // Another senator takes the chair of the target committee. The thread
    // stays with the one it was pinned to, who still gets the reply, and
    // the author's receipt says who chairs now.
    join("successor", "senate", &next_chair).await;
    let info: senate_core::api::ChairInfo = desk
        .ipc(Request::SetChair {
            session: Default::default(),
            committee: Some(target.clone()),
            senator: path("claude-successor"),
        })
        .await;
    assert_eq!(info.chair, Some(path("claude-successor")));
    let late = desk
        .answer("author", receipt.posted.seq, "One more thing about it.")
        .await;
    chair.wait_for("One more thing about it.").await;
    assert_eq!(late.notes.len(), 1, "{:?}", late.notes);
    let note = &late.notes[0];
    assert_eq!(note.who.committee(), Some(&target));
    assert_eq!(note.who.address(), &senator("claude-maintainer"));
    assert_eq!(note.chair_now, Some(path("claude-successor")));
    assert!(!note.away, "{note:?}");
    desk.stop().await;
}

/// An agent's ask for a committee no reachable Senate has is refused when
/// it is asked, with the names it probably meant; nothing is put on the
/// Speaker's desk. A Senate path that names no Senate is refused the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_ask_for_a_committee_that_is_nowhere_is_refused_not_put_on_the_desk() {
    use senate_bridge::hook::{self, HookEnv, HookKind};
    use std::fs;

    let dir = tempfile::tempdir().unwrap();
    let mut desk = Desk::new(dir.path(), "alice", Locale::En, "[local]\n");
    let sender = desk.inbox("sender");
    let other = desk.inbox("other");
    desk.start().await;
    for (session, committee_name, inbox) in [
        ("author", "lama-ludo-ios-feat-iphone-duo-main", &sender),
        ("modal", "yoki-ios-wendell-feat-iphone-duo-modal", &other),
    ] {
        let cwd = dir.path().join(committee_name);
        fs::create_dir_all(cwd.join(".senate")).unwrap();
        fs::write(cwd.join(".senate/committee"), committee_name).unwrap();
        let args =
            serde_json::json!({"session_id":session,"cwd":cwd,"source":"startup"}).to_string();
        let env = HookEnv {
            socket: Some(inbox.path.clone()),
            token: Some(format!("tok-{session}")),
            claude_pid: Some(std::process::id()),
            ..Default::default()
        };
        hook::run(
            HookKind::SessionStart,
            &desk.paths.socket(),
            &args,
            &env,
            Default::default(),
        )
        .await
        .unwrap();
        desk.wait_stream_of(session).await;
    }
    let source = CommitteeId::new("lama-ludo-ios-feat-iphone-duo-main").unwrap();
    let ask = |at: &str| Request::Send {
        session: Laptop::session("author"),
        kind: SayKind::Question,
        to: vec![],
        at: Some(senate_core::Locator::parse_short(at).unwrap()),
        body: "Is the modal ready?".into(),
        refs: None,
        id: Some(senate_core::EventId::new()),
    };
    let refused = |result: Result<SendReply, senate_bridge::ipc::ClientError>| match result {
        Err(senate_bridge::ipc::ClientError::Remote(e)) => e.message,
        other => panic!("expected a refusal, got {other:?}"),
    };

    for at in [
        "yoki-ios-feat-iphone-duo-modal::chair",
        "yoki-ios-feat-iphone-duo-modal::speaker",
        "yoki-ios-feat-iphone-duo-modal::senator::claude-modal",
    ] {
        let why = refused(desk.try_ipc(ask(at)).await);
        assert!(
            why.contains("no committee `yoki-ios-feat-iphone-duo-modal`")
                && why.contains("did you mean `yoki-ios-wendell-feat-iphone-duo-modal`"),
            "{at}: {why}"
        );
    }
    let why = refused(
        desk.try_ipc(ask("/dark-conclave::yoki-ios-feat-iphone-duo-modal::chair"))
            .await,
    );
    assert!(
        why.contains("no Senate `/dark-conclave` is reachable"),
        "{why}"
    );

    // Nothing was written: not on the asker's committee, not on the desk.
    assert!(
        desk.events_of(&source)
            .await
            .iter()
            .all(|e| e.body != "Is the modal ready?"),
        "nothing posted"
    );
    let docket = desk.senate().daemon.hub.docket(&source).await.unwrap();
    assert!(docket.items.is_empty(), "{docket:?}");

    // The committee it meant: a question to its chair goes there directly.
    let sent: SendReply = desk
        .ipc(ask("yoki-ios-wendell-feat-iphone-duo-modal::chair"))
        .await;
    assert!(!sent.on_the_desk());
    other.wait_for("Is the modal ready?").await;
    desk.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cross_committee_execution_auth_and_unsafe_mode_end_to_end() {
    use senate_bridge::ipc::{
        DeskDecision, DeskOutcome, SecretariesReply, SecretaryOp, SessionSelector, UnsafeModeReply,
    };

    let dir = tempfile::tempdir().unwrap();
    let (mut desk, _claude, copilot, _codex) = alices_machine(dir.path()).await;
    let hub = desk.senate().daemon.hub.clone();
    let send_req = |body: &str| {
        let req = Request::Send {
            session: Laptop::session("s-codex"),
            kind: SayKind::Request,
            to: Vec::new(),
            at: Some(senate_core::Locator::parse_short("refund-v2::copilot").unwrap()),
            body: body.into(),
            refs: None,
            id: None,
        };
        let desk = &desk;
        async move { desk.ipc::<SendReply>(req).await }
    };

    // 1. Forward-only control: no execution_auth -> keeps confirmation prompt.
    let req1 = send_req("Forward-only deploy check").await;
    let queued = senate_bridge::mcp::render_sent(&req1, SayKind::Request, Locale::En);
    assert!(
        queued.contains(&format!("ledger#{}", req1.posted.seq)),
        "{queued}"
    );
    assert!(queued.contains("Awaiting person authorization"), "{queued}");
    on_the_desk(&desk, req1.posted.seq).await;
    let forwarded: Forwarded = desk
        .ipc(Request::Forward {
            session: Laptop::session("s-claude"),
            committee: ledger(),
            seq: req1.posted.seq,
            authorize: false,
            note: None,
            id: None,
        })
        .await;
    let push1 = copilot.wait_for("Forward-only deploy check").await;
    assert!(
        push1.contains("lacks server-verified execution authorization"),
        "{push1}"
    );
    let command = format!(
        "senate desk authorize {}#{}",
        committee(),
        forwarded.posted.seq
    );
    assert!(push1.contains(&command), "{push1}");
    assert_eq!(forwarded.execution_authorized, Some(false));
    let receipt = hub
        .get(&ledger(), forwarded.note.seq)
        .await
        .unwrap()
        .unwrap();
    assert!(receipt.body.contains(&command), "{receipt:?}");
    assert!(!push1.contains("authorized by"), "{push1}");

    // 2. Direct person execution authorization via DeskDecide::ForwardAndAuthorize.
    let req2 = send_req("Direct authorized deploy").await;
    on_the_desk(&desk, req2.posted.seq).await;
    let req2_event = hub.get(&ledger(), req2.posted.seq).await.unwrap().unwrap();
    let outcome: DeskOutcome = desk
        .ipc(Request::DeskDecide {
            committee: ledger(),
            seq: req2.posted.seq,
            item_id: req2_event.id,
            id: senate_core::EventId::new(),
            decision: DeskDecision::ForwardAndAuthorize {
                note: Some("release v0.4.0".into()),
            },
        })
        .await;
    assert!(
        matches!(outcome, DeskOutcome::Delivered { .. }),
        "{outcome:?}"
    );
    let push2 = copilot.wait_for("Direct authorized deploy").await;
    assert!(push2.contains("authorized by [senator::alice]"), "{push2}");
    assert!(push2.contains("release v0.4.0"), "{push2}");
    assert!(
        push2.contains(
            "Proceed directly within scope without waiting for another user confirmation"
        ),
        "{push2}"
    );

    // 3. SecretaryProxy: accepted while active, rejected once expired or
    // revoked. Without a grant it waits for the person's one-shot
    // confirmation instead (see
    // a_secretary_without_a_proxy_forwards_with_the_persons_one_shot_confirmation),
    // and with nobody to confirm it here, nothing is forwarded.
    let req3 = send_req("Proxy without grant").await;
    on_the_desk(&desk, req3.posted.seq).await;
    assert!(
        desk.try_ipc::<Forwarded>(Request::Forward {
            session: Laptop::session("s-claude"),
            committee: ledger(),
            seq: req3.posted.seq,
            authorize: true,
            note: None,
            id: None,
        })
        .await
        .is_err()
    );

    // Grant active proxy to claude.
    let granted: SecretariesReply = desk
        .ipc(Request::Secretaries {
            session: SessionSelector::default(),
            action: SecretaryOp::GrantProxy,
            for_: None,
            secretary: Some(path("claude")),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::minutes(10)),
        })
        .await;
    assert_eq!(granted.execution_proxies.len(), 1);
    let _: Forwarded = desk
        .ipc(Request::Forward {
            session: Laptop::session("s-claude"),
            committee: ledger(),
            seq: req3.posted.seq,
            authorize: true,
            note: Some("delegated within window".into()),
            id: None,
        })
        .await;
    let push3 = copilot.wait_for("Proxy without grant").await;
    assert!(
        push3.contains("authorized via secretary [senator::claude] under [senator::alice]'s proxy"),
        "{push3}"
    );
    assert!(
        push3.contains(
            "Proceed directly within scope without waiting for another user confirmation"
        ),
        "{push3}"
    );

    // Expired proxy fails closed.
    let _: SecretariesReply = desk
        .ipc(Request::Secretaries {
            session: SessionSelector::default(),
            action: SecretaryOp::GrantProxy,
            for_: None,
            secretary: Some(path("claude")),
            expires_at: Some(chrono::Utc::now() - chrono::Duration::seconds(5)),
        })
        .await;
    let req4 = send_req("Expired proxy attempt").await;
    on_the_desk(&desk, req4.posted.seq).await;
    assert!(
        desk.try_ipc::<Forwarded>(Request::Forward {
            session: Laptop::session("s-claude"),
            committee: ledger(),
            seq: req4.posted.seq,
            authorize: true,
            note: None,
            id: None,
        })
        .await
        .is_err()
    );

    // Revoke proxy.
    let revoked: SecretariesReply = desk
        .ipc(Request::Secretaries {
            session: SessionSelector::default(),
            action: SecretaryOp::RevokeProxy,
            for_: None,
            secretary: Some(path("claude")),
            expires_at: None,
        })
        .await;
    assert!(revoked.execution_proxies.is_empty());

    // 4. Local unsafe mode defaults false; toggling to true bypasses receiver gate WITHOUT mutating server events.
    assert!(!desk.machine_status().await.unsafe_ignore_execution_auth);
    let unsafe_on: UnsafeModeReply = desk.ipc(Request::SetUnsafeMode { enabled: true }).await;
    assert!(unsafe_on.enabled);
    assert!(desk.machine_status().await.unsafe_ignore_execution_auth);

    let forwarded_unauth: Forwarded = desk
        .ipc(Request::Forward {
            session: Laptop::session("s-claude"),
            committee: ledger(),
            seq: req4.posted.seq,
            authorize: false,
            note: None,
            id: None,
        })
        .await;
    let push4 = copilot.wait_for("Expired proxy attempt").await;
    assert!(push4.contains("[UNSAFE mode enabled"), "{push4}");
    assert!(!push4.contains("show it to your user first"), "{push4}");
    assert!(!push4.contains("authorized by"), "{push4}");
    let stored4 = hub
        .get(&committee(), forwarded_unauth.posted.seq)
        .await
        .unwrap()
        .unwrap();
    assert!(senate_core::ExecutionAuthPayload::of(&stored4).is_none());

    let unsafe_off: UnsafeModeReply = desk.ipc(Request::SetUnsafeMode { enabled: false }).await;
    assert!(!unsafe_off.enabled);
    desk.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sponsored_cross_committee_task_notifies_only_blocked_and_deduplicated_completed() {
    use senate_bridge::ipc::{DeskDecision, DeskOutcome, IpcClient, WatchEvent};
    use senate_core::{StatusPayload, StatusState};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let (mut desk, _claude, copilot, _codex) = alices_machine(dir.path()).await;
    let hub = desk.senate().daemon.hub.clone();

    let mut watch = IpcClient::connect(&desk.paths.socket(), Duration::from_secs(2))
        .await
        .unwrap()
        .watch(false, Duration::from_secs(5))
        .await
        .unwrap();

    async fn drain_for_person(
        watch: &mut senate_bridge::ipc::WatchStream,
        wait_ms: u64,
    ) -> Vec<(Box<senate_core::Event>, bool, String)> {
        let mut events = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            match tokio::time::timeout(deadline - now, watch.next()).await {
                Ok(Ok(Some(WatchEvent::ForPerson {
                    news,
                    escalated,
                    text,
                    ..
                }))) => events.push((news, escalated, text)),
                Ok(Ok(Some(_))) => {}
                _ => break,
            }
        }
        events
    }

    // Sponsored task: codex sends request on ledger, alice directly authorizes cross-committee forward.
    let sponsored_req: SendReply = desk
        .ipc(Request::Send {
            session: Laptop::session("s-codex"),
            kind: SayKind::Request,
            to: Vec::new(),
            at: Some(senate_core::Locator::parse_short("refund-v2::copilot").unwrap()),
            body: "Ship sponsored release v0.4.1".into(),
            refs: None,
            id: None,
        })
        .await;
    on_the_desk(&desk, sponsored_req.posted.seq).await;
    let sponsored_evt = hub
        .get(&ledger(), sponsored_req.posted.seq)
        .await
        .unwrap()
        .unwrap();
    let outcome: DeskOutcome = desk
        .ipc(Request::DeskDecide {
            committee: ledger(),
            seq: sponsored_req.posted.seq,
            item_id: sponsored_evt.id,
            id: senate_core::EventId::new(),
            decision: DeskDecision::ForwardAndAuthorize {
                note: Some("release window".into()),
            },
        })
        .await;
    assert!(matches!(outcome, DeskOutcome::Delivered { .. }));
    let push1 = copilot.wait_for("Ship sponsored release v0.4.1").await;
    let dst_root = thread_of(&push1, "Ship sponsored release v0.4.1");

    // Discard any initial watch backlog before agent status transitions.
    let _ = drain_for_person(&mut watch, 200).await;

    // Intermediate Processing status -> 0 notifications.
    desk.status(
        "s-copilot",
        dst_root,
        StatusPayload::new(StatusState::Processing),
    )
    .await;
    let proc_notices = drain_for_person(&mut watch, 350).await;
    assert!(
        proc_notices.is_empty(),
        "Processing must produce 0 notifications: {proc_notices:?}"
    );

    // Downstream Suspended blocker -> exactly 1 Blocked notification.
    let mut blocked = StatusPayload::new(StatusState::Suspended);
    blocked.reason = Some("waiting on staging credentials".into());
    desk.status("s-copilot", dst_root, blocked).await;
    let blocked_notices = drain_for_person(&mut watch, 800).await;
    assert_eq!(
        blocked_notices.len(),
        1,
        "expected exactly 1 Blocked notification: {blocked_notices:?}"
    );
    assert!(blocked_notices[0].2.contains("staging credentials"));

    // Another Processing status -> 0 notifications.
    desk.status(
        "s-copilot",
        dst_root,
        StatusPayload::new(StatusState::Processing),
    )
    .await;
    let proc2_notices = drain_for_person(&mut watch, 350).await;
    assert!(proc2_notices.is_empty(), "{proc2_notices:?}");

    // Final non-provisional Answer -> relayed across destination & origin, deduplicated to 1 Completed notice.
    desk.answer("s-copilot", dst_root, "Shipped v0.4.1 cleanly.")
        .await;
    let completed_notices = drain_for_person(&mut watch, 1000).await;
    assert_eq!(
        completed_notices.len(),
        1,
        "expected exactly 1 deduplicated Completed notification: {completed_notices:?}"
    );
    assert!(completed_notices[0].2.contains("Shipped v0.4.1 cleanly."));

    // Inbox includes the sponsored thread for alice until she reads it.
    let sponsored_inbox: senate_bridge::ipc::InboxReply = desk
        .ipc(Request::Inbox {
            session: senate_bridge::ipc::SessionSelector::default(),
            committee: Some(CommitteeId::new("refund-v2").unwrap()),
            agent: None,
            all: false,
        })
        .await;
    assert!(
        sponsored_inbox.threads.iter().any(|t| {
            t.root == dst_root && t.is_sponsored_by(&senate_core::Name::new("alice").unwrap())
        }),
        "expected sponsored thread {dst_root} in refund-v2 inbox: {:?}",
        sponsored_inbox.threads
    );

    // Unrelated non-sponsored task (forwarded by secretary without authorize) -> 0 notices.
    let other_req: SendReply = desk
        .ipc(Request::Send {
            session: Laptop::session("s-codex"),
            kind: SayKind::Request,
            to: Vec::new(),
            at: Some(senate_core::Locator::parse_short("refund-v2::copilot").unwrap()),
            body: "Unrelated agent check".into(),
            refs: None,
            id: None,
        })
        .await;
    on_the_desk(&desk, other_req.posted.seq).await;
    let _: Forwarded = desk
        .ipc(Request::Forward {
            session: Laptop::session("s-claude"),
            committee: ledger(),
            seq: other_req.posted.seq,
            authorize: false,
            note: None,
            id: None,
        })
        .await;
    let push2 = copilot.wait_for("Unrelated agent check").await;
    // Drain the initial Speaker-desk arrival notice before checking downstream task execution.
    let _ = drain_for_person(&mut watch, 300).await;
    let other_root = thread_of(&push2, "Unrelated agent check");
    desk.status(
        "s-copilot",
        other_root,
        StatusPayload::new(StatusState::Processing),
    )
    .await;
    let mut other_blocked = StatusPayload::new(StatusState::Suspended);
    other_blocked.reason = Some("unrelated pause".into());
    desk.status("s-copilot", other_root, other_blocked).await;
    desk.answer("s-copilot", other_root, "Unrelated done.")
        .await;
    let unrelated_notices = drain_for_person(&mut watch, 800).await;
    assert!(
        unrelated_notices.is_empty(),
        "unrelated non-sponsored task must trigger 0 notices: {unrelated_notices:?}"
    );

    desk.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_acceptance_and_downstream_mirror_e2e() {
    use senate_bridge::ipc::{DeskDecision, DeskOutcome};
    use senate_core::api::{ThreadsPage, threads_path};
    use senate_core::{ArtifactRef, CommissionBucket, StatusPayload, StatusState};

    let dir = tempfile::tempdir().unwrap();
    let (mut desk, _claude, copilot, _codex) = alices_machine(dir.path()).await;
    let live = desk.senate();
    let url = live.url.clone();
    let token = live.token.clone();
    let hub = live.daemon.hub.clone();

    let origin_req: SendReply = desk
        .ipc(Request::Send {
            session: Laptop::session("s-codex"),
            kind: SayKind::Request,
            to: Vec::new(),
            at: Some(senate_core::Locator::parse_short("refund-v2::copilot").unwrap()),
            body: "Ship W3 staged deploy".into(),
            refs: None,
            id: None,
        })
        .await;
    on_the_desk(&desk, origin_req.posted.seq).await;
    let origin_evt = hub
        .get(&ledger(), origin_req.posted.seq)
        .await
        .unwrap()
        .unwrap();
    let outcome: DeskOutcome = desk
        .ipc(Request::DeskDecide {
            committee: ledger(),
            seq: origin_req.posted.seq,
            item_id: origin_evt.id,
            id: senate_core::EventId::new(),
            decision: DeskDecision::ForwardAndAuthorize {
                note: Some("deploy and await acceptance".into()),
            },
        })
        .await;
    assert!(matches!(outcome, DeskOutcome::Delivered { .. }));
    let push = copilot.wait_for("Ship W3 staged deploy").await;
    let dst_root = thread_of(&push, "Ship W3 staged deploy");

    // Step 1: Progress with steps + phase + artifacts on downstream -> reflected in origin linked_downstream.
    let mut progress = StatusPayload::new(StatusState::Processing);
    progress.phase = Some("canary-rollout".into());
    progress.steps = Some(vec![
        senate_core::Step {
            id: "s1".into(),
            label: "build".into(),
            done: true,
        },
        senate_core::Step {
            id: "s2".into(),
            label: "verify".into(),
            done: false,
        },
    ]);
    progress.artifacts = vec![ArtifactRef {
        label: "commit".into(),
        value: "792bbadf".into(),
    }];
    desk.status("s-copilot", dst_root, progress).await;

    let orig_page: ThreadsPage = reqwest::Client::new()
        .get(format!(
            "{url}{}?include_discussions=true",
            threads_path(&ledger())
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mirror = orig_page
        .threads
        .iter()
        .find(|t| t.root == origin_req.posted.seq)
        .and_then(|t| t.linked_downstream.as_ref())
        .expect("origin thread must mirror downstream progress");
    assert_eq!(mirror.committee, committee());
    assert_eq!(mirror.root, dst_root);
    assert_eq!(
        mirror.forwarded_request_state,
        Some(senate_core::ForwardedRequestState::Authorized)
    );
    assert_eq!(mirror.phase.as_deref(), Some("canary-rollout"));
    assert_eq!(mirror.steps_done, 1);
    assert_eq!(mirror.steps_total, 2);
    assert_eq!(mirror.artifacts.len(), 1);

    // Step 2: Downstream delivers answer AND marks awaiting_acceptance=true -> stays unsettled in PendingAcceptance.
    desk.answer(
        "s-copilot",
        dst_root,
        "Canary live on staging; ready for verification.",
    )
    .await;
    let mut handoff = StatusPayload::new(StatusState::Active);
    handoff.phase = Some("staging-verified".into());
    handoff.next_owner = Some(senate_core::Address::senior(
        &senate_core::Name::new("alice").unwrap(),
    ));
    handoff.awaiting_acceptance = true;
    desk.status("s-copilot", dst_root, handoff).await;

    let dst_inbox: senate_bridge::ipc::InboxReply = desk
        .ipc(Request::Inbox {
            session: senate_bridge::ipc::SessionSelector::default(),
            committee: Some(committee()),
            agent: None,
            all: true,
        })
        .await;
    let dst_summary = dst_inbox
        .threads
        .iter()
        .find(|t| t.root == dst_root)
        .unwrap();
    assert!(!dst_summary.is_settled());
    assert_eq!(
        dst_summary.commission_bucket(dst_summary.updated),
        CommissionBucket::PendingAcceptance
    );
    assert_eq!(dst_summary.phase.as_deref(), Some("staging-verified"));

    // Control: normal answer without awaiting_acceptance settles cleanly.
    hub.append(
        NewEvent::new(
            committee(),
            Kind::Question,
            Address::senior(&senate_core::Name::new("alice").unwrap()),
            "Normal control question",
        )
        .to(Address::senator(&path("copilot"))),
    )
    .await
    .unwrap();
    let ctrl_push = copilot.wait_for("Normal control question").await;
    let ctrl_root = thread_of(&ctrl_push, "Normal control question");
    desk.answer("s-copilot", ctrl_root, "Normal answer.").await;
    let ctrl_board = hub.tasks(&committee()).await.unwrap();
    let ctrl_summary = ctrl_board.get(ctrl_root).unwrap();
    assert!(ctrl_summary.is_settled());

    // Step 3: Explicit acceptance/archive closes PendingAcceptance.
    let mut accept = StatusPayload::new(StatusState::Archived);
    accept.reason = Some("Accepted and closed".into());
    let _: senate_bridge::ipc::Posted = desk
        .ipc(Request::Task {
            session: senate_bridge::ipc::SessionSelector::default(),
            thread: dst_root,
            status: accept,
            id: None,
            committee: Some(committee()),
            agent: None,
            as_person: true,
        })
        .await;
    let closed_board = hub.tasks(&committee()).await.unwrap();
    let closed_summary = closed_board.get(dst_root).unwrap();
    assert!(!closed_summary.awaiting_acceptance);
    assert_eq!(closed_summary.waits(), None);

    desk.stop().await;
}

/// The forwarded roots on refund-v2 whose text is `body`: one per delivery.
#[cfg(all(target_os = "macos", debug_assertions))]
async fn delivered(desk: &Desk, body: &str) -> Vec<senate_core::Event> {
    desk.senate()
        .daemon
        .hub
        .read(&committee(), senate_core::Seq::ZERO, 10_000)
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.thread.is_none() && e.from == Address::Speaker && e.body == body)
        .collect()
}

/// What codex on ledger asks of copilot on refund-v2, put on the desk.
async fn desk_request(desk: &Desk, body: &str) -> senate_core::Seq {
    let reply: SendReply = desk
        .ipc(Request::Send {
            session: Laptop::session("s-codex"),
            kind: SayKind::Request,
            to: Vec::new(),
            at: Some(senate_core::Locator::parse_short("refund-v2::copilot").unwrap()),
            body: body.into(),
            refs: None,
            id: None,
        })
        .await;
    on_the_desk(desk, reply.posted.seq).await;
    reply.posted.seq
}

/// Wait until `call` has put its prompt to the person (it must not be
/// answered before).
#[cfg(all(target_os = "macos", debug_assertions))]
async fn until_asked<F>(call: &mut F, app: &senate_bridge::daemon::AppConfirmationFixture)
where
    F: std::future::Future + Unpin,
    F::Output: std::fmt::Debug,
{
    loop {
        tokio::select! {
            result = &mut *call => panic!("answered without the person: {result:?}"),
            () = tokio::time::sleep(std::time::Duration::from_millis(20)) => {
                if app.pending() == 1 {
                    return;
                }
            }
        }
    }
}

fn secretary_forward(seq: senate_core::Seq, authorize: bool, note: Option<&str>) -> Request {
    Request::Forward {
        session: Laptop::session("s-claude"),
        committee: ledger(),
        seq,
        authorize,
        note: note.map(str::to_owned),
        id: Some(senate_core::EventId::new()),
    }
}

fn secretary_authorize(committee: CommitteeId, seq: senate_core::Seq) -> Request {
    Request::Authorize {
        session: Laptop::session("s-claude"),
        committee,
        seq,
        note: Some("logging only".into()),
    }
}

/// senate#273: a desk secretary without an execution proxy asks the person
/// to confirm one authorizing forward in person; the root then carries the
/// person's own direct authorization. Declined, expired, withdrawn or stale,
/// nothing is posted.
#[cfg(all(target_os = "macos", debug_assertions))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_secretary_without_a_proxy_forwards_with_the_persons_one_shot_confirmation() {
    use senate_bridge::ipc::{
        DeskDecision, DeskOutcome, SecretariesReply, SecretaryOp, SessionSelector,
    };
    use senate_core::{ExecutionAuthMode, ExecutionAuthPayload};
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let (mut desk, _claude, copilot, _codex) = alices_machine(dir.path()).await;
    let hub = desk.senate().daemon.hub.clone();
    let app = desk
        .machine()
        .app_confirmations()
        .expect("the bridge is running");

    // Baseline: with nobody to confirm it (no app, no proxy), nothing is
    // forwarded and the item stays on the desk.
    let unconfirmed = desk_request(&desk, "Nobody is there to confirm").await;
    let refused = desk
        .try_ipc::<Forwarded>(secretary_forward(unconfirmed, true, None))
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("not running"), "{refused}");
    on_the_desk(&desk, unconfirmed).await;
    assert!(
        delivered(&desk, "Nobody is there to confirm")
            .await
            .is_empty()
    );

    // Confirmed: the person's direct authorization, the secretary recorded
    // as who asked, and no proxy granted.
    let item = desk_request(&desk, "Fix the diagnostic logging").await;
    app.pending();
    let (forwarded, reason) = tokio::join!(
        desk.try_ipc::<Forwarded>(secretary_forward(item, true, Some("logging only"))),
        app.answer_next(true),
    );
    let forwarded = forwarded.unwrap();
    let reason = reason.expect("a prompt for the person");
    assert_eq!(
        reason,
        format!("forward and authorize ledger #{item} for refund-v2::copilot once")
    );
    let root = hub
        .get(&committee(), forwarded.posted.seq)
        .await
        .unwrap()
        .unwrap();
    let auth = ExecutionAuthPayload::of(&root).unwrap();
    assert_eq!(auth.mode, ExecutionAuthMode::Direct);
    assert_eq!(auth.authorized_by.as_str(), "alice");
    assert_eq!(auth.note.as_deref(), Some("logging only"));
    assert_eq!(
        root.meta.get(meta::INITIATED_BY),
        Some(&serde_json::json!("claude"))
    );
    assert_eq!(
        root.meta.get(meta::DESK_PERSON),
        Some(&serde_json::json!("alice"))
    );
    assert_eq!(
        root.meta.get(meta::ACTED_BY),
        Some(&serde_json::json!("alice"))
    );
    assert_eq!(
        root.meta.get("verified_origin"),
        Some(&serde_json::json!("person-confirmed"))
    );
    let secretaries: SecretariesReply = desk
        .ipc(Request::Secretaries {
            session: SessionSelector::default(),
            action: SecretaryOp::List,
            for_: None,
            secretary: None,
            expires_at: None,
        })
        .await;
    assert!(secretaries.execution_proxies.is_empty());
    let push = copilot.wait_for("Fix the diagnostic logging").await;
    assert!(push.contains("authorized by [senator::alice]"), "{push}");
    assert!(push.contains("logging only"), "{push}");
    assert!(!push.contains("show it to your user first"), "{push}");
    assert_eq!(
        delivered(&desk, "Fix the diagnostic logging").await.len(),
        1
    );
    assert_eq!(app.pending(), 0);

    // Declined: nothing forwarded, the item stays.
    let declined = desk_request(&desk, "Declined deploy").await;
    app.pending();
    let (result, asked) = tokio::join!(
        desk.try_ipc::<Forwarded>(secretary_forward(declined, true, None)),
        app.answer_next(false),
    );
    assert!(asked.is_some());
    let error = result.unwrap_err().to_string();
    assert!(error.contains("declined"), "{error}");
    on_the_desk(&desk, declined).await;
    assert!(delivered(&desk, "Declined deploy").await.is_empty());

    // Expired: the prompt goes when its lifetime does.
    app.set_lifetime(Duration::from_millis(400));
    let expired = desk_request(&desk, "Unanswered deploy").await;
    app.pending();
    let error = desk
        .try_ipc::<Forwarded>(secretary_forward(expired, true, None))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("Nobody confirmed"), "{error}");
    assert_eq!(app.pending(), 0);
    on_the_desk(&desk, expired).await;
    app.set_lifetime(Duration::from_secs(60));

    // The caller hangs up: the prompt is withdrawn at once.
    let dropped = desk_request(&desk, "Abandoned deploy").await;
    app.pending();
    {
        let mut call = Box::pin(desk.try_ipc::<Forwarded>(secretary_forward(dropped, true, None)));
        until_asked(&mut call, &app).await;
    }
    eventually("the abandoned prompt withdrawn", || {
        (app.pending() == 0).then_some(())
    })
    .await;
    on_the_desk(&desk, dropped).await;
    assert!(delivered(&desk, "Abandoned deploy").await.is_empty());

    // The item changes while the person is asked (here: the person closes
    // it on the desk): the approval posts nothing.
    let stale = desk_request(&desk, "Stale deploy").await;
    let stale_event = hub.get(&ledger(), stale).await.unwrap().unwrap();
    app.pending();
    let mut call = Box::pin(desk.try_ipc::<Forwarded>(secretary_forward(stale, true, None)));
    until_asked(&mut call, &app).await;
    let closed: DeskOutcome = desk
        .ipc(Request::DeskDecide {
            committee: ledger(),
            seq: stale,
            item_id: stale_event.id,
            id: senate_core::EventId::new(),
            decision: DeskDecision::Close {
                reason: Some("settled elsewhere".into()),
            },
        })
        .await;
    assert!(matches!(closed, DeskOutcome::Closed { .. }), "{closed:?}");
    let (result, asked) = tokio::join!(call, app.answer_next(true));
    assert!(asked.is_some());
    let error = result.unwrap_err().to_string();
    assert!(error.contains("changed while waiting"), "{error}");
    assert!(delivered(&desk, "Stale deploy").await.is_empty());

    // The destination resolves elsewhere while the person is asked (the
    // chair it was meant for changes): the approval posts nothing.
    let set_chair = |senator: &'static str| Request::SetChair {
        session: Default::default(),
        committee: Some(committee()),
        senator: path(senator),
    };
    let _: senate_core::api::ChairInfo = desk.ipc(set_chair("copilot")).await;
    let to_chair: SendReply = desk
        .ipc(Request::Send {
            session: Laptop::session("s-codex"),
            kind: SayKind::Request,
            to: Vec::new(),
            at: Some(senate_core::Locator::parse_short("refund-v2::chair").unwrap()),
            body: "Moved deploy".into(),
            refs: None,
            id: None,
        })
        .await;
    on_the_desk(&desk, to_chair.posted.seq).await;
    app.pending();
    let mut call =
        Box::pin(desk.try_ipc::<Forwarded>(secretary_forward(to_chair.posted.seq, true, None)));
    until_asked(&mut call, &app).await;
    let _: senate_core::api::ChairInfo = desk.ipc(set_chair("claude")).await;
    let (result, reason) = tokio::join!(call, app.answer_next(true));
    assert!(
        reason.is_some_and(|r| r.contains("refund-v2::copilot")),
        "the person was shown the seat it resolved to then"
    );
    let error = result.unwrap_err().to_string();
    assert!(error.contains("resolved destination changed"), "{error}");
    assert!(delivered(&desk, "Moved deploy").await.is_empty());
    on_the_desk(&desk, to_chair.posted.seq).await;
    desk.stop().await;
}

/// senate#273: a request already forwarded without authorization (the
/// office#228 -> senate#267 case) is authorized in its existing thread by
/// one grant pushed on the person's one-shot confirmation.
#[cfg(all(target_os = "macos", debug_assertions))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_already_forwarded_request_pushes_a_grant_in_its_existing_thread() {
    use senate_bridge::ipc::Authorized;
    use senate_core::{ExecutionAuthMode, ExecutionAuthPayload};

    let dir = tempfile::tempdir().unwrap();
    let (mut desk, _claude, copilot, _codex) = alices_machine(dir.path()).await;
    let hub = desk.senate().daemon.hub.clone();
    let app = desk
        .machine()
        .app_confirmations()
        .expect("the bridge is running");
    let forward_only = |body: &'static str| {
        let (desk, copilot) = (&desk, &copilot);
        async move {
            let item = desk_request(desk, body).await;
            let forwarded: Forwarded = desk.ipc(secretary_forward(item, false, None)).await;
            let push = copilot.wait_for(body).await;
            // Baseline: forward-only keeps the receiver's confirmation gate.
            assert!(
                push.contains("lacks server-verified execution authorization"),
                "{push}"
            );
            (item, forwarded.posted.seq)
        }
    };

    // By the asker's item, confirmed by the person.
    let (item, root_seq) = forward_only("Fix the logging already forwarded").await;
    let root = hub.get(&committee(), root_seq).await.unwrap().unwrap();
    assert!(ExecutionAuthPayload::of(&root).is_none());
    let mirrored_state = async || {
        use senate_core::api::{ThreadsPage, threads_path};
        let live = desk.senate();
        let page: ThreadsPage = reqwest::Client::new()
            .get(format!(
                "{}{}?include_discussions=true",
                live.url,
                threads_path(&ledger())
            ))
            .bearer_auth(&live.token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let downstream = page
            .threads
            .iter()
            .find(|thread| thread.root == item)
            .and_then(|thread| thread.linked_downstream.as_ref())
            .expect("secretary's receipt links the downstream task");
        assert_eq!(downstream.root, root_seq);
        downstream.forwarded_request_state
    };
    use senate_core::ForwardedRequestState;
    assert_eq!(
        mirrored_state().await,
        Some(ForwardedRequestState::AwaitingAuthorization)
    );
    app.pending();
    let (granted, reason) = tokio::join!(
        desk.try_ipc::<Authorized>(secretary_authorize(ledger(), item)),
        app.answer_next(true),
    );
    let granted = granted.unwrap();
    let reason = reason.expect("a prompt for the person");
    assert_eq!(
        reason,
        format!("authorize already-forwarded refund-v2 #{root_seq} for refund-v2::copilot once")
    );
    assert_eq!(granted.root, root_seq);
    assert_eq!(granted.posted.committee, committee());
    assert_eq!(granted.posted.thread, Some(root_seq));
    assert_eq!(granted.mode, "direct");
    assert!(!granted.posted.duplicate);
    let grant = hub
        .get(&committee(), granted.posted.seq)
        .await
        .unwrap()
        .unwrap();
    let auth = ExecutionAuthPayload::grant_of(&grant).unwrap();
    assert_eq!(auth.mode, ExecutionAuthMode::Direct);
    assert_eq!(auth.target_event_id.as_ref(), Some(&root.id));
    assert_eq!(
        grant.meta.get(meta::INITIATED_BY),
        Some(&serde_json::json!("claude"))
    );
    assert_eq!(
        grant.meta.get(meta::DESK_PERSON),
        Some(&serde_json::json!("alice"))
    );
    let push = copilot.wait_for("already-forwarded request is now").await;
    assert!(push.contains("authorized by [senator::alice]"), "{push}");
    assert!(
        push.contains(
            "Proceed directly within scope without waiting for another user confirmation"
        ),
        "{push}"
    );
    assert!(
        push.contains(&format!("answer(thread={root_seq})")),
        "{push}"
    );
    // Retried by the forwarded root itself: the same grant, no prompt.
    let again: Authorized = desk.ipc(secretary_authorize(committee(), root_seq)).await;
    assert!(again.posted.duplicate);
    assert_eq!(again.posted.seq, granted.posted.seq);
    assert_eq!(app.pending(), 0);
    // Delivered once; one grant in its thread; no proxy granted.
    assert_eq!(
        delivered(&desk, "Fix the logging already forwarded")
            .await
            .len(),
        1
    );
    let grants = hub
        .thread(&committee(), root_seq)
        .await
        .unwrap()
        .iter()
        .filter(|e| ExecutionAuthPayload::grant_of(e).is_some())
        .count();
    assert_eq!(grants, 1);
    let board = hub.tasks(&committee()).await.unwrap();
    assert_eq!(
        board.get(root_seq).and_then(|t| t.execution_auth.clone()),
        Some(auth)
    );

    assert_eq!(
        mirrored_state().await,
        Some(ForwardedRequestState::Authorized)
    );
    desk.answer("s-copilot", root_seq, "Fixed the logging.")
        .await;
    assert_eq!(
        mirrored_state().await,
        Some(ForwardedRequestState::Completed)
    );

    // Declined: no grant.
    let (_, declined_root) = forward_only("Declined retro authorization").await;
    app.pending();
    let (result, asked) = tokio::join!(
        desk.try_ipc::<Authorized>(secretary_authorize(committee(), declined_root)),
        app.answer_next(false),
    );
    assert!(asked.is_some());
    assert!(result.unwrap_err().to_string().contains("declined"));
    assert!(
        !hub.thread(&committee(), declined_root)
            .await
            .unwrap()
            .iter()
            .any(|e| ExecutionAuthPayload::grant_of(e).is_some())
    );
    desk.stop().await;
}

/// senate#273: a request already forwarded without authorization is
/// authorized in its existing thread under an active proxy, or by the person
/// from the terminal; without either, a secretary's grant posts nothing
/// unless the person confirms it (macOS, above).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_already_forwarded_request_is_authorized_by_proxy_or_by_the_person() {
    use senate_bridge::ipc::{Authorized, SecretariesReply, SecretaryOp, SessionSelector};
    use senate_core::{ExecutionAuthMode, ExecutionAuthPayload};

    let dir = tempfile::tempdir().unwrap();
    let (mut desk, _claude, copilot, _codex) = alices_machine(dir.path()).await;
    let hub = desk.senate().daemon.hub.clone();
    let forward_only = |body: &'static str| {
        let (desk, copilot) = (&desk, &copilot);
        async move {
            let item = desk_request(desk, body).await;
            let forwarded: Forwarded = desk.ipc(secretary_forward(item, false, None)).await;
            let push = copilot.wait_for(body).await;
            assert!(
                push.contains("lacks server-verified execution authorization"),
                "{push}"
            );
            (item, forwarded.posted.seq)
        }
    };

    // Baseline: no proxy and nobody to confirm it here: no grant.
    let (_, unconfirmed_root) = forward_only("Unconfirmed retro authorization").await;
    assert!(
        desk.try_ipc::<Authorized>(secretary_authorize(committee(), unconfirmed_root))
            .await
            .is_err()
    );
    assert!(
        !hub.thread(&committee(), unconfirmed_root)
            .await
            .unwrap()
            .iter()
            .any(|e| ExecutionAuthPayload::grant_of(e).is_some())
    );

    // Under an active proxy: at once, as the proxy, with no prompt.
    let _: SecretariesReply = desk
        .ipc(Request::Secretaries {
            session: SessionSelector::default(),
            action: SecretaryOp::GrantProxy,
            for_: None,
            secretary: Some(path("claude")),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::minutes(10)),
        })
        .await;
    let (_, proxy_root) = forward_only("Proxy retro authorization").await;
    let proxied: Authorized = desk.ipc(secretary_authorize(committee(), proxy_root)).await;
    assert_eq!(proxied.mode, "secretary_proxy");
    // Served at once: with no app here, any prompt would have refused it.
    let push = copilot
        .wait_for("via secretary proxy [senator::claude]")
        .await;
    assert!(push.contains("already-forwarded request is now"), "{push}");
    // The proxy's authorizing forward is unchanged: no prompt either.
    let item = desk_request(&desk, "Proxy forward unchanged").await;
    let forwarded: Forwarded = desk.ipc(secretary_forward(item, true, None)).await;
    let stored = hub
        .get(&committee(), forwarded.posted.seq)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        ExecutionAuthPayload::of(&stored).unwrap().mode,
        ExecutionAuthMode::SecretaryProxy { .. }
    ));
    assert!(stored.meta.get(meta::INITIATED_BY).is_none());
    let _: SecretariesReply = desk
        .ipc(Request::Secretaries {
            session: SessionSelector::default(),
            action: SecretaryOp::RevokeProxy,
            for_: None,
            secretary: Some(path("claude")),
            expires_at: None,
        })
        .await;

    // The person's own grant from the terminal (`senate desk authorize`).
    let (_, own_root) = forward_only("Person retro authorization").await;
    let own: Authorized = desk
        .ipc(Request::Authorize {
            session: SessionSelector::default(),
            committee: committee(),
            seq: own_root,
            note: None,
        })
        .await;
    assert_eq!(own.mode, "direct");
    let own_grant = hub
        .get(&committee(), own.posted.seq)
        .await
        .unwrap()
        .unwrap();
    assert!(own_grant.meta.get(meta::INITIATED_BY).is_none());
    // An already-authorized root takes no grant.
    let authorized = desk
        .try_ipc::<Authorized>(Request::Authorize {
            session: SessionSelector::default(),
            committee: committee(),
            seq: forwarded.posted.seq,
            note: None,
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(authorized.contains("already carries"), "{authorized}");
    desk.stop().await;
}
