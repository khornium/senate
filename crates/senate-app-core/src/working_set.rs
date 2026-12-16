//! The sidebar's working set and the committee brief, for the app.
//!
//! Both are the TUI's own rules ([`senate_machine::host::view`]): the
//! committees in three bands ([`sidebar_working_set`]), and each
//! committee's brief with its checkpoints as one line each, stale when a
//! question came after them unanswered ([`committee_brief`]).

use std::sync::Arc;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use senate_core::{Address, Brief, CommitteeId, EventId, Locale, Seq};
use senate_machine::host::view::{Band, Headline, Touch, checkpoint_lines, summary_line};
use senate_machine::ipc::{Posted, Request, SessionSelector};

use crate::ffi::{AppCore, CoreError};
use crate::tree::{SessionGroup, SessionStatus};

/// The sidebar's committees in their bands, each in name order.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct WorkingSet {
    /// Something there waits on the person. Empty when nothing does.
    pub needs_you: Vec<SessionGroup>,
    /// Pinned, mid-turn, or among the most recently touched.
    pub focus: Vec<SessionGroup>,
    /// Everything else, shown folded as `N quiet`.
    pub quiet: Vec<SessionGroup>,
}

/// Band `groups` (the sidebar's, as shown) with the committees the person
/// pinned to Focus.
#[uniffi::export]
pub fn sidebar_working_set(groups: Vec<SessionGroup>, pinned: Vec<String>) -> WorkingSet {
    working_set_at(groups, &pinned, Utc::now())
}

fn working_set_at(groups: Vec<SessionGroup>, pinned: &[String], now: DateTime<Utc>) -> WorkingSet {
    let touches: Vec<Touch> = groups
        .iter()
        .map(|g| Touch {
            needs_you: g.waiting > 0 || g.status == Some(SessionStatus::NeedsYou),
            live: g.sessions.iter().any(|s| {
                !matches!(
                    s.status,
                    SessionStatus::Stopped | SessionStatus::Paused | SessionStatus::Hibernated
                )
            }),
            pinned: g.committee.as_ref().is_some_and(|c| pinned.contains(c)),
            touched: g
                .sessions
                .iter()
                .map(|s| DateTime::<Utc>::from(s.last_activity))
                .max(),
        })
        .collect();
    let bands = senate_machine::host::view::working_set(&touches, now);
    let mut set = WorkingSet {
        needs_you: Vec::new(),
        focus: Vec::new(),
        quiet: Vec::new(),
    };
    let mut pinned_focus = Vec::new();
    let mut other_focus = Vec::new();
    for (group, band) in groups.into_iter().zip(bands) {
        match band {
            Band::NeedsYou => set.needs_you.push(group),
            Band::Focus => {
                if group.committee.as_ref().is_some_and(|c| pinned.contains(c)) {
                    pinned_focus.push(group);
                } else {
                    other_focus.push(group);
                }
            }
            Band::Quiet => set.quiet.push(group),
        }
    }
    pinned_focus.extend(other_focus);
    set.focus = pinned_focus;
    set
}

/// One agent's latest checkpoint, as one line.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CheckpointLine {
    /// The agent, as a mention.
    pub agent: String,
    pub summary: String,
    pub seq: u64,
    pub at: SystemTime,
    pub branch: Option<String>,
    /// A question was asked after it and is still unanswered.
    pub stale: bool,
}

impl From<Headline> for CheckpointLine {
    fn from(h: Headline) -> Self {
        Self {
            agent: Address::senator(&h.agent).in_text(),
            summary: h.summary,
            seq: h.seq.0,
            at: h.ts.into(),
            branch: h.branch,
            stale: h.stale,
        }
    }
}

/// A decision, a question or an agent's note, as one line.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct BriefLine {
    pub seq: u64,
    pub at: SystemTime,
    /// Who: a mention.
    pub by: String,
    pub text: String,
}

/// What a person needs to pick a committee up again: its brief, newest
/// first.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct CommitteeBrief {
    pub committee: String,
    /// The last seq the brief folded in.
    pub head: u64,
    /// The Speaker's "top three things right now", when written.
    pub top: Option<String>,
    /// Each seated agent's latest checkpoint, newest first.
    pub checkpoints: Vec<CheckpointLine>,
    /// Decisions in force, newest first.
    pub decisions: Vec<BriefLine>,
    /// While no decision is recorded: what agents noted as decided in
    /// their checkpoints, newest first. Confirmed by no one.
    pub decision_notes: Vec<BriefLine>,
    /// Questions nobody has answered, newest first.
    pub open_questions: Vec<BriefLine>,
}

impl CommitteeBrief {
    /// The newest checkpoint: the committee's line in the sidebar.
    pub fn headline(&self) -> Option<&CheckpointLine> {
        self.checkpoints.first()
    }
}

impl From<Brief> for CommitteeBrief {
    fn from(brief: Brief) -> Self {
        let mut decisions: Vec<_> = brief
            .decisions
            .iter()
            .map(|d| BriefLine {
                seq: d.seq.0,
                at: d.ts.into(),
                by: d.by.in_text(),
                text: summary_line(&d.body),
            })
            .collect();
        decisions.reverse();
        let decision_notes = brief
            .decision_notes
            .iter()
            .map(|n| BriefLine {
                seq: n.seq.0,
                at: n.ts.into(),
                by: Address::senator(&n.agent).in_text(),
                text: summary_line(&n.notes),
            })
            .collect();
        let mut open_questions: Vec<_> = brief
            .open_questions
            .iter()
            .map(|q| BriefLine {
                seq: q.seq.0,
                at: q.ts.into(),
                by: q.from.in_text(),
                text: summary_line(&q.body),
            })
            .collect();
        open_questions.reverse();
        Self {
            committee: brief.committee.to_string(),
            head: brief.head.0,
            top: brief.top.as_ref().map(|t| t.body.trim().to_string()),
            checkpoints: checkpoint_lines(&brief)
                .into_iter()
                .map(CheckpointLine::from)
                .collect(),
            decisions,
            decision_notes,
            open_questions,
        }
    }
}

/// The committee's brief, read from the log now.
#[uniffi::export]
pub async fn committee_brief(
    core: Arc<AppCore>,
    committee: String,
) -> Result<CommitteeBrief, CoreError> {
    let request = Request::Brief {
        session: SessionSelector::default(),
        committee: Some(core.committee_id(&committee)?),
    };
    let brief: Brief = core
        .on_runtime(move |driver| async move { driver.read(&request).await })
        .await?;
    Ok(brief.into())
}

/// The request that records the person's decision on `committee`, in
/// `thread` when given: refused when `summary` is empty.
fn decision_request(
    committee: CommitteeId,
    thread: Option<u64>,
    summary: &str,
    locale: Locale,
) -> Result<Request, CoreError> {
    let summary = summary.trim();
    if summary.is_empty() {
        return Err(CoreError::Invalid {
            message: locale
                .pick("决定的内容为空", "the decision is empty")
                .to_string(),
        });
    }
    Ok(Request::RecordDecision {
        committee,
        thread: thread.map(Seq),
        summary: summary.to_string(),
        // One id per decision: a retry of the same request is the same one.
        id: Some(EventId::new()),
    })
}

/// Record a decision as the person (the human's gavel): a `decision` in
/// the committee log in their own name, in the thread `thread` belongs to
/// when given. Agents only propose decisions; this is the person's to do,
/// and the daemon refuses it from an agent's terminal. The committee's
/// brief and inboxes follow as state.
#[uniffi::export]
pub async fn record_decision(
    core: Arc<AppCore>,
    committee: String,
    thread: Option<u64>,
    summary: String,
) -> Result<(), CoreError> {
    let committee = core.committee_id(&committee)?;
    let request = decision_request(committee.clone(), thread, &summary, core.locale())?;
    core.on_runtime(move |driver| async move {
        let posted = driver.read::<Posted>(&request).await;
        driver.refresh_committee(&committee).await;
        driver.changed();
        driver.publish_now();
        posted
    })
    .await
    .map(drop)
}

/// Close (archive) a thread as the person, first recording `decision` in
/// it when one is given. When the decision is refused the thread stays
/// open.
#[uniffi::export]
pub async fn close_thread_with_decision(
    core: Arc<AppCore>,
    committee: String,
    thread: u64,
    decision: Option<String>,
) -> Result<(), CoreError> {
    if let Some(summary) = decision.filter(|d| !d.trim().is_empty()) {
        record_decision(Arc::clone(&core), committee.clone(), Some(thread), summary).await?;
    }
    core.close(committee, thread).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::SessionLine;
    use chrono::TimeDelta;

    fn group(name: &str, waiting: u32, status: SessionStatus, hours_ago: i64) -> SessionGroup {
        let at: SystemTime = (Utc::now() - TimeDelta::hours(hours_ago)).into();
        SessionGroup {
            committee: Some(name.into()),
            title: name.into(),
            waiting,
            status: Some(status),
            active: true,
            is_private: false,
            sessions: vec![SessionLine {
                attention_tier: None,
                attention_since: None,
                session_id: format!("{name}-main"),
                display_name: format!("{name}::main"),
                mention: format!("[senator::{name}-main]"),
                committee: Some(name.into()),
                chair: true,
                runtime: "claude".into(),
                model: None,
                dir: "/repo".into(),
                branch: None,
                title: None,
                status,
                status_label: String::new(),
                working: false,
                unread: 0,
                last_activity: at,
                active: true,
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
            }],
        }
    }

    #[test]
    fn groups_band_by_what_waits_what_is_pinned_and_what_was_touched() {
        let groups = vec![
            group("alpha", 0, SessionStatus::Stopped, 1),
            group("beta", 2, SessionStatus::Idle, 500),
            group("delta", 0, SessionStatus::Stopped, 2),
            group("epsilon", 0, SessionStatus::Stopped, 300),
            group("gamma", 0, SessionStatus::Stopped, 3),
            group("kappa", 0, SessionStatus::Stopped, 400),
            group("live-idle", 0, SessionStatus::Idle, 800),
            group("omega", 0, SessionStatus::Working, 900),
            group("sleeping-old", 0, SessionStatus::Hibernated, 500),
        ];
        let set = working_set_at(groups, &["kappa".to_string()], Utc::now());
        let names = |gs: &[SessionGroup]| gs.iter().map(|g| g.title.clone()).collect::<Vec<_>>();
        assert_eq!(names(&set.needs_you), ["beta"]);
        assert_eq!(
            names(&set.focus),
            ["kappa", "alpha", "delta", "gamma", "live-idle", "omega"],
            "pinned committees sort to the top of Focus, live Idle stays in Focus, rest keep name order"
        );
        assert_eq!(names(&set.quiet), ["epsilon", "sleeping-old"]);
    }

    #[test]
    fn a_brief_reads_newest_first_with_stale_checkpoints_marked() {
        let brief: Brief = serde_json::from_value(serde_json::json!({
            "committee": "build",
            "head": 12,
            "decisions": [
                {"seq": 2, "ts": "2026-01-01T00:00:00Z", "by": "person::wendell", "body": "ship it"},
                {"seq": 8, "ts": "2026-01-03T00:00:00Z", "by": "person::wendell", "body": "# D\nno mobile yet"}
            ],
            "open_questions": [
                {"seq": 5, "ts": "2026-01-02T00:00:00Z", "from": "senator::alpha", "body": "which branch?"},
                {"seq": 11, "ts": "2026-01-04T00:00:00Z", "from": "senator::beta", "body": "ready?"}
            ],
            "checkpoints": [
                {"seq": 9, "ts": "2026-01-03T12:00:00Z", "agent": "alpha", "body": "bands done"},
                {"seq": 12, "ts": "2026-01-05T00:00:00Z", "agent": "beta", "body": "card done"}
            ]
        }))
        .unwrap();
        let brief = CommitteeBrief::from(brief);
        assert_eq!(brief.head, 12);
        assert_eq!(
            brief
                .decisions
                .iter()
                .map(|d| d.text.as_str())
                .collect::<Vec<_>>(),
            ["no mobile yet", "ship it"]
        );
        assert_eq!(brief.open_questions[0].text, "ready?");
        assert_eq!(brief.open_questions[0].by, "[senator::beta]");
        let headline = brief.headline().unwrap();
        assert_eq!(headline.summary, "card done");
        assert!(!headline.stale);
        assert!(brief.checkpoints[1].stale, "seq 11 is asked after seq 9");
    }
}
