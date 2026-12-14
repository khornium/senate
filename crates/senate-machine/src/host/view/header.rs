use std::time::{Duration, Instant};

use senate_core::Locale;

use super::{Frame, State, Tile, Widths, erase, fit_with, truncate_ellipsis};
use crate::ipc::AttentionTier;
use crate::status::{WORKING_VERB_PERIOD, working_verb};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
pub(super) const SPINNER_STEP: Duration = Duration::from_millis(80);

const DIM: &str = "\x1b[0;2m";
const AMBER: &str = "\x1b[0;33m";
const GREEN: &str = "\x1b[0;32m";

struct Badge {
    icon: &'static str,
    label: &'static str,
    style: &'static str,
}

pub(super) type Spinner = (&'static str, &'static str);

fn working_spinner(
    tile: &Tile,
    timeline_working: bool,
    locale: Locale,
    now: Instant,
    next_tick: &mut Option<Instant>,
) -> Option<Spinner> {
    let session = &tile.session;
    if session.state.dim()
        || session.approval.is_some()
        || session.attention_tier == AttentionTier::NeedsYou
        || !(session.state == State::Working || timeline_working)
    {
        tile.working_since.set(None);
        return None;
    }
    let since = tile.working_since.get().unwrap_or(now);
    tile.working_since.set(Some(since));
    let elapsed = now.saturating_duration_since(since);
    let step = SPINNER_STEP.as_millis();
    let frame = (elapsed.as_millis() / step) % SPINNER.len() as u128;
    let delay = step - elapsed.as_millis() % step;
    let deadline = now + Duration::from_millis(delay as u64);
    *next_tick = Some(next_tick.map_or(deadline, |prev| prev.min(deadline)));

    let step = elapsed.as_secs() / WORKING_VERB_PERIOD.as_secs();
    Some((
        SPINNER[frame as usize],
        working_verb(&session.key, step, locale),
    ))
}

impl Badge {
    fn for_tile(tile: &Tile, spinner: Option<Spinner>, locale: Locale) -> Self {
        let session = &tile.session;
        let state = session.state;
        let (icon, label, style) = if state.dim() {
            ("⏸", state.label(locale), DIM)
        } else if session
            .approval
            .as_ref()
            .is_some_and(|a| !a.is_screen_only())
        {
            ("✋", locale.pick("待批准", "approval"), AMBER)
        } else if session.approval.is_some() || session.attention_tier == AttentionTier::NeedsYou {
            ("✋", locale.pick("待处理", "needs attention"), AMBER)
        } else if let Some((icon, label)) = spinner {
            (icon, label, "\x1b[0;36m")
        } else if session.attention_tier == AttentionTier::DoneUnread {
            // A finished turn nobody has looked at, whether a stop hook or
            // the program itself (`OSC 7501 ; done`) said so.
            ("✓", locale.pick("已完成", "done"), GREEN)
        } else if state == State::Idle {
            ("○", state.label(locale), DIM)
        } else {
            ("●", state.label(locale), DIM)
        };
        Self { icon, label, style }
    }
}

/// Where a tile's header row stands and what it reflects.
pub(super) struct HeaderLine {
    pub(super) position: (u16, u16),
    pub(super) cols: u16,
    pub(super) focused: bool,
    pub(super) dim: bool,
    pub(super) timeline_working: bool,
    pub(super) scrolled: usize,
}

pub(super) fn paint(
    frame: &mut Frame,
    tile: &Tile,
    line: HeaderLine,
    locale: Locale,
    widths: Widths,
    now: Instant,
) -> Option<Spinner> {
    let HeaderLine {
        position,
        cols,
        focused,
        dim,
        timeline_working,
        scrolled,
    } = line;
    let spinner = working_spinner(
        tile,
        timeline_working,
        locale,
        now,
        &mut frame.next_header_tick,
    );
    let badge = Badge::for_tile(tile, spinner, locale);
    let mut status = format!("{} {}", badge.icon, badge.label);
    let total = usize::from(cols);
    if widths.of(&status) > total {
        // Keep the status glyph even when there's no room for its label.
        status = if widths.of(badge.icon) <= total {
            badge.icon
        } else if badge.style == AMBER {
            "!"
        } else {
            "."
        }
        .to_owned();
    }
    let mut left = total - widths.of(&status);
    let scroll = if scrolled > 0 {
        format!("↑{scrolled} ")
    } else {
        String::new()
    };
    let scroll = if widths.of(&scroll) < left {
        &scroll
    } else {
        ""
    };
    left -= widths.of(scroll);
    let identity_cols = left.saturating_sub(1);

    let out = frame.region(position.0, position.1);
    out.push_str("\x1b[0m");
    erase(out, cols);
    out.push_str(if focused { "\x1b[1;36m" } else { DIM });
    let mark = if focused { "▶ " } else { "  " };
    let mark_cols = widths.of(mark).min(identity_cols);
    out.push_str(&fit_with(mark, mark_cols, widths));
    let mut remaining = identity_cols - mark_cols;
    let mut title = tile.session.title.as_str();
    if tile.session.chair
        && let Some(identity) = title.strip_prefix("♛ ")
        && widths.of("♛ ") <= remaining
    {
        out.push_str("\x1b[0;38;2;245;158;11m♛ ");
        remaining -= widths.of("♛ ");
        title = identity;
    }
    let (name, metadata) = title
        .find(" · ")
        .map_or((title, ""), |at| title.split_at(at));
    let name = truncate_ellipsis(name, remaining, widths);
    remaining -= widths.of(&name);
    out.push_str(match (focused, dim) {
        (true, _) => "\x1b[0;1m",
        (false, true) => DIM,
        _ => "\x1b[0m",
    });
    out.push_str(&name);
    out.push_str(DIM);
    out.push_str(&fit_with(
        &truncate_ellipsis(metadata, remaining, widths),
        remaining,
        widths,
    ));
    if left > 0 {
        out.push(' ');
    }
    out.push_str(scroll);
    out.push_str(badge.style);
    out.push_str(&status);
    out.push_str("\x1b[0m");
    spinner
}

/// The title row of a pane that is no session's: the Brief (`senate ·
/// Brief`) or the Inbox. Marked and bold like a focused tile's header, and
/// `right` dim at the right edge.
pub(super) fn paint_pane(
    frame: &mut Frame,
    position: (u16, u16),
    cols: u16,
    title: &str,
    right: &str,
    focused: bool,
    widths: Widths,
) {
    let total = usize::from(cols);
    let right_cols = widths.of(right);
    let right = if right_cols + 4 < total { right } else { "" };
    let left_cols = total - if right.is_empty() { 0 } else { right_cols + 1 };
    let out = frame.region(position.0, position.1);
    out.push_str("\x1b[0m");
    erase(out, cols);
    out.push_str(if focused { "\x1b[1;36m" } else { DIM });
    let mark = if focused { "▶ " } else { "  " };
    let mark_cols = widths.of(mark).min(left_cols);
    out.push_str(&fit_with(mark, mark_cols, widths));
    out.push_str(if focused { "\x1b[0;1m" } else { "\x1b[0m" });
    out.push_str(&fit_with(
        &truncate_ellipsis(title, left_cols - mark_cols, widths),
        left_cols - mark_cols,
        widths,
    ));
    if !right.is_empty() {
        out.push_str(DIM);
        out.push(' ');
        out.push_str(right);
    }
    out.push_str("\x1b[0m");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::view::tests::{shows, tile};
    use crate::host::view::{Approval, Mode, RenderMode, Viewer, timeline_state};
    use crate::status::{EN_WORKING_VERBS, ZH_WORKING_VERBS};

    #[tokio::test]
    async fn status_is_at_the_right_edge_in_single_pane_and_grid() {
        for mode in [Mode::One, Mode::Grid] {
            let mut viewer = Viewer::new(mode, None);
            viewer.sidebar.visible = Some(false);
            viewer.sidebar.all = true;
            viewer.widths = Widths::measured([1, 1, 1]);
            let mut lead = tile("senate::main", "body", false);
            lead.session.title = "♛ senate::main · agy · default".into();
            lead.session.chair = true;
            // No watch socket on a native session.
            lead.session.tty.clear();
            viewer.tiles.push(lead);
            if mode == Mode::Grid {
                viewer.tiles.push(tile("neighbor", "", false));
            }
            let tile_cols = if mode == Mode::Grid { 50 } else { 100 };
            for render_mode in [RenderMode::Chat, RenderMode::Terminal] {
                viewer.render_mode = render_mode;
                for (state, expected) in [
                    (State::Running, "● running".to_owned()),
                    (State::Idle, "○ idle".to_owned()),
                    (
                        State::Working,
                        format!("⠋ {}", working_verb("senate::main", 0, Locale::En)),
                    ),
                    (State::Paused, "⏸ paused".to_owned()),
                    (State::Stopped, "⏸ stopped".to_owned()),
                ] {
                    viewer.tiles[0].session.state = state;
                    let frame = viewer.compose_at(12, 100, Instant::now());
                    let body = frame.changes(None, false);
                    let terminal = shows(12, 100, &body);
                    let line = terminal.screen().rows(0, tile_cols).next().unwrap();
                    let (identity, badge) = line.split_once("   ").unwrap();
                    assert_eq!(identity, "▶ ♛ senate::main · agy · default");
                    assert_eq!(badge.trim_start(), expected);
                    let col = tile_cols - u16::try_from(viewer.widths.of(&expected)).unwrap();
                    assert_eq!(
                        terminal.screen().cell(0, col).unwrap().contents(),
                        expected.chars().next().unwrap().to_string()
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn working_frames_and_localized_verbs_follow_elapsed_time() {
        let mut viewer = Viewer::new(Mode::One, None);
        viewer.tiles.push(tile("seat", "", false));
        viewer.tiles[0].session.state = State::Working;
        let now = Instant::now();
        for (locale, verbs) in [
            (Locale::En, EN_WORKING_VERBS),
            (Locale::Zh, ZH_WORKING_VERBS),
        ] {
            viewer.locale = locale;
            viewer.tiles[0].working_since.set(None);
            let frames = [
                viewer.compose_at(12, 80, now),
                viewer.compose_at(12, 80, now + SPINNER_STEP),
                viewer.compose_at(12, 80, now + WORKING_VERB_PERIOD),
            ];
            let first = working_verb("seat", 0, locale);
            let index = verbs.iter().position(|&verb| verb == first).unwrap();
            let next = verbs[(index + 1) % verbs.len()];
            assert!(frames[0].regions[0].1.contains(&format!("⠋ {first}")));
            assert!(frames[1].regions[0].1.contains(&format!("⠙ {first}")));
            assert!(frames[2].regions[0].1.contains(next));
            assert!(!frames[2].regions[0].1.contains(first));
            assert_eq!(frames[0].next_header_tick, Some(now + SPINNER_STEP));
            assert_eq!(frames[0].regions[1..], frames[1].regions[1..]);
            let same_time = viewer.compose_at(12, 80, now + WORKING_VERB_PERIOD);
            assert_eq!(frames[2].regions, same_time.regions);
        }
    }

    #[tokio::test]
    async fn narrow_tiles_keep_badges_and_neighbor_identity_intact() {
        let mut viewer = Viewer::new(Mode::Grid, None);
        viewer.sidebar.visible = Some(false);
        viewer.widths = Widths::measured([1, 1, 1]);
        viewer.tiles.push(tile("lead", "", false));
        let lead = &mut viewer.tiles[0];
        lead.session.title = format!("♛ {} · codex · default", "审阅".repeat(15));
        lead.session.chair = true;
        lead.session.state = State::Working;
        lead.session.approval = Some(Approval::Request {
            id: "request".into(),
            summary: "Approve this".into(),
        });
        viewer.tiles.push(tile("neighbor", "", false));
        let frame = viewer.compose_at(12, 80, Instant::now());
        assert!(frame.next_header_tick.is_none(), "approval takes priority");
        let terminal = shows(12, 80, &frame.changes(None, false));
        let left = terminal.screen().rows(0, 40).next().unwrap();
        assert!(left.starts_with("▶ ♛ 审阅") && left.ends_with("✋ approval"));
        assert!(left.contains("… "));
        let approval_col = 40 - u16::try_from(viewer.widths.of("✋ approval")).unwrap();
        assert_eq!(
            terminal.screen().cell(0, approval_col).unwrap().fgcolor(),
            vt100::Color::Idx(3)
        );
        let right = terminal.screen().rows(40, 40).next().unwrap();
        assert!(right.starts_with("  neighbor") && right.ends_with("● running"));

        viewer.locale = Locale::Zh;
        let localized = shows(12, 80, &viewer.paint(12, 80));
        assert!(
            localized
                .screen()
                .rows(0, 40)
                .next()
                .unwrap()
                .ends_with("✋ 待批准")
        );
        let tiny = shows(12, 2, &viewer.paint(12, 2));
        assert_eq!(tiny.screen().cell(0, 0).unwrap().contents(), "✋");
        viewer.tiles[0].session.approval = None;
        viewer.tiles[0].session.attention_tier = AttentionTier::NeedsYou;
        let frame = viewer.compose_at(12, 80, Instant::now());
        assert!(frame.regions[0].1.ends_with("✋ 待处理\x1b[0m"));
        assert!(frame.next_header_tick.is_none());

        // A finished turn nobody has seen says so, unless work resumed.
        viewer.tiles[0].session.attention_tier = AttentionTier::DoneUnread;
        viewer.tiles[0].session.state = State::Idle;
        let frame = viewer.compose_at(12, 80, Instant::now());
        assert!(frame.regions[0].1.ends_with("✓ 已完成\x1b[0m"));
        viewer.locale = Locale::En;
        let frame = viewer.compose_at(12, 80, Instant::now());
        assert!(frame.regions[0].1.ends_with("✓ done\x1b[0m"));
        viewer.tiles[0].session.state = State::Working;
        let frame = viewer.compose_at(12, 80, Instant::now());
        assert!(!frame.regions[0].1.contains("✓ done"));
    }

    #[tokio::test]
    async fn only_a_painted_working_badge_schedules_redraws() {
        let mut viewer = Viewer::new(Mode::Grid, None);
        viewer.sidebar.visible = Some(false);
        viewer.tiles = vec![tile("front", "", false), tile("off-page", "", false)];
        viewer.tiles[1].session.state = State::Working;
        let now = Instant::now();
        assert!(viewer.compose_at(12, 40, now).next_header_tick.is_none());

        // Timeline activity can arrive before the next session listing.
        {
            let mut timeline = timeline_state(&viewer.tiles[0].timeline);
            timeline.apply_update(crate::ipc::TimelineUpdate {
                items: vec![],
                working: true,
                reset: false,
            });
        }
        assert_eq!(
            viewer.compose_at(12, 40, now).next_header_tick,
            Some(now + SPINNER_STEP)
        );
        timeline_state(&viewer.tiles[0].timeline).working = false;
        assert!(
            viewer
                .compose_at(12, 40, now + SPINNER_STEP)
                .next_header_tick
                .is_none()
        );
        assert!(viewer.tiles[0].working_since.get().is_none());
    }
}
