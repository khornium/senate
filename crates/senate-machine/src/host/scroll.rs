//! Local navigation of a hosted terminal's main screen.

pub(super) const MOUSE_ON: &[u8] = b"\x1b[?1002;1006h";
pub(super) const MOUSE_OFF: &[u8] = b"\x1b[?1002;1006l";
pub(super) const STEP: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Button {
    Press,
    Drag,
    Release,
}

/// A complete input event, or a prefix to hold until the next read.
pub(super) enum Mouse {
    Button {
        len: usize,
        event: Button,
        row: u16,
        col: u16,
    },
    Other,
    Incomplete,
    Report {
        len: usize,
        scroll: isize,
    },
}

pub(super) fn mouse(bytes: &[u8]) -> Mouse {
    const START: &[u8] = b"\x1b[<";
    if bytes.len() < START.len() {
        return if START.starts_with(bytes) {
            Mouse::Incomplete
        } else {
            Mouse::Other
        };
    }
    if !bytes.starts_with(START) {
        return Mouse::Other;
    }
    let Some(end) = bytes[START.len()..]
        .iter()
        .position(|b| !b.is_ascii_digit() && *b != b';')
        .map(|end| end + START.len())
    else {
        return if bytes.len() < 32 {
            Mouse::Incomplete
        } else {
            Mouse::Other
        };
    };
    if end >= 32 || !matches!(bytes[end], b'M' | b'm') {
        return Mouse::Other;
    }
    let params = std::str::from_utf8(&bytes[START.len()..end]).unwrap_or_default();
    let mut params = params.split(';');
    let Some(code) = params.next().and_then(|p| p.parse::<u8>().ok()) else {
        return Mouse::Other;
    };
    let mut coord = || params.next()?.parse::<u16>().ok()?.checked_sub(1);
    let (Some(col), Some(row), None) = (coord(), coord(), params.next()) else {
        return Mouse::Other;
    };
    // Shift, Alt and Ctrl do not change the gesture.
    let len = end + 1;
    let button = |event| Mouse::Button {
        len,
        event,
        row,
        col,
    };
    match (bytes[end], code & !28) {
        (b'M', 64) => Mouse::Report {
            len,
            scroll: STEP as isize,
        },
        (b'M', 65) => Mouse::Report {
            len,
            scroll: -(STEP as isize),
        },
        (b'M', 0) => button(Button::Press),
        (b'M', 32) => button(Button::Drag),
        (b'm', 0) => button(Button::Release),
        _ => Mouse::Report { len, scroll: 0 },
    }
}

pub(super) fn move_by(screen: &mut vt100::Screen, rows: isize) -> bool {
    let before = screen.scrollback();
    screen.set_scrollback(before.saturating_add_signed(rows));
    screen.scrollback() != before
}
