//! Keep files dropped into the viewer available to the hosted process.

use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{self as fd, AtFlags, Dir, FileType, FlockOperation, Mode, OFlags};
use senate_core::EventId;

const START: &[u8] = b"\x1b[200~";
const END: &[u8] = b"\x1b[201~";
// Large text pastes can stream through without being held in memory.
const MAX_PATH_PASTE: usize = 64 * 1024;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Plain,
    Paste,
    Stream,
}

#[derive(Default)]
pub(super) struct Pastes {
    pending: Vec<u8>,
    state: State,
}

impl Pastes {
    pub(super) fn waiting_for_key(&self) -> bool {
        // A bare ESC, Alt-[ or Alt-O can be a key by itself. With parameter
        // bytes already in hand, wait for the rest of the escape sequence.
        self.state == State::Plain && (1..=2).contains(&self.pending.len())
    }

    pub(super) fn flush_key(&mut self) -> Vec<u8> {
        if self.state == State::Plain {
            std::mem::take(&mut self.pending)
        } else {
            Vec::new()
        }
    }

    /// Forward the input in order. Only a key outside a paste may detach.
    pub(super) async fn feed(
        &mut self,
        bytes: &[u8],
        drops: Option<&DropDestination>,
    ) -> (Vec<u8>, bool) {
        self.pending.extend_from_slice(bytes);
        let mut output = Vec::new();
        loop {
            let marker = if self.state == State::Plain {
                START
            } else {
                END
            };
            let found = self.pending.windows(marker.len()).position(|w| w == marker);
            let mut send = self.pending.len();
            if self.state == State::Plain {
                let (keys, detach) =
                    super::terminal::split_input(&self.pending[..found.unwrap_or(send)]);
                if detach {
                    plain_keys(&mut output, &self.pending[..keys]);
                    return (output, true);
                }
                send = keys;
            }
            if let Some(at) = found {
                let mut part: Vec<_> = self.pending.drain(..at + marker.len()).collect();
                if self.state == State::Paste
                    && at <= MAX_PATH_PASTE
                    && at != 0
                    && let Some(drops) = drops
                {
                    part.truncate(at);
                    part = drops.rewrite(part).await;
                    part.extend_from_slice(END);
                }
                if self.state == State::Plain {
                    plain_keys(&mut output, &part[..at]);
                    output.extend_from_slice(START);
                } else {
                    output.extend_from_slice(&part);
                }
                self.state = match (self.state, drops) {
                    (State::Plain, Some(_)) => State::Paste,
                    (State::Plain, None) => State::Stream,
                    _ => State::Plain,
                };
            } else {
                if self.state == State::Paste {
                    if self.pending.len() < MAX_PATH_PASTE + END.len() {
                        break;
                    }
                    self.state = State::Stream;
                }
                // Keep just enough to recognize a delimiter split across reads.
                let tail = (1..marker.len().min(self.pending.len() + 1))
                    .rev()
                    .find(|&n| marker.starts_with(&self.pending[self.pending.len() - n..]))
                    .unwrap_or(0);
                let send = send.min(self.pending.len() - tail);
                if self.state == State::Plain {
                    plain_keys(&mut output, &self.pending[..send]);
                    self.pending.drain(..send);
                } else {
                    output.extend(self.pending.drain(..send));
                }
                break;
            }
        }
        (output, false)
    }
}

/// What a terminal sends for `bytes` typed or pasted into it with
/// `destination`, for a test elsewhere.
#[cfg(test)]
pub(crate) async fn feed_for_test(bytes: &[u8], destination: &DropDestination) -> Vec<u8> {
    Pastes::default().feed(bytes, Some(destination)).await.0
}

/// Preserve everything except the alternate xterm encoding of shifted
/// Enter. Bracketed paste bodies never go through this translation.
fn plain_keys(output: &mut Vec<u8>, mut bytes: &[u8]) {
    use super::keyboard::{SHIFT_ENTER, XTERM_SHIFT_ENTER};
    while let Some(at) = bytes
        .windows(XTERM_SHIFT_ENTER.len())
        .position(|window| window == XTERM_SHIFT_ENTER)
    {
        output.extend_from_slice(&bytes[..at]);
        output.extend_from_slice(SHIFT_ENTER);
        bytes = &bytes[at + XTERM_SHIFT_ENTER.len()..];
    }
    output.extend_from_slice(bytes);
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Quote {
    #[default]
    Bare,
    Single,
    Double,
}

impl Quote {
    fn delimiter(self) -> &'static [u8] {
        match self {
            Self::Bare => b"",
            Self::Single => b"'",
            Self::Double => b"\"",
        }
    }

    fn encode(self, bytes: &[u8], out: &mut Vec<u8>) {
        for &byte in bytes {
            match self {
                Self::Single if byte == b'\'' => out.extend_from_slice(b"'\\''"),
                Self::Double if b"\"\\`$".contains(&byte) => {
                    out.extend_from_slice(&[b'\\', byte]);
                }
                Self::Bare
                    if byte.is_ascii()
                        && !byte.is_ascii_alphanumeric()
                        && !b"/._-".contains(&byte) =>
                {
                    out.extend_from_slice(&[b'\\', byte]);
                }
                _ => out.push(byte),
            }
        }
    }
}

#[derive(Default)]
struct Word {
    decoded: Vec<u8>,
    first: Option<(usize, Quote)>,
    after_slash: Option<(usize, Quote)>,
}

fn read_word(bytes: &[u8], at: &mut usize) -> Option<Word> {
    let mut word = Word::default();
    let mut quote = Quote::Bare;
    while let Some(&byte) = bytes.get(*at) {
        let start = *at;
        if quote == Quote::Bare && byte.is_ascii_whitespace() {
            break;
        }
        *at += 1;
        match (quote, byte) {
            (Quote::Bare, b'\'') => quote = Quote::Single,
            (Quote::Bare, b'"') => quote = Quote::Double,
            (Quote::Single, b'\'') | (Quote::Double, b'"') => quote = Quote::Bare,
            _ => {
                let mut literal = byte;
                if byte == b'\\' && quote != Quote::Single {
                    let escaped = *bytes.get(*at)?;
                    if quote == Quote::Bare || b"\"\\`$\n".contains(&escaped) {
                        *at += 1;
                        if escaped == b'\n' {
                            continue;
                        }
                        literal = escaped;
                    }
                }
                word.first.get_or_insert((start, quote));
                if literal == b'/' {
                    word.after_slash = Some((*at, quote));
                }
                word.decoded.push(literal);
            }
        }
    }
    (quote == Quote::Bare).then_some(word)
}

/// A path in a paste that names an existing file or folder on this machine.
struct Candidate {
    start: usize,
    prefix: Quote,
    end: usize,
    suffix: Quote,
    source: PathBuf,
}

/// All-or-nothing: the paths in `bytes` when the entire paste consists
/// exclusively of existing regular files and folders (e.g. items dragged
/// from Finder). Any mixed prose, shell command, flag, log line or
/// non-existent path gives `None`, and the paste passes through
/// byte-for-byte without anything copied or uploaded.
fn candidates(bytes: &[u8]) -> Option<Vec<Candidate>> {
    let mut at = 0;
    let mut candidates = Vec::new();
    while at < bytes.len() {
        if bytes[at].is_ascii_whitespace() {
            at += 1;
            continue;
        }
        if !b"/.~'\"\\".contains(&bytes[at]) {
            return None;
        }
        let word = read_word(bytes, &mut at)?;
        let (Some((start, prefix)), Some((end, suffix))) = (word.first, word.after_slash) else {
            return None;
        };
        let source = match word.decoded.as_slice() {
            // A trailing slash leaves no name to keep.
            path if path.ends_with(b"/") => return None,
            path if path.starts_with(b"/")
                || path.starts_with(b"./")
                || path.starts_with(b"../") =>
            {
                PathBuf::from(OsStr::from_bytes(path))
            }
            path if path.starts_with(b"~/") && prefix == Quote::Bare => {
                dirs::home_dir()?.join(OsStr::from_bytes(&path[2..]))
            }
            _ => return None,
        };
        if !fs::metadata(&source).is_ok_and(|meta| meta.is_file() || meta.is_dir()) {
            return None;
        }
        candidates.push(Candidate {
            start,
            prefix,
            end,
            suffix,
            source,
        });
    }
    (!candidates.is_empty()).then_some(candidates)
}

/// `bytes` with each staged candidate's directory replaced by the one it
/// was staged in, leaving its name, quotes, escaping and whitespace as
/// they were.
fn apply(bytes: &[u8], staged: Vec<(Candidate, Vec<u8>)>) -> Vec<u8> {
    let mut copied = 0;
    let mut output = Vec::new();
    for (candidate, directory) in staged {
        output.extend_from_slice(&bytes[copied..candidate.start]);
        candidate.prefix.encode(&directory, &mut output);
        output.push(b'/');
        if candidate.prefix != candidate.suffix {
            output.extend_from_slice(candidate.prefix.delimiter());
            output.extend_from_slice(candidate.suffix.delimiter());
        }
        copied = candidate.end;
    }
    output.extend_from_slice(&bytes[copied..]);
    output
}

fn rewrite(bytes: &[u8], drops: &Path) -> Vec<u8> {
    let Some(candidates) = candidates(bytes) else {
        return bytes.to_vec();
    };
    let staged = candidates
        .into_iter()
        .filter_map(|candidate| {
            let directory = copy(&candidate.source, drops).ok()?;
            fs::symlink_metadata(&directory)
                .is_ok_and(|meta| meta.is_dir())
                .then(|| (candidate, directory.into_os_string().into_vec()))
        })
        .collect();
    apply(bytes, staged)
}

/// Upload each path of a paste to `session_id` on the machine `client`
/// reaches, and rewrite it to the path it was staged at there. A paste
/// that is not all paths, or whose uploads all fail, passes as it was.
async fn rewrite_remote(
    bytes: Vec<u8>,
    client: &crate::remote::Client,
    session_id: &str,
) -> Vec<u8> {
    let scanned = {
        let bytes = bytes.clone();
        tokio::task::spawn_blocking(move || candidates(&bytes)).await
    };
    let Ok(Some(candidates)) = scanned else {
        return bytes;
    };
    let mut staged = Vec::new();
    for candidate in candidates {
        let source = candidate.source.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            crate::transfer::Prepared::from_path(&source, |_| {})
        })
        .await;
        let Ok(Ok(prepared)) = prepared else {
            continue;
        };
        let uploaded = client
            .session_drop_stream(session_id.to_owned(), prepared, true, |_, _| {})
            .await;
        match uploaded {
            Ok(path) => {
                if let Some(directory) = Path::new(&path).parent() {
                    staged.push((candidate, directory.as_os_str().as_bytes().to_vec()));
                }
            }
            Err(error) => {
                tracing::debug!(error = %format!("{error:#}"), "a pasted path did not upload");
            }
        }
    }
    apply(&bytes, staged)
}

/// Where a terminal's pasted files go.
#[derive(Clone)]
pub(crate) enum DropDestination {
    /// A directory on this machine.
    Local(PathBuf),
    /// A session on a paired machine, uploaded to.
    Remote {
        client: crate::remote::Client,
        session_id: String,
    },
}

impl DropDestination {
    async fn rewrite(&self, part: Vec<u8>) -> Vec<u8> {
        match self {
            Self::Local(drops) => {
                let drops = drops.clone();
                let original = part.clone();
                tokio::task::spawn_blocking(move || rewrite(&part, &drops))
                    .await
                    .unwrap_or(original)
            }
            Self::Remote { client, session_id } => rewrite_remote(part, client, session_id).await,
        }
    }
}

/// The same host directory for terminal pastes of a raw terminal.
pub(crate) fn drop_directory(paths: &crate::Paths, socket: &Path) -> io::Result<PathBuf> {
    let parent = socket.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let host_name = parent.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let hosts = super::hosts(paths);
    if !fs::symlink_metadata(&hosts)?.is_dir() || !fs::symlink_metadata(parent)?.is_dir() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let host = parent.canonicalize()?;
    if host != hosts.canonicalize()?.join(host_name) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(host.join("drops"))
}

/// `<home>/drops`, where each session's drops are kept.
fn sessions_root(paths: &crate::Paths) -> PathBuf {
    paths.home().join("drops")
}

/// `<home>/drops/<session_id>`: a session's own drops, made ready. They
/// outlive its host: a paused, stopped or resumed session (and a restarted
/// daemon) keeps them until the session is forgotten.
pub(crate) fn session_directory(paths: &crate::Paths, session_id: &str) -> io::Result<PathBuf> {
    if !crate::transfer::valid_session_id(session_id) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let home = fd::open(
        paths.home(),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    match fd::mkdirat(&home, "drops", PRIVATE_DIR) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    // Not a link: the drops are where they are said to be.
    fd::openat(&home, "drops", DIRECTORY, Mode::empty())?;
    Ok(sessions_root(paths).join(session_id))
}

/// Remove a forgotten session's drops: the directory itself, never what a
/// link in its place points at.
pub(crate) fn remove_session_drops(paths: &crate::Paths, session_id: &str) -> io::Result<()> {
    if !crate::transfer::valid_session_id(session_id) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let root = sessions_root(paths);
    match fs::symlink_metadata(&root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(io::ErrorKind::InvalidInput.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    let drops = root.join(session_id);
    match fs::symlink_metadata(&drops) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(&drops),
        Ok(_) => fs::remove_file(&drops),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// A file `session_id` may have read back by its person: one of its own
/// drops, one in a host's drops from before (`<home>/hosts/*/drops`), or
/// one in its workspace `workspace` that is not in this machine's Senate
/// home. A link may point only inside those; the file itself is opened
/// without following one, and must be a regular file of at most
/// [`crate::transfer::MAX_SESSION_DROP_BYTES`].
pub(crate) fn open_session_file(
    paths: &crate::Paths,
    session_id: &str,
    workspace: Option<&Path>,
    requested: &Path,
) -> io::Result<(File, String, u64)> {
    use crate::transfer::within;
    let refuse =
        |message: &str| io::Error::new(io::ErrorKind::PermissionDenied, message.to_owned());
    if !crate::transfer::valid_session_id(session_id) {
        return Err(refuse("no registered session with that ID"));
    }
    if !requested.is_absolute() {
        return Err(refuse("ask for a file by its full path"));
    }
    let canonical = requested.canonicalize()?;
    let canonical_of = |path: &Path| path.canonicalize().ok();
    let home = canonical_of(paths.home());
    let own = canonical_of(&sessions_root(paths).join(session_id));
    let in_own = own.as_deref().is_some_and(|own| within(&canonical, own));
    let in_legacy = canonical_of(&super::hosts(paths)).is_some_and(|hosts| {
        canonical.strip_prefix(&hosts).is_ok_and(|rest| {
            let mut parts = rest.components();
            parts.next().is_some()
                && parts.next() == Some(std::path::Component::Normal(OsStr::new("drops")))
                && parts.next().is_some()
        })
    });
    let in_workspace = workspace
        .and_then(canonical_of)
        .is_some_and(|workspace| within(&canonical, &workspace))
        && !home.as_deref().is_some_and(|home| within(&canonical, home));
    if !(in_own || in_legacy || in_workspace) {
        return Err(refuse(
            "only the session's own drops and workspace files can be read",
        ));
    }
    let file = File::from(fd::open(
        &canonical,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(refuse("only a regular file can be read"));
    }
    if meta.len() > crate::transfer::MAX_SESSION_DROP_BYTES {
        return Err(refuse("files larger than 100 MiB cannot be read"));
    }
    let name = canonical
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("file")
        .to_owned();
    Ok((file, name, meta.len()))
}

fn copy(source: &Path, drops: &Path) -> io::Result<PathBuf> {
    let name = source.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    if fs::symlink_metadata(source).is_ok_and(|meta| meta.is_dir())
        || fs::metadata(source).is_ok_and(|meta| meta.is_dir())
    {
        let tree = crate::transfer::SourceTree::scan(source)?;
        return store_drop(drops, name, Incoming::Tree(&tree));
    }
    // Nonblocking open avoids waiting if a pasted path is a named pipe.
    let mut input = File::from(fd::open(
        source,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if !input.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    store(drops, name, &mut input)
}

// Every writer shares the same budget and the same cross-process lock. The
// count limit also bounds the directory walk for zero-byte drops.
const DROP_BYTES: u64 = 500 * 1024 * 1024;
const DROP_FILES: usize = 256;
/// The most entries a walk of one stored drop looks at for its size.
const SIZE_WALK: usize = 65_536;
/// A drop being written: not yet one of the drops, and not counted.
const STAGING: &str = ".incoming-";
/// A staging directory left this long is from a writer that died.
const STALE_STAGING: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a writer waits for another one's eviction.
const LOCK_WAIT: Duration = Duration::from_secs(10);
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const PRIVATE_DIR: Mode = Mode::RUSR.union(Mode::WUSR).union(Mode::XUSR);
const PRIVATE_FILE: Mode = Mode::RUSR.union(Mode::WUSR);
const NEW_FILE: OFlags = OFlags::WRONLY
    .union(OFlags::CREATE)
    .union(OFlags::EXCL)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

struct AttachmentLock(OwnedFd);

impl AttachmentLock {
    /// Lock `root`'s drops, waiting up to `wait` for another writer.
    fn acquire(root: &impl AsFd, wait: Duration) -> io::Result<Self> {
        let lock = fd::openat(
            root,
            ".lock",
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            PRIVATE_FILE,
        )?;
        if !FileType::from_raw_mode(fd::fstat(&lock)?.st_mode).is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let deadline = std::time::Instant::now() + wait;
        loop {
            match fd::flock(&lock, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => return Ok(Self(lock)),
                Err(rustix::io::Errno::WOULDBLOCK) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(rustix::io::Errno::WOULDBLOCK) => {
                    return Err(io::Error::other(
                        "another attachment is being saved; try again",
                    ));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl Drop for AttachmentLock {
    fn drop(&mut self) {
        // A concurrent process spawn can briefly inherit the file description
        // before CLOEXEC closes it. Closing our fd alone would keep it locked.
        let _ = rustix::io::retry_on_intr(|| fd::flock(&self.0, FlockOperation::Unlock));
    }
}

struct StoredDrop {
    name: CString,
    size: u64,
    modified: SystemTime,
}

/// The names in `directory` but `.` and `..`, read whole before any is
/// changed.
fn names(directory: &impl AsFd) -> io::Result<Vec<CString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if !matches!(name.to_bytes(), b"." | b"..") {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// The bytes of the regular files under `directory`, looking at no more
/// than `budget` entries and never following a link.
fn tree_size(directory: &impl AsFd, budget: &mut usize, depth: usize) -> io::Result<u64> {
    let mut size = 0u64;
    for name in names(directory)? {
        if *budget == 0 {
            break;
        }
        *budget -= 1;
        let stat = fd::statat(directory, &name, AtFlags::SYMLINK_NOFOLLOW)?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => size = size.saturating_add(stat.st_size as u64),
            FileType::Directory if depth < 2 * crate::transfer::MAX_DROP_DEPTH => {
                let child = fd::openat(directory, &name, DIRECTORY, Mode::empty())?;
                size = size.saturating_add(tree_size(&child, budget, depth + 1)?);
            }
            _ => {}
        }
    }
    Ok(size)
}

/// Remove `name` in `parent` and everything under it, never following a
/// link.
fn remove_tree_at(parent: &impl AsFd, name: &CStr, depth: usize) -> io::Result<()> {
    let stat = fd::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Ok(fd::unlinkat(parent, name, AtFlags::empty())?);
    }
    if depth > 4 * crate::transfer::MAX_DROP_DEPTH {
        return Err(io::Error::other("a drop is nested too deeply to remove"));
    }
    let directory = fd::openat(parent, name, DIRECTORY, Mode::empty())?;
    for child in names(&directory)? {
        remove_tree_at(&directory, &child, depth + 1)?;
    }
    Ok(fd::unlinkat(parent, name, AtFlags::REMOVEDIR)?)
}

fn stored_drops(directory: &impl AsFd) -> io::Result<Vec<StoredDrop>> {
    let mut drops = Vec::new();
    for name in names(directory)? {
        // `.lock`, and drops still being written.
        if name.to_bytes().starts_with(b".") {
            continue;
        }
        let stat = fd::statat(directory, &name, AtFlags::SYMLINK_NOFOLLOW)?;
        let modified = SystemTime::UNIX_EPOCH
            + Duration::new(stat.st_mtime.max(0) as u64, stat.st_mtime_nsec as u32);
        let size = if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            let drop = fd::openat(directory, &name, DIRECTORY, Mode::empty())?;
            tree_size(&drop, &mut SIZE_WALK.clone(), 0)?
        } else {
            0
        };
        drops.push(StoredDrop {
            name,
            size,
            modified,
        });
    }
    Ok(drops)
}

fn evict(root: &impl AsFd, mut drops: Vec<StoredDrop>, incoming: u64) -> io::Result<()> {
    let mut size = drops
        .iter()
        .fold(incoming, |size, drop| size.saturating_add(drop.size));
    let mut count = drops.len() + 1;
    if size <= DROP_BYTES && count <= DROP_FILES {
        return Ok(());
    }
    drops.sort_unstable_by(|left, right| {
        (&left.modified, &left.name).cmp(&(&right.modified, &right.name))
    });
    for drop in drops {
        remove_tree_at(root, &drop.name, 0)?;
        size = size.saturating_sub(drop.size);
        count -= 1;
        if size <= DROP_BYTES && count <= DROP_FILES {
            break;
        }
    }
    Ok(())
}

/// Remove what a writer that died left being written.
fn sweep_staging(root: &impl AsFd) {
    let Ok(names) = names(root) else { return };
    let now = SystemTime::now();
    for name in names {
        if !name.to_bytes().starts_with(STAGING.as_bytes()) {
            continue;
        }
        let Ok(stat) = fd::statat(root, &name, AtFlags::SYMLINK_NOFOLLOW) else {
            continue;
        };
        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(stat.st_mtime.max(0) as u64);
        if now
            .duration_since(modified)
            .is_ok_and(|age| age > STALE_STAGING)
        {
            let _ = remove_tree_at(root, &name, 0);
        }
    }
}

/// What a drop is made from.
pub(crate) enum Incoming<'a> {
    /// One file's bytes.
    File(&'a mut dyn Read),
    /// A tar of a folder, already unpacked from its gzip.
    Archive(&'a mut dyn Read),
    /// A folder on this machine.
    Tree(&'a crate::transfer::SourceTree),
}

/// A folder being written from untrusted entries: every directory and file
/// is made under it without following a link, within a drop's limits.
struct TreeWriter {
    root: OwnedFd,
    entries: usize,
    bytes: u64,
}

impl TreeWriter {
    fn counted(&mut self) -> io::Result<()> {
        self.entries += 1;
        if self.entries > crate::transfer::MAX_DROP_ENTRIES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "folders are limited to 4,096 files",
            ));
        }
        Ok(())
    }

    /// The directory `components` name, made (0700) as needed.
    fn directory_at(&self, components: &[&[u8]]) -> io::Result<OwnedFd> {
        let mut directory = fd::openat(&self.root, ".", DIRECTORY, Mode::empty())?;
        for component in components {
            let component = OsStr::from_bytes(component);
            match fd::mkdirat(&directory, component, PRIVATE_DIR) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
            directory = fd::openat(&directory, component, DIRECTORY, Mode::empty())?;
        }
        Ok(directory)
    }

    fn directory(&mut self, components: &[&[u8]]) -> io::Result<()> {
        self.counted()?;
        self.directory_at(components).map(drop)
    }

    fn file(&mut self, components: &[&[u8]], input: &mut dyn Read) -> io::Result<()> {
        self.counted()?;
        let (name, parents) = components.split_last().ok_or(io::ErrorKind::InvalidInput)?;
        let parent = self.directory_at(parents)?;
        let mut output = File::from(fd::openat(
            &parent,
            OsStr::from_bytes(name),
            NEW_FILE,
            PRIVATE_FILE,
        )?);
        let left = crate::transfer::MAX_SESSION_DROP_BYTES - self.bytes;
        self.bytes += io::copy(&mut input.take(left + 1), &mut output)?;
        if self.bytes > crate::transfer::MAX_SESSION_DROP_BYTES {
            return Err(too_large());
        }
        Ok(())
    }

    /// Unpack a tar's regular files and folders; anything else (a link, a
    /// device, a pipe), and any path that is not a safe relative one, fails
    /// the whole archive.
    fn unpack(&mut self, input: &mut dyn Read) -> io::Result<()> {
        let mut archive = tar::Archive::new(input);
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = entry.path_bytes().into_owned();
            let components = crate::transfer::safe_relative(&path).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the folder has a path that leaves it",
                )
            })?;
            match entry.header().entry_type() {
                tar::EntryType::Regular => self.file(&components, &mut entry)?,
                tar::EntryType::Directory => self.directory(&components)?,
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "a dropped folder may hold only files and folders",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Copy a folder on this machine, its links left out.
    fn copy(&mut self, tree: &crate::transfer::SourceTree) -> io::Result<()> {
        for (path, is_dir, size) in &tree.entries {
            let bytes = path.as_os_str().as_bytes();
            let components =
                crate::transfer::safe_relative(bytes).ok_or(io::ErrorKind::InvalidInput)?;
            if *is_dir {
                self.directory(&components)?;
                continue;
            }
            let input = File::from(fd::open(
                tree.root.join(path),
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )?);
            if !input.metadata()?.is_file() {
                continue;
            }
            self.file(&components, &mut input.take(*size))?;
        }
        Ok(())
    }
}

fn too_large() -> io::Error {
    io::Error::other("attachments are limited to 100 MiB")
}

/// Open `drops`, made (0700) in its existing parent: neither it nor its
/// parent may be a link.
fn open_drops(drops: &Path) -> io::Result<OwnedFd> {
    let parent = drops.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let basename = drops.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let grandparent = fd::open(
        parent.parent().ok_or(io::ErrorKind::InvalidInput)?,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let parent = fd::openat(
        &grandparent,
        parent.file_name().ok_or(io::ErrorKind::InvalidInput)?,
        DIRECTORY,
        Mode::empty(),
    )?;
    match fd::mkdirat(&parent, basename, PRIVATE_DIR) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    Ok(fd::openat(&parent, basename, DIRECTORY, Mode::empty())?)
}

/// Store one file in a fresh 0700 directory under a drops directory.
pub(crate) fn store(drops: &Path, name: &OsStr, input: &mut impl Read) -> io::Result<PathBuf> {
    store_drop(drops, name, Incoming::File(input))
}

/// Store a drop in a fresh 0700 directory under `drops`: a file as
/// `<id>/<name>` (0600), a folder as `<id>/<name>/`. Every component under
/// `drops`' parent is opened without following a link. The drop is written
/// aside (`.incoming-…`, not counted), then, under the drops' lock, the
/// oldest drops are evicted to keep the budget and it takes its place:
/// writers do not wait on each other's transfers.
pub(crate) fn store_drop(
    drops: &Path,
    name: &OsStr,
    incoming: Incoming<'_>,
) -> io::Result<PathBuf> {
    let valid = name.to_str().is_some_and(crate::transfer::valid_name);
    if Path::new(name).file_name() != Some(name) || !valid {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let root = open_drops(drops)?;
    let id = EventId::new().to_string();
    let staging = format!("{STAGING}{id}");
    fd::mkdirat(&root, staging.as_str(), PRIVATE_DIR)?;
    let result = (|| {
        let directory = fd::openat(&root, staging.as_str(), DIRECTORY, Mode::empty())?;
        let size = match incoming {
            Incoming::File(input) => {
                let mut output = File::from(fd::openat(&directory, name, NEW_FILE, PRIVATE_FILE)?);
                let limit = crate::transfer::MAX_SESSION_DROP_BYTES;
                let size = io::copy(&mut input.take(limit + 1), &mut output)?;
                if size > limit {
                    return Err(too_large());
                }
                size
            }
            Incoming::Archive(input) => {
                fd::mkdirat(&directory, name, PRIVATE_DIR)?;
                let mut tree = TreeWriter {
                    root: fd::openat(&directory, name, DIRECTORY, Mode::empty())?,
                    entries: 0,
                    bytes: 0,
                };
                tree.unpack(input)?;
                tree.bytes
            }
            Incoming::Tree(source) => {
                fd::mkdirat(&directory, name, PRIVATE_DIR)?;
                let mut tree = TreeWriter {
                    root: fd::openat(&directory, name, DIRECTORY, Mode::empty())?,
                    entries: 0,
                    bytes: 0,
                };
                tree.copy(source)?;
                tree.bytes
            }
        };
        let _lock = AttachmentLock::acquire(&root, LOCK_WAIT)?;
        sweep_staging(&root);
        evict(&root, stored_drops(&root)?, size)?;
        fd::renameat(&root, staging.as_str(), &root, id.as_str())?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = remove_tree_at(&root, &CString::new(staging).unwrap_or_default(), 0);
        return Err(error);
    }
    Ok(drops.join(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn navigation_keys_are_forwarded_whole_at_every_read_boundary() {
        let mut keys = Vec::new();
        for direction in ['A', 'B', 'C', 'D', 'H', 'F'] {
            keys.push(format!("\x1b[{direction}"));
            keys.push(format!("\x1bO{direction}"));
            for modifier in [1, 2, 3, 5] {
                keys.push(format!("\x1b[1;{modifier}{direction}"));
                keys.push(format!("\x1b[1;{modifier}:2{direction}"));
            }
        }
        for key in [5, 6] {
            keys.push(format!("\x1b[{key}~"));
            for modifier in [1, 2, 3, 5] {
                keys.push(format!("\x1b[{key};{modifier}~"));
                keys.push(format!("\x1b[{key};{modifier}:3~"));
            }
        }
        for code in [57348, 57349, 57350, 57351, 57352, 57353, 57354, 57355] {
            keys.push(format!("\x1b[{code};5:2u"));
        }
        for key in keys {
            let key = key.as_bytes();
            for split in 1..key.len() {
                let mut pastes = Pastes::default();
                assert_eq!(pastes.feed(&key[..split], None).await, (vec![], false));
                assert_eq!(pastes.waiting_for_key(), split <= 2);
                assert_eq!(
                    pastes.feed(&key[split..], None).await,
                    (key.to_vec(), false)
                );
            }
        }
    }

    #[tokio::test]
    async fn modified_enter_survives_split_reads_and_only_keys_are_translated() {
        use super::super::keyboard::{SHIFT_ENTER, XTERM_SHIFT_ENTER};
        for input in [SHIFT_ENTER, b"\x1b[13;2:1u", XTERM_SHIFT_ENTER] {
            let expected = if input == XTERM_SHIFT_ENTER {
                SHIFT_ENTER
            } else {
                input
            };
            for split in 1..input.len() {
                let mut paste = Pastes::default();
                assert_eq!(paste.feed(&input[..split], None).await, (Vec::new(), false));
                if split > 2 {
                    assert!(!paste.waiting_for_key());
                }
                assert_eq!(
                    paste.feed(&input[split..], None).await,
                    (expected.to_vec(), false)
                );
            }
        }
        let framed = [START, XTERM_SHIFT_ENTER, END].concat();
        assert_eq!(Pastes::default().feed(&framed, None).await, (framed, false));
    }

    #[tokio::test]
    async fn paste_frames_can_split_without_changing_text_or_keys() {
        let root = tempfile::tempdir().unwrap();
        let drops = root.path().join("drops");
        let destination = DropDestination::Local(drops.clone());
        let mut pastes = Pastes::default();
        let (output, detach) = pastes.feed(b"hi\x1b[20", Some(&destination)).await;
        assert_eq!(output, b"hi");
        assert!(!detach);
        let (output, detach) = pastes
            .feed(b"0~plain\x1d text\x1b[201", Some(&destination))
            .await;
        assert_eq!(output, START);
        assert!(!detach);
        let (output, detach) = pastes.feed(b"~bye\x1d", Some(&destination)).await;
        assert_eq!(output, b"plain\x1d text\x1b[201~bye");
        assert!(detach);
        assert!(!drops.exists());
    }

    #[test]
    fn the_shared_store_rejects_links_and_evicts_the_oldest_drop() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let drops = root.path().join("drops");
        let name = OsStr::new("image.png");
        std::os::unix::fs::symlink(outside.path(), &drops).unwrap();
        assert!(store(&drops, name, &mut &b"data"[..]).is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        fs::remove_file(&drops).unwrap();

        let oldest = store(&drops, name, &mut &b"old"[..]).unwrap();
        let recent = store(&drops, name, &mut &b"recent"[..]).unwrap();
        File::open(&oldest)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        File::options()
            .write(true)
            .open(oldest.join(name))
            .unwrap()
            .set_len(DROP_BYTES - 6)
            .unwrap();
        let new = store(&drops, name, &mut &b"more"[..]).unwrap();
        assert!(!oldest.exists());
        assert_eq!(fs::read(recent.join(name)).unwrap(), b"recent");
        assert_eq!(fs::read(new.join(name)).unwrap(), b"more");
    }

    #[test]
    fn the_attachment_lock_unlocks_even_if_a_spawn_inherited_its_description() {
        let directory = tempfile::tempdir().unwrap();
        let root = File::open(directory.path()).unwrap();
        let lock = AttachmentLock::acquire(&root, Duration::ZERO).unwrap();
        // A dup models the second reference a fork holds before exec.
        let inherited = rustix::io::dup(&lock.0).unwrap();
        assert!(AttachmentLock::acquire(&root, Duration::ZERO).is_err());
        drop(lock);
        assert!(AttachmentLock::acquire(&root, Duration::ZERO).is_ok());
        drop(inherited);
    }

    #[test]
    fn concurrent_writers_do_not_wait_on_each_other_or_exceed_the_budget() {
        use std::sync::mpsc::{Receiver, Sender, channel};

        struct Gate {
            signals: Option<(Sender<()>, Receiver<()>)>,
            bytes: &'static [u8],
        }

        impl Read for Gate {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                if let Some((started, resume)) = self.signals.take() {
                    started.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                self.bytes.read(buffer)
            }
        }

        let filename = OsStr::new("drop.txt");
        for byte_limit in [true, false] {
            let fixture = tempfile::tempdir().unwrap();
            let drops = fixture.path().join("drops");
            let initial = store(&drops, filename, &mut &b""[..]).unwrap();
            File::open(&initial)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH)
                .unwrap();
            if byte_limit {
                // A sparse file leaves room for exactly one four-byte drop.
                File::options()
                    .write(true)
                    .open(initial.join(filename))
                    .unwrap()
                    .set_len(DROP_BYTES - 4)
                    .unwrap();
            } else {
                // Leave one free slot. Empty attachments still count.
                for index in 1..(DROP_FILES - 1) {
                    let path = drops.join(format!("fixture-{index}"));
                    fs::create_dir(&path).unwrap();
                    File::create(path.join(filename)).unwrap();
                }
            }

            std::thread::scope(|scope| {
                let (started, wait) = channel();
                let (resume, paused) = channel();
                let writer = scope.spawn(|| {
                    store(
                        &drops,
                        filename,
                        &mut Gate {
                            signals: Some((started, paused)),
                            bytes: b"data",
                        },
                    )
                });

                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                // A second writer is not held up by the first one's bytes,
                // and the one in progress is not counted yet.
                let competing = store(&drops, filename, &mut &b"more"[..]).unwrap();
                assert!(initial.exists());
                resume.send(()).unwrap();
                let saved = writer.join().unwrap().unwrap();
                assert!(!initial.exists());
                assert_eq!(fs::read(saved.join(filename)).unwrap(), b"data");
                assert_eq!(fs::read(competing.join(filename)).unwrap(), b"more");
                let stored = stored_drops(&File::open(&drops).unwrap()).unwrap();
                assert_eq!(stored.len(), if byte_limit { 2 } else { DROP_FILES });
                assert_eq!(stored.iter().map(|drop| drop.size).sum::<u64>(), 8);
                assert!(
                    fs::read_dir(&drops)
                        .unwrap()
                        .flatten()
                        .all(|entry| !entry.file_name().to_string_lossy().starts_with(STAGING))
                );
            });
        }
    }

    /// A tar.gz of `entries`: (path, kind, data). Kinds: `f` a file, `d` a
    /// folder, `l` a symbolic link to `data`, `h` a hard link to `data`.
    fn archive(entries: &[(&str, char, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, kind, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o644);
            match kind {
                'd' => {
                    header.set_entry_type(tar::EntryType::Directory);
                    header.set_size(0);
                }
                'l' | 'h' => {
                    header.set_entry_type(if *kind == 'l' {
                        tar::EntryType::Symlink
                    } else {
                        tar::EntryType::Link
                    });
                    header.set_size(0);
                    header
                        .set_link_name(std::str::from_utf8(data).unwrap())
                        .unwrap();
                }
                _ => {
                    header.set_entry_type(tar::EntryType::Regular);
                    header.set_size(data.len() as u64);
                }
            }
            // Raw names: `set_path` itself refuses `..`, a hostile packer
            // does not.
            let name = &mut header.as_old_mut().name;
            name[..path.len()].copy_from_slice(path.as_bytes());
            header.set_cksum();
            builder.append(&header, *data).unwrap();
        }
        builder.into_inner().unwrap()
    }

    fn unpack(drops: &Path, tar: &[u8]) -> io::Result<PathBuf> {
        store_drop(
            drops,
            OsStr::new("Run.xcresult"),
            Incoming::Archive(&mut &tar[..]),
        )
    }

    fn leftovers(drops: &Path) -> Vec<String> {
        fs::read_dir(drops)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .filter(|name| name != ".lock")
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn a_dropped_folder_unpacks_into_a_real_private_tree() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let drops = root.path().join("drops");
        let tar = archive(&[
            ("Data/", 'd', b""),
            ("Data/blob", 'f', b"blob bytes"),
            ("Info.plist", 'f', b"plist"),
            // A file whose folder has no entry of its own.
            ("deep/er/note.txt", 'f', b"note"),
        ]);
        let drop = unpack(&drops, &tar).unwrap();
        let tree = drop.join("Run.xcresult");
        assert_eq!(fs::read(tree.join("Data/blob")).unwrap(), b"blob bytes");
        assert_eq!(fs::read(tree.join("Info.plist")).unwrap(), b"plist");
        assert_eq!(fs::read(tree.join("deep/er/note.txt")).unwrap(), b"note");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&tree.join("Data")), 0o700);
        assert_eq!(mode(&tree.join("Info.plist")), 0o600);
        // Its size counts toward the budget.
        let stored = stored_drops(&File::open(&drops).unwrap()).unwrap();
        assert_eq!(stored.iter().map(|drop| drop.size).sum::<u64>(), 19);
    }

    #[test]
    fn hostile_archives_fail_whole_and_leave_nothing_behind() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let drops = root.path().join("drops");
        let target = outside.path().join("target");
        let target = target.to_str().unwrap();
        let deep = format!("{}/x", vec!["d"; crate::transfer::MAX_DROP_DEPTH].join("/"));
        for entries in [
            vec![("ok", 'f', &b"fine"[..]), ("../escape", 'f', b"out")],
            vec![("a/../../escape", 'f', &b"out"[..])],
            vec![("/etc/evil", 'f', &b"out"[..])],
            vec![("link", 'l', target.as_bytes())],
            vec![("ok", 'f', &b"x"[..]), ("hard", 'h', b"ok")],
            vec![("a\\b", 'f', &b"x"[..])],
            vec![(deep.as_str(), 'f', &b"x"[..])],
            // The same path twice cannot overwrite what came first.
            vec![("twice", 'f', &b"one"[..]), ("twice", 'f', b"two")],
        ] {
            let error = unpack(&drops, &archive(&entries)).unwrap_err();
            assert!(!error.to_string().is_empty());
            assert!(
                leftovers(&drops).is_empty(),
                "{entries:?}: {:?}",
                leftovers(&drops)
            );
        }
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);

        // A link planted in a folder being written is not followed.
        let tree = fs::create_dir_all(root.path().join("x")).map(|()| root.path().join("x"));
        let mut writer = TreeWriter {
            root: fd::open(tree.unwrap(), DIRECTORY, Mode::empty()).unwrap(),
            entries: 0,
            bytes: 0,
        };
        std::os::unix::fs::symlink(outside.path(), root.path().join("x/sub")).unwrap();
        assert!(writer.file(&[b"sub", b"f"], &mut &b"x"[..]).is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn too_many_entries_or_bytes_fail_a_folder() {
        let root = tempfile::tempdir().unwrap();
        let drops = root.path().join("drops");
        let names: Vec<String> = (0..=crate::transfer::MAX_DROP_ENTRIES)
            .map(|n| format!("f{n}"))
            .collect();
        let many: Vec<_> = names
            .iter()
            .map(|name| (name.as_str(), 'f', &b""[..]))
            .collect();
        let error = unpack(&drops, &archive(&many)).unwrap_err();
        assert!(error.to_string().contains("4,096"), "{error}");

        // A decompression bomb: a little gzip that unpacks past the limit.
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(crate::transfer::MAX_SESSION_DROP_BYTES + 1);
        header.set_path("bomb").unwrap();
        header.set_cksum();
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        io::Write::write_all(&mut gzip, header.as_bytes()).unwrap();
        io::copy(
            &mut io::repeat(0).take(crate::transfer::MAX_SESSION_DROP_BYTES + 1024),
            &mut gzip,
        )
        .unwrap();
        let bomb = gzip.finish().unwrap();
        assert!(bomb.len() < 1024 * 1024);
        let mut plain =
            flate2::read::GzDecoder::new(&bomb[..]).take(crate::transfer::MAX_TAR_STREAM);
        let error =
            store_drop(&drops, OsStr::new("bomb"), Incoming::Archive(&mut plain)).unwrap_err();
        assert!(error.to_string().contains("100 MiB"), "{error}");
        assert!(leftovers(&drops).is_empty());
    }

    #[test]
    fn a_folder_drop_is_evicted_whole_by_its_total_size() {
        let root = tempfile::tempdir().unwrap();
        let drops = root.path().join("drops");
        let old = unpack(&drops, &archive(&[("a/b", 'f', b"x")])).unwrap();
        File::options()
            .write(true)
            .open(old.join("Run.xcresult/a/b"))
            .unwrap()
            .set_len(DROP_BYTES - 2)
            .unwrap();
        File::open(&old)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        let new = store(&drops, OsStr::new("n.txt"), &mut &b"abc"[..]).unwrap();
        assert!(!old.exists());
        assert!(new.join("n.txt").exists());
    }

    #[test]
    fn session_drops_outlive_hosts_and_go_with_the_session() {
        let root = tempfile::tempdir().unwrap();
        let paths = crate::Paths::new(root.path());
        assert!(session_directory(&paths, "../escape").is_err());
        assert!(session_directory(&paths, "a/b").is_err());
        let drops = session_directory(&paths, "session-1").unwrap();
        assert_eq!(drops, root.path().join("drops/session-1"));
        let saved = store(&drops, OsStr::new("a.png"), &mut &b"png"[..]).unwrap();
        assert!(saved.starts_with(root.path().join("drops/session-1")));
        // Nothing of a host's: its removal leaves them.
        assert!(!root.path().join("hosts").exists());
        remove_session_drops(&paths, "session-1").unwrap();
        assert!(!root.path().join("drops/session-1").exists());
        remove_session_drops(&paths, "session-1").unwrap();

        // A link in a session's place is removed, not what it points at.
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("keep"), b"keep").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("drops/session-2")).unwrap();
        assert!(
            store(
                &root.path().join("drops/session-2"),
                OsStr::new("a"),
                &mut &b""[..]
            )
            .is_err()
        );
        remove_session_drops(&paths, "session-2").unwrap();
        assert!(outside.path().join("keep").exists());
        assert!(!root.path().join("drops/session-2").exists());
    }

    #[test]
    fn a_session_reads_only_its_drops_and_its_workspace() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        fs::create_dir(&home).unwrap();
        let paths = crate::Paths::new(&home);
        fs::write(home.join("senate.toml"), b"token = \"secret\"").unwrap();
        let workspace = root.path().join("work");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("main.rs"), b"fn main() {}").unwrap();
        fs::create_dir(workspace.join("src")).unwrap();
        let outside = root.path().join("outside.txt");
        fs::write(&outside, b"not yours").unwrap();
        std::os::unix::fs::symlink(&outside, workspace.join("escape")).unwrap();
        std::os::unix::fs::symlink(workspace.join("main.rs"), workspace.join("inside")).unwrap();
        std::os::unix::fs::symlink(home.join("senate.toml"), workspace.join("config")).unwrap();

        let mine = session_directory(&paths, "s1").unwrap();
        let drop = store(&mine, OsStr::new("a.txt"), &mut &b"dropped"[..]).unwrap();
        let theirs = session_directory(&paths, "s2").unwrap();
        let other = store(&theirs, OsStr::new("b.txt"), &mut &b"theirs"[..]).unwrap();
        let legacy = home.join("hosts/h1/drops/d1");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("old.png"), b"old").unwrap();

        let read = |path: &Path| {
            open_session_file(&paths, "s1", Some(&workspace), path).map(|(mut file, name, size)| {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).unwrap();
                (bytes, name, size)
            })
        };
        assert_eq!(read(&drop.join("a.txt")).unwrap().0, b"dropped");
        assert_eq!(read(&workspace.join("main.rs")).unwrap().1, "main.rs");
        assert_eq!(read(&workspace.join("inside")).unwrap().0, b"fn main() {}");
        assert_eq!(read(&legacy.join("old.png")).unwrap().0, b"old");
        for refused in [
            other.join("b.txt"),
            outside.clone(),
            workspace.join("escape"),
            workspace.join("config"),
            home.join("senate.toml"),
            workspace.join("src"),
            PathBuf::from("work/main.rs"),
            PathBuf::from("/dev/null"),
        ] {
            assert!(read(&refused).is_err(), "{}", refused.display());
        }
        // A workspace that holds the Senate home does not open it.
        assert!(
            open_session_file(&paths, "s1", Some(root.path()), &home.join("senate.toml")).is_err()
        );
        assert!(
            open_session_file(
                &paths,
                "../s1",
                Some(&workspace),
                &workspace.join("main.rs")
            )
            .is_err()
        );
    }

    #[test]
    fn a_pasted_folder_is_staged_as_a_real_folder_without_its_links() {
        let root = tempfile::tempdir().unwrap();
        let drops = root.path().join("drops");
        let folder = root.path().join("My Results.xcresult");
        fs::create_dir_all(folder.join("Data")).unwrap();
        fs::write(folder.join("Data/blob"), b"blob").unwrap();
        std::os::unix::fs::symlink("/etc/passwd", folder.join("passwd")).unwrap();
        let paste = format!("'{}' ", folder.display());
        let output = rewrite(paste.as_bytes(), &drops);
        let output = std::str::from_utf8(&output).unwrap();
        assert!(output.ends_with("/My Results.xcresult' "), "{output}");
        let staged = PathBuf::from(output.trim_end().trim_matches('\''));
        assert!(staged.starts_with(&drops) && staged.is_dir());
        assert_eq!(fs::read(staged.join("Data/blob")).unwrap(), b"blob");
        assert!(fs::symlink_metadata(staged.join("passwd")).is_err());
    }

    #[test]
    fn filenames_and_shell_quoting_survive_copying_multiple_paths() {
        let root = tempfile::tempdir().unwrap();
        let drops = root.path().join("drops with spaces");
        let first = root.path().join("first image.png");
        let second = root.path().join("second image.png");
        fs::write(&first, b"first bytes").unwrap();
        fs::write(&second, b"second bytes").unwrap();
        let paste = format!(
            "'{}'\t{}/second\\ image.png\n",
            first.display(),
            root.path().display()
        );
        let output = rewrite(paste.as_bytes(), &drops);
        let output = std::str::from_utf8(&output).unwrap();
        let (first_out, rest) = output.split_once('\t').unwrap();
        let second_out = rest.strip_suffix('\n').unwrap();
        assert!(first_out.ends_with("/first image.png'"), "{first_out}");
        assert!(second_out.ends_with("/second\\ image.png"), "{second_out}");
        let first_path = first_out
            .strip_prefix('\'')
            .unwrap()
            .strip_suffix('\'')
            .unwrap();
        assert_eq!(fs::read(first_path).unwrap(), b"first bytes");
        assert_eq!(
            fs::read(second_out.replace("\\ ", " ")).unwrap(),
            b"second bytes"
        );
    }

    #[test]
    fn mixed_commands_prose_and_nonexistent_paths_are_not_rewritten_or_copied() {
        let root = tempfile::tempdir().unwrap();
        let drops = root.path().join("drops");
        let first = root.path().join("webway");
        let second = root.path().join("webway-link");
        fs::write(&first, b"binary").unwrap();
        fs::write(&second, b"binary2").unwrap();

        for paste in [
            format!(
                "sudo install -m 0755 {} {}",
                first.display(),
                second.display()
            ),
            format!("sudo ln -sf {} {}", first.display(), second.display()),
            format!("don't edit '{}'", first.display()),
            format!("'{}' /no-such-senate-test/file", first.display()),
            format!("{} /dev/null", first.display()),
            format!("{}/", root.path().display()),
        ] {
            let output = rewrite(paste.as_bytes(), &drops);
            assert_eq!(output, paste.as_bytes(), "must stay verbatim: {paste}");
            assert!(!drops.exists(), "must not stage drops for: {paste}");
        }
    }
}
