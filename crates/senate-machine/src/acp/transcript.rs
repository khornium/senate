//! The session's transcript: one JSON record per finished message, thought,
//! tool call, tool result, plan or notice, appended as the agent reports
//! them. `crate::timeline` reads it back for `senate session history`, the
//! app's conversation view and the timeline watch, as it reads Claude's and
//! Codex's own transcripts.
//!
//! ```json
//! {"timestamp":"…","type":"user","text":"…"}
//! {"timestamp":"…","type":"assistant","text":"…"}
//! {"timestamp":"…","type":"reasoning","text":"…"}
//! {"timestamp":"…","type":"tool_call","call":{…}}     // running
//! {"timestamp":"…","type":"tool_result","call":{…}}   // completed or failed
//! {"timestamp":"…","type":"plan","entries":[…]}
//! {"timestamp":"…","type":"notice","level":"info","text":"…"}
//! ```

use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use senate_acp::{AcpEvent, NoticeLevel, StopReason, ToolStatus};
use serde_json::{Value, json};

pub struct Transcript {
    path: PathBuf,
    file: Option<File>,
    /// A message or thought still streaming: its record type and text.
    open: Option<(&'static str, String)>,
    /// History `session/load` replays was recorded the first time.
    replaying: bool,
}

impl Transcript {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        crate::fsmode::set_mode(path, 0o600)?;
        Ok(Self {
            path: path.to_path_buf(),
            file: Some(file),
            open: None,
            replaying: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn write(&mut self, mut record: Value) {
        record["timestamp"] = json!(chrono::Utc::now().to_rfc3339());
        let Some(file) = &mut self.file else { return };
        let mut line = record.to_string();
        line.push('\n');
        if let Err(error) = file.write_all(line.as_bytes()) {
            tracing::warn!(%error, path = %self.path.display(), "the ACP transcript is not being written");
            self.file = None;
        }
    }

    fn flush_open(&mut self) {
        if let Some((kind, text)) = self.open.take()
            && !text.trim().is_empty()
        {
            self.write(json!({"type": kind, "text": text}));
        }
    }

    fn stream(&mut self, kind: &'static str, chunk: &str) {
        match &mut self.open {
            Some((open, text)) if *open == kind => text.push_str(chunk),
            _ => {
                self.flush_open();
                self.open = Some((kind, chunk.to_owned()));
            }
        }
    }

    pub fn record(&mut self, event: &AcpEvent) {
        match event {
            AcpEvent::Replaying => self.replaying = true,
            AcpEvent::Ready(_) => self.replaying = false,
            _ if self.replaying => {}
            AcpEvent::AgentMessage { text } => self.stream("assistant", text),
            AcpEvent::Thought { text } => self.stream("reasoning", text),
            AcpEvent::TurnStarted { text, .. } => {
                self.flush_open();
                self.write(json!({"type": "user", "text": text}));
            }
            AcpEvent::ToolCall(call) => {
                self.flush_open();
                let kind = if matches!(call.status, ToolStatus::Completed | ToolStatus::Failed) {
                    "tool_result"
                } else {
                    "tool_call"
                };
                self.write(json!({"type": kind, "call": call}));
            }
            AcpEvent::ToolCallUpdate(call)
                if matches!(call.status, ToolStatus::Completed | ToolStatus::Failed) =>
            {
                self.flush_open();
                self.write(json!({"type": "tool_result", "call": call}));
            }
            AcpEvent::Plan { entries } => {
                self.flush_open();
                self.write(json!({"type": "plan", "entries": entries}));
            }
            AcpEvent::TurnEnded {
                stop_reason, error, ..
            } => {
                self.flush_open();
                if let Some(error) = error {
                    self.write(json!({"type": "notice", "level": "error", "text": error}));
                } else if *stop_reason == Some(StopReason::Cancelled) {
                    self.write(
                        json!({"type": "notice", "level": "warning", "text": "Turn interrupted"}),
                    );
                }
            }
            AcpEvent::Notice { level, text } => {
                self.flush_open();
                let level = match level {
                    NoticeLevel::Info => "info",
                    NoticeLevel::Warning => "warning",
                    NoticeLevel::Error => "error",
                };
                self.write(json!({"type": "notice", "level": level, "text": text}));
            }
            AcpEvent::Closed { .. } => self.flush_open(),
            _ => {}
        }
    }
}

impl Drop for Transcript {
    fn drop(&mut self) {
        self.flush_open();
    }
}
