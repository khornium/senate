//! Shared room transcript and the seat information used in the sidebar.

use std::cell::RefCell;

use senate_core::conference::{ConferenceState, InvitedSeat, Stance};
use senate_core::{Address, ConferenceDetail, ConferenceId, ConferenceSummary, SeatStatus};
use senate_markdown::{Color, Terminal};

use super::{
    Frame, Locale, Rect, Session, Widths, erase, fit_with, paint_note, timeline::clip_ansi,
};

#[derive(Default)]
pub(super) struct Conferences {
    pub summaries: Vec<ConferenceSummary>,
    pub room: Option<Room>,
}

impl Conferences {
    pub fn visible(&self, all: bool) -> impl Iterator<Item = (usize, &ConferenceSummary)> {
        self.summaries
            .iter()
            .enumerate()
            .filter(move |(_, summary)| all || summary.state != ConferenceState::Adjourned)
    }

    pub fn selected(&self) -> Option<&ConferenceSummary> {
        let room = self.room.as_ref()?;
        self.summaries.iter().find(|summary| summary.id == room.id)
    }

    pub fn ephemeral(&self, session: &Session) -> bool {
        self.summaries.iter().any(|summary| {
            summary.seats.iter().any(|seat| {
                matches!(
                    seat.status,
                    SeatStatus::Seated {
                        ephemeral: true,
                        ..
                    }
                ) && matches_delegate(seat, session)
            })
        })
    }
}

pub(super) fn matches_delegate(seat: &InvitedSeat, session: &Session) -> bool {
    matches!(
        &seat.status,
        SeatStatus::Seated {
            participant: Address::Senator(name),
            delegated_by,
            ephemeral,
        } if (delegated_by.is_some() || *ephemeral) && name.as_str() == session.primary
    )
}

pub(super) fn is_delegate(seat: &InvitedSeat) -> bool {
    matches!(
        seat.status,
        SeatStatus::Seated {
            delegated_by: Some(_),
            ..
        } | SeatStatus::Seated {
            ephemeral: true,
            ..
        }
    )
}

pub(super) fn seat_name(seat: &InvitedSeat) -> String {
    seat.committee
        .as_ref()
        .or_else(|| seat.target.committee())
        .map_or_else(|| seat.target.to_string(), ToString::to_string)
}

pub(super) fn stance(summary: &ConferenceSummary, seat: &InvitedSeat) -> &'static str {
    let row = summary
        .signoffs
        .iter()
        .find(|row| row.target == seat.target);
    let current = row
        .and_then(|row| row.current.as_ref())
        .or_else(|| seat.signoffs.last());
    match current.map(|signoff| signoff.stance) {
        Some(Stance::Approve) => "✓",
        Some(Stance::Concern) => "!",
        Some(Stance::Abstain) => "–",
        None if row.is_some_and(|row| row.overdue) => "!",
        None => "◌",
    }
}

pub(super) struct Room {
    pub id: ConferenceId,
    detail: Option<ConferenceDetail>,
    transcript: RefCell<Transcript>,
}

#[derive(Default)]
struct Transcript {
    cache: Option<(u16, Vec<String>)>,
    offset: usize,
    max_offset: usize,
}

impl Room {
    pub fn new(id: ConferenceId) -> Self {
        Self {
            id,
            detail: None,
            transcript: RefCell::default(),
        }
    }

    pub fn update(&mut self, detail: ConferenceDetail) {
        if self.id == detail.summary.id && self.detail.as_ref() != Some(&detail) {
            self.detail = Some(detail);
            self.transcript.get_mut().cache = None;
        }
    }

    pub fn scroll(&self, delta: isize) -> bool {
        let mut transcript = self.transcript.borrow_mut();
        let before = transcript.offset;
        transcript.offset = before
            .saturating_add_signed(delta)
            .min(transcript.max_offset);
        before != transcript.offset
    }

    pub fn paint(
        &self,
        summary: &ConferenceSummary,
        frame: &mut Frame,
        area: Rect,
        locale: Locale,
        widths: Widths,
    ) {
        let width = usize::from(area.cols);
        if width == 0 {
            return;
        }
        let state = match summary.state {
            ConferenceState::Convening => "convening",
            ConferenceState::InSession => "in_session",
            ConferenceState::Adjourned => "adjourned",
        };
        let seats = summary
            .seats
            .iter()
            .map(|seat| format!("{} {}", stance(summary, seat), seat_name(seat)))
            .collect::<Vec<_>>()
            .join(" · ");

        let mut transcript = self.transcript.borrow_mut();
        if transcript
            .cache
            .as_ref()
            .is_none_or(|(cols, _)| *cols != area.cols)
        {
            transcript.cache = Some((area.cols, self.lines(width, widths, locale)));
        }
        let body_rows = usize::from(area.rows.saturating_sub(2));
        let len = transcript
            .cache
            .as_ref()
            .map_or(0, |(_, lines)| lines.len());
        transcript.max_offset = len.saturating_sub(body_rows);
        transcript.offset = transcript.offset.min(transcript.max_offset);
        let end = len - transcript.offset;
        let start = end.saturating_sub(body_rows);
        let lines = &transcript.cache.as_ref().expect("rendered above").1[start..end];
        for row in 0..area.rows {
            if lines.is_empty() && row == 2 {
                let note = if self.detail.is_some() {
                    locale.pick("等待消息…", "Waiting for messages…")
                } else {
                    locale.pick("正在读取会议…", "Reading conference…")
                };
                paint_note(
                    frame,
                    Rect {
                        row: area.row + row,
                        rows: area.rows - row,
                        ..area
                    },
                    note,
                );
                break;
            }
            let out = frame.region(area.row + row, area.col);
            out.push_str("\x1b[0m");
            erase(out, area.cols);
            match row {
                0 => {
                    out.push_str("\x1b[1m");
                    out.push_str(&right_aligned(&summary.topic, state, width, widths));
                }
                1 => {
                    out.push_str("\x1b[2m");
                    out.push_str(&fit_with(&seats, width, widths));
                }
                _ => {
                    if let Some(line) = lines.get(usize::from(row - 2)) {
                        out.push_str(line);
                    }
                }
            }
            out.push_str("\x1b[0m");
        }
    }

    fn lines(&self, width: usize, widths: Widths, locale: Locale) -> Vec<String> {
        let Some(detail) = &self.detail else {
            return Vec::new();
        };
        let mut lines = Vec::new();
        for event in &detail.events {
            if !lines.is_empty() {
                lines.push(format!(
                    "\x1b[2m{}\x1b[0m",
                    "─".repeat(width / widths.of("─").max(1))
                ));
            }
            let author = crate::format::author(event, locale);
            let time = event
                .ts
                .with_timezone(&chrono::Local)
                .format("%H:%M")
                .to_string();
            lines.push(format!(
                "\x1b[1m{}\x1b[0m",
                right_aligned(&author, &time, width, widths)
            ));
            append_markdown(&mut lines, &event.body, width, widths);
        }
        if detail.summary.state == ConferenceState::Adjourned
            && let Some(report) = &detail.summary.report
        {
            lines.push(String::new());
            let title = locale.pick("决策记录 / 报告", "Decision Record / Report");
            let heading = detail.summary.decision_record.as_ref().map_or_else(
                || title.to_owned(),
                |record| format!("{title} · {} #{}", record.committee, record.record_seq),
            );
            lines.push(format!(
                "\x1b[1m{}\x1b[0m",
                fit_with(&heading, width, widths)
            ));
            append_markdown(&mut lines, &report.summary, width, widths);
            for decision in &report.decisions {
                append_markdown(&mut lines, &format!("- {decision}"), width, widths);
            }
            for item in &report.action_items {
                let owner = item
                    .owner
                    .as_ref()
                    .map(ToString::to_string)
                    .or_else(|| item.committee.as_ref().map(ToString::to_string));
                let action = locale.pick("行动项", "Action");
                let description = owner.map_or_else(
                    || format!("**{action}** · {}", item.description),
                    |owner| format!("**{action}** · {owner} · {}", item.description),
                );
                append_markdown(&mut lines, &description, width, widths);
            }
        }
        lines
    }
}

fn append_markdown(lines: &mut Vec<String>, text: &str, width: usize, widths: Widths) {
    let text: String = text
        .chars()
        .filter(|&ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect();
    let rendered = crate::format::markdown_for(Terminal::new(width, Color::None), &text);
    lines.extend(rendered.lines().map(|line| clip_ansi(line, width, widths)));
}

fn right_aligned(left: &str, right: &str, width: usize, widths: Widths) -> String {
    let right_width = widths.of(right);
    if right_width + 1 >= width {
        return fit_with(left, width, widths);
    }
    format!(
        "{} {right}",
        fit_with(left, width - right_width - 1, widths)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::view::{Mode, RenderMode, State, Viewer};
    use senate_core::conference::Signoff;
    use senate_core::{ConferenceList, ConferenceReport, Event, EventId, FloorState, Kind};
    use std::num::NonZeroU16;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    fn summary(topic: &str, state: ConferenceState) -> ConferenceSummary {
        let now = chrono::Utc::now();
        let seats: Vec<_> = [
            ("senate", Some(Stance::Approve)),
            ("commons", None),
            ("ops", Some(Stance::Concern)),
        ]
        .into_iter()
        .map(|(committee, stance)| {
            let participant = format!("senator::{committee}-delegate")
                .parse::<Address>()
                .unwrap();
            InvitedSeat {
                target: format!("{committee}::chair").parse().unwrap(),
                committee: Some(committee.parse().unwrap()),
                status: SeatStatus::Seated {
                    participant: participant.clone(),
                    delegated_by: Some(Address::Chair),
                    ephemeral: true,
                },
                signoffs: stance
                    .into_iter()
                    .map(|stance| Signoff {
                        stance,
                        by: participant.clone(),
                        updated_at: now,
                        note: None,
                    })
                    .collect(),
            }
        })
        .collect();
        serde_json::from_value(serde_json::json!({
            "id": ConferenceId::fresh(), "topic": topic, "state": state, "seats": seats,
            "convener": Address::Speaker, "floor": FloorState::default(), "origin": "senate",
            "created_at": now, "adjourned_at": (state == ConferenceState::Adjourned).then_some(now),
        }))
        .unwrap()
    }

    fn event(summary: &ConferenceSummary, seq: u64, from: Address, body: String) -> Event {
        Event {
            seq: senate_core::Seq(seq),
            committee: summary.id.as_committee_id(),
            id: EventId::new(),
            ts: summary.created_at,
            kind: Kind::Note,
            from,
            to: Vec::new(),
            thread: None,
            on_behalf_of: None,
            source: None,
            body,
            refs: None,
            mirror: None,
            meta: Default::default(),
        }
    }

    fn input(viewer: &mut Viewer, bytes: &[u8], rows: u16, cols: u16) {
        assert!(viewer.input(&mut bytes.to_vec(), rows, cols).1.is_none());
    }

    fn session(name: &str, committee: &str, state: State) -> Session {
        Session {
            key: name.into(),
            primary: name.into(),
            title: name.into(),
            alias: format!("{committee}::{name}"),
            committee: committee.into(),
            state,
            ..Session::default()
        }
    }

    #[tokio::test]
    async fn sidebar_seats_use_live_color_inverse_selection_and_archive_filter() {
        let mut viewer = Viewer::new(Mode::Grid, None);
        viewer.list(vec![
            session("lead", "senate", State::Running),
            session("senate-delegate", "senate", State::Working),
            session("commons-delegate", "commons", State::Idle),
            session("ops-delegate", "ops", State::Stopped),
        ]);
        let ended = summary("Previous review", ConferenceState::Adjourned);
        let active = summary("Orca audit", ConferenceState::InSession);
        let id = active.id.clone();
        viewer.update_conferences(
            Some(ConferenceList {
                conferences: vec![ended, active],
            }),
            None,
        );
        let painted = viewer.paint(18, 120);
        assert!(painted.find("CONFERENCES").unwrap() < painted.find("COMMITTEES").unwrap());
        let mut parsed = vt100::Parser::new(
            NonZeroU16::new(18).unwrap(),
            NonZeroU16::new(120).unwrap(),
            0,
        );
        parsed.process(painted.as_bytes());
        let rows = parsed.screen().rows(0, 31).collect::<Vec<_>>();
        assert!(rows[5].contains("▾ Orca audit"));
        assert!(rows[5].trim_end().ends_with("3/3"));
        for (row, (name, stance)) in
            rows[6..9]
                .iter()
                .zip([("senate", "✓"), ("commons", "◌"), ("ops", "!")])
        {
            assert!(
                row.trim_start().starts_with(&format!("↳ {name}")),
                "{row:?}"
            );
            assert!(row.trim_end().ends_with(stance), "{row:?}");
            assert!(!row.contains('●'));
        }
        assert!(!rows.join("\n").contains("-delegate"));
        assert!(!rows[10..].join("\n").contains("commons"));
        assert!(!rows[10..].join("\n").contains("ops"));
        assert!(!painted.contains("Previous review"));
        assert!(painted.contains("\x1b[0;32m↳"));

        input(&mut viewer, b"\x1b[<0;3;6M\x1b[<0;3;6m", 18, 120);
        assert_eq!(viewer.conferences.selected().unwrap().id, id);
        viewer.render_mode = RenderMode::Terminal;
        input(&mut viewer, b"j", 18, 120);
        assert_eq!(
            viewer.tiles[viewer.focus].session.primary,
            "senate-delegate"
        );
        assert_eq!(viewer.render_mode, RenderMode::Chat);
        parsed.process(viewer.paint(18, 120).as_bytes());
        for col in 0..31 {
            assert!(
                parsed.screen().cell(6, col).unwrap().inverse(),
                "column {col}"
            );
        }
        input(&mut viewer, b"\x1b[<0;5;8M\x1b[<0;5;8m", 18, 120);
        assert_eq!(
            viewer.tiles[viewer.focus].session.primary,
            "commons-delegate"
        );
        input(&mut viewer, b"A", 18, 120);
        assert!(viewer.paint(18, 120).contains("Previous review"));
        input(&mut viewer, b"A", 18, 120);
        viewer.locale = Locale::Zh;
        let painted = viewer.paint(18, 120);
        assert!(painted.contains("联席会议"));
        assert!(!painted.contains("Previous review"));
    }

    #[test]
    fn footer_shows_room_shortcuts_only_with_room_focus_and_post_only_when_live() {
        use crate::host::view::tests::shows;

        let mut viewer = Viewer::new(Mode::Grid, None);
        viewer.widths = Widths::measured([1, 1, 1]);
        let live = summary("Planning", ConferenceState::InSession);
        viewer.conferences.room = Some(Room::new(live.id.clone()));
        viewer.conferences.summaries = vec![live];
        let footer = |viewer: &Viewer| {
            shows(24, 120, &viewer.paint(24, 120))
                .screen()
                .rows(0, 120)
                .last()
                .unwrap()
        };
        for locale in [Locale::En, Locale::Zh] {
            viewer.locale = locale;
            viewer.conferences.summaries[0].state = ConferenceState::InSession;
            viewer.sidebar.focused = true;
            let scroll = locale.pick("↑↓ 滚动", "↑↓ scroll");
            let post = locale.pick("i 发言", "i post");
            assert!(!footer(&viewer).contains(scroll));
            input(&mut viewer, b"\t", 24, 120);
            let row = footer(&viewer);
            assert!(row.contains(scroll) && row.contains(post), "{row:?}");
            viewer.conferences.summaries[0].state = ConferenceState::Adjourned;
            let row = footer(&viewer);
            assert!(row.contains(scroll) && !row.contains(post), "{row:?}");
        }
    }

    #[test]
    fn room_scrolls_through_participants_and_finishes_on_the_adjourned_report() {
        let mut summary = summary("Orca audit", ConferenceState::Adjourned);
        summary.report = Some(ConferenceReport {
            summary: "**Accepted with follow-up**".into(),
            decisions: vec!["Keep the gateway small".into()],
            action_items: vec![],
        });
        let events = (1..=12)
            .map(|seq| {
                event(
                    &summary,
                    seq,
                    if seq % 2 == 0 {
                        Address::Speaker
                    } else {
                        "senator::senate-delegate".parse().unwrap()
                    },
                    format!("**Message {seq:02}**"),
                )
            })
            .collect();
        let mut viewer = Viewer::new(Mode::Grid, None);
        viewer.sidebar.all = true;
        viewer.update_conferences(
            Some(ConferenceList {
                conferences: vec![summary.clone()],
            }),
            Some(ConferenceDetail {
                summary: summary.clone(),
                events,
            }),
        );
        let live = viewer.paint(10, 80);
        assert!(live.contains("Orca audit") && live.contains("adjourned"));
        assert!(live.contains("✓ senate · ◌ commons · ! ops"));
        assert!(
            live.contains("Decision Record / Report") && live.contains("Accepted with follow-up")
        );
        assert!(live.contains("Keep the gateway small") && !live.contains("Message 01"));
        assert!(!live.contains("48;2;"));

        input(&mut viewer, b"\x1b[5~", 10, 80);
        let up_page = viewer.paint(10, 80);
        assert!(up_page.contains("Message 10") && !up_page.contains("Accepted with follow-up"));
        input(&mut viewer, b"k", 10, 80);
        let up_line = viewer.paint(10, 80);
        assert!(up_line.contains("Message 09") && !up_line.contains("Message 12"));
        input(&mut viewer, b"\x1b[<65;3;3M", 10, 80);
        assert_eq!(up_page, viewer.paint(10, 80));
        input(&mut viewer, b"\x1b[6~", 10, 80);
        assert_eq!(live, viewer.paint(10, 80));
        input(&mut viewer, b"\x1b[A", 10, 80);
        let scrolled = viewer.paint(10, 80);
        assert!(scrolled.contains("Message 12"));
        let time = summary
            .created_at
            .with_timezone(&chrono::Local)
            .format("%H:%M")
            .to_string();
        let mut parsed = vt100::Parser::new(
            NonZeroU16::new(10).unwrap(),
            NonZeroU16::new(80).unwrap(),
            0,
        );
        parsed.process(scrolled.as_bytes());
        assert!(parsed.screen().rows(75, 5).any(|row| row == time));
        input(&mut viewer, b"i", 10, 80);
        assert!(!viewer.secretary.expanded);
        input(&mut viewer, b"A", 10, 80);
        assert!(viewer.conferences.selected().is_none());
    }

    struct ConferencePost(mpsc::UnboundedSender<(ConferenceId, String)>);

    impl super::super::SecretaryBridge for ConferencePost {
        fn ask(
            &self,
            _: super::super::SecretaryPrompt,
            _: mpsc::UnboundedSender<super::super::SecretaryUpdate>,
        ) -> super::super::SecretaryCall<'_> {
            panic!("the overlay must post directly to a conference")
        }

        fn open_session(&self) -> super::super::SecretaryCall<'_> {
            panic!("posting must keep the viewer open")
        }

        fn post_conference(
            &self,
            id: ConferenceId,
            body: String,
        ) -> super::super::SecretaryCall<'_> {
            Box::pin(async move { Ok(self.0.send((id, body))?) })
        }
    }

    #[tokio::test]
    async fn both_interjection_keys_open_the_three_line_overlay_and_post_to_the_room() {
        let mut viewer = Viewer::new(Mode::Grid, None);
        let summary = summary("Orca audit", ConferenceState::InSession);
        let id = summary.id.clone();
        let (send, mut posts) = mpsc::unbounded_channel();
        viewer.secretary.bridge = Some(Arc::new(ConferencePost(send)));
        viewer.update_conferences(
            Some(ConferenceList {
                conferences: vec![summary],
            }),
            None,
        );
        for key in [b"i", b"\r"] {
            input(&mut viewer, key, 18, 120);
            let frame = viewer.compose(18, 120);
            assert!(viewer.secretary.expanded);
            let cursor = frame.cursor.unwrap();
            assert_eq!(cursor.0, 15);
            let painted = viewer.paint(18, 120);
            assert!(painted.contains("↳ Orca audit"));
            assert!(!painted.contains("48;2;"));
            input(&mut viewer, b"Please clarify\r", 18, 120);
            viewer.secretary.receive(Locale::En).await;
            assert_eq!(
                posts.try_recv().unwrap(),
                (id.clone(), "Please clarify".into())
            );
            assert!(!viewer.secretary.expanded);
        }
        input(&mut viewer, b"\x0b", 18, 120);
        assert!(viewer.secretary.expanded);
        let frame = viewer.compose(18, 120);
        assert!(
            !frame.regions[frame.overlay.unwrap()]
                .1
                .contains("↳ Orca audit")
        );
        assert!(frame.regions.last().unwrap().1.contains("[1] ↳ Orca audit"));

        input(&mut viewer, b"\x1b", 18, 120);
        drop(posts);
        input(&mut viewer, b"iRetry this post\r", 18, 120);
        viewer.secretary.receive(Locale::En).await;
        assert!(viewer.secretary.expanded);
        let failed = viewer.paint(18, 120);
        assert!(failed.contains("Retry this post"));
        assert!(failed.contains("channel closed"));
    }
}
