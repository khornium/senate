//! Drag and drop into `senate attach` through the terminal's OSC 72 protocol.
//!
//! Local sessions can use ordinary paths directly. System drags like macOS
//! screenshot thumbnails may only be readable by the receiving terminal,
//! and only while the drop is open. Never interpret a paste as a drop.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::ipc::{self, IpcClient, Request, SessionsReply};
use crate::transfer::{MAX_SESSION_DROP_BYTES, Prepared};
use anyhow::Context as _;
use base64::Engine as _;

/// The start of every frame of the protocol.
const OSC72: &[u8] = b"\x1b]72;";
/// One frame carries at most 4096 bytes of payload; this leaves room for
/// its metadata. A longer frame is not this protocol's and is dropped.
const MAX_FRAME: usize = 16 * 1024;
/// The most base64 one chunked transfer may add up to: the largest drop a
/// session takes, encoded, and some.
const MAX_TRANSFER: usize = 140 * 1024 * 1024;
/// A frame that stops arriving for this long is given up on.
pub(crate) const FRAME_TIMEOUT: Duration = Duration::from_millis(500);
/// What this client accepts, in order of preference.
const ACCEPTED: [&str; 2] = ["text/uri-list", "image/png"];

/// Ask the terminal to report drops onto its window.
pub(crate) const ACCEPT: &[u8] = b"\x1b]72;t=a;text/uri-list image/png\x1b\\";
/// Tell the terminal drops are no longer wanted.
pub(crate) const STOP: &[u8] = b"\x1b]72;t=A\x1b\\";
const CANCEL: &[u8] = b"\x1b]72;t=r:o=0\x1b\\";

pub(crate) trait Destination {
    /// The path to paste for an ordinary item. None asks the terminal to
    /// read the file instead, using its own access to the dropped URI.
    async fn ordinary_path(&self, path: &Path) -> anyhow::Result<Option<String>> {
        Ok(Some(
            path.to_str().context("non-UTF-8 drop path")?.to_owned(),
        ))
    }

    async fn upload_bytes(&self, name: String, data: &[u8]) -> anyhow::Result<String>;
}

pub(crate) struct LocalDrop {
    pub(crate) daemon_socket: PathBuf,
    pub(crate) host_id: senate_core::EventId,
}

impl Destination for LocalDrop {
    async fn upload_bytes(&self, name: String, data: &[u8]) -> anyhow::Result<String> {
        // A host can switch native conversations while we stay attached.
        let sessions: SessionsReply = ipc::request(
            &self.daemon_socket,
            &Request::Sessions,
            DAEMON_CONNECT,
            Duration::from_secs(10),
        )
        .await?;
        let session = sessions
            .rows
            .into_iter()
            .find(|row| row.host_id == self.host_id)
            .context("the attached host has no current session")?;
        Ok(IpcClient::connect(&self.daemon_socket, DAEMON_CONNECT)
            .await?
            .session_drop(session.session_id, name, data)
            .await?)
    }
}

/// The session on another machine a drop is uploaded to.
#[derive(Clone)]
pub(crate) struct RemoteDrop {
    pub(crate) to: DropTo,
    pub(crate) session_id: String,
}

/// The way a drop goes to the machine that runs its session.
#[derive(Clone)]
pub(crate) enum DropTo {
    /// A paired machine, directly.
    Paired(crate::remote::Client),
    /// This machine's daemon (its socket), which sends it on to the machine
    /// of its cluster that runs the session.
    Daemon(PathBuf),
}

/// How long the daemon's socket may take to answer a connection.
const DAEMON_CONNECT: Duration = Duration::from_secs(2);

impl Destination for RemoteDrop {
    async fn ordinary_path(&self, path: &Path) -> anyhow::Result<Option<String>> {
        let path = path.to_owned();
        let prepared =
            tokio::task::spawn_blocking(move || Prepared::from_path(&path, |_| {})).await?;
        let prepared = match prepared {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Ok(None),
            other => other?,
        };
        let staged = match &self.to {
            DropTo::Paired(client) => {
                client
                    .session_drop_stream(self.session_id.clone(), prepared, true, |_, _| {})
                    .await?
            }
            DropTo::Daemon(socket) => {
                let head = prepared.head(self.session_id.clone());
                let mut body = tokio::fs::File::from_std(prepared.body);
                IpcClient::connect(socket, DAEMON_CONNECT)
                    .await?
                    .session_upload(head, &mut body, |_| {})
                    .await?
            }
        };
        Ok(Some(staged))
    }

    /// Upload `data` as `name`: its staged path there.
    async fn upload_bytes(&self, name: String, data: &[u8]) -> anyhow::Result<String> {
        match &self.to {
            DropTo::Paired(client) => {
                client
                    .session_drop_bytes(self.session_id.clone(), name, data, true, |_, _| {})
                    .await
            }
            DropTo::Daemon(socket) => Ok(IpcClient::connect(socket, DAEMON_CONNECT)
                .await?
                .session_drop(self.session_id.clone(), name, data)
                .await?),
        }
    }
}

/// What a read from the terminal amounts to.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Fed {
    /// Everything that was not a drop frame, in order: typed keys.
    pub(crate) keys: Vec<u8>,
    /// Answers to the terminal, to draw.
    pub(crate) replies: Vec<u8>,
    /// The staged paths of a finished drop, as a paste to send after `keys`.
    pub(crate) typed: Vec<u8>,
}

#[derive(Default)]
enum Scan {
    /// Between frames.
    #[default]
    Plain,
    /// Inside a frame, its bytes after [`OSC72`] so far.
    Frame(Vec<u8>),
    /// Inside a frame too long to be one; its bytes are thrown away.
    Skip,
}

/// One frame: its metadata and payload.
struct Frame {
    meta: Vec<(String, String)>,
    payload: Vec<u8>,
}

impl Frame {
    fn parse(body: &[u8]) -> Self {
        let (meta, payload) = match body.iter().position(|&b| b == b';') {
            Some(at) => (&body[..at], body[at + 1..].to_vec()),
            None => (body, Vec::new()),
        };
        let meta = String::from_utf8_lossy(meta)
            .split(':')
            .filter_map(|pair| pair.split_once('='))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect();
        Self { meta, payload }
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.meta
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn int(&self, key: &str) -> Option<i64> {
        self.get(key)?.parse().ok()
    }

    fn kind(&self) -> &str {
        self.get("t").unwrap_or("a")
    }

    fn more(&self) -> bool {
        self.get("m") == Some("1")
    }
}

/// Strips OSC 72 frames out of what the terminal sends and answers them,
/// for a terminal that was asked for drops with [`ACCEPT`].
#[derive(Default)]
pub(crate) struct Dnd {
    scan: Scan,
    /// Bytes that may be the start of a frame, held until they are or not.
    held: Vec<u8>,
    /// A chunked message so far: its first chunk, payload appended.
    chunked: Option<Frame>,
    /// The MIME types the drag over the window offers.
    hover: Vec<String>,
    pending: Option<Pending>,
}

impl Dnd {
    /// Some bytes may start a frame (a bare ESC, say): flush them as keys
    /// with [`Self::flush`] if nothing follows soon.
    pub(crate) fn holding(&self) -> bool {
        matches!(self.scan, Scan::Plain) && !self.held.is_empty()
    }

    /// Waiting for a frame or another chunk: give it up with [`Self::abandon`] if it stalls.
    pub(crate) fn in_frame(&self) -> bool {
        !matches!(self.scan, Scan::Plain) || self.chunked.is_some() || self.pending.is_some()
    }

    /// The held bytes, as the keys they turned out to be.
    pub(crate) fn flush(&mut self) -> Vec<u8> {
        if self.holding() {
            std::mem::take(&mut self.held)
        } else {
            Vec::new()
        }
    }

    /// Drop a frame that stopped arriving, never passing its bytes on.
    pub(crate) fn abandon(&mut self) -> &'static [u8] {
        self.scan = Scan::Plain;
        self.held.clear();
        self.cancel()
    }

    // split() may already be holding the start of the next frame.
    fn cancel(&mut self) -> &'static [u8] {
        self.chunked = None;
        if self.pending.take().is_some() {
            CANCEL
        } else {
            &[]
        }
    }

    pub(crate) async fn feed(&mut self, bytes: &[u8], target: &impl Destination) -> Fed {
        let mut fed = Fed::default();
        for frame in self.split(bytes, &mut fed.keys) {
            let Some(frame) = frame else {
                fed.replies.extend_from_slice(self.cancel());
                continue;
            };
            if let Some(message) = self.assemble(frame, &mut fed.replies) {
                self.answer(message, target, &mut fed).await;
            }
        }
        fed
    }

    /// None marks an oversized frame so we never stage a truncated file.
    fn split(&mut self, bytes: &[u8], keys: &mut Vec<u8>) -> Vec<Option<Frame>> {
        let mut data = std::mem::take(&mut self.held);
        data.extend_from_slice(bytes);
        let mut frames = Vec::new();
        let mut at = 0;
        while at < data.len() {
            match self.scan {
                Scan::Plain => {
                    let rest = &data[at..];
                    if rest[0] != 0x1b {
                        keys.push(rest[0]);
                        at += 1;
                    } else if rest.starts_with(OSC72) {
                        self.scan = Scan::Frame(Vec::new());
                        at += OSC72.len();
                    } else if OSC72.starts_with(rest) {
                        self.held = rest.to_vec();
                        break;
                    } else {
                        keys.push(rest[0]);
                        at += 1;
                    }
                }
                Scan::Frame(_) | Scan::Skip => {
                    let scan = &mut self.scan;
                    // ST (ESC \) or BEL ends a frame; an ESC at the very end
                    // may be the first half of ST.
                    let rest = &data[at..];
                    let end = rest.iter().enumerate().find_map(|(i, &b)| match b {
                        0x07 => Some((i, 1)),
                        0x1b if rest.get(i + 1) == Some(&b'\\') => Some((i, 2)),
                        _ => None,
                    });
                    let (take, skip) = match end {
                        Some((i, len)) => (i, i + len),
                        None if rest.last() == Some(&0x1b) => (rest.len() - 1, rest.len() - 1),
                        None => (rest.len(), rest.len()),
                    };
                    if let Scan::Frame(body) = scan {
                        body.extend_from_slice(&rest[..take]);
                        if body.len() > MAX_FRAME {
                            *scan = Scan::Skip;
                        }
                    }
                    at += skip;
                    if end.is_some() {
                        if let Scan::Frame(body) = std::mem::take(scan) {
                            frames.push(Some(Frame::parse(&body)));
                        } else {
                            frames.push(None);
                        }
                    } else if skip < rest.len() {
                        // Keep the lone ESC for the next read.
                        self.held = vec![0x1b];
                        break;
                    }
                }
            }
        }
        frames
    }

    /// A whole message once its last chunk is in.
    fn assemble(&mut self, frame: Frame, replies: &mut Vec<u8>) -> Option<Frame> {
        // A read error can interrupt a file after several complete chunks.
        // Never append its text (or a different file's data) to that file.
        if matches!(frame.kind(), "r" | "R")
            && !self.pending.as_ref().is_some_and(|p| p.matches(&frame))
        {
            return None;
        }
        if matches!(frame.kind(), "M" | "R")
            && self
                .chunked
                .as_ref()
                .is_some_and(|first| first.kind() != frame.kind())
        {
            self.chunked = None;
        }
        // Kitty sends each 3072-byte file read as a separate m=0
        // message. After a full block wait for the next block or empty
        // EOF. Other terminals can send one message split with m=1.
        let file_stream = match &self.chunked {
            Some(first) => !first.more(),
            None => frame.kind() == "r" && frame.get("y").is_some() && frame.payload.len() == 4096,
        };
        let more = frame.more() || (file_stream && !frame.payload.is_empty());
        let message = match self.chunked.take() {
            Some(mut first) => {
                // Continuations may carry only m (and an optional client id).
                for key in ["t", "x", "y", "X", "Y"] {
                    if frame.get(key).is_some() && frame.get(key) != first.get(key) {
                        replies.extend_from_slice(self.cancel());
                        return None;
                    }
                }
                if first.payload.len() + frame.payload.len() > MAX_TRANSFER {
                    replies.extend_from_slice(self.cancel());
                    return None;
                }
                first.payload.extend_from_slice(&frame.payload);
                first
            }
            None => frame,
        };
        if more {
            self.chunked = Some(message);
            None
        } else {
            Some(message)
        }
    }

    async fn answer(&mut self, message: Frame, target: &impl Destination, fed: &mut Fed) {
        match message.kind() {
            "m" => {
                if message.int("x") == Some(-1) || message.int("y") == Some(-1) {
                    self.hover.clear();
                    return;
                }
                if !message.payload.is_empty() {
                    self.hover = mimes(&message.payload);
                }
                match preferred(&self.hover) {
                    Some((_, mime)) => reply(&mut fed.replies, &format!("t=m:o=1;{mime}")),
                    None => reply(&mut fed.replies, "t=m:o=0"),
                }
            }
            "M" => {
                self.hover.clear();
                self.pending = Pending::start(&mimes(&message.payload), &mut fed.replies);
            }
            "R" | "r" => {
                if let Some(mut pending) = self.pending.take() {
                    if pending.receive(message, target, fed).await {
                        self.pending = Some(pending);
                    } else {
                        pending.finish(fed);
                    }
                }
            }
            _ => {}
        }
    }
}

// Request one item at a time. This preserves URI order even when some
// items need a round trip and others can be pasted immediately.
struct Pending {
    x: i64,
    reading: Reading,
    png: Option<i64>,
    remaining: std::vec::IntoIter<(i64, PathBuf)>,
    paths: Vec<String>,
}

enum Reading {
    Uris,
    File { y: i64, name: String },
    Png { name: String },
}

fn png_name() -> String {
    format!("drop-{}.png", chrono::Local::now().format("%Y%m%d-%H%M%S"))
}

impl Pending {
    fn start(offered: &[String], replies: &mut Vec<u8>) -> Option<Self> {
        let Some((index, mime)) = preferred(offered) else {
            replies.extend_from_slice(CANCEL);
            return None;
        };
        let x = index as i64 + 1;
        reply(replies, &format!("t=r:x={x}"));
        let reading = if mime == "text/uri-list" {
            Reading::Uris
        } else {
            Reading::Png { name: png_name() }
        };
        Some(Self {
            x,
            reading,
            png: offered
                .iter()
                .position(|m| m == "image/png")
                .map(|i| i as i64 + 1),
            remaining: Default::default(),
            paths: Vec::new(),
        })
    }

    fn matches(&self, frame: &Frame) -> bool {
        frame.int("x") == Some(self.x)
            && frame.get("Y").is_none()
            && match self.reading {
                Reading::File { y, .. } => frame.int("y") == Some(y),
                _ => frame.get("y").is_none(),
            }
    }

    /// True while waiting on another terminal response.
    async fn receive(&mut self, message: Frame, target: &impl Destination, fed: &mut Fed) -> bool {
        let failed = message.kind() == "R" || message.payload.is_empty();
        match &self.reading {
            Reading::Uris => {
                let (count, files) = if failed {
                    (0, Vec::new())
                } else {
                    let Some(data) = decode(message.payload) else {
                        return false;
                    };
                    file_paths(&data)
                };
                if count > 1 {
                    // A single PNG cannot identify one of several entries.
                    self.png = None;
                } else if files.is_empty() {
                    return self.request_png(png_name(), fed);
                }
                self.remaining = files.into_iter();
            }
            Reading::File { .. } if message.get("X").is_some_and(|kind| kind != "0") => {
                // X=1 carries a symlink target. Other nonzero values
                // are directory handles, never file content.
                if let Some(handle) = message.int("X")
                    && handle != 1
                {
                    reply(&mut fed.replies, &format!("t=r:Y={handle}"));
                }
            }
            Reading::File { name, .. } if failed && self.png.is_some() => {
                return self.request_png(name.clone(), fed);
            }
            Reading::File { name, .. } | Reading::Png { name } => {
                if !failed
                    && let Some(data) = decode(message.payload)
                    && data.len() as u64 <= MAX_SESSION_DROP_BYTES
                {
                    match target.upload_bytes(name.clone(), &data).await {
                        Ok(path) => self.paths.push(path),
                        Err(error) => tracing::debug!(%error, "a dropped file did not upload"),
                    }
                }
            }
        }
        self.advance(target, fed).await
    }

    // Some terminals still honor a MIME request after t=R.
    fn request_png(&mut self, name: String, fed: &mut Fed) -> bool {
        let Some(x) = self.png.take() else {
            return false;
        };
        self.x = x;
        self.reading = Reading::Png { name };
        reply(&mut fed.replies, &format!("t=r:x={x}"));
        true
    }

    async fn advance(&mut self, target: &impl Destination, fed: &mut Fed) -> bool {
        for (y, path) in self.remaining.by_ref() {
            // Do not stat the file first. The terminal may be the only
            // process that can see a promised file or screenshot.
            if !is_ephemeral_system_drop(&path).await {
                match target.ordinary_path(&path).await {
                    Ok(Some(path)) => {
                        self.paths.push(path);
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::debug!(%error, "a dropped path could not be used");
                        continue;
                    }
                }
            }
            let Some(name) = path
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|name| crate::transfer::valid_name(name))
            else {
                continue;
            };
            self.reading = Reading::File {
                y,
                name: name.to_owned(),
            };
            reply(&mut fed.replies, &format!("t=r:x={}:y={y}", self.x));
            return true;
        }
        false
    }

    fn finish(self, fed: &mut Fed) {
        if self.paths.is_empty() {
            fed.replies.extend_from_slice(CANCEL);
            return;
        }
        reply(&mut fed.replies, "t=r:o=1");
        let quoted: Vec<_> = self.paths.iter().map(|path| shell_quote(path)).collect();
        fed.typed
            .extend_from_slice(format!("\x1b[200~{}\x1b[201~ ", quoted.join(" ")).as_bytes());
    }
}

fn decode(mut payload: Vec<u8>) -> Option<Vec<u8>> {
    payload.retain(|b| !b.is_ascii_whitespace());
    while payload.last() == Some(&b'=') {
        payload.pop();
    }
    let data = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(payload)
        .ok()?;
    (!data.is_empty()).then_some(data)
}

fn reply(replies: &mut Vec<u8>, body: &str) {
    replies.extend_from_slice(OSC72);
    replies.extend_from_slice(body.as_bytes());
    replies.extend_from_slice(b"\x1b\\");
}

fn mimes(payload: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(payload)
        .split_ascii_whitespace()
        .map(str::to_owned)
        .collect()
}

/// The most preferred accepted MIME type of `offered`, and where it is.
fn preferred(offered: &[String]) -> Option<(usize, &'static str)> {
    ACCEPTED.iter().find_map(|&mime| {
        offered
            .iter()
            .position(|offer| offer == mime)
            .map(|at| (at, mime))
    })
}

/// Match Senate.app's Attachments.isEphemeralSystemDrop, including aliases.
async fn is_ephemeral_system_drop(path: &Path) -> bool {
    fn lent(path: &Path) -> bool {
        path.components().any(|part| {
            let part = part.as_os_str().as_encoded_bytes();
            part.eq_ignore_ascii_case(b"temporaryitems")
                || part
                    .get(..6)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"nsird_"))
        })
    }
    lent(path)
        || tokio::fs::canonicalize(path)
            .await
            .is_ok_and(|resolved| lent(&resolved))
}

/// Count all URI entries before filtering. OSC 72 indexes include non-file
/// URIs, but exclude comments and blank lines.
fn file_paths(list: &[u8]) -> (usize, Vec<(i64, PathBuf)>) {
    let mut count = 0;
    let mut files = Vec::new();
    for line in String::from_utf8_lossy(list).lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        count += 1;
        if let Some(path) = file_path(line)
            && !path.to_string_lossy().chars().any(char::is_control)
        {
            files.push((count as i64, path));
        }
    }
    (count, files)
}

/// The path of a `file://` URI on this machine.
fn file_path(uri: &str) -> Option<PathBuf> {
    let rest = uri
        .strip_prefix("file://")
        .or_else(|| uri.strip_prefix("FILE://"))?;
    let (host, path) = rest.split_at(rest.find('/')?);
    if !(host.is_empty() || host.eq_ignore_ascii_case("localhost")) {
        return None;
    }
    let bytes = percent_decode(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        Some(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        // `/C:/Users/...` on Windows.
        let path = String::from_utf8(bytes).ok()?;
        let trimmed = path.strip_prefix('/').unwrap_or(&path);
        Some(PathBuf::from(
            trimmed.replace('/', std::path::MAIN_SEPARATOR_STR),
        ))
    }
}

fn percent_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = std::str::from_utf8(bytes.get(at + 1..at + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    Some(out)
}

/// `path` as one shell word: as it is when nothing in it needs quoting,
/// else in single quotes.
fn shell_quote(path: &str) -> String {
    let plain = !path.is_empty()
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+,:@%=".contains(&b));
    if plain {
        path.to_owned()
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split_all(dnd: &mut Dnd, reads: &[&[u8]]) -> (Vec<u8>, Vec<Frame>) {
        let mut keys = Vec::new();
        let mut frames = Vec::new();
        for read in reads {
            frames.extend(dnd.split(read, &mut keys).into_iter().flatten());
        }
        (keys, frames)
    }

    #[test]
    fn frames_are_stripped_at_every_read_boundary_and_keys_kept() {
        let input = b"a\x1b]72;t=m:x=1:y=2;text/uri-list\x1b\\b\x1b]72;t=R:x=1;EIO\x07c";
        for split in 0..=input.len() {
            let mut dnd = Dnd::default();
            let (keys, frames) = split_all(&mut dnd, &[&input[..split], &input[split..]]);
            let mut keys = keys;
            keys.extend(dnd.flush());
            assert_eq!(keys, b"abc", "split at {split}");
            assert_eq!(frames.len(), 2, "split at {split}");
            assert_eq!(frames[0].kind(), "m");
            assert_eq!(frames[0].payload, b"text/uri-list");
            assert_eq!(frames[1].kind(), "R");
        }
    }

    #[test]
    fn other_escapes_and_a_bare_escape_are_keys() {
        let mut dnd = Dnd::default();
        let (keys, frames) = split_all(&mut dnd, &[b"\x1b[A\x1b]10;x\x07\x1b"]);
        assert!(frames.is_empty());
        assert_eq!(keys, b"\x1b[A\x1b]10;x\x07");
        assert!(dnd.holding());
        assert_eq!(dnd.flush(), b"\x1b");
        // Alt+7 after ESC ] is not a frame either.
        let (keys, _) = split_all(&mut dnd, &[b"\x1b]7x"]);
        assert_eq!(keys, b"\x1b]7x");
    }

    #[test]
    fn an_overlong_or_stalled_frame_is_dropped_without_leaking() {
        let mut dnd = Dnd::default();
        let mut long = b"\x1b]72;t=r:x=1;".to_vec();
        long.extend(std::iter::repeat_n(b'A', MAX_FRAME + 10));
        long.extend_from_slice(b"\x1b\\ok");
        let (keys, frames) = split_all(&mut dnd, &[&long]);
        assert!(frames.is_empty());
        assert_eq!(keys, b"ok");

        // Half of ST at the end of a read is never a key.
        let (keys, _) = split_all(&mut dnd, &[b"\x1b]72;t=r:x=1;AAAA\x1b"]);
        assert!(keys.is_empty() && dnd.in_frame());
        assert!(!dnd.holding() && dnd.flush().is_empty());
        dnd.abandon();
        let (keys, _) = split_all(&mut dnd, &[b"typed"]);
        assert_eq!(keys, b"typed");
    }

    #[derive(Default)]
    struct Local {
        uploads: std::cell::RefCell<Vec<(String, Vec<u8>)>>,
    }

    impl Destination for Local {
        async fn upload_bytes(&self, name: String, data: &[u8]) -> anyhow::Result<String> {
            self.uploads
                .borrow_mut()
                .push((name.clone(), data.to_vec()));
            Ok(format!("/drops/session/{name}"))
        }
    }

    fn data(meta: &str, payload: &[u8]) -> Vec<u8> {
        let encoded = base64::engine::general_purpose::STANDARD_NO_PAD.encode(payload);
        format!("\x1b]72;t=r:{meta};{encoded}\x1b\\").into_bytes()
    }

    #[tokio::test]
    async fn hover_drop_and_chunked_data_are_answered_by_the_protocol() {
        let mut dnd = Dnd::default();
        let local = Local::default();
        for (frame, reply) in [
            (
                "t=m:x=3:y=4;text/plain image/png text/uri-list",
                "t=m:o=1;text/uri-list",
            ),
            ("t=m:x=5:y=4", "t=m:o=1;text/uri-list"),
            ("t=m:x=-1:y=-1", ""),
            ("t=m:x=1:y=1;text/plain", "t=m:o=0"),
            ("t=M;text/plain", "t=r:o=0"),
            ("t=M:x=1:y=1;text/plain image/png", "t=r:x=2"),
        ] {
            let fed = dnd
                .feed(format!("\x1b]72;{frame}\x1b\\").as_bytes(), &local)
                .await;
            let expected = if reply.is_empty() {
                String::new()
            } else {
                format!("\x1b]72;{reply}\x1b\\")
            };
            assert_eq!(fed.replies, expected.as_bytes());
            assert!(fed.keys.is_empty() && fed.typed.is_empty());
        }
        let fed = dnd.feed(b"\x1b]72;t=r:x=2:m=1;iVBO\x1b\\\x1b]72;m=1;RyBkYXRh\x1b\\\x1b]72;t=r:x=2:m=0;\x1b\\", &local).await;
        assert_eq!(fed.replies, b"\x1b]72;t=r:o=1\x1b\\");
        let uploads = local.uploads.borrow();
        assert_eq!(uploads[0].1, b"\x89PNG data");
        assert!(uploads[0].0.ends_with(".png"));
    }

    const SHOT: &str = "file:///var/folders/bs/x/T/TemporaryItems/NSIRD_screencaptureui_f8O8ix/Screenshot%202026-12-16%20at%203.26.32%20AM.png";
    const NAME: &str = "Screenshot 2026-12-16 at 3.26.32 AM.png";

    #[tokio::test]
    async fn only_system_drop_components_are_ephemeral() {
        assert!(is_ephemeral_system_drop(&file_path(SHOT).unwrap()).await);
        for path in [
            "/private/var/folders/T/tEMPoraryITEMS/shot",
            "/tmp/NsIrD_test/shot",
        ] {
            assert!(is_ephemeral_system_drop(Path::new(path)).await);
        }
        for path in [
            "/tmp/foo.png",
            "/work/TemporaryItems2/x",
            "/work/fooNSIRD_y",
            "/work/src/main.rs",
        ] {
            assert!(!is_ephemeral_system_drop(Path::new(path)).await);
        }
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let real = dir.path().join("private/var/folders/T/TemporaryItems");
            std::fs::create_dir_all(&real).unwrap();
            std::fs::write(real.join(NAME), b"x").unwrap();
            let alias = dir.path().join("alias");
            std::os::unix::fs::symlink(real, &alias).unwrap();
            assert!(is_ephemeral_system_drop(&alias.join(NAME)).await);
        }
    }

    async fn offer(dnd: &mut Dnd, target: &impl Destination, uris: &str) -> Fed {
        let fed = dnd
            .feed(b"\x1b]72;t=M;text/uri-list image/png\x1b\\", target)
            .await;
        assert_eq!(fed.replies, b"\x1b]72;t=r:x=1\x1b\\");
        dnd.feed(&data("x=1", uris.as_bytes()), target).await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ordinary_local_file_and_folder_use_original_paths_without_upload() {
        let local = LocalDrop {
            daemon_socket: PathBuf::new(),
            host_id: senate_core::EventId::new(),
        };
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("it's here");
        std::fs::write(&file, b"x").unwrap();
        let list = format!(
            "file://{}/it%27s%20here\r\nfile://{}",
            dir.path().display(),
            dir.path().display()
        );
        let fed = offer(&mut Dnd::default(), &local, &list).await;
        assert_eq!(fed.replies, b"\x1b]72;t=r:o=1\x1b\\");
        assert_eq!(
            fed.typed,
            format!(
                "\x1b[200~{} {}\x1b[201~ ",
                shell_quote(file.to_str().unwrap()),
                shell_quote(dir.path().to_str().unwrap())
            )
            .as_bytes()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mixed_local_drop_preserves_order_and_original_uri_indexes() {
        let local = Local::default();
        let mut dnd = Dnd::default();
        let uris =
            format!("# comment\nfile:///tmp/a%20b\n\nhttps://example.org/\n{SHOT}\nfile:///tmp/c");
        let fed = offer(&mut dnd, &local, &uris).await;
        assert_eq!(fed.replies, b"\x1b]72;t=r:x=1:y=3\x1b\\");
        assert!(fed.typed.is_empty());
        // Stray end of the list and data for another y must not finish the file.
        assert_eq!(
            dnd.feed(b"\x1b]72;t=r:x=1;\x07\x1b]72;t=r:x=1:y=2;YWJj\x07", &local)
                .await,
            Fed::default()
        );
        assert_eq!(
            dnd.feed(&data("x=1:y=3:m=1", b"abc"), &local).await,
            Fed::default()
        );
        let fed = dnd.feed(&data("x=1:y=3:m=0", b"def"), &local).await;
        assert_eq!(
            *local.uploads.borrow(),
            [(NAME.to_owned(), b"abcdef".to_vec())]
        );
        assert_eq!(fed.replies, b"\x1b]72;t=r:o=1\x1b\\");
        assert_eq!(
            fed.typed,
            format!("\x1b[200~'/tmp/a b' '/drops/session/{NAME}' /tmp/c\x1b[201~ ").as_bytes()
        );
    }

    #[tokio::test]
    async fn kitty_full_file_blocks_wait_for_eof() {
        let local = Local::default();
        let mut dnd = Dnd::default();
        assert_eq!(
            offer(&mut dnd, &local, SHOT).await.replies,
            b"\x1b]72;t=r:x=1:y=1\x1b\\"
        );
        for byte in [1, 2] {
            assert_eq!(
                dnd.feed(&data("x=1:y=1:m=0", &[byte; 3072]), &local).await,
                Fed::default()
            );
        }
        assert_eq!(
            dnd.feed(&data("x=1:y=1:m=0", b"last"), &local).await,
            Fed::default()
        );
        let fed = dnd.feed(b"\x1b]72;t=r:x=1:y=1\x1b\\", &local).await;
        assert_eq!(fed.replies, b"\x1b]72;t=r:o=1\x1b\\");
        assert_eq!(
            local.uploads.borrow()[0].1,
            [&[1; 3072][..], &[2; 3072], b"last"].concat()
        );
    }

    #[tokio::test]
    async fn only_a_single_file_can_fall_back_to_png_on_error_or_empty_response() {
        let local = Local::default();
        let mut dnd = Dnd::default();
        for error in [
            b"\x1b]72;t=R:x=1:y=1;EPERM\x07".as_slice(),
            b"\x1b]72;t=r:x=1:y=1;\x07",
        ] {
            offer(&mut dnd, &local, SHOT).await;
            assert_eq!(
                dnd.feed(error, &local).await.replies,
                b"\x1b]72;t=r:x=2\x1b\\"
            );
            let fed = dnd.feed(&data("x=2", b"png"), &local).await;
            assert_eq!(fed.replies, b"\x1b]72;t=r:o=1\x1b\\");
            assert_eq!(
                fed.typed,
                format!("\x1b[200~'/drops/session/{NAME}'\x1b[201~ ").as_bytes()
            );
        }
        assert_eq!(local.uploads.borrow().len(), 2);
        offer(&mut dnd, &local, &format!("{SHOT}\n{SHOT}")).await;
        assert_eq!(
            dnd.feed(b"\x1b]72;t=R:x=1:y=1;EIO\x07", &local)
                .await
                .replies,
            b"\x1b]72;t=r:x=1:y=2\x1b\\"
        );
        assert_eq!(
            dnd.feed(b"\x1b]72;t=R:x=1:y=2;EIO\x07", &local)
                .await
                .replies,
            CANCEL
        );
    }

    #[tokio::test]
    async fn a_failed_chunked_read_never_stages_partial_data() {
        let local = Local::default();
        let mut dnd = Dnd::default();
        offer(&mut dnd, &local, SHOT).await;
        dnd.feed(&data("x=1:y=1:m=1", b"abc"), &local).await;
        let fed = dnd.feed(b"\x1b]72;t=R:x=1:y=1;EIO\x07", &local).await;
        assert_eq!(fed.replies, b"\x1b]72;t=r:x=2\x1b\\");
        dnd.feed(&data("x=2", b"png"), &local).await;
        assert_eq!(
            *local.uploads.borrow(),
            [(NAME.to_owned(), b"png".to_vec())]
        );

        offer(&mut dnd, &local, SHOT).await;
        dnd.feed(&data("x=1:y=1:m=1", b"abc"), &local).await;
        let fed = dnd.feed(&data("x=1:y=1", &[0; MAX_FRAME]), &local).await;
        assert_eq!(fed.replies, CANCEL);
        assert!(fed.keys.is_empty() && fed.typed.is_empty());
        assert_eq!(local.uploads.borrow().len(), 1);
    }

    #[tokio::test]
    async fn an_empty_uri_list_can_still_offer_a_raw_image() {
        let local = Local::default();
        let mut dnd = Dnd::default();
        assert_eq!(
            offer(&mut dnd, &local, "").await.replies,
            b"\x1b]72;t=r:x=2\x1b\\"
        );
        let fed = dnd.feed(&data("x=2", b"png"), &local).await;
        assert_eq!(fed.replies, b"\x1b]72;t=r:o=1\x1b\\");
        assert!(local.uploads.borrow()[0].0.ends_with(".png"));
    }

    #[tokio::test]
    async fn refuse_directory_symlink_stalled_and_failed_reads() {
        let local = Local::default();
        let mut dnd = Dnd::default();
        for (extra, expected) in [
            ("X=1", CANCEL),
            ("X=42", b"\x1b]72;t=r:Y=42\x1b\\\x1b]72;t=r:o=0\x1b\\"),
        ] {
            offer(&mut dnd, &local, SHOT).await;
            let fed = dnd
                .feed(&data(&format!("x=1:y=1:{extra}"), b"other"), &local)
                .await;
            assert_eq!(fed.replies, expected);
            assert!(fed.typed.is_empty());
        }
        offer(&mut dnd, &local, SHOT).await;
        assert!(dnd.in_frame());
        dnd.feed(&data("x=1:y=1:m=1", b"abc"), &local).await;
        assert!(dnd.in_frame());
        assert_eq!(dnd.abandon(), CANCEL);
        assert!(!dnd.in_frame());
        assert_eq!(
            dnd.feed(&data("x=1:y=1", b"late"), &local).await,
            Fed::default()
        );
        dnd.feed(b"\x1b]72;t=M;text/uri-list\x07", &local).await;
        assert_eq!(
            dnd.feed(b"\x1b]72;t=R:x=1;EIO\x07", &local).await.replies,
            CANCEL
        );
        assert_eq!(
            dnd.feed(&data("x=1", SHOT.as_bytes()), &local).await,
            Fed::default()
        );
        assert!(local.uploads.borrow().is_empty());
    }

    #[test]
    fn uri_lists_name_local_files_and_folders_only() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Screen Shot #1.png");
        std::fs::write(&file, b"x").unwrap();
        let file_uri = |host: &str, path: &std::path::Path| {
            let mut slash = path.to_string_lossy().replace('\\', "/");
            if !slash.starts_with('/') {
                slash.insert(0, '/');
            }
            let encoded = slash
                .replace('%', "%25")
                .replace(' ', "%20")
                .replace('#', "%23");
            format!("file://{host}{encoded}")
        };
        let list = format!(
            "# a comment\r\n{}\r\n\r\n{}\nfile://elsewhere/etc/hosts\nhttps://example.com/x\nfile:///tmp/a%1B%5B201~\n",
            file_uri("", &file),
            file_uri("localhost", dir.path())
        );
        assert_eq!(
            file_paths(list.as_bytes()),
            (5, vec![(1, file), (2, dir.path().to_path_buf())])
        );
    }

    #[test]
    fn staged_paths_are_quoted_as_one_word_each() {
        assert_eq!(shell_quote("/h/drops/s/a.png"), "/h/drops/s/a.png");
        assert_eq!(shell_quote("/h/drops/s/My Logs"), "'/h/drops/s/My Logs'");
        assert_eq!(shell_quote("/h/it's"), "'/h/it'\\''s'");
    }
}
