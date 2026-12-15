//! Prompts snapshot the target. A relist, a changed approval or a removed
//! session cannot redirect the second key to a different request.
use super::*;
use crate::approvals::Decision;
use crate::ipc::{self, Request};
use anyhow::Context as _;
use senate_core::alias::AliasName;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    /// The graceful stop: checkpoint, then stop (`senate session stop`).
    Stop,
    /// Resume a paused or stopped session (`senate session resume`).
    Restore,
    Approve(Decision),
}

pub(super) enum Prompt {
    Stop(Session),
    Approve(Session),
}

impl Prompt {
    pub fn text(&self, locale: Locale) -> String {
        match self {
            Self::Stop(s) => locale.pick(
                format!("停止 {}（先留检查点）？ [y/N]", s.alias),
                format!("Stop {} (checkpoint first)? [y/N]", s.alias),
            ),
            Self::Approve(_) => locale
                .pick(
                    "1 本次允许 · 2 会话内允许 · d 拒绝 · Esc 取消",
                    "1 allow once · 2 allow for session · d deny · Esc cancel",
                )
                .into(),
        }
    }

    pub fn paint(&self, frame: &mut Frame, rows: u16, cols: u16, locale: Locale) {
        let Self::Approve(s) = self else {
            return;
        };
        let summary = match &s.approval {
            Some(Approval::Request { summary, .. }) => summary.as_str(),
            Some(Approval::Hosted(p)) => p
                .tool
                .as_deref()
                .unwrap_or_else(|| locale.pick("未说明工具", "Tool unspecified")),
            None => return,
        };
        let width = cols.min(80);
        let text = format!(
            "{} {}
{}",
            locale.pick("权限请求", "Permission request"),
            s.alias,
            summary
        );
        let height = u16::try_from(wrapped(&text, usize::from(width)).len()).unwrap_or(u16::MAX);
        frame.overlay = Some(frame.regions.len());
        let area = finder::centred(rows, cols, height.max(2), width);
        frame.modal = Some(area);
        paint_note(frame, area, &text);
    }

    pub fn answer(self, key: Key) -> Option<Left> {
        match (self, key) {
            (Self::Stop(s), Key::Yes) => Some(Left::Control(s, Action::Stop)),
            (Self::Approve(s), key) => decision(key).map(|d| Left::Control(s, Action::Approve(d))),
            _ => None,
        }
    }
}

/// Dock the prompt even when the timeline has not received its first item.
pub(super) fn paint_card(
    frame: &mut Frame,
    hit: &mut TileHit,
    session: &Session,
    approval: &Approval,
    dim: bool,
    paint: &TilePaint<'_>,
) -> u16 {
    let locale = paint.locale;
    let widths = paint.widths;
    let body = hit.body;
    let prefix = "  ┃ ";
    let width = usize::from(body.cols).saturating_sub(widths.of(prefix));
    let answerable = approval.is_answerable();
    let mut title = if answerable {
        locale.pick("✋ 等待权限批准", "✋ Waiting for permission")
    } else {
        locale.pick("✋ 等待终端内确认", "✋ Waiting for input in terminal")
    }
    .to_owned();
    let (tool, since) = match approval {
        Approval::Hosted(p) => (p.tool.as_deref().unwrap_or_default(), Some(p.since)),
        Approval::Request { summary, .. } => (
            summary.as_str(),
            session
                .attention_since
                .and_then(chrono::DateTime::from_timestamp_millis),
        ),
    };
    if let Some(ts) = since {
        let age = brief::age(ts, chrono::Utc::now());
        let _ = write!(title, " · {age}");
    }
    let tool = crate::host_approval::tool_label(tool);
    let text = if !tool.trim().is_empty() {
        &tool
    } else if approval.is_screen_only() {
        locale.pick("终端内有待确认选项", "Prompt waiting in terminal")
    } else {
        locale.pick("未说明工具", "Tool unspecified")
    };
    let cap = usize::from(body.rows.saturating_sub(3).clamp(1, 3));
    let mut lines = wrapped(text, width);
    if lines.len() > cap {
        lines.truncate(cap);
        lines[cap - 1].push('…');
    }
    let height = 2 + lines.len() as u16;
    let bottom = body.row + body.rows - 1;
    let actions = match (paint.mode, answerable) {
        (Mode::One, true) => format!("senate session approve {}", session.alias),
        (Mode::One, false) => format!("senate attach {}", session.alias),
        (Mode::Grid, false) => locale
            .pick("[o] 打开终端处理", "[o] Open terminal to answer")
            .into(),
        (Mode::Grid, true) => {
            let full = locale.pick(
                "[1] 本次允许 · [2] 会话内允许 · [d] 拒绝 · [o] 打开终端",
                "[1] Allow once · [2] Allow for session · [d] Deny · [o] Open terminal",
            );
            let short = locale.pick(
                "[1]允许 [2]会话 [d]拒绝 [o]终端",
                "[1]Allow [2]Session [d]Deny [o]Open",
            );
            [full, short, "[1] [2] [d] [o]"]
                .into_iter()
                .find(|s| widths.of(s) <= width)
                .unwrap_or("[1][2][d][o]")
                .into()
        }
    };
    let actions = truncate_ellipsis(&actions, width, widths);
    if paint.mode == Mode::Grid {
        for (token, key) in [
            ("[1]", Key::Digit(1)),
            ("[2]", Key::Digit(2)),
            ("[d]", Key::Deny),
            ("[o]", Key::Open(Trigger::LetterO)),
        ] {
            if let Some((before, _)) = actions.split_once(token) {
                let offset = widths.of(before);
                if offset + 3 <= width {
                    hit.buttons.push((
                        Rect {
                            row: bottom,
                            col: body.col + (widths.of(prefix) + offset) as u16,
                            rows: 1,
                            cols: 3,
                        },
                        key,
                    ));
                }
            }
        }
    }
    let amber = if dim { "\x1b[0;2m" } else { "\x1b[0;33m" };
    for (row, line) in
        (bottom + 1 - height..).zip(std::iter::once(title).chain(lines).chain([actions]))
    {
        let out = frame.region(row, body.col);
        out.push_str(amber);
        erase(out, body.cols);
        out.push_str(&fit_with(
            prefix,
            usize::from(body.cols).min(widths.of(prefix)),
            widths,
        ));
        if !dim && row != bottom && row != bottom + 1 - height {
            out.push_str("\x1b[0m");
        }
        out.push_str(&truncate_ellipsis(&line, width, widths));
        out.push_str("\x1b[0m");
    }
    height
}

pub(super) fn decision(key: Key) -> Option<Decision> {
    match key {
        Key::Digit(1) => Some(Decision::Allow),
        Key::Digit(2) => Some(Decision::AllowForSession),
        Key::Deny => Some(Decision::Deny),
        _ => None,
    }
}

pub async fn remote_request<T: serde::de::DeserializeOwned>(
    client: &crate::remote::Client,
    request: &Request,
) -> anyhow::Result<T> {
    // The CLI has no device-verification ceremony for Speaker-level calls.
    let reply = client
        .app_call(request, false, crate::host::REQUEST_TIMEOUT)
        .await?;
    if let Some(error) = reply.error {
        return Err(error.into());
    }
    anyhow::ensure!(reply.ok, "remote request failed");
    Ok(serde_json::from_value(reply.result.unwrap_or_default())?)
}

async fn request<T: serde::de::DeserializeOwned>(
    paths: &Paths,
    remote: Option<&crate::remote::Client>,
    req: &Request,
) -> anyhow::Result<T> {
    match remote {
        Some(client) => remote_request(client, req).await,
        None => Ok(ipc::request(
            &paths.socket(),
            req,
            Duration::from_secs(1),
            crate::host::REQUEST_TIMEOUT,
        )
        .await?),
    }
}

pub(super) async fn act(
    paths: &Paths,
    remote: Option<&crate::remote::Client>,
    s: &Session,
    action: Action,
) -> anyhow::Result<Option<String>> {
    // The remote daemon sees the paired device. Only the client can check
    // the originating process tree before using its operator grant.
    if remote.is_some() {
        crate::daemon::approval_guard::check_host_process_tree(crate::BridgeConfig::locale_at(
            &paths.config(),
        ))
        .await?;
    }
    let senator = AliasName::bare(s.primary.parse()?);
    let selector = || async {
        match remote {
            Some(_) => Ok(ipc::SessionSelector::default()),
            None => ipc::caller_selector(&paths.socket()).await,
        }
    };
    match action {
        Action::Restore if matches!(s.state, State::Paused | State::Sleep(_)) => {
            let operation = if matches!(s.state, State::Sleep(_)) {
                Request::Wake {
                    senator,
                    attach: Some(s.key.clone()),
                }
            } else {
                Request::Resume { senator }
            };
            let resumed: ipc::ResumeReply = request(paths, remote, &operation).await?;
            Ok(Some(
                resumed.session_id.context("missing resumed session ID")?,
            ))
        }
        Action::Restore => {
            let restored: ipc::SpawnReply = request(
                paths,
                remote,
                &Request::Restore {
                    senator,
                    session: selector().await?,
                    model: Default::default(),
                },
            )
            .await?;
            Ok(Some(restored.session_id))
        }
        Action::Stop => {
            // The graceful stop: a checkpoint first (up to its timeout),
            // so it runs behind the viewer, which relists as it ends.
            let paths = paths.clone();
            let remote = remote.cloned();
            tokio::spawn(async move {
                let stopped: anyhow::Result<ipc::PauseReply> = request(
                    &paths,
                    remote.as_ref(),
                    &Request::Pause {
                        senator,
                        force: false,
                        timeout_secs: None,
                    },
                )
                .await;
                if let Err(error) = stopped {
                    tracing::warn!(error = %format!("{error:#}"), "stopping a hosted session");
                }
            });
            Ok(None)
        }
        Action::Approve(decision) => {
            if remote.is_none()
                && s.tty.as_os_str().is_empty()
                && let Some(Approval::Request { id, .. }) = &s.approval
            {
                let _: ipc::ApproveReply = request(
                    paths,
                    None,
                    &Request::Approve {
                        id: id.clone(),
                        decision,
                    },
                )
                .await?;
                return Ok(None);
            }
            // Hosted Codex/ACP relay requests, like Claude terminal prompts,
            // are decided through ApproveSession so the daemon checks the host.
            let _: ipc::ApproveSessionReply = request(
                paths,
                remote,
                &Request::ApproveSession { senator, decision },
            )
            .await?;
            Ok(None)
        }
    }
}
