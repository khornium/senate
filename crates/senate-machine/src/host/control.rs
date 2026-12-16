//! Stop, wake and prompt requests use a private socket so they can reach
//! a host with a viewer.

use std::io;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use crate::local::{Listener as UnixListener, Stream as UnixStream};
use senate_core::{EventId, NewEvent};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, BufReader};

use super::directory;
use super::prompt::{self, NoChoice, PermissionChoice};
use super::{Tty, VIEWER_IDLE_NS, Viewer, ViewerActivity, accept, input, observed_at};
use crate::ipc::{self, IpcError, codes};
use crate::paths::Paths;
use crate::state::Store;

const ATTENDED: u8 = 0;
const ACCEPTED: u8 = 1;
// The host checked attendance. The daemon may now interrupt the Codex turn.
const READY_FOR_INTERRUPT: u8 = 11;
const COMMIT_STOP: u8 = 12;
const INTERRUPT_LIMIT: Duration = Duration::from_secs(4);
const STOPPED: u8 = 1;
const FAILED: u8 = 2;
const END_UNCONFIRMED: u8 = 3;
const HANDSHAKE: Duration = Duration::from_secs(2);
/// The wake replies.
const NUDGED: u8 = 4;
const TYPED_RECENTLY: u8 = 5;
const DRAFT_PENDING: u8 = 6;
const PROMPT_SHOWN: u8 = 16;
const TUI_BUSY: u8 = 17;
/// A `continue_api_drop` request saw the error banner was no longer on screen.
const DROP_GONE: u8 = 18;

/// The one line a host types into an idle hosted session when something
/// waits for it unseen: Senate's own fixed text, never anything a peer
/// wrote. The runtime's own prompt hook then takes what waits, as at any
/// prompt a person types: agy's PreInvocation and Claude Code's
/// UserPromptSubmit hand it over, and Codex's starts the push again.
pub(crate) const WAKE_LINE: &str = "[senate] new messages";
/// The fixed Senate line typed into an idle hosted Claude session after a
/// transient mid-response API disconnect, so an interrupted turn can resume
/// without manual intervention. Never carries peer text.
pub(crate) const CONTINUE_LINE: &str =
    "[senate] API connection was lost mid-response. Please continue from where you left off.";
/// Between the line's text and its Enter: sent together, a TUI can take
/// the pair as a paste and the Enter as a newline in it.
const WAKE_ENTER_DELAY: Duration = Duration::from_millis(150);

/// The find replies.
const FOUND: u8 = 13;
const NO_VIEWER: u8 = 14;
const DIALOG_SHOWN: u8 = 15;

#[derive(Deserialize)]
struct CheckPermissionRequest {
    #[serde(rename = "check_permission")]
    _check_permission: CheckPermissionParams,
}

#[derive(Deserialize)]
struct CheckPermissionParams {}

/// Make the attached terminal ring and flash its title, so a person finds
/// the panel that holds the session.
#[derive(Serialize, Deserialize)]
struct FindRequest {
    find: FindParams,
}

#[derive(Serialize, Deserialize)]
struct FindParams {}

/// The answer replies.
const ANSWERED: u8 = 7;
const NO_DIALOG: u8 = 8;
const NO_OPTION: u8 = 9;
const UNCHANGED: u8 = 10;
/// How long the TUI has to redraw after the key that answers its dialog.
const ANSWER_SETTLE: Duration = Duration::from_secs(3);

/// Type the key of `answer` into the Claude Code permission dialog on the
/// screen ([`prompt::permission_key`]); nothing when there is none.
#[derive(Serialize, Deserialize)]
struct AnswerRequest {
    answer: PermissionChoice,
}

/// Why a host typed no answer, or what came of the one it typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    /// The key was typed and the TUI redrew.
    Answered,
    /// The screen shows no permission dialog.
    NoDialog,
    /// The dialog has no option for this choice.
    NoOption,
    /// The key was typed, but the screen did not change.
    Unchanged,
}

#[derive(Serialize, Deserialize)]
struct StopRequest {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    idle_only: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    prepare_interrupt: bool,
    force: bool,
    unconfirmed_audit: NewEvent,
}

/// Type [`WAKE_LINE`] if the terminal has been quiet for `quiet_ms` and
/// shows no prompt and no draft ([`wake_once`]).
#[derive(Serialize, Deserialize)]
struct WakeRequest {
    wake: WakeParams,
}

/// What a host from before [`WakeRequest`] takes: the same line, without
/// the check that its TUI is quiet. Asked only of an agy, which had it.
#[derive(Serialize, Deserialize)]
struct NudgeRequest {
    nudge: WakeParams,
}

#[derive(Serialize, Deserialize)]
struct WakeParams {
    quiet_ms: u64,
}

/// Type [`CONTINUE_LINE`] into an idle hosted Claude session after a transient
/// mid-response API disconnect, applying the same safety guards as [`WakeRequest`].
#[derive(Serialize, Deserialize)]
struct ContinueApiDropRequest {
    continue_api_drop: ContinueApiDropParams,
}

#[derive(Serialize, Deserialize)]
struct ContinueApiDropParams {
    quiet_ms: u64,
    #[serde(default)]
    require_screen_error: bool,
}

/// What a [`continue_api_drop`] request came to. Only [`ContinueDrop::Typed`]
/// typed anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContinueDrop {
    /// [`CONTINUE_LINE`] was typed and submitted.
    Typed,
    /// Someone typed in the terminal lately; ask again after this long.
    Typing(Duration),
    /// A viewer left an unsubmitted draft in the prompt.
    Draft,
    /// The screen shows a prompt, choice menu, or auth dialog.
    Prompt,
    /// The TUI wrote to its terminal lately: a turn is running.
    Busy(Duration),
    /// The required API-error banner is no longer on screen.
    Gone,
    /// The host is from before `continue_api_drop`.
    Unsupported,
}

/// What a wake request came to. Only [`Wake::Typed`] typed anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wake {
    /// The line was typed.
    Typed,
    /// Someone typed in the terminal lately; ask again after this long.
    Typing(Duration),
    /// A viewer left a line typed but not submitted in the prompt: the
    /// line would be appended to it and submit it.
    Draft,
    /// The screen shows a prompt or a choice: a key typed there would
    /// answer it.
    Prompt,
    /// The TUI wrote to its terminal lately: a turn is running. Ask again
    /// after this long.
    Busy(Duration),
    /// The host is from before the wake request and its runtime never had
    /// the older one.
    Unsupported,
}

fn socket(paths: &Paths, id: &EventId) -> PathBuf {
    directory(paths, id).join("ctl")
}

pub(super) fn listen(paths: &Paths, id: &EventId) -> io::Result<UnixListener> {
    let path = socket(paths, id);
    let listener = UnixListener::bind(&path)?;
    crate::fsmode::set_mode(&path, 0o600)?;
    Ok(listener)
}

/// Serves nudges until a stop request is accepted, and returns its stream.
pub(super) async fn next_stop(
    listener: &UnixListener,
    viewer: &Mutex<Viewer>,
    tty: &Tty,
    paths: &Paths,
    host: &EventId,
    admission: &super::Admission,
) -> UnixStream {
    loop {
        let mut stream = accept(listener).await;
        if !admission.is_daemon(&stream, host).await {
            tracing::warn!(%host, "refused a terminal control request from an unverified daemon peer");
            continue;
        }
        let Ok(Ok(Some(line))) =
            tokio::time::timeout(HANDSHAKE, ipc::read_line(&mut BufReader::new(&mut stream))).await
        else {
            continue;
        };
        if try_grant_viewer(&line, &mut stream, admission, host).await {
            continue;
        }
        if line == r#"{"protocol_probe":true}"# {
            let _ = stream.write_u8(1).await;
            continue;
        }
        if let Ok(WakeRequest { wake }) = serde_json::from_str::<WakeRequest>(&line) {
            wake_once(
                &mut stream,
                viewer,
                tty,
                Duration::from_millis(wake.quiet_ms),
                observed_at,
            )
            .await;
            continue;
        }
        if let Ok(ContinueApiDropRequest { continue_api_drop }) =
            serde_json::from_str::<ContinueApiDropRequest>(&line)
        {
            continue_api_drop_once(
                &mut stream,
                viewer,
                tty,
                Duration::from_millis(continue_api_drop.quiet_ms),
                continue_api_drop.require_screen_error,
                observed_at,
            )
            .await;
            continue;
        }
        if let Ok(AnswerRequest { answer }) = serde_json::from_str::<AnswerRequest>(&line) {
            answer_once(&mut stream, tty, answer).await;
            continue;
        }
        if serde_json::from_str::<CheckPermissionRequest>(&line).is_ok() {
            let shown = prompt::permission_key(&tty.screen.rows(), PermissionChoice::Once).is_ok();
            let _ = stream
                .write_u8(if shown { DIALOG_SHOWN } else { NO_DIALOG })
                .await;
            continue;
        }
        if serde_json::from_str::<FindRequest>(&line).is_ok() {
            let attached = tty.attached.load(std::sync::atomic::Ordering::Acquire);
            if attached {
                tty.find.notify_one();
            }
            let _ = stream
                .write_u8(if attached { FOUND } else { NO_VIEWER })
                .await;
            continue;
        }
        let Ok(request) = serde_json::from_str::<StopRequest>(&line) else {
            continue;
        };
        let attended = Viewer::lock(viewer)
            .activity
            .unattended_since(observed_at())
            .is_none();
        if attended && !request.force {
            let _ = stream.write_u8(ATTENDED).await;
            continue;
        }
        if request.prepare_interrupt {
            if stream.write_u8(READY_FOR_INTERRUPT).await.is_err() {
                continue;
            }
            // A failed interrupt or a disconnected daemon leaves the host running.
            if !matches!(
                tokio::time::timeout(INTERRUPT_LIMIT + HANDSHAKE, stream.read_u8()).await,
                Ok(Ok(COMMIT_STOP))
            ) {
                continue;
            }
        }
        // Recheck in the host after the daemon's Codex round trip. A
        // viewer can have attached or typed since the original preflight.
        if request.idle_only {
            let busy = {
                let v = Viewer::lock(viewer);
                v.activity.attached || v.draft.pending() || v.activity.draft
            };
            if busy
                || prompt_on_screen(tty)
                || tty.screen.program().is_some_and(|p| {
                    matches!(
                        p.state,
                        super::evidence::Program::Working | super::evidence::Program::Blocked
                    )
                })
            {
                let _ = stream.write_u8(ATTENDED).await;
                continue;
            }
        }
        if let Err(error) =
            Store::accept_host_stop(&paths.state_db(), host, &request.unconfirmed_audit)
        {
            tracing::warn!(%error, %host, "recording an accepted terminal stop");
            let _ = stream.write_u8(FAILED).await;
            continue;
        }
        // The durable row commits the stop. A disconnected daemon cannot
        // cancel it or lose its audit after this point.
        let _ = stream.write_u8(ACCEPTED).await;
        return stream;
    }
}

pub(crate) async fn refresh_daemon_identity(paths: &Paths, id: &EventId) {
    let _ = tokio::time::timeout(Duration::from_millis(300), async {
        let mut stream = UnixStream::connect(socket(paths, id)).await?;
        stream.write_all(b"{\"protocol_probe\":true}\n").await?;
        stream.read_u8().await
    })
    .await;
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GrantViewer {
    viewer: super::ViewTicket,
}

pub(super) async fn try_grant_viewer(
    line: &str,
    stream: &mut UnixStream,
    admission: &super::Admission,
    host: &EventId,
) -> bool {
    let Ok(GrantViewer { viewer }) = serde_json::from_str(line) else {
        return false;
    };
    let attempt_id = viewer.attempt_id;
    let accepted = admission.grant(viewer);
    if let Some(id) = attempt_id {
        super::diagnostics::Trace::new(&admission.paths, id, "host").event(
            "ticket",
            serde_json::json!({"host": host, "accepted": accepted}),
        );
    }
    let _ = stream.write_u8(u8::from(accepted)).await;
    true
}

pub(crate) async fn grant_viewer(
    paths: &Paths,
    host: &EventId,
    peer: u32,
    writable: bool,
    attempt_id: Option<super::diagnostics::AttemptId>,
) -> Result<String, IpcError> {
    let peer = crate::kernel_process::inspect(peer)
        .and_then(|process| crate::kernel_process::BoundProcess::capture(process.identity))
        .map_err(IpcError::internal)?;
    let mut nonce = [0u8; 32];
    getrandom::fill(&mut nonce).map_err(IpcError::internal)?;
    let nonce = hex::encode(nonce);
    let mut frame = serde_json::to_vec(&GrantViewer {
        viewer: super::ViewTicket {
            peer,
            writable,
            nonce: nonce.clone(),
            attempt_id,
        },
    })
    .map_err(IpcError::internal)?;
    frame.push(b'\n');
    tokio::time::timeout(HANDSHAKE, async {
        let mut stream = UnixStream::connect(socket(paths, host)).await?;
        stream.write_all(&frame).await?;
        stream.read_u8().await
    })
    .await
    .map_err(|error| IpcError::new(codes::VIEWER_HOST_UNREACHABLE, error.to_string()))?
    .map_err(|error| IpcError::new(codes::VIEWER_HOST_UNREACHABLE, error.to_string()))
    .and_then(|accepted| {
        if accepted == 1 {
            Ok(nonce)
        } else {
            Err(IpcError::bad_request(
                "The terminal host declined the viewer",
            ))
        }
    })
}

/// Whether the screen shows something a typed Enter would answer: a
/// prompt or choice as [`prompt::looks_like_prompt`] sees it, or a choice
/// whose options are spread out by long descriptions.
fn prompt_on_screen(tty: &Tty) -> bool {
    if tty
        .screen
        .program()
        .is_some_and(|report| report.state == super::evidence::Program::Blocked)
    {
        return true;
    }
    let rows = tty.screen.rows();
    prompt::looks_like_prompt(&rows) || prompt::may_be_choice(&rows)
}

/// Type the wake line into the TUI, and only into one that sits idle at
/// its own prompt. It is never typed onto a line a viewer left unsubmitted,
/// into a prompt or a choice on the screen (the key would answer it),
/// within `quiet` of a viewer typing, or within `quiet` of the TUI writing
/// to its terminal (a turn is running: [`super::activity`]). A watcher
/// records no input, so watching never holds a wake back.
async fn wake_once(
    stream: &mut UnixStream,
    viewer: &Mutex<Viewer>,
    tty: &Tty,
    quiet: Duration,
    now: impl FnOnce() -> u64,
) {
    type_line_once(stream, viewer, tty, quiet, WAKE_LINE, false, now).await;
}

/// Type [`CONTINUE_LINE`] into an idle hosted Claude session after a transient
/// mid-response API disconnect, holding the same safety guards as [`wake_once`]
/// and (when `require_screen_error` is set) re-verifying under the write lock
/// that the error banner is still on screen.
async fn continue_api_drop_once(
    stream: &mut UnixStream,
    viewer: &Mutex<Viewer>,
    tty: &Tty,
    quiet: Duration,
    require_screen_error: bool,
    now: impl FnOnce() -> u64,
) {
    type_line_once(
        stream,
        viewer,
        tty,
        quiet,
        CONTINUE_LINE,
        require_screen_error,
        now,
    )
    .await;
}

/// Whether a draft keeps a fixed line out of the input. A counted draft
/// always does, and so does any draft while a person sits at the terminal
/// or typed there within [`VIEWER_IDLE_NS`]. A draft whose length the host
/// lost track of (a paste, cursor movement, a completion) at a terminal
/// nobody has sat at since stops holding: left alone it would keep every
/// wake out for good.
fn holds_the_line(draft: &input::Draft, activity: &ViewerActivity, now: u64) -> bool {
    if !draft.pending() {
        return false;
    }
    let abandoned = draft.uncertain()
        && !activity.attended(now)
        && now.saturating_sub(activity.input_at) >= VIEWER_IDLE_NS;
    !abandoned
}

async fn type_line_once(
    stream: &mut UnixStream,
    viewer: &Mutex<Viewer>,
    tty: &Tty,
    quiet: Duration,
    line: &'static str,
    require_screen_error: bool,
    now: impl FnOnce() -> u64,
) {
    // Check the draft in the same order as viewer writes. Keep the lock
    // through Enter so no viewer input can become part of the line.
    let mut write = tty.write.lock().await;
    let now = now();
    let (input_at, draft) = {
        let viewer = Viewer::lock(viewer);
        (
            viewer.activity.input_at,
            holds_the_line(&viewer.draft, &viewer.activity, now),
        )
    };
    if draft {
        drop(write);
        let _ = stream.write_u8(DRAFT_PENDING).await;
        return;
    }
    if prompt_on_screen(tty) {
        drop(write);
        let _ = stream.write_u8(PROMPT_SHOWN).await;
        return;
    }
    if require_screen_error && prompt::looks_like_api_drop(&tty.screen.rows()).is_none() {
        drop(write);
        let _ = stream.write_u8(DROP_GONE).await;
        return;
    }
    let quiet_ns = u64::try_from(quiet.as_nanos()).unwrap_or(u64::MAX);
    let remaining = |since: u64| {
        let since = now.saturating_sub(since);
        (since < quiet_ns).then(|| Duration::from_nanos(quiet_ns - since))
    };
    let wait = match remaining(input_at).filter(|_| input_at > 0) {
        Some(wait) => Some((TYPED_RECENTLY, wait)),
        None => match tty.screen.program().map(|report| report.state) {
            Some(
                super::evidence::Program::Idle
                | super::evidence::Program::Done
                | super::evidence::Program::Error,
            ) => None,
            Some(super::evidence::Program::Working) => Some((TUI_BUSY, quiet)),
            Some(super::evidence::Program::Blocked) => None,
            None => remaining(tty.screen.last_output()).map(|wait| (TUI_BUSY, wait)),
        },
    };
    if let Some((why, wait)) = wait {
        drop(write);
        let mut reply = vec![why];
        reply.extend_from_slice(
            &u64::try_from(wait.as_millis())
                .unwrap_or(u64::MAX)
                .to_be_bytes(),
        );
        let _ = stream.write_all(&reply).await;
        return;
    }
    // A dialog may come up while the line waits for its Enter (a
    // background task asking permission): look again, and leave the
    // Enter out if one did, since it would pick the dialog's first option.
    let typed = async {
        write.write_all(line.as_bytes()).await?;
        tokio::time::sleep(WAKE_ENTER_DELAY).await;
        if prompt_on_screen(tty) {
            return Ok(PROMPT_SHOWN);
        }
        write.write_all(b"\r").await.map(|()| NUDGED)
    }
    .await;
    if matches!(typed, Ok(NUDGED)) {
        // Its Enter submitted the input line, whatever was left on it.
        let mut viewer = Viewer::lock(viewer);
        viewer.draft.submitted();
        if viewer.activity.draft {
            viewer.activity.draft = false;
            viewer.dirty = true;
        }
    }
    drop(write);
    match typed {
        Ok(code) => {
            let _ = stream.write_u8(code).await;
        }
        Err(error) => {
            tracing::warn!(%error, "typing a fixed Senate line into the coding TUI");
            let _ = stream.write_u8(FAILED).await;
        }
    }
}

/// Type the key that makes `choice` in the permission dialog on screen, as
/// a person at the terminal would, and wait for the TUI to redraw. Never
/// types when the screen shows no such dialog or option.
async fn answer_once(stream: &mut UnixStream, tty: &Tty, choice: PermissionChoice) {
    let before = tty.screen.rows();
    let key = match prompt::permission_key(&before, choice) {
        Ok(key) => key,
        Err(NoChoice::NotShown) => {
            let _ = stream.write_u8(NO_DIALOG).await;
            return;
        }
        Err(NoChoice::NoOption) => {
            let _ = stream.write_u8(NO_OPTION).await;
            return;
        }
    };
    let mut buf = [0; 4];
    let typed = tty
        .write
        .lock()
        .await
        .write_all(key.encode_utf8(&mut buf).as_bytes())
        .await;
    if let Err(error) = typed {
        tracing::warn!(%error, "typing a permission answer into the coding TUI");
        let _ = stream.write_u8(FAILED).await;
        return;
    }
    let deadline = tokio::time::Instant::now() + ANSWER_SETTLE;
    let reply = loop {
        if tty.screen.rows() != before {
            break ANSWERED;
        }
        if tokio::time::Instant::now() >= deadline {
            break UNCHANGED;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let _ = stream.write_u8(reply).await;
}

/// Read the current screen without typing. A host that cannot report its
/// screen, including an older host, gives no evidence either way.
pub(crate) async fn permission_shown(paths: &Paths, id: &EventId) -> Option<bool> {
    tokio::time::timeout(HANDSHAKE, async {
        let mut stream = UnixStream::connect(socket(paths, id)).await.ok()?;
        stream
            .write_all(b"{\"check_permission\":{}}\n")
            .await
            .ok()?;
        match stream.read_u8().await.ok()? {
            DIALOG_SHOWN => Some(true),
            NO_DIALOG => Some(false),
            _ => None,
        }
    })
    .await
    .ok()
    .flatten()
}

/// Ask host `id` to answer the Claude Code permission dialog on its screen.
pub(crate) async fn answer(
    paths: &Paths,
    id: &EventId,
    choice: PermissionChoice,
) -> Result<Answer, IpcError> {
    let mut payload =
        serde_json::to_vec(&AnswerRequest { answer: choice }).map_err(IpcError::internal)?;
    payload.push(b'\n');
    tokio::time::timeout(HANDSHAKE + ANSWER_SETTLE, async {
        let mut stream = UnixStream::connect(socket(paths, id))
            .await
            .map_err(IpcError::internal)?;
        stream
            .write_all(&payload)
            .await
            .map_err(IpcError::internal)?;
        match stream.read_u8().await {
            Ok(ANSWERED) => Ok(Answer::Answered),
            Ok(NO_DIALOG) => Ok(Answer::NoDialog),
            Ok(NO_OPTION) => Ok(Answer::NoOption),
            Ok(UNCHANGED) => Ok(Answer::Unchanged),
            Ok(_) => Err(IpcError::internal("the host could not type the answer")),
            Err(error) => Err(IpcError::internal(format!(
                "the host did not answer: {error}"
            ))),
        }
    })
    .await
    .map_err(|_| IpcError::internal("timed out waiting for the terminal host to answer"))?
}

/// Ask host `id` to make its attached terminal ring and flash its title:
/// whether a terminal is attached to it.
pub(crate) async fn find(paths: &Paths, id: &EventId) -> Result<bool, IpcError> {
    let mut payload = serde_json::to_vec(&FindRequest {
        find: FindParams {},
    })
    .map_err(IpcError::internal)?;
    payload.push(b'\n');
    tokio::time::timeout(HANDSHAKE, async {
        let mut stream = UnixStream::connect(socket(paths, id))
            .await
            .map_err(IpcError::internal)?;
        stream
            .write_all(&payload)
            .await
            .map_err(IpcError::internal)?;
        match stream.read_u8().await {
            Ok(FOUND) => Ok(true),
            Ok(NO_VIEWER) => Ok(false),
            // A host from before `find` closes the connection.
            _ => Err(IpcError::bad_request(
                "this terminal host is older than `senate session find`; it cannot ring its terminal",
            )),
        }
    })
    .await
    .map_err(|_| IpcError::internal("timed out waiting for the terminal host"))?
}

/// Ask host `id` to type the wake line into its TUI if it sits idle
/// ([`wake_once`]): quiet for `quiet`, no draft, no prompt. A host from
/// before the request closes the connection without a word; `older` then
/// asks it the way it knows, which only an agy's host does.
pub(crate) async fn wake(
    paths: &Paths,
    id: &EventId,
    quiet: Duration,
    older: bool,
) -> Result<Wake, IpcError> {
    let params = || WakeParams {
        quiet_ms: u64::try_from(quiet.as_millis()).unwrap_or(u64::MAX),
    };
    let payload =
        serde_json::to_vec(&WakeRequest { wake: params() }).map_err(IpcError::internal)?;
    match ask_to_wake(paths, id, payload).await? {
        Wake::Unsupported if older => {
            let payload = serde_json::to_vec(&NudgeRequest { nudge: params() })
                .map_err(IpcError::internal)?;
            ask_to_wake(paths, id, payload).await
        }
        wake => Ok(wake),
    }
}

async fn ask_to_wake(paths: &Paths, id: &EventId, mut payload: Vec<u8>) -> Result<Wake, IpcError> {
    payload.push(b'\n');
    tokio::time::timeout(HANDSHAKE, async {
        let mut stream = UnixStream::connect(socket(paths, id))
            .await
            .map_err(IpcError::internal)?;
        stream
            .write_all(&payload)
            .await
            .map_err(IpcError::internal)?;
        match stream.read_u8().await {
            Ok(NUDGED) => Ok(Wake::Typed),
            Ok(DRAFT_PENDING) => Ok(Wake::Draft),
            Ok(PROMPT_SHOWN) => Ok(Wake::Prompt),
            Ok(why @ (TYPED_RECENTLY | TUI_BUSY)) => {
                let ms = stream.read_u64().await.map_err(IpcError::internal)?;
                let wait = Duration::from_millis(ms);
                Ok(if why == TUI_BUSY {
                    Wake::Busy(wait)
                } else {
                    Wake::Typing(wait)
                })
            }
            Ok(_) => Err(IpcError::internal("the host could not type the wake line")),
            // A request the host does not know: it reads the next one.
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(Wake::Unsupported),
            Err(error) => Err(IpcError::internal(format!(
                "the host did not answer the wake request: {error}"
            ))),
        }
    })
    .await
    .map_err(|_| IpcError::internal("timed out waiting for the terminal host to wake its TUI"))?
}

/// Ask host `id` to type [`CONTINUE_LINE`] into its idle Claude TUI after a
/// transient mid-response API disconnect.
pub(crate) async fn continue_api_drop(
    paths: &Paths,
    id: &EventId,
    quiet: Duration,
    require_screen_error: bool,
) -> Result<ContinueDrop, IpcError> {
    let mut payload = serde_json::to_vec(&ContinueApiDropRequest {
        continue_api_drop: ContinueApiDropParams {
            quiet_ms: u64::try_from(quiet.as_millis()).unwrap_or(u64::MAX),
            require_screen_error,
        },
    })
    .map_err(IpcError::internal)?;
    payload.push(b'\n');
    tokio::time::timeout(HANDSHAKE, async {
        let mut stream = UnixStream::connect(socket(paths, id))
            .await
            .map_err(IpcError::internal)?;
        stream
            .write_all(&payload)
            .await
            .map_err(IpcError::internal)?;
        match stream.read_u8().await {
            Ok(NUDGED) => Ok(ContinueDrop::Typed),
            Ok(DRAFT_PENDING) => Ok(ContinueDrop::Draft),
            Ok(PROMPT_SHOWN) => Ok(ContinueDrop::Prompt),
            Ok(DROP_GONE) => Ok(ContinueDrop::Gone),
            Ok(why @ (TYPED_RECENTLY | TUI_BUSY)) => {
                let ms = stream.read_u64().await.map_err(IpcError::internal)?;
                let wait = Duration::from_millis(ms);
                Ok(if why == TUI_BUSY {
                    ContinueDrop::Busy(wait)
                } else {
                    ContinueDrop::Typing(wait)
                })
            }
            Ok(_) => Err(IpcError::internal(
                "the host could not type the continue line",
            )),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                Ok(ContinueDrop::Unsupported)
            }
            Err(error) => Err(IpcError::internal(format!(
                "the host did not answer the continue request: {error}"
            ))),
        }
    })
    .await
    .map_err(|_| {
        IpcError::internal("timed out waiting for the terminal host to continue its TUI")
    })?
}

/// Release the session binding guard after this acknowledgement, before the
/// host sends its normal HostedSessionEnd request back to the daemon.
pub(crate) async fn begin_stop(
    paths: &Paths,
    id: &EventId,
    force: bool,
    unconfirmed_audit: NewEvent,
    codex: Option<(&crate::delivery::codex::Transport, &str)>,
    idle_only: bool,
) -> Result<UnixStream, IpcError> {
    let mut payload = serde_json::to_vec(&StopRequest {
        idle_only,
        prepare_interrupt: codex.is_some(),
        force,
        unconfirmed_audit,
    })
    .map_err(IpcError::internal)?;
    payload.push(b'\n');
    let (mut stream, first) = tokio::time::timeout(HANDSHAKE, async {
        let mut stream = UnixStream::connect(socket(paths, id)).await.map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                IpcError::bad_request("the host's stop socket is unavailable. If it was started before this update, attach and exit the terminal")
            } else {
                IpcError::internal(error)
            }
        })?;
        stream.write_all(&payload).await.map_err(IpcError::internal)?;
        let first = stream.read_u8().await.map_err(IpcError::internal)?;
        Ok::<_, IpcError>((stream, first))
    }).await.map_err(|_| IpcError::internal("timed out waiting for the terminal host to accept stop"))??;
    if let Some((transport, thread)) = codex
        && matches!(first, READY_FOR_INTERRUPT | ACCEPTED)
    {
        // Hosts from before the handshake already committed on ACCEPTED. Still
        // interrupt their shared thread before reporting a successful stop.
        let interrupt = async {
            use crate::delivery::codex::ThreadState;
            let mut server = crate::delivery::codex::AppServer::connect(transport).await?;
            if idle_only {
                // An unforced restart must not interrupt a turn that began
                // after preflight. A dropped stream cancels a staged stop.
                return server
                    .thread_state(thread)
                    .await
                    .map(|state| matches!(state, ThreadState::Idle | ThreadState::NotLoaded));
            }
            server.interrupt_for_stop(thread).await.map(|()| true)
        };
        let ready = tokio::time::timeout(INTERRUPT_LIMIT, interrupt)
            .await
            .map_err(|_| {
                IpcError::internal(format!(
                    "timed out waiting for Codex thread {thread} to stop"
                ))
            })?
            .map_err(|e| {
                IpcError::internal(format!(
                    "could not confirm Codex thread {thread} stopped: {e}"
                ))
            })?;
        if !ready {
            return Err(IpcError::bad_request(
                "Codex started a turn before restart could stop the host. Use --force to interrupt it.",
            ));
        }
    }
    let reply = if first == READY_FOR_INTERRUPT && codex.is_some() {
        stream
            .write_u8(COMMIT_STOP)
            .await
            .map_err(IpcError::internal)?;
        tokio::time::timeout(HANDSHAKE, stream.read_u8())
            .await
            .map_err(|_| IpcError::internal("the terminal host did not commit stop in time"))?
    } else {
        Ok(first)
    };
    match reply {
        Ok(ACCEPTED) => Ok(stream),
        Ok(ATTENDED) => Err(IpcError::bad_request(
            "a viewer is attending this terminal. Ask them to detach or have the operator run senate session stop --force",
        )),
        Ok(FAILED) => Err(IpcError::internal(
            "the terminal host could not record the stop request",
        )),
        Ok(_) => Err(IpcError::internal("the host sent an invalid stop reply")),
        Err(error) => Err(IpcError::internal(format!(
            "the host did not acknowledge the stop: {error}"
        ))),
    }
}

pub(super) async fn acknowledge(mut stream: UnixStream, stopped: bool, recorded: bool) {
    let reply = match (stopped, recorded) {
        (false, _) => FAILED,
        (true, false) => END_UNCONFIRMED,
        (true, true) => STOPPED,
    };
    let _ = stream.write_u8(reply).await;
}

/// Returns whether the usual host-end request was acknowledged by the bridge.
pub(crate) async fn wait_stopped(mut stream: UnixStream) -> Result<bool, IpcError> {
    match tokio::time::timeout(Duration::from_secs(8), stream.read_u8()).await {
        Ok(Ok(STOPPED)) => Ok(true),
        Ok(Ok(END_UNCONFIRMED)) => Ok(false),
        Ok(Ok(FAILED)) => Err(IpcError::internal(
            "the terminal host could not stop its process group",
        )),
        _ => Err(IpcError::new(
            codes::INTERNAL,
            "the terminal host did not confirm shutdown",
        )),
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::io::Read as _;

    use super::*;
    use crate::host::{ViewerActivity, emulation::Scheme, forward_keys, input};

    /// What a wake request's reply says, as the daemon reads it.
    async fn reply(client: &mut UnixStream) -> anyhow::Result<(u8, Option<u64>)> {
        let code = client.read_u8().await?;
        let wait = match code {
            TYPED_RECENTLY | TUI_BUSY => Some(client.read_u64().await?),
            _ => None,
        };
        Ok((code, wait))
    }

    #[tokio::test(start_paused = true)]
    async fn a_wake_is_typed_only_into_a_quiet_tui_with_no_prompt_on_its_screen()
    -> anyhow::Result<()> {
        let (pty, pts) = pty_process::open()?;
        let mut slave = std::fs::File::from(rustix::io::dup(&pts)?);
        let flags = rustix::fs::fcntl_getfl(&slave)?;
        rustix::fs::fcntl_setfl(&slave, flags | rustix::fs::OFlags::NONBLOCK)?;
        let (_, write) = pty.into_split();
        let tty = Tty::new(write, Scheme::Light, 24, 80);
        let viewer = Mutex::new(Viewer {
            path: PathBuf::new(),
            activity: ViewerActivity::default(),
            dirty: false,
            draft: input::Draft::default(),
        });
        let (mut server, mut client) = UnixStream::pair()?;
        let quiet = Duration::from_secs(10);
        let now = 100_000_000_000;
        let typed = |slave: &mut std::fs::File| {
            let mut bytes = [0; 64];
            slave.read(&mut bytes).unwrap_or(0)
        };

        // The TUI wrote 4 s ago: a turn is running. Nothing is typed.
        tty.screen.set_last_output(now - 4_000_000_000);
        wake_once(&mut server, &viewer, &tty, quiet, || now).await;
        assert_eq!(reply(&mut client).await?, (TUI_BUSY, Some(6000)));
        assert_eq!(typed(&mut slave), 0, "typed into a busy TUI");

        // Quiet, but a choice is on the screen: a key would answer it.
        tty.screen.set_last_output(now - 60_000_000_000);
        tty.screen
            .output(b"Allow this command?\r\n\xe2\x9d\xaf 1. Yes\r\n  2. No\r\n");
        tty.screen.set_last_output(now - 60_000_000_000);
        wake_once(&mut server, &viewer, &tty, quiet, || now).await;
        assert_eq!(reply(&mut client).await?, (PROMPT_SHOWN, None));
        assert_eq!(typed(&mut slave), 0, "typed into a prompt");

        // The choice is gone and the TUI is quiet: the line goes in.
        tty.screen.output(b"\x1b[2J\x1b[H> ");
        tty.screen.set_last_output(now - 60_000_000_000);
        wake_once(&mut server, &viewer, &tty, quiet, || now).await;
        assert_eq!(reply(&mut client).await?, (NUDGED, None));
        assert!(typed(&mut slave) > 0);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_wake_is_not_typed_into_a_question_with_spread_out_options() -> anyhow::Result<()> {
        let (pty, pts) = pty_process::open()?;
        let mut slave = std::fs::File::from(rustix::io::dup(&pts)?);
        let flags = rustix::fs::fcntl_getfl(&slave)?;
        rustix::fs::fcntl_setfl(&slave, flags | rustix::fs::OFlags::NONBLOCK)?;
        let (_, write) = pty.into_split();
        let tty = Tty::new(write, Scheme::Light, 24, 80);
        let viewer = Mutex::new(Viewer {
            path: PathBuf::new(),
            activity: ViewerActivity::default(),
            dirty: false,
            draft: input::Draft::default(),
        });
        let (mut server, mut client) = UnixStream::pair()?;
        let now = 100_000_000_000;
        // Each option carries four rows of description, as a question an
        // agent asks may: the Enter would pick option 1.
        tty.screen.output(
            "Which approach?\r\n\u{276f} 1. Rewrite\r\n   a\r\n   b\r\n   c\r\n   d\r\n  2. Patch\r\n"
                .as_bytes(),
        );
        tty.screen.set_last_output(now - 60_000_000_000);
        wake_once(&mut server, &viewer, &tty, Duration::from_secs(10), || now).await;
        assert_eq!(reply(&mut client).await?, (PROMPT_SHOWN, None));
        let mut bytes = [0; 64];
        assert_eq!(
            slave.read(&mut bytes).unwrap_or(0),
            0,
            "typed into a question"
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_prompt_that_comes_up_before_enter_keeps_the_enter() -> anyhow::Result<()> {
        let (pty, pts) = pty_process::open()?;
        let mut slave = std::fs::File::from(rustix::io::dup(&pts)?);
        let mut raw = rustix::termios::tcgetattr(&slave)?;
        raw.make_raw();
        rustix::termios::tcsetattr(&slave, rustix::termios::OptionalActions::Now, &raw)?;
        let flags = rustix::fs::fcntl_getfl(&slave)?;
        rustix::fs::fcntl_setfl(&slave, flags | rustix::fs::OFlags::NONBLOCK)?;
        let (_, write) = pty.into_split();
        let tty = Tty::new(write, Scheme::Light, 24, 80);
        let viewer = Mutex::new(Viewer {
            path: PathBuf::new(),
            activity: ViewerActivity::default(),
            dirty: false,
            draft: input::Draft::default(),
        });
        let (mut server, mut client) = UnixStream::pair()?;
        let mut nudge = std::pin::pin!(wake_once(
            &mut server,
            &viewer,
            &tty,
            Duration::ZERO,
            observed_at
        ));
        let mut prefix = [0; WAKE_LINE.len()];
        let mut read = 0;
        while read < prefix.len() {
            assert!(futures::poll!(nudge.as_mut()).is_pending());
            match slave.read(&mut prefix[read..]) {
                Ok(0) => anyhow::bail!("PTY closed before the wake line arrived"),
                Ok(n) => read += n,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    tokio::task::yield_now().await;
                }
                Err(error) => return Err(error.into()),
            }
        }
        assert_eq!(prefix, WAKE_LINE.as_bytes());
        // A permission dialog comes up while the line waits for its Enter.
        tty.screen
            .output(b"Allow this command?\r\n\xe2\x9d\xaf 1. Yes\r\n  2. No\r\n");
        nudge.await;
        assert_eq!(client.read_u8().await?, PROMPT_SHOWN);
        let mut tail = [0; 8];
        match slave.read(&mut tail) {
            Ok(n) => assert_eq!(n, 0, "typed {:?} after the dialog came up", &tail[..n]),
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::WouldBlock),
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn wake_quiet_window_starts_at_viewer_input() -> anyhow::Result<()> {
        let (pty, _pts) = pty_process::open()?;
        let (_, write) = pty.into_split();
        let tty = Tty::new(write, Scheme::Light, 24, 80);
        tty.screen.set_last_output(0);
        let input_at = 1_000_000_000;
        let viewer = Mutex::new(Viewer {
            path: PathBuf::new(),
            activity: ViewerActivity {
                input_at,
                ..ViewerActivity::default()
            },
            dirty: false,
            draft: input::Draft::default(),
        });
        let (mut server, mut client) = UnixStream::pair()?;
        let quiet = Duration::from_secs(2);

        wake_once(&mut server, &viewer, &tty, quiet, || {
            input_at + 1_200_000_000
        })
        .await;
        assert_eq!(reply(&mut client).await?, (TYPED_RECENTLY, Some(800)));

        wake_once(&mut server, &viewer, &tty, quiet, || {
            input_at + 2_000_000_000
        })
        .await;
        assert_eq!(client.read_u8().await?, NUDGED);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn viewer_keys_cannot_join_the_wake_line_before_enter() -> anyhow::Result<()> {
        let (pty, pts) = pty_process::open()?;
        let mut slave = std::fs::File::from(rustix::io::dup(&pts)?);
        let mut raw = rustix::termios::tcgetattr(&slave)?;
        raw.make_raw();
        rustix::termios::tcsetattr(&slave, rustix::termios::OptionalActions::Now, &raw)?;
        let flags = rustix::fs::fcntl_getfl(&slave)?;
        rustix::fs::fcntl_setfl(&slave, flags | rustix::fs::OFlags::NONBLOCK)?;
        let (_, write) = pty.into_split();
        let tty = Tty::new(write, Scheme::Light, 24, 80);
        let viewer = Mutex::new(Viewer {
            path: PathBuf::new(),
            activity: ViewerActivity::default(),
            dirty: false,
            draft: input::Draft::default(),
        });
        let (mut server, mut client) = UnixStream::pair()?;
        let mut nudge = std::pin::pin!(wake_once(
            &mut server,
            &viewer,
            &tty,
            Duration::ZERO,
            observed_at
        ));
        let cursor = Mutex::new(input::CursorQueries::default());
        let mut classify = input::Input::default();
        let keys = forward_keys(&tty, &viewer, &cursor, &mut classify, b"draft");

        // Poll until the line has been written and its Enter delay reached,
        // with the viewer input still ready to arrive before Enter.
        let mut prefix = [0; WAKE_LINE.len()];
        let mut read = 0;
        while read < prefix.len() {
            assert!(futures::poll!(nudge.as_mut()).is_pending());
            match slave.read(&mut prefix[read..]) {
                Ok(0) => anyhow::bail!("PTY closed before the wake line arrived"),
                Ok(n) => read += n,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    tokio::task::yield_now().await;
                }
                Err(error) => return Err(error.into()),
            }
        }
        assert_eq!(prefix, WAKE_LINE.as_bytes());
        let ((), keys) = tokio::join!(nudge, keys);
        keys?;
        assert_eq!(client.read_u8().await?, NUDGED);
        let mut tail = [0; 6];
        slave.read_exact(&mut tail)?;
        assert_eq!(&tail, b"\rdraft");
        assert!(Viewer::lock(&viewer).draft.pending());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn answering_a_prompt_choice_does_not_leave_a_false_draft() -> anyhow::Result<()> {
        let (pty, pts) = pty_process::open()?;
        let mut slave = std::fs::File::from(rustix::io::dup(&pts)?);
        let flags = rustix::fs::fcntl_getfl(&slave)?;
        rustix::fs::fcntl_setfl(&slave, flags | rustix::fs::OFlags::NONBLOCK)?;
        let (_, write) = pty.into_split();
        let tty = Tty::new(write, Scheme::Light, 24, 80);
        let viewer = Mutex::new(Viewer {
            path: PathBuf::new(),
            activity: ViewerActivity::default(),
            dirty: false,
            draft: input::Draft::default(),
        });
        let cursor = Mutex::new(input::CursorQueries::default());
        let mut classify = input::Input::default();
        let (mut server, mut client) = UnixStream::pair()?;
        let now = 100_000_000_000;

        // A choice menu is on screen; answering it with `1` must not set a draft.
        tty.screen
            .output(b"Allow this command?\r\n\xe2\x9d\xaf 1. Yes\r\n  2. No\r\n");
        forward_keys(&tty, &viewer, &cursor, &mut classify, b"1").await?;
        assert!(
            !Viewer::lock(&viewer).draft.pending(),
            "answering an on-screen choice must not leave a stale draft"
        );

        // Once the modal clears and the quiet window passes, the wake succeeds.
        tty.screen.output(b"\x1b[2J\x1b[H> ");
        tty.screen.set_last_output(now - 60_000_000_000);
        Viewer::lock(&viewer).activity.input_at = now - 60_000_000_000;
        wake_once(&mut server, &viewer, &tty, Duration::from_secs(10), || now).await;
        assert_eq!(reply(&mut client).await?, (NUDGED, None));
        let mut buf = [0; 64];
        assert!(slave.read(&mut buf).unwrap_or(0) > 0);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn wake_uses_program_osc_status_for_idle_working_and_blocked() -> anyhow::Result<()> {
        use super::super::evidence::Program;

        let (pty, pts) = pty_process::open()?;
        let mut slave = std::fs::File::from(rustix::io::dup(&pts)?);
        let flags = rustix::fs::fcntl_getfl(&slave)?;
        rustix::fs::fcntl_setfl(&slave, flags | rustix::fs::OFlags::NONBLOCK)?;
        let (_, write) = pty.into_split();
        let tty = Tty::new(write, Scheme::Light, 24, 80);
        let viewer = Mutex::new(Viewer {
            path: PathBuf::new(),
            activity: ViewerActivity::default(),
            dirty: false,
            draft: input::Draft::default(),
        });
        let (mut server, mut client) = UnixStream::pair()?;
        let now = 100_000_000_000;

        // Quiet screen, but program explicitly reports Working -> still TUI_BUSY.
        tty.screen.set_last_output(now - 60_000_000_000);
        tty.screen.report_program(Some(Program::Working));
        wake_once(&mut server, &viewer, &tty, Duration::from_secs(10), || now).await;
        assert_eq!(reply(&mut client).await?.0, TUI_BUSY);

        // Program reports Blocked (even without a menu on screen) -> PROMPT_SHOWN.
        tty.screen.report_program(Some(Program::Blocked));
        wake_once(&mut server, &viewer, &tty, Duration::from_secs(10), || now).await;
        assert_eq!(reply(&mut client).await?, (PROMPT_SHOWN, None));

        // Recent output (e.g. status bar tick), but program reports Idle -> wakes immediately.
        tty.screen.set_last_output(now - 100_000_000);
        tty.screen.report_program(Some(Program::Idle));
        wake_once(&mut server, &viewer, &tty, Duration::from_secs(10), || now).await;
        assert_eq!(reply(&mut client).await?, (NUDGED, None));
        let mut buf = [0; 64];
        assert!(slave.read(&mut buf).unwrap_or(0) > 0);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn continue_api_drop_types_fixed_line_and_honors_screen_and_draft_guards()
    -> anyhow::Result<()> {
        let (pty, pts) = pty_process::open()?;
        let mut slave = std::fs::File::from(rustix::io::dup(&pts)?);
        let mut raw = rustix::termios::tcgetattr(&slave)?;
        raw.make_raw();
        rustix::termios::tcsetattr(&slave, rustix::termios::OptionalActions::Now, &raw)?;
        let flags = rustix::fs::fcntl_getfl(&slave)?;
        rustix::fs::fcntl_setfl(&slave, flags | rustix::fs::OFlags::NONBLOCK)?;
        let (_, write) = pty.into_split();
        let tty = Tty::new(write, Scheme::Light, 24, 80);
        let viewer = Mutex::new(Viewer {
            path: PathBuf::new(),
            activity: ViewerActivity::default(),
            dirty: false,
            draft: input::Draft::default(),
        });
        let (mut server, mut client) = UnixStream::pair()?;
        let now = 100_000_000_000;
        tty.screen.set_last_output(now - 60_000_000_000);

        // When require_screen_error is true and no error banner is on screen -> DROP_GONE.
        tty.screen.output(b"All done.\r\n\xe2\x9d\xaf ");
        tty.screen.set_last_output(now - 60_000_000_000);
        continue_api_drop_once(
            &mut server,
            &viewer,
            &tty,
            Duration::from_secs(3),
            true,
            || now,
        )
        .await;
        assert_eq!(reply(&mut client).await?, (DROP_GONE, None));

        // With the API drop banner on screen and quiet -> types CONTINUE_LINE + \r.
        tty.screen.output(
            b"\x1b[2J\x1b[18;1H  \xe2\x8e\xbf  API Error: Connection lost mid-response. The response above may be incomplete.\r\n\xe2\x9d\xaf ",
        );
        tty.screen.set_last_output(now - 60_000_000_000);
        continue_api_drop_once(
            &mut server,
            &viewer,
            &tty,
            Duration::from_secs(3),
            true,
            || now,
        )
        .await;
        assert_eq!(reply(&mut client).await?, (NUDGED, None));
        let mut buf = [0; 256];
        let n = slave.read(&mut buf)?;
        let expected = format!("{CONTINUE_LINE}\r");
        assert_eq!(&buf[..n], expected.as_bytes());
        Ok(())
    }

    /// Which drafts keep a fixed line out of the input: a counted one
    /// always; an uncertain one only while someone sits at the terminal or
    /// typed there lately.
    #[test]
    fn only_an_uncertain_draft_at_an_abandoned_terminal_gives_way() {
        let minute = 60_000_000_000;
        let now = 100 * minute;
        let typed = |text: &[u8]| {
            let mut draft = input::Draft::default();
            draft.observe(text);
            draft
        };
        let uncertain = typed(b"/he\t");
        let counted = typed(b"hello");
        let detached = |typed_ago: u64| ViewerActivity {
            attached: false,
            input_at: now - typed_ago,
            detached_at: now - typed_ago + 1,
            ..ViewerActivity::default()
        };
        let sitting = ViewerActivity {
            attached: true,
            input_at: now - minute,
            ..ViewerActivity::default()
        };
        let idle_attached = ViewerActivity {
            attached: true,
            input_at: now - 4 * minute,
            ..ViewerActivity::default()
        };

        assert!(!holds_the_line(&input::Draft::default(), &sitting, now));
        assert!(
            !holds_the_line(&typed(b"\t"), &sitting, now),
            "a Tab on an empty line is no draft"
        );
        // A person is there, or typed moments ago: every draft holds.
        assert!(holds_the_line(&uncertain, &sitting, now));
        assert!(holds_the_line(&uncertain, &detached(minute), now));
        // A counted draft holds at any terminal.
        assert!(holds_the_line(&counted, &detached(10 * minute), now));
        assert!(holds_the_line(&counted, &idle_attached, now));
        // An uncertain draft left behind gives way.
        assert!(!holds_the_line(&uncertain, &detached(4 * minute), now));
        assert!(!holds_the_line(&uncertain, &idle_attached, now));
    }

    /// A person pressed Tab after some text and went away: once nobody sits
    /// at the terminal the wake goes in, and its Enter leaves no draft.
    #[tokio::test(start_paused = true)]
    async fn a_wake_types_past_an_uncertain_draft_nobody_sits_at() -> anyhow::Result<()> {
        let (pty, pts) = pty_process::open()?;
        let mut slave = std::fs::File::from(rustix::io::dup(&pts)?);
        let flags = rustix::fs::fcntl_getfl(&slave)?;
        rustix::fs::fcntl_setfl(&slave, flags | rustix::fs::OFlags::NONBLOCK)?;
        let (_, write) = pty.into_split();
        let tty = Tty::new(write, Scheme::Light, 24, 80);
        tty.screen.output(b"\x1b[2J\x1b[H> ");
        let minute = 60_000_000_000;
        let now = 100 * minute;
        tty.screen.set_last_output(now - minute);
        let mut draft = input::Draft::default();
        draft.observe(b"/he\t");
        let viewer = Mutex::new(Viewer {
            path: PathBuf::new(),
            activity: ViewerActivity {
                attached: true,
                input_at: now - minute,
                draft: true,
                ..ViewerActivity::default()
            },
            dirty: false,
            draft,
        });
        let (mut server, mut client) = UnixStream::pair()?;
        let quiet = Duration::from_secs(10);
        let typed = |slave: &mut std::fs::File| {
            let mut bytes = [0; 64];
            slave.read(&mut bytes).unwrap_or(0)
        };

        // Attached and typed a minute ago: the draft holds.
        wake_once(&mut server, &viewer, &tty, quiet, || now).await;
        assert_eq!(reply(&mut client).await?, (DRAFT_PENDING, None));
        assert_eq!(typed(&mut slave), 0, "typed onto a person's draft");

        // Detached since, and nobody typed for four minutes: the wake goes in.
        {
            let mut viewer = Viewer::lock(&viewer);
            viewer.activity.attached = false;
            viewer.activity.detached_at = now - minute;
        }
        let later = now + 3 * minute;
        wake_once(&mut server, &viewer, &tty, quiet, || later).await;
        assert_eq!(reply(&mut client).await?, (NUDGED, None));
        assert!(typed(&mut slave) > 0);
        let viewer = Viewer::lock(&viewer);
        assert!(!viewer.draft.pending(), "its Enter submitted the line");
        assert!(!viewer.activity.draft && viewer.dirty);
        Ok(())
    }
}
