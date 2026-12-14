//! `senate order`: a committee's standing orders (常设令) from the person's
//! own terminal. Reading them needs committee access. Proposing one opens a
//! proposal that enacts it once the person approves; running one now,
//! pausing, resuming or revoking it, dismissing a pending matter and
//! managing its intake tokens are the person's alone (resuming and issuing
//! or rotating a token ask them to confirm in person).

use std::io::Write as _;
use std::path::PathBuf;

use clap::{ArgGroup, Args, Subcommand};
use clap_complete::engine::ArgValueCandidates;
use senate_core::api::{
    OrderStateChange, OrderTokenAdmin, OrderTokenResponse, OrderView, OrdersPage,
    PendingMattersPage, RunOrderResponse,
};
use senate_core::{
    CommitteeId, EventId, IntakeDispatch, Locale, Name, OrderIntake, OrderSchedule, OrderScope,
    OrderState, ProposalEffect, StandingOrderRecord, StandingOrderSpec,
};

use super::cli_proposal::BodyArgs;
use super::{
    Classified, Output, Status, cli_help, cli_locale, committee_here, completion, daemon_call,
    on_a_terminal, print_json, runtime, settings_here,
};
use crate::host::view::governance;
use crate::ipc::{Request, SessionSelector};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum IntakeArg {
    Immediate,
    OnSchedule,
}

#[derive(Subcommand)]
pub(super) enum OrderCmd {
    #[command(about = cli_help::locale().pick("列出常设令及其运行情况。", "List standing orders and how each is running."))]
    List {
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("完整查看一项常设令：指令、计划、积压与近期否决。", "Show one order whole: prompt, schedule, backlog, rejections."))]
    Show {
        #[arg(help = cli_help::locale().pick("常设令名。", "The order's name."))]
        name: Name,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("提出常设令议案，批准后生效。", "Propose a standing order; it is enacted once approved."))]
    #[command(after_help = "Examples:
  senate order propose nightly --title 'Nightly audit' \\
      --prompt-file audit.md --advisory --cron '0 3 * * *' --tz Asia/Shanghai
  senate order propose triage --title 'Triage alerts' --prompt '...' \\
      --machine mini --repo oops-rs/senate --intake immediate --batch-limit 5")]
    Propose(Box<ProposeOrder>),
    #[command(about = cli_help::locale().pick("立即运行一项常设令（可指定待处理事项）。", "Run an order now (these pending matters, if named)."))]
    Run {
        #[arg(help = cli_help::locale().pick("常设令名。", "The order's name."))]
        name: Name,
        #[arg(long = "matter", value_name = "KEY", help = cli_help::locale().pick("带上的待处理事项（可重复）。", "A pending matter to carry (repeatable)."))]
        matters: Vec<String>,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("暂停一项常设令。", "Pause a standing order."))]
    Pause(StateArgs),
    #[command(about = cli_help::locale().pick("恢复已暂停的常设令（需本人确认）。", "Resume a paused order (you confirm in person)."))]
    Resume(StateArgs),
    #[command(about = cli_help::locale().pick("永久撤销一项常设令。", "Revoke a standing order for good."))]
    Revoke {
        #[command(flatten)]
        target: StateArgs,
        #[arg(long, help = cli_help::locale().pick("不在终端上询问。", "Do not ask on the terminal."))]
        yes: bool,
    },
    #[command(about = cli_help::locale().pick("列出常设令的待处理事项。", "List an order's pending intake matters."))]
    Matters {
        #[arg(help = cli_help::locale().pick("常设令名。", "The order's name."))]
        name: Name,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("撤下一个待处理事项。", "Dismiss one pending matter."))]
    Dismiss {
        #[arg(help = cli_help::locale().pick("常设令名。", "The order's name."))]
        name: Name,
        #[arg(help = cli_help::locale().pick("事项键。", "The matter's key."))]
        matter: String,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
    },
    #[command(about = cli_help::locale().pick("签发、轮换、撤销或列出接收令牌。", "Issue, rotate, revoke or list intake tokens."))]
    Token {
        #[command(subcommand)]
        action: TokenCmd,
    },
}

/// Which order a state change is for.
#[derive(Args, Debug)]
pub(super) struct StateArgs {
    #[arg(help = cli_help::locale().pick("常设令名。", "The order's name."))]
    name: Name,
    #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
    committee: Option<CommitteeId>,
    #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
    json: bool,
}

#[derive(Subcommand)]
pub(super) enum TokenCmd {
    #[command(about = cli_help::locale().pick("签发新令牌（只显示一次，需本人确认）。", "Issue a token (shown once; you confirm in person)."))]
    Issue {
        #[arg(help = cli_help::locale().pick("常设令名。", "The order's name."))]
        name: Name,
        #[arg(long, help = cli_help::locale().pick("令牌的标签（如 ci）。", "A label for the token (e.g. ci)."))]
        label: Option<String>,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("轮换令牌：旧令牌失效，新令牌只显示一次。", "Rotate a token: the old one stops, the new one shows once."))]
    Rotate {
        #[arg(help = cli_help::locale().pick("常设令名。", "The order's name."))]
        name: Name,
        #[arg(help = cli_help::locale().pick("授权 id（见 token list）。", "The grant id (see token list)."))]
        grant: EventId,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("撤销令牌。", "Revoke a token."))]
    Revoke {
        #[arg(help = cli_help::locale().pick("常设令名。", "The order's name."))]
        name: Name,
        #[arg(help = cli_help::locale().pick("授权 id（见 token list）。", "The grant id (see token list)."))]
        grant: EventId,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("列出令牌（不含密钥）。", "List tokens (never their secrets)."))]
    List {
        #[arg(help = cli_help::locale().pick("常设令名。", "The order's name."))]
        name: Name,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
}

/// A standing order as proposed: its terms and the proposal around them.
#[derive(Args, Debug)]
#[command(group(ArgGroup::new("scope").required(true).args(["advisory", "machine"])))]
#[command(group(ArgGroup::new("instructions").required(true).args(["prompt", "prompt_file"])))]
pub(super) struct ProposeOrder {
    #[arg(help = cli_help::locale().pick("常设令名（如 nightly-audit）。", "The order's name (e.g. nightly-audit)."))]
    name: Name,
    #[arg(long, help = cli_help::locale().pick("标题（一行）。", "The title (one line)."))]
    title: String,
    #[arg(long, allow_hyphen_values = true, help = cli_help::locale().pick("每次运行的完整指令。", "What each run is asked to do, whole."))]
    prompt: Option<String>,
    #[arg(long, value_name = "PATH", help = cli_help::locale().pick("从文件读取指令（`-`：标准输入）。", "Read the prompt from a file (`-`: stdin)."))]
    prompt_file: Option<PathBuf>,
    #[arg(long, help = cli_help::locale().pick("咨询：交给委员会主席处理。", "Advisory: put to the committee's chair."))]
    advisory: bool,
    #[arg(long, requires = "repo", help = cli_help::locale().pick("在这台机器的隔离工作树里运行。", "Run in an isolated worktree on this machine."))]
    machine: Option<Name>,
    #[arg(long, requires = "machine", help = cli_help::locale().pick("工作树所在的仓库。", "The repository of the worktree."))]
    repo: Option<String>,
    #[arg(long, help = cli_help::locale().pick("五段 cron 计划。", "A five-field cron schedule."))]
    cron: Option<String>,
    #[arg(long, requires = "cron", help = cli_help::locale().pick("计划的 IANA 时区（默认 UTC）。", "The schedule's IANA time zone (default UTC)."))]
    tz: Option<String>,
    #[arg(long, requires = "cron", help = cli_help::locale().pick("无异常时不写完成便笺。", "Write no completion note when a run finds nothing."))]
    silent_when_green: bool,
    #[arg(long, value_enum, help = cli_help::locale().pick("接收外部事项：immediate 或 on-schedule。", "Take intake: immediate or on-schedule."))]
    intake: Option<IntakeArg>,
    #[arg(long, requires = "intake", help = cli_help::locale().pick("每次运行最多带的事项数（1..=25）。", "Most matters one run carries (1..=25)."))]
    batch_limit: Option<usize>,
    #[arg(long, requires = "intake", help = cli_help::locale().pick("最多积压的事项数（1..=500）。", "Most matters waiting (1..=500)."))]
    max_pending: Option<usize>,
    #[arg(long, allow_hyphen_values = true, help = cli_help::locale().pick("决议文本（默认：施行该常设令）。", "The resolution (default: enact the order)."))]
    resolution: Option<String>,
    #[command(flatten)]
    body: BodyArgs,
    #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
    committee: Option<CommitteeId>,
    #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
    json: bool,
}

impl ProposeOrder {
    /// The order's terms, checked as the server will check them.
    fn spec(&self) -> anyhow::Result<StandingOrderSpec> {
        let prompt = match (&self.prompt, &self.prompt_file) {
            (Some(prompt), _) => prompt.clone(),
            (None, Some(path)) => BodyArgs {
                body: None,
                body_file: Some(path.clone()),
            }
            .read()?
            .unwrap_or_default(),
            (None, None) => String::new(),
        };
        let scope = match (&self.machine, &self.repo) {
            (Some(machine), Some(repo)) => OrderScope::Worktree {
                machine: machine.clone(),
                repo: repo.clone(),
            },
            _ => OrderScope::Advisory,
        };
        let spec = StandingOrderSpec {
            name: self.name.clone(),
            title: self.title.trim().to_owned(),
            prompt,
            scope,
            schedule: self.cron.as_ref().map(|cron| OrderSchedule {
                cron: cron.clone(),
                tz: self.tz.clone(),
                silent_when_green: self.silent_when_green,
            }),
            intake: self.intake.map(|dispatch| {
                let mut intake = OrderIntake {
                    dispatch: match dispatch {
                        IntakeArg::Immediate => IntakeDispatch::Immediate,
                        IntakeArg::OnSchedule => IntakeDispatch::OnSchedule,
                    },
                    ..OrderIntake::default()
                };
                if let Some(n) = self.batch_limit {
                    intake.batch_limit = n;
                }
                if let Some(n) = self.max_pending {
                    intake.max_pending = n;
                }
                intake
            }),
            state: OrderState::Active,
        };
        spec.validate()
            .map_err(|e| Classified::error(Status::Usage, e))?;
        Ok(spec)
    }
}

fn orders(committee: &CommitteeId) -> anyhow::Result<OrdersPage> {
    let (paths, _) = settings_here();
    runtime(false)?.block_on(daemon_call(
        &paths,
        &Request::Orders {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
        },
    ))
}

fn matters(committee: &CommitteeId, order: &Name) -> anyhow::Result<PendingMattersPage> {
    let (paths, _) = settings_here();
    runtime(false)?.block_on(daemon_call(
        &paths,
        &Request::OrderMatters {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
            order: order.clone(),
        },
    ))
}

fn find(page: OrdersPage, name: &Name, l: Locale) -> anyhow::Result<OrderView> {
    let committee = page.committee.clone();
    page.orders
        .into_iter()
        .find(|o| o.order.spec.name == *name)
        .ok_or_else(|| {
            Classified::error(
                Status::NotFound,
                l.pick(
                    format!("{committee} 上没有常设令 `{name}`。"),
                    format!("There is no standing order `{name}` on {committee}."),
                ),
            )
        })
}

/// What a token reply says: the new secret once, then the grants.
pub(super) fn render_tokens(reply: &OrderTokenResponse, order: &Name, l: Locale) -> String {
    let mut out = String::new();
    if let Some(token) = &reply.token {
        out.push_str(&l.pick(
            format!(
                "常设令 `{order}` 的新接收令牌（只显示这一次，请立即保存）：\n\n    {token}\n\n用法：POST …/orders/{order}/intake，Authorization: Bearer <令牌>\n"
            ),
            format!(
                "New intake token for `{order}` (shown this once; store it now):\n\n    {token}\n\nUse: POST …/orders/{order}/intake with Authorization: Bearer <token>\n"
            ),
        ));
    }
    if reply.grants.is_empty() {
        if reply.token.is_none() {
            out.push_str(&l.pick(
                format!("常设令 `{order}` 没有接收令牌。"),
                format!("No intake tokens for `{order}`."),
            ));
        }
        return out;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(l.pick("授权：\n", "Grants:\n"));
    for g in &reply.grants {
        let label = g
            .label
            .as_deref()
            .map(|label| format!(" {label}"))
            .unwrap_or_default();
        let state = if g.revoked {
            l.pick(" · 已撤销", " · revoked")
        } else {
            ""
        };
        out.push_str(&format!(
            "  {}{label} · {} · {}{state}\n",
            g.id,
            g.issued_by,
            g.created_at.format("%Y-%m-%d %H:%M UTC")
        ));
    }
    out
}

fn change_state(target: StateArgs, change: OrderStateChange, output: Output) -> anyhow::Result<()> {
    let (paths, _) = settings_here();
    let l = cli_locale();
    let rt = runtime(false)?;
    let committee = rt.block_on(committee_here(target.committee))?;
    let record: StandingOrderRecord = rt.block_on(daemon_call(
        &paths,
        &Request::OrderStatePut {
            committee: committee.clone(),
            name: target.name,
            change,
        },
    ))?;
    if target.json {
        return print_json(&record);
    }
    output.print(&l.pick(
        format!(
            "{committee} 的常设令 `{}` 现为{}。",
            record.spec.name,
            governance::order_state_label(record.spec.state, l)
        ),
        format!(
            "Standing order `{}` on {committee} is now {}.",
            record.spec.name,
            governance::order_state_label(record.spec.state, l)
        ),
    ));
    Ok(())
}

fn tokens(
    committee: Option<CommitteeId>,
    name: Name,
    admin: OrderTokenAdmin,
    json: bool,
    output: Output,
) -> anyhow::Result<()> {
    let (paths, _) = settings_here();
    let l = cli_locale();
    let rt = runtime(false)?;
    let committee = rt.block_on(committee_here(committee))?;
    let reply: OrderTokenResponse = rt.block_on(daemon_call(
        &paths,
        &Request::OrderTokenManage {
            committee,
            name: name.clone(),
            admin,
        },
    ))?;
    if json {
        return print_json(&reply);
    }
    // The secret is printed as it is: `brief_names` must not touch it.
    println!("{}", render_tokens(&reply, &name, l).trim_end());
    let _ = output;
    Ok(())
}

pub(super) fn run(command: OrderCmd, output: Output) -> anyhow::Result<()> {
    let l = cli_locale();
    let now = chrono::Utc::now();
    match command {
        OrderCmd::List { committee, json } => {
            let committee = runtime(false)?.block_on(committee_here(committee))?;
            let page = orders(&committee)?;
            if json {
                return print_json(&page);
            }
            output.print(&governance::orders_markdown(
                page.committee.as_str(),
                &page.orders,
                l,
                now,
            ));
            Ok(())
        }
        OrderCmd::Show {
            name,
            committee,
            json,
        } => {
            let committee = runtime(false)?.block_on(committee_here(committee))?;
            let view = find(orders(&committee)?, &name, l)?;
            // The whole backlog when it can be read, else the keys listed.
            let pending = matters(&committee, &name).ok();
            if json {
                return print_json(&serde_json::json!({
                    "order": view,
                    "matters": pending.as_ref().map(|p| &p.matters),
                }));
            }
            output.print(&governance::order_markdown(
                &view,
                pending.as_ref().map(|p| p.matters.as_slice()),
                l,
                now,
            ));
            Ok(())
        }
        OrderCmd::Propose(args) => {
            let spec = args.spec()?;
            let resolution = args
                .resolution
                .clone()
                .unwrap_or_else(|| format!("Enact standing order `{}`: {}", spec.name, spec.title));
            let draft = super::cli_proposal::Draft {
                title: args.title.clone(),
                resolution,
                body: args.body,
                supersedes: None,
                matters: vec![],
            };
            let (payload, body) = draft.payload(ProposalEffect::StandingOrder { spec })?;
            super::cli_proposal::submit(args.committee, None, payload, body, args.json, output)
        }
        OrderCmd::Run {
            name,
            matters,
            committee,
            json,
        } => {
            let (paths, _) = settings_here();
            let rt = runtime(false)?;
            let committee = rt.block_on(committee_here(committee))?;
            let reply: RunOrderResponse = rt.block_on(daemon_call(
                &paths,
                &Request::OrderRunNow {
                    committee: committee.clone(),
                    name: name.clone(),
                    matters,
                },
            ))?;
            if json {
                return print_json(&reply);
            }
            let carried = if reply.matters.is_empty() {
                String::new()
            } else {
                format!(" · {}", reply.matters.join(", "))
            };
            output.print(&l.pick(
                format!(
                    "已开始运行 {committee} 的常设令 `{name}`（seq {}）{carried}",
                    reply.run_seq
                ),
                format!(
                    "Started standing order `{name}` on {committee} (seq {}){carried}",
                    reply.run_seq
                ),
            ));
            Ok(())
        }
        OrderCmd::Pause(target) => change_state(target, OrderStateChange::Pause, output),
        OrderCmd::Resume(target) => change_state(target, OrderStateChange::Resume, output),
        OrderCmd::Revoke { target, yes } => {
            if !yes {
                anyhow::ensure!(
                    on_a_terminal(),
                    "{}",
                    l.pick(
                        "没有终端可以确认；加上 --yes 撤销。",
                        "There is no terminal to confirm on; add --yes to revoke it."
                    )
                );
                print!(
                    "{}",
                    l.pick(
                        format!(
                            "永久撤销常设令 `{}`？只有新的获批议案能再次施行它。[y/N] ",
                            target.name
                        ),
                        format!(
                            "Revoke standing order `{}` for good? Only a new approved proposal enacts it again. [y/N] ",
                            target.name
                        ),
                    )
                );
                std::io::stdout().flush()?;
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if !matches!(answer.trim(), "y" | "Y" | "yes") {
                    println!("{}", l.pick("没有撤销。", "Not revoked."));
                    return Ok(());
                }
            }
            change_state(target, OrderStateChange::Revoke, output)
        }
        OrderCmd::Matters {
            name,
            committee,
            json,
        } => {
            let committee = runtime(false)?.block_on(committee_here(committee))?;
            let page = matters(&committee, &name)?;
            if json {
                return print_json(&page);
            }
            if page.matters.is_empty() {
                output.print(&l.pick(
                    format!("常设令 `{name}` 没有待处理事项。"),
                    format!("No pending matters for `{name}`."),
                ));
                return Ok(());
            }
            let mut out = l.pick(
                format!(
                    "常设令 `{name}` 的待处理事项（{} 项）：\n",
                    page.matters.len()
                ),
                format!("Pending matters of `{name}` ({}):\n", page.matters.len()),
            );
            for m in &page.matters {
                out.push_str(&governance::matter_line(m, l, now));
                out.push('\n');
            }
            output.print(&out);
            Ok(())
        }
        OrderCmd::Dismiss {
            name,
            matter,
            committee,
        } => {
            let (paths, _) = settings_here();
            let rt = runtime(false)?;
            let committee = rt.block_on(committee_here(committee))?;
            let _: serde_json::Value = rt.block_on(daemon_call(
                &paths,
                &Request::OrderMatterDelete {
                    committee,
                    name: name.clone(),
                    matter: matter.clone(),
                },
            ))?;
            output.print(&l.pick(
                format!("已撤下常设令 `{name}` 的事项 `{matter}`。"),
                format!("Dismissed matter `{matter}` of `{name}`."),
            ));
            Ok(())
        }
        OrderCmd::Token { action } => match action {
            TokenCmd::Issue {
                name,
                label,
                committee,
                json,
            } => tokens(
                committee,
                name,
                OrderTokenAdmin::Issue { label },
                json,
                output,
            ),
            TokenCmd::Rotate {
                name,
                grant,
                committee,
                json,
            } => tokens(
                committee,
                name,
                OrderTokenAdmin::Rotate { id: grant },
                json,
                output,
            ),
            TokenCmd::Revoke {
                name,
                grant,
                committee,
                json,
            } => tokens(
                committee,
                name,
                OrderTokenAdmin::Revoke { id: grant },
                json,
                output,
            ),
            TokenCmd::List {
                name,
                committee,
                json,
            } => tokens(committee, name, OrderTokenAdmin::List, json, output),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;
    use senate_core::api::OrderGrantView;

    fn parse(args: &[&str]) -> OrderCmd {
        match super::super::Cli::try_parse_from(args).unwrap().command {
            Some(super::super::Cmd::Order { command }) => command,
            _ => panic!("not an order command"),
        }
    }

    fn fails(args: &[&str]) -> bool {
        super::super::Cli::try_parse_from(args).is_err()
    }

    #[test]
    fn propose_builds_the_order_it_names() {
        let OrderCmd::Propose(args) = parse(&[
            "senate",
            "order",
            "propose",
            "nightly",
            "--title",
            "Nightly audit",
            "--prompt",
            "Audit every crate.",
            "--machine",
            "mini",
            "--repo",
            "oops-rs/senate",
            "--cron",
            "0 3 * * *",
            "--tz",
            "Asia/Shanghai",
            "--silent-when-green",
            "--intake",
            "on-schedule",
            "--batch-limit",
            "5",
        ]) else {
            panic!()
        };
        let spec = args.spec().unwrap();
        assert_eq!(
            spec.scope,
            OrderScope::Worktree {
                machine: Name::new("mini").unwrap(),
                repo: "oops-rs/senate".into()
            }
        );
        let schedule = spec.schedule.as_ref().unwrap();
        assert!(schedule.silent_when_green);
        assert_eq!(schedule.tz.as_deref(), Some("Asia/Shanghai"));
        let intake = spec.intake.unwrap();
        assert_eq!(intake.dispatch, IntakeDispatch::OnSchedule);
        assert_eq!((intake.batch_limit, intake.max_pending), (5, 100));
        assert_eq!(spec.prompt, "Audit every crate.");

        let OrderCmd::Propose(args) = parse(&[
            "senate",
            "order",
            "propose",
            "a",
            "--title",
            "A",
            "--prompt",
            "p",
            "--advisory",
            "--cron",
            "0 9 * * 1",
        ]) else {
            panic!()
        };
        assert_eq!(args.spec().unwrap().scope, OrderScope::Advisory);

        // A scope and a prompt are required; advisory is not a worktree.
        assert!(fails(&[
            "senate", "order", "propose", "a", "--title", "A", "--prompt", "p"
        ]));
        assert!(fails(&[
            "senate",
            "order",
            "propose",
            "a",
            "--title",
            "A",
            "--advisory"
        ]));
        assert!(fails(&[
            "senate",
            "order",
            "propose",
            "a",
            "--title",
            "A",
            "--prompt",
            "p",
            "--advisory",
            "--machine",
            "m",
            "--repo",
            "r"
        ]));
        assert!(fails(&[
            "senate",
            "order",
            "propose",
            "a",
            "--title",
            "A",
            "--prompt",
            "p",
            "--machine",
            "m"
        ]));
        // Neither a schedule nor an intake: the order never runs.
        let OrderCmd::Propose(args) = parse(&[
            "senate",
            "order",
            "propose",
            "a",
            "--title",
            "A",
            "--prompt",
            "p",
            "--advisory",
        ]) else {
            panic!()
        };
        let error = args.spec().unwrap_err();
        assert_eq!(Status::of(&error), Status::Usage);
    }

    #[test]
    fn the_other_subcommands_parse() {
        let OrderCmd::Run { matters, .. } = parse(&[
            "senate", "order", "run", "nightly", "--matter", "a", "--matter", "b",
        ]) else {
            panic!()
        };
        assert_eq!(matters, ["a", "b"]);
        assert!(matches!(
            parse(&["senate", "order", "pause", "nightly"]),
            OrderCmd::Pause(_)
        ));
        assert!(matches!(
            parse(&["senate", "order", "resume", "nightly"]),
            OrderCmd::Resume(_)
        ));
        assert!(matches!(
            parse(&["senate", "order", "revoke", "nightly", "--yes"]),
            OrderCmd::Revoke { yes: true, .. }
        ));
        assert!(matches!(
            parse(&["senate", "order", "dismiss", "nightly", "PR-12"]),
            OrderCmd::Dismiss { .. }
        ));
        let grant = EventId::new().to_string();
        assert!(matches!(
            parse(&["senate", "order", "token", "rotate", "nightly", &grant]),
            OrderCmd::Token {
                action: TokenCmd::Rotate { .. }
            }
        ));
        assert!(matches!(
            parse(&[
                "senate", "order", "token", "issue", "nightly", "--label", "ci"
            ]),
            OrderCmd::Token {
                action: TokenCmd::Issue { .. }
            }
        ));
        assert!(fails(&[
            "senate",
            "order",
            "token",
            "revoke",
            "nightly",
            "not-an-id"
        ]));
    }

    #[test]
    fn a_new_token_is_shown_once_and_plainly() {
        let order = Name::new("nightly").unwrap();
        let grant = OrderGrantView {
            id: EventId::new(),
            committee: CommitteeId::new("senate").unwrap(),
            order: order.clone(),
            issued_by: Name::new("wendell").unwrap(),
            created_at: chrono::Utc::now(),
            revoked: false,
            label: Some("ci".into()),
        };
        let reply = OrderTokenResponse {
            grants: vec![grant.clone()],
            token: Some("so1.abc.deadbeef".into()),
        };
        let en = render_tokens(&reply, &order, Locale::En);
        assert!(en.contains("shown this once"), "{en}");
        assert!(en.contains("\n    so1.abc.deadbeef\n"), "{en}");
        assert!(en.contains(&format!("{} ci · wendell", grant.id)), "{en}");
        let listed = render_tokens(
            &OrderTokenResponse {
                grants: vec![],
                token: None,
            },
            &order,
            Locale::En,
        );
        assert_eq!(listed, "No intake tokens for `nightly`.");
    }
}
