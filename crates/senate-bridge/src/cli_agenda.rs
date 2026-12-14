//! `senate agenda`: a committee's priorities (议程), and the Senate-wide
//! ones set on `office` that apply to every committee. Listing needs
//! committee access; setting or closing one directly is for a person who
//! governs the committee (the daemon asks them to confirm in person);
//! proposing one opens a proposal that sets it once the person approves.

use clap::Subcommand;
use clap_complete::engine::ArgValueCandidates;
use senate_core::api::{AgendasPage, OFFICE_COMMITTEE};
use senate_core::{
    AgendaRecord, AgendaSpec, AgendaState, CommitteeId, Locale, Name, ProposalEffect,
};

use super::cli_proposal::{BodyArgs, Draft};
use super::{
    Classified, Output, Status, cli_help, cli_locale, committee_here, completion, daemon_call,
    print_json, runtime, settings_here,
};
use crate::host::view::governance;
use crate::ipc::{Request, SessionSelector};
use crate::paths::Paths;

#[derive(Subcommand)]
pub(super) enum AgendaCmd {
    #[command(about = cli_help::locale().pick("列出全院（office）与本委员会的生效议程。", "List the Senate-wide (office) and the committee's agendas."))]
    List {
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("也列出已关闭的议程。", "Also list closed agendas."))]
        all: bool,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("直接设定议程（委员会负责人本人，需确认）。", "Set an agenda directly (who governs it, in person)."))]
    Set {
        #[arg(help = cli_help::locale().pick("议程名（如 q1）。", "The agenda's name (e.g. q1)."))]
        name: Name,
        #[arg(long, help = cli_help::locale().pick("标题（一行）。", "The title (one line)."))]
        title: String,
        #[command(flatten)]
        body: BodyArgs,
        #[arg(long, help = cli_help::locale().pick("设为已关闭。", "Set it closed."))]
        closed: bool,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("关闭一个议程，保留其标题和正文。", "Close an agenda, keeping its title and body."))]
    Close {
        #[arg(help = cli_help::locale().pick("议程名。", "The agenda's name."))]
        name: Name,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
    #[command(about = cli_help::locale().pick("提出设定议程的议案，批准后生效。", "Propose an agenda; it is set once approved."))]
    Propose {
        #[arg(help = cli_help::locale().pick("议程名（如 q1）。", "The agenda's name (e.g. q1)."))]
        name: Name,
        #[command(flatten)]
        draft: Draft,
        #[arg(long, value_name = "MD", allow_hyphen_values = true, help = cli_help::locale().pick("议程本身的 Markdown 正文。", "The agenda's own Markdown body."))]
        agenda_body: Option<String>,
        #[arg(long, help = cli_help::locale().pick("提议把议程设为已关闭。", "Propose it closed."))]
        closed: bool,
        #[arg(long, help = cli_help::locale().pick("委员会（默认：当前目录绑定的）。", "The committee (default: this directory's)."), add = ArgValueCandidates::new(completion::committees))]
        committee: Option<CommitteeId>,
        #[arg(long, help = cli_help::locale().pick("输出 JSON。", "Print JSON."))]
        json: bool,
    },
}

fn agendas(paths: &Paths, committee: &CommitteeId) -> anyhow::Result<AgendasPage> {
    runtime(false)?.block_on(daemon_call(
        paths,
        &Request::Agendas {
            session: SessionSelector::default(),
            committee: Some(committee.clone()),
        },
    ))
}

/// The Senate-wide agendas, when `committee` is not `office` itself and
/// they can be read: best effort, never an error.
pub(super) fn office_agendas(paths: &Paths, committee: &CommitteeId) -> Option<AgendasPage> {
    let office = CommitteeId::new(OFFICE_COMMITTEE).ok()?;
    if *committee == office {
        return None;
    }
    agendas(paths, &office).ok()
}

fn spec(name: Name, title: String, body: String, closed: bool) -> anyhow::Result<AgendaSpec> {
    let spec = AgendaSpec {
        name,
        title: title.trim().to_owned(),
        state: if closed {
            AgendaState::Closed
        } else {
            AgendaState::Active
        },
        body,
    };
    spec.validate()
        .map_err(|e| Classified::error(Status::Usage, e))?;
    Ok(spec)
}

/// The office agendas (active ones), then the committee's.
pub(super) fn render(
    page: &AgendasPage,
    office: Option<&AgendasPage>,
    all: bool,
    l: Locale,
) -> String {
    let keep = |agendas: &[AgendaRecord]| -> Vec<AgendaRecord> {
        agendas
            .iter()
            .filter(|a| all || a.state == AgendaState::Active)
            .cloned()
            .collect()
    };
    let mut out = String::new();
    if let Some(office) = office {
        let shown = keep(&office.agendas);
        if !shown.is_empty() {
            out.push_str(&governance::agendas_markdown(
                l.pick("全院议程 (office)", "Senate Agenda (office)"),
                &shown,
                l,
            ));
            out.push('\n');
        }
    }
    out.push_str(&governance::agendas_markdown(
        &l.pick(
            format!("{} 的议程", page.committee),
            format!("Agenda of {}", page.committee),
        ),
        &keep(&page.agendas),
        l,
    ));
    out
}

fn put(committee: CommitteeId, spec: AgendaSpec, json: bool, output: Output) -> anyhow::Result<()> {
    let (paths, _) = settings_here();
    let l = cli_locale();
    let record: AgendaRecord = runtime(false)?.block_on(daemon_call(
        &paths,
        &Request::AgendaPut {
            committee: committee.clone(),
            name: spec.name,
            title: spec.title,
            state: spec.state,
            body: spec.body,
        },
    ))?;
    if json {
        return print_json(&record);
    }
    let state = match record.state {
        AgendaState::Active => l.pick("生效", "active"),
        AgendaState::Closed => l.pick("已关闭", "closed"),
    };
    output.print(&l.pick(
        format!(
            "{committee} 的议程 `{}` 现为{state}：{}（seq {}）",
            record.name, record.title, record.seq
        ),
        format!(
            "Agenda `{}` of {committee} is {state}: {} (seq {})",
            record.name, record.title, record.seq
        ),
    ));
    Ok(())
}

pub(super) fn run(command: AgendaCmd, output: Output) -> anyhow::Result<()> {
    let l = cli_locale();
    let (paths, _) = settings_here();
    match command {
        AgendaCmd::List {
            committee,
            all,
            json,
        } => {
            let committee = runtime(false)?.block_on(committee_here(committee))?;
            let page = agendas(&paths, &committee)?;
            let office = office_agendas(&paths, &committee);
            if json {
                return print_json(&serde_json::json!({
                    "committee": page,
                    "office": office,
                }));
            }
            output.print(&render(&page, office.as_ref(), all, l));
            Ok(())
        }
        AgendaCmd::Set {
            name,
            title,
            body,
            closed,
            committee,
            json,
        } => {
            let committee = runtime(false)?.block_on(committee_here(committee))?;
            let spec = spec(name, title, body.read()?.unwrap_or_default(), closed)?;
            put(committee, spec, json, output)
        }
        AgendaCmd::Close {
            name,
            committee,
            json,
        } => {
            let committee = runtime(false)?.block_on(committee_here(committee))?;
            let page = agendas(&paths, &committee)?;
            let Some(current) = page.agendas.into_iter().find(|a| a.name == name) else {
                return Err(Classified::error(
                    Status::NotFound,
                    l.pick(
                        format!("{committee} 上没有议程 `{name}`。"),
                        format!("There is no agenda `{name}` on {committee}."),
                    ),
                ));
            };
            let spec = spec(current.name, current.title, current.body, true)?;
            put(committee, spec, json, output)
        }
        AgendaCmd::Propose {
            name,
            draft,
            agenda_body,
            closed,
            committee,
            json,
        } => {
            let spec = spec(
                name,
                draft.title.clone(),
                agenda_body.unwrap_or_default(),
                closed,
            )?;
            let (payload, body) = draft.payload(ProposalEffect::Agenda { spec })?;
            super::cli_proposal::submit(committee, None, payload, body, json, output)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    fn parse(args: &[&str]) -> AgendaCmd {
        match super::super::Cli::try_parse_from(args).unwrap().command {
            Some(super::super::Cmd::Agenda { command }) => command,
            _ => panic!("not an agenda command"),
        }
    }

    fn record(name: &str, state: AgendaState) -> AgendaRecord {
        AgendaRecord::new(
            AgendaSpec {
                name: Name::new(name).unwrap(),
                title: format!("T {name}"),
                state,
                body: "First line".into(),
            },
            Name::new("wendell").unwrap(),
            None,
        )
    }

    #[test]
    fn the_subcommands_parse() {
        assert!(matches!(
            parse(&["senate", "agenda", "list", "--all"]),
            AgendaCmd::List { all: true, .. }
        ));
        let AgendaCmd::Set { name, closed, .. } = parse(&[
            "senate", "agenda", "set", "q1", "--title", "Ship", "--closed",
        ]) else {
            panic!()
        };
        assert_eq!((name.as_str(), closed), ("q1", true));
        assert!(matches!(
            parse(&["senate", "agenda", "close", "q1"]),
            AgendaCmd::Close { .. }
        ));
        let AgendaCmd::Propose {
            draft, agenda_body, ..
        } = parse(&[
            "senate",
            "agenda",
            "propose",
            "q1",
            "--title",
            "Ship M2",
            "--resolution",
            "Set it",
            "--agenda-body",
            "- governance",
            "--body",
            "why",
        ])
        else {
            panic!()
        };
        assert_eq!(agenda_body.as_deref(), Some("- governance"));
        let (payload, body) = draft
            .payload(ProposalEffect::Agenda {
                spec: spec(
                    Name::new("q1").unwrap(),
                    "Ship M2".into(),
                    String::new(),
                    false,
                )
                .unwrap(),
            })
            .unwrap();
        assert_eq!(payload.effect.kind(), "agenda");
        assert_eq!(body, "why");
    }

    #[test]
    fn office_agendas_come_first_and_closed_ones_only_with_all() {
        let page = AgendasPage {
            committee: CommitteeId::new("senate").unwrap(),
            agendas: vec![
                record("m2", AgendaState::Active),
                record("m1", AgendaState::Closed),
            ],
        };
        let office = AgendasPage {
            committee: CommitteeId::new("office").unwrap(),
            agendas: vec![record("q1", AgendaState::Active)],
        };
        let en = render(&page, Some(&office), false, Locale::En);
        let senate_wide = en.find("## Senate Agenda (office)").unwrap();
        let own = en.find("## Agenda of senate").unwrap();
        assert!(senate_wide < own, "{en}");
        assert!(en.contains("**T q1** (`q1`, active)"), "{en}");
        assert!(!en.contains("m1"), "{en}");
        let all = render(&page, Some(&office), true, Locale::En);
        assert!(all.contains("**T m1** (`m1`, closed)"), "{all}");
        let zh = render(&page, None, false, Locale::Zh);
        assert!(zh.starts_with("## senate 的议程"), "{zh}");
        assert!(
            spec(
                Name::new("q1").unwrap(),
                "two\nlines".into(),
                String::new(),
                false
            )
            .is_err()
        );
    }
}
