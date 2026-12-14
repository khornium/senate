//! Mouse gestures operate on the viewer's composed screen, never on a
//! session's input stream or on the source Markdown.
use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use scroll::Button;
use std::num::NonZeroU16;

type Point = (u16, u16);

impl Rect {
    fn contains(self, (row, col): Point) -> bool {
        (self.row..self.row + self.rows).contains(&row)
            && (self.col..self.col + self.cols).contains(&col)
    }

    fn clamp(self, (row, col): Point) -> Point {
        (
            row.clamp(self.row, self.row + self.rows - 1),
            col.clamp(self.col, self.col + self.cols - 1),
        )
    }
}

#[derive(PartialEq, Eq)]
struct Target {
    key: String,
    action: Option<(Key, Approval)>,
}

pub(super) struct Selection {
    area: Rect,
    anchor: Point,
    head: Point,
    chat: bool,
    dragged: bool,
    released: bool,
    target: Option<Target>,
}

impl Selection {
    /// The same cell spans drive both the highlight and the clipboard.
    pub(super) fn project(&self, frame: &Frame) -> (String, String) {
        let (rows, cols) = frame.size;
        if self.anchor == self.head
            || self.area.row + self.area.rows > rows
            || self.area.col + self.area.cols > cols
        {
            return Default::default();
        }
        if let Some(target) = &self.target
            && !frame
                .tiles
                .iter()
                .any(|tile| tile.key == target.key && tile.body == self.area)
        {
            return Default::default();
        }
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(rows).unwrap_or(NonZeroU16::MIN),
            NonZeroU16::new(cols).unwrap_or(NonZeroU16::MIN),
            0,
        );
        let mut bytes = String::new();
        for &((row, col), ref region) in &frame.regions {
            at(&mut bytes, row, col);
            bytes.push_str(region);
        }
        parser.process(bytes.as_bytes());
        let screen = parser.screen();
        let (start, end) = (self.anchor.min(self.head), self.anchor.max(self.head));
        let mut overlay = String::new();
        let mut lines = Vec::new();
        for row in start.0..=end.0 {
            let mut left = if row == start.0 {
                start.1
            } else {
                self.area.col
            };
            let right = if row == end.0 {
                end.1
            } else {
                self.area.col + self.area.cols - 1
            };
            if left > self.area.col
                && screen
                    .cell(row, left)
                    .is_some_and(vt100::Cell::is_wide_continuation)
            {
                left -= 1;
            }
            let mut line = String::new();
            for col in left..=right {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                if cell.has_contents() {
                    line.push_str(cell.contents());
                } else {
                    line.push(' ');
                }
            }
            at(&mut overlay, row, left);
            overlay.push_str("\x1b[0m\x1b[7m");
            overlay.push_str(&line);
            overlay.push_str("\x1b[0m");
            line.truncate(line.trim_end_matches(' ').len());
            lines.push(line);
        }
        if self.chat {
            for prefix in ["  ▎ ", "  "] {
                if lines.iter().all(|line| {
                    line.is_empty() || line.starts_with(prefix) || line == prefix.trim_end()
                }) {
                    for line in &mut lines {
                        line.drain(..line.len().min(prefix.len()));
                    }
                    break;
                }
            }
        }
        (overlay, lines.join("\n"))
    }
}

impl TileHit {
    fn button(&self, point: Point) -> Option<Key> {
        self.buttons
            .iter()
            .find(|(rect, _)| rect.contains(point))
            .map(|(_, key)| *key)
    }
}

impl Viewer {
    fn with_screen<T>(&self, rows: u16, cols: u16, f: impl FnOnce(&Frame) -> T) -> T {
        match &self.displayed {
            Some(frame) if frame.size == (rows, cols) => f(frame),
            _ => f(&self.compose_at(rows, cols, Instant::now())),
        }
    }

    fn begin_selection(&self, point: Point, frame: &Frame) -> Option<Selection> {
        let (rows, cols) = frame.size;
        let side = self.visible_sidebar_width(cols);
        let mut target = None;
        let mut chat = false;
        let area = if let Some(panel) = frame.modal.filter(|r| r.contains(point)) {
            panel
        } else if point.1 < side {
            Rect {
                row: 0,
                col: 0,
                rows: rows.saturating_sub(1),
                cols: side - 1,
            }
        } else if let Some(tile) = frame.tiles.iter().find(|tile| tile.area.contains(point)) {
            let session = &self
                .tiles
                .iter()
                .find(|t| t.session.key == tile.key)?
                .session;
            let action = tile.button(point).zip(session.approval.clone());
            target = Some(Target {
                key: tile.key.clone(),
                action,
            });
            if tile.body.contains(point) {
                chat = self.render_mode == RenderMode::Chat;
                tile.body
            } else {
                // A header or gutter can focus a tile but cannot start a body drag.
                Rect {
                    row: point.0,
                    col: point.1,
                    rows: 1,
                    cols: 1,
                }
            }
        } else {
            let top = if self.conferences.room.is_some() {
                2
            } else {
                1
            };
            Rect {
                row: top,
                col: side,
                rows: rows.saturating_sub(top + 1),
                cols: cols - side,
            }
        };
        area.contains(point).then_some(Selection {
            area,
            anchor: point,
            head: point,
            chat,
            dragged: false,
            released: false,
            target,
        })
    }

    pub(super) fn clicked_tile(
        &self,
        point: Point,
        rows: u16,
        cols: u16,
    ) -> Option<(usize, Option<Key>)> {
        self.with_screen(rows, cols, |frame| {
            let tile = frame.tiles.iter().find(|tile| tile.area.contains(point))?;
            let index = self.tiles.iter().position(|t| t.session.key == tile.key)?;
            Some((index, tile.button(point)))
        })
    }

    pub(super) fn mouse(
        &mut self,
        event: Button,
        point: Point,
        rows: u16,
        cols: u16,
    ) -> Option<Key> {
        if event == Button::Press {
            self.selection =
                self.with_screen(rows, cols, |frame| self.begin_selection(point, frame));
            return None;
        }
        if self.selection.as_ref()?.released {
            return None;
        }
        let mut selection = self.selection.take()?;
        selection.dragged |= selection.anchor != point;
        selection.head = selection.area.clamp(point);
        if event == Button::Release {
            if !selection.dragged {
                if self.mode == Mode::Grid
                    && !self.secretary.expanded
                    && self.finder.is_none()
                    && self.prompt.is_none()
                    && !self.help
                    && self
                        .with_screen(rows, cols, |frame| self.begin_selection(point, frame))
                        .is_some_and(|s| s.target == selection.target)
                {
                    return Some(Key::Click {
                        row: point.0,
                        col: point.1,
                    });
                }
                return None;
            }
            if selection.head == selection.anchor {
                return None;
            }
            selection.released = true;
            let text = self.with_screen(rows, cols, |frame| selection.project(frame).1);
            self.clipboard.copy(text, true, self.locale);
        }
        self.selection = Some(selection);
        None
    }

    pub(super) fn copy_reply(&mut self, rows: u16, cols: u16) {
        let selection = self.selection.take().filter(|s| s.anchor != s.head);
        let text = if let Some(s) = &selection {
            self.with_screen(rows, cols, |frame| s.project(frame).1)
        } else {
            self.selected_session_index()
                .filter(|_| self.pane(cols).is_none())
                .and_then(|index| {
                    timeline_state(&self.tiles[index].timeline)
                        .items
                        .iter()
                        .rev()
                        .find_map(|item| match &item.kind {
                            crate::ipc::TimelineKind::AssistantMessage { text } => {
                                Some(text.clone())
                            }
                            _ => None,
                        })
                })
                .unwrap_or_default()
        };
        self.clipboard.copy(text, selection.is_some(), self.locale);
    }
}

#[derive(Default)]
pub(super) struct Clipboard {
    pending: Option<String>,
    flash: Option<(Instant, &'static str)>,
}

impl Clipboard {
    fn copy(&mut self, text: String, selection: bool, locale: Locale) {
        let message = if text.trim().is_empty() {
            locale.pick("暂无可复制回复", "Nothing to copy")
        } else if text.len() > 1024 * 1024 {
            // Never silently truncate a command or split a UTF-8 character.
            locale.pick("内容过长，无法复制", "Too large to copy")
        } else {
            self.pending = Some(text);
            if selection {
                locale.pick("已复制选中内容", "Copied selection")
            } else {
                locale.pick("已复制最新回复", "Copied last reply")
            }
        };
        self.flash = Some((Instant::now() + Duration::from_secs(2), message));
    }

    pub(super) fn clear_notice(&mut self) -> bool {
        self.flash.take().is_some()
    }

    pub(super) fn next_tick(&self, now: Instant) -> Option<Duration> {
        self.flash?.0.checked_duration_since(now)
    }

    pub(super) fn notice(&self) -> Option<&'static str> {
        self.next_tick(Instant::now())?;
        Some(self.flash?.1)
    }

    pub(super) fn take_osc(&mut self) -> Option<String> {
        let text = self.pending.take()?;
        let osc = format!("\x1b]52;c;{}\x1b\\", STANDARD.encode(text.as_bytes()));
        #[cfg(not(test))]
        if std::env::var_os("SSH_TTY").is_none() && std::env::var_os("SSH_CONNECTION").is_none() {
            tokio::task::spawn_blocking(move || local_copy(&text));
        }
        Some(osc)
    }
}

#[cfg(not(test))]
fn local_copy(text: &str) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let programs: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("/usr/bin/pbcopy", &[])]
    } else if cfg!(windows) {
        &[("clip.exe", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };
    for &(program, args) in programs {
        let Ok(mut child) = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        let sent = child
            .stdin
            .take()
            .is_some_and(|mut input| input.write_all(text.as_bytes()).is_ok());
        if child.wait().is_ok_and(|exit| exit.success()) && sent {
            break;
        }
    }
}
