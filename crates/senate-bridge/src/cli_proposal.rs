//! `senate proposal`: a committee's proposals (议案) from the person's own
//! terminal. Listing and reading need committee access; opening and
//! revising one is the person's write; approving or rejecting binds the
//! exact revision the person read (`expected_revision`), and approving asks
//! the person to confirm in person (Touch ID or the signed app) as the
//! daemon requires. Agents propose through MCP (`propose`, `agenda`,
//! `order`), never through this command.

use std::io::{Read as _, Write as _};
use std::path::PathBuf;

use clap::{Args, Subcommand};
use clap_complete::engine::ArgValueCandidates;
use senate_core::api::{
    ProposalAction, ProposalDetail, ProposalStateFilter, ProposalsPage, ResolveProposalResponse,
};
use senate_core::proposal::PROPOSAL_V1;
use senate_core::{
    CommitteeId, EventId, Locale, ProposalEffect, ProposalPayload, ProposalState, Seq,
};

use super::{
    Classified, Output, Status, cli_help, cli_locale, committee_here, completion, daemon_call,
    on_a_terminal, print_json, runtime, settings_here,
};
use crate::host::view::governance;
use crate::ipc::{Posted, Request, SessionSelector};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum StateArg {
    Open,
    Approved,
    Rejected,
    All,
}

impl From<StateArg> for ProposalStateFilter {
    fn from(state: StateArg) -> Self {
        match state {
            StateArg::Open => Self::Open,
            StateArg::Approved => Self::Approved,
            StateArg::Rejected => Self::Rejected,
            StateArg::All => Self::All,
        }
    }
}

/// The long-form Markdown of a proposal: inline, or read from a file
/// (`-`: stdin).
#[derive(Args, Debug, Default)]
pub(super) struct BodyArgs {
    #[arg(long, conflicts_with = "body_file", allow_hyphen_values = true, help = cli_help::locale().pick("Markdown 正文（说明、证据）。", "The Markdown body (explanation, evidence)."))]
    pub body: Option<String>,
    #[arg(long, value_name = "PATH", help = cli_help::locale().pick("从文件读取 Markdown 正文（`-`：标准输入）。", "Read the Markdown body from a file (`-`: stdin)."))]
    pub body_file: Option<PathBuf>,
}

impl BodyArgs {
    /// The body given, if any.
    pub(super) fn read(self) -> anyhow::Result<Option<String>> {
        match (self.body, self.body_file) {
            (Some(body), _) => Ok(Some(body)),
            (None, Some(path)) if path.as_os_str() == "-" => {
                let mut s = String::new();
                std::io::stdin().read_to_string(&mut s)?;
                Ok(Some(s))
            }
            (None, Some(path)) => {
                Ok(Some(std::fs::read_to_string(&path).map_err(|e| {
                    anyhow::anyhow!("reading {}: {e}", path.display())
                })?))
            }
            (None, None) => Ok(None),
        }
    }
}

#[derive(Subcommand)]
pub(super) enum ProposalCmd {
    #[command(about = cli_help::locale().pick("列出委员会的议案（默认只列待表决的）。", "List a committee's proposals (open ones unless --state says)."))]
    List {
        #[arg(long, value_enum, default_value = "open", help = cli_help::locale().pick("按状态筛选：open、approved、rejected、all。", "Filter by state: open, approved, rejected or all."))]
        state: StateArg,
        #[arg(long, conflicts_with = "state", help = cli_help::locale().pick("所有状态（同 --state all）。", "Every state (as --state all)."))]
        all: bool,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("完整阅读一项议案：决议、效力条款与正文。", "Read one proposal whole: resolution, effect terms and body."))]
    Show {
        #[arg(help = cli_help::locale().pick("议案的根 seq。", "The proposal's root seq."))]
        seq: u64,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("以你的名义提出一项决定议案。", "Open a decision proposal in your own name."))]
    #[command(after_help = "Examples:
  senate proposal create --title 'Freeze the schema' \\
      --resolution 'The v2 schema is frozen until M3.' --body-file why.md
  senate agenda propose q1 --title 'Ship M2' --resolution 'Set the agenda'
  senate order propose nightly --title 'Nightly audit' --prompt '...' \\
      --advisory --cron '0 3 * * *'")]
    Create {
        #[command(flatten)]
        draft: Draft,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("修订待表决的议案：未给出的字段保持原样。", "Revise an open proposal; fields not given are kept."))]
    Revise {
        #[arg(help = cli_help::locale().pick("议案的根 seq。", "The proposal's root seq."))]
        seq: u64,
        #[arg(long, help = cli_help::locale().pick("新的标题（一行）。", "The new title (one line)."))]
        title: Option<String>,
        #[arg(long, allow_hyphen_values = true, help = cli_help::locale().pick("新的决议文本。", "The new resolution."))]
        resolution: Option<String>,
        #[command(flatten)]
        body: BodyArgs,
        #[arg(long = "matter", value_name = "KEY", help = cli_help::locale().pick("替换它回应的事项（可重复）。", "Replace the matters it answers (repeatable)."))]
        matters: Vec<String>,
        #[arg(long, help = cli_help::locale().pick("它取代的决定的 seq。", "The seq of the decision it replaces."))]
        supersedes: Option<u64>,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("批准你读过的那一版修订（需本人确认）。", "Approve the revision you read (you confirm in person)."))]
    #[command(after_help = "Examples:
  senate proposal show 120                 Read it first
  senate proposal approve 120              Shows it, asks [y/N], then Touch ID
  senate proposal approve 120 --revision 01J... --yes")]
    Approve {
        #[arg(help = cli_help::locale().pick("议案的根 seq。", "The proposal's root seq."))]
        seq: u64,
        #[arg(long, help = cli_help::locale().pick("你读过的修订 id；与当前修订不符则拒绝。", "The revision id you read; refused if it is not current."))]
        revision: Option<EventId>,
        #[arg(long, help = cli_help::locale().pick("不在终端上询问。", "Do not ask on the terminal."))]
        yes: bool,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("否决当前修订，可附理由。", "Reject the current revision, with a reason if you like."))]
    Reject {
        #[arg(help = cli_help::locale().pick("议案的根 seq。", "The proposal's root seq."))]
        seq: u64,
        #[arg(long, allow_hyphen_values = true, help = cli_help::locale().pick("否决理由（常设令的下次运行会读到）。", "Why (a standing order's next runs read it)."))]
        reason: Option<String>,
        #[arg(long, help = cli_help::locale().pick("你读过的修订 id；与当前修订不符则拒绝。", "The revision id you read; refused if it is not current."))]
        revision: Option<EventId>,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
}

/// What every new proposal says: title, resolution, body, and what it
/// relates to.
#[derive(Args, Debug)]
pub(super) struct Draft {
    #[arg(long, help = cli_help::locale().pick("标题（一行，最多 200 字符）。", "The title (one line, at most 200 characters)."))]
    pub title: String,
    #[arg(long, allow_hyphen_values = true, help = cli_help::locale().pick("批准后记录的决议（最多 1000 字符）。", "What a decision records if approved (at most 1000 characters)."))]
    pub resolution: String,
    #[command(flatten)]
    pub body: BodyArgs,
    #[arg(long, help = cli_help::locale().pick("它取代的决定的 seq。", "The seq of the decision it replaces."))]
    pub supersedes: Option<u64>,
    #[arg(long = "matter", value_name = "KEY", help = cli_help::locale().pick("它回应的事项（可重复）。", "A matter it answers (repeatable)."))]
    pub matters: Vec<String>,
}

impl Draft {
    /// The v1 payload with `effect`, and its body (the resolution when
    /// none is given), checked as the daemon will check it.
    pub(super) fn payload(
        self,
        effect: ProposalEffect,
    ) -> anyhow::Result<(ProposalPayload, String)> {
        let payload = ProposalPayload {
            v: PROPOSAL_V1,
            title: self.title.trim().to_owned(),
            resolution: self.resolution.trim().to_owned(),
            effect,
            origin_order: None,
            origin_order_rev: None,
            matters: self.matters,
            supersedes: self.supersedes.map(Seq),
        };
        let body = self.body.read()?.unwrap_or_default();
        check(&payload, &body)?;
        Ok((payload, body))
    }
}

/// The checks the daemon makes, made here so a mistake is a usage error.
pub(super) fn check(payload: &ProposalPayload, body: &str) -> anyhow::Result<()> {
    let body = if body.trim().is_empty() {
        payload.resolution.as_str()
    } else {
        body
    };
    payload
        .validate(body)
        .map_err(|e| Classified::error(Status::Usage, e))
}

/// The current snapshot of `detail` as a payload, for a revision that
/// changes only some of it.
pub(super) fn current_payload(detail: &ProposalDetail) -> ProposalPayload {
    ProposalPayload {
        v: PROPOSAL_V1,
        title: detail.title.clone(),
        resolution: detail.resolution.clone(),
        effect: detail.effect.clone(),
        origin_order: detail.origin_order.clone(),
        origin_order_rev: detail.origin_order_rev,
        matters: detail.matters.clone(),
        supersedes: detail.supersedes,
    }
}

/// Open (or with `thread`, revise) a proposal as the person and say so.
pub(super) fn submit(
    committee: Option<CommitteeId>,
    thread: Option<Seq>,
    payload: ProposalPayload,
    body: String,
    json: bool,
    output: Output,
) -> anyhow::Result<()> {
    let (paths, _) = settings_here();
    let l = cli_locale();
    let rt = runtime(false)?;
    let committee = rt.block_on(committee_here(committee))?;
    let kind = governance::effect_label(payload.effect.kind(), l);
    let posted: Posted = rt.block_on(daemon_call(
        &paths,
        &Request::ProposalSubmit {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
            thread,
            payload,
            body,
            id: Some(EventId::new()),
        },
    ))?;
    if json {
        return print_json(&posted);
    }
    output.print(&match thread {
        None => l.pick(
            format!(
                "已在 {committee} 上提出{kind}议案 #{}。运行 `senate proposal show {}` 查看。",
                posted.seq, posted.seq
            ),
            format!(
                "Opened {kind} proposal #{} on {committee}. Read it with `senate proposal show {}`.",
                posted.seq, posted.seq
            ),
        ),
        Some(root) => l.pick(
            format!("已修订 {committee} 上的议案 #{root}（seq {}）。", posted.seq),
            format!("Revised proposal #{root} on {committee} (seq {}).", posted.seq),
        ),
    });
    Ok(())
}

/// The list in words.
pub(super) fn render_list(page: &ProposalsPage, state: ProposalStateFilter, l: Locale) -> String {
    let (which, heading) = match state {
        ProposalStateFilter::Open => (l.pick("待表决的", "open "), "Open proposals"),
        ProposalStateFilter::Approved => (l.pick("已批准的", "approved "), "Approved proposals"),
        ProposalStateFilter::Rejected => (l.pick("已否决的", "rejected "), "Rejected proposals"),
        ProposalStateFilter::All => ("", "Proposals"),
    };
    if page.proposals.is_empty() {
        return l.pick(
            format!("{} 上没有{which}议案。", page.committee),
            format!("No {which}proposals on {}.", page.committee),
        );
    }
    let mut out = l.pick(
        format!(
            "{} 上{which}议案（{} 项）：\n",
            page.committee,
            page.proposals.len()
        ),
        format!(
            "{heading} on {} ({}):\n",
            page.committee,
            page.proposals.len()
        ),
    );
    for p in &page.proposals {
        out.push_str("  ");
        out.push_str(&governance::proposal_row(p, l));
        out.push('\n');
    }
    if state == ProposalStateFilter::Open {
        out.push_str(l.pick(
            "\n用 `senate proposal show <seq>` 阅读，`senate proposal approve <seq>` 批准。",
            "\nRead one with `senate proposal show <seq>`; approve with `senate proposal approve <seq>`.",
        ));
    }
    out
}

/// What approving or rejecting sends: the revision the person read, and
/// refused here already when the one they named is not current.
pub(super) fn resolve_request(
    detail: &ProposalDetail,
    committee: CommitteeId,
    named: Option<&EventId>,
    action: ProposalAction,
    l: Locale,
) -> anyhow::Result<Request> {
    if detail.legacy {
        return Err(Classified::error(
            Status::Usage,
            l.pick(
                "这是旧式议案，没有修订快照；请由议长处理。",
                "This is a legacy proposal with no revision snapshot; the Speaker confirms it.",
            ),
        ));
    }
    if detail.state != ProposalState::Open {
        return Err(Classified::error(
            Status::Usage,
            l.pick(
                format!(
                    "议案 #{} 已{}。",
                    detail.root_seq,
                    governance::state_label(detail.state, l)
                ),
                format!(
                    "Proposal #{} is already {}.",
                    detail.root_seq,
                    governance::state_label(detail.state, l)
                ),
            ),
        ));
    }
    if let Some(named) = named
        && *named != detail.revision
    {
        return Err(Classified::error(
            Status::Refused,
            l.pick(
                format!(
                    "你读过的修订 {named} 已不是当前修订（当前：{}，第 {} 版）。请重新阅读：senate proposal show {}",
                    detail.revision, detail.revision_count, detail.root_seq
                ),
                format!(
                    "The revision you read ({named}) is no longer current (now {}, revision #{}). Read it again: senate proposal show {}",
                    detail.revision, detail.revision_count, detail.root_seq
                ),
            ),
        ));
    }
    Ok(Request::ProposalResolve {
        committee,
        root_seq: detail.root_seq,
        action,
        expected_revision: detail.revision.clone(),
    })
}

/// A stale revision, as the server says it (409) or the daemon does.
pub(super) fn is_stale(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("answered 409") || text.contains(crate::ipc::codes::CONFIRMATION_STALE)
}

fn get(committee: &CommitteeId, seq: u64) -> anyhow::Result<ProposalDetail> {
    let (paths, _) = settings_here();
    runtime(false)?.block_on(daemon_call(
        &paths,
        &Request::ProposalGet {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
            root_seq: Seq(seq),
        },
    ))
}

fn resolve(
    seq: u64,
    committee: Option<CommitteeId>,
    revision: Option<EventId>,
    action: ProposalAction,
    yes: bool,
    json: bool,
    output: Output,
) -> anyhow::Result<()> {
    let (paths, _) = settings_here();
    let l = cli_locale();
    let rt = runtime(false)?;
    let committee = rt.block_on(committee_here(committee))?;
    let detail = get(&committee, seq)?;
    let approving = action == ProposalAction::Approve;
    let request = resolve_request(&detail, committee.clone(), revision.as_ref(), action, l)?;
    // The person sees what they decide: the whole proposal, its standing
    // order's prompt included.
    if !json {
        output.print(&governance::proposal_markdown(&detail, l, true));
        println!();
    }
    if approving && !yes {
        anyhow::ensure!(
            on_a_terminal(),
            "{}",
            l.pick(
                "没有终端可以确认；读过后加上 --revision <id> --yes 批准。",
                "There is no terminal to confirm on; having read it, add --revision <id> --yes to approve."
            )
        );
        print!(
            "{}",
            l.pick(
                format!(
                    "批准议案 #{}（修订 {}）？[y/N] ",
                    detail.root_seq,
                    governance::short_revision(&detail.revision)
                ),
                format!(
                    "Approve proposal #{} (rev {})? [y/N] ",
                    detail.root_seq,
                    governance::short_revision(&detail.revision)
                )
            )
        );
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("{}", l.pick("没有批准。", "Not approved."));
            return Ok(());
        }
    }
    let reply: ResolveProposalResponse = match rt.block_on(daemon_call(&paths, &request)) {
        Ok(reply) => reply,
        Err(error) if is_stale(&error) => {
            return Err(Classified::error(
                Status::Refused,
                l.pick(
                    format!(
                        "议案 #{seq} 在你阅读后被修订了，没有表决。请重新阅读：senate proposal show {seq}"
                    ),
                    format!(
                        "Proposal #{seq} was revised after you read it; nothing was decided. Read it again: senate proposal show {seq}"
                    ),
                ),
            ));
        }
        Err(error) => return Err(error),
    };
    if json {
        return print_json(&reply);
    }
    let p = &reply.proposal;
    output.print(&l.pick(
        format!(
            "议案 #{} {}（seq {}）。",
            p.root_seq,
            governance::state_label(p.state, l),
            reply.event_seq
        ),
        format!(
            "Proposal #{} {} (seq {}).",
            p.root_seq,
            governance::state_label(p.state, l),
            reply.event_seq
        ),
    ));
    Ok(())
}

pub(super) fn run(command: ProposalCmd, output: Output) -> anyhow::Result<()> {
    let l = cli_locale();
    match command {
        ProposalCmd::List {
            state,
            all,
            committee,
            json,
        } => {
            let (paths, _) = settings_here();
            let rt = runtime(false)?;
            let committee = rt.block_on(committee_here(committee))?;
            let state: ProposalStateFilter = if all { StateArg::All } else { state }.into();
            let page: ProposalsPage = rt.block_on(daemon_call(
                &paths,
                &Request::Proposals {
                    session: SessionSelector::default(),
                    committee: Some(committee),
                    state,
                },
            ))?;
            if json {
                return print_json(&page);
            }
            output.print(&render_list(&page, state, l));
            Ok(())
        }
        ProposalCmd::Show {
            seq,
            committee,
            json,
        } => {
            let committee = runtime(false)?.block_on(committee_here(committee))?;
            let detail = get(&committee, seq)?;
            if json {
                return print_json(&detail);
            }
            output.print(&governance::proposal_markdown(&detail, l, true));
            Ok(())
        }
        ProposalCmd::Create {
            draft,
            committee,
            json,
        } => {
            let (payload, body) = draft.payload(ProposalEffect::Decision)?;
            submit(committee, None, payload, body, json, output)
        }
        ProposalCmd::Revise {
            seq,
            title,
            resolution,
            body,
            matters,
            supersedes,
            committee,
            json,
        } => {
            let committee = runtime(false)?.block_on(committee_here(committee))?;
            let detail = get(&committee, seq)?;
            let mut payload = current_payload(&detail);
            if let Some(title) = title {
                payload.title = title.trim().to_owned();
            }
            if let Some(resolution) = resolution {
                payload.resolution = resolution.trim().to_owned();
            }
            if !matters.is_empty() {
                payload.matters = matters;
            }
            if let Some(seq) = supersedes {
                payload.supersedes = Some(Seq(seq));
            }
            let body = body.read()?.unwrap_or_else(|| detail.body.clone());
            check(&payload, &body)?;
            submit(Some(committee), Some(Seq(seq)), payload, body, json, output)
        }
        ProposalCmd::Approve {
            seq,
            revision,
            yes,
            committee,
            json,
        } => resolve(
            seq,
            committee,
            revision,
            ProposalAction::Approve,
            yes,
            json,
            output,
        ),
        ProposalCmd::Reject {
            seq,
            reason,
            revision,
            committee,
            json,
        } => resolve(
            seq,
            committee,
            revision,
            ProposalAction::Reject {
                reason: reason.filter(|r| !r.trim().is_empty()),
            },
            true,
            json,
            output,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    fn parse(args: &[&str]) -> ProposalCmd {
        match super::super::Cli::try_parse_from(args).unwrap().command {
            Some(super::super::Cmd::Proposal { command }) => command,
            _ => panic!("not a proposal command"),
        }
    }

    pub(crate) fn detail() -> ProposalDetail {
        serde_json::from_value(serde_json::json!({
            "root_seq": 12,
            "root_id": EventId::new().to_string(),
            "author": "senator::claude-a",
            "title": "Freeze the schema",
            "resolution": "The v2 schema is frozen.",
            "effect": {"kind": "decision"},
            "body": "## Why\nDrift.",
            "revision": EventId::new().to_string(),
            "revision_count": 2,
            "state": "open",
            "opened_at": chrono::Utc::now(),
            "updated_at": chrono::Utc::now(),
        }))
        .unwrap()
    }

    #[test]
    fn the_subcommands_parse() {
        assert!(matches!(
            parse(&["senate", "proposal", "list"]),
            ProposalCmd::List {
                state: StateArg::Open,
                all: false,
                ..
            }
        ));
        assert!(matches!(
            parse(&["senate", "proposal", "list", "--all", "--json"]),
            ProposalCmd::List {
                all: true,
                json: true,
                ..
            }
        ));
        assert!(matches!(
            parse(&["senate", "proposal", "list", "--state", "rejected"]),
            ProposalCmd::List {
                state: StateArg::Rejected,
                ..
            }
        ));
        assert!(
            super::super::Cli::try_parse_from([
                "senate", "proposal", "list", "--all", "--state", "open"
            ])
            .is_err()
        );
        let ProposalCmd::Create {
            draft, committee, ..
        } = parse(&[
            "senate",
            "proposal",
            "create",
            "--title",
            "T",
            "--resolution",
            "R",
            "--matter",
            "a",
            "--matter",
            "b",
            "--supersedes",
            "9",
            "--committee",
            "ops",
        ])
        else {
            panic!()
        };
        assert_eq!(draft.matters, ["a", "b"]);
        assert_eq!(draft.supersedes, Some(9));
        assert_eq!(committee.unwrap().as_str(), "ops");
        let rev = EventId::new().to_string();
        let ProposalCmd::Approve {
            seq, revision, yes, ..
        } = parse(&[
            "senate",
            "proposal",
            "approve",
            "12",
            "--revision",
            &rev,
            "--yes",
        ])
        else {
            panic!()
        };
        assert_eq!((seq, yes), (12, true));
        assert_eq!(revision.unwrap().to_string(), rev);
        let ProposalCmd::Reject { reason, .. } =
            parse(&["senate", "proposal", "reject", "12", "--reason", "not now"])
        else {
            panic!()
        };
        assert_eq!(reason.as_deref(), Some("not now"));
        assert!(
            super::super::Cli::try_parse_from([
                "senate",
                "proposal",
                "create",
                "--title",
                "T",
                "--resolution",
                "R",
                "--body",
                "x",
                "--body-file",
                "y"
            ])
            .is_err(),
            "one body"
        );
        assert!(matches!(
            parse(&["senate", "proposal", "revise", "12", "--title", "T2"]),
            ProposalCmd::Revise { seq: 12, .. }
        ));
    }

    #[test]
    fn a_draft_is_checked_before_it_is_sent() {
        let draft = |title: &str| Draft {
            title: title.into(),
            resolution: "R".into(),
            body: BodyArgs::default(),
            supersedes: None,
            matters: vec![],
        };
        let (payload, body) = draft("T").payload(ProposalEffect::Decision).unwrap();
        assert_eq!(payload.v, PROPOSAL_V1);
        assert_eq!(body, "");
        let error = draft("two\nlines")
            .payload(ProposalEffect::Decision)
            .unwrap_err();
        assert_eq!(Status::of(&error), Status::Usage);
    }

    #[test]
    fn resolving_binds_the_revision_read() {
        let d = detail();
        let committee = CommitteeId::new("senate").unwrap();
        let Request::ProposalResolve {
            expected_revision,
            root_seq,
            ..
        } = resolve_request(
            &d,
            committee.clone(),
            None,
            ProposalAction::Approve,
            Locale::En,
        )
        .unwrap()
        else {
            panic!()
        };
        assert_eq!((expected_revision, root_seq), (d.revision.clone(), Seq(12)));
        let stale = EventId::new();
        let error = resolve_request(
            &d,
            committee.clone(),
            Some(&stale),
            ProposalAction::Approve,
            Locale::En,
        )
        .unwrap_err();
        assert_eq!(Status::of(&error), Status::Refused);
        assert!(format!("{error}").contains("no longer current"), "{error}");
        let mut done = detail();
        done.state = ProposalState::Approved;
        let error = resolve_request(&done, committee, None, ProposalAction::Approve, Locale::En)
            .unwrap_err();
        assert!(format!("{error}").contains("already approved"), "{error}");
        assert!(is_stale(&anyhow::anyhow!(
            "the Senate server answered 409 conflict: stale"
        )));
    }

    #[test]
    fn the_list_says_what_it_shows() {
        let d = detail();
        let page = ProposalsPage {
            committee: CommitteeId::new("senate").unwrap(),
            head: Seq(20),
            proposals: vec![d.summary()],
        };
        let en = render_list(&page, ProposalStateFilter::Open, Locale::En);
        assert!(en.starts_with("Open proposals on senate (1):"), "{en}");
        assert!(
            en.contains("#12 · decision · open · r2 · Freeze the schema"),
            "{en}"
        );
        assert!(en.contains("senate proposal approve <seq>"), "{en}");
        let all = render_list(&page, ProposalStateFilter::All, Locale::En);
        assert!(all.starts_with("Proposals on senate (1):"), "{all}");
        let empty = ProposalsPage {
            proposals: vec![],
            ..page
        };
        assert_eq!(
            render_list(&empty, ProposalStateFilter::Open, Locale::En),
            "No open proposals on senate."
        );
        let zh = render_list(&empty, ProposalStateFilter::Open, Locale::Zh);
        assert_eq!(zh, "senate 上没有待表决的议案。");
    }
}
