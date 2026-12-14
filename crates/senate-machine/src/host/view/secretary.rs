//! The viewer's messaging overlay. IPC stays behind the bridge.

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant};

use senate_core::{
    CommitteeId, ConferenceDetail, ConferenceId, ConferenceList, Locale, SenatorName, Seq,
};
use senate_markdown::{Color, Terminal};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::timeline::clip_ansi;
use super::{
    Frame, Left, OverlayAnchor, Rect, Session, Trigger, Widths, alt_task, at, fit_with, scroll,
};

pub type SecretaryCall<'a, T = ()> = Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send + 'a>>;

/// The operator's selected session when the composer was opened.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SecretaryContext {
    pub committee: String,
    pub alias: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SecretaryPrompt {
    pub senator: Option<SenatorTarget>,
    pub text: String,
    pub context: Option<SecretaryContext>,
    pub thread: Option<SecretaryThread>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SenatorTarget {
    pub committee: CommitteeId,
    pub primary: SenatorName,
}

impl SenatorTarget {
    pub(super) fn of(session: &Session) -> Option<Self> {
        Some(Self {
            committee: session.committee.parse().ok()?,
            primary: session.primary.parse().ok()?,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Target {
    #[default]
    Secretary,
    Context(SecretaryContext),
    Senator(SenatorTarget),
    Conference(ConferenceId),
}

fn alias(session: &Session) -> &str {
    session.alias.rsplit("::").next().unwrap_or(&session.alias)
}

fn secretary_label(locale: Locale) -> &'static str {
    locale.pick("✦ 秘书", "✦ sec")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretaryThread {
    pub committee: CommitteeId,
    pub root: Seq,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SecretaryUpdate {
    Thread(SecretaryThread),
    Progress { status: String, steps: Vec<String> },
    Reply(String),
}

/// Runs on the viewer's runtime. Opening the full session runs after the
/// viewer gives up its raw terminal.
pub trait SecretaryBridge: Send + Sync {
    fn ask(
        &self,
        prompt: SecretaryPrompt,
        updates: mpsc::UnboundedSender<SecretaryUpdate>,
    ) -> SecretaryCall<'_>;

    fn open_session(&self) -> SecretaryCall<'_>;

    fn conferences(&self) -> SecretaryCall<'_, ConferenceList> {
        Box::pin(async {
            Ok(ConferenceList {
                conferences: Vec::new(),
            })
        })
    }

    fn read_conference(&self, _id: ConferenceId) -> SecretaryCall<'_, ConferenceDetail> {
        Box::pin(async { anyhow::bail!("Conference reading is unavailable") })
    }

    fn post_conference(&self, _id: ConferenceId, _body: String) -> SecretaryCall<'_> {
        Box::pin(async { anyhow::bail!("Conference posting is unavailable") })
    }
}

#[derive(Default)]
pub struct SecretaryOptions {
    pub initial_secretary_prompt: Option<String>,
    pub secretary_peek: bool,
    pub bridge: Option<Arc<dyn SecretaryBridge>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Input {
    Insert(char),
    Backspace,
    Clear,
    Tab,
    Cycle(isize),
    Task(usize),
    Dismiss,
    Secretary,
    Send,
    Close,
    New,
    Open,
    Scroll(isize),
    Page(isize),
}

#[derive(Default)]
pub(super) struct Secretary {
    pub(super) expanded: bool,
    pub(super) bridge: Option<Arc<dyn SecretaryBridge>>,
    tasks: Vec<(Target, Conversation)>,
    active: usize,
    pub(super) pasting: bool,
}

#[derive(Default)]
struct Conversation {
    label: String,
    session: Option<Session>,
    draft: String,
    scroll: usize,
    started: Option<Instant>,
    last_activity: Option<Instant>,
    unread: bool,
    status: String,
    steps: Vec<String>,
    reply: Option<String>,
    thread: Option<SecretaryThread>,
    error: Option<String>,
    request: Option<ActiveRequest>,
}

struct ActiveRequest {
    updates: mpsc::UnboundedReceiver<SecretaryUpdate>,
    job: JoinHandle<anyhow::Result<()>>,
    conference_draft: Option<String>,
}

impl Drop for ActiveRequest {
    fn drop(&mut self) {
        self.job.abort();
    }
}

impl Secretary {
    pub(super) fn working(&self) -> bool {
        self.tasks.iter().any(|(_, task)| task.working())
    }

    pub(super) fn recently_active(&self, now: Instant) -> bool {
        self.tasks.iter().any(|(target, conversation)| {
            !matches!(target, Target::Senator(_) | Target::Conference(_))
                && (conversation.working()
                    || conversation.last_activity.is_some_and(|last| {
                        now.saturating_duration_since(last) <= Duration::from_secs(15)
                    }))
        })
    }

    fn open_target(&mut self, target: Target) {
        let index = self.tasks.iter().position(|(key, _)| *key == target);
        self.active = index.unwrap_or_else(|| {
            let index = self.tasks.len();
            self.tasks.push((target, Conversation::default()));
            index
        });
        self.select(self.active);
    }

    pub(super) fn select(&mut self, index: usize) {
        if let Some((_, task)) = self.tasks.get_mut(index) {
            task.unread = false;
            self.active = index;
            self.expanded = true;
        }
    }

    pub(super) fn open(&mut self, selected: Option<&Session>) {
        let target = match selected {
            Some(session) if !session.committee.is_empty() => Target::Context(SecretaryContext {
                committee: session.committee.clone(),
                alias: alias(session).to_owned(),
            }),
            _ => Target::Secretary,
        };
        self.open_target(target);
    }

    pub(super) fn open_senator(&mut self, session: &Session) -> bool {
        let Some(senator) = SenatorTarget::of(session) else {
            return false;
        };
        self.open_target(Target::Senator(senator));
        let task = self.current_mut();
        let mark = if session.chair { "♛" } else { "●" };
        task.label = format!("{mark} {}", alias(session));
        task.session = Some(session.clone());
        true
    }

    pub(super) fn open_conference(&mut self, id: ConferenceId, topic: &str) {
        self.open_target(Target::Conference(id));
        self.current_mut().label = format!("↳ {topic}");
    }

    pub(super) fn seed(&mut self, text: String, selected: Option<&Session>, locale: Locale) {
        self.open(selected);
        self.current_mut().draft = text;
        self.send(locale);
    }

    fn current_mut(&mut self) -> &mut Conversation {
        &mut self.tasks[self.active].1
    }

    fn cycle(&mut self, delta: isize) {
        let index = (self.active as isize + delta).rem_euclid(self.tasks.len() as isize);
        self.select(index as usize);
    }

    fn dismiss(&mut self) {
        self.tasks.remove(self.active);
        if self.tasks.is_empty() {
            self.active = 0;
            self.expanded = false;
        } else {
            self.select(self.active.min(self.tasks.len() - 1));
        }
    }

    pub(super) fn focused_task(&self) -> Option<usize> {
        self.expanded.then_some(self.active)
    }

    pub(super) fn has_tasks(&self) -> bool {
        !self.tasks.is_empty()
    }

    fn send(&mut self, locale: Locale) {
        let bridge = self.bridge.clone();
        let target = self.tasks[self.active].0.clone();
        let (senator, context) = match &target {
            Target::Senator(senator) => (Some(senator.clone()), None),
            Target::Context(context) => (None, Some(context.clone())),
            Target::Secretary | Target::Conference(_) => (None, None),
        };
        let conversation = self.current_mut();
        if conversation.working() || conversation.draft.trim().is_empty() {
            return;
        }
        let Some(bridge) = bridge else {
            conversation.error = Some(unavailable(locale).into());
            return;
        };
        let prompt = SecretaryPrompt {
            text: std::mem::take(&mut conversation.draft),
            senator,
            context,
            thread: conversation.thread.clone(),
        };
        let (send, updates) = mpsc::unbounded_channel();
        let conference_draft = matches!(target, Target::Conference(_)).then(|| prompt.text.clone());
        let job = tokio::spawn(async move {
            match target {
                Target::Conference(id) => bridge.post_conference(id, prompt.text).await,
                _ => bridge.ask(prompt, send).await,
            }
        });
        let now = Instant::now();
        *conversation = Conversation {
            label: std::mem::take(&mut conversation.label),
            session: conversation.session.take(),
            started: Some(now),
            last_activity: Some(now),
            thread: conversation.thread.take(),
            request: Some(ActiveRequest {
                updates,
                job,
                conference_draft,
            }),
            ..Conversation::default()
        };
    }

    pub(super) async fn receive(&mut self, locale: Locale) {
        poll_fn(|cx| {
            for (i, (_, conversation)) in self.tasks.iter_mut().enumerate() {
                let visible = self.expanded && i == self.active;
                if let Poll::Ready(posted) = conversation.poll_receive(cx, visible, locale) {
                    if visible && posted && conversation.draft.is_empty() {
                        self.expanded = false;
                    }
                    return Poll::Ready(());
                }
            }
            Poll::Pending
        })
        .await;
    }

    pub(super) fn set_error(&mut self, error: String) {
        if self.tasks.is_empty() {
            self.open(None);
        }
        let conversation = self.current_mut();
        conversation.error = Some(error);
        conversation.scroll = 0;
    }

    pub(super) fn pills(
        &self,
        locale: Locale,
        width: usize,
        widths: Widths,
    ) -> impl Iterator<Item = (String, &'static str)> {
        let default = (
            fit_with(&format!("[1] {}", secretary_label(locale)), width, widths),
            "\x1b[0;2m",
        );
        self.tasks.is_empty().then_some(default).into_iter().chain(
            self.tasks
                .iter()
                .enumerate()
                .map(move |(i, (target, task))| {
                    let mut pill = if i < 9 {
                        format!("[{}] ", i + 1)
                    } else {
                        String::new()
                    };
                    match target {
                        Target::Secretary => pill.push_str(secretary_label(locale)),
                        Target::Context(context) => {
                            pill.push_str(secretary_label(locale));
                            pill.push_str(" · ");
                            pill.push_str(&context.alias);
                        }
                        Target::Senator(_) | Target::Conference(_) => pill.push_str(&task.label),
                    }
                    let state = if task.working() {
                        " ◌"
                    } else if task.error.is_some() {
                        " !"
                    } else if task.reply.is_some() {
                        " ✓"
                    } else {
                        ""
                    };
                    let state = if widths.of(state) + 4 <= width {
                        state
                    } else {
                        ""
                    };
                    let label = fit_with(&pill, width - widths.of(state), widths);
                    let pill = format!("{}{state}", label.trim_end());
                    let style = if self.expanded && i == self.active {
                        "\x1b[0;1;36m"
                    } else if task.error.is_some() || task.unread {
                        "\x1b[0;1;33m"
                    } else {
                        "\x1b[0;2m"
                    };
                    (pill, style)
                }),
        )
    }

    pub(super) fn input(
        &mut self,
        pending: &mut Vec<u8>,
        panel: Rect,
        locale: Locale,
        widths: Widths,
    ) -> (bool, Option<super::Left>) {
        let mut dirty = false;
        let mut consumed = 0;
        let (end, detach) = super::split_input(pending);
        if detach {
            pending.clear();
            return (dirty, Some(Left::Quit));
        }
        while self.expanded && consumed < end {
            let Some((len, input)) = self.decode(&pending[consumed..end]) else {
                break;
            };
            consumed += len;
            let Some(input) = input else { continue };
            dirty = true;
            let (target, conversation) = &mut self.tasks[self.active];
            let conference = matches!(target, Target::Conference(_));
            let targeted = conference || matches!(target, Target::Senator(_));
            match input {
                Input::Insert(ch) => conversation.draft.push(ch),
                Input::Backspace => {
                    conversation.draft.pop();
                }
                Input::Clear => conversation.draft.clear(),
                Input::Tab if conversation.draft.is_empty() => self.cycle(1),
                Input::Tab => {}
                Input::Cycle(delta) => self.cycle(delta),
                Input::Task(index) => self.select(index),
                Input::Dismiss => self.dismiss(),
                Input::Send => self.send(locale),
                Input::Close => self.expanded = false,
                Input::Secretary if targeted => {
                    let session = conversation.session.clone();
                    self.open(session.as_ref());
                }
                Input::Secretary => self.expanded = false,
                Input::New if conference && conversation.working() => {}
                Input::New => {
                    *conversation = Conversation {
                        label: std::mem::take(&mut conversation.label),
                        session: conversation.session.take(),
                        ..Conversation::default()
                    };
                }
                Input::Open => {
                    let leave = match (target, &conversation.session) {
                        (Target::Senator(_), Some(session))
                            if session.tty.as_os_str().is_empty() =>
                        {
                            self.set_error(super::chat_only(locale, true).into());
                            None
                        }
                        (Target::Senator(_), Some(session)) => {
                            self.expanded = false;
                            Some(Left::Attach(session.clone(), Trigger::Overlay))
                        }
                        (Target::Conference(_), _) => None,
                        _ if self.bridge.is_some() => Some(Left::OpenSecretary),
                        _ => {
                            self.set_error(unavailable(locale).into());
                            None
                        }
                    };
                    if leave.is_some() {
                        pending.drain(..consumed);
                        return (dirty, leave);
                    }
                }
                Input::Scroll(delta) | Input::Page(delta) => {
                    let inner = content_width(panel.cols, widths);
                    if inner == 0 || panel.rows <= 3 {
                        continue;
                    }
                    let lines = conversation.lines(widths, inner).len();
                    let room = usize::from(panel_height(lines, panel.rows) - 3);
                    let delta = if matches!(input, Input::Page(_)) {
                        delta * room as isize
                    } else {
                        delta
                    };
                    conversation.scroll = conversation
                        .scroll
                        .min(lines.saturating_sub(room))
                        .saturating_add_signed(delta)
                        .min(lines.saturating_sub(room));
                }
            }
        }
        pending.drain(..consumed);
        // split_input holds a trailing Escape as a possible CSI prefix.
        // The composer treats a standalone Escape as a close key.
        if self.expanded && !self.pasting && pending.as_slice() == b"\x1b" {
            pending.clear();
            self.expanded = false;
            dirty = true;
        }
        (dirty, None)
    }

    fn decode(&mut self, bytes: &[u8]) -> Option<(usize, Option<Input>)> {
        use Input::*;
        match scroll::mouse(bytes) {
            scroll::Mouse::Report { len, scroll } => {
                return Some((
                    len,
                    (!self.pasting && scroll != 0).then_some(Scroll(scroll)),
                ));
            }
            scroll::Mouse::Button { .. } | scroll::Mouse::Incomplete => return None,
            _ => {}
        }
        if bytes[0] == 0x1b {
            if bytes[1] == b'[' {
                let end = bytes[2..].iter().position(|b| (0x40..=0x7e).contains(b))? + 3;
                // A shortcut on a non-Latin layout, by its US-layout key.
                let layout = super::super::keyboard::base_layout_key(&bytes[..end]);
                let key = layout.as_deref().unwrap_or(&bytes[..end]);
                match key {
                    b"\x1b[200~" => self.pasting = true,
                    b"\x1b[201~" => self.pasting = false,
                    _ if !self.pasting => {
                        let input = match key {
                            b"\x1b[A" => Some(Scroll(1)),
                            b"\x1b[B" => Some(Scroll(-1)),
                            b"\x1b[5~" => Some(Page(1)),
                            b"\x1b[6~" => Some(Page(-1)),
                            b"\x1b[13u" | b"\x1b[13;1u" | b"\x1b[13;1:1u" => Some(Send),
                            b"\x1b[9u" | b"\x1b[9;1u" | b"\x1b[9;1:1u" => Some(Tab),
                            b"\x1b[27u" | b"\x1b[27;1u" | b"\x1b[27;1:1u" => Some(Close),
                            b"\x1b[107;5u" | b"\x1b[107;5:1u" => Some(Secretary),
                            b"\x1b[110;5u" | b"\x1b[110;5:1u" => Some(New),
                            b"\x1b[111;5u" | b"\x1b[111;5:1u" => Some(Open),
                            b"\x1b[127u" | b"\x1b[127;1u" | b"\x1b[127;1:1u" => Some(Backspace),
                            b"\x1b[1;5C" | b"\x1b[112;5u" | b"\x1b[112;5:1u" => Some(Cycle(1)),
                            b"\x1b[1;5D" => Some(Cycle(-1)),
                            b"\x1b[119;5u" | b"\x1b[119;5:1u" => Some(Dismiss),
                            _ => alt_task(key).map(Task),
                        };
                        return Some((end, input));
                    }
                    _ => {}
                }
                return Some((end, None));
            }
            if bytes[1] == b'O' {
                let input = match *bytes.get(2)? {
                    b'A' => Some(Scroll(1)),
                    b'B' => Some(Scroll(-1)),
                    _ => None,
                };
                return Some((3, input.filter(|_| !self.pasting)));
            }
            let input = if self.pasting {
                None
            } else {
                alt_task(&bytes[..2]).map(Task)
            };
            return Some((2, input));
        }
        if bytes[0].is_ascii_control() {
            let input = if self.pasting {
                matches!(bytes[0], b'\r' | b'\n' | b'\t').then_some(Insert(' '))
            } else {
                match bytes[0] {
                    0x03 => Some(Close),
                    0x0b => Some(Secretary),
                    0x0e => Some(New),
                    0x0f => Some(Open),
                    0x10 => Some(Cycle(1)),
                    0x15 => Some(Clear),
                    0x17 => Some(Dismiss),
                    0x08 | 0x7f => Some(Backspace),
                    b'\r' | b'\n' => Some(Send),
                    b'\t' => Some(Tab),
                    _ => None,
                }
            };
            return Some((1, input));
        }
        let len = match bytes[0] {
            0..=0x7f => 1,
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => return Some((1, None)),
        };
        let input = std::str::from_utf8(bytes.get(..len)?)
            .ok()
            .and_then(|s| s.chars().next())
            .filter(|ch| !ch.is_control())
            .map(Insert);
        Some((len, input))
    }

    pub(super) fn paint(
        &self,
        frame: &mut Frame,
        mut area: Rect,
        locale: Locale,
        widths: Widths,
    ) -> Option<(u16, u16)> {
        let (target, conversation) = self.tasks.get(self.active)?;
        let inner = content_width(area.cols, widths);
        if !self.expanded || area.rows < 3 || inner == 0 {
            return None;
        }
        let lines = conversation.lines(widths, inner);
        let height = panel_height(lines.len(), area.rows);
        area.row += area.rows - height;
        area.rows = height;
        frame.modal = Some(area);
        frame.overlay.get_or_insert(frame.regions.len());

        const BORDER: &str = "\x1b[0;2m";
        const GOLD: &str = "\x1b[0;1;33m";
        const TITLE: &str = "\x1b[0;1m";
        let header = match target {
            Target::Senator(_) | Target::Conference(_) => conversation.label.clone(),
            Target::Context(ctx) => format!("{} · {}", secretary_label(locale), ctx.committee),
            Target::Secretary => secretary_label(locale).to_owned(),
        };
        let rule = |cols: usize| {
            let glyph = widths.of("─").max(1);
            format!("{}{}", "─".repeat(cols / glyph), " ".repeat(cols % glyph))
        };
        let state = conversation.indicator();
        let status_cols = if state.is_empty() || widths.of(&state) + 2 >= inner {
            0
        } else {
            widths.of(&state) + 2
        };
        let heading_cols = inner - status_cols;
        let heading = fit_with(&format!(" {header} "), heading_cols, widths);
        let heading = if inner >= 2 {
            heading.trim_end()
        } else {
            &heading
        };
        let out = row(frame, area, 0, BORDER);
        out.push('╭');
        out.push_str(if header.starts_with('●') {
            TITLE
        } else {
            GOLD
        });
        out.push_str(heading);
        out.push_str(BORDER);
        let heading_width = widths.of(heading);
        let gap = heading_cols.saturating_sub(heading_width);
        if gap > 0 {
            out.push(' ');
            out.push_str(&rule(gap - 1));
        }
        if status_cols > 0 {
            out.push(' ');
            out.push_str(GOLD);
            out.push_str(&state);
            out.push_str(BORDER);
            out.push(' ');
        }
        out.push_str("╮\x1b[0m");

        let room = usize::from(height - 3);
        let end = lines
            .len()
            .saturating_sub(conversation.scroll.min(lines.len().saturating_sub(room)));
        for (i, text) in lines[end.saturating_sub(room)..end].iter().enumerate() {
            let out = row(frame, area, i as u16 + 1, BORDER);
            out.push_str("│\x1b[0m");
            out.push_str(text);
            at(
                out,
                area.row + i as u16 + 1,
                area.col + area.cols - widths.of("│") as u16,
            );
            out.push_str(BORDER);
            out.push_str("│\x1b[0m");
        }

        let composer_row = height - 2;
        let prefix = " ❯ ";
        let prefix_width = widths.of(prefix);
        let budget = inner.saturating_sub(prefix_width + 1);
        let mut start = conversation.draft.len();
        let mut used = 0;
        for (i, ch) in conversation.draft.char_indices().rev() {
            let cols = widths.of(ch.encode_utf8(&mut [0; 4]));
            if used + cols > budget {
                break;
            }
            start = i;
            used += cols;
        }
        let out = row(frame, area, composer_row, BORDER);
        out.push_str("│\x1b[0m");
        out.push_str(&fit_with(
            &format!("{prefix}{}", &conversation.draft[start..]),
            inner,
            widths,
        ));
        out.push_str(BORDER);
        out.push_str("│\x1b[0m");

        let out = row(frame, area, height - 1, BORDER);
        out.push_str(&format!("╰{}╯\x1b[0m", rule(inner)));
        Some((
            area.row + composer_row,
            area.col + (widths.of("│") + (prefix_width + used).min(inner - 1)) as u16,
        ))
    }
}

pub(super) fn unavailable(locale: Locale) -> &'static str {
    locale.pick(
        "此查看器无法发送消息。",
        "Messaging is unavailable in this viewer.",
    )
}

impl Conversation {
    fn working(&self) -> bool {
        self.started.is_some()
    }

    fn indicator(&self) -> String {
        match self.started {
            Some(started) => format!("◌ {}s", started.elapsed().as_secs()),
            None if self.error.is_some() => "!".into(),
            None if self.reply.is_some() => "✓".into(),
            None => String::new(),
        }
    }

    fn poll_receive(&mut self, cx: &mut Context<'_>, visible: bool, locale: Locale) -> Poll<bool> {
        let Some(request) = &mut self.request else {
            return Poll::Pending;
        };
        match ready!(request.updates.poll_recv(cx)) {
            Some(SecretaryUpdate::Thread(thread)) => self.thread = Some(thread),
            Some(SecretaryUpdate::Progress { status, steps }) => {
                self.status = status;
                self.steps = steps;
            }
            Some(SecretaryUpdate::Reply(reply)) => {
                self.reply = Some(reply);
                self.unread = !visible;
                self.scroll = 0;
                self.started = None;
            }
            None => {
                let result = ready!(Pin::new(&mut request.job).poll(cx));
                let conference_draft = request.conference_draft.take();
                self.request = None;
                self.started = None;
                if let Some(text) = conference_draft {
                    if matches!(result, Ok(Ok(()))) {
                        self.last_activity = Some(Instant::now());
                        return Poll::Ready(true);
                    }
                    self.draft.insert_str(0, &text);
                }
                if self.reply.is_none() {
                    let error = match result {
                        Ok(Err(error)) => format!("{error:#}"),
                        Err(error) => error.to_string(),
                        Ok(Ok(())) => locale.pick("未收到答复。", "No reply received.").into(),
                    };
                    self.error = Some(error);
                    self.unread = !visible;
                    self.scroll = 0;
                }
            }
        }
        self.last_activity = Some(Instant::now());
        Poll::Ready(false)
    }

    fn lines(&self, widths: Widths, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.status.is_empty() {
            push_wrapped(&mut lines, &self.status, widths, width);
        }
        for step in &self.steps {
            push_wrapped(&mut lines, &format!("▸ {step}"), widths, width);
        }
        if let Some(reply) = &self.reply {
            let clean: String = reply
                .chars()
                .filter(|&ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
                .collect();
            let markdown =
                crate::format::markdown_for(Terminal::new(width, Color::Ansi256), &clean);
            if !lines.is_empty() {
                lines.push(String::new());
            }
            lines.extend(markdown.lines().map(|line| clip_ansi(line, width, widths)));
        }
        if let Some(error) = &self.error {
            push_wrapped(&mut lines, error, widths, width);
        }
        lines
    }
}

pub(super) fn panel((rows, cols): (u16, u16), side: u16, anchor: OverlayAnchor) -> Rect {
    let available = cols - side;
    let percent = if side == 0 { 72 } else { 80 };
    let width = ((u32::from(available) * percent / 100).clamp(48, 96) as u16).min(available);
    let height = ((u32::from(rows) * 60 / 100) as u16)
        .max(3)
        .min(rows.saturating_sub(2));
    Rect {
        row: rows.saturating_sub(1 + height),
        col: match anchor {
            OverlayAnchor::Left => side,
            OverlayAnchor::Right => cols - width,
        },
        rows: height,
        cols: width,
    }
}

fn content_width(width: u16, widths: Widths) -> usize {
    usize::from(width).saturating_sub(2 * widths.of("│"))
}

fn panel_height(lines: usize, cap: u16) -> u16 {
    lines.saturating_add(3).min(usize::from(cap)) as u16
}

fn row<'a>(frame: &'a mut Frame, area: Rect, offset: u16, style: &str) -> &'a mut String {
    let out = frame.region(area.row + offset, area.col);
    out.push_str(style);
    super::erase(out, area.cols);
    out
}

fn push_wrapped(lines: &mut Vec<String>, text: &str, widths: Widths, width: usize) {
    for line in text.split('\n') {
        let mut wrapped = String::new();
        let mut used = 0;
        for ch in line.chars().filter(|ch| !ch.is_control()) {
            let cols = widths.of(ch.encode_utf8(&mut [0; 4]));
            if used + cols > width && !wrapped.is_empty() {
                lines.push(std::mem::take(&mut wrapped));
                used = 0;
            }
            if cols <= width {
                wrapped.push(ch);
                used += cols;
            }
        }
        lines.push(wrapped);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(mpsc::UnboundedSender<SecretaryPrompt>);

    impl SecretaryBridge for Fixture {
        fn ask(
            &self,
            prompt: SecretaryPrompt,
            updates: mpsc::UnboundedSender<SecretaryUpdate>,
        ) -> SecretaryCall<'_> {
            Box::pin(async move {
                let committee = prompt.senator.as_ref().map_or_else(
                    || CommitteeId::new("office").unwrap(),
                    |senator| senator.committee.clone(),
                );
                self.0.send(prompt)?;
                updates.send(SecretaryUpdate::Thread(SecretaryThread {
                    committee,
                    root: Seq(1),
                }))?;
                updates.send(SecretaryUpdate::Progress {
                    status: "Inspecting".into(),
                    steps: vec!["Read inventory".into()],
                })?;
                updates.send(SecretaryUpdate::Reply("**Ready**".into()))?;
                Ok(())
            })
        }

        fn open_session(&self) -> SecretaryCall<'_> {
            Box::pin(async { Ok(()) })
        }
    }

    #[test]
    fn composer_shortcuts_work_on_a_non_latin_layout() {
        let mut secretary = Secretary::default();
        let decode = |secretary: &mut Secretary, key: &[u8]| {
            let (len, input) = secretary.decode(key).unwrap();
            assert_eq!(len, key.len());
            input
        };
        // Ctrl+Л, Ctrl+Т, Ctrl+Щ, Ctrl+З, Ctrl+Ц on a Russian layout.
        for (key, input) in [
            (&b"\x1b[1083::107;5u"[..], Input::Secretary),
            (b"\x1b[1090::110;5:1u", Input::New),
            (b"\x1b[1097::111;5u", Input::Open),
            (b"\x1b[1079::112;5u", Input::Cycle(1)),
            (b"\x1b[1094::119;5u", Input::Dismiss),
        ] {
            assert_eq!(decode(&mut secretary, key), Some(input));
        }
        // The same keys unmodified are the layout's letters, not shortcuts.
        assert_eq!(decode(&mut secretary, b"\x1b[1083::107;1u"), None);
    }

    #[tokio::test]
    async fn composer_submits_context_tracks_replies_and_resets_the_thread() {
        let (send, mut prompts) = mpsc::unbounded_channel();
        let mut secretary = Secretary {
            bridge: Some(Arc::new(Fixture(send))),
            ..Secretary::default()
        };
        let selected = Session {
            committee: "alpha".into(),
            alias: "alpha::builder".into(),
            ..Session::default()
        };
        secretary.seed("first".into(), Some(&selected), Locale::En);
        assert!(secretary.expanded);
        assert!(secretary.working());
        let first = prompts.recv().await.unwrap();
        assert_eq!(first.text, "first");
        assert_eq!(
            first.context,
            Some(SecretaryContext {
                committee: "alpha".into(),
                alias: "builder".into(),
            })
        );
        assert!(first.thread.is_none());
        let input = |secretary: &mut Secretary, keys: &[u8]| {
            secretary.input(
                &mut keys.to_vec(),
                panel((24, 100), 0, OverlayAnchor::Left),
                Locale::En,
                Widths::WIDEST,
            )
        };
        input(&mut secretary, b"\x1b");
        secretary.receive(Locale::En).await;
        secretary.receive(Locale::En).await;
        let pill = |secretary: &Secretary, locale| {
            secretary
                .pills(locale, 80, Widths::WIDEST)
                .next()
                .unwrap()
                .0
        };
        assert_eq!(pill(&secretary, Locale::En), "[1] ✦ sec · builder ◌");
        secretary.receive(Locale::En).await;
        assert_eq!(pill(&secretary, Locale::Zh), "[1] ✦ 秘书 · builder ✓");

        secretary.open(Some(&selected));
        let lines = secretary.current_mut().lines(Widths::WIDEST, 55);
        assert!(lines.contains(&"▸ Read inventory".into()));
        assert!(lines.iter().any(|line| line.contains("\x1b[1mReady")));
        secretary.receive(Locale::En).await;
        input(&mut secretary, b"follow-up\r");
        let next = prompts.recv().await.unwrap();
        assert_eq!(next.context, first.context);
        assert_eq!(next.thread.unwrap().root, Seq(1));

        // Starting over drops the old receiver, including any pending reply.
        input(&mut secretary, b"\x0e\x1b[200~new\nthread\x1b[201~\r");
        let third = prompts.recv().await.unwrap();
        assert!(third.thread.is_none());
        assert_eq!(third.text, "new thread");
        assert!(matches!(
            input(&mut secretary, b"\x0f").1,
            Some(super::super::Left::OpenSecretary)
        ));
    }

    #[tokio::test]
    async fn switching_targets_keeps_threads_and_updates_bound_to_their_recipients() {
        let (send, mut prompts) = mpsc::unbounded_channel();
        let mut overlay = Secretary {
            bridge: Some(Arc::new(Fixture(send))),
            ..Secretary::default()
        };
        let selected = Session {
            committee: "alpha".into(),
            alias: "alpha::lead".into(),
            primary: "agy-native".into(),
            chair: true,
            ..Session::default()
        };
        let input = |overlay: &mut Secretary, keys: &[u8]| {
            overlay.input(
                &mut keys.to_vec(),
                panel((24, 100), 0, OverlayAnchor::Left),
                Locale::En,
                Widths::WIDEST,
            )
        };
        overlay.open(None);
        input(&mut overlay, b"status\r");
        let secretary = prompts.recv().await.unwrap();
        assert!(secretary.senator.is_none() && secretary.thread.is_none());

        assert!(overlay.open_senator(&selected));
        input(&mut overlay, b"hello\r");
        let first = prompts.recv().await.unwrap();
        assert_eq!(first.senator, SenatorTarget::of(&selected));
        assert!(first.context.is_none() && first.thread.is_none());

        overlay.open_conference("conf-example".parse().unwrap(), "Planning");
        input(&mut overlay, b"remember this");
        input(&mut overlay, b"\t");
        assert_eq!(overlay.active, 2, "Tab preserves the composer with a draft");
        input(&mut overlay, b"\x10");
        assert_eq!(overlay.active, 0);
        input(&mut overlay, b"\x1b[1;5D");
        assert_eq!(overlay.current_mut().draft, "remember this");
        input(&mut overlay, b"\x1b2");
        assert_eq!(overlay.active, 1);
        input(&mut overlay, b"\x1b");

        let pills = |overlay: &Secretary| {
            overlay
                .pills(Locale::En, 80, Widths::WIDEST)
                .map(|p| p.0)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            pills(&overlay),
            ["[1] ✦ sec ◌", "[2] ♛ lead ◌", "[3] ↳ Planning"]
        );
        for _ in 0..8 {
            overlay.receive(Locale::En).await;
        }
        assert_eq!(
            pills(&overlay),
            ["[1] ✦ sec ✓", "[2] ♛ lead ✓", "[3] ↳ Planning"]
        );
        assert!(overlay.tasks[0].1.unread && overlay.tasks[1].1.unread);
        overlay.select(1);
        assert!(overlay.tasks[0].1.unread && !overlay.tasks[1].1.unread);
        input(&mut overlay, b"again\r");
        let next = prompts.recv().await.unwrap();
        assert_eq!(next.senator, first.senator);
        assert_eq!(next.thread.unwrap().committee.as_str(), "alpha");
        input(&mut overlay, b"\x0enew\r");
        assert!(prompts.recv().await.unwrap().thread.is_none());
        input(&mut overlay, b"\x17");
        assert_eq!(pills(&overlay), ["[1] ✦ sec ✓", "[2] ↳ Planning"]);
        assert_eq!(overlay.current_mut().draft, "remember this");
        input(&mut overlay, b"\x1b[119;5u");
        input(&mut overlay, b"\x17");
        assert!(!overlay.expanded && !overlay.has_tasks());
    }

    #[test]
    fn panel_bounds_fit_tiny_and_wide_viewports() {
        let left = |r, c, side| panel((r, c), side, OverlayAnchor::Left);
        assert_eq!((left(1, 5, 0).cols, left(1, 5, 0).rows), (5, 0));
        assert_eq!((left(5, 20, 0).cols, left(5, 20, 0).rows), (20, 3));
        assert_eq!(
            left(15, 60, 30).col,
            30,
            "a narrow main pane still bounds the panel"
        );
        assert_eq!(left(20, 100, 0).cols, 72);
        assert_eq!(left(20, 100, 32).cols, 54);
        assert_eq!(left(20, 100, 32).col, 32);
        assert_eq!(left(120, u16::MAX, 0).cols, 96);
        assert_eq!(panel_height(0, 9), 3);
        assert_eq!(panel_height(1, 9), 4);
        assert_eq!(panel_height(50, left(40, 100, 0).rows), 24);
    }

    #[test]
    fn markdown_expands_the_panel_and_scrolls_through_the_reply() {
        let mut overlay = Secretary::default();
        overlay.open(None);
        overlay.current_mut().reply = Some(format!(
            "### A heading\n\n- **Strong** `inline`\n\n```rust\nlet value = 5;\n```\n\n{}",
            (0..40).map(|n| format!("line {n}\n\n")).collect::<String>()
        ));
        let widths = Widths::measured([1, 1, 1]);
        let size = (40, 100);
        let panel = panel(size, 32, OverlayAnchor::Left);
        let paint = |overlay: &Secretary| {
            let mut frame = Frame {
                size,
                ..Frame::default()
            };
            overlay.paint(&mut frame, panel, Locale::En, widths);
            frame
        };
        let last = paint(&overlay);
        assert_eq!(last.regions.len(), 24);
        assert_eq!(last.regions[0].0, (15, 32));
        assert!(
            last.regions
                .iter()
                .any(|(_, line)| line.contains("line 39"))
        );
        overlay.input(&mut b"\x1b[A".to_vec(), panel, Locale::En, widths);
        assert_eq!(overlay.current_mut().scroll, 1);
        overlay.input(&mut b"\x1b[5~".to_vec(), panel, Locale::En, widths);
        assert_eq!(overlay.current_mut().scroll, 22);
        overlay.input(&mut b"\x1b[5~".repeat(8), panel, Locale::En, widths);
        let first = paint(&overlay).changes(None, false);
        for rendered in ["\x1b[1;36mA heading", "\x1b[1mStrong", "inline", "value"] {
            assert!(first.contains(rendered), "{rendered:?}");
        }
        assert!(!first.contains("###") && !first.contains("**") && !first.contains("```"));
        overlay.input(&mut b"\x1b[6~".repeat(8), panel, Locale::En, widths);
        assert_eq!(overlay.current_mut().scroll, 0);
    }
}
