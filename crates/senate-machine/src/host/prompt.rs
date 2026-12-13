//! A hosted TUI waiting on a choice Senate does not otherwise know about.
//!
//! Senate hears of a runtime's permission prompts from its hooks (Claude)
//! or its app-server (Codex). Anything else a TUI may stop on, a "hooks
//! need review" or a trust question at startup, it never hears of, and the
//! session sits there with nobody told. The host keeps the screen, so it
//! can see the two things such a wait looks like, whatever the runtime:
//!
//! - the TUI has written nothing for [`QUIET`]: a turn that is running
//!   keeps repainting its spinner or its timer;
//! - the bottom of the screen is a choice menu: options numbered in order,
//!   `1.` then `2.`, on nearby lines, one of them marked by the selection
//!   glyph a TUI puts before the highlighted option (`›`, `❯`, `>`, `▶`,
//!   `→`). That is how Claude Code, Codex and agy draw a selection, and
//!   prose rarely looks like it. A standalone “Esc to dismiss” footer also
//!   identifies a modal that needs input.
//!
//! A program that says it is blocked (`OSC 7501 ; blocked`,
//! [`super::emulation`]) needs neither: its word is enough.
//!
//! Once both hold the host writes a marker file, `screen-prompt`, with
//! the time the screen went quiet. The marker stays until the choice
//! disappears. The daemon reads it beside the approval notices
//! ([`crate::daemon`]). No screen text is written anywhere.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{directory, evidence::Program, observed_at, watch::Screen};
use crate::paths::Paths;
use senate_core::EventId;

/// How long the TUI must have written nothing, unless the daemon says
/// otherwise (`Timing::screen_prompt_quiet`).
pub const QUIET: Duration = Duration::from_secs(15);
/// How long a quiet screen showing a transient mid-response API error waits
/// before the host records `api-drop` for the daemon's recovery loop.
pub(crate) const API_DROP_QUIET: Duration = Duration::from_secs(3);
/// How often the host looks.
const EVERY: Duration = Duration::from_millis(500);
/// How many rows up from the last one drawn a menu is looked for in.
const BOTTOM_ROWS: usize = 20;
/// The most rows between two consecutive options.
const OPTION_GAP: usize = 4;
const MARKER: &str = "screen-prompt";
const API_DROP_MARKER: &str = "api-drop";
/// The glyphs a TUI puts before the highlighted option.
const SELECTED: [char; 5] = ['›', '❯', '>', '▶', '→'];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ScreenPrompt {
    /// When the TUI last wrote, [`observed_at`]'s clock.
    pub since: u64,
}

/// A transient mid-response API disconnect visible on a quiet hosted screen.
/// Only the quiet timestamp and a deterministic hash of the matched banner are
/// recorded; no screen text is written anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ApiDrop {
    /// When the TUI last wrote, [`observed_at`]'s clock.
    pub since: u64,
    /// Deterministic fingerprint of the normalized error banner.
    pub fingerprint: u64,
}

/// What the host's marker says, if it has one.
pub(crate) fn read(paths: &Paths, id: &EventId) -> Option<ScreenPrompt> {
    let data = std::fs::read(directory(paths, id).join(MARKER)).ok()?;
    serde_json::from_slice(&data).ok()
}

/// What the host's API-drop marker says, if one is currently shown.
pub(crate) fn read_api_drop(paths: &Paths, id: &EventId) -> Option<ApiDrop> {
    let data = std::fs::read(directory(paths, id).join(API_DROP_MARKER)).ok()?;
    serde_json::from_slice(&data).ok()
}

/// One row as an option: its number, and whether it is marked selected.
fn option(row: &str) -> Option<(u32, bool)> {
    // A dialog drawn in a box starts its rows with the box's side.
    let row = row.trim_start_matches(|c: char| c == '│' || c.is_whitespace());
    let (selected, rest) = match row.chars().next() {
        Some(c) if SELECTED.contains(&c) => (true, row[c.len_utf8()..].trim_start()),
        _ => (false, row),
    };
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if !(1..=2).contains(&digits) {
        return None;
    }
    let after = &rest[digits..];
    let label = after
        .strip_prefix('.')
        .or_else(|| after.strip_prefix(')'))?;
    // `1. Yes`: a separator, then words.
    if !label.starts_with(' ') || label.trim().is_empty() {
        return None;
    }
    Some((rest[..digits].parse().ok()?, selected))
}

/// Whether the bottom of the screen is a choice menu.
pub(crate) fn looks_like_choice(rows: &[String]) -> bool {
    // The bottom of what is drawn: a TUI may leave the rows below blank.
    let end = rows
        .iter()
        .rposition(|row| !row.trim().is_empty())
        .map_or(0, |last| last + 1);
    let start = end.saturating_sub(BOTTOM_ROWS);
    let options: Vec<(usize, u32, bool)> = rows[start..end]
        .iter()
        .enumerate()
        .filter_map(|(at, row)| option(row).map(|(n, selected)| (at, n, selected)))
        .collect();
    // A run of options 1, 2, … on nearby rows, with one selected.
    let mut run: Option<(usize, u32, bool)> = None;
    for &(at, n, selected) in &options {
        run = match run {
            Some((last, prev, marked)) if n == prev + 1 && at - last <= OPTION_GAP => {
                if marked || selected {
                    return true;
                }
                Some((at, n, false))
            }
            _ if n == 1 => Some((at, 1, selected)),
            _ => None,
        };
    }
    // Unnumbered confirmation menus (such as Claude Code's "Quick safety
    // check" trust dialog): a footer saying "enter to confirm" and
    // "esc to cancel", with a highlighted choice line above it.
    let window = &rows[start..end];
    let has_confirm_footer = window.iter().any(|row| {
        let lower = row.to_ascii_lowercase();
        lower.contains("enter to confirm") && lower.contains("esc to cancel")
    });
    if has_confirm_footer {
        let has_selected = window.iter().any(|row| {
            let trimmed = row.trim_start_matches(|c: char| c == '│' || c.is_whitespace());
            trimmed
                .chars()
                .next()
                .is_some_and(|c| SELECTED.contains(&c))
                && !trimmed[trimmed.chars().next().map_or(0, char::len_utf8)..]
                    .trim()
                    .is_empty()
        });
        if has_selected {
            return true;
        }
    }
    false
}

/// Whether the bottom of the screen may be a choice menu whose options sit
/// further apart than [`OPTION_GAP`]: a selected option and an option
/// numbered next to it, however many rows lie between them. A question
/// whose options carry long descriptions draws that way. This is wider
/// than [`looks_like_choice`] and only holds typing back, where a false
/// alarm costs a delay and a miss answers the question.
pub(super) fn may_be_choice(rows: &[String]) -> bool {
    if looks_like_choice(rows) {
        return true;
    }
    let end = rows
        .iter()
        .rposition(|row| !row.trim().is_empty())
        .map_or(0, |last| last + 1);
    let start = end.saturating_sub(BOTTOM_ROWS);
    let options: Vec<(u32, bool)> = rows[start..end]
        .iter()
        .filter_map(|row| option(row))
        .collect();
    options.iter().any(|&(n, selected)| {
        selected
            && options
                .iter()
                .any(|&(m, _)| m == n + 1 || m.checked_add(1) == Some(n))
    })
}

/// A modal can also end with a standalone dismissal hint inside a box,
/// or an authentication/login-expiry banner asking the person to `/login`.
pub(super) fn looks_like_prompt(rows: &[String]) -> bool {
    let footer = rows
        .iter()
        .rev()
        .map(|row| row.trim_matches(|c: char| c.is_whitespace() || "│─╰╯└┘".contains(c)))
        .find(|row| !row.is_empty());
    footer.is_some_and(|text| {
        text.eq_ignore_ascii_case("esc to dismiss")
            || text.eq_ignore_ascii_case("press esc to dismiss")
    }) || looks_like_choice(rows)
        || looks_like_auth_prompt(rows)
}

/// Whether the bottom of a quiet hosted screen shows a login/auth-expiry
/// prompt (e.g. Claude Code's `Login reached its time limit · Please run /login`).
pub(crate) fn looks_like_auth_prompt(rows: &[String]) -> bool {
    let end = rows
        .iter()
        .rposition(|row| !row.trim().is_empty())
        .map_or(0, |last| last + 1);
    let start = end.saturating_sub(BOTTOM_ROWS);
    rows[start..end].iter().any(|row| {
        let lower = row.to_ascii_lowercase();
        lower.contains("please run /login")
            || lower.contains("login reached its time limit")
            || lower.contains("oauth token has expired")
            || lower.contains("run /login to authenticate")
    })
}

/// Whether `text` describes a transient API disconnect / server drop that is
/// safe to auto-continue, rather than an auth, billing, quota, or invalid
/// request error that requires human intervention.
pub(crate) fn is_transient_api_drop_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const NON_TRANSIENT: &[&str] = &[
        "401",
        "403",
        "400",
        "402",
        "authentication",
        "/login",
        "oauth",
        "rate limit",
        "rate_limit",
        "usage limit",
        "5-hour limit",
        "hit your",
        "credit balance",
        "billing",
        "prompt is too long",
        "context window",
        "invalid_request",
        "invalid api key",
        "permission_error",
    ];
    if NON_TRANSIENT.iter().any(|needle| lower.contains(needle)) {
        return false;
    }
    const TRANSIENT: &[&str] = &[
        "connection lost mid-response",
        "the response above may be incomplete",
        "response stopped arriving",
        "connection dropped",
        "econnreset",
        "socket hang up",
        "premature close",
        "connection error",
        "network error",
        "fetch failed",
        "request timed out",
        "stream idle timeout",
        "etimedout",
        "api error: terminated",
        "stream terminated",
        "overloaded",
        "api error: 500",
        "api error: 502",
        "api error: 503",
        "api error: 504",
        "api error: 529",
        "internal server error",
        "bad gateway",
        "service unavailable",
    ];
    TRANSIENT.iter().any(|needle| lower.contains(needle))
}

fn strip_banner_prefix(row: &str) -> &str {
    row.trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, '│' | '⎿' | '⏺' | '●' | '✖' | '✗' | '✕' | '⚠' | '·' | '•')
    })
    .trim_end()
}

fn is_horizontal_rule(row: &str) -> bool {
    let trimmed = row.trim();
    !trimmed.is_empty()
        && trimmed.chars().all(|c| {
            matches!(
                c,
                '─' | '━'
                    | '═'
                    | '-'
                    | '_'
                    | '╭'
                    | '╮'
                    | '╰'
                    | '╯'
                    | '┌'
                    | '┐'
                    | '└'
                    | '┘'
            )
        })
}

fn is_prompt_bar_row(row: &str) -> bool {
    let trimmed = row.trim_start_matches(|c: char| c == '│' || c.is_whitespace());
    matches!(trimmed.chars().next(), Some('❯' | '>'))
}

fn is_assistant_turn_row(row: &str) -> bool {
    let trimmed = row.trim_start();
    matches!(trimmed.chars().next(), Some('⏺' | '●'))
}

fn fnv1a_64(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Whether the bottom of the screen shows a transient Claude Code mid-response
/// API disconnect banner sitting directly above the idle input prompt (with no
/// active choice menu or auth prompt). Returns a deterministic fingerprint of
/// the normalized banner text when matched.
pub(crate) fn looks_like_api_drop(rows: &[String]) -> Option<u64> {
    if looks_like_prompt(rows) || may_be_choice(rows) {
        return None;
    }
    let end = rows
        .iter()
        .rposition(|row| !row.trim().is_empty())
        .map_or(0, |last| last + 1);
    let start = end.saturating_sub(BOTTOM_ROWS);
    let window = &rows[start..end];
    // Find the bottom-most row whose banner-stripped text starts with `API Error:`.
    let api_idx = window.iter().rposition(|row| {
        strip_banner_prefix(row)
            .to_ascii_lowercase()
            .starts_with("api error:")
    })?;
    // Gather the banner line plus up to 2 immediately following wrapped lines
    // (stopping at blank lines, rules, prompts, or a new assistant marker).
    let mut joined = strip_banner_prefix(&window[api_idx]).to_owned();
    let mut banner_end = api_idx + 1;
    while banner_end < window.len() && banner_end <= api_idx + 2 {
        let next = &window[banner_end];
        let trimmed = next.trim();
        if trimmed.is_empty()
            || is_horizontal_rule(next)
            || is_prompt_bar_row(next)
            || is_assistant_turn_row(next)
        {
            break;
        }
        joined.push(' ');
        joined.push_str(strip_banner_prefix(next));
        banner_end += 1;
    }
    if !is_transient_api_drop_text(&joined) {
        return None;
    }
    // Verify the error sits at the tail of the conversation (directly above the
    // input prompt / status chrome), not scrolled prose above a finished reply.
    let mut content_before_chrome = 0usize;
    let mut entered_chrome = false;
    for row in &window[banner_end..] {
        let trimmed = row.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_assistant_turn_row(row) {
            return None;
        }
        if is_horizontal_rule(row) || is_prompt_bar_row(row) {
            entered_chrome = true;
            continue;
        }
        if !entered_chrome {
            content_before_chrome += 1;
            if content_before_chrome > 2 {
                return None;
            }
        }
    }
    let normalized: String = joined
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    Some(fnv1a_64(&normalized))
}

/// The options of the choice menu at the bottom of the screen, numbered in
/// order from 1, with the label of each, if [`looks_like_choice`] sees one.
fn bottom_menu(rows: &[String]) -> Option<Vec<(u32, String)>> {
    let end = rows
        .iter()
        .rposition(|row| !row.trim().is_empty())
        .map_or(0, |last| last + 1);
    let start = end.saturating_sub(BOTTOM_ROWS);
    let mut runs: Vec<Vec<(u32, String)>> = Vec::new();
    let mut last_at = 0;
    for (at, row) in rows[start..end].iter().enumerate() {
        let row = row.trim_matches(|c: char| c == '│' || c.is_whitespace());
        let Some((n, _)) = option(row) else { continue };
        let label = row
            .trim_start_matches(|c: char| SELECTED.contains(&c) || c.is_whitespace())
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .trim_start_matches(['.', ')'])
            .trim()
            .to_owned();
        match runs.last_mut() {
            Some(run)
                if run.last().is_some_and(|(prev, _)| n == prev + 1)
                    && at - last_at <= OPTION_GAP =>
            {
                run.push((n, label));
            }
            _ if n == 1 => runs.push(vec![(1, label)]),
            _ => {}
        }
        last_at = at;
    }
    looks_like_choice(rows).then(|| runs.pop()).flatten()
}

/// How a person answers a Claude Code permission dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PermissionChoice {
    /// `1. Yes`.
    Once,
    /// `Yes, and don't ask again …` or `Yes, allow all edits …`.
    Always,
    /// `No, and tell Claude what to do differently`.
    Deny,
}

/// Why a choice cannot be made on this screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoChoice {
    /// The bottom of the screen is not Claude Code's permission dialog.
    NotShown,
    /// The dialog offers no such option (not every prompt has "always").
    NoOption,
}

/// The key that picks `choice` in the Claude Code permission dialog at the
/// bottom of the screen: the option's number, which Claude Code takes as
/// choosing it. The dialog is told by its options: `1. Yes` first, an
/// option starting `No` among them, and nothing that is neither.
pub(crate) fn permission_key(rows: &[String], choice: PermissionChoice) -> Result<char, NoChoice> {
    let menu = bottom_menu(rows).ok_or(NoChoice::NotShown)?;
    let yes = |label: &str| label == "Yes";
    let always = |label: &str| label.starts_with("Yes, ");
    let no = |label: &str| label == "No" || label.starts_with("No,") || label.starts_with("No ");
    let shaped = menu.first().is_some_and(|(_, label)| yes(label))
        && menu.iter().any(|(_, label)| no(label))
        && menu
            .iter()
            .all(|(_, label)| yes(label) || always(label) || no(label));
    if !shaped || menu.len() > 9 {
        return Err(NoChoice::NotShown);
    }
    let wanted: &dyn Fn(&str) -> bool = match choice {
        PermissionChoice::Once => &yes,
        PermissionChoice::Always => &always,
        PermissionChoice::Deny => &no,
    };
    let (n, _) = menu
        .iter()
        .find(|(_, label)| wanted(label))
        .ok_or(NoChoice::NoOption)?;
    char::from_digit(*n, 10).ok_or(NoChoice::NotShown)
}

fn write_marker<T: Serialize>(path: &Path, value: Option<&T>) -> std::io::Result<()> {
    match value {
        Some(data) => {
            let staged = path.with_extension("tmp");
            std::fs::write(&staged, serde_json::to_vec(data)?)?;
            std::fs::rename(staged, path)
        }
        None => match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// Record a choice or a transient API disconnect once the screen is quiet, and
/// keep each marker while it remains visible. A repaint alone does not settle
/// a prompt.
pub(super) async fn watch(dir: &Path, screen: &Screen, quiet: Duration) -> anyhow::Result<()> {
    let marker = dir.join(MARKER);
    let api_drop_marker = dir.join(API_DROP_MARKER);
    let quiet = u64::try_from(quiet.as_nanos()).unwrap_or(u64::MAX);
    let api_drop_quiet = u64::try_from(API_DROP_QUIET.as_nanos()).unwrap_or(u64::MAX);
    let mut shown: Option<ScreenPrompt> = None;
    let mut api_drop_shown: Option<ApiDrop> = None;
    // The last screen read, and what it looked like: an idle TUI's screen
    // is read once, not twice a second for as long as it stays idle.
    let mut looked: Option<(u64, bool, Option<u64>)> = None;
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let since = screen.last_output();
        let elapsed = observed_at().saturating_sub(since);
        let program = screen.program();
        let blocked = program.filter(|report| report.state == Program::Blocked);
        let working = program.is_some_and(|report| report.state == Program::Working);

        let inspect = |looked: &mut Option<(u64, bool, Option<u64>)>| -> (bool, Option<u64>) {
            // Before the rows: a change in between is seen at the next tick.
            let revision = screen.revision();
            match *looked {
                Some((at, prompt, drop)) if at == revision => (prompt, drop),
                _ => {
                    let rows = screen.rows();
                    let prompt = looks_like_prompt(&rows);
                    let drop = if prompt {
                        None
                    } else {
                        looks_like_api_drop(&rows)
                    };
                    *looked = Some((revision, prompt, drop));
                    (prompt, drop)
                }
            }
        };

        let now = if let Some(report) = blocked {
            shown.or(Some(ScreenPrompt { since: report.at }))
        } else if (shown.is_some() || elapsed >= quiet) && inspect(&mut looked).0 {
            shown.or(Some(ScreenPrompt { since }))
        } else {
            None
        };
        if now != shown {
            match write_marker(&marker, now.as_ref()) {
                Ok(()) => shown = now,
                Err(error) => tracing::warn!(%error, "recording a prompt on the hosted screen"),
            }
        }

        let drop_now = if now.is_some() || blocked.is_some() || working {
            None
        } else if api_drop_shown.is_some() || elapsed >= api_drop_quiet {
            inspect(&mut looked)
                .1
                .map(|fingerprint| match api_drop_shown {
                    Some(prev) if prev.fingerprint == fingerprint => prev,
                    _ => ApiDrop { since, fingerprint },
                })
        } else {
            None
        };
        if drop_now != api_drop_shown {
            match write_marker(&api_drop_marker, drop_now.as_ref()) {
                Ok(()) => api_drop_shown = drop_now,
                Err(error) => {
                    tracing::warn!(%error, "recording an API disconnect on the hosted screen")
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(rows: &[&str]) -> Vec<String> {
        let mut screen = vec![String::new(); 24 - rows.len().min(24)];
        screen.extend(rows.iter().map(|r| (*r).to_owned()));
        screen
    }

    #[test]
    fn a_question_with_long_descriptions_may_be_a_choice() {
        // Options spread out by descriptions an agent wrote: too far apart
        // for a menu, near enough to hold a typed Enter back.
        let rows = screen(&[
            "Which approach should I take?",
            "❯ 1. Rewrite the parser",
            "     Replace the hand-written parser with a generated one,",
            "     which touches every caller of the tokenizer and needs",
            "     a migration of the stored fixtures, plus a review of",
            "     the error messages users see today.",
            "  2. Patch the bug",
            "Enter to select · Esc to cancel",
        ]);
        assert!(!looks_like_choice(&rows));
        assert!(may_be_choice(&rows));
        // A person's earlier message that starts with a number is not one.
        assert!(!may_be_choice(&screen(&[
            "> 1. fix the build first",
            "",
            "Done. The build passes now.",
            "",
            "❯ ",
        ])));
    }

    #[test]
    fn a_dismissible_overlay_waits_for_input() {
        let rows = screen(&[
            "│ New features │",
            "│ Esc to dismiss │",
            "╰────────────────╯",
        ]);
        assert!(looks_like_prompt(&rows));
        assert_eq!(
            permission_key(&rows, PermissionChoice::Once),
            Err(NoChoice::NotShown)
        );
        assert!(!looks_like_prompt(&screen(&[
            "Esc to dismiss",
            "› Type your prompt"
        ])));
    }

    #[test]
    fn the_menus_runtimes_draw_are_choices() {
        // Codex, at startup after `setup install` changed its hooks.
        assert!(looks_like_choice(&screen(&[
            "  Hooks need review",
            "  3 hooks are new or changed.",
            "",
            "› 1. Review hooks",
            "  2. Trust all and continue",
            "  3. Continue without them",
            "",
            "  Press enter to confirm or esc to go back",
        ])));
        // Claude Code (older numbered trust dialog).
        assert!(looks_like_choice(&screen(&[
            " Do you trust the files in this folder?",
            " ❯ 1. Yes, proceed",
            "   2. No, exit",
            "",
            " Enter to confirm · Esc to cancel",
        ])));
        // Claude Code (newer unnumbered "Quick safety check" trust dialog).
        assert!(looks_like_choice(&screen(&[
            " Quick safety check: Is this a project you created or one you trust?",
            "",
            " ❯ No, exit",
            "   Yes, I trust this folder",
            "",
            " enter to confirm · esc to cancel",
        ])));
        // The selection need not be on the first option.
        assert!(looks_like_choice(&screen(
            &["   1) Keep", " > 2) Replace",]
        )));
        // Drawn at the top of a screen otherwise blank.
        let mut top = vec!["› 1. Yes".to_owned(), "  2. No".to_owned()];
        top.extend(std::iter::repeat_n(String::new(), 40));
        assert!(looks_like_choice(&top));
    }

    #[test]
    fn prose_and_idle_prompts_are_not() {
        // An answer with a numbered list, then the idle input.
        assert!(!looks_like_choice(&screen(&[
            "Here is the plan:",
            "1. Read the code",
            "2. Fix the bug",
            "3. Add a test",
            "",
            "────────────────",
            "> ",
            "────────────────",
        ])));
        // A selection glyph but only one option, or out of order.
        assert!(!looks_like_choice(&screen(&["› 1. Only"])));
        assert!(!looks_like_choice(&screen(&["› 2. Two", "  1. One"])));
        // Options too far apart to be one menu.
        assert!(!looks_like_choice(&screen(&[
            "› 1. One",
            "",
            "",
            "",
            "",
            "",
            "  2. Two",
        ])));
        // A version number is not an option.
        assert!(!looks_like_choice(&screen(&["› 1.2.3", "  2.0.0"])));
        // A menu scrolled far above the bottom is not waiting.
        let mut old = vec!["› 1. Yes".to_owned(), "  2. No".to_owned()];
        old.extend(std::iter::repeat_n("output".to_owned(), BOTTOM_ROWS));
        assert!(!looks_like_choice(&old));
    }

    /// Claude Code 2.x, a Bash permission dialog.
    const BASH_DIALOG: &[&str] = &[
        " Bash command",
        "",
        "   cargo test",
        "   Run the tests",
        "",
        " Do you want to proceed?",
        " ❯ 1. Yes",
        "   2. Yes, and don't ask again for cargo test commands in /work",
        "   3. No, and tell Claude what to do differently (esc)",
    ];

    #[test]
    fn claude_permission_dialogs_are_answered_by_their_option_number() {
        let rows = screen(BASH_DIALOG);
        assert_eq!(permission_key(&rows, PermissionChoice::Once), Ok('1'));
        assert_eq!(permission_key(&rows, PermissionChoice::Always), Ok('2'));
        assert_eq!(permission_key(&rows, PermissionChoice::Deny), Ok('3'));
        // An edit dialog drawn in a box; the selection moved.
        let boxed = screen(&[
            "│ Do you want to make this edit to main.rs?                  │",
            "│   1. Yes                                                   │",
            "│ ❯ 2. Yes, allow all edits during this session (shift+tab) │",
            "│   3. No, and tell Claude what to do differently (esc)      │",
        ]);
        assert_eq!(permission_key(&boxed, PermissionChoice::Always), Ok('2'));
        assert_eq!(permission_key(&boxed, PermissionChoice::Deny), Ok('3'));
        // Without an "always" option, only that choice is refused.
        let two = screen(&[" Do you want to proceed?", " ❯ 1. Yes", "   2. No"]);
        assert_eq!(permission_key(&two, PermissionChoice::Deny), Ok('2'));
        assert_eq!(
            permission_key(&two, PermissionChoice::Always),
            Err(NoChoice::NoOption)
        );
    }

    #[test]
    fn other_menus_are_not_permission_dialogs() {
        // The trust question at startup has a Yes, but its options are not
        // a permission dialog's.
        let trust = screen(&[
            " Do you trust the files in this folder?",
            " ❯ 1. Yes, proceed",
            "   2. No, exit",
        ]);
        assert_eq!(
            permission_key(&trust, PermissionChoice::Once),
            Err(NoChoice::NotShown)
        );
        let hooks = screen(&[
            "› 1. Review hooks",
            "  2. Trust all and continue",
            "  3. Continue without them",
        ]);
        assert_eq!(
            permission_key(&hooks, PermissionChoice::Deny),
            Err(NoChoice::NotShown)
        );
        // An idle prompt, and a dialog scrolled away.
        assert_eq!(
            permission_key(&screen(&["> "]), PermissionChoice::Once),
            Err(NoChoice::NotShown)
        );
        let mut old = screen(BASH_DIALOG);
        old.extend(std::iter::repeat_n("output".to_owned(), BOTTOM_ROWS));
        assert_eq!(
            permission_key(&old, PermissionChoice::Once),
            Err(NoChoice::NotShown)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_program_that_says_it_is_blocked_needs_no_quiet_or_menu() {
        let dir = tempfile::tempdir().unwrap();
        let screen = Screen::new(24, 80);
        screen.output(b"Allow this edit?");
        let marker = dir.path().join(MARKER);
        let watching = watch(dir.path(), &screen, QUIET);
        tokio::pin!(watching);
        screen.report_program(Some(Program::Blocked));
        let at = screen.program().unwrap().at;
        tokio::select! {
            _ = &mut watching => unreachable!(),
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        let prompt: ScreenPrompt =
            serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(prompt.since, at);
        // Back at work: the wait is over, though nothing was redrawn.
        screen.report_program(Some(Program::Working));
        tokio::select! {
            _ = &mut watching => unreachable!(),
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        assert!(!marker.exists());
    }

    #[tokio::test(start_paused = true)]
    async fn the_marker_is_kept_while_a_quiet_screen_shows_a_choice() {
        // Paused time drives the ticks; the quiet is measured on the
        // monotonic clock, so it is faked by an old last output.
        let dir = tempfile::tempdir().unwrap();
        let screen = Screen::new(24, 80);
        screen.output(b"\x1b[20;1H\xe2\x80\xba 1. Yes\r\n  2. No");
        let marker = dir.path().join(MARKER);
        let watching = watch(dir.path(), &screen, QUIET);
        tokio::pin!(watching);
        tokio::select! {
            _ = &mut watching => unreachable!(),
            () = tokio::time::sleep(Duration::from_secs(3)) => {}
        }
        // Just written: not quiet yet.
        assert!(!marker.exists());
        screen.set_last_output(observed_at().saturating_sub(QUIET.as_nanos() as u64 + 1));
        tokio::select! {
            _ = &mut watching => unreachable!(),
            () = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
        let prompt: ScreenPrompt =
            serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(prompt.since, screen.last_output());
        // A repaint with the same choices keeps the original notice.
        screen.output(b"\x1b[20;1H  1. Yes\r\n\xe2\x80\xba 2. No");
        tokio::select! {
            _ = &mut watching => unreachable!(),
            () = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
        let redrawn: ScreenPrompt =
            serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(redrawn, prompt);
        // The choices disappear: the wait is over.
        screen.output(b"\x1b[2J");
        tokio::select! {
            _ = &mut watching => unreachable!(),
            () = tokio::time::sleep(Duration::from_secs(2)) => {}
        }
        assert!(!marker.exists());
    }

    #[test]
    fn login_timeout_banner_is_detected_as_a_prompt() {
        let rows = vec![
            "Working on request #1031".to_owned(),
            "∷ Login reached its time limit · Please run /login".to_owned(),
            "".to_owned(),
        ];
        assert!(looks_like_auth_prompt(&rows));
        assert!(looks_like_prompt(&rows));

        let expired = vec!["Error: OAuth token has expired".to_owned()];
        assert!(looks_like_prompt(&expired));

        let normal = vec!["Updated the login handler in auth.rs".to_owned()];
        assert!(!looks_like_auth_prompt(&normal));
        assert!(!looks_like_prompt(&normal));
    }

    #[test]
    fn transient_claude_api_drops_are_detected_and_prose_is_ignored() {
        // Exact Claude Code mid-response disconnect above idle prompt chrome.
        let mid_response = screen(&[
            "⏺ I will update the handler now and verify all call sites.",
            "  ⎿  API Error: Connection lost mid-response. The response above may be incomplete.",
            "",
            "────────────────────────────────────────────────────────",
            "❯ ",
            "────────────────────────────────────────────────────────",
            "  ⏵⏵ accept edits on (shift+tab to cycle)",
        ]);
        assert!(looks_like_api_drop(&mid_response).is_some());

        // Wrapped across two lines in a narrower terminal.
        let wrapped = screen(&[
            "  ⎿ API Error: Connection lost mid-response.",
            "     The response above may be incomplete.",
            "",
            "❯ ",
        ]);
        assert!(looks_like_api_drop(&wrapped).is_some());

        // Other real transient Claude server errors.
        let econnreset = screen(&[
            "  ⎿  API Error: Connection dropped (ECONNRESET). A VPN, firewall, or security software can cause this.",
            "❯ ",
        ]);
        assert!(looks_like_api_drop(&econnreset).is_some());

        let stopped = screen(&[
            "  ⎿  API Error: The response stopped arriving. The response above may be incomplete.",
            "❯ ",
        ]);
        assert!(looks_like_api_drop(&stopped).is_some());

        // Non-transient auth / rate-limit / billing errors must NOT match.
        let rate_limit = screen(&[
            "  ⎿  API Error: 429 rate_limit_error: You've hit your 5-hour limit",
            "❯ ",
        ]);
        assert_eq!(looks_like_api_drop(&rate_limit), None);

        let auth = screen(&[
            "  ⎿  API Error: 401 authentication_error · Please run /login",
            "❯ ",
        ]);
        assert_eq!(looks_like_api_drop(&auth), None);

        let billing = screen(&["  ⎿  API Error: 400 credit balance is too low", "❯ "]);
        assert_eq!(looks_like_api_drop(&billing), None);

        // Prose or code discussing the error string must NOT match.
        let prose = screen(&[
            "⏺ We handle `API Error: Connection lost mid-response.` in prompt.rs.",
            "  All unit tests pass.",
            "❯ ",
        ]);
        assert_eq!(looks_like_api_drop(&prose), None);

        // An earlier API error followed by a newer assistant reply must NOT match.
        let recovered = screen(&[
            "  ⎿  API Error: Connection lost mid-response. The response above may be incomplete.",
            "⏺ Continuing from where I left off: everything is now committed.",
            "❯ ",
        ]);
        assert_eq!(looks_like_api_drop(&recovered), None);

        // If a choice menu is shown below the error, prompt detection wins.
        let with_menu = screen(&[
            "  ⎿  API Error: Connection lost mid-response. The response above may be incomplete.",
            " ❯ 1. Yes",
            "   2. No",
        ]);
        assert_eq!(looks_like_api_drop(&with_menu), None);
    }

    #[tokio::test(start_paused = true)]
    async fn api_drop_marker_is_recorded_when_quiet_and_cleared_when_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let screen = Screen::new(24, 80);
        screen.output(
            b"\x1b[18;1H  \xe2\x8e\xbf  API Error: Connection lost mid-response. The response above may be incomplete.\r\n\xe2\x9d\xaf ",
        );
        let marker = dir.path().join(API_DROP_MARKER);
        let watching = watch(dir.path(), &screen, QUIET);
        tokio::pin!(watching);

        // Not quiet yet.
        tokio::select! {
            _ = &mut watching => unreachable!(),
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        assert!(!marker.exists());

        // Past API_DROP_QUIET: marker is written.
        screen.set_last_output(observed_at().saturating_sub(API_DROP_QUIET.as_nanos() as u64 + 1));
        tokio::select! {
            _ = &mut watching => unreachable!(),
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        let drop: ApiDrop = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
        assert_eq!(drop.since, screen.last_output());

        // Screen clears / resumes: marker is removed.
        screen.output(b"\x1b[2J\x1b[1;1HWorking...");
        tokio::select! {
            _ = &mut watching => unreachable!(),
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        assert!(!marker.exists());
    }
}
