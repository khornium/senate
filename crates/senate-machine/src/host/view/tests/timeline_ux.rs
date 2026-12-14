use super::*;
use crate::approvals::Decision;
use crate::ipc::{AttentionTier, HostedPrompt, TimelineItem, TimelineKind};
use crate::status::{WORKING_VERB_PERIOD, working_verb};
use base64::{Engine as _, engine::general_purpose::STANDARD};

fn conversation() -> Viewer {
    let mut v = named_grid(&["studio-vellux"]);
    v.widths = Widths::measured([1, 1, 1]);
    v.tiles[0].session.committee = "vellux".into();
    let mut timeline = timeline_state(&v.tiles[0].timeline);
    timeline.status = TimelineStatus::Available;
    timeline.items = [
        TimelineKind::UserMessage {
            text: "审议\nsecond line".into(),
        },
        TimelineKind::AssistantMessage {
            text: "**bold** 中文".into(),
        },
    ]
    .into_iter()
    .enumerate()
    .map(|(i, kind)| TimelineItem {
        seq: i as u64 + 1,
        ts: None,
        truncated: false,
        kind,
    })
    .collect();
    drop(timeline);
    v
}

fn request() -> Approval {
    Approval::Request {
        id: "req".into(),
        summary: "cargo fmt --all".into(),
    }
}

fn lines(v: &Viewer) -> Vec<String> {
    shows(21, 80, &v.paint(21, 80))
        .screen()
        .rows(0, 80)
        .collect()
}

#[tokio::test]
async fn speaker_changes_invalidate_cached_blocks_without_a_stream_update() {
    let mut v = conversation();
    v.person = Some(person_handle("[senator::wendell]"));
    let first = lines(&v).join("\n");
    assert!(first.contains("◆ vellux::studio-vellux"));
    assert!(first.contains("▸ senator::wendell"));
    v.tiles[0].session.alias = "other::chair".into();
    v.person = Some(person_handle("sam"));
    let second = lines(&v).join("\n");
    assert!(second.contains("◆ other::chair"));
    assert!(second.contains("▸ senator::sam"));
    assert!(!second.contains("vellux::other") && !second.contains("wendell"));
    v.tiles[0].session.alias.clear();
    v.tiles[0].session.primary = "native".into();
    assert!(lines(&v).join("\n").contains("◆ vellux::native"));
}

#[tokio::test]
async fn timeline_and_header_share_a_clock_and_stop_together() {
    let mut v = conversation();
    timeline_state(&v.tiles[0].timeline).working = true;
    let now = Instant::now();
    for locale in [Locale::En, Locale::Zh] {
        v.locale = locale;
        for (elapsed, icon, step) in [
            (Duration::ZERO, "⠋", 0),
            (header::SPINNER_STEP, "⠙", 0),
            (WORKING_VERB_PERIOD, "⠧", 1),
        ] {
            let frame = v.compose_at(21, 80, now + elapsed);
            let expected = format!("{icon} {}", working_verb("studio-vellux", step, locale));
            assert!(frame.regions[0].1.contains(&expected));
            assert!(
                frame
                    .regions
                    .iter()
                    .any(|((row, _), s)| *row == 19
                        && s.contains(&format!("\x1b[0;36m  {expected}")))
            );
            assert!(frame.next_header_tick.is_some());
        }
        v.tiles[0].session.approval = Some(request());
        let blocked = v.compose_at(21, 80, now);
        assert!(blocked.next_header_tick.is_none());
        let screen = shows(21, 80, &blocked.changes(None, false));
        assert!(
            screen
                .screen()
                .rows(0, 80)
                .nth(16)
                .unwrap()
                .trim()
                .is_empty()
        );
        v.tiles[0].session.approval = None;
    }
    v.tiles[0].session.attention_tier = AttentionTier::NeedsYou;
    assert!(lines(&v)[19].trim().is_empty());
    v.tiles[0].session.attention_tier = AttentionTier::default();
    v.tiles[0].session.state = State::Stopped;
    v.sidebar.all = true;
    assert!(lines(&v)[19].trim().is_empty());
}

fn click_button(v: &mut Viewer, token: &str) -> Option<Left> {
    let row = &lines(v)[19];
    let before = row.split_once(token).unwrap().0;
    let col = v.widths.of(before) + 2;
    let press = format!("\x1b[<0;{col};20M");
    assert!(type_in(v, press.as_bytes()).is_none());
    type_in(v, format!("\x1b[<0;{col};20m").as_bytes())
}

#[tokio::test]
async fn startup_card_handles_direct_keys_and_clicks_and_respects_counts() {
    let mut v = named_grid(&["seat"]);
    v.widths = Widths::measured([1, 1, 1]);
    v.tiles[0].session.approval = Some(request());
    let rows = lines(&v);
    assert!(rows[1].contains("Waiting for messages"));
    assert!(rows[17].contains("✋ Waiting for permission"));
    assert!(rows[18].contains("cargo fmt --all"));
    assert!(
        rows[19].contains("[1] Allow once · [2] Allow for session · [d] Deny · [o] Open terminal")
    );
    assert!(rows[20].contains("1 allow · 2 session · d deny · o terminal"));
    for (key, decision) in [
        ("1", Decision::Allow),
        ("2", Decision::AllowForSession),
        ("d", Decision::Deny),
    ] {
        for result in [
            type_in(&mut v, key.as_bytes()),
            click_button(&mut v, &format!("[{key}]")),
        ] {
            assert!(
                matches!(result,Some(Left::Control(s,Action::Approve(d))) if d == decision && s.approval == Some(request()))
            );
        }
    }
    assert_eq!(
        attached(click_button(&mut v, "[o]")).as_deref(),
        Some("seat")
    );
    assert!(v.clipboard.take_osc().is_none());
    assert!(type_in(&mut v, b"31").is_none());
    assert_eq!(v.count, Some(31));
    type_in(&mut v, b"a");
    assert!(matches!(v.prompt, Some(Prompt::Approve(_))));
    assert!(matches!(
        type_in(&mut v, b"d"),
        Some(Left::Control(_, Action::Approve(Decision::Deny)))
    ));
    v.mode = Mode::One;
    assert!(lines(&v)[19].contains("senate session approve seat"));
    assert!(type_in(&mut v, b"12do").is_none());
}

#[tokio::test]
async fn screen_only_actions_are_terminal_only_even_with_a_notice_id() {
    let mut v = conversation();
    v.tiles[0].session.approval = Some(Approval::Hosted(HostedPrompt {
        notice_id: Some(senate_core::EventId::new()),
        tool: None,
        screen: true,
        since: chrono::Utc::now() - chrono::Duration::minutes(3),
    }));
    let rows = lines(&v);
    assert!(rows[0].contains("needs attention"));
    assert!(rows[17].contains("Waiting for input in terminal · 3m"));
    assert!(rows[18].contains("Prompt waiting in terminal"));
    assert!(rows[19].contains("[o] Open terminal to answer") && !rows[19].contains("[1]"));
    assert!(rows[20].contains("o terminal") && !rows[20].contains("1 allow"));
    assert!(v.needs_you().is_empty());
    assert!(type_in(&mut v, b"a").is_none() && v.prompt.is_none());
    assert!(v.notice.as_deref().unwrap().contains("Press o"));
    assert!(type_in(&mut v, b"12d").is_none());
    assert!(matches!(
        click_button(&mut v, "[o]"),
        Some(Left::Attach(..))
    ));
    v.mode = Mode::One;
    assert!(lines(&v)[19].contains("senate attach studio-vellux"));
}

fn copied(v: &mut Viewer, expected: &str) {
    let osc = format!("\x1b]52;c;{}\x1b\\", STANDARD.encode(expected));
    assert_eq!(v.clipboard.take_osc().as_deref(), Some(osc.as_str()));
}

#[tokio::test]
async fn drag_copies_rendered_rows_and_y_copies_raw_reply() {
    let mut v = conversation();
    let rows = lines(&v);
    let row = rows.iter().position(|s| s.contains("审议")).unwrap() + 1;
    let drag = format!("\x1b[<0;1;{row}M\x1b[<32;22;{}M", row + 1);
    type_in(&mut v, drag.as_bytes());
    assert!(v.clipboard.take_osc().is_none());
    let highlighted = v.paint(21, 80);
    assert!(highlighted.contains("\x1b[7m"));
    assert!(
        shows(21, 80, &highlighted)
            .screen()
            .cell(row as u16 - 1, 4)
            .unwrap()
            .inverse()
    );
    type_in(&mut v, format!("\x1b[<0;22;{}m", row + 1).as_bytes());
    copied(&mut v, "审议\nsecond line");
    assert!(lines(&v)[20].contains("Copied selection"));
    type_in(&mut v, b"y");
    copied(&mut v, "审议\nsecond line");
    let row = rows.iter().position(|s| s.contains("bold")).unwrap() + 1;
    let drag = format!("\x1b[<0;1;{row}M\x1b[<32;20;{row}M\x1b[<0;20;{row}m");
    type_in(&mut v, drag.as_bytes());
    copied(&mut v, "bold 中文");
    type_in(&mut v, b"\x1b");
    assert!(!v.paint(21, 80).contains("\x1b[7m"));
    type_in(&mut v, b"y");
    copied(&mut v, "**bold** 中文");
    assert!(lines(&v)[20].contains("Copied last reply"));
    timeline_state(&v.tiles[0].timeline).items.clear();
    type_in(&mut v, b"y");
    assert!(v.clipboard.take_osc().is_none());
    assert!(lines(&v)[20].contains("Nothing to copy"));
}

#[tokio::test]
async fn drag_stays_inside_terminal_tile_and_click_focuses_without_copy() {
    let mut v = full_grid();
    v.render_mode = RenderMode::Terminal;
    v.tiles = vec![
        tile("one", "甲乙 中文", false),
        tile("two", "neighbor", false),
    ];
    v.widths = Widths::measured([1, 1, 1]);
    type_in(&mut v, b"\x1b[<0;2;2M\x1b[<32;66;2M\x1b[<0;66;2m");
    copied(&mut v, "甲乙 中文");
    assert_eq!(v.focus, 0);
    type_in(&mut v, b"\x1b[<0;60;2M");
    assert_eq!(v.focus, 0);
    type_in(&mut v, b"\x1b[<0;60;2m");
    assert_eq!(v.focus, 1);
    assert!(!v.sidebar.focused && v.selection.is_none());
    assert!(v.clipboard.take_osc().is_none());
}

#[tokio::test]
async fn dragging_on_actions_or_replacing_the_request_cannot_decide_it() {
    let mut v = conversation();
    v.tiles[0].session.approval = Some(request());
    v.displayed = Some(v.compose(21, 80));
    let press = b"\x1b[<0;6;20M";
    let release = b"\x1b[<0;6;20m";
    type_in(&mut v, press);
    type_in(&mut v, b"\x1b[<32;8;20M");
    assert!(type_in(&mut v, release).is_none());
    type_in(&mut v, press);
    v.tiles[0].session.approval = Some(Approval::Request {
        id: "replacement".into(),
        summary: "cargo check".into(),
    });
    v.displayed = Some(v.compose(21, 80));
    assert!(type_in(&mut v, release).is_none());
    v.sidebar.visible = Some(true);
    v.sidebar.header = false;
    v.sidebar.focused = true;
    assert!(type_in(&mut v, b"1").is_none());
    assert_eq!(v.count, Some(1));
    v.count = None;
    v.sidebar.focused = false;
    v.render_mode = RenderMode::Terminal;
    assert!(type_in(&mut v, b"2").is_none());
    assert_eq!(v.count, Some(2));
}

#[tokio::test]
async fn sidebar_and_secretary_capture_selection_in_their_own_bounds() {
    let mut v = conversation();
    v.sidebar.visible = Some(true);
    v.sidebar.header = false;
    v.sidebar.focused = false;
    type_in(&mut v, b"\x1b[<0;1;1M\x1b[<32;74;1M\x1b[<0;74;1m");
    let first = lines(&v)[0].chars().take(31).collect::<String>();
    copied(&mut v, first.trim_end());
    assert!(!v.sidebar.focused);
    type_in(&mut v, b"\x1b[<0;4;4M\x1b[<0;4;4m");
    assert!(v.gov.inbox && v.sidebar.focused);
    assert!(v.clipboard.take_osc().is_none());
    type_in(&mut v, b"\x0bexample");
    let frame = v.compose(21, 80);
    let panel = frame.modal.unwrap();
    v.displayed = Some(frame);
    let row = panel.row + 1;
    let drag = format!(
        "\x1b[<0;{col};{row}M\x1b[<32;80;{row}M\x1b[<0;80;{row}m",
        col = panel.col + 1
    );
    type_in(&mut v, drag.as_bytes());
    let parsed = shows(21, 80, &v.paint(21, 80));
    let title = parsed
        .screen()
        .rows(panel.col, panel.cols)
        .nth(panel.row as usize)
        .unwrap();
    assert!(!title.is_empty() && v.secretary.expanded);
    copied(&mut v, title.trim_end());
    type_in(&mut v, b"\x1b");
    assert!(v.secretary.expanded && v.selection.is_none());
}

#[test]
fn sgr_mouse_reports_ignore_modifiers_and_distinguish_wheels() {
    assert_eq!(scroll::MOUSE_ON, b"\x1b[?1002;1006h");
    assert_eq!(scroll::MOUSE_OFF, b"\x1b[?1002;1006l");
    assert!(matches!(
        scroll::mouse(b"\x1b[<28;3;5M"),
        Mouse::Button {
            event: scroll::Button::Press,
            row: 4,
            col: 2,
            ..
        }
    ));
    assert!(matches!(
        scroll::mouse(b"\x1b[<60;3;5M"),
        Mouse::Button {
            event: scroll::Button::Drag,
            ..
        }
    ));
    assert!(matches!(
        scroll::mouse(b"\x1b[<28;3;5m"),
        Mouse::Button {
            event: scroll::Button::Release,
            ..
        }
    ));
    assert!(matches!(scroll::mouse(b"\x1b[<0;3;5"), Mouse::Incomplete));
    let mut wheels = b"\x1b[<68;1;1M\x1b[<65;1;1M\x1b[<66;1;1M".to_vec();
    assert_eq!(keys(&mut wheels), [Key::Scroll(3), Key::Scroll(-3)]);
}
