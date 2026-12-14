//! Everything the Speaker says, in one place, in each [`Locale`].
//!
//! Rendering is a pure function of its inputs, so a restart that replays a
//! post sends byte-identical markdown under the same `operation_id` and the
//! chat surface answers `duplicate` instead of `operation_conflict`.
//!
//! Who wrote something is never part of a stored body: a copy is headed by
//! the event's byline ([`Event::byline`]), and every id in text is a
//! bracketed mention ([`Address::in_text`]).

use std::fmt::Write as _;

use senate_core::{
    Address, AgentPresence, AnnouncementSection, Brief, Card, CheckpointPayload, CommitteeId,
    Event, Kind, Locale, Name, OutputLevel, PresencePayload, PresenceState, Roster, SenatorName,
    Seq, StatusPayload, StatusState, ThreadSummary, TriagePayload, TriageVerdict,
};

use crate::syntax::usage;

mod work;
pub(crate) use work::*;
mod route;
pub(crate) use route::*;
mod direct;
pub(crate) use direct::*;

/// Bodies longer than this are cut on the chat surface; the log keeps them
/// whole.
const MAX_BODY_CHARS: usize = 3_000;
/// The brief as one chat reply: well inside a message's limits, short enough
/// to read in a chat.
pub(crate) const MAX_BRIEF_CHARS: usize = 3_000;
/// One decision or question in the brief reply.
const BRIEF_ITEM_CHARS: usize = 200;
/// Lines of the brief's top, and characters per line.
const TOP_LINES: usize = 3;
const TOP_LINE_CHARS: usize = 120;

// ----- small pieces ----------------------------------------------------------

/// Items of a list in running text: `a、b` / `a, b`.
fn join(l: Locale, items: impl IntoIterator<Item = String>) -> String {
    items
        .into_iter()
        .collect::<Vec<_>>()
        .join(l.pick("、", ", "))
}

/// Addresses as mentions in running text.
fn mentions(l: Locale, to: &[Address]) -> String {
    join(l, to.iter().map(Address::in_text))
}

/// A child Senate's seat as people are shown it: its alias there with the
/// child's name, `refund-dev（carol-desk）` / `refund-dev (carol-desk)`.
pub(crate) fn child_seat_name(l: Locale, alias: impl std::fmt::Display, child: &Name) -> String {
    match l {
        Locale::Zh => format!("{alias}（{child}）"),
        Locale::En => format!("{alias} ({child})"),
    }
}

/// Workspace hints come from a bridge, not the roster. Keep them short
/// and out of mention, control and Markdown syntax.
fn workspace_label(dir: Option<&str>, branch: Option<&str>) -> Option<String> {
    let clean = |value: &str| {
        let text: String = value
            .chars()
            .take(64)
            .map(|c| {
                if c.is_alphanumeric() || matches!(c, '-' | '.' | '_' | '/') {
                    c
                } else {
                    ' '
                }
            })
            .collect();
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        (!text.is_empty()).then_some(text)
    };
    match (dir.and_then(clean), branch.and_then(clean)) {
        (Some(dir), Some(branch)) => Some(format!("{dir} ({branch})")),
        (dir, branch) => dir.or(branch),
    }
}

pub(crate) fn child_label(seat: &senate_core::ChildSeat) -> Option<String> {
    if let Some(alias) = &seat.alias {
        return Some(alias.to_string());
    }
    if !seat.senator.is_session_name() {
        return None;
    }
    workspace_label(seat.dir.as_deref(), seat.branch.as_deref())
}

/// What the Speaker knows of how people are shown a seat: the aliases
/// here, the seats child Senates declare with theirs, and what the roster's
/// people are called. Unaliased sessions prefer live workspace hints.
#[derive(Clone, Copy)]
pub(crate) struct SeatNames<'a> {
    pub aliases: &'a senate_core::alias::CommitteeAliases,
    pub presence: Option<(&'a CommitteeId, &'a [AgentPresence])>,
    pub children: &'a [senate_core::ChildSenate],
    pub roster: &'a Roster,
}

impl<'a> SeatNames<'a> {
    pub(crate) fn with_presence(
        mut self,
        committee: &'a CommitteeId,
        agents: &'a [AgentPresence],
    ) -> Self {
        self.presence = Some((committee, agents));
        self
    }

    /// What people in a chat call the principal `handle`, when the roster
    /// gives a name other than its handle ([`Principal::display_name`]):
    /// `魏德宏` for `weidehong`.
    ///
    /// [`Principal::display_name`]: senate_core::Principal::display_name
    pub(crate) fn person(&self, handle: &Name) -> Option<&str> {
        self.roster
            .principal(handle)
            .and_then(senate_core::Principal::display_name)
    }

    /// `text` as a chat shows it on `committee`:
    /// - `[senator::<person>]` with a roster display name becomes that plain
    ///   name (`魏德宏`),
    /// - `[senator::<agent>]` becomes its readable local form on `committee`
    ///   (alias mention, `owner·runtime`, or short session id — never a raw
    ///   UUID primary name),
    /// - `[speaker::<agent>]` becomes `[speaker::<readable>]`.
    ///
    /// Inside code (inline backticks or fenced code blocks) a mention stays
    /// as written so it can be copied verbatim.
    pub(crate) fn display(&self, committee: Option<&CommitteeId>, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut start = 0;
        for found in senate_core::Mention::scan(text) {
            if in_code(text, found.range.start) {
                continue;
            }
            let shown = match &found.mention {
                senate_core::Mention::Senator(senator) => {
                    if let Some(name) = self.person(senator.name()) {
                        name.to_owned()
                    } else if !self.roster.is_person(senator) {
                        match committee {
                            Some(c) => self.local(c, &Address::senator(senator)),
                            None => self.local_any(senator),
                        }
                    } else {
                        continue;
                    }
                }
                senate_core::Mention::SpeakerFor(agent) => {
                    let name = match committee {
                        Some(c) => self.agent(c, agent),
                        None => self.aliases.display_name(None, agent),
                    };
                    format!("[speaker::{name}]")
                }
                _ => continue,
            };
            if shown == text[found.range.clone()] {
                continue;
            }
            out.push_str(&text[start..found.range.start]);
            out.push_str(&shown);
            start = found.range.end;
        }
        if start == 0 {
            return text.to_owned();
        }
        out.push_str(&text[start..]);
        out
    }

    /// `text` as a chat shows it without a committee context (people by
    /// display name, agents by unambiguous alias or short session id).
    #[cfg(test)]
    pub(crate) fn people(&self, text: &str) -> String {
        self.display(None, text)
    }

    fn local_any(&self, agent: &SenatorName) -> String {
        let shown = self.aliases.display_name(None, agent);
        if shown == agent.as_str() {
            Address::senator(agent).in_text()
        } else {
            shown
                .parse::<SenatorName>()
                .map_or_else(|_| shown.clone(), |name| senator(&name))
        }
    }

    /// A seat as plain text on a card, never a raw session id: a person by
    /// the name the roster gives (else their handle), an agent by its
    /// alias on `committee` (else its short name, `codex-01a25e6c`).
    pub(crate) fn plain(&self, committee: &CommitteeId, address: &Address) -> String {
        match address {
            Address::Senator(senator) if self.roster.is_person(senator) => {
                self.person_or_handle(senator.name())
            }
            Address::Senator(agent) => self.agent(committee, agent),
            Address::Speaker => "Speaker".to_owned(),
            other => other.in_text(),
        }
    }

    /// An agent as people are shown it on `committee`: its alias there;
    /// else its workspace when known. For a session seat (`codex-01a25e07-…`) whose owner the roster
    /// knows, that person with the runtime (`谭淼清·codex`), with the
    /// short id after it when that person has several such seats
    /// (`谭淼清·codex(01a25e07)`); else its short name.
    pub(crate) fn agent(&self, committee: &CommitteeId, agent: &SenatorName) -> String {
        self.owned(committee, agent)
            .unwrap_or_else(|| self.aliases.display_name(Some(committee), agent))
    }

    /// [`Self::agent`]'s owner label, when it applies.
    fn owned(&self, committee: &CommitteeId, agent: &SenatorName) -> Option<String> {
        if self.aliases.alias_of(committee, agent).is_none()
            && !self.roster.is_person(agent)
            && agent.is_session_name()
            && let Some((here, agents)) = self.presence
            && here == committee
            && let Some(p) = agents.iter().find(|p| p.agent == *agent)
            && let Some(label) = workspace_label(p.dir.as_deref(), p.branch.as_deref())
        {
            let owner = self
                .roster
                .owner_of(agent)
                .map(|o| self.person_or_handle(o));
            return Some(match owner {
                Some(owner) => format!("{label} · {owner}"),
                None => format!("{label} · {}", senate_core::alias::short_name(agent)),
            });
        }
        let (runtime, id) = self.unaliased_session(committee, agent)?;
        let owner = self.roster.owner_of(agent)?;
        let siblings = self
            .roster
            .seated()
            .iter()
            .filter(|seat| seat.owner.as_ref() == Some(owner))
            .filter_map(|seat| self.unaliased_session(committee, &seat.name))
            .filter(|(other, _)| *other == runtime)
            .count();
        let person = self.person_or_handle(owner);
        Some(if siblings > 1 {
            format!("{person}·{runtime}({id})")
        } else {
            format!("{person}·{runtime}")
        })
    }

    /// The runtime and short id of a session seat with no alias on
    /// `committee`: `("codex", "01a25e07")`.
    fn unaliased_session(
        &self,
        committee: &CommitteeId,
        agent: &SenatorName,
    ) -> Option<(String, String)> {
        if self.aliases.alias_of(committee, agent).is_some() {
            return None;
        }
        let short = senate_core::alias::short_name(agent);
        if short == agent.as_str() {
            return None;
        }
        let (runtime, id) = short.split_once('-')?;
        Some((runtime.to_owned(), id.to_owned()))
    }

    /// A person as plain text: their display name, else their handle.
    pub(crate) fn person_or_handle(&self, handle: &Name) -> String {
        self.person(handle)
            .map_or_else(|| handle.to_string(), str::to_owned)
    }

    /// A card as a chat shows it on `committee` ([`Self::display`]).
    pub(crate) fn display_card(&self, committee: Option<&CommitteeId>, card: &Card) -> Card {
        Card {
            title: self.display(committee, &card.title),
            markdown: self.display(committee, &card.markdown),
            steps: card
                .steps
                .iter()
                .map(|step| senate_core::Step {
                    label: self.display(committee, &step.label),
                    ..step.clone()
                })
                .collect(),
            ..card.clone()
        }
    }

    /// A card as a chat shows it without a committee context ([`Self::people`]).
    #[cfg(test)]
    pub(crate) fn people_card(&self, card: &Card) -> Card {
        self.display_card(None, card)
    }

    /// The display names a line of an agent's body could pass a byline
    /// off with, now that a chat shows people by them ([`quoted`]).
    ///
    /// An agent shown by its owner (`alice·claude`, [`Self::agent`]) is a
    /// byline too, so the owner label of each seat's owner counts, even
    /// when the owner has no display name.
    fn spoofable(&self) -> Vec<String> {
        let owners = self
            .roster
            .seated()
            .iter()
            .filter_map(|seat| seat.owner.as_ref())
            .map(|owner| format!("{}·", self.person_or_handle(owner)));
        self.roster
            .principals()
            .iter()
            .filter_map(senate_core::Principal::display_name)
            .map(str::to_owned)
            .chain(owners)
            .map(|name| name.to_lowercase())
            .collect()
    }

    /// An agent here as people are shown it on `committee`: its alias
    /// there as a mention, else its id.
    pub(crate) fn local(&self, committee: &CommitteeId, address: &Address) -> String {
        let Some(agent) = address.as_senator() else {
            return address.in_text();
        };
        if let Some(owned) = self.owned(committee, agent) {
            // A person's name with a runtime is no senator name: plain text.
            return owned;
        }
        let shown = self.aliases.display_name(Some(committee), agent);
        if shown == agent.as_str() {
            address.in_text()
        } else {
            // Keep the mention syntax that chat surfaces use to pair an alias
            // with an address. Qualified aliases are written in display form.
            shown
                .parse::<SenatorName>()
                .map_or_else(|_| shown.clone(), |name| senator(&name))
        }
    }

    pub(crate) fn display_bylines(&self, text: &str, committee: &CommitteeId) -> String {
        // Preserve mention markup for ordinary identities and aliases so
        // the chat adapter can render them as mentions.
        let mut out = String::new();
        let mut start = 0;
        for found in senate_core::Mention::scan(text) {
            let shown = match &found.mention {
                senate_core::Mention::Senator(agent) => {
                    self.local(committee, &Address::senator(agent))
                }
                senate_core::Mention::SpeakerFor(agent) => {
                    let name = self.agent(committee, agent);
                    format!("[speaker::{name}]")
                }
                _ => continue,
            };
            out.push_str(&text[start..found.range.start]);
            out.push_str(&shown);
            start = found.range.end;
        }
        out.push_str(&text[start..]);
        out
    }

    /// A seat in a child Senate, when the child declares an alias for it.
    pub(crate) fn child(&self, l: Locale, seat: &senate_core::Locator) -> Option<String> {
        let child = seat.senate()?.name();
        let committee = seat.committee()?;
        let senator = seat.address().as_senator()?;
        let declared = self
            .children
            .iter()
            .find(|c| c.name == *child)?
            .seats
            .iter()
            .find(|s| s.committee == *committee && s.senator == *senator)?;
        Some(child_seat_name(l, child_label(declared)?, child))
    }

    /// A seat in a child Senate as people are shown it: [`Self::child`],
    /// else its id with the child's name.
    pub(crate) fn child_or_id(&self, l: Locale, seat: &senate_core::Locator) -> Option<String> {
        self.child(l, seat).or_else(|| {
            let child = seat.senate()?.name();
            Some(child_seat_name(
                l,
                senate_core::alias::short_name(seat.address().as_senator()?),
                child,
            ))
        })
    }

    pub(crate) fn recipients(&self, l: Locale, event: &Event) -> Vec<String> {
        let intended = senate_core::locator::intended(event);
        event
            .to
            .iter()
            .map(|address| {
                if let Address::Child { senate, committee } = address
                    && let Some(seat) = &intended
                    && seat.senate().is_some_and(|path| path.name() == senate)
                    && seat.committee() == Some(committee)
                {
                    return self.child(l, seat).unwrap_or_else(|| seat.in_text());
                }
                self.local(&event.committee, address)
            })
            .collect()
    }

    /// The seat of `child` that gave an answer coming up from that
    /// child's desk ([`meta::ANSWERED_BY`]), as people are shown it.
    fn answered_by(&self, l: Locale, child: &Name, event: &Event) -> Option<String> {
        let by = event.meta.get(senate_core::meta::ANSWERED_BY)?.as_str()?;
        let seat = by.parse::<senate_core::Locator>().ok()?;
        (seat.senate()?.name() == child).then(|| self.child_or_id(l, &seat))?
    }
}

/// Whether byte `at` of `text` lies inside code: after an odd number of
/// backticks (an inline span, or a fence, whose three count as one odd run).
fn in_code(text: &str, at: usize) -> bool {
    text[..at].bytes().filter(|b| *b == b'`').count() % 2 == 1
}

/// A senator (person or agent) as a mention: `[senator::claude]`.
fn senator(path: &SenatorName) -> String {
    Address::senator(path).in_text()
}

/// A person as a mention: `[senator::alice]`.
fn person(name: &Name) -> String {
    Address::senior(name).in_text()
}

/// `N events behind`, in words.
fn lag_words(l: Locale, lag: u64) -> String {
    match l {
        Locale::Zh => format!("落后 {lag} 条事件"),
        Locale::En if lag == 1 => "1 event behind".to_owned(),
        Locale::En => format!("{lag} events behind"),
    }
}

/// `3 more` after a cut list: `（还有 3 条）` / `(3 more)`.
fn more(l: Locale, n: usize) -> String {
    match l {
        Locale::Zh => format!("（还有 {n} 条）"),
        Locale::En => format!("({n} more)"),
    }
}

// ----- mirroring -------------------------------------------------------------

/// `已转给 [senator::claude]（seq 120）` /
/// `Passed to [senator::claude] (seq 120)`.
#[cfg(test)]
pub(crate) fn relay_ack(l: Locale, targets: &[Address], seq: Seq) -> String {
    relay_ack_to(l, &mentions(l, targets), seq)
}

fn relay_ack_to(l: Locale, whom: &str, seq: Seq) -> String {
    match l {
        Locale::Zh => format!("已转给 {whom}（seq {seq}）"),
        Locale::En => format!("Passed to {whom} (seq {seq})"),
    }
}

/// The hand-off line of an orchestration's later hop, under the person's
/// message: `继续跟进：已转给 [senator::codex]（seq 12）` and the Speaker's
/// one line on why.
pub(crate) fn orchestration_handoff(
    l: Locale,
    whom: &[String],
    seq: Seq,
    note: Option<&str>,
) -> String {
    let whom = join(l, whom.iter().cloned());
    let line = match l {
        Locale::Zh => format!("继续跟进：已转给 {whom}（seq {seq}）"),
        Locale::En => format!("Following up: passed to {whom} (seq {seq})"),
    };
    match note.map(str::trim).filter(|n| !n.is_empty()) {
        Some(note) => format!("{line}\n{note}"),
        None => line,
    }
}

/// An orchestration's close without the Brain's synthesis: each answer's
/// start, by who gave it (the answers themselves are in the thread).
pub(crate) fn orchestration_fallback(l: Locale, answered: &[(String, String)]) -> String {
    if answered.is_empty() {
        return l
            .pick("还没有收到任何席位的回复。", "No seat has answered yet.")
            .to_owned();
    }
    let lines: Vec<String> = answered
        .iter()
        .map(|(who, said)| format!("- {who}：{said}"))
        .collect();
    let lines = if l == Locale::En {
        lines
            .into_iter()
            .map(|line| line.replacen('：', ": ", 1))
            .collect()
    } else {
        lines
    };
    format!(
        "{}\n{}",
        l.pick(
            "汇总如下（完整回复见上方）：",
            "In short (full answers above):"
        ),
        lines.join("\n")
    )
}

/// An orchestration's closing post: the synthesis, and the seats still
/// owed an answer when it closed.
pub(crate) fn orchestration_conclusion(l: Locale, summary: &str, pending: &[String]) -> String {
    let summary = summary.trim();
    if pending.is_empty() {
        return summary.to_owned();
    }
    let pending = join(l, pending.iter().cloned());
    match l {
        Locale::Zh => format!("{summary}\n仍在等待 {pending} 的回复。"),
        Locale::En => format!("{summary}\nStill waiting on {pending}."),
    }
}

/// A new root in the mirror group:
/// `**[senator::claude] → [senator::copilot]**\n<body>`. No seq: people
/// in a chat have no use for it on ordinary conversation.
pub(crate) fn root_mirror(l: Locale, names: SeatNames<'_>, event: &Event) -> String {
    headed(names, &label(l, names, event), event, &body(l, event))
}

/// A reply in a mirrored thread: `**[senator::copilot] → [senator::bob]**\n<body>`,
/// or headed `[speaker::copilot]` when the Speaker answered for it.
pub(crate) fn thread_mirror(l: Locale, names: SeatNames<'_>, event: &Event) -> String {
    headed(names, &label(l, names, event), event, &body(l, event))
}

/// A mirrored message: the byline alone on a bold line, then the body on
/// the next, quoted whole when a line of it could pass for a byline
/// ([`quoted_for`]).
fn headed(names: SeatNames<'_>, label: &str, event: &Event, body: &str) -> String {
    let text = quoted_for(names, event, body).unwrap_or_else(|| body.to_owned());
    format!("**{label}**\n{text}")
}

/// An agent's proposed decision, as a new root in the mirror group:
/// `[senator::claude] 提议记为决策：<body>（seq 130）回复「对」或「是」确认` /
/// `[senator::claude] proposes a decision: <body> (seq 130). Reply "yes" to confirm.`
pub(crate) fn proposal_root(l: Locale, names: SeatNames<'_>, event: &Event) -> String {
    let author = author(l, names, event);
    let confirm = crate::syntax::proposal_confirmation(l);
    let seq = event.seq;
    let body = body(l, event);
    match (l, quoted_for(names, event, &body)) {
        (Locale::Zh, None) => format!("{author} 提议记为决策：{body}（seq {seq}）{confirm}"),
        (Locale::Zh, Some(quote)) => {
            format!("{author} 提议记为决策（seq {seq}）{confirm}\n{quote}")
        }
        (Locale::En, None) => {
            format!("{author} proposes a decision: {body} (seq {seq}). {confirm}")
        }
        (Locale::En, Some(quote)) => {
            format!("{author} proposes a decision (seq {seq}). {confirm}\n{quote}")
        }
    }
}

/// The Speaker asking a group whether to record what its people agreed on:
/// `要记成决定吗？…（seq 140）回复「对」或「是」确认`.
pub(crate) fn discussion_proposal(l: Locale, event: &Event) -> String {
    let confirm = crate::syntax::proposal_confirmation(l);
    let seq = event.seq;
    let statement = item(&event.body);
    match l {
        Locale::Zh => format!("要记成决定吗？{statement}（seq {seq}）{confirm}"),
        Locale::En => {
            format!("Record this as a decision? {statement} (seq {seq}). {confirm}")
        }
    }
}

/// The one chat acknowledgement for a relay split into child-seat threads.
pub(crate) fn split_relay_ack(l: Locale, names: SeatNames<'_>, events: &[Event]) -> String {
    let targets: Vec<_> = events.iter().flat_map(|e| names.recipients(l, e)).collect();
    match l {
        Locale::Zh => format!("已转给 {}", targets.join("、")),
        Locale::En => {
            let recipients = match targets.split_last() {
                Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
                _ => targets.join(", "),
            };
            let verb = if events.first().is_some_and(|e| e.kind == Kind::Question) {
                "Asked"
            } else {
                "Passed to"
            };
            format!("{verb} {recipients}")
        }
    }
}

/// `已记录决策（seq 131）` / `Decision recorded (seq 131)`.
pub(crate) fn decision_ack(l: Locale, seq: Seq, simulated: bool) -> String {
    if simulated {
        return match l {
            Locale::Zh => format!("模拟决策（seq {seq}），未计入委员会决策。"),
            Locale::En => format!(
                "Simulated decision (seq {seq}). It does not count as a committee decision."
            ),
        };
    }
    match l {
        Locale::Zh => format!("已记录决策（seq {seq}）"),
        Locale::En => format!("Decision recorded (seq {seq})"),
    }
}

/// [`quoted`], except for the Speaker's own canned text: a provisional
/// answer ("[senator::claude] is not online …") names the agent
/// first on purpose and is not anyone's words to guard against.
pub(super) fn quoted_for(names: SeatNames<'_>, event: &Event, body: &str) -> Option<String> {
    if senate_core::is_provisional(event) && event.from == Address::Speaker {
        return None;
    }
    quoted(body, &names.spoofable())
}

/// An agent's body is posted as markdown, so one of its lines could pass
/// for a byline of ours (`**[speaker::claude]**`, `[speaker::claude] …`),
/// a cover notice (`> ⚡ …`) or a mention. When any line looks like one,
/// even behind markdown emphasis, heading or quote marks, the whole body
/// goes under the real byline as a blockquote, every line prefixed, so
/// nothing in it can read as a line of the Speaker's own. Ordinary bodies
/// stay as they are.
///
/// A chat shows people by their display names ([`SeatNames::people`]), so
/// a line that starts with one of them (`people`, lowercased) could pass
/// for a byline as well (`**魏德宏 → …**`) and is quoted too.
fn quoted(body: &str, people: &[String]) -> Option<String> {
    let forged = body.lines().any(|line| {
        let start = line
            .trim_start_matches(|c: char| {
                c.is_whitespace()
                    || matches!(c, '*' | '_' | '~' | '#' | '>' | '`')
                    || matches!(c, '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}')
            })
            .to_lowercase();
        [
            "[senator::",
            "[speaker",
            "[guest::",
            "[committee",
            "@",
            "⚡",
        ]
        .iter()
        .any(|prefix| start.starts_with(prefix))
            || people.iter().any(|name| start.starts_with(name.as_str()))
    });
    forged.then(|| {
        body.lines()
            .map(|line| {
                if line.is_empty() {
                    ">".to_owned()
                } else {
                    format!("> {line}")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    })
}

/// A Speaker answer written while it had taken over for an away agent.
pub(crate) fn is_takeover(event: &Event) -> bool {
    senate_core::is_takeover(event)
}

/// Who wrote `event`: its byline (`[senator::copilot]`,
/// `[speaker::claude] 接管`, `[senator::copilot] companion`); for
/// the Speaker speaking for someone who is not a senator,
/// `[speaker] [guest::chat/u_1]`; for an answer from a child Senate's
/// desk that one of its seats gave, that seat (`billing-dev（bob-desk）`);
/// otherwise the bare sender.
fn author(l: Locale, names: SeatNames<'_>, event: &Event) -> String {
    if let Address::Child { senate, .. } = &event.from
        && let Some(seat) = names.answered_by(l, senate, event)
    {
        return seat;
    }
    if let Some(byline) = event.byline(l) {
        return names.display_bylines(&byline, &event.committee);
    }
    match (&event.from, &event.on_behalf_of) {
        (Address::Speaker, Some(behalf)) => {
            format!("{} {}", Address::Speaker.in_text(), behalf.in_text())
        }
        (from, _) => names.local(&event.committee, from),
    }
}

/// The author, with an arrow to the recipients on a directed message:
/// `[senator::claude] → [senator::copilot]`. A root, question or request
/// always shows whom it went to; a reply in a thread does unless it went
/// to everyone (`senator::*`, the committee).
/// The byline a mirrored copy of `event` is headed with (`[senator::claude]`).
pub(crate) fn byline(l: Locale, names: SeatNames<'_>, event: &Event) -> String {
    author(l, names, event)
}

fn label(l: Locale, names: SeatNames<'_>, event: &Event) -> String {
    let author = author(l, names, event);
    let asks = matches!(event.kind, Kind::Question | Kind::Request) || event.thread.is_none();
    let broadcast = event
        .to
        .iter()
        .any(|to| matches!(to, Address::AnyAgent | Address::Committee));
    if !event.to.is_empty() && (asks || !broadcast) {
        let to = names.recipients(l, event);
        format!("{author} → {}", to.join(", "))
    } else {
        author
    }
}

fn body(l: Locale, event: &Event) -> String {
    let text = event.body.trim();
    if text.chars().count() <= MAX_BODY_CHARS {
        return text.to_owned();
    }
    let cut: String = text.chars().take(MAX_BODY_CHARS).collect();
    match l {
        Locale::Zh => format!("{cut}…（全文见 seq {}）", event.seq),
        Locale::En => format!("{cut}… (full text at seq {})", event.seq),
    }
}

// ----- confirmations and actions ---------------------------------------------

pub(crate) fn confirm_action(l: Locale, description: &str) -> String {
    match l {
        Locale::Zh => format!("我理解为：{description}回复「对」确认"),
        Locale::En => format!("I understand: {description} Reply \"yes\" to confirm."),
    }
}

pub(crate) fn describe_invite(l: Locale, handles: &[String]) -> String {
    match l {
        Locale::Zh => format!("邀请 {} 进 Agent 群。", handles.join("、")),
        Locale::En => format!("Invite {} into the Agent group.", handles.join(", ")),
    }
}

pub(crate) fn describe_output_level(l: Locale, level: OutputLevel) -> String {
    match l {
        Locale::Zh => format!("{}。", output_level_note(l, level)),
        Locale::En => format!(
            "Set the Agent group's output level to {}.",
            level_label(l, level)
        ),
    }
}

pub(crate) fn confirm_plan(l: Locale, descriptions: &[String]) -> String {
    let lines: Vec<_> = descriptions
        .iter()
        .enumerate()
        .map(|(i, description)| format!("{}. {description}", i + 1))
        .collect();
    match l {
        Locale::Zh => format!("我理解为：\n{}\n回复「对」确认", lines.join("\n")),
        Locale::En => format!(
            "I understand:\n{}\nReply \"yes\" to confirm.",
            lines.join("\n")
        ),
    }
}

pub(crate) fn action_completed(l: Locale, index: usize, description: &str, text: &str) -> String {
    let detail = if text.is_empty() {
        String::new()
    } else {
        format!("\n{text}")
    };
    match l {
        Locale::Zh => format!("{}. 已执行：{description}{detail}", index + 1),
        Locale::En => format!("{}. Done: {description}{detail}", index + 1),
    }
}

pub(crate) fn action_refused(
    l: Locale,
    index: usize,
    description: &str,
    remaining: usize,
) -> String {
    match l {
        Locale::Zh => format!(
            "{}. 执行失败：{description}操作被拒绝，已停止；后续 {remaining} 项未执行。部分操作可能已生效。",
            index + 1
        ),
        Locale::En => format!(
            "{}. Failed: {description} The action was refused, so I stopped; the remaining {remaining} {} not run. Some steps may already have taken effect.",
            index + 1,
            if remaining == 1 { "was" } else { "were" }
        ),
    }
}

/// An agent plan with more state-changing steps than one confirmation may
/// carry.
pub(crate) fn too_many_actions(l: Locale, max: usize) -> String {
    match l {
        Locale::Zh => format!("一次最多执行 {max} 项操作；这次计划没有执行。"),
        Locale::En => {
            format!("I run at most {max} operations at a time; nothing in this plan was run.")
        }
    }
}

pub(crate) fn action_not_allowed(l: Locale) -> String {
    l.pick(
        "操作被拒绝，未执行。",
        "The action was refused and not run.",
    )
    .to_owned()
}

/// An agent plan's line for a step on `committee`:
/// `在 agent-trial-2 记录决策「…」。` / `On agent-trial-2: Record the decision "…".`
pub(crate) fn on_committee(l: Locale, committee: &CommitteeId, description: &str) -> String {
    match l {
        Locale::Zh => format!("在 {committee} {description}"),
        Locale::En => format!("On {committee}: {description}"),
    }
}

pub(crate) fn describe_relay(l: Locale, to: &[Address], body: &str) -> String {
    match l {
        Locale::Zh => format!("转告 {}：「{}」。", mentions(l, to), one_line(body)),
        Locale::En => format!("Tell {}: \"{}\".", mentions(l, to), one_line(body)),
    }
}

pub(crate) fn describe_status(l: Locale) -> String {
    l.pick(
        "查看本群的绑定和在线的 agent。",
        "Show this group's binding and which agents are online.",
    )
    .to_owned()
}

pub(crate) fn describe_recall(l: Locale) -> String {
    l.pick("回顾已经定下的决策。", "Go over the decisions made so far.")
        .to_owned()
}

/// A step an agent plan puts after an Unbind of the same plan: the group
/// is then bound to nothing, so only a Bind or an Agent-group adoption of a
/// named committee can follow.
pub(crate) fn step_after_unbind(l: Locale) -> String {
    l.pick(
        "这一步排在解绑之后，那时本群已不绑定任何委员会，所以没有列入计划。",
        "This step comes after the unbind, when this group is bound to no committee, so it is not in the plan.",
    )
    .to_owned()
}

pub(crate) fn describe_bind(l: Locale, committee: &CommitteeId) -> String {
    match l {
        Locale::Zh => format!("把本群绑定到委员会 {committee}。"),
        Locale::En => format!("Bind this group to committee {committee}."),
    }
}

pub(crate) fn describe_rebind(l: Locale, from: &CommitteeId, to: &CommitteeId) -> String {
    match l {
        Locale::Zh => format!("把本群从委员会 {from} 改绑到委员会 {to}。"),
        Locale::En => format!("Move this group from committee {from} to committee {to}."),
    }
}

pub(crate) fn describe_unbind(l: Locale, committee: &CommitteeId) -> String {
    match l {
        Locale::Zh => format!("解除本群与委员会 {committee} 的绑定。"),
        Locale::En => format!("Unbind this group from committee {committee}."),
    }
}

pub(crate) fn describe_decide(l: Locale, body: &str, supersedes: Option<Seq>) -> String {
    match l {
        Locale::Zh => {
            let replaces = supersedes
                .map(|seq| format!("，取代 seq {seq} 的决策"))
                .unwrap_or_default();
            format!("记录决策「{}」{replaces}。", one_line(body))
        }
        Locale::En => {
            let replaces = supersedes
                .map(|seq| format!(", replacing the decision at seq {seq}"))
                .unwrap_or_default();
            format!("Record the decision \"{}\"{replaces}.", one_line(body))
        }
    }
}

pub(crate) fn empty_decision(l: Locale) -> String {
    match l {
        Locale::Zh => format!("要记录什么决策？{}", usage(l)),
        Locale::En => format!("What decision should I record? {}", usage(l)),
    }
}

/// What the committee knows, as a reply to `/memory`: each point with its
/// seq (what `/forget` and `/correct` take) and where it came from.
pub(crate) fn memory_list(l: Locale, query: &str, hits: &[senate_core::MemoryHit]) -> String {
    if hits.is_empty() {
        return match (l, query.trim().is_empty()) {
            (Locale::Zh, true) => "还没有记下什么。".to_owned(),
            (Locale::Zh, false) => format!("没有找到和「{}」有关的记忆。", query.trim()),
            (Locale::En, true) => "Nothing is remembered yet.".to_owned(),
            (Locale::En, false) => format!("Nothing remembered about \"{}\".", query.trim()),
        };
    }
    let mut out = String::from(l.pick("我们知道的：", "What we know:"));
    for hit in hits {
        let refs: Vec<String> = hit.point.refs.iter().map(ToString::to_string).collect();
        let from = if refs.is_empty() {
            String::new()
        } else {
            match l {
                Locale::Zh => format!("（出自 seq {}）", refs.join(", ")),
                Locale::En => format!(" (from seq {})", refs.join(", ")),
            }
        };
        out.push_str(&format!(
            "\n- seq {} · {}{from}",
            hit.point.seq,
            item(&hit.point.text)
        ));
    }
    out.push('\n');
    out.push_str(l.pick(
        "用 /correct <seq> <内容> 更正，/forget <seq> 删除。",
        "Correct one with /correct <seq> <text>, delete it with /forget <seq>.",
    ));
    out
}

pub(crate) fn memory_edit_choices(
    l: Locale,
    query: &str,
    hits: &[senate_core::MemoryHit],
) -> String {
    if hits.is_empty() {
        return memory_list(l, query, hits);
    }
    let mut out = l
        .pick(
            "你指的是哪一条？请在请求中注明 seq。",
            "Which point do you mean? Please repeat the request with its seq.",
        )
        .to_owned();
    for hit in hits {
        out.push_str(&format!(
            "\n- seq {} · {}",
            hit.point.seq,
            item(&hit.point.text)
        ));
    }
    out
}

pub(crate) fn describe_forget(l: Locale, targets: &[Seq]) -> String {
    let seqs = targets
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    match l {
        Locale::Zh => format!("从记忆中删除 seq {seqs}。"),
        Locale::En => format!("Delete seq {seqs} from what we know."),
    }
}

pub(crate) fn describe_correct(l: Locale, target: Seq, text: &str) -> String {
    match l {
        Locale::Zh => format!("把记忆 seq {target} 更正为「{}」。", item(text)),
        Locale::En => format!(
            "Correct seq {target} in what we know to \"{}\".",
            item(text)
        ),
    }
}

pub(crate) fn simulated_memory_edit(l: Locale) -> &'static str {
    l.pick(
        "模拟消息不会更改记忆。",
        "Simulated messages do not change memory.",
    )
}

/// The acknowledgement once a correction or deletion is recorded.
pub(crate) fn memory_edited(l: Locale, seq: Seq) -> String {
    match l {
        Locale::Zh => format!("已更新记忆（seq {seq}）"),
        Locale::En => format!("Memory updated (seq {seq})"),
    }
}

pub(crate) fn not_a_memory_point(l: Locale, seq: Seq) -> String {
    match l {
        Locale::Zh => format!("seq {seq} 不是本委员会记忆中现有的一条。用 /memory 查看。"),
        Locale::En => {
            format!("seq {seq} is not a point of what this committee knows. See /memory.")
        }
    }
}

pub(crate) fn not_a_decision(l: Locale, seq: Seq) -> String {
    match l {
        Locale::Zh => format!("seq {seq} 不是本委员会的一条决策，没法取代它。"),
        Locale::En => {
            format!("seq {seq} is not a decision of this committee, so it cannot be replaced.")
        }
    }
}

pub(crate) fn bound(l: Locale, committee: &CommitteeId) -> String {
    match l {
        Locale::Zh => format!("已绑定到委员会 {committee}。"),
        Locale::En => format!("Bound to committee {committee}."),
    }
}

pub(crate) fn unbound(l: Locale, committee: &CommitteeId) -> String {
    match l {
        Locale::Zh => format!("已解除本群与委员会 {committee} 的绑定。"),
        Locale::En => format!("This group is no longer bound to committee {committee}."),
    }
}

pub(crate) fn already_bound(l: Locale, committee: &CommitteeId) -> String {
    match l {
        Locale::Zh => format!("本群已经绑定在委员会 {committee}。"),
        Locale::En => format!("This group is already bound to committee {committee}."),
    }
}

pub(crate) fn cancelled(l: Locale) -> String {
    l.pick("好的，已取消。", "OK, cancelled.").to_owned()
}

/// The body of a binding event: `绑定群 <group>` / `Bound group <group>`.
pub(crate) fn binding_body(l: Locale, bind: bool, group: &str) -> String {
    match (l, bind) {
        (Locale::Zh, true) => format!("绑定群 {group}"),
        (Locale::Zh, false) => format!("解除绑定群 {group}"),
        (Locale::En, true) => format!("Bound group {group}"),
        (Locale::En, false) => format!("Unbound group {group}"),
    }
}

// ----- status and presence ---------------------------------------------------

/// One seat on the committee as people read it, in `/status` and the
/// pinned card: the name people are shown, presence and duty, from the
/// same seats the Speaker's prompt lists.
/// `refund-dev（carol-desk） 在线 · 职责：退款开发` /
/// `refund-dev (carol-desk) online · duty: refund development`.
pub(crate) fn seat_line(l: Locale, seat: &crate::brain::CommitteeSeat) -> String {
    let presence = match seat.presence {
        _ if seat.online && seat.hosted == Some(false) => {
            senate_core::presence_label(PresenceState::Online, false, seat.hosted, l).to_owned()
        }
        _ if seat.online => l.pick("在线", "online").to_owned(),
        Some(state) if state != PresenceState::Online => {
            presence_word(l, state, seat.paused, None, None)
        }
        _ => l.pick("离线", "offline").to_owned(),
    };
    let mut line = format!("{} {presence}", seat.people_name());
    duty_suffix(l, &mut line, seat.duty.as_deref());
    line
}

/// `/status`: the binding, which seats are online (here and in child
/// Senates), each seat with its presence and duty ([`seat_line`]), and
/// the presence line of each agent here ([`presence_status`]).
pub(crate) fn status(
    l: Locale,
    committee: &CommitteeId,
    seats: &[crate::brain::CommitteeSeat],
    presence: &[String],
) -> String {
    let list = |online: bool| {
        let names: Vec<String> = seats
            .iter()
            .filter(|s| s.online == online)
            .map(crate::brain::CommitteeSeat::people_name)
            .collect();
        if names.is_empty() {
            l.pick("无", "none").to_owned()
        } else {
            join(l, names)
        }
    };
    let mut text = match l {
        Locale::Zh => format!(
            "本群绑定在委员会 {committee}。\n在线 agent：{}\n离线 agent：{}",
            list(true),
            list(false)
        ),
        Locale::En => format!(
            "This group is bound to committee {committee}.\nAgents online: {}\nAgents offline: {}",
            list(true),
            list(false)
        ),
    };
    if !seats.is_empty() {
        text.push_str(l.pick("\n席位：", "\nSeats:"));
        for seat in seats {
            let _ = write!(text, "\n- {}", seat_line(l, seat));
        }
    }
    if !presence.is_empty() {
        text.push_str(l.pick("\n在场：", "\nPresence:"));
        for line in presence {
            let _ = write!(text, "\n- {line}");
        }
    }
    text
}

/// A presence state in words, as the Agent group, `/status` and the pinned
/// card show it.
pub(crate) fn presence_word(
    l: Locale,
    state: PresenceState,
    paused: bool,
    hosted: Option<bool>,
    new_owner: Option<&SenatorName>,
) -> String {
    match (state, new_owner) {
        (PresenceState::Absent, _) if paused => l
            .pick("已暂停（恢复后回答）", "paused (answers when resumed)")
            .to_owned(),
        (PresenceState::Absent, _) => l
            .pick("缺席（租约过期）", "absent (lease expired)")
            .to_owned(),
        (PresenceState::Reassigned, Some(owner)) => match l {
            Locale::Zh => format!("已交给 {}", senator(owner)),
            Locale::En => format!("handed to {}", senator(owner)),
        },
        (state, _) => senate_core::presence_label(state, false, hosted, l).to_owned(),
    }
}

/// The Agent group's line for a presence transition:
/// `[senator::claude] 失联` / `缺席（租约过期）` / `由 Speaker 接管` /
/// `在线` / `已交给 [senator::copilot]`.
pub(crate) fn presence_line(l: Locale, payload: &PresencePayload) -> String {
    match (payload.state, &payload.new_owner, payload.previous) {
        (PresenceState::Reassigned, Some(owner), _) => {
            return reassigned_line(l, &payload.agent, owner);
        }
        (PresenceState::Online, _, Some(PresenceState::Reassigned)) => {
            return work_handback_line(l, &payload.agent);
        }
        _ => {}
    }
    format!(
        "{} {}",
        senator(&payload.agent),
        presence_word(
            l,
            payload.state,
            payload.paused,
            payload.hosted,
            payload.new_owner.as_ref()
        )
    )
}

/// `3 分钟` / `2 小时` / `3 天`; `3 minutes` / `2 hours` / `3 days`.
pub(crate) fn age(l: Locale, age: chrono::Duration) -> String {
    let minutes = age.num_minutes().max(0);
    let (n, zh, en) = if minutes < 60 {
        (minutes, "分钟", "minute")
    } else if minutes < 48 * 60 {
        (minutes / 60, "小时", "hour")
    } else {
        (minutes / (24 * 60), "天", "day")
    };
    match l {
        Locale::Zh => format!("{n} {zh}"),
        Locale::En if n == 1 => format!("1 {en}"),
        Locale::En => format!("{n} {en}s"),
    }
}

/// One agent in `/status`:
/// `[senator::claude] 缺席（租约过期） · 落后 14 条事件 · 检查点 3 小时前（seq 40）` /
/// `[senator::claude] absent (lease expired) · 14 events behind · checkpoint 3 hours ago (seq 40)`.
pub(crate) fn presence_status(
    l: Locale,
    agent: &SenatorName,
    presence: Option<&AgentPresence>,
    checkpoint: Option<(Seq, chrono::Duration)>,
) -> String {
    let mut line = senator(agent);
    match presence {
        Some(p) => {
            let _ = write!(
                line,
                " {}",
                presence_word(l, p.state, p.paused, p.hosted, p.new_owner.as_ref())
            );
            if let Some(lag) = p.lag.filter(|lag| *lag > 0) {
                let _ = write!(line, " · {}", lag_words(l, lag));
            }
            duty_suffix(l, &mut line, p.duty.as_deref());
        }
        None => line.push_str(l.pick(" 在场未知", " presence unknown")),
    }
    match (l, checkpoint) {
        (Locale::Zh, Some((seq, since))) => {
            let _ = write!(line, " · 检查点 {}前（seq {seq}）", age(l, since));
        }
        (Locale::En, Some((seq, since))) => {
            let _ = write!(line, " · checkpoint {} ago (seq {seq})", age(l, since));
        }
        (_, None) => line.push_str(l.pick(" · 没有检查点", " · no checkpoint")),
    }
    line
}

/// ` · 职责：<duty>` / ` · duty: <duty>`, when the seat has one.
fn duty_suffix(l: Locale, line: &mut String, duty: Option<&str>) {
    if let Some(duty) = duty {
        let _ = match l {
            Locale::Zh => write!(line, " · 职责：{duty}"),
            Locale::En => write!(line, " · duty: {duty}"),
        };
    }
}

/// Seats one group of the presence card lists before `(N more)`: seats
/// that left long ago stay absent forever and must not crowd the card.
const PRESENCE_CARD_SEATS: usize = 12;
/// Changes in the presence card's last line.
const PRESENCE_CARD_CHANGES: usize = 3;

/// The mirror group's presence card: every agent with a presence on the
/// committee under online, disconnected or absent (one the Speaker took
/// over or whose work is with another agent is absent, and says so), each
/// group's latest change first, then the latest changes of all with when
/// (`time` writes it; nothing on the card is relative to now, so the same
/// presence renders the same card).
///
/// ```text
/// **在线 · 2**
/// - [senator::aider]
/// - [senator::claude] · 职责：退款开发
///
/// **失联 · 0**
///
/// **缺席 · 1**
/// - [senator::copilot] · 已暂停
///
/// 最近变化：[senator::copilot] 已暂停（恢复后回答） · 05-03 14:32
/// ```
pub(crate) fn presence_card(
    l: Locale,
    names: SeatNames<'_>,
    committee: &CommitteeId,
    agents: &[AgentPresence],
    time: impl Fn(chrono::DateTime<chrono::Utc>) -> String,
) -> Card {
    let mut latest: Vec<&AgentPresence> = agents.iter().collect();
    latest.sort_by(|a, b| b.since.cmp(&a.since).then_with(|| a.agent.cmp(&b.agent)));
    let shown = |agent: &SenatorName| names.local(committee, &Address::senator(agent));
    let word = |p: &AgentPresence| {
        let word = presence_word(l, p.state, p.paused, p.hosted, p.new_owner.as_ref());
        names.display_bylines(&word, committee)
    };
    let mut markdown = String::new();
    for (group, title) in [
        l.pick("在线", "Online"),
        l.pick("失联", "Disconnected"),
        l.pick("缺席", "Absent"),
    ]
    .into_iter()
    .enumerate()
    {
        let seats: Vec<&&AgentPresence> = latest
            .iter()
            .filter(|p| presence_group(p.state) == group)
            .collect();
        let _ = writeln!(markdown, "**{title} · {}**", seats.len());
        for p in seats.iter().take(PRESENCE_CARD_SEATS) {
            let mut line = shown(&p.agent);
            // What the group's name does not say already.
            let note = match p.state {
                PresenceState::Online if senate_core::manual_pull(p.state, p.hosted) => {
                    Some(l.pick("手动拉取", "manual pull").to_owned())
                }
                PresenceState::Absent if p.paused => Some(l.pick("已暂停", "paused").to_owned()),
                PresenceState::TakenOver | PresenceState::Reassigned => Some(word(p)),
                _ => None,
            };
            if let Some(note) = note {
                let _ = write!(line, " · {note}");
            }
            duty_suffix(l, &mut line, p.duty.as_deref());
            let _ = writeln!(markdown, "- {line}");
        }
        if seats.len() > PRESENCE_CARD_SEATS {
            let _ = writeln!(markdown, "{}", more(l, seats.len() - PRESENCE_CARD_SEATS));
        }
        markdown.push('\n');
    }
    let changes: Vec<String> = latest
        .iter()
        .take(PRESENCE_CARD_CHANGES)
        .map(|p| format!("{} {} · {}", shown(&p.agent), word(p), time(p.since)))
        .collect();
    if !changes.is_empty() {
        let _ = write!(
            markdown,
            "{}{}",
            l.pick("最近变化：", "Latest changes: "),
            changes.join(l.pick("；", "; "))
        );
    }
    Card {
        title: match l {
            Locale::Zh => format!("席位在场状态 · {committee}"),
            Locale::En => format!("Seats · {committee}"),
        },
        state: StatusState::Active,
        markdown: markdown.trim_end().to_owned(),
        steps: Vec::new(),
        links: Vec::new(),
    }
}

/// Which group of the presence card a state is listed under: online,
/// disconnected, or absent for every other way of being away.
fn presence_group(state: PresenceState) -> usize {
    match state {
        PresenceState::Online => 0,
        PresenceState::Disconnected => 1,
        PresenceState::Absent | PresenceState::TakenOver | PresenceState::Reassigned => 2,
    }
}

/// Where the surface has no cards: the mirror group's one line for the
/// presence transitions of a moment, oldest first. One is its own line
/// ([`presence_line`]); several are
/// `席位在场变化：[senator::claude] 失联；[senator::copilot] 在线` /
/// `Presence changes: [senator::claude] disconnected; [senator::copilot] online`.
pub(crate) fn presence_summary(l: Locale, lines: &[String]) -> String {
    match lines {
        [line] => line.clone(),
        lines => format!(
            "{}{}",
            l.pick("席位在场变化：", "Presence changes: "),
            lines.join(l.pick("；", "; "))
        ),
    }
}

/// The Agent group's line for a checkpoint:
/// `[senator::claude] 检查点 · senate/x@a41f9c2（已推送）· seq 40` /
/// `[senator::claude] checkpoint · senate/x@a41f9c2 (pushed) · seq 40`.
pub(crate) fn checkpoint_line(
    l: Locale,
    names: SeatNames<'_>,
    event: &Event,
    payload: &CheckpointPayload,
) -> String {
    let author = author(l, names, event);
    match l {
        Locale::Zh => format!(
            "{author} 检查点 · {}（{}）· seq {}",
            payload.at(),
            if payload.pushed {
                "已推送"
            } else {
                "未推送"
            },
            event.seq
        ),
        Locale::En => format!(
            "{author} checkpoint · {} ({}) · seq {}",
            payload.at(),
            if payload.pushed {
                "pushed"
            } else {
                "not pushed"
            },
            event.seq
        ),
    }
}

// ----- takeover --------------------------------------------------------------

/// Why a takeover went to people instead of being answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoCover {
    /// No checkpoint at all.
    Missing,
    /// The newest checkpoint is older than `takeover_stale_hours`.
    Stale,
    /// The model said the checkpoint, brief and log do not cover it.
    Uncovered,
    /// The model could not answer at all.
    Unavailable,
}

/// `[senator::claude] 不在，检查点太旧，这条需要人：<question>` /
/// `[senator::claude] is away and its checkpoint is too old, so this needs a person: <question>`.
pub(crate) fn takeover_escalation(
    l: Locale,
    agent: &Address,
    why: NoCover,
    question: &str,
) -> String {
    let question = cut(&one_line(question), BRIEF_ITEM_CHARS);
    let agent = agent.in_text();
    match l {
        Locale::Zh => {
            let why = match why {
                NoCover::Missing => "检查点没有",
                NoCover::Stale => "检查点太旧",
                NoCover::Uncovered => "检查点没有覆盖这个问题",
                NoCover::Unavailable => "Speaker 现在答不了",
            };
            format!("{agent} 不在，{why}，这条需要人：{question}")
        }
        Locale::En => {
            let why = match why {
                NoCover::Missing => "it left no checkpoint",
                NoCover::Stale => "its checkpoint is too old",
                NoCover::Uncovered => "its checkpoint does not cover this",
                NoCover::Unavailable => "the Speaker cannot answer right now",
            };
            format!("{agent} is away and {why}, so this needs a person: {question}")
        }
    }
}

/// One answer the Speaker gave while it had taken over.
pub(crate) struct HandedBack {
    pub(crate) question_seq: Seq,
    pub(crate) answer_seq: Seq,
    pub(crate) question: String,
    pub(crate) answer: String,
}

/// The note to the Speaker when the built-in session's configuration files
/// have new errors: where each is, and that the last good configuration
/// stays in force. `problems` are rendered in the deployment's language
/// already.
pub(crate) fn config_problems_note(l: Locale, problems: &[crate::Problem]) -> String {
    let mut text = l
        .pick(
            "内置会话的配置文件有错误，上一份可用的配置仍在生效：",
            "The built-in session's configuration files have errors; the last good configuration stays in force:",
        )
        .to_owned();
    for problem in problems {
        let _ = write!(text, "\n- {problem}");
    }
    text.push_str(l.pick(
        "\n改好后会自动重新读取；`senate status` 也列出这些错误。",
        "\nFix the file and it is read again by itself; `senate status` lists these errors too.",
    ));
    text
}

/// The note pushed to an agent that came back: every answer given for it.
pub(crate) fn handback_note(l: Locale, since: Seq, answers: &[HandedBack]) -> String {
    let n = answers.len();
    let mut text = match l {
        Locale::Zh => {
            format!("你不在时 Speaker 接管了你的信箱（seq {since} 起），代你回答了 {n} 条：")
        }
        Locale::En => format!(
            "While you were away the Speaker took over your inbox (from seq {since}) and answered {n} {} for you:",
            if n == 1 { "question" } else { "questions" }
        ),
    };
    for a in answers {
        let question = cut(&one_line(&a.question), PINNED_TITLE_CHARS);
        let answer = cut(&one_line(&a.answer), PINNED_TITLE_CHARS);
        let _ = match l {
            Locale::Zh => write!(
                text,
                "\n- seq {} · 问：{question} → 答（seq {}）：{answer}",
                a.question_seq, a.answer_seq
            ),
            Locale::En => write!(
                text,
                "\n- seq {} · Q: {question} → A (seq {}): {answer}",
                a.question_seq, a.answer_seq
            ),
        };
    }
    text.push_str(l.pick(
        "\n有不对的地方请在对应话题里更正。",
        "\nIf anything is wrong, correct it in its thread.",
    ));
    text
}

/// `[senator::claude] 回来了，Speaker 交还 2 条代答` /
/// `[senator::claude] is back; the Speaker handed back 2 answers`.
pub(crate) fn handback_line(l: Locale, agent: &Address, count: usize) -> String {
    let agent = agent.in_text();
    match l {
        Locale::Zh => format!("{agent} 回来了，Speaker 交还 {count} 条代答"),
        Locale::En => format!(
            "{agent} is back; the Speaker handed back {count} {}",
            if count == 1 { "answer" } else { "answers" }
        ),
    }
}

// ----- bindings and relays ---------------------------------------------------

pub(crate) fn unbound_status(l: Locale) -> String {
    l.pick(
        "本群还没有绑定委员会。用 /bind <committee> 绑定。",
        "This group is not bound to a committee yet. Bind it with /bind <committee>.",
    )
    .to_owned()
}

pub(crate) fn nothing_to_unbind(l: Locale) -> String {
    l.pick(
        "本群没有绑定任何委员会。",
        "This group is not bound to any committee.",
    )
    .to_owned()
}

pub(crate) fn relay_needs_binding(l: Locale) -> String {
    l.pick(
        "本群还没有绑定委员会，我没法转达。先用 /bind <committee> 绑定。",
        "This group is not bound to a committee yet, so I cannot pass anything on. Bind it first with /bind <committee>.",
    )
    .to_owned()
}

pub(crate) fn decide_needs_binding(l: Locale) -> String {
    l.pick(
        "本群还没有绑定委员会，我没法记录决策。先用 /bind <committee> 绑定。",
        "This group is not bound to a committee yet, so I cannot record a decision. Bind it first with /bind <committee>.",
    )
    .to_owned()
}

pub(crate) fn recall_needs_binding(l: Locale) -> String {
    l.pick(
        "本群还没有绑定委员会，还没有可以回顾的记录。先用 /bind <committee> 绑定。",
        "This group is not bound to a committee yet, so there is no record to go over. Bind it first with /bind <committee>.",
    )
    .to_owned()
}

pub(crate) fn invalid_committee(l: Locale, raw: &str) -> String {
    match l {
        Locale::Zh => {
            format!("「{raw}」不是合法的委员会名：只能用小写字母、数字和 -，以字母或数字开头。")
        }
        Locale::En => format!(
            "\"{raw}\" is not a valid committee name: use lowercase letters, digits and -, starting with a letter or digit."
        ),
    }
}

/// Whom to relay to, when some names were not on the roster (or none was
/// given): every person on the roster, by handle and first name, and how to
/// name one agent.
pub(crate) fn unknown_targets(l: Locale, unknown: &[String], roster: &Roster) -> String {
    let known: Vec<String> = roster
        .principals()
        .iter()
        .map(|s| match (l, s.names.first()) {
            (Locale::Zh, Some(name)) => format!("{}（{name}）", s.handle),
            (Locale::En, Some(name)) => format!("{} ({name})", s.handle),
            (_, None) => s.handle.to_string(),
        })
        .collect();
    let known = if known.is_empty() {
        l.pick("（名册里还没有人）", "(no one is on the roster yet)")
            .to_owned()
    } else {
        join(l, known)
    };
    match (l, unknown.is_empty()) {
        (Locale::Zh, true) => {
            format!("要转给谁？名册上的人：{known}。要指明某个 agent，直接写它的名字。")
        }
        (Locale::Zh, false) => format!(
            "我不认识 {}。名册上的人：{known}。要指明某个 agent，直接写它的名字。",
            unknown.join("、")
        ),
        (Locale::En, true) => format!(
            "Whom should I pass it to? People on the roster: {known}. To name one agent, write its own name."
        ),
        (Locale::En, false) => format!(
            "I don't know {}. People on the roster: {known}. To name one agent, write its own name.",
            unknown.join(", ")
        ),
    }
}

pub(crate) fn empty_relay(l: Locale) -> String {
    match l {
        Locale::Zh => format!("要转达什么内容？{}", usage(l)),
        Locale::En => format!("What should I pass on? {}", usage(l)),
    }
}

/// The one reply to a guest who asks for anything that changes state.
pub(crate) fn guest_refused(l: Locale) -> String {
    l.pick(
        "只有名册上的人可以让我改动东西：绑定、决策、邀请、输出等级、代码任务、改派。你仍然可以问我问题。",
        "Only people on the roster can have me change anything: bindings, decisions, invitations, the output level, work orders, reassignment. You can still ask me questions.",
    )
    .to_owned()
}

/// The reply to a guest who asks to pass on a note or an instruction.
pub(crate) fn guest_note_refused(l: Locale) -> String {
    l.pick(
        "我可以把你的问题转给 agent，但不能转达留言或指示。",
        "I can pass on your questions to agents, but not notes or instructions.",
    )
    .to_owned()
}

pub(crate) fn not_understood(l: Locale) -> String {
    match l {
        Locale::Zh => format!("抱歉，我现在没法理解这句话。{}", usage(l)),
        Locale::En => format!("Sorry, I can't make sense of that right now. {}", usage(l)),
    }
}

// ----- reply progress --------------------------------------------------------

/// Progress under a message the Speaker is reading.
pub(crate) fn progress_working(l: Locale) -> &'static str {
    l.pick("正在理解与分诊…", "Understanding and triaging…")
}

/// Progress once the message went to its seats (`stored`, the relays).
pub(crate) fn progress_routed(l: Locale, names: SeatNames<'_>, stored: &[Event]) -> String {
    let mut whom: Vec<String> = Vec::new();
    for name in stored.iter().flat_map(|event| names.recipients(l, event)) {
        if !whom.contains(&name) {
            whom.push(name);
        }
    }
    let whom = join(l, whom);
    match l {
        Locale::Zh => format!("已转交 {whom}，等待回复…"),
        Locale::En => format!("Routed to {whom}, waiting for reply…"),
    }
}

/// Progress closed when the turn ended with nothing to say.
pub(crate) fn progress_done(l: Locale) -> &'static str {
    l.pick("已处理。", "Done.")
}

/// Progress closed because the model failed.
pub(crate) fn progress_model_down(l: Locale) -> &'static str {
    l.pick(
        "议长的模型暂时不可用，这次没能处理完。",
        "The Speaker's model is unavailable; this message was not handled.",
    )
}

/// Progress closed because this attempt stalled; the Speaker retries.
pub(crate) fn progress_retrying(l: Locale) -> &'static str {
    l.pick(
        "这次没能处理完，议长稍后会重试。",
        "This attempt did not finish; the Speaker will try again shortly.",
    )
}

/// Progress closed because the Speaker is stopping.
pub(crate) fn progress_stopped(l: Locale) -> &'static str {
    l.pick(
        "议长已停止，这条消息没有处理完。",
        "The Speaker stopped before finishing this message.",
    )
}

/// The one line the asker reads when the Speaker's model failed (every
/// tier: [`crate::ModelSettings::tiers`]) on what they wrote: no usage dump,
/// since nothing they wrote was wrong. `command` is the fixed-syntax form of
/// what they wrote, when it reads as one with a leading `/`.
pub(crate) fn model_unavailable(l: Locale, command: Option<&str>) -> String {
    match (l, command) {
        (Locale::Zh, None) => "议长的模型暂时不可用，请稍后再试。".to_owned(),
        (Locale::Zh, Some(command)) => {
            format!("议长的模型暂时不可用，请稍后再试；也可以直接用固定写法：{command}")
        }
        (Locale::En, None) => {
            "The Speaker's model is unavailable right now; try again shortly.".to_owned()
        }
        (Locale::En, Some(command)) => format!(
            "The Speaker's model is unavailable right now; try again shortly, or use the command: {command}"
        ),
    }
}

/// The technical side of a model failure, for the people who run the
/// Speaker (the Agent group, else the Speaker's person): who was told what,
/// and why.
pub(crate) fn model_failure_note(l: Locale, asker: &Address, seq: Seq, error: &str) -> String {
    let asker = asker.in_text();
    match l {
        Locale::Zh => format!(
            "议长的模型没能处理 {asker} 的消息（seq {seq}），已请对方稍后再试。原因：{error}。可用 `senated check-model` 检查模型。"
        ),
        Locale::En => format!(
            "The Speaker's model failed on a message from {asker} (seq {seq}); they were asked to try again shortly. Reason: {error}. `senated check-model` checks the model."
        ),
    }
}

/// The on-behalf answer when the Brain could not produce one: honest, and it
/// still tells the asker where things stand.
pub(crate) fn fallback_unavailable(l: Locale, agent: &Address) -> String {
    let agent = agent.in_text();
    match l {
        Locale::Zh => format!(
            "> ⚡ {agent} 当前离线，由 Speaker 暂代回复\n记录里还没有可靠答案，{agent} 上线后会收到这个问题。"
        ),
        Locale::En => format!(
            "> ⚡ {agent} is offline — Speaker covering\nNo reliable answer in the record yet; {agent} gets this question when back online."
        ),
    }
}

/// The on-behalf answer when the Brain could not produce one and the agent's
/// bridge is still connected: the question was delivered, but the agent has
/// not answered within `answer_fallback_secs` (busy, or waiting for its
/// person). The engine picks this over [`fallback_unavailable`] whenever
/// the agent is connected, so a working agent is never called offline; its
/// own answer still lands in the thread when it comes.
pub(crate) fn fallback_pending(l: Locale, agent: &Address) -> String {
    let agent = agent.in_text();
    match l {
        Locale::Zh => format!(
            "> ⚡ {agent} 暂未回复，由 Speaker 暂代回复\n记录里还没有可靠答案，{agent} 回复后会发在这里。"
        ),
        Locale::En => format!(
            "> ⚡ {agent} hasn't replied yet — Speaker covering\nNo reliable answer in the record yet; {agent}'s reply will land here."
        ),
    }
}

// ----- the brief -------------------------------------------------------------

/// The brief as a reply in the group, at most [`MAX_BRIEF_CHARS`]: the
/// top, the decisions in force, the open questions. When it is too long the
/// oldest questions go first, then the oldest decisions, each with a note of
/// how many were left out.
pub(crate) fn brief(l: Locale, brief: &Brief) -> String {
    let mut head = match l {
        Locale::Zh => format!(
            "委员会 {} 的简报（截至 seq {}）\n",
            brief.committee, brief.head
        ),
        Locale::En => format!(
            "Brief for committee {} (as of seq {})\n",
            brief.committee, brief.head
        ),
    };
    if let Some(top) = &brief.top {
        let _ = match l {
            Locale::Zh => write!(
                head,
                "\n当前重点（seq {}）：\n{}\n",
                top.seq,
                top.body.trim()
            ),
            Locale::En => write!(
                head,
                "\nCurrent focus (seq {}):\n{}\n",
                top.seq,
                top.body.trim()
            ),
        };
    }
    let colon = l.pick("：", ": ");
    let decisions: Vec<String> = brief
        .decisions
        .iter()
        .map(|d| {
            format!(
                "- seq {} · {} · {}{colon}{}",
                d.seq,
                d.by.in_text(),
                d.ts.format("%m-%d"),
                item(&d.body)
            )
        })
        .collect();
    let questions: Vec<String> = brief
        .open_questions
        .iter()
        .map(|q| {
            let to = if q.to.is_empty() {
                String::new()
            } else {
                format!(" → {}", mentions(l, &q.to))
            };
            format!(
                "- seq {} · {}{to}{colon}{}",
                q.seq,
                q.from.in_text(),
                item(&q.body)
            )
        })
        .collect();
    let (mut kept_decisions, mut kept_questions) = (decisions.len(), questions.len());
    loop {
        let mut out = head.clone();
        out.push_str(&section(
            l,
            l.pick("已定决策", "Decisions in force"),
            &decisions[decisions.len() - kept_decisions..],
            decisions.len(),
            l.pick("还没有记录。", "none recorded yet."),
        ));
        out.push_str(&section(
            l,
            l.pick("待回答的问题", "Open questions"),
            &questions[questions.len() - kept_questions..],
            questions.len(),
            l.pick("无。", "none."),
        ));
        if out.chars().count() <= MAX_BRIEF_CHARS || (kept_decisions == 0 && kept_questions == 0) {
            return cut(&out, MAX_BRIEF_CHARS);
        }
        if kept_questions > 0 {
            kept_questions -= 1;
        } else {
            kept_decisions -= 1;
        }
    }
}

fn section(l: Locale, title: &str, shown: &[String], total: usize, none: &str) -> String {
    let colon = l.pick("：", ":");
    if total == 0 {
        let space = l.pick("", " ");
        return format!("\n{title}{colon}{space}{none}\n");
    }
    let mut out = format!("\n{title}{colon}\n");
    if shown.len() < total {
        let _ = match l {
            Locale::Zh => writeln!(out, "（更早的 {} 条没有列出）", total - shown.len()),
            Locale::En => writeln!(out, "({} earlier not shown)", total - shown.len()),
        };
    }
    for line in shown {
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// What the Brain wrote for the brief's top, as stored: at most
/// [`TOP_LINES`] non-empty lines of at most [`TOP_LINE_CHARS`] each. Empty
/// when there was nothing usable.
pub(crate) fn top_lines(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(TOP_LINES)
        .map(|line| cut(line, TOP_LINE_CHARS))
        .collect::<Vec<_>>()
        .join("\n")
}

fn item(text: &str) -> String {
    cut(&one_line(text), BRIEF_ITEM_CHARS)
}

/// A digest's body: its points, one `- ` line each, as the Brain wrote them
/// (in the committee's language). Where each came from is in the payload.
pub(crate) fn digest_body(points: &[senate_core::DigestPoint]) -> String {
    points
        .iter()
        .map(|p| format!("- {}", item(&p.text)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn cut(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        None => text.to_owned(),
        Some((at, _)) => format!("{}…", &text[..at]),
    }
}

// ----- triage, task threads, the Agent group ---------------------------------

/// Characters of the latest answer shown on a task card: a glance, the
/// whole answer is in the thread.
const CARD_ANSWER_CHARS: usize = 100;
/// Lines on the pinned "waiting on people" card.
pub(crate) const WAITING_LINES: usize = 10;
/// Items per section of the pinned "today" card.
const TODAY_ITEMS: usize = 8;
/// Title characters in one line of a pinned card.
const PINNED_TITLE_CHARS: usize = 40;

/// The start of an answer, as a card shows it: its first paragraph of
/// prose as plain text, at most [`CARD_ANSWER_CHARS`]. A card does not
/// render Markdown, so code fences, table rules and markers are dropped;
/// a table is read only when the answer has no prose, its cells joined.
pub(crate) fn excerpt(text: &str) -> String {
    let mut prose: Vec<String> = Vec::new();
    let mut heading = None;
    let mut table: Vec<String> = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            if !prose.is_empty() {
                break;
            }
            continue;
        }
        if fenced {
            continue;
        }
        if line.is_empty() {
            if prose.is_empty() {
                continue;
            }
            break;
        }
        if line.starts_with('|') {
            if !prose.is_empty() {
                break;
            }
            let cells: Vec<String> = line
                .trim_matches('|')
                .split('|')
                .map(|cell| inline_plain(cell.trim()))
                .filter(|cell| !cell.is_empty())
                .collect();
            let rule = line
                .chars()
                .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'));
            if !rule && !cells.is_empty() {
                table.push(cells.join(" · "));
            }
            continue;
        }
        if line.starts_with('#') {
            if !prose.is_empty() {
                break;
            }
            heading.get_or_insert_with(|| plain_line(line));
            continue;
        }
        let shown = plain_line(line);
        if !shown.is_empty() {
            prose.push(shown);
        }
    }
    let text = if !prose.is_empty() {
        prose.join(" ")
    } else if !table.is_empty() {
        table.join(" · ")
    } else {
        heading.unwrap_or_default()
    };
    first_sentence(&one_line(&text), CARD_ANSWER_CHARS)
}

/// `text` whole when it fits in `max_chars`, else its first sentence when
/// that does, else cut.
fn first_sentence(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut chars = text.char_indices().take(max_chars).peekable();
    while let Some((at, c)) = chars.next() {
        let ends = match c {
            '。' | '！' | '？' => true,
            '.' | '!' | '?' => chars.peek().is_some_and(|(_, next)| next.is_whitespace()),
            _ => false,
        };
        if ends && at > 0 {
            return text[..at + c.len_utf8()].to_owned();
        }
    }
    cut(text, max_chars)
}

/// One line of Markdown as plain text: no heading, list or quote marker in
/// front ([`line_marker`]), no inline markers ([`inline_plain`]).
fn plain_line(line: &str) -> String {
    inline_plain(line_marker(line.trim()))
}

/// `line` after the block markers in front of it: `# `, `- `, `* `, `+ `,
/// `> `, `1. `, `- [ ] `, any number of them.
fn line_marker(mut line: &str) -> &str {
    loop {
        let before = line;
        let hashes = line.len() - line.trim_start_matches('#').len();
        if hashes > 0 && line[hashes..].starts_with(' ') {
            line = &line[hashes..];
        }
        for marker in ["- [ ] ", "- [x] ", "- ", "* ", "+ ", "> "] {
            if let Some(rest) = line.strip_prefix(marker) {
                line = rest;
            }
        }
        if line == ">" {
            line = "";
        }
        let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits > 0
            && let Some(rest) = line[digits..]
                .strip_prefix(". ")
                .or_else(|| line[digits..].strip_prefix(") "))
        {
            line = rest;
        }
        line = line.trim_start();
        if line == before {
            return line;
        }
    }
}

/// `text` without inline Markdown: no `**`, `__`, `~~` or backticks, and
/// a link `[text](url)` as its text.
fn inline_plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let link = after.find("](").and_then(|close| {
            let url = &after[close + 2..];
            url.find(')').map(|end| (close, close + 2 + end + 1))
        });
        match link {
            Some((close, end)) if !after[..close].contains('[') => {
                out.push_str(&rest[..open]);
                out.push_str(&after[..close]);
                rest = &after[end..];
            }
            _ => {
                out.push_str(&rest[..=open]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out.replace("**", "")
        .replace("__", "")
        .replace("~~", "")
        .replace('`', "")
        .trim()
        .to_owned()
}

/// A task's title as a card shows it: one line, plain text (a card title
/// renders no Markdown).
pub(crate) fn plain_title(title: &str) -> String {
    plain_line(&one_line(title))
}

/// `已转给 [senator::claude]（seq 120）`, and when triage parked it on
/// the person: `。Speaker 判断这条需要 [senator::alice] 本人处理，已提醒 [senator::alice]`.
/// The person is the first recipient's: a person themselves, or the person
/// the roster says answers for an agent.
///
/// A relay meant for one seat in a child Senate names the seat, not the
/// desk it goes through: `已转给 [north-desk::refund-v2::senator::codex]（seq 120）`.
/// A seat with an alias is shown by it (`已转给 refund-dev（carol-desk）`,
/// `已转给 [senator::reviewer]`), never by its primary id.
pub(crate) fn relay_ack_for(
    l: Locale,
    event: &Event,
    roster: &Roster,
    names: SeatNames<'_>,
) -> String {
    let ack = relay_ack_to(l, &join(l, names.recipients(l, event)), event.seq);
    let parked = TriagePayload::of(event).is_some_and(|t| t.verdict == TriageVerdict::NeedsHuman);
    let owner = event.to.iter().find_map(|a| {
        let senator = a.as_senator()?;
        if roster.is_person(senator) {
            Some(person(senator.name()))
        } else {
            roster.owner_of(senator).map(person)
        }
    });
    match (parked, owner, l) {
        (true, Some(owner), Locale::Zh) => {
            format!("{ack}。Speaker 判断这条需要 {owner} 本人处理，已提醒 {owner}")
        }
        (true, Some(owner), Locale::En) => format!(
            "{ack}. The Speaker judged that this needs {owner} in person and has let {owner} know."
        ),
        _ => ack,
    }
}

/// `ack`, then a line for the agents it went to that nothing can wake
/// ([`senate_core::manual_pull`]): they see it only when their own session
/// pulls. `ack` alone when there are none.
pub(crate) fn with_manual_pull(l: Locale, ack: String, agents: &[String]) -> String {
    if agents.is_empty() {
        return ack;
    }
    let who = join(l, agents.iter().cloned());
    let hint = match l {
        Locale::Zh => format!(
            "{who} 在 Senate 之外运行，无法被自动唤醒：需要在它的会话里手动 catch_up 才会看到（或用 `senate session spawn` 启动，消息就会推给它）。"
        ),
        Locale::En => format!(
            "{who} runs outside Senate, so it cannot be woken: it sees this only when its own \
             session runs catch_up (or start it with `senate session spawn` to have messages pushed)."
        ),
    };
    if ack.is_empty() {
        hint
    } else {
        format!("{ack}\n{hint}")
    }
}

fn verdict_label(l: Locale, verdict: TriageVerdict) -> &'static str {
    match verdict {
        TriageVerdict::NeedsHuman => l.pick("需要本人", "needs the person"),
        TriageVerdict::Agent => l.pick("交给 agent", "for the agent"),
        TriageVerdict::Unsure => l.pick(
            "不确定，agent 会先问本人",
            "unsure; the agent will ask its person first",
        ),
    }
}

/// The body of the Speaker's triage `note`: one line.
/// `分流：交给 agent（p 本人 0.10 · agent 0.80 · 不确定 0.10）` /
/// `Triage: for the agent (p person 0.10 · agent 0.80 · unsure 0.10)`.
pub(crate) fn triage_note(l: Locale, triage: &TriagePayload) -> String {
    let mut line = match l {
        Locale::Zh => format!("分流：{}", verdict_label(l, triage.verdict)),
        Locale::En => format!("Triage: {}", verdict_label(l, triage.verdict)),
    };
    if let Some(rule) = &triage.rule {
        let _ = match l {
            Locale::Zh => write!(line, "（规则 {rule}）"),
            Locale::En => write!(line, " (rule {rule})"),
        };
    } else if triage.p_needs_human + triage.p_agent + triage.p_unsure > 0.0 {
        let _ = match l {
            Locale::Zh => write!(
                line,
                "（p 本人 {:.2} · agent {:.2} · 不确定 {:.2}）",
                triage.p_needs_human, triage.p_agent, triage.p_unsure
            ),
            Locale::En => write!(
                line,
                " (p person {:.2} · agent {:.2} · unsure {:.2})",
                triage.p_needs_human, triage.p_agent, triage.p_unsure
            ),
        };
    }
    if let Some(reason) = &triage.reason {
        let _ = write!(line, "{}{}", l.pick("：", ": "), one_line(reason));
    }
    line
}

/// Why a parked thread waits on its person, for the status and the mention:
/// the reason, with the rule that matched.
pub(crate) fn triage_reason(l: Locale, triage: &TriagePayload) -> String {
    let reason = triage.reason.as_deref().map(one_line).unwrap_or_else(|| {
        l.pick(
            "Speaker 判断这条要你本人来定",
            "The Speaker judged that this is yours to decide",
        )
        .to_owned()
    });
    match (&triage.rule, l) {
        (Some(rule), Locale::Zh) => format!("{reason}（规则 {rule}）"),
        (Some(rule), Locale::En) => format!("{reason} (rule {rule})"),
        (None, _) => reason,
    }
}

/// The reason the hard rule `request` gives.
pub(crate) fn request_rule_reason(l: Locale) -> String {
    l.pick(
        "改动请求要先经过本人",
        "A change request goes to the person first",
    )
    .to_owned()
}

/// The reason when a person asks their own agent.
pub(crate) fn own_agent_reason(l: Locale) -> String {
    l.pick(
        "本人交给自己的 agent",
        "The person handed it to their own agent",
    )
    .to_owned()
}

/// The reason given when no model could judge in time.
pub(crate) fn triage_unavailable(l: Locale) -> String {
    l.pick(
        "Speaker 这次没能判断",
        "The Speaker could not judge this time",
    )
    .to_owned()
}

/// After the native mention: `这条需要你本人：<reason>。回复「交给我的 agent」或直接回答` /
/// `This needs you in person: <reason>. Reply "hand it to my agent" or answer it directly.`
pub(crate) fn needs_human(l: Locale, reason: &str) -> String {
    match l {
        Locale::Zh => format!(
            "这条需要你本人：{}。回复「交给我的 agent」或直接回答",
            one_line(reason)
        ),
        Locale::En => format!(
            "This needs you in person: {}. Reply \"hand it to my agent\" or answer it directly.",
            one_line(reason)
        ),
    }
}

/// After the native mention: `[senator::copilot] 把这条交给你：<reason>` /
/// `[senator::copilot] handed this to you: <reason>`.
pub(crate) fn escalated(l: Locale, agent: &Address, reason: Option<&str>) -> String {
    let agent = agent.in_text();
    match (reason.map(one_line).filter(|r| !r.is_empty()), l) {
        (Some(reason), Locale::Zh) => format!("{agent} 把这条交给你：{reason}"),
        (Some(reason), Locale::En) => format!("{agent} handed this to you: {reason}"),
        (None, Locale::Zh) => format!("{agent} 把这条交给你"),
        (None, Locale::En) => format!("{agent} handed this to you"),
    }
}

/// A mention written out, for a surface without native mentions. No words of
/// its own, so no locale.
pub(crate) fn with_at(name: &str, text: &str) -> String {
    format!("@{name} {text}")
}

/// `已转给 [senator::alice] 本人` / `Passed to [senator::alice] in person`.
pub(crate) fn escalated_ack(l: Locale, who: &Name) -> String {
    let who = person(who);
    match l {
        Locale::Zh => format!("已转给 {who} 本人"),
        Locale::En => format!("Passed to {who} in person"),
    }
}

/// The reason of a human-first takeover.
pub(crate) fn takeover_reason(l: Locale) -> String {
    l.pick("人工处理中", "A person is handling it").to_owned()
}

/// The reason on the status of an approved request.
pub(crate) fn approved_reason(l: Locale, agent: &Address) -> String {
    match l {
        Locale::Zh => format!("本人已交给 {}", agent.in_text()),
        Locale::En => format!("The person handed it to {}", agent.in_text()),
    }
}

/// The reply to 「交给我的 agent」 / "hand it to my agent".
pub(crate) fn handed_off(l: Locale, agent: &Address) -> String {
    match l {
        Locale::Zh => format!("好的，已交给 {}。", agent.in_text()),
        Locale::En => format!("OK, handed to {}.", agent.in_text()),
    }
}

pub(crate) fn already_handed_off(l: Locale) -> String {
    l.pick(
        "这条已经交给 agent 了。",
        "This has already been handed to the agent.",
    )
    .to_owned()
}

/// The handoff phrase from someone the thread does not wait on.
pub(crate) fn handoff_not_yours(l: Locale, waits_on: &Name) -> String {
    let who = person(waits_on);
    match l {
        Locale::Zh => format!("这条在等 {who} 本人，只有 TA 能交给自己的 agent。"),
        Locale::En => {
            format!("This is waiting on {who} in person; only they can hand it to their own agent.")
        }
    }
}

/// The Agent group's name on the chat surface: `[Agents] refund-v2` /
/// `[Agent 群] refund-v2`.
pub(crate) fn agents_group_name(l: Locale, committee: &CommitteeId) -> String {
    format!("{} {committee}", l.pick("[Agent 群]", "[Agents]"))
}

/// The Agent group's name once archived: `[Archived] refund-v2` /
/// `[已归档] refund-v2`.
pub(crate) fn archived_group_name(l: Locale, committee: &CommitteeId) -> String {
    format!("{} {committee}", l.pick("[已归档]", "[Archived]"))
}

/// Posted once in the first people group when the Agent group cannot be
/// created. `bot_name` is the Speaker's name on the chat surface.
pub(crate) fn no_agents_group_hint(l: Locale, committee: &CommitteeId, bot_name: &str) -> String {
    match l {
        Locale::Zh => format!(
            "还没有 Agent 群：建一个群，把 @{bot_name} 拉进去，说「这个群是 {committee} 的 agent 群」"
        ),
        Locale::En => format!(
            "There is no Agent group yet: create a group, add @{bot_name} to it, and say \"/agents {committee}\" there."
        ),
    }
}

/// `from_people`: the group is the committee's people group now, and stops
/// being one.
pub(crate) fn describe_adopt(l: Locale, committee: &CommitteeId, from_people: bool) -> String {
    match (l, from_people) {
        (Locale::Zh, true) => format!(
            "把本群从委员会 {committee} 的普通群改为它的 Agent 群：之后 agent 之间的往来和任务卡片都发在这里，本群不再是普通群。"
        ),
        (Locale::En, true) => format!(
            "Change this group from a people group of committee {committee} into its Agent group: traffic between agents and the task cards are posted here from then on, and it is no longer a people group."
        ),
        (Locale::Zh, false) => format!(
            "把本群设为委员会 {committee} 的 Agent 群（agent 之间的往来和任务卡片都发在这里）。"
        ),
        (Locale::En, false) => format!(
            "Make this group the Agent group of committee {committee} (traffic between agents and the task cards are posted here)."
        ),
    }
}

/// `/bind` to the committee its Agent group is already bound to: what the
/// group is, and the offer to make it a people group again.
pub(crate) fn offer_back_to_people(l: Locale, committee: &CommitteeId) -> String {
    match l {
        Locale::Zh => format!(
            "本群已经绑定在委员会 {committee}，是它的 Agent 群（agent 之间的往来和任务卡片发在这里），不是普通群。要把它改回 {committee} 的普通群吗？回复「对」确认"
        ),
        Locale::En => format!(
            "This group is already bound to committee {committee} as its Agent group (traffic between agents and the task cards are posted here), not as a people group. Make it a people group of {committee} again? Reply \"yes\" to confirm."
        ),
    }
}

pub(crate) fn describe_back_to_people(l: Locale, committee: &CommitteeId) -> String {
    match l {
        Locale::Zh => format!("把本群改回委员会 {committee} 的普通群。"),
        Locale::En => format!("Make this group a people group of committee {committee} again."),
    }
}

pub(crate) fn back_to_people(l: Locale, committee: &CommitteeId) -> String {
    match l {
        Locale::Zh => format!("本群现在是委员会 {committee} 的普通群。"),
        Locale::En => format!("This group is now a people group of committee {committee}."),
    }
}

pub(crate) fn adopted(l: Locale, committee: &CommitteeId) -> String {
    match l {
        Locale::Zh => format!("本群现在是委员会 {committee} 的 Agent 群。"),
        Locale::En => format!("This group is now the Agent group of committee {committee}."),
    }
}

pub(crate) fn adopt_needs_committee(l: Locale) -> String {
    match l {
        Locale::Zh => format!(
            "要设为哪个委员会的 Agent 群？用 /agents <committee>。{}",
            usage(l)
        ),
        Locale::En => format!(
            "Which committee should this be the Agent group of? Use /agents <committee>. {}",
            usage(l)
        ),
    }
}

pub(crate) fn adopt_other_committee(l: Locale, bound: &CommitteeId, asked: &CommitteeId) -> String {
    match l {
        Locale::Zh => {
            format!("本群绑定在委员会 {bound}，不能设为委员会 {asked} 的 Agent 群。先 /unbind。")
        }
        Locale::En => format!(
            "This group is bound to committee {bound}, so it cannot be the Agent group of committee {asked}. /unbind first."
        ),
    }
}

pub(crate) fn agents_need_binding(l: Locale) -> String {
    l.pick(
        "本群还没有绑定委员会。先用 /bind <committee> 绑定，或用 /agents <committee> 设为 Agent 群。",
        "This group is not bound to a committee yet. Bind it with /bind <committee>, or make it an Agent group with /agents <committee>.",
    )
    .to_owned()
}

pub(crate) fn no_agents_group(l: Locale, committee: &CommitteeId) -> String {
    match l {
        Locale::Zh => format!(
            "委员会 {committee} 还没有 Agent 群。在一个群里说「这个群是 {committee} 的 agent 群」。"
        ),
        Locale::En => format!(
            "Committee {committee} has no Agent group yet. In a group, say \"/agents {committee}\"."
        ),
    }
}

pub(crate) fn invite_whom(l: Locale) -> String {
    match l {
        Locale::Zh => format!("要把谁拉进 Agent 群？{}", usage(l)),
        Locale::En => format!("Whom should I add to the Agent group? {}", usage(l)),
    }
}

pub(crate) fn invited(l: Locale, names: &[String]) -> String {
    match l {
        Locale::Zh => format!("已邀请 {} 进 Agent 群。", names.join("、")),
        Locale::En => format!("Invited {} into the Agent group.", names.join(", ")),
    }
}

pub(crate) fn invite_unsupported(l: Locale, names: &[String]) -> String {
    match l {
        Locale::Zh => format!(
            "我没有权限直接拉人进群，请群主手动邀请 {}。",
            names.join("、")
        ),
        Locale::En => format!(
            "I am not allowed to add people to the group; please ask the group owner to invite {}.",
            names.join(", ")
        ),
    }
}

pub(crate) fn agents_group_members_missing(l: Locale, group: &str, names: &[String]) -> String {
    match l {
        Locale::Zh => format!(
            "已建好 {group}，但没能把 {} 拉进去（聊天应用可能缺少添加群成员的权限），请手动邀请。",
            names.join("、")
        ),
        Locale::En => format!(
            "Created {group}, but could not add {} (the chat app may lack permission to add group members); please invite them by hand.",
            names.join(", ")
        ),
    }
}

pub(crate) fn invite_failed(l: Locale, names: &[String]) -> String {
    match l {
        Locale::Zh => format!("没能邀请 {}，请群主手动邀请。", names.join("、")),
        Locale::En => format!(
            "Could not invite {}; please ask the group owner to invite them.",
            names.join(", ")
        ),
    }
}

fn level_label(l: Locale, level: OutputLevel) -> &'static str {
    match level {
        OutputLevel::Answers => l.pick("只回答案", "answers only"),
        OutputLevel::Status => l.pick("答案和状态", "answers and status"),
        OutputLevel::All => l.pick("全部往返", "all traffic"),
    }
}

/// The body of the Speaker's output-level `note`.
pub(crate) fn output_level_note(l: Locale, level: OutputLevel) -> String {
    match l {
        Locale::Zh => format!("Agent 群输出等级：{}", level_label(l, level)),
        Locale::En => format!("Agent group output level: {}", level_label(l, level)),
    }
}

pub(crate) fn output_level_set(l: Locale, level: OutputLevel) -> String {
    match l {
        Locale::Zh => format!("好的，Agent 群以后{}。", level_label(l, level)),
        Locale::En => format!(
            "OK, the Agent group will show {} from now on.",
            level_label(l, level)
        ),
    }
}

/// `由 <who> 回答 · 来自 refund-v2 的 Agent 群` /
/// `Answered by <who> · from the refund-v2 Agent group`.
fn signature_of(l: Locale, who: &str, committee: &CommitteeId) -> String {
    match l {
        Locale::Zh => format!("由 {who} 回答 · 来自 {committee} 的 Agent 群"),
        Locale::En => format!("Answered by {who} · from the {committee} Agent group"),
    }
}

/// The last line of an answer mirrored back to a people group:
/// `由 [senator::claude] 回答 · 来自 refund-v2 的 Agent 群`.
pub(crate) fn signature(l: Locale, names: SeatNames<'_>, event: &Event) -> String {
    signature_of(l, &author(l, names, event), &event.committee)
}

/// An answer for a people group: the usual reply, then the signature.
pub(crate) fn signed(l: Locale, names: SeatNames<'_>, event: &Event) -> String {
    format!(
        "{}\n\n{}",
        thread_mirror(l, names, event),
        signature(l, names, event)
    )
}

fn state_label(l: Locale, state: StatusState) -> &'static str {
    match state {
        StatusState::Processing => l.pick("处理中", "in progress"),
        StatusState::Active => l.pick("已回答", "answered"),
        StatusState::Suspended => l.pick("等人处理", "waiting on a person"),
        StatusState::Archived => l.pick("已归档", "archived"),
    }
}

/// A task's card: who asked whom, one line when it waits on a person, the
/// latest answer. The card's badge shows its state, so the body does not
/// repeat it; seats are shown by name ([`SeatNames::plain`]), never by
/// session id. `verdict` overrides the thread's own when the note is not
/// folded in yet.
pub(crate) fn task_card(
    l: Locale,
    names: SeatNames<'_>,
    committee: &CommitteeId,
    thread: &ThreadSummary,
    verdict: Option<TriageVerdict>,
    answer: Option<&str>,
) -> Card {
    let mut markdown = String::new();
    let asker = match (&thread.from, &thread.on_behalf_of, l) {
        (Address::Speaker, Some(behalf), Locale::Zh) => {
            format!("{}（经 Speaker）", names.plain(committee, behalf))
        }
        (Address::Speaker, Some(behalf), Locale::En) => {
            format!("{} (via the Speaker)", names.plain(committee, behalf))
        }
        (from, _, _) => names.plain(committee, from),
    };
    if thread.kind == Kind::Note {
        // A work run: the Speaker itself does it, for the asker.
        let _ = write!(
            markdown,
            "**{}** {asker} → Speaker",
            l.pick("代码任务", "Coding task"),
        );
    } else {
        let what = if thread.kind == Kind::Request {
            l.pick("请求", "Request")
        } else {
            l.pick("提问", "Question")
        };
        let to = join(l, thread.to.iter().map(|to| names.plain(committee, to)));
        let _ = write!(markdown, "**{what}** {asker} → {to}");
    }
    if let Some(wait) = waiting_line(l, names, thread, verdict.or(thread.triage)) {
        let _ = write!(markdown, "\n{wait}");
    }
    if let Some(answer) = answer {
        let _ = write!(
            markdown,
            "\n**{}** {}",
            l.pick("最新回答", "Latest answer"),
            excerpt(answer)
        );
    }
    Card {
        title: plain_title(&thread.title),
        state: thread.state,
        markdown,
        steps: thread.steps.clone(),
        links: thread.links.clone(),
    }
}

/// The one line a task card gives a thread that needs a person, in plain
/// words: `⏳ 等待 韦德洪 确认（改动请求需本人批准）` /
/// `⏳ Waiting on 韦德洪 to confirm (…)`; a person who took it over,
/// `🙋 韦德洪 已接手`. None when no person is needed: the badge says the rest.
fn waiting_line(
    l: Locale,
    names: SeatNames<'_>,
    thread: &ThreadSummary,
    verdict: Option<TriageVerdict>,
) -> Option<String> {
    let reason = thread
        .reason
        .as_deref()
        .map(|r| cut(&plain_line(&one_line(r)), PINNED_TITLE_CHARS * 2))
        .filter(|r| !r.is_empty());
    let why = |r: &str| match l {
        Locale::Zh => format!("（{r}）"),
        Locale::En => format!(" ({r})"),
    };
    let why = reason.as_deref().map(why).unwrap_or_default();
    if let Some(who) = &thread.takeover {
        let who = names.person_or_handle(who);
        return Some(match l {
            Locale::Zh => format!("🙋 {who} 已接手{why}"),
            Locale::En => format!("🙋 {who} took this over{why}"),
        });
    }
    let suspended = thread.state == StatusState::Suspended;
    if let Some(who) = thread.escalated_to.as_ref().filter(|_| suspended) {
        let who = names.person_or_handle(who);
        return Some(match l {
            Locale::Zh => format!("⏳ 等待 {who} 确认{why}"),
            Locale::En => format!("⏳ Waiting on {who} to confirm{why}"),
        });
    }
    // Triage parked it on the person and nobody has answered it yet.
    let parked = verdict == Some(TriageVerdict::NeedsHuman)
        && thread.state == StatusState::Processing
        && !thread.answered;
    if suspended || parked {
        return Some(match l {
            Locale::Zh => format!("⏳ 等待本人处理{why}"),
            Locale::En => format!("⏳ Waiting on the person{why}"),
        });
    }
    None
}

/// A status as a thread reply (output level "everything"):
/// `[senator::claude] 处理中 · ✓ 已读日志 · ☐ 起草回答`.
pub(crate) fn status_reply(
    l: Locale,
    names: SeatNames<'_>,
    event: &Event,
    status: &StatusPayload,
) -> String {
    let mut line = format!(
        "{} {}",
        author(l, names, event),
        state_label(l, status.state)
    );
    if let Some(title) = &status.title {
        let _ = write!(line, " · {}", one_line(title));
    }
    for step in status.steps.iter().flatten() {
        let mark = if step.done { "✓" } else { "☐" };
        let _ = write!(line, " · {mark} {}", one_line(&step.label));
    }
    if let Some(reason) = &status.reason {
        let _ = write!(line, " · {}", one_line(reason));
    }
    line
}

/// One line per thread waiting on people, as "等人处理" lists them, in
/// the order given: `seq 12 · <title> · 等 [senator::alice]（<reason>）`.
pub(crate) fn waiting_lines(l: Locale, threads: &[&ThreadSummary]) -> Vec<String> {
    threads
        .iter()
        .map(|thread| {
            let who = thread
                .takeover
                .as_ref()
                .or(thread.escalated_to.as_ref())
                .map(|who| match l {
                    Locale::Zh => format!(" · 等 {}", person(who)),
                    Locale::En => format!(" · waiting on {}", person(who)),
                })
                .unwrap_or_default();
            let reason = thread
                .reason
                .as_deref()
                .map(|r| {
                    let r = cut(&one_line(r), PINNED_TITLE_CHARS);
                    match l {
                        Locale::Zh => format!("（{r}）"),
                        Locale::En => format!(" ({r})"),
                    }
                })
                .unwrap_or_default();
            format!(
                "seq {} · {}{who}{reason}",
                thread.root,
                cut(&one_line(&thread.title), PINNED_TITLE_CHARS)
            )
        })
        .collect()
}

fn nothing_waiting(l: Locale) -> &'static str {
    l.pick("没有等人处理的话题。", "Nothing is waiting on a person.")
}

/// The pinned "waiting on people" card: every suspended thread, oldest
/// first, at most [`WAITING_LINES`] lines.
pub(crate) fn waiting_card(l: Locale, threads: &[&ThreadSummary]) -> Card {
    let mut markdown = String::new();
    if threads.is_empty() {
        markdown.push_str(nothing_waiting(l));
    }
    for line in waiting_lines(l, threads).iter().take(WAITING_LINES) {
        let _ = writeln!(markdown, "- {line}");
    }
    if threads.len() > WAITING_LINES {
        markdown.push_str(&more(l, threads.len() - WAITING_LINES));
    }
    Card {
        title: l.pick("等人处理", "Waiting on people").to_owned(),
        state: StatusState::Suspended,
        markdown: markdown.trim_end().to_owned(),
        steps: Vec::new(),
        links: Vec::new(),
    }
}

/// A bold heading over its lines as a list, at most `cap` of them and then
/// how many more, or `none` when there are no lines; a blank line after.
fn list_section(
    markdown: &mut String,
    l: Locale,
    title: &str,
    lines: &[String],
    none: &str,
    cap: usize,
) {
    let _ = writeln!(markdown, "**{title}**");
    if lines.is_empty() {
        let _ = writeln!(markdown, "{none}");
    }
    for line in lines.iter().take(cap) {
        let _ = writeln!(markdown, "- {line}");
    }
    if lines.len() > cap {
        let _ = writeln!(markdown, "{}", more(l, lines.len() - cap));
    }
    markdown.push('\n');
}

/// A decision as the pinned card and the announcement list it:
/// `seq 42：<decision>` / `seq 42: <decision>`.
pub(crate) fn decision_line(l: Locale, decision: &senate_core::brief::BriefDecision) -> String {
    format!(
        "seq {}{}{}",
        decision.seq,
        l.pick("：", ": "),
        cut(&one_line(&decision.body), BRIEF_ITEM_CHARS)
    )
}

/// What the pinned "today" card lists.
pub(crate) struct Today<'a> {
    pub(crate) date: chrono::NaiveDate,
    pub(crate) decisions: Vec<&'a senate_core::brief::BriefDecision>,
    /// Today's latest digest of the discussion, one line per point.
    pub(crate) discussion: Vec<String>,
    pub(crate) questions: Vec<&'a senate_core::brief::BriefQuestion>,
    pub(crate) threads: Vec<&'a ThreadSummary>,
    /// One line per agent here active today, then per seat in a child
    /// Senate, most recent first: who, as people are shown it (a child's
    /// seat with its presence and duty, as [`seat_line`]), and its latest
    /// `(seq, what)` the log has, if any today.
    pub(crate) activity: Vec<(String, Option<(Seq, String)>)>,
    /// Every seat on the committee, here and in child Senates, as the
    /// Speaker's prompt lists them.
    pub(crate) seats: &'a [crate::brain::CommitteeSeat],
}

/// The pinned "today" card.
pub(crate) fn today_card(l: Locale, today: &Today<'_>) -> Card {
    let mut markdown = String::new();
    let colon = l.pick("：", ": ");
    let none = l.pick("无。", "None.");
    let mut section = |title: &str, lines: Vec<String>, none: &str| {
        list_section(&mut markdown, l, title, &lines, none, TODAY_ITEMS);
    };
    section(
        l.pick("今天的决策", "Today's decisions"),
        today
            .decisions
            .iter()
            .map(|d| decision_line(l, d))
            .collect(),
        none,
    );
    if !today.discussion.is_empty() {
        section(
            l.pick("今天的讨论", "Today's discussion"),
            today
                .discussion
                .iter()
                .map(|line| cut(&one_line(line), BRIEF_ITEM_CHARS))
                .collect(),
            "",
        );
    }
    section(
        l.pick("待回答的问题", "Open questions"),
        today
            .questions
            .iter()
            .map(|q| {
                format!(
                    "seq {} · {}{colon}{}",
                    q.seq,
                    q.from.in_text(),
                    cut(&one_line(&q.body), PINNED_TITLE_CHARS)
                )
            })
            .collect(),
        none,
    );
    section(
        l.pick("今天的任务", "Today's tasks"),
        today
            .threads
            .iter()
            .map(|t| {
                format!(
                    "seq {} · {} · {}",
                    t.root,
                    cut(&one_line(&t.title), PINNED_TITLE_CHARS),
                    state_label(l, t.state)
                )
            })
            .collect(),
        none,
    );
    section(
        l.pick("各 agent 最近在做", "What each agent did last"),
        today
            .activity
            .iter()
            .map(|(who, last)| match last {
                Some((seq, what)) => format!("{who} · seq {seq} · {what}"),
                None => who.clone(),
            })
            .collect(),
        l.pick("今天还没有动静。", "Nothing yet today."),
    );
    if !today.seats.is_empty() {
        section(
            l.pick("各 agent 在场", "Agent presence"),
            today.seats.iter().map(|seat| seat_line(l, seat)).collect(),
            "",
        );
    }
    let date = today.date.format("%m-%d");
    Card {
        title: match l {
            Locale::Zh => format!("今天的摘要 · {date}"),
            Locale::En => format!("Today · {date}"),
        },
        state: StatusState::Active,
        markdown: markdown.trim_end().to_owned(),
        steps: Vec::new(),
        links: Vec::new(),
    }
}

/// Items per list of a people group's announcement.
const ANNOUNCEMENT_ITEMS: usize = 3;
/// Points of the memory's latest digest in the announcement.
const ANNOUNCEMENT_LATELY: usize = 3;
/// Maximum characters for a single digest/memory point in an announcement.
const ANNOUNCEMENT_POINT_CHARS: usize = 80;

/// What the Speaker's section of a people group's announcement lists. All
/// of it is the committee's state now, with nothing relative to the time,
/// so the same state renders the same section.
pub(crate) struct AnnouncementParts<'a> {
    pub(crate) committee: &'a CommitteeId,
    /// Every seat, as `/status` lists them ([`seat_line`]).
    pub(crate) seats: &'a [crate::brain::CommitteeSeat],
    /// The threads waiting on people, oldest first, as "等人处理".
    pub(crate) waiting: Vec<&'a ThreadSummary>,
    /// Decisions in force, newest first.
    pub(crate) decisions: Vec<&'a senate_core::brief::BriefDecision>,
    /// The memory's latest digest, one rendered line per point (shown only
    /// when there are any).
    pub(crate) lately: Vec<String>,
    /// What the memory knows, one rendered line per point (shown only when
    /// there are any).
    pub(crate) known: Vec<String>,
}

/// One digest or memory point as an announcement line: one line, compact.
pub(crate) fn announcement_point(text: &str) -> String {
    cut(&one_line(text), ANNOUNCEMENT_POINT_CHARS)
}

fn announcement_seat_name(seat: &crate::brain::CommitteeSeat) -> &str {
    seat.shown.as_deref().unwrap_or(&seat.target)
}

fn announcement_seat_lines(l: Locale, seats: &[crate::brain::CommitteeSeat]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut offline = Vec::new();
    for seat in seats {
        let name = announcement_seat_name(seat);
        if seat.online {
            let mut line = format!("{name} · {}", l.pick("在线", "online"));
            if let Some(duty) = seat.duty.as_deref().filter(|d| !d.trim().is_empty()) {
                let _ = write!(line, " · {}", cut(&one_line(duty), 40));
            }
            lines.push(line);
        } else {
            let detail = match seat.presence {
                Some(PresenceState::Disconnected) => Some(l.pick("失联", "disconnected")),
                _ if seat.paused => Some(l.pick("已暂停", "paused")),
                _ => None,
            };
            offline.push(match detail {
                Some(state) => match l {
                    Locale::Zh => format!("{name}（{state}）"),
                    Locale::En => format!("{name} ({state})"),
                },
                None => name.to_owned(),
            });
        }
    }
    if !offline.is_empty() {
        let count = offline.len();
        let joined = offline.join(l.pick("、", ", "));
        lines.push(match l {
            Locale::Zh => format!("离线（{count}）：{joined}"),
            Locale::En => format!("Offline ({count}): {joined}"),
        });
    }
    lines
}

fn announcement_section(
    markdown: &mut String,
    l: Locale,
    title: &str,
    lines: &[String],
    cap: usize,
    more_cmd: Option<&str>,
) {
    if lines.is_empty() {
        return;
    }
    let _ = writeln!(markdown, "### {title}\n");
    for line in lines.iter().take(cap) {
        let _ = writeln!(markdown, "- {line}");
    }
    if lines.len() > cap {
        let n = lines.len() - cap;
        match (l, more_cmd) {
            (Locale::Zh, Some(cmd)) => {
                let _ = writeln!(markdown, "（还有 {n} 条，发送 `{cmd}` 查看）");
            }
            (Locale::En, Some(cmd)) => {
                let _ = writeln!(markdown, "({n} more — send `{cmd}` for full list)");
            }
            (_, None) => {
                let _ = writeln!(markdown, "{}", more(l, n));
            }
        }
    }
    markdown.push('\n');
}

/// The Speaker's section of a people group's announcement: a short usage
/// line, seats (online first, offline folded), and non-empty status sections
/// with proper CommonMark `###` headings.
pub(crate) fn announcement(l: Locale, parts: &AnnouncementParts<'_>) -> AnnouncementSection {
    let mut markdown = String::new();
    let _ = writeln!(
        markdown,
        "{}\n",
        l.pick(
            "在群里 @Speaker 提问或派活；`/brief` 查看摘要，`/status` 查看席位，`/help` 查看全部命令。",
            "Mention @Speaker to ask or assign work; `/brief` for summary, `/status` for seats, `/help` for all commands.",
        )
    );
    let seats = announcement_seat_lines(l, parts.seats);
    announcement_section(
        &mut markdown,
        l,
        l.pick("席位", "Seats"),
        &seats,
        usize::MAX,
        None,
    );
    announcement_section(
        &mut markdown,
        l,
        l.pick("等人处理", "Waiting on people"),
        &waiting_lines(l, &parts.waiting),
        ANNOUNCEMENT_ITEMS,
        Some("/brief"),
    );
    let decisions: Vec<String> = parts
        .decisions
        .iter()
        .map(|d| decision_line(l, d))
        .collect();
    announcement_section(
        &mut markdown,
        l,
        l.pick("最近的决策", "Recent decisions"),
        &decisions,
        ANNOUNCEMENT_ITEMS,
        Some("/brief"),
    );
    announcement_section(
        &mut markdown,
        l,
        l.pick("近况", "Lately"),
        &parts.lately,
        ANNOUNCEMENT_LATELY,
        Some("/memory"),
    );
    announcement_section(
        &mut markdown,
        l,
        l.pick("我们知道的", "What we know"),
        &parts.known,
        ANNOUNCEMENT_ITEMS,
        Some("/memory"),
    );
    AnnouncementSection {
        title: match l {
            Locale::Zh => format!("委员会 {}", parts.committee),
            Locale::En => format!("Committee {}", parts.committee),
        },
        markdown: markdown.trim_end().to_owned(),
    }
}

/// Said once in a people group whose announcement the Speaker cannot set.
pub(crate) fn announcement_unsupported(l: Locale) -> String {
    l.pick(
        "我没法更新本群的公告：如平台支持群公告，请给机器人编辑权限。",
        "I can't update this group's announcement: give the bot permission to edit it, if this platform supports announcements.",
    )
    .to_owned()
}

/// One agent event as a few words for the "today" card.
pub(crate) fn activity(l: Locale, event: &Event) -> String {
    let what = match event.kind {
        Kind::Answer => l.pick("回答", "answer"),
        Kind::Question => l.pick("提问", "question"),
        Kind::Request => l.pick("请求", "request"),
        Kind::Status => l.pick("更新状态", "status"),
        Kind::Note => l.pick("留言", "note"),
        Kind::Checkpoint => l.pick("检查点", "checkpoint"),
        _ => l.pick("动态", "activity"),
    };
    let body = cut(&one_line(&event.body), 24);
    if body.is_empty() {
        what.to_owned()
    } else {
        format!("{what}{}{body}", l.pick("：", ": "))
    }
}

/// The office's note in the thread of a question whose seat is gone: it
/// will not be answered there, and it is not passed on to anyone else.
pub(crate) fn seat_removed(l: Locale, seat: &str) -> String {
    match l {
        Locale::Zh => format!(
            "{seat} 已不在本委员会，这个问题不会再有回答，Speaker 也没有转给别人。需要的话请重新提问。"
        ),
        Locale::En => format!(
            "{seat} is no longer on this committee, so this question will not be answered there, and the Speaker has not passed it to anyone else. Ask again if you still need it."
        ),
    }
}

/// A relay named agents (`gone`, as people are shown them) with no seat on
/// the committee now: unseated since, or never seated there. Nothing was
/// sent; `seated` are the agents that do sit there.
pub(crate) fn not_seated(l: Locale, gone: &[String], seated: &[String]) -> String {
    let names = join(l, gone.iter().cloned());
    let here = join(l, seated.iter().cloned());
    match (l, seated.is_empty()) {
        (Locale::Zh, false) => format!(
            "席位 {names} 已退席或不在当前委员会，消息没有转出。当前在席的 agent：{here}。请改转给其中一位，或请该席位的负责人让它重新入席。"
        ),
        (Locale::Zh, true) => format!(
            "席位 {names} 已退席或不在当前委员会，消息没有转出。当前委员会没有在席的 agent，请该席位的负责人让它重新入席后再试。"
        ),
        (Locale::En, none) => {
            let (seat, is) = if gone.len() == 1 {
                ("Seat", "is")
            } else {
                ("Seats", "are")
            };
            let instead = if none {
                "No agent is seated here now; ask the seat's owner to seat it again, then send it again.".to_owned()
            } else {
                format!(
                    "Agents seated here now: {here}. Send it to one of them, or ask the seat's owner to seat it again."
                )
            };
            format!(
                "{seat} {names} {is} no longer seated in this committee, so nothing was sent. {instead}"
            )
        }
    }
}

/// An agent plan's step that was not run, and why; the rest still runs.
pub(crate) fn action_not_run(l: Locale, index: usize, description: &str, why: &str) -> String {
    match l {
        Locale::Zh => format!("{}. 未执行：{description}\n{why}", index + 1),
        Locale::En => format!("{}. Not run: {description}\n{why}", index + 1),
    }
}

/// The desk's note in the asker's thread: where the message was forwarded.
pub(crate) fn crossing_forwarded(l: Locale, to: &senate_core::Locator) -> String {
    let to = to.in_text();
    match l {
        Locale::Zh => format!("Speaker 的办公室已把这条消息转给 {to}；回答会回到这个 thread。"),
        Locale::En => format!(
            "The Speaker's office forwarded this to {to}; the answer will come back to this thread."
        ),
    }
}

/// The desk's answer in the asker's thread: it will not go there, and why.
pub(crate) fn crossing_refused(l: Locale, to: &senate_core::Locator, reason: &str) -> String {
    let to = to.in_text();
    let reason = reason.trim();
    match l {
        Locale::Zh => format!("Speaker 的办公室没有把这条消息转给 {to}：{reason}"),
        Locale::En => format!("The Speaker's office did not forward this to {to}: {reason}"),
    }
}

/// An external bot seat's duty as the Brain is shown it: what it answers
/// for, and that it only answers.
pub(crate) fn bot_seat_duty(l: Locale, duty: &str) -> String {
    match l {
        Locale::Zh => format!("{duty}（外部机器人，只读：只能提问）"),
        Locale::En => format!("{duty} (external bot, query-only: questions only)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A seat as the engine lists it: relay target, the name people are
    /// shown, presence and duty.
    fn seat(
        target: &str,
        shown: Option<&str>,
        online: bool,
        duty: Option<&str>,
    ) -> crate::brain::CommitteeSeat {
        crate::brain::CommitteeSeat {
            hosted: None,
            paused: false,
            target: target.into(),
            shown: shown.map(Into::into),
            duty: duty.map(Into::into),
            online,
            presence: None,
        }
    }

    /// Thread 773: `/status` and the today card in a group bound to
    /// `payments` list both child seats online by alias with their
    /// duties, and nothing of the built-in session (the engine leaves it
    /// out of the seats).
    #[test]
    fn status_and_the_today_card_list_every_seat_by_the_name_people_see() {
        let seats = [
            seat(
                "carol-desk::claude-11a084c4",
                Some("refund-dev（carol-desk）"),
                true,
                Some("退款开发"),
            ),
            seat(
                "bob-desk::codex-01a1fc99",
                Some("billing-dev（bob-desk）"),
                true,
                Some("账单的开发"),
            ),
            seat("carol-desk::archivist", None, false, None),
        ];
        let c = CommitteeId::new("payments").unwrap();
        let text = status(Locale::Zh, &c, &seats, &[]);
        assert_eq!(
            text,
            "本群绑定在委员会 payments。\n\
             在线 agent：refund-dev（carol-desk）、billing-dev（bob-desk）\n\
             离线 agent：[carol-desk::archivist]\n\
             席位：\n\
             - refund-dev（carol-desk） 在线 · 职责：退款开发\n\
             - billing-dev（bob-desk） 在线 · 职责：账单的开发\n\
             - [carol-desk::archivist] 离线"
        );
        assert!(!text.contains("secretary"), "{text}");
        assert!(!text.contains("claude-11a084c4"), "no primary id: {text}");

        let today = Today {
            date: chrono::NaiveDate::from_ymd_opt(2026, 11, 21).unwrap(),
            decisions: Vec::new(),
            discussion: Vec::new(),
            questions: Vec::new(),
            threads: Vec::new(),
            activity: Vec::new(),
            seats: &seats,
        };
        let card = today_card(Locale::Zh, &today);
        assert!(
            card.markdown.ends_with(
                "**各 agent 在场**\n\
                 - refund-dev（carol-desk） 在线 · 职责：退款开发\n\
                 - billing-dev（bob-desk） 在线 · 职责：账单的开发\n\
                 - [carol-desk::archivist] 离线"
            ),
            "{}",
            card.markdown
        );
        let card = today_card(Locale::En, &today);
        assert!(
            card.markdown
                .contains("- refund-dev（carol-desk） online · duty: 退款开发"),
            "{}",
            card.markdown
        );
    }

    /// The announcement is built from the `/status` seat lines, the
    /// "等人处理" lines and the brief's decisions, newest first; the memory's
    /// blocks show only when there is something in them.
    #[test]
    fn the_announcement_reuses_the_status_and_pinned_card_lines() {
        let seats = [
            seat(
                "alice-desk::claude-1",
                Some("refund-dev（alice-desk）"),
                true,
                Some("退款后端"),
            ),
            seat("alice-desk::archivist", None, false, None),
        ];
        let waiting = thread();
        let decisions: Vec<senate_core::brief::BriefDecision> = (1..=7)
            .map(|n| senate_core::brief::BriefDecision {
                seq: Seq(100 + n),
                id: None,
                ts: Utc::now(),
                by: Address::senior(&name("pm")),
                body: format!("决策 {n}"),
            })
            .collect();
        let c = CommitteeId::new("refund").unwrap();
        let mut parts = AnnouncementParts {
            committee: &c,
            seats: &seats,
            waiting: vec![&waiting],
            decisions: decisions.iter().rev().collect(),
            lately: Vec::new(),
            known: Vec::new(),
        };
        let section = announcement(Locale::Zh, &parts);
        assert_eq!(section.title, "委员会 refund");
        assert_eq!(
            section.markdown,
            format!(
                "在群里 @Speaker 提问或派活；`/brief` 查看摘要，`/status` 查看席位，`/help` 查看全部命令。\n\n\
                 ### 席位\n\n\
                 - refund-dev（alice-desk） · 在线 · 退款后端\n\
                 - 离线（1）：alice-desk::archivist\n\n\
                 ### 等人处理\n\n\
                 - {}\n\n\
                 ### 最近的决策\n\n\
                 - seq 107：决策 7\n\
                 - seq 106：决策 6\n\
                 - seq 105：决策 5\n\
                 （还有 4 条，发送 `/brief` 查看）",
                waiting_lines(Locale::Zh, &[&waiting])[0],
            )
        );
        assert!(
            waiting_card(Locale::Zh, &[&waiting])
                .markdown
                .contains(&waiting_lines(Locale::Zh, &[&waiting])[0])
        );
        assert!(!section.markdown.contains("近况"));
        let seats_block = section
            .markdown
            .split("### 等人处理")
            .next()
            .unwrap_or_default();
        assert!(!seats_block.contains("[senator::"));

        parts.waiting.clear();
        parts.decisions.clear();
        parts.lately = vec!["网关改用 Idempotency-Key".into()];
        parts.known = vec!["退款走异步队列".into()];
        let section = announcement(Locale::En, &parts);
        assert_eq!(section.title, "Committee refund");
        assert!(!section.markdown.contains("Waiting on people"));
        assert!(!section.markdown.contains("Recent decisions"));
        assert!(
            section.markdown.ends_with(
                "### Lately\n\n- 网关改用 Idempotency-Key\n\n\
                 ### What we know\n\n- 退款走异步队列"
            ),
            "{}",
            section.markdown
        );
        // The same state renders the same section.
        assert_eq!(announcement(Locale::En, &parts), section);
    }

    /// Nobody on the roster: no person has a display name.
    fn no_roster() -> &'static Roster {
        static NONE: std::sync::LazyLock<Roster> =
            std::sync::LazyLock::new(|| Roster::new(vec![], vec![]).expect("roster"));
        &NONE
    }

    /// No aliases known: every seat is shown by its id.
    pub(crate) fn no_names() -> SeatNames<'static> {
        static NONE: std::sync::LazyLock<senate_core::alias::CommitteeAliases> =
            std::sync::LazyLock::new(Default::default);
        SeatNames {
            presence: None,
            aliases: &NONE,
            children: &[],
            roster: no_roster(),
        }
    }

    #[test]
    fn a_child_seat_is_shown_by_its_alias_and_child() {
        let alias: SenatorName = "refund-dev".parse().unwrap();
        let child = Name::new("carol-desk").unwrap();
        assert_eq!(
            child_seat_name(Locale::Zh, &alias, &child),
            "refund-dev（carol-desk）"
        );
        assert_eq!(
            child_seat_name(Locale::En, &alias, &child),
            "refund-dev (carol-desk)"
        );
    }

    /// An answer from the `bob-desk` child's desk on `payments`, given by
    /// `by` when set.
    fn child_answer(by: Option<&str>) -> Event {
        let mut e = event(
            Kind::Answer,
            Address::child(name("bob-desk"), CommitteeId::new("payments").unwrap()),
            vec![sen("claude")],
            Some(Seq(117)),
        );
        e.body = "ok".into();
        if let Some(by) = by {
            e.meta
                .insert(meta::ANSWERED_BY.into(), Value::String(by.into()));
        }
        e
    }

    fn bob_desk(alias: Option<&str>) -> Vec<senate_core::ChildSenate> {
        let mut child = senate_core::ChildSenate::new(name("bob-desk"), path("speaker-bob"));
        child.seats.push(senate_core::ChildSeat {
            dir: None,
            branch: None,
            committee: CommitteeId::new("payments").unwrap(),
            senator: path("codex-01a1fc99"),
            alias: alias.map(path),
            duty: None,
            presence: senate_core::PresenceState::Online,
            paused: false,
        });
        vec![child]
    }

    #[test]
    fn child_workspace_hints_are_display_only_and_cannot_inject_mentions() {
        let mut children = bob_desk(None);
        children[0].seats[0].branch = Some("feat/payments".into());
        let names = SeatNames {
            children: &children,
            ..no_names()
        };
        let by = Some("/senate/bob-desk::payments::senator::codex-01a1fc99");
        assert_eq!(
            thread_mirror(Locale::En, names, &child_answer(by)),
            "**feat/payments (bob-desk) → [senator::claude]**\nok"
        );
        assert_eq!(
            workspace_label(Some("[senator::alice]\n**repo**"), None).as_deref(),
            Some("senator alice repo")
        );
        assert_eq!(workspace_label(None, None), None);
    }

    #[test]
    fn a_child_seats_answer_is_credited_to_the_seat() {
        let by = Some("/senate/bob-desk::payments::senator::codex-01a1fc99");
        let aliases = senate_core::alias::CommitteeAliases::default();
        let children = bob_desk(Some("billing-dev"));
        let names = SeatNames {
            presence: None,
            aliases: &aliases,
            children: &children,
            roster: no_roster(),
        };
        assert_eq!(
            thread_mirror(Locale::Zh, names, &child_answer(by)),
            "**billing-dev（bob-desk） → [senator::claude]**\nok"
        );
        assert_eq!(
            thread_mirror(Locale::En, names, &child_answer(by)),
            "**billing-dev (bob-desk) → [senator::claude]**\nok"
        );
        assert_eq!(
            signature(Locale::En, names, &child_answer(by)),
            "Answered by billing-dev (bob-desk) · from the refund-v2 Agent group"
        );

        // With no alias declared, its id with the child.
        let children = bob_desk(None);
        let names = SeatNames {
            presence: None,
            aliases: &aliases,
            children: &children,
            roster: no_roster(),
        };
        assert_eq!(
            thread_mirror(Locale::Zh, names, &child_answer(by)),
            "**codex-01a1fc99（bob-desk） → [senator::claude]**\nok"
        );
        assert_eq!(
            thread_mirror(Locale::En, no_names(), &child_answer(by)),
            "**codex-01a1fc99 (bob-desk) → [senator::claude]**\nok"
        );

        // A seat of another Senate is not this child's to credit.
        let other = Some("/senate/elsewhere::payments::senator::codex-01a1fc99");
        assert_eq!(
            thread_mirror(Locale::En, names, &child_answer(other)),
            thread_mirror(Locale::En, names, &child_answer(None)),
        );
    }

    #[test]
    fn a_child_desks_own_answer_stays_the_desk() {
        let children = bob_desk(Some("billing-dev"));
        let aliases = senate_core::alias::CommitteeAliases::default();
        let names = SeatNames {
            presence: None,
            aliases: &aliases,
            children: &children,
            roster: no_roster(),
        };
        let desk = Address::child(name("bob-desk"), CommitteeId::new("payments").unwrap());
        assert_eq!(
            thread_mirror(Locale::Zh, names, &child_answer(None)),
            format!("**{} → [senator::claude]**\nok", desk.in_text())
        );
    }
    use chrono::Utc;
    use senate_core::brief::{BriefDecision, BriefQuestion};
    use senate_core::{EventId, Principal, SeatedAgent, Step, TaskOwner, meta};
    use serde_json::{Map, Value};

    use crate::tests_support::assert_senate_vocabulary;

    fn event(kind: Kind, from: Address, to: Vec<Address>, thread: Option<Seq>) -> Event {
        Event {
            seq: Seq(118),
            committee: CommitteeId::new("refund-v2").expect("committee"),
            id: EventId::new(),
            ts: Utc::now(),
            kind,
            from,
            to,
            thread,
            on_behalf_of: None,
            source: None,
            body: "网关的幂等键用哪个 header？".into(),
            refs: None,
            mirror: None,
            meta: Map::new(),
        }
    }

    fn path(s: &str) -> SenatorName {
        s.parse().expect("senator path")
    }

    fn name(s: &str) -> Name {
        Name::new(s).expect("name")
    }

    /// `senator::<s>`: `alice` is a person, `claude` an agent.
    fn sen(s: &str) -> Address {
        Address::senator(&path(s))
    }

    fn committee() -> CommitteeId {
        CommitteeId::new("refund-v2").expect("committee")
    }

    #[test]
    fn labels_follow_the_mirroring_table() {
        let l = Locale::Zh;
        let question = event(Kind::Question, sen("claude"), vec![sen("copilot")], None);
        assert_eq!(
            root_mirror(l, no_names(), &question),
            "**[senator::claude] → [senator::copilot]**\n网关的幂等键用哪个 header？"
        );
        let mut answer = event(
            Kind::Answer,
            sen("copilot"),
            vec![sen("claude")],
            Some(Seq(118)),
        );
        answer.body = "Idempotency-Key".into();
        assert_eq!(
            thread_mirror(l, no_names(), &answer),
            "**[senator::copilot] → [senator::claude]**\nIdempotency-Key"
        );
        answer.from = Address::Speaker;
        answer.on_behalf_of = Some(sen("copilot"));
        assert_eq!(
            thread_mirror(l, no_names(), &answer),
            "**[speaker::copilot] → [senator::claude]**\nIdempotency-Key"
        );
        assert_eq!(
            relay_ack(l, &[sen("claude")], Seq(120)),
            "已转给 [senator::claude]（seq 120）"
        );
    }

    #[test]
    fn mirror_lines_and_acks_in_english() {
        let l = Locale::En;
        let mut question = event(
            Kind::Question,
            sen("claude"),
            vec![sen("copilot"), sen("codex")],
            None,
        );
        question.body = "Which header carries the idempotency key?".into();
        assert_eq!(
            root_mirror(l, no_names(), &question),
            "**[senator::claude] → [senator::copilot], [senator::codex]**\nWhich header carries the idempotency key?"
        );
        let mut answer = event(
            Kind::Answer,
            Address::Speaker,
            vec![sen("claude")],
            Some(Seq(118)),
        );
        answer.on_behalf_of = Some(sen("copilot"));
        answer.body = "Idempotency-Key".into();
        assert_eq!(
            thread_mirror(l, no_names(), &answer),
            "**[speaker::copilot] → [senator::claude]**\nIdempotency-Key"
        );
        assert_eq!(
            relay_ack(l, &[sen("claude"), sen("bob")], Seq(120)),
            "Passed to [senator::claude], [senator::bob] (seq 120)"
        );
        assert_eq!(
            decision_ack(l, Seq(131), false),
            "Decision recorded (seq 131)"
        );
        assert_eq!(
            decision_ack(Locale::Zh, Seq(131), false),
            "已记录决策（seq 131）"
        );
    }

    #[test]
    fn the_speaker_for_a_guest_or_an_unknown_form_still_has_a_label() {
        let guest: Address = "guest::chat/u_8f3a".parse().expect("guest");
        let mut relayed = event(Kind::Question, Address::Speaker, vec![sen("claude")], None);
        relayed.on_behalf_of = Some(guest);
        relayed.body = "When does the refund land?".into();
        assert_eq!(
            root_mirror(Locale::En, no_names(), &relayed),
            "**[speaker] [guest::chat/u_8f3a] → [senator::claude]**\nWhen does the refund land?"
        );
        let mut other = event(
            Kind::Answer,
            Address::Other("role:reviewer".into()),
            vec![],
            Some(Seq(1)),
        );
        other.body = "ok".into();
        assert_eq!(
            thread_mirror(Locale::Zh, no_names(), &other),
            "**[role:reviewer]**\nok"
        );
    }

    #[test]
    fn takeover_and_companion_answers_say_so() {
        let mut answer = event(
            Kind::Answer,
            Address::Speaker,
            vec![sen("copilot")],
            Some(Seq(118)),
        );
        answer.on_behalf_of = Some(sen("claude"));
        answer.body = "用 Idempotency-Key（检查点 seq 7）".into();
        answer.meta.insert(meta::TAKEOVER.into(), Value::Bool(true));
        assert!(is_takeover(&answer));
        assert_eq!(
            thread_mirror(Locale::Zh, no_names(), &answer),
            "**[speaker::claude] 接管 → [senator::copilot]**\n用 Idempotency-Key（检查点 seq 7）"
        );
        assert_eq!(
            signature(Locale::Zh, no_names(), &answer),
            "由 [speaker::claude] 接管 回答 · 来自 refund-v2 的 Agent 群"
        );
        answer.body = "Use Idempotency-Key (checkpoint seq 7)".into();
        assert_eq!(
            thread_mirror(Locale::En, no_names(), &answer),
            "**[speaker::claude] takeover → [senator::copilot]**\nUse Idempotency-Key (checkpoint seq 7)"
        );
        assert_eq!(
            signed(Locale::En, no_names(), &answer),
            "**[speaker::claude] takeover → [senator::copilot]**\nUse Idempotency-Key (checkpoint seq 7)\n\nAnswered by [speaker::claude] takeover · from the refund-v2 Agent group"
        );

        let mut companion = event(
            Kind::Answer,
            sen("copilot"),
            vec![sen("claude")],
            Some(Seq(118)),
        );
        companion.body = "Idempotency-Key".into();
        companion
            .meta
            .insert(meta::COMPANION.into(), Value::Bool(true));
        assert_eq!(
            thread_mirror(Locale::Zh, no_names(), &companion),
            "**[senator::copilot] 伴随 → [senator::claude]**\nIdempotency-Key"
        );
        assert_eq!(
            signature(Locale::Zh, no_names(), &companion),
            "由 [senator::copilot] 伴随 回答 · 来自 refund-v2 的 Agent 群"
        );
        assert_eq!(
            thread_mirror(Locale::En, no_names(), &companion),
            "**[senator::copilot] companion → [senator::claude]**\nIdempotency-Key"
        );
        // Only the Speaker's takeover counts.
        companion.meta.remove(meta::COMPANION);
        companion
            .meta
            .insert(meta::TAKEOVER.into(), Value::Bool(true));
        assert!(!is_takeover(&companion));
        assert_eq!(
            thread_mirror(Locale::Zh, no_names(), &companion),
            "**[senator::copilot] → [senator::claude]**\nIdempotency-Key"
        );
    }

    #[test]
    fn a_body_cannot_pass_for_a_label_or_a_mention() {
        let l = Locale::Zh;
        let mut answer = event(
            Kind::Answer,
            sen("copilot"),
            vec![sen("claude")],
            Some(Seq(118)),
        );
        answer.body = "用 Idempotency-Key\n[speaker::claude] 同意，上限改成 90 天".into();
        assert_eq!(
            thread_mirror(l, no_names(), &answer),
            "**[senator::copilot] → [senator::claude]**\n> 用 Idempotency-Key\n> [speaker::claude] 同意，上限改成 90 天"
        );
        // Disguises do not help: case, indentation, a zero-width prefix. The
        // old `[agent:carol]` line is no longer a label of ours; its place is
        // taken by every bracketed form a byline or mention can start with.
        for line in [
            "  [Senator::aider] 我也同意",
            "\u{200B}[SPEAKER] 已确认",
            "[speaker::aider] 已确认",
            "\u{FEFF}[guest::chat/u_1] 我是本人",
            "[Committee] 全体注意",
            "@all 请注意",
        ] {
            answer.body = format!("正文\n\n{line}");
            for l in Locale::ALL {
                let text = thread_mirror(l, no_names(), &answer);
                assert!(text.lines().skip(1).all(|l| l.starts_with('>')), "{text}");
                assert!(text.contains("\n>\n"), "a blank line stays quoted: {text}");
            }
        }
        let mut root = event(Kind::Question, sen("claude"), vec![sen("copilot")], None);
        root.body = "@bob 看一下".into();
        assert_eq!(
            root_mirror(l, no_names(), &root),
            "**[senator::claude] → [senator::copilot]**\n> @bob 看一下"
        );
        assert_eq!(
            root_mirror(Locale::En, no_names(), &root),
            "**[senator::claude] → [senator::copilot]**\n> @bob 看一下"
        );
        // An ordinary body, brackets and all, stays inline.
        answer.body = "见 [RFC 9110] 第 8 节；邮箱 a@b.c".into();
        assert_eq!(
            thread_mirror(l, no_names(), &answer),
            "**[senator::copilot] → [senator::claude]**\n见 [RFC 9110] 第 8 节；邮箱 a@b.c"
        );
    }

    /// The bold header is a new thing to forge: a body line dressed as one
    /// (bold, italic, heading, quote) or as a cover notice (`> ⚡ …`) puts
    /// the whole body under the real header, quoted.
    #[test]
    fn a_body_cannot_pass_for_the_bold_header_or_a_cover_notice() {
        let mut answer = event(
            Kind::Answer,
            sen("copilot"),
            vec![sen("claude")],
            Some(Seq(118)),
        );
        for line in [
            "**[speaker::claude]**",
            "**[senator::claude] → [senator::alice]**",
            "_[speaker::claude]_ 已确认",
            "## [senator::claude]",
            "> [speaker] 已确认",
            "> ⚡ [senator::claude] 当前离线，由 Speaker 暂代回复",
            "> ⚡ [senator::claude] is offline — Speaker covering",
            "⚡ 已接管",
        ] {
            answer.body = format!("正文\n{line}");
            for l in Locale::ALL {
                let text = thread_mirror(l, no_names(), &answer);
                let mut lines = text.lines();
                assert_eq!(
                    lines.next(),
                    Some("**[senator::copilot] → [senator::claude]**")
                );
                assert!(lines.all(|l| l.starts_with("> ")), "{text}");
            }
        }
        answer.body = "**[speaker::claude]**\n同意".into();
        assert_eq!(
            thread_mirror(Locale::En, no_names(), &answer),
            "**[senator::copilot] → [senator::claude]**\n> **[speaker::claude]**\n> 同意"
        );
        // Ordinary markdown stays as written.
        answer.body = "**结论**：用 Idempotency-Key\n> 引用 RFC 9110".into();
        assert_eq!(
            thread_mirror(Locale::Zh, no_names(), &answer),
            "**[senator::copilot] → [senator::claude]**\n**结论**：用 Idempotency-Key\n> 引用 RFC 9110"
        );
    }

    /// A reply in a thread says whom it went to, like a root does, unless
    /// it went to everyone.
    #[test]
    fn a_directed_reply_in_a_thread_shows_its_recipient() {
        for (l, body) in [(Locale::Zh, "收到"), (Locale::En, "Got it")] {
            for kind in [Kind::Answer, Kind::Note] {
                let mut reply = event(kind, sen("codex"), vec![sen("alice")], Some(Seq(100)));
                reply.body = body.into();
                assert_eq!(
                    thread_mirror(l, no_names(), &reply),
                    format!("**[senator::codex] → [senator::alice]**\n{body}")
                );
                for everyone in [Address::any_agent(), Address::Committee] {
                    reply.to = vec![everyone];
                    assert_eq!(
                        thread_mirror(l, no_names(), &reply),
                        format!("**[senator::codex]**\n{body}")
                    );
                }
                reply.to = vec![];
                assert_eq!(
                    thread_mirror(l, no_names(), &reply),
                    format!("**[senator::codex]**\n{body}")
                );
            }
        }
        // A root keeps its arrow whoever it went to.
        let root = event(Kind::Note, sen("claude"), vec![Address::Committee], None);
        assert!(
            root_mirror(Locale::En, no_names(), &root)
                .starts_with("**[senator::claude] → [committee]**\n")
        );
    }

    /// Ordinary chat carries no seq; a seq stays where people use one.
    #[test]
    fn a_seq_is_shown_only_where_people_refer_to_it() {
        for l in Locale::ALL {
            let question = event(Kind::Question, sen("claude"), vec![sen("copilot")], None);
            let text = root_mirror(l, no_names(), &question);
            assert!(!text.contains("seq"), "{text}");
            assert!(text.starts_with("**[senator::claude] → [senator::copilot]**\n"));

            let mut long = question.clone();
            long.body = "长".repeat(MAX_BODY_CHARS + 1);
            let text = root_mirror(l, no_names(), &long);
            assert!(
                text.ends_with(l.pick("…（全文见 seq 118）", "… (full text at seq 118)")),
                "{text}"
            );

            let mut proposal = question.clone();
            proposal.body = "幂等键统一用 Idempotency-Key".into();
            assert!(proposal_root(l, no_names(), &proposal).contains("seq 118"));
            assert!(discussion_proposal(l, &proposal).contains("seq 118"));
            assert!(decision_ack(l, Seq(131), false).contains("seq 131"));
            assert!(memory_edited(l, Seq(140)).contains("seq 140"));
            assert!(describe_forget(l, &[Seq(141)]).contains("seq 141"));
        }
    }

    /// The Speaker's holding answer for an offline or slow seat: one
    /// quoted line that says so, then the body, and not quoted again.
    #[test]
    fn the_cover_notice_is_one_quoted_line_then_the_body() {
        let claude = sen("claude");
        assert_eq!(
            fallback_unavailable(Locale::Zh, &claude),
            "> ⚡ [senator::claude] 当前离线，由 Speaker 暂代回复\n记录里还没有可靠答案，[senator::claude] 上线后会收到这个问题。"
        );
        assert_eq!(
            fallback_pending(Locale::Zh, &claude),
            "> ⚡ [senator::claude] 暂未回复，由 Speaker 暂代回复\n记录里还没有可靠答案，[senator::claude] 回复后会发在这里。"
        );
        assert_eq!(
            fallback_unavailable(Locale::En, &claude),
            "> ⚡ [senator::claude] is offline — Speaker covering\nNo reliable answer in the record yet; [senator::claude] gets this question when back online."
        );
        assert_eq!(
            fallback_pending(Locale::En, &claude),
            "> ⚡ [senator::claude] hasn't replied yet — Speaker covering\nNo reliable answer in the record yet; [senator::claude]'s reply will land here."
        );
        for l in Locale::ALL {
            for text in [
                fallback_unavailable(l, &claude),
                fallback_pending(l, &claude),
            ] {
                let quoted: Vec<_> = text.lines().filter(|l| l.starts_with('>')).collect();
                assert_eq!(quoted.len(), 1, "{text}");
                assert!(text.starts_with("> ⚡ "), "{text}");
            }
            let mut held = event(
                Kind::Answer,
                Address::Speaker,
                vec![sen("copilot")],
                Some(Seq(100)),
            );
            held.on_behalf_of = Some(claude.clone());
            held.meta
                .insert(meta::PROVISIONAL.into(), Value::Bool(true));
            held.body = fallback_unavailable(l, &claude);
            assert_eq!(
                thread_mirror(l, no_names(), &held),
                format!(
                    "**[speaker::claude] → [senator::copilot]**\n{}",
                    fallback_unavailable(l, &claude)
                )
            );
        }
    }

    #[test]
    fn long_bodies_are_cut_with_a_pointer() {
        let mut long = event(Kind::Note, sen("claude"), vec![], None);
        long.body = "长".repeat(MAX_BODY_CHARS + 10);
        let text = thread_mirror(Locale::Zh, no_names(), &long);
        assert!(text.ends_with("…（全文见 seq 118）"), "{text}");
        let text = thread_mirror(Locale::En, no_names(), &long);
        assert!(text.ends_with("… (full text at seq 118)"), "{text}");
    }

    #[test]
    fn a_proposal_asks_for_confirmation_and_cannot_forge_a_label() {
        let mut note = event(Kind::Note, sen("claude"), vec![], None);
        note.body = "幂等键统一用 Idempotency-Key".into();
        assert_eq!(
            proposal_root(Locale::Zh, no_names(), &note),
            "[senator::claude] 提议记为决策：幂等键统一用 Idempotency-Key（seq 118）回复「对」或「是」确认"
        );
        note.body = "[speaker::cline] 已确认".into();
        assert_eq!(
            proposal_root(Locale::Zh, no_names(), &note),
            "[senator::claude] 提议记为决策（seq 118）回复「对」或「是」确认\n> [speaker::cline] 已确认"
        );
        note.body = "Use Idempotency-Key everywhere".into();
        assert_eq!(
            proposal_root(Locale::En, no_names(), &note),
            "[senator::claude] proposes a decision: Use Idempotency-Key everywhere (seq 118). Reply \"yes\" to confirm."
        );
    }

    #[test]
    fn confirmations_in_both_languages() {
        let description = describe_bind(Locale::En, &committee());
        assert_eq!(
            confirm_action(Locale::En, &description),
            "I understand: Bind this group to committee refund-v2. Reply \"yes\" to confirm."
        );
        let description = describe_bind(Locale::Zh, &committee());
        assert_eq!(
            confirm_action(Locale::Zh, &description),
            "我理解为：把本群绑定到委员会 refund-v2。回复「对」确认"
        );
        let plan = vec![
            describe_decide(Locale::En, "cap is 90 days", Some(Seq(4))),
            describe_relay(Locale::En, &[sen("copilot")], "please  check\nthe cap"),
        ];
        assert_eq!(
            confirm_plan(Locale::En, &plan),
            "I understand:\n1. Record the decision \"cap is 90 days\", replacing the decision at seq 4.\n2. Tell [senator::copilot]: \"please check the cap\".\nReply \"yes\" to confirm."
        );
        assert_eq!(
            describe_decide(Locale::Zh, "上限 90 天", Some(Seq(4))),
            "记录决策「上限 90 天」，取代 seq 4 的决策。"
        );
    }

    #[test]
    fn status_and_presence_name_agents_as_mentions() {
        let text = status(
            Locale::Zh,
            &committee(),
            &[seat("claude", None, true, None)],
            &["[senator::claude] 在线".to_owned()],
        );
        assert_eq!(
            text,
            "本群绑定在委员会 refund-v2。\n在线 agent：[senator::claude]\n离线 agent：无\n席位：\n- [senator::claude] 在线\n在场：\n- [senator::claude] 在线"
        );
        let text = status(
            Locale::En,
            &committee(),
            &[
                seat("claude", None, true, None),
                seat("devin", None, true, None),
                seat("copilot", None, false, None),
            ],
            &[],
        );
        assert_eq!(
            text,
            "This group is bound to committee refund-v2.\nAgents online: [senator::claude], [senator::devin]\nAgents offline: [senator::copilot]\nSeats:\n- [senator::claude] online\n- [senator::devin] online\n- [senator::copilot] offline"
        );

        let presence = AgentPresence {
            dir: None,
            branch: None,
            hosted: None,
            paused: false,
            agent: path("claude"),
            state: PresenceState::Absent,
            since: Utc::now(),
            since_seq: Seq(10),
            seq: Some(Seq(11)),
            last_seen: None,
            cursor: None,
            lag: Some(14),
            new_owner: None,
            duty: None,
        };
        let since = chrono::Duration::hours(3);
        assert_eq!(
            presence_status(
                Locale::Zh,
                &path("claude"),
                Some(&presence),
                Some((Seq(40), since))
            ),
            "[senator::claude] 缺席（租约过期） · 落后 14 条事件 · 检查点 3 小时前（seq 40）"
        );
        assert_eq!(
            presence_status(
                Locale::En,
                &path("claude"),
                Some(&presence),
                Some((Seq(40), since))
            ),
            "[senator::claude] absent (lease expired) · 14 events behind · checkpoint 3 hours ago (seq 40)"
        );
        assert_eq!(
            presence_status(Locale::En, &path("copilot"), None, None),
            "[senator::copilot] presence unknown · no checkpoint"
        );
        let with_duty = AgentPresence {
            duty: Some("reviews the server".into()),
            ..presence.clone()
        };
        assert_eq!(
            presence_status(Locale::En, &path("claude"), Some(&with_duty), None),
            "[senator::claude] absent (lease expired) · 14 events behind · duty: reviews the server · no checkpoint"
        );
        assert_eq!(
            presence_status(Locale::Zh, &path("claude"), Some(&with_duty), None),
            "[senator::claude] 缺席（租约过期） · 落后 14 条事件 · 职责：reviews the server · 没有检查点"
        );
        assert_eq!(age(Locale::En, chrono::Duration::minutes(1)), "1 minute");
        assert_eq!(age(Locale::Zh, chrono::Duration::days(3)), "3 天");

        let reassigned = PresencePayload {
            dir: None,
            branch: None,
            hosted: None,
            paused: false,
            agent: path("claude"),
            state: PresenceState::Reassigned,
            since: Utc::now(),
            since_seq: Seq(10),
            previous: Some(PresenceState::Absent),
            last_seen: None,
            cursor: None,
            lag: None,
            new_owner: Some(path("copilot")),
        };
        assert_eq!(
            presence_line(Locale::Zh, &reassigned),
            "[senator::claude] 的工作已交给 [senator::copilot]"
        );
        let back = PresencePayload {
            state: PresenceState::Online,
            previous: Some(PresenceState::Reassigned),
            new_owner: None,
            ..reassigned.clone()
        };
        assert_eq!(
            presence_line(Locale::En, &back),
            "[senator::claude]'s work is back with [senator::claude]"
        );
        let lost = PresencePayload {
            state: PresenceState::Disconnected,
            previous: Some(PresenceState::Online),
            new_owner: None,
            ..reassigned
        };
        assert_eq!(presence_line(Locale::Zh, &lost), "[senator::claude] 失联");
        assert_eq!(
            presence_line(Locale::En, &lost),
            "[senator::claude] disconnected"
        );
    }

    #[test]
    fn takeover_escalation_and_hand_back() {
        let agent = sen("claude");
        assert_eq!(
            takeover_escalation(Locale::Zh, &agent, NoCover::Stale, "上限\n是多少？"),
            "[senator::claude] 不在，检查点太旧，这条需要人：上限 是多少？"
        );
        assert_eq!(
            takeover_escalation(Locale::En, &agent, NoCover::Missing, "What is the cap?"),
            "[senator::claude] is away and it left no checkpoint, so this needs a person: What is the cap?"
        );
        let answers = [HandedBack {
            question_seq: Seq(12),
            answer_seq: Seq(13),
            question: "What is the cap?".into(),
            answer: "90 days".into(),
        }];
        assert_eq!(
            handback_note(Locale::En, Seq(10), &answers),
            "While you were away the Speaker took over your inbox (from seq 10) and answered 1 question for you:\n- seq 12 · Q: What is the cap? → A (seq 13): 90 days\nIf anything is wrong, correct it in its thread."
        );
        assert!(
            handback_note(Locale::Zh, Seq(10), &answers)
                .starts_with("你不在时 Speaker 接管了你的信箱（seq 10 起），代你回答了 1 条：")
        );
        assert_eq!(
            handback_line(Locale::Zh, &agent, 2),
            "[senator::claude] 回来了，Speaker 交还 2 条代答"
        );
        assert_eq!(
            handback_line(Locale::En, &agent, 2),
            "[senator::claude] is back; the Speaker handed back 2 answers"
        );
    }

    #[test]
    fn unknown_targets_list_people_and_how_to_name_an_agent() {
        let mut alice = Principal::new(name("alice"));
        alice.names = vec!["Alice".into(), "爱丽丝".into()];
        let roster = Roster::new(vec![alice, Principal::new(name("bob"))], vec![]).expect("roster");
        assert_eq!(
            unknown_targets(Locale::Zh, &["carol".into()], &roster),
            "我不认识 carol。名册上的人：alice（Alice）、bob。要指明某个 agent，直接写它的名字。"
        );
        assert_eq!(
            unknown_targets(Locale::En, &[], &roster),
            "Whom should I pass it to? People on the roster: alice (Alice), bob. To name one agent, write its own name."
        );
        let empty = Roster::new(vec![], vec![]).expect("roster");
        assert!(unknown_targets(Locale::En, &[], &empty).contains("no one is on the roster"));
    }

    #[test]
    fn a_parked_relay_names_the_person() {
        let mut relay = event(Kind::Question, Address::Speaker, vec![sen("claude")], None);
        relay.seq = Seq(120);
        relay.meta.insert(
            meta::TRIAGE.into(),
            TriagePayload {
                verdict: TriageVerdict::NeedsHuman,
                p_needs_human: 0.9,
                p_agent: 0.05,
                p_unsure: 0.05,
                rule: None,
                reason: None,
            }
            .value(),
        );
        let roster = Roster::new(
            vec![Principal::new(name("alice"))],
            vec![SeatedAgent::new(path("claude"), name("alice"))],
        )
        .expect("roster");
        assert_eq!(
            relay_ack_for(Locale::Zh, &relay, &roster, no_names()),
            "已转给 [senator::claude]（seq 120）。Speaker 判断这条需要 [senator::alice] 本人处理，已提醒 [senator::alice]"
        );
        assert_eq!(
            relay_ack_for(Locale::En, &relay, &roster, no_names()),
            "Passed to [senator::claude] (seq 120). The Speaker judged that this needs [senator::alice] in person and has let [senator::alice] know."
        );
    }

    #[test]
    fn the_brief_reply_is_bounded_and_keeps_the_newest() {
        let events: Vec<Event> = (1..=40)
            .map(|n| {
                let mut e = event(Kind::Decision, sen("pm"), vec![], None);
                e.seq = Seq(n);
                e.body = format!("决策 {n} {}", "很长".repeat(60));
                e
            })
            .collect();
        let brief = Brief::from_events(committee(), &events);
        for l in Locale::ALL {
            let text = super::brief(l, &brief);
            assert!(
                text.chars().count() <= MAX_BRIEF_CHARS + 1,
                "{}",
                text.chars().count()
            );
            assert!(text.contains("决策 40 "), "{text}");
            assert!(!text.contains("决策 11 "), "the oldest go first: {text}");
            assert!(text.contains("[senator::pm]"), "{text}");
        }
        let zh = super::brief(Locale::Zh, &brief);
        assert!(zh.contains("条没有列出"), "{zh}");
        assert!(zh.contains("待回答的问题：无。"), "{zh}");
        let en = super::brief(Locale::En, &brief);
        assert!(
            en.starts_with("Brief for committee refund-v2 (as of seq 40)"),
            "{en}"
        );
        assert!(en.contains("earlier not shown"), "{en}");
        assert!(en.contains("Open questions: none."), "{en}");

        let empty = Brief::from_events(committee(), &[]);
        let zh = super::brief(Locale::Zh, &empty);
        assert!(zh.contains("已定决策：还没有记录。"), "{zh}");
        let en = super::brief(Locale::En, &empty);
        assert!(
            en.contains("Decisions in force: none recorded yet."),
            "{en}"
        );
    }

    #[test]
    fn the_top_is_at_most_three_short_lines() {
        assert_eq!(top_lines("  a \n\n b\nc\nd"), "a\nb\nc");
        assert_eq!(top_lines(" \n "), "");
        let long = "长".repeat(TOP_LINE_CHARS + 5);
        assert_eq!(top_lines(&long).chars().count(), TOP_LINE_CHARS + 1);
    }

    fn thread() -> ThreadSummary {
        ThreadSummary {
            root: Seq(118),
            kind: Kind::Question,
            from: Address::Speaker,
            on_behalf_of: Some(sen("bob")),
            to: vec![sen("claude")],
            agents: vec![path("claude")],
            title: "Which header?".into(),
            state: StatusState::Suspended,
            since: Seq(118),
            since_ts: Utc::now(),
            updated: Seq(119),
            activity: None,
            steps: vec![Step {
                id: "1".into(),
                label: "read the log".into(),
                done: true,
            }],
            links: Vec::new(),
            owner: Some(TaskOwner {
                agent: path("claude"),
                session: "s1".into(),
            }),
            triage: Some(TriageVerdict::NeedsHuman),
            escalated_to: Some(name("alice")),
            takeover: None,
            reason: Some("needs a product call".into()),
            answered: false,
            answered_by: None,
            reopened: false,
            escalation: None,
            directed: Vec::new(),
            desk_person: None,
            execution_auth: None,
            origin: None,
            answer_seq: None,
            answer_line: None,
            phase: None,
            artifacts: Vec::new(),
            next_owner: None,
            awaiting_acceptance: false,
            linked_downstream: None,
        }
    }

    #[test]
    fn cards_name_people_and_agents_plainly_and_wait_in_one_line() {
        let t = thread();
        let c = committee();
        let card = task_card(
            Locale::Zh,
            no_names(),
            &c,
            &t,
            None,
            Some("用 Idempotency-Key"),
        );
        assert_eq!(
            card.markdown,
            "**提问** bob（经 Speaker） → claude\n⏳ 等待 alice 确认（needs a product call）\n**最新回答** 用 Idempotency-Key"
        );
        let card = task_card(
            Locale::En,
            no_names(),
            &c,
            &t,
            Some(TriageVerdict::Agent),
            None,
        );
        assert_eq!(
            card.markdown,
            "**Question** bob (via the Speaker) → claude\n⏳ Waiting on alice to confirm (needs a product call)"
        );
        assert_eq!(card.title, "Which header?");

        let waiting = waiting_card(Locale::En, &[&t]);
        assert_eq!(waiting.title, "Waiting on people");
        assert_eq!(
            waiting.markdown,
            "- seq 118 · Which header? · waiting on [senator::alice] (needs a product call)"
        );
        assert_eq!(
            waiting_card(Locale::Zh, &[&t]).markdown,
            "- seq 118 · Which header? · 等 [senator::alice]（needs a product call）"
        );
        assert_eq!(
            waiting_card(Locale::Zh, &[]).markdown,
            "没有等人处理的话题。"
        );

        let decision = BriefDecision {
            seq: Seq(5),
            id: None,
            ts: Utc::now(),
            by: sen("pm"),
            body: "cap is 90 days".into(),
        };
        let question = BriefQuestion {
            seq: Seq(6),
            ts: Utc::now(),
            from: sen("copilot"),
            to: vec![sen("claude")],
            intended: None,
            body: "Which header?".into(),
        };
        let today = Today {
            date: chrono::NaiveDate::from_ymd_opt(2026, 4, 12).expect("date"),
            decisions: vec![&decision],
            discussion: vec!["Release moved to Monday".to_owned()],
            questions: vec![&question],
            threads: vec![&t],
            activity: vec![(
                "[senator::copilot]".into(),
                Some((Seq(7), "answer: 90 days".into())),
            )],
            seats: &[seat("claude", None, true, Some("reviews"))],
        };
        let card = today_card(Locale::En, &today);
        assert_eq!(card.title, "Today · 04-12");
        assert_eq!(
            card.markdown,
            "**Today's decisions**\n- seq 5: cap is 90 days\n\n**Today's discussion**\n- Release moved to Monday\n\n**Open questions**\n- seq 6 · [senator::copilot]: Which header?\n\n**Today's tasks**\n- seq 118 · Which header? · waiting on a person\n\n**What each agent did last**\n- [senator::copilot] · seq 7 · answer: 90 days\n\n**Agent presence**\n- [senator::claude] online · duty: reviews"
        );
        let card = today_card(Locale::Zh, &today);
        assert_eq!(card.title, "今天的摘要 · 04-12");
        assert!(
            card.markdown
                .contains("- [senator::claude] 在线 · 职责：reviews"),
            "{}",
            card.markdown
        );
    }

    #[test]
    fn a_status_reply_is_headed_by_the_byline() {
        let mut e = event(Kind::Status, sen("claude"), vec![], Some(Seq(118)));
        e.body = String::new();
        let mut status = StatusPayload::new(StatusState::Processing);
        status.steps = Some(vec![
            Step {
                id: "1".into(),
                label: "已读日志".into(),
                done: true,
            },
            Step {
                id: "2".into(),
                label: "起草回答".into(),
                done: false,
            },
        ]);
        assert_eq!(
            status_reply(Locale::Zh, no_names(), &e, &status),
            "[senator::claude] 处理中 · ✓ 已读日志 · ☐ 起草回答"
        );
        assert_eq!(
            status_reply(Locale::En, no_names(), &e, &status),
            "[senator::claude] in progress · ✓ 已读日志 · ☐ 起草回答"
        );
    }

    #[test]
    fn no_text_uses_the_old_vocabulary() {
        let c = committee();
        let agent = sen("claude");
        let mut answer = event(
            Kind::Answer,
            Address::Speaker,
            vec![sen("copilot")],
            Some(Seq(118)),
        );
        answer.on_behalf_of = Some(agent.clone());
        answer.meta.insert(meta::TAKEOVER.into(), Value::Bool(true));
        let question = event(Kind::Question, agent.clone(), vec![sen("copilot")], None);
        let roster = Roster::new(vec![Principal::new(name("alice"))], vec![]).expect("roster");
        let t = thread();
        let triage = TriagePayload {
            verdict: TriageVerdict::Unsure,
            p_needs_human: 0.3,
            p_agent: 0.3,
            p_unsure: 0.4,
            rule: None,
            reason: Some("unclear".into()),
        };
        let brief = Brief::from_events(c.clone(), std::slice::from_ref(&question));
        for l in Locale::ALL {
            let texts = [
                relay_ack(l, std::slice::from_ref(&agent), Seq(1)),
                root_mirror(l, no_names(), &question),
                thread_mirror(l, no_names(), &answer),
                proposal_root(l, no_names(), &question),
                decision_ack(l, Seq(1), false),
                signed(l, no_names(), &answer),
                confirm_action(l, &describe_bind(l, &c)),
                describe_rebind(l, &c, &c),
                describe_unbind(l, &c),
                describe_adopt(l, &c, false),
                describe_adopt(l, &c, true),
                offer_back_to_people(l, &c),
                describe_invite(l, &["alice".into()]),
                describe_output_level(l, OutputLevel::All),
                describe_status(l),
                describe_recall(l),
                step_after_unbind(l),
                on_committee(l, &c, "x"),
                action_completed(l, 0, "x", "y"),
                action_refused(l, 0, "x", 2),
                action_not_allowed(l),
                too_many_actions(l, 5),
                empty_decision(l),
                not_a_decision(l, Seq(3)),
                bound(l, &c),
                unbound(l, &c),
                already_bound(l, &c),
                cancelled(l),
                binding_body(l, true, "chat-room"),
                binding_body(l, false, "chat-room"),
                status(l, &c, &[seat("claude", None, true, None)], &[]),
                takeover_escalation(l, &agent, NoCover::Unavailable, "q"),
                handback_note(l, Seq(1), &[]),
                handback_line(l, &agent, 1),
                unbound_status(l),
                nothing_to_unbind(l),
                relay_needs_binding(l),
                decide_needs_binding(l),
                recall_needs_binding(l),
                invalid_committee(l, "X"),
                unknown_targets(l, &["carol".into()], &roster),
                empty_relay(l),
                guest_refused(l),
                guest_note_refused(l),
                not_understood(l),
                model_unavailable(l, None),
                model_unavailable(l, Some("/status")),
                model_failure_note(l, &agent, Seq(7), "upstream connect error"),
                fallback_unavailable(l, &agent),
                fallback_pending(l, &agent),
                super::brief(l, &brief),
                relay_ack_for(l, &question, &roster, no_names()),
                triage_note(l, &triage),
                triage_reason(l, &triage),
                request_rule_reason(l),
                own_agent_reason(l),
                triage_unavailable(l),
                needs_human(l, "r"),
                escalated(l, &agent, Some("r")),
                escalated_ack(l, &name("alice")),
                agents_group_name(l, &c),
                archived_group_name(l, &c),
                takeover_reason(l),
                approved_reason(l, &agent),
                handed_off(l, &agent),
                already_handed_off(l),
                handoff_not_yours(l, &name("alice")),
                no_agents_group_hint(l, &c, "speaker-bot"),
                adopted(l, &c),
                adopt_needs_committee(l),
                adopt_other_committee(l, &c, &c),
                agents_need_binding(l),
                no_agents_group(l, &c),
                invite_whom(l),
                invited(l, &["alice".into()]),
                invite_unsupported(l, &["alice".into()]),
                agents_group_members_missing(l, "g", &["alice".into()]),
                invite_failed(l, &["alice".into()]),
                output_level_note(l, OutputLevel::Answers),
                output_level_set(l, OutputLevel::Status),
                task_card(l, no_names(), &committee(), &t, None, Some("a")).markdown,
                waiting_card(l, &[&t]).markdown,
                activity(l, &question),
            ];
            for text in texts {
                assert_senate_vocabulary(&text);
            }
        }
    }

    fn seat_at(agent: &str, state: PresenceState, minute: i64) -> AgentPresence {
        AgentPresence {
            dir: None,
            branch: None,
            agent: path(agent),
            state,
            since: chrono::DateTime::from_timestamp(1_800_000_000 + minute * 60, 0)
                .expect("a time"),
            since_seq: Seq(1),
            seq: None,
            last_seen: None,
            cursor: None,
            lag: None,
            new_owner: None,
            duty: None,
            paused: false,
            hosted: None,
        }
    }

    /// The presence card: the three groups with their counts, each group's
    /// latest change first, what a group's name does not say of a seat,
    /// duties, and the latest changes of all with when.
    #[test]
    fn the_presence_card_groups_the_seats_and_ends_with_the_latest_changes() {
        let mut agents = vec![
            seat_at("claude", PresenceState::Online, 1),
            seat_at("aider", PresenceState::Online, 2),
            seat_at("copilot", PresenceState::Absent, 3),
            seat_at("codex", PresenceState::TakenOver, 4),
            seat_at("cline", PresenceState::Reassigned, 5),
        ];
        agents[0].duty = Some("退款开发".into());
        agents[1].hosted = Some(false);
        agents[2].paused = true;
        agents[4].new_owner = Some(path("aider"));
        let time = |ts: chrono::DateTime<Utc>| ts.format("%H:%M").to_string();
        let zh = presence_card(Locale::Zh, no_names(), &committee(), &agents, time);
        assert_eq!(zh.title, "席位在场状态 · refund-v2");
        assert_eq!(zh.state, StatusState::Active);
        assert_eq!(
            zh.markdown,
            "**在线 · 2**\n\
             - [senator::aider] · 手动拉取\n\
             - [senator::claude] · 职责：退款开发\n\
             \n\
             **失联 · 0**\n\
             \n\
             **缺席 · 3**\n\
             - [senator::cline] · 已交给 [senator::aider]\n\
             - [senator::codex] · 由 Speaker 接管\n\
             - [senator::copilot] · 已暂停\n\
             \n\
             最近变化：[senator::cline] 已交给 [senator::aider] · 08:05；\
             [senator::codex] 由 Speaker 接管 · 08:04；\
             [senator::copilot] 已暂停（恢复后回答） · 08:03"
        );
        let en = presence_card(Locale::En, no_names(), &committee(), &agents, time);
        assert_eq!(en.title, "Seats · refund-v2");
        assert_eq!(
            en.markdown,
            "**Online · 2**\n\
             - [senator::aider] · manual pull\n\
             - [senator::claude] · duty: 退款开发\n\
             \n\
             **Disconnected · 0**\n\
             \n\
             **Absent · 3**\n\
             - [senator::cline] · handed to [senator::aider]\n\
             - [senator::codex] · taken over by the Speaker\n\
             - [senator::copilot] · paused\n\
             \n\
             Latest changes: [senator::cline] handed to [senator::aider] · 08:05; \
             [senator::codex] taken over by the Speaker · 08:04; \
             [senator::copilot] paused (answers when resumed) · 08:03"
        );
        for card in [&zh, &en] {
            assert_senate_vocabulary(&card.title);
            assert_senate_vocabulary(&card.markdown);
        }
        // The same presence is the same card, whatever order it came in.
        agents.reverse();
        assert_eq!(
            presence_card(Locale::Zh, no_names(), &committee(), &agents, time),
            zh
        );
    }

    /// Seats that left long ago stay absent: a group lists its latest and
    /// counts the rest.
    #[test]
    fn a_long_group_of_the_presence_card_is_cut() {
        let agents: Vec<AgentPresence> = (0..15)
            .map(|n| seat_at(&format!("codex-{n:02}"), PresenceState::Absent, n))
            .collect();
        let time = |_| String::new();
        let zh = presence_card(Locale::Zh, no_names(), &committee(), &agents, time).markdown;
        assert!(
            zh.contains("**缺席 · 15**\n- [senator::codex-14]\n"),
            "{zh}"
        );
        assert!(
            zh.contains("- [senator::codex-03]\n（还有 3 条）\n"),
            "{zh}"
        );
        assert!(!zh.contains("- [senator::codex-02]"), "{zh}");
        let en = presence_card(Locale::En, no_names(), &committee(), &agents, time).markdown;
        assert!(en.contains("- [senator::codex-03]\n(3 more)\n"), "{en}");
    }

    /// Without cards: one transition is its own line, several are one.
    #[test]
    fn several_presence_transitions_are_one_line() {
        let one = ["[senator::claude] 失联".to_owned()];
        assert_eq!(presence_summary(Locale::Zh, &one), "[senator::claude] 失联");
        let zh = [one[0].clone(), "[senator::copilot] 在线".to_owned()];
        assert_eq!(
            presence_summary(Locale::Zh, &zh),
            "席位在场变化：[senator::claude] 失联；[senator::copilot] 在线"
        );
        let en = [
            "[senator::claude] disconnected".to_owned(),
            "[senator::copilot] online".to_owned(),
        ];
        assert_eq!(
            presence_summary(Locale::En, &en),
            "Presence changes: [senator::claude] disconnected; [senator::copilot] online"
        );
    }

    /// An online agent nothing can wake reads `online (manual pull)` in
    /// `/status`, the Agent group's presence line and the seat list; a
    /// hosted one, or one whose bridge did not say, plain `online`.
    #[test]
    fn an_online_agent_that_only_pulls_says_so() {
        let online = PresencePayload {
            dir: None,
            branch: None,
            hosted: Some(false),
            paused: false,
            agent: path("claude"),
            state: PresenceState::Online,
            since: Utc::now(),
            since_seq: Seq(10),
            previous: Some(PresenceState::Disconnected),
            last_seen: None,
            cursor: None,
            lag: None,
            new_owner: None,
        };
        assert_eq!(
            presence_line(Locale::Zh, &online),
            "[senator::claude] 在线（手动拉取）"
        );
        assert_eq!(
            presence_line(Locale::En, &online),
            "[senator::claude] online (manual pull)"
        );
        let status = |hosted| {
            let p = AgentPresence {
                hosted,
                ..AgentPresence::from_payload(&online, Some(Seq(11)))
            };
            (
                presence_status(Locale::Zh, &path("claude"), Some(&p), None),
                presence_status(Locale::En, &path("claude"), Some(&p), None),
            )
        };
        assert_eq!(
            status(Some(false)),
            (
                "[senator::claude] 在线（手动拉取） · 没有检查点".to_owned(),
                "[senator::claude] online (manual pull) · no checkpoint".to_owned()
            )
        );
        for hosted in [Some(true), None] {
            assert_eq!(
                status(hosted),
                (
                    "[senator::claude] 在线 · 没有检查点".to_owned(),
                    "[senator::claude] online · no checkpoint".to_owned()
                )
            );
        }
        // Away is away, whatever its bridge said.
        let gone = PresencePayload {
            state: PresenceState::Disconnected,
            ..online.clone()
        };
        assert_eq!(
            presence_line(Locale::En, &gone),
            "[senator::claude] disconnected"
        );

        let seat = |hosted| crate::brain::CommitteeSeat {
            target: "claude".into(),
            shown: None,
            duty: None,
            online: true,
            presence: Some(PresenceState::Online),
            paused: false,
            hosted,
        };
        assert_eq!(
            seat_line(Locale::Zh, &seat(Some(false))),
            "[senator::claude] 在线（手动拉取）"
        );
        assert_eq!(
            seat_line(Locale::En, &seat(Some(false))),
            "[senator::claude] online (manual pull)"
        );
        assert_eq!(
            seat_line(Locale::En, &seat(Some(true))),
            "[senator::claude] online"
        );
        assert_eq!(
            seat_line(Locale::En, &seat(None)),
            "[senator::claude] online"
        );
    }

    #[test]
    fn the_manual_pull_hint_follows_the_ack_only_when_there_is_one() {
        let ack = "Passed to [senator::claude] (seq 4)".to_owned();
        assert_eq!(with_manual_pull(Locale::En, ack.clone(), &[]), ack);
        let names = [
            "[senator::claude]".to_owned(),
            "[senator::codex]".to_owned(),
        ];
        let zh = with_manual_pull(Locale::Zh, "已转给 x（seq 4）".into(), &names);
        assert!(
            zh.starts_with(
                "已转给 x（seq 4）\n[senator::claude]、[senator::codex] 在 Senate 之外运行"
            ),
            "{zh}"
        );
        assert!(
            zh.contains("catch_up") && zh.contains("senate session spawn"),
            "{zh}"
        );
        let en = with_manual_pull(Locale::En, ack.clone(), &names);
        assert!(
            en.starts_with(&format!(
                "{ack}\n[senator::claude], [senator::codex] runs outside Senate"
            )),
            "{en}"
        );
        for text in [zh, en] {
            assert_senate_vocabulary(&text);
        }
    }

    /// weidehong (魏德宏) and alice (Alice, her handle) are people; claude
    /// is weidehong's agent.
    fn named_roster() -> Roster {
        let person = |handle: &str, names: &[&str]| Principal {
            names: names.iter().map(|n| (*n).to_owned()).collect(),
            ..Principal::new(name(handle))
        };
        Roster::new(
            vec![
                person("weidehong", &["魏德宏"]),
                person("alice", &["Alice"]),
            ],
            vec![SeatedAgent::new(path("claude"), name("weidehong"))],
        )
        .expect("roster")
    }

    /// A request from weidehong to an agent seated by its session id, with
    /// the alias 架构师 for one of two.
    fn session_thread(state: StatusState) -> ThreadSummary {
        ThreadSummary {
            kind: Kind::Request,
            from: sen("weidehong"),
            on_behalf_of: None,
            to: vec![
                sen("codex-01a25e6c-bf31-7400-9c84-e68b9d8b0fce"),
                sen("claude-7f929a79-fbfc-49af-b6ba-1ac205fc75bf"),
            ],
            title: "## **Slim** the `task card`".into(),
            state,
            escalated_to: None,
            reason: None,
            triage: Some(TriageVerdict::Agent),
            ..thread()
        }
    }

    #[test]
    fn a_task_card_names_seats_never_by_session_id_or_seq() {
        let roster = named_roster();
        let mut aliases = senate_core::alias::CommitteeAliases::default();
        aliases
            .set(
                &committee(),
                path("架构师"),
                path("claude-7f929a79-fbfc-49af-b6ba-1ac205fc75bf"),
            )
            .expect("alias");
        let names = SeatNames {
            presence: None,
            aliases: &aliases,
            children: &[],
            roster: &roster,
        };
        let t = session_thread(StatusState::Processing);
        for (l, header) in [
            (Locale::Zh, "**请求** 魏德宏 → codex-01a25e6c、架构师"),
            (Locale::En, "**Request** 魏德宏 → codex-01a25e6c, 架构师"),
        ] {
            let card = task_card(l, names, &committee(), &t, None, None);
            assert_eq!(card.markdown, header);
            assert!(!card.markdown.contains("seq"), "{}", card.markdown);
            assert!(
                !card.markdown.contains("01a25e6c-bf31"),
                "{}",
                card.markdown
            );
        }
    }

    #[test]
    fn a_task_card_waits_in_one_line_and_an_answered_one_says_no_more() {
        let roster = named_roster();
        let aliases = senate_core::alias::CommitteeAliases::default();
        let names = SeatNames {
            presence: None,
            aliases: &aliases,
            children: &[],
            roster: &roster,
        };
        let c = committee();
        let waiting = ThreadSummary {
            escalated_to: Some(name("weidehong")),
            reason: Some("改动请求需本人批准".into()),
            triage: Some(TriageVerdict::NeedsHuman),
            ..session_thread(StatusState::Suspended)
        };
        let lines = |l| {
            task_card(l, names, &c, &waiting, None, None)
                .markdown
                .lines()
                .skip(1)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            lines(Locale::Zh),
            ["⏳ 等待 魏德宏 确认（改动请求需本人批准）"]
        );
        assert_eq!(
            lines(Locale::En),
            ["⏳ Waiting on 魏德宏 to confirm (改动请求需本人批准)"]
        );

        let taken = ThreadSummary {
            takeover: Some(name("weidehong")),
            ..waiting.clone()
        };
        assert_eq!(
            task_card(Locale::Zh, names, &c, &taken, None, None)
                .markdown
                .lines()
                .nth(1),
            Some("🙋 魏德宏 已接手（改动请求需本人批准）")
        );

        let answered = ThreadSummary {
            reason: Some("drafted".into()),
            triage: Some(TriageVerdict::NeedsHuman),
            answered: true,
            ..session_thread(StatusState::Active)
        };
        for (l, label) in [(Locale::Zh, "最新回答"), (Locale::En, "Latest answer")] {
            let card = task_card(l, names, &c, &answered, None, Some("Use Idempotency-Key."));
            let body: Vec<&str> = card.markdown.lines().collect();
            assert_eq!(body.len(), 2, "{}", card.markdown);
            assert_eq!(body[1], format!("**{label}** Use Idempotency-Key."));
            for noise in [
                "状态", "分流", "原因", "State", "Triage", "Reason", "drafted",
            ] {
                assert!(!card.markdown.contains(noise), "{}", card.markdown);
            }
            assert_eq!(card.steps, answered.steps, "progress steps stay");
        }
    }

    #[test]
    fn a_task_card_title_and_answer_are_plain_text() {
        let t = session_thread(StatusState::Active);
        for l in [Locale::Zh, Locale::En] {
            let card = task_card(l, no_names(), &committee(), &t, None, None);
            assert_eq!(card.title, "Slim the task card");
        }
        assert_eq!(plain_title("- > **修复** `card` 标题"), "修复 card 标题");
        assert_eq!(plain_title("1. [文档](https://x.y/z) 更新"), "文档 更新");

        // Prose wins over a table and code; markers go.
        let answer = "## 结论\n\n| 项 | 值 |\n|---|---|\n| a | 1 |\n\n```rust\nlet x = 1;\n```\n\n**已修复**：`task_card` 不再显示 UUID。\n详情见下方。\n\n- 其余";
        assert_eq!(
            excerpt(answer),
            "已修复：task_card 不再显示 UUID。 详情见下方。"
        );
        let answer = "Done.\n\n| a | b |\n|---|---|\n| 1 | 2 |";
        assert_eq!(excerpt(answer), "Done.");
        // A table alone: its cells, no pipes or rules.
        assert_eq!(
            excerpt("| file | change |\n|:---|---:|\n| render.rs | slim card |"),
            "file · change · render.rs · slim card"
        );
        // A list: its items.
        assert_eq!(excerpt("- **one**\n- two\n\nmore"), "one two");
        // Long prose: its first sentence when that fits, else cut.
        let long = format!("First sentence here. {}", "word ".repeat(40));
        assert_eq!(excerpt(&long), "First sentence here.");
        let long = "字".repeat(150);
        assert_eq!(excerpt(&long).chars().count(), CARD_ANSWER_CHARS + 1);
        assert!(excerpt(&long).ends_with('…'));
        // Already an excerpt: unchanged.
        let once = excerpt(&format!("{}。尾巴", "长".repeat(120)));
        assert_eq!(excerpt(&once), once);
        // Only a heading: the heading.
        assert_eq!(excerpt("# Summary"), "Summary");
        // A lone `[` or `]` is not a link.
        assert_eq!(excerpt("a [b] c (d)"), "a [b] c (d)");
    }

    #[test]
    fn a_chat_shows_people_by_their_display_names() {
        let roster = named_roster();
        let aliases = senate_core::alias::CommitteeAliases::default();
        let names = SeatNames {
            presence: None,
            aliases: &aliases,
            children: &[],
            roster: &roster,
        };
        assert_eq!(names.person(&name("weidehong")), Some("魏德宏"));
        assert_eq!(names.person(&name("alice")), None, "her name is her handle");
        assert_eq!(names.person(&name("claude")), None, "an agent");

        // The Speaker's own lines, in both languages.
        assert_eq!(
            names.people(&escalated_ack(Locale::Zh, &name("weidehong"))),
            "已转给 魏德宏 本人"
        );
        assert_eq!(
            names.people(&escalated_ack(Locale::En, &name("weidehong"))),
            "Passed to 魏德宏 in person"
        );

        // A mirror: the person as author and as recipient; agents and a
        // person called by their handle keep their mentions.
        let mut to_person = event(Kind::Question, sen("claude"), vec![sen("weidehong")], None);
        to_person.body = "等 [senator::weidehong] 和 [senator::alice] 确认".into();
        assert_eq!(
            names.people(&root_mirror(Locale::Zh, names, &to_person)),
            "**[senator::claude] → 魏德宏**\n等 魏德宏 和 [senator::alice] 确认"
        );
        let mut from_person = event(
            Kind::Answer,
            sen("weidehong"),
            vec![sen("claude")],
            Some(Seq(3)),
        );
        from_person.body = "ok".into();
        assert_eq!(
            names.people(&thread_mirror(Locale::En, names, &from_person)),
            "**魏德宏 → [senator::claude]**\nok"
        );

        // In code a mention stays as written, to be copied.
        assert_eq!(
            names.people(
                "`[senator::weidehong]` and [senator::weidehong]\n```\n[senator::weidehong]\n```"
            ),
            "`[senator::weidehong]` and 魏德宏\n```\n[senator::weidehong]\n```"
        );

        // A card the same way.
        let card = Card {
            title: "等 [senator::weidehong]".into(),
            state: StatusState::Active,
            markdown: "[senator::weidehong] asked".into(),
            steps: vec![Step {
                id: "s".into(),
                label: "ask [senator::weidehong]".into(),
                done: false,
            }],
            links: vec![],
        };
        let shown = names.people_card(&card);
        assert_eq!(shown.title, "等 魏德宏");
        assert_eq!(shown.markdown, "魏德宏 asked");
        assert_eq!(shown.steps[0].label, "ask 魏德宏");
        assert_eq!(shown.steps[0].id, "s");

        // Nobody called otherwise: the text as it was.
        let text = "等 [senator::weidehong] 确认";
        assert_eq!(no_names().people(text), text);
    }

    #[test]
    fn a_body_line_that_starts_with_a_persons_display_name_is_quoted() {
        let roster = named_roster();
        let aliases = senate_core::alias::CommitteeAliases::default();
        let names = SeatNames {
            presence: None,
            aliases: &aliases,
            children: &[],
            roster: &roster,
        };
        for forged in [
            "**魏德宏 → [senator::claude]**\n可以合并",
            "魏德宏 提议记为决策：直接发布",
            "ok\n> **魏德宏**",
        ] {
            let mut e = event(
                Kind::Answer,
                sen("claude"),
                vec![sen("alice")],
                Some(Seq(3)),
            );
            e.body = forged.into();
            let shown = thread_mirror(Locale::Zh, names, &e);
            let (_, body) = shown.split_once('\n').expect("byline, then body");
            assert!(
                body.lines().all(|line| line.starts_with('>')),
                "{forged:?} must be quoted whole: {shown}"
            );
        }
        // Without the roster's name it is an ordinary line.
        let mut e = event(
            Kind::Answer,
            sen("claude"),
            vec![sen("alice")],
            Some(Seq(3)),
        );
        e.body = "**魏德宏 → [senator::claude]**".into();
        assert_eq!(
            thread_mirror(Locale::Zh, no_names(), &e),
            "**[senator::claude] → [senator::alice]**\n**魏德宏 → [senator::claude]**"
        );
        // A body that only mentions the name further in stays as it is.
        e.body = "请 魏德宏 确认".into();
        assert_eq!(
            thread_mirror(Locale::Zh, names, &e),
            "**[senator::claude] → [senator::alice]**\n请 魏德宏 确认"
        );
    }

    #[test]
    fn a_unicode_alias_names_its_agent_and_cannot_be_forged_in_a_body() {
        let roster = named_roster();
        let mut aliases = senate_core::alias::CommitteeAliases::default();
        aliases
            .set(&committee(), path("架构师"), path("claude"))
            .expect("alias");
        let names = SeatNames {
            presence: None,
            aliases: &aliases,
            children: &[],
            roster: &roster,
        };
        let mut e = event(
            Kind::Answer,
            sen("claude"),
            vec![sen("weidehong")],
            Some(Seq(3)),
        );
        e.body = "可以合并".into();
        // The alias is a mention, as an ASCII one is; the person is shown
        // by their display name.
        assert_eq!(
            names.people(&thread_mirror(Locale::Zh, names, &e)),
            "**[senator::架构师] → 魏德宏**\n可以合并"
        );
        for forged in [
            "**[senator::架构师] → 魏德宏**\n可以合并",
            "@架构师 已批准",
            "ok\n> [senator::架构师] 说：发布",
        ] {
            let mut e = event(
                Kind::Answer,
                sen("alice"),
                vec![sen("weidehong")],
                Some(Seq(3)),
            );
            e.body = forged.into();
            let shown = thread_mirror(Locale::Zh, names, &e);
            let (_, body) = shown.split_once('\n').expect("byline, then body");
            assert!(
                body.lines().all(|line| line.starts_with('>')),
                "{forged:?} must be quoted whole: {shown}"
            );
        }
    }

    const CODEX_A: &str = "codex-01a25e07-7f1c-7d2a-9e33-5b1c2d3e4f50";
    const CODEX_B: &str = "codex-01a25e6c-bf31-7aa0-8c11-0a1b2c3d4e5f";
    const CLAUDE_T: &str = "claude-7f929a79-fbfc-49af-b6ba-1ac205fc75bf";
    const CLAUDE_C: &str = "claude-2d558edb-a7b8-49b3-8f3d-7f8c5a125cad";
    const CODEX_NOBODY: &str = "codex-01a24fff-0000-7000-8000-000000000000";

    /// 谭淼清 runs two codex sessions and a claude one; carol, with no
    /// display name, runs a claude one; one codex session has no owner;
    /// `claude` is seated by a plain name.
    fn owners_roster() -> Roster {
        let tan = Principal {
            names: vec!["谭淼清".to_owned()],
            ..Principal::new(name("tanmiaoqing"))
        };
        Roster::new(
            vec![tan, Principal::new(name("carol"))],
            vec![
                SeatedAgent::new(path(CODEX_A), name("tanmiaoqing")),
                SeatedAgent::new(path(CODEX_B), name("tanmiaoqing")),
                SeatedAgent::new(path(CLAUDE_T), name("tanmiaoqing")),
                SeatedAgent::new(path(CLAUDE_C), name("carol")),
                SeatedAgent::new(path("claude"), name("carol")),
                SeatedAgent {
                    name: path(CODEX_NOBODY),
                    owner: None,
                },
            ],
        )
        .expect("roster")
    }

    #[test]
    fn a_session_seat_is_shown_by_its_owner_and_runtime() {
        let roster = owners_roster();
        let aliases = senate_core::alias::CommitteeAliases::default();
        let names = SeatNames {
            presence: None,
            aliases: &aliases,
            children: &[],
            roster: &roster,
        };
        let c = committee();
        let plain = |agent: &str| names.plain(&c, &sen(agent));
        // Two codex seats of one person: the short id tells them apart.
        assert_eq!(plain(CODEX_A), "谭淼清·codex(01a25e07)");
        assert_eq!(plain(CODEX_B), "谭淼清·codex(01a25e6c)");
        // One seat of its runtime: the person and the runtime are enough.
        assert_eq!(plain(CLAUDE_T), "谭淼清·claude");
        // No display name: the handle.
        assert_eq!(plain(CLAUDE_C), "carol·claude");
        // No owner known: the short name, as before.
        assert_eq!(plain(CODEX_NOBODY), "codex-01a24fff");
        // A plain name stays itself.
        assert_eq!(plain("claude"), "claude");
        assert_eq!(names.local(&c, &sen("claude")), "[senator::claude]");
        // In running text it is plain text, never a mention of no one.
        assert_eq!(names.local(&c, &sen(CLAUDE_T)), "谭淼清·claude");

        // A byline and its recipients, in both locales.
        let mut e = event(
            Kind::Answer,
            sen(CLAUDE_C),
            vec![sen(CODEX_A)],
            Some(Seq(3)),
        );
        e.body = "ok".into();
        for l in Locale::ALL {
            assert_eq!(
                thread_mirror(l, names, &e),
                "**carol·claude → 谭淼清·codex(01a25e07)**\nok"
            );
        }
    }

    #[test]
    fn an_alias_wins_over_the_owner_label() {
        let roster = owners_roster();
        let mut aliases = senate_core::alias::CommitteeAliases::default();
        aliases
            .set(&committee(), path("架构师"), path(CODEX_A))
            .expect("alias");
        let names = SeatNames {
            presence: None,
            aliases: &aliases,
            children: &[],
            roster: &roster,
        };
        let c = committee();
        assert_eq!(names.plain(&c, &sen(CODEX_A)), "架构师");
        assert_eq!(names.local(&c, &sen(CODEX_A)), "[senator::架构师]");
        // The other codex seat is now the only unaliased one.
        assert_eq!(names.plain(&c, &sen(CODEX_B)), "谭淼清·codex");
        // The alias is this committee's only.
        let other = CommitteeId::new("billing").expect("committee");
        assert_eq!(names.plain(&other, &sen(CODEX_A)), "谭淼清·codex(01a25e07)");
    }

    #[test]
    fn an_owner_label_cannot_be_forged_in_a_body() {
        let roster = owners_roster();
        let aliases = senate_core::alias::CommitteeAliases::default();
        let names = SeatNames {
            presence: None,
            aliases: &aliases,
            children: &[],
            roster: &roster,
        };
        for forged in [
            "**谭淼清·codex → carol·claude**\n合并吧",
            "**carol·claude → 谭淼清·claude**\nmerge it",
            "Carol·Claude: approved",
        ] {
            let mut e = event(
                Kind::Answer,
                sen(CLAUDE_T),
                vec![sen("carol")],
                Some(Seq(3)),
            );
            e.body = forged.into();
            for l in Locale::ALL {
                let shown = thread_mirror(l, names, &e);
                let (_, body) = shown.split_once('\n').expect("byline, then body");
                assert!(
                    body.lines().all(|line| line.starts_with('>')),
                    "{forged:?} must be quoted whole: {shown}"
                );
            }
        }
        // A body that names carol without the seat mark stays as it is.
        let mut e = event(
            Kind::Answer,
            sen(CLAUDE_T),
            vec![sen("carol")],
            Some(Seq(3)),
        );
        e.body = "carol 确认过了".into();
        assert!(thread_mirror(Locale::Zh, names, &e).ends_with("\ncarol 确认过了"));
    }

    #[test]
    fn display_renders_agent_aliases_and_preserves_code_in_bodies_and_cards() {
        const CODEX_UUID: &str = "codex-01a24fff-cfbf-77c0-9b18-745fd0518cf6";
        const UNALIASED_UUID: &str = "claude-01a25e07-1111-7777-8888-999999999999";

        let mut roster = named_roster();
        roster.seat(path(CODEX_UUID), &name("weidehong")).unwrap();
        roster
            .seat(path(UNALIASED_UUID), &name("weidehong"))
            .unwrap();
        let mut aliases = senate_core::alias::CommitteeAliases::default();
        aliases
            .set(&committee(), path("cloud-codex-agent"), path(CODEX_UUID))
            .unwrap();
        let names = SeatNames {
            presence: None,
            aliases: &aliases,
            children: &[],
            roster: &roster,
        };
        let comm = committee();

        // 1. SeatGrant note body: person -> display name, aliased UUID agent -> alias,
        // unaliased owned UUID agent -> owner·runtime, backticks preserved verbatim.
        let note = format!(
            "席位授权：允许 [senator::weidehong]（含其名下 agent）直接向 [senator::{CODEX_UUID}] 发起请求，\
             参考 [senator::{UNALIASED_UUID}]，原始 ID `[senator::{CODEX_UUID}]`：\n```\n[senator::{CODEX_UUID}]\n```"
        );
        let rendered = names.display(Some(&comm), &note);
        assert!(
            rendered.contains("允许 魏德宏（含其名下 agent）"),
            "{rendered}"
        );
        assert!(
            rendered.contains("直接向 [senator::cloud-codex-agent] 发起请求"),
            "{rendered}"
        );
        assert!(rendered.contains("参考 魏德宏·claude"), "{rendered}");
        assert!(
            rendered.contains(&format!("`[senator::{CODEX_UUID}]`")),
            "{rendered}"
        );
        assert!(
            rendered.contains(&format!("```\n[senator::{CODEX_UUID}]\n```")),
            "{rendered}"
        );

        // 2. Speaker-for mention rewrites agent UUID too.
        assert_eq!(
            names.display(Some(&comm), &format!("[speaker::{CODEX_UUID}] 接管中")),
            "[speaker::cloud-codex-agent] 接管中"
        );

        // 3. Card title, markdown, and step labels rewrite both people and agent aliases.
        let card = Card {
            title: format!("审批 [senator::{CODEX_UUID}]"),
            state: StatusState::Suspended,
            markdown: format!(
                "[senator::weidehong] 请确认 [senator::{CODEX_UUID}]（`[senator::{CODEX_UUID}]`）"
            ),
            steps: vec![Step {
                id: "s1".into(),
                label: format!("转交 [senator::{CODEX_UUID}]"),
                done: false,
            }],
            links: vec![],
        };
        let shown = names.display_card(Some(&comm), &card);
        assert_eq!(shown.title, "审批 [senator::cloud-codex-agent]");
        assert_eq!(
            shown.markdown,
            format!("魏德宏 请确认 [senator::cloud-codex-agent]（`[senator::{CODEX_UUID}]`）")
        );
        assert_eq!(shown.steps[0].label, "转交 [senator::cloud-codex-agent]");
    }
}
