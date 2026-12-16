//! A daemon serving as a compute node ([`crate::remote::node`]).
//!
//! `senated --node` (or `senated --machine` with `[node]` in senate.toml)
//! starts the daemon with [`super::start_node`]: its Senate is its control
//! plane's, reached through [`crate::remote::node_api`], and a
//! [`NodeConnector`] serves what the control plane asks ([`FrontNode`]) on
//! the node's own front, reconnecting when the control plane comes back.
//! The node's sessions run on whether it is connected or not.
//!
//! The node's own socket routes what is every machine's, or another's, to
//! the control plane ([`HubLink`]): the machines; every machine's sessions
//! (this machine's own when the control plane cannot be reached); a spawn
//! naming another machine; a request about a session this machine does not
//! have. What is this machine's stays here with no hop, and what the
//! control plane sent is always served here: it never goes back.

use super::front::selector_mut;
use super::front::selector_of;
use super::*;
use crate::ipc::{MachineInfo, MachinesReply, NodeStatus, SessionsReply};
use crate::remote::node::{
    self, NodeConnector, NodeHandler, NodeHello, NodeSessions, NodeStreamConn, NodeStreamTarget,
};
use std::sync::atomic::AtomicBool;
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// How long a node waits for its control plane's answer to a spawn.
const HUB_SPAWN_TIMEOUT: Duration = Duration::from_secs(180);
/// Any other request.
const HUB_CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// The pipe between a gzipped timeline stream and its packing.
const TIMELINE_PIPE: usize = 64 * 1024;
/// How long the control plane's session listing serves the callers that
/// ask after it ([`HubSessionsCache`]).
pub(crate) const HUB_SESSIONS_TTL: Duration = Duration::from_millis(1500);

/// The control plane's last session listing on a compute node: callers
/// that ask at once share one call to the control plane (the first asks,
/// the others wait for its answer), and for [`HUB_SESSIONS_TTL`] after it
/// the answer serves them all, unless this machine's sessions changed
/// since. Only the control plane's part is kept: this machine's own
/// sessions are read for each caller.
pub(crate) struct HubSessionsCache {
    state: tokio::sync::Mutex<HubSessionsState>,
}

struct HubSessionsState {
    /// This machine's watch events: a change of sessions drops the
    /// listing.
    events: broadcast::Receiver<WatchEvent>,
    /// The listing and when it came, for an agent's view (0) and the
    /// person's (1).
    entries: [Option<(Instant, Reply)>; 2],
}

impl HubSessionsState {
    /// Whether this machine's sessions changed since last looked (a missed
    /// event counts as a change).
    fn changed(&mut self) -> bool {
        let mut changed = false;
        loop {
            match self.events.try_recv() {
                Ok(WatchEvent::Sessions) | Err(broadcast::error::TryRecvError::Lagged(_)) => {
                    changed = true;
                }
                Ok(_) => {}
                Err(_) => return changed,
            }
        }
    }
}

impl HubSessionsCache {
    pub(crate) fn new(events: broadcast::Receiver<WatchEvent>) -> Self {
        Self {
            state: tokio::sync::Mutex::new(HubSessionsState {
                events,
                entries: [None, None],
            }),
        }
    }

    /// The control plane's listing for `person`'s view: fresh enough from
    /// the last call, or from one `fetch` that every caller now waits on.
    pub(crate) async fn listing<F>(&self, person: bool, fetch: impl FnOnce() -> F) -> Reply
    where
        F: Future<Output = Reply>,
    {
        let mut state = self.state.lock().await;
        if state.changed() {
            state.entries = [None, None];
        }
        let slot = usize::from(person);
        if let Some((at, reply)) = &state.entries[slot]
            && at.elapsed() < HUB_SESSIONS_TTL
        {
            return reply.clone();
        }
        let reply = fetch().await;
        // A change while it was asked: the answer may be from before it.
        let changed = state.changed();
        if changed {
            state.entries = [None, None];
        } else if reply.ok {
            state.entries[slot] = Some((Instant::now(), reply.clone()));
        }
        reply
    }
}

/// A compute node's control plane: its name here, the way to reach it,
/// and whether the node's tunnel to it is up now.
pub(crate) struct HubLink {
    pub(crate) name: String,
    pub(crate) client: crate::remote::Client,
    pub(crate) connected: Arc<AtomicBool>,
}

impl HubLink {
    pub(crate) fn new(name: String, client: crate::remote::Client) -> Self {
        Self {
            name,
            client,
            connected: Arc::default(),
        }
    }

    pub(super) fn online(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub(super) fn offline(&self) -> IpcError {
        IpcError::new(
            codes::MACHINE_OFFLINE,
            format!(
                "the control plane {} cannot be reached now; this machine's own sessions keep running",
                self.name
            ),
        )
    }

    /// `request` answered by the control plane for this machine's person
    /// (or, `caller_is_agent`, one of its agents).
    async fn call(&self, request: &Request, caller_is_agent: bool) -> Reply {
        if !self.online() {
            return Reply::err(self.offline());
        }
        // A person's own request on this socket was confirmed here.
        let user_verified =
            !caller_is_agent && machines::USER_VERIFIED.try_with(|v| *v).unwrap_or(true);
        let timeout = if matches!(request, Request::Spawn { .. }) {
            HUB_SPAWN_TIMEOUT
        } else {
            HUB_CALL_TIMEOUT
        };
        match self
            .client
            .node_call(request, user_verified, caller_is_agent, timeout)
            .await
        {
            Ok(reply) => reply,
            Err(error) => match error.downcast_ref::<crate::remote::Refused>() {
                Some(refused) => Reply::err(IpcError::bad_request(refused.0.clone())),
                None => {
                    tracing::debug!(error = %format!("{error:#}"), "the control plane did not answer");
                    Reply::err(self.offline())
                }
            },
        }
    }
}

/// Run the node's side of its control plane's tunnel for `front` until
/// `shutdown`: connect, serve, and connect again with backoff when it is
/// lost, keeping `hub`'s `connected` up to date.
pub(crate) async fn run_connector(
    front: Arc<Front>,
    hub: Arc<HubLink>,
    shutdown: watch::Receiver<bool>,
) {
    let handler = Arc::new(FrontNode::new(front, hub.name.clone()));
    NodeConnector::new(hub.client.clone(), handler)
        .with_status(hub.connected.clone())
        .run(shutdown)
        .await;
}

/// A daemon serving as a compute node: what its control plane asks, run
/// on its own front.
pub(crate) struct FrontNode {
    front: Arc<Front>,
    /// The control plane's name here, for the log.
    hub: String,
    changes: SessionChanges,
}

impl FrontNode {
    /// `hello` with what this machine says of its update.
    fn with_update(&self, mut hello: NodeHello) -> NodeHello {
        let info = self.front.update.local_info();
        hello.update = true;
        hello.update_remote = info.remote;
        hello.update_available = info.available;
        hello.update_phase = info.phase;
        hello
    }

    pub(crate) fn new(front: Arc<Front>, hub: String) -> Self {
        let changes = SessionChanges::new(front.watch().subscribe());
        Self {
            front,
            hub,
            changes,
        }
    }
}

/// A node's sessions' changes, heard on one subscription for as long as
/// the node serves: one announced while the node lists its sessions (a
/// session's last hook as it stops) waits for the next wait instead of
/// being missed between two subscriptions.
pub(crate) struct SessionChanges {
    events: tokio::sync::Mutex<broadcast::Receiver<WatchEvent>>,
}

impl SessionChanges {
    pub(crate) fn new(events: broadcast::Receiver<WatchEvent>) -> Self {
        Self {
            events: tokio::sync::Mutex::new(events),
        }
    }

    /// Returns at the next change of sessions, at once when one came since
    /// the last wait (or some were missed), and after `refresh` without
    /// one.
    pub(crate) async fn next(&self, refresh: Duration) {
        let mut events = self.events.lock().await;
        let _ = tokio::time::timeout(refresh, async {
            loop {
                match events.recv().await {
                    Ok(WatchEvent::Sessions) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        return;
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        std::future::pending::<()>().await;
                    }
                }
            }
        })
        .await;
    }
}

/// What a node runs for its control plane: the person's session acts and
/// reads that routing sends, nothing else.
///
/// `update_status`, and `update_apply` under the node's own gate
/// ([`super::update::node_gate`]); never `update_policy_confirm`, which
/// only a person on the node confirms.
pub(crate) fn node_admits(request: &Request) -> bool {
    matches!(
        request,
        Request::Ping
            | Request::Status
            | Request::Profiles
            | Request::Sessions
            | Request::Spawn { .. }
            | Request::Timeline { .. }
            | Request::Stop { .. }
            | Request::ApproveSession { .. }
            | Request::FindSession { .. }
            | Request::UpdateStatus
            | Request::UpdateApply { .. }
    )
}

impl NodeHandler for FrontNode {
    async fn hello(&self) -> NodeHello {
        self.front
            .on_machines()
            .await
            .ok()
            .and_then(|reply| reply.machines.into_iter().find(|machine| machine.is_local))
            .map(|me| NodeHello {
                os: me.os,
                arch: me.arch,
                version: me.version,
                profiles: me.profiles,
                trusted_repos: me.trusted_repos,
                hardware: me.hardware,
                ..NodeHello::this_machine(Vec::new(), Vec::new())
            })
            .map(|hello| self.with_update(hello))
            .unwrap_or_else(|| self.with_update(NodeHello::this_machine(Vec::new(), Vec::new())))
    }

    async fn sessions(&self) -> NodeSessions {
        match self.front.primary().on_sessions(true).await {
            Ok(reply) => NodeSessions {
                sessions: reply.rows,
                local_sessions: reply.local_rows,
            },
            Err(_) => NodeSessions::default(),
        }
    }

    async fn changed(&self) {
        self.changes.next(node::NODE_REFRESH).await;
    }

    async fn call(
        &self,
        mut request: Request,
        user_verified: bool,
        caller_is_agent: bool,
    ) -> Result<Reply, String> {
        if !node_admits(&request) {
            return Err("this request is not served for a control plane".into());
        }
        // Updating this machine: its own policy, the person, and only a
        // version string from the control plane.
        if let Request::UpdateApply {
            version,
            restart,
            machines,
        } = request
        {
            tracing::info!(hub = %self.hub, user_verified, caller_is_agent, "the control plane asks this machine to update");
            return Box::pin(self.front.on_node_update_apply(
                version,
                restart,
                &machines,
                (user_verified, caller_is_agent),
            ))
            .await;
        }
        // A Speaker-level act needs the person's verification, as from a
        // paired device of this machine's own.
        if crate::remote::app_requires_verification(&request) && !user_verified {
            return Err(
                "confirm with Face ID or Touch ID for this Speaker action on the control plane"
                    .into(),
            );
        }
        if let Some(selector) = selector_mut(&mut request) {
            // A selector names a session on the control plane, not here.
            *selector = SessionSelector::default();
        }
        match &request {
            Request::Spawn { remote_caller, .. } if caller_is_agent != remote_caller.is_some() => {
                return Ok(agent_spawn_refusal());
            }
            Request::Spawn { .. } => (),
            _ if caller_is_agent => {
                return Err("an agent may not dispatch requests on this machine".into());
            }
            _ => (),
        }
        tracing::info!(
            hub = %self.hub,
            kind = %crate::remote::app_kind(&request),
            user_verified,
            caller_is_agent,
            "serving a control plane's request"
        );
        let front = self.front.clone();
        let counted = super::update::counts_as_write(&request);
        if counted && front.update.restarting() {
            return Err(super::update::restarting_refusal().message);
        }
        let _write = counted.then(|| self.front.update.write());
        Ok(Box::pin(approval_guard::VERIFIED_ORIGIN.scope(
            if caller_is_agent {
                NODE_ORIGIN
            } else {
                NODE_PERSON_ORIGIN
            },
            async move {
                if caller_is_agent {
                    Box::pin(front.primary().dispatch(request)).await
                } else {
                    Box::pin(front.dispatch_authorized(request)).await
                }
            },
        ))
        .await)
    }

    async fn stream(&self, target: NodeStreamTarget, conn: NodeStreamConn) {
        match target {
            NodeStreamTarget::TimelineWatch {
                session_id,
                after,
                gzip,
            } => {
                if let Err(error) = self.front.primary().timeline_session(&session_id) {
                    conn.refuse(&error.message).await;
                    return;
                }
                let Ok(stream) = conn.accept().await else {
                    return;
                };
                let (reader, writer) = tokio::io::split(stream);
                let reader = tokio::io::BufReader::new(reader);
                let (_running, shutdown) = watch::channel(false);
                if !gzip {
                    Box::pin(session_timeline::serve(
                        self.front.primary(),
                        session_id,
                        after,
                        reader,
                        writer,
                        shutdown,
                    ))
                    .await;
                    return;
                }
                // The timeline's lines go through a pipe to be packed. Its
                // end drops when the timeline ends, and the packing ends
                // after the last line; a stream the packing cannot write
                // fails the timeline's next write.
                let (lines, packing) = tokio::io::duplex(TIMELINE_PIPE);
                let serving = Box::pin(session_timeline::serve(
                    self.front.primary(),
                    session_id,
                    after,
                    reader,
                    lines,
                    shutdown,
                ));
                let packing = async move {
                    if let Err(error) =
                        node::pack_lines(tokio::io::BufReader::new(packing), writer).await
                    {
                        tracing::debug!(%error, "a gzipped timeline stream ended");
                    }
                };
                tokio::join!(serving, packing);
            }
            NodeStreamTarget::Attach {
                session,
                user_verified,
            } => {
                self.terminal(conn, &session, true, user_verified, false)
                    .await
            }
            NodeStreamTarget::Watch {
                session,
                report_views,
            } => {
                self.terminal(conn, &session, false, false, report_views)
                    .await
            }
            NodeStreamTarget::SessionDrop { head } => {
                Box::pin(session_drop::serve_node_drop(&self.front, head, conn)).await
            }
            NodeStreamTarget::SessionFileRead {
                session_id,
                path,
                max_bytes,
                gzip,
            } => {
                let read = (session_id, path, max_bytes, gzip);
                Box::pin(session_drop::serve_node_read(&self.front, read, conn)).await
            }
        }
    }
}

impl FrontNode {
    async fn terminal(
        &self,
        conn: NodeStreamConn,
        session: &str,
        attach: bool,
        user_verified: bool,
        report_views: bool,
    ) {
        let host = tokio::time::timeout(
            node::terminal_readiness(attach),
            self.front
                .remote_terminal(session, attach, &self.hub, user_verified),
        )
        .await;
        match host {
            Ok(Ok(host)) => {
                let Ok(stream) = conn.accept().await else {
                    return;
                };
                if let Err(error) =
                    crate::remote::terminal_relay(stream, host, attach, report_views).await
                {
                    tracing::debug!(%error, "a control plane's terminal stream ended");
                }
            }
            Ok(Err(error)) => conn.refuse(&error.to_string()).await,
            Err(_) => conn.refuse("The terminal access request timed out").await,
        }
    }
}

/// Whether the control plane refused `reply`'s request as one it does not
/// serve for a compute node: one from before it did.
pub(super) fn not_served_for_a_node(reply: &Reply) -> bool {
    reply.error.as_ref().is_some_and(|error| {
        error
            .message
            .contains("this request is not served for a compute node")
    })
}

/// Protocol v7 clears the remote session selector. Dispatching that
/// default selector would grant local person authority, even for worktrees.
pub(super) fn agent_spawn_refusal() -> Reply {
    Reply::err(IpcError::new(
        codes::NOT_A_PERSON,
        "Agent authority missing or inconsistent on the receiving machine. Upgrade both machines to carry remote agent authority.",
    ))
}

/// The origin the log records for a control plane's act on a node.
pub(crate) const NODE_ORIGIN: &str = "remote-node";
/// Only the control plane's person calls can author a local person audit.
pub(crate) const NODE_PERSON_ORIGIN: &str = "remote-node-person";

impl Front {
    /// The control plane to route through: on a compute node, for a
    /// request that did not come from that control plane (which is always
    /// served here).
    pub(super) fn hub_route(&self) -> Option<&Arc<HubLink>> {
        let from_hub = approval_guard::VERIFIED_ORIGIN
            .try_with(|origin| matches!(*origin, NODE_ORIGIN | NODE_PERSON_ORIGIN))
            .unwrap_or(false);
        self.hub.as_ref().filter(|_| !from_hub)
    }

    /// Whether this machine has session `session_id`: then it is served
    /// here, with no hop.
    pub(super) fn has_local_session(&self, session_id: &str) -> bool {
        let store = &self.primary().store;
        store.session(session_id).ok().flatten().is_some()
            || store.session_host(session_id).ok().flatten().is_some()
    }

    /// The control plane that has session `session_id`, for a stream
    /// asked on this node's socket: `None` serves it here.
    pub(super) fn hub_of_session(&self, session_id: &str) -> Option<Arc<HubLink>> {
        let hub = self.hub_route()?;
        (!self.has_local_session(session_id)).then(|| hub.clone())
    }

    /// On a compute node, answer `request` through the control plane when
    /// it is every machine's or another's; `None` serves it here.
    pub(super) async fn route_to_hub(self: &Arc<Self>, request: &mut Request) -> Option<Reply> {
        let hub = self.hub_route()?.clone();
        let caller_is_agent =
            selector_of(request).is_some_and(|selector| *selector != SessionSelector::default());
        match request {
            Request::Machines => Some(self.hub_machines(&hub, caller_is_agent).await),
            Request::Sessions => Some(self.hub_sessions(&hub, !caller_is_agent).await),
            Request::Spawn {
                machine: Some(target),
                ..
            } if target.as_str() != self.machines.local() => {
                if caller_is_agent && let Err(error) = self.bind_spawn_caller(request) {
                    return Some(Reply::err(error));
                }
                Some(hub.call(request, caller_is_agent).await)
            }
            Request::Timeline { session_id, .. }
                if !caller_is_agent && !self.has_local_session(session_id) =>
            {
                Some(hub.call(request, false).await)
            }
            Request::Docket { .. } | Request::Roster | Request::Aliases
                if !caller_is_agent && hub.online() =>
            {
                // One hop to the control plane avoids the Senate requests
                // each would make through it (per committee, for a docket
                // and a roster); an older control plane that does not serve
                // them for a compute node leaves them to this machine.
                let reply = hub.call(request, false).await;
                if not_served_for_a_node(&reply) {
                    return None;
                }
                Some(match request {
                    Request::Roster => self.with_local_roster(reply),
                    Request::Aliases => {
                        if let Some(aliases) = reply
                            .ok
                            .then(|| reply.result.clone())
                            .flatten()
                            .and_then(|value| {
                                serde_json::from_value::<senate_core::alias::KnownAliases>(value)
                                    .ok()
                            })
                        {
                            *lock(&self.primary().display_aliases) =
                                Some((Instant::now(), aliases));
                        }
                        reply
                    }
                    _ => reply,
                })
            }
            _ => None,
        }
    }

    /// The control plane's roster, with this machine's own sessions and
    /// pauses merged in as they are here.
    fn with_local_roster(&self, reply: Reply) -> Reply {
        let Some(mut committees) =
            reply
                .ok
                .then(|| reply.result.clone())
                .flatten()
                .and_then(|value| {
                    serde_json::from_value::<Vec<crate::ipc::RosterCommittee>>(value).ok()
                })
        else {
            return reply;
        };
        match self.primary().with_local_roster(&mut committees) {
            Ok(()) => Reply::ok(&committees),
            Err(error) => {
                tracing::warn!(%error, "this machine's sessions did not merge into the roster");
                reply
            }
        }
    }

    /// The control plane to try a person's request about a session on
    /// when this machine fails it: one named by a senator this machine
    /// may not have.
    pub(super) fn hub_fallback(&self, request: &Request) -> Option<Arc<HubLink>> {
        let hub = self.hub_route()?;
        let person =
            selector_of(request).is_none_or(|selector| *selector == SessionSelector::default());
        let about_a_session = matches!(
            request,
            Request::Stop { .. } | Request::ApproveSession { .. } | Request::FindSession { .. }
        );
        (person && about_a_session && hub.online()).then(|| hub.clone())
    }

    /// `request` on the control plane, after this machine failed it.
    pub(super) async fn hub_call(&self, hub: &HubLink, request: &Request) -> Reply {
        hub.call(request, false).await
    }

    /// The listing of sessions for this socket: on a compute node, every
    /// machine's from the control plane (this machine's own when it cannot
    /// be reached); on a control plane, its own and its nodes'.
    pub(super) async fn sessions_view(self: &Arc<Self>, person: bool) -> Reply {
        if let Some(hub) = self.hub_route().cloned() {
            return self.hub_sessions(&hub, person).await;
        }
        let reply = wrap(self.primary().on_sessions(person).await);
        self.with_node_sessions(reply, person)
    }

    /// Every machine's sessions, as the control plane lists them, with
    /// this machine's own as they are now; this machine's alone, each
    /// tagged with its name, when the control plane cannot be reached.
    async fn hub_sessions(self: &Arc<Self>, hub: &HubLink, person: bool) -> Reply {
        let local = match self.primary().on_sessions(person).await {
            Ok(reply) => reply,
            Err(error) => return Reply::err(error),
        };
        let here = self.machines.local().to_owned();
        let mut merged = SessionsReply {
            rows: Vec::new(),
            local_rows: Vec::new(),
            ..local.clone()
        };
        let reply = self
            .hub_sessions_cache
            .listing(person, || hub.call(&Request::Sessions, !person))
            .await;
        if let Some(theirs) = reply
            .ok
            .then_some(reply.result)
            .flatten()
            .and_then(|value| serde_json::from_value::<SessionsReply>(value).ok())
        {
            let mine = |machine: &Option<String>| machine.as_deref() == Some(here.as_str());
            for mut row in theirs.rows.into_iter().filter(|row| !mine(&row.machine)) {
                row.machine.get_or_insert_with(|| hub.name.clone());
                merged.rows.push(row);
            }
            for mut row in theirs
                .local_rows
                .into_iter()
                .filter(|row| !mine(&row.machine))
            {
                row.machine.get_or_insert_with(|| hub.name.clone());
                merged.local_rows.push(row);
            }
        } else if reply.ok {
            tracing::warn!(
                "the control plane's session listing did not read; listing this machine's own"
            );
        }
        for mut row in local.rows {
            row.machine = Some(here.clone());
            merged.rows.push(row);
        }
        for mut row in local.local_rows {
            row.machine = Some(here.clone());
            merged.local_rows.push(row);
        }
        Reply::ok(&merged)
    }

    /// The control plane's machines; when it cannot be reached, it (as
    /// not connected) and this machine.
    async fn hub_machines(self: &Arc<Self>, hub: &HubLink, caller_is_agent: bool) -> Reply {
        let reply = hub.call(&Request::Machines, caller_is_agent).await;
        if let Some(mut theirs) = reply
            .ok
            .then(|| reply.result.clone())
            .flatten()
            .and_then(|value| serde_json::from_value::<MachinesReply>(value).ok())
        {
            // This machine answered; the control plane is the one marked
            // `is_local`.
            theirs.local = self.machines.local().to_owned();
            return Reply::ok(&theirs);
        }
        let mut mine = match self.on_machines().await {
            Ok(mine) => mine,
            Err(error) => return Reply::err(error),
        };
        for machine in &mut mine.machines {
            machine.is_local = false;
        }
        let mut machines = vec![MachineInfo {
            name: hub.name.clone(),
            is_local: true,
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
        }];
        machines.extend(mine.machines);
        Reply::ok(&MachinesReply {
            local: self.machines.local().to_owned(),
            machines,
        })
    }

    /// This node's place in `status`: its control plane and whether it is
    /// connected.
    pub(super) fn node_status(&self) -> Option<NodeStatus> {
        self.hub.as_ref().map(|hub| NodeStatus {
            hub: hub.name.clone(),
            machine: self.machines.local().to_owned(),
            connected: hub.online(),
        })
    }

    /// `timeline_watch` for a session of the control plane's, on this
    /// node's socket: its lines, relayed from the control plane's stream.
    pub(super) async fn hub_timeline_watch(
        &self,
        hub: &HubLink,
        session_id: String,
        after: u64,
        mut reader: impl tokio::io::AsyncBufRead + Unpin + Send,
        mut write: impl AsyncWrite + Unpin + Send,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let stream = crate::remote::AppStream::Timeline { session_id, after };
        let (stream, keepalive) = match hub.client.app_stream_kept_alive(stream).await {
            Ok(opened) => opened,
            Err(error) => {
                let error = match error.downcast_ref::<crate::remote::Refused>() {
                    Some(refused) => IpcError::bad_request(refused.0.clone()),
                    None => hub.offline(),
                };
                send_ipc_line(&mut write, &Reply::err(error)).await;
                return;
            }
        };
        let mut lines = stream.lines();
        let mut byte = [0u8; 1];
        loop {
            tokio::select! {
                line = lines.next_line() => match line {
                    Ok(Some(line)) if keepalive && line.trim().is_empty() => {}
                    Ok(Some(line)) => {
                        if write.write_all(line.as_bytes()).await.is_err()
                            || write.write_all(b"\n").await.is_err()
                            || write.flush().await.is_err()
                        {
                            return;
                        }
                    }
                    _ => return,
                },
                // A dedicated stream accepts no further input; a close ends it.
                _ = tokio::io::AsyncReadExt::read(&mut reader, &mut byte) => return,
                () = async { let _ = shutdown.wait_for(|stopping| *stopping).await; } => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session that stops while the node lists its sessions announces
    /// it between two waits: the one subscription keeps it for the next.
    #[tokio::test(start_paused = true)]
    async fn a_change_announced_between_waits_is_not_missed() {
        let (watch, events) = broadcast::channel(16);
        let changes = SessionChanges::new(events);
        let _ = watch.send(WatchEvent::Sessions);
        changes.next(node::NODE_REFRESH).await;
        // Announced while the node was listing, before it waits again.
        let _ = watch.send(WatchEvent::Sessions);
        let started = tokio::time::Instant::now();
        changes.next(node::NODE_REFRESH).await;
        assert_eq!(started.elapsed(), Duration::ZERO, "the stop was kept");
        // Nothing since: it waits for the refresh.
        changes.next(node::NODE_REFRESH).await;
        assert_eq!(started.elapsed(), node::NODE_REFRESH);
    }

    /// Callers that ask a node for every machine's sessions at once share
    /// one call to the control plane; its answer serves the next ones for
    /// a moment, unless this machine's sessions changed.
    #[tokio::test(start_paused = true)]
    async fn concurrent_session_listings_share_one_call_to_the_control_plane() {
        use std::sync::atomic::AtomicUsize;
        let (watch, events) = broadcast::channel(16);
        let cache = Arc::new(HubSessionsCache::new(events));
        let calls = Arc::new(AtomicUsize::new(0));
        let ask = |cache: Arc<HubSessionsCache>, calls: Arc<AtomicUsize>, person: bool| async move {
            cache
                .listing(person, || async {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Reply::ok(&n)
                })
                .await
        };
        // Eight at once: one call, one answer for all.
        let replies =
            futures::future::join_all((0..8).map(|_| ask(cache.clone(), calls.clone(), true)))
                .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(replies.iter().all(|reply| reply.result == Some(1.into())));
        // Fresh: served from the last answer.
        tokio::time::sleep(Duration::from_millis(500)).await;
        ask(cache.clone(), calls.clone(), true).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // The agents' view is a listing of its own.
        ask(cache.clone(), calls.clone(), false).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // This machine's sessions changed: asked again at once.
        let _ = watch.send(WatchEvent::Sessions);
        let reply = ask(cache.clone(), calls.clone(), true).await;
        assert_eq!(reply.result, Some(3.into()));
        // Other events change nothing.
        let _ = watch.send(WatchEvent::Roles);
        ask(cache.clone(), calls.clone(), true).await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        // Stale after its moment.
        tokio::time::sleep(HUB_SESSIONS_TTL).await;
        ask(cache.clone(), calls.clone(), true).await;
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        // A failed answer is not kept.
        let _ = watch.send(WatchEvent::Sessions);
        let failed = cache
            .listing(true, || async { Reply::err(IpcError::bad_request("down")) })
            .await;
        assert!(!failed.ok);
        ask(cache.clone(), calls.clone(), true).await;
        assert_eq!(calls.load(Ordering::SeqCst), 5);
    }

    /// Missed changes (a lagging subscription) are a change too.
    #[tokio::test(start_paused = true)]
    async fn a_lagging_subscription_is_a_change() {
        let (watch, events) = broadcast::channel(2);
        let changes = SessionChanges::new(events);
        for _ in 0..5 {
            let _ = watch.send(WatchEvent::Sessions);
        }
        let started = tokio::time::Instant::now();
        changes.next(node::NODE_REFRESH).await;
        assert_eq!(started.elapsed(), Duration::ZERO);
    }
}
