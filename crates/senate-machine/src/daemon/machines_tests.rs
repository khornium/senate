//! The control plane and its compute nodes: the registry on its own, then
//! a control plane's real mutually authenticated listener with nodes
//! (fixtures, and a daemon's own front as one) connected to it.

use super::*;
use crate::delivery::codex::CodexAppServerAdapter;
use crate::remote::node::{
    NodeConnector, NodeHandler, NodeSessions, NodeStreamConn, open_stream_for_test,
};
use crate::remote::{AppStream, Client, Scopes, Service};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

const WAIT: Duration = Duration::from_secs(10);

/// `future`, or a failure after [`WAIT`] instead of a hang.
async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(WAIT, future).await.expect("timed out")
}

async fn test_front(home: &std::path::Path) -> Front {
    let paths = Paths::new(home);
    paths.ensure_home().unwrap();
    let mut config =
        crate::BridgeConfig::new("http://127.0.0.1:1", "tok", "alice".parse().unwrap());
    config.locale = senate_core::Locale::En;
    let mut toml = toml::to_string(&config).unwrap();
    toml.push_str("\n[remote]\nmachine_name = \"studio\"\n");
    std::fs::write(paths.senate_toml(), toml).unwrap();
    let timing = Timing::default();
    let (watch, _) = broadcast::channel(WATCH_CAPACITY);
    let codex = CodexAppServerAdapter {
        transport: crate::delivery::codex::Transport::Proxy {
            program: PathBuf::from("codex"),
        },
        routes: Default::default(),
        lookup: None,
        timeout: CODEX_PUSH_TIMEOUT,
    };
    let relay = Arc::new(Relay::new(
        codex.transport.clone(),
        (timing.backoff_base, timing.backoff_max),
        watch.clone(),
    ));
    let common = Common {
        scope_fixture: false,
        local: None,
        owned_codex_backends: false,
        #[cfg(target_os = "macos")]
        protected_hosting: false,
        observe: None,
        host_binary: PathBuf::from("senate"),
        timing,
        codex,
        relay: relay.clone(),
        watch: watch.clone(),
        notifications: None,
        companion_config: CompanionConfig::default(),
        home: paths.home().to_path_buf(),
        codex_sessions: Arc::new(Mutex::new(BTreeMap::new())),
    };
    let shared = Shared::open(config, &paths.state_db(), 0, &common, true).unwrap();
    Front::new(shared, relay, watch, Arc::default())
}

/// A control plane (`studio`) with its remote listener up.
struct Hub {
    dir: tempfile::TempDir,
    front: Arc<Front>,
    service: Arc<Service>,
    _stop: watch::Sender<bool>,
}

impl Hub {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut front = test_front(&dir.path().join("home")).await;
        let (service, listener) = Service::for_test(&dir.path().join("remote")).await.unwrap();
        front.remote = Some(service.clone());
        let front = Arc::new(front);
        let (stop, shutdown) = watch::channel(false);
        tokio::spawn(service.clone().serve(listener, front.clone(), shutdown));
        Self {
            dir,
            front,
            service,
            _stop: stop,
        }
    }

    /// A device's client, granted `scopes`.
    fn device(&self, name: &str, scopes: Scopes) -> (crate::remote::Device, Client) {
        let (device, credentials) = self.service.grant_for_test(name, scopes).unwrap();
        (device, Client::from_credentials(&credentials).unwrap())
    }

    /// Connect a node named `name` served by `handler`; stops when the
    /// returned sender is dropped.
    fn connect<H: NodeHandler>(
        &self,
        name: &str,
        handler: Arc<H>,
    ) -> (crate::remote::Device, watch::Sender<bool>) {
        let (device, client) = self.device(
            name,
            Scopes {
                node: true,
                ..Scopes::default()
            },
        );
        let (stop, shutdown) = watch::channel(false);
        let connector = NodeConnector::new(client, handler)
            .with_backoff(Duration::from_millis(50), Duration::from_millis(200));
        tokio::spawn(connector.run(shutdown));
        (device, stop)
    }

    async fn until(&self, what: &str, ok: impl Fn(&Self) -> bool) {
        tokio::time::timeout(WAIT, async {
            while !ok(self) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    async fn ask<T: serde::de::DeserializeOwned>(&self, request: Request) -> T {
        let reply = Box::pin(self.front.dispatch_authorized(request)).await;
        assert!(reply.ok, "{reply:?}");
        serde_json::from_value(reply.result.unwrap()).unwrap()
    }

    fn allow_agent_spawns_on(&self, machine: &str) {
        let path = Paths::new(self.dir.path().join("home")).senate_toml();
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str(&format!("allow_agent_spawn_from = [\"{machine}\"]\n"));
        std::fs::write(path, text).unwrap();
    }
}

fn row(id: &str, primary: &str, alias: &str) -> SessionRow {
    serde_json::from_value(serde_json::json!({
        "host_id": EventId::new(),
        "session_id": id,
        "primary": primary,
        "alias": alias,
        "committee": "west",
        "runtime": "claude",
        "state": "running",
        "dir": "/node/work",
        "tty": "/node/tty",
        "title": "a transcript title",
    }))
    .unwrap()
}

/// A compute node of fixtures: two sessions, canned replies, and streams
/// that say what they are.
struct TestNode {
    sessions: Mutex<NodeSessions>,
    changes: Notify,
    calls: Mutex<Vec<(Request, bool, bool)>>,
    streams: Mutex<Vec<NodeStreamTarget>>,
}

impl TestNode {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            sessions: Mutex::new(NodeSessions {
                sessions: vec![row("node-session-1", "claude-node-1", "docs")],
                local_sessions: Vec::new(),
            }),
            changes: Notify::new(),
            calls: Mutex::default(),
            streams: Mutex::default(),
        })
    }

    fn calls(&self) -> Vec<(Request, bool, bool)> {
        lock(&self.calls).clone()
    }
}

impl NodeHandler for TestNode {
    async fn hello(&self) -> NodeHello {
        NodeHello {
            os: "testos".into(),
            arch: "testarch".into(),
            version: "9.9.9".into(),
            profiles: vec![NodeProfile {
                name: "fast".into(),
                runtime: "claude".into(),
                note: String::new(),
            }],
            trusted_repos: vec!["/repo".into()],
        }
    }

    async fn sessions(&self) -> NodeSessions {
        lock(&self.sessions).clone()
    }

    async fn changed(&self) {
        self.changes.notified().await;
    }

    async fn call(
        &self,
        request: Request,
        user_verified: bool,
        caller_is_agent: bool,
    ) -> Result<Reply, String> {
        lock(&self.calls).push((request.clone(), user_verified, caller_is_agent));
        match request {
            Request::Spawn { .. } => Ok(Reply::ok(&serde_json::json!({"on": "macbook"}))),
            Request::Timeline { session_id, .. } => Ok(Reply::ok(
                &serde_json::json!({"session_id": session_id, "from": "macbook"}),
            )),
            Request::Stop { .. } => Ok(Reply::ok(&serde_json::json!({"stopped": "macbook"}))),
            _ => Err("not served by this fixture".into()),
        }
    }

    async fn stream(&self, target: NodeStreamTarget, conn: NodeStreamConn) {
        lock(&self.streams).push(target.clone());
        if target.session() != "node-session-1" {
            conn.refuse("no such session on macbook").await;
            return;
        }
        let Ok(stream) = conn.accept().await else {
            return;
        };
        let (mut reader, mut writer) = tokio::io::split(stream);
        match target {
            NodeStreamTarget::TimelineWatch { after, .. } => {
                let lines = format!("{{\"after\":{after}}}\n{{\"line\":2}}\n");
                let _ = writer.write_all(lines.as_bytes()).await;
                let _ = writer.flush().await;
                // Until the client goes.
                let mut byte = [0u8; 1];
                let _ = reader.read(&mut byte).await;
            }
            NodeStreamTarget::Attach { .. } | NodeStreamTarget::Watch { .. } => {
                let _ = writer.write_all(b"screen:").await;
                let _ = writer.flush().await;
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
            }
        }
    }
}

fn spawn(machine: Option<&str>, session: SessionSelector) -> Request {
    Request::Spawn {
        attempt_id: None,
        session,
        runtime: Some(ipc::HostedRuntime::Claude),
        profile: None,
        committee: "west".parse().unwrap(),
        chair: false,
        secretary: false,
        alias: None,
        duty: None,
        cwd: PathBuf::from("/node/work").into(),
        prompt: None,
        model: ipc::HostedModel::default(),
        machine: machine.map(|name| name.parse().unwrap()),
    }
}

fn agent() -> SessionSelector {
    SessionSelector {
        session_id: Some("agent-on-studio".into()),
        claude_pid: None,
    }
}

// ---- the registry on its own -------------------------------------------

/// A node's tunnel over an in-memory pipe: what the node side writes, and
/// the registry serving the other end.
async fn piped_node(
    registry: &Arc<MachineRegistry>,
    device: &str,
    name: &str,
) -> (
    tokio::io::BufReader<tokio::io::ReadHalf<DuplexStream>>,
    tokio::io::WriteHalf<DuplexStream>,
    tokio::task::JoinHandle<()>,
) {
    let (node, hub) = tokio::io::duplex(64 * 1024);
    let (hub_read, hub_write) = tokio::io::split(hub);
    let serving = {
        let (registry, device, name) = (registry.clone(), device.to_owned(), name.to_owned());
        tokio::spawn(async move {
            registry
                .serve_tunnel(
                    &device,
                    &name,
                    hub_read,
                    hub_write,
                    (Duration::from_secs(25), Duration::from_secs(60)),
                )
                .await;
        })
    };
    let (read, mut write) = tokio::io::split(node);
    let hello = NodeUp::Hello {
        os: "testos".into(),
        arch: "testarch".into(),
        version: "1".into(),
        profiles: Vec::new(),
        trusted_repos: Vec::new(),
        sessions: vec![row("piped-1", "claude-piped", "writer")],
        local_sessions: Vec::new(),
    };
    write
        .write_all(&node::frame(&hello).unwrap())
        .await
        .unwrap();
    (tokio::io::BufReader::new(read), write, serving)
}

async fn registered(registry: &MachineRegistry, name: &str) {
    tokio::time::timeout(WAIT, async {
        while !registry.online(name) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn machines_registry_tags_rows_finds_sessions_and_forgets_a_node_that_goes() {
    let (watch, mut events) = broadcast::channel(16);
    let registry = Arc::new(MachineRegistry::new("studio".into(), watch));
    let (mut from_hub, write, serving) = piped_node(&registry, "device-a", "macbook").await;
    registered(&registry, "macbook").await;
    assert!(matches!(events.recv().await, Ok(WatchEvent::Sessions)));
    let (rows, _) = registry.sessions();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].machine.as_deref(), Some("macbook"));
    assert_eq!(
        registry.find_session_node("piped-1").as_deref(),
        Some("macbook")
    );
    assert_eq!(registry.find_session_node("elsewhere"), None);
    assert_eq!(
        registry
            .find_senator_node(&"west::writer".parse().unwrap())
            .as_deref(),
        Some("macbook")
    );
    assert_eq!(
        registry
            .find_senator_node(&"claude-piped".parse().unwrap())
            .as_deref(),
        Some("macbook")
    );
    assert_eq!(
        registry.find_senator_node(&"east::writer".parse().unwrap()),
        None
    );

    // Another device may not take a connected node's name.
    let (_other_from_hub, _other_write, other) = piped_node(&registry, "device-b", "macbook").await;
    tokio::time::timeout(WAIT, other).await.unwrap().unwrap();
    assert!(registry.online("macbook"));

    // A call waits for its answer by id; the node going fails it at once.
    let call = {
        let registry = registry.clone();
        tokio::spawn(async move {
            registry
                .call_node("macbook", Request::Status, (true, false), WAIT)
                .await
        })
    };
    let NodeDown::Call {
        request,
        user_verified,
        caller_is_agent,
        ..
    } = node::read_frame::<NodeDown, _>(&mut from_hub)
        .await
        .unwrap()
    else {
        panic!("expected a call");
    };
    assert!(matches!(*request, Request::Status));
    assert!(user_verified && !caller_is_agent);
    drop(write);
    drop(from_hub);
    tokio::time::timeout(WAIT, serving).await.unwrap().unwrap();
    let failed = call.await.unwrap().unwrap_err();
    assert_eq!(failed.code, codes::MACHINE_OFFLINE);
    assert!(!registry.online("macbook"));
    assert!(registry.sessions().0.is_empty());
    assert_eq!(registry.find_session_node("piped-1"), None);
    assert_eq!(
        registry
            .call_node("macbook", Request::Status, (false, false), WAIT)
            .await
            .unwrap_err()
            .code,
        codes::MACHINE_OFFLINE
    );
}

#[tokio::test]
async fn machines_a_reverse_stream_is_claimed_once_by_its_own_device() {
    let (watch, _) = broadcast::channel(16);
    let registry = Arc::new(MachineRegistry::new("studio".into(), watch));
    let (mut from_hub, _write, _serving) = piped_node(&registry, "device-a", "macbook").await;
    registered(&registry, "macbook").await;
    let target = NodeStreamTarget::TimelineWatch {
        session_id: "piped-1".into(),
        after: 3,
    };
    let opening = {
        let (registry, target) = (registry.clone(), target.clone());
        tokio::spawn(async move { registry.open_node_stream("macbook", target).await })
    };
    let NodeDown::OpenStream {
        stream_id,
        target: asked,
    } = node::read_frame::<NodeDown, _>(&mut from_hub)
        .await
        .unwrap()
    else {
        panic!("expected a stream request");
    };
    assert_eq!(asked, target);
    // Not another device's, and not twice.
    assert!(registry.claim_stream(&stream_id, "device-b").is_none());
    let (mut end, ready) = registry.claim_stream(&stream_id, "device-a").unwrap();
    assert!(registry.claim_stream(&stream_id, "device-a").is_none());
    assert!(registry.claim_stream("", "device-a").is_none());
    ready.send(()).unwrap();
    // The node's word, then the stream.
    end.write_all(b"{\"status\":\"stream\"}\n{\"n\":1}\n")
        .await
        .unwrap();
    let mut stream = opening.await.unwrap().unwrap();
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    assert_eq!(line, "{\"n\":1}\n");

    // A stream the node never opens expires, and its id with it.
    let late = {
        let registry = registry.clone();
        tokio::spawn(async move {
            tokio::time::pause();
            registry
                .open_node_stream(
                    "macbook",
                    NodeStreamTarget::Watch {
                        session: "piped-1".into(),
                        report_views: false,
                    },
                )
                .await
        })
    };
    let NodeDown::OpenStream { stream_id, .. } = node::read_frame::<NodeDown, _>(&mut from_hub)
        .await
        .unwrap()
    else {
        panic!("expected a stream request");
    };
    assert!(late.await.unwrap().is_err());
    assert!(registry.claim_stream(&stream_id, "device-a").is_none());
}

// ---- a real control plane and its nodes --------------------------------

#[tokio::test]
async fn machines_a_node_registers_lists_its_sessions_and_leaves_cleanly() {
    let hub = Hub::start().await;
    let node = TestNode::new();
    let (_, stop) = hub.connect("macbook", node.clone());
    hub.until("macbook online", |hub| {
        hub.front.machines().online("macbook")
    })
    .await;

    let machines: MachinesReply = hub.ask(Request::Machines).await;
    assert_eq!(machines.local, "studio");
    assert_eq!(machines.machines[0].name, "studio");
    assert!(machines.machines[0].is_local && machines.machines[0].online);
    let macbook = machines
        .machines
        .iter()
        .find(|machine| machine.name == "macbook")
        .unwrap();
    assert!(macbook.online && !macbook.is_local);
    assert_eq!(
        (macbook.os.as_str(), macbook.arch.as_str()),
        ("testos", "testarch")
    );
    assert_eq!(macbook.profiles[0].name, "fast");
    assert_eq!(macbook.trusted_repos, ["/repo"]);
    assert_eq!(macbook.session_count, 1);
    assert!(macbook.connected_at.is_some());

    // This machine's sessions first (none here), then the node's, tagged.
    let sessions: SessionsReply = hub.ask(Request::Sessions).await;
    assert_eq!(sessions.rows.len(), 1);
    assert_eq!(sessions.rows[0].session_id, "node-session-1");
    assert_eq!(sessions.rows[0].machine.as_deref(), Some("macbook"));
    // Not the person's own listing: no transcript title.
    assert_eq!(sessions.rows[0].title, None);
    let person = hub.front.remote_app_call(Request::Sessions, false).await;
    let person: SessionsReply = serde_json::from_value(person.result.unwrap()).unwrap();
    assert_eq!(person.rows[0].title.as_deref(), Some("a transcript title"));
    // A paired device's listing names the machine only at version 7.
    let rows = hub.front.remote_sessions(false, false, true).await.unwrap();
    assert_eq!(rows[0].machine.as_deref(), Some("macbook"));
    assert!(
        hub.front
            .remote_sessions(false, false, false)
            .await
            .unwrap()
            .is_empty()
    );
    let (_, reader) = hub.device(
        "reader",
        Scopes {
            watch: true,
            ..Scopes::default()
        },
    );
    let listed = reader.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].machine.as_deref(), Some("macbook"));

    // What the node says changed reaches the listing.
    lock(&node.sessions)
        .sessions
        .push(row("node-session-2", "claude-node-2", "tests"));
    node.changes.notify_one();
    hub.until("the second session", |hub| {
        hub.front
            .machines()
            .find_session_node("node-session-2")
            .is_some()
    })
    .await;

    // Gone: its sessions leave the listing at once, watchers are told,
    // and it is listed offline.
    let mut events = hub.front.watch().subscribe();
    drop(stop);
    hub.until("macbook offline", |hub| {
        !hub.front.machines().online("macbook")
    })
    .await;
    tokio::time::timeout(WAIT, async {
        while !matches!(events.recv().await, Ok(WatchEvent::Sessions)) {}
    })
    .await
    .unwrap();
    let sessions: SessionsReply = hub.ask(Request::Sessions).await;
    assert!(sessions.rows.is_empty());
    let machines: MachinesReply = hub.ask(Request::Machines).await;
    let macbook = machines
        .machines
        .iter()
        .find(|machine| machine.name == "macbook")
        .unwrap();
    assert!(!macbook.online);
    // No longer routed: this machine has no such session.
    let here = Box::pin(hub.front.dispatch_authorized(Request::Timeline {
        session_id: "node-session-1".into(),
        direction: Default::default(),
        cursor: None,
        limit: None,
    }))
    .await;
    assert_eq!(here.error.unwrap().code, codes::NO_SESSION);
}

#[tokio::test]
async fn machines_only_a_device_with_the_node_grant_holds_a_tunnel_or_opens_a_stream() {
    let hub = Hub::start().await;
    let (_, phone) = hub.device(
        "phone",
        Scopes {
            watch: true,
            attach: true,
            app_read: true,
            app_control: true,
            app_speaker: true,
            node: false,
        },
    );
    let refused = node::run_node_session(
        &phone,
        &TestNode::new(),
        (node::KEEPALIVE, node::SILENCE_LIMIT),
    )
    .await
    .unwrap_err();
    assert!(
        format!("{refused:#}").contains("no node grant"),
        "{refused:#}"
    );
    assert!(!hub.front.machines().online("phone"));
    let refused = open_stream_for_test(&phone, "anything").await.unwrap_err();
    assert!(refused.to_string().contains("no node grant"), "{refused}");

    // A node may open only a stream it was asked for.
    let (_, node_client) = hub.device(
        "laptop",
        Scopes {
            node: true,
            ..Scopes::default()
        },
    );
    let refused = open_stream_for_test(&node_client, "never-asked")
        .await
        .unwrap_err();
    assert!(
        refused.to_string().contains("no such node stream"),
        "{refused}"
    );

    // A node whose grant is revoked is cut off at once, and stays off.
    let (device, _stop) = hub.connect("macbook", TestNode::new());
    hub.until("macbook online", |hub| {
        hub.front.machines().online("macbook")
    })
    .await;
    hub.service.revoke_for_test(&device.id);
    hub.until("macbook cut off", |hub| {
        !hub.front.machines().online("macbook")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!hub.front.machines().online("macbook"));
}

#[tokio::test]
async fn machines_a_spawn_on_another_machine_goes_to_it_for_a_person_and_an_allowed_agent() {
    let hub = Hub::start().await;
    let node = TestNode::new();
    let (_, _stop) = hub.connect("macbook", node.clone());
    hub.until("macbook online", |hub| {
        hub.front.machines().online("macbook")
    })
    .await;

    // The person's: forwarded for the node to run as its own.
    let reply: serde_json::Value = hub
        .ask(spawn(Some("macbook"), SessionSelector::default()))
        .await;
    assert_eq!(reply["on"], "macbook");
    let (forwarded, user_verified, caller_is_agent) = node.calls().pop().unwrap();
    assert!(user_verified && !caller_is_agent);
    let Request::Spawn {
        machine, session, ..
    } = forwarded
    else {
        panic!("expected a spawn");
    };
    assert_eq!(machine, None);
    assert_eq!(session, SessionSelector::default());

    // An agent's: refused, with what to do, until this machine allows it.
    let refused = Box::pin(
        hub.front
            .dispatch_authorized(spawn(Some("macbook"), agent())),
    )
    .await
    .error
    .unwrap();
    assert_eq!(refused.code, codes::NOT_A_PERSON);
    assert!(
        refused.message.contains("allow_agent_spawn_from") && refused.message.contains("person"),
        "{}",
        refused.message
    );
    assert_eq!(node.calls().len(), 1);
    hub.allow_agent_spawns_on("macbook");
    let reply: serde_json::Value = hub.ask(spawn(Some("macbook"), agent())).await;
    assert_eq!(reply["on"], "macbook");
    let (forwarded, user_verified, caller_is_agent) = node.calls().pop().unwrap();
    assert!(caller_is_agent && !user_verified);
    assert!(matches!(
        forwarded,
        Request::Spawn { session, .. } if session == SessionSelector::default()
    ));
    // Not a chair, even where allowed.
    let mut chair = spawn(Some("macbook"), agent());
    if let Request::Spawn { chair: c, .. } = &mut chair {
        *c = true;
    }
    let refused = Box::pin(hub.front.dispatch_authorized(chair))
        .await
        .error
        .unwrap();
    assert_eq!(refused.code, codes::NOT_A_PERSON);

    // A machine that is not connected.
    let offline = Box::pin(
        hub.front
            .dispatch_authorized(spawn(Some("nowhere"), SessionSelector::default())),
    )
    .await
    .error
    .unwrap();
    assert_eq!(offline.code, codes::MACHINE_OFFLINE);
    assert_eq!(node.calls().len(), 2);
}

#[tokio::test]
async fn machines_a_nodes_timeline_and_terminals_reach_a_paired_device_over_mtls() {
    let hub = Hub::start().await;
    let node = TestNode::new();
    let (_, _stop) = hub.connect("macbook", node.clone());
    hub.until("macbook online", |hub| {
        hub.front.machines().online("macbook")
    })
    .await;

    // A timeline page, from the node.
    let page: serde_json::Value = hub
        .ask(Request::Timeline {
            session_id: "node-session-1".into(),
            direction: Default::default(),
            cursor: None,
            limit: None,
        })
        .await;
    assert_eq!(page["from"], "macbook");
    // Stop by senator name: not here, so on the node that has it.
    let stopped: serde_json::Value = hub
        .ask(Request::Stop {
            session: SessionSelector::default(),
            senator: "west::docs".parse().unwrap(),
            cleanup_worktree: false,
            force: false,
        })
        .await;
    assert_eq!(stopped["stopped"], "macbook");

    // A paired phone's timeline stream: phone -> studio -> macbook.
    let (_, phone) = hub.device(
        "phone",
        Scopes {
            watch: true,
            attach: true,
            app_read: true,
            app_control: true,
            app_speaker: true,
            node: false,
        },
    );
    let (mut timeline, keepalive) = phone
        .app_stream_kept_alive(AppStream::Timeline {
            session_id: "node-session-1".into(),
            after: 7,
        })
        .await
        .unwrap();
    assert!(keepalive);
    let mut line = String::new();
    within(timeline.read_line(&mut line)).await.unwrap();
    assert_eq!(line, "{\"after\":7}\n");
    line.clear();
    within(timeline.read_line(&mut line)).await.unwrap();
    assert_eq!(line, "{\"line\":2}\n");
    drop(timeline);

    // A session no machine has is refused on the node's word.
    let (mut missing, _) = phone
        .app_stream_kept_alive(AppStream::Timeline {
            session_id: "nowhere".into(),
            after: 0,
        })
        .await
        .unwrap();
    line.clear();
    within(missing.read_line(&mut line)).await.unwrap();
    assert!(!line.contains("after"), "{line}");

    // A writable attach the phone verified: spliced both ways.
    let mut attach = phone
        .terminal("node-session-1".into(), true, true)
        .await
        .unwrap();
    let mut screen = [0u8; 7];
    within(attach.read_exact(&mut screen)).await.unwrap();
    assert_eq!(&screen, b"screen:");
    attach.write_all(b"keys").await.unwrap();
    attach.flush().await.unwrap();
    let mut echoed = [0u8; 4];
    within(attach.read_exact(&mut echoed)).await.unwrap();
    assert_eq!(&echoed, b"keys");
    // A read-only watch too.
    let mut watching = phone.stream("node-session-1".into(), false).await.unwrap();
    within(watching.read_exact(&mut screen)).await.unwrap();
    assert_eq!(&screen, b"screen:");
    let streams = lock(&node.streams).clone();
    assert!(streams.contains(&NodeStreamTarget::Attach {
        session: "node-session-1".into(),
        user_verified: true,
    }));
    assert!(streams.iter().any(|target| matches!(
        target,
        NodeStreamTarget::Watch { session, .. } if session == "node-session-1"
    )));
    // An attach of a session the node refuses is refused to the phone.
    lock(&node.sessions)
        .sessions
        .push(row("node-session-9", "claude-node-9", "gone"));
    node.changes.notify_one();
    hub.until("the refused session listed", |hub| {
        hub.front
            .machines()
            .find_session_node("node-session-9")
            .is_some()
    })
    .await;
    let refused = phone
        .terminal("node-session-9".into(), true, true)
        .await
        .err()
        .unwrap();
    assert!(
        refused.to_string().contains("no such session on macbook"),
        "{refused}"
    );
}

// ---- a daemon serving as a node ----------------------------------------

#[tokio::test]
async fn machines_a_daemon_node_serves_only_what_routing_sends_within_its_own_policy() {
    let dir = tempfile::tempdir().unwrap();
    let front = Arc::new(test_front(&dir.path().join("node")).await);
    let node = super::super::node_mode::FrontNode::new(front, "studio".into());
    let hello = node.hello().await;
    assert_eq!(hello.os, std::env::consts::OS);
    assert!(node.sessions().await.sessions.is_empty());
    // Not a request routing sends.
    assert!(node.call(Request::Roster, true, false).await.is_err());
    // A Speaker act needs the person's verification.
    let approve = Request::ApproveSession {
        senator: "west::docs".parse().unwrap(),
        decision: crate::approvals::Decision::Allow,
    };
    assert!(
        node.call(approve.clone(), false, false)
            .await
            .unwrap_err()
            .contains("Face ID")
    );
    assert!(node.call(approve, true, false).await.is_ok());
    // An agent may only start a plain session.
    let mut chair = spawn(None, SessionSelector::default());
    if let Request::Spawn { chair: c, .. } = &mut chair {
        *c = true;
    }
    assert!(node.call(chair, false, true).await.is_err());
    assert!(
        node.call(Request::Status, false, true)
            .await
            .unwrap_err()
            .contains("only start")
    );
    // A timeline stream of a session it does not have is refused.
    let (hub_end, node_end) = tokio::io::duplex(4096);
    node.stream(
        NodeStreamTarget::TimelineWatch {
            session_id: "nowhere".into(),
            after: 0,
        },
        NodeStreamConn::new(Box::new(node_end)),
    )
    .await;
    let refused = node::await_ready(
        hub_end,
        &NodeStreamTarget::TimelineWatch {
            session_id: "nowhere".into(),
            after: 0,
        },
    )
    .await
    .err()
    .unwrap();
    assert!(refused.contains("no registered session"), "{refused}");
}
