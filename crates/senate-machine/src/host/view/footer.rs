use super::brief::{Need, Pane};
use super::*;

impl Viewer {
    /// Why the selected Inbox item waits, when the Inbox is shown.
    fn selected_need(&self) -> Option<Need> {
        let items = self.needs_you();
        let at = self.gov.selected.min(items.len().saturating_sub(1));
        items.get(at).map(|item| item.need)
    }

    pub(super) fn read_only_label(&self) -> &'static str {
        self.locale.pick("只读", "read-only")
    }

    // Match the input dispatch order. A modal can own the keys even with a
    // focused sidebar or another modal still visible behind it.
    fn footer_hints(&self, cols: u16) -> &'static str {
        let l = self.locale;
        if self.secretary.expanded {
            return l.pick(
                "⏎ 发送 · Esc 关闭 · Ctrl+P 切换任务 · Ctrl+W 关闭任务",
                "⏎ send · Esc close · Ctrl+P cycle tasks · Ctrl+W close task",
            );
        }
        if self.mode == Mode::Grid && self.finder.is_some() {
            return l.pick(
                "↑↓ 选择 · ⏎ 连接 · Esc 取消 · Tab 显示",
                "↑↓ select · ⏎ attach · Esc cancel · Tab show",
            );
        }
        if self.help {
            return l.pick("? 关闭帮助", "? close help");
        }
        if self.mode == Mode::One {
            return match self.render_mode {
                RenderMode::Chat => l.pick("Ctrl-] 离开 · t 终端", "Ctrl-] leave · t terminal"),
                RenderMode::Terminal => l.pick("Ctrl-] 离开 · t 对话", "Ctrl-] leave · t chat"),
            };
        }
        if let Some(pane) = self.pane(cols) {
            if pane == Pane::Inbox && self.gov.reader.is_some() {
                return l.pick(
                    "↑↓ 滚动 · a 批准 · x 否决 · Esc 返回收件箱 · ? 帮助",
                    "↑↓ scroll · a approve · x reject · Esc back to inbox · ? help",
                );
            }
            let proposal = pane == Pane::Inbox && self.selected_need() == Some(Need::Proposal);
            return match (pane, self.sidebar_focused(cols)) {
                (Pane::Inbox, false) if proposal => l.pick(
                    "↑↓ 选择 · ⏎ 阅读议案 · a 批准 · Tab 侧栏 · ? 帮助",
                    "↑↓ select · ⏎ read proposal · a approve · Tab sidebar · ? help",
                ),
                (Pane::Brief(_), true) => l.pick(
                    "↑↓ 选择 · ⏎ 展开/折叠 · → 会话 · PgUp/PgDn 滚动 · Tab 简报 · ? 帮助",
                    "↑↓ move · ⏎ toggle group · → sessions · PgUp/PgDn scroll · Tab brief · ? help",
                ),
                (Pane::Brief(_), false) => l.pick(
                    "↑↓ 滚动 · PgUp/PgDn 翻页 · ⏎ 会话 · Tab 侧栏 · ? 帮助",
                    "↑↓ scroll · PgUp/PgDn page · ⏎ sessions · Tab sidebar · ? help",
                ),
                (Pane::Inbox, true) => l.pick(
                    "↑↓ 选择 · ⏎ 进入收件箱 · a 验收 · Tab 收件箱 · ? 帮助",
                    "↑↓ move · ⏎ open inbox · a accept · Tab inbox · ? help",
                ),
                (Pane::Inbox, false) => l.pick(
                    "↑↓ 选择 · ⏎ 跳转 · a 验收 · Tab 侧栏 · ? 帮助",
                    "↑↓ select · ⏎ jump · a accept · Tab sidebar · ? help",
                ),
            };
        }
        if self.sidebar_focused(cols) {
            return if self.sidebar.header && self.conferences.room.is_none() {
                l.pick(
                    "↑↓ 选择 · ⏎ 展开/折叠 · / 搜索 · Tab 切换焦点 · ? 帮助",
                    "↑↓ move · ⏎ toggle group · / find · Tab focus · ? help",
                )
            } else {
                l.pick(
                    "↑↓ 选择 · / 搜索 · Tab 切换焦点 · Ctrl+K 提问 · ? 帮助",
                    "↑↓ move · / find · Tab focus · Ctrl+K ask · ? help",
                )
            };
        }
        if let Some(room) = self.conferences.selected() {
            return match room.state {
                ConferenceState::InSession => l.pick(
                    "↑↓ 滚动 · i 发言 · / 搜索 · ? 帮助",
                    "↑↓ scroll · i post · / find · ? help",
                ),
                _ => l.pick("↑↓ 滚动 · / 搜索 · ? 帮助", "↑↓ scroll · / find · ? help"),
            };
        }
        if let Some(approval) = self.inline_approval(cols) {
            return if approval.is_answerable() {
                l.pick(
                    "1 允许 · 2 会话 · d 拒绝 · o 终端",
                    "1 allow · 2 session · d deny · o terminal",
                )
            } else {
                l.pick("o 终端", "o terminal")
            };
        }
        let session = self
            .selected_session_index()
            .map(|index| &self.tiles[index].session);
        let messaging = (self.remote.is_none() || self.secretary.bridge.is_some())
            && session.and_then(SenatorTarget::of).is_some();
        let arrow_scroll = self.timeline_has_arrow_scroll(cols);
        match self.render_mode {
            RenderMode::Chat if arrow_scroll && messaging => l.pick(
                "↑↓ 滚动 · e 工具 · i 发消息 · / 搜索 · t 终端 · ? 帮助",
                "↑↓ scroll · e tools · i message · / find · t terminal · ? help",
            ),
            RenderMode::Chat if arrow_scroll => l.pick(
                "↑↓ 滚动 · e 工具 · / 搜索 · t 终端 · ? 帮助",
                "↑↓ scroll · e tools · / find · t terminal · ? help",
            ),
            RenderMode::Chat if messaging => l.pick(
                "i 发消息 · / 搜索 · t 终端 · ? 帮助",
                "i message · / find · t terminal · ? help",
            ),
            RenderMode::Chat => l.pick(
                "/ 搜索 · t 终端 · Ctrl+K 提问 · ? 帮助",
                "/ find · t terminal · Ctrl+K ask · ? help",
            ),
            RenderMode::Terminal
                if session
                    .is_some_and(|s| self.remote.is_some() || !s.tty.as_os_str().is_empty()) =>
            {
                l.pick(
                    "o 连接 · Tab 切换焦点 · t 对话 · Ctrl+K 提问 · Alt+1–9 任务 · ? 帮助",
                    "o attach · Tab focus · t chat · Ctrl+K ask · Alt+1–9 tasks · ? help",
                )
            }
            RenderMode::Terminal => l.pick(
                "t 对话 · Tab 切换焦点 · Ctrl+K 提问 · ? 帮助",
                "t chat · Tab focus · Ctrl+K ask · ? help",
            ),
        }
    }

    pub(super) fn paint_footer(&self, frame: &mut Frame, side: u16, status: &str) {
        let (rows, cols) = frame.size;
        let row = rows.saturating_sub(1);
        let width = usize::from(cols - side);
        let out = frame.region(row, side);
        out.push_str("\x1b[0m");
        erase(out, cols - side);

        if let Some(notice) = self.clipboard.notice() {
            out.push_str(&fit_with(notice, width, self.widths));
            return;
        }
        if !self.secretary.expanded && self.finder.is_none() && !self.help {
            let message = if let Some(prompt) = &self.prompt {
                Some(prompt.text(self.locale))
            } else if let Some(note) = &self.notice {
                Some(note.clone())
            } else if let Some(flash) = self.gov.flash() {
                Some(flash)
            } else {
                self.attach_failure.map(|(id, category)| {
                    self.locale.pick(
                        format!("连接失败 ({category}) · {id}"),
                        format!("Attach failed ({category}) · {id}"),
                    )
                })
            };
            if let Some(message) = message {
                out.push_str(&fit_with(&message, width, self.widths));
                return;
            }
        }

        const GAP: usize = 2;
        let widths = self.widths;
        let pills: Vec<_> = self
            .secretary
            .pills(self.locale, width.min(32), widths)
            .map(|(label, style)| {
                let cols = widths.of(label.trim_end());
                (label, style, cols)
            })
            .collect();
        let focused = self.secretary.focused_task().unwrap_or(0);
        let reserved = pills[focused].2;
        let status_min = if self.mode == Mode::One {
            widths.of(self.read_only_label())
        } else {
            widths.of(status)
        };
        let status_space = if status_min == 0 { 0 } else { status_min + GAP };
        let hints = self.footer_hints(cols);
        let first_hint = hints.split(" · ").next().unwrap_or_default();
        let min_hint_space = widths.of(first_hint) + GAP;
        let hint_space = if reserved + status_space + min_hint_space <= width {
            min_hint_space
        } else {
            0
        };
        // Keep room for one complete shortcut, then give the pills priority
        // over additional shortcuts. The active pill always fits.
        let pill_cols = width
            .saturating_sub(status_space + hint_space)
            .max(reserved);
        let mut first = 0;
        let mut needed = pills[..=focused].iter().map(|p| p.2).sum::<usize>() + GAP * focused;
        while needed > pill_cols && first < focused {
            needed -= pills[first].2 + GAP;
            first += 1;
        }
        let mut used = 0;
        for (label, style, len) in &pills[first..] {
            if *len == 0 || used + len > pill_cols {
                break;
            }
            at(out, row, side + used as u16);
            out.push_str(style);
            out.push_str(label.trim_end());
            used += len + GAP;
        }
        let hints = fit_hints(hints, width.saturating_sub(used + status_space), widths);
        let hint_cols = widths.of(hints);
        let left_cols = width - if hints.is_empty() { 0 } else { hint_cols + GAP };
        out.push_str("\x1b[0;2m");
        if !status.is_empty() && used < left_cols {
            at(out, row, side + used as u16);
            out.push_str(fit_with(status, left_cols - used, widths).trim_end());
        }
        if !hints.is_empty() {
            at(out, row, cols - hint_cols as u16);
            out.push_str(hints);
        }
        out.push_str("\x1b[0m");
    }
}

fn fit_hints(hints: &str, budget: usize, widths: Widths) -> &str {
    std::iter::once(hints)
        .chain(hints.rmatch_indices(" · ").map(|(end, _)| &hints[..end]))
        .find(|hint| widths.of(hint) <= budget)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::view::tests::{shows, tile};

    const ROWS: u16 = 24;

    fn input(viewer: &mut Viewer, keys: &[u8], cols: u16) -> Option<Left> {
        viewer.input(&mut keys.to_vec(), ROWS, cols).1
    }

    fn footer(viewer: &Viewer, cols: u16) -> String {
        shows(ROWS, cols, &viewer.paint(ROWS, cols))
            .screen()
            .rows(0, cols)
            .last()
            .unwrap()
    }

    #[tokio::test]
    async fn pills_and_thread_status_start_at_the_main_pane_for_either_overlay_anchor() {
        let mut viewer = Viewer::new(Mode::Grid, None);
        viewer.widths = Widths::measured([1, 1, 1]);
        viewer.secretary.open(None);
        viewer.secretary.set_error("fixture".into());
        viewer
            .secretary
            .open_conference("conf-example".parse().unwrap(), "Planning");
        for anchor in [OverlayAnchor::Left, OverlayAnchor::Right] {
            viewer.overlay_anchor = anchor;
            for (visible, cols, side) in [
                (None, 120, 32),
                (Some(false), 120, 0),
                (None, 70, 0),
                (Some(true), 60, 30),
            ] {
                viewer.sidebar.visible = visible;
                let panel = viewer.overlay_panel(ROWS, cols);
                assert!(panel.col >= side && panel.col + panel.cols <= cols);
                match anchor {
                    OverlayAnchor::Left => assert_eq!(panel.col, side),
                    OverlayAnchor::Right => assert_eq!(panel.col + panel.cols, cols),
                }
                let row = footer(&viewer, cols);
                assert_eq!(&row[..usize::from(side)], " ".repeat(side.into()));
                let expected = if cols - side >= 48 {
                    "[1] ✦ sec !  [2] ↳ Planning"
                } else {
                    "[2] ↳ Planning"
                };
                assert!(row[usize::from(side)..].starts_with(expected), "{row:?}");
            }
        }
    }

    #[tokio::test]
    async fn shortcuts_follow_input_focus_in_both_languages() {
        const COLS: u16 = 132;
        for locale in [Locale::En, Locale::Zh] {
            let mut viewer = Viewer::new(Mode::Grid, None);
            viewer.locale = locale;
            viewer.widths = Widths::measured([1, 1, 1]);
            viewer.tiles.push(tile("builder", "raw PTY", false));
            viewer.tiles[0].session.committee = "demo".into();
            viewer.tiles[0].session.primary = "builder".into();
            timeline_state(&viewer.tiles[0].timeline).status = TimelineStatus::Available;
            let check = |viewer: &Viewer, zh, en| {
                let terminal = shows(ROWS, COLS, &viewer.paint(ROWS, COLS));
                let screen = terminal.screen();
                let row = screen.rows(0, COLS).last().unwrap();
                assert!(row.contains(locale.pick(zh, en)), "{row:?}");
                let edge = screen.cell(ROWS - 1, COLS - 1).unwrap();
                let last_char = if edge.is_wide_continuation() {
                    screen.cell(ROWS - 1, COLS - 2).unwrap()
                } else {
                    edge
                };
                assert!(last_char.has_contents() && last_char.dim() && !last_char.inverse());
            };
            check(&viewer, "↑↓ 选择 · ⏎ 展开/折叠", "↑↓ move · ⏎ toggle group");
            // The committee's header shows its Brief; Enter there goes on
            // to its session.
            input(&mut viewer, b"\t", COLS);
            check(
                &viewer,
                "↑↓ 滚动 · PgUp/PgDn 翻页 · ⏎ 会话",
                "↑↓ scroll · PgUp/PgDn page · ⏎ sessions",
            );
            input(&mut viewer, b"\r", COLS);
            check(
                &viewer,
                "↑↓ 滚动 · e 工具 · i 发消息",
                "↑↓ scroll · e tools · i message",
            );
            input(&mut viewer, b"e", COLS);
            assert!(timeline_state(&viewer.tiles[0].timeline).tools_expanded);
            input(&mut viewer, b"t", COLS);
            check(
                &viewer,
                "o 连接 · Tab 切换焦点 · t 对话",
                "o attach · Tab focus · t chat",
            );
            assert!(matches!(
                input(&mut viewer, b"o", COLS),
                Some(Left::Attach(..))
            ));
            input(&mut viewer, b"/", COLS);
            check(
                &viewer,
                "↑↓ 选择 · ⏎ 连接 · Esc 取消",
                "↑↓ select · ⏎ attach · Esc cancel",
            );
            input(&mut viewer, b"\x0b", COLS);
            check(
                &viewer,
                "⏎ 发送 · Esc 关闭 · Ctrl+P 切换任务",
                "⏎ send · Esc close · Ctrl+P cycle tasks",
            );
            input(&mut viewer, b"\x1b", COLS);
            check(&viewer, "Esc 取消 · Tab 显示", "Esc cancel · Tab show");
            input(&mut viewer, b"\x1b", COLS);
            check(
                &viewer,
                "Ctrl+K 提问 · Alt+1–9 任务",
                "Ctrl+K ask · Alt+1–9 tasks",
            );

            viewer.mode = Mode::One;
            let row = footer(&viewer, COLS);
            assert!(row.contains(locale.pick("只读", "read-only")), "{row:?}");
            check(&viewer, "Ctrl-] 离开 · t 对话", "Ctrl-] leave · t chat");
            assert!(matches!(
                input(&mut viewer, b"\x1d", COLS),
                Some(Left::Quit)
            ));
        }
    }

    #[tokio::test]
    async fn escape_closes_the_focused_composer_before_the_prompt_behind_it() {
        let mut viewer = Viewer::new(Mode::Grid, None);
        viewer.tiles.push(tile("builder", "raw PTY", false));
        viewer.sidebar.focused = false;
        input(&mut viewer, b"x", 120);
        assert!(viewer.prompt.is_some());
        input(&mut viewer, b"\x0b", 120);
        assert!(viewer.secretary.expanded);
        assert!(footer(&viewer, 120).contains("Esc close"));
        input(&mut viewer, b"\x1b", 120);
        assert!(!viewer.secretary.expanded && viewer.prompt.is_some());
        input(&mut viewer, b"\x1b", 120);
        assert!(viewer.prompt.is_none());
    }

    #[test]
    fn narrow_footers_drop_whole_shortcuts_and_keep_the_active_pill() {
        for locale in [Locale::En, Locale::Zh] {
            let mut viewer = Viewer::new(Mode::Grid, None);
            viewer.locale = locale;
            viewer.widths = Widths::measured([1, 1, 1]);
            viewer.secretary.open(None);
            viewer
                .secretary
                .open_conference("conf-example".parse().unwrap(), "Plan");
            let pill = "[2] ↳ Plan";
            let first = locale.pick("⏎ 发送", "⏎ send");
            let minimum = viewer.widths.of(pill) + 2 + viewer.widths.of(first);
            for (cols, expected) in [
                (minimum - 1, pill.to_owned()),
                (minimum, format!("{pill}  {first}")),
            ] {
                assert_eq!(footer(&viewer, cols as u16).trim_end(), expected);
            }
            for cols in 1..=3 {
                assert!(!footer(&viewer, cols).contains(first));
            }
        }
    }
}
