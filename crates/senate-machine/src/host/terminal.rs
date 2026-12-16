//! The person attaches through their controlling terminal. Reads and writes
//! are cancellable so detaching never strands a blocking stdin reader.

#[cfg(unix)]
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::io::{IsTerminal as _, Read as _, Write as _};
#[cfg(unix)]
use std::os::fd::{AsRawFd, RawFd};
use std::path::Path;
use std::time::Duration;

use crate::local::Stream as LocalStream;
use anyhow::{Context, ensure};
#[cfg(unix)]
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
#[cfg(unix)]
use rustix::termios::{OptionalActions, Termios, tcgetattr, tcgetwinsize, tcsetattr};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
#[cfg(unix)]
use tokio::io::{Interest, unix::AsyncFd};
#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};

use self::bracketed::Pastes;
use super::diagnostics::{AttemptId, Failure, Trace, category};
use super::emulation::{Colors, Scheme};
use super::keyboard;
use super::{
    ATTACHED, ATTACHED_NATIVE, ATTACHED_PLAIN, ATTACHED_SHARED, BUSY, COLORS, FOCUS, IO_CHUNK,
    KEYS, RESIZE, TAKEN_OVER, TAKEOVER,
};
use crate::paths::Paths;
use serde_json::{Value, json};

#[cfg(any(windows, test))]
mod win_console;

// Ctrl-] in the legacy and Kitty keyboard encodings. Kitty can also
// include the event type when the terminal reports key presses separately.
const DETACH: &[&[u8]] = &[b"\x1d", b"\x1b[93;5u", b"\x1b[93;5:1u"];
/// Where Ctrl-] stands in `bytes` as a non-Latin layout reports it
/// ([`super::keyboard::base_layout_key`]): `CSI 1098::93;5u`, say.
fn layout_detach(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(2)
        .enumerate()
        .filter(|(_, w)| *w == b"\x1b[")
        .find_map(|(at, _)| {
            let end = bytes[at + 2..]
                .iter()
                .position(|b| (0x40..=0x7e).contains(b))?;
            let key = super::keyboard::base_layout_key(&bytes[at..at + end + 3])?;
            DETACH.contains(&key.as_slice()).then_some(at)
        })
}

pub(super) const RESET_DISPLAY: &[u8] =
    b"\x1b[0m\x1b[?2004l\x1b[?1004l\x1b[?2031l\x1b[?1000;1001;1002;1003;1005;1006;1015;1016l\x1b[?25h\x1b[?1049l";

// Leave the shell at the bottom of the primary screen. Exit the TUI's
// alternate screen first, then reset cursor, margins and input modes there.
// End a synchronized update even when a dropped socket cut it in half.
const RESET_NATIVE_DISPLAY: &[u8] = b"\x1b[?2026l\x1b[=0u\x1b[?1049;1047;47l\x1b[?6;1l\x1b[r\x1b>\x1b[?7h\x1b[0 q\x1b[0m\x1b[?2004;1004;2031;9;1000;1001;1002;1003;1005;1006;1015;1016l\x1b[?25h\x1b[9999;1H\r\n";

fn attach_separator(label: &str, width: u16) -> String {
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S %:z");
    let suffix = format!(" · {time} ──");
    let width = usize::from(width);
    let label_width = width.saturating_sub(3 + textwrap::core::display_width(&suffix));
    let label = super::picker::clip(label, label_width);
    let separator = super::picker::clip(&format!("── {label}{suffix}"), width);
    format!("\r\n\x1b[2m{separator}\x1b[0m\r\n")
}

pub(super) fn split_input(bytes: &[u8]) -> (usize, bool) {
    if let Some(detach) = DETACH
        .iter()
        .filter_map(|key| bytes.windows(key.len()).position(|w| w == *key))
        .chain(layout_detach(bytes))
        .min()
    {
        return (detach, true);
    }
    // Navigation keys can be CSI or SS3, with parameters for modifiers
    // and Kitty event types. Wait for the final byte before writing them.
    const MAX_KEY_PREFIX: usize = 32;
    let tail = bytes.len().saturating_sub(MAX_KEY_PREFIX);
    if let Some(start) = bytes[tail..].iter().rposition(|&byte| byte == 0x1b) {
        let start = tail + start;
        match &bytes[start + 1..] {
            [] => return (start, false),
            [b'[' | b'O', params @ ..] if params.iter().all(|b| (0x30..=0x3f).contains(b)) => {
                return (start, false);
            }
            _ => {}
        }
    }
    (bytes.len(), false)
}

// Foreground, background, light-or-dark and input modes, drag and drop
// (OSC 72), then DA. Every terminal answers the last one, so its answer
// ends the wait whether or not the terminal knew the others.
const ASK_COLORS: &[u8] =
    b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b[?996n\x1b[?u\x1b[?1$p\x1b[?66$p\x1b]72;t=q\x1b\\\x1b[c";

#[derive(Default)]
struct TerminalProbe {
    colors: Colors,
    application_cursor: bool,
    application_keypad: bool,
    /// The terminal speaks the drag and drop protocol (Kitty, Ghostty).
    osc72_dnd: bool,
}

/// The length of the control sequence at the start of `bytes` (an ESC) if
/// it is a terminal's report, and what it reports when that is a colour.
fn report(bytes: &[u8], terminal: &mut TerminalProbe) -> Option<usize> {
    let colors = &mut terminal.colors;
    match *bytes.get(1)? {
        b']' => {
            // An answer is short. Without a nearby end this is a key the
            // person pressed (Alt+]), not the start of an answer.
            let (len, end) = bytes[2..]
                .iter()
                .enumerate()
                .take(128)
                .find_map(|(i, b)| match b {
                    0x07 => Some((i, i + 1)),
                    0x1b if bytes.get(2 + i + 1) == Some(&b'\\') => Some((i, i + 2)),
                    0x1b => Some((0, 0)),
                    _ => None,
                })
                .filter(|(_, end)| *end != 0)?;
            let body = std::str::from_utf8(&bytes[2..2 + len]).ok();
            match body.and_then(|body| body.split_once(';')) {
                Some(("10", spec)) => colors.foreground = Some(spec.to_owned()),
                Some(("11", spec)) => colors.background = Some(spec.to_owned()),
                Some(("72", reply)) if reply.split([':', ';']).next() == Some("t=q") => {
                    terminal.osc72_dnd = true
                }
                _ => {}
            }
            Some(2 + end)
        }
        b'[' if bytes.get(2) == Some(&b'?') => {
            let params = bytes[3..]
                .iter()
                .take_while(|b| b.is_ascii_digit() || **b == b';')
                .count();
            match (&bytes[3..3 + params], *bytes.get(3 + params)?) {
                (b"997;1", b'n') => {
                    colors.scheme = Some(Scheme::Dark);
                    colors.scheme_reporting = true;
                }
                (b"997;2", b'n') => {
                    colors.scheme = Some(Scheme::Light);
                    colors.scheme_reporting = true;
                }
                (flags, b'u') if !flags.is_empty() && flags.iter().all(u8::is_ascii_digit) => {
                    colors.keyboard_flags = Some(std::str::from_utf8(flags).ok()?.parse().ok()?);
                }
                (attributes, b'c') if !attributes.is_empty() => colors.device_attributes = true,
                (_, b'n') => {}
                (params, b'$') if bytes.get(4 + params.len()) == Some(&b'y') => {
                    match params {
                        b"1;1" | b"1;3" => terminal.application_cursor = true,
                        b"66;1" | b"66;3" => terminal.application_keypad = true,
                        b"1;0" | b"1;2" | b"1;4" | b"66;0" | b"66;2" | b"66;4" => {}
                        _ => return None,
                    }
                    return Some(5 + params.len());
                }
                _ => return None,
            }
            Some(3 + params + 1)
        }
        _ => None,
    }
}

/// Split what arrived after [`ASK_COLORS`] into the terminal's answers and
/// anything the person typed meanwhile. The flag says whether the device
/// attributes, the last answer, are in.
fn read_colors(bytes: &[u8]) -> (TerminalProbe, Vec<u8>, bool) {
    let mut terminal = TerminalProbe::default();
    let mut typed = Vec::new();
    let mut complete = false;
    let mut at = 0;
    while at < bytes.len() {
        let known = (bytes[at] == 0x1b)
            .then(|| report(&bytes[at..], &mut terminal))
            .flatten();
        match known {
            Some(len) => {
                complete |= bytes[at + len - 1] == b'c';
                at += len;
            }
            None => {
                typed.push(bytes[at]);
                at += 1;
            }
        }
    }
    terminal.colors = terminal.colors.checked();
    (terminal, typed, complete)
}

async fn send_keys(out: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> anyhow::Result<()> {
    for chunk in bytes.chunks(IO_CHUNK) {
        out.write_u8(KEYS).await?;
        out.write_u16(u16::try_from(chunk.len())?).await?;
        out.write_all(chunk).await?;
    }
    Ok(())
}

#[cfg(windows)]
pub(super) struct RawTerminal(win_console::WinConsole);

#[cfg(windows)]
impl RawTerminal {
    pub(super) async fn open(alternate_screen: bool) -> anyhow::Result<Self> {
        win_console::WinConsole::open(alternate_screen)
            .await
            .map(Self)
    }

    pub(super) async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf).await
    }

    pub(super) fn window(&self) -> anyhow::Result<(u16, u16)> {
        self.0.window()
    }

    pub(super) async fn draw(&self, bytes: &[u8]) -> io::Result<()> {
        self.0.draw(bytes).await
    }

    pub(super) async fn resized(&self) {
        self.0.resized().await;
    }
}

#[cfg(unix)]
pub(super) struct RawTerminal {
    input: AsyncFd<NonblockingFile>,
    output: AsyncFd<NonblockingFile>,
    original: Termios,
    winch: tokio::sync::Mutex<Signal>,
    /// One writer at a time, so that the screen and the answers to the
    /// terminal never interleave their escape sequences.
    drawing: tokio::sync::Mutex<()>,
}

#[cfg(unix)]
struct NonblockingFile {
    file: File,
    original: OFlags,
}

#[cfg(unix)]
impl NonblockingFile {
    fn new(file: File) -> io::Result<Self> {
        let original = fcntl_getfl(&file)?;
        Ok(Self { file, original })
    }

    fn register(self, interest: Interest) -> io::Result<AsyncFd<Self>> {
        fcntl_setfl(&self.file, self.original | OFlags::NONBLOCK)?;
        // File owns a stable descriptor and this module never replaces it.
        // AsyncFd's generic replacement requires an unsafe call.
        #[allow(deprecated)]
        AsyncFd::with_interest(self, interest)
    }
}

#[cfg(unix)]
impl AsRawFd for NonblockingFile {
    fn as_raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}

#[cfg(unix)]
impl Drop for NonblockingFile {
    fn drop(&mut self) {
        let _ = fcntl_setfl(&self.file, self.original);
    }
}

#[cfg(unix)]
impl RawTerminal {
    pub(super) async fn open(alternate_screen: bool) -> anyhow::Result<Self> {
        let stdin = io::stdin();
        let stdout = io::stdout();
        ensure!(
            stdin.is_terminal() && stdout.is_terminal(),
            "attach needs a terminal on stdin and stdout"
        );
        // Read both sets of flags before changing either: stdin and stdout
        // can refer to the same open file description.
        let input = NonblockingFile::new(File::from(rustix::io::dup(stdin)?))?;
        let output = NonblockingFile::new(File::from(rustix::io::dup(stdout)?))?;
        let input = input.register(Interest::READABLE)?;
        let output = output.register(Interest::WRITABLE)?;
        let original = tcgetattr(&input.get_ref().file)?;
        let mut raw = original.clone();
        raw.make_raw();
        tcsetattr(&input.get_ref().file, OptionalActions::Now, &raw)?;
        let winch = tokio::sync::Mutex::new(signal(SignalKind::window_change())?);

        let terminal = Self {
            input,
            output,
            original,
            winch,
            drawing: tokio::sync::Mutex::new(()),
        };
        if alternate_screen {
            terminal.draw(b"\x1b[?1049h\x1b[2J\x1b[H").await?;
        }
        Ok(terminal)
    }

    /// Read what was typed into `buf`; 0 when the terminal is gone.
    pub(super) async fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        self.input
            .async_io(Interest::READABLE, |fd| (&fd.file).read(buf))
            .await
    }

    /// The terminal's size, rows then columns.
    pub(super) fn window(&self) -> anyhow::Result<(u16, u16)> {
        let size = tcgetwinsize(&self.input.get_ref().file)?;
        ensure!(
            size.ws_row > 0 && size.ws_col > 0,
            "cannot read terminal size"
        );
        Ok((size.ws_row, size.ws_col))
    }

    pub(super) async fn draw(&self, mut bytes: &[u8]) -> io::Result<()> {
        let _drawing = self.drawing.lock().await;
        while !bytes.is_empty() {
            let written = self
                .output
                .async_io(Interest::WRITABLE, |fd| (&fd.file).write(bytes))
                .await?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            bytes = &bytes[written..];
        }
        Ok(())
    }

    pub(super) async fn resized(&self) {
        let mut winch = self.winch.lock().await;
        if winch.recv().await.is_none() {
            std::future::pending::<()>().await;
        }
    }
}

impl RawTerminal {
    /// What this terminal says its colours are, and what the person typed
    /// while it was being asked.
    async fn colors(&self) -> (TerminalProbe, Vec<u8>, bool) {
        let mut answers = Vec::new();
        if self.draw(ASK_COLORS).await.is_ok() {
            let mut chunk = [0u8; 256];
            let read = async {
                while let Ok(n @ 1..) = self.read(&mut chunk).await {
                    answers.extend_from_slice(&chunk[..n]);
                    if read_colors(&answers).2 {
                        break;
                    }
                }
            };
            // A terminal that answers nothing at all must not hold us up.
            let _ = tokio::time::timeout(Duration::from_millis(300), read).await;
        }
        read_colors(&answers)
    }

    async fn size(&self, out: &mut (impl AsyncWrite + Unpin)) -> anyhow::Result<()> {
        let (rows, cols) = self.window()?;
        out.write_u8(RESIZE).await?;
        out.write_u16(rows).await?;
        out.write_u16(cols).await?;
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = tcsetattr(
            &self.input.get_ref().file,
            OptionalActions::Now,
            &self.original,
        );
    }
}

pub(super) struct Signals {
    #[cfg(unix)]
    hup: Signal,
    #[cfg(unix)]
    term: Signal,
    #[cfg(unix)]
    interrupt: Signal,
    #[cfg(windows)]
    ctrl_close: tokio::signal::windows::CtrlClose,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    #[cfg(windows)]
    ctrl_shutdown: tokio::signal::windows::CtrlShutdown,
}

async fn wait_signal(recv: Option<()>) {
    if recv.is_none() {
        std::future::pending::<()>().await;
    }
}

impl Signals {
    pub(super) fn new() -> io::Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self {
                hup: signal(SignalKind::hangup())?,
                term: signal(SignalKind::terminate())?,
                interrupt: signal(SignalKind::interrupt())?,
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                ctrl_close: tokio::signal::windows::ctrl_close()?,
                ctrl_break: tokio::signal::windows::ctrl_break()?,
                ctrl_shutdown: tokio::signal::windows::ctrl_shutdown()?,
            })
        }
    }

    pub(super) async fn terminated(&mut self) -> &'static str {
        #[cfg(unix)]
        {
            tokio::select! {
                r = self.hup.recv() => { wait_signal(r).await; "tty_hangup" }
                r = self.term.recv() => { wait_signal(r).await; "terminated" }
                r = self.interrupt.recv() => { wait_signal(r).await; "interrupted" }
            }
        }
        #[cfg(windows)]
        {
            tokio::select! {
                r = self.ctrl_close.recv() => { wait_signal(r).await; "tty_hangup" }
                r = self.ctrl_break.recv() => { wait_signal(r).await; "terminated" }
                r = self.ctrl_shutdown.recv() => { wait_signal(r).await; "terminated" }
            }
        }
    }
}

/// The host refused the attachment: another terminal holds it.
#[derive(Debug)]
pub struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the senator already has an attached terminal")
    }
}

impl std::error::Error for Busy {}

/// The attachment ended because another terminal took the session with
/// `senate attach --takeover`. This terminal's modes are already restored.
#[derive(Debug)]
pub struct TakenOver;

impl std::fmt::Display for TakenOver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another terminal took over the session")
    }
}

impl std::error::Error for TakenOver {}

/// `senate attach --takeover` reached a host from before takeover: it
/// refused the attachment and closed instead of handing it over.
#[derive(Debug)]
pub struct TakeoverUnsupported;

impl std::fmt::Display for TakeoverUnsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "this terminal host is older than --takeover; detach the other terminal with Ctrl-] \
             or restart the session to take it over",
        )
    }
}

impl std::error::Error for TakeoverUnsupported {}

/// The path of the terminal on stdin (`/dev/ttys012`), when it is one.
#[cfg(unix)]
fn own_tty() -> Option<String> {
    rustix::termios::ttyname(std::io::stdin(), Vec::new())
        .ok()
        .and_then(|name| name.into_string().ok())
}

#[cfg(windows)]
fn own_tty() -> Option<String> {
    None
}

/// Attach until Ctrl-], the person closes the terminal, or the host exits.
pub async fn attach(path: &Path, paths: &Paths, label: &str) -> anyhow::Result<()> {
    let trace = Trace::new(paths, AttemptId::new(), "client");
    attach_local(path, label, trace).await
}

pub async fn attach_local(path: &Path, label: &str, trace: Trace<'_>) -> anyhow::Result<()> {
    attach_local_with(path, label, trace, false).await
}

/// [`attach_local`]; with `takeover`, a session another terminal holds is
/// taken from it (`senate attach --takeover`): the host restores and
/// releases that terminal, then attaches this one. It fails with
/// [`TakeoverUnsupported`] on a host from before takeover.
pub async fn attach_local_with(
    path: &Path,
    label: &str,
    trace: Trace<'_>,
    takeover: bool,
) -> anyhow::Result<()> {
    trace.event(
        "dispatch",
        json!({"transport": "local", "takeover": takeover}),
    );
    let result = attach_socket(path, label, trace, takeover).await;
    report_result(trace, &result);
    result
}

const IMMEDIATE_REATTACH_WINDOW: Duration = Duration::from_secs(2);
const HOST_EXIT_SETTLE: Duration = Duration::from_millis(50);

struct Detach {
    reason: &'static str,
    elapsed: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostCloseAction {
    CleanExit,
    Reattach,
    Fail,
}

fn host_close_action(elapsed: Duration, retried: bool, host_alive: bool) -> HostCloseAction {
    if !host_alive {
        HostCloseAction::CleanExit
    } else if !retried && elapsed < IMMEDIATE_REATTACH_WINDOW {
        HostCloseAction::Reattach
    } else {
        HostCloseAction::Fail
    }
}

async fn attach_socket(
    path: &Path,
    label: &str,
    trace: Trace<'_>,
    takeover: bool,
) -> anyhow::Result<()> {
    ensure!(
        crate::testenv::confined(path),
        "terminal socket is outside the test directory"
    );
    let (paths, host_id) = super::viewer_address(path).context(Failure("invalid_host_address"))?;
    for attempt in 0..=1u8 {
        let stream = super::open_viewer(path, true, Some(trace))
            .await
            .with_context(|| format!("connect to {label}'s terminal host"))?;
        let detach = drive(
            stream,
            label,
            super::dnd::LocalDrop {
                daemon_socket: paths.socket(),
                host_id: host_id.clone(),
            },
            attempt == 0,
            // Only the first connection takes over: one that reconnects
            // after a drop never displaces whoever attached meanwhile.
            takeover && attempt == 0,
            LocalStream::into_split,
            trace,
        )
        .await?;
        if detach.reason == "taken_over" {
            return Err(TakenOver.into());
        }
        if detach.reason != "host_closed" {
            return Ok(());
        }
        // Let a genuinely exiting host finish tearing down before deciding
        // whether EOF was an unexpected drop while still running.
        tokio::time::sleep(HOST_EXIT_SETTLE).await;
        let host_alive = super::running(&paths, &host_id).unwrap_or(false);
        match host_close_action(detach.elapsed, attempt > 0, host_alive) {
            HostCloseAction::CleanExit => return Ok(()),
            HostCloseAction::Reattach => {
                trace.event(
                    "reattach",
                    json!({"reason": "host_closed", "attempt": attempt + 1}),
                );
            }
            HostCloseAction::Fail => {
                return Err(anyhow::anyhow!(
                    "{label}'s terminal host closed the connection unexpectedly"
                )
                .context(Failure("host_closed")));
            }
        }
    }
    Ok(())
}

pub async fn attach_remote(
    client: &crate::remote::Client,
    session: String,
    label: &str,
    trace: Trace<'_>,
) -> anyhow::Result<()> {
    trace.event("dispatch", json!({"transport": "remote"}));
    let result = match client.stream(session.clone(), true).await {
        Ok(stream) => {
            trace.event("socket_connected", Value::Null);
            // A file dropped onto this terminal is on this machine: it is
            // uploaded to the session's drops and its path there typed.
            let drops = super::dnd::RemoteDrop {
                to: super::dnd::DropTo::Paired(client.clone()),
                session_id: session.clone(),
            };
            drive(stream, label, drops, true, false, tokio::io::split, trace)
                .await
                .map(|_| ())
        }
        Err(error) => Err(error).context(Failure("remote_stream_failed")),
    };
    report_result(trace, &result);
    result
}

/// Attach to session `session` on another machine of this machine's
/// cluster over `stream`, which this machine's daemon at `socket` opened
/// ([`crate::ipc::IpcClient::session_terminal`]) and relays from the
/// compute node or control plane that runs it. A file dropped onto this
/// terminal goes the same way.
pub async fn attach_through_daemon(
    socket: &Path,
    session: String,
    stream: crate::ipc::SessionTerminalStream,
    label: &str,
    trace: Trace<'_>,
) -> anyhow::Result<()> {
    trace.event("dispatch", json!({"transport": "daemon_relay"}));
    trace.event("socket_connected", Value::Null);
    let drops = super::dnd::RemoteDrop {
        to: super::dnd::DropTo::Daemon(socket.to_path_buf()),
        session_id: session,
    };
    let result = drive(stream, label, drops, true, false, tokio::io::split, trace)
        .await
        .map(|_| ());
    report_result(trace, &result);
    result
}

#[cfg(all(test, unix))]
pub(super) fn paste_for_test(bytes: &[u8]) -> Vec<u8> {
    Pastes::default().feed(bytes).0
}

fn report_result(trace: Trace<'_>, result: &anyhow::Result<()>) {
    if let Err(error) = result {
        trace.event("failed", json!({"category": category(error)}));
    }
}

const ATTACH_STARTUP_TIMEOUT: Duration = Duration::from_secs(2);
/// Coalesce rapid `SIGWINCH` bursts during window/split-pane drag-resizing so
/// attached TUIs repaint once instead of flashing blank mid-drag.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(60);

async fn startup_reply<S: AsyncRead + Unpin>(stream: &mut S, label: &str) -> anyhow::Result<u8> {
    tokio::time::timeout(ATTACH_STARTUP_TIMEOUT, stream.read_u8())
        .await
        .with_context(|| format!("{label}'s terminal host did not answer in time"))
        .context(Failure("startup_reply_timeout"))?
        .map_err(|error| {
            let reason = if error.kind() == io::ErrorKind::UnexpectedEof {
                "early_eof"
            } else {
                "startup_reply_read_failed"
            };
            anyhow::Error::new(error).context(Failure(reason))
        })
}

/// Finds [`TAKEN_OVER`] in the host's output, which a host sends last
/// before closing an attachment another terminal took. A tail that could
/// begin it is held back until the next read says whether it does.
#[derive(Default)]
struct TakenOverScan {
    held: Vec<u8>,
}

impl TakenOverScan {
    /// What to draw of `chunk`, and whether the marker came: nothing after
    /// it is drawn.
    fn feed(&mut self, chunk: &[u8]) -> (Vec<u8>, bool) {
        let mut data = std::mem::take(&mut self.held);
        data.extend_from_slice(chunk);
        if let Some(at) = data
            .windows(TAKEN_OVER.len())
            .position(|window| window == TAKEN_OVER)
        {
            data.truncate(at);
            return (data, true);
        }
        let keep = (1..TAKEN_OVER.len())
            .rev()
            .find(|&n| data.len() >= n && data.ends_with(&TAKEN_OVER[..n]))
            .unwrap_or(0);
        self.held = data.split_off(data.len() - keep);
        (data, false)
    }

    /// What was held back, once the host closed without the marker.
    fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.held)
    }
}

async fn drive<S, R, W>(
    mut stream: S,
    label: &str,
    drops: impl super::dnd::Destination,
    show_separator: bool,
    takeover: bool,
    split: impl FnOnce(S) -> (R, W),
    trace: Trace<'_>,
) -> anyhow::Result<Detach>
where
    S: AsyncRead + AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let started = std::time::Instant::now();
    let mut reply = startup_reply(&mut stream, label).await?;
    if reply == BUSY && takeover {
        trace.event("takeover", Value::Null);
        // A host from before takeover has closed the connection: the
        // write or the read fails.
        let asked = stream.write_u8(TAKEOVER).await.is_ok();
        reply = match startup_reply(&mut stream, label).await {
            Ok(reply) if asked && reply != BUSY => reply,
            _ => {
                return Err(anyhow::Error::new(TakeoverUnsupported))
                    .context(Failure("takeover_unsupported"));
            }
        };
    }
    let name = match reply {
        ATTACHED_SHARED => "ATTACHED_SHARED",
        ATTACHED_NATIVE => "ATTACHED_NATIVE",
        ATTACHED => "ATTACHED",
        ATTACHED_PLAIN => "ATTACHED_PLAIN",
        BUSY => "BUSY",
        _ => "unexpected",
    };
    trace.event(
        "reply",
        json!({"reply": name, "elapsed_ms": started.elapsed().as_millis()}),
    );
    let (takes_colors, native, focus_handoff) = match reply {
        ATTACHED_SHARED => (true, true, true),
        ATTACHED_NATIVE => (true, true, false),
        ATTACHED => (true, false, false),
        ATTACHED_PLAIN => (false, false, false),
        BUSY => return Err(Busy.into()),
        _ => return Err(Failure("unexpected_startup_reply").into()),
    };

    let mut signals = Signals::new()?;
    let terminal = RawTerminal::open(!native)
        .await
        .context(Failure("tty_open_failed"))?;
    trace.event("tty_open", Value::Null);
    if native && show_separator {
        let (_, cols) = terminal.window().context(Failure("tty_size_failed"))?;
        terminal
            .draw(attach_separator(label, cols).as_bytes())
            .await?;
    }
    let probe_started = std::time::Instant::now();
    trace.event("terminal_probe_started", Value::Null);
    let (mut probe, typed, complete) = terminal.colors().await;
    trace.event(
        "terminal_probe",
        json!({
            "complete": complete, "keyboard_reply": probe.colors.keyboard_flags.is_some(),
            "foreground_reply": probe.colors.foreground.is_some(),
            "background_reply": probe.colors.background.is_some(),
            "elapsed_ms": probe_started.elapsed().as_millis(),
        }),
    );
    probe.colors.tty = own_tty();
    if probe.osc72_dnd {
        let _ = terminal.draw(super::dnd::ACCEPT).await;
    }
    trace.event(
        "drop_protocol",
        json!({"supported": probe.osc72_dnd, "enabled": probe.osc72_dnd}),
    );
    // The terminal's title names the session while it is attached.
    let _ = terminal.draw(&super::title::set(label)).await;
    let (mut screen, mut keys) = split(stream);

    let to_host = async {
        let mut last_size = terminal.window().ok();
        if native {
            terminal
                .size(&mut keys)
                .await
                .context(Failure("initial_resize_send_failed"))?;
            trace.event("initial_resize_sent", Value::Null);
        }
        if takes_colors {
            let send = async {
                let colors = serde_json::to_vec(&probe.colors)?;
                keys.write_u8(COLORS).await?;
                keys.write_u16(u16::try_from(colors.len())?).await?;
                keys.write_all(&colors).await?;
                Ok::<_, anyhow::Error>(())
            };
            send.await.context(Failure("colors_send_failed"))?;
            trace.event("colors_sent", Value::Null);
        }
        if !native {
            last_size = terminal.window().ok();
            terminal
                .size(&mut keys)
                .await
                .context(Failure("initial_resize_send_failed"))?;
            trace.event("initial_resize_sent", Value::Null);
        }
        let mut input = [0u8; IO_CHUNK];
        let mut pastes = Pastes::default();
        let mut dnd = super::dnd::Dnd::default();
        let mut focus = FocusFilter::default();
        let mut pending_resize: Option<tokio::time::Instant> = None;
        let (typed_clean, focus_events) = if focus_handoff {
            focus.feed(&typed)
        } else {
            (typed, Vec::new())
        };
        for focused in focus_events {
            send_focus(&mut keys, focused).await?;
        }
        let (bytes, detaching) = pastes.feed(&typed_clean);
        send_keys(&mut keys, &bytes).await?;
        if detaching {
            return Ok("detach_key");
        }
        loop {
            let n = tokio::select! {
                n = terminal.read(&mut input) => n?,
                () = tokio::time::sleep(super::dnd::FRAME_TIMEOUT), if dnd.in_frame() => {
                    let cancel = dnd.abandon();
                    if !cancel.is_empty() {
                        terminal.draw(cancel).await?;
                    }
                    continue;
                }
                _ = tokio::time::sleep(Duration::from_millis(35)), if pastes.waiting_for_key() || focus.has_pending() || dnd.holding() => {
                    let mut flushed = dnd.flush();
                    if focus_handoff {
                        let (clean, events) = focus.feed(&flushed);
                        for focused in events {
                            send_focus(&mut keys, focused).await?;
                        }
                        flushed = clean;
                    }
                    if focus.has_pending() {
                        flushed.extend(focus.flush());
                    }
                    if !flushed.is_empty() {
                        let (bytes, detaching) = pastes.feed(&flushed);
                        send_keys(&mut keys, &bytes).await?;
                        if detaching {
                            return Ok("detach_key");
                        }
                    }
                    if pastes.waiting_for_key() {
                        send_keys(&mut keys, &pastes.flush_key()).await?;
                    }
                    continue;
                }
                () = terminal.resized() => {
                    pending_resize = Some(tokio::time::Instant::now() + RESIZE_DEBOUNCE);
                    continue;
                }
                () = tokio::time::sleep_until(pending_resize.unwrap_or_else(tokio::time::Instant::now)), if pending_resize.is_some() => {
                    pending_resize = None;
                    let current = terminal.window().ok();
                    if current != last_size {
                        last_size = current;
                        terminal.size(&mut keys).await?;
                    }
                    continue;
                }
            };
            if n == 0 {
                return Ok("tty_closed");
            }
            let mut typed_drop = Vec::new();
            let read = if probe.osc72_dnd {
                let fed = dnd.feed(&input[..n], &drops).await;
                if !fed.replies.is_empty() {
                    terminal.draw(&fed.replies).await?;
                }
                typed_drop = fed.typed;
                fed.keys
            } else {
                input[..n].to_vec()
            };
            let raw = if focus_handoff {
                let (clean, events) = focus.feed(&read);
                for focused in events {
                    send_focus(&mut keys, focused).await?;
                    if focused {
                        let current = terminal.window().ok();
                        if current != last_size {
                            last_size = current;
                            terminal.size(&mut keys).await?;
                        }
                    }
                }
                clean
            } else {
                read
            };
            let (bytes, detaching) = pastes.feed(&raw);
            send_keys(&mut keys, &bytes).await?;
            if detaching {
                return Ok("detach_key");
            }
            send_keys(&mut keys, &typed_drop).await?;
        }
    };
    let to_screen = async {
        let mut bytes = [0; IO_CHUNK];
        // A native host always sends a replay after the initial resize.
        // Legacy relays may have no screen to send until the TUI paints.
        let waiting = std::time::Instant::now();
        trace.event(
            "initial_screen_wait",
            json!({
                "timeout_ms": native.then_some(ATTACH_STARTUP_TIMEOUT.as_millis()),
            }),
        );
        let first = screen.read(&mut bytes);
        let n = if native {
            tokio::time::timeout(ATTACH_STARTUP_TIMEOUT, first)
                .await
                .with_context(|| {
                    format!("{label}'s terminal host did not send its initial screen in time")
                })
                .context(Failure("initial_screen_timeout"))?
        } else {
            first.await
        }
        .map_err(|error| {
            let reason = match error.kind() {
                io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset => "early_eof",
                _ => "initial_screen_read_failed",
            };
            anyhow::Error::new(error).context(Failure(reason))
        })?;
        ensure!(n != 0, Failure("early_eof"));
        let mut taken = TakenOverScan::default();
        let (first, gone) = taken.feed(&bytes[..n]);
        terminal
            .draw(&first)
            .await
            .context(Failure("initial_screen_draw_failed"))?;
        if gone {
            return Ok("taken_over");
        }
        trace.event(
            "initial_screen",
            json!({"elapsed_ms": waiting.elapsed().as_millis()}),
        );
        loop {
            let n = screen.read(&mut bytes).await?;
            if n == 0 {
                let rest = taken.finish();
                if !rest.is_empty() {
                    terminal.draw(&rest).await?;
                }
                return Ok("host_closed");
            }
            let (draw, gone) = taken.feed(&bytes[..n]);
            if !draw.is_empty() {
                terminal.draw(&draw).await?;
            }
            if gone {
                return Ok("taken_over");
            }
        }
    };
    let result = tokio::select! {
        result = to_host => result,
        result = to_screen => result,
        reason = signals.terminated() => Ok(reason),
    };
    // draw handles partial writes and waits for writable readiness. Bound
    // cleanup in case the attached terminal has disappeared.
    let mut reset = reset_display(native, &probe);
    reset.extend_from_slice(super::title::RESTORE);
    let _ = tokio::time::timeout(Duration::from_millis(250), terminal.draw(&reset)).await;
    let elapsed = started.elapsed();
    if let Ok(reason) = result {
        trace.event(
            "detach",
            json!({"reason": reason, "elapsed_ms": elapsed.as_millis()}),
        );
    }
    result.map(|reason| Detach { reason, elapsed })
}

fn reset_display(native: bool, probe: &TerminalProbe) -> Vec<u8> {
    let mut reset = if native {
        RESET_NATIVE_DISPLAY
    } else {
        RESET_DISPLAY
    }
    .to_vec();
    // Native attach probes the person's screen before the TUI paints.
    // The display reset returns to that screen before restoring its flags.
    if native {
        if let Some(flags) = probe.colors.keyboard_flags {
            keyboard::set_flags(&mut reset, flags);
        }
        if probe.application_cursor {
            reset.extend_from_slice(b"\x1b[?1h");
        }
        if probe.application_keypad {
            reset.extend_from_slice(b"\x1b=");
        }
    }
    reset.extend_from_slice(keyboard::RESET_MODIFY_OTHER_KEYS);
    if probe.osc72_dnd {
        reset.extend_from_slice(super::dnd::STOP);
    }
    reset
}

async fn send_focus<W: AsyncWrite + Unpin>(keys: &mut W, focused: bool) -> anyhow::Result<()> {
    keys.write_all(&[FOCUS, u8::from(focused)]).await?;
    Ok(())
}

/// Strips DECSET 1004 focus reports (`CSI I` = focus-in, `CSI O` = focus-out)
/// from terminal input, preserving partial prefixes across reads.
#[derive(Default)]
struct FocusFilter {
    pending: Vec<u8>,
}

impl FocusFilter {
    fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    fn flush(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }

    fn feed(&mut self, chunk: &[u8]) -> (Vec<u8>, Vec<bool>) {
        let mut data = std::mem::take(&mut self.pending);
        data.extend_from_slice(chunk);
        let mut out = Vec::with_capacity(data.len());
        let mut events = Vec::new();
        let mut i = 0;
        while i < data.len() {
            if data[i] == 0x1b {
                let rem = &data[i..];
                if rem.len() == 1 || (rem.len() == 2 && rem[1] == b'[') {
                    self.pending.extend_from_slice(rem);
                    break;
                }
                if rem.len() >= 3 && rem[1] == b'[' && (rem[2] == b'I' || rem[2] == b'O') {
                    events.push(rem[2] == b'I');
                    i += 3;
                    continue;
                }
            }
            out.push(data[i]);
            i += 1;
        }
        (out, events)
    }
}

/// Where a bracketed paste starts and ends, so that Ctrl-] inside a paste
/// never detaches and only keys typed outside one are translated. The
/// paste itself passes through byte for byte: nothing in it is read as a
/// path, copied or uploaded.
mod bracketed {

    const START: &[u8] = b"\x1b[200~";
    const END: &[u8] = b"\x1b[201~";

    #[derive(Default)]
    pub(super) struct Pastes {
        pending: Vec<u8>,
        in_paste: bool,
    }

    impl Pastes {
        pub(super) fn waiting_for_key(&self) -> bool {
            !self.in_paste && (1..=2).contains(&self.pending.len())
        }

        pub(super) fn flush_key(&mut self) -> Vec<u8> {
            if !self.in_paste {
                std::mem::take(&mut self.pending)
            } else {
                Vec::new()
            }
        }

        /// Forward the input in order. Only a key outside a paste may detach.
        pub(super) fn feed(&mut self, bytes: &[u8]) -> (Vec<u8>, bool) {
            self.pending.extend_from_slice(bytes);
            let mut output = Vec::new();
            loop {
                let marker = if self.in_paste { END } else { START };
                let found = self.pending.windows(marker.len()).position(|w| w == marker);
                let mut send = self.pending.len();
                if !self.in_paste {
                    let (keys, detach) = super::split_input(&self.pending[..found.unwrap_or(send)]);
                    if detach {
                        plain_keys(&mut output, &self.pending[..keys]);
                        return (output, true);
                    }
                    send = keys;
                }
                if let Some(at) = found {
                    let part: Vec<_> = self.pending.drain(..at + marker.len()).collect();
                    if self.in_paste {
                        output.extend_from_slice(&part);
                    } else {
                        plain_keys(&mut output, &part[..at]);
                        output.extend_from_slice(START);
                    }
                    self.in_paste = !self.in_paste;
                } else {
                    let tail = (1..marker.len().min(self.pending.len() + 1))
                        .rev()
                        .find(|&n| marker.starts_with(&self.pending[self.pending.len() - n..]))
                        .unwrap_or(0);
                    let send = send.min(self.pending.len() - tail);
                    if self.in_paste {
                        output.extend(self.pending.drain(..send));
                    } else {
                        plain_keys(&mut output, &self.pending[..send]);
                        self.pending.drain(..send);
                    }
                    break;
                }
            }
            (output, false)
        }
    }

    fn plain_keys(output: &mut Vec<u8>, mut bytes: &[u8]) {
        use super::super::keyboard::{SHIFT_ENTER, XTERM_SHIFT_ENTER};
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pastes_protect_detach_inside_paste_and_map_shift_enter() {
        let mut pastes = Pastes::default();
        let (out, detach) = pastes.feed(b"\x1b[27;2;13~hi\x1b[20");
        assert_eq!(out, b"\x1b[13;2uhi");
        assert!(!detach);
        let (out, detach) = pastes.feed(b"0~ctrl-]\x1dtext\x1b[201");
        assert_eq!(out, b"\x1b[200~ctrl-]\x1dtext");
        assert!(!detach);
        assert!(!pastes.waiting_for_key());
        let (out, detach) = pastes.feed(b"~bye\x1d");
        assert_eq!(out, b"\x1b[201~bye");
        assert!(detach);

        let mut bare_esc = Pastes::default();
        let (out, detach) = bare_esc.feed(b"\x1b");
        assert!(out.is_empty() && !detach);
        assert!(bare_esc.waiting_for_key());
        assert_eq!(bare_esc.flush_key(), b"\x1b");
        assert!(!bare_esc.waiting_for_key());
    }

    #[test]
    fn navigation_keys_are_forwarded_whole_at_every_read_boundary() {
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
                assert_eq!(pastes.feed(&key[..split]), (vec![], false));
                assert_eq!(pastes.waiting_for_key(), split <= 2);
                assert_eq!(pastes.feed(&key[split..]), (key.to_vec(), false));
            }
        }
    }

    #[test]
    fn modified_enter_survives_split_reads_and_only_keys_are_translated() {
        use super::keyboard::{SHIFT_ENTER, XTERM_SHIFT_ENTER};
        for input in [SHIFT_ENTER, b"\x1b[13;2:1u", XTERM_SHIFT_ENTER] {
            let expected = if input == XTERM_SHIFT_ENTER {
                SHIFT_ENTER
            } else {
                input
            };
            for split in 1..input.len() {
                let mut paste = Pastes::default();
                assert_eq!(paste.feed(&input[..split]), (Vec::new(), false));
                if split > 2 {
                    assert!(!paste.waiting_for_key());
                }
                assert_eq!(paste.feed(&input[split..]), (expected.to_vec(), false));
            }
        }
        let framed = [&b"\x1b[200~"[..], XTERM_SHIFT_ENTER, b"\x1b[201~"].concat();
        assert_eq!(Pastes::default().feed(&framed), (framed, false));
    }

    #[test]
    fn a_pasted_path_passes_through_verbatim_split_anywhere() {
        let existing = std::env::temp_dir();
        let paste = format!("\x1b[200~{}\x1d text\x1b[201~bye\x1d", existing.display());
        let paste = paste.as_bytes();
        for split in 0..paste.len() {
            let mut pastes = Pastes::default();
            let (mut out, first_detach) = pastes.feed(&paste[..split]);
            assert!(!first_detach);
            let (rest, detach) = pastes.feed(&paste[split..]);
            out.extend(rest);
            assert!(detach);
            assert_eq!(out, &paste[..paste.len() - 1], "split at {split}");
        }
    }

    #[test]
    fn the_drop_protocol_is_detected_only_from_its_own_answer() {
        assert!(ASK_COLORS.ends_with(b"\x1b]72;t=q\x1b\\\x1b[c"));
        // Kitty or Ghostty: an answer with an empty payload, then DA.
        for answer in [
            &b"\x1b]72;t=q\x1b\\\x1b[?62;22c"[..],
            b"\x1b]72;t=q:i=7;\x07\x1b[?62c",
        ] {
            let (probe, typed, complete) = read_colors(answer);
            assert!(probe.osc72_dnd && complete && typed.is_empty());
        }
        // Terminal.app, iTerm2, SwiftTerm: DA only.
        let (probe, _, complete) = read_colors(b"\x1b]11;rgb:0/0/0\x1b\\\x1b[?1;2c");
        assert!(!probe.osc72_dnd && complete);
        // A future capability list still fits.
        let long = format!("\x1b]72;t=q;{}\x1b\\\x1b[?62c", "k=v:".repeat(20));
        assert!(read_colors(long.as_bytes()).0.osc72_dnd);
    }

    #[test]
    fn detach_stops_only_negotiated_drop_reporting() {
        for (answer, enabled) in [
            (b"\x1b]72;t=q;\x07\x1b[?62c".as_slice(), true),
            (b"\x1b]72;t=query\x07\x1b[?62c", false),
            (b"\x1b[?62c", false),
        ] {
            let (probe, _, _) = read_colors(answer);
            for native in [true, false] {
                assert_eq!(
                    reset_display(native, &probe).ends_with(super::super::dnd::STOP),
                    enabled
                );
            }
        }
    }

    #[test]
    fn keyboard_probe_is_not_input_and_detach_restores_inherited_flags() {
        let (probe, typed, done) =
            read_colors(b"\x1b[?9u\x1b[?1;1$y\x1b[13;2u\x1b[?66;1$y\x1b[?62;22c");
        assert!(done);
        assert_eq!(probe.colors.keyboard_flags, Some(9));
        assert_eq!(typed, b"\x1b[13;2u");
        let reset = reset_display(true, &probe);
        assert!(reset.starts_with(b"\x1b[?2026l\x1b[=0u\x1b[?1049;1047;47l"));
        assert!(reset.ends_with(b"\x1b[=9u\x1b[?1h\x1b=\x1b[>4;0m"));
        assert!(reset_display(false, &probe).ends_with(b"\x1b[?1049l\x1b[>4;0m"));
    }

    #[test]
    fn a_terminals_answers_are_told_apart_from_what_was_typed() {
        // Ghostty, light theme, with a key pressed while it was being asked.
        let (probe, typed, complete) = read_colors(
            b"\x1b]10;rgb:4c4c/4f4f/6969\x1b\\q\x1b]11;rgb:efef/f1f1/f5f5\x07\x1b[?997;2n\x1b[A\x1b[?62;22c",
        );
        let colors = probe.colors;
        assert_eq!(colors.foreground.as_deref(), Some("rgb:4c4c/4f4f/6969"));
        assert_eq!(colors.background.as_deref(), Some("rgb:efef/f1f1/f5f5"));
        assert_eq!(colors.scheme, Some(Scheme::Light));
        assert_eq!(typed, b"q\x1b[A");
        assert!(complete && colors.device_attributes && colors.scheme_reporting);

        // A terminal that knows none of the colour questions still ends the wait.
        let (probe, typed, complete) = read_colors(b"\x1b[?1;2c");
        assert_eq!(
            probe.colors,
            Colors {
                device_attributes: true,
                ..Colors::default()
            }
        );
        assert!(typed.is_empty() && complete);

        // Alt+] is a key, even with an answer right behind it.
        let (probe, typed, _) = read_colors(b"\x1b]\x1b]10;rgb:4c4c/4f4f/6969\x1b\\\x1b[?62c");
        assert_eq!(
            probe.colors.foreground.as_deref(),
            Some("rgb:4c4c/4f4f/6969")
        );
        assert_eq!(typed, b"\x1b]");

        // Cut short: nothing is claimed and the wait goes on.
        let (probe, _, complete) = read_colors(b"\x1b]11;rgb:1e1e/1e1e/2e2e");
        assert_eq!(probe.colors, Colors::default());
        assert!(!complete);
    }

    #[test]
    fn detach_recognizes_legacy_and_kitty_keys_without_consuming_escape() {
        assert_eq!(split_input(b"hello\x1d"), (5, true));
        assert_eq!(split_input(b"hello\x1b[93;5u"), (5, true));
        assert_eq!(split_input(b"\x1b[93;5:1u"), (0, true));
        // Ctrl-] on a Russian layout, reported with its US-layout key.
        assert_eq!(split_input(b"hi\x1b[1098::93;5u"), (2, true));
        assert_eq!(split_input(b"\x1b[1098::93;5:1u"), (0, true));
        assert_eq!(split_input(b"\x1b[1098::93;1u"), (13, false));
        assert_eq!(split_input(b"hello\x1b[93;"), (5, false));
        assert_eq!(split_input(b"\x1b[D"), (3, false));
    }

    #[test]
    fn host_close_action_retries_once_on_immediate_drop_and_fails_when_still_alive() {
        assert_eq!(
            host_close_action(Duration::from_millis(180), false, false),
            HostCloseAction::CleanExit
        );
        assert_eq!(
            host_close_action(Duration::from_millis(180), false, true),
            HostCloseAction::Reattach
        );
        assert_eq!(
            host_close_action(Duration::from_millis(180), true, true),
            HostCloseAction::Fail
        );
        assert_eq!(
            host_close_action(Duration::from_secs(5), false, true),
            HostCloseAction::Fail
        );
    }

    #[test]
    fn focus_filter_extracts_inline_and_split_csi_focus_reports() {
        let mut f = FocusFilter::default();
        assert_eq!(
            f.feed(b"a\x1b[Ob\x1b[Ic"),
            (b"abc".to_vec(), vec![false, true])
        );
        assert!(!f.has_pending());

        // Split across reads: ESC then [O
        assert_eq!(f.feed(b"hi\x1b"), (b"hi".to_vec(), vec![]));
        assert!(f.has_pending());
        assert_eq!(f.feed(b"[O!"), (b"!".to_vec(), vec![false]));
        assert!(!f.has_pending());

        // Lone ESC flushes cleanly without losing the key.
        assert_eq!(f.feed(b"\x1b"), (vec![], vec![]));
        assert_eq!(f.flush(), b"\x1b".to_vec());
        assert!(!f.has_pending());
    }

    #[test]
    fn the_taken_over_marker_ends_the_screen_even_split_across_reads() {
        let mut scan = TakenOverScan::default();
        assert_eq!(scan.feed(b"plain"), (b"plain".to_vec(), false));
        // A tail that could begin the marker waits for the next read.
        let (head, tail) = TAKEN_OVER.split_at(5);
        let mut first = b"screen".to_vec();
        first.extend_from_slice(head);
        assert_eq!(scan.feed(&first), (b"screen".to_vec(), false));
        let mut second = tail.to_vec();
        second.extend_from_slice(b"never drawn");
        assert_eq!(scan.feed(&second), (Vec::new(), true));
        // An escape that turns out to be something else is drawn whole.
        let mut scan = TakenOverScan::default();
        assert_eq!(scan.feed(b"a\x1b]"), (b"a".to_vec(), false));
        assert_eq!(
            scan.feed(b"0;title\x07"),
            (b"\x1b]0;title\x07".to_vec(), false)
        );
        assert_eq!(scan.feed(b"\x1b"), (Vec::new(), false));
        assert_eq!(scan.finish(), b"\x1b".to_vec());
    }
}
