//! Drag and drop into `senate attach` to another machine, through the
//! terminal's own drop protocol (OSC 72, from Kitty and Ghostty).
//!
//! The session runs where this machine's files are not, so a file or folder
//! dropped onto the terminal is uploaded to the session's drops there and
//! its staged path is typed. A paste (⌘V) is never read for paths: only a
//! drop, which the terminal reports as a drop, is uploaded.

use std::path::PathBuf;
use std::time::Duration;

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

impl RemoteDrop {
    /// Upload the file or folder `prepared`: its staged path there.
    async fn upload(&self, prepared: crate::transfer::Prepared) -> anyhow::Result<String> {
        match &self.to {
            DropTo::Paired(client) => {
                client
                    .session_drop_stream(self.session_id.clone(), prepared, true, |_, _| {})
                    .await
            }
            DropTo::Daemon(socket) => {
                let head = prepared.head(self.session_id.clone());
                let mut body = tokio::fs::File::from_std(prepared.body);
                Ok(crate::ipc::IpcClient::connect(socket, DAEMON_CONNECT)
                    .await?
                    .session_upload(head, &mut body, |_| {})
                    .await?)
            }
        }
    }

    /// Upload `data` as `name`: its staged path there.
    async fn upload_bytes(&self, name: String, data: &[u8]) -> anyhow::Result<String> {
        match &self.to {
            DropTo::Paired(client) => {
                client
                    .session_drop_bytes(self.session_id.clone(), name, data, true, |_, _| {})
                    .await
            }
            DropTo::Daemon(socket) => Ok(crate::ipc::IpcClient::connect(socket, DAEMON_CONNECT)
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
    /// The drop whose data was asked for: its 1-based index and MIME type.
    pending: Option<(i64, &'static str)>,
}

impl Dnd {
    /// Some bytes may start a frame (a bare ESC, say): flush them as keys
    /// with [`Self::flush`] if nothing follows soon.
    pub(crate) fn holding(&self) -> bool {
        matches!(self.scan, Scan::Plain) && !self.held.is_empty()
    }

    /// Inside a frame: give it up with [`Self::abandon`] if it stalls.
    pub(crate) fn in_frame(&self) -> bool {
        !matches!(self.scan, Scan::Plain)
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
    pub(crate) fn abandon(&mut self) {
        self.scan = Scan::Plain;
        self.held.clear();
        self.chunked = None;
    }

    /// Split `bytes` into keys and frames, answer the frames, and upload a
    /// finished drop to `remote`.
    pub(crate) async fn feed(&mut self, bytes: &[u8], remote: &RemoteDrop) -> Fed {
        let mut fed = Fed::default();
        for frame in self.split(bytes, &mut fed.keys) {
            let Some(message) = self.assemble(frame) else {
                continue;
            };
            if let Some((mime, data)) = self.answer(&message, &mut fed.replies) {
                let (done, typed) = deliver(mime, &data, remote).await;
                fed.replies.extend_from_slice(done);
                fed.typed.extend_from_slice(&typed);
            }
        }
        fed
    }

    /// The frames in `bytes`, everything else appended to `keys`.
    fn split(&mut self, bytes: &[u8], keys: &mut Vec<u8>) -> Vec<Frame> {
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
                            frames.push(Frame::parse(&body));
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
    fn assemble(&mut self, frame: Frame) -> Option<Frame> {
        if matches!(frame.kind(), "q" | "Q") && self.chunked.is_none() {
            return Some(frame);
        }
        let more = frame.more();
        let message = match self.chunked.take() {
            Some(mut first) => {
                if first.payload.len() + frame.payload.len() > MAX_TRANSFER {
                    // Too much: throw the whole transfer away.
                    self.pending = None;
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

    /// Answer `message` into `replies`; a finished drop's MIME type and
    /// decoded data, to upload before the drop is reported done.
    fn answer(
        &mut self,
        message: &Frame,
        replies: &mut Vec<u8>,
    ) -> Option<(&'static str, Vec<u8>)> {
        match message.kind() {
            "m" => {
                if message.int("x") == Some(-1) || message.int("y") == Some(-1) {
                    // The drag left the window.
                    self.hover.clear();
                    return None;
                }
                if !message.payload.is_empty() {
                    self.hover = mimes(&message.payload);
                }
                match preferred(&self.hover) {
                    Some((_, mime)) => reply(replies, &format!("t=m:o=1;{mime}")),
                    None => reply(replies, "t=m:o=0"),
                }
                None
            }
            "M" => {
                self.hover.clear();
                match preferred(&mimes(&message.payload)) {
                    Some((index, mime)) => {
                        let index = index as i64 + 1;
                        self.pending = Some((index, mime));
                        reply(replies, &format!("t=r:x={index}"));
                    }
                    None => {
                        self.pending = None;
                        reply(replies, "t=r:o=0");
                    }
                }
                None
            }
            "R" => {
                self.pending = None;
                None
            }
            "r" => {
                let (index, mime) = self.pending?;
                if message.int("x") != Some(index) || message.get("y").is_some() {
                    return None;
                }
                self.pending = None;
                // Padding is optional: decode without it.
                let encoded: Vec<u8> = message
                    .payload
                    .iter()
                    .copied()
                    .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
                    .collect();
                let data = base64::engine::general_purpose::STANDARD_NO_PAD.decode(encoded);
                match data {
                    Ok(data) if !data.is_empty() => Some((mime, data)),
                    _ => {
                        reply(replies, "t=r:o=0");
                        None
                    }
                }
            }
            _ => None,
        }
    }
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

/// Upload a finished drop: the completion code for the terminal and the
/// paste of the staged paths.
async fn deliver(mime: &str, data: &[u8], remote: &RemoteDrop) -> (&'static [u8], Vec<u8>) {
    let mut staged = Vec::new();
    if mime == "text/uri-list" {
        // A promised file (macOS) exists only while the drop is open: every
        // upload ends before the drop is reported done.
        for path in file_paths(data) {
            let prepared = tokio::task::spawn_blocking(move || {
                crate::transfer::Prepared::from_path(&path, |_| {})
            })
            .await;
            let Ok(Ok(prepared)) = prepared else {
                continue;
            };
            match remote.upload(prepared).await {
                Ok(path) => staged.push(path),
                Err(error) => {
                    tracing::debug!(error = %format!("{error:#}"), "a dropped item did not upload");
                }
            }
        }
    } else if data.len() as u64 <= crate::transfer::MAX_SESSION_DROP_BYTES {
        let name = format!("drop-{}.png", chrono::Local::now().format("%Y%m%d-%H%M%S"));
        match remote.upload_bytes(name, data).await {
            Ok(path) => staged.push(path),
            Err(error) => {
                tracing::debug!(error = %format!("{error:#}"), "a dropped image did not upload");
            }
        }
    }
    if staged.is_empty() {
        return (b"\x1b]72;t=r:o=0\x1b\\", Vec::new());
    }
    let quoted: Vec<String> = staged.iter().map(|path| shell_quote(path)).collect();
    let typed = format!("\x1b[200~{}\x1b[201~ ", quoted.join(" "));
    (b"\x1b]72;t=r:o=1\x1b\\", typed.into_bytes())
}

/// The existing local files and folders an RFC 2483 URI list names.
fn file_paths(list: &[u8]) -> Vec<PathBuf> {
    String::from_utf8_lossy(list)
        .lines()
        .map(|line| line.trim_end_matches('\r').trim())
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(file_path)
        .filter(|path| std::fs::metadata(path).is_ok_and(|meta| meta.is_file() || meta.is_dir()))
        .collect()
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
            frames.extend(dnd.split(read, &mut keys));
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

    fn answers(dnd: &mut Dnd, frames: &[&[u8]]) -> (Vec<u8>, Option<(&'static str, Vec<u8>)>) {
        let mut replies = Vec::new();
        let mut done = None;
        for frame in frames {
            let mut keys = Vec::new();
            for frame in dnd.split(frame, &mut keys) {
                if let Some(message) = dnd.assemble(frame) {
                    done = dnd.answer(&message, &mut replies).or(done);
                }
            }
            assert!(keys.is_empty());
        }
        (replies, done)
    }

    #[test]
    fn hover_drop_and_chunked_data_are_answered_by_the_protocol() {
        let mut dnd = Dnd::default();
        let (replies, _) = answers(
            &mut dnd,
            &[b"\x1b]72;t=m:x=3:y=4;text/plain image/png text/uri-list\x1b\\"],
        );
        assert_eq!(replies, b"\x1b]72;t=m:o=1;text/uri-list\x1b\\");
        // A later move without a list keeps the first one's.
        let (replies, _) = answers(&mut dnd, &[b"\x1b]72;t=m:x=5:y=4\x1b\\"]);
        assert_eq!(replies, b"\x1b]72;t=m:o=1;text/uri-list\x1b\\");
        let (replies, _) = answers(&mut dnd, &[b"\x1b]72;t=m:x=-1:y=-1\x1b\\"]);
        assert!(replies.is_empty());
        let (replies, _) = answers(&mut dnd, &[b"\x1b]72;t=m:x=1:y=1;text/plain\x1b\\"]);
        assert_eq!(replies, b"\x1b]72;t=m:o=0\x1b\\");

        let (replies, _) = answers(
            &mut dnd,
            &[b"\x1b]72;t=M:x=1:y=1;text/plain image/png\x1b\\"],
        );
        assert_eq!(replies, b"\x1b]72;t=r:x=2\x1b\\");
        let encoded = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG data");
        let (head, tail) = encoded.split_at(4);
        // Data chunks, then an empty last chunk.
        let first = format!("\x1b]72;t=r:x=2:m=1;{head}\x1b\\");
        let second = format!("\x1b]72;m=1;{tail}\x1b\\");
        let (replies, done) = answers(
            &mut dnd,
            &[
                first.as_bytes(),
                second.as_bytes(),
                b"\x1b]72;t=r:x=2:m=0;\x1b\\",
            ],
        );
        assert!(replies.is_empty());
        assert_eq!(done, Some(("image/png", b"\x89PNG data".to_vec())));

        // One chunk with the data, unpadded; a stray empty end is ignored.
        let (replies, _) = answers(&mut dnd, &[b"\x1b]72;t=M;text/uri-list\x1b\\"]);
        assert_eq!(replies, b"\x1b]72;t=r:x=1\x1b\\");
        let encoded = base64::engine::general_purpose::STANDARD_NO_PAD.encode(b"file:///tmp/a\r\n");
        let frame = format!("\x1b]72;t=r:x=1;{encoded}\x1b\\");
        let (_, done) = answers(&mut dnd, &[frame.as_bytes(), b"\x1b]72;t=r:x=1;\x1b\\"]);
        assert_eq!(done, Some(("text/uri-list", b"file:///tmp/a\r\n".to_vec())));

        // An error ends the drop: later data is not taken.
        answers(&mut dnd, &[b"\x1b]72;t=M;text/uri-list\x1b\\"]);
        let (_, done) = answers(
            &mut dnd,
            &[b"\x1b]72;t=R:x=1;EPERM\x1b\\", frame.as_bytes()],
        );
        assert_eq!(done, None);

        let (replies, _) = answers(&mut dnd, &[b"\x1b]72;t=M;text/plain\x1b\\"]);
        assert_eq!(replies, b"\x1b]72;t=r:o=0\x1b\\");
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
            "# a comment\r\n{}\r\n\r\n{}\nfile://elsewhere/etc/hosts\nhttps://example.com/x\nfile:///no/such/senate/file\n",
            file_uri("", &file),
            file_uri("localhost", dir.path())
        );
        assert_eq!(
            file_paths(list.as_bytes()),
            vec![file, dir.path().to_path_buf()]
        );
    }

    #[test]
    fn staged_paths_are_quoted_as_one_word_each() {
        assert_eq!(shell_quote("/h/drops/s/a.png"), "/h/drops/s/a.png");
        assert_eq!(shell_quote("/h/drops/s/My Logs"), "'/h/drops/s/My Logs'");
        assert_eq!(shell_quote("/h/it's"), "'/h/it'\\''s'");
    }
}
