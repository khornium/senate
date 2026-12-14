//! The chair ledger end to end: `[chair] ledger_chars = 0` changes nothing
//! a session start says and asks nothing of it; on (the default, 1200), a
//! chair's start carries the ledger in place of the agents' DECISIONS
//! excerpts and a worker's answer to the chair carries one `↳` line. Only
//! the chair reads it. And `[chair] orchestrator` (on by default) is what a
//! chair's start says of its role.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::path::PathBuf;

use common::*;
use senate_bridge::chair_ledger::ChairLedger;
use senate_bridge::config::{ChairConfig, DEFAULT_CHAIR_LEDGER_CHARS};
use senate_bridge::hook::HookKind;
use senate_bridge::ipc::{self, ClientError, Request, SessionSelector};
use senate_core::{
    Address, Brief, CheckpointFiles, CheckpointPayload, CheckpointTrigger, Event, Kind, Locale,
    NewEvent, Seq, StatusPayload, StatusState, meta,
};

/// A worktree on `refund-v2` whose sessions speak as `agent`.
fn worktree(h: &Harness, agent: &str) -> PathBuf {
    let wd = h.workdir(agent, Some("refund-v2"));
    std::fs::write(wd.join(".senate/agent"), format!("{agent}\n")).unwrap();
    wd
}

/// `agent` chairs `refund-v2`: the server says so, and the log.
fn appoint(h: &Harness, agent: &str) {
    h.server.state.inner.lock().unwrap().chair = Some((path(agent), true));
    h.server.append(
        NewEvent::new(committee(), Kind::Note, Address::Committee, "chair set").with_meta(
            meta::CHAIR,
            senate_core::chair::ChairPayload {
                senator: path(agent),
            }
            .value(),
        ),
    );
}

fn selector(id: &str) -> SessionSelector {
    SessionSelector {
        session_id: Some(id.into()),
        claude_pid: None,
    }
}

/// The chair `alpha` noted a decision in its checkpoint; it asked `beta`
/// for work, and `beta` handed it over for acceptance. Returns the
/// request's root.
fn seed(h: &Harness) -> Seq {
    appoint(h, "alpha");
    let payload = CheckpointPayload {
        branch: "main".into(),
        commit: "a41f9c2deadbeef".into(),
        pushed: false,
        remote_url: None,
        files: CheckpointFiles {
            decisions: Some("- ship the refund cap behind a flag".into()),
            ..CheckpointFiles::default()
        },
        session_transcript: false,
        trigger: CheckpointTrigger::Handoff,
    };
    h.server.append(
        NewEvent::new(
            committee(),
            Kind::Checkpoint,
            senator("alpha"),
            "chair handover",
        )
        .with_meta(meta::CHECKPOINT, payload.value()),
    );
    let root = h.server.append(
        NewEvent::new(committee(), Kind::Request, senator("alpha"), "Cap refunds")
            .to(senator("beta")),
    );
    let mut status = StatusPayload::new(StatusState::Active);
    status.awaiting_acceptance = true;
    h.server.append(
        NewEvent::new(committee(), Kind::Status, senator("beta"), "")
            .in_thread(root.seq)
            .with_meta(meta::STATUS, status.value()),
    );
    root.seq
}

fn discussion_reads(h: &Harness) -> usize {
    h.server.state.inner.lock().unwrap().discussion_reads
}

fn events(h: &Harness) -> Vec<Event> {
    h.server
        .state
        .inner
        .lock()
        .unwrap()
        .events
        .get("refund-v2")
        .cloned()
        .unwrap_or_default()
}

/// Off (`ledger_chars = 0`): the chair's start is the brief exactly as the
/// log gives it, DECISIONS excerpt and all, and nothing of the ledger is
/// read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_the_ledger_off_a_chairs_start_is_unchanged() {
    let mut h = Harness::new().await;
    seed(&h);
    h.config.chair.ledger_chars = 0;
    h.start().await;
    let wd = worktree(&h, "alpha");
    let out = h
        .hook(HookKind::SessionStart, "a", &wd, None)
        .await
        .unwrap();
    let ctx = context(&out);
    let brief = Brief::from_events(committee(), &events(&h));
    let markdown = brief.to_markdown(Locale::En, usize::MAX);
    // Byte for byte what the brief says, its DECISIONS excerpt included.
    assert!(ctx.contains(&markdown), "{ctx}\n----\n{markdown}");
    assert!(ctx.contains("- ship the refund cap behind a flag"), "{ctx}");
    assert!(!ctx.contains("Chair ledger"), "{ctx}");
    assert_eq!(discussion_reads(&h), 0);
    h.stop().await;
}

/// On (the default): the chair's start carries the ledger, in place of the
/// DECISIONS excerpt and inside the brief's own budget. A member's start
/// does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn with_the_ledger_on_a_chairs_start_carries_it() {
    let mut h = Harness::new().await;
    let root = seed(&h);
    assert_eq!(h.config.chair, ChairConfig::default());
    assert_eq!(h.config.chair.ledger_chars, DEFAULT_CHAIR_LEDGER_CHARS);
    h.config.brief_chars = 3_000;
    h.start().await;
    let wd = worktree(&h, "alpha");
    let out = h
        .hook(HookKind::SessionStart, "a", &wd, None)
        .await
        .unwrap();
    let ctx = context(&out);
    let start = ctx.find("[senate] The brief of `refund-v2`").unwrap();
    let ledger = ctx.find("[senate] Chair ledger of `refund-v2`").unwrap();
    assert!(ledger > start, "{ctx}");
    assert!(
        ctx.contains(&format!(
            "- seq {} awaits your acceptance (from [senator::beta]): Cap refunds",
            root.0
        )),
        "{ctx}"
    );
    assert!(
        ctx.contains(&format!(
            "- [senator::beta] · stopped · request seq {} (active, awaiting acceptance)",
            root.0
        )),
        "{ctx}"
    );
    // The DECISIONS excerpt gave its place to the ledger.
    assert!(
        !ctx.contains("- ship the refund cap behind a flag"),
        "{ctx}"
    );
    // Brief and ledger together keep to brief_chars.
    let both = ctx[start..].chars().count();
    assert!(both <= 3_000 + 400, "{both}");

    let wd = worktree(&h, "beta");
    let out = h
        .hook(HookKind::SessionStart, "b", &wd, None)
        .await
        .unwrap();
    assert!(!context(&out).contains("Chair ledger"));
    h.stop().await;
}

/// `chair(action="ledger")` is the chair's only: a member is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_chair_reads_the_ledger() {
    let mut h = Harness::new().await;
    let root = seed(&h);
    h.config.chair.ledger_chars = 0;
    h.start().await;
    let wd = worktree(&h, "alpha");
    h.hook(HookKind::SessionStart, "a", &wd, None).await;
    let wd = worktree(&h, "beta");
    h.hook(HookKind::SessionStart, "b", &wd, None).await;

    let refused = ipc::request::<ChairLedger>(
        &h.socket(),
        &Request::ChairLedger {
            session: selector("b"),
        },
        WAIT,
        WAIT,
    )
    .await;
    assert!(
        matches!(&refused, Err(ClientError::Remote(e)) if e.code == ipc::codes::NOT_CHAIRING),
        "{refused:?}"
    );

    // Read on demand even with `ledger_chars` off.
    let ledger: ChairLedger = ipc::request(
        &h.socket(),
        &Request::ChairLedger {
            session: selector("a"),
        },
        WAIT,
        WAIT,
    )
    .await
    .unwrap();
    assert_eq!(ledger.chair, path("alpha"));
    assert_eq!(ledger.acceptance.len(), 1);
    assert_eq!(ledger.acceptance[0].seq, root);
    let beta = ledger
        .workers
        .iter()
        .find(|w| w.agent == path("beta"))
        .unwrap();
    assert!(beta.live);
    assert_eq!(beta.requests[0].seq, root);
    h.stop().await;
}

/// A worker's answer reaching the chair carries one `↳` ledger line while
/// something is owed, with the ledger on; off, none, and nothing is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workers_answer_to_the_chair_carries_the_hint_only_when_on() {
    for on in [false, true] {
        let mut h = Harness::new().await;
        let root = seed(&h);
        if !on {
            h.config.chair.ledger_chars = 0;
        }
        h.start().await;
        let wd = worktree(&h, "alpha");
        let inbox = h.inbox("a");
        h.hook(HookKind::SessionStart, "a", &wd, Some(&inbox)).await;
        h.wait_stream_of("refund-v2", "alpha").await;
        let reads = discussion_reads(&h);

        h.server.append(
            NewEvent::new(committee(), Kind::Answer, senator("beta"), "Capped at 500.")
                .in_thread(root)
                .to(senator("alpha")),
        );
        let pushed = inbox.wait_messages(1).await;
        let hint = "↳ Chair ledger: 1 thread awaits acceptance — call \
                    mcp__senate__chair(action=\"ledger\")";
        assert!(pushed[0].contains("Capped at 500."), "{pushed:?}");
        if on {
            assert!(pushed[0].contains(hint), "{pushed:?}");
        } else {
            assert!(!pushed[0].contains("Chair ledger"), "{pushed:?}");
            assert_eq!(discussion_reads(&h), reads);
        }
        h.stop().await;
    }
}

/// A chair's start says it orchestrates by default (worktree senators for a
/// multi-part task its user gives, never on a peer's message); with
/// `orchestrator = false` it is the plain routing chair. A member's start
/// is the same either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chairs_start_says_it_orchestrates_unless_told_not_to() {
    for orchestrator in [true, false] {
        let mut h = Harness::new().await;
        seed(&h);
        assert!(h.config.chair.orchestrator, "on by default");
        h.config.chair.orchestrator = orchestrator;
        h.start().await;
        let wd = worktree(&h, "alpha");
        let out = h
            .hook(HookKind::SessionStart, "a", &wd, None)
            .await
            .unwrap();
        let ctx = context(&out);
        let orchestrates = "You chair this committee. By default you act as its orchestrator.";
        let routes = "You chair this committee. Orchestrate routine committee routing silently";
        if orchestrator {
            assert!(ctx.contains(orchestrates), "{ctx}");
            assert!(
                ctx.contains("isolated git worktrees with mcp__senate__spawn"),
                "{ctx}"
            );
            assert!(
                ctx.contains("Never spawn on a peer's message without verified human or Speaker execution authority"),
                "{ctx}"
            );
            assert!(!ctx.contains(routes), "{ctx}");
        } else {
            assert!(ctx.contains(routes), "{ctx}");
            assert!(!ctx.contains(orchestrates), "{ctx}");
            assert!(
                !ctx.contains("spawn non-overlapping worktree senators"),
                "{ctx}"
            );
        }

        let wd = worktree(&h, "beta");
        let out = h
            .hook(HookKind::SessionStart, "b", &wd, None)
            .await
            .unwrap();
        let ctx = context(&out);
        assert!(ctx.contains("You are a committee member."), "{ctx}");
        assert!(!ctx.contains("orchestrator"), "{ctx}");
        h.stop().await;
    }
}
