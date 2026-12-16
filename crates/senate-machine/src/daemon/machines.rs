//! The control plane's compute nodes ([`crate::remote::node`]).
//!
//! [`MachineRegistry`] holds each node whose tunnel is up: what it said of
//! itself, its sessions (each tagged with its machine), and the way to
//! reach it: calls answered by id, and reverse streams the node opens when
//! asked. A node that goes is forgotten at once: its sessions leave the
//! listing, its calls and streams still waiting fail, and watchers are
//! told the sessions changed.
//!
//! [`Front`] routes by it. `sessions` lists this machine's sessions first,
//! then every online node's. A `spawn` that names another machine goes to
//! that node (a person's always; an agent's only to a node
//! `[remote] allow_agent_spawn_from` names), and a request about a session
//! this machine does not have goes to the node that has it. The node still
//! decides for itself: its trusted repositories, session limit and review
//! modes, and a writable attach's confirmation.

use super::front::selector_of;
use super::*;
use crate::ipc::{
    LocalSessionRow, MachineInfo, MachinesReply, NodeProfile, SessionRow, SessionsReply,
};
use crate::remote::node::{self, NodeDown, NodeHello, NodeStreamTarget, NodeUp};
use std::sync::atomic::AtomicU64;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, DuplexStream};
use tokio::sync::{mpsc, oneshot};

/// How long a call on a node may take: a spawn's worktree and launch.
const SPAWN_TIMEOUT: Duration = Duration::from_secs(180);
/// Any other call.
const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// The buffer between a reverse stream and its client.
const STREAM_BUFFER: usize = 64 * 1024;

tokio::task_local! {
    /// Whether the person verified the request being dispatched (Face ID
    /// or Touch ID on a paired device): what a node is told it was.
    pub(super) static USER_VERIFIED: bool;
}

type Answer = oneshot::Sender<Result<Reply, String>>;

/// A node's tunnel as registered: its generation, what ends it, the
/// frames to send it, and whether it reads and writes gzipped frames.
type Registration = (u64, Arc<Notify>, mpsc::Receiver<Vec<u8>>, bool);

struct Node {
    device_id: String,
    generation: u64,
    down: mpsc::Sender<Vec<u8>>,
    kick: Arc<Notify>,
    pending: HashMap<u64, Answer>,
    hello: NodeHello,
    /// The node said it reads and writes gzipped frames and timeline
    /// streams, and was told this control plane does.
    binary_pack: bool,
    /// The node serves a session's drops and file reads (v10).
    drops: bool,
    sessions: Vec<SessionRow>,
    local_sessions: Vec<LocalSessionRow>,
    /// When the node last sent its sessions: each one's `typed_secs_ago`
    /// has grown by the time since, as an idle node does not send again.
    listed_at: Instant,
    connected_at: i64,
    last_seen: i64,
}

struct PendingStream {
    device_id: String,
    node: String,
    generation: u64,
    end: DuplexStream,
    ready: oneshot::Sender<()>,
}

#[derive(Default)]
struct Nodes {
    nodes: BTreeMap<String, Node>,
    streams: HashMap<String, PendingStream>,
    generation: u64,
}

/// The compute nodes connected to this control plane.
pub(crate) struct MachineRegistry {
    local: String,
    watch: broadcast::Sender<WatchEvent>,
    state: Mutex<Nodes>,
    next: AtomicU64,
    /// How many listings, and how many of them packed, were read, for a
    /// test.
    #[cfg(test)]
    pub(super) listings_read: AtomicU64,
    #[cfg(test)]
    pub(super) packed_read: AtomicU64,
    /// How many frames came gzipped whole ([`node::tunnel_frame`]).
    #[cfg(test)]
    pub(super) binary_read: AtomicU64,
    /// Leave a hello's `binary_pack` unread, as a v8 control plane does,
    /// for a test.
    #[cfg(test)]
    pub(super) as_v8: std::sync::atomic::AtomicBool,
}

fn tagged_rows(name: &str, mut sessions: Vec<SessionRow>) -> Vec<SessionRow> {
    for row in &mut sessions {
        row.machine = Some(name.to_owned());
    }
    sessions
}

fn tagged_local(name: &str, mut sessions: Vec<LocalSessionRow>) -> Vec<LocalSessionRow> {
    for row in &mut sessions {
        row.machine = Some(name.to_owned());
    }
    sessions
}

fn stream_id() -> String {
    let mut bytes = [0u8; 32];
    if getrandom::fill(&mut bytes).is_err() {
        // No randomness: an id nobody can guess is not to be had, and
        // none is handed out (the claim needs the device too).
        return String::new();
    }
    hex::encode(bytes)
}

fn offline(name: &str) -> IpcError {
    IpcError::new(
        codes::MACHINE_OFFLINE,
        format!(
            "machine {name} is not connected to this control plane; start `senated --node` there, or check `senate setup remote devices`"
        ),
    )
}

/// A node's registration, undone when its tunnel's task ends.
struct Registered<'a> {
    registry: &'a MachineRegistry,
    name: &'a str,
    generation: u64,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.registry.unregister(self.name, self.generation);
        tracing::info!(node = self.name, "compute node disconnected");
    }
}

/// Forgets a call's or a stream's waiter however its future ends.
struct Waiting<'a> {
    registry: &'a MachineRegistry,
    name: &'a str,
    generation: u64,
    call: Option<u64>,
    stream: Option<&'a str>,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.registry.state);
        if let Some(stream) = self.stream {
            state.streams.remove(stream);
        }
        if let Some(id) = self.call
            && let Some(node) = state
                .nodes
                .get_mut(self.name)
                .filter(|node| node.generation == self.generation)
        {
            node.pending.remove(&id);
        }
    }
}

impl MachineRegistry {
    pub(crate) fn new(local: String, watch: broadcast::Sender<WatchEvent>) -> Self {
        Self {
            local,
            watch,
            state: Mutex::new(Nodes::default()),
            next: AtomicU64::new(1),
            #[cfg(test)]
            listings_read: AtomicU64::new(0),
            #[cfg(test)]
            packed_read: AtomicU64::new(0),
            #[cfg(test)]
            binary_read: AtomicU64::new(0),
            #[cfg(test)]
            as_v8: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// This machine's own name.
    pub(crate) fn local(&self) -> &str {
        &self.local
    }

    fn publish(&self) {
        let _ = self.watch.send(WatchEvent::Sessions);
    }

    /// Serve a node's tunnel until it goes, is replaced by the same
    /// device's next one, or goes silent for `silence`: its first frame is
    /// its hello; a name another device holds online is refused.
    pub(crate) async fn serve_tunnel<R, W>(
        &self,
        device_id: &str,
        name: &str,
        reader: R,
        writer: W,
        (every, silence): (Duration, Duration),
    ) where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut reader = tokio::io::BufReader::new(reader);
        let hello = match tokio::time::timeout(
            crate::remote::node::STREAM_TTL,
            node::read_frame::<NodeUp, _>(&mut reader),
        )
        .await
        {
            Ok(Ok(hello @ NodeUp::Hello { .. })) => hello,
            _ => return,
        };
        let Some((generation, kick, lines, binary)) = self.register(device_id, name, hello) else {
            tracing::warn!(
                node = name,
                "a compute node's name is held by another connected device; refused"
            );
            return;
        };
        tracing::info!(node = name, "compute node connected");
        // However this ends, a revocation or shutdown dropping it included,
        // the node is forgotten.
        let _registered = Registered {
            registry: self,
            name,
            generation,
        };
        let keepalive = node::frame(&NodeDown::Keepalive {}).unwrap_or_default();
        let reading = async {
            // A node from before 0.37.2 keeps alive less often: it is
            // allowed that until it is seen keeping the faster cadence.
            let mut silence = crate::remote::Silence::new(silence);
            loop {
                let next = node::read_tunnel_frame::<NodeUp, _>(&mut reader, binary);
                let frame = match tokio::time::timeout(silence.limit(), next).await {
                    Ok(Ok((frame, packed))) => {
                        silence.heard(matches!(frame, NodeUp::Keepalive {}));
                        #[cfg(test)]
                        if packed {
                            self.binary_read.fetch_add(1, Ordering::Relaxed);
                            if matches!(frame, NodeUp::SessionsUpdated { .. }) {
                                self.packed_read.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        #[cfg(not(test))]
                        let _ = packed;
                        frame
                    }
                    _ => return,
                };
                self.received(name, generation, frame);
            }
        };
        tokio::select! {
            () = reading => {}
            () = node::write_frames(writer, lines, every, &keepalive) => {}
            () = kick.notified() => {}
        }
    }

    fn register(&self, device_id: &str, name: &str, hello: NodeUp) -> Option<Registration> {
        let NodeUp::Hello {
            os,
            arch,
            version,
            profiles,
            trusted_repos,
            sessions,
            local_sessions,
            hardware,
            packed,
            binary_pack,
            drops,
            update,
            update_remote,
            update_available,
            update_phase,
        } = hello
        else {
            return None;
        };
        #[cfg(test)]
        let binary_pack = binary_pack && !self.as_v8.load(Ordering::Relaxed);
        let (down, lines) = mpsc::channel(node::MAX_NODE_CALLS * 2);
        // Only a node that said it reads one is told either: an older one
        // refuses a frame it does not know. The channel is new and empty,
        // so this goes first, before any frame sent gzipped.
        let told = if binary_pack {
            Some(NodeDown::EnableBinaryPack {})
        } else {
            packed.then_some(NodeDown::PackSessions {})
        };
        if let Some(line) = told.and_then(|told| node::frame(&told).ok()) {
            let _ = down.try_send(line);
        }
        let kick = Arc::new(Notify::new());
        let mut state = lock(&self.state);
        if let Some(previous) = state.nodes.get(name) {
            if previous.device_id != device_id {
                return None;
            }
            // The same node again (its old tunnel lost without a word):
            // the old one ends, and what waited on it fails.
            previous.kick.notify_one();
        }
        state.generation += 1;
        let generation = state.generation;
        let now = chrono::Utc::now().timestamp();
        state.nodes.insert(
            name.to_owned(),
            Node {
                device_id: device_id.to_owned(),
                generation,
                down,
                kick: kick.clone(),
                pending: HashMap::new(),
                hello: NodeHello {
                    os,
                    arch,
                    version,
                    profiles,
                    trusted_repos,
                    hardware,
                    update,
                    update_remote,
                    update_available,
                    update_phase,
                },
                binary_pack,
                drops,
                sessions: tagged_rows(name, sessions),
                local_sessions: tagged_local(name, local_sessions),
                listed_at: Instant::now(),
                connected_at: now,
                last_seen: now,
            },
        );
        state
            .streams
            .retain(|_, stream| stream.node != name || stream.generation == generation);
        drop(state);
        self.publish();
        Some((generation, kick, lines, binary_pack))
    }

    fn unregister(&self, name: &str, generation: u64) {
        let mut state = lock(&self.state);
        if state
            .nodes
            .get(name)
            .is_some_and(|node| node.generation == generation)
        {
            // Dropping its waiters fails each call still waiting.
            state.nodes.remove(name);
            state
                .streams
                .retain(|_, stream| !(stream.node == name && stream.generation == generation));
            drop(state);
            self.publish();
        }
    }

    fn received(&self, name: &str, generation: u64, frame: NodeUp) {
        let mut state = lock(&self.state);
        let Some(node) = state
            .nodes
            .get_mut(name)
            .filter(|node| node.generation == generation)
        else {
            return;
        };
        node.last_seen = chrono::Utc::now().timestamp();
        let frame = match frame {
            NodeUp::SessionsPacked { gzip } => match node::NodeSessions::unpacked(&gzip) {
                Ok(listed) => {
                    #[cfg(test)]
                    self.packed_read.fetch_add(1, Ordering::Relaxed);
                    NodeUp::SessionsUpdated {
                        sessions: listed.sessions,
                        local_sessions: listed.local_sessions,
                    }
                }
                Err(error) => {
                    tracing::warn!(node = name, %error, "a compute node's packed sessions did not read");
                    return;
                }
            },
            frame => frame,
        };
        match frame {
            NodeUp::Hello {
                sessions,
                local_sessions,
                ..
            }
            | NodeUp::SessionsUpdated {
                sessions,
                local_sessions,
            } => {
                node.sessions = tagged_rows(name, sessions);
                node.local_sessions = tagged_local(name, local_sessions);
                node.listed_at = Instant::now();
                #[cfg(test)]
                self.listings_read.fetch_add(1, Ordering::Relaxed);
                drop(state);
                self.publish();
            }
            NodeUp::SessionsPacked { .. } => {}
            NodeUp::Reply { id, reply } => {
                if let Some(answer) = node.pending.remove(&id) {
                    let _ = answer.send(Ok(reply));
                }
            }
            NodeUp::Refused { id, message } => {
                if let Some(answer) = node.pending.remove(&id) {
                    let _ = answer.send(Err(message));
                }
            }
            NodeUp::Keepalive {} => {}
        }
    }

    /// Whether any node is connected now.
    pub(crate) fn any_online(&self) -> bool {
        !lock(&self.state).nodes.is_empty()
    }

    /// Whether `name` is connected now.
    pub(crate) fn online(&self, name: &str) -> bool {
        lock(&self.state).nodes.contains_key(name)
    }

    /// Whether `name` is connected now and reads and writes gzipped frames
    /// and timeline streams.
    /// Whether node `name` is online and serves a session's drops and file
    /// reads on reverse streams.
    pub(crate) fn drops(&self, name: &str) -> bool {
        lock(&self.state)
            .nodes
            .get(name)
            .is_some_and(|node| node.drops)
    }

    pub(crate) fn binary_pack(&self, name: &str) -> bool {
        lock(&self.state)
            .nodes
            .get(name)
            .is_some_and(|node| node.binary_pack)
    }

    /// The node that runs session `session_id`, if one does.
    pub(crate) fn find_session_node(&self, session_id: &str) -> Option<String> {
        lock(&self.state)
            .nodes
            .iter()
            .find(|(_, node)| {
                node.sessions.iter().any(|row| row.session_id == session_id)
                    || node
                        .local_sessions
                        .iter()
                        .any(|row| row.session_id == session_id)
            })
            .map(|(name, _)| name.clone())
    }

    /// The node that hosts the session `senator` names: its senator, or
    /// its alias on its committee.
    pub(crate) fn find_senator_node(&self, senator: &AliasName) -> Option<String> {
        let names = |primary: &SenatorName,
                     alias: Option<&SenatorName>,
                     committee: Option<&CommitteeId>| {
            senator
                .committee
                .as_ref()
                .is_none_or(|wanted| committee == Some(wanted))
                && (primary == &senator.alias || alias == Some(&senator.alias))
        };
        lock(&self.state)
            .nodes
            .iter()
            .find(|(_, node)| {
                node.sessions
                    .iter()
                    .any(|row| names(&row.primary, row.alias.as_ref(), row.committee.as_ref()))
                    || node
                        .local_sessions
                        .iter()
                        .any(|row| names(&row.primary, row.alias.as_ref(), row.committee.as_ref()))
            })
            .map(|(name, _)| name.clone())
    }

    /// Every online node's sessions, each with its machine, by node name.
    pub(crate) fn sessions(&self) -> (Vec<SessionRow>, Vec<LocalSessionRow>) {
        let state = lock(&self.state);
        let rows = state
            .nodes
            .values()
            .flat_map(|node| {
                let aged = node.listed_at.elapsed().as_secs();
                node.sessions.iter().cloned().map(move |mut row| {
                    row.typed_secs_ago = row.typed_secs_ago.map(|ago| ago.saturating_add(aged));
                    row
                })
            })
            .collect();
        let local = state
            .nodes
            .values()
            .flat_map(|node| node.local_sessions.iter().cloned())
            .collect();
        (rows, local)
    }

    /// The online nodes, by name.
    pub(crate) fn machines(&self) -> Vec<MachineInfo> {
        lock(&self.state)
            .nodes
            .iter()
            .map(|(name, node)| MachineInfo {
                name: name.clone(),
                is_local: false,
                online: true,
                os: node.hello.os.clone(),
                arch: node.hello.arch.clone(),
                version: node.hello.version.clone(),
                connected_at: Some(node.connected_at),
                last_seen: Some(node.last_seen),
                profiles: node.hello.profiles.clone(),
                trusted_repos: node.hello.trusted_repos.clone(),
                session_count: node.sessions.len() + node.local_sessions.len(),
                hardware: node.hello.hardware.clone(),
                // Only a node that serves update calls, and whose own
                // `[update] remote` is in force, may be updated from here.
                update_capable: node.hello.update && node.hello.update_remote,
                update_available: node.hello.update_available.clone(),
                update_phase: node.hello.update_phase.clone(),
            })
            .collect()
    }

    /// What `update_apply` needs to know of node `name` before it sends
    /// one: its version and whether it serves update calls at all. `None`
    /// when it is not connected.
    #[cfg_attr(not(any(feature = "updater", test)), allow(dead_code))]
    pub(crate) fn update_facts(&self, name: &str) -> Option<(String, bool)> {
        lock(&self.state)
            .nodes
            .get(name)
            .map(|node| (node.hello.version.clone(), node.hello.update))
    }

    /// The names of the connected nodes.
    #[cfg_attr(not(any(feature = "updater", test)), allow(dead_code))]
    pub(crate) fn online_names(&self) -> Vec<String> {
        lock(&self.state).nodes.keys().cloned().collect()
    }

    /// Calls waiting on a node's answer, and reverse streams waiting for a
    /// node to open them, now: the daemon does not restart under either.
    #[cfg_attr(not(any(feature = "updater", test)), allow(dead_code))]
    pub(crate) fn in_flight(&self) -> (usize, usize) {
        let state = lock(&self.state);
        let calls = state.nodes.values().map(|node| node.pending.len()).sum();
        (calls, state.streams.len())
    }

    /// Run `request` on node `name` and wait for its reply, at most
    /// `timeout`. The node is told whether the person verified it and
    /// whether an agent asked.
    pub(crate) async fn call_node(
        &self,
        name: &str,
        request: Request,
        (user_verified, caller_is_agent): (bool, bool),
        timeout: Duration,
    ) -> Result<Reply, IpcError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        // Gzipped only for the tunnel the node said it reads that on: one
        // that replaced it since is not sent this frame.
        let (binary, generation) = {
            let state = lock(&self.state);
            let node = state.nodes.get(name).ok_or_else(|| offline(name))?;
            (node.binary_pack, node.generation)
        };
        let call = NodeDown::Call {
            id,
            request: Box::new(request),
            user_verified,
            caller_is_agent,
        };
        let frame = node::tunnel_frame(&call, binary)
            .map_err(|error| IpcError::bad_request(error.to_string()))?;
        let (answer, answered) = oneshot::channel();
        let down = {
            let mut state = lock(&self.state);
            let node = state
                .nodes
                .get_mut(name)
                .filter(|node| node.generation == generation)
                .ok_or_else(|| offline(name))?;
            node.pending.insert(id, answer);
            node.down.clone()
        };
        let _waiting = Waiting {
            registry: self,
            name,
            generation,
            call: Some(id),
            stream: None,
        };
        if down.send(frame).await.is_err() {
            return Err(offline(name));
        }
        match tokio::time::timeout(timeout, answered).await {
            Ok(Ok(Ok(reply))) => Ok(reply),
            Ok(Ok(Err(message))) => Err(IpcError::bad_request(format!(
                "machine {name} refused: {message}"
            ))),
            Ok(Err(_)) => Err(IpcError::new(
                codes::MACHINE_OFFLINE,
                format!("machine {name} went offline before it answered"),
            )),
            Err(_) => Err(IpcError::new(
                codes::MACHINE_OFFLINE,
                format!("machine {name} did not answer in time"),
            )),
        }
    }

    /// Ask node `name` for a reverse stream of `target` and wait for it:
    /// the node opens it within [`node::STREAM_TTL`], then says whether it
    /// serves it. What follows on the returned connection is the stream.
    pub(crate) async fn open_node_stream(
        &self,
        name: &str,
        target: NodeStreamTarget,
    ) -> Result<tokio::io::BufReader<DuplexStream>, String> {
        let id = stream_id();
        if id.is_empty() {
            return Err("no randomness for a stream id".into());
        }
        let (client, end) = tokio::io::duplex(STREAM_BUFFER);
        let (ready, opened) = oneshot::channel();
        let frame = node::frame(&NodeDown::OpenStream {
            stream_id: id.clone(),
            target: target.clone(),
        })
        .map_err(|error| error.to_string())?;
        let (down, generation) = {
            let mut state = lock(&self.state);
            let Some(node) = state.nodes.get(name) else {
                return Err(offline(name).message);
            };
            let (down, device_id, generation) =
                (node.down.clone(), node.device_id.clone(), node.generation);
            state.streams.insert(
                id.clone(),
                PendingStream {
                    device_id,
                    node: name.to_owned(),
                    generation,
                    end,
                    ready,
                },
            );
            (down, generation)
        };
        // Unclaimed when this returns, it is not to be claimed after.
        let _waiting = Waiting {
            registry: self,
            name,
            generation,
            call: None,
            stream: Some(&id),
        };
        if down.send(frame).await.is_err() {
            return Err(offline(name).message);
        }
        match tokio::time::timeout(node::STREAM_TTL, opened).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(format!("machine {name} went offline")),
            Err(_) => return Err(format!("machine {name} did not open the stream in time")),
        }
        node::await_ready(client, &target).await
    }

    /// The pending stream `stream_id` for the device that opened it: taken
    /// once, and only by the device of the node it was asked of.
    pub(crate) fn claim_stream(
        &self,
        stream_id: &str,
        device_id: &str,
    ) -> Option<(DuplexStream, oneshot::Sender<()>)> {
        let mut state = lock(&self.state);
        if stream_id.is_empty()
            || state
                .streams
                .get(stream_id)
                .is_none_or(|stream| stream.device_id != device_id)
        {
            return None;
        }
        let stream = state.streams.remove(stream_id)?;
        Some((stream.end, stream.ready))
    }
}

/// Whether the session named by `request` is one routing may send to a
/// node by its senator name.
fn senator_of(request: &Request) -> Option<&AliasName> {
    match request {
        Request::Stop { senator, .. }
        | Request::ApproveSession { senator, .. }
        | Request::FindSession { senator } => Some(senator),
        _ => None,
    }
}

impl Front {
    /// The compute nodes connected to this machine.
    pub(crate) fn machines(&self) -> &Arc<MachineRegistry> {
        &self.machines
    }

    /// The node that runs `session_id`, when this machine does not know
    /// the session itself.
    pub(crate) fn node_of_session(&self, session_id: &str) -> Option<String> {
        let node = self.machines.find_session_node(session_id)?;
        let local = self
            .primary()
            .store
            .session(session_id)
            .ok()
            .flatten()
            .is_some()
            || self
                .primary()
                .store
                .session_host(session_id)
                .ok()
                .flatten()
                .is_some();
        (!local).then_some(node)
    }

    /// Whether the person verified the request now dispatched; a
    /// person's own request on this machine's socket was confirmed here.
    fn user_verified(caller_is_agent: bool) -> bool {
        USER_VERIFIED
            .try_with(|verified| *verified)
            .unwrap_or(!caller_is_agent)
    }

    fn audit_node_act(&self, node: &str, request: &Request, caller_is_agent: bool, reply: &Reply) {
        if let Some(remote) = &self.remote {
            remote.audit_node_act(
                node,
                &crate::remote::app_kind(request),
                if caller_is_agent { "agent" } else { "person" },
                Self::user_verified(caller_is_agent),
                if reply.ok { "ok" } else { "failed" },
            );
        }
    }

    pub(super) async fn forward(
        &self,
        node: &str,
        request: Request,
        caller_is_agent: bool,
        timeout: Duration,
    ) -> Reply {
        let user_verified = Self::user_verified(caller_is_agent);
        let audited = request.clone();
        let reply = match self
            .machines
            .call_node(node, request, (user_verified, caller_is_agent), timeout)
            .await
        {
            Ok(reply) => reply,
            Err(error) => Reply::err(error),
        };
        self.audit_node_act(node, &audited, caller_is_agent, &reply);
        reply
    }

    /// Route `request` to a compute node when it is another machine's,
    /// and answer it; `None` leaves it to serve here (a spawn naming this
    /// machine names none).
    pub(super) async fn route_to_node(self: &Arc<Self>, request: &mut Request) -> Option<Reply> {
        match request {
            Request::Machines => Some(wrap(self.on_machines().await)),
            Request::Spawn {
                machine: Some(target),
                ..
            } if target.as_str() != self.machines.local() => {
                let request = std::mem::replace(request, Request::Ping);
                Some(self.spawn_on_node(request).await)
            }
            Request::Spawn { machine, .. } => {
                *machine = None;
                None
            }
            Request::Timeline { session_id, .. } => {
                let node = self.node_of_session(session_id)?;
                let request = request.clone();
                Some(self.forward(&node, request, false, CALL_TIMEOUT).await)
            }
            _ => None,
        }
    }

    /// The node to try a request named by a senator on, when this
    /// machine fails it: the node that has a session by that name, for the
    /// person (an agent's selector names a session here, which the node
    /// does not know).
    pub(super) fn senator_fallback(&self, request: &Request) -> Option<String> {
        let caller_is_agent =
            selector_of(request).is_some_and(|selector| *selector != SessionSelector::default());
        if caller_is_agent {
            return None;
        }
        self.machines.find_senator_node(senator_of(request)?)
    }

    /// `request` on node `node`, after this machine failed it.
    pub(super) async fn node_fallback(&self, node: &str, request: Request) -> Reply {
        self.forward(node, request, false, CALL_TIMEOUT).await
    }

    /// A `sessions` reply with every online node's sessions after this
    /// machine's.
    pub(super) fn with_node_sessions(&self, reply: Reply, person: bool) -> Reply {
        if !reply.ok || !self.machines.any_online() {
            return reply;
        }
        let Some(mut sessions) = reply
            .result
            .clone()
            .and_then(|value| serde_json::from_value::<SessionsReply>(value).ok())
        else {
            return reply;
        };
        self.merge_node_sessions(&mut sessions, person);
        Reply::ok(&sessions)
    }

    // Resolve only at the originating hop. A forwarded selector is
    // meaningless on the next machine, even if its ID happens to exist.
    pub(super) fn bind_spawn_caller(&self, request: &mut Request) -> Result<(), IpcError> {
        use ipc::RemoteSpawnCaller;
        let Request::Spawn {
            session,
            committee,
            remote_caller,
            ..
        } = request
        else {
            return Err(IpcError::bad_request("not a spawn"));
        };
        let shared = self.primary();
        let caller = if crate::a2a_secretary::is_claimed(session) {
            let name = crate::a2a_secretary::senator_of(session)
                .ok_or_else(|| IpcError::new(codes::NO_SESSION, "unknown A2A secretary"))?;
            let declared = shared
                .config
                .a2a_secretaries
                .iter()
                .find(|d| d.name == name)
                .ok_or_else(|| IpcError::new(codes::NO_SESSION, "undeclared A2A secretary"))?;
            if !declared.allows(committee) {
                return Err(IpcError::new(
                    codes::NOT_PRESIDING,
                    "committee outside A2A secretary scope",
                ));
            }
            RemoteSpawnCaller::A2aSecretary(name)
        } else {
            let local = shared.resolve(session)?;
            if !local.is_live() {
                return Err(IpcError::new(
                    codes::NO_SESSION,
                    "the calling session is not live",
                ));
            }
            RemoteSpawnCaller::Session {
                committee: local.committee().cloned(),
                managed_acp: Shared::is_managed_acp(&local),
                senator: local.agent,
            }
        };
        *remote_caller = Some(caller);
        *session = SessionSelector::default();
        Ok(())
    }

    async fn spawn_on_node(self: &Arc<Self>, request: Request) -> Reply {
        let caller_is_agent =
            selector_of(&request).is_some_and(|selector| *selector != SessionSelector::default());
        self.spawn_on_node_as(request, caller_is_agent).await
    }

    /// A spawn naming another machine, for the person or (`caller_is_agent`)
    /// one of their agents.
    async fn spawn_on_node_as(
        self: &Arc<Self>,
        mut request: Request,
        caller_is_agent: bool,
    ) -> Reply {
        let Request::Spawn {
            session,
            remote_caller,
            machine,
            secretary,
            chair,
            model,
            ..
        } = &mut request
        else {
            return Reply::err(IpcError::bad_request("not a spawn"));
        };
        let Some(target) = machine.take() else {
            return Reply::err(IpcError::bad_request("no machine named"));
        };
        if caller_is_agent {
            let paths = Paths::new(&self.primary().home);
            if !crate::remote::agent_spawn_allowed(&paths, target.as_str()) {
                return Reply::err(IpcError::new(
                    codes::NOT_A_PERSON,
                    format!(
                        "An agent may not start a session on another machine ({target}) on its own. Ask the person to start it there (the Senate app, or `senate` on this machine), or ask them to allow it by adding \"{target}\" to [remote] allow_agent_spawn_from in this machine's senate.toml."
                    ),
                ));
            }
            if *secretary || *chair {
                return Reply::err(IpcError::new(
                    codes::NOT_A_PERSON,
                    "Only a person may start a chair or a secretary on another machine.",
                ));
            }
            if let Some(refused) = self.primary().refuse_agent_acp_override_for(true, model) {
                return refused;
            }
        }
        if !self.machines.online(target.as_str()) {
            return Reply::err(offline(target.as_str()));
        }
        if caller_is_agent && remote_caller.is_none() {
            if *session == SessionSelector::default() {
                return super::node_mode::agent_spawn_refusal();
            }
            if let Err(error) = self.bind_spawn_caller(&mut request) {
                return Reply::err(error);
            }
        } else {
            *session = SessionSelector::default();
        }
        let reply = self
            .forward(target.as_str(), request, caller_is_agent, SPAWN_TIMEOUT)
            .await;
        if reply.ok {
            self.machines.publish();
        }
        reply
    }

    /// A compute node's request to this machine's Senate server, sent as
    /// this machine's own ([`crate::remote::node_api`]).
    pub(crate) async fn node_api(
        &self,
        request: crate::remote::node_api::ApiRequest,
    ) -> Result<reqwest::Response, String> {
        self.primary()
            .api
            .forward(request.method, &request.path, request.headers, request.body)
            .await
            .map_err(|error| error.to_string())
    }

    /// One of compute node `node`'s own requests (`node_call`): what its
    /// person (or, for a spawn and the listings, one of its agents) asks of
    /// every machine: the machines, every machine's sessions, a spawn on
    /// another machine, a request about a session the node does not have.
    /// `Err` refuses it.
    pub(crate) async fn node_up_call(
        self: &Arc<Self>,
        node: &str,
        mut request: Request,
        user_verified: bool,
        caller_is_agent: bool,
    ) -> Result<Reply, String> {
        let admitted = match &request {
            Request::Machines | Request::Sessions | Request::Spawn { .. } => true,
            Request::Timeline { .. }
            | Request::Docket { .. }
            | Request::Roster
            | Request::Aliases
            | Request::Stop { .. }
            | Request::ApproveSession { .. }
            | Request::FindSession { .. } => !caller_is_agent,
            _ => false,
        };
        if !admitted {
            return Err("this request is not served for a compute node".into());
        }
        if let Request::Spawn {
            remote_caller,
            machine,
            ..
        } = &request
        {
            if caller_is_agent != remote_caller.is_some() {
                return Ok(super::node_mode::agent_spawn_refusal());
            }
            // Other targets are checked in spawn_on_node_as.
            if caller_is_agent
                && machine
                    .as_ref()
                    .is_none_or(|target| target.as_str() == self.machines.local())
                && !crate::remote::agent_spawn_allowed(
                    &Paths::new(&self.primary().home),
                    self.machines.local(),
                )
            {
                return Ok(Reply::err(IpcError::new(
                    codes::NOT_A_PERSON,
                    "agent spawn destination absent from [remote] allow_agent_spawn_from",
                )));
            }
        }
        let user_verified = user_verified && !caller_is_agent;
        if crate::remote::app_requires_verification(&request) && !user_verified && !caller_is_agent
        {
            return Err(
                "confirm this Speaker action with your person on the compute node first".into(),
            );
        }
        if let Some(selector) = super::front::selector_mut(&mut request) {
            // A selector names a session on the node, not here.
            *selector = SessionSelector::default();
        }
        tracing::info!(
            node,
            kind = %crate::remote::app_kind(&request),
            user_verified,
            caller_is_agent,
            "serving a compute node's request"
        );
        let person = !caller_is_agent;
        let origin = if person {
            super::remote_app::REMOTE_APP
        } else {
            "session"
        };
        let call = approval_guard::VERIFIED_ORIGIN.scope(origin, async {
            match request {
                Request::Sessions => {
                    self.with_node_sessions(wrap(self.primary().on_sessions(person).await), person)
                }
                Request::Spawn {
                    machine: Some(ref target),
                    ..
                } if target.as_str() != self.machines.local() => {
                    self.spawn_on_node_as(request, caller_is_agent).await
                }

                Request::Spawn {
                    ref mut machine, ..
                } => {
                    *machine = None;
                    if caller_is_agent {
                        Box::pin(self.primary().dispatch(request)).await
                    } else {
                        Box::pin(self.dispatch_authorized(request)).await
                    }
                }
                request => Box::pin(self.dispatch_authorized(request)).await,
            }
        });
        Ok(USER_VERIFIED.scope(user_verified, call).await)
    }

    /// This machine, then each compute node: online, and paired with the
    /// `node` grant but not connected.
    pub(super) async fn on_machines(&self) -> Result<MachinesReply, IpcError> {
        let shared = self.primary();
        let profiles = shared
            .launch_profiles()
            .unwrap_or_default()
            .into_iter()
            .map(|(name, profile)| NodeProfile {
                name,
                runtime: serde_json::to_value(profile.runtime)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                note: profile.note,
            })
            .collect();
        let trusted_repos = shared
            .worktrees_config()
            .map(|config| {
                config
                    .trusted_repos
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect()
            })
            .unwrap_or_default();
        let session_count = shared
            .session_rows(false, None)
            .await
            .map(|reply| reply.rows.len() + reply.local_rows.len())
            .unwrap_or_default();
        let hello = NodeHello::this_machine(profiles, trusted_repos);
        let local_update = self.update.local_info();
        let mut machines = vec![MachineInfo {
            name: self.machines.local().to_owned(),
            is_local: true,
            online: true,
            os: hello.os,
            arch: hello.arch,
            version: hello.version,
            connected_at: None,
            last_seen: None,
            profiles: hello.profiles,
            trusted_repos: hello.trusted_repos,
            session_count,
            hardware: hello.hardware,
            // This machine's own: its person may update it.
            update_capable: local_update.capable,
            update_available: local_update.available,
            update_phase: local_update.phase,
        }];
        let online = self.machines.machines();
        let mut offline: Vec<MachineInfo> = self
            .remote
            .as_ref()
            .map(|remote| remote.node_devices())
            .unwrap_or_default()
            .into_iter()
            .filter(|device| !online.iter().any(|machine| machine.name == device.name))
            .map(|device| MachineInfo {
                name: device.name,
                is_local: false,
                online: false,
                os: String::new(),
                arch: String::new(),
                version: String::new(),
                connected_at: None,
                last_seen: None,
                profiles: Vec::new(),
                trusted_repos: Vec::new(),
                session_count: 0,
                hardware: None,
                update_capable: false,
                update_available: None,
                update_phase: None,
            })
            .collect();
        offline.sort_by(|a, b| a.name.cmp(&b.name));
        offline.dedup_by(|a, b| a.name == b.name);
        machines.extend(online);
        machines.extend(offline);
        Ok(MachinesReply {
            local: self.machines.local().to_owned(),
            machines,
        })
    }

    /// Add every online node's sessions after this machine's. Without the
    /// person (`person`), no transcript title.
    pub(crate) fn merge_node_sessions(&self, reply: &mut SessionsReply, person: bool) {
        let (mut rows, mut local) = self.machines.sessions();
        if !person {
            for row in &mut rows {
                row.title = None;
            }
            for row in &mut local {
                row.title = None;
            }
        }
        reply.rows.extend(rows);
        reply.local_rows.extend(local);
    }

    /// `timeline_watch` for a session on a compute node: its lines, relayed
    /// from the node's reverse stream. `None`: this machine's own.
    pub(crate) async fn node_timeline_watch(
        &self,
        session_id: &str,
        after: u64,
        mut reader: impl tokio::io::AsyncBufRead + Unpin + Send,
        mut write: impl AsyncWrite + Unpin + Send,
        mut shutdown: watch::Receiver<bool>,
    ) -> Option<()> {
        let node = self.node_of_session(session_id)?;
        // Gzipped only from a node that said it writes that: an older one
        // would leave `gzip` unread and write its lines plain anyway.
        let gzip = self.machines.binary_pack(&node);
        let target = NodeStreamTarget::TimelineWatch {
            session_id: session_id.to_owned(),
            after,
            gzip,
        };
        match self.machines.open_node_stream(&node, target).await {
            Ok(stream) => {
                let (from, _to) = tokio::io::split(stream);
                let mut from = tokio::io::BufReader::new(from);
                let relay = async {
                    if gzip {
                        if let Err(error) = node::unpack_lines(&mut from, &mut write).await {
                            tracing::debug!(node = %node, %error, "a node's gzipped timeline did not read");
                        }
                    } else {
                        let _ = tokio::io::copy_buf(&mut from, &mut write).await;
                    }
                };
                let mut byte = [0u8; 1];
                tokio::select! {
                    () = relay => {}
                    // A dedicated stream accepts no further input; a close
                    // ends it.
                    _ = reader.read(&mut byte) => {}
                    _ = shutdown.wait_for(|stopping| *stopping) => {}
                }
            }
            Err(message) => {
                send_ipc_line(
                    &mut write,
                    &Reply::err(IpcError::new(codes::MACHINE_OFFLINE, message)),
                )
                .await;
            }
        }
        Some(())
    }
}

#[cfg(test)]
#[path = "machines_tests.rs"]
pub(super) mod tests;
