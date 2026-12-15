//! Fold observations on one session incarnation. All times are Unix milliseconds.

use crate::ipc::{AttentionTier, SessionActivity};

pub(crate) const DONE_DEBOUNCE: i64 = 1_500;
const FRESH: i64 = 120_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Hook {
    Ready,
    Working,
    Stopped,
    Conflicting,
}

pub(crate) use senate_host::terminal::{Program, ProgramReport};

fn evidence(program: Program, at: i64) -> Evidence {
    match program {
        Program::Working => Evidence::Working(at),
        Program::Idle => Evidence::Idle(at),
        // An error ends the turn: it is a completion the person has
        // not seen yet, and the TUI is back at its prompt.
        Program::Done | Program::Error => Evidence::Completed(at),
        Program::Blocked => Evidence::Prompt(at),
    }
}
#[derive(Clone, Copy, Default)]
pub(crate) struct History {
    pub hook: Option<(Hook, i64)>,
    pub read_at: Option<i64>,
    pub completed_at: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Evidence {
    Inactive,
    Prompt(i64),
    Working(i64),
    Idle(i64),
    Completed(i64),
    Unverifiable,
}

impl Evidence {
    pub fn attention(self, read_at: Option<i64>) -> (AttentionTier, Option<i64>) {
        use AttentionTier as T;
        match self {
            Self::Inactive => (T::Inactive, None),
            Self::Prompt(at) => (T::NeedsYou, Some(at)),
            Self::Working(at) => (T::Working, Some(at)),
            Self::Completed(at) if read_at.is_none_or(|read| read < at) => {
                (T::DoneUnread, Some(at))
            }
            Self::Idle(at) | Self::Completed(at) => (T::Idle, Some(at)),
            // The five-tier queue has a neutral bucket. No time or verified
            // runtime activity is asserted for an unknown state.
            Self::Unverifiable => (T::Idle, None),
        }
    }

    pub fn activity(self) -> Option<SessionActivity> {
        match self {
            Self::Prompt(_) => Some(SessionActivity::Prompt),
            Self::Working(_) => Some(SessionActivity::Active),
            Self::Completed(_) | Self::Idle(_) => Some(SessionActivity::Idle),
            Self::Inactive | Self::Unverifiable => None,
        }
    }
}

/// What is observed of a session now, beside its recorded [`History`]:
/// whether it runs, and when it last prompted, reported, took input,
/// wrote output, and was viewed.
pub struct Signals {
    pub running: bool,
    pub prompt: Option<i64>,
    pub program: Option<(Program, i64)>,
    pub input: Option<i64>,
    pub output: Option<i64>,
    pub view: Option<i64>,
}

impl History {
    pub fn project(self, now: i64, signals: Signals) -> (Evidence, AttentionTier, Option<i64>) {
        let Signals {
            running,
            prompt,
            program,
            input,
            output,
            view,
        } = signals;
        // Once a viewer has resumed interacting and the terminal answered,
        // a stop hook for the previous turn cannot describe the new turn.
        let hook = self.hook.filter(|&(kind, at)| {
            matches!(kind, Hook::Working | Hook::Conflicting)
                || !input
                    .zip(output)
                    .is_some_and(|(typed, wrote)| typed > at && wrote >= typed)
        });
        let evidence = fold(now, running, prompt, hook, program, output);
        let read = self.read_at.max(view);
        let attention = if evidence == Evidence::Unverifiable {
            let completion = self.completed_at.max(
                hook.and_then(|(kind, at)| (kind == Hook::Stopped && at <= now).then_some(at)),
            );
            completion
                .filter(|&at| read.is_none_or(|read| read < at))
                .map_or((AttentionTier::Idle, None), |at| {
                    (AttentionTier::DoneUnread, Some(at))
                })
        } else {
            evidence.attention(read)
        };
        (evidence, attention.0, attention.1)
    }
}

/// Precedence: a known prompt, then a fresh hook, then what the program
/// says of itself, then when its TUI last wrote. A program's report later
/// than a fresh hook overrides it only where the hook cannot speak: a
/// stall for a person or an error, or after a ready or ambiguous hook.
pub(crate) fn fold(
    now: i64,
    running: bool,
    prompt: Option<i64>,
    hook: Option<(Hook, i64)>,
    program: Option<(Program, i64)>,
    output: Option<i64>,
) -> Evidence {
    if !running {
        return Evidence::Inactive;
    }
    if let Some(at) = prompt {
        return Evidence::Prompt(at);
    }
    let program = program.filter(|&(_, at)| at <= now);
    let age = |at| now.saturating_sub(at);
    if let Some((signal, at)) = hook {
        if at > now {
            return Evidence::Unverifiable;
        }
        if age(at) <= FRESH && !(signal == Hook::Ready && output.is_some_and(|wrote| wrote > at)) {
            if let Some((state, since)) = program
                && since > at
                && (matches!(state, Program::Blocked | Program::Error)
                    || matches!(signal, Hook::Ready | Hook::Conflicting))
            {
                return evidence(state, since);
            }
            return match signal {
                Hook::Working => Evidence::Working(at),
                Hook::Ready => Evidence::Idle(at),
                Hook::Conflicting => Evidence::Unverifiable,
                Hook::Stopped if age(at) < DONE_DEBOUNCE => Evidence::Working(at),
                Hook::Stopped => Evidence::Completed(at),
            };
        }
    }
    // A program that reports its state is believed over its screen.
    if let Some((state, since)) = program {
        return evidence(state, since);
    }
    if let Some(at) = output.filter(|at| hook.is_none_or(|(_, hook_at)| *at > hook_at)) {
        return match age(at) {
            0..DONE_DEBOUNCE => Evidence::Working(at),
            DONE_DEBOUNCE..=FRESH => Evidence::Completed(at),
            _ => Evidence::Unverifiable,
        };
    }
    Evidence::Unverifiable
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ambiguous_hooks_cannot_claim_a_turn_or_a_completion() {
        assert_eq!(
            fold(
                9000,
                true,
                None,
                Some((Hook::Conflicting, 8900)),
                None,
                Some(9000)
            ),
            Evidence::Unverifiable
        );
    }

    #[test]
    fn unseen_completion_survives_signal_expiry_and_reading_is_monotonic() {
        let history = History {
            completed_at: Some(20),
            ..Default::default()
        };
        assert_eq!(
            history.project(
                FRESH + 21,
                Signals {
                    running: true,
                    prompt: None,
                    program: None,
                    input: None,
                    output: Some(20),
                    view: None
                }
            ),
            (Evidence::Unverifiable, AttentionTier::DoneUnread, Some(20))
        );
        assert_eq!(
            history.project(
                FRESH + 21,
                Signals {
                    running: true,
                    prompt: None,
                    program: None,
                    input: None,
                    output: Some(20),
                    view: Some(20)
                }
            ),
            (Evidence::Unverifiable, AttentionTier::Idle, None)
        );
    }
    #[test]
    fn sources_and_completion_boundary() {
        let now = 200_000;
        let working = Some((Hook::Working, now - 100));
        assert_eq!(
            fold(now, false, Some(1), working, None, None),
            Evidence::Inactive
        );
        assert_eq!(
            fold(now, true, Some(1), working, None, None),
            Evidence::Prompt(1)
        );
        assert_eq!(
            fold(now, true, None, working, None, Some(now - 9000)),
            Evidence::Working(now - 100)
        );
        let stop = Some((Hook::Stopped, now - 1500));
        assert_eq!(
            fold(now - 1, true, None, stop, None, Some(now - 1)),
            Evidence::Working(now - 1500)
        );
        assert_eq!(
            fold(now, true, None, stop, None, Some(now)),
            Evidence::Completed(now - 1500)
        );
        assert_eq!(
            fold(now, true, None, Some((Hook::Working, 1)), None, Some(now)),
            Evidence::Working(now)
        );
        for output in [None, Some(1), Some(now + 1)] {
            assert_eq!(
                fold(now, true, None, None, None, output),
                Evidence::Unverifiable
            );
        }
        assert_eq!(
            fold(
                now,
                true,
                None,
                Some((Hook::Working, now + 1)),
                None,
                Some(now)
            ),
            Evidence::Unverifiable
        );
        let done = fold(now, true, None, None, None, Some(now - 1500));
        assert_eq!(done.attention(None).0, AttentionTier::DoneUnread);
        assert_eq!(done.attention(Some(now - 1500)).0, AttentionTier::Idle);
        assert_eq!(
            fold(now, true, None, Some((Hook::Working, now)), None, None),
            Evidence::Working(now)
        );
    }

    #[test]
    fn a_program_report_is_believed_over_its_screen_and_where_hooks_are_silent() {
        let now = 200_000;
        let report = |state| Some((state, now - 5_000));
        // Without a fresh hook, the report wins over output timing.
        for (state, evidence) in [
            (Program::Working, Evidence::Working(now - 5_000)),
            (Program::Idle, Evidence::Idle(now - 5_000)),
            (Program::Done, Evidence::Completed(now - 5_000)),
            (Program::Error, Evidence::Completed(now - 5_000)),
            (Program::Blocked, Evidence::Prompt(now - 5_000)),
        ] {
            assert_eq!(
                fold(now, true, None, None, report(state), Some(now)),
                evidence
            );
        }
        // A known prompt and a stopped host still come first.
        assert_eq!(
            fold(now, true, Some(7), None, report(Program::Working), None),
            Evidence::Prompt(7)
        );
        assert_eq!(
            fold(now, false, None, None, report(Program::Working), None),
            Evidence::Inactive
        );
        // A fresh working hook stays primary over a later idle or done...
        let working = Some((Hook::Working, now - 10_000));
        for state in [Program::Idle, Program::Done, Program::Working] {
            assert_eq!(
                fold(now, true, None, working, report(state), None),
                Evidence::Working(now - 10_000)
            );
        }
        // ...but not over a later stall or error, which hooks cannot tell.
        assert_eq!(
            fold(now, true, None, working, report(Program::Blocked), None),
            Evidence::Prompt(now - 5_000)
        );
        assert_eq!(
            fold(now, true, None, working, report(Program::Error), None),
            Evidence::Completed(now - 5_000)
        );
        // A report older than the hook says nothing over it.
        assert_eq!(
            fold(
                now,
                true,
                None,
                working,
                Some((Program::Blocked, now - 20_000)),
                None
            ),
            Evidence::Working(now - 10_000)
        );
        // After a ready or ambiguous hook, the later report decides.
        for hook in [Hook::Ready, Hook::Conflicting] {
            assert_eq!(
                fold(
                    now,
                    true,
                    None,
                    Some((hook, now - 10_000)),
                    report(Program::Working),
                    None
                ),
                Evidence::Working(now - 5_000)
            );
        }
        // A report from the future is not believed.
        assert_eq!(
            fold(
                now,
                true,
                None,
                None,
                Some((Program::Working, now + 1)),
                None
            ),
            Evidence::Unverifiable
        );
    }
}
