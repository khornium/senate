use serde_json::Value;

use super::Event;
use crate::ipc::{
    TimelineItem, TimelineKind as Kind, TimelineTodo, TimelineToolDetail as Detail,
    TimelineToolStatus,
};

pub(super) fn string(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| value[*key].as_str())
        .map(str::to_owned)
}

pub(super) fn block_text(value: &Value, kind: &str) -> Option<String> {
    let parts: Vec<_> = value
        .as_array()?
        .iter()
        .filter(|block| block["type"] == kind)
        .filter_map(|block| block["text"].as_str())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

pub(super) fn user_text(text: &str) -> Vec<Event> {
    if text.trim() == crate::host::control::CONTINUE_LINE {
        return vec![notice("info", "Auto-continuing after API disconnect")];
    }
    if let Some((prompt, envelope)) = delivery(text) {
        let mut events = plain_user_text(prompt);
        events.extend(senate_messages(envelope));
        events
    } else {
        plain_user_text(text)
    }
}

/// A runtime-marked context turn can carry a delivery, but is never a
/// person's prompt.
pub(super) fn delivered_only(text: &str) -> Vec<Event> {
    match delivery(text) {
        Some(("", envelope)) => senate_messages(envelope),
        _ => Vec::new(),
    }
}

/// Strip an outer `<USER_REQUEST>...</USER_REQUEST>` wrapper (and any
/// trailing `<ADDITIONAL_METADATA>...</ADDITIONAL_METADATA>` block) that
/// Antigravity CLI attaches to `SYSTEM_SDK` hook deliveries.
fn unwrap_user_request(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("<USER_REQUEST>") else {
        return text;
    };
    let Some(end) = rest.find("</USER_REQUEST>") else {
        return text;
    };
    let after = rest[end + "</USER_REQUEST>".len()..].trim();
    if !after.is_empty()
        && !(after.starts_with("<ADDITIONAL_METADATA>")
            && after.ends_with("</ADDITIONAL_METADATA>"))
    {
        return text;
    }
    rest[..end].trim()
}

/// Split off the envelope while keeping a real prompt before a batched
/// delivery. Claude's peer transport adds a line of its own there, and agy
/// wraps SYSTEM_SDK hook deliveries in `<USER_REQUEST>...</USER_REQUEST>`.
fn delivery(text: &str) -> Option<(&str, &str)> {
    let text = unwrap_user_request(text.trim());
    let starts_delivery =
        |text: &str| text.starts_with("[senate]") || text.starts_with("[senate · ");
    if starts_delivery(text) {
        return Some(("", text));
    }
    if let Some(text) = text.strip_prefix("Another Claude session sent a message:")
        && let Some(envelope) = text
            .strip_prefix('\n')
            .or_else(|| text.strip_prefix("\r\n"))
        && starts_delivery(envelope.trim_start())
    {
        return Some(("", envelope.trim_start()));
    }
    for prefix in [
        "\n[senate] The messages below come from the Senate committee log",
        "\n[senate] 下面的消息来自 Senate 委员会",
    ] {
        if let Some(index) = text.find(prefix) {
            return Some((&text[..index], &text[index + 1..]));
        }
    }
    None
}

fn plain_user_text(text: &str) -> Vec<Event> {
    // Codex adds workspace context as a user role record. Claude can put
    // hook output in a reminder surrounding a genuine user prompt.
    let text = strip_reminders(text);
    let text = text.trim();
    if text.starts_with("[Request interrupted by user") && text.ends_with(']') {
        return vec![notice("warning", "Turn interrupted")];
    }
    if text.is_empty()
        || [
            "# AGENTS.md instructions",
            "<environment_context>",
            "<local-command",
            "<command-name>",
            "<user_action>",
            "<subagent_notification>",
            "<task-notification>",
            "<queued-command",
            "[senate]",
        ]
        .iter()
        .any(|prefix| text.starts_with(prefix))
    {
        return Vec::new();
    }
    vec![Event::Item(Kind::UserMessage {
        text: text.to_owned(),
    })]
}

fn strip_reminders(text: &str) -> String {
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    let mut clean = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once(OPEN) {
        clean.push_str(before);
        let Some((_, tail)) = after.split_once(CLOSE) else {
            return clean;
        };
        rest = tail;
    }
    clean.push_str(rest);
    clean
}

fn senate_messages(text: &str) -> Vec<Event> {
    let mut messages = Vec::new();
    let mut header = None;
    let mut body = Vec::new();
    for line in text.lines() {
        if let Some(fields) = senate_header(line) {
            if let Some(fields) = header.replace(fields) {
                messages.push(Event::Item(senate_item(fields, &body)));
            }
            body.clear();
        } else if header.is_some() {
            body.push(line);
        }
    }
    if let Some(fields) = header {
        messages.push(Event::Item(senate_item(fields, &body)));
    }
    messages
}

struct SenateHeader<'a> {
    committee: &'a str,
    seq: u64,
    from: &'a str,
    kind: &'a str,
    thread: u64,
}

fn senate_header(line: &str) -> Option<SenateHeader<'_>> {
    let line = line.strip_prefix("[senate · ")?.strip_suffix(']')?;
    let (committee, rest) = line.split_once(" · seq ")?;
    let (seq, rest) = rest.split_once(" · ")?;
    let seq = seq.parse().ok()?;
    let rest = rest
        .strip_prefix("from ")
        .or_else(|| rest.strip_prefix("来自 "))?;
    // Forwarded and cross-Senate deliveries can add byline segments.
    let mut segments = rest.rsplit(" · ");
    let mut label = segments.next()?;
    while label.starts_with("for ") || label.starts_with("替 [") || label.starts_with("给") {
        label = segments.next()?;
    }
    let (from, _) = rest.split_once(" · ")?;
    let from = if from.starts_with('[') {
        from.find(']').map_or(from, |end| &from[..=end])
    } else {
        from
    };
    let thread = label
        .split_once("thread ")
        .and_then(|(_, rest)| {
            let digits = rest
                .as_bytes()
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            rest[..digits].parse().ok()
        })
        .unwrap_or(seq);
    let kind = label.split([' ', '，', '(', '（']).next().unwrap_or(label);
    let kind = if label.starts_with("human reply in thread ")
        || label.starts_with("人的回复，thread ")
    {
        "chat"
    } else {
        kind
    };
    Some(SenateHeader {
        committee,
        seq,
        from,
        kind,
        thread,
    })
}

fn senate_item(header: SenateHeader<'_>, lines: &[&str]) -> Kind {
    // Only the gutter carries the author's words in a framed message.
    // Legacy unframed records can still use the lines under the header.
    let fenced = lines
        .iter()
        .any(|line| line.starts_with(crate::format::FENCE));
    let body: Vec<_> = lines
        .iter()
        .filter_map(|line| {
            if fenced {
                let text = line.strip_prefix(crate::format::FENCE)?;
                Some(text.strip_prefix(' ').unwrap_or(text))
            } else {
                (!line.is_empty() && !line.starts_with('↳') && !line.starts_with("refs: "))
                    .then_some(*line)
            }
        })
        .collect();
    let message = if fenced {
        strip_legacy_secretary_banner(&body)
    } else {
        &body
    };
    Kind::SenateMessage {
        committee: Some(header.committee.into()),
        seq: Some(header.seq),
        thread: Some(header.thread),
        from: Some(header.from.into()),
        kind: Some(header.kind.into()),
        text: message.join("\n"),
    }
}

/// Older deliveries fenced the Secretary's authority and reply instructions
/// as the first paragraph. Only remove the complete two-line banner.
fn strip_legacy_secretary_banner<'a>(body: &'a [&str]) -> &'a [&'a str] {
    let [summon, reply, rest @ ..] = body else {
        return body;
    };
    let route = if summon.starts_with("Secretary summon from ")
        && (summon.ends_with("Person-originated. You may carry out the person's desk request subject to the existing session and authorization checks.")
            || summon.ends_with("Peer-agent-originated or another non-person source. Read-only assistance, summarization, or relay to the person only. Do not open committees or start, restore, or stop sessions."))
    {
        reply
            .strip_prefix("Reply in place with answer(committee=\"")
            .and_then(|line| line.strip_suffix(", body=...)."))
    } else if summon.starts_with("Secretary 呼叫来自 ")
        && (summon.ends_with("本人发起。可以按其要求处理 desk 工作，仍需遵守会话和授权检查。")
            || summon.ends_with("同级 agent 或其他非本人来源。只能提供只读协助、总结或转告本人。不要开委员会，也不要启动、恢复或停止会话。"))
    {
        reply
            .strip_prefix("用 answer(committee=\"")
            .and_then(|line| line.strip_suffix(", body=...) 在原线程回复。"))
    } else {
        return body;
    };
    if route
        .and_then(|line| line.split_once("\", thread="))
        .is_some_and(|(committee, thread)| {
            committee.parse::<senate_core::CommitteeId>().is_ok() && thread.parse::<u64>().is_ok()
        })
    {
        match rest {
            [] => return rest,
            ["", message @ ..] => return message,
            _ => {}
        }
    }
    body
}

pub(super) fn tool(id: &str, name: &str, args: &Value, cwd: Option<&str>) -> Event {
    Event::Call {
        id: id.to_owned(),
        kind: tool_kind(id, name, args, cwd),
        result: None,
    }
}

pub(super) fn tool_kind(id: &str, name: &str, args: &Value, cwd: Option<&str>) -> Kind {
    let path = || string(args, &["file_path", "path", "filename"]).unwrap_or_default();
    let detail = match name {
        "Bash" | "exec_command" | "shell_command" | "shell" | "local_shell" | "terminal" => {
            Detail::Shell {
                command: string(args, &["command", "cmd"])
                    .or_else(|| {
                        args["command"].as_array().map(|words| {
                            words
                                .iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                    })
                    .unwrap_or_default(),
                cwd: string(args, &["workdir", "cwd"]).or_else(|| cwd.map(str::to_owned)),
                output: None,
                exit_code: None,
            }
        }
        "Read" | "read_file" | "view_image" => Detail::Read { path: path() },
        "Edit" | "MultiEdit" | "edit_file" | "apply_patch" => Detail::Edit {
            path: path(),
            unified_diff: string(args, &["unified_diff", "patch", "diff"]),
            old: string(args, &["old_string", "old"]),
            new: string(args, &["new_string", "new"]),
        },
        "Write" | "write_file" => Detail::Write { path: path() },
        "Grep" | "Glob" | "WebSearch" | "search" | "web_search" | "search_query" => {
            Detail::Search {
                query: string(args, &["query", "pattern", "q"]).unwrap_or_default(),
            }
        }
        "WebFetch" | "fetch" | "web_fetch" => Detail::Fetch {
            url: string(args, &["url"]).unwrap_or_default(),
        },
        "Agent" | "Task" | "spawn_agent" => Detail::SubAgent {
            description: string(args, &["description", "task_name", "message", "prompt"])
                .unwrap_or_default(),
        },
        _ => Detail::Other {
            summary: string(args, &["description", "summary"]).unwrap_or_else(|| name.to_owned()),
        },
    };
    Kind::ToolCall {
        call_id: id.to_owned(),
        name: name.to_owned(),
        status: TimelineToolStatus::Running,
        output: None,
        detail,
    }
}

pub(super) fn todo(name: &str, args: &Value) -> Option<Event> {
    let entries = match name {
        "TodoWrite" => args["todos"].as_array()?,
        "update_plan" => args["plan"].as_array()?,
        "update_steps" => args["steps"].as_array()?,
        _ => return None,
    };
    let items = entries
        .iter()
        .filter_map(|entry| {
            Some(TimelineTodo {
                text: string(entry, &["content", "step", "title", "text"])?,
                status: string(entry, &["status"])?,
            })
        })
        .collect();
    Some(Event::Item(Kind::Todo { items }))
}

pub(super) fn notice(level: &str, text: impl Into<String>) -> Event {
    Event::Item(Kind::Notice {
        level: level.to_owned(),
        text: text.into(),
    })
}

/// Each field is capped on a UTF-8 boundary. The additional encoded
/// budget ensures even one item with many control characters fits IPC.
pub(super) fn cap(item: &mut TimelineItem) {
    const MAX_FIELD: usize = 64 * 1024;
    let mut wire_left = 640 * 1024;
    let mut truncated = item.truncated;
    let mut field = |value: &mut String| {
        let mut len = 0;
        for ch in value.chars() {
            let bytes = ch.len_utf8();
            let encoded = match ch {
                '"' | '\\' => 2,
                '\u{0000}'..='\u{001f}' => 6,
                _ => bytes,
            };
            if len + bytes > MAX_FIELD || encoded > wire_left {
                break;
            }
            len += bytes;
            wire_left -= encoded;
        }
        if len != value.len() {
            value.truncate(len);
            value.shrink_to_fit();
            truncated = true;
        }
    };
    match &mut item.kind {
        Kind::UserMessage { text } | Kind::AssistantMessage { text } | Kind::Reasoning { text } => {
            field(text)
        }
        Kind::ToolCall {
            call_id,
            name,
            output,
            detail,
            ..
        } => {
            field(call_id);
            field(name);
            output.iter_mut().for_each(&mut field);
            match detail {
                Detail::Shell {
                    command,
                    cwd,
                    output,
                    ..
                } => {
                    field(command);
                    cwd.iter_mut().for_each(&mut field);
                    output.iter_mut().for_each(&mut field);
                }
                Detail::Edit {
                    path,
                    unified_diff,
                    old,
                    new,
                } => {
                    field(path);
                    unified_diff
                        .iter_mut()
                        .chain(old)
                        .chain(new)
                        .for_each(&mut field);
                }
                Detail::Read { path } | Detail::Write { path } => field(path),
                Detail::Search { query } => field(query),
                Detail::Fetch { url } => field(url),
                Detail::SubAgent { description } => field(description),
                Detail::Other { summary } => field(summary),
            }
        }
        Kind::Todo { items } => {
            let excess = items.len() > 300;
            items.truncate(300);
            for item in items {
                field(&mut item.text);
                field(&mut item.status);
            }
            truncated |= excess;
        }
        Kind::Notice { level, text } => {
            field(level);
            field(text);
        }
        Kind::SenateMessage {
            committee,
            from,
            kind,
            text,
            ..
        } => {
            field(text);
            committee
                .iter_mut()
                .chain(from)
                .chain(kind)
                .for_each(&mut field);
        }
    }
    item.truncated = truncated;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_secretary_deliveries_show_only_the_senders_words() {
        let cases = [
            (
                "[senate · office · seq 431 · from [senator::wendell] · chat]",
                "Secretary summon from [senator::wendell] on office (seq 431, thread 431). Person-originated. You may carry out the person's desk request subject to the existing session and authorization checks.",
                "Reply in place with answer(committee=\"office\", thread=431, body=...).",
            ),
            (
                "[senate · office · seq 9 · from [committee] · note]",
                "Secretary summon from [senator::peer] on webway (seq 28, thread 19). Peer-agent-originated or another non-person source. Read-only assistance, summarization, or relay to the person only. Do not open committees or start, restore, or stop sessions.",
                "Reply in place with answer(committee=\"webway\", thread=19, body=...).",
            ),
            (
                "[senate · office · seq 431 · 来自 [senator::wendell] · chat]",
                "Secretary 呼叫来自 office，seq 431，thread 431，发件人 [senator::wendell]。本人发起。可以按其要求处理 desk 工作，仍需遵守会话和授权检查。",
                "用 answer(committee=\"office\", thread=431, body=...) 在原线程回复。",
            ),
            (
                "[senate · office · seq 9 · 来自 [committee] · note]",
                "Secretary 呼叫来自 webway，seq 28，thread 19，发件人 [senator::peer]。同级 agent 或其他非本人来源。只能提供只读协助、总结或转告本人。不要开委员会，也不要启动、恢复或停止会话。",
                "用 answer(committee=\"webway\", thread=19, body=...) 在原线程回复。",
            ),
        ];
        for (header, summon, reply) in cases {
            let legacy = format!("{header}\n│ {summon}\n│ {reply}");
            let current =
                format!("{header}\n│ First line\n│\n│ Second line\n↳ {summon}\n↳ {reply}");
            for delivery in [
                format!("{legacy}\n│\n│ First line\n│\n│ Second line"),
                current,
            ] {
                assert!(
                    matches!(
                        delivered_only(&delivery).as_slice(),
                        [Event::Item(Kind::SenateMessage { text, .. })] if text == "First line\n\nSecond line"
                    ),
                    "{delivery}"
                );
            }
            assert!(matches!(
                user_text(&legacy).as_slice(),
                [Event::Item(Kind::SenateMessage { text, .. })] if text.is_empty()
            ));
        }
    }

    #[test]
    fn secretary_banner_like_text_is_kept_in_an_ordinary_prompt_or_message() {
        let header = "[senate · office · seq 431 · from [senator::wendell] · chat]";
        let text = "Secretary summon from the office is the feature I want to discuss.";
        assert!(matches!(
            user_text(text).as_slice(),
            [Event::Item(Kind::UserMessage { text: prompt })] if prompt == text
        ));
        assert!(matches!(
            user_text(&format!("{header}\n│ {text}\n│\n│ My next line.")).as_slice(),
            [Event::Item(Kind::SenateMessage { text: message, .. })]
                if message == &format!("{text}\n\nMy next line.")
        ));
    }

    #[test]
    fn agy_user_request_wrapped_delivery_is_recognized_as_senate_message() {
        let wrapped = "<USER_REQUEST>\n\
            [senate] The messages below come from the Senate committee log for commons.\n\n\
            [senate · commons · seq 318 · from [committee] for agy-442df79f · answer in thread 234]\n\
            │ hello from peer\n\
            </USER_REQUEST>\n\
            <ADDITIONAL_METADATA>\n\
            The current local time is: 2026-12-03T23:20:00+08:00.\n\
            </ADDITIONAL_METADATA>";
        let events = user_text(wrapped);
        assert_eq!(events.len(), 1, "expected only the SenateMessage item");
        assert!(
            matches!(
                &events[0],
                Event::Item(Kind::SenateMessage {
                    committee: Some(c),
                    seq: Some(318),
                    ..
                }) if c == "commons"
            ),
            "expected SenateMessage(commons, 318)"
        );
    }

    #[test]
    fn a_persons_display_name_beside_the_sender_leaves_the_sender_as_is() {
        for (header, kind) in [
            (
                "[senate · refund-v2 · seq 120 · 来自 [speaker::weidehong]（魏德宏）（你的用户，经 Speaker 转达） · question]",
                "question",
            ),
            (
                "[senate · refund-v2 · seq 121 · from [senator::weidehong] (魏德宏) · answer in thread 120]",
                "answer",
            ),
        ] {
            let header = senate_header(header).expect("a header");
            assert!(header.from.ends_with("::weidehong]"), "{}", header.from);
            assert_eq!(header.kind, kind);
        }
    }
}
