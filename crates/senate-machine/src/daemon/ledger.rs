//! The chair ledger ([`crate::chair_ledger`]) as the daemon reads it: the
//! committee's threads and brief from the server, this machine's sessions,
//! and read-only git in the chair's own repository. Folded fresh on every
//! read; nothing is kept.
//!
//! The `chair` tool's `ledger` action reads it whatever `[chair]
//! ledger_chars` says. The session-start ledger and the `↳` hint on a
//! worker's answer run only with `ledger_chars` above 0: at 0 nothing here
//! is called.

use std::collections::{BTreeMap, BTreeSet};

use senate_core::api::ThreadsQuery;
use senate_core::{Brief, PresenceState};

use super::*;
use crate::chair_ledger::{self, ChairLedger, Inputs, Merged, Repo, Seat};

/// Bound on what a delivery or a session start waits for the ledger.
const LEDGER_TIMEOUT: Duration = Duration::from_secs(3);

/// Most cross-committee threads read for the ledger (the server's page cap).
const DISCUSSION_PAGE: usize = 101;

impl Shared {
    /// `chair(action="ledger")`: the ledger of the session's committee,
    /// for its chair only.
    pub(super) async fn on_chair_ledger(
        &self,
        selector: &SessionSelector,
    ) -> Result<ChairLedger, IpcError> {
        let (session, committee) = self.chairing(selector).await?;
        self.chair_ledger(&committee, &session, None).await
    }

    /// Whether the ledger is on (`[chair] ledger_chars` above 0).
    pub(super) fn ledger_on(&self) -> bool {
        self.config.chair.ledger_chars > 0
    }

    /// The ledger of `committee` for its chair's `session`. `brief`, when
    /// the caller has it already, saves asking for it again.
    pub(super) async fn chair_ledger(
        &self,
        committee: &CommitteeId,
        session: &Session,
        brief: Option<&Brief>,
    ) -> Result<ChairLedger, IpcError> {
        let chair = &session.agent;
        let fetched;
        let brief = match brief {
            Some(brief) => brief,
            None => {
                fetched = self.api.brief(committee).await.map_err(server_error)?;
                &fetched
            }
        };
        let (threads, discussions, aliases) = tokio::join!(
            self.api.threads(committee, None),
            self.api.thread_page(
                committee,
                ThreadsQuery {
                    include_discussions: true,
                    limit: Some(DISCUSSION_PAGE),
                    ..ThreadsQuery::default()
                },
            ),
            self.api.aliases(),
        );
        let threads = threads.map_err(server_error)?;
        let discussions = discussions.map_err(server_error)?.threads;
        let aliases = aliases.ok();
        let seats = self.ledger_seats(committee, aliases.as_ref())?;
        let online: BTreeSet<SenatorName> = brief
            .presence
            .iter()
            .filter(|p| p.state == PresenceState::Online)
            .map(|p| p.agent.clone())
            .collect();
        let people = self.people();
        let is_person = |a: &SenatorName| people.is_person(a);
        let dir = session
            .git_root
            .clone()
            .unwrap_or_else(|| session.cwd.clone());
        // Only the workers' commits are asked about; git runs off the
        // runtime's threads.
        let commits: Vec<String> = brief
            .checkpoints
            .iter()
            .filter(|c| &c.agent != chair)
            .filter_map(|c| c.commit.clone())
            .collect();
        let (default_branch, merged) = tokio::task::spawn_blocking(move || {
            let repo = Repo::open(&dir);
            let merged: BTreeMap<String, Merged> = commits
                .into_iter()
                .map(|c| {
                    let m = repo.merged(&c);
                    (c, m)
                })
                .collect();
            (repo.default_branch().map(str::to_owned), merged)
        })
        .await
        .map_err(IpcError::internal)?;
        Ok(chair_ledger::fold(
            &Inputs {
                committee,
                chair,
                head: threads.head.max(brief.head),
                seats: &seats,
                online: &online,
                threads: &threads.threads,
                discussions: &discussions,
                checkpoints: &brief.checkpoints,
                is_person: &is_person,
                default_branch,
                now: chrono::Utc::now(),
            },
            |commit| merged.get(commit).copied().unwrap_or(Merged::Unknown),
        ))
    }

    /// The committee's agent sessions on this machine: hosted ones, live or
    /// stopped, and any live one. One seat per agent, live first.
    fn ledger_seats(
        &self,
        committee: &CommitteeId,
        aliases: Option<&senate_core::alias::KnownAliases>,
    ) -> Result<Vec<Seat>, IpcError> {
        let mut seats: BTreeMap<SenatorName, Seat> = BTreeMap::new();
        for s in self.store.sessions().map_err(internal)? {
            if s.committee() != Some(committee) {
                continue;
            }
            let hosted = self
                .store
                .session_host(&s.session_id)
                .map_err(internal)?
                .is_some();
            if !hosted && !s.is_live() {
                continue;
            }
            let alias = aliases
                .map(|a| senate_core::alias::display_name(Some(a), Some(committee), &s.agent))
                .filter(|a| a != s.agent.as_str());
            let seat = seats.entry(s.agent.clone()).or_insert(Seat {
                agent: s.agent.clone(),
                alias,
                live: false,
            });
            seat.live |= s.is_live();
        }
        Ok(seats.into_values().collect())
    }

    /// The `↳` ledger hint for answers among `events` that reach `agent` as
    /// its committee's chair, with the ledger on. Off, or for anyone else,
    /// nothing is asked of the server or git.
    pub(super) async fn with_ledger_hint(&self, agent: &SenatorName, events: &mut [Event]) {
        if !self.ledger_on() {
            return;
        }
        let mut hints: BTreeMap<CommitteeId, Option<String>> = BTreeMap::new();
        for event in events.iter_mut() {
            if event.kind != Kind::Answer
                || event.from == Address::senator(agent)
                || self.chair_of(&event.committee).as_ref() != Some(agent)
            {
                continue;
            }
            let committee = event.committee.clone();
            if !hints.contains_key(&committee) {
                let hint = self.ledger_hint(agent, &committee).await;
                hints.insert(committee.clone(), hint);
            }
            if let Some(Some(hint)) = hints.get(&committee) {
                event
                    .meta
                    .insert(format::LEDGER_HINT_META.into(), hint.clone().into());
            }
        }
    }

    async fn ledger_hint(&self, agent: &SenatorName, committee: &CommitteeId) -> Option<String> {
        let session = self
            .store
            .live_sessions()
            .ok()?
            .into_iter()
            .filter(|s| &s.agent == agent && s.committee() == Some(committee))
            .max_by_key(|s| s.last_seen)?;
        match tokio::time::timeout(LEDGER_TIMEOUT, self.chair_ledger(committee, &session, None))
            .await
        {
            Ok(Ok(ledger)) => ledger.hint(self.locale),
            Ok(Err(e)) => {
                tracing::debug!(%committee, "no chair ledger hint: {e}");
                None
            }
            Err(_) => {
                tracing::debug!(%committee, "no chair ledger hint: the server was slow");
                None
            }
        }
    }

    /// The ledger a chair's starting session carries, at most `cap`
    /// characters (`ledger_chars`, or less when the brief's budget is
    /// short); `None` with the ledger off, for anyone but the chair, with
    /// no room, or when it cannot be read in time.
    pub(super) async fn hook_ledger(
        &self,
        session: &Session,
        committee: &CommitteeId,
        chair: Option<&SenatorName>,
        brief: Option<&Brief>,
        cap: usize,
    ) -> Option<String> {
        if !self.ledger_on() || chair != Some(&session.agent) || cap == 0 {
            return None;
        }
        match tokio::time::timeout(LEDGER_TIMEOUT, self.chair_ledger(committee, session, brief))
            .await
        {
            Ok(Ok(ledger)) => Some(ledger.render(self.locale, cap)),
            Ok(Err(e)) => {
                tracing::warn!(%committee, "session start without the chair ledger: {e}");
                None
            }
            Err(_) => {
                tracing::warn!(%committee, "session start without the chair ledger: too slow");
                None
            }
        }
    }
}
