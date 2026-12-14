//! The Inbox (macOS and iOS) projects runtime gates and committee threads from the same snapshot.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::time::SystemTime;

use crate::state::{
    AppState, ApprovalRequest, ArtifactItem, CommissionThread, DocketEntry, HostedSession,
    InboxThread, LinkedDownstreamView, count,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum InboxFilter {
    All,
    NeedsMe,
    Sent,
    Gates,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum SessionGateAction {
    Allow,
    AllowForSession,
    Deny,
    DenyAndStop,
    OpenTerminal,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum SessionGateKind {
    Prompt { hosted: HostedSession },
    ToolApproval { approval: ApprovalRequest },
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SessionGate {
    pub session: String,
    pub kind: SessionGateKind,
    pub summary: String,
    pub actions: Vec<SessionGateAction>,
    pub since: SystemTime,
}

impl From<&HostedSession> for SessionGate {
    fn from(session: &HostedSession) -> Self {
        use SessionGateAction::*;
        let mut actions = Vec::new();
        if session.prompt_answerable {
            actions.extend([Allow, AllowForSession, Deny]);
        }
        actions.push(OpenTerminal);
        Self {
            session: session.session_id.clone(),
            kind: SessionGateKind::Prompt {
                hosted: session.clone(),
            },
            summary: session.prompt_tool.clone().unwrap_or_default(),
            actions,
            since: session.prompt_since.unwrap_or(SystemTime::UNIX_EPOCH),
        }
    }
}

impl From<&ApprovalRequest> for SessionGate {
    fn from(approval: &ApprovalRequest) -> Self {
        use SessionGateAction::*;
        Self {
            session: approval.thread.clone(),
            kind: SessionGateKind::ToolApproval {
                approval: approval.clone(),
            },
            summary: approval.summary.clone(),
            actions: vec![Allow, AllowForSession, Deny, DenyAndStop],
            since: approval.received_at,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum UnifiedThreadState {
    NeedsAction,
    InProgress,
    Done,
}

/// One row per committee thread. A desk entry supplies the event needed by
/// the desk actions, which may differ from the root used by thread actions.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct UnifiedThread {
    pub id: String,
    pub committee: String,
    pub root_seq: Option<u64>,
    pub title: String,
    pub since: SystemTime,
    pub updated: Option<u64>,
    pub needs_me: bool,
    pub needs_authorization: bool,
    pub initiated_by_me: bool,
    pub state: UnifiedThreadState,
    pub unread: bool,
    pub awaiting_acceptance: bool,
    pub can_take: bool,
    pub status_label: Option<String>,
    pub summary: Option<String>,
    pub origin_label: Option<String>,
    pub phase: Option<String>,
    pub artifacts: Vec<ArtifactItem>,
    pub next_owner: Option<String>,
    pub linked_downstream: Option<LinkedDownstreamView>,
    pub docket: Option<DocketEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum InboxItemPayload {
    Gate {
        gate: Box<SessionGate>,
    },
    /// An open proposal awaiting the person's vote. Its own thread is
    /// not listed beside it.
    Proposal {
        proposal: Box<crate::governance::ProposalSummaryView>,
    },
    Thread {
        thread: Box<UnifiedThread>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct InboxItem {
    pub id: String,
    pub payload: InboxItemPayload,
}

impl InboxItem {
    fn matches(&self, filter: InboxFilter) -> bool {
        match (filter, &self.payload) {
            (InboxFilter::All, _)
            | (InboxFilter::Gates | InboxFilter::NeedsMe, InboxItemPayload::Gate { .. })
            | (InboxFilter::NeedsMe, InboxItemPayload::Proposal { .. }) => true,
            (InboxFilter::NeedsMe, InboxItemPayload::Thread { thread }) => thread.needs_me,
            (InboxFilter::Sent, InboxItemPayload::Thread { thread }) => thread.initiated_by_me,
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, uniffi::Record)]
pub struct InboxCounts {
    pub all: u32,
    pub needs_me: u32,
    pub sent: u32,
    pub gates: u32,
    /// Open proposals awaiting the person's vote.
    #[uniffi(default = 0)]
    pub proposals: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, uniffi::Record)]
pub struct InboxFeed {
    pub items: Vec<InboxItem>,
    pub counts: InboxCounts,
}

impl InboxFeed {
    pub fn filtered(&self, filter: InboxFilter) -> Vec<InboxItem> {
        self.items
            .iter()
            .filter(|item| item.matches(filter))
            .cloned()
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ThreadKey<'a> {
    Root(&'a str, u64),
    Docket(&'a str, &'a str, u64),
}

impl ThreadKey<'_> {
    fn parts(self) -> (String, String, Option<u64>) {
        match self {
            Self::Root(committee, root) => (
                format!("thread:{committee}:{root}"),
                committee.into(),
                Some(root),
            ),
            Self::Docket(senate, committee, seq) => (
                format!("docket:{senate}:{committee}:{seq}"),
                committee.into(),
                None,
            ),
        }
    }
}

/// Borrow each source until search and agent selection have been applied.
#[derive(Default)]
struct ThreadSources<'a> {
    waiting: Option<&'a InboxThread>,
    sent: Option<&'a CommissionThread>,
    docket: Option<&'a DocketEntry>,
}

impl ThreadSources<'_> {
    fn matches_agent(&self, agent: Option<&str>) -> bool {
        agent.is_none_or(|agent| {
            self.sent.is_some()
                || self.docket.is_some()
                || self
                    .waiting
                    .is_some_and(|t| t.escalated || t.for_agents.iter().any(|a| a == agent))
        })
    }

    fn matches_query(&self, query: &str) -> bool {
        let contains = |s: &str| s.to_lowercase().contains(query);
        query.is_empty()
            || self.waiting.is_some_and(|t| {
                [
                    t.title.as_str(),
                    &t.committee,
                    &t.from,
                    t.news_line.as_deref().unwrap_or(""),
                ]
                .into_iter()
                .any(contains)
                    || t.root.to_string().contains(query)
            })
            || self.sent.is_some_and(|t| {
                [
                    Some(t.title.as_str()),
                    Some(t.committee.as_str()),
                    t.phase.as_deref(),
                    t.next_owner.as_deref(),
                    t.summary_line.as_deref(),
                    t.origin_label.as_deref(),
                    t.owner.as_deref(),
                ]
                .into_iter()
                .flatten()
                .any(contains)
                    || t.artifacts
                        .iter()
                        .any(|a| contains(&a.label) || contains(&a.value))
                    || t.root.to_string().contains(query)
            })
            || self.docket.is_some_and(|entry| {
                [&*entry.committee, &entry.body, &entry.by, &entry.why]
                    .into_iter()
                    .any(contains)
                    || entry.seq.to_string().contains(query)
            })
    }

    fn project(self, key: ThreadKey<'_>, person: Option<&str>) -> UnifiedThread {
        let Self {
            waiting,
            sent,
            docket,
        } = self;
        let (id, committee, root_seq) = key.parts();
        let updated = waiting.map(|t| t.updated).max(sent.map(|t| t.updated));
        let current_waiting = waiting.filter(|t| Some(t.updated) == updated);
        let current_sent = sent.filter(|t| Some(t.updated) == updated);
        let next_owner = current_sent
            .and_then(|t| t.next_owner.as_ref())
            .or_else(|| current_waiting.and_then(|t| t.next_owner.as_ref()));
        let names_person = |address: &str| {
            let address = address
                .strip_prefix('[')
                .and_then(|address| address.strip_suffix(']'))
                .unwrap_or(address);
            Some(address.strip_prefix("senator::").unwrap_or(address)) == person
        };
        let initiated_by_me = sent.is_some()
            || waiting.is_some_and(|t| names_person(&t.from))
            || docket.is_some_and(|entry| names_person(&entry.by));
        let awaiting_acceptance = current_waiting.is_some_and(|t| t.awaiting_acceptance)
            || current_sent.is_some_and(|t| t.awaiting_acceptance);
        let awaiting_my_acceptance = awaiting_acceptance
            && match next_owner {
                Some(owner) => names_person(owner),
                None => initiated_by_me || waiting.is_some_and(|t| t.for_person),
            };
        let unread_for_me = sent.is_some_and(|t| t.unread)
            || waiting.is_some_and(|t| t.unread && (t.for_person || initiated_by_me));
        let needs_authorization =
            waiting.is_some_and(|t| t.to_decide) || docket.is_some_and(|entry| entry.can_forward);
        let needs_action = needs_authorization
            || awaiting_my_acceptance
            || waiting.is_some_and(|t| t.for_person && !t.unread)
            || docket.is_some_and(|entry| entry.can_decide);
        let needs_me = needs_action || unread_for_me;
        let done = current_sent.is_some_and(|t| t.bucket == "completed_unread")
            || current_waiting.is_some_and(|t| t.answered && t.state != "processing");
        let state = match (needs_action, done, unread_for_me) {
            (true, _, _) | (false, false, true) => UnifiedThreadState::NeedsAction,
            (_, true, _) => UnifiedThreadState::Done,
            _ => UnifiedThreadState::InProgress,
        };

        UnifiedThread {
            id,
            committee,
            root_seq,
            updated,
            needs_me,
            needs_authorization,
            initiated_by_me,
            state,
            unread: waiting.is_some_and(|t| t.unread) || sent.is_some_and(|t| t.unread),
            awaiting_acceptance,
            can_take: waiting.is_some_and(|t| t.takeover.is_none()),
            title: current_waiting
                .map(|t| t.title.clone())
                .or_else(|| sent.map(|t| t.title.clone()))
                .or_else(|| docket.map(|entry| entry.body.clone()))
                .unwrap_or_default(),
            since: waiting
                .map(|t| t.since)
                .or_else(|| docket.map(|e| e.since))
                .or_else(|| sent.map(|t| t.since))
                .unwrap_or(SystemTime::UNIX_EPOCH),
            status_label: current_sent
                .map(|t| t.bucket_label.clone())
                .or_else(|| {
                    current_waiting
                        .map(|t| t.news_kind_label.as_ref().unwrap_or(&t.kind_label).clone())
                })
                .or_else(|| docket.map(|e| e.kind_label.clone())),
            summary: current_waiting
                .and_then(|t| t.news_line.clone().or_else(|| t.reason.clone()))
                .or_else(|| current_sent.and_then(|t| t.summary_line.clone()))
                .or_else(|| docket.map(|entry| entry.why.clone())),
            origin_label: sent.and_then(|t| t.origin_label.clone()),
            phase: current_sent
                .and_then(|t| t.phase.clone())
                .or_else(|| current_waiting.and_then(|t| t.phase.clone())),
            artifacts: current_sent
                .map(|t| &t.artifacts)
                .or_else(|| current_waiting.map(|t| &t.artifacts))
                .cloned()
                .unwrap_or_default(),
            next_owner: next_owner.cloned(),
            linked_downstream: current_sent
                .and_then(|t| t.linked_downstream.clone())
                .or_else(|| current_waiting.and_then(|t| t.linked_downstream.clone())),
            docket: docket.cloned(),
        }
    }
}

impl AppState {
    pub(crate) fn project_inbox(&self, agent: Option<&str>, query: Option<&str>) -> InboxFeed {
        if !self.online {
            return InboxFeed::default();
        }
        let agent = agent.map(str::trim).filter(|agent| !agent.is_empty());
        let query = query.unwrap_or_default().trim().to_lowercase();
        let person = self.person.as_deref();
        let contains = |s: &str| query.is_empty() || s.to_lowercase().contains(&query);

        let mut gates: Vec<_> = self
            .sessions
            .iter()
            .filter(|s| {
                s.prompt_since.is_some()
                    && [
                        s.display_name.as_str(),
                        &s.mention,
                        &s.runtime,
                        s.committee.as_deref().unwrap_or(""),
                        s.prompt_tool.as_deref().unwrap_or(""),
                    ]
                    .into_iter()
                    .any(contains)
            })
            .map(|s| (0, format!("prompt:{}", s.session_id), SessionGate::from(s)))
            .chain(
                self.approvals
                    .iter()
                    .filter(|a| {
                        [
                            Some(a.summary.as_str()),
                            Some(a.thread.as_str()),
                            a.command.as_deref(),
                            a.cwd.as_deref(),
                            a.reason.as_deref(),
                        ]
                        .into_iter()
                        .flatten()
                        .any(contains)
                    })
                    .map(|a| (1, format!("approval:{}", a.id), SessionGate::from(a))),
            )
            .collect();
        gates.sort_by(|a, b| (a.0, a.2.since, &a.1).cmp(&(b.0, b.2.since, &b.1)));

        // `open_proposals` is already longest-open first.
        let proposals: Vec<_> = self
            .open_proposals
            .iter()
            .filter(|p| {
                query.is_empty()
                    || [
                        p.title.as_str(),
                        &p.committee,
                        &p.author,
                        &p.author_display,
                        p.origin_order.as_deref().unwrap_or(""),
                    ]
                    .into_iter()
                    .any(contains)
                    || p.root_seq.to_string().contains(&query)
            })
            .collect();
        let proposal_roots: std::collections::BTreeSet<(&str, u64)> = self
            .open_proposals
            .iter()
            .map(|p| (p.committee.as_str(), p.root_seq))
            .collect();

        let mut by_key = BTreeMap::<_, ThreadSources>::new();
        for t in &self.inbox {
            by_key
                .entry(ThreadKey::Root(&t.committee, t.root))
                .or_default()
                .waiting = Some(t);
        }
        for t in &self.commissions {
            by_key
                .entry(ThreadKey::Root(&t.committee, t.root))
                .or_default()
                .sent = Some(t);
        }
        for senate in &self.docket {
            for entry in senate.committees.iter().flat_map(|c| &c.items) {
                let key = match entry.root_seq {
                    Some(root) => ThreadKey::Root(&entry.committee, root),
                    None => ThreadKey::Docket(&senate.senate, &entry.committee, entry.seq),
                };
                by_key.entry(key).or_default().docket = Some(entry);
            }
        }
        let mut threads: Vec<_> = by_key
            .into_iter()
            .filter(|(key, _)| match key {
                ThreadKey::Root(committee, root) => !proposal_roots.contains(&(*committee, *root)),
                ThreadKey::Docket(..) => true,
            })
            .filter(|(_, sources)| sources.matches_agent(agent) && sources.matches_query(&query))
            .map(|(key, sources)| sources.project(key, person))
            .collect();
        threads.sort_by(|a, b| thread_order(a).cmp(&thread_order(b)));

        let items: Vec<_> = gates
            .into_iter()
            .map(|(_, id, gate)| InboxItem {
                id,
                payload: InboxItemPayload::Gate {
                    gate: Box::new(gate),
                },
            })
            .chain(proposals.into_iter().map(|proposal| InboxItem {
                id: format!("proposal:{}:{}", proposal.committee, proposal.root_seq),
                payload: InboxItemPayload::Proposal {
                    proposal: Box::new(proposal.clone()),
                },
            }))
            .chain(threads.into_iter().map(|thread| InboxItem {
                id: thread.id.clone(),
                payload: InboxItemPayload::Thread {
                    thread: Box::new(thread),
                },
            }))
            .collect();
        let total = |filter| count(items.iter().filter(|item| item.matches(filter)).count());
        InboxFeed {
            counts: InboxCounts {
                all: count(items.len()),
                needs_me: total(InboxFilter::NeedsMe),
                sent: total(InboxFilter::Sent),
                gates: total(InboxFilter::Gates),
                proposals: count(
                    items
                        .iter()
                        .filter(|item| matches!(item.payload, InboxItemPayload::Proposal { .. }))
                        .count(),
                ),
            },
            items,
        }
    }
}

fn thread_order(t: &UnifiedThread) -> (u8, SystemTime, Reverse<Option<u64>>, &str) {
    let rank = match (t.needs_authorization, t.needs_me, t.initiated_by_me) {
        (true, _, _) => 0,
        (_, true, _) => 1,
        (_, _, true) => 2,
        _ => 3,
    };
    (rank, t.since, Reverse(t.updated), &t.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Model;
    use crate::state::inbox_fixtures::{approval, commission, docket, prompt_session, thread_item};

    fn fixture() -> AppState {
        let mut model = Model::default();
        model.online = true;
        let mut state = AppState::from_model(&model, chrono::Utc::now());
        state.person = Some("alice".into());
        state.sessions = vec![prompt_session("screen", 10), prompt_session("claude", 20)];
        state.sessions[0].prompt_answerable = false;
        state.approvals = vec![approval("tool", 30)];
        state.inbox = vec![
            thread_item("payments", 10, 100, true, false, &["claude"]),
            thread_item("refund-v2", 10, 110, false, false, &["codex"]),
            thread_item("notes", 10, 120, false, false, &["claude"]),
        ];
        state.inbox[1].unread = false;
        state.inbox[1].answered = true;
        state.inbox[2].unread = false;
        state.inbox[2].from = "[senator::alice]".into();
        state.commissions = vec![
            commission("payments", 10, 10, "pending_acceptance"),
            commission("docs", 30, 30, "in_progress"),
        ];
        state.commissions[0].phase = Some("handoff".into());
        let mut desk = docket("payments", 10, 200);
        let item = &mut desk.committees[0].items[0];
        item.seq = 40;
        item.body = "Desk forwarding".into();
        state.docket = vec![desk];
        state
    }

    fn thread(feed: &InboxFeed, id: &str) -> UnifiedThread {
        feed.items
            .iter()
            .find_map(|item| match &item.payload {
                InboxItemPayload::Thread { thread } if item.id == id => {
                    Some(thread.as_ref().clone())
                }
                _ => None,
            })
            .expect(id)
    }

    #[test]
    fn one_thread_keeps_every_facet_and_the_original_desk_action_key() {
        let state = fixture();
        let feed = state.project_inbox(None, None);
        assert_eq!(
            feed.counts,
            InboxCounts {
                all: 7,
                needs_me: 4,
                sent: 3,
                gates: 3,
                proposals: 0,
            }
        );
        assert_eq!(
            feed.items
                .iter()
                .map(|item| &item.id)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            7
        );
        let payments = thread(&feed, "thread:payments:10");
        assert_eq!(payments.root_seq, Some(10));
        assert_eq!(payments.docket.unwrap().seq, 40);
        assert!(payments.needs_me && payments.needs_authorization && payments.initiated_by_me);
        assert!(payments.unread && payments.awaiting_acceptance && payments.can_take);
        assert_eq!(payments.state, UnifiedThreadState::NeedsAction);
        assert_eq!(
            thread(&feed, "thread:refund-v2:10").state,
            UnifiedThreadState::Done
        );
        assert_eq!(
            thread(&feed, "thread:docs:30").state,
            UnifiedThreadState::InProgress
        );
        let ids = |filter| {
            feed.filtered(filter)
                .into_iter()
                .map(|item| item.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(InboxFilter::NeedsMe),
            [
                "prompt:screen",
                "prompt:claude",
                "approval:tool",
                "thread:payments:10"
            ]
        );
        assert_eq!(
            ids(InboxFilter::Sent),
            ["thread:payments:10", "thread:docs:30", "thread:notes:10"]
        );

        let gates = feed.filtered(InboxFilter::Gates);
        let actions = |idx: usize| {
            let InboxItemPayload::Gate { gate } = &gates[idx].payload else {
                panic!("expected a gate")
            };
            gate.actions.as_slice()
        };
        use SessionGateAction::*;
        assert_eq!(actions(0), [OpenTerminal]);
        assert_eq!(actions(1), [Allow, AllowForSession, Deny, OpenTerminal]);
        assert_eq!(actions(2), [Allow, AllowForSession, Deny, DenyAndStop]);
    }

    #[test]
    fn removing_each_source_independently_removes_its_facts() {
        let state = fixture();
        let project =
            |state: &AppState| thread(&state.project_inbox(None, None), "thread:payments:10");

        let mut without_waiting = state.clone();
        without_waiting.inbox.clear();
        let sent_and_docket = project(&without_waiting);
        assert!(!sent_and_docket.can_take && !sent_and_docket.unread);
        assert!(sent_and_docket.initiated_by_me && sent_and_docket.needs_authorization);

        let mut without_sent = state.clone();
        without_sent.commissions.clear();
        let waiting_and_docket = project(&without_sent);
        assert!(!waiting_and_docket.initiated_by_me && !waiting_and_docket.awaiting_acceptance);
        assert!(waiting_and_docket.can_take && waiting_and_docket.needs_authorization);

        let mut without_docket = state.clone();
        without_docket.docket.clear();
        let waiting_and_sent = project(&without_docket);
        assert!(!waiting_and_sent.needs_authorization && waiting_and_sent.docket.is_none());
        assert!(
            waiting_and_sent.can_take
                && waiting_and_sent.initiated_by_me
                && waiting_and_sent.needs_me
        );
    }

    #[test]
    fn filters_match_all_source_text_without_discarding_other_facets() {
        let state = fixture();
        let full = thread(&state.project_inbox(None, None), "thread:payments:10");
        for query in ["  DESK FORWARDING ", "handoff", "thread payments"] {
            let filtered = state.project_inbox(Some("unrelated-agent"), Some(query));
            assert_eq!(filtered.counts.all, 1);
            assert_eq!(thread(&filtered, &full.id), full);
        }
    }

    #[test]
    fn agent_review_and_unread_stay_in_all() {
        let mut state = fixture();
        state.inbox = vec![thread_item("webway", 10, 100, false, false, &["claude1"])];
        state.commissions.clear();
        state.docket.clear();
        state.inbox[0].next_owner = Some("[senator::claude1]".into());

        for (awaiting_acceptance, unread) in [(true, false), (false, true), (true, true)] {
            state.inbox[0].awaiting_acceptance = awaiting_acceptance;
            state.inbox[0].unread = unread;
            let feed = state.project_inbox(None, None);
            let review = thread(&feed, "thread:webway:10");
            assert_eq!(review.awaiting_acceptance, awaiting_acceptance);
            assert_eq!(review.unread, unread);
            assert!(
                !review.needs_me,
                "acceptance={awaiting_acceptance}, unread={unread}"
            );
            assert_eq!(review.state, UnifiedThreadState::InProgress);
            assert_eq!(feed.counts.needs_me, feed.counts.gates);
        }
    }

    #[test]
    fn pending_acceptance_uses_the_current_owner_or_falls_back_to_personal_threads() {
        let mut state = fixture();
        let mut review = thread_item("webway", 10, 100, false, false, &["claude1"]);
        review.awaiting_acceptance = true;
        review.unread = false;
        state.inbox = vec![review];
        state.commissions.clear();
        state.docket.clear();

        for owner in ["alice", "senator::alice", "[senator::alice]"] {
            state.inbox[0].next_owner = Some(owner.into());
            let feed = state.project_inbox(None, None);
            let review = thread(&feed, "thread:webway:10");
            assert!(review.needs_me, "{owner}");
            assert_eq!(review.next_owner.as_deref(), Some(owner));
        }

        state.inbox[0].next_owner = None;
        assert!(!thread(&state.project_inbox(None, None), "thread:webway:10").needs_me);
        state.inbox[0].from = "[senator::alice]".into();
        assert!(thread(&state.project_inbox(None, None), "thread:webway:10").needs_me);

        // The newer sent snapshot assigns review elsewhere, even on my own thread.
        state.inbox[0].next_owner = Some("[senator::alice]".into());
        let mut sent = commission("webway", 10, 100, "pending_acceptance");
        sent.updated = 11;
        sent.next_owner = Some("[senator::claude1]".into());
        state.commissions = vec![sent];
        let review = thread(&state.project_inbox(None, None), "thread:webway:10");
        assert_eq!(review.next_owner.as_deref(), Some("[senator::claude1]"));
        assert!(review.awaiting_acceptance && review.initiated_by_me && !review.needs_me);

        state.inbox[0].unread = true;
        assert!(thread(&state.project_inbox(None, None), "thread:webway:10").needs_me);
    }

    fn open_proposal(
        committee: &str,
        root: u64,
        minutes: u64,
    ) -> crate::governance::ProposalSummaryView {
        use crate::governance::{ProposalEffectKind, ProposalStateView, ProposalSummaryView};
        let at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60 * minutes);
        ProposalSummaryView {
            committee: committee.into(),
            root_seq: root,
            title: format!("Proposal {root}"),
            effect_kind: ProposalEffectKind::Decision,
            author: "[senator::claude]".into(),
            author_display: "claude".into(),
            state: ProposalStateView::Open,
            legacy: false,
            revision: "01JF3ZKQ7Y8N2B5C9XK3QA".into(),
            revision_short: "9xk3qa".into(),
            revision_count: 1,
            origin_order: Some("nightly-audit".into()),
            vote: None,
            opened_at: at,
            updated_at: at,
        }
    }

    #[test]
    fn open_proposals_need_the_person_and_replace_their_own_thread() {
        let mut state = fixture();
        state.open_proposals = vec![
            open_proposal("payments", 10, 1),
            open_proposal("docs", 77, 2),
        ];
        let feed = state.project_inbox(None, None);
        assert_eq!(feed.counts.proposals, 2);
        // The proposal's own thread (payments #10) is the proposal item now.
        assert!(!feed.items.iter().any(|i| i.id == "thread:payments:10"));
        let ids = |filter| {
            feed.filtered(filter)
                .into_iter()
                .map(|item| item.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(InboxFilter::NeedsMe),
            [
                "prompt:screen",
                "prompt:claude",
                "approval:tool",
                "proposal:payments:10",
                "proposal:docs:77",
            ]
        );
        assert!(
            !ids(InboxFilter::Sent)
                .iter()
                .any(|id| id.starts_with("proposal:"))
        );
        assert!(
            !ids(InboxFilter::Gates)
                .iter()
                .any(|id| id.starts_with("proposal:"))
        );
        // Searched by title, order or seq.
        for query in ["proposal 77", "NIGHTLY", "77"] {
            let found = state.project_inbox(None, Some(query));
            assert!(
                found.items.iter().any(|i| i.id == "proposal:docs:77"),
                "{query}"
            );
        }
        let none = state.project_inbox(None, Some("zzz-nothing"));
        assert_eq!(none.counts.proposals, 0);
    }

    #[test]
    fn rootless_docket_keys_are_scoped_to_the_senate() {
        let mut state = fixture();
        let mut rootless = docket("payments", 10, 100);
        rootless.senate = "other-senate".into();
        let entry = &mut rootless.committees[0].items[0];
        entry.root_seq = None;
        entry.can_decide = false;
        entry.can_forward = false;
        state.docket.push(rootless);
        let feed = state.project_inbox(None, None);
        let entry = thread(&feed, "docket:other-senate:payments:10");
        assert_eq!(entry.root_seq, None);
        assert!(!entry.needs_me && !entry.needs_authorization);
        assert!(thread(&feed, "thread:payments:10").needs_authorization);
    }
}
