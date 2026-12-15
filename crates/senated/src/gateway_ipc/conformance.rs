//! Conformance of the chat gateway protocol (docs/chat-gateway-ipc.md): a
//! fake adapter on the real socket, served the way `senated` serves it, and
//! every `ChatSurface` method driven through the surface the Speaker gets.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use senate_core::{
    AnnouncementSection, Card, ChatSurface, CreatedGroup, Link, Locale, NewGroup, PostTarget,
    StatusState, Step, SurfaceError,
};
#[cfg(windows)]
use senate_machine::local::Stream as UnixStream;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::bind::InboundHandler;
use super::transport::{self, RemoteSurface};
use crate::{Assembly, ChatGateway, SenatedConfig};

const TOKEN: &str = "conformance-token";
const EVERY_OP: [&str; 17] = [
    "post",
    "post_direct",
    "post_mentioning",
    "post_bot_mention",
    "post_card",
    "update_card",
    "pin",
    "create_group",
    "invite",
    "rename_group",
    "set_announcement",
    "adopt_group",
    "release_group",
    "group_members",
    "start_reply_progress",
    "update_reply_progress",
    "finish_reply_progress",
];

/// Every call the adapter received, as `(op, args)`.
type Calls = Arc<Mutex<Vec<(String, Value)>>>;

/// A platform adapter written from the protocol document alone. It keeps
/// its own idempotency table keyed by `operation_id`.
async fn fake_adapter(path: &Path, capabilities: &[&str], calls: Calls) {
    let stream = loop {
        match UnixStream::connect(path).await {
            Ok(stream) => break stream,
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    };
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let hello = json!({"type":"hello","version":1,"platform":"chat","token":TOKEN,"capabilities":capabilities});
    write
        .write_all(format!("{hello}\n").as_bytes())
        .await
        .unwrap();
    let ready: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(ready, json!({"type":"ready","version":1}));

    let mut done: HashMap<String, Value> = HashMap::new();
    let mut serial = 0;
    while let Ok(Some(line)) = lines.next_line().await {
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["type"], "call");
        let op = frame["op"].as_str().unwrap().to_owned();
        let args = frame["args"].clone();
        calls.lock().unwrap().push((op.clone(), args.clone()));
        let key = args["operation_id"].as_str().map(str::to_owned);
        let value = match key.as_ref().and_then(|key| done.get(key)) {
            // A replayed operation: the original outcome, marked as such.
            Some(first) => {
                let mut first = first.clone();
                if first.get("duplicate").is_some() {
                    first["duplicate"] = json!(true);
                }
                first
            }
            None => {
                serial += 1;
                let value = match op.as_str() {
                    "post" | "post_mentioning" | "post_bot_mention" | "post_card"
                    | "post_direct" => json!({
                        "message_ref": format!("m-{serial}"),
                        "thread_ref": null,
                        "duplicate": false,
                    }),
                    "create_group" => json!({
                        "group_id": format!("g-{serial}"),
                        "not_added": args["group"]["invite"].as_array().unwrap()
                            .iter().filter(|u| *u == "u-stranger").collect::<Vec<_>>(),
                    }),
                    "adopt_group" => json!({"group_id":"g-bound","already_granted":false}),
                    "release_group" => json!(true),
                    "group_members" => json!(["u-alice", "u-bob"]),
                    "rename_group" if args["name"] == "" => {
                        let error = json!({"kind":"rejected","detail":"empty name"});
                        let reply = json!({"type":"result","id":frame["id"],"error":error});
                        write
                            .write_all(format!("{reply}\n").as_bytes())
                            .await
                            .unwrap();
                        continue;
                    }
                    _ => Value::Null,
                };
                if let Some(key) = key {
                    done.insert(key, value.clone());
                }
                value
            }
        };
        let reply = json!({"type":"result","id":frame["id"],"value":value});
        write
            .write_all(format!("{reply}\n").as_bytes())
            .await
            .unwrap();
    }
}

struct Served {
    surface: Arc<dyn ChatSurface>,
    calls: Calls,
    shutdown: CancellationToken,
    server: tokio::task::JoinHandle<Result<()>>,
    _dir: tempfile::TempDir,
}

/// `senated`'s side as `Assembly` wires it for a `[chat_gateway]`: the
/// remote surface inside a `ChatGateway`, served on a Unix socket.
async fn serve(capabilities: &'static [&'static str]) -> Served {
    let dir = tempfile::tempdir().unwrap();
    let config = SenatedConfig::from_toml_str(&format!(
        "listen = \"127.0.0.1:0\"\ndatabase_url = 'sqlite:{}'\n",
        dir.path().join("log.db").display(),
    ))
    .unwrap();
    let store = senate_log::connect(&config.server.database_url)
        .await
        .unwrap();
    let daemon = Assembly::new(config)
        .store(store.clone())
        .start()
        .await
        .unwrap();
    let remote = RemoteSurface::new("chat".into());
    let gateway = ChatGateway::new(remote.clone());
    let surface = gateway.mount().unwrap().surface;
    let handler = Arc::new(InboundHandler::new(
        gateway,
        daemon.hub(),
        store,
        "chat".into(),
        surface.clone(),
        Locale::En,
        false,
    ));
    let path = dir.path().join("gateway.sock");
    let shutdown = CancellationToken::new();
    let server = {
        let (path, shutdown) = (path.clone(), shutdown.clone());
        tokio::spawn(async move {
            let _daemon = daemon;
            transport::serve(&path, TOKEN, remote, handler, shutdown).await
        })
    };
    let calls = Calls::default();
    tokio::spawn({
        let calls = calls.clone();
        async move { fake_adapter(&path, capabilities, calls).await }
    });
    // Wait for the adapter's hello to attach the surface.
    timeout(Duration::from_secs(5), async {
        while matches!(
            surface.release_group("probe").await,
            Err(SurfaceError::Unavailable(_))
        ) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the adapter attaches");
    calls.lock().unwrap().clear();
    Served {
        surface,
        calls,
        shutdown,
        server,
        _dir: dir,
    }
}

impl Served {
    fn last(&self) -> (String, Value) {
        self.calls.lock().unwrap().last().cloned().unwrap()
    }

    async fn stop(self) {
        self.shutdown.cancel();
        self.server.await.unwrap().unwrap();
    }
}

fn card() -> Card {
    Card {
        title: "Refund retries".into(),
        state: StatusState::Processing,
        markdown: "asked by **alice**".into(),
        steps: vec![Step {
            id: "read".into(),
            label: "read the log".into(),
            done: true,
        }],
        links: vec![Link {
            label: "branch".into(),
            url: "https://example.test/b".into(),
        }],
    }
}

#[tokio::test]
async fn an_adapter_with_every_op_serves_every_surface_method() {
    let served = serve(&EVERY_OP).await;
    let surface = &served.surface;
    let root = PostTarget::NewRoot {
        group_id: "g-agents".into(),
    };
    let reply = PostTarget::Reply {
        message_ref: "m-ask".into(),
        in_thread: true,
    };

    let posted = surface
        .post(root.clone(), "hello", "op-post")
        .await
        .unwrap();
    assert!(!posted.duplicate);
    assert_eq!(
        served.last(),
        (
            "post".into(),
            json!({"target":{"kind":"new_root","group_id":"g-agents"},"markdown":"hello","operation_id":"op-post"})
        )
    );

    // A private post: through the surface the Speaker gets, idempotent on
    // its operation id like any post.
    let direct = surface
        .post_direct("u-alice", "only you", "op-direct")
        .await
        .unwrap();
    assert!(!direct.duplicate);
    assert_eq!(
        served.last(),
        (
            "post_direct".into(),
            json!({"user":"u-alice","markdown":"only you","operation_id":"op-direct"})
        )
    );
    let replayed = surface
        .post_direct("u-alice", "only you", "op-direct")
        .await
        .unwrap();
    assert!(replayed.duplicate);
    assert_eq!(replayed.message_ref, direct.message_ref);

    let mentioned = surface
        .post_mentioning(reply.clone(), "your turn", "u-alice", "op-mention")
        .await
        .unwrap();
    assert!(mentioned.message_ref.starts_with("m-"));
    assert_eq!(
        served.last(),
        (
            "post_mentioning".into(),
            json!({"target":{"kind":"reply","message_ref":"m-ask","in_thread":true},"markdown":"your turn","user":"u-alice","operation_id":"op-mention"})
        )
    );

    // A sub-question to an external bot: its own op, so the adapter sends a
    // fresh message and leaves the reply progress on `m-ask` open.
    let asked = surface
        .post_bot_mention(reply.clone(), "stock?", "ou_bot", "op-bot")
        .await
        .unwrap();
    assert!(asked.message_ref.starts_with("m-"));
    assert_eq!(
        served.last(),
        (
            "post_bot_mention".into(),
            json!({"target":{"kind":"reply","message_ref":"m-ask","in_thread":true},"markdown":"stock?","user":"ou_bot","operation_id":"op-bot"})
        )
    );

    let wire_card = json!({
        "title":"Refund retries","state":"processing","markdown":"asked by **alice**",
        "steps":[{"id":"read","label":"read the log","done":true}],
        "links":[{"label":"branch","url":"https://example.test/b"}],
    });
    let carded = surface
        .post_card(root.clone(), &card(), "op-card")
        .await
        .unwrap();
    assert_eq!(
        served.last(),
        (
            "post_card".into(),
            json!({"target":{"kind":"new_root","group_id":"g-agents"},"card":wire_card,"operation_id":"op-card"})
        )
    );

    let mut done = card();
    done.state = StatusState::Archived;
    surface
        .update_card(&carded.message_ref, &done, "op-update")
        .await
        .unwrap();
    let (op, args) = served.last();
    assert_eq!(op, "update_card");
    assert_eq!(args["message_ref"], json!(carded.message_ref));
    assert_eq!(args["card"]["state"], "archived");
    assert_eq!(args["operation_id"], "op-update");

    surface.pin(&carded.message_ref, "op-pin").await.unwrap();
    assert_eq!(
        served.last(),
        (
            "pin".into(),
            json!({"message_ref":carded.message_ref,"operation_id":"op-pin"})
        )
    );

    let group = NewGroup {
        name: "refund · agents".into(),
        invite: vec!["u-alice".into(), "u-stranger".into()],
    };
    let created = surface.create_group(&group, "op-create").await.unwrap();
    assert_eq!(created.not_added, vec!["u-stranger".to_owned()]);
    assert_eq!(
        served.last(),
        (
            "create_group".into(),
            json!({"group":{"name":"refund · agents","invite":["u-alice","u-stranger"]},"operation_id":"op-create"})
        )
    );

    surface
        .invite(&created.group_id, &["u-bob".into()], "op-invite")
        .await
        .unwrap();
    assert_eq!(
        served.last(),
        (
            "invite".into(),
            json!({"group_id":created.group_id,"users":["u-bob"],"operation_id":"op-invite"})
        )
    );

    surface
        .rename_group(&created.group_id, "refund · archived", "op-rename")
        .await
        .unwrap();
    assert_eq!(
        served.last(),
        (
            "rename_group".into(),
            json!({"group_id":created.group_id,"name":"refund · archived","operation_id":"op-rename"})
        )
    );

    let section = AnnouncementSection {
        title: "Committee refund".into(),
        markdown: "**Seats**\n- refund-dev (alice-desk) online".into(),
    };
    surface
        .set_announcement("g-people", &section, "op-announce")
        .await
        .unwrap();
    assert_eq!(
        served.last(),
        (
            "set_announcement".into(),
            json!({"group_id":"g-people","section":{"title":"Committee refund","markdown":"**Seats**\n- refund-dev (alice-desk) online"},"operation_id":"op-announce"})
        )
    );

    let adopted = surface.adopt_group("m-bind").await.unwrap();
    assert_eq!(adopted.group_id, "g-bound");
    assert_eq!(
        served.last(),
        ("adopt_group".into(), json!({"message_ref":"m-bind"}))
    );
    assert!(surface.release_group("g-bound").await.unwrap());
    assert_eq!(
        served.last(),
        ("release_group".into(), json!({"group_id":"g-bound"}))
    );
    assert_eq!(
        surface.group_members("g-bound").await.unwrap(),
        vec!["u-alice", "u-bob"]
    );
    assert_eq!(
        served.last(),
        ("group_members".into(), json!({"group_id":"g-bound"}))
    );

    surface
        .start_reply_progress("m-ask", "Understanding and triaging…", "op-progress")
        .await
        .unwrap();
    assert_eq!(
        served.last(),
        (
            "start_reply_progress".into(),
            json!({"message_ref":"m-ask","label":"Understanding and triaging…","operation_id":"op-progress"})
        )
    );
    surface
        .update_reply_progress(
            "m-ask",
            "Routed to refund-dev, waiting for reply…",
            Some("routed"),
            "op-routed",
        )
        .await
        .unwrap();
    assert_eq!(
        served.last(),
        (
            "update_reply_progress".into(),
            json!({"message_ref":"m-ask","label":"Routed to refund-dev, waiting for reply…","step_id":"routed","operation_id":"op-routed"})
        )
    );
    // No step: the field is left out, not null.
    surface
        .update_reply_progress("m-ask", "Still working…", None, "op-relabel")
        .await
        .unwrap();
    assert_eq!(
        served.last(),
        (
            "update_reply_progress".into(),
            json!({"message_ref":"m-ask","label":"Still working…","operation_id":"op-relabel"})
        )
    );
    surface
        .finish_reply_progress(
            "m-ask",
            "The Speaker's model is unavailable.",
            false,
            "op-finish",
        )
        .await
        .unwrap();
    assert_eq!(
        served.last(),
        (
            "finish_reply_progress".into(),
            json!({"message_ref":"m-ask","text":"The Speaker's model is unavailable.","completed":false,"operation_id":"op-finish"})
        )
    );
    // Replayed progress is the same operation; its result is null again.
    surface
        .finish_reply_progress(
            "m-ask",
            "The Speaker's model is unavailable.",
            false,
            "op-finish",
        )
        .await
        .unwrap();

    // A retry with the same operation_id is the same operation.
    let again = surface.post_card(root, &card(), "op-card").await.unwrap();
    assert_eq!(again.message_ref, carded.message_ref);
    assert!(again.duplicate);
    let recreated: CreatedGroup = surface.create_group(&group, "op-create").await.unwrap();
    assert_eq!(recreated, created);

    // The adapter's error kinds reach the caller as SurfaceError kinds.
    assert!(matches!(
        surface.rename_group(&created.group_id, "", "op-empty").await,
        Err(SurfaceError::Rejected(detail)) if detail == "empty name"
    ));
    served.stop().await;
}

#[tokio::test]
async fn an_adapter_from_before_the_new_ops_keeps_working() {
    let served = serve(&["post", "adopt_group", "release_group"]).await;
    let surface = &served.surface;
    let root = PostTarget::NewRoot {
        group_id: "g-bound".into(),
    };
    let reply = PostTarget::Reply {
        message_ref: "m-ask".into(),
        in_thread: false,
    };
    surface
        .post(root.clone(), "hello", "op-post")
        .await
        .unwrap();
    assert_eq!(
        surface.adopt_group("m-bind").await.unwrap().group_id,
        "g-bound"
    );
    assert!(surface.release_group("g-bound").await.unwrap());
    let before = served.calls.lock().unwrap().len();

    let unsupported = |result: Result<(), SurfaceError>| {
        assert!(matches!(result, Err(SurfaceError::Unsupported(_))));
    };
    assert!(matches!(
        surface.group_members("g-bound").await,
        Err(SurfaceError::Unsupported(_))
    ));
    unsupported(
        surface
            .post_mentioning(reply.clone(), "hi", "u-alice", "a")
            .await
            .map(drop),
    );
    unsupported(
        surface
            .post_bot_mention(reply.clone(), "hi", "ou_bot", "a2")
            .await
            .map(drop),
    );
    unsupported(surface.post_card(root, &card(), "b").await.map(drop));
    assert!(matches!(
        surface.post_direct("u-alice", "private", "l").await,
        Err(SurfaceError::Unsupported(what)) if what == "post_direct"
    ));
    unsupported(surface.update_card("m-1", &card(), "c").await);
    unsupported(surface.pin("m-1", "d").await);
    let group = NewGroup {
        name: "agents".into(),
        invite: vec![],
    };
    unsupported(surface.create_group(&group, "e").await.map(drop));
    unsupported(surface.invite("g-bound", &["u-bob".into()], "f").await);
    unsupported(surface.rename_group("g-bound", "archived", "g").await);
    let section = AnnouncementSection {
        title: "Committee refund".into(),
        markdown: String::new(),
    };
    unsupported(surface.set_announcement("g-bound", &section, "h").await);
    unsupported(surface.start_reply_progress("m-1", "working", "i").await);
    unsupported(
        surface
            .update_reply_progress("m-1", "routed", Some("routed"), "j")
            .await,
    );
    unsupported(
        surface
            .finish_reply_progress("m-1", "stopped", false, "k")
            .await,
    );
    assert_eq!(
        served.calls.lock().unwrap().len(),
        before,
        "an op the adapter did not advertise never reaches it"
    );
    served.stop().await;
}

#[tokio::test]
async fn a_bot_mention_falls_back_to_a_plain_mention_on_an_older_adapter() {
    let served = serve(&["post", "post_mentioning", "release_group"]).await;
    let reply = PostTarget::Reply {
        message_ref: "m-ask".into(),
        in_thread: true,
    };
    let posted = served
        .surface
        .post_bot_mention(reply, "stock?", "ou_bot", "op-bot")
        .await
        .unwrap();
    assert!(posted.message_ref.starts_with("m-"));
    assert_eq!(
        served.last(),
        (
            "post_mentioning".into(),
            json!({"target":{"kind":"reply","message_ref":"m-ask","in_thread":true},"markdown":"stock?","user":"ou_bot","operation_id":"op-bot"})
        )
    );
    served.stop().await;
}
