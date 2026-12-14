//! A hosted session's terminal, wherever in the cluster it runs, for the
//! person on this machine ([`Request::SessionTerminal`]) or for a compute
//! node's person (`remote`'s `node_terminal` call).
//!
//! It goes where a drop goes ([`super::session_drop`]): this machine's own
//! session is relayed from its host as a paired device's is
//! ([`crate::remote::terminal_relay`]); a compute node's goes down that
//! node's reverse stream; on a compute node, a session it does not have
//! goes up to its control plane (which may pass it on to a sibling node).
//! Relayed, the bytes only pass: the machine that runs the session filters
//! what reaches its terminal.

use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, BufReader};

use super::session_drop::{Place, Routes, upstream_error};
use super::{Front, send_ipc_line};
use crate::ipc::{IpcError, Reply, Request, codes};
use crate::local::{OwnedReadHalf, OwnedWriteHalf};
use crate::remote::node::NodeStreamTarget;

/// How long this machine's host may take to grant a writable attach: its
/// person may be asked first.
const ATTACH_READY: Duration = Duration::from_secs(70);
/// How long it may take to grant a watch.
const WATCH_READY: Duration = Duration::from_secs(6);

/// Who asks for a terminal, as the machine that runs it sees them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Asker<'a> {
    /// The device or person named in the hosting machine's log and prompt.
    pub(crate) name: &'a str,
    /// The person was verified for this: on this machine's own socket, or
    /// on a device whose grants make its verification count
    /// (`remote::verified_on_device`). A writable attach is then served
    /// with no prompt on the hosting Mac.
    pub(crate) verified: bool,
}

/// An opened terminal, before its bytes.
pub(crate) enum Terminal {
    /// This machine's host.
    Local {
        host: crate::local::Stream,
        attach: bool,
        report_views: bool,
    },
    /// Another machine's terminal stream, spliced: a compute node's
    /// reverse stream or the control plane's.
    Spliced(Box<dyn Stream>),
}

/// A byte stream both ways.
pub(crate) trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

fn no_session() -> IpcError {
    IpcError::new(codes::NO_SESSION, "no registered session with that ID")
}

impl Front {
    /// Open session `session_id`'s terminal (writable when `attach`) for
    /// `asker`, where `routes` allow: refused before any byte of it.
    pub(crate) async fn open_session_terminal(
        &self,
        session_id: &str,
        (attach, report_views): (bool, bool),
        asker: Asker<'_>,
        routes: Routes,
    ) -> Result<Terminal, IpcError> {
        if !crate::transfer::valid_session_id(session_id) {
            return Err(no_session());
        }
        match self.place(session_id, routes)? {
            Place::Local => {
                let ready = if attach { ATTACH_READY } else { WATCH_READY };
                let host = tokio::time::timeout(
                    ready,
                    self.remote_terminal(session_id, attach, asker.name, asker.verified),
                )
                .await
                .map_err(|_| IpcError::bad_request("The terminal access request timed out"))?
                .map_err(|error| IpcError::bad_request(format!("{error:#}")))?;
                Ok(Terminal::Local {
                    host,
                    attach,
                    report_views,
                })
            }
            Place::Node(node) => {
                if !self.machines().online(&node) {
                    return Err(IpcError::new(
                        codes::MACHINE_OFFLINE,
                        format!("machine {node} cannot be reached now"),
                    ));
                }
                let target = if attach {
                    NodeStreamTarget::Attach {
                        session: session_id.to_owned(),
                        user_verified: asker.verified,
                    }
                } else {
                    NodeStreamTarget::Watch {
                        session: session_id.to_owned(),
                        report_views,
                    }
                };
                let stream = self
                    .machines()
                    .open_node_stream(&node, target)
                    .await
                    .map_err(|message| {
                        IpcError::bad_request(format!("machine {node}: {message}"))
                    })?;
                tracing::info!(
                    session = session_id,
                    node,
                    attach,
                    verified = asker.verified,
                    "a terminal relayed to a compute node"
                );
                Ok(Terminal::Spliced(Box::new(stream)))
            }
            Place::Hub(hub) => {
                if !hub.online() {
                    return Err(hub.offline());
                }
                let stream = hub
                    .client
                    .node_terminal(session_id.to_owned(), attach, report_views, asker.verified)
                    .await
                    .map_err(upstream_error)?;
                Ok(Terminal::Spliced(Box::new(stream)))
            }
        }
    }
}

impl Terminal {
    /// Pass the terminal's bytes to and from `client` until either ends.
    pub(crate) async fn relay(
        self,
        mut client: impl AsyncRead + AsyncWrite + Unpin,
    ) -> anyhow::Result<()> {
        match self {
            Self::Local {
                host,
                attach,
                report_views,
            } => crate::remote::terminal_relay(client, host, attach, report_views).await,
            Self::Spliced(mut stream) => {
                tokio::io::copy_bidirectional(&mut client, &mut stream).await?;
                Ok(())
            }
        }
    }
}

/// A `session_terminal` on the local socket: the person's, never an
/// agent's.
pub(super) async fn serve(
    front: &Front,
    person_peer: Option<u32>,
    request: Request,
    reader: BufReader<OwnedReadHalf>,
    mut write: OwnedWriteHalf,
) {
    let Request::SessionTerminal {
        session_id,
        attach,
        report_views,
    } = request
    else {
        return;
    };
    let opened = async {
        if !front.scope_fixture {
            front
                .refuse_agent_caller(
                    person_peer,
                    "session_terminal",
                    "Use your Senate MCP tools or ask the person to open the terminal from their own terminal or the Senate app",
                )
                .await?;
        }
        // The same proof the viewer broker asks, even in fixtures.
        if person_peer.is_none() {
            return Err(IpcError::new(
                codes::NOT_A_PERSON,
                "the daemon could not tell which process asked for this terminal",
            ));
        }
        // On this machine's own socket, with its person proven: the
        // control plane and its nodes take that for their confirmation.
        let asker = Asker {
            name: "this machine's person",
            verified: true,
        };
        front
            .open_session_terminal(&session_id, (attach, report_views), asker, Routes::ANY)
            .await
    }
    .await;
    let terminal = match opened {
        Ok(terminal) => terminal,
        Err(error) => {
            send_ipc_line(&mut write, &Reply::err(error)).await;
            return;
        }
    };
    if !send_ipc_line(&mut write, &Reply::ok(&())).await {
        return;
    }
    if let Err(error) = terminal.relay(tokio::io::join(reader, write)).await {
        tracing::debug!(error = %format!("{error:#}"), "a session terminal ended");
    }
}
