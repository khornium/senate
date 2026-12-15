//! `senate committee` and `senate join` subcommands.

use super::*;

// The first paragraph of each doc comment is the one-line summary that
// `senate --help` and `-h` print; the rest is shown by `senate help <command>`.
// A new command also needs a place in `cli_help::GROUPS`.
/// `senate committee archive|unarchive`.
#[derive(Subcommand)]
pub(super) enum CommitteeCmd {
    /// 定向协作次数、首响平均值、P50 和 P95，含 Agent 与 Bot。
    ResponseStats(commons::Stats),
    /// 查看委员会 Bot 的名称、ID 和职责。
    Bots(commons::Bots),
    #[command(about = cli_help::locale().pick("管理联席委员会授权。","Manage joint committee mandates."))]
    Joint {
        #[command(subcommand)]
        action: cli_joint::JointCmd,
    },
    #[command(about = cli_help::locale().pick("列出委员会。", "List committees."))]
    List {
        #[arg(long, help = cli_help::locale().pick("列出已归档的委员会。", "List archived committees."))]
        archived: bool,
        #[arg(long, help = cli_help::locale().pick("隐藏私密委员会（等同于 SENATE_HIDE_PRIVATE=1）。", "Hide private committees (same as SENATE_HIDE_PRIVATE=1)."))]
        public: bool,
    },
    /// Remove this worktree's committee binding on the current branch.
    ///
    /// With --alias, only the alias suggestion goes and the committee
    /// binding stays. A live session's alias is removed with `senate
    /// senator unalias`.
    Leave {
        /// Remove only the alias suggestion (`.senate/agent`).
        #[arg(long)]
        alias: bool,
    },
    /// Show the committee and agent names this directory resolves to.
    ///
    /// Prints the committee and where it comes from, the agent a session
    /// here would speak as, the branch `.senate/` belongs to, and whether
    /// other branches have saved copies. With --all, every saved `.senate/`
    /// copy instead, by repository: its branch, committee, when it was
    /// saved, and whether it has expired.
    #[command(after_help = "Examples:
  senate committee where
  senate committee where --all --json")]
    Where {
        /// List every saved worktree binding on this machine.
        #[arg(long)]
        all: bool,
        /// With --all, print JSON.
        #[arg(long, requires = "all")]
        json: bool,
    },
    /// Search what the committee knows; correct or delete a point.
    ///
    /// The Speaker distils the committee's discussion into short points,
    /// each with the seqs it came from; a newer point replaces an older one.
    /// Without words, the newest points; with them, the best matches. A
    /// correction or deletion is written in your own name.
    #[command(
        args_conflicts_with_subcommands = true,
        after_help = "Examples:
  senate committee memory
  senate committee memory release day
  senate committee memory --all --committee refund-v2
  senate committee memory correct 140 Releases go out on Tuesdays
  senate committee memory forget 140 152"
    )]
    Memory {
        #[command(subcommand)]
        action: Option<MemoryCmd>,
        #[command(flatten)]
        search: MemorySearchArgs,
    },
    /// Show your recorded local Senate activity by day.
    Stats {
        /// Number of local calendar days ending today (1d to 366d).
        #[arg(long, default_value = "30d")]
        since: String,
        /// Include daily breakdowns and indexing progress as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Archive committees: hidden from listings, the app and completion,
    /// taking no new threads, seats or sessions; their log, memory and
    /// search stay readable, and their open threads may still be answered.
    ///
    /// Only the Speaker in person, from their own terminal. Refused while a
    /// hosted session on one runs (stop it first). On a terminal it lists
    /// what will be hidden and asks once for them all.
    Archive {
        /// The committees.
        #[arg(required = true, add = ArgValueCandidates::new(completion::committees))]
        committees: Vec<CommitteeId>,
        /// Do not ask.
        #[arg(long, short)]
        yes: bool,
    },
    /// Unarchive committees: listed and open for new threads again.
    Unarchive {
        /// The committees.
        #[arg(required = true, add = ArgValueCandidates::new(completion::archived))]
        committees: Vec<CommitteeId>,
    },
    /// Make a committee private: hidden from other people, external channels,
    /// and agents outside the committee.
    Private {
        /// The committee.
        #[arg(add = ArgValueCandidates::new(completion::committees))]
        committee: CommitteeId,
    },
    /// Restore a private committee to public (requires biometric / app confirmation).
    Public {
        /// The committee.
        #[arg(add = ArgValueCandidates::new(completion::committees))]
        committee: CommitteeId,
    },
    /// View or edit the allowlisted people on a private committee.
    Members {
        /// The committee.
        #[arg(add = ArgValueCandidates::new(completion::committees))]
        committee: CommitteeId,
        /// Add one or more people (requires biometric / app confirmation).
        #[arg(long)]
        add: Vec<senate_core::Name>,
        /// Remove one or more people (immediate).
        #[arg(long)]
        remove: Vec<senate_core::Name>,
    },
    /// View or update a committee's seat admission and duplicate-duty policy.
    #[command(after_help = "Examples:
  senate committee policy commons
  senate committee policy commons --allow-principal wendell --owner wendell
  senate committee policy commons --max-seats-per-owner 1
  senate committee policy commons --duplicate-duty reject
  senate committee policy commons --reset")]
    Policy {
        /// The committee.
        #[arg(add = ArgValueCandidates::new(completion::committees))]
        committee: CommitteeId,
        /// Replace the committee owners list (repeatable).
        #[arg(long = "owner", value_name = "PERSON")]
        owners: Vec<senate_core::Name>,
        /// Clear the committee owners list.
        #[arg(long, conflicts_with = "owners")]
        clear_owners: bool,
        /// Replace the allowed principal list (repeatable).
        #[arg(long = "allow-principal", value_name = "PERSON")]
        allow_principals: Vec<senate_core::Name>,
        /// Clear the allowed principal restriction.
        #[arg(long, conflicts_with = "allow_principals")]
        clear_principals: bool,
        /// Replace the allowed senator list (repeatable).
        #[arg(long = "allow-senator", value_name = "SENATOR")]
        allow_senators: Vec<SenatorName>,
        /// Clear the allowed senator restriction.
        #[arg(long, conflicts_with = "allow_senators")]
        clear_senators: bool,
        /// Maximum active ordinary agent seats per owner on this committee.
        #[arg(long, value_name = "N")]
        max_seats_per_owner: Option<u32>,
        /// Remove the per-owner seat limit.
        #[arg(long, conflicts_with = "max_seats_per_owner")]
        unlimited_seats: bool,
        /// Duplicate-duty handling: off, reject, or replace_own.
        #[arg(long, value_name = "POLICY")]
        duplicate_duty: Option<senate_core::DuplicateDutyPolicy>,
        /// Reset runtime override back to server config defaults.
        #[arg(
            long,
            conflicts_with_all = [
                "owners",
                "clear_owners",
                "allow_principals",
                "clear_principals",
                "allow_senators",
                "clear_senators",
                "max_seats_per_owner",
                "unlimited_seats",
                "duplicate_duty",
            ]
        )]
        reset: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args)]
pub(super) struct MemorySearchArgs {
    #[arg(help = cli_help::locale().pick("搜索词（默认为最新记忆）。", "Words to look for (default: the newest points)."))]
    pub(super) words: Vec<String>,
    #[arg(long, help = cli_help::locale().pick("包含已替换或删除的记忆。", "Include points that were replaced or deleted."))]
    all: bool,
    #[arg(long, help = cli_help::locale().pick("限定委员会（默认为当前委员会）。", "Limit the search to one committee (default: the current committee)."), add = ArgValueCandidates::new(completion::committees))]
    committee: Option<CommitteeId>,
    #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
    json: bool,
    #[arg(long, conflicts_with = "committee", help = cli_help::locale().pick("搜索所有未归档委员会。", "Search every open committee in this Senate."))]
    all_committees: bool,
}

#[derive(Subcommand)]
pub(super) enum MemoryCmd {
    /// Delete points (by seq) from what the committee knows.
    Forget {
        /// The points' seqs, as `senate committee memory` shows them.
        #[arg(required = true, add = ArgValueCandidates::new(completion::memory_points))]
        seqs: Vec<u64>,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
    },
    /// Correct a point to read <text>.
    Correct {
        /// The point's seq, as `senate committee memory` shows it.
        #[arg(add = ArgValueCandidates::new(completion::memory_points))]
        seq: u64,
        /// What it should say instead.
        #[arg(required = true)]
        text: Vec<String>,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
    },
}

/// Open the joined committee on the server when it has no event there
/// yet, so sessions can be spawned on it; the line to print. Never fails
/// the join: without the daemon or the server it says when the committee
/// opens instead.
pub(super) async fn open_committee(
    paths: &Paths,
    committee: CommitteeId,
    private: bool,
    locale: Locale,
) -> String {
    let request = Request::OpenCommittee {
        committee: committee.clone(),
        private,
    };
    let opened = tokio::time::timeout(
        Duration::from_secs(10),
        ipc::request::<ipc::OpenCommitteeReply>(
            &paths.socket(),
            &request,
            Duration::from_secs(1),
            Duration::from_secs(8),
        ),
    )
    .await;
    match opened {
        Ok(Ok(ipc::OpenCommitteeReply { opened: Some(seq) })) => locale.pick(
            format!("已在服务器上开设委员会 {committee}（seq {seq}）。"),
            format!("Opened committee {committee} on the server (seq {seq})."),
        ),
        Ok(Ok(ipc::OpenCommitteeReply { opened: None })) => locale.pick(
            format!("服务器上已有委员会 {committee}。"),
            format!("Committee {committee} is already open on the server."),
        ),
        // Refused, with the reason to show (an archived committee).
        Ok(Err(ipc::ClientError::Remote(error))) if error.code == ipc::codes::BAD_REQUEST => {
            error.message
        }
        Ok(Err(error)) => {
            tracing::debug!(%error, %committee, "opening the joined committee on the server");
            not_open_yet(&committee, locale)
        }
        Err(_) => not_open_yet(&committee, locale),
    }
}

fn not_open_yet(committee: &CommitteeId, locale: Locale) -> String {
    locale.pick(
        format!(
            "暂时连不上 Senate 服务器，委员会 {committee} 还没在服务器上开设：下次有会话在那里启动，\
             或再运行一次 `senate join {committee}`，它就会开设。"
        ),
        format!(
            "Could not reach the Senate server, so committee {committee} is not open there yet: it \
             opens the next time a session starts there, or when you run `senate join {committee}` \
             again."
        ),
    )
}

/// What one committee being archived hides, for the confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ArchivePlan {
    committee: CommitteeId,
    members: Vec<String>,
    pending: usize,
    /// Hosted sessions here on it, `(name, running)`.
    sessions: Vec<(String, bool)>,
}

/// `senate committees archive`: what will be hidden, one block each.
fn render_archive_plan(plans: &[ArchivePlan], locale: Locale) -> String {
    let mut out = String::new();
    for plan in plans {
        let members = if plan.members.is_empty() {
            "-".to_owned()
        } else {
            plan.members.join(", ")
        };
        let stopped = plan
            .sessions
            .iter()
            .filter(|(_, running)| !running)
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        let sessions = if stopped.is_empty() {
            "-".to_owned()
        } else {
            stopped.join(", ")
        };
        out.push_str(&match locale {
            Locale::Zh => format!(
                "{}\n  成员：{members}\n  待处理的 thread：{}\n  已停止的托管会话（记录保留）：{sessions}\n",
                plan.committee, plan.pending
            ),
            Locale::En => format!(
                "{}\n  members: {members}\n  open threads: {}\n  stopped hosted sessions (their records stay): {sessions}\n",
                plan.committee, plan.pending
            ),
        });
    }
    out
}

/// The running hosted sessions that keep `plans` from being archived, with
/// how to stop each; `None` when there are none.
fn archive_blockers(plans: &[ArchivePlan], locale: Locale) -> Option<String> {
    let running: Vec<String> = plans
        .iter()
        .flat_map(|plan| plan.sessions.iter().filter(|(_, running)| *running))
        .map(|(name, _)| format!("`senate session stop {name}`"))
        .collect();
    (!running.is_empty()).then(|| {
        locale.pick(
            format!("还有托管会话在运行；先停止它们：{}。", running.join(", ")),
            format!(
                "Hosted sessions are still running on them; stop them first: {}.",
                running.join(", ")
            ),
        )
    })
}

fn render_archived(info: &senate_core::api::CommitteeArchiveInfo, locale: Locale) -> String {
    let c = &info.committee;
    match (info.archived, info.seq, locale) {
        (true, Some(seq), Locale::Zh) => format!("已归档 {c}（seq {seq}）"),
        (true, Some(seq), Locale::En) => format!("archived {c} (seq {seq})"),
        (true, None, Locale::Zh) => format!("{c} 已经是归档的"),
        (true, None, Locale::En) => format!("{c} was archived already"),
        (false, Some(seq), Locale::Zh) => format!("已取消归档 {c}（seq {seq}）"),
        (false, Some(seq), Locale::En) => format!("unarchived {c} (seq {seq})"),
        (false, None, Locale::Zh) => format!("{c} 没有归档"),
        (false, None, Locale::En) => format!("{c} was not archived"),
    }
}

/// `senate committees archive <c>...`: check each, show what is hidden,
/// ask once on a terminal (unless `--yes`), then archive each.
fn archive_committees(
    paths: &Paths,
    committees: Vec<CommitteeId>,
    yes: bool,
    locale: Locale,
) -> anyhow::Result<()> {
    let rt = runtime(false)?;
    let roster: Vec<ipc::RosterCommittee> = rt.block_on(daemon_call(paths, &Request::Roster))?;
    let archived: Vec<CommitteeId> =
        rt.block_on(daemon_call(paths, &Request::ArchivedCommittees))?;
    let sessions: ipc::SessionsReply = rt.block_on(daemon_call(paths, &Request::Sessions))?;
    let mut plans = Vec::new();
    for committee in committees {
        if archived.contains(&committee) {
            println!(
                "{}",
                locale.pick(
                    format!("{committee} 已经是归档的"),
                    format!("{committee} was archived already")
                )
            );
            continue;
        }
        let Some(row) = roster.iter().find(|row| row.committee == committee) else {
            anyhow::bail!(
                "{}",
                locale.pick(
                    format!("没有委员会 {committee}；`senate committees` 列出它们。"),
                    format!("no committee {committee}; `senate committees` lists them")
                )
            );
        };
        plans.push(ArchivePlan {
            committee: committee.clone(),
            members: row.members.iter().map(|m| m.display_name.clone()).collect(),
            pending: row.pending,
            sessions: sessions
                .rows
                .iter()
                .filter(|s| s.committee.as_ref() == Some(&committee))
                .map(|s| (s.label(), s.is_running()))
                .collect(),
        });
    }
    if plans.is_empty() {
        return Ok(());
    }
    if let Some(blockers) = archive_blockers(&plans, locale) {
        anyhow::bail!("{blockers}");
    }
    if !yes {
        anyhow::ensure!(
            on_a_terminal(),
            "{}",
            locale.pick(
                "没有终端可以确认；加上 --yes 直接归档。",
                "There is no terminal to confirm on; add --yes to archive them."
            )
        );
        print!("{}", render_archive_plan(&plans, locale));
        print!(
            "{}",
            locale.pick(
                format!("归档这 {} 个委员会？[y/N] ", plans.len()),
                format!("Archive {} committee(s)? [y/N] ", plans.len())
            )
        );
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("{}", locale.pick("没有归档。", "Nothing archived."));
            return Ok(());
        }
    }
    for plan in plans {
        let info: senate_core::api::CommitteeArchiveInfo = rt.block_on(daemon_call(
            paths,
            &Request::ArchiveCommittee {
                committee: plan.committee,
                archived: true,
                id: None,
            },
        ))?;
        println!("{}", render_archived(&info, locale));
    }
    Ok(())
}

/// What `senate senator chair` did: who chaired `committee` before, who now.
pub(super) fn render_chair_change(
    committee: &CommitteeId,
    before: Option<&str>,
    now: Option<&str>,
    locale: Locale,
) -> String {
    let now = now.unwrap_or("-");
    match (before, locale) {
        (Some(before), Locale::Zh) if before == now => {
            format!("{committee} 的主席仍是 {now}。")
        }
        (Some(before), Locale::En) if before == now => {
            format!("{now} already chairs {committee}.")
        }
        (Some(before), Locale::Zh) => {
            format!("{committee} 的主席：{before} → {now}（{before} 仍是成员）。")
        }
        (Some(before), Locale::En) => format!(
            "Chair of {committee}: {before} → {now} ({before} remains a member; \
             `senate senator unseat {before} --committee {committee}` removes it)."
        ),
        (None, Locale::Zh) => format!("{committee} 的主席：（无）→ {now}。"),
        (None, Locale::En) => format!("Chair of {committee}: (none) → {now}."),
    }
}

pub(super) fn run_committee(command: CommitteeCmd, output: Output) -> anyhow::Result<()> {
    let Output { terminal, verbose } = output;
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    match command {
        CommitteeCmd::Joint { action } => cli_joint::run(action, &paths, locale),
        CommitteeCmd::ResponseStats(args) => runtime(false)?.block_on(commons::stats(args)),
        CommitteeCmd::Bots(args) => runtime(false)?.block_on(commons::bots(args)),
        CommitteeCmd::Leave { alias } => {
            let (paths, settings) = settings_here();
            let cwd = std::env::current_dir()?;
            let item = if alias {
                binding::Item::Agent
            } else {
                binding::Item::Committee
            };
            let change =
                runtime(false)?.block_on(binding::change(&paths, &cwd, item, None, &settings))?;
            println!(
                "{}",
                if alias {
                    binding::render_unpin(&change, settings.locale)
                } else {
                    binding::render_leave(&change, settings.locale)
                }
            );
            Ok(())
        }
        CommitteeCmd::Where { all: true, json } => {
            let (paths, settings) = settings_here();
            let rows = binding::list(&paths);
            if json {
                print_json(&rows)
            } else if verbose {
                print!("{}", binding::render_list(&rows, settings.locale));
                Ok(())
            } else {
                print!(
                    "{}",
                    binding::render_list_brief(&rows, settings.locale, terminal)
                );
                Ok(())
            }
        }
        CommitteeCmd::Where { all: false, json } => {
            let rt = runtime(false)?;
            match rt.block_on(ipc::caller_session(&paths.socket())) {
                Ok(Some(caller)) => {
                    return rt.block_on(show_identity(&paths, &caller, json, locale));
                }
                Ok(None) | Err(ipc::ClientError::Connect { .. }) => {}
                Err(error) => return Err(error.into()),
            }
            let (paths, settings) = settings_here();
            let cwd = std::env::current_dir()?;
            let rt = runtime(false)?;
            let resolved = rt.block_on(binding::resolve(&paths, &cwd, &settings));
            let would = match resolved.committee {
                Some(_) => None,
                None => Some(rt.block_on(binding::would_join(&cwd))),
            };
            print!(
                "{}",
                if verbose {
                    binding::render_where(&resolved, would.as_ref(), settings.locale)
                } else {
                    binding::render_where_brief(
                        &resolved,
                        would.as_ref(),
                        settings.locale,
                        terminal,
                    )
                }
            );
            // Bound to a committee since archived: said, with the way out.
            if let Some((committee, _)) = &resolved.committee
                && rt
                    .block_on(daemon_call::<Vec<CommitteeId>>(
                        &paths,
                        &Request::ArchivedCommittees,
                    ))
                    .is_ok_and(|archived| archived.contains(committee))
            {
                println!(
                    "{}",
                    settings.locale.pick(
                        format!(
                            "这里绑定的委员会 {committee} 已归档：用 `senate committee unarchive {committee}` 恢复，或 `senate join <另一个>`。"
                        ),
                        format!(
                            "This worktree is bound to {committee}, which is archived: \
                             `senate committee unarchive {committee}` restores it, or `senate join <another>`."
                        ),
                    )
                );
            }
            Ok(())
        }
        CommitteeCmd::Memory { action, search } => {
            let edit = match action {
                None => None,
                Some(MemoryCmd::Forget { seqs, committee }) => Some((
                    committee,
                    seqs.into_iter().map(Seq).collect::<Vec<_>>(),
                    None,
                )),
                Some(MemoryCmd::Correct {
                    seq,
                    text,
                    committee,
                }) => Some((committee, vec![Seq(seq)], Some(text.join(" ")))),
            };
            let MemorySearchArgs {
                words,
                committee,
                json,
                all,
                all_committees,
            } = search;
            if let Some((at, targets, text)) = edit {
                let posted: Posted = runtime(false)?.block_on(async {
                    let committee = committee_here(at.or(committee)).await?;
                    daemon_call(
                        &paths,
                        &Request::MemoryEdit {
                            session: SessionSelector::default(),
                            committee: Some(committee),
                            targets,
                            text,
                            id: Some(EventId::new()),
                        },
                    )
                    .await
                })?;
                output.print(&match locale {
                    Locale::Zh => {
                        format!("已更新 {} 的记忆（seq {}）。", posted.committee, posted.seq)
                    }
                    Locale::En => format!(
                        "Memory updated on {} (seq {}).",
                        posted.committee, posted.seq
                    ),
                });
                return Ok(());
            }
            if all_committees {
                let reply = runtime(false)?.block_on(daemon_call(
                    &paths,
                    &Request::FederationMemory {
                        session: SessionSelector::default(),
                        query: words.join(" "),
                        limit: None,
                        all,
                        committees: None,
                    },
                ))?;
                if json {
                    return print_json(&reply);
                }
                output.print(&mcp::discovery::memory(&reply, locale));
                return Ok(());
            }
            let reply: ipc::MemoryReply = runtime(false)?.block_on(async {
                let committee = committee_here(committee).await?;
                daemon_call(
                    &paths,
                    &Request::Memory {
                        session: SessionSelector::default(),
                        query: words.join(" "),
                        limit: None,
                        all,
                        committee: Some(committee),
                    },
                )
                .await
            })?;
            if json {
                print_json(&reply)
            } else {
                output.print(&mcp::render_memory(&reply, locale));
                Ok(())
            }
        }
        CommitteeCmd::Stats { since, json } => {
            let days = since
                .strip_suffix('d')
                .and_then(|n| n.parse::<i64>().ok())
                .filter(|days| (1..=crate::stats::MAX_DAYS).contains(days))
                .context("--since must be 1d through 366d")?;
            let zone = iana_time_zone::get_timezone()
                .ok()
                .and_then(|tz| tz.parse::<chrono_tz::Tz>().ok())
                .unwrap_or(chrono_tz::UTC);
            let to = chrono::Utc::now().with_timezone(&zone).date_naive();
            let from = to - chrono::Duration::days(days - 1);
            let reply: crate::stats::StatsReply = runtime(false)?.block_on(daemon_call(
                &paths,
                &Request::Stats {
                    from,
                    to,
                    tz: zone.name().into(),
                },
            ))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                print!("{}", crate::stats::summary(&reply));
            }
            Ok(())
        }
        CommitteeCmd::Archive { committees, yes } => {
            archive_committees(&paths, committees, yes, locale)
        }
        CommitteeCmd::Unarchive { committees } => {
            let rt = runtime(false)?;
            for committee in committees {
                let info: senate_core::api::CommitteeArchiveInfo = rt.block_on(daemon_call(
                    &paths,
                    &Request::ArchiveCommittee {
                        committee: committee.clone(),
                        archived: false,
                        id: None,
                    },
                ))?;
                println!("{}", render_archived(&info, locale));
            }
            Ok(())
        }
        CommitteeCmd::Private { committee } => {
            let info: senate_core::api::CommitteeVisibilityInfo =
                runtime(false)?.block_on(daemon_call(
                    &paths,
                    &Request::SetCommitteeVisibility {
                        committee: committee.clone(),
                        action: ipc::CommitteeVisibilityOp::MakePrivate,
                        id: None,
                    },
                ))?;
            println!(
                "{}",
                locale.pick(
                    format!("委员会 {} 已设为私密。", info.committee),
                    format!("Committee {} is now private.", info.committee),
                )
            );
            Ok(())
        }
        CommitteeCmd::Public { committee } => {
            let info: senate_core::api::CommitteeVisibilityInfo =
                runtime(false)?.block_on(daemon_call(
                    &paths,
                    &Request::SetCommitteeVisibility {
                        committee: committee.clone(),
                        action: ipc::CommitteeVisibilityOp::MakePublic,
                        id: None,
                    },
                ))?;
            println!(
                "{}",
                locale.pick(
                    format!("委员会 {} 已恢复为公开。", info.committee),
                    format!("Committee {} is now public.", info.committee),
                )
            );
            Ok(())
        }
        CommitteeCmd::Members {
            committee,
            add,
            remove,
        } => {
            let rt = runtime(false)?;
            let mut info: senate_core::api::CommitteeVisibilityInfo =
                if add.is_empty() && remove.is_empty() {
                    rt.block_on(daemon_call(
                        &paths,
                        &Request::CommitteeVisibility {
                            committee: committee.clone(),
                        },
                    ))?
                } else {
                    let mut latest = None;
                    for member in add {
                        latest = Some(rt.block_on(daemon_call(
                            &paths,
                            &Request::SetCommitteeVisibility {
                                committee: committee.clone(),
                                action: ipc::CommitteeVisibilityOp::AddMember { member },
                                id: None,
                            },
                        ))?);
                    }
                    for member in remove {
                        latest = Some(rt.block_on(daemon_call(
                            &paths,
                            &Request::SetCommitteeVisibility {
                                committee: committee.clone(),
                                action: ipc::CommitteeVisibilityOp::RemoveMember { member },
                                id: None,
                            },
                        ))?);
                    }
                    match latest {
                        Some(info) => info,
                        None => rt.block_on(daemon_call(
                            &paths,
                            &Request::CommitteeVisibility {
                                committee: committee.clone(),
                            },
                        ))?,
                    }
                };
            if !info.private {
                println!(
                    "{}",
                    locale.pick(
                        format!("{} 是公开委员会。", info.committee),
                        format!("{} is a public committee.", info.committee),
                    )
                );
            } else {
                info.members.sort();
                let list = info
                    .members
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                let owner = info
                    .owner
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "—".to_string());
                println!(
                    "{}",
                    locale.pick(
                        format!("{}（私密，所有者：{owner}）：{list}", info.committee),
                        format!("{} (private, owner: {owner}): {list}", info.committee),
                    )
                );
            }
            Ok(())
        }
        CommitteeCmd::Policy {
            committee,
            owners,
            clear_owners,
            allow_principals,
            clear_principals,
            allow_senators,
            clear_senators,
            max_seats_per_owner,
            unlimited_seats,
            duplicate_duty,
            reset,
            json,
        } => {
            let rt = runtime(false)?;
            let mutating = reset
                || !owners.is_empty()
                || clear_owners
                || !allow_principals.is_empty()
                || clear_principals
                || !allow_senators.is_empty()
                || clear_senators
                || max_seats_per_owner.is_some()
                || unlimited_seats
                || duplicate_duty.is_some();
            let info: senate_core::api::CommitteeSeatPolicyInfo = if reset {
                rt.block_on(daemon_call(
                    &paths,
                    &Request::SetCommitteeSeatPolicy {
                        committee: committee.clone(),
                        policy: None,
                        id: None,
                    },
                ))?
            } else if mutating {
                let current: senate_core::api::CommitteeSeatPolicyInfo =
                    rt.block_on(daemon_call(
                        &paths,
                        &Request::CommitteeSeatPolicy {
                            committee: committee.clone(),
                        },
                    ))?;
                let mut next = current.override_policy.unwrap_or(current.effective);
                if clear_owners {
                    next.owners = None;
                } else if !owners.is_empty() {
                    next.owners = Some(owners);
                }
                if clear_principals {
                    next.allowed_principals = None;
                } else if !allow_principals.is_empty() {
                    next.allowed_principals = Some(allow_principals);
                }
                if clear_senators {
                    next.allowed_senators = None;
                } else if !allow_senators.is_empty() {
                    next.allowed_senators = Some(allow_senators);
                }
                if unlimited_seats {
                    next.max_seats_per_owner = None;
                } else if let Some(limit) = max_seats_per_owner {
                    next.max_seats_per_owner = Some(limit);
                }
                if let Some(dup) = duplicate_duty {
                    next.duplicate_duty = Some(dup);
                }
                rt.block_on(daemon_call(
                    &paths,
                    &Request::SetCommitteeSeatPolicy {
                        committee: committee.clone(),
                        policy: Some(next.normalized()),
                        id: None,
                    },
                ))?
            } else {
                rt.block_on(daemon_call(
                    &paths,
                    &Request::CommitteeSeatPolicy {
                        committee: committee.clone(),
                    },
                ))?
            };
            if json {
                return print_json(&info);
            }
            let eff = &info.effective;
            let owners_text = match &eff.owners {
                Some(list) if !list.is_empty() => list
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                _ => locale.pick(
                    "（仅 Senate 负责人）".to_string(),
                    "(Senate owners only)".to_string(),
                ),
            };
            let principals = match &eff.allowed_principals {
                None => locale.pick("不限".to_string(), "any".to_string()),
                Some(list) if list.is_empty() => {
                    locale.pick("禁止".to_string(), "none".to_string())
                }
                Some(list) => list
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
            };
            let senators = match &eff.allowed_senators {
                None => locale.pick("不限".to_string(), "any".to_string()),
                Some(list) if list.is_empty() => locale.pick("无".to_string(), "none".to_string()),
                Some(list) => list
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
            };
            let cap = eff
                .max_seats_per_owner
                .map(|n| n.to_string())
                .unwrap_or_else(|| locale.pick("不限".to_string(), "unlimited".to_string()));
            let dup = eff.effective_duplicate_duty();
            let source = if info.override_policy.is_some() {
                locale.pick("运行时覆盖", "runtime override")
            } else {
                locale.pick("服务端默认", "server default")
            };
            println!(
                "{}",
                locale.pick(
                    format!(
                        "{} 席位策略（{source}）：\n  委员会管理员 (owners): {owners_text}\n  允许归属人 (allowed_principals): {principals}\n  特批席位 (allowed_senators): {senators}\n  每人席位上限 (max_seats_per_owner): {cap}\n  相同职责策略 (duplicate_duty): {dup}",
                        info.committee
                    ),
                    format!(
                        "{} seat policy ({source}):\n  owners: {owners_text}\n  allowed_principals: {principals}\n  allowed_senators: {senators}\n  max_seats_per_owner: {cap}\n  duplicate_duty: {dup}",
                        info.committee
                    ),
                )
            );
            Ok(())
        }
        CommitteeCmd::List { archived: true, .. } => {
            let list: Vec<CommitteeId> =
                runtime(false)?.block_on(daemon_call(&paths, &Request::ArchivedCommittees))?;
            if list.is_empty() {
                println!(
                    "{}",
                    locale.pick("没有已归档的委员会。", "No archived committees.")
                );
            }
            for committee in list {
                println!("{committee}");
            }
            Ok(())
        }
        CommitteeCmd::List {
            archived: false,
            public,
        } => {
            let mut roster: Vec<ipc::RosterCommittee> =
                runtime(false)?.block_on(daemon_call(&paths, &Request::Roster))?;
            let hide_private = public || crate::config::hide_private_enabled(&paths.config());
            if hide_private {
                roster.retain(|c| !c.private);
            }
            println!("{}", status::render_committees(&roster, locale, verbose));
            Ok(())
        }
    }
}

pub(super) fn run_join(
    committee: Option<CommitteeId>,
    explicit_session: Option<String>,
    alias: Option<String>,
    duty: Option<String>,
    private: bool,
    output: Output,
) -> anyhow::Result<()> {
    let (paths, settings) = settings_here();
    let cwd = std::env::current_dir()?;
    let alias = alias.as_deref().map(binding::parse_pin).transpose()?;
    // The session is found before anything is written, so a duty
    // that cannot be set leaves the worktree as it was. An alias
    // goes to the calling session only when there is one.
    let here = explicit_session
        .map(|id| SessionSelector {
            session_id: Some(id),
            claude_pid: None,
        })
        .or_else(session_from_env);
    let session = match (&duty, &alias) {
        (Some(_), _) => Some(calling_session(
            here.as_ref().and_then(|s| s.session_id.clone()),
            settings.locale,
        )?),
        (None, Some(_)) => here.clone(),
        (None, None) => None,
    };
    let rt = runtime(false)?;
    // With an alias and no name, a worktree that has a committee
    // keeps it: only the alias is new.
    let kept = match (&alias, &committee) {
        (Some(_), None) => rt
            .block_on(binding::resolve(&paths, &cwd, &settings))
            .committee
            .map(|(committee, _)| committee),
        _ => None,
    };
    // The Senate's seat duty policy, for the coding session this runs in
    // (a person binding a directory seats no one yet): before anything is
    // written, so a seat it would refuse is not bound here.
    let duty_reminder = match here.clone() {
        None => None,
        Some(session) => match rt.block_on(daemon_call::<ipc::WhoamiReply>(
            &paths,
            &Request::Whoami { session },
        )) {
            Ok(seat) => crate::seat_duty::join_gate(
                &seat.identity,
                committee.as_ref().filter(|_| kept.is_none()),
                duty.as_deref(),
                crate::seat_duty::default_duty(&paths.config()).as_deref(),
                settings.locale,
            )
            .map_err(|refusal| anyhow::anyhow!("{refusal}"))?,
            Err(error) => {
                tracing::debug!(%error, "reading the seat duty policy");
                None
            }
        },
    };
    // A committee archived is not joined: it takes no new seats.
    if let Some(named) = committee.as_ref()
        && rt
            .block_on(daemon_call::<Vec<CommitteeId>>(
                &paths,
                &Request::ArchivedCommittees,
            ))
            .is_ok_and(|archived| archived.iter().any(|c| c.as_str() == named.as_str()))
    {
        anyhow::bail!(
            "{}",
            crate::daemon::archived_refusal(&CommitteeId::new(named.as_str())?, settings.locale)
        );
    }
    let committee = match kept {
        Some(committee) => Some(committee),
        None => {
            let (change, choice) =
                rt.block_on(binding::join_choosing(&paths, &cwd, committee, &settings))?;
            if let crate::joinname::Choice::Derived(d) = &choice {
                println!("{}", binding::render_derived(d, settings.locale));
            }
            println!("{}", binding::render_join(&change, settings.locale));
            let committee = change.value.as_deref().map(CommitteeId::new).transpose()?;
            if let Some(committee) = &committee {
                println!(
                    "{}",
                    rt.block_on(open_committee(
                        &paths,
                        committee.clone(),
                        private,
                        settings.locale,
                    ))
                );
            }
            committee
        }
    };
    if let Some(alias) = &alias {
        let pinned = rt.block_on(binding::change(
            &paths,
            &cwd,
            binding::Item::Agent,
            Some(alias.to_string()),
            &settings,
        ))?;
        println!("{}", binding::render_pin(&pinned, settings.locale));
        if let (Some(session), Some(committee)) = (&session, &committee) {
            let line = rt.block_on(alias_session(
                &paths,
                session.clone(),
                committee.clone(),
                alias.clone(),
                settings.locale,
            ))?;
            output.print(&line);
        }
    }
    if let (Some(duty), Some(session), Some(committee)) = (duty, session, committee.clone()) {
        let line = rt.block_on(set_duty(&paths, session, committee, duty, settings.locale))?;
        println!("{line}");
    }
    if let Some(reminder) = &duty_reminder {
        eprintln!("{reminder}");
    }
    // Last, so it is the line the person's eye lands on.
    if let Some(committee) = &committee {
        let seat = here.map(|session| {
            rt.block_on(daemon_call::<ipc::WhoamiReply>(
                &paths,
                &Request::Whoami { session },
            ))
            .inspect_err(|error| tracing::debug!(%error, "reading the seat's status"))
            .ok()
        });
        if let Some(line) = join_status_line(committee, seat.as_ref(), settings.locale) {
            println!("{line}");
        }
    }
    Ok(())
}

/// The one line `senate join` ends with: the committee, the calling
/// session's seat, whether messages are pushed into it or wait for it to
/// pull, and how many wait. `seat`: `None` with no calling session,
/// `Some(None)` when the daemon could not say (nothing is printed then).
fn join_status_line(
    committee: &CommitteeId,
    seat: Option<&Option<ipc::WhoamiReply>>,
    locale: Locale,
) -> Option<String> {
    match seat {
        None => Some(match locale {
            Locale::Zh => format!(
                "状态：{committee} · 这里还没有会话 · 用 senate spawn 启动可自动推送（托管）"
            ),
            Locale::En => format!(
                "Status: {committee} · no session here yet · senate spawn starts one with \
                 auto-push (hosted)"
            ),
        }),
        Some(reply) => {
            let reply = reply.as_ref()?;
            let status = reply.seat?;
            let name = reply.identity.alias.as_ref().map_or_else(
                || senate_core::alias::short_name(&reply.identity.caller.senator),
                ToString::to_string,
            );
            Some(status.line(committee, &name, locale))
        }
    }
}

#[cfg(test)]
#[test]
fn senate_join_ends_with_the_seats_status_line() {
    let c = CommitteeId::new("refund-v2").unwrap();
    let reply = |alias: Option<&str>, seat| ipc::WhoamiReply {
        identity: ipc::SessionIdentity {
            caller: ipc::CallerSession {
                session_id: "s-1".into(),
                senator: "codex-01a2447a-946a-7253-89ad-577bad407dad"
                    .parse()
                    .unwrap(),
                committee: Some(c.clone()),
            },
            alias: alias.map(|a| a.parse().unwrap()),
            duty: None,
            member: true,
            chairs: Vec::new(),
            desk: None,
            seat_duty_policy: Default::default(),
        },
        capabilities: Vec::new(),
        seat,
    };
    let unmanaged = ipc::SeatStatus {
        hosted: false,
        auto_push: false,
        unread: 2,
    };
    let hosted = ipc::SeatStatus {
        hosted: true,
        auto_push: true,
        unread: 0,
    };
    assert_eq!(
        join_status_line(&c, Some(&Some(reply(None, Some(unmanaged)))), Locale::En).unwrap(),
        "Status: refund-v2 · codex-01a2447a · manual-pull (unmanaged) · 2 unread"
    );
    assert_eq!(
        join_status_line(
            &c,
            Some(&Some(reply(Some("reviewer"), Some(hosted)))),
            Locale::En
        )
        .unwrap(),
        "Status: refund-v2 · reviewer · auto-push (hosted) · 0 unread"
    );
    assert_eq!(
        join_status_line(
            &c,
            Some(&Some(reply(Some("reviewer"), Some(unmanaged)))),
            Locale::Zh
        )
        .unwrap(),
        "状态：refund-v2 · reviewer · 手动拉取（非托管） · 2 条未读"
    );
    assert!(
        join_status_line(&c, None, Locale::En)
            .unwrap()
            .starts_with("Status: refund-v2 · no session here yet")
    );
    // An older daemon, or one that could not say: nothing rather than a guess.
    assert_eq!(join_status_line(&c, Some(&None), Locale::En), None);
    assert_eq!(
        join_status_line(&c, Some(&Some(reply(None, None))), Locale::En),
        None
    );
}

#[cfg(test)]
#[test]
fn a_chair_change_says_who_chaired_before_and_who_now() {
    let ibot = CommitteeId::new("ibot").unwrap();
    assert_eq!(
        render_chair_change(&ibot, Some("codex1"), Some("main"), Locale::En),
        "Chair of ibot: codex1 → main (codex1 remains a member; \
         `senate senator unseat codex1 --committee ibot` removes it)."
    );
    assert_eq!(
        render_chair_change(&ibot, None, Some("main"), Locale::En),
        "Chair of ibot: (none) → main."
    );
    assert_eq!(
        render_chair_change(&ibot, Some("main"), Some("main"), Locale::En),
        "main already chairs ibot."
    );
    assert!(render_chair_change(&ibot, Some("a"), Some("b"), Locale::Zh).contains("a → b"));
}

#[cfg(test)]
#[test]
fn archiving_lists_what_it_hides_and_names_what_must_stop_first() {
    let plan = |committee: &str, sessions: Vec<(&str, bool)>| ArchivePlan {
        committee: CommitteeId::new(committee).unwrap(),
        members: vec!["claude1".into()],
        pending: 2,
        sessions: sessions
            .into_iter()
            .map(|(n, r)| (n.to_owned(), r))
            .collect(),
    };
    let quiet = [
        plan("api-test", vec![("api-test::claude1", false)]),
        plan("sim-relay", vec![]),
    ];
    let text = render_archive_plan(&quiet, Locale::En);
    assert!(
        text.starts_with("api-test\n  members: claude1\n  open threads: 2\n"),
        "{text}"
    );
    assert!(
        text.contains("stopped hosted sessions (their records stay): api-test::claude1"),
        "{text}"
    );
    assert!(text.contains("sim-relay\n"), "{text}");
    assert_eq!(archive_blockers(&quiet, Locale::En), None);
    let busy = [plan("api-test", vec![("api-test::claude1", true)])];
    assert_eq!(
        archive_blockers(&busy, Locale::En).unwrap(),
        "Hosted sessions are still running on them; stop them first: `senate session stop api-test::claude1`."
    );
    let info = |archived, seq| senate_core::api::CommitteeArchiveInfo {
        committee: CommitteeId::new("api-test").unwrap(),
        archived,
        seq,
    };
    assert_eq!(
        render_archived(&info(true, Some(Seq(9))), Locale::En),
        "archived api-test (seq 9)"
    );
    assert_eq!(
        render_archived(&info(false, None), Locale::En),
        "api-test was not archived"
    );
}
