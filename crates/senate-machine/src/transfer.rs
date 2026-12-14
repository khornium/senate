//! Files moved between a person's machines for one of their sessions: a
//! drop (an attachment, a file or a whole folder, staged where the session
//! runs) and a file read (a drop or a workspace file, fetched back).
//!
//! Every wire carries the same bytes. A drop's head ([`DropHead`]) says
//! what follows and how much: `wire_size` bytes, gzipped when `gzip` (a
//! folder always comes as a gzipped tar). The receiver answers the head
//! before any byte is sent, so a refusal costs no transfer. A read's head
//! ([`FileHead`]) says the file's size; `size` plain bytes follow it, or a
//! gzip stream of them that ends the connection.
//!
//! Nothing is held whole in memory: the bytes pass in chunks of at most
//! [`CHUNK`] between the connection and a blocking reader or writer (the
//! unpacking, the disk) through a short bounded channel.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

/// The most one drop may be, unpacked; and the most a file read sends.
pub const MAX_SESSION_DROP_BYTES: u64 = 100 * 1024 * 1024;
/// The most entries (files and folders) a dropped folder may have.
pub const MAX_DROP_ENTRIES: usize = 4_096;
/// The deepest path in a dropped folder, in components.
pub const MAX_DROP_DEPTH: usize = 32;
/// The largest piece the bytes move in.
pub const CHUNK: usize = 64 * 1024;
/// Shorter than this, gzip does not pay for itself.
pub const MIN_GZIP: usize = 512;
/// How long a transfer may make no progress before it is given up.
pub const IDLE: Duration = Duration::from_secs(30);
/// A tar stream's own framing on top of its files' bytes: a header and
/// padding per entry, at most.
const TAR_OVERHEAD: u64 = (MAX_DROP_ENTRIES as u64 + 2) * 3 * 512;
/// Chunks in flight between the connection and the disk.
const IN_FLIGHT: usize = 8;

/// What a drop is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropKind {
    /// One regular file, staged as `<drop>/<name>`.
    #[default]
    File,
    /// A folder (or a macOS package such as `.xcresult`), sent as a
    /// gzipped tar and unpacked as `<drop>/<name>/`.
    Directory,
}

/// What a drop's head says of it, on every wire.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DropHead {
    pub session_id: String,
    /// The file's or folder's name: one path component.
    pub name: String,
    #[serde(default)]
    pub kind: DropKind,
    /// How many bytes follow the receiver's readiness.
    pub wire_size: u64,
    /// The bytes that follow are gzipped (always for a folder).
    #[serde(default)]
    pub gzip: bool,
}

impl DropHead {
    /// Why this drop is not taken, before any byte of it is sent.
    pub fn refusal(&self) -> Option<&'static str> {
        if !valid_session_id(&self.session_id) {
            return Some("no registered session with that ID");
        }
        if !valid_name(&self.name) {
            return Some("use a file name without directories or control characters");
        }
        if self.wire_size > MAX_SESSION_DROP_BYTES {
            return Some("attachments are limited to 100 MiB");
        }
        if self.kind == DropKind::Directory && !self.gzip {
            return Some("a dropped folder comes as a gzipped tar");
        }
        None
    }
}

/// What a file read's reply says before the file's bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileHead {
    /// The file's name, without its directories.
    pub name: String,
    /// Its size: what `gzip` bytes unpack to, or the plain bytes that follow.
    pub size: u64,
    /// A gzip stream follows, ending the connection.
    #[serde(default)]
    pub gzip: bool,
}

/// Whether `id` can name a session in a path: no separators, no `..`, no
/// control characters.
pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 255
        && id != "."
        && id != ".."
        && !id.starts_with('.')
        && !id.contains(['/', '\\'])
        && !id.chars().any(char::is_control)
}

/// Whether `name` is one plain path component.
pub fn valid_name(name: &str) -> bool {
    Path::new(name).file_name() == Some(OsStr::new(name))
        && name.len() <= 255
        && !name.starts_with(".incoming-")
        && !name.contains('\\')
        && !name.chars().any(char::is_control)
}

/// One component of a path inside a dropped folder, as bytes.
fn valid_component(component: &[u8]) -> bool {
    !component.is_empty()
        && component.len() <= 255
        && component != b"."
        && component != b".."
        && !component.contains(&b'\\')
        && !component.contains(&0)
        && std::str::from_utf8(component).is_ok_and(|text| !text.chars().any(char::is_control))
}

/// The components of `path`, a relative path inside a dropped folder, when
/// it is a safe one: not empty or absolute, no `..` or `.`, no backslashes
/// or control characters, at most [`MAX_DROP_DEPTH`] deep. A trailing `/`
/// (a folder's) is allowed.
pub fn safe_relative(path: &[u8]) -> Option<Vec<&[u8]>> {
    let path = path.strip_suffix(b"/").unwrap_or(path);
    if path.is_empty() || path.starts_with(b"/") {
        return None;
    }
    let components: Vec<&[u8]> = path.split(|byte| *byte == b'/').collect();
    (components.len() <= MAX_DROP_DEPTH && components.iter().all(|c| valid_component(c)))
        .then_some(components)
}

/// A folder to send, walked on this machine: its regular files and
/// folders (symbolic links, sockets, pipes and devices left out).
#[derive(Clone, Debug, Default)]
pub struct SourceTree {
    pub root: PathBuf,
    /// Each entry's path under `root`, whether it is a folder, its size.
    pub entries: Vec<(PathBuf, bool, u64)>,
    /// The sum of the files' sizes.
    pub bytes: u64,
}

impl SourceTree {
    /// Walk `root`, within the limits a drop has: at most
    /// [`MAX_DROP_ENTRIES`] entries, [`MAX_DROP_DEPTH`] deep and
    /// [`MAX_SESSION_DROP_BYTES`] of files.
    pub fn scan(root: &Path) -> io::Result<Self> {
        if !fs::symlink_metadata(root)?.is_dir() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a folder"));
        }
        let mut tree = Self {
            root: root.to_path_buf(),
            ..Self::default()
        };
        let mut pending = vec![(PathBuf::new(), 0usize)];
        while let Some((relative, depth)) = pending.pop() {
            let mut children: Vec<_> =
                fs::read_dir(root.join(&relative))?.collect::<Result<Vec<_>, _>>()?;
            children.sort_by_key(|entry| entry.file_name());
            for child in children {
                let name = child.file_name();
                let Some(text) = name.to_str() else {
                    return Err(too_much("a file name in the folder is not UTF-8"));
                };
                if !valid_component(text.as_bytes()) {
                    return Err(too_much("a file name in the folder cannot be sent"));
                }
                let meta = fs::symlink_metadata(child.path())?;
                let path = relative.join(&name);
                if meta.is_dir() {
                    if depth + 1 >= MAX_DROP_DEPTH {
                        return Err(too_much("the folder is nested too deeply to send"));
                    }
                    tree.entries.push((path.clone(), true, 0));
                    pending.push((path, depth + 1));
                } else if meta.is_file() {
                    tree.bytes = tree.bytes.saturating_add(meta.len());
                    tree.entries.push((path, false, meta.len()));
                } else {
                    continue;
                }
                if tree.entries.len() > MAX_DROP_ENTRIES {
                    return Err(too_much("folders are limited to 4,096 files"));
                }
                if tree.bytes > MAX_SESSION_DROP_BYTES {
                    return Err(too_much("attachments are limited to 100 MiB"));
                }
            }
        }
        Ok(tree)
    }

    /// Write the tree as a gzipped tar to `out`, each file read as it goes;
    /// `progress` is told the files' bytes read so far.
    pub fn write_tar_gz(&self, out: impl Write, mut progress: impl FnMut(u64)) -> io::Result<()> {
        let gzip = flate2::write::GzEncoder::new(out, flate2::Compression::fast());
        let mut archive = tar::Builder::new(gzip);
        archive.mode(tar::HeaderMode::Deterministic);
        let mut done = 0u64;
        for (path, is_dir, size) in &self.entries {
            let mut header = tar::Header::new_gnu();
            if *is_dir {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_mode(0o700);
                header.set_size(0);
                archive.append_data(&mut header, path, io::empty())?;
                continue;
            }
            let file = File::open(self.root.join(path))?;
            if !file.metadata()?.is_file() {
                return Err(too_much("a file in the folder changed while it was sent"));
            }
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(0o600);
            header.set_size(*size);
            // A file that changed size since the walk still fills exactly
            // the size its header says.
            let mut counted = Counted {
                inner: file.take(*size).chain(io::repeat(0)).take(*size),
                done: &mut done,
                progress: &mut progress,
            };
            archive.append_data(&mut header, path, &mut counted)?;
        }
        archive.into_inner()?.finish()?.flush()
    }
}

struct Counted<'a, R, F> {
    inner: R,
    done: &'a mut u64,
    progress: &'a mut F,
}

impl<R: Read, F: FnMut(u64)> Read for Counted<'_, R, F> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buffer)?;
        *self.done += n as u64;
        (self.progress)(*self.done);
        Ok(n)
    }
}

fn too_much(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.to_owned())
}

/// Whether `sample` (a file's first bytes) is worth gzipping: it shrinks
/// by a tenth at least.
pub fn compressible(sample: &[u8]) -> bool {
    if sample.len() < MIN_GZIP {
        return false;
    }
    gzip(sample).is_ok_and(|packed| packed.len() * 10 < sample.len() * 9)
}

/// `bytes` gzipped.
pub fn gzip(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(bytes)?;
    encoder.finish()
}

/// `bytes` gunzipped, at most `limit` of them.
pub fn gunzip(bytes: &[u8], limit: u64) -> io::Result<Vec<u8>> {
    let mut plain = Vec::new();
    flate2::read::GzDecoder::new(bytes)
        .take(limit + 1)
        .read_to_end(&mut plain)?;
    if plain.len() as u64 > limit {
        return Err(too_much("the gzipped bytes unpack to more than allowed"));
    }
    Ok(plain)
}

/// `bytes` as they go on a drop's wire: gzipped when that is at least
/// [`MIN_GZIP`] long and shorter.
pub fn pack_bytes(bytes: &[u8]) -> (std::borrow::Cow<'_, [u8]>, bool) {
    if bytes.len() >= MIN_GZIP
        && let Ok(packed) = gzip(bytes)
        && packed.len() < bytes.len()
    {
        return (packed.into(), true);
    }
    (bytes.into(), false)
}

/// What a source on this machine sends as a drop: its head's kind and
/// gzip, how many bytes, and where to read them from (a file, or a spool
/// of the gzipped tar of a folder or of a gzipped file, unlinked already).
pub struct Prepared {
    pub name: String,
    pub kind: DropKind,
    pub gzip: bool,
    pub wire_size: u64,
    /// The bytes before packing, for progress.
    pub plain_size: u64,
    pub body: File,
}

impl Prepared {
    /// Prepare `path` (a regular file or a folder) to be dropped: a folder
    /// is packed into a gzipped tar in an anonymous temporary file, a file
    /// whose start compresses well is gzipped there too, and any other
    /// file is sent as it is. `progress` is told the bytes packed so far.
    /// Blocking: run it off the async threads.
    pub fn from_path(path: &Path, mut progress: impl FnMut(u64)) -> io::Result<Self> {
        let name = path
            .file_name()
            .and_then(OsStr::to_str)
            .filter(|name| valid_name(name))
            .ok_or_else(|| too_much("the dropped item's name cannot be sent"))?
            .to_owned();
        let meta = fs::metadata(path)?;
        if meta.is_dir() {
            let tree = SourceTree::scan(path)?;
            let mut spool = tempfile::tempfile()?;
            tree.write_tar_gz(&mut spool, &mut progress)?;
            return Self::spooled(name, DropKind::Directory, tree.bytes, spool);
        }
        if !meta.is_file() {
            return Err(too_much("only files and folders can be dropped"));
        }
        if meta.len() > MAX_SESSION_DROP_BYTES {
            return Err(too_much("attachments are limited to 100 MiB"));
        }
        let mut file = File::open(path)?;
        let mut sample = vec![0; CHUNK.min(meta.len() as usize)];
        file.read_exact(&mut sample)?;
        if compressible(&sample) {
            use std::io::Seek;
            file.seek(io::SeekFrom::Start(0))?;
            let mut spool = tempfile::tempfile()?;
            let mut encoder =
                flate2::write::GzEncoder::new(&mut spool, flate2::Compression::fast());
            let mut done = 0u64;
            io::copy(
                &mut Counted {
                    inner: (&mut file).take(MAX_SESSION_DROP_BYTES + 1),
                    done: &mut done,
                    progress: &mut progress,
                },
                &mut encoder,
            )?;
            encoder.finish()?;
            if done > MAX_SESSION_DROP_BYTES {
                return Err(too_much("attachments are limited to 100 MiB"));
            }
            let packed = spool.metadata()?.len();
            if packed < done {
                return Self::spooled(name, DropKind::File, done, spool);
            }
        }
        use std::io::Seek;
        file.seek(io::SeekFrom::Start(0))?;
        Ok(Self {
            name,
            kind: DropKind::File,
            gzip: false,
            wire_size: meta.len(),
            plain_size: meta.len(),
            body: file,
        })
    }

    fn spooled(name: String, kind: DropKind, plain: u64, mut spool: File) -> io::Result<Self> {
        use std::io::Seek;
        let wire_size = spool.stream_position()?;
        if wire_size > MAX_SESSION_DROP_BYTES {
            return Err(too_much("attachments are limited to 100 MiB"));
        }
        spool.seek(io::SeekFrom::Start(0))?;
        Ok(Self {
            name,
            kind,
            gzip: true,
            wire_size,
            plain_size: plain,
            body: spool,
        })
    }

    /// Its head, for `session_id`.
    pub fn head(&self, session_id: String) -> DropHead {
        DropHead {
            session_id,
            name: self.name.clone(),
            kind: self.kind,
            wire_size: self.wire_size,
            gzip: self.gzip,
        }
    }
}

/// A [`Read`] of chunks a channel brings from the async side. An error
/// sent on it (the connection ended early) is the read's.
pub struct ChannelReader {
    chunks: mpsc::Receiver<io::Result<Vec<u8>>>,
    chunk: Vec<u8>,
    at: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.at == self.chunk.len() {
            match self.chunks.blocking_recv() {
                Some(Ok(chunk)) => {
                    self.chunk = chunk;
                    self.at = 0;
                }
                Some(Err(error)) => return Err(error),
                None => return Ok(0),
            }
        }
        let n = buffer.len().min(self.chunk.len() - self.at);
        buffer[..n].copy_from_slice(&self.chunk[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// How much of a stream a transfer reads.
#[derive(Clone, Copy, Debug)]
pub enum Bound {
    /// Exactly this many bytes; fewer is an error.
    Exact(u64),
    /// Until the stream ends, at most this many.
    UntilEnd(u64),
}

/// Read `body` (bounded by `bound`) in chunks and hand it to `consume`,
/// which runs on a blocking thread and reads it as a [`Read`]. `progress`
/// is told the bytes read so far. A body silent for [`IDLE`] fails it.
/// When `consume` stops early, its error is the result and the rest of
/// the body is left unread.
pub async fn pump_to_blocking<R, T, F>(
    body: &mut R,
    bound: Bound,
    mut progress: impl FnMut(u64) + Send,
    consume: F,
) -> io::Result<T>
where
    R: AsyncRead + Unpin + ?Sized,
    T: Send + 'static,
    F: FnOnce(&mut ChannelReader) -> io::Result<T> + Send + 'static,
{
    let (send, chunks) = mpsc::channel(IN_FLIGHT);
    let consumer = tokio::task::spawn_blocking(move || {
        let mut reader = ChannelReader {
            chunks,
            chunk: Vec::new(),
            at: 0,
        };
        consume(&mut reader)
    });
    let (limit, exact) = match bound {
        Bound::Exact(size) => (size, true),
        Bound::UntilEnd(max) => (max, false),
    };
    let mut done = 0u64;
    let mut failure = None;
    loop {
        let want = (limit - done).min(CHUNK as u64) as usize;
        if want == 0 && exact {
            break;
        }
        // One byte past the limit says the stream is longer than allowed.
        let mut chunk = vec![0; want.max(1)];
        let n = match tokio::time::timeout(IDLE, body.read(&mut chunk)).await {
            Ok(Ok(n)) => n,
            Ok(Err(error)) => {
                failure = Some(error);
                break;
            }
            Err(_) => {
                failure = Some(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the transfer stalled",
                ));
                break;
            }
        };
        if n == 0 {
            if exact {
                failure = Some(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the transfer ended before all bytes arrived",
                ));
            }
            break;
        }
        if want == 0 {
            failure = Some(too_much("the transfer is larger than allowed"));
            break;
        }
        chunk.truncate(n);
        done += n as u64;
        progress(done);
        if send.send(Ok(chunk)).await.is_err() {
            // The consumer stopped: its error says why.
            break;
        }
    }
    if let Some(error) = failure {
        let message = error.to_string();
        let _ = send.send(Err(io::Error::new(error.kind(), message))).await;
        drop(send);
        let _ = consumer.await;
        return Err(error);
    }
    drop(send);
    consumer.await.map_err(io::Error::other)?
}

/// A [`Write`] whose bytes a channel takes to the async side.
pub struct ChannelWriter {
    chunks: mpsc::Sender<Vec<u8>>,
    pending: Vec<u8>,
}

impl Write for ChannelWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(bytes);
        if self.pending.len() >= CHUNK {
            self.flush()?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::take(&mut self.pending);
        self.chunks
            .blocking_send(chunk)
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the transfer ended"))
    }
}

/// Run `produce` on a blocking thread, writing what it writes to `sink`
/// as it comes.
pub async fn pump_from_blocking<W, T, F>(sink: &mut W, produce: F) -> io::Result<T>
where
    W: AsyncWrite + Unpin + ?Sized,
    T: Send + 'static,
    F: FnOnce(&mut ChannelWriter) -> io::Result<T> + Send + 'static,
{
    let (chunks, mut received) = mpsc::channel(IN_FLIGHT);
    let producer = tokio::task::spawn_blocking(move || {
        let mut writer = ChannelWriter {
            chunks,
            pending: Vec::new(),
        };
        let result = produce(&mut writer)?;
        writer.flush()?;
        Ok(result)
    });
    let mut failure = None;
    while let Some(chunk) = received.recv().await {
        let write = async {
            sink.write_all(&chunk).await?;
            sink.flush().await
        };
        match tokio::time::timeout(IDLE, write).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                failure = Some(error);
                break;
            }
            Err(_) => {
                failure = Some(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the transfer stalled",
                ));
                break;
            }
        }
    }
    drop(received);
    let produced = producer.await.map_err(io::Error::other)?;
    match failure {
        Some(error) => Err(error),
        None => produced,
    }
}

/// Copy exactly `size` bytes of `from` to `to` in chunks, telling
/// `progress` the bytes sent so far; a side silent for [`IDLE`] fails it.
pub async fn copy_exact<R, W>(
    from: &mut R,
    to: &mut W,
    size: u64,
    mut progress: impl FnMut(u64),
) -> io::Result<()>
where
    R: AsyncRead + Unpin + ?Sized,
    W: AsyncWrite + Unpin + ?Sized,
{
    let mut buffer = vec![0; CHUNK];
    let mut done = 0u64;
    while done < size {
        let want = (size - done).min(CHUNK as u64) as usize;
        let n = tokio::time::timeout(IDLE, from.read(&mut buffer[..want]))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the transfer stalled"))??;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the transfer ended before all bytes arrived",
            ));
        }
        tokio::time::timeout(IDLE, to.write_all(&buffer[..n]))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the transfer stalled"))??;
        done += n as u64;
        progress(done);
    }
    to.flush().await
}

/// Copy `from` to `to` until `from` ends, at most `limit` bytes (more is
/// an error), in chunks; a side silent for [`IDLE`] fails it.
pub async fn copy_until_end<R, W>(from: &mut R, to: &mut W, limit: u64) -> io::Result<u64>
where
    R: AsyncRead + Unpin + ?Sized,
    W: AsyncWrite + Unpin + ?Sized,
{
    let mut buffer = vec![0; CHUNK];
    let mut done = 0u64;
    loop {
        let n = tokio::time::timeout(IDLE, from.read(&mut buffer))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the transfer stalled"))??;
        if n == 0 {
            to.flush().await?;
            return Ok(done);
        }
        done += n as u64;
        if done > limit {
            return Err(too_much("the transfer is larger than allowed"));
        }
        tokio::time::timeout(IDLE, to.write_all(&buffer[..n]))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the transfer stalled"))??;
    }
}

/// Upload `prepared`'s body on `wire` after its head was accepted, telling
/// `progress` the plain bytes sent so far (scaled from the wire's).
pub async fn send_prepared<W: AsyncWrite + Unpin + ?Sized>(
    wire: &mut W,
    prepared: Prepared,
    mut progress: impl FnMut(u64, u64),
) -> io::Result<()> {
    let total = prepared.plain_size.max(prepared.wire_size);
    let wire_size = prepared.wire_size;
    let mut body = tokio::fs::File::from_std(prepared.body);
    copy_exact(&mut body, wire, wire_size, |sent| {
        let scaled = if wire_size == 0 {
            total
        } else {
            (u128::from(sent) * u128::from(total) / u128::from(wire_size)) as u64
        };
        progress(scaled, total);
    })
    .await
}

/// Read a file's body (`head` says how) from `wire` into `out`, telling
/// `progress` the bytes so far: its size.
pub async fn receive_file<R: AsyncRead + Unpin + ?Sized>(
    wire: &mut R,
    head: &FileHead,
    out: File,
    progress: impl FnMut(u64) + Send,
) -> io::Result<u64> {
    let (out, size) = receive_into(wire, head, out, progress).await?;
    out.sync_all()?;
    Ok(size)
}

/// Read a file's body (`head` says how) from `wire` into memory.
pub async fn receive_bytes<R: AsyncRead + Unpin + ?Sized>(
    wire: &mut R,
    head: &FileHead,
) -> io::Result<Vec<u8>> {
    let capacity = head.size.min(MAX_SESSION_DROP_BYTES) as usize;
    let (bytes, _) = receive_into(wire, head, Vec::with_capacity(capacity), |_| {}).await?;
    Ok(bytes)
}

async fn receive_into<R, W>(
    wire: &mut R,
    head: &FileHead,
    out: W,
    progress: impl FnMut(u64) + Send,
) -> io::Result<(W, u64)>
where
    R: AsyncRead + Unpin + ?Sized,
    W: Write + Send + 'static,
{
    if head.size > MAX_SESSION_DROP_BYTES {
        return Err(too_much("the file is larger than 100 MiB"));
    }
    let size = head.size;
    let gzip = head.gzip;
    let bound = if gzip {
        Bound::UntilEnd(MAX_TAR_STREAM)
    } else {
        Bound::Exact(size)
    };
    pump_to_blocking(wire, bound, progress, move |reader| {
        let mut out = out;
        let written = if gzip {
            io::copy(
                &mut flate2::read::GzDecoder::new(reader).take(size + 1),
                &mut out,
            )?
        } else {
            io::copy(reader, &mut out)?
        };
        if written != size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the file's bytes did not match its size",
            ));
        }
        Ok((out, written))
    })
    .await
}

/// Write `file` (of `size` bytes, opened by the caller) as a read's body
/// on `wire`: gzipped when `gzip`.
pub async fn send_file<W: AsyncWrite + Unpin + ?Sized>(
    wire: &mut W,
    file: File,
    size: u64,
    gzip: bool,
) -> io::Result<()> {
    if !gzip {
        let mut file = tokio::fs::File::from_std(file);
        return copy_exact(&mut file, wire, size, |_| {}).await;
    }
    pump_from_blocking(wire, move |out| {
        let mut encoder = flate2::write::GzEncoder::new(out, flate2::Compression::fast());
        let copied = io::copy(&mut file.take(size), &mut encoder)?;
        encoder.finish()?;
        if copied != size {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the file changed while it was read",
            ));
        }
        Ok(())
    })
    .await
}

/// The most a gzipped tar stream may unpack to: its files' bytes and its
/// own framing.
pub(crate) const MAX_TAR_STREAM: u64 = MAX_SESSION_DROP_BYTES + TAR_OVERHEAD;

/// Whether `path` names something inside `root` (both canonical). Only
/// `host::paste`, which is Unix only, asks.
#[cfg(unix)]
pub(crate) fn within(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
        && path.strip_prefix(root).is_ok_and(|rest| {
            rest.components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes no compressor shrinks (xorshift).
    fn noise(len: usize) -> Vec<u8> {
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 32) as u8
            })
            .collect()
    }

    #[test]
    fn names_and_ids_are_single_safe_components() {
        for good in ["a.png", "report final.pdf", "Results.xcresult"] {
            assert!(valid_name(good), "{good}");
        }
        for bad in ["", ".", "..", "a/b", "a\\b", "/x", "a\nb", ".incoming-x"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(valid_session_id("019a-2b"));
        for bad in ["", ".", "..", "../x", "a/b", "a\\b", ".hidden", "a\u{7}"] {
            assert!(!valid_session_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn archive_paths_must_stay_inside_and_shallow() {
        assert_eq!(safe_relative(b"a/b.txt"), Some(vec![&b"a"[..], b"b.txt"]));
        assert_eq!(safe_relative(b"a/"), Some(vec![&b"a"[..]]));
        let deep = vec!["d"; MAX_DROP_DEPTH + 1].join("/");
        for bad in [
            &b""[..],
            b"/etc/passwd",
            b"../x",
            b"a/../../x",
            b"a/./b",
            b"a//b",
            b"a\\b",
            b"a/\x1bb",
            deep.as_bytes(),
        ] {
            assert!(
                safe_relative(bad).is_none(),
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
    }

    #[test]
    fn a_scanned_folder_leaves_links_out_and_packs_to_a_tar() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Run.xcresult");
        fs::create_dir_all(folder.join("Data/sub")).unwrap();
        fs::write(folder.join("Info.plist"), b"plist").unwrap();
        fs::write(folder.join("Data/sub/blob"), vec![7; 3000]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/passwd", folder.join("escape")).unwrap();
        let tree = SourceTree::scan(&folder).unwrap();
        assert_eq!(tree.bytes, 3005);
        assert!(
            tree.entries
                .iter()
                .all(|(path, ..)| path != Path::new("escape"))
        );
        let mut packed = Vec::new();
        let mut seen = 0;
        tree.write_tar_gz(&mut packed, |done| seen = done).unwrap();
        assert_eq!(seen, 3005);
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&packed[..]));
        let mut names: Vec<_> = archive
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().display().to_string())
            .collect();
        names.sort();
        assert_eq!(names, ["Data", "Data/sub", "Data/sub/blob", "Info.plist"]);
    }

    #[test]
    fn only_bytes_that_shrink_are_gzipped() {
        let text = b"hello senate ".repeat(100);
        let (packed, gzip) = pack_bytes(&text);
        assert!(gzip && packed.len() < text.len());
        let (plain, gzip) = pack_bytes(b"tiny");
        assert!(!gzip && &plain[..] == b"tiny");
        assert!(compressible(&text));
        assert!(!compressible(&noise(4096)));
    }

    #[tokio::test]
    async fn pumping_refuses_a_body_that_ends_early_or_runs_long() {
        let short: &[u8] = b"abc";
        let error = pump_to_blocking(
            &mut &short[..],
            Bound::Exact(5),
            |_| {},
            |reader| {
                let mut all = Vec::new();
                reader.read_to_end(&mut all).map(|_| all)
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        let long: &[u8] = b"abcdef";
        assert!(
            pump_to_blocking(
                &mut &long[..],
                Bound::UntilEnd(3),
                |_| {},
                |reader| {
                    let mut all = Vec::new();
                    reader.read_to_end(&mut all).map(|_| all)
                }
            )
            .await
            .is_err()
        );
        let exact = pump_to_blocking(
            &mut &long[..],
            Bound::Exact(4),
            |_| {},
            |reader| {
                let mut all = Vec::new();
                reader.read_to_end(&mut all).map(|_| all)
            },
        )
        .await
        .unwrap();
        assert_eq!(exact, b"abcd");
    }

    #[tokio::test]
    async fn a_read_body_round_trips_plain_and_gzipped() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("notes.txt");
        let bytes = b"line of text\n".repeat(500);
        fs::write(&source, &bytes).unwrap();
        for gzip in [false, true] {
            let (mut client, mut server) = tokio::io::duplex(1024);
            let file = File::open(&source).unwrap();
            let size = bytes.len() as u64;
            let sending = async move {
                send_file(&mut server, file, size, gzip).await.unwrap();
                drop(server);
            };
            let out = dir.path().join(format!("out-{gzip}"));
            let head = FileHead {
                name: "notes.txt".into(),
                size,
                gzip,
            };
            let receiving = receive_file(&mut client, &head, File::create(&out).unwrap(), |_| {});
            let ((), received) = tokio::join!(sending, receiving);
            assert_eq!(received.unwrap(), size);
            assert_eq!(fs::read(&out).unwrap(), bytes);
        }
    }

    #[test]
    fn a_prepared_folder_is_a_gzipped_tar_and_a_photo_goes_plain() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("logs");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("a.log"), b"x".repeat(2000)).unwrap();
        let prepared = Prepared::from_path(&folder, |_| {}).unwrap();
        assert_eq!(prepared.kind, DropKind::Directory);
        assert!(prepared.gzip);
        assert_eq!(prepared.plain_size, 2000);
        assert!(prepared.head("s".into()).refusal().is_none());

        let photo = dir.path().join("photo.jpg");
        fs::write(&photo, noise(9000)).unwrap();
        let prepared = Prepared::from_path(&photo, |_| {}).unwrap();
        assert_eq!((prepared.kind, prepared.gzip), (DropKind::File, false));
        assert_eq!(prepared.wire_size, 9000);

        let text = dir.path().join("notes.md");
        fs::write(&text, b"# notes\n".repeat(400)).unwrap();
        let prepared = Prepared::from_path(&text, |_| {}).unwrap();
        assert!(prepared.gzip && prepared.wire_size < 3200);
    }
}
