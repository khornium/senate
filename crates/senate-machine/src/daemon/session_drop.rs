//! A session's drops (attachments, files and folders) and the reads of its
//! files back, wherever the session runs.
//!
//! A drop or a read is admitted here first ([`Front::admit_drop`],
//! [`Front::admit_read`]) and then streams. Where it goes depends on the
//! session: this machine's own is staged under `<home>/drops/<session_id>`
//! ([`crate::host::paste::store_drop`]); a compute node's goes down that
//! node's reverse stream; on a compute node, a session it does not have
//! goes up to its control plane (which may pass it on to a sibling node).
//! Relayed, the bytes only pass in chunks: no machine on the way keeps
//! the whole of them, in memory or on disk.

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::local::{OwnedReadHalf, OwnedWriteHalf};
use tokio::io::{
    AsyncBufRead, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream,
};
use tokio::sync::SemaphorePermit;

use super::{Front, send_ipc_line, wrap};
use crate::host::paste::{self, Incoming};
use crate::ipc::{IpcError, Reply, Request, SESSION_DROP_SETTLE, codes};
use crate::paths::Paths;
use crate::remote::node::NodeStreamTarget;
use crate::transfer::{self, Bound, DropHead, DropKind, FileHead};

/// Where a drop or a read may be sent on from here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Routes {
    /// To a compute node that runs the session.
    pub(crate) nodes: bool,
    /// Up to this compute node's control plane.
    pub(crate) hub: bool,
}

impl Routes {
    /// From a person on this machine, or a device paired with it.
    pub(crate) const ANY: Self = Self {
        nodes: true,
        hub: true,
    };
    /// From a compute node, to this control plane: on to a sibling node,
    /// never back up.
    pub(crate) const FROM_NODE: Self = Self {
        nodes: true,
        hub: false,
    };
    /// From this node's control plane: served here, never sent on.
    pub(crate) const HERE: Self = Self {
        nodes: false,
        hub: false,
    };
}

/// An admitted drop, before its bytes.
pub(crate) enum Upload<'a> {
    Local {
        _permit: SemaphorePermit<'a>,
        home: PathBuf,
        head: DropHead,
    },
    Node {
        _permit: SemaphorePermit<'a>,
        node: String,
        stream: BufReader<DuplexStream>,
        head: DropHead,
    },
    Hub {
        _permit: SemaphorePermit<'a>,
        stream: Box<crate::remote::RemoteStream>,
        head: DropHead,
    },
}

/// An admitted read, before its bytes.
pub(crate) enum Download {
    Local {
        file: std::fs::File,
        head: FileHead,
    },
    Node {
        stream: BufReader<DuplexStream>,
        head: FileHead,
    },
    Hub {
        stream: Box<crate::remote::RemoteStream>,
        head: FileHead,
    },
}

fn no_session() -> IpcError {
    IpcError::new(codes::NO_SESSION, "no registered session with that ID")
}

/// The path a final reply names, or its error.
fn staged(reply: Reply) -> Result<String, IpcError> {
    match (reply.ok, reply.result, reply.error) {
        (true, Some(serde_json::Value::String(path)), _) => Ok(path),
        (false, _, Some(error)) => Err(error),
        _ => Err(IpcError::internal(
            "the machine answered the upload unexpectedly",
        )),
    }
}

/// A [`FileHead`] reply, or its error.
fn file_head(reply: Reply) -> Result<FileHead, IpcError> {
    match (reply.ok, reply.result, reply.error) {
        (true, Some(value), _) => serde_json::from_value(value).map_err(IpcError::internal),
        (false, _, Some(error)) => Err(error),
        _ => Err(IpcError::internal(
            "the machine answered the read unexpectedly",
        )),
    }
}

/// One local IPC reply line off `stream`.
async fn read_reply_line(stream: &mut (impl AsyncBufRead + Unpin)) -> Result<Reply, IpcError> {
    use tokio::io::AsyncBufReadExt;
    let mut line = Vec::new();
    let read = tokio::time::timeout(
        SESSION_DROP_SETTLE,
        (&mut *stream)
            .take(crate::ipc::MAX_LINE as u64)
            .read_until(b'\n', &mut line),
    )
    .await;
    match read {
        Ok(Ok(n)) if n > 0 => serde_json::from_slice(&line)
            .map_err(|_| IpcError::internal("the machine answered unexpectedly")),
        Ok(_) => Err(IpcError::new(
            codes::MACHINE_OFFLINE,
            "the machine closed the transfer before it answered",
        )),
        Err(_) => Err(IpcError::new(
            codes::MACHINE_OFFLINE,
            "the machine did not answer the transfer in time",
        )),
    }
}

fn transfer_error(error: std::io::Error) -> IpcError {
    IpcError::bad_request(format!("the transfer failed: {error}"))
}

pub(super) fn upstream_error(error: anyhow::Error) -> IpcError {
    match error.downcast_ref::<crate::remote::Refused>() {
        Some(refused) => IpcError::bad_request(refused.0.clone()),
        None => IpcError::new(
            codes::MACHINE_OFFLINE,
            format!("the control plane cannot be reached now: {error:#}"),
        ),
    }
}

impl Front {
    /// Where session `session_id` is served from here: this machine, a
    /// compute node, or this node's control plane.
    pub(super) fn place(&self, session_id: &str, routes: Routes) -> Result<Place, IpcError> {
        if self.has_local_session(session_id) {
            return Ok(Place::Local);
        }
        if routes.nodes
            && let Some(node) = self.node_of_session(session_id)
        {
            return Ok(Place::Node(node));
        }
        if routes.hub
            && let Some(hub) = self.hub_route()
        {
            return Ok(Place::Hub(hub.clone()));
        }
        Err(no_session())
    }

    /// Admit a drop with `head`: checked, and (for another machine's
    /// session) accepted there, before any of its bytes is asked for.
    pub(crate) async fn admit_drop(
        &self,
        head: DropHead,
        routes: Routes,
    ) -> Result<Upload<'_>, IpcError> {
        if let Some(refusal) = head.refusal() {
            return Err(if transfer::valid_session_id(&head.session_id) {
                IpcError::bad_request(refusal)
            } else {
                no_session()
            });
        }
        let permit = self
            .session_drops
            .try_acquire()
            .map_err(|_| IpcError::bad_request("other attachments are uploading; try again"))?;
        match self.place(&head.session_id, routes)? {
            Place::Local => {
                let shared = self.primary();
                shared.timeline_session(&head.session_id)?;
                let home = shared.home.clone();
                let session_id = head.session_id.clone();
                tokio::task::spawn_blocking(move || {
                    paste::session_directory(&Paths::new(&home), &session_id)
                })
                .await
                .map_err(IpcError::internal)?
                .map_err(|error| {
                    IpcError::bad_request(format!(
                        "this session's attachment directory is unavailable: {error}"
                    ))
                })?;
                Ok(Upload::Local {
                    _permit: permit,
                    home: shared.home.clone(),
                    head,
                })
            }
            Place::Node(node) => {
                if !self.machines().drops(&node) {
                    return Err(IpcError::bad_request(format!(
                        "machine {node} is too old to take attachments; update Senate there"
                    )));
                }
                let target = NodeStreamTarget::SessionDrop { head: head.clone() };
                let stream = self
                    .machines()
                    .open_node_stream(&node, target)
                    .await
                    .map_err(IpcError::bad_request)?;
                Ok(Upload::Node {
                    _permit: permit,
                    node,
                    stream,
                    head,
                })
            }
            Place::Hub(hub) => {
                if !hub.online() {
                    return Err(hub.offline());
                }
                let stream = hub
                    .client
                    .node_session_drop_open(head.clone())
                    .await
                    .map_err(upstream_error)?;
                Ok(Upload::Hub {
                    _permit: permit,
                    stream: Box::new(stream),
                    head,
                })
            }
        }
    }

    /// Admit a read of `path` of session `session_id`: the file is open
    /// (or the machine that runs the session said it is) before any byte.
    pub(crate) async fn admit_read(
        &self,
        session_id: String,
        path: String,
        max_bytes: Option<u64>,
        gzip: bool,
        routes: Routes,
    ) -> Result<Download, IpcError> {
        if !transfer::valid_session_id(&session_id) {
            return Err(no_session());
        }
        let download = match self.place(&session_id, routes)? {
            Place::Local => {
                let shared = self.primary();
                let session = shared.timeline_session(&session_id)?;
                let home = shared.home.clone();
                let workspace = session.cwd.clone();
                tokio::task::spawn_blocking(move || {
                    open_local(&home, &session_id, &workspace, &path, gzip)
                })
                .await
                .map_err(IpcError::internal)??
            }
            Place::Node(node) => {
                if !self.machines().drops(&node) {
                    return Err(IpcError::bad_request(format!(
                        "machine {node} is too old to read files from; update Senate there"
                    )));
                }
                let target = NodeStreamTarget::SessionFileRead {
                    session_id,
                    path,
                    max_bytes,
                    gzip,
                };
                let mut stream = self
                    .machines()
                    .open_node_stream(&node, target)
                    .await
                    .map_err(IpcError::bad_request)?;
                let head = file_head(read_reply_line(&mut stream).await?)?;
                Download::Node { stream, head }
            }
            Place::Hub(hub) => {
                if !hub.online() {
                    return Err(hub.offline());
                }
                let (head, stream) = hub
                    .client
                    .node_session_file_read(session_id, path, max_bytes, gzip)
                    .await
                    .map_err(upstream_error)?;
                Download::Hub {
                    stream: Box::new(stream),
                    head,
                }
            }
        };
        let head = download.head();
        if head.size > transfer::MAX_SESSION_DROP_BYTES
            || max_bytes.is_some_and(|max| head.size > max)
        {
            return Err(IpcError::bad_request(format!(
                "the file is {} bytes, more than asked for",
                head.size
            )));
        }
        Ok(download)
    }
}

pub(super) enum Place {
    Local,
    Node(String),
    Hub(Arc<super::node_mode::HubLink>),
}

/// Open a file of this machine's session for reading.
fn open_local(
    home: &Path,
    session_id: &str,
    workspace: &Path,
    path: &str,
    gzip: bool,
) -> Result<Download, IpcError> {
    use std::io::Seek;
    let (mut file, name, size) = paste::open_session_file(
        &Paths::new(home),
        session_id,
        Some(workspace),
        Path::new(path),
    )
    .map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => IpcError::bad_request("no such file"),
        _ => IpcError::bad_request(error.to_string()),
    })?;
    let gzip = gzip && {
        let mut sample = vec![0; transfer::CHUNK.min(size as usize)];
        let compressible = file.read_exact(&mut sample).is_ok() && transfer::compressible(&sample);
        file.rewind().map_err(IpcError::internal)?;
        compressible
    };
    Ok(Download::Local {
        file,
        head: FileHead { name, size, gzip },
    })
}

impl Upload<'_> {
    /// Read the drop's bytes off `body` and stage them: the staged path on
    /// the machine that runs the session.
    pub(crate) async fn receive<R>(self, body: &mut R) -> Result<String, IpcError>
    where
        R: AsyncRead + Unpin + ?Sized,
    {
        match self {
            Upload::Local { home, head, .. } => receive_local(&home, head, body).await,
            Upload::Node {
                node,
                mut stream,
                head,
                ..
            } => {
                transfer::copy_exact(body, stream.get_mut(), head.wire_size, |_| {})
                    .await
                    .map_err(transfer_error)?;
                let reply = read_reply_line(&mut stream).await.map_err(|error| {
                    IpcError::new(&error.code, format!("machine {node}: {}", error.message))
                })?;
                staged(reply)
            }
            Upload::Hub {
                mut stream, head, ..
            } => {
                transfer::copy_exact(body, stream.get_mut(), head.wire_size, |_| {})
                    .await
                    .map_err(transfer_error)?;
                let reply = crate::remote::Client::finish_upload(&mut stream)
                    .await
                    .map_err(upstream_error)?;
                staged(reply)
            }
        }
    }
}

/// Stage a drop for this machine's session `head.session_id`, its bytes
/// read off `body` and unpacked as they come.
async fn receive_local<R>(home: &Path, head: DropHead, body: &mut R) -> Result<String, IpcError>
where
    R: AsyncRead + Unpin + ?Sized,
{
    let drops = {
        let home = home.to_owned();
        let session_id = head.session_id.clone();
        tokio::task::spawn_blocking(move || {
            paste::session_directory(&Paths::new(&home), &session_id)
        })
        .await
        .map_err(IpcError::internal)?
        .map_err(|error| IpcError::bad_request(error.to_string()))?
    };
    let DropHead {
        name,
        kind,
        wire_size,
        gzip,
        ..
    } = head;
    let saved = transfer::pump_to_blocking(
        body,
        Bound::Exact(wire_size),
        |_| {},
        move |reader| {
            let limit = match kind {
                DropKind::File => transfer::MAX_SESSION_DROP_BYTES + 1,
                DropKind::Directory => transfer::MAX_TAR_STREAM,
            };
            let mut plain: Box<dyn Read + '_> = if gzip {
                Box::new(flate2::read::GzDecoder::new(reader).take(limit))
            } else {
                Box::new(reader.take(limit))
            };
            let incoming = match kind {
                DropKind::File => Incoming::File(&mut plain),
                DropKind::Directory => Incoming::Archive(&mut plain),
            };
            let drop = paste::store_drop(&drops, OsStr::new(&name), incoming)?;
            Ok(drop.join(name))
        },
    )
    .await
    .map_err(|error| IpcError::bad_request(format!("could not save the attachment: {error}")))?;
    saved
        .into_os_string()
        .into_string()
        .map_err(|_| IpcError::internal("the attachment path is not UTF-8"))
}

impl Download {
    pub(crate) fn head(&self) -> &FileHead {
        match self {
            Self::Local { head, .. } | Self::Node { head, .. } | Self::Hub { head, .. } => head,
        }
    }

    /// Send the file's bytes, as its head says they come, to `out`.
    pub(crate) async fn send<W>(self, out: &mut W) -> std::io::Result<()>
    where
        W: AsyncWrite + Unpin + ?Sized,
    {
        match self {
            Self::Local { file, head } => {
                transfer::send_file(out, file, head.size, head.gzip).await
            }
            Self::Node { mut stream, head } => relay(&mut stream, &head, out).await,
            Self::Hub { mut stream, head } => relay(&mut stream, &head, out).await,
        }
    }
}

/// Pass a read's bytes on as they came from the machine that has the file.
async fn relay<R, W>(stream: &mut R, head: &FileHead, out: &mut W) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + ?Sized,
    W: AsyncWrite + Unpin + ?Sized,
{
    if head.gzip {
        transfer::copy_until_end(stream, out, transfer::MAX_TAR_STREAM)
            .await
            .map(drop)
    } else {
        transfer::copy_exact(stream, out, head.size, |_| {}).await
    }
}

/// A `session_drop` on the local socket: the person's, never an agent's.
pub(super) async fn serve(
    front: &Front,
    peer: Option<u32>,
    request: Request,
    mut read: BufReader<OwnedReadHalf>,
    mut write: OwnedWriteHalf,
) {
    let Request::SessionDrop {
        session_id,
        name,
        wire_size,
        kind,
        gzip,
    } = request
    else {
        return;
    };
    let head = DropHead {
        session_id,
        name,
        kind,
        wire_size,
        gzip,
    };
    let outcome = async {
        front
            .refuse_agent_caller(peer, "session_drop", "Add attachments from the Senate app")
            .await?;
        let upload = front.admit_drop(head, Routes::ANY).await?;
        if !send_ipc_line(&mut write, &Reply::ok(&())).await {
            return Err(IpcError::bad_request("the attachment client disconnected"));
        }
        upload.receive(&mut read).await
    }
    .await;
    send_ipc_line(&mut write, &wrap(outcome)).await;
}

/// A `session_file_read` on the local socket: the person's, never an
/// agent's.
pub(super) async fn serve_read(
    front: &Front,
    peer: Option<u32>,
    request: Request,
    mut write: OwnedWriteHalf,
) {
    let Request::SessionFileRead {
        session_id,
        path,
        max_bytes,
        gzip,
    } = request
    else {
        return;
    };
    let admitted = async {
        front
            .refuse_agent_caller(
                peer,
                "session_file_read",
                "Read the session's files from the Senate app",
            )
            .await?;
        front
            .admit_read(session_id, path, max_bytes, gzip, Routes::ANY)
            .await
    }
    .await;
    match admitted {
        Ok(download) => {
            if send_ipc_line(&mut write, &Reply::ok(download.head())).await {
                if let Err(error) = download.send(&mut write).await {
                    tracing::debug!(%error, "a session file read ended early");
                }
                let _ = write.shutdown().await;
            }
        }
        Err(error) => {
            send_ipc_line(&mut write, &Reply::err(error)).await;
        }
    }
}

/// On a compute node: a drop its control plane sends down a reverse
/// stream, for a session of this machine's own.
pub(crate) async fn serve_node_drop(
    front: &Front,
    head: DropHead,
    conn: crate::remote::node::NodeStreamConn,
) {
    let upload = match front.admit_drop(head, Routes::HERE).await {
        Ok(upload) => upload,
        Err(error) => return conn.refuse(&error.message).await,
    };
    let Ok(mut stream) = conn.accept().await else {
        return;
    };
    let outcome = upload.receive(&mut stream).await;
    let _ = send_line(stream.get_mut(), &wrap(outcome)).await;
}

/// On a compute node: a read its control plane asks down a reverse
/// stream, of a session of this machine's own.
pub(crate) async fn serve_node_read(
    front: &Front,
    (session_id, path, max_bytes, gzip): (String, String, Option<u64>, bool),
    conn: crate::remote::node::NodeStreamConn,
) {
    let download = match front
        .admit_read(session_id, path, max_bytes, gzip, Routes::HERE)
        .await
    {
        Ok(download) => download,
        Err(error) => return conn.refuse(&error.message).await,
    };
    let Ok(mut stream) = conn.accept().await else {
        return;
    };
    if send_line(stream.get_mut(), &Reply::ok(download.head()))
        .await
        .is_ok()
    {
        if let Err(error) = download.send(stream.get_mut()).await {
            tracing::debug!(%error, "a control plane's file read ended early");
        }
        let _ = stream.get_mut().shutdown().await;
    }
}

async fn send_line<W: AsyncWrite + Unpin + ?Sized>(
    out: &mut W,
    reply: &Reply,
) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(reply).map_err(std::io::Error::other)?;
    line.push(b'\n');
    out.write_all(&line).await?;
    out.flush().await
}
