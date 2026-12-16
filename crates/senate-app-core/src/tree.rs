//! The sidebar's tree: every committee, and under it each session of that
//! committee on this machine (hosted by Senate or started by the person),
//! with the one status that matters most for it now.
//!
//! The status, most urgent first ([`SessionStatus`]): a permission prompt
//! waits for the person; a message for it is not getting through; the
//! runtime is mid-turn; it said something to the person they have not read;
//! idle; paused; stopped. A committee shows its most urgent session's.

use std::collections::BTreeMap;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use senate_core::{Address, Locale, SenatorName};
use senate_machine::ipc::{
    A2aConnection, A2aSecretaryRow, LocalSessionRow, SessionActivity, SessionDelivery, SessionRow,
    StatusReply,
};
use senate_machine::session::Runtime;
use senate_machine::sessions::sidebar_order_key;

use crate::model::{Model, Waiting};
use crate::state::HostedSession;

/// The committee that hosts the machine's default secretary (`office`),
/// hidden from the Committees sidebar/tab because Secretary has its own row.
pub const DEFAULT_SECRETARY_COMMITTEE: &str = senate_machine::daemon::default_secretary::COMMITTEE;

/// Canonical short session name inside a committee section (e.g. `main`
/// instead of `commons::main` when inside `commons`; falls back to
/// `display_name` when committee-less or when no matching prefix exists).
pub fn short_session_name(display_name: &str, committee: Option<&str>) -> String {
    let Some(committee) = committee.map(str::trim).filter(|c| !c.is_empty()) else {
        return display_name.to_string();
    };
    let prefix = format!("{committee}::");
    if let Some(rest) = display_name.strip_prefix(&prefix)
        && !rest.is_empty()
    {
        return rest.to_string();
    }
    display_name.to_string()
}

/// Whether `committee` is the Secretary's underlying committee (defaults to
/// [`DEFAULT_SECRETARY_COMMITTEE`] when `secretary_committee` is `None` or empty).
pub fn is_secretary_committee(committee: Option<&str>, secretary_committee: Option<&str>) -> bool {
    let Some(committee) = committee.map(str::trim).filter(|c| !c.is_empty()) else {
        return false;
    };
    let target = secretary_committee
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .unwrap_or(DEFAULT_SECRETARY_COMMITTEE);
    committee == target
}

/// Filter out the Secretary's committee from a list of committee names.
pub fn filter_non_secretary_committees(
    committees: &[String],
    secretary_committee: Option<&str>,
) -> Vec<String> {
    committees
        .iter()
        .filter(|c| !is_secretary_committee(Some(c.as_str()), secretary_committee))
        .cloned()
        .collect()
}

/// Filter committee groups for the sidebar/Committees list, excluding the
/// Secretary's underlying committee and applying visibility and search filters.
pub fn visible_committee_groups(
    groups: &[SessionGroup],
    secretary_committee: Option<&str>,
    show_inactive: bool,
    query: Option<&str>,
) -> Vec<SessionGroup> {
    let q = query.map(str::trim).unwrap_or("");
    let q_lower = (!q.is_empty()).then(|| q.to_lowercase());
    groups
        .iter()
        .filter(|group| {
            group.committee.as_deref().is_some_and(|committee| {
                !is_secretary_committee(Some(committee), secretary_committee)
            })
        })
        .filter_map(|group| {
            let sessions: Vec<SessionLine> = group
                .sessions
                .iter()
                .filter(|s| {
                    (show_inactive || s.active)
                        && q_lower.as_ref().is_none_or(|ql| {
                            [
                                s.display_name.as_str(),
                                s.title.as_deref().unwrap_or(""),
                                s.runtime.as_str(),
                                s.dir.as_str(),
                                s.branch.as_deref().unwrap_or(""),
                                group.title.as_str(),
                            ]
                            .iter()
                            .any(|field| field.to_lowercase().contains(ql))
                        })
                })
                .cloned()
                .collect();

            if let Some(ql) = &q_lower {
                let title_matches = group.title.to_lowercase().contains(ql);
                if sessions.is_empty() && !title_matches {
                    return None;
                }
            } else if !show_inactive && !group.active && sessions.is_empty() {
                return None;
            }

            Some(SessionGroup {
                sessions,
                ..group.clone()
            })
        })
        .collect()
}

/// A session's state in the sidebar, most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, uniffi::Enum)]
pub enum SessionStatus {
    /// A permission prompt waits in it for the person.
    NeedsYou,
    /// A message for it is not getting through: it sits idle and did not
    /// answer Senate's wakes, or something a person must clear holds it up.
    /// Its sender and the chair were told.
    NotResponding,
    /// The runtime is mid-turn.
    Working,
    /// It said something to the person that they have not read.
    Unread,
    Idle,
    /// Sleeping on demand: its terminal was released while the daemon
    /// keeps following its committee.
    Hibernated,
    /// Recorded paused: resume brings it back where it was.
    Paused,
    /// Its terminal is not running.
    Stopped,
}

impl SessionStatus {
    pub fn label(self, locale: Locale) -> &'static str {
        match self {
            Self::NeedsYou => locale.pick("等你决定", "needs you"),
            Self::NotResponding => locale.pick("无响应", "not responding"),
            Self::Working => locale.pick("工作中", "working"),
            Self::Unread => locale.pick("有未读", "unread"),
            Self::Idle => locale.pick("空闲", "idle"),
            Self::Hibernated => locale.pick("已休眠", "hibernated"),
            Self::Paused => locale.pick("已暂停", "paused"),
            Self::Stopped => locale.pick("已停止", "stopped"),
        }
    }
}

/// One committee in the sidebar, with this machine's sessions on it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SessionGroup {
    /// The committee's identifier.
    pub committee: Option<String>,
    /// The committee's name.
    pub title: String,
    /// What waits on the person there: threads for them, items for the
    /// Speaker, prompts and Codex approvals of its sessions.
    pub waiting: u32,
    /// The most urgent status of its sessions; `None` without sessions.
    pub status: Option<SessionStatus>,
    /// Worth showing without *Show inactive*: an active session or
    /// member, a live chair, or something waiting on the person there.
    pub active: bool,
    /// Whether this committee is private.
    #[uniffi(default = false)]
    pub is_private: bool,
    /// Its sessions on this machine, the chair first.
    pub sessions: Vec<SessionLine>,
}

/// [`SessionLine::runtime`] of an external A2A secretary: not a coding
/// runtime, so not one of [`Runtime`]'s names.
pub const A2A_RUNTIME: &str = "a2a";

/// One session on this machine.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SessionLine {
    #[uniffi(default = None)]
    pub attention_tier: Option<crate::AttentionTier>,
    #[uniffi(default = None)]
    pub attention_since: Option<i64>,
    /// The runtime's session id: unique, what the page and the timeline
    /// name it by.
    pub session_id: String,
    /// The name people are shown: its alias, per the naming rules.
    pub display_name: String,
    /// The senator it speaks as, as a mention.
    pub mention: String,
    pub committee: Option<String>,
    /// It chairs its committee.
    pub chair: bool,
    /// `claude`, `codex`, `agy`.
    pub runtime: String,
    /// `opus · high`, when not the runtime's default.
    pub model: Option<String>,
    pub dir: String,
    pub branch: Option<String>,
    /// The session's own title (its summary, a Codex thread's name).
    pub title: Option<String>,
    pub status: SessionStatus,
    pub status_label: String,
    pub working: bool,
    /// Threads in which it said something to the person they have not read.
    pub unread: u32,
    pub last_activity: SystemTime,
    /// Not hidden by *Show inactive*: running, paused, or waiting on the
    /// person.
    pub active: bool,
    /// A Senate terminal host runs it: what attach, stop, pause and the
    /// prompt act on. `None`: the person started it themselves.
    pub hosted: Option<HostedSession>,
    /// What can be read of it: `true` when the runtime keeps a transcript
    /// Senate reads (Claude Code, Codex).
    pub readable: bool,
    /// An external A2A secretary (`[[a2a_secretaries]]`, `runtime == "a2a"`):
    /// no terminal and no transcript, so `hosted` is `None` and `readable`
    /// false. The fields below are set only on such a line.
    #[uniffi(default = false)]
    pub is_secretary: bool,
    /// Its duty: the configured one, else its Agent Card's description.
    #[uniffi(default = None)]
    pub duty: Option<String>,
    /// The agent's URL as configured.
    #[uniffi(default = None)]
    pub a2a_url: Option<String>,
    /// The daemon's connection to it: `starting`, `connected`,
    /// `reconnecting` or `failed`.
    #[uniffi(default = None)]
    pub a2a_status: Option<String>,
    /// Why the last connection attempt failed.
    #[uniffi(default = None)]
    pub a2a_error: Option<String>,
    /// Its Agent Card's skills, by name.
    #[uniffi(default = [])]
    pub a2a_skills: Vec<String>,
    /// Where it may start, restore and stop hosted senators (exact names
    /// and trailing-`*` prefixes); empty: every committee.
    #[uniffi(default = [])]
    pub allowed_committees: Vec<String>,
    /// A person put it on the Speaker's desk: until then it sits and
    /// answers but may not start, restore or stop anything.
    #[uniffi(default = false)]
    pub a2a_on_desk: bool,
    /// The compute node it runs on, as the control plane names it
    /// ([`crate::MachineSummary::name`]); `None`: the machine the app
    /// reaches.
    #[uniffi(default = None)]
    pub machine: Option<String>,
}

impl SessionLine {
    /// Canonical short name for display under its committee.
    pub fn short_name(&self) -> String {
        short_session_name(&self.display_name, self.committee.as_deref())
    }
}

/// The tree: every committee of the primary Senate's roster and every
/// committee a session or a waiting item names, by name.
pub fn groups(model: &Model, waiting: &[Waiting]) -> Vec<SessionGroup> {
    let locale = model.locale;
    let mut lines = Vec::new();
    if let Some(reply) = &model.sessions {
        lines.extend(reply.rows.iter().map(|r| {
            let line = hosted_line(r, model.status.as_ref(), waiting, locale);
            (r.sidebar_started_at(), line)
        }));
        lines.extend(
            reply
                .local_rows
                .iter()
                .filter(|r| !reply.rows.iter().any(|h| h.session_id == r.session_id))
                .map(|r| (r.started_at, local_line(r, waiting, locale))),
        );
        lines.extend(
            reply
                .a2a_secretaries
                .iter()
                .map(|r| (r.connected_at, a2a_secretary_line(r, waiting, locale))),
        );
    }
    lines.sort_by(|(a_start, a), (b_start, b)| {
        sidebar_order_key(*a_start, &a.session_id).cmp(&sidebar_order_key(*b_start, &b.session_id))
    });

    #[derive(Default)]
    struct Group {
        waiting: usize,
        active: bool,
        sessions: Vec<SessionLine>,
    }
    let mut by: BTreeMap<String, Group> = BTreeMap::new();
    for c in &model.roster {
        let g = by.entry(c.committee.to_string()).or_default();
        g.active |= c.active_members() > 0 || c.chair_live;
    }
    for w in waiting.iter().filter(|w| w.for_person) {
        by.entry(w.committee.to_string()).or_default().waiting += 1;
    }
    for page in model
        .docket
        .iter()
        .flat_map(|d| &d.senates)
        .flat_map(|s| &s.pages)
    {
        if !page.items.is_empty() {
            by.entry(page.committee.to_string()).or_default().waiting += page.items.len();
        }
    }
    for a in model.approvals.values() {
        let committee = model
            .codex_sessions()
            .into_iter()
            .find(|s| s.session_id == a.session_id)
            .and_then(|s| s.committee());
        if let Some(committee) = committee {
            by.entry(committee.to_string()).or_default().waiting += 1;
        }
    }
    for (_, line) in lines {
        let Some(committee) = &line.committee else {
            continue;
        };
        let g = by.entry(committee.clone()).or_default();
        if line
            .hosted
            .as_ref()
            .is_some_and(|s| s.prompt_since.is_some())
        {
            g.waiting += 1;
        }
        g.active |= line.active;
        g.sessions.push(line);
    }

    let private_set: std::collections::BTreeSet<String> = model
        .status
        .iter()
        .flat_map(|s| s.private_committees.iter().map(|p| p.committee.to_string()))
        .chain(
            model
                .roster
                .iter()
                .filter(|r| r.private)
                .map(|r| r.committee.to_string()),
        )
        .collect();
    by.into_iter()
        .map(|(committee, g)| {
            let is_private = private_set.contains(&committee);
            SessionGroup {
                title: committee.clone(),
                committee: Some(committee),
                waiting: u32::try_from(g.waiting).unwrap_or(u32::MAX),
                status: g.sessions.iter().map(|s| s.status).min(),
                active: g.active || g.waiting > 0,
                is_private,
                sessions: g.sessions,
            }
        })
        .collect()
}

/// Threads waiting on the person where `senator` said what they have not
/// read.
fn unread_from(senator: &SenatorName, waiting: &[Waiting]) -> u32 {
    let me = Address::senator(senator);
    let n = waiting
        .iter()
        .filter(|w| w.unread.as_ref().is_some_and(|d| d.from == me))
        .count();
    u32::try_from(n).unwrap_or(u32::MAX)
}

fn status(
    prompt: bool,
    delivery: &SessionDelivery,
    working: bool,
    unread: u32,
    paused: bool,
    running: bool,
) -> SessionStatus {
    if prompt {
        SessionStatus::NeedsYou
    } else if delivery.activity == Some(SessionActivity::NotResponding) {
        SessionStatus::NotResponding
    } else if working {
        SessionStatus::Working
    } else if unread > 0 {
        SessionStatus::Unread
    } else if paused {
        SessionStatus::Paused
    } else if !running {
        SessionStatus::Stopped
    } else {
        SessionStatus::Idle
    }
}

/// The status in words, then how many messages wait for the session
/// unseen, when any do: `not responding · 2 waiting`, `working · 1 waiting`.
fn status_label(status: SessionStatus, delivery: &SessionDelivery, locale: Locale) -> String {
    let label = status.label(locale);
    match (delivery.waiting, locale) {
        (0, _) => label.to_string(),
        (n, Locale::Zh) => format!("{label} · {n} 条待读"),
        (n, Locale::En) => format!("{label} · {n} waiting"),
    }
}

/// Whether Senate can read a transcript of this runtime.
pub fn readable(runtime: Runtime) -> bool {
    matches!(runtime, Runtime::Claude | Runtime::Codex | Runtime::Agy)
}

fn time(t: DateTime<Utc>) -> SystemTime {
    t.into()
}

fn attention_status(tier: crate::AttentionTier, status: SessionStatus) -> SessionStatus {
    match tier {
        crate::AttentionTier::NeedsYou => SessionStatus::NeedsYou,
        crate::AttentionTier::DoneUnread => SessionStatus::Unread,
        _ => status,
    }
}

fn hosted_line(
    r: &SessionRow,
    daemon: Option<&StatusReply>,
    waiting: &[Waiting],
    locale: Locale,
) -> SessionLine {
    let unread = unread_from(&r.primary, waiting);
    let running = r.is_running();
    let working = r.working && running;
    let st = status(
        r.prompt.is_some(),
        &r.delivery,
        working,
        unread,
        r.paused,
        running,
    );
    let st = if r.hibernation.is_some() {
        SessionStatus::Hibernated
    } else {
        attention_status(r.attention_tier, st)
    };
    let hosted = HostedSession::of(r, daemon);
    SessionLine {
        attention_tier: Some(r.attention_tier),
        attention_since: r.attention_since,
        session_id: r.session_id.clone(),
        display_name: hosted.display_name.clone(),
        mention: hosted.mention.clone(),
        committee: hosted.committee.clone(),
        chair: r.chair,
        runtime: hosted.runtime.clone(),
        model: hosted.model.clone(),
        dir: hosted.dir.clone(),
        branch: r.branch.clone(),
        title: r.title.clone(),
        status: st,
        status_label: r.hibernation.map_or_else(
            || status_label(st, &r.delivery, locale),
            |p| p.label(locale).to_owned(),
        ),
        working,
        unread,
        last_activity: time(r.last_activity),
        active: r.is_active() || r.paused || r.prompt.is_some(),
        hosted: Some(hosted),
        readable: readable(r.runtime),
        is_secretary: false,
        duty: None,
        a2a_url: None,
        a2a_status: None,
        a2a_error: None,
        a2a_skills: Vec::new(),
        allowed_committees: Vec::new(),
        a2a_on_desk: false,
        machine: r.machine.clone(),
    }
}

fn local_line(r: &LocalSessionRow, waiting: &[Waiting], locale: Locale) -> SessionLine {
    let unread = unread_from(&r.primary, waiting);
    let st = attention_status(
        r.attention_tier,
        status(false, &r.delivery, r.working, unread, false, true),
    );
    SessionLine {
        attention_tier: Some(r.attention_tier),
        attention_since: r.attention_since,
        session_id: r.session_id.clone(),
        display_name: r
            .shown_name
            .clone()
            .or_else(|| r.alias.as_ref().map(ToString::to_string))
            .unwrap_or_else(|| senate_core::alias::short_name(&r.primary)),
        mention: Address::senator(&r.primary).in_text(),
        committee: r.committee.as_ref().map(ToString::to_string),
        chair: r.chair,
        runtime: r.runtime.as_str().to_string(),
        model: None,
        dir: r.dir.display().to_string(),
        branch: r.branch.clone(),
        title: r.title.clone(),
        status: st,
        status_label: status_label(st, &r.delivery, locale),
        working: r.working,
        unread,
        last_activity: time(r.last_activity),
        active: true,
        hosted: None,
        readable: readable(r.runtime),
        is_secretary: false,
        duty: None,
        a2a_url: None,
        a2a_status: None,
        a2a_error: None,
        a2a_skills: Vec::new(),
        allowed_committees: Vec::new(),
        a2a_on_desk: false,
        machine: r.machine.clone(),
    }
}

/// An external A2A secretary as a line under `office`: no terminal
/// (`hosted` is `None`) and nothing to read.
fn a2a_secretary_line(r: &A2aSecretaryRow, waiting: &[Waiting], locale: Locale) -> SessionLine {
    let unread = unread_from(&r.name, waiting);
    let working = r.connection == A2aConnection::Connected && r.active_turns > 0;
    let (st, label) = match r.connection {
        A2aConnection::Connected if working => (SessionStatus::Working, None),
        A2aConnection::Connected if unread > 0 => (SessionStatus::Unread, None),
        A2aConnection::Connected => (SessionStatus::Idle, None),
        A2aConnection::Starting => (
            SessionStatus::Idle,
            Some(locale.pick("连接中", "connecting")),
        ),
        A2aConnection::Reconnecting => (
            SessionStatus::Idle,
            Some(locale.pick("重新连接中", "reconnecting")),
        ),
        A2aConnection::Failed => (
            SessionStatus::Stopped,
            Some(locale.pick("连接失败", "connection failed")),
        ),
    };
    SessionLine {
        attention_tier: None,
        attention_since: None,
        session_id: r.session_id.clone(),
        display_name: senate_core::alias::short_name(&r.name),
        mention: Address::senator(&r.name).in_text(),
        committee: r.committees.first().map(ToString::to_string),
        chair: false,
        runtime: A2A_RUNTIME.to_string(),
        model: None,
        dir: String::new(),
        branch: None,
        title: r.card.as_ref().map(|card| card.name.clone()),
        status: st,
        status_label: label.unwrap_or_else(|| st.label(locale)).to_string(),
        working,
        unread,
        last_activity: r.connected_at.map_or(SystemTime::UNIX_EPOCH, time),
        active: r.connection != A2aConnection::Failed,
        hosted: None,
        readable: false,
        is_secretary: true,
        duty: r.duty.clone(),
        a2a_url: Some(r.url.clone()),
        a2a_status: Some(r.connection.as_str().to_string()),
        a2a_error: r.error.clone(),
        a2a_skills: r
            .card
            .as_ref()
            .map(|card| card.skills.clone())
            .unwrap_or_default(),
        allowed_committees: r.allowed_committees.clone(),
        a2a_on_desk: r.on_desk,
        machine: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A waiting prompt comes first; then a message that is not getting
    /// through; a busy session with something unseen is working, not stuck.
    #[test]
    fn a_session_that_is_not_taking_its_messages_says_so_with_the_count() {
        let delivery = |activity, waiting| SessionDelivery {
            activity: Some(activity),
            waiting,
            waiting_since: None,
            stuck: activity == SessionActivity::NotResponding,
        };
        let stuck = delivery(SessionActivity::NotResponding, 2);
        let st = status(false, &stuck, false, 3, false, true);
        assert_eq!(st, SessionStatus::NotResponding);
        assert_eq!(
            status_label(st, &stuck, Locale::En),
            "not responding · 2 waiting"
        );
        assert_eq!(status_label(st, &stuck, Locale::Zh), "无响应 · 2 条待读");
        assert_eq!(
            status(true, &stuck, false, 0, false, true),
            SessionStatus::NeedsYou,
            "the prompt is what a person can act on"
        );
        let busy = delivery(SessionActivity::Active, 1);
        let st = status(false, &busy, true, 0, false, true);
        assert_eq!(st, SessionStatus::Working);
        assert_eq!(status_label(st, &busy, Locale::En), "working · 1 waiting");
        let idle = delivery(SessionActivity::Idle, 0);
        let st = status(false, &idle, false, 0, false, true);
        assert_eq!(status_label(st, &idle, Locale::En), "idle");
        assert!(SessionStatus::NeedsYou < SessionStatus::NotResponding);
        assert!(SessionStatus::NotResponding < SessionStatus::Working);
    }

    fn session(id: &str, display_name: &str, committee: Option<&str>, active: bool) -> SessionLine {
        SessionLine {
            attention_tier: None,
            attention_since: None,
            session_id: id.to_string(),
            display_name: display_name.to_string(),
            mention: format!("[senator::{id}]"),
            committee: committee.map(str::to_string),
            chair: false,
            runtime: "claude".to_string(),
            model: None,
            dir: "/tmp/repo".to_string(),
            branch: Some("main".to_string()),
            title: None,
            status: if active {
                SessionStatus::Idle
            } else {
                SessionStatus::Stopped
            },
            status_label: if active { "idle" } else { "stopped" }.to_string(),
            working: false,
            unread: 0,
            last_activity: SystemTime::UNIX_EPOCH,
            active,
            hosted: None,
            readable: true,
            is_secretary: false,
            duty: None,
            a2a_url: None,
            a2a_status: None,
            a2a_error: None,
            a2a_skills: Vec::new(),
            allowed_committees: Vec::new(),
            a2a_on_desk: false,
            machine: None,
        }
    }

    #[test]
    fn a2a_secretaries_are_lines_under_office_with_their_connection() {
        let mut model = Model::new(Locale::En);
        model.sessions = Some(
            serde_json::from_value(serde_json::json!({
                "rows": [],
                "a2a_secretaries": [{
                    "name": "orca", "session_id": "a2a:secretary-orca",
                    "url": "https://orca.example/",
                    "committees": ["office", "ios-bugfix"],
                    "allowed_committees": ["ios-*", "infra"],
                    "connection": "connected", "restarts": 1, "active_turns": 2,
                    "connected_at": "2026-12-10T08:00:00Z", "on_desk": true,
                    "duty": "Routes the desk from Feishu",
                    "card": {"name": "Orca", "description": "d", "skills": ["triage", "dispatch"]}
                }, {
                    "name": "scout", "session_id": "a2a:secretary-scout",
                    "url": "http://127.0.0.1:9/rpc", "committees": ["office"],
                    "connection": "failed", "error": "A2A agent discovery failed", "restarts": 4
                }]
            }))
            .unwrap(),
        );
        let office = groups(&model, &[])
            .into_iter()
            .find(|g| g.committee.as_deref() == Some("office"))
            .expect("the secretaries' committee is a group");
        let line = |id: &str| {
            office
                .sessions
                .iter()
                .find(|s| s.session_id == id)
                .unwrap()
                .clone()
        };

        let orca = line("a2a:secretary-orca");
        assert_eq!(orca.runtime, A2A_RUNTIME);
        assert_eq!(orca.display_name, "orca");
        assert_eq!(orca.mention, "[senator::orca]");
        assert_eq!(orca.committee.as_deref(), Some("office"));
        assert_eq!(orca.title.as_deref(), Some("Orca"));
        assert!(orca.is_secretary && orca.a2a_on_desk && orca.working && orca.active);
        assert_eq!(orca.status, SessionStatus::Working);
        assert_eq!(orca.status_label, "working");
        assert_eq!(orca.duty.as_deref(), Some("Routes the desk from Feishu"));
        assert_eq!(orca.a2a_url.as_deref(), Some("https://orca.example/"));
        assert_eq!(orca.a2a_status.as_deref(), Some("connected"));
        assert_eq!(orca.a2a_error, None);
        assert_eq!(orca.a2a_skills, ["triage", "dispatch"]);
        assert_eq!(orca.allowed_committees, ["ios-*", "infra"]);
        // No terminal and no transcript: nothing to attach to, stop or read.
        assert!(orca.hosted.is_none() && !orca.readable && !orca.chair);

        let scout = line("a2a:secretary-scout");
        assert_eq!(scout.status, SessionStatus::Stopped);
        assert_eq!(scout.status_label, "connection failed");
        assert_eq!(scout.a2a_status.as_deref(), Some("failed"));
        assert_eq!(
            scout.a2a_error.as_deref(),
            Some("A2A agent discovery failed")
        );
        assert!(scout.is_secretary && !scout.a2a_on_desk && !scout.working && !scout.active);
        assert!(scout.a2a_skills.is_empty() && scout.allowed_committees.is_empty());
        assert_eq!((scout.duty, scout.title), (None, None));

        // A reply from a daemon that predates A2A secretaries has none.
        model.sessions = Some(serde_json::from_value(serde_json::json!({"rows": []})).unwrap());
        assert!(
            groups(&model, &[])
                .iter()
                .flat_map(|g| &g.sessions)
                .all(|s| !s.is_secretary && s.runtime != A2A_RUNTIME)
        );
    }

    #[test]
    fn groups_keep_hosted_and_native_sessions_in_spawn_order() {
        let mut model = Model::new(Locale::En);
        model.sessions = Some(
            serde_json::from_value(serde_json::json!({
                "rows": [{
                    "host_id": senate_core::EventId::new(),
                    "session_id": "z-hosted", "primary": "hosted", "committee": "build",
                    "runtime": "claude", "state": "running", "dir": "/repo", "tty": "/repo/tty",
                    "started_at": "2026-01-05T00:00:00Z", "spawned_at": "2026-01-01T00:00:00Z"
                }, {
                    "host_id": senate_core::EventId::new(),
                    "session_id": "b-hosted", "primary": "legacy", "committee": "build",
                    "runtime": "claude", "state": "running", "dir": "/repo", "tty": "/repo/tty",
                    "chair": true, "started_at": "2026-01-02T00:00:00Z"
                }],
                "local_rows": [{
                    "session_id": "missing", "primary": "missing", "committee": "build",
                    "runtime": "codex", "dir": "/repo", "chair": false, "working": false,
                    "last_activity": "2026-01-01T00:00:00Z"
                }, {
                    "session_id": "a-native", "primary": "native", "committee": "build",
                    "runtime": "codex", "dir": "/repo", "chair": false, "working": false,
                    "started_at": "2026-01-02T00:00:00Z", "last_activity": "2026-01-04T00:00:00Z"
                }],
                "orphans": []
            }))
            .unwrap(),
        );
        let order = |model: &Model| {
            groups(model, &[])
                .remove(0)
                .sessions
                .into_iter()
                .map(|s| s.session_id)
                .collect::<Vec<_>>()
        };
        let expected = ["z-hosted", "a-native", "b-hosted", "missing"];
        assert_eq!(order(&model), expected);

        let inventory = model.sessions.as_mut().unwrap();
        inventory.rows[0].state = senate_machine::ipc::HostState::Stopped;
        inventory.rows[0].started_at = None;
        inventory.local_rows[0].working = true;
        inventory.local_rows[0].attention_tier = senate_machine::ipc::AttentionTier::NeedsYou;
        inventory.rows.reverse();
        inventory.local_rows.reverse();
        assert_eq!(order(&model), expected);
    }

    /// A line says which compute node its session runs on, hosted or
    /// native; `None` is the machine that answered.
    #[test]
    fn lines_name_the_machine_their_session_runs_on() {
        let mut model = Model::new(Locale::En);
        model.sessions = Some(
            serde_json::from_value(serde_json::json!({
                "rows": [{
                    "host_id": senate_core::EventId::new(),
                    "session_id": "on-studio", "primary": "hosted", "committee": "build",
                    "runtime": "claude", "state": "running", "dir": "/repo", "tty": "/repo/tty",
                    "machine": "studio"
                }, {
                    "host_id": senate_core::EventId::new(),
                    "session_id": "here", "primary": "local", "committee": "build",
                    "runtime": "claude", "state": "running", "dir": "/repo", "tty": "/repo/tty"
                }],
                "local_rows": [{
                    "session_id": "native-on-linux", "primary": "native", "committee": "build",
                    "runtime": "codex", "dir": "/repo", "chair": false, "working": false,
                    "last_activity": "2026-01-04T00:00:00Z", "machine": "linux-box"
                }]
            }))
            .unwrap(),
        );
        let lines = groups(&model, &[]).remove(0).sessions;
        let machine = |id: &str| {
            lines
                .iter()
                .find(|l| l.session_id == id)
                .unwrap()
                .machine
                .clone()
        };
        assert_eq!(machine("on-studio").as_deref(), Some("studio"));
        assert_eq!(machine("here"), None);
        assert_eq!(machine("native-on-linux").as_deref(), Some("linux-box"));
    }

    #[test]
    fn short_session_name_strips_matching_committee_prefix_with_fallbacks() {
        assert_eq!(short_session_name("commons::main", Some("commons")), "main");
        assert_eq!(short_session_name("reviewer", Some("commons")), "reviewer");
        assert_eq!(
            short_session_name("other::helper", Some("commons")),
            "other::helper"
        );
        assert_eq!(short_session_name("commons::main", None), "commons::main");
        assert_eq!(
            short_session_name("commons::main", Some("")),
            "commons::main"
        );
        assert_eq!(
            short_session_name("commons::", Some("commons")),
            "commons::"
        );
        assert_eq!(
            session("s1", "commons::main", Some("commons"), true).short_name(),
            "main"
        );
    }

    #[test]
    fn secretary_committee_and_visible_groups_filter_consistently() {
        assert!(is_secretary_committee(Some("office"), None));
        assert!(!is_secretary_committee(Some("commons"), None));
        assert!(!is_secretary_committee(None, None));
        assert!(is_secretary_committee(Some("desk"), Some("desk")));
        assert!(!is_secretary_committee(Some("office"), Some("desk")));

        assert_eq!(
            filter_non_secretary_committees(
                &["office".into(), "commons".into(), "refund-v2".into()],
                None,
            ),
            vec!["commons".to_string(), "refund-v2".to_string()]
        );

        let groups = vec![
            SessionGroup {
                committee: Some("office".into()),
                title: "office".into(),
                waiting: 0,
                status: Some(SessionStatus::Idle),
                active: true,
                is_private: false,
                sessions: vec![session("sec", "office::secretary", Some("office"), true)],
            },
            SessionGroup {
                committee: Some("commons".into()),
                title: "commons".into(),
                waiting: 0,
                status: Some(SessionStatus::Idle),
                active: true,
                is_private: false,
                sessions: vec![
                    session("s1", "commons::main", Some("commons"), true),
                    session("s2", "commons::old", Some("commons"), false),
                ],
            },
            SessionGroup {
                committee: Some("dormant".into()),
                title: "dormant".into(),
                waiting: 0,
                status: Some(SessionStatus::Stopped),
                active: false,
                is_private: false,
                sessions: vec![session("s3", "dormant::bot", Some("dormant"), false)],
            },
            SessionGroup {
                committee: None,
                title: "No committee".into(),
                waiting: 0,
                status: Some(SessionStatus::Stopped),
                active: false,
                is_private: false,
                sessions: vec![session("s4", "scratch", None, false)],
            },
        ];

        let active_only = visible_committee_groups(&groups, None, false, None);
        assert_eq!(
            active_only
                .iter()
                .map(|g| g.committee.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("commons")]
        );
        assert_eq!(
            active_only[0]
                .sessions
                .iter()
                .map(SessionLine::short_name)
                .collect::<Vec<_>>(),
            vec!["main"]
        );

        let with_inactive = visible_committee_groups(&groups, None, true, None);
        assert_eq!(
            with_inactive
                .iter()
                .map(|g| g.committee.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("commons"), Some("dormant")]
        );
        assert_eq!(
            with_inactive[0]
                .sessions
                .iter()
                .map(SessionLine::short_name)
                .collect::<Vec<_>>(),
            vec!["main", "old"]
        );

        let searched = visible_committee_groups(&groups, None, true, Some("dormant"));
        assert_eq!(
            searched
                .iter()
                .map(|g| g.committee.as_deref())
                .collect::<Vec<_>>(),
            vec![Some("dormant")]
        );
        assert!(visible_committee_groups(&groups, None, true, Some("No committee")).is_empty());
    }
}
