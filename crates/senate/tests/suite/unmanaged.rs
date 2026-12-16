//! Sessions Senate does not host. The runtime hooks are installed for the
//! whole machine, so they fire in every `claude`, `codex` and `agy` session:
//! by default the daemon answers such a hook with nothing and records
//! nothing, until the session asks to `join`. `[hooks]
//! auto_register_unmanaged` registers every one, as before.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::path::Path;
use std::time::Duration;

use common::*;
use senate_bridge::hook::{self, HookEnv, HookKind, HookTimeouts};
use senate_bridge::ipc::{
    self, HookReply, HookReport, JoinReply, Request, SessionSelector, StatusReply, codes,
};
use senate_bridge::session::Runtime;
use senate_core::CommitteeId;
use serde_json::{Value, json};

const AGY_CONVERSATION: &str = "3f2b8c1e-6d4a-4e7b-9c0d-1a2b3c4d5e6f";

/// A daemon as installed: no `[hooks]` in its configuration.
async fn installed() -> Harness {
    let mut h = Harness::new().await;
    h.config.hooks = Default::default();
    h.start().await;
    h
}

/// The hook executable's own path (`senate hook <event>`), as the runtime
/// runs it: what it prints, if anything.
async fn native(
    h: &Harness,
    kind: HookKind,
    runtime: Runtime,
    session_id: &str,
    cwd: &Path,
    env: &HookEnv,
) -> Option<Value> {
    let stdin = if runtime == Runtime::Agy {
        json!({"conversationId": session_id, "cwd": cwd})
    } else {
        json!({
            "session_id": session_id,
            "cwd": cwd,
            "hook_event_name": kind.event_name(),
            "source": "startup",
        })
    };
    hook::run_as(
        kind,
        &h.socket(),
        &stdin.to_string(),
        env,
        Some(runtime),
        HookTimeouts::default(),
    )
    .await
    .map(|line| serde_json::from_str(&line).unwrap())
}

fn selector(session_id: &str) -> SessionSelector {
    SessionSelector {
        session_id: Some(session_id.into()),
        claude_pid: None,
    }
}

async fn join(
    h: &Harness,
    session: SessionSelector,
    to: &str,
) -> Result<JoinReply, ipc::ClientError> {
    ipc::request(
        &h.socket(),
        &Request::Join {
            session,
            committee: CommitteeId::new(to).unwrap(),
        },
        Duration::from_secs(1),
        WAIT,
    )
    .await
}

async fn status(h: &Harness) -> StatusReply {
    ipc::request(&h.socket(), &Request::Status, WAIT, WAIT)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_senate_does_not_host_is_ignored_by_default() {
    let mut h = installed().await;
    // The worktree is bound: that alone seats nobody.
    let wd = h.workdir("w1", Some("refund-v2"));
    let inbox = h.inbox("s1");
    let claude = h.env_for("s1", Some(&inbox.path));
    let none = HookEnv::default();
    let sessions = [
        (Runtime::Claude, "s1", &claude),
        (Runtime::Codex, "thread-1", &none),
        (Runtime::Agy, AGY_CONVERSATION, &none),
    ];
    for (runtime, id, env) in sessions {
        for kind in [
            HookKind::SessionStart,
            HookKind::UserPromptSubmit,
            HookKind::Stop,
            HookKind::SessionEnd,
        ] {
            assert_eq!(
                native(&h, kind, runtime, id, &wd, env).await,
                None,
                "{runtime:?} {kind:?} printed something"
            );
        }
    }
    // The older fixed-seat hook request is no different.
    assert_eq!(
        h.hook(HookKind::SessionStart, "s2", &wd, Some(&inbox))
            .await,
        None
    );
    // The daemon answered, with nothing: not an error the hook swallowed.
    let report: HookReport = serde_json::from_value(json!({
        "event": "session_start", "runtime": "claude", "session_id": "s3", "cwd": wd,
        "committee_file": "refund-v2\n",
    }))
    .unwrap();
    let reply: Option<HookReply> =
        ipc::request(&h.socket(), &Request::SessionHook(report), WAIT, WAIT)
            .await
            .unwrap();
    assert_eq!(reply, None);

    // Long enough for a seat to open its stream, had one been taken.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(h.store().all_sessions().unwrap().is_empty());
    let status = status(&h).await;
    assert!(status.sessions.is_empty(), "{:?}", status.sessions);
    assert!(status.committees.is_empty(), "{:?}", status.committees);
    assert!(h.server.stream_opens().is_empty());
    assert!(h.server.heartbeats().is_empty());
    assert!(inbox.connections().is_empty());
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn join_registers_an_unmanaged_session_and_its_hooks_work_from_then_on() {
    let mut h = installed().await;
    // Nothing binds the worktree: the join is what seats the session.
    let wd = h.workdir("w1", None);
    let inbox = h.inbox("s1");
    let env = h.env_for("s1", Some(&inbox.path));
    for kind in [HookKind::SessionStart, HookKind::UserPromptSubmit] {
        assert_eq!(
            native(&h, kind, Runtime::Claude, "s1", &wd, &env).await,
            None
        );
    }
    assert!(h.store().session("s1").unwrap().is_none());

    // What `mcp__senate__join` sends for the session.
    let joined = join(&h, selector("s1"), "refund-v2").await.unwrap();
    assert_eq!(joined.session_id, "s1");
    assert_eq!(joined.agent, path("claude-s1"));
    assert_eq!(joined.committee, committee());
    let session = h.store().session("s1").unwrap().unwrap();
    assert!(session.is_live());
    assert_eq!(session.runtime, Runtime::Claude);
    assert_eq!(session.joined_committee, Some(committee()));
    assert_eq!(session.cwd, wd);
    // Registered as its last hook described it, inbox included: a message
    // reaches it without waiting for another hook.
    assert_eq!(session.socket.as_deref(), Some(inbox.path.as_path()));
    h.wait_stream_of("refund-v2", "claude-s1").await;
    h.server.append(question(
        person("bob"),
        senator("claude-s1"),
        "are you there?",
    ));
    let pushed = inbox.wait_messages(1).await;
    assert!(pushed[0].contains("are you there?"), "{pushed:?}");

    // Its hooks are served like any registered session's.
    let start = native(&h, HookKind::SessionStart, Runtime::Claude, "s1", &wd, &env)
        .await
        .expect("a joined session gets its orientation");
    assert!(
        context(&start).contains("joined to the committee `refund-v2`")
            && context(&start).contains("[senator::claude-s1]"),
        "{start}"
    );
    let status = status(&h).await;
    assert_eq!(status.sessions.len(), 1);
    assert_eq!(status.sessions[0].session_id, "s1");

    // Another session of the same terminal user stays out.
    assert_eq!(
        native(
            &h,
            HookKind::SessionStart,
            Runtime::Claude,
            "s2",
            &wd,
            &h.env_for("s2", None)
        )
        .await,
        None
    );
    assert!(h.store().session("s2").unwrap().is_none());
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn join_finds_the_session_by_its_claude_pid_or_its_codex_thread() {
    let mut h = installed().await;
    let wd = h.workdir("w1", None);
    // A Claude MCP server that knows only the pid of the Claude above it.
    let env = h.env_for("by-pid", None);
    native(
        &h,
        HookKind::SessionStart,
        Runtime::Claude,
        "by-pid",
        &wd,
        &env,
    )
    .await;
    let by_pid = SessionSelector {
        session_id: None,
        claude_pid: env.claude_pid,
    };
    let joined = join(&h, by_pid, "refund-v2").await.unwrap();
    assert_eq!(joined.session_id, "by-pid");
    assert_eq!(joined.agent, path("claude-by-pid"));

    // A Codex tool call names its thread.
    let none = HookEnv::default();
    native(
        &h,
        HookKind::UserPromptSubmit,
        Runtime::Codex,
        "thread-9",
        &wd,
        &none,
    )
    .await;
    assert!(h.store().session("thread-9").unwrap().is_none());
    let joined = join(&h, selector("thread-9"), "other").await.unwrap();
    assert_eq!(joined.agent, path("codex-thread-9"));
    let session = h.store().session("thread-9").unwrap().unwrap();
    assert_eq!(session.runtime, Runtime::Codex);
    assert_eq!(
        session.joined_committee,
        Some(CommitteeId::new("other").unwrap())
    );
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn join_from_a_session_the_daemon_never_heard_says_what_to_do() {
    let mut h = installed().await;
    let wd = h.workdir("w1", None);
    let refused = |error: ipc::ClientError| match error {
        ipc::ClientError::Remote(error) => {
            assert_eq!(error.code, codes::NO_SESSION, "{error}");
            assert!(
                error.message.contains("join(committee)")
                    && error.message.contains("senate setup install --yes")
                    && error.message.contains("send any prompt in this session"),
                "{error}"
            );
        }
        other => panic!("{other}"),
    };
    refused(
        join(&h, selector("unheard"), "refund-v2")
            .await
            .unwrap_err(),
    );

    // A session that ended is forgotten with it.
    let env = h.env_for("gone", None);
    native(
        &h,
        HookKind::SessionStart,
        Runtime::Claude,
        "gone",
        &wd,
        &env,
    )
    .await;
    native(&h, HookKind::SessionEnd, Runtime::Claude, "gone", &wd, &env).await;
    refused(join(&h, selector("gone"), "refund-v2").await.unwrap_err());
    assert!(h.store().all_sessions().unwrap().is_empty());
    h.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_register_unmanaged_registers_every_hooked_session() {
    let mut h = Harness::new().await;
    h.config.hooks.auto_register_unmanaged = true;
    h.start().await;
    let wd = h.workdir("w1", Some("refund-v2"));
    let env = h.env_for("s1", None);
    let start = native(&h, HookKind::SessionStart, Runtime::Claude, "s1", &wd, &env)
        .await
        .expect("an unmanaged session in a bound worktree gets its orientation");
    assert!(
        context(&start).contains("joined to the committee `refund-v2`")
            && context(&start).contains("[senator::claude-s1]"),
        "{start}"
    );
    let session = h.store().session("s1").unwrap().unwrap();
    assert!(session.is_live());
    assert_eq!(session.committee(), Some(&committee()));
    assert_eq!(session.joined_committee, None);
    h.wait_stream_of("refund-v2", "claude-s1").await;

    let none = HookEnv::default();
    native(
        &h,
        HookKind::SessionStart,
        Runtime::Codex,
        "thread-1",
        &wd,
        &none,
    )
    .await;
    assert!(h.store().session("thread-1").unwrap().is_some());
    h.stop().await;
}

/// Registering on demand is still registering: what a hook is refused for,
/// the join is refused for, and nothing is recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_join_is_held_to_what_a_hook_registration_is() {
    let mut h = installed().await;
    let wd = h.workdir("w1", None);
    // The session pins a person's name as its senator.
    let mut env = h.env_for("pinned", None);
    env.agent = Some("alice".into());
    native(
        &h,
        HookKind::SessionStart,
        Runtime::Claude,
        "pinned",
        &wd,
        &env,
    )
    .await;
    // Asked twice: the refusal does not use up what the daemon heard.
    for _ in 0..2 {
        let error = join(&h, selector("pinned"), "refund-v2")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("a person's senator name"), "{error}");
        assert!(h.store().all_sessions().unwrap().is_empty());
    }
    // Its next hook no longer pins the name, and the join goes through.
    env.agent = None;
    native(
        &h,
        HookKind::UserPromptSubmit,
        Runtime::Claude,
        "pinned",
        &wd,
        &env,
    )
    .await;
    let joined = join(&h, selector("pinned"), "refund-v2").await.unwrap();
    assert_eq!(joined.agent, path("claude-pinned"));
    h.stop().await;
}
