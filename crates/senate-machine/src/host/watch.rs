//! Watching a hosted terminal without touching it.
//!
//! An attached viewer ([`super::attach`]) drives the session: it types, it
//! sets the terminal's size, and there is one of it. A watcher only looks.
//! Any number of them connect to the host's second socket (`see`, beside
//! `tty`), alongside the viewer or with nobody attached. Nothing a watcher
//! types reaches the session, and a watcher is never recorded as activity
//! of the viewer, so it can never count as someone having typed.
//!
//! # Fitting
//!
//! The one thing a watcher may ask is that the session be fitted to its
//! tile ([`FIT`]), so the TUI repaints at that size. The host keeps the
//! latest such request (the most recent wins; one is forgotten when the
//! watcher that sent it leaves) and resizes the PTY to it only while no
//! viewer is attached on `tty`. An attached viewer's size wins, as before;
//! when it detaches, the latest request standing applies again. Anything
//! else a watcher sends is dropped.
//!
//! # The screen
//!
//! The session's TUI paints its screen once and then changes parts of it,
//! so the bytes it writes mean nothing to someone who was not there from
//! the start. The host therefore keeps the screen itself: every byte the
//! TUI writes goes through a terminal emulator (`Vt`) held at the
//! PTY's size, retaining a bounded number of main-screen history rows.
//!
//! A watcher is first told the size and sent the screen as it is, then
//! every change in order: the TUI's output, and each new size. The two are
//! taken under one lock, so nothing falls between the screen it was sent
//! and the first change after it. A watcher that falls behind is not sent
//! what it missed; it is sent the screen again, as it is now.
//!
//! # The stream
//!
//! The host greets with [`WATCHING`], then sends frames, each a tag byte
//! and its payload, integers big-endian:
//!
//! | tag | payload | meaning |
//! | --- | --- | --- |
//! | [`SIZE`] | rows `u16`, columns `u16` | the session's terminal is this size now |
//! | [`SCREEN`] | length `u32`, bytes | forget what was shown: these escape codes paint the whole screen |
//! | [`OUTPUT`] | length `u16`, bytes | what the TUI wrote next |
//!
//! The watcher holds its own emulator at the size it was told
//! ([`Mirror`]), and shows as much of that screen as it has room for.
//!
//! A watcher may send one frame back, the same way:
//!
//! | tag | payload | meaning |
//! | --- | --- | --- |
//! | [`FIT`] | rows `u16`, columns `u16` | fit the session to this, while nobody is attached |
//!
//! A host from before fitting drops it, as it dropped everything a watcher
//! sent.

pub(crate) use senate_host::terminal::screen::{
    Change, Frame, MAX_SCREEN, Mirror, Screen, SyncFrames,
};
use std::path::Path;
use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;

use crate::local::{Listener as UnixListener, Stream as UnixStream};
use anyhow::{Context, bail, ensure};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::broadcast;
use tokio::task::JoinSet;

use super::IO_CHUNK;

/// The host's greeting on the watch socket.
pub(crate) const WATCHING: u8 = 1;
pub(crate) const SIZE: u8 = 1;
pub(crate) const OUTPUT: u8 = 2;
pub(crate) const SCREEN: u8 = 3;
/// The one frame a watcher sends: fit the session to rows × columns.
const FIT: u8 = 1;
// A successfully displayed screen. Older hosts discard unknown command bytes.
pub(crate) const VIEWED: u8 = 2;
/// The largest side a fit request is believed for.
const MAX_FIT: u16 = 1000;

/// The file name of a host's watch socket, in its directory. As long as
/// `tty`, whose path is the one checked against the socket path limit
/// before a host starts.
pub(crate) const SOCKET: &str = "see";

/// Serve everyone who watches, for as long as the host runs.
pub(super) async fn serve(
    listener: &UnixListener,
    screen: &Arc<Screen>,
    admission: &Arc<super::Admission>,
) -> anyhow::Result<()> {
    let mut watchers = JoinSet::new();
    loop {
        tokio::select! {
            mut stream = super::accept(listener), if watchers.len() < 128 => {
                let screen = screen.clone();
                let admission = admission.clone();
                watchers.spawn(async move {
                    let Some(ticket) = admission.viewer(&mut stream, false).await else { return; };
                    if let Some(id) = ticket.attempt_id {
                        super::diagnostics::Trace::new(&admission.paths, id, "host")
                            .event("watch_admitted", serde_json::Value::Null);
                    }
                    if let Err(error) = watch(stream, &screen).await {
                        tracing::debug!(%error, "a terminal watcher left");
                    }
                });
            }
            Some(_) = watchers.join_next() => {}
        }
    }
}

async fn send_screen(
    to: &mut (impl AsyncWrite + Unpin),
    screen: &Screen,
) -> anyhow::Result<broadcast::Receiver<Change>> {
    let (mirror, changes) = screen.join();
    let (rows, cols) = mirror.screen().size();
    let state = mirror.snapshot();
    to.write_u8(SIZE).await?;
    to.write_u16(rows.get()).await?;
    to.write_u16(cols.get()).await?;
    to.write_u8(SCREEN).await?;
    to.write_u32(u32::try_from(state.len())?).await?;
    to.write_all(&state).await?;
    Ok(changes)
}

async fn watch(stream: UnixStream, screen: &Screen) -> anyhow::Result<()> {
    let me = screen.next_watcher();
    let watched = watching(stream, screen, me).await;
    screen.forget_fit(me);
    watched
}

/// The fit requests in what a watcher sent, leaving behind only the start
/// of one that may still be arriving. Anything else is dropped.
fn requests(said: &mut Vec<u8>) -> (Vec<(u16, u16)>, bool) {
    let mut viewed = false;
    let mut fits = Vec::new();
    let mut at = 0;
    while at < said.len() {
        if said[at] != FIT {
            viewed |= said[at] == VIEWED;
            at += 1;
            continue;
        }
        let Some(frame) = said.get(at + 1..at + 5) else {
            break;
        };
        let rows = u16::from_be_bytes([frame[0], frame[1]]);
        let cols = u16::from_be_bytes([frame[2], frame[3]]);
        if (1..=MAX_FIT).contains(&rows) && (1..=MAX_FIT).contains(&cols) {
            fits.push((rows, cols));
            at += 5;
        } else {
            at += 1;
        }
    }
    said.drain(..at);
    (fits, viewed)
}

async fn watching(stream: UnixStream, screen: &Screen, me: u64) -> anyhow::Result<()> {
    let (mut from, mut to) = stream.into_split();
    to.write_u8(WATCHING).await?;
    let mut changes = send_screen(&mut to, screen).await?;
    let mut said = [0u8; 64];
    let mut pending = Vec::new();
    loop {
        tokio::select! {
            // A watcher has nothing to say but a fit: the rest is dropped,
            // and reading also tells when it is gone.
            n = from.read(&mut said) => {
                let n = match n {
                    Ok(0) => return Ok(()),
                    Ok(n) => n,
                    // Linux reports ECONNRESET when a watcher closes its socket
                    // with unread screen bytes still in the receive buffer.
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
                        ) =>
                    {
                        return Ok(());
                    }
                    Err(err) => return Err(err.into()),
                };
                pending.extend_from_slice(&said[..n]);
                let (fits, viewed) = requests(&mut pending);
                if viewed { screen.viewed_at.store(super::observed_at(), Ordering::Release); }
                if let Some(&(rows, cols)) = fits.last() {
                    screen.ask_fit(me, rows, cols);
                }
                // Junk that never becomes a frame is not kept.
                if pending.len() > 64 {
                    pending.clear();
                }
            }
            change = changes.recv() => match change {
                Ok(Change::Size(rows, cols)) => {
                    to.write_u8(SIZE).await?;
                    to.write_u16(rows).await?;
                    to.write_u16(cols).await?;
                }
                Ok(Change::Output(bytes)) => {
                    for chunk in bytes.chunks(IO_CHUNK) {
                        to.write_u8(OUTPUT).await?;
                        to.write_u16(u16::try_from(chunk.len())?).await?;
                        to.write_all(chunk).await?;
                    }
                }
                // Too far behind to be sent what it missed: the screen as
                // it is now, and on from there.
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    changes = send_screen(&mut to, screen).await?;
                }
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            },
        }
    }
}

/// An open watch of one hosted terminal.
pub(crate) struct Watch {
    from: Box<dyn AsyncRead + Send + Unpin>,
    /// Where fit requests go ([`Fitter`]); closing it would tell the host
    /// the watcher is gone.
    to: Option<Box<dyn AsyncWrite + Unpin + Send>>,
}

/// What asks the host to fit the session to a tile.
pub(crate) struct Fitter {
    to: Box<dyn AsyncWrite + Unpin + Send>,
}

impl Fitter {
    pub(crate) async fn viewed(&mut self) -> std::io::Result<()> {
        self.to.write_u8(VIEWED).await
    }

    /// Ask for the session to be `rows` × `cols`.
    pub(crate) async fn fit(&mut self, rows: u16, cols: u16) -> std::io::Result<()> {
        let mut frame = [FIT, 0, 0, 0, 0];
        frame[1..3].copy_from_slice(&rows.to_be_bytes());
        frame[3..5].copy_from_slice(&cols.to_be_bytes());
        self.to.write_all(&frame).await
    }
}

impl Watch {
    /// Start watching the host whose watch socket is `socket`.
    pub(crate) async fn open(socket: &Path, explicit: bool) -> anyhow::Result<Self> {
        use super::diagnostics::{AttemptId, Failure, Trace, category};
        let address = explicit
            .then(|| super::viewer_address(socket).ok())
            .flatten();
        let trace = address
            .as_ref()
            .map(|(paths, _)| Trace::new(paths, AttemptId::new(), "client"));
        let result = async {
            ensure!(
                crate::testenv::confined(socket),
                "watch socket is outside the test directory"
            );
            let mut stream = open_watch_stream(socket, trace)
                .await
                .context("connect to the hosted terminal's watch socket")?;
            let reply = tokio::time::timeout(Duration::from_secs(3), stream.read_u8())
                .await
                .context(Failure("startup_reply_timeout"))?
                .map_err(|error| {
                    let reason = if error.kind() == std::io::ErrorKind::UnexpectedEof {
                        "early_eof"
                    } else {
                        "startup_reply_read_failed"
                    };
                    anyhow::Error::new(error).context(Failure(reason))
                })?;
            ensure!(reply == WATCHING, Failure("unexpected_startup_reply"));
            let (from, to) = stream.into_split();
            Ok(Self {
                from: Box::new(from),
                to: Some(Box::new(to)),
            })
        }
        .await;
        if let Some(trace) = trace {
            trace.event(
                "watch_startup",
                serde_json::json!({
                    "outcome": result.as_ref().map_or_else(category, |_| "watching"),
                }),
            );
        }
        result
    }

    pub(crate) async fn remote_viewer(
        stream: crate::remote::RemoteStream,
        receipts: bool,
    ) -> anyhow::Result<Self> {
        let (from, to) = tokio::io::split(stream);
        let mut watch = Self::remote(from).await?;
        if receipts {
            watch.to = Some(Box::new(to));
        }
        Ok(watch)
    }
    /// [`Self::remote_viewer`] over any stream of the remote terminal
    /// protocol: one this machine's daemon relays.
    pub(crate) async fn stream_viewer(
        stream: impl AsyncRead + AsyncWrite + Send + 'static,
        receipts: bool,
    ) -> anyhow::Result<Self> {
        let (from, to) = tokio::io::split(stream);
        let mut watch = Self::remote(from).await?;
        if receipts {
            watch.to = Some(Box::new(to));
        }
        Ok(watch)
    }

    pub(crate) async fn remote(
        mut stream: impl AsyncRead + Send + Unpin + 'static,
    ) -> anyhow::Result<Self> {
        ensure!(
            tokio::time::timeout(Duration::from_secs(3), stream.read_u8()).await?? == WATCHING,
            "unrecognized terminal host reply"
        );
        Ok(Self {
            from: Box::new(stream),
            to: None,
        })
    }

    /// The watch's [`Fitter`], once. Keep it as long as the watch: dropping
    /// it ends the watch.
    pub(crate) fn fitter(&mut self) -> Option<Fitter> {
        self.to.take().map(|to| Fitter { to })
    }

    /// The next thing the host says; `None` when the host is gone (the
    /// session ended).
    pub(crate) async fn next(&mut self) -> anyhow::Result<Option<Frame>> {
        read_frame(&mut self.from).await
    }
}

async fn open_watch_stream(
    socket: &Path,
    trace: Option<super::diagnostics::Trace<'_>>,
) -> anyhow::Result<UnixStream> {
    #[cfg(test)]
    if super::viewer_address(socket).is_err() {
        // The grid-input unit test uses a synthetic screen server without a bridge.
        return Ok(UnixStream::connect(socket).await?);
    }
    super::open_viewer(socket, false, trace).await
}

async fn read_frame(from: &mut (impl AsyncRead + Unpin)) -> anyhow::Result<Option<Frame>> {
    let tag = match from.read_u8().await {
        Ok(tag) => tag,
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    Ok(Some(match tag {
        SIZE => Frame::Size(from.read_u16().await?, from.read_u16().await?),
        SCREEN => {
            let n = usize::try_from(from.read_u32().await?)?;
            ensure!(n <= MAX_SCREEN, "oversized terminal screen");
            let mut state = vec![0; n];
            from.read_exact(&mut state).await?;
            Frame::Screen(state)
        }
        OUTPUT => {
            let n = usize::from(from.read_u16().await?);
            ensure!(n <= IO_CHUNK, "oversized terminal output");
            let mut bytes = vec![0; n];
            from.read_exact(&mut bytes).await?;
            Frame::Output(bytes)
        }
        _ => bail!("unknown terminal watch frame"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    use senate_host::terminal::screen::BACKLOG;
    const HISTORY: usize = 512;
    fn dimension(n: u16) -> std::num::NonZeroU16 {
        std::num::NonZeroU16::new(n).unwrap()
    }

    async fn test_pair() -> (UnixStream, UnixStream) {
        #[cfg(unix)]
        {
            UnixStream::pair().unwrap()
        }
        #[cfg(windows)]
        {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("watch.sock");
            let listener = UnixListener::bind(&sock).unwrap();
            let (server, client) = tokio::join!(listener.accept(), UnixStream::connect(&sock));
            (server.unwrap().0, client.unwrap())
        }
    }

    /// Read frames until the mirror shows `text`.
    async fn until(from: &mut UnixStream, mirror: &mut Mirror, text: &str) {
        let wait = async {
            while !mirror.screen().contents().contains(text) {
                let frame = read_frame(from).await.unwrap().expect("the host left");
                mirror.apply(&frame);
            }
        };
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .unwrap_or_else(|_| panic!("never showed {text:?}"));
    }

    #[tokio::test]
    async fn a_watch_snapshot_contains_bounded_main_screen_history() {
        let screen = Screen::new(3, 20);
        screen.output(b"historic-0\r\nhistoric-1\r\nhistoric-2\r\nlive-0\r\nlive-1\r\nlive-2");
        screen.output(b"\x1b[?1049halternate");
        let (host, mut watcher) = test_pair().await;
        let check = async {
            assert_eq!(watcher.read_u8().await.unwrap(), WATCHING);
            let mut mirror = Mirror::default();
            until(&mut watcher, &mut mirror, "alternate").await;
            assert!(mirror.screen().alternate_screen());
            assert!(!mirror.scroll(3));

            screen.output(b"\x1b[?1049l");
            until(&mut watcher, &mut mirror, "live-2").await;
            assert!(mirror.scroll(3));
            assert_eq!(
                mirror.screen().contents(),
                "historic-0\nhistoric-1\nhistoric-2"
            );

            screen.output(b"\r\nnew-output");
            until(&mut watcher, &mut mirror, "new-output").await;
            assert_eq!(mirror.screen().scrollback(), 0);
            drop(watcher);
        };
        let (result, ()) = tokio::join!(watch(host, &screen), check);
        result.unwrap();
    }

    #[tokio::test]
    async fn a_watcher_is_sent_the_screen_as_it_is_then_every_change() {
        let screen = Arc::new(Screen::new(5, 20));
        // Painted before anyone watched, in colour, the cursor left mid-line.
        screen.output(b"\x1b[2J\x1b[H\x1b[31mready\x1b[m\r\n> ");
        let (host, mut watcher) = test_pair().await;
        let serving = tokio::spawn({
            let screen = screen.clone();
            async move { watch(host, &screen).await }
        });
        assert_eq!(watcher.read_u8().await.unwrap(), WATCHING);
        let mut mirror = Mirror::default();
        until(&mut watcher, &mut mirror, "ready").await;
        assert_eq!(mirror.size(), (5, 20));
        assert_eq!(mirror.screen().contents(), "ready\n> ");
        assert_eq!(mirror.screen().cursor_position(), (1, 2));
        let cell = mirror.screen().cell(0, 0).unwrap();
        assert_eq!(cell.fgcolor(), vt100::Color::Idx(1), "colours come too");

        // What the TUI writes next, and a new size.
        screen.output(b"hello");
        until(&mut watcher, &mut mirror, "> hello").await;
        screen.resize(8, 40);
        screen.output(b"\r\nwider");
        until(&mut watcher, &mut mirror, "wider").await;
        assert_eq!(mirror.size(), (8, 40));
        assert_eq!(mirror.screen().contents(), "ready\n> hello\nwider");

        // What a watcher sends goes nowhere, and leaving ends its service.
        watcher.write_all(b"rm -rf /\r").await.unwrap();
        screen.output(b"!");
        until(&mut watcher, &mut mirror, "wider!").await;
        drop(watcher);
        serving.await.unwrap().unwrap();
        assert_eq!(
            screen.join().0.screen().contents(),
            "ready\n> hello\nwider!"
        );
    }

    fn fit_frame(rows: u16, cols: u16) -> Vec<u8> {
        let mut frame = vec![FIT];
        frame.extend_from_slice(&rows.to_be_bytes());
        frame.extend_from_slice(&cols.to_be_bytes());
        frame
    }

    #[test]
    fn watched_synchronized_frames_publish_only_on_completion_or_timeout() {
        let mut mirror = Mirror::default();
        mirror.output(b"initial");
        let mut sync = SyncFrames::default();
        assert!(!sync.apply(&mut mirror, &Frame::Output(b"\x1b[?20".to_vec())));
        assert!(!sync.apply(&mut mirror, &Frame::Output(b"26h\rpartial".to_vec())));
        assert_eq!(
            mirror.screen().rows(0, 80).next().as_deref(),
            Some("initial")
        );
        assert!(!sync.apply(&mut mirror, &Frame::Output(b" frame\x1b[?2026".to_vec())));
        assert!(sync.apply(&mut mirror, &Frame::Output(b"l".to_vec())));
        assert_eq!(
            mirror.screen().rows(0, 80).next().as_deref(),
            Some("partial frame")
        );
        assert!(sync.deadline().is_none());

        assert!(!sync.apply(
            &mut mirror,
            &Frame::Output(b"\x1b[?2026h\n\rtimeout".to_vec())
        ));
        assert!(sync.deadline().is_some());
        assert!(sync.finish(&mut mirror));
        assert_eq!(
            mirror.screen().rows(0, 80).nth(1).as_deref(),
            Some("timeout")
        );
    }

    #[test]
    fn attach_snapshot_preserves_primary_history_while_starting_in_alternate() {
        let screen = Screen::new(3, 20);
        screen.output(b"history-1\r\nhistory-2\r\nprimary-1\r\nprimary-2\r\nprimary-3");
        screen.output(b"\x1b[?1049halternate");
        let (mirror, _) = screen.join();
        let bytes = mirror.attach_snapshot();
        assert_eq!(
            bytes.windows(9).filter(|row| *row == b"history-1").count(),
            1
        );
        let mut viewer = vt100::Parser::new(dimension(3), dimension(20), HISTORY);
        viewer.process(b"shell text\r\nseparator\r\n");
        viewer.process(&bytes);
        assert!(viewer.screen().alternate_screen());
        assert_eq!(viewer.screen().contents(), "alternate");
        viewer.process(b"\x1b[?1049l");
        assert_eq!(
            viewer.screen().contents(),
            "primary-1\nprimary-2\nprimary-3"
        );
        let screen = viewer.screen_mut();
        screen.set_scrollback(screen.scrollback_len());
        assert!(
            screen
                .contents()
                .contains("shell text\nseparator\nhistory-1")
        );
        screen.set_scrollback(1);
        assert!(screen.contents().starts_with("history-2\nprimary-1"));
    }

    #[test]
    fn attach_snapshot_overrides_both_cursor_and_keypad_modes() {
        for alternate in [false, true] {
            let screen = Screen::new(3, 20);
            if alternate {
                screen.output(b"\x1b[?1049h");
            }
            let mut viewer = vt100::Parser::new(dimension(3), dimension(20), 0);
            viewer.process(b"\x1b[?1h\x1b=");
            let (mirror, _) = screen.join();
            viewer.process(&mirror.attach_snapshot());
            assert_eq!(viewer.screen().alternate_screen(), alternate);
            assert!(!viewer.screen().application_cursor());
            assert!(!viewer.screen().application_keypad());

            screen.output(b"\x1b[?1h\x1b=");
            let (mirror, _) = screen.join();
            viewer.process(&mirror.attach_snapshot());
            assert!(viewer.screen().application_cursor());
            assert!(viewer.screen().application_keypad());
        }
    }

    #[test]
    fn fit_requests_are_read_from_what_a_watcher_sends_and_the_rest_dropped() {
        let mut said = b"rm -rf /\r".to_vec();
        said.extend(fit_frame(20, 60));
        said.extend(fit_frame(0, 60)); // no such size
        said.extend(fit_frame(24, 80));
        said.extend(&fit_frame(30, 100)[..3]); // still arriving
        assert_eq!(requests(&mut said).0, [(20, 60), (24, 80)]);
        assert_eq!(said, fit_frame(30, 100)[..3]);
        said.extend(&fit_frame(30, 100)[3..]);
        assert_eq!(requests(&mut said).0, [(30, 100)]);
        assert!(said.is_empty());
    }

    /// Wait until the screen wants `size`.
    async fn wants(screen: &Screen, size: Option<(u16, u16)>) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while screen.wanted_fit() != size {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never wanted {size:?}"));
    }

    #[tokio::test]
    async fn the_latest_fit_wins_and_leaves_with_its_watcher() {
        let screen = Arc::new(Screen::new(24, 80));
        async fn open(
            screen: &Arc<Screen>,
        ) -> (tokio::task::JoinHandle<anyhow::Result<()>>, UnixStream) {
            let (host, watcher) = test_pair().await;
            let screen = screen.clone();
            (
                tokio::spawn(async move { watch(host, &screen).await }),
                watcher,
            )
        }
        let (first, mut one) = open(&screen).await;
        let (second, mut two) = open(&screen).await;
        assert_eq!(one.read_u8().await.unwrap(), WATCHING);
        assert_eq!(two.read_u8().await.unwrap(), WATCHING);
        assert_eq!(screen.wanted_fit(), None, "watching alone asks nothing");

        one.write_all(&fit_frame(20, 60)).await.unwrap();
        wants(&screen, Some((20, 60))).await;
        two.write_all(&fit_frame(12, 50)).await.unwrap();
        wants(&screen, Some((12, 50))).await;
        // The first watcher leaving takes nothing with it: the latest was
        // the second's.
        drop(one);
        first.await.unwrap().unwrap();
        assert_eq!(screen.wanted_fit(), Some((12, 50)));
        // The second leaving takes its request with it.
        drop(two);
        second.await.unwrap().unwrap();
        assert_eq!(screen.wanted_fit(), None);
    }

    #[tokio::test]
    async fn a_watcher_that_fell_behind_is_sent_the_screen_again() {
        let screen = Arc::new(Screen::new(4, 20));
        let (host, mut watcher) = test_pair().await;
        let serving = tokio::spawn({
            let screen = screen.clone();
            async move { watch(host, &screen).await }
        });
        assert_eq!(watcher.read_u8().await.unwrap(), WATCHING);
        let mut mirror = Mirror::default();
        screen.output(b"start");
        until(&mut watcher, &mut mirror, "start").await;
        // More changes than are kept for a watcher, faster than it is
        // served: each repaints the one line.
        for n in 0..BACKLOG * 4 {
            screen.output(format!("\r\x1b[Kline {n}").as_bytes());
        }
        let last = format!("line {}", BACKLOG * 4 - 1);
        until(&mut watcher, &mut mirror, &last).await;
        assert_eq!(mirror.screen().contents(), last);
        drop(watcher);
        serving.await.unwrap().unwrap();
    }

    fn screen_rows(screen: &vt100::Screen) -> Vec<String> {
        let (_, cols) = screen.size();
        screen.rows(0, cols.get()).collect()
    }

    /// Read frames until the mirror shows what the host does.
    async fn caught_up(from: &mut UnixStream, mirror: &mut Mirror, screen: &Screen) {
        let wait = async {
            while screen_rows(mirror.screen()) != screen_rows(screen.join().0.screen()) {
                let frame = read_frame(from).await.unwrap().expect("the host left");
                mirror.apply(&frame);
            }
        };
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("the watcher never caught up");
    }

    /// A frame the way agy draws one: autowrap off around each line, each
    /// line written over with `EL`, a row it holds blank stepped over
    /// with a bare line feed.
    fn agy_frame(lines: &[&str]) -> String {
        let mut frame = String::new();
        for (n, line) in lines.iter().enumerate() {
            if n > 0 {
                frame.push_str(if line.is_empty() { "\n" } else { "\r\n" });
            }
            if !line.is_empty() {
                frame.push_str(&format!("\x1b[?7l\x1b[K{line}\x1b[?7h"));
            }
        }
        frame
    }

    /// agy redraws the rows it believes changed and steps over the rest.
    /// One line it draws past the right margin, with autowrap off, must
    /// overwrite the last column as on a real terminal: wrapped onto a row
    /// agy never drew, it moved everything after it a row down, and every
    /// row stepped over kept the line above it: `H H`, `B1 B1`, until agy
    /// next repainted the whole screen.
    #[tokio::test]
    async fn a_line_drawn_past_the_margin_with_autowrap_off_repeats_no_rows() {
        let lines = [
            "  S summary",
            "",
            "  H heading",
            "",
            "  B1 first",
            "  B2 same",
            "  B2 same",
            "> ",
        ];
        let screen = Screen::new(8, 20);
        screen.output(format!("\x1b[H\x1b[2J{}", agy_frame(&lines)).as_bytes());
        let (host, mut watcher) = test_pair().await;
        let check = async {
            assert_eq!(watcher.read_u8().await.unwrap(), WATCHING);
            let mut mirror = Mirror::default();
            until(&mut watcher, &mut mirror, "B1 first").await;
            // The summary grew one column past a 20-column screen.
            let mut redraw = lines;
            redraw[0] = "  S summary is longer";
            screen.output(
                format!("\x1b[?2026h\r\x1b[7A{}\x1b[?2026l", agy_frame(&redraw)).as_bytes(),
            );
            caught_up(&mut watcher, &mut mirror, &screen).await;
            let mut expected = lines.map(str::to_owned);
            expected[0] = "  S summary is longr".to_owned();
            assert_eq!(screen_rows(screen.join().0.screen()), expected);
            assert_eq!(screen_rows(mirror.screen()), expected);
            assert_eq!(screen.join().0.screen().cursor_position(), (7, 2));
            drop(watcher);
        };
        let (result, ()) = tokio::join!(watch(host, &screen), check);
        result.unwrap();
    }

    /// A watcher can join while the TUI has autowrap off, in the middle of
    /// a line: it is told so with the screen.
    #[tokio::test]
    async fn a_watcher_joining_while_autowrap_is_off_is_told_so() {
        let screen = Screen::new(3, 20);
        screen.output(b"\x1b[?7labc");
        let (host, mut watcher) = test_pair().await;
        let check = async {
            assert_eq!(watcher.read_u8().await.unwrap(), WATCHING);
            let mut mirror = Mirror::default();
            until(&mut watcher, &mut mirror, "abc").await;
            screen.output(b"defghijklmnopqrstuvwxyz\x1b[?7h");
            until(&mut watcher, &mut mirror, "z").await;
            assert_eq!(
                screen_rows(mirror.screen()),
                ["abcdefghijklmnopqrsz", "", ""]
            );
            assert_eq!(
                screen_rows(mirror.screen()),
                screen_rows(screen.join().0.screen())
            );
            // A terminal that attaches now is told too, and only then.
            screen.output(b"\x1b[?7l");
            let (joined, _) = screen.join();
            assert!(joined.attach_snapshot().ends_with(b"\x1b[?7l"));
            screen.output(b"\x1b[?7h");
            let (joined, _) = screen.join();
            assert!(!joined.attach_snapshot().ends_with(b"\x1b[?7l"));
            // Emit a visible sentinel and wait for it so the named pipe has
            // flushed both autowrap frames before dropping `watcher`.
            screen.output(b"done");
            until(&mut watcher, &mut mirror, "done").await;
            drop(watcher);
        };
        let (result, ()) = tokio::join!(watch(host, &screen), check);
        result.unwrap();
    }

    #[test]
    fn resync_snapshot_repaints_live_screen_without_duplicating_scrollback() {
        let screen = Screen::new(3, 20);
        screen.output(b"old-1\r\nold-2\r\nold-3\r\nlive-1\r\nlive-2\r\nlive-3");
        let (mirror, _) = screen.join();
        let bytes = mirror.resync_snapshot();

        // Simulate a viewer that already had history and was cut off mid-CSI
        // before receiving CAN + resync_snapshot().
        let mut viewer = vt100::Parser::new(dimension(3), dimension(20), 100);
        viewer.process(b"kept-1\r\nkept-2\r\nkept-3\r\nstale-a\r\nstale-b\r\nstale-c\x1b[38;2;");
        viewer.process(b"\x18");
        viewer.process(&bytes);
        assert_eq!(screen_rows(viewer.screen()), ["live-1", "live-2", "live-3"]);
        // Existing scrollback is preserved without pushing old-1..old-3 again.
        assert_eq!(viewer.screen().scrollback_len(), 3);
        assert!(!bytes.windows(5).any(|w| w == b"old-1"));

        // Alternate screen resync switches back into alternate and hides cursor
        // when the TUI hid it.
        screen.output(b"\x1b[?1049h\x1b[?25lalt-row");
        let (mirror, _) = screen.join();
        viewer.process(&mirror.resync_snapshot());
        assert!(viewer.screen().alternate_screen());
        assert!(viewer.screen().hide_cursor());
        assert_eq!(screen_rows(viewer.screen())[0], "alt-row");
    }
}
