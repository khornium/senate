//! Automatic continuation for hosted Claude Code sessions that stall on a
//! transient mid-response API disconnect (e.g. `API Error: Connection lost
//! mid-response. The response above may be incomplete.`).
//!
//! Two independent signals are combined so recovery is both reliable and free
//! of false positives:
//!
//! 1. **Claude JSONL transcript tail** (`session.transcript_path`): Claude Code
//!    records mid-response drops as `{"type":"assistant","isApiErrorMessage":true,"error":"server_error",...}`
//!    (and non-retryable failures as `authentication_failed` / `rate_limit`),
//!    while a normal completed turn ends with `stop_reason: "end_turn"`. A clean
//!    `end_turn` both resets the retry streak and vetoes screen-only matches
//!    (e.g. a reply that merely quotes the error string in prose).
//! 2. **Host screen marker** (`api-drop`, [`crate::host::prompt`]): catches
//!    abrupt drops even when no JSONL error record was flushed or before a
//!    transcript path is known.
//!
//! Typing goes through [`crate::host::control::continue_api_drop`], which holds
//! the host's PTY write lock and enforces every [`crate::host::control::wake`]
//! safety guard (no viewer draft, no recent typing, no prompt/dialog on screen,
//! TUI quiet) and only ever writes [`crate::host::control::CONTINUE_LINE`].
//! Consecutive attempts back off (`5s -> 15s -> 45s`) and trip a per-host
//! circuit breaker after `claude_api_drop_retries` (default 3) consecutive drops
//! without a clean turn, notifying the person once via the desktop notifier.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use senate_core::{EventId, Locale, Mention};
use serde_json::Value;
use tokio::sync::watch;

use super::Shared;
use crate::host;
use crate::host::control::{self, ContinueDrop};
use crate::host::prompt::{self, API_DROP_QUIET, ApiDrop};
use crate::notify::News;
use crate::paths::Paths;
use crate::session::{Runtime, Session};

/// How often the recovery loop checks live hosted Claude sessions.
const POLL: Duration = Duration::from_secs(2);
/// Tail slice read from a Claude JSONL transcript.
const TAIL_BYTES: u64 = 64 * 1024;
/// Drops recorded in JSONL earlier than `daemon_started_at - FRESHNESS_GRACE`
/// are treated as stale history from a prior run and ignored.
const FRESHNESS_GRACE: Duration = Duration::from_secs(120);
/// Backoff after `Draft` / `Prompt` / IPC error before checking again.
const HOLD_DEFER: Duration = Duration::from_secs(10);

/// Backoff before attempt `attempt_index` (`0` = first, `1` = second, `2` = third).
pub(crate) fn backoff_for_attempt(attempt_index: u32) -> Duration {
    match attempt_index {
        0 => Duration::from_secs(5),
        1 => Duration::from_secs(15),
        _ => Duration::from_secs(45),
    }
}

/// What the tail of a Claude JSONL transcript says about the latest turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TranscriptSignal {
    /// Latest substantive entry is a transient server/connection API error.
    TransientApiDrop {
        key: String,
        timestamp: Option<DateTime<Utc>>,
    },
    /// Latest substantive entry is a non-retryable API error (auth, rate limit,
    /// billing, invalid request, etc.). Must never be auto-continued.
    NonTransientError,
    /// Latest substantive entry is a normal assistant response that finished
    /// cleanly (`stop_reason == "end_turn"`).
    CleanEndTurn { key: String },
    /// We already sent [`control::CONTINUE_LINE`] and are waiting for Claude.
    ContinuePending,
    /// Latest entry is a user prompt / tool result or incomplete assistant chunk
    /// (not yet finished with `end_turn`).
    InProgress,
    /// Transcript file is missing, unreadable, or has no substantive entries.
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DetectedDrop {
    pub key: String,
    pub require_screen_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    Skip,
    Wait,
    Continue {
        key: String,
        require_screen_error: bool,
        attempt: u32,
    },
    TripCircuitBreaker {
        attempts: u32,
    },
}

#[derive(Debug, Default)]
struct HostRecovery {
    attempts: u32,
    last_acted_key: Option<String>,
    pending_drop: Option<(String, Instant)>,
    defer_until: Option<Instant>,
    last_clean_key: Option<String>,
    last_input_at: u64,
    tripped: bool,
    unsupported: bool,
}

/// Pure state machine driving backoff, deduplication, clean-turn resets, and
/// circuit-breaker tripping across all hosted Claude sessions.
#[derive(Debug)]
pub(crate) struct RecoveryTracker {
    max_retries: u32,
    daemon_started_at: DateTime<Utc>,
    hosts: HashMap<EventId, HostRecovery>,
}

impl RecoveryTracker {
    pub(crate) fn new(max_retries: u32, daemon_started_at: DateTime<Utc>) -> Self {
        Self {
            max_retries,
            daemon_started_at,
            hosts: HashMap::new(),
        }
    }

    pub(crate) fn retain_hosts(&mut self, live: &HashSet<EventId>) {
        self.hosts.retain(|id, _| live.contains(id));
    }

    /// Evaluate one host on a tick given its transcript tail, screen `api-drop`
    /// marker, viewer `input_at` (monotonic ns), and whether any approval or
    /// screen prompt is active.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn evaluate(
        &mut self,
        host_id: &EventId,
        transcript: &TranscriptSignal,
        screen_drop: Option<ApiDrop>,
        viewer_input_at: u64,
        viewer_input_wall: Option<DateTime<Utc>>,
        has_active_prompt: bool,
        now: Instant,
    ) -> Decision {
        if self.max_retries == 0 {
            return Decision::Skip;
        }
        let state = self.hosts.entry(host_id.clone()).or_default();

        // Human typed in the terminal: they took control; reset any streak/trip.
        if viewer_input_at > state.last_input_at {
            let had_prior = state.last_input_at > 0 || state.attempts > 0 || state.tripped;
            state.last_input_at = viewer_input_at;
            if had_prior {
                state.attempts = 0;
                state.tripped = false;
                state.pending_drop = None;
                state.defer_until = None;
            }
        }

        // Clean end-of-turn resets consecutive failures and vetoes screen prose.
        if let TranscriptSignal::CleanEndTurn { key } = transcript {
            if state.last_clean_key.as_deref() != Some(key.as_str()) {
                state.last_clean_key = Some(key.clone());
                state.attempts = 0;
                state.tripped = false;
            }
            state.pending_drop = None;
            state.defer_until = None;
            return Decision::Skip;
        }

        if has_active_prompt || state.unsupported {
            return Decision::Skip;
        }

        let detected = detect_drop(
            self.daemon_started_at,
            transcript,
            screen_drop,
            viewer_input_at,
            viewer_input_wall,
        );
        let Some(drop) = detected else {
            // Drop cleared on its own (e.g. Claude resumed).
            if matches!(transcript, TranscriptSignal::ContinuePending) {
                state.pending_drop = None;
            }
            return Decision::Skip;
        };

        if state.last_acted_key.as_deref() == Some(drop.key.as_str()) {
            return Decision::Skip;
        }

        if state.attempts >= self.max_retries {
            if !state.tripped {
                state.tripped = true;
                state.last_acted_key = Some(drop.key);
                state.pending_drop = None;
                return Decision::TripCircuitBreaker {
                    attempts: state.attempts,
                };
            }
            return Decision::Skip;
        }

        let first_seen = match &state.pending_drop {
            Some((key, at)) if key == &drop.key => *at,
            _ => {
                state.pending_drop = Some((drop.key.clone(), now));
                now
            }
        };
        let mut ready_at = first_seen + backoff_for_attempt(state.attempts);
        if let Some(defer) = state.defer_until {
            ready_at = ready_at.max(defer);
        }
        if now < ready_at {
            return Decision::Wait;
        }

        Decision::Continue {
            key: drop.key,
            require_screen_error: drop.require_screen_error,
            attempt: state.attempts + 1,
        }
    }

    pub(crate) fn record_outcome(
        &mut self,
        host_id: &EventId,
        key: String,
        outcome: Result<ContinueDrop, ()>,
        now: Instant,
    ) {
        let state = self.hosts.entry(host_id.clone()).or_default();
        match outcome {
            Ok(ContinueDrop::Typed) => {
                state.attempts = state.attempts.saturating_add(1);
                state.last_acted_key = Some(key);
                state.pending_drop = None;
                state.defer_until = None;
            }
            Ok(ContinueDrop::Busy(wait) | ContinueDrop::Typing(wait)) => {
                state.defer_until = Some(now + wait.max(Duration::from_secs(1)));
            }
            Ok(ContinueDrop::Draft | ContinueDrop::Prompt) | Err(()) => {
                state.defer_until = Some(now + HOLD_DEFER);
            }
            Ok(ContinueDrop::Gone) => {
                state.pending_drop = None;
                state.defer_until = None;
            }
            Ok(ContinueDrop::Unsupported) => {
                state.unsupported = true;
                state.pending_drop = None;
            }
        }
    }
}

fn detect_drop(
    daemon_started_at: DateTime<Utc>,
    transcript: &TranscriptSignal,
    screen_drop: Option<ApiDrop>,
    viewer_input_at: u64,
    viewer_input_wall: Option<DateTime<Utc>>,
) -> Option<DetectedDrop> {
    match transcript {
        TranscriptSignal::NonTransientError
        | TranscriptSignal::CleanEndTurn { .. }
        | TranscriptSignal::ContinuePending => None,
        TranscriptSignal::TransientApiDrop { key, timestamp } => {
            let cutoff =
                daemon_started_at - chrono::Duration::from_std(FRESHNESS_GRACE).unwrap_or_default();
            if timestamp.is_some_and(|ts| ts < cutoff) {
                return None;
            }
            if let Some(drop) = screen_drop
                && viewer_input_at >= drop.since
            {
                return None;
            }
            if let (Some(ts), Some(input_wall)) = (timestamp, viewer_input_wall)
                && input_wall > *ts + chrono::Duration::seconds(1)
            {
                return None;
            }
            Some(DetectedDrop {
                key: format!("jsonl:{key}"),
                require_screen_error: false,
            })
        }
        TranscriptSignal::InProgress | TranscriptSignal::Unavailable => {
            let drop = screen_drop?;
            if viewer_input_at >= drop.since {
                return None;
            }
            Some(DetectedDrop {
                key: format!("screen:{}:{}", drop.since, drop.fingerprint),
                require_screen_error: true,
            })
        }
    }
}

/// Inspect the tail of a Claude Code JSONL transcript file to classify the
/// latest substantive turn state.
pub(crate) fn inspect_claude_transcript(path: &Path) -> TranscriptSignal {
    let Ok(mut file) = File::open(path) else {
        return TranscriptSignal::Unavailable;
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return TranscriptSignal::Unavailable;
    };
    let seeked = len > TAIL_BYTES;
    if seeked && file.seek(SeekFrom::End(-(TAIL_BYTES as i64))).is_err() {
        return TranscriptSignal::Unavailable;
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return TranscriptSignal::Unavailable;
    }
    let text = String::from_utf8_lossy(&buf);
    let body = if seeked {
        match text.find('\n') {
            Some(pos) => &text[pos + 1..],
            None => return TranscriptSignal::Unavailable,
        }
    } else {
        &text
    };
    inspect_claude_jsonl_lines(body)
}

pub(crate) fn inspect_claude_jsonl_lines(body: &str) -> TranscriptSignal {
    for line in body.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if record["isSidechain"] == true {
            continue;
        }
        match record["type"].as_str() {
            Some("assistant") => {
                if record["isApiErrorMessage"] == true {
                    let error_kind = record["error"].as_str();
                    let msg_text = extract_message_text(&record["message"]["content"]);
                    let transient = match error_kind {
                        Some("server_error") => {
                            msg_text.is_empty() || prompt::is_transient_api_drop_text(&msg_text)
                        }
                        None => prompt::is_transient_api_drop_text(&msg_text),
                        Some(_) => false,
                    };
                    if transient {
                        return TranscriptSignal::TransientApiDrop {
                            key: record_key(&record, &msg_text),
                            timestamp: record_timestamp(&record),
                        };
                    }
                    return TranscriptSignal::NonTransientError;
                }
                let stop_reason = record["message"]["stop_reason"].as_str();
                if stop_reason == Some("end_turn") {
                    let key = record_key(&record, "end_turn");
                    return TranscriptSignal::CleanEndTurn { key };
                }
                return TranscriptSignal::InProgress;
            }
            Some("system") => match record["subtype"].as_str() {
                Some("api_error" | "error") => {
                    let msg_text = record["content"]
                        .as_str()
                        .or_else(|| record["message"].as_str())
                        .unwrap_or_default();
                    if prompt::is_transient_api_drop_text(msg_text) {
                        return TranscriptSignal::TransientApiDrop {
                            key: record_key(&record, msg_text),
                            timestamp: record_timestamp(&record),
                        };
                    }
                    return TranscriptSignal::NonTransientError;
                }
                _ => continue,
            },
            Some("user") => {
                if record["isMeta"] == true
                    || record["isVisibleInTranscriptOnly"] == true
                    || record["isCompactSummary"] == true
                {
                    continue;
                }
                let text = extract_message_text(&record["message"]["content"]);
                if text.trim() == control::CONTINUE_LINE {
                    return TranscriptSignal::ContinuePending;
                }
                return TranscriptSignal::InProgress;
            }
            _ => continue,
        }
    }
    TranscriptSignal::Unavailable
}

fn extract_message_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_owned();
    }
    let Some(blocks) = content.as_array() else {
        return String::new();
    };
    blocks
        .iter()
        .filter(|b| b["type"].as_str() == Some("text"))
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn record_timestamp(record: &Value) -> Option<DateTime<Utc>> {
    record["timestamp"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

fn record_key(record: &Value, fallback_text: &str) -> String {
    if let Some(uuid) = record["uuid"].as_str().filter(|s| !s.is_empty()) {
        return uuid.to_owned();
    }
    let ts = record["timestamp"].as_str().unwrap_or("");
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in fallback_text.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{ts}:{hash:016x}")
}

fn circuit_breaker_line(seat: &str, attempts: u32, locale: Locale) -> String {
    match locale {
        Locale::Zh => {
            format!("⚠️ {seat} 连续 {attempts} 次因 API 断流中断，已停止自动续跑，请检查网络或终端")
        }
        Locale::En => format!(
            "⚠️ {seat} hit {attempts} consecutive API disconnects; auto-continue paused — check network or terminal"
        ),
    }
}

/// Daemon background task that watches live hosted Claude Code sessions for
/// transient mid-response API disconnects and safely nudges them to continue.
pub(super) async fn observe(shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) {
    if shared.config.claude_api_drop_retries == 0 {
        return;
    }
    let mut tracker = RecoveryTracker::new(shared.config.claude_api_drop_retries, Utc::now());
    let mut tick = tokio::time::interval(POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tick.tick() => {}
        }
        if *shutdown.borrow() {
            break;
        }
        shared.reconcile_claude_api_drops(&mut tracker).await;
    }
}

impl Shared {
    async fn reconcile_claude_api_drops(&self, tracker: &mut RecoveryTracker) {
        let paths = Paths::new(&self.home);
        let Ok(host_ids) = self.store.open_session_hosts() else {
            return;
        };
        let approval_states: HashMap<_, _> = self
            .store
            .hosted_approval_states()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let mut live_hosts = HashSet::new();
        let mut candidates: Vec<(EventId, Session)> = Vec::new();

        for id in host_ids {
            let Ok(Some(native)) = self.store.session_for_host(&id) else {
                continue;
            };
            let Ok(Some((live, session))) = self.approval_host(&native) else {
                continue;
            };
            if live != id || session.runtime != Runtime::Claude {
                continue;
            }
            live_hosts.insert(id.clone());
            candidates.push((id, session));
        }
        tracker.retain_hosts(&live_hosts);

        for (id, session) in candidates {
            let has_active_prompt = prompt::read(&paths, &id).is_some()
                || approval_states.get(&id).is_some_and(|state| {
                    state.claude.is_some()
                        || state
                            .notices
                            .iter()
                            .any(|n| !n.unseated && n.archive.is_none())
                });
            let screen_drop = prompt::read_api_drop(&paths, &id);
            let viewer = host::viewer_activity(&paths, &id);
            let viewer_input_at = viewer.as_ref().map_or(0, |v| v.input_at);
            let viewer_input_wall = (viewer_input_at > 0)
                .then(|| host::activity::wall_time(viewer_input_at))
                .flatten()
                .and_then(DateTime::<Utc>::from_timestamp_millis);

            let transcript = match session.transcript_path.as_deref() {
                Some(path) => {
                    let path = path.to_owned();
                    tokio::task::spawn_blocking(move || inspect_claude_transcript(Path::new(&path)))
                        .await
                        .unwrap_or(TranscriptSignal::Unavailable)
                }
                None => TranscriptSignal::Unavailable,
            };

            let now = Instant::now();
            match tracker.evaluate(
                &id,
                &transcript,
                screen_drop,
                viewer_input_at,
                viewer_input_wall,
                has_active_prompt,
                now,
            ) {
                Decision::Skip | Decision::Wait => {}
                Decision::Continue {
                    key,
                    require_screen_error,
                    attempt,
                } => {
                    let outcome = control::continue_api_drop(
                        &paths,
                        &id,
                        API_DROP_QUIET,
                        require_screen_error,
                    )
                    .await;
                    match &outcome {
                        Ok(ContinueDrop::Typed) => {
                            tracing::info!(
                                session = %session.session_id,
                                host = %id,
                                attempt,
                                max_retries = self.config.claude_api_drop_retries,
                                %key,
                                "auto-continued hosted Claude session after mid-response API disconnect"
                            );
                        }
                        Ok(ContinueDrop::Unsupported) => {
                            tracing::debug!(
                                session = %session.session_id,
                                host = %id,
                                "hosted terminal predates continue_api_drop; skipping auto-continue"
                            );
                        }
                        Ok(other) => {
                            tracing::debug!(
                                session = %session.session_id,
                                host = %id,
                                ?other,
                                "deferred auto-continue after API disconnect"
                            );
                        }
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                session = %session.session_id,
                                host = %id,
                                "asking hosted Claude session to continue after API disconnect"
                            );
                        }
                    }
                    tracker.record_outcome(&id, key, outcome.map_err(|_| ()), Instant::now());
                }
                Decision::TripCircuitBreaker { attempts } => {
                    tracing::warn!(
                        session = %session.session_id,
                        host = %id,
                        attempts,
                        "paused Claude API-disconnect auto-continue after repeated failures"
                    );
                    if let (Some(notifications), Some(committee)) =
                        (self.notifications.as_ref(), session.committee())
                    {
                        let aliases = super::lock(&self.display_aliases)
                            .as_ref()
                            .map(|(_, a)| a.clone());
                        let seat = crate::person::shown(
                            &Mention::Senator(session.agent.clone()),
                            Some(committee),
                            aliases.as_ref(),
                            self.locale,
                        );
                        notifications.push(News {
                            committee: committee.clone(),
                            line: circuit_breaker_line(&seat, attempts, self.locale),
                        });
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(seed: &str) -> EventId {
        EventId::derived(1, seed)
    }

    #[test]
    fn parses_real_claude_jsonl_signals() {
        // Real Claude Code mid-response disconnect record followed by bookkeeping.
        let drop_log = concat!(
            r#"{"type":"user","message":{"role":"user","content":"Implement feature"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"err-1","timestamp":"2026-12-13T02:00:00Z","error":"server_error","isApiErrorMessage":true,"isSidechain":false,"message":{"stop_reason":"stop_sequence","content":[{"type":"text","text":"API Error: Connection lost mid-response. The response above may be incomplete."}]}}"#,
            "\n",
            r#"{"type":"cost-state","cost":0.1}"#,
            "\n",
            r#"{"type":"last-prompt","prompt":"Implement feature"}"#,
            "\n",
        );
        assert!(matches!(
            inspect_claude_jsonl_lines(drop_log),
            TranscriptSignal::TransientApiDrop { ref key, .. } if key == "err-1"
        ));

        // Rate limit and auth expiry MUST be classified as non-transient.
        let rate_limit = concat!(
            r#"{"type":"assistant","uuid":"rl-1","timestamp":"2026-12-13T02:00:00Z","error":"rate_limit","isApiErrorMessage":true,"message":{"content":[{"type":"text","text":"You've hit your 5-hour limit · resets 4:30pm"}]}}"#,
            "\n",
        );
        assert_eq!(
            inspect_claude_jsonl_lines(rate_limit),
            TranscriptSignal::NonTransientError
        );

        let auth_err = concat!(
            r#"{"type":"assistant","uuid":"auth-1","timestamp":"2026-12-13T02:00:00Z","error":"authentication_failed","isApiErrorMessage":true,"message":{"content":[{"type":"text","text":"Login reached its time limit · Please run /login"}]}}"#,
            "\n",
        );
        assert_eq!(
            inspect_claude_jsonl_lines(auth_err),
            TranscriptSignal::NonTransientError
        );

        // Clean end_turn after an earlier API error must report CleanEndTurn.
        let recovered = concat!(
            r#"{"type":"assistant","uuid":"err-1","error":"server_error","isApiErrorMessage":true,"message":{"content":[{"type":"text","text":"API Error: Connection lost mid-response."}]}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"ok-2","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"Finished! Note: API Error: Connection lost mid-response is handled."}]}}"#,
            "\n",
            r#"{"type":"system","subtype":"turn_duration","durationMs":1200}"#,
            "\n",
        );
        assert_eq!(
            inspect_claude_jsonl_lines(recovered),
            TranscriptSignal::CleanEndTurn { key: "ok-2".into() }
        );

        // Already sent CONTINUE_LINE -> ContinuePending.
        let pending = format!(
            "{{\"type\":\"user\",\"message\":{{\"content\":\"{}\"}}}}\n",
            control::CONTINUE_LINE
        );
        assert_eq!(
            inspect_claude_jsonl_lines(&pending),
            TranscriptSignal::ContinuePending
        );

        // Sidechain errors must be ignored.
        let sidechain = concat!(
            r#"{"type":"assistant","uuid":"ok-1","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"Done"}]}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"sub-err","isSidechain":true,"error":"server_error","isApiErrorMessage":true,"message":{"content":[{"type":"text","text":"API Error: Connection lost mid-response."}]}}"#,
            "\n",
        );
        assert_eq!(
            inspect_claude_jsonl_lines(sidechain),
            TranscriptSignal::CleanEndTurn { key: "ok-1".into() }
        );
    }

    #[test]
    fn backoff_dedup_circuit_breaker_and_clean_reset() {
        let started = Utc::now();
        let mut tracker = RecoveryTracker::new(3, started);
        let id = host("claude-host-1");
        let t0 = Instant::now();

        let drop1 = TranscriptSignal::TransientApiDrop {
            key: "err-1".into(),
            timestamp: Some(started),
        };

        // First observation waits 5s backoff.
        assert_eq!(
            tracker.evaluate(&id, &drop1, None, 0, None, false, t0),
            Decision::Wait
        );
        assert_eq!(
            tracker.evaluate(
                &id,
                &drop1,
                None,
                0,
                None,
                false,
                t0 + Duration::from_secs(4)
            ),
            Decision::Wait
        );
        assert_eq!(
            tracker.evaluate(
                &id,
                &drop1,
                None,
                0,
                None,
                false,
                t0 + Duration::from_secs(5)
            ),
            Decision::Continue {
                key: "jsonl:err-1".into(),
                require_screen_error: false,
                attempt: 1,
            }
        );

        // Record Typed; the same drop key must never fire again.
        tracker.record_outcome(
            &id,
            "jsonl:err-1".into(),
            Ok(ContinueDrop::Typed),
            t0 + Duration::from_secs(5),
        );
        assert_eq!(
            tracker.evaluate(
                &id,
                &drop1,
                None,
                0,
                None,
                false,
                t0 + Duration::from_secs(60)
            ),
            Decision::Skip
        );

        // Second consecutive drop waits 15s.
        let drop2 = TranscriptSignal::TransientApiDrop {
            key: "err-2".into(),
            timestamp: Some(started),
        };
        let t1 = t0 + Duration::from_secs(20);
        assert_eq!(
            tracker.evaluate(&id, &drop2, None, 0, None, false, t1),
            Decision::Wait
        );
        assert_eq!(
            tracker.evaluate(
                &id,
                &drop2,
                None,
                0,
                None,
                false,
                t1 + Duration::from_secs(14)
            ),
            Decision::Wait
        );
        assert_eq!(
            tracker.evaluate(
                &id,
                &drop2,
                None,
                0,
                None,
                false,
                t1 + Duration::from_secs(15)
            ),
            Decision::Continue {
                key: "jsonl:err-2".into(),
                require_screen_error: false,
                attempt: 2,
            }
        );
        tracker.record_outcome(
            &id,
            "jsonl:err-2".into(),
            Ok(ContinueDrop::Typed),
            t1 + Duration::from_secs(15),
        );

        // Third consecutive drop waits 45s.
        let drop3 = TranscriptSignal::TransientApiDrop {
            key: "err-3".into(),
            timestamp: Some(started),
        };
        let t2 = t1 + Duration::from_secs(40);
        assert_eq!(
            tracker.evaluate(&id, &drop3, None, 0, None, false, t2),
            Decision::Wait
        );
        assert_eq!(
            tracker.evaluate(
                &id,
                &drop3,
                None,
                0,
                None,
                false,
                t2 + Duration::from_secs(45)
            ),
            Decision::Continue {
                key: "jsonl:err-3".into(),
                require_screen_error: false,
                attempt: 3,
            }
        );
        tracker.record_outcome(
            &id,
            "jsonl:err-3".into(),
            Ok(ContinueDrop::Typed),
            t2 + Duration::from_secs(45),
        );

        // Fourth consecutive drop trips the circuit breaker once, then stays silent.
        let drop4 = TranscriptSignal::TransientApiDrop {
            key: "err-4".into(),
            timestamp: Some(started),
        };
        let t3 = t2 + Duration::from_secs(100);
        assert_eq!(
            tracker.evaluate(&id, &drop4, None, 0, None, false, t3),
            Decision::TripCircuitBreaker { attempts: 3 }
        );
        assert_eq!(
            tracker.evaluate(
                &id,
                &drop4,
                None,
                0,
                None,
                false,
                t3 + Duration::from_secs(60)
            ),
            Decision::Skip
        );

        // A clean turn resets the streak and re-arms recovery.
        let clean = TranscriptSignal::CleanEndTurn { key: "ok-1".into() };
        assert_eq!(
            tracker.evaluate(
                &id,
                &clean,
                None,
                0,
                None,
                false,
                t3 + Duration::from_secs(70)
            ),
            Decision::Skip
        );
        let drop5 = TranscriptSignal::TransientApiDrop {
            key: "err-5".into(),
            timestamp: Some(started),
        };
        let t4 = t3 + Duration::from_secs(80);
        assert_eq!(
            tracker.evaluate(&id, &drop5, None, 0, None, false, t4),
            Decision::Wait
        );
        assert_eq!(
            tracker.evaluate(
                &id,
                &drop5,
                None,
                0,
                None,
                false,
                t4 + Duration::from_secs(5)
            ),
            Decision::Continue {
                key: "jsonl:err-5".into(),
                require_screen_error: false,
                attempt: 1,
            }
        );
    }

    #[test]
    fn stale_drops_and_clean_turns_veto_recovery() {
        let started = Utc::now();
        let mut tracker = RecoveryTracker::new(3, started);
        let id = host("claude-host-2");
        let now = Instant::now();

        // Drop from 10 minutes before daemon start is ignored.
        let stale = TranscriptSignal::TransientApiDrop {
            key: "old-err".into(),
            timestamp: Some(started - chrono::Duration::minutes(10)),
        };
        assert_eq!(
            tracker.evaluate(&id, &stale, None, 0, None, false, now),
            Decision::Skip
        );

        // Screen drop is vetoed when transcript shows a clean completed turn.
        let clean = TranscriptSignal::CleanEndTurn {
            key: "ok-prose".into(),
        };
        let screen_drop = Some(ApiDrop {
            since: 100,
            fingerprint: 42,
        });
        assert_eq!(
            tracker.evaluate(&id, &clean, screen_drop, 0, None, false, now),
            Decision::Skip
        );

        // Screen drop works when transcript is InProgress and nobody typed since.
        assert_eq!(
            tracker.evaluate(
                &id,
                &TranscriptSignal::InProgress,
                screen_drop,
                50,
                None,
                false,
                now
            ),
            Decision::Wait
        );
        assert_eq!(
            tracker.evaluate(
                &id,
                &TranscriptSignal::InProgress,
                screen_drop,
                50,
                None,
                false,
                now + Duration::from_secs(5)
            ),
            Decision::Continue {
                key: "screen:100:42".into(),
                require_screen_error: true,
                attempt: 1,
            }
        );

        // Human typing after the screen drop suppresses it.
        assert_eq!(
            tracker.evaluate(
                &id,
                &TranscriptSignal::InProgress,
                screen_drop,
                150,
                None,
                false,
                now + Duration::from_secs(10)
            ),
            Decision::Skip
        );
    }

    #[test]
    fn active_prompt_or_disabled_config_skips_recovery() {
        let started = Utc::now();
        let id = host("claude-host-3");
        let now = Instant::now();
        let drop = TranscriptSignal::TransientApiDrop {
            key: "err-1".into(),
            timestamp: Some(started),
        };

        let mut disabled = RecoveryTracker::new(0, started);
        assert_eq!(
            disabled.evaluate(
                &id,
                &drop,
                None,
                0,
                None,
                false,
                now + Duration::from_secs(10)
            ),
            Decision::Skip
        );

        let mut tracker = RecoveryTracker::new(3, started);
        assert_eq!(
            tracker.evaluate(
                &id,
                &drop,
                None,
                0,
                None,
                true,
                now + Duration::from_secs(10)
            ),
            Decision::Skip
        );
    }
}
