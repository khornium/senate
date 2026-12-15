//! `senate senator` subcommands and session identity helpers.

use super::*;

#[derive(Subcommand)]
pub(super) enum SenatorCmd {
    /// Inspect this session's verified identity and roles.
    #[command(about = cli_help::locale().pick("查看当前会话的身份和角色。", "Show this session's verified identity and roles."))]
    Me {
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    /// Seat an A2A v1.0 agent (HTTP/SSE) as a senator while this runs.
    ///
    /// Reads the agent's card, sits it on the committee under its own
    /// name with a duty from the card, and turns the questions put to it
    /// into A2A tasks and their results into answers in the thread. Needs
    /// no terminal and runs nothing locally. Secrets come from environment
    /// variables, never from arguments.
    #[command(after_help = "Examples:
  senate senator a2a --url https://agent.example
                                  That agent, on this directory's committee
  senate senator a2a --url https://agent.example --bearer-env TOKEN --alias geo
  senate senator a2a --url https://agent.example/card --header-env X-Key=KEY
  senate senator a2a --url https://agent.test --server https://senate.test \\
      --token-env SENATE_TOKEN --committee refund-v2")]
    A2a(cli_a2a::A2a),
    /// Replace or clear a profile card.
    Card(cli_observe::CardCommand),
    /// Issue or manage read-only observation grants.
    Observe(cli_observe::Observe),
    /// List senators by committee and display name.
    List {
        #[command(flatten)]
        filter: commons::Filter,
        /// 输出离线席位的 JSON。
        #[arg(long, requires = "offline")]
        json: bool,
        /// Include inactive senators.
        #[arg(long)]
        all: bool,
    },
    /// 预览离线编码会话；加 --apply 在终端确认后清理。
    Cleanup(commons::Cleanup),
    /// Give one coding session an alias on its committee.
    ///
    /// The alias is bound to the session's primary ID and persists. To
    /// have every session started in a worktree offered an alias, use
    /// `senate join --alias`.
    #[command(after_help = "Examples:
  senate senator alias reviewer     Inside a coding session: name it reviewer
  senate senator alias reviewer --session <id>
                                    Name a session from another terminal
                                    (`senate status --full-ids` prints the ids)")]
    Alias {
        /// The alias, e.g. reviewer.
        alias: SenatorName,
        /// The committee (default: the session's current committee).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Full session ID. Defaults to the calling coding session.
        #[arg(long, add = ArgValueCandidates::new(completion::session_ids))]
        session: Option<String>,
    },
    /// Remove an alias. A bare alias on several committees asks which;
    /// `committee::alias` names one.
    #[command(after_help = "Examples:
  senate senator unalias smoke       Remove the alias smoke
  senate senator unalias nous::main  Remove main from the committee nous")]
    Unalias {
        /// The alias, or `committee::alias`.
        #[arg(add = ArgValueCandidates::new(completion::aliases))]
        alias: AliasName,
    },
    /// Make a senator the chair of a committee, as you.
    ///
    /// The chair picks the agent for a message to whichever agent there,
    /// covers for an absent member and receives the members' escalations.
    /// The server decides who may: a person of this Senate (or the
    /// Speaker's office). The old chair stays a member; `senate senator
    /// unseat` removes it. Prints who chaired before and who chairs now.
    #[command(after_help = "Examples:
  senate senator chair main                  On this directory's committee
  senate senator chair agy-f2a97944 --committee ibot")]
    Chair {
        /// The senator's alias (`committee::alias`) or primary name.
        #[arg(add = ArgValueCandidates::new(completion::members))]
        senator: AliasName,
        /// The committee (default: the one `senate committee where` shows for this directory).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
    },
    /// Seat a removed senator on the committee again, under the same id.
    Seat(SeatArgs),
    /// Remove a senator's seat and end its connection on a committee.
    Unseat(SeatArgs),
    /// Set a session's duty on its committee: one line on what it does.
    #[command(after_help = "Examples:
  senate senator duty 'reviews the server crate'
  senate senator duty ''                     Clear it
  senate senator duty 'triage' --session <id> --committee refund-v2")]
    Duty {
        /// The duty. An empty string clears it.
        duty: String,
        /// The committee (default: the session's current committee).
        #[arg(long, add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        /// Full session ID. Defaults to the calling coding session.
        #[arg(long, add = ArgValueCandidates::new(completion::session_ids))]
        session: Option<String>,
    },
}

#[derive(Args)]
pub(super) struct SeatArgs {
    /// A primary senator id or alias in this Senate.
    #[arg(value_parser = parse_seat_name, add = ArgValueCandidates::new(completion::seat_names))]
    senator: SenatorName,
    /// The committee the seat is on.
    #[arg(long, add = ArgValueCandidates::new(completion::committees))]
    committee: CommitteeId,
    /// The primary id acting for the Speaker's office.
    #[arg(long, value_parser = parse_seat_name, add = ArgValueCandidates::new(completion::senators))]
    acted_by: Option<SenatorName>,
    /// Reuse the same operation id when retrying.
    #[arg(long)]
    id: Option<EventId>,
    /// Keep this senator's aliases on the committee when unseating (default: release them).
    #[arg(long)]
    keep_alias: bool,
    /// Print the server's current seat state as JSON.
    #[arg(long)]
    json: bool,
}

/// `senate senator …`: names, seats and duties.
pub(super) async fn show_identity(
    paths: &Paths,
    caller: &ipc::CallerSession,
    json: bool,
    locale: Locale,
) -> anyhow::Result<()> {
    let identity: ipc::SessionIdentity = daemon_call(
        paths,
        &Request::Whoami {
            session: caller.selector(),
        },
    )
    .await?;
    if json {
        return print_json(&identity);
    }
    println!(
        "{}",
        senate_core::Address::senator(&identity.caller.senator).in_text()
    );
    println!(
        "{}  {}",
        locale.pick("会话", "Session"),
        identity.caller.session_id
    );
    if let Some(alias) = identity.alias {
        println!("{}  {alias}", locale.pick("别名", "Alias"));
    }
    if let Some(c) = identity.caller.committee {
        println!(
            "{}  {c}",
            if identity.member {
                locale.pick("委员", "Member of")
            } else {
                locale.pick("绑定的委员会", "Bound committee")
            }
        );
    }
    if let Some(duty) = identity.duty {
        println!("{}  {duty}", locale.pick("职责", "Duty"));
    }
    for c in identity.chairs {
        println!("{}  {c}", locale.pick("担任主席", "Chair of"));
    }
    if let Some(desk) = identity.desk {
        println!(
            "{}",
            match desk {
                ipc::DeskRole::Speaker => locale.pick("议长", "Speaker"),
                ipc::DeskRole::Secretary =>
                    locale.pick("议长办公桌秘书", "Speaker’s desk secretary"),
            }
        );
    }
    Ok(())
}

pub(super) fn run_senator(command: SenatorCmd, output: Output) -> anyhow::Result<()> {
    match command {
        SenatorCmd::Me { json } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            runtime(false)?.block_on(async {
                if let Some(caller) = ipc::caller_session(&paths.socket()).await? {
                    show_identity(&paths, &caller, json, locale).await
                } else if json {
                    print_json(&serde_json::Value::Null)
                } else {
                    println!(
                        "{}",
                        locale.pick(
                            "当前终端没有已验证的 Senate 会话。",
                            "This terminal has no verified Senate session."
                        )
                    );
                    Ok(())
                }
            })
        }
        SenatorCmd::A2a(args) => cli_a2a::run(args),
        SenatorCmd::Card(args) => cli_observe::run_card(args),
        SenatorCmd::Observe(args) => cli_observe::run(args),
        SenatorCmd::Cleanup(args) => runtime(false)?.block_on(commons::cleanup(args)),
        SenatorCmd::List { all, filter, json } => {
            if filter.offline {
                return runtime(false)?.block_on(commons::list(filter, json));
            }
            let paths = Paths::from_env()?;
            let roster: Vec<ipc::RosterCommittee> =
                runtime(false)?.block_on(daemon_call(&paths, &Request::Roster))?;
            for committee in roster {
                for member in committee.members.into_iter().filter(|m| all || m.active) {
                    let name = if output.verbose {
                        member.senator.to_string()
                    } else {
                        member.display_name
                    };
                    println!("{}  {name}", committee.committee);
                }
            }
            Ok(())
        }
        SenatorCmd::Chair { senator, committee } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            let rt = runtime(false)?;
            let committee = rt.block_on(committee_here(committee))?;
            let known: KnownAliases = rt.block_on(daemon_call(&paths, &Request::Aliases))?;
            // An alias names its senator on that committee.
            let written = AliasName {
                committee: senator
                    .committee
                    .clone()
                    .or_else(|| Some(committee.clone())),
                alias: senator.alias.clone(),
            };
            let primary = match known.resolve(&written, Some(&committee)) {
                AliasMatch::One(primary) => primary,
                _ => senator.alias.clone(),
            };
            let roster: Vec<ipc::RosterCommittee> =
                rt.block_on(daemon_call(&paths, &Request::Roster))?;
            let before = roster
                .iter()
                .find(|row| row.committee == committee)
                .and_then(|row| row.chair.clone());
            let info: senate_core::api::ChairInfo = rt.block_on(daemon_call(
                &paths,
                &Request::SetChair {
                    session: SessionSelector::default(),
                    committee: Some(committee.clone()),
                    senator: primary,
                },
            ))?;
            let shown = |name: &SenatorName| {
                senate_core::alias::display_name(Some(&known), Some(&committee), name)
            };
            println!(
                "{}",
                render_chair_change(
                    &committee,
                    before.as_ref().map(shown).as_deref(),
                    info.chair.as_ref().map(shown).as_deref(),
                    locale,
                )
            );
            Ok(())
        }
        SenatorCmd::Unalias { alias } => {
            let paths = Paths::from_env()?;
            let rt = runtime(false)?;
            let known: KnownAliases = rt.block_on(daemon_call(&paths, &Request::Aliases))?;
            // What goes: (shown name, primary, committee). An older
            // server's alias is on no committee.
            let target: (String, SenatorName, Option<CommitteeId>) = match &known {
                KnownAliases::Unscoped(map) => match map.get(&alias.alias) {
                    Some(primary) => (alias.alias.to_string(), primary.clone(), None),
                    None => anyhow::bail!("no alias {alias}"),
                },
                KnownAliases::Scoped(table) => {
                    let found: Vec<QualifiedAlias> = match &alias.committee {
                        Some(committee) => table
                            .get(committee, &alias.alias)
                            .map(|primary| QualifiedAlias {
                                committee: committee.clone(),
                                alias: alias.alias.clone(),
                                primary: primary.clone(),
                            })
                            .into_iter()
                            .collect(),
                        None => table.matches(&alias.alias),
                    };
                    let one = match found.as_slice() {
                        [] => anyhow::bail!("no alias {alias}"),
                        [one] => one.clone(),
                        _ => choose_alias(&alias, found)?,
                    };
                    (one.to_string(), one.primary, Some(one.committee))
                }
            };
            let (shown, primary, committee) = target;
            let _: serde_json::Value = rt.block_on(daemon_call(
                &paths,
                &Request::RemoveAlias {
                    primary: primary.clone(),
                    alias: alias.alias.clone(),
                    committee,
                },
            ))?;
            output.print(&format!(
                "removed {shown} -> {}",
                senate_core::Address::senator(&primary).in_text()
            ));
            Ok(())
        }
        SenatorCmd::Alias {
            alias,
            committee,
            session,
        } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            runtime(false)?.block_on(async {
                let session = own_session(&paths, session, locale).await?;
                let committee = session_committee(&paths, &session, committee, locale).await?;
                let line = alias_session(&paths, session, committee, alias, locale).await?;
                output.print(&line);
                Ok(())
            })
        }
        SenatorCmd::Seat(args) => seat(CommitteeSeatAction::Join, args, output),
        SenatorCmd::Unseat(args) => seat(CommitteeSeatAction::Unseat, args, output),
        SenatorCmd::Duty {
            duty,
            committee,
            session,
        } => {
            let paths = Paths::from_env()?;
            let locale = BridgeConfig::locale_at(&paths.config());
            runtime(false)?.block_on(async {
                let session = own_session(&paths, session, locale).await?;
                let committee = session_committee(&paths, &session, committee, locale).await?;
                let line = set_duty(&paths, session, committee, duty, locale).await?;
                println!("{line}");
                Ok(())
            })
        }
    }
}

/// `senate senator seat|unseat`.
fn seat(action: CommitteeSeatAction, args: SeatArgs, output: Output) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let request = senate_core::api::SetCommitteeSeat {
        senator: args.senator,
        action,
        id: args.id.unwrap_or_default(),
        acted_by: args.acted_by,
        duty: None,
        keep_alias: args.keep_alias,
    };
    let reply: senate_core::api::CommitteeSeatInfo = runtime(false)?.block_on(daemon_call(
        &paths,
        &Request::SetCommitteeSeat {
            committee: args.committee,
            request,
        },
    ))?;
    if args.json {
        return print_json(&reply);
    }
    let locale = BridgeConfig::locale_at(&paths.config());
    let seat = senate_core::Address::senator(&reply.senator).in_text();
    match reply.action {
        CommitteeSeatAction::Unseat => {
            let freed = if reply.removed_aliases.is_empty() {
                String::new()
            } else {
                let list = reply
                    .removed_aliases
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                locale.pick(
                    format!("，已释放别名：{list}"),
                    format!(", freed aliases: {list}"),
                )
            };
            output.print(&locale.pick(
                format!(
                    "{seat} 已从 {} 除席（seq {}）{freed}",
                    reply.committee, reply.seq
                ),
                format!(
                    "{seat} unseated from {} (seq {}){freed}",
                    reply.committee, reply.seq
                ),
            ));
        }
        CommitteeSeatAction::Join => output.print(&locale.pick(
            format!("{seat} 已加入 {}（seq {}）", reply.committee, reply.seq),
            format!("{seat} joined {} (seq {})", reply.committee, reply.seq),
        )),
    }
    Ok(())
}

async fn own_session(
    paths: &Paths,
    explicit: Option<String>,
    locale: Locale,
) -> anyhow::Result<SessionSelector> {
    if let Some(caller) = ipc::caller_session(&paths.socket()).await? {
        anyhow::ensure!(
            explicit.as_ref().is_none_or(|id| id == &caller.session_id),
            "{}",
            locale.pick("只能使用自己的会话。", "Use your own session.")
        );
        return Ok(caller.selector());
    }
    let id = explicit.context(locale.pick(
        "请用 --session 指定完整的会话 ID。",
        "Specify the full session ID with --session.",
    ))?;
    Ok(SessionSelector {
        session_id: Some(id),
        claude_pid: None,
    })
}

/// The coding session `senate` runs in: `explicit`, or the one its
/// environment names (`CODEX_THREAD_ID`, `CLAUDE_CODE_SESSION_ID`).
pub(super) fn calling_session(
    explicit: Option<String>,
    locale: Locale,
) -> anyhow::Result<SessionSelector> {
    match explicit {
        Some(id) => Ok(SessionSelector {
            session_id: Some(id),
            claude_pid: None,
        }),
        None => session_from_env().ok_or_else(|| {
            anyhow::anyhow!(
                "{}",
                locale.pick(
                    "请用 --session 指定完整的会话 ID。",
                    "Specify the full session ID with --session."
                )
            )
        }),
    }
}

/// The coding session this process runs inside, when its environment
/// names exactly one (`CODEX_THREAD_ID` or `CLAUDE_CODE_SESSION_ID`).
pub(super) fn session_from_env() -> Option<SessionSelector> {
    let env_id = |key| std::env::var(key).ok().filter(|id: &String| !id.is_empty());
    let id = match (env_id("CODEX_THREAD_ID"), env_id("CLAUDE_CODE_SESSION_ID")) {
        (Some(id), None) | (None, Some(id)) => id,
        _ => return None,
    };
    Some(SessionSelector {
        session_id: Some(id),
        claude_pid: None,
    })
}

/// `committee`, else the one `session` is on now.
async fn session_committee(
    paths: &Paths,
    session: &SessionSelector,
    committee: Option<CommitteeId>,
    locale: Locale,
) -> anyhow::Result<CommitteeId> {
    if let Some(committee) = committee {
        return Ok(committee);
    }
    daemon_call::<ipc::BoundReply>(
        paths,
        &Request::Bound {
            session: session.clone(),
        },
    )
    .await?
    .committee
    .ok_or_else(|| {
        anyhow::anyhow!(
            "{}",
            locale.pick(
                "请用 --committee 指定这个会话所在的委员会。",
                "Specify the session's committee with --committee."
            )
        )
    })
}

/// Gives `session` the alias `alias` on `committee` through the daemon,
/// and says so.
pub(super) async fn alias_session(
    paths: &Paths,
    session: SessionSelector,
    committee: CommitteeId,
    alias: SenatorName,
    locale: Locale,
) -> anyhow::Result<String> {
    let reply: ipc::JoinReply = daemon_call(
        paths,
        &Request::JoinAs {
            session,
            committee,
            senator: alias.clone(),
        },
    )
    .await?;
    anyhow::ensure!(
        reply.alias.as_ref() == Some(&alias),
        "{}",
        locale.pick(
            "daemon 未确认此别名。",
            "The daemon did not confirm the alias."
        )
    );
    Ok(format!(
        "{} -> {} ({})",
        senate_core::Address::senator(&alias).in_text(),
        senate_core::Address::senator(&reply.agent).in_text(),
        reply.committee
    ))
}

/// Sets `session`'s duty on `committee` through the daemon, and says so.
pub(super) async fn set_duty(
    paths: &Paths,
    session: SessionSelector,
    committee: CommitteeId,
    duty: String,
    locale: Locale,
) -> anyhow::Result<String> {
    let cleared = senate_core::duty::normalize(&duty).is_empty();
    let posted: ipc::Posted = daemon_call(
        paths,
        &Request::Duty {
            session,
            duty,
            senator: None,
            committee: Some(committee),
            as_person: false,
            id: Some(senate_core::EventId::new()),
        },
    )
    .await?;
    let (c, seq) = (&posted.committee, posted.seq);
    Ok(match (locale, cleared) {
        (Locale::Zh, false) => format!("已在 {c} 上设置职责（seq {seq}）。"),
        (Locale::Zh, true) => format!("已在 {c} 上清除职责（seq {seq}）。"),
        (Locale::En, false) => format!("Set the duty on {c} (seq {seq})."),
        (Locale::En, true) => format!("Cleared the duty on {c} (seq {seq})."),
    })
}
