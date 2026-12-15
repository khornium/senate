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
    test_front_with(home, "studio", None).await
}

/// A front of machine `name`, its Senate server reached through `local`
/// when given.
pub(in crate::daemon) async fn test_front_with(
    home: &std::path::Path,
    name: &str,
    local: Option<crate::client::LocalTransport>,
) -> Front {
    test_front_configured(home, name, local, |_| {}).await
}

async fn test_front_configured(
    home: &std::path::Path,
    name: &str,
    local: Option<crate::client::LocalTransport>,
    configure: impl FnOnce(&mut Common),
) -> Front {
    let paths = Paths::new(home);
    paths.ensure_home().unwrap();
    let mut config =
        crate::BridgeConfig::new("http://127.0.0.1:1", "tok", "alice".parse().unwrap());
    config.locale = senate_core::Locale::En;
    let mut toml = toml::to_string(&config).unwrap();
    toml.push_str(&format!("\n[remote]\nmachine_name = \"{name}\"\n"));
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
    let mut common = Common {
        scope_fixture: false,
        local,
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
    configure(&mut common);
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
        Self::start_with(None).await
    }

    /// A control plane whose Senate server is `local`.
    async fn start_with(local: Option<crate::client::LocalTransport>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut front = test_front_with(&dir.path().join("home"), "studio", local).await;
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
    /// The drops' bytes it received.
    dropped: Mutex<Vec<Vec<u8>>>,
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
            dropped: Mutex::default(),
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
            hardware: Some("macbook".into()),
            ..NodeHello::default()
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
            // A page of `limit` items: a large reply when asked for one.
            Request::Timeline {
                session_id, limit, ..
            } => Ok(Reply::ok(&serde_json::json!({
                "session_id": session_id,
                "from": "macbook",
                "items": (0..limit.unwrap_or(0))
                    .map(|i| format!("timeline item {i} on the node"))
                    .collect::<Vec<_>>(),
            }))),
            Request::Stop { .. } => Ok(Reply::ok(&serde_json::json!({"stopped": "macbook"}))),
            Request::UpdateApply { version, .. } => {
                Ok(Reply::ok(&crate::update::UpdateApplyReply {
                    version: version.unwrap_or_default(),
                    phase: crate::update::UpdatePhase::Idle,
                    restart_required: true,
                    staged_app_path: None,
                    notes: vec!["installing".into()],
                }))
            }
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
            NodeStreamTarget::TimelineWatch { after, gzip, .. } => {
                // Its catch-up, a large page in it, then a large live
                // update: gzipped when asked, as a daemon node's is.
                let catch_up = format!("{{\"after\":{after}}}\n{{\"line\":2}}\n{}", big_line(3));
                let live = big_line(4);
                for lines in [catch_up, live] {
                    if gzip {
                        let _ = node::pack_lines(lines.as_bytes(), &mut writer).await;
                    } else {
                        let _ = writer.write_all(lines.as_bytes()).await;
                        let _ = writer.flush().await;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                // Until the client goes.
                let mut byte = [0u8; 1];
                let _ = reader.read(&mut byte).await;
            }
            NodeStreamTarget::Attach { .. } | NodeStreamTarget::Watch { .. } => {
                let _ = writer.write_all(b"screen:").await;
                let _ = writer.flush().await;
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
            }
            NodeStreamTarget::SessionDrop { head } => {
                // The bytes as they came, and where a daemon node would
                // have staged them.
                let mut bytes = vec![0; head.wire_size as usize];
                let _ = reader.read_exact(&mut bytes).await;
                lock(&self.dropped).push(bytes);
                let path = format!("/macbook/drops/{}/1/{}", head.session_id, head.name);
                let line = format!("{}\n", serde_json::to_string(&Reply::ok(&path)).unwrap());
                let _ = writer.write_all(line.as_bytes()).await;
                let _ = writer.flush().await;
            }
            NodeStreamTarget::SessionFileRead { path, .. } => {
                let body = format!("contents of {path}");
                let head = crate::transfer::FileHead {
                    name: "file.txt".into(),
                    size: body.len() as u64,
                    gzip: false,
                };
                let line = format!("{}\n", serde_json::to_string(&Reply::ok(&head)).unwrap());
                let _ = writer.write_all(line.as_bytes()).await;
                let _ = writer.write_all(body.as_bytes()).await;
                let _ = writer.flush().await;
            }
        }
    }
}

/// A large timeline line, numbered `n`.
fn big_line(n: u32) -> String {
    let items: Vec<String> = (0..300)
        .map(|i| format!("item {i} of a long timeline page"))
        .collect();
    format!("{}\n", serde_json::json!({"line": n, "items": items}))
}

fn spawn(machine: Option<&str>, session: SessionSelector) -> Request {
    Request::Spawn {
        remote_caller: None,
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
    piped_node_with(registry, device, name, (false, false)).await
}

/// [`piped_node`], its hello saying `packed` and `binary_pack`.
async fn piped_node_with(
    registry: &Arc<MachineRegistry>,
    device: &str,
    name: &str,
    (packed, binary_pack): (bool, bool),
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
        hardware: None,
        // A node from before packed listings (protocol v7) unless told.
        packed,
        binary_pack,
        drops: true,
        // A node from before update calls (0.37.x).
        update: false,
        update_remote: false,
        update_available: None,
        update_phase: None,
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
        gzip: false,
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

/// A large reply up, as a cross-node timeline page is.
fn big_reply() -> Reply {
    Reply::ok(&serde_json::json!({
        "items": (0..400)
            .map(|i| format!("timeline item {i} relayed from the node"))
            .collect::<Vec<_>>(),
    }))
}

/// A large call down, as a checkpoint with its files is.
fn big_call() -> Request {
    Request::Checkpoint {
        session: SessionSelector::default(),
        summary: None,
        progress: Some("- packed node frames, done\n".repeat(300)),
        decisions: None,
        open: None,
        push: false,
        id: None,
    }
}

/// A node that says `binary_pack` is told the control plane reads gzipped
/// frames, first thing; then a large call goes down to it gzipped, and its
/// large reply and listing come up gzipped, a fraction of their lines'
/// size. A packed frame that would unpack past a frame's limit ends the
/// tunnel.
#[tokio::test]
async fn machines_a_binary_packing_node_and_its_control_plane_gzip_whole_frames() {
    let (watch, _) = broadcast::channel(16);
    let registry = Arc::new(MachineRegistry::new("studio".into(), watch));
    let (mut from_hub, mut write, serving) =
        piped_node_with(&registry, "device-a", "macbook", (true, true)).await;
    registered(&registry, "macbook").await;
    assert!(registry.binary_pack("macbook"));
    assert!(matches!(
        node::read_frame::<NodeDown, _>(&mut from_hub)
            .await
            .unwrap(),
        NodeDown::EnableBinaryPack {}
    ));

    let call = {
        let registry = registry.clone();
        tokio::spawn(async move {
            registry
                .call_node("macbook", big_call(), (true, false), WAIT)
                .await
        })
    };
    let (frame, packed) = node::read_tunnel_frame::<NodeDown, _>(&mut from_hub, true)
        .await
        .unwrap();
    assert!(packed, "a large call goes gzipped");
    let NodeDown::Call { id, request, .. } = frame else {
        panic!("expected a call");
    };
    assert_eq!(*request, big_call());
    let up = NodeUp::Reply {
        id,
        reply: big_reply(),
    };
    let (plain, gzipped) = (
        node::frame(&up).unwrap(),
        node::tunnel_frame(&up, true).unwrap(),
    );
    assert!(
        gzipped.len() * 3 < plain.len(),
        "{} vs {}",
        gzipped.len(),
        plain.len()
    );
    write.write_all(&gzipped).await.unwrap();
    let reply = within(call).await.unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(reply).unwrap(),
        serde_json::to_value(big_reply()).unwrap()
    );

    // A large listing, gzipped whole.
    let rows: Vec<SessionRow> = (0..40)
        .map(|i| row(&format!("packed-{i}"), "claude-node-1", "docs"))
        .collect();
    let listing = NodeUp::SessionsUpdated {
        sessions: rows,
        local_sessions: Vec::new(),
    };
    write
        .write_all(&node::tunnel_frame(&listing, true).unwrap())
        .await
        .unwrap();
    tokio::time::timeout(WAIT, async {
        while registry.sessions().0.len() != 40 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(registry.binary_read.load(Ordering::Relaxed), 2);
    assert_eq!(registry.packed_read.load(Ordering::Relaxed), 1);

    // A bomb: the tunnel ends, and the node with it.
    let _ = write.write_all(&node::bomb_for_test()).await;
    tokio::time::timeout(WAIT, serving).await.unwrap().unwrap();
    assert!(!registry.online("macbook"));
}

/// A v8 node (it packs listings, not whole frames) is told only
/// `pack_sessions`, and is sent every call as a plain line, however large;
/// its base64-packed listings still read.
#[tokio::test]
async fn machines_a_v8_node_gets_plain_frames_and_pack_sessions() {
    let (watch, _) = broadcast::channel(16);
    let registry = Arc::new(MachineRegistry::new("studio".into(), watch));
    let (mut from_hub, mut write, _serving) =
        piped_node_with(&registry, "device-a", "macbook", (true, false)).await;
    registered(&registry, "macbook").await;
    assert!(!registry.binary_pack("macbook"));
    assert!(matches!(
        node::read_frame::<NodeDown, _>(&mut from_hub)
            .await
            .unwrap(),
        NodeDown::PackSessions {}
    ));
    let call = {
        let registry = registry.clone();
        tokio::spawn(async move {
            registry
                .call_node("macbook", big_call(), (false, false), WAIT)
                .await
        })
    };
    // Read as a v8 node reads: plain lines only.
    let NodeDown::Call { id, request, .. } = node::read_frame::<NodeDown, _>(&mut from_hub)
        .await
        .unwrap()
    else {
        panic!("expected a call");
    };
    assert_eq!(*request, big_call());
    write
        .write_all(
            &node::frame(&NodeUp::Reply {
                id,
                reply: big_reply(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    within(call).await.unwrap().unwrap();
    let rows: Vec<SessionRow> = (0..40)
        .map(|i| row(&format!("v8-{i}"), "claude-node-1", "docs"))
        .collect();
    let packed = NodeSessions {
        sessions: rows,
        local_sessions: Vec::new(),
    }
    .packed()
    .unwrap();
    write
        .write_all(&node::frame(&packed).unwrap())
        .await
        .unwrap();
    tokio::time::timeout(WAIT, async {
        while registry.sessions().0.len() != 40 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(registry.packed_read.load(Ordering::Relaxed), 1);
    assert_eq!(registry.binary_read.load(Ordering::Relaxed), 0);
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
    assert_eq!(macbook.hardware.as_deref(), Some("macbook"));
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

/// A [`TestNode`] that says it runs `version`, and whether it serves
/// update calls.
struct Versioned {
    inner: Arc<TestNode>,
    version: &'static str,
    update: bool,
}

impl NodeHandler for Versioned {
    async fn hello(&self) -> NodeHello {
        NodeHello {
            version: self.version.into(),
            update: self.update,
            update_remote: self.update,
            update_phase: self.update.then(|| "idle".to_owned()),
            ..self.inner.hello().await
        }
    }
    async fn sessions(&self) -> NodeSessions {
        NodeSessions::default()
    }
    async fn changed(&self) {
        self.inner.changed().await;
    }
    async fn call(
        &self,
        request: Request,
        user_verified: bool,
        caller_is_agent: bool,
    ) -> Result<Reply, String> {
        self.inner
            .call(request, user_verified, caller_is_agent)
            .await
    }
    async fn stream(&self, target: NodeStreamTarget, conn: NodeStreamConn) {
        self.inner.stream(target, conn).await;
    }
}

/// `update_apply` with machines goes only to a node that said it serves
/// it, only once the control plane runs the version, and only the version:
/// an older node is never sent a request it would drop its tunnel on.
#[tokio::test]
async fn machines_a_fleet_update_reaches_only_nodes_that_serve_it_after_the_control_plane() {
    let hub = Hub::start().await;
    let current = env!("CARGO_PKG_VERSION");
    let (older, newer) = (TestNode::new(), TestNode::new());
    let (_, _stop_older) = hub.connect(
        "mini",
        Arc::new(Versioned {
            inner: older.clone(),
            version: "0.37.2",
            update: false,
        }),
    );
    let (_, _stop_newer) = hub.connect(
        "macbook",
        Arc::new(Versioned {
            inner: newer.clone(),
            version: "0.0.1",
            update: true,
        }),
    );
    hub.until("both online", |hub| {
        hub.front.machines().online("mini") && hub.front.machines().online("macbook")
    })
    .await;

    // What `machines` shows of each.
    let listed: MachinesReply = hub.ask(Request::Machines).await;
    let of = |name: &str| {
        listed
            .machines
            .iter()
            .find(|m| m.name == name)
            .unwrap()
            .clone()
    };
    assert!(!of("mini").update_capable);
    assert!(of("macbook").update_capable);
    assert_eq!(of("macbook").update_phase.as_deref(), Some("idle"));

    // The control plane runs the version: the node that serves update
    // calls is sent only it; the older one is told to update locally.
    let reply = Box::pin(hub.front.on_update_apply(
        Some(current.to_owned()),
        true,
        vec!["mini".into(), "macbook".into(), "gone".into()],
    ))
    .await
    .unwrap();
    assert_eq!(reply.version, current);
    let notes = reply.notes.join("\n");
    assert!(
        notes.contains("mini: node is on older Senate; update once locally first"),
        "{notes}"
    );
    assert!(notes.contains("macbook: installing"), "{notes}");
    assert!(notes.contains("gone: not connected"), "{notes}");
    assert!(older.calls().is_empty(), "never sent to an older node");
    let (sent, user_verified, caller_is_agent) = newer.calls().pop().unwrap();
    assert!(user_verified && !caller_is_agent);
    assert_eq!(
        sent,
        Request::UpdateApply {
            version: Some(current.to_owned()),
            restart: true,
            machines: Vec::new(),
        }
    );

    // A version the control plane does not run yet: the node waits for it.
    let reply = Box::pin(hub.front.on_update_apply(
        Some("999.0.0".into()),
        true,
        vec!["macbook".into()],
    ))
    .await
    .unwrap();
    let notes = reply.notes.join("\n");
    assert!(notes.contains("macbook: queued next"), "{notes}");
    assert!(notes.contains("999.0.0"), "{notes}");
    assert_eq!(newer.calls().len(), 1, "nothing more was sent");
    assert!(older.calls().is_empty());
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
    let unknown = Box::pin(
        hub.front
            .dispatch_authorized(spawn(Some("macbook"), agent())),
    )
    .await;
    assert_eq!(unknown.error.unwrap().code, codes::NO_SESSION);
    local_session(&hub.front, "agent-on-studio");
    let reply: serde_json::Value = hub.ask(spawn(Some("macbook"), agent())).await;
    assert_eq!(reply["on"], "macbook");
    let (forwarded, user_verified, caller_is_agent) = node.calls().pop().unwrap();
    assert!(caller_is_agent && !user_verified);
    assert!(matches!(
        forwarded,
        Request::Spawn { session, remote_caller: Some(ipc::RemoteSpawnCaller::Session {senator, ..}), .. } if session == SessionSelector::default() && senator.as_str() == "claude"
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
    // A large catch-up page and a large live update, gzipped from the
    // node, reach the phone as the plain lines they were.
    for n in [3, 4] {
        line.clear();
        within(timeline.read_line(&mut line)).await.unwrap();
        assert_eq!(line, big_line(n));
    }
    drop(timeline);
    assert!(lock(&node.streams).iter().any(|target| matches!(
        target,
        NodeStreamTarget::TimelineWatch {
            after: 7,
            gzip: true,
            ..
        }
    )));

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

/// The fake runtime owns its host directory until the daemon acknowledges
/// publication. Descriptor 3 is the readiness pipe, kept apart from libtest.
#[cfg(unix)]
#[test]
fn node_runtime_fixture() -> anyhow::Result<()> {
    use std::io::Read;
    let Some(dir) = std::env::var_os("SENATE_TEST_NODE_RUNTIME").map(PathBuf::from) else {
        return Ok(());
    };
    let owner = std::fs::File::create_new(dir.join("owner"))?;
    owner.lock()?;
    std::fs::write(dir.join("child-pid"), std::process::id().to_string())?;
    std::fs::write("/dev/fd/3", [crate::host::READY])?;
    let mut ack = [0];
    std::io::stdin().read_exact(&mut ack)?;
    assert_eq!(ack, [crate::host::PUBLISHED]);
    std::fs::remove_file(dir.join("unpublished"))?;
    Ok(())
}

#[cfg(unix)]
async fn receiving_front(
    dir: &tempfile::TempDir,
) -> anyhow::Result<(Arc<Front>, Arc<Mutex<Vec<senate_core::NewEvent>>>)> {
    use serde_json::json;
    let binary = dir.path().join("senate");
    std::fs::write(
        &binary,
        r#"#!/bin/sh
export SENATE_TEST_NODE_RUNTIME="$SENATE_HOME/hosts/$2"
exec "$7" --exact daemon::machines::tests::node_runtime_fixture 3>&1 >&2
"#,
    )?;
    crate::fsmode::set_mode(&binary, 0o700)?;
    let audits = Arc::new(Mutex::new(Vec::new()));
    let log = audits.clone();
    let local: crate::client::LocalTransport = Arc::new(move |request| {
        let log = log.clone();
        Box::pin(async move {
            let body = match (request.method().as_str(), request.url().path()) {
                ("GET", "/v1/me") => {
                    json!({"person":"alice","people":["alice"],"committees":["west"]})
                }
                ("GET", "/v1/committees/west/chair") => {
                    json!({"committee":"west","chair":"claude-lead"})
                }
                ("GET", "/v1/committee-aliases") => json!({}),
                ("PUT", path) if path.starts_with("/v1/aliases/") => json!("claude1"),
                ("GET", "/v1/committees/west/events") => json!({"events":[],"has_more":false}),
                ("POST", "/v1/committees/west/events") => {
                    let event: senate_core::NewEvent =
                        serde_json::from_slice(request.body().unwrap().as_bytes().unwrap())
                            .unwrap();
                    lock(&log).push(event.clone());
                    json!({"event":event.into_event(Seq(1), chrono::Utc::now()), "duplicate":false})
                }
                _ => {
                    return Ok(http::Response::builder()
                        .status(404)
                        .body(String::new())
                        .unwrap()
                        .into());
                }
            };
            Ok(http::Response::new(body.to_string()).into())
        })
    });
    let front = test_front_configured(dir.path(), "studio", Some(local), |common| {
        common.scope_fixture = true;
        #[cfg(target_os = "macos")]
        {
            common.protected_hosting = true;
        }
        common.host_binary = binary;
        common.companion_config.claude_bin = std::env::current_exe().unwrap();
    })
    .await;
    Ok((Arc::new(front), audits))
}

#[cfg(unix)]
#[tokio::test]
async fn front_node_publishes_a_person_launch_with_its_ready_audit() -> anyhow::Result<()> {
    use serde_json::json;
    let dir = crate::testenv::short_tempdir()?;
    let (front, audits) = receiving_front(&dir).await?;
    let node = super::super::node_mode::FrontNode::new(front, "hub".into());
    let mut request = spawn(None, SessionSelector::default());
    if let Request::Spawn { cwd, .. } = &mut request {
        *cwd = dir.path().to_path_buf().into();
    }
    let denied = node.call(request.clone(), false, true).await.unwrap();
    assert_eq!(denied.error.unwrap().code, codes::NOT_A_PERSON);
    assert!(lock(&audits).is_empty());
    let reply = node.call(request, true, false).await.unwrap();
    assert!(reply.ok, "{reply:?}");
    let audits = lock(&audits);
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].from, Address::senior(&"alice".parse()?));
    assert_eq!(audits[0].meta["verified_origin"], "remote-node-person");
    assert_eq!(
        audits[0].meta["hosted_lifecycle"],
        json!(["started", reply.result.unwrap()["senator"]])
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn remote_chair_is_verified_and_authors_every_event_in_both_directions() -> anyhow::Result<()>
{
    for up in [false, true] {
        let dir = crate::testenv::short_tempdir()?;
        let (front, audits) = receiving_front(&dir).await?;
        let paths = Paths::new(dir.path());
        let repo = dir.path().join("repo");
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .arg(&repo)
                .status()?
                .success()
        );
        let config = std::fs::read_to_string(paths.senate_toml())?;
        std::fs::write(
            paths.senate_toml(),
            format!(
                "{config}allow_agent_spawn_from = [\"studio\"]\n[worktrees]\ntrusted_repos = [{repo:?}]\n"
            ),
        )?;
        let node = super::super::node_mode::FrontNode::new(front.clone(), "hub".into());
        let call = async |request| {
            if up {
                front
                    .node_up_call("laptop", request, false, true)
                    .await
                    .unwrap()
            } else {
                node.call(request, false, true).await.unwrap()
            }
        };
        let request = |name: &str, target: &str, path: &std::path::Path| {
            let mut request = spawn(None, SessionSelector::default());
            if let Request::Spawn {
                remote_caller,
                committee,
                duty,
                prompt,
                cwd,
                attempt_id,
                ..
            } = &mut request
            {
                *remote_caller = Some(ipc::RemoteSpawnCaller::Session {
                    senator: name.parse().unwrap(),
                    committee: Some("west".parse().unwrap()),
                    managed_acp: false,
                });
                *committee = target.parse().unwrap();
                *duty = Some("Check the release candidate against the acceptance tests and report regressions.".into());
                *prompt = Some("Run release tests".into());
                *cwd = path.to_path_buf().into();
                if up {
                    *attempt_id = Some(ipc::new_spawn_attempt_id());
                }
            }
            request
        };
        let chair = "claude-lead";
        let valid = request(chair, "west", &repo);
        let socket = dir.path().join("local.sock");
        let listener = crate::local::Listener::bind(&socket)?;
        let (_stop, shutdown) = watch::channel(false);
        tokio::spawn(serve_ipc(front.clone(), listener, shutdown));
        let mut stream = tokio::net::UnixStream::connect(&socket).await?;
        stream
            .write_all(format!("{}\n", serde_json::to_string(&valid)?).as_bytes())
            .await?;
        let mut line = String::new();
        within(tokio::io::BufReader::new(stream).read_line(&mut line)).await?;
        let refused: Reply = serde_json::from_str(&line)?;
        assert!(refused.error.unwrap().message.contains("remote_caller"));
        assert!(!front.dispatch_authorized(valid.clone()).await.ok);
        assert!(!front.remote_app_call(valid.clone(), true).await.ok);
        assert_eq!(
            call(request(chair, "east", &repo))
                .await
                .error
                .unwrap()
                .code,
            codes::NOT_PRESIDING
        );
        assert_eq!(
            call(request("claude-worker", "west", &repo))
                .await
                .error
                .unwrap()
                .code,
            codes::NOT_CHAIRING
        );
        let denied = call(request(chair, "west", dir.path()))
            .await
            .error
            .unwrap();
        assert!(denied.message.contains("trusted_repos"), "{denied:?}");
        assert!(lock(&audits).is_empty());
        let reply = call(valid).await;
        assert!(reply.ok, "{reply:?}");
        let log = lock(&audits);
        assert_eq!(log.len(), 3, "{log:?}");
        assert!(
            log.iter()
                .all(|event| event.from == Address::senator(&chair.parse().unwrap()))
        );
        assert_eq!(log[0].meta["hosted_lifecycle"][0], "started");
        assert!(log[1].meta.contains_key(senate_core::DutyPayload::META_KEY));
        assert_eq!(log[2].kind, Kind::Request);
        assert_eq!(log[2].body, "Run release tests");
    }
    Ok(())
}

#[tokio::test]
async fn receivers_refuse_agent_spawns_before_local_authorization() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::start().await;
    hub.allow_agent_spawns_on("studio");
    let node = super::super::node_mode::FrontNode::new(
        Arc::new(test_front(dir.path()).await),
        "studio".into(),
    );
    let mut request = spawn(Some("studio"), SessionSelector::default());
    if let Request::Spawn { prompt, cwd, .. } = &mut request {
        *cwd = ipc::SpawnDirectory::Worktree {
            repo: dir.path().join("untrusted"),
            name: "probe".into(),
            base: None,
            branch: None,
        };
        *prompt = Some("Do not post this as the person".into());
    }
    for reply in [
        node.call(request.clone(), false, true).await.unwrap(),
        hub.front
            .node_up_call("laptop", request, false, true)
            .await
            .unwrap(),
    ] {
        let error = reply.error.unwrap();
        assert_eq!(error.code, codes::NOT_A_PERSON);
        assert!(error.message.contains("receiving machine"));
    }
    assert!(node.sessions().await.sessions.is_empty());
}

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
    assert!(node.call(Request::Status, false, true).await.is_err());
    // A timeline stream of a session it does not have is refused.
    let (hub_end, node_end) = tokio::io::duplex(4096);
    node.stream(
        NodeStreamTarget::TimelineWatch {
            session_id: "nowhere".into(),
            after: 0,
            gzip: false,
        },
        NodeStreamConn::new(Box::new(node_end)),
    )
    .await;
    let refused = node::await_ready(
        hub_end,
        &NodeStreamTarget::TimelineWatch {
            session_id: "nowhere".into(),
            after: 0,
            gzip: false,
        },
    )
    .await
    .err()
    .unwrap();
    assert!(refused.contains("no registered session"), "{refused}");
}

// ---- a node's way to its control plane's Senate server -----------------

/// What a control plane's Senate server was asked through `node_api`.
type Asked = Arc<Mutex<Vec<(String, String, bool)>>>;

/// A Senate server in the control plane's process: `/v1/me` answers at
/// once, `/v1/stream` sends what `events` gives it, as it comes.
fn senate_server(
    events: tokio::sync::mpsc::Receiver<&'static str>,
) -> (crate::client::LocalTransport, Asked) {
    let asked = Asked::default();
    let events = Arc::new(tokio::sync::Mutex::new(Some(events)));
    let seen = asked.clone();
    let transport: crate::client::LocalTransport = Arc::new(move |request: reqwest::Request| {
        let (seen, events) = (seen.clone(), events.clone());
        Box::pin(async move {
            lock(&seen).push((
                request.method().to_string(),
                request.url().path().to_owned(),
                request
                    .headers()
                    .contains_key(reqwest::header::AUTHORIZATION),
            ));
            let response = if request.url().path() == "/v1/stream" {
                let events = events.lock().await.take().expect("one stream");
                let body = futures::stream::unfold(events, |mut events| async move {
                    let next = events.recv().await?;
                    Some((Ok::<_, std::io::Error>(bytes::Bytes::from(next)), events))
                });
                http::Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(reqwest::Body::wrap_stream(body))
            } else {
                http::Response::builder()
                    .status(200)
                    .header("content-type", "application/json")
                    .body(reqwest::Body::from(r#"{"echo":true}"#))
            };
            Ok(response.map_err(std::io::Error::other)?.into())
        })
    });
    (transport, asked)
}

/// A node's daemon reaches the control plane's Senate server over its
/// mutually authenticated connection: a request, its credential left out;
/// an event stream, each event as it is sent; nothing outside the API, and
/// nothing for a device without the node grant.
#[tokio::test]
async fn machines_a_node_reaches_the_control_planes_senate_api_and_its_streams_over_mtls() {
    let (events, inbox) = tokio::sync::mpsc::channel(4);
    let (server, asked) = senate_server(inbox);
    let hub = Hub::start_with(Some(server)).await;
    let (_, client) = hub.device(
        "laptop",
        Scopes {
            node: true,
            ..Scopes::default()
        },
    );
    let transport = crate::remote::node_api::transport(client);
    let http = reqwest::Client::new();

    let me = http
        .get("http://studio.node.invalid/v1/me")
        .bearer_auth("the-node-must-not-send-this")
        .build()
        .unwrap();
    let response = within(transport(me)).await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), r#"{"echo":true}"#);
    assert_eq!(
        lock(&asked).last().cloned(),
        Some(("GET".into(), "/v1/me".into(), false))
    );

    let stream = http
        .get("http://studio.node.invalid/v1/stream")
        .header("accept", "text/event-stream")
        .build()
        .unwrap();
    let mut response = within(transport(stream)).await.unwrap();
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    events.send("data: one\n\n").await.unwrap();
    assert_eq!(
        within(response.chunk()).await.unwrap().as_deref(),
        Some(&b"data: one\n\n"[..])
    );
    events.send("data: two\n\n").await.unwrap();
    assert_eq!(
        within(response.chunk()).await.unwrap().as_deref(),
        Some(&b"data: two\n\n"[..])
    );
    drop(events);
    assert_eq!(within(response.chunk()).await.unwrap(), None);

    let outside = http
        .get("http://studio.node.invalid/admin")
        .build()
        .unwrap();
    let response = within(transport(outside)).await.unwrap();
    assert_eq!(response.status(), 403);
    assert!(!lock(&asked).iter().any(|(_, path, _)| path == "/admin"));

    let (_, app) = hub.device(
        "phone",
        Scopes {
            app_read: true,
            ..Scopes::default()
        },
    );
    let refused = within(crate::remote::node_api::transport(app)(
        http.get("http://studio.node.invalid/v1/me")
            .build()
            .unwrap(),
    ))
    .await
    .unwrap_err();
    assert!(refused.to_string().contains("no node grant"), "{refused}");
}

// ---- a daemon in node mode ----------------------------------------------

/// A compute node (`laptop`, a daemon's own front) connected to the
/// control plane `hub`: its front, its link, and the sender that stops it.
async fn node_daemon(
    hub: &Hub,
    dir: &std::path::Path,
) -> (
    Arc<Front>,
    Arc<super::super::node_mode::HubLink>,
    watch::Sender<bool>,
) {
    let (_, client) = hub.device(
        "laptop",
        Scopes {
            node: true,
            ..Scopes::default()
        },
    );
    let link = Arc::new(super::super::node_mode::HubLink::new(
        "studio".into(),
        client.clone(),
    ));
    let mut front = test_front_with(dir, "laptop", None).await;
    front.hub = Some(link.clone());
    let front = Arc::new(front);
    let (stop, shutdown) = watch::channel(false);
    let handler = Arc::new(super::super::node_mode::FrontNode::new(
        front.clone(),
        "studio".into(),
    ));
    let connector = NodeConnector::new(client, handler)
        .with_status(link.connected.clone())
        .with_backoff(Duration::from_millis(50), Duration::from_millis(200));
    tokio::spawn(connector.run(shutdown));
    (front, link, stop)
}

async fn until_linked(link: &super::super::node_mode::HubLink, up: bool) {
    tokio::time::timeout(WAIT, async {
        while link.connected.load(std::sync::atomic::Ordering::SeqCst) != up {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for the link to be {up}"));
}

async fn ask_node<T: serde::de::DeserializeOwned>(front: &Arc<Front>, request: Request) -> T {
    let reply = Box::pin(front.dispatch_authorized(request)).await;
    assert!(reply.ok, "{reply:?}");
    serde_json::from_value(reply.result.unwrap()).unwrap()
}

fn local_session(front: &Front, id: &str) {
    front
        .primary()
        .store
        .upsert_session(&crate::state::SessionUpsert {
            session_id: id.into(),
            cwd: PathBuf::from("/laptop/work"),
            git_root: None,
            branch: None,
            inferred_committee: None,
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            ancestor_pids: Vec::new(),
            runtime: crate::session::Runtime::Claude,
            agent: "claude".parse().unwrap(),
            agent_source: crate::agent::AgentSource::Session,
        })
        .unwrap();
}

/// On a node's own socket, what is every machine's or another's goes to
/// the control plane, what is the node's stays with no hop, and what the
/// control plane sent never goes back to it.
#[tokio::test]
async fn machines_a_node_routes_every_machines_requests_through_its_control_plane() {
    let hub = Hub::start().await;
    let desk = TestNode::new();
    let (_desk, _desk_stop) = hub.connect("desk", desk.clone());
    let dir = tempfile::tempdir().unwrap();
    let (laptop, link, _stop) = node_daemon(&hub, dir.path()).await;
    hub.until("both nodes online", |hub| {
        hub.front.machines().online("desk") && hub.front.machines().online("laptop")
    })
    .await;
    until_linked(&link, true).await;
    local_session(&laptop, "laptop-session-1");

    // Every machine's sessions, each with its machine.
    let sessions: SessionsReply = ask_node(&laptop, Request::Sessions).await;
    let theirs = sessions
        .rows
        .iter()
        .find(|row| row.session_id == "node-session-1")
        .expect("desk's session through the control plane");
    assert_eq!(theirs.machine.as_deref(), Some("desk"));
    let machines: MachinesReply = ask_node(&laptop, Request::Machines).await;
    let names: Vec<_> = machines.machines.iter().map(|m| m.name.as_str()).collect();
    assert!(names.contains(&"studio") && names.contains(&"desk") && names.contains(&"laptop"));
    assert!(machines.machines.iter().all(|m| m.online));
    assert_eq!(machines.local, "laptop");
    assert!(
        machines
            .machines
            .iter()
            .any(|m| m.name == "studio" && m.is_local)
    );

    // A session another machine has: through the control plane to it.
    let timeline = Request::Timeline {
        session_id: "node-session-1".into(),
        direction: Default::default(),
        cursor: None,
        limit: None,
    };
    let reply: serde_json::Value = ask_node(&laptop, timeline).await;
    assert_eq!(reply["from"], "macbook");
    assert_eq!(desk.calls().len(), 1);
    // This machine's own: here, no hop.
    let mine = Request::Timeline {
        session_id: "laptop-session-1".into(),
        direction: Default::default(),
        cursor: None,
        limit: None,
    };
    let _ = Box::pin(laptop.dispatch_authorized(mine)).await;
    assert_eq!(
        desk.calls().len(),
        1,
        "a local session's timeline left the node"
    );

    // A person's spawn on another machine; an agent's only where allowed.
    let reply: serde_json::Value =
        ask_node(&laptop, spawn(Some("desk"), SessionSelector::default())).await;
    assert_eq!(reply["on"], "macbook");
    let (_, verified, caller_is_agent) = desk.calls().last().cloned().unwrap();
    assert!(verified && !caller_is_agent);
    local_session(&laptop, "agent-on-studio");
    let refused = Box::pin(laptop.dispatch_authorized(spawn(Some("desk"), agent()))).await;
    assert_eq!(refused.error.unwrap().code, codes::NOT_A_PERSON);
    hub.allow_agent_spawns_on("desk");
    let _: serde_json::Value = ask_node(&laptop, spawn(Some("desk"), agent())).await;
    let (forwarded, verified, caller_is_agent) = desk.calls().last().cloned().unwrap();
    assert!(!verified && caller_is_agent);
    assert!(matches!(forwarded, Request::Spawn {
        remote_caller: Some(ipc::RemoteSpawnCaller::Session { senator, .. }), session, ..
    } if senator.as_str() == "claude" && session == SessionSelector::default()));

    // What the control plane sends is served here, never sent back.
    let from_hub = super::super::node_mode::FrontNode::new(laptop.clone(), "studio".into());
    let reply = from_hub
        .call(Request::Sessions, false, false)
        .await
        .unwrap();
    let here: SessionsReply = serde_json::from_value(reply.result.unwrap()).unwrap();
    assert!(
        here.rows
            .iter()
            .all(|row| row.session_id != "node-session-1")
    );

    // The node says where it is.
    let status = laptop.status().unwrap().node.unwrap();
    assert_eq!(
        (
            status.hub.as_str(),
            status.machine.as_str(),
            status.connected
        ),
        ("studio", "laptop", true)
    );
}

/// When the control plane goes, the node goes on with its own: its
/// sessions listed as its own, the control plane shown not connected;
/// when it comes back, the node connects again on its own.
#[tokio::test]
async fn machines_a_node_goes_on_alone_while_its_control_plane_is_gone_and_reconnects() {
    let hub = Hub::start().await;
    let desk = TestNode::new();
    let (_desk, _desk_stop) = hub.connect("desk", desk.clone());
    let dir = tempfile::tempdir().unwrap();
    let (laptop, link, _stop) = node_daemon(&hub, dir.path()).await;
    hub.until("the laptop online", |hub| {
        hub.front.machines().online("laptop") && hub.front.machines().online("desk")
    })
    .await;
    until_linked(&link, true).await;
    let at = link.client.at();

    // The control plane goes.
    hub._stop.send(true).unwrap();
    until_linked(&link, false).await;
    let sessions: SessionsReply = ask_node(&laptop, Request::Sessions).await;
    assert!(
        sessions
            .rows
            .iter()
            .all(|row| row.machine.as_deref() == Some("laptop"))
    );
    let machines: MachinesReply = ask_node(&laptop, Request::Machines).await;
    let studio = machines
        .machines
        .iter()
        .find(|m| m.name == "studio")
        .unwrap();
    assert!(!studio.online);
    assert!(
        machines
            .machines
            .iter()
            .any(|m| m.name == "laptop" && m.online)
    );
    let spawned =
        Box::pin(laptop.dispatch_authorized(spawn(Some("desk"), SessionSelector::default()))).await;
    assert_eq!(spawned.error.unwrap().code, codes::MACHINE_OFFLINE);
    assert!(!laptop.status().unwrap().node.unwrap().connected);

    // It comes back at the same address: the node connects again.
    let listener = tokio::net::TcpListener::bind(at).await.unwrap();
    let (_again, shutdown) = watch::channel(false);
    tokio::spawn(
        hub.service
            .clone()
            .serve(listener, hub.front.clone(), shutdown),
    );
    until_linked(&link, true).await;
    hub.until("the laptop back", |hub| {
        hub.front.machines().online("laptop")
    })
    .await;
}

/// A node reaches its control plane at a fallback address when the paired
/// one does not answer.
#[tokio::test]
async fn machines_a_node_reaches_its_control_plane_at_a_fallback_address() {
    let hub = Hub::start().await;
    let (_, client) = hub.device(
        "laptop",
        Scopes {
            node: true,
            ..Scopes::default()
        },
    );
    let at = client.at();
    let closed = {
        let spare = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        spare.local_addr().unwrap()
    };
    let client = client
        .with_endpoint(closed)
        .with_fallbacks(vec!["nowhere.invalid:1".into(), at.to_string()]);
    let transport = crate::remote::node_api::transport(client);
    let me = reqwest::Client::new()
        .get("http://studio.node.invalid/v1/me")
        .build()
        .unwrap();
    // The control plane's server (unreachable in this fixture) answers
    // through it: reached, whatever the server said.
    let response = within(transport(me)).await.unwrap();
    assert!(response.status().as_u16() >= 200);
}

/// A compute node forwards a person's `Docket` request to the control plane
/// in one hop (avoiding N per-committee `node_api` handshakes) and refuses
/// agent callers.
#[tokio::test]
async fn machines_node_docket_forwards_to_hub_for_person_and_blocks_agents() {
    let transport: crate::client::LocalTransport = Arc::new(|request: reqwest::Request| {
        Box::pin(async move {
            let body = match request.url().path() {
                "/v1/me" => serde_json::json!({
                    "name": "wendell",
                    "person": "wendell",
                    "role": "person",
                    "committees": [],
                    "agents": [],
                    "private": []
                })
                .to_string(),
                _ => "{}".into(),
            };
            let response = http::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(reqwest::Body::from(body))
                .map_err(std::io::Error::other)?;
            Ok(response.into())
        })
    });
    let hub = Hub::start_with(Some(transport)).await;
    let dir = tempfile::tempdir().unwrap();
    let (laptop, link, _stop) = node_daemon(&hub, dir.path()).await;
    until_linked(&link, true).await;

    let reply: crate::ipc::DocketReply = ask_node(
        &laptop,
        Request::Docket {
            session: SessionSelector::default(),
            committee: None,
        },
    )
    .await;
    assert!(reply.senates.is_empty());

    let denied = hub
        .front
        .node_up_call(
            "laptop",
            Request::Docket {
                session: SessionSelector::default(),
                committee: None,
            },
            false,
            true,
        )
        .await;
    assert!(
        denied.is_err(),
        "agents must not call hub Docket: {denied:?}"
    );
}

/// A locally paused hosted session whose seat was unseated on the server is
/// pruned from `hosted_paused` and stops appearing as paused/active in both
/// `Sessions` and `Roster`.
#[tokio::test]
async fn machines_unseated_paused_session_is_pruned_from_sessions_and_roster() {
    let unseated_agent: SenatorName = "agy-b794c8dd-d30a-4daa-ad4f-a4dd393b79f4".parse().unwrap();
    let stayed_agent: SenatorName = "agy-11111111-1111-4111-8111-111111111111".parse().unwrap();
    let committee = CommitteeId::new("webway").unwrap();

    let seat_path = senate_core::api::committee_seat_path(&committee);
    let unseated_name = unseated_agent.to_string();
    let stayed_name = stayed_agent.to_string();
    let transport: crate::client::LocalTransport = Arc::new(move |request: reqwest::Request| {
        let seat_path = seat_path.clone();
        let unseated_name = unseated_name.clone();
        let stayed_name = stayed_name.clone();
        Box::pin(async move {
            let path = request.url().path();
            let senator_q = request
                .url()
                .query_pairs()
                .find(|(k, _)| k == "senator")
                .map(|(_, v)| v.into_owned());
            let (status, body) = if path == "/v1/me" {
                (
                    200,
                    serde_json::json!({
                        "name": "wendell",
                        "person": "wendell",
                        "role": "person",
                        "committees": ["webway"],
                        "agents": [],
                        "private": []
                    })
                    .to_string(),
                )
            } else if path == "/v1/committee-aliases" || path == "/v1/aliases" {
                (200, "{}".into())
            } else if path == "/v1/committees/webway/presence" {
                (200, r#"{"agents":[],"head":1,"duties":{}}"#.into())
            } else if path == "/v1/committees/webway/chair" {
                (404, r#"{"error":"no chair"}"#.into())
            } else if path == "/v1/committees/webway/threads" {
                (
                    200,
                    serde_json::to_string(&senate_core::api::ThreadsPage {
                        head: senate_core::Seq(1),
                        threads: Vec::new(),
                    })
                    .unwrap(),
                )
            } else if path == seat_path && senator_q.as_deref() == Some(unseated_name.as_str()) {
                (200, r#"{"unseated":true}"#.into())
            } else if path == seat_path && senator_q.as_deref() == Some(stayed_name.as_str()) {
                (200, r#"{"unseated":false}"#.into())
            } else {
                (404, "{}".into())
            };
            let response = http::Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(reqwest::Body::from(body))
                .map_err(std::io::Error::other)?;
            Ok(response.into())
        })
    });

    let dir = tempfile::tempdir().unwrap();
    let front = test_front_with(dir.path(), "macbook", Some(transport)).await;
    let shared = front.primary();

    for (sid, agent) in [
        ("agy:b794c8dd-d30a-4daa-ad4f-a4dd393b79f4", &unseated_agent),
        ("agy:11111111-1111-4111-8111-111111111111", &stayed_agent),
    ] {
        let upsert = crate::state::SessionUpsert {
            session_id: sid.into(),
            cwd: dir.path().to_path_buf(),
            git_root: None,
            branch: None,
            inferred_committee: None,
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            ancestor_pids: Vec::new(),
            runtime: crate::session::Runtime::Agy,
            agent: agent.clone(),
            agent_source: crate::agent::AgentSource::Session,
        };
        let model = crate::ipc::HostedModel::default();
        shared
            .store
            .register_hosted_session(
                &upsert,
                &senate_core::EventId::new(),
                &committee,
                crate::state::HostedRegistration {
                    cursor: None,
                    model: &model,
                    review_mode: None,
                    private_codex: false,
                    project: crate::state::HostedProject {
                        trusted_common: None,
                        worktree: None,
                    },
                },
            )
            .unwrap();
        shared
            .store
            .set_session_state(sid, crate::session::SessionState::Ended)
            .unwrap();
        shared
            .store
            .mark_paused(agent, &committee, chrono::Utc::now(), None)
            .unwrap();
    }

    let sessions = shared.on_sessions(false).await.unwrap();
    let unseated_row = sessions
        .rows
        .iter()
        .find(|r| r.primary == unseated_agent)
        .unwrap();
    let stayed_row = sessions
        .rows
        .iter()
        .find(|r| r.primary == stayed_agent)
        .unwrap();
    assert!(!unseated_row.paused && !unseated_row.is_active());
    assert!(stayed_row.paused && stayed_row.is_active());
    assert!(shared.store.paused(&unseated_agent).unwrap().is_none());
    assert!(shared.store.paused(&stayed_agent).unwrap().is_some());

    let roster = shared.on_roster().await.unwrap();
    let webway = roster.iter().find(|c| c.committee == committee).unwrap();
    assert!(
        !webway
            .members
            .iter()
            .any(|m| m.senator == unseated_agent && m.active),
        "unseated paused member must not appear active in roster: {:?}",
        webway.members
    );
    assert!(
        webway
            .members
            .iter()
            .any(|m| m.senator == stayed_agent && m.active),
        "still-seated paused member should stay active in roster: {:?}",
        webway.members
    );
}

// ---- bandwidth: pooled, gzipped, quiet when idle, one hop ---------------

/// A Senate server in the control plane's process: `/v1/big` answers with
/// a large JSON body, anything else with a small one; what it was asked is
/// kept.
fn json_server(big: Vec<u8>) -> (crate::client::LocalTransport, Asked) {
    let asked = Asked::default();
    let seen = asked.clone();
    let transport: crate::client::LocalTransport = Arc::new(move |request: reqwest::Request| {
        let (seen, big) = (seen.clone(), big.clone());
        Box::pin(async move {
            lock(&seen).push((
                request.method().to_string(),
                request.url().path().to_owned(),
                request
                    .headers()
                    .contains_key(reqwest::header::AUTHORIZATION),
            ));
            let body = if request.url().path() == "/v1/big" {
                big
            } else {
                br#"{"echo":true}"#.to_vec()
            };
            let response = http::Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(reqwest::Body::from(body))
                .map_err(std::io::Error::other)?;
            Ok(response.into())
        })
    });
    (transport, asked)
}

fn big_json() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "threads": (0..2000).map(|i| serde_json::json!({
            "seq": i, "title": "a thread on the committee", "state": "active"
        })).collect::<Vec<_>>()
    }))
    .unwrap()
}

/// Requests a node's daemon makes one after another, `GET` and `POST`
/// alike, a large body included, go on one pooled connection over the
/// control plane's real mutually authenticated listener; the large body
/// arrives whole.
#[tokio::test]
async fn machines_a_nodes_api_requests_share_one_pooled_connection_over_mtls() {
    let big = big_json();
    let (server, asked) = json_server(big.clone());
    let hub = Hub::start_with(Some(server)).await;
    let (_, client) = hub.device(
        "laptop",
        Scopes {
            node: true,
            ..Scopes::default()
        },
    );
    let (transport, pool) = crate::remote::node_api::pooled_transport(client);
    let http = reqwest::Client::new();
    for path in ["/v1/me", "/v1/big", "/v1/me", "/v1/big"] {
        let request = http
            .get(format!("http://studio.node.invalid{path}"))
            .bearer_auth("the-node-must-not-send-this")
            .build()
            .unwrap();
        let response = within(transport(request)).await.unwrap();
        assert_eq!(response.status(), 200);
        let body = response.bytes().await.unwrap();
        if path == "/v1/big" {
            assert_eq!(body.as_ref(), big.as_slice());
        } else {
            assert_eq!(body.as_ref(), br#"{"echo":true}"#);
        }
    }
    let post = http
        .post("http://studio.node.invalid/v1/committees/c/messages")
        .body("hello")
        .build()
        .unwrap();
    assert_eq!(within(transport(post)).await.unwrap().status(), 200);
    let outside = http
        .get("http://studio.node.invalid/admin")
        .build()
        .unwrap();
    assert_eq!(within(transport(outside)).await.unwrap().status(), 403);
    assert_eq!(pool.opened(), 1, "every request after the first reused it");
    let asked = lock(&asked).clone();
    assert_eq!(asked.len(), 5, "{asked:?}");
    assert!(asked.iter().all(|(_, _, auth)| !auth));
    assert_eq!(asked[4].0, "POST");
}

/// Each body a Senate server got, and whether a node-only header came
/// with it.
type Echoed = Arc<Mutex<Vec<(Vec<u8>, bool)>>>;

/// A Senate server that answers each request with its own body, and
/// records each body and whether a node-only header reached it.
fn echo_server() -> (crate::client::LocalTransport, Echoed) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen.clone();
    let transport: crate::client::LocalTransport = Arc::new(move |request: reqwest::Request| {
        let recorded = recorded.clone();
        Box::pin(async move {
            let body = request
                .body()
                .and_then(|body| body.as_bytes())
                .unwrap_or_default()
                .to_vec();
            let internal = request
                .headers()
                .keys()
                .any(|name| name.as_str().starts_with("x-senate-node-req"));
            lock(&recorded).push((body.clone(), internal));
            let response = http::Response::builder()
                .status(200)
                .body(reqwest::Body::from(body))
                .map_err(std::io::Error::other)?;
            Ok(response.into())
        })
    });
    (transport, seen)
}

/// A node's large request bodies (a checkpoint's files) go gzipped over its
/// pooled connection once the control plane said on it that it reads that:
/// the first request on a connection goes plain. The server gets each body
/// whole and plain, and never the node's own headers.
#[tokio::test]
async fn machines_a_nodes_large_api_bodies_go_gzipped_after_the_control_planes_word() {
    let (server, seen) = echo_server();
    let hub = Hub::start_with(Some(server)).await;
    let (_, client) = hub.device(
        "laptop",
        Scopes {
            node: true,
            ..Scopes::default()
        },
    );
    let (transport, pool) = crate::remote::node_api::pooled_transport(client);
    let http = reqwest::Client::new();
    let checkpoint = serde_json::to_vec(&serde_json::json!({
        "progress": "## Done\n- packed node frames\n".repeat(300),
        "decisions": "- raw gzip, not base64\n".repeat(300),
    }))
    .unwrap();
    for (round, gzipped) in [(1, 0), (2, 1), (3, 2)] {
        let post = http
            .post("http://studio.node.invalid/v1/committees/c/checkpoints")
            .body(checkpoint.clone())
            .build()
            .unwrap();
        let response = within(transport(post)).await.unwrap();
        assert_eq!(response.status(), 200);
        assert!(
            response
                .headers()
                .keys()
                .all(|name| !name.as_str().starts_with("x-senate-node-req")),
            "the control plane's word stays between it and the node"
        );
        assert_eq!(
            response.bytes().await.unwrap().as_ref(),
            checkpoint.as_slice()
        );
        assert_eq!(pool.gzipped(), gzipped, "after request {round}");
    }
    // A small body is not worth it.
    let small = http
        .post("http://studio.node.invalid/v1/committees/c/messages")
        .body("hello")
        .build()
        .unwrap();
    assert_eq!(within(transport(small)).await.unwrap().status(), 200);
    assert_eq!(pool.gzipped(), 2);
    assert_eq!(pool.opened(), 1);
    let seen = lock(&seen).clone();
    assert_eq!(seen.len(), 4);
    assert!(
        seen[..3]
            .iter()
            .all(|(body, internal)| body == &checkpoint && !internal)
    );
    assert_eq!(seen[3], (b"hello".to_vec(), false));
}

/// A control plane from before pooled connections (protocol v7) closes on
/// the call; its node then sends each request on a connection of its own,
/// as before, and answers the same.
#[tokio::test]
async fn machines_a_node_falls_back_to_one_connection_a_request_for_a_v7_control_plane() {
    let big = big_json();
    let (server, asked) = json_server(big.clone());
    let hub = Hub::start_with(Some(server)).await;
    hub.service.speak_at_most(7);
    let (_, client) = hub.device(
        "laptop",
        Scopes {
            node: true,
            ..Scopes::default()
        },
    );
    let (transport, pool) = crate::remote::node_api::pooled_transport(client);
    let http = reqwest::Client::new();
    for path in ["/v1/me", "/v1/big", "/v1/me"] {
        let request = http
            .get(format!("http://studio.node.invalid{path}"))
            .build()
            .unwrap();
        let response = within(transport(request)).await.unwrap();
        assert_eq!(response.status(), 200);
        let body = response.bytes().await.unwrap();
        if path == "/v1/big" {
            assert_eq!(body.as_ref(), big.as_slice());
        }
    }
    assert_eq!(pool.opened(), 0);
    assert_eq!(lock(&asked).len(), 3);
    // A large body goes plain to it, as ever.
    let post = http
        .post("http://studio.node.invalid/v1/committees/c/checkpoints")
        .body(big.clone())
        .build()
        .unwrap();
    assert_eq!(within(transport(post)).await.unwrap().status(), 200);
    assert_eq!(pool.gzipped(), 0);

    // Its tunnel still comes up: a v7 control plane reads the hello's
    // `packed` as nothing it knows, and never sends `pack_sessions`.
    let node = TestNode::new();
    let (_device, _stop) = hub.connect("macbook", node);
    hub.until("the node online", |hub| {
        hub.front.machines().online("macbook")
    })
    .await;
}

/// A node of this build with a control plane of this build and with one
/// of v8 (`binary_pack` unread): either way its large reply, listing and
/// timeline arrive whole; gzipped whole frames and timelines only with
/// this build's, base64-packed listings and plain timelines with v8's.
#[tokio::test]
async fn machines_a_node_packs_whole_frames_only_for_a_control_plane_that_reads_them() {
    for v8 in [false, true] {
        let hub = Hub::start().await;
        hub.front.machines().as_v8.store(v8, Ordering::Relaxed);
        let node = TestNode::new();
        let (_device, _stop) = hub.connect("macbook", node.clone());
        hub.until("the node online", |hub| {
            hub.front.machines().online("macbook")
        })
        .await;
        let registry = hub.front.machines().clone();
        assert_eq!(registry.binary_pack("macbook"), !v8);

        // A large reply up.
        let page: serde_json::Value = hub
            .ask(Request::Timeline {
                session_id: "node-session-1".into(),
                direction: Default::default(),
                cursor: None,
                limit: Some(400),
            })
            .await;
        assert_eq!(page["items"].as_array().unwrap().len(), 400);
        assert_eq!(page["items"][399], "timeline item 399 on the node");

        // A large listing up, packed one way or the other once the node
        // heard the control plane's word.
        let mut round = 0;
        while registry.packed_read.load(Ordering::Relaxed) == 0 {
            round += 1;
            assert!(round < 50, "no packed listing arrived");
            let mut rows: Vec<SessionRow> = (0..40)
                .map(|i| {
                    let mut row = row(&format!("s-{i}"), "claude-node-1", "docs");
                    row.title = Some(format!("change {round}"));
                    row
                })
                .collect();
            rows.push(row("node-session-1", "claude-node-1", "docs"));
            lock(&node.sessions).sessions = rows;
            node.changes.notify_one();
            let want = format!("change {round}");
            hub.until("the change", |hub| {
                hub.front
                    .machines()
                    .sessions()
                    .0
                    .first()
                    .and_then(|row| row.title.as_deref())
                    == Some(want.as_str())
            })
            .await;
        }
        assert_eq!(
            registry.binary_read.load(Ordering::Relaxed) > 0,
            !v8,
            "gzipped whole frames only with this build's control plane"
        );

        // A timeline on the control plane's own socket: gzipped from the
        // node only when it asked, plain lines to its client either way.
        let (client, served) = tokio::io::duplex(1 << 20);
        let (served_read, served_write) = tokio::io::split(served);
        let (_running, shutdown) = watch::channel(false);
        let front = hub.front.clone();
        let relay = tokio::spawn(async move {
            front
                .node_timeline_watch(
                    "node-session-1",
                    5,
                    tokio::io::BufReader::new(served_read),
                    served_write,
                    shutdown,
                )
                .await
        });
        let mut client = tokio::io::BufReader::new(client);
        let mut lines = Vec::new();
        for _ in 0..4 {
            let mut line = String::new();
            within(client.read_line(&mut line)).await.unwrap();
            lines.push(line);
        }
        assert_eq!(
            lines,
            [
                "{\"after\":5}\n".to_owned(),
                "{\"line\":2}\n".to_owned(),
                big_line(3),
                big_line(4)
            ]
        );
        drop(client);
        assert_eq!(within(relay).await.unwrap(), Some(()));
        let asked = lock(&node.streams).clone();
        assert!(asked.contains(&NodeStreamTarget::TimelineWatch {
            session_id: "node-session-1".into(),
            after: 5,
            gzip: !v8,
        }));
    }
}

/// A node with nothing going on sends no listing when only the clock in
/// `typed_secs_ago` moved; a real change goes, packed once the control
/// plane said it reads that; the control plane ages what it holds.
#[tokio::test]
async fn machines_an_idle_node_sends_no_listing_and_a_change_goes_packed_over_mtls() {
    let hub = Hub::start().await;
    let node = TestNode::new();
    // Each fixture row has a host id of its own: made once.
    let base: Vec<SessionRow> = (0..40)
        .map(|i| row(&format!("idle-{i}"), "claude-node-1", "docs"))
        .collect();
    let rows = |typed: u64, title: &str| -> Vec<SessionRow> {
        base.iter()
            .cloned()
            .map(|mut row| {
                row.title = Some(title.to_owned());
                row.typed_secs_ago = Some(typed);
                row
            })
            .collect()
    };
    lock(&node.sessions).sessions = rows(5, "first");
    let (_device, _stop) = hub.connect("macbook", node.clone());
    hub.until("the node online", |hub| {
        hub.front.machines().online("macbook")
    })
    .await;
    let registry = hub.front.machines().clone();
    let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);

    // A real change goes; once `pack_sessions` reached the node, packed.
    let mut round = 0;
    while read(&registry.packed_read) == 0 {
        round += 1;
        assert!(round < 50, "no packed listing arrived");
        lock(&node.sessions).sessions = rows(5, &format!("change {round}"));
        node.changes.notify_one();
        let want = format!("change {round}");
        hub.until("the change", |hub| {
            hub.front.machines().sessions().0[0].title.as_deref() == Some(want.as_str())
        })
        .await;
    }

    // Only the typed clock moves: nothing is sent.
    let before = read(&registry.listings_read);
    for typed in [5, 6, 6, 7] {
        lock(&node.sessions).sessions = rows(typed, &format!("change {round}"));
        node.changes.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        read(&registry.listings_read),
        before,
        "an idle node sent a listing"
    );

    // The control plane ages what it last heard.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let aged = hub.front.machines().sessions().0[0].typed_secs_ago.unwrap();
    assert!(aged >= 6, "{aged}");

    // A keystroke is a change.
    lock(&node.sessions).sessions = rows(0, &format!("change {round}"));
    node.changes.notify_one();
    hub.until("the keystroke", |hub| {
        hub.front.machines().sessions().0[0].typed_secs_ago == Some(0)
            || hub.front.machines().sessions().0[0].typed_secs_ago == Some(1)
    })
    .await;
    assert_eq!(read(&registry.listings_read), before + 1);
}

/// A node's person asks for the roster and the aliases in one hop to the
/// control plane (its own Senate requests, per committee, would each cross
/// to it), with the node's own sessions and pauses merged in as they are
/// there; an agent's is refused; a control plane's refusal for a request it
/// does not serve a node is what leaves it to the node.
#[tokio::test]
async fn machines_node_roster_and_aliases_go_in_one_hop_with_its_own_sessions_merged() {
    let scribe: SenatorName = "claude-00000000-0000-4000-8000-000000000001"
        .parse()
        .unwrap();
    let live: SenatorName = "claude-00000000-0000-4000-8000-000000000002"
        .parse()
        .unwrap();
    let resting: SenatorName = "agy-00000000-0000-4000-8000-000000000003".parse().unwrap();
    let committee = CommitteeId::new("webway").unwrap();
    let scribe_name = scribe.to_string();
    let transport: crate::client::LocalTransport = Arc::new(move |request: reqwest::Request| {
        let scribe_name = scribe_name.clone();
        Box::pin(async move {
            let (status, body) = match request.url().path() {
                "/v1/me" => (
                    200,
                    serde_json::json!({
                        "name": "wendell",
                        "person": "wendell",
                        "role": "person",
                        "committees": ["webway"],
                        "agents": [],
                        "private": []
                    })
                    .to_string(),
                ),
                "/v1/committee-aliases" => (
                    200,
                    serde_json::json!({ "webway": { "scribe": scribe_name } }).to_string(),
                ),
                "/v1/committees/webway/presence" => {
                    (200, r#"{"agents":[],"head":1,"duties":{}}"#.into())
                }
                "/v1/committees/webway/threads" => (
                    200,
                    serde_json::to_string(&senate_core::api::ThreadsPage {
                        head: senate_core::Seq(1),
                        threads: Vec::new(),
                    })
                    .unwrap(),
                ),
                _ => (404, r#"{"error":"not found"}"#.into()),
            };
            let response = http::Response::builder()
                .status(status)
                .header("content-type", "application/json")
                .body(reqwest::Body::from(body))
                .map_err(std::io::Error::other)?;
            Ok(response.into())
        })
    });
    let hub = Hub::start_with(Some(transport)).await;
    let dir = tempfile::tempdir().unwrap();
    let (laptop, link, _stop) = node_daemon(&hub, dir.path()).await;
    until_linked(&link, true).await;
    let shared = laptop.primary();
    let model = crate::ipc::HostedModel::default();
    for (sid, agent) in [
        ("claude:00000000-0000-4000-8000-000000000002", &live),
        ("agy:00000000-0000-4000-8000-000000000003", &resting),
    ] {
        let upsert = crate::state::SessionUpsert {
            session_id: sid.into(),
            cwd: dir.path().to_path_buf(),
            git_root: None,
            branch: None,
            inferred_committee: None,
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            ancestor_pids: Vec::new(),
            runtime: crate::session::Runtime::Claude,
            agent: agent.clone(),
            agent_source: crate::agent::AgentSource::Session,
        };
        shared
            .store
            .register_hosted_session(
                &upsert,
                &senate_core::EventId::new(),
                &committee,
                crate::state::HostedRegistration {
                    cursor: None,
                    model: &model,
                    review_mode: None,
                    private_codex: false,
                    project: crate::state::HostedProject {
                        trusted_common: None,
                        worktree: None,
                    },
                },
            )
            .unwrap();
    }
    let resting_id = "agy:00000000-0000-4000-8000-000000000003";
    shared
        .store
        .set_session_state(resting_id, crate::session::SessionState::Ended)
        .unwrap();
    shared
        .store
        .mark_paused(&resting, &committee, chrono::Utc::now(), None)
        .unwrap();
    // The node's own Senate is out of reach: only the hop answers.
    assert!(shared.on_roster().await.is_err());

    let roster: Vec<crate::ipc::RosterCommittee> = ask_node(&laptop, Request::Roster).await;
    let webway = roster.iter().find(|c| c.committee == committee).unwrap();
    let member = |senator: &SenatorName| {
        webway
            .members
            .iter()
            .find(|m| m.senator == *senator)
            .unwrap_or_else(|| panic!("{senator} missing: {:?}", webway.members))
    };
    assert_eq!(member(&scribe).display_name, "scribe");
    let paused = member(&resting);
    assert!(paused.active);
    assert_eq!(paused.session_state.as_deref(), Some("paused"));
    let running = member(&live);
    assert_eq!(
        running.session_id.as_deref(),
        Some("claude:00000000-0000-4000-8000-000000000002")
    );
    assert!(matches!(
        running.session_state.as_deref(),
        Some("idle" | "working")
    ));
    let mut sorted = webway.members.clone();
    sorted.sort_by(|a, b| a.senator.cmp(&b.senator));
    assert_eq!(sorted, webway.members);

    let aliases: senate_core::alias::KnownAliases = ask_node(&laptop, Request::Aliases).await;
    assert!(matches!(
        aliases,
        senate_core::alias::KnownAliases::Scoped(_)
    ));
    assert!(
        lock(&shared.display_aliases).is_some(),
        "the hop fills the cache"
    );

    for request in [Request::Roster, Request::Aliases] {
        let denied = hub.front.node_up_call("laptop", request, false, true).await;
        assert!(denied.is_err(), "an agent's must be refused: {denied:?}");
    }
    // What a control plane says of a request it does not serve a node,
    // as the node reads it: left to the node.
    let refused = hub
        .front
        .node_up_call("laptop", Request::Status, false, false)
        .await
        .unwrap_err();
    assert!(super::node_mode::not_served_for_a_node(&Reply::err(
        IpcError::bad_request(refused)
    )));
}

// ---- a session's drops and file reads, wherever it runs ----------------

/// A session of `front`'s own, working in `cwd`.
#[cfg(unix)]
fn session_in(front: &Front, id: &str, cwd: &std::path::Path) {
    front
        .primary()
        .store
        .upsert_session(&crate::state::SessionUpsert {
            session_id: id.into(),
            cwd: cwd.to_path_buf(),
            git_root: None,
            branch: None,
            inferred_committee: None,
            socket: None,
            token: None,
            claude_pid: None,
            transcript_path: None,
            ancestor_pids: Vec::new(),
            runtime: crate::session::Runtime::Claude,
            agent: "claude".parse().unwrap(),
            agent_source: crate::agent::AgentSource::Session,
        })
        .unwrap();
}

/// Drop `bytes` as `name` through `front` itself (its person's socket).
#[cfg(unix)]
async fn drop_through(
    front: &Front,
    session: &str,
    name: &str,
    bytes: &[u8],
) -> Result<String, IpcError> {
    let head = crate::transfer::DropHead {
        session_id: session.into(),
        name: name.into(),
        kind: crate::transfer::DropKind::File,
        wire_size: bytes.len() as u64,
        gzip: false,
    };
    let upload = front
        .admit_drop(head, super::super::session_drop::Routes::ANY)
        .await?;
    upload.receive(&mut &bytes[..]).await
}

/// Read `path` of `session` through `front` itself.
#[cfg(unix)]
async fn read_through(front: &Front, session: &str, path: &str) -> Result<Vec<u8>, IpcError> {
    let download = front
        .admit_read(
            session.into(),
            path.into(),
            None,
            true,
            super::super::session_drop::Routes::ANY,
        )
        .await?;
    let head = download.head().clone();
    let (mut near, mut far) = tokio::io::duplex(4096);
    let sending = async move {
        download.send(&mut far).await.unwrap();
        drop(far);
    };
    let (_, bytes) = tokio::join!(sending, crate::transfer::receive_bytes(&mut near, &head));
    bytes.map_err(|error| IpcError::bad_request(error.to_string()))
}

/// A phone drops to the control plane's own session, to a daemon node's
/// (two hops, spliced) and to a fixture node's, and reads them back; a
/// compute node drops and reads through its control plane, to it and to a
/// sibling node. Every hop keeps its own sandbox. Unix only: Windows hosts
/// have no drop directory (`host::paste` answers `Unsupported`) and the
/// sandbox escape below is a Unix symlink.
#[cfg(unix)]
#[tokio::test]
async fn machines_drops_and_reads_reach_a_session_wherever_it_runs() {
    let hub = Hub::start().await;
    let desk = TestNode::new();
    let (_desk, _desk_stop) = hub.connect("desk", desk.clone());
    let dir = tempfile::tempdir().unwrap();
    let (laptop, link, _stop) = node_daemon(&hub, &dir.path().join("laptop")).await;
    hub.until("both nodes online", |hub| {
        hub.front.machines().online("desk") && hub.front.machines().online("laptop")
    })
    .await;
    until_linked(&link, true).await;
    let studio_work = dir.path().join("studio-work");
    let laptop_work = dir.path().join("laptop-work");
    std::fs::create_dir_all(&studio_work).unwrap();
    std::fs::create_dir_all(&laptop_work).unwrap();
    std::fs::write(laptop_work.join("notes.md"), "# notes\n".repeat(400)).unwrap();
    std::os::unix::fs::symlink(hub.dir.path(), laptop_work.join("escape")).unwrap();
    session_in(&hub.front, "studio-1", &studio_work);
    session_in(&laptop, "laptop-1", &laptop_work);
    // The control plane lists the laptop's session.
    laptop.machines().publish();
    hub.until("the laptop's session listed", |hub| {
        hub.front.machines().find_session_node("laptop-1").is_some()
    })
    .await;

    let (_, phone) = hub.device(
        "phone",
        Scopes {
            app_read: true,
            app_control: true,
            ..Scopes::default()
        },
    );
    // One hop: the control plane's own session.
    let saved = within(phone.session_drop_bytes(
        "studio-1".into(),
        "shot.png".into(),
        &[9; 2048],
        false,
        |_, _| {},
    ))
    .await
    .unwrap();
    let studio_drops = hub.dir.path().join("home/drops/studio-1");
    assert!(
        std::path::Path::new(&saved).starts_with(studio_drops.canonicalize().unwrap())
            || std::path::Path::new(&saved).starts_with(&studio_drops),
        "{saved}"
    );
    assert_eq!(std::fs::read(&saved).unwrap(), vec![9; 2048]);
    // A folder, unpacked there.
    let folder = dir.path().join("Run.xcresult");
    std::fs::create_dir_all(folder.join("Data")).unwrap();
    std::fs::write(folder.join("Data/blob"), b"blob").unwrap();
    let prepared = crate::transfer::Prepared::from_path(&folder, |_| {}).unwrap();
    let mut seen = Vec::new();
    let saved = within(phone.session_drop_stream(
        "studio-1".into(),
        prepared,
        false,
        |sent, total| seen.push((sent, total)),
    ))
    .await
    .unwrap();
    assert_eq!(
        std::fs::read(std::path::Path::new(&saved).join("Data/blob")).unwrap(),
        b"blob"
    );
    assert!(!seen.is_empty());

    // Two hops: phone -> studio -> laptop, staged on the laptop.
    let saved = within(phone.session_drop_bytes(
        "laptop-1".into(),
        "log.txt".into(),
        "laptop log\n".repeat(300).as_bytes(),
        false,
        |_, _| {},
    ))
    .await
    .unwrap();
    assert!(saved.contains("/drops/laptop-1/"), "{saved}");
    assert!(
        saved.starts_with(
            dir.path()
                .join("laptop")
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap()
        ) || saved.starts_with(dir.path().join("laptop").to_str().unwrap()),
        "{saved}"
    );
    assert_eq!(
        std::fs::read_to_string(&saved).unwrap(),
        "laptop log\n".repeat(300)
    );
    // And read back from there, gzipped on the way when it pays.
    let (head, mut body) =
        within(phone.session_file_read("laptop-1".into(), saved.clone(), None, true))
            .await
            .unwrap();
    assert!(head.gzip);
    let bytes = crate::transfer::receive_bytes(&mut body, &head)
        .await
        .unwrap();
    assert_eq!(bytes, "laptop log\n".repeat(300).as_bytes());
    let (head, mut body) = within(phone.session_file_read(
        "laptop-1".into(),
        laptop_work.join("notes.md").display().to_string(),
        None,
        false,
    ))
    .await
    .unwrap();
    assert!(!head.gzip);
    let bytes = crate::transfer::receive_bytes(&mut body, &head)
        .await
        .unwrap();
    assert_eq!(bytes, "# notes\n".repeat(400).as_bytes());
    // The laptop's sandbox holds two hops away: no link out, no home.
    for path in [
        laptop_work.join("escape/home/senate.toml"),
        dir.path().join("laptop/senate.toml"),
        studio_drops.clone(),
    ] {
        let refused = within(phone.session_file_read(
            "laptop-1".into(),
            path.display().to_string(),
            None,
            false,
        ))
        .await
        .err()
        .unwrap();
        assert!(refused.is::<crate::remote::Refused>(), "{refused:#}");
    }
    let refused = within(phone.session_file_read(
        "laptop-1".into(),
        laptop_work.join("notes.md").display().to_string(),
        Some(10),
        false,
    ))
    .await
    .err()
    .unwrap();
    assert!(refused.to_string().contains("more than"), "{refused:#}");

    // A fixture node: the bytes pass as they were.
    let saved = within(phone.session_drop_bytes(
        "node-session-1".into(),
        "a.png".into(),
        &[1, 2, 3],
        false,
        |_, _| {},
    ))
    .await
    .unwrap();
    assert_eq!(saved, "/macbook/drops/node-session-1/1/a.png");
    assert_eq!(lock(&desk.dropped).last().unwrap(), &vec![1, 2, 3]);

    // The compute node's own person: up to the control plane's session...
    let saved = within(drop_through(
        &laptop,
        "studio-1",
        "up.txt",
        b"from the laptop",
    ))
    .await
    .unwrap();
    assert_eq!(std::fs::read(&saved).unwrap(), b"from the laptop");
    assert!(saved.contains("/drops/studio-1/"), "{saved}");
    let read = within(read_through(&laptop, "studio-1", &saved))
        .await
        .unwrap();
    assert_eq!(read, b"from the laptop");
    // ...and on through it to a sibling node's.
    let saved = within(drop_through(
        &laptop,
        "node-session-1",
        "side.txt",
        b"sideways",
    ))
    .await
    .unwrap();
    assert_eq!(saved, "/macbook/drops/node-session-1/1/side.txt");
    assert_eq!(lock(&desk.dropped).last().unwrap(), b"sideways");
    let read = within(read_through(&laptop, "node-session-1", "/w/f.txt"))
        .await
        .unwrap();
    assert_eq!(read, b"contents of /w/f.txt");
    // The laptop's own session stays with it, no hop.
    let saved = within(drop_through(&laptop, "laptop-1", "mine.txt", b"mine"))
        .await
        .unwrap();
    assert!(saved.contains("/drops/laptop-1/"), "{saved}");
    let unknown = within(drop_through(&laptop, "nowhere", "x", b"x"))
        .await
        .unwrap_err();
    assert!(!unknown.message.is_empty());

    // Every one audited on the control plane.
    let audit = std::fs::read_to_string(hub.dir.path().join("remote/audit-app.jsonl")).unwrap();
    assert!(audit.contains("session_drop") && audit.contains("session_file_read"));
}

/// The grants: a drop needs `app_control`, or `attach` for a terminal's
/// paste; a read needs `app_read`; a compute node's agent gets neither.
#[cfg(unix)]
#[tokio::test]
async fn machines_drops_and_reads_need_their_grants() {
    let hub = Hub::start().await;
    let dir = tempfile::tempdir().unwrap();
    session_in(&hub.front, "studio-1", dir.path());
    let head = |name: &str| crate::transfer::DropHead {
        session_id: "studio-1".into(),
        name: name.into(),
        kind: crate::transfer::DropKind::File,
        wire_size: 1,
        gzip: false,
    };
    let (_, attach) = hub.device(
        "terminal",
        Scopes {
            attach: true,
            ..Scopes::default()
        },
    );
    let refused = within(attach.session_drop_open(head("a"), false))
        .await
        .err()
        .unwrap();
    assert!(refused.to_string().contains("app_control"), "{refused:#}");
    let saved =
        within(attach.session_drop_bytes("studio-1".into(), "a".into(), b"x", true, |_, _| {}))
            .await
            .unwrap();
    assert_eq!(std::fs::read(saved).unwrap(), b"x");
    let refused = within(attach.session_file_read("studio-1".into(), "/x".into(), None, false))
        .await
        .err()
        .unwrap();
    assert!(refused.to_string().contains("app_read"), "{refused:#}");

    let (_, reader) = hub.device(
        "reader",
        Scopes {
            app_read: true,
            ..Scopes::default()
        },
    );
    for from_terminal in [false, true] {
        assert!(
            within(reader.session_drop_open(head("b"), from_terminal))
                .await
                .is_err()
        );
    }
    // A compute node's agent may not, nor may a device without the grant.
    let (_, node) = hub.device(
        "laptop",
        Scopes {
            node: true,
            ..Scopes::default()
        },
    );
    let refused = within(node.node_session_drop_as_agent_for_test(head("c")))
        .await
        .err()
        .unwrap();
    assert!(refused.to_string().contains("only a person"), "{refused:#}");
    assert!(
        within(reader.node_session_drop_open(head("d")))
            .await
            .is_err()
    );
    assert!(within(node.node_session_drop_open(head("e"))).await.is_ok());

    let audit = std::fs::read_to_string(hub.dir.path().join("remote/audit-app.jsonl")).unwrap();
    assert!(audit.contains("no_grant"), "{audit}");
}

/// A session's drops stay while it is stopped (no host, nothing running),
/// and go when it is forgotten.
#[cfg(unix)]
#[tokio::test]
async fn machines_a_stopped_sessions_drops_stay_until_it_is_forgotten() {
    let dir = tempfile::tempdir().unwrap();
    let front = Arc::new(test_front(&dir.path().join("home")).await);
    session_in(&front, "s-1", dir.path());
    let ended = Box::pin(front.dispatch_authorized(Request::SessionEnd {
        session_id: "s-1".into(),
        reason: None,
    }))
    .await;
    assert!(ended.ok, "{ended:?}");
    let saved = drop_through(&front, "s-1", "a.txt", b"kept").await.unwrap();
    assert_eq!(std::fs::read(&saved).unwrap(), b"kept");
    let drops = dir.path().join("home/drops/s-1");
    assert!(drops.is_dir());
    let forgotten = Box::pin(front.dispatch_authorized(Request::SessionForget {
        session_id: "s-1".into(),
    }))
    .await;
    assert!(forgotten.ok, "{forgotten:?}");
    assert!(!drops.exists());
    assert!(drop_through(&front, "s-1", "b.txt", b"x").await.is_err());
}

/// `senate attach` to another machine: files, folders and images dropped
/// onto the terminal (OSC 72) are uploaded to the session there and typed
/// as their paths there. A paste (⌘V) is never read for paths: even an
/// existing path passes as it was, nothing uploaded.
#[cfg(unix)]
#[tokio::test]
async fn machines_a_remote_terminals_drops_are_uploaded_and_pastes_are_not() {
    use crate::host::dnd::{Dnd, RemoteDrop};
    use base64::Engine as _;
    const START: &str = "\x1b[200~";
    const END: &str = "\x1b[201~";
    let hub = Hub::start().await;
    let dir = tempfile::tempdir().unwrap();
    session_in(&hub.front, "studio-1", dir.path());
    let (_, terminal) = hub.device(
        "laptop",
        Scopes {
            attach: true,
            ..Scopes::default()
        },
    );
    let remote = RemoteDrop {
        to: crate::host::dnd::DropTo::Paired(terminal),
        session_id: "studio-1".into(),
    };
    let here = tempfile::tempdir().unwrap();
    let shot = here.path().join("Screen Shot.png");
    std::fs::write(&shot, [7u8; 4000]).unwrap();
    let folder = here.path().join("Logs");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("a.log"), b"log").unwrap();
    let staged = hub.dir.path().join("home/drops/studio-1");

    // ⌘V of existing paths: byte for byte, nothing staged.
    let paste = format!(
        "{START}{} '{}'{END}",
        shot.display().to_string().replace(' ', "\\ "),
        folder.display()
    );
    assert_eq!(
        crate::host::paste_for_test(paste.as_bytes()),
        paste.as_bytes()
    );
    assert!(!staged.exists());

    // A Finder drop: hover, drop, the URI list in chunks, typed keys around.
    let mut dnd = Dnd::default();
    let fed = within(dnd.feed(
        b"a\x1b]72;t=m:x=2:y=3;text/plain text/uri-list\x1b\\b",
        &remote,
    ))
    .await;
    assert_eq!(fed.keys, b"ab");
    assert_eq!(fed.replies, b"\x1b]72;t=m:o=1;text/uri-list\x1b\\");
    let fed = within(dnd.feed(
        b"\x1b]72;t=M:x=2:y=3;text/plain text/uri-list\x1b\\",
        &remote,
    ))
    .await;
    assert_eq!(fed.replies, b"\x1b]72;t=r:x=2\x1b\\");
    let list = format!(
        "file://{}\r\nfile://{}\r\n",
        shot.display().to_string().replace(' ', "%20"),
        folder.display()
    );
    let encoded = base64::engine::general_purpose::STANDARD.encode(list);
    let (head, tail) = encoded.split_at(8);
    let frames = format!(
        "\x1b]72;t=r:x=2:m=1;{head}\x1b\\\x1b]72;t=r:x=2:m=1;{tail}\x1b\\\x1b]72;t=r:x=2:m=0;\x1b\\"
    );
    let (first, second) = frames.as_bytes().split_at(13);
    assert_eq!(within(dnd.feed(first, &remote)).await, Default::default());
    let fed = within(dnd.feed(second, &remote)).await;
    assert!(fed.keys.is_empty());
    assert_eq!(fed.replies, b"\x1b]72;t=r:o=1\x1b\\");
    let typed = String::from_utf8(fed.typed).unwrap();
    let body = typed
        .strip_prefix(START)
        .and_then(|rest| rest.strip_suffix(&format!("{END} ")))
        .unwrap();
    let (first, second) = body.split_once("' ").unwrap();
    let first = first.trim_start_matches('\'');
    assert!(
        first.contains("/drops/studio-1/") && first.ends_with("/Screen Shot.png"),
        "{first}"
    );
    assert_eq!(std::fs::read(first).unwrap(), [7u8; 4000]);
    assert!(second.ends_with("/Logs"), "{second}");
    assert_eq!(std::fs::read(format!("{second}/a.log")).unwrap(), b"log");

    // No readable local file is needed for a screenshot. A protected
    // ordinary file takes the same path if preparation gets EACCES.
    let protected = here.path().join("protected.png");
    std::fs::write(&protected, b"unreadable").unwrap();
    std::fs::set_permissions(
        &protected,
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .unwrap();
    let mut sources = vec![
        here.path()
            .join("NSIRD_screencaptureui_x/Screenshot one.png"),
    ];
    if !rustix::process::geteuid().is_root() {
        sources.push(protected);
    }
    for source in sources {
        within(dnd.feed(b"\x1b]72;t=M;text/uri-list\x07", &remote)).await;
        let list = base64::engine::general_purpose::STANDARD.encode(format!(
            "file://{}\r\n",
            source.display().to_string().replace(' ', "%20")
        ));
        let fed = within(dnd.feed(format!("\x1b]72;t=r:x=1;{list}\x07").as_bytes(), &remote)).await;
        assert_eq!(fed.replies, b"\x1b]72;t=r:x=1:y=1\x1b\\");
        assert!(fed.typed.is_empty());
        let fed = within(dnd.feed(
            b"\x1b]72;t=r:x=1:y=1:m=1;YWJj\x07\x1b]72;m=0;ZGVm\x07",
            &remote,
        ))
        .await;
        assert_eq!(fed.replies, b"\x1b]72;t=r:o=1\x1b\\");
        let typed = String::from_utf8(fed.typed).unwrap();
        let path = std::path::Path::new(
            typed
                .strip_prefix(START)
                .unwrap()
                .strip_suffix(&format!("{END} "))
                .unwrap()
                .trim_matches('\''),
        );
        assert_eq!(path.file_name(), source.file_name());
        assert!(
            path.canonicalize()
                .unwrap()
                .starts_with(staged.canonicalize().unwrap())
        );
        assert_eq!(std::fs::read(path).unwrap(), b"abcdef");
    }

    // A raw image (no file on disk) is staged from its bytes.
    let fed = within(dnd.feed(b"\x1b]72;t=M;image/png\x1b\\", &remote)).await;
    assert_eq!(fed.replies, b"\x1b]72;t=r:x=1\x1b\\");
    let png = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nimage");
    let fed = within(dnd.feed(format!("\x1b]72;t=r:x=1;{png}\x1b\\").as_bytes(), &remote)).await;
    assert_eq!(fed.replies, b"\x1b]72;t=r:o=1\x1b\\");
    let typed = String::from_utf8(fed.typed).unwrap();
    let path = typed
        .strip_prefix(START)
        .and_then(|rest| rest.strip_suffix(&format!("{END} ")))
        .unwrap();
    assert!(
        path.contains("/drops/studio-1/") && path.ends_with(".png"),
        "{path}"
    );
    assert_eq!(std::fs::read(path).unwrap(), b"\x89PNG\r\n\x1a\nimage");

    // A machine that refuses: the drop is reported not done, nothing typed.
    let refusing = RemoteDrop {
        to: crate::host::dnd::DropTo::Paired(
            hub.device(
                "reader",
                Scopes {
                    app_read: true,
                    ..Scopes::default()
                },
            )
            .1,
        ),
        session_id: "studio-1".into(),
    };
    let before = std::fs::read_dir(&staged).unwrap().count();
    let mut dnd = Dnd::default();
    within(dnd.feed(b"\x1b]72;t=M;text/uri-list\x1b\\", &refusing)).await;
    let list =
        base64::engine::general_purpose::STANDARD.encode(format!("file://{}\n", folder.display()));
    let fed = within(dnd.feed(
        format!("\x1b]72;t=r:x=1;{list}\x1b\\").as_bytes(),
        &refusing,
    ))
    .await;
    assert_eq!(fed.replies, b"\x1b]72;t=r:o=0\x1b\\");
    assert!(fed.typed.is_empty());
    assert_eq!(std::fs::read_dir(&staged).unwrap().count(), before);
}

// ---- a session's terminal, wherever it runs -----------------------------

/// Through `terminal`, a fixture node's: its greeting, then keys echoed.
#[cfg(unix)]
async fn echoed_through(terminal: super::super::session_terminal::Terminal) {
    let (mut near, far) = tokio::io::duplex(4096);
    let relaying = tokio::spawn(terminal.relay(far));
    let mut screen = [0u8; 7];
    within(near.read_exact(&mut screen)).await.unwrap();
    assert_eq!(&screen, b"screen:");
    near.write_all(b"keys").await.unwrap();
    near.flush().await.unwrap();
    let mut echoed = [0u8; 4];
    within(near.read_exact(&mut echoed)).await.unwrap();
    assert_eq!(&echoed, b"keys");
    drop(near);
    relaying.abort();
}

/// The person on a control plane attaches to and watches a compute node's
/// session through the node's tunnel, verified as this machine's own; a
/// compute node's person reaches its control plane's sessions and a
/// sibling node's through its control plane, where the node's word that
/// its person was verified counts only with the grants a paired device's
/// would need. An agent of the node is refused.
#[cfg(unix)]
#[tokio::test]
async fn machines_session_terminals_reach_a_session_wherever_it_runs() {
    use super::super::session_drop::Routes;
    use super::super::session_terminal::Asker;
    let person = Asker {
        name: "this machine's person",
        verified: true,
    };
    let hub = Hub::start().await;
    let desk = TestNode::new();
    let (_desk, _desk_stop) = hub.connect("desk", desk.clone());
    let dir = tempfile::tempdir().unwrap();
    let (laptop, link, _stop) = node_daemon(&hub, &dir.path().join("laptop")).await;
    hub.until("both nodes online", |hub| {
        hub.front.machines().online("desk") && hub.front.machines().online("laptop")
    })
    .await;
    until_linked(&link, true).await;
    session_in(&hub.front, "studio-1", dir.path());
    session_in(&laptop, "laptop-1", dir.path());
    laptop.machines().publish();
    hub.until("the laptop's session listed", |hub| {
        hub.front.machines().find_session_node("laptop-1").is_some()
    })
    .await;

    // Control plane -> compute node: down the node's tunnel, verified.
    let attach = within(hub.front.open_session_terminal(
        "node-session-1",
        (true, false),
        person,
        Routes::ANY,
    ))
    .await
    .unwrap();
    echoed_through(attach).await;
    let watch = within(hub.front.open_session_terminal(
        "node-session-1",
        (false, true),
        person,
        Routes::ANY,
    ))
    .await
    .unwrap();
    echoed_through(watch).await;
    let streams = lock(&desk.streams).clone();
    assert!(streams.contains(&NodeStreamTarget::Attach {
        session: "node-session-1".into(),
        user_verified: true,
    }));
    assert!(streams.contains(&NodeStreamTarget::Watch {
        session: "node-session-1".into(),
        report_views: true,
    }));
    // A daemon node answers for its own session: no host runs it here.
    let refused =
        within(
            hub.front
                .open_session_terminal("laptop-1", (true, false), person, Routes::ANY),
        )
        .await
        .err()
        .unwrap();
    assert!(refused.message.contains("no hosted session"), "{refused:?}");

    // Compute node -> sibling node, through the control plane. The laptop
    // holds only the `node` grant: its verified person does not stand for
    // the sibling's confirmation.
    lock(&desk.streams).clear();
    let attach =
        within(laptop.open_session_terminal("node-session-1", (true, false), person, Routes::ANY))
            .await
            .unwrap();
    echoed_through(attach).await;
    let watch =
        within(laptop.open_session_terminal("node-session-1", (false, false), person, Routes::ANY))
            .await
            .unwrap();
    echoed_through(watch).await;
    let streams = lock(&desk.streams).clone();
    assert!(
        streams.contains(&NodeStreamTarget::Attach {
            session: "node-session-1".into(),
            user_verified: false,
        }),
        "{streams:?}"
    );
    assert!(!streams.iter().any(|target| matches!(
        target,
        NodeStreamTarget::Attach {
            user_verified: true,
            ..
        }
    )));
    // Compute node -> control plane: its own session, served there.
    let refused =
        within(laptop.open_session_terminal("studio-1", (false, false), person, Routes::ANY))
            .await
            .err()
            .unwrap();
    assert!(refused.message.contains("no hosted session"), "{refused:?}");
    // A session no machine runs.
    let unknown =
        within(laptop.open_session_terminal("nowhere", (false, false), person, Routes::ANY))
            .await
            .err()
            .unwrap();
    assert!(!unknown.message.is_empty());
    assert!(
        within(laptop.open_session_terminal("../escape", (false, false), person, Routes::ANY))
            .await
            .is_err()
    );

    // One of the node's agents is refused at the control plane.
    let agent =
        within(
            link.client
                .node_terminal_as("node-session-1".into(), (true, false), false, true),
        )
        .await
        .err()
        .unwrap();
    assert!(agent.is::<crate::remote::Refused>(), "{agent:#}");
    assert!(agent.to_string().contains("only a person"), "{agent:#}");

    // A device with the grants that make its verification count: its
    // verified person stands for the sibling's confirmation, as a paired
    // device's does; unverified, it does not.
    let (_, trusted) = hub.device(
        "trusted-node",
        Scopes {
            node: true,
            attach: true,
            app_speaker: true,
            ..Scopes::default()
        },
    );
    lock(&desk.streams).clear();
    drop(
        within(trusted.node_terminal("node-session-1".into(), true, false, true))
            .await
            .unwrap(),
    );
    drop(
        within(trusted.node_terminal("node-session-1".into(), true, false, false))
            .await
            .unwrap(),
    );
    hub.until("both attaches asked of the sibling", |_| {
        lock(&desk.streams).len() >= 2
    })
    .await;
    let streams = lock(&desk.streams).clone();
    for verified in [true, false] {
        assert!(
            streams.contains(&NodeStreamTarget::Attach {
                session: "node-session-1".into(),
                user_verified: verified,
            }),
            "{streams:?}"
        );
    }
    // Without the node grant, none.
    let (_, phone) = hub.device(
        "phone",
        Scopes {
            watch: true,
            attach: true,
            app_speaker: true,
            ..Scopes::default()
        },
    );
    let refused = within(phone.node_terminal("node-session-1".into(), false, false, true))
        .await
        .err()
        .unwrap();
    assert!(refused.to_string().contains("no node grant"), "{refused:#}");

    // Every one audited on the control plane.
    let audit = std::fs::read_to_string(hub.dir.path().join("remote/audit-app.jsonl")).unwrap();
    assert!(
        audit.contains("node_attach") && audit.contains("node_watch"),
        "{audit}"
    );
}

/// On the local socket: the person's (proven) request streams the
/// terminal after an `ok` line; one with no proof of its caller is
/// refused before anything opens.
#[cfg(unix)]
#[tokio::test]
async fn machines_a_session_terminal_on_the_local_socket_is_the_persons() {
    let hub = Hub::start().await;
    let desk = TestNode::new();
    let (_desk, _desk_stop) = hub.connect("desk", desk.clone());
    hub.until("desk online", |hub| hub.front.machines().online("desk"))
        .await;
    let home = crate::testenv::short_tempdir().unwrap();
    let socket = home.path().join("t.sock");
    let listener = crate::local::Listener::bind(&socket).unwrap();
    let request = || Request::SessionTerminal {
        session_id: "node-session-1".into(),
        attach: true,
        report_views: false,
    };
    for (peer, served) in [(None, false), (Some(std::process::id()), true)] {
        let (accepted, client) =
            tokio::join!(listener.accept(), crate::local::Stream::connect(&socket));
        let (server, _) = accepted.unwrap();
        let (read, write) = server.into_split();
        let front = hub.front.clone();
        let serving = tokio::spawn(async move {
            super::super::session_terminal::serve(
                &front,
                peer,
                request(),
                tokio::io::BufReader::new(read),
                write,
            )
            .await;
        });
        let mut client = tokio::io::BufReader::new(client.unwrap());
        let mut line = String::new();
        within(client.read_line(&mut line)).await.unwrap();
        let reply: Reply = serde_json::from_str(&line).unwrap();
        assert_eq!(reply.ok, served, "{line}");
        if served {
            let mut screen = [0u8; 7];
            within(client.read_exact(&mut screen)).await.unwrap();
            assert_eq!(&screen, b"screen:");
            client.get_mut().write_all(b"keys").await.unwrap();
            let mut echoed = [0u8; 4];
            within(client.read_exact(&mut echoed)).await.unwrap();
            assert_eq!(&echoed, b"keys");
        } else {
            within(serving).await.unwrap();
        }
    }
    // Only the person's own: the node attaches as verified here.
    assert_eq!(
        lock(&desk.streams).clone(),
        vec![NodeStreamTarget::Attach {
            session: "node-session-1".into(),
            user_verified: true,
        }]
    );
}

fn app_scopes() -> Scopes {
    Scopes {
        app_read: true,
        app_control: true,
        ..Scopes::default()
    }
}

/// A machine the session reached at v9 that later closes a v9 call
/// unanswered (a restart, a budget, a network change) is not taken for an
/// older one: the call fails as the connection's, and the next one is v9
/// again. A machine never seen at v9 is still asked at v6 when it closes.
#[tokio::test]
async fn machines_a_proven_v9_machine_is_never_downgraded_by_a_close() {
    let hub = Hub::start().await;
    let (_, client) = hub.device("phone", app_scopes());
    let session = crate::remote::AppSession::new(client);
    let reply = within(session.call(&Request::Ping, false, WAIT))
        .await
        .unwrap();
    assert!(reply.ok, "{reply:?}");
    assert_eq!(session.metrics().mode, "v9");

    // It closes v9 calls unanswered now, as one from before would.
    hub.service.speak_at_most(6);
    session.reset();
    let error = within(session.call(&Request::Ping, false, WAIT))
        .await
        .unwrap_err();
    assert!(!error.is::<crate::remote::Closed>(), "{error:#}");
    assert_ne!(session.metrics().mode, "v5");

    hub.service.speak_at_most(u8::MAX);
    session.reset();
    let reply = within(session.call(&Request::Ping, false, WAIT))
        .await
        .unwrap();
    assert!(reply.ok, "{reply:?}");
    assert_eq!(session.metrics().mode, "v9", "kept its protocol");

    // A fresh device never saw it at v9: it gets a v6 session.
    hub.service.speak_at_most(6);
    let (_, fresh) = hub.device("tablet", app_scopes());
    let fresh = crate::remote::AppSession::new(fresh);
    let reply = within(fresh.call(&Request::Ping, false, WAIT))
        .await
        .unwrap();
    assert!(reply.ok, "{reply:?}");
    assert_eq!(fresh.metrics().mode, "v6");
}

/// A device past its budget of concurrent connections is told so, not
/// closed on: it never takes the machine for an older one.
#[tokio::test]
async fn machines_a_device_past_its_budget_is_refused_not_closed() {
    let hub = Hub::start().await;
    let (_, client) = hub.device("phone", app_scopes());
    let mut held = Vec::new();
    let refusal = loop {
        assert!(held.len() <= 64, "the budget never ran out");
        match within(client.app_stream_kept_alive(AppStream::Watch)).await {
            Ok((stream, kept_alive)) => {
                assert!(kept_alive, "never downgraded");
                held.push(stream);
            }
            Err(error) => break error,
        }
    };
    let refused = refusal
        .downcast_ref::<crate::remote::Refused>()
        .unwrap_or_else(|| panic!("not a refusal: {refusal:#}"));
    assert!(
        refused.0.contains("too many concurrent connections"),
        "{refused}"
    );
    drop(held);
    // Its slots come back, and it is still asked at v6 and above.
    let opened = within(async {
        loop {
            if let Ok(opened) = client.app_stream_kept_alive(AppStream::Watch).await {
                break opened;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(opened.1);
}

/// The first address a device tries (where it was last reached) takes TCP
/// and never answers TLS: the next is tried a stagger later, and wins
/// long before the first would time out.
#[tokio::test]
async fn machines_a_dial_races_past_a_blackholed_address() {
    let hub = Hub::start().await;
    let (_, client) = hub.device("phone", app_scopes());
    let real = client.at();
    // Its backlog takes the TCP handshake; nothing ever speaks TLS.
    let blackhole = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = client.with_last_working(blackhole.local_addr().unwrap());
    let session = crate::remote::AppSession::new(client);
    let started = tokio::time::Instant::now();
    let reply = within(session.call(&Request::Ping, false, WAIT))
        .await
        .unwrap();
    assert!(reply.ok, "{reply:?}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "took {:?}",
        started.elapsed()
    );
    let metrics = session.metrics();
    assert_eq!(metrics.addr, real, "the working address is tried first now");
    assert!(metrics.connected);
    assert!(metrics.last_dial_ms.is_some());
    assert!(metrics.rtt_ewma_ms.is_some());
}

/// A node whose sessions change in a burst (hooks of many sessions at
/// once) lists them a few times, not once a hook, and its last change
/// still reaches the control plane.
#[tokio::test]
async fn machines_a_burst_of_session_changes_is_one_listing_and_the_last_arrives() {
    struct Bursty {
        inner: Arc<TestNode>,
        listed: std::sync::atomic::AtomicUsize,
    }
    impl NodeHandler for Bursty {
        async fn hello(&self) -> NodeHello {
            self.inner.hello().await
        }
        async fn sessions(&self) -> NodeSessions {
            self.listed.fetch_add(1, Ordering::SeqCst);
            self.inner.sessions().await
        }
        async fn changed(&self) {
            self.inner.changed().await;
        }
        async fn call(
            &self,
            request: Request,
            user_verified: bool,
            caller_is_agent: bool,
        ) -> Result<Reply, String> {
            self.inner
                .call(request, user_verified, caller_is_agent)
                .await
        }
        async fn stream(&self, target: NodeStreamTarget, conn: NodeStreamConn) {
            self.inner.stream(target, conn).await;
        }
    }

    let hub = Hub::start().await;
    let node = Arc::new(Bursty {
        inner: TestNode::new(),
        listed: Default::default(),
    });
    let (_device, _stop) = hub.connect("macbook", node.clone());
    hub.until("the node is online", |hub| {
        hub.front.machines().online("macbook")
    })
    .await;
    let before = node.listed.load(Ordering::SeqCst);
    for n in 0..40 {
        lock(&node.inner.sessions).sessions =
            vec![row("node-session-1", "claude-node-1", &format!("docs-{n}"))];
        node.inner.changes.notify_one();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    hub.until("the last change arrives", |hub| {
        hub.front
            .machines()
            .sessions()
            .0
            .iter()
            .any(|row| row.alias.as_ref().is_some_and(|a| a.as_str() == "docs-39"))
    })
    .await;
    let listed = node.listed.load(Ordering::SeqCst) - before;
    assert!(listed <= 4, "listed {listed} times for 40 changes");
}
