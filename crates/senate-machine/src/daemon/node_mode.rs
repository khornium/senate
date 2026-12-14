//! A daemon serving as a compute node ([`crate::remote::node`]): what its
//! control plane asks, run on its own front. `senated --node` (multi-machine
//! phase 2.2) runs a [`crate::remote::node::NodeConnector`] with it; until
//! then only the tests do.
#![cfg_attr(not(test), allow(dead_code))]

use super::front::selector_mut;
use super::*;
use crate::remote::node::{
    self, NodeHandler, NodeHello, NodeSessions, NodeStreamConn, NodeStreamTarget,
};

/// A daemon serving as a compute node: what its control plane asks, run
/// on its own front.
pub(crate) struct FrontNode {
    front: Arc<Front>,
    /// The control plane's name here, for the log.
    hub: String,
}

impl FrontNode {
    pub(crate) fn new(front: Arc<Front>, hub: String) -> Self {
        Self { front, hub }
    }
}

/// What a node runs for its control plane: the person's session acts and
/// reads that routing sends, nothing else.
fn node_admits(request: &Request) -> bool {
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
            })
            .unwrap_or_else(|| NodeHello::this_machine(Vec::new(), Vec::new()))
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
        let mut events = self.front.watch().subscribe();
        let _ = tokio::time::timeout(node::NODE_REFRESH, async {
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

    async fn call(
        &self,
        mut request: Request,
        user_verified: bool,
        caller_is_agent: bool,
    ) -> Result<Reply, String> {
        if !node_admits(&request) {
            return Err("this request is not served for a control plane".into());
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
        if caller_is_agent {
            match &request {
                Request::Spawn {
                    chair,
                    secretary,
                    model,
                    ..
                } => {
                    if *chair || *secretary {
                        return Err("an agent may not start a chair or a secretary here".into());
                    }
                    if model.acp.permission_mode.is_some()
                        || model.acp.trust_senate_tools
                        || !model.acp.command.is_empty()
                    {
                        return Err(
                            "an agent must use a configured profile for ACP settings".into()
                        );
                    }
                }
                _ => return Err("an agent may only start a session on this machine".into()),
            }
        }
        tracing::info!(
            hub = %self.hub,
            kind = %crate::remote::app_kind(&request),
            user_verified,
            caller_is_agent,
            "serving a control plane's request"
        );
        let front = self.front.clone();
        Ok(Box::pin(
            approval_guard::VERIFIED_ORIGIN.scope(NODE_ORIGIN, async move {
                Box::pin(front.dispatch_authorized(request)).await
            }),
        )
        .await)
    }

    async fn stream(&self, target: NodeStreamTarget, conn: NodeStreamConn) {
        match target {
            NodeStreamTarget::TimelineWatch { session_id, after } => {
                if let Err(error) = self.front.primary().timeline_session(&session_id) {
                    conn.refuse(&error.message).await;
                    return;
                }
                let Ok(stream) = conn.accept().await else {
                    return;
                };
                let (reader, writer) = tokio::io::split(stream);
                let (_running, shutdown) = watch::channel(false);
                Box::pin(session_timeline::serve(
                    self.front.primary(),
                    session_id,
                    after,
                    tokio::io::BufReader::new(reader),
                    writer,
                    shutdown,
                ))
                .await;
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

/// The origin the log records for a control plane's act on a node.
pub(crate) const NODE_ORIGIN: &str = "remote-node";
