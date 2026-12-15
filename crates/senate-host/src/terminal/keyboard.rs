//! The TUI's keyboard state is virtual. Replay effective flags to the
//! attached terminal while keeping TUI pushes and pops off its own stack.

const STACK_LIMIT: usize = 32;

pub const RESET_MODIFY_OTHER_KEYS: &[u8] = b"\x1b[>4;0m";
pub const SHIFT_ENTER: &[u8] = b"\x1b[13;2u";
pub const XTERM_SHIFT_ENTER: &[u8] = b"\x1b[27;2;13~";

#[derive(Default)]
struct Screen {
    flags: u16,
    stack: Vec<u16>,
}

#[derive(Default)]
pub(super) struct Keyboard {
    main: Screen,
    alternate: Screen,
    in_alternate: bool,
    modify_other_keys: u16,
}

impl Keyboard {
    fn active(&mut self) -> &mut Screen {
        if self.in_alternate {
            &mut self.alternate
        } else {
            &mut self.main
        }
    }

    fn flags(&self) -> u16 {
        if self.in_alternate {
            self.alternate.flags
        } else {
            self.main.flags
        }
    }

    pub(super) fn answer(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(format!("\x1b[?{}u", self.flags()).as_bytes());
    }

    pub(super) fn select_screen(&mut self, alternate: bool, out: &mut Vec<u8>) {
        if self.in_alternate != alternate {
            self.in_alternate = alternate;
            set_flags(out, self.flags());
        }
    }

    pub(super) fn in_alternate(&self) -> bool {
        self.in_alternate
    }

    pub(super) fn change(&mut self, prefix: u8, params: &[u8], out: &mut Vec<u8>) -> bool {
        let Some((first, second)) = parameters(params) else {
            return false;
        };
        let previous = self.flags();
        let screen = self.active();
        match (prefix, second) {
            (b'>', None) => {
                if screen.stack.len() == STACK_LIMIT {
                    screen.stack.remove(0);
                }
                screen.stack.push(screen.flags);
                screen.flags = first.unwrap_or(0);
            }
            (b'<', None) => {
                let count = usize::from(first.unwrap_or(1));
                if count > screen.stack.len() {
                    screen.stack.clear();
                    screen.flags = 0;
                } else if count != 0 {
                    let new_len = screen.stack.len() - count;
                    screen.flags = screen.stack[new_len];
                    screen.stack.truncate(new_len);
                }
            }
            (b'=', mode) => match mode.unwrap_or(1) {
                1 => screen.flags = first.unwrap_or(0),
                2 => screen.flags |= first.unwrap_or(0),
                3 => screen.flags &= !first.unwrap_or(0),
                _ => return false,
            },
            _ => return false,
        }
        // A bare pop is part of several runtimes' startup reset. It must
        // not pop the viewer's stack or emit a spurious mode change.
        if prefix != b'<' || previous != self.flags() {
            set_flags(out, self.flags());
        }
        true
    }

    pub(super) fn modify_other_keys(&mut self, params: &[u8]) {
        if let Some((Some(4), mode)) = parameters(params)
            && mode.unwrap_or(0) <= 2
        {
            self.modify_other_keys = mode.unwrap_or(0);
        }
    }

    pub(super) fn preamble(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        set_flags(&mut bytes, self.flags());
        bytes.extend_from_slice(format!("\x1b[>4;{}m", self.modify_other_keys).as_bytes());
        bytes
    }
}

fn parameters(params: &[u8]) -> Option<(Option<u16>, Option<u16>)> {
    let mut split = std::str::from_utf8(params).ok()?.split(';');
    let parse = |field: Option<&str>| -> Option<Option<u16>> {
        match field {
            Some(text) if !text.is_empty() => Some(Some(text.parse().ok()?)),
            _ => Some(None),
        }
    };
    let first = parse(split.next())?;
    let second = parse(split.next())?;
    split.next().is_none().then_some((first, second))
}

pub fn set_flags(out: &mut Vec<u8>, flags: u16) {
    out.extend_from_slice(format!("\x1b[={flags}u").as_bytes());
}

/// A kitty key report as it would read on a Latin layout.
///
/// Under a non-Latin layout (Russian, Greek, Hebrew, …) a terminal that
/// reports alternate keys sends a shortcut by the character the layout
/// gives its key, and its position on the US layout in the third subfield:
/// Ctrl+C is `CSI 1089::99;5u`. Senate's shortcuts are known by their ASCII
/// encodings (`CSI 99;5u`). When `key` is a whole `CSI code[:shifted[:base]]
/// ; mods[:event] [; text] u` with Ctrl or Alt held, a non-ASCII `code` and
/// an ASCII `base`, this is `CSI base ; mods[:event] u`. Anything else is
/// `None`: typing text is left alone.
pub fn base_layout_key(key: &[u8]) -> Option<Vec<u8>> {
    let params = key.strip_prefix(b"\x1b[")?.strip_suffix(b"u")?;
    let params = std::str::from_utf8(params).ok()?;
    let mut fields = params.split(';');
    let mut codes = fields.next()?.split(':');
    if codes.next()?.parse::<u32>().ok()? < 0x80 {
        return None;
    }
    let base: u32 = codes.nth(1)?.parse().ok()?;
    if !(0x21..0x7f).contains(&base) {
        return None;
    }
    let mods = fields.next()?;
    let held = mods
        .split(':')
        .next()?
        .parse::<u32>()
        .ok()?
        .checked_sub(1)?;
    const ALT: u32 = 2;
    const CTRL: u32 = 4;
    (held & (ALT | CTRL) != 0).then(|| format!("\x1b[{base};{mods}u").into_bytes())
}

#[cfg(test)]
mod tests {
    use super::base_layout_key;

    #[test]
    fn non_latin_shortcuts_read_as_their_us_layout_key() {
        for (sent, read) in [
            // Ctrl+С, Ctrl+К, Ctrl+] on a Russian layout.
            (&b"\x1b[1089::99;5u"[..], &b"\x1b[99;5u"[..]),
            (b"\x1b[1082::107;5:1u", b"\x1b[107;5:1u"),
            (b"\x1b[1098::93;5u", b"\x1b[93;5u"),
            // With a shifted key and associated text, and Alt.
            (b"\x1b[1090:1058:110;5;1090u", b"\x1b[110;5u"),
            (b"\x1b[945::97;3u", b"\x1b[97;3u"),
        ] {
            assert_eq!(base_layout_key(sent).as_deref(), Some(read));
        }
        for unchanged in [
            // ASCII codes, typing, no base, no modifiers, other sequences.
            &b"\x1b[99;5u"[..],
            b"\x1b[1089::99;1u",
            b"\x1b[1089::99;2u",
            b"\x1b[1089::99u",
            b"\x1b[1089;5u",
            b"\x1b[1089::1092;5u",
            b"\x1b[1;5C",
            b"\x1b[1089::99;5",
        ] {
            assert_eq!(base_layout_key(unchanged), None);
        }
    }
}
