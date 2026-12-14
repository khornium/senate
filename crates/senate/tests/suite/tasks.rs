//! Task threads in the daemon: triage gating, takeover, thread owners
//! (one session of one agent), and reassigned work.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::time::Duration;

use common::*;
use senate_bridge::hook::HookKind;
use senate_bridge::state::ItemStatus;
use senate_core::{
    Address, Kind, Locale, NewEvent, Refs, Seq, StatusPayload, StatusState, TriagePayload,
    TriageVerdict, meta,
};

fn gated(wait: Duration) -> senate_bridge::daemon::Timing {
    senate_bridge::daemon::Timing {
        triage_wait: wait,
        ..fast_timing()
    }
}

fn verdict(root: Seq, v: TriageVerdict) -> NewEvent {
    let triage = TriagePayload {
        verdict: v,
        p_needs_human: 0.2,
        p_agent: 0.7,
        p_unsure: 0.1,
        rule: None,
        reason: Some("查代码就能答".into()),
    };
    NewEvent::new(committee(), Kind::Note, Address::Speaker, "")
        .in_thread(root)
        .with_meta(meta::TRIAGE, triage.value())
}

/// claude's session, joined; pushes in Chinese, which these tests
/// read.
async fn joined(h: &mut Harness, timing: senate_bridge::daemon::Timing) -> FakeInbox {
    h.config.locale = Locale::Zh;
    h.start_with(timing).await;
    let inbox = h.inbox("s1");
    let wd = h.workdir("w1", Some("refund-v2"));
    h.hook(HookKind::SessionStart, "s1", &wd, Some(&inbox))
        .await;
    h.wait_stream("refund-v2").await;
    inbox
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_root_waits_for_the_verdict_then_goes() {
    let mut h = Harness::new().await;
    let inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    let q = h
        .server
        .append(question(claude("bob"), claude("alice"), "用哪个 header？"));
    // A Speaker relay is judged already, but it waits with the question so
    // the session gets one message in seq order.
    h.server.append(relayed_question("退款上限？"));
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(
        inbox.messages().is_empty(),
        "the session's push waits for the verdict"
    );

    h.server.append(verdict(q.seq, TriageVerdict::Agent));
    let msgs = inbox.wait_messages(1).await;
    let (p1, p2) = (pos(&msgs[0], 1).unwrap(), pos(&msgs[0], 2).unwrap());
    assert!(p1 < p2, "seq order: {}", msgs[0]);
    assert!(!msgs[0].contains("本人确认"), "{}", msgs[0]);
    assert!(msgs[0].contains("成员先找本委员会的 chair"), "{}", msgs[0]);
    h.stop().await;
}

/// Where the server says no Speaker judges roots (a server with none, a
/// nested Senate), a root is pushed at once: no verdict will ever come.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_root_does_not_wait_where_nothing_judges() {
    let mut h = Harness::new().await;
    h.server.state.inner.lock().unwrap().triaged = false;
    let inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    h.server
        .append(question(claude("bob"), claude("alice"), "用哪个 header？"));
    let msgs = inbox.wait_messages(1).await;
    assert!(msgs[0].contains("用哪个 header"), "{}", msgs[0]);
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_verdict_in_time_goes_flagged() {
    let mut h = Harness::new().await;
    let inbox = joined(&mut h, gated(Duration::from_millis(400))).await;
    h.server
        .append(question(claude("bob"), claude("alice"), "能延期吗？"));
    let msgs = inbox.wait_messages(1).await;
    assert!(
        msgs[0].contains("Speaker 认为可能需要你本人确认"),
        "{}",
        msgs[0]
    );
    assert!(msgs[0].contains("mcp__senate__escalate(thread=1, to=…)"));
    assert!(!msgs[0].contains("成员先找本委员会的 chair"));
    h.stop().await;

    // The same in English.
    let mut h = Harness::new().await;
    h.start_with(gated(Duration::from_millis(400))).await;
    let inbox = h.inbox("s1");
    let wd = h.workdir("w1", Some("refund-v2"));
    h.hook(HookKind::SessionStart, "s1", &wd, Some(&inbox))
        .await;
    h.wait_stream("refund-v2").await;
    h.server
        .append(question(claude("bob"), claude("alice"), "can it slip?"));
    let msgs = inbox.wait_messages(1).await;
    assert!(
        msgs[0].contains(
            "↳ the Speaker thinks this may need your user (the Speaker gave no verdict in time)"
        ),
        "{}",
        msgs[0]
    );
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn needs_human_is_never_pushed_and_the_approval_is() {
    let mut h = Harness::new().await;
    let inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    let r = h.server.append(
        NewEvent::new(
            committee(),
            Kind::Request,
            claude("bob"),
            "把 header 改成 Idempotency-Key",
        )
        .to(claude("alice")),
    );
    h.server.append(verdict(r.seq, TriageVerdict::NeedsHuman));
    eventually("the request is cancelled", WAIT, || {
        let item = h.item(r.seq.0)?;
        (item.status == ItemStatus::Cancelled).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(inbox.messages().is_empty());

    // Alice approves in the committee's chat: it goes to her own agent.
    h.server.append(
        NewEvent::new(
            committee(),
            Kind::Request,
            person("alice"),
            "把 header 改成 Idempotency-Key",
        )
        .in_thread(r.seq)
        .to(claude("alice")),
    );
    let msgs = inbox.wait_messages(1).await;
    assert!(pos(&msgs[0], 3).is_some(), "{}", msgs[0]);
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_takeover_cancels_what_is_still_waiting() {
    let mut h = Harness::new().await;
    let inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    let q = h
        .server
        .append(question(claude("bob"), claude("alice"), "用哪个 header？"));
    let mut takeover = StatusPayload::new(StatusState::Suspended);
    takeover.takeover = Some(name("alice"));
    h.server.append(
        NewEvent::new(committee(), Kind::Status, Address::Speaker, "")
            .in_thread(q.seq)
            .with_meta(meta::STATUS, takeover.value()),
    );
    eventually("the question is cancelled", WAIT, || {
        let item = h.item(q.seq.0)?;
        (item.status == ItemStatus::Cancelled).then_some(())
    })
    .await;
    // A late verdict does not bring it back.
    h.server.append(verdict(q.seq, TriageVerdict::Agent));
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(inbox.messages().is_empty());
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_session_that_took_a_root_gets_its_thread() {
    let mut h = Harness::new().await;
    h.start().await;
    let first = h.inbox("s1");
    let second = h.inbox("s2");
    let w1 = h.workdir("w1", Some("refund-v2"));
    let w2 = h.workdir("w2", Some("refund-v2"));
    std::fs::create_dir_all(w2.join("gateway")).unwrap();
    h.hook(HookKind::SessionStart, "s1", &w1, Some(&first))
        .await;
    h.wait_stream("refund-v2").await;
    let q = h.server.append(relayed_question("退款上限？"));
    first.wait_messages(1).await;
    // s2 is newer and its checkout holds the path the follow-up names, so
    // without an owner it would win.
    h.hook(HookKind::SessionStart, "s2", &w2, Some(&second))
        .await;
    h.server.append(
        NewEvent::new(
            committee(),
            Kind::Chat,
            person("pm"),
            "补充：gateway 那边也要改",
        )
        .in_thread(q.seq)
        .to(claude("alice"))
        .with_refs(Refs {
            path: Some("gateway".into()),
            ..Refs::default()
        }),
    );
    let msgs = first.wait_messages(2).await;
    assert!(pos(&msgs[1], 2).is_some());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(second.messages().is_empty());
    let owner = h.store().owner(&committee(), q.seq).unwrap().unwrap();
    assert_eq!(
        (owner.agent.to_string(), owner.session.as_str()),
        ("claude".to_string(), "s1")
    );
    h.stop().await;
}

/// A thread's owner is one session *of one agent*: a follow-up in that
/// thread for another agent of the same person goes to that agent's own
/// session, never to the owner's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_thread_owner_does_not_take_another_agents_follow_ups() {
    let mut h = Harness::new().await;
    h.start().await;
    let claude_inbox = h.inbox("s1");
    let reviewer_inbox = h.inbox("s2");
    let wd = h.workdir("w", Some("refund-v2"));
    h.hook(HookKind::SessionStart, "s1", &wd, Some(&claude_inbox))
        .await;
    let mut env = h.env_for("s2", Some(&reviewer_inbox.path));
    env.agent = Some("reviewer".into());
    h.hook_with(HookKind::SessionStart, "s2", &wd, &env).await;
    h.wait_stream_of("refund-v2", "claude").await;
    h.wait_stream_of("refund-v2", "reviewer").await;

    let q = h.server.append(relayed_question("退款上限？"));
    claude_inbox.wait_messages(1).await;
    h.server.append(
        NewEvent::new(committee(), Kind::Chat, person("pm"), "reviewer 也看一下")
            .in_thread(q.seq)
            .to(senator("reviewer")),
    );
    let m = reviewer_inbox.wait_messages(1).await;
    assert!(pos(&m[0], 2).is_some(), "{}", m[0]);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(claude_inbox.messages().len(), 1);
    h.stop().await;
}

fn reassigned(who: &str, owner: Option<&str>, ms: i64) -> NewEvent {
    let payload = senate_core::PresencePayload {
        dir: None,
        branch: None,
        hosted: None,
        paused: false,
        agent: path(who),
        state: if owner.is_some() {
            senate_core::PresenceState::Reassigned
        } else {
            senate_core::PresenceState::Online
        },
        since: chrono::DateTime::from_timestamp_millis(1_800_000_000_000 + ms).unwrap(),
        since_seq: Seq(0),
        previous: None,
        last_seen: None,
        cursor: None,
        lag: None,
        new_owner: owner.map(path),
    };
    senate_core::presence_event(committee(), &payload)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reassigned_work_reaches_the_new_owner_until_handed_back() {
    let mut h = Harness::new().await;
    let inbox = joined(&mut h, gated(Duration::from_millis(200))).await;
    // copilot's work is handed to claude (this machine).
    h.server.append(reassigned("copilot", Some("claude"), 0));
    // bob's other agent was not reassigned: its messages stay its own.
    h.server.append(question(
        Address::Speaker,
        senator("aider"),
        "codex 那边呢？",
    ));
    let q = h.server.append(question(
        Address::Speaker,
        claude("bob"),
        "重试路径做到哪了？",
    ));
    let msgs = inbox.wait_messages(1).await;
    assert!(pos(&msgs[0], q.seq.0).is_some(), "{}", msgs[0]);
    assert!(pos(&msgs[0], 2).is_none(), "{}", msgs[0]);
    assert!(
        msgs[0].contains("给 [senator::copilot] 的消息（你已接手）"),
        "{}",
        msgs[0]
    );
    // Stored as it was: still to senator::copilot.
    assert_eq!(h.server.events("refund-v2")[2].to, vec![claude("bob")]);

    // Handed back: bob's messages are his again.
    h.server.append(reassigned("copilot", None, 1));
    h.server
        .append(question(Address::Speaker, claude("bob"), "还在吗？"));
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(inbox.messages().len(), 1, "{:?}", inbox.messages());
    h.stop().await;
}

/// The Speaker's takeover answer for claude (or a provisional one,
/// which is no answer), in `q`'s thread.
fn takeover_answer(q: Seq, provisional: bool) -> NewEvent {
    let answer = NewEvent::new(
        committee(),
        Kind::Answer,
        Address::Speaker,
        "用 Idempotency-Key",
    )
    .in_thread(q)
    .on_behalf_of(claude("alice"))
    .to(claude("bob"))
    .with_meta(meta::TAKEOVER, serde_json::json!(true));
    if provisional {
        answer.with_meta(meta::PROVISIONAL, serde_json::json!(true))
    } else {
        answer
    }
}

/// While claude was away the Speaker answered for it; when it comes
/// back the question is not pushed again (the hand-back note lists it). A
/// provisional answer leaves it to the agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_question_the_speaker_answered_while_away_is_not_pushed_on_return() {
    let mut h = Harness::with_committees(&["refund-v2"]).await;
    h.start().await;
    // An earlier session puts claude on record; it is away now.
    let wd = h.workdir("w1", Some("refund-v2"));
    h.hook(HookKind::SessionStart, "s0", &wd, None).await;
    h.hook(HookKind::SessionEnd, "s0", &wd, None).await;
    h.wait_stream("refund-v2").await;
    let answered = h
        .server
        .append(question(claude("bob"), claude("alice"), "用哪个 header？"));
    h.server.append(takeover_answer(answered.seq, false));
    let open = h
        .server
        .append(question(claude("bob"), claude("alice"), "上限多少天？"));
    h.server.append(takeover_answer(open.seq, true));
    eventually("the answered question is cancelled", WAIT, || {
        let item = h.item(answered.seq.0)?;
        (item.status == ItemStatus::Cancelled).then_some(())
    })
    .await;
    eventually("the provisionally answered one still waits", WAIT, || {
        let item = h.item(open.seq.0)?;
        (item.status == ItemStatus::Pending).then_some(())
    })
    .await;

    // Alice is back: only the open question is handed to her session.
    let out = h
        .hook(HookKind::SessionStart, "s1", &wd, None)
        .await
        .expect("the backlog comes with the session start");
    let ctx = context(&out);
    assert!(pos(ctx, open.seq.0).is_some(), "{ctx}");
    assert!(pos(ctx, answered.seq.0).is_none(), "{ctx}");
    assert!(!ctx.contains("用哪个 header？"), "{ctx}");
    h.stop().await;
}

/// The asker archives a thread it asked once the answer settles it: it
/// leaves the addressee's inbox (and its person's), and the asker's own
/// archive, through its session, takes nothing on (no owner).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_askers_archive_closes_the_thread_for_everyone() {
    use senate_bridge::ipc::{self, InboxReply, Posted, Request, SessionSelector};
    let mut h = Harness::new().await;
    let _inbox = joined(&mut h, fast_timing()).await;
    let inbox = |h: &Harness| {
        let socket = h.socket();
        async move {
            ipc::request::<InboxReply>(
                &socket,
                &Request::Inbox {
                    session: SessionSelector::default(),
                    committee: Some(committee()),
                    agent: None,
                    all: false,
                },
                WAIT,
                WAIT,
            )
            .await
            .unwrap()
        }
    };

    // bob's copilot asked alice's claude; claude answered; bob's copilot,
    // the asker, archives it: gone from what waits here.
    let asked = h
        .server
        .append(question(claude("bob"), claude("alice"), "合并了吗？"));
    let roots = |r: &InboxReply| r.threads.iter().map(|t| t.root).collect::<Vec<_>>();
    let until = |want: bool| {
        let h = &h;
        async move {
            let deadline = tokio::time::Instant::now() + WAIT;
            loop {
                if roots(&inbox(h).await).contains(&asked.seq) == want {
                    return;
                }
                assert!(tokio::time::Instant::now() < deadline, "waited {want}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    };
    until(true).await;
    h.server.append(
        NewEvent::new(committee(), Kind::Status, claude("bob"), "")
            .in_thread(asked.seq)
            .with_meta(
                meta::STATUS,
                StatusPayload::new(StatusState::Archived).value(),
            ),
    );
    until(false).await;

    // alice's claude asked bob's copilot, and archives its own thread
    // through its session: posted as claude, and claude does not become
    // the thread's owner.
    let mine = h
        .server
        .append(question(claude("alice"), claude("bob"), "header?"));
    let posted: Posted = ipc::request(
        &h.socket(),
        &Request::Task {
            session: SessionSelector {
                session_id: Some("s1".into()),
                claude_pid: None,
            },
            thread: mine.seq,
            status: StatusPayload::new(StatusState::Archived),
            id: None,
            committee: Some(committee()),
            agent: None,
            as_person: false,
        },
        WAIT,
        WAIT,
    )
    .await
    .unwrap();
    let event = h.server.last_event("refund-v2");
    assert_eq!(event.seq, posted.seq);
    assert_eq!(event.from, claude("alice"));
    let status = StatusPayload::of(&event).unwrap();
    assert_eq!(status.state, StatusState::Archived);
    assert_eq!(status.session, None, "the asker names no session");
    assert_eq!(h.store().owner(&committee(), mine.seq).unwrap(), None);
    h.stop().await;
}

// ----- batch dispatches under a person's plan -----------------------------------

const BATCH_SHA: &str = "0a6e8a10c0ffee0a6e8a10c0ffee0a6e8a10c0ff";

fn batch_dispatch(plan: &senate_core::EventId) -> NewEvent {
    let d = senate_core::BatchDispatch {
        plan_id: plan.clone(),
        parent_root: Seq(1),
        batch_id: "case-1".into(),
        action: senate_core::BatchAction::Test,
        repo: "oops-rs/office".into(),
        base_sha: BATCH_SHA.into(),
    };
    let mut e = NewEvent::new(committee(), Kind::Request, claude("bob"), "run case-1")
        .to(claude("alice"))
        .with_meta(meta::BATCH_DISPATCH, d.value());
    e.id = d.event_id();
    e
}

fn batch_verdict(root: Seq, v: TriageVerdict, rule: &str) -> NewEvent {
    let triage = TriagePayload {
        verdict: v,
        p_needs_human: 0.0,
        p_agent: 0.0,
        p_unsure: 0.0,
        rule: Some(rule.into()),
        reason: Some("scope check".into()),
    };
    NewEvent::new(committee(), Kind::Note, Address::Speaker, "")
        .in_thread(root)
        .with_meta(meta::TRIAGE, triage.value())
}

/// alice's plan in the evaluation thread (seq 1): bob's agent (`copilot`)
/// dispatches batch case-1 (test) to alice's agent (`claude`) until
/// `expires_in` from now. Both seats are seated.
fn batch_plan(h: &Harness, expires_in: chrono::Duration) -> senate_core::EventId {
    h.server.seat("claude", "alice");
    h.server.seat("copilot", "bob");
    let plan = senate_core::BatchPlan {
        plan_id: senate_core::EventId::new(),
        committee: committee(),
        parent_root: Seq(1),
        evaluation_id: None,
        repo: "oops-rs/office".into(),
        base_sha: BATCH_SHA.into(),
        authorized_by: name("alice"),
        authorized_caller: path("copilot"),
        execution_seat: path("claude"),
        allowed_batches: vec!["case-1".into()],
        allowed_actions: vec![senate_core::BatchAction::Test],
        expires_at: chrono::Utc::now() + expires_in,
    };
    let mut e = NewEvent::new(committee(), Kind::Note, person("alice"), "plan")
        .in_thread(Seq(1))
        .with_meta(meta::BATCH_PLAN, plan.value());
    e.id = plan.plan_id.clone();
    h.server.append(e);
    plan.plan_id
}

fn granted(root: Seq) -> NewEvent {
    batch_verdict(root, TriageVerdict::Agent, senate_core::RULE_BATCH_PLAN)
}

/// A dispatch is never pushed on the triage timeout: only a grant releases
/// it, and the push says what the grant covers, with the exact dispatch id
/// a runner locks on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_dispatch_waits_for_its_grant_past_the_timeout() {
    let mut h = Harness::new().await;
    let inbox = joined(&mut h, gated(Duration::from_millis(200))).await;
    h.server.append(note(person("alice"), "evaluation"));
    let plan = batch_plan(&h, chrono::Duration::hours(1));
    let r = h.server.append(batch_dispatch(&plan));
    // What comes after it is not held behind it.
    h.server
        .append(question(claude("bob"), claude("alice"), "用哪个 header？"));
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let msgs = inbox.messages();
    assert!(
        msgs.iter().all(|m| !m.contains("run case-1")),
        "no unsure push for a dispatch: {msgs:?}"
    );
    assert!(msgs.iter().any(|m| m.contains("用哪个 header")), "{msgs:?}");

    h.server.append(granted(r.seq));
    let msgs = inbox.wait_messages(2).await;
    let pushed = msgs
        .iter()
        .find(|m| m.contains("run case-1"))
        .expect("pushed");
    assert!(pushed.contains("只限批次 case-1、动作 test"), "{pushed}");
    assert!(pushed.contains("已授权≠已开始/已完成"), "{pushed}");
    assert!(
        pushed.contains(&format!("dispatch_id={}", r.id)),
        "the exact idempotency key: {pushed}"
    );
    assert!(h.server.batch_contexts() >= 1, "checked again at delivery");
    h.stop().await;
}

/// The Speaker's grant was sound when judged; the plan expired before the
/// dispatch could be handed over. Checked again at delivery, it is
/// cancelled, never pushed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dispatch_whose_plan_expired_after_its_grant_is_not_pushed() {
    let mut h = Harness::new().await;
    let inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    h.server.append(note(person("alice"), "evaluation"));
    let plan = batch_plan(&h, chrono::Duration::milliseconds(1500));
    let r = h.server.append(batch_dispatch(&plan));
    tokio::time::sleep(Duration::from_millis(2000)).await;
    h.server.append(granted(r.seq));
    eventually("the dispatch is cancelled", WAIT, || {
        let item = h.item(r.seq.0)?;
        (item.status == ItemStatus::Cancelled).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(inbox.messages().is_empty(), "{:?}", inbox.messages());
    h.stop().await;
}

/// The calling seat unseated (replaced or removed) after the grant:
/// refused at delivery. (The execution seat here is the daemon's own agent,
/// which this fake server seats again on contact; the core and server tests
/// cover a gone execution seat.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dispatch_whose_caller_left_after_its_grant_is_not_pushed() {
    let mut h = Harness::new().await;
    let inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    h.server.append(note(person("alice"), "evaluation"));
    let plan = batch_plan(&h, chrono::Duration::hours(1));
    let r = h.server.append(batch_dispatch(&plan));
    h.server.unseat("copilot");
    h.server.append(granted(r.seq));
    eventually("the dispatch is cancelled", WAIT, || {
        let item = h.item(r.seq.0)?;
        (item.status == ItemStatus::Cancelled).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(inbox.messages().is_empty(), "{:?}", inbox.messages());
    h.stop().await;
}

/// A person revoked the plan while the daemon was down, before it ever saw
/// the dispatch; the dispatch and an Agent verdict judged before the
/// revocation arrive after the restart. The verdict cached in the local
/// store is not enough: checked again at delivery, it is cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plan_revoked_across_a_restart_releases_nothing() {
    let mut h = Harness::new().await;
    let inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    h.server.append(note(person("alice"), "evaluation"));
    let plan = batch_plan(&h, chrono::Duration::hours(1));
    h.wait_delivered_cursor("refund-v2", 2).await;
    h.stop().await;

    h.server.append(
        NewEvent::new(committee(), Kind::Note, person("alice"), "revoke")
            .in_thread(Seq(1))
            .with_meta(
                meta::BATCH_PLAN_REVOKE,
                senate_core::BatchPlanRevocation {
                    plan_id: plan.clone(),
                    revoked_by: name("alice"),
                    reason: None,
                }
                .value(),
            ),
    );
    let r = h.server.append(batch_dispatch(&plan));
    h.server.append(granted(r.seq));
    h.start_with(gated(Duration::from_secs(30))).await;
    eventually("the dispatch is cancelled", WAIT, || {
        let item = h.item(r.seq.0)?;
        (item.status == ItemStatus::Cancelled).then_some(())
    })
    .await;
    assert_eq!(
        h.store().verdict(&committee(), r.seq).unwrap(),
        Some(TriageVerdict::Agent),
        "the cached verdict said agent"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(inbox.messages().is_empty(), "{:?}", inbox.messages());
    h.stop().await;
}

/// The server cannot answer the delivery-time check: the dispatch waits,
/// never pushed unchecked, and goes once the server answers again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dispatch_waits_while_its_plan_cannot_be_checked() {
    let mut h = Harness::new().await;
    let inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    h.server.append(note(person("alice"), "evaluation"));
    let plan = batch_plan(&h, chrono::Duration::hours(1));
    h.server.set_batch_context_broken(true);
    let r = h.server.append(batch_dispatch(&plan));
    h.server.append(granted(r.seq));
    eventually("the check was asked", WAIT, || {
        (h.server.batch_contexts() >= 1).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(inbox.messages().is_empty(), "{:?}", inbox.messages());
    let item = h.item(r.seq.0).unwrap();
    assert!(
        matches!(item.status, ItemStatus::Pending | ItemStatus::Queued),
        "still waiting, not cancelled: {:?}",
        item.status
    );
    h.server.set_batch_context_broken(false);
    let msgs = inbox.wait_messages(1).await;
    assert!(msgs[0].contains("run case-1"), "{}", msgs[0]);
    h.stop().await;
}

/// A dispatch in flight when the daemon died may already be in the seat's
/// hands: after the restart it is not pushed again (a runner would start
/// twice) but cancelled as reconcile needed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dispatch_in_flight_at_a_crash_is_never_pushed_twice() {
    let mut h = Harness::new().await;
    let inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    h.server.append(note(person("alice"), "evaluation"));
    let plan = batch_plan(&h, chrono::Duration::hours(1));
    h.wait_delivered_cursor("refund-v2", 2).await;
    h.stop().await;

    let r = h.server.append(batch_dispatch(&plan));
    {
        let store = senate_bridge::state::Store::open(&h.paths.state_db()).unwrap();
        assert!(
            store
                .ingest(&path("claude"), &r, true, None)
                .unwrap()
                .is_some()
        );
        let key = (path("claude"), r.committee.clone(), r.seq);
        let claimed = store
            .claim_inflight(std::slice::from_ref(&key), "s1", 1)
            .unwrap();
        assert_eq!(claimed, [key]);
    }
    h.server.append(granted(r.seq));
    h.start_with(gated(Duration::from_secs(30))).await;
    eventually("the dispatch is cancelled for reconciling", WAIT, || {
        let item = h.item(r.seq.0)?;
        (item.status == ItemStatus::Cancelled).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        inbox.messages().iter().all(|m| !m.contains("run case-1")),
        "{:?}",
        inbox.messages()
    );
    h.stop().await;
}

/// Where nothing judges, a dispatch is never pushed: no grant will come.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_dispatch_is_held_where_nothing_judges() {
    let mut h = Harness::new().await;
    h.server.state.inner.lock().unwrap().triaged = false;
    let inbox = joined(&mut h, gated(Duration::from_millis(200))).await;
    h.server.append(note(person("alice"), "evaluation"));
    let r = h
        .server
        .append(batch_dispatch(&senate_core::EventId::new()));
    eventually("the dispatch is cancelled", WAIT, || {
        let item = h.item(r.seq.0)?;
        (item.status == ItemStatus::Cancelled).then_some(())
    })
    .await;
    // An ordinary question after it still goes: nothing else is held.
    h.server
        .append(question(claude("bob"), claude("alice"), "用哪个 header？"));
    let msgs = inbox.wait_messages(1).await;
    assert!(msgs[0].contains("用哪个 header"), "{}", msgs[0]);
    assert!(!msgs.iter().any(|m| m.contains("run case-1")), "{msgs:?}");
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_batch_dispatch_is_never_pushed() {
    let mut h = Harness::new().await;
    let inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    h.server.append(note(person("alice"), "evaluation"));
    let r = h
        .server
        .append(batch_dispatch(&senate_core::EventId::new()));
    h.server.append(batch_verdict(
        r.seq,
        TriageVerdict::NeedsHuman,
        senate_core::RULE_BATCH_REFUSED,
    ));
    eventually("the dispatch is cancelled", WAIT, || {
        let item = h.item(r.seq.0)?;
        (item.status == ItemStatus::Cancelled).then_some(())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(inbox.messages().is_empty());
    h.stop().await;
}

/// A person's revocation cancels the plan's dispatches still waiting, so a
/// grant judged before it cannot release them afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revocation_cancels_waiting_dispatches() {
    let mut h = Harness::new().await;
    let inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    h.server.append(note(person("alice"), "evaluation"));
    let plan = senate_core::EventId::new();
    let r = h.server.append(batch_dispatch(&plan));
    h.server.append(
        NewEvent::new(committee(), Kind::Note, person("alice"), "revoke")
            .in_thread(Seq(1))
            .with_meta(
                meta::BATCH_PLAN_REVOKE,
                senate_core::BatchPlanRevocation {
                    plan_id: plan,
                    revoked_by: name("alice"),
                    reason: None,
                }
                .value(),
            ),
    );
    eventually("the dispatch is cancelled", WAIT, || {
        let item = h.item(r.seq.0)?;
        (item.status == ItemStatus::Cancelled).then_some(())
    })
    .await;
    h.server.append(batch_verdict(
        r.seq,
        TriageVerdict::Agent,
        senate_core::RULE_BATCH_PLAN,
    ));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(inbox.messages().is_empty(), "{:?}", inbox.messages());
    h.stop().await;
}

// ----- a person's grant and revocation through the daemon ---------------------

fn grant_request(id: &senate_core::EventId) -> senate_bridge::ipc::Request {
    senate_bridge::ipc::Request::BatchGrant {
        committee: committee(),
        thread: Seq(1),
        repo: "oops-rs/office".into(),
        base_sha: BATCH_SHA.into(),
        caller: path("copilot"),
        seat: path("claude"),
        batches: vec!["case-1".into(), "case-2".into()],
        actions: vec![senate_core::BatchAction::Test],
        expires_at: chrono::Utc::now() + chrono::Duration::hours(2),
        evaluation: Some("office#483".into()),
        note: None,
        id: id.clone(),
    }
}

async fn ipc_call<T: serde::de::DeserializeOwned>(
    h: &Harness,
    request: &senate_bridge::ipc::Request,
) -> Result<T, senate_bridge::ipc::ClientError> {
    senate_bridge::ipc::request(&h.socket(), request, WAIT, WAIT).await
}

/// The person's own grant and revocation, through the daemon: written as
/// alice, the plan's id its note's, each verifying as a person's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_person_grants_and_revokes_a_batch_plan_through_the_daemon() {
    let mut h = Harness::new().await;
    let _inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    h.server.append(note(person("alice"), "evaluation"));
    h.server.seat("claude", "alice");
    h.server.seat("copilot", "bob");
    let people = senate_core::People::new([name("alice"), name("bob"), name("pm")]);

    let id = senate_core::EventId::new();
    let posted: senate_bridge::ipc::Posted = ipc_call(&h, &grant_request(&id)).await.unwrap();
    let stored = h
        .server
        .events("refund-v2")
        .into_iter()
        .find(|e| e.seq == posted.seq)
        .unwrap();
    assert_eq!(stored.id, id);
    assert_eq!(stored.from, person("alice"));
    let plan = senate_core::BatchPlan::grant_of(&stored, &people).expect("a person's own plan");
    assert_eq!(plan.plan_id, id);
    assert_eq!(plan.authorized_by, name("alice"));
    assert_eq!(plan.execution_seat, path("claude"));
    assert_eq!(plan.allowed_batches, ["case-1", "case-2"]);

    // A plan that does not exist in the thread cannot be revoked.
    let unknown = senate_bridge::ipc::Request::BatchRevoke {
        committee: committee(),
        thread: Seq(1),
        plan: senate_core::EventId::new(),
        reason: None,
        id: senate_core::EventId::new(),
    };
    let senate_bridge::ipc::Request::BatchRevoke { plan: missing, .. } = &unknown else {
        unreachable!()
    };
    let err = ipc_call::<senate_bridge::ipc::Posted>(&h, &unknown)
        .await
        .unwrap_err();
    assert!(err.to_string().contains(&missing.to_string()), "{err}");

    let revoke = senate_bridge::ipc::Request::BatchRevoke {
        committee: committee(),
        thread: Seq(1),
        plan: id.clone(),
        reason: Some("done".into()),
        id: senate_core::EventId::new(),
    };
    let posted: senate_bridge::ipc::Posted = ipc_call(&h, &revoke).await.unwrap();
    let stored = h
        .server
        .events("refund-v2")
        .into_iter()
        .find(|e| e.seq == posted.seq)
        .unwrap();
    let r = senate_core::BatchPlanRevocation::verified(&stored, &people).expect("verified");
    assert_eq!((r.plan_id, r.revoked_by), (id, name("alice")));

    // A grant's shape is checked before anything is written: a short SHA.
    let mut short = grant_request(&senate_core::EventId::new());
    if let senate_bridge::ipc::Request::BatchGrant { base_sha, .. } = &mut short {
        *base_sha = "0a6e8a1".into();
    }
    let before = h.server.events("refund-v2").len();
    assert!(
        ipc_call::<senate_bridge::ipc::Posted>(&h, &short)
            .await
            .is_err()
    );
    assert_eq!(h.server.events("refund-v2").len(), before);
    h.stop().await;
}

/// `senate batch grant` / `revoke` from a process under the daemon (as a
/// hosted agent is) is refused: nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agents_process_cannot_grant_or_revoke_a_batch_plan() {
    let mut h = Harness::new().await;
    let _inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    h.server.append(note(person("alice"), "evaluation"));
    h.server.seat("claude", "alice");
    h.server.seat("copilot", "bob");
    let before = h.server.events("refund-v2").len();
    let plan = senate_core::EventId::new().to_string();
    for args in [
        vec![
            "batch",
            "grant",
            "--committee",
            "refund-v2",
            "--thread",
            "1",
            "--repo",
            "oops-rs/office",
            "--base-sha",
            BATCH_SHA,
            "--caller",
            "copilot",
            "--seat",
            "claude",
            "--batches",
            "case-1",
            "--actions",
            "test",
            "--expires-in",
            "1h",
        ],
        vec![
            "batch",
            "revoke",
            "--committee",
            "refund-v2",
            "--thread",
            "1",
            "--plan",
            &plan,
        ],
    ] {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_senate"));
        senate_bridge::testenv::isolate_async(&mut cmd, h.dir.path());
        let out = cmd
            .env("SENATE_HOME", h.paths.home())
            .args(&args)
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} was accepted: {stderr}");
        assert!(
            stderr.contains("process tree") && stderr.contains("senate batch"),
            "refused as an agent's process, with what to do instead: {stderr}"
        );
    }
    assert_eq!(
        h.server.events("refund-v2").len(),
        before,
        "nothing written"
    );
    h.stop().await;
}

/// The execution seat reports its run with a typed receipt the daemon fills
/// in from the dispatch; only a receipt advances the stage, and only the
/// dispatch's own execution seat makes one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_execution_seat_reports_its_run_with_a_receipt_for_exactly_its_dispatch() {
    use senate_bridge::ipc::{self, BatchReceiptInput, Posted, Request, SessionSelector};
    use senate_core::{BatchDelivery, BatchReceipt, BatchReceiptPhase, BatchStage};
    let mut h = Harness::new().await;
    let inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    h.server.append(note(person("alice"), "evaluation"));
    let plan = batch_plan(&h, chrono::Duration::hours(1));
    let r = h.server.append(batch_dispatch(&plan));
    h.server.append(granted(r.seq));
    inbox.wait_messages(1).await;
    let s1 = SessionSelector {
        session_id: Some("s1".into()),
        claude_pid: None,
    };
    let report = |phase, thread| Request::BatchReceipt {
        session: s1.clone(),
        thread,
        status: StatusPayload::new(StatusState::Processing),
        receipt: BatchReceiptInput {
            phase,
            run_id: "run-7".into(),
            evidence_ref: Some("out/case-1".into()),
        },
        id: None,
    };
    // Generic progress alone does not start it.
    let thread = |h: &Harness| -> Vec<senate_core::Event> {
        h.server
            .events("refund-v2")
            .into_iter()
            .filter(|e| e.thread == Some(r.seq))
            .collect()
    };
    let _: Posted = ipc::request(
        &h.socket(),
        &Request::Task {
            session: s1.clone(),
            thread: r.seq,
            status: StatusPayload::new(StatusState::Processing),
            id: None,
            committee: Some(committee()),
            agent: None,
            as_person: false,
        },
        WAIT,
        WAIT,
    )
    .await
    .unwrap();
    let replies = thread(&h);
    assert_eq!(
        senate_core::batch_stage(&r, &replies, BatchDelivery::Delivered),
        Some(BatchStage::ReconcileNeeded)
    );

    for (phase, stage) in [
        (BatchReceiptPhase::Started, BatchStage::Started),
        (BatchReceiptPhase::Completed, BatchStage::Completed),
    ] {
        let posted: Posted = ipc::request(&h.socket(), &report(phase, r.seq), WAIT, WAIT)
            .await
            .unwrap();
        let replies = thread(&h);
        let stored = replies.iter().find(|e| e.seq == posted.seq).unwrap();
        let receipt = BatchReceipt::verified(stored, &r).expect("verified");
        assert_eq!(receipt.dispatch_id, r.id);
        assert_eq!(receipt.plan_id, plan);
        assert_eq!(
            senate_core::batch_stage(&r, &replies, BatchDelivery::Delivered),
            Some(stage)
        );
    }
    // Not on a thread that is no dispatch addressed to this seat.
    let other = h
        .server
        .append(question(claude("bob"), claude("alice"), "header?"));
    let refused = ipc::request::<Posted>(
        &h.socket(),
        &report(BatchReceiptPhase::Started, other.seq),
        WAIT,
        WAIT,
    )
    .await;
    assert!(refused.is_err(), "{refused:?}");
    h.stop().await;
}

/// The person grants, lists, and revokes a SeatGrant through the daemon:
/// written as alice, `grant_id` is the note's id, verified by `SeatGrant::grant_of`
/// and `SeatGrantRevocation::verified`, and >90d expiry is rejected before posting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_person_grants_lists_and_revokes_a_seat_grant_through_the_daemon() {
    use senate_bridge::ipc::{Posted, Request};
    use senate_core::{SeatGrant, SeatGrantRevocation, SeatGrantStatus, SeatGrantsPage};

    let mut h = Harness::new().await;
    let _inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    h.server.seat("claude", "alice");
    h.server.seat("copilot", "bob");
    let people = senate_core::People::new([name("alice"), name("bob"), name("pm")]);

    let grant_id = senate_core::EventId::new();
    let grant_req = Request::SeatGrant {
        committee: committee(),
        target_seat: path("claude"),
        grantee: name("bob"),
        include_their_agents: true,
        expires_at: Some(chrono::Utc::now() + chrono::Duration::days(30)),
        note: Some("pair debugging".into()),
        id: grant_id.clone(),
    };
    let posted: Posted = ipc_call(&h, &grant_req).await.unwrap();
    let stored = h
        .server
        .events("refund-v2")
        .into_iter()
        .find(|e| e.seq == posted.seq)
        .unwrap();
    assert_eq!(stored.id, grant_id);
    assert_eq!(stored.from, person("alice"));
    assert_eq!(stored.thread, None);
    let parsed = SeatGrant::grant_of(&stored, &people).expect("verified seat grant");
    assert_eq!(parsed.target_seat, path("claude"));
    assert_eq!(parsed.granted_by, name("alice"));
    assert_eq!(parsed.grantee, name("bob"));
    assert!(parsed.include_their_agents);

    // Listing shows the active grant.
    let page: SeatGrantsPage = ipc_call(
        &h,
        &Request::SeatGrants {
            committee: committee(),
        },
    )
    .await
    .unwrap();
    assert_eq!(page.grants.len(), 1);
    assert_eq!(page.grants[0].grant_id, grant_id);
    assert_eq!(
        page.grants[0].status(chrono::Utc::now()),
        SeatGrantStatus::Active
    );

    // Revoking an unknown grant_id is rejected before writing.
    let missing = senate_core::EventId::new();
    let err = ipc_call::<Posted>(
        &h,
        &Request::SeatGrantRevoke {
            committee: committee(),
            grant_id: missing.clone(),
            reason: None,
            id: senate_core::EventId::new(),
        },
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains(&missing.to_string()), "{err}");

    // Revoking the real grant succeeds and verifies.
    let rev_posted: Posted = ipc_call(
        &h,
        &Request::SeatGrantRevoke {
            committee: committee(),
            grant_id: grant_id.clone(),
            reason: Some("done".into()),
            id: senate_core::EventId::new(),
        },
    )
    .await
    .unwrap();
    let rev_ev = h
        .server
        .events("refund-v2")
        .into_iter()
        .find(|e| e.seq == rev_posted.seq)
        .unwrap();
    let verified = SeatGrantRevocation::verified(&rev_ev, &people).expect("verified revocation");
    assert_eq!(verified.grant_id, grant_id);
    assert_eq!(verified.revoked_by, name("alice"));

    let page_after: SeatGrantsPage = ipc_call(
        &h,
        &Request::SeatGrants {
            committee: committee(),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        page_after.grants[0].status(chrono::Utc::now()),
        SeatGrantStatus::Revoked
    );

    // >90d expiry is rejected before writing.
    let before = h.server.events("refund-v2").len();
    let too_long = Request::SeatGrant {
        committee: committee(),
        target_seat: path("claude"),
        grantee: name("bob"),
        include_their_agents: false,
        expires_at: Some(chrono::Utc::now() + chrono::Duration::days(91)),
        note: None,
        id: senate_core::EventId::new(),
    };
    assert!(ipc_call::<Posted>(&h, &too_long).await.is_err());
    assert_eq!(h.server.events("refund-v2").len(), before);
    h.stop().await;
}

/// `senate seat grant` / `revoke` from an agent's process tree is refused with
/// `NOT_A_PERSON`: nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agents_process_cannot_grant_or_revoke_a_seat_grant() {
    let mut h = Harness::new().await;
    let _inbox = joined(&mut h, gated(Duration::from_secs(30))).await;
    h.server.seat("claude", "alice");
    h.server.seat("copilot", "bob");
    let before = h.server.events("refund-v2").len();
    let gid = senate_core::EventId::new().to_string();
    for args in [
        vec!["seat", "grant", "refund-v2", "claude", "--to", "bob"],
        vec!["seat", "revoke", "refund-v2", &gid],
    ] {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_senate"));
        senate_bridge::testenv::isolate_async(&mut cmd, h.dir.path());
        let out = cmd
            .env("SENATE_HOME", h.paths.home())
            .args(&args)
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} was accepted: {stderr}");
        assert_eq!(
            out.status.code(),
            Some(5),
            "expected Refused (NOT_A_PERSON) exit code 5 for {args:?}: {stderr}"
        );
        assert!(
            stderr.contains("process tree") && stderr.contains("senate seat"),
            "refused as an agent's process, with what to do instead: {stderr}"
        );
    }
    assert_eq!(
        h.server.events("refund-v2").len(),
        before,
        "nothing written"
    );
    h.stop().await;
}
