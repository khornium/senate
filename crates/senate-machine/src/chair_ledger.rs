//! The chair ledger: what a committee's chair has handed out and still owes,
//! folded on demand from what the log already holds.
//!
//! - **Workers**: the agent seats working for the committee besides the
//!   chair (hosted here, or sent a request by the chair), whether each is
//!   live, and the chair's open requests to it.
//! - **Branches**: each worker's latest checkpoint (branch, commit, pushed,
//!   as the agent reported them), checked read-only against the default
//!   branch of the chair's own repository: merged, unmerged, or unknown
//!   when the commit or the repository is not there to ask.
//! - **Owed**: threads that wait on the chair's acceptance, and open
//!   cross-committee threads where the other committee spoke last.
//!
//! Two marks call out what has been left: a thread waiting on acceptance
//! for [`STALE_HOURS`] or more shows how long, and an open request to a
//! worker that is no longer live and never answered it is orphaned.
//!
//! No event kind, no table and no model: [`fold`] is a pure function of its
//! inputs, and nothing is stored. The ledger states facts with their `seq`
//! and commit; it never says who may do what.
//!
//! The `[chair] ledger_chars` setting ([`crate::config::ChairConfig`])
//! decides whether a chair's session start carries it and whether a
//! worker's answer carries a one-line hint. At 1,200, its default, a chair's
//! session start carries up to that many characters of it; at 0, neither
//! runs and no git is asked.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Stdio};

use chrono::{DateTime, Utc};
use senate_core::brief::BriefCheckpoint;
use senate_core::{
    Address, CommitteeId, Locale, SenatorName, Seq, StatusState, ThreadSummary, WaitsOn,
};
use serde::{Deserialize, Serialize};

use crate::format::one_line;

/// Longest thread title a row shows, in characters.
const TITLE_CHARS: usize = 80;
/// Characters of a commit a row shows: unambiguous, and what `git` takes.
const SHA_CHARS: usize = 12;
/// Hours a thread waits on acceptance before its row says how long.
pub const STALE_HOURS: u64 = 24;

/// The ledger of one committee's chair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChairLedger {
    pub committee: CommitteeId,
    pub chair: SenatorName,
    /// The committee's head the threads were read at.
    pub head: Seq,
    /// The branch commits were checked against, when a repository was
    /// there to ask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub workers: Vec<WorkerRow>,
    #[serde(default)]
    pub branches: Vec<BranchRow>,
    /// Threads waiting on the chair's acceptance.
    #[serde(default)]
    pub acceptance: Vec<OwedRow>,
    /// Open cross-committee threads where the other committee spoke last.
    #[serde(default)]
    pub peers: Vec<OwedRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerRow {
    pub agent: SenatorName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    pub live: bool,
    /// The chair's requests to it that are not archived, oldest first.
    #[serde(default)]
    pub requests: Vec<RequestRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestRow {
    pub seq: Seq,
    pub state: StatusState,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub awaiting_acceptance: bool,
    /// Open (processing or active), not delivered and unanswered, while the
    /// worker is not live: nobody is left to answer it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub orphaned: bool,
}

/// A commit's place relative to the default branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Merged {
    Merged,
    Unmerged,
    /// No repository, no default branch, or the commit is not in it.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchRow {
    pub agent: SenatorName,
    /// The checkpoint that reported it.
    pub checkpoint: Seq,
    pub branch: String,
    /// As the checkpoint reported it.
    pub commit: String,
    pub pushed: bool,
    pub merged: Merged,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwedRow {
    pub seq: Seq,
    pub title: String,
    /// Who it is from (acceptance) or who spoke last (a peer thread).
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_committee: Option<CommitteeId>,
    /// Hours the thread has waited on acceptance in its current state,
    /// set from [`STALE_HOURS`] on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_hours: Option<u64>,
}

/// A seat known to this machine: hosted here, or present on the committee.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seat {
    pub agent: SenatorName,
    pub alias: Option<String>,
    pub live: bool,
}

/// What [`fold`] reads.
pub struct Inputs<'a> {
    pub committee: &'a CommitteeId,
    pub chair: &'a SenatorName,
    pub head: Seq,
    /// Seats besides people; the chair among them is left out.
    pub seats: &'a [Seat],
    /// Agents the committee's presence says are online: whether a worker
    /// known only from a request (hosted elsewhere) is live.
    pub online: &'a BTreeSet<SenatorName>,
    /// The committee's task threads not archived.
    pub threads: &'a [ThreadSummary],
    /// Threads with their activity ([`ThreadSummary::activity`]): where a
    /// cross-committee thread's last speaker is read.
    pub discussions: &'a [ThreadSummary],
    /// The latest checkpoint of each agent.
    pub checkpoints: &'a [BriefCheckpoint],
    /// Whether a senator is a person (never a worker).
    pub is_person: &'a dyn Fn(&SenatorName) -> bool,
    pub default_branch: Option<String>,
    /// The time a waiting thread's age is measured to.
    pub now: DateTime<Utc>,
}

/// The ledger, from `inputs`; `ancestry` says where a reported commit
/// stands (it is asked only of workers' checkpoints that name a commit).
pub fn fold(inputs: &Inputs<'_>, mut ancestry: impl FnMut(&str) -> Merged) -> ChairLedger {
    let chair = inputs.chair;
    let is_worker = |a: &SenatorName| a != chair && !(inputs.is_person)(a);
    let from_chair =
        |t: &ThreadSummary| t.on_behalf_of.as_ref().unwrap_or(&t.from) == &Address::senator(chair);

    // Each open request, and whether it still waits on its worker's answer.
    let mut requests: BTreeMap<SenatorName, Vec<(RequestRow, bool)>> = BTreeMap::new();
    for t in inputs.threads {
        if t.state == StatusState::Archived || !from_chair(t) {
            continue;
        }
        let unanswered = matches!(t.state, StatusState::Processing | StatusState::Active)
            && !t.awaiting_acceptance
            && (!t.answered || t.reopened);
        for agent in t.agents().filter(|a| is_worker(a)) {
            requests.entry(agent.clone()).or_default().push((
                RequestRow {
                    seq: t.root,
                    state: t.state,
                    awaiting_acceptance: t.awaiting_acceptance,
                    orphaned: false,
                },
                unanswered,
            ));
        }
    }
    let seats: BTreeMap<&SenatorName, &Seat> = inputs
        .seats
        .iter()
        .filter(|s| is_worker(&s.agent))
        .map(|s| (&s.agent, s))
        .collect();
    let known: BTreeSet<&SenatorName> = seats.keys().copied().chain(requests.keys()).collect();

    let mut workers = Vec::new();
    for agent in &known {
        let seat = seats.get(agent);
        let live = seat.map_or_else(|| inputs.online.contains(*agent), |s| s.live);
        let mut rows: Vec<RequestRow> = requests
            .get(*agent)
            .into_iter()
            .flatten()
            .map(|(row, unanswered)| RequestRow {
                orphaned: !live && *unanswered,
                ..row.clone()
            })
            .collect();
        rows.sort_by_key(|r| r.seq);
        if live || !rows.is_empty() {
            workers.push(WorkerRow {
                agent: (*agent).clone(),
                alias: seat.and_then(|s| s.alias.clone()),
                live,
                requests: rows,
            });
        }
    }

    let mut branches = Vec::new();
    for cp in inputs.checkpoints {
        if !known.contains(&cp.agent) {
            continue;
        }
        let (Some(branch), Some(commit)) = (&cp.branch, &cp.commit) else {
            continue;
        };
        if commit.trim().is_empty() {
            continue;
        }
        let merged = ancestry(commit);
        let live = seats
            .get(&cp.agent)
            .map_or_else(|| inputs.online.contains(&cp.agent), |s| s.live);
        // Merged and nobody working on it: done, nothing to show.
        if merged == Merged::Merged && !live {
            continue;
        }
        branches.push(BranchRow {
            agent: cp.agent.clone(),
            checkpoint: cp.seq,
            branch: branch.clone(),
            commit: commit.clone(),
            pushed: cp.pushed.unwrap_or(false),
            merged,
        });
    }
    branches.sort_by_key(|b| b.checkpoint);

    let mut acceptance: Vec<OwedRow> = inputs
        .threads
        .iter()
        .filter(|t| awaits_acceptance_of_chair(t, chair))
        .map(|t| OwedRow {
            seq: t.root,
            title: title(&t.title),
            // Who delivered it: the answer's author, else the assignee.
            from: t
                .answered_by
                .clone()
                .or_else(|| t.agents().next().map(Address::senator))
                .unwrap_or_else(|| t.from.clone())
                .in_text(),
            other_committee: None,
            stale_hours: waited_hours(t.since_ts, inputs.now).filter(|h| *h >= STALE_HOURS),
        })
        .collect();
    acceptance.sort_by_key(|r| r.seq);

    let mut peers: Vec<OwedRow> = inputs
        .discussions
        .iter()
        .filter(|t| t.state != StatusState::Archived)
        .filter_map(|t| {
            let activity = t.activity.as_ref()?;
            let other = activity.other_committee.clone()?;
            (!spoken_here(&activity.last_author)).then(|| OwedRow {
                seq: t.root,
                title: title(&t.title),
                from: one_line(&activity.last_author),
                other_committee: Some(other),
                stale_hours: None,
            })
        })
        .collect();
    peers.sort_by_key(|r| r.seq);
    peers.dedup_by_key(|r| r.seq);

    ChairLedger {
        committee: inputs.committee.clone(),
        chair: chair.clone(),
        head: inputs.head,
        default_branch: inputs.default_branch.clone(),
        workers,
        branches,
        acceptance,
        peers,
    }
}

/// The thread waits on `chair`'s acceptance: handed to it by name or to
/// the committee's chair.
fn awaits_acceptance_of_chair(t: &ThreadSummary, chair: &SenatorName) -> bool {
    matches!(
        t.waits(),
        Some(WaitsOn::Acceptance { owner })
            if owner == Address::senator(chair) || owner == Address::Chair
    )
}

/// Whether the last author of a thread is a seat of this committee (a
/// senator or its chair). The other committee's words arrive relayed by the
/// Speaker or the committee, or under their qualified name.
fn spoken_here(author: &str) -> bool {
    matches!(
        author.parse::<Address>(),
        Ok(Address::Senator(_) | Address::Chair)
    )
}

/// Whole hours from `since` to `now`; none for a time ahead of `now`.
fn waited_hours(since: DateTime<Utc>, now: DateTime<Utc>) -> Option<u64> {
    u64::try_from((now - since).num_hours()).ok()
}

/// `50` hours as `2d 2h`, `5` as `5h`.
fn duration(hours: u64, locale: Locale) -> String {
    let (days, hours) = (hours / 24, hours % 24);
    match (locale, days) {
        (Locale::Zh, 0) => format!("{hours} 小时"),
        (Locale::Zh, _) => format!("{days} 天 {hours} 小时"),
        (Locale::En, 0) => format!("{hours}h"),
        (Locale::En, _) => format!("{days}d {hours}h"),
    }
}

fn title(s: &str) -> String {
    let s = one_line(s);
    let s = s.trim();
    if s.chars().count() <= TITLE_CHARS {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(TITLE_CHARS - 1).collect();
    out.push('…');
    out
}

fn sha(commit: &str) -> String {
    one_line(commit).chars().take(SHA_CHARS).collect()
}

impl ChairLedger {
    /// Threads the chair owes something on, and branches not merged.
    pub fn outstanding(&self) -> (usize, usize, usize) {
        let unmerged = self
            .branches
            .iter()
            .filter(|b| b.merged == Merged::Unmerged)
            .count();
        (self.acceptance.len(), self.peers.len(), unmerged)
    }

    /// The one-line `↳` hint for an answer reaching the chair, or `None`
    /// with nothing owed and nothing unmerged.
    pub fn hint(&self, locale: Locale) -> Option<String> {
        let (acceptance, peers, unmerged) = self.outstanding();
        let mut parts = Vec::new();
        if acceptance > 0 {
            parts.push(locale.pick(
                format!("{acceptance} 个线程待验收"),
                format!(
                    "{acceptance} thread{} await{} acceptance",
                    plural(acceptance),
                    if acceptance == 1 { "s" } else { "" }
                ),
            ));
        }
        if peers > 0 {
            parts.push(locale.pick(
                format!("{peers} 个跨委员会线程等你回复"),
                format!(
                    "{peers} cross-committee thread{} await{} your reply",
                    plural(peers),
                    if peers == 1 { "s" } else { "" }
                ),
            ));
        }
        if unmerged > 0 {
            parts.push(locale.pick(
                format!("{unmerged} 个分支未合入"),
                format!(
                    "{unmerged} branch{} unmerged",
                    if unmerged == 1 { "" } else { "es" }
                ),
            ));
        }
        if parts.is_empty() {
            return None;
        }
        Some(match locale {
            Locale::Zh => format!(
                "↳ 主席台账：{} — 调用 mcp__senate__chair(action=\"ledger\")",
                parts.join("，")
            ),
            Locale::En => format!(
                "↳ Chair ledger: {} — call mcp__senate__chair(action=\"ledger\")",
                parts.join(", ")
            ),
        })
    }

    /// The ledger as text, at most about `max_chars` characters: rows that
    /// do not fit are counted in a closing line.
    pub fn render(&self, locale: Locale, max_chars: usize) -> String {
        let c = &self.committee;
        let head = self.head;
        let mut out = match locale {
            Locale::Zh => format!(
                "[senate] `{c}` 的主席台账（你是主席；截至 seq {head}）。由委员会日志和只读 git \
                 现算，只陈述事实，不代表任何授权。"
            ),
            Locale::En => format!(
                "[senate] Chair ledger of `{c}` (you chair it; through seq {head}). Recomputed \
                 from the log and read-only git: facts, not permissions."
            ),
        };
        let mut sections: Vec<(String, Vec<String>)> = Vec::new();
        if !self.workers.is_empty() {
            sections.push((
                locale.pick("工作者", "Workers").to_owned(),
                self.workers
                    .iter()
                    .map(|w| worker_line(w, locale))
                    .collect(),
            ));
        }
        if !self.branches.is_empty() {
            let against = self.default_branch.as_deref().unwrap_or("?");
            sections.push((
                match locale {
                    Locale::Zh => {
                        format!("分支（checkpoint 报告的提交；对照 `{against}` 检查）")
                    }
                    Locale::En => {
                        format!("Branches (commits as checkpoints reported them; checked against `{against}`)")
                    }
                },
                self.branches.iter().map(|b| branch_line(b, locale)).collect(),
            ));
        }
        if !self.acceptance.is_empty() || !self.peers.is_empty() {
            sections.push((
                locale.pick("你欠的", "Owed by you").to_owned(),
                self.acceptance
                    .iter()
                    .map(|r| acceptance_line(r, locale))
                    .chain(self.peers.iter().map(|r| peer_line(r, locale)))
                    .collect(),
            ));
        }
        if sections.is_empty() {
            out.push_str("\n\n");
            out.push_str(locale.pick("没有未完成的事项。", "Nothing outstanding."));
            return out;
        }
        let more = |n: usize| match locale {
            Locale::Zh => format!("… 另有 {n} 行 — 调用 mcp__senate__chair(action=\"ledger\")"),
            Locale::En => format!("… {n} more — call mcp__senate__chair(action=\"ledger\")"),
        };
        let total: usize = sections.iter().map(|(_, rows)| rows.len()).sum();
        let reserve = crate::format::char_len(&more(total)) + 1;
        let mut used = crate::format::char_len(&out);
        let mut shown = 0;
        'sections: for (heading, rows) in &sections {
            let heading = format!("\n\n{heading}");
            let first = rows.first().map_or(0, |r| crate::format::char_len(r) + 1);
            if used + crate::format::char_len(&heading) + first + reserve > max_chars {
                break;
            }
            out.push_str(&heading);
            used += crate::format::char_len(&heading);
            for row in rows {
                let len = crate::format::char_len(row) + 1;
                if used + len + reserve > max_chars {
                    break 'sections;
                }
                out.push('\n');
                out.push_str(row);
                used += len;
                shown += 1;
            }
        }
        if shown < total {
            out.push('\n');
            out.push_str(&more(total - shown));
        }
        out
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn worker_line(w: &WorkerRow, locale: Locale) -> String {
    let who = Address::senator(&w.agent).in_text();
    let alias = w
        .alias
        .as_deref()
        .map(|a| match locale {
            Locale::Zh => format!("（别名 {}）", one_line(a)),
            Locale::En => format!(" (alias {})", one_line(a)),
        })
        .unwrap_or_default();
    let live = match (w.live, locale) {
        (true, Locale::Zh) => "在线",
        (true, Locale::En) => "live",
        (false, Locale::Zh) => "已停止",
        (false, Locale::En) => "stopped",
    };
    let mut line = format!("- {who}{alias} · {live}");
    for r in &w.requests {
        let state = r.state.as_str();
        let accept = if r.awaiting_acceptance {
            locale.pick("，待验收", ", awaiting acceptance")
        } else {
            ""
        };
        let orphaned = if r.orphaned {
            locale.pick(
                "，孤儿：承办席位已离线且未回答",
                ", orphaned: worker offline, no answer",
            )
        } else {
            ""
        };
        line.push_str(&match locale {
            Locale::Zh => format!(" · 请求 seq {}（{state}{accept}{orphaned}）", r.seq),
            Locale::En => format!(" · request seq {} ({state}{accept}{orphaned})", r.seq),
        });
    }
    line
}

fn branch_line(b: &BranchRow, locale: Locale) -> String {
    let who = Address::senator(&b.agent).in_text();
    let branch = one_line(&b.branch);
    let commit = sha(&b.commit);
    let seq = b.checkpoint;
    let (pushed, merged) = match locale {
        Locale::Zh => (
            if b.pushed { "已推送" } else { "未推送" },
            match b.merged {
                Merged::Merged => "已合入",
                Merged::Unmerged => "未合入",
                Merged::Unknown => "未知",
            },
        ),
        Locale::En => (
            if b.pushed { "pushed" } else { "not pushed" },
            match b.merged {
                Merged::Merged => "merged",
                Merged::Unmerged => "unmerged",
                Merged::Unknown => "unknown",
            },
        ),
    };
    match locale {
        Locale::Zh => {
            format!("- {who} {branch}@{commit}（checkpoint seq {seq}，{pushed}）· {merged}")
        }
        Locale::En => {
            format!("- {who} {branch}@{commit} (checkpoint seq {seq}, {pushed}) · {merged}")
        }
    }
}

fn acceptance_line(r: &OwedRow, locale: Locale) -> String {
    let (seq, title, from) = (r.seq, &r.title, &r.from);
    let stale = r
        .stale_hours
        .map(|h| match locale {
            Locale::Zh => format!("，已滞留 {}", duration(h, locale)),
            Locale::En => format!(", stale {}", duration(h, locale)),
        })
        .unwrap_or_default();
    match locale {
        Locale::Zh => format!("- seq {seq} 待你验收（来自 {from}{stale}）：{title}"),
        Locale::En => format!("- seq {seq} awaits your acceptance (from {from}{stale}): {title}"),
    }
}

fn peer_line(r: &OwedRow, locale: Locale) -> String {
    let (seq, title, from) = (r.seq, &r.title, &r.from);
    let other = r
        .other_committee
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    match locale {
        Locale::Zh => {
            format!("- seq {seq} 与 `{other}` 的跨委员会线程，对方最后发言（{from}）：{title}")
        }
        Locale::En => {
            format!("- seq {seq} cross-committee with `{other}`, they spoke last ({from}): {title}")
        }
    }
}

/// Read-only git checks in one repository: the default branch, and
/// whether a commit is in it.
pub struct Repo<'a> {
    dir: &'a Path,
    default_branch: Option<String>,
}

impl<'a> Repo<'a> {
    /// `dir`'s default branch: `main` or `master`, local first, then
    /// `origin`'s. `None` when `dir` is no repository or has neither.
    pub fn open(dir: &'a Path) -> Self {
        let default_branch = [
            "refs/heads/main",
            "refs/heads/master",
            "refs/remotes/origin/main",
            "refs/remotes/origin/master",
        ]
        .into_iter()
        .find(|r| {
            git(
                dir,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{r}^{{commit}}"),
                ],
            ) == Some(0)
        })
        .map(|r| {
            r.trim_start_matches("refs/heads/")
                .trim_start_matches("refs/remotes/")
                .to_owned()
        });
        Self {
            dir,
            default_branch,
        }
    }

    pub fn default_branch(&self) -> Option<&str> {
        self.default_branch.as_deref()
    }

    /// Whether `commit` is an ancestor of the default branch. Only a hex
    /// object name is asked about; anything else is [`Merged::Unknown`].
    pub fn merged(&self, commit: &str) -> Merged {
        let Some(base) = &self.default_branch else {
            return Merged::Unknown;
        };
        let commit = commit.trim();
        if !(4..=64).contains(&commit.len()) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Merged::Unknown;
        }
        // `merge-base --is-ancestor`: 0 yes, 1 no, anything else (an
        // object not in this repository) unknown.
        match git(
            self.dir,
            &[
                "merge-base",
                "--is-ancestor",
                commit,
                &format!("{base}^{{commit}}"),
            ],
        ) {
            Some(0) => Merged::Merged,
            Some(1) => Merged::Unmerged,
            _ => Merged::Unknown,
        }
    }
}

/// `git -C dir args…`'s exit code, reading nothing and taking no lock.
fn git(dir: &Path, args: &[&str]) -> Option<i32> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?
        .code()
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use senate_core::Kind;
    use senate_core::task::ThreadActivity;

    use super::*;

    fn name(s: &str) -> SenatorName {
        s.parse().unwrap()
    }

    fn committee() -> CommitteeId {
        CommitteeId::new("senate").unwrap()
    }

    fn thread(root: u64, from: &str, to: &str, state: StatusState) -> ThreadSummary {
        let from: Address = from.parse().unwrap();
        let to: Address = to.parse().unwrap();
        let agents: Vec<SenatorName> = to.as_senator().cloned().into_iter().collect();
        serde_json::from_value::<ThreadSummary>(serde_json::json!({
            "root": root,
            "kind": "request",
            "from": from,
            "to": [to],
            "agents": agents,
            "title": format!("task {root}"),
            "state": state,
            "since": root,
            "since_ts": Utc::now(),
            "updated": root,
            "answered": false,
        }))
        .unwrap()
    }

    fn checkpoint(seq: u64, agent: &str, branch: &str, commit: &str) -> BriefCheckpoint {
        BriefCheckpoint {
            seq: Seq(seq),
            ts: Utc::now(),
            agent: name(agent),
            body: String::new(),
            refs: None,
            branch: Some(branch.into()),
            commit: Some(commit.into()),
            pushed: Some(false),
            trigger: None,
        }
    }

    fn no_people(_: &SenatorName) -> bool {
        false
    }

    fn sample() -> ChairLedger {
        let c = committee();
        let chair = name("main");
        let seats = vec![
            Seat {
                agent: name("main"),
                alias: None,
                live: true,
            },
            Seat {
                agent: name("worker-a"),
                alias: Some("ledger".into()),
                live: true,
            },
            // Stopped, nothing asked of it: not shown.
            Seat {
                agent: name("idle"),
                alias: None,
                live: false,
            },
            Seat {
                agent: name("done"),
                alias: None,
                live: false,
            },
        ];
        let mut delivered = thread(
            12,
            "senator::worker-b",
            "senator::main",
            StatusState::Active,
        );
        delivered.awaiting_acceptance = true;
        delivered.answered = true;
        delivered.answered_by = Some(Address::senator(&name("worker-b")));
        delivered.next_owner = Some(Address::Chair);
        let threads = vec![
            thread(
                10,
                "senator::main",
                "senator::worker-a",
                StatusState::Processing,
            ),
            thread(
                11,
                "senator::main",
                "senator::worker-b",
                StatusState::Active,
            ),
            thread(
                9,
                "senator::main",
                "senator::worker-a",
                StatusState::Archived,
            ),
            delivered,
        ];
        let mut peer = thread(20, "speaker", "senator::main", StatusState::Active);
        peer.kind = Kind::Question;
        peer.activity = Some(ThreadActivity {
            last_at: Utc::now(),
            last_author: "speaker".into(),
            opener: None,
            addressee: None,
            message_count: 2,
            other_committee: Some(CommitteeId::new("ios").unwrap()),
        });
        let mut replied = peer.clone();
        replied.root = Seq(21);
        replied.activity.as_mut().unwrap().last_author = "senator::main".into();
        let discussions = vec![peer, replied];
        let checkpoints = vec![
            checkpoint(30, "worker-a", "feat/a", "aaaa1111"),
            checkpoint(31, "worker-b", "feat/b", "bbbb2222"),
            checkpoint(32, "done", "feat/done", "dddd3333"),
            checkpoint(33, "main", "main", "eeee4444"),
        ];
        let inputs = Inputs {
            committee: &c,
            chair: &chair,
            head: Seq(40),
            seats: &seats,
            online: &BTreeSet::new(),
            threads: &threads,
            discussions: &discussions,
            checkpoints: &checkpoints,
            is_person: &no_people,
            default_branch: Some("main".into()),
            now: Utc::now(),
        };
        fold(&inputs, |commit| match commit {
            "aaaa1111" => Merged::Unmerged,
            "bbbb2222" => Merged::Unknown,
            _ => Merged::Merged,
        })
    }

    #[test]
    fn the_fold_lists_workers_branches_and_what_is_owed() {
        let ledger = sample();
        let workers: Vec<_> = ledger.workers.iter().map(|w| w.agent.to_string()).collect();
        // The chair, a stopped seat with nothing asked of it and a done one
        // are left out; worker-b is known from the request alone.
        assert_eq!(workers, ["worker-a", "worker-b"]);
        assert!(ledger.workers[0].live);
        assert_eq!(ledger.workers[0].alias.as_deref(), Some("ledger"));
        // The archived request is not shown.
        assert_eq!(ledger.workers[0].requests.len(), 1);
        assert_eq!(ledger.workers[0].requests[0].seq, Seq(10));
        assert!(!ledger.workers[1].live);

        let branches: Vec<_> = ledger
            .branches
            .iter()
            .map(|b| (b.commit.as_str(), b.merged))
            .collect();
        // Merged and stopped: gone. The chair's own: not a worker's.
        assert_eq!(
            branches,
            [
                ("aaaa1111", Merged::Unmerged),
                ("bbbb2222", Merged::Unknown)
            ]
        );

        assert_eq!(ledger.acceptance.len(), 1);
        assert_eq!(ledger.acceptance[0].seq, Seq(12));
        assert_eq!(ledger.peers.len(), 1);
        assert_eq!(ledger.peers[0].seq, Seq(20));
        assert_eq!(ledger.outstanding(), (1, 1, 1));
    }

    #[test]
    fn a_merged_branch_of_a_live_worker_still_shows() {
        let c = committee();
        let chair = name("main");
        let seats = vec![Seat {
            agent: name("worker-a"),
            alias: None,
            live: true,
        }];
        let checkpoints = vec![checkpoint(5, "worker-a", "feat/a", "abcdef12")];
        let ledger = fold(
            &Inputs {
                committee: &c,
                chair: &chair,
                head: Seq(5),
                seats: &seats,
                online: &BTreeSet::new(),
                threads: &[],
                discussions: &[],
                checkpoints: &checkpoints,
                is_person: &no_people,
                default_branch: None,
                now: Utc::now(),
            },
            |_| Merged::Merged,
        );
        assert_eq!(ledger.branches.len(), 1);
        assert_eq!(ledger.outstanding(), (0, 0, 0));
        assert_eq!(ledger.hint(Locale::En), None);
    }

    #[test]
    fn people_are_never_workers() {
        let c = committee();
        let chair = name("main");
        let threads = vec![thread(
            1,
            "senator::main",
            "senator::alice",
            StatusState::Active,
        )];
        let is_person = |a: &SenatorName| a.as_str() == "alice";
        let ledger = fold(
            &Inputs {
                committee: &c,
                chair: &chair,
                head: Seq(1),
                seats: &[],
                online: &BTreeSet::new(),
                threads: &threads,
                discussions: &[],
                checkpoints: &[],
                is_person: &is_person,
                default_branch: None,
                now: Utc::now(),
            },
            |_| Merged::Unknown,
        );
        assert!(ledger.workers.is_empty());
    }

    #[test]
    fn the_hint_and_the_text_in_both_languages() {
        let ledger = sample();
        assert_eq!(
            ledger.hint(Locale::En).unwrap(),
            "↳ Chair ledger: 1 thread awaits acceptance, 1 cross-committee thread awaits your \
             reply, 1 branch unmerged — call mcp__senate__chair(action=\"ledger\")"
        );
        assert_eq!(
            ledger.hint(Locale::Zh).unwrap(),
            "↳ 主席台账：1 个线程待验收，1 个跨委员会线程等你回复，1 个分支未合入 — 调用 \
             mcp__senate__chair(action=\"ledger\")"
        );
        let en = ledger.render(Locale::En, usize::MAX);
        assert!(
            en.contains(
                "- [senator::worker-a] (alias ledger) · live · request seq 10 (processing)"
            )
        );
        assert!(en.contains(
            "- [senator::worker-a] feat/a@aaaa1111 (checkpoint seq 30, not pushed) · unmerged"
        ));
        assert!(en.contains("- seq 12 awaits your acceptance (from [senator::worker-b]): task 12"));
        assert!(en.contains("- seq 20 cross-committee with `ios`, they spoke last (speaker)"));
        assert!(en.contains("checked against `main`"));
        assert!(!en.contains("more —"));
        let zh = ledger.render(Locale::Zh, usize::MAX);
        assert!(zh.contains("主席台账"));
        assert!(zh.contains("待你验收"));
    }

    /// A delivery left a day or more is marked with how long; a request
    /// whose worker is gone and never answered is orphaned. A live worker,
    /// an answered request or a fresh delivery carries neither mark.
    #[test]
    fn stale_acceptance_and_orphaned_requests_are_marked() {
        let c = committee();
        let chair = name("main");
        let now = Utc::now();
        let seats = vec![
            Seat {
                agent: name("live"),
                alias: None,
                live: true,
            },
            Seat {
                agent: name("gone"),
                alias: None,
                live: false,
            },
        ];
        let delivered = |root: u64, hours: i64| {
            let mut t = thread(root, "senator::main", "senator::gone", StatusState::Active);
            t.awaiting_acceptance = true;
            t.answered = true;
            t.answered_by = Some(Address::senator(&name("gone")));
            t.since_ts = now - chrono::Duration::hours(hours);
            t
        };
        let mut answered = thread(4, "senator::main", "senator::gone", StatusState::Active);
        answered.answered = true;
        let mut reopened = answered.clone();
        reopened.root = Seq(5);
        reopened.reopened = true;
        let threads = vec![
            thread(1, "senator::main", "senator::gone", StatusState::Processing),
            thread(2, "senator::main", "senator::live", StatusState::Processing),
            thread(3, "senator::main", "senator::gone", StatusState::Suspended),
            answered,
            reopened,
            delivered(6, 50),
            delivered(7, 23),
            delivered(8, 24),
        ];
        let ledger = fold(
            &Inputs {
                committee: &c,
                chair: &chair,
                head: Seq(8),
                seats: &seats,
                online: &BTreeSet::new(),
                threads: &threads,
                discussions: &[],
                checkpoints: &[],
                is_person: &no_people,
                default_branch: None,
                now,
            },
            |_| Merged::Unknown,
        );
        let orphaned = |agent: &str| -> Vec<u64> {
            ledger
                .workers
                .iter()
                .find(|w| w.agent.as_str() == agent)
                .unwrap()
                .requests
                .iter()
                .filter(|r| r.orphaned)
                .map(|r| r.seq.0)
                .collect()
        };
        assert_eq!(orphaned("gone"), [1, 5]);
        assert!(orphaned("live").is_empty());
        let stale: Vec<_> = ledger
            .acceptance
            .iter()
            .map(|r| (r.seq.0, r.stale_hours))
            .collect();
        assert_eq!(stale, [(6, Some(50)), (7, None), (8, Some(24))]);
        // The counts the hint reads are unchanged.
        assert_eq!(ledger.outstanding(), (3, 0, 0));

        let en = ledger.render(Locale::En, usize::MAX);
        assert!(
            en.contains(
                "request seq 1 (processing, orphaned: worker offline, no answer) · request seq 3 \
             (suspended) · request seq 4 (active) · request seq 5 (active, orphaned: worker \
             offline, no answer)"
            ),
            "{en}"
        );
        assert!(
            en.contains("- [senator::live] · live · request seq 2 (processing)\n"),
            "{en}"
        );
        assert!(
            en.contains(
                "- seq 6 awaits your acceptance (from [senator::gone], stale 2d 2h): task 6"
            ),
            "{en}"
        );
        assert!(
            en.contains("- seq 7 awaits your acceptance (from [senator::gone]): task 7"),
            "{en}"
        );
        assert!(
            en.contains("(from [senator::gone], stale 1d 0h): task 8"),
            "{en}"
        );
        let zh = ledger.render(Locale::Zh, usize::MAX);
        assert!(
            zh.contains("（processing，孤儿：承办席位已离线且未回答）"),
            "{zh}"
        );
        assert!(
            zh.contains("- seq 6 待你验收（来自 [senator::gone]，已滞留 2 天 2 小时）：task 6"),
            "{zh}"
        );

        // The new fields are left out of the wire when unset, and an older
        // ledger without them still reads.
        let wire = serde_json::to_value(&ledger).unwrap();
        assert!(wire["acceptance"][1].get("stale_hours").is_none());
        assert_eq!(wire["acceptance"][0]["stale_hours"], 50);
        let old = serde_json::json!({"seq": 1, "title": "t", "from": "x"});
        assert_eq!(
            serde_json::from_value::<OwedRow>(old).unwrap().stale_hours,
            None
        );
        let old = serde_json::json!({"seq": 1, "state": "active"});
        assert!(!serde_json::from_value::<RequestRow>(old).unwrap().orphaned);
    }

    #[test]
    fn the_text_keeps_to_its_bound() {
        let ledger = sample();
        let full = ledger.render(Locale::En, usize::MAX);
        let cap = crate::format::char_len(&full) - 40;
        let cut = ledger.render(Locale::En, cap);
        assert!(crate::format::char_len(&cut) <= cap, "{cut}");
        assert!(cut.contains("more — call mcp__senate__chair(action=\"ledger\")"));
    }

    #[test]
    fn git_says_merged_unmerged_or_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        let head = || {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        // No repository: unknown.
        assert_eq!(Repo::open(dir.path()).merged("abcd1234"), Merged::Unknown);
        run(&["init", "-q", "-b", "main"]);
        run(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let merged = head();
        run(&["checkout", "-q", "-b", "feat"]);
        run(&["commit", "-q", "--allow-empty", "-m", "two"]);
        let unmerged = head();
        let repo = Repo::open(dir.path());
        assert_eq!(repo.default_branch(), Some("main"));
        assert_eq!(repo.merged(&merged), Merged::Merged);
        assert_eq!(repo.merged(&unmerged[..12]), Merged::Unmerged);
        assert_eq!(repo.merged("0123456789abcdef"), Merged::Unknown);
        assert_eq!(repo.merged("--all"), Merged::Unknown);
    }
}
