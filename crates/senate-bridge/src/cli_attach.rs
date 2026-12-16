//! `senate attach`, `senate watch`, and interactive session pickers.

use std::sync::Arc;

use super::*;
use crate::host::view::{
    OverlayAnchor, SecretaryBridge, SecretaryCall, SecretaryOptions, SecretaryPrompt,
    SecretaryThread, SecretaryUpdate, WatchOptions,
};
use crate::sessions::sidebar_order_key;
use senate_core::{
    Address, ConferenceDetail, ConferenceId, ConferenceList, Kind, PostConferenceEventResponse,
    StatusPayload, is_provisional,
};
use tokio::sync::mpsc::UnboundedSender;

#[derive(clap::Args)]
pub(super) struct WatchArgs {
    #[arg(long, help = cli_help::locale().pick("显示已停止的会话。", "Include stopped sessions."))]
    all: bool,
    #[arg(long, add = ArgValueCandidates::new(completion::committees),
          help = cli_help::locale().pick("仅查看这些委员会（可重复）。", "Limit committees (repeatable)."))]
    committee: Vec<CommitteeId>,
    #[arg(long, add = ArgValueCandidates::new(remote_cli::complete_machines),
          help = cli_help::locale().pick("查看已配对机器上的会话（默认 [remote] default_machine）。", "Watch sessions on a paired machine (default: [remote] default_machine)."))]
    machine: Option<Name>,
    #[arg(long, conflicts_with = "machine",
          help = cli_help::locale().pick("查看本机会话，忽略 [remote] default_machine。", "Watch this machine's sessions, ignoring [remote] default_machine."))]
    local: bool,
}

fn pending_request(
    approvals: Option<&ipc::ApprovalsReply>,
    session: &str,
) -> Option<crate::host::view::Approval> {
    use crate::host_approval::tool_label;
    let a = approvals?
        .approvals
        .iter()
        .find(|a| a.session_id == session)?;
    let mut summary = tool_label(
        a.command
            .as_deref()
            .filter(|c| !c.is_empty())
            .unwrap_or(&a.summary),
    );
    if let Some(cwd) = &a.cwd {
        summary.push_str(&format!(" · cwd {}", tool_label(cwd)));
    }
    if !a.files.is_empty() {
        let files = a
            .files
            .iter()
            .map(|file| tool_label(file))
            .collect::<Vec<_>>();
        summary.push_str(&format!(" · {}", files.join(", ")));
    }
    if let Some(reason) = &a.reason {
        summary.push_str(&format!(" · {}", tool_label(reason)));
    }
    Some(crate::host::view::Approval::Request {
        id: a.id.clone(),
        summary,
    })
}

fn hosted_prompt(row: &ipc::SessionRow) -> Option<crate::host::view::Approval> {
    row.prompt
        .clone()
        .filter(|_| row.is_running())
        .map(crate::host::view::Approval::Hosted)
}

pub(super) fn watch_tiles(
    mut rows: Vec<ipc::SessionRow>,
    desk: &[SenatorName],
    approvals: Option<&ipc::ApprovalsReply>,
    committees: &[CommitteeId],
    verbose: bool,
) -> Vec<crate::host::view::Session> {
    use crate::daemon::default_secretary::{ALIAS, COMMITTEE};
    use crate::host::view::{Session, State};
    rows.retain(|row| row.committee.is_some());
    // Pin the designated office seat, or the first locally hosted desk worker.
    let pinned = rows
        .iter()
        .find(|row| {
            desk.contains(&row.primary)
                && row
                    .committee
                    .as_ref()
                    .is_some_and(|c| c.as_str() == COMMITTEE)
                && row.alias.as_ref().is_some_and(|a| a.as_str() == ALIAS)
        })
        .or_else(|| {
            desk.iter()
                .find_map(|name| rows.iter().find(|r| &r.primary == name))
        })
        .map(|row| row.session_id.clone());
    rows.retain(|row| {
        Some(&row.session_id) == pinned.as_ref()
            || committees.is_empty()
            || row
                .committee
                .as_ref()
                .is_some_and(|c| committees.contains(c))
    });
    let mut tiles: Vec<_> = rows
        .into_iter()
        .map(|row| {
            let state = if let Some(phase) = row.hibernation {
                State::Sleep(phase)
            } else if row.paused {
                State::Paused
            } else if !row.is_running() {
                State::Stopped
            } else if row.working || row.delivery.activity == Some(ipc::SessionActivity::Active) {
                State::Working
            } else if row.delivery.activity == Some(ipc::SessionActivity::Idle) {
                State::Idle
            } else {
                State::Running
            };
            let approval =
                pending_request(approvals, &row.session_id).or_else(|| hosted_prompt(&row));
            let label = row.label();
            let name = if !verbose && row.alias.is_some() {
                label.clone()
            } else {
                row.display_name(verbose)
            };
            let chair = if row.chair { "♛ " } else { "" };
            Session {
                started_at: row.sidebar_started_at(),
                title: format!(
                    "{chair}{name} · {} · {}",
                    row.runtime.as_str(),
                    row.model.label()
                ),
                attention_tier: row.attention_tier,
                attention_since: row.attention_since,
                alias: label,
                pinned: pinned.as_ref() == Some(&row.session_id),
                attached: row.is_running() && row.attached,
                secretary: desk.contains(&row.primary),
                primary: row.primary.to_string(),
                committee: row.committee.map(|c| c.to_string()).unwrap_or_default(),
                runtime: row.runtime.as_str().into(),
                state,
                chair: row.chair,
                approval,
                key: row.session_id,
                tty: row.tty,
            }
        })
        .collect();
    sort_watch_tiles(&mut tiles);
    tiles
}

pub(super) fn local_watch_tiles(
    inventory: ipc::SessionsReply,
    desk: &[SenatorName],
    approvals: Option<ipc::ApprovalsReply>,
    committees: &[CommitteeId],
    verbose: bool,
) -> Vec<crate::host::view::Session> {
    use crate::host::view::{Session, State};

    let mut tiles = watch_tiles(
        inventory.rows,
        desk,
        approvals.as_ref(),
        committees,
        verbose,
    );
    tiles.extend(inventory.local_rows.into_iter().filter_map(|row| {
        // Only show native sessions that belong to a Senate committee; omit
        // un-senated local sessions.
        let committee = row.committee.as_ref()?;
        if !committees.is_empty() && !committees.contains(committee) {
            return None;
        }
        let alias = match &row.alias {
            Some(alias) => format!("{committee}::{alias}"),
            None => row.primary.to_string(),
        };
        let name = if verbose {
            row.primary.to_string()
        } else if row.alias.is_some() {
            alias.clone()
        } else {
            row.shown_name.unwrap_or_else(|| alias.clone())
        };
        let state = if row.working || row.delivery.activity == Some(ipc::SessionActivity::Active) {
            State::Working
        } else if row.delivery.activity == Some(ipc::SessionActivity::Idle) {
            State::Idle
        } else {
            State::Running
        };
        let chair = if row.chair { "♛ " } else { "" };
        Some(Session {
            started_at: row.started_at,
            attention_tier: row.attention_tier,
            attention_since: row.attention_since,
            approval: pending_request(approvals.as_ref(), &row.session_id),
            key: row.session_id,
            alias,
            title: format!("{chair}{name} · {}", row.runtime.as_str()),
            state,
            committee: committee.to_string(),
            primary: row.primary.to_string(),
            runtime: row.runtime.as_str().into(),
            chair: row.chair,
            secretary: desk.contains(&row.primary),
            ..Session::default()
        })
    }));
    sort_watch_tiles(&mut tiles);
    tiles
}

pub(super) fn filter_private_tiles(
    tiles: &mut Vec<crate::host::view::Session>,
    private_committees: &[CommitteeId],
    hide_private: bool,
) {
    if !hide_private || private_committees.is_empty() {
        return;
    }
    tiles.retain(|tile| {
        !private_committees
            .iter()
            .any(|committee| committee.as_str() == tile.committee)
    });
}

fn sort_watch_tiles(tiles: &mut [crate::host::view::Session]) {
    tiles.sort_by(|a, b| {
        a.committee.cmp(&b.committee).then_with(|| {
            sidebar_order_key(a.started_at, &a.key).cmp(&sidebar_order_key(b.started_at, &b.key))
        })
    });
}

#[test]
fn watch_tiles_group_each_committee_in_spawn_order() {
    let row = |committee: &str, alias: &str, chair: bool| {
        serde_json::from_value::<crate::ipc::SessionRow>(serde_json::json!({
            "host_id": senate_core::EventId::new(),
            "session_id": format!("session-{committee}-{alias}"),
            "primary": alias,
            "alias": alias,
            "committee": committee,
            "chair": chair,
            "spawned_at": if alias == "builder" { "2026-01-01T00:00:00Z" } else { "2026-01-02T00:00:00Z" },
            "runtime": "claude",
            "state": "running",
            "dir": "/fixture",
            "tty": "/fixture/tty"
        }))
        .expect("hosted session row")
    };
    let tiles = watch_tiles(
        vec![
            row("west", "builder", false),
            row("east", "builder", false),
            row("west", "lead", true),
            row("east", "lead", true),
        ],
        &[],
        None,
        &[],
        false,
    );
    let labels: Vec<_> = tiles.iter().map(|tile| tile.alias.as_str()).collect();
    assert_eq!(
        labels,
        ["east::builder", "east::lead", "west::builder", "west::lead"]
    );
    assert_eq!(tiles[0].title, "east::builder · claude · default");
    assert_eq!(tiles[1].title, "♛ east::lead · claude · default");
    assert!(tiles[3].title.starts_with("♛ "));

    let mut secretary = row("office", "secretary", false);
    secretary.state = ipc::HostState::Stopped;
    let desk = [secretary.primary.clone()];
    let committee = [CommitteeId::new("west").unwrap()];
    let rows = vec![secretary, row("west", "lead", true)];
    let tiles = watch_tiles(rows.clone(), &desk, None, &committee, false);
    assert!(
        tiles
            .iter()
            .any(|s| s.secretary && s.pinned && s.state == crate::host::view::State::Stopped)
    );
    let no_appointment = watch_tiles(rows, &[], None, &committee, false);
    assert_eq!(no_appointment.len(), 1);
    assert!(!no_appointment[0].pinned);
    // `--committee west` leaves the other committees out.
    let west = [CommitteeId::new("west").expect("committee")];
    let only: Vec<_> = watch_tiles(
        vec![
            row("west", "builder", false),
            row("east", "builder", false),
            row("west", "lead", true),
        ],
        &[],
        None,
        &west,
        false,
    )
    .into_iter()
    .map(|tile| tile.alias)
    .collect();
    assert_eq!(only, ["west::builder", "west::lead"]);
}

#[test]
fn watch_surfaces_running_screen_prompts_and_matches_requests_by_session() {
    use crate::host::view::Approval;
    let row = |state: &str| {
        serde_json::json!({
            "host_id": senate_core::EventId::new(),
            "session_id": state, "primary": state, "alias": state,
            "committee": "west", "chair": false, "runtime": "claude",
            "state": state, "dir": "/fixture", "tty": "/fixture/tty",
            "prompt": {"screen":true, "since":chrono::Utc::now()}
        })
    };
    let inventory: ipc::SessionsReply = serde_json::from_value(serde_json::json!({
        "rows":[row("running"),row("stopped")],
        "local_rows":[{
            "session_id":"native", "primary":"agy-native", "committee":"west",
            "chair":false, "runtime":"agy", "dir":"/fixture", "working":true,
            "last_activity":chrono::Utc::now()
        }],
        "orphans":[]
    }))
    .unwrap();
    let approvals: ipc::ApprovalsReply = serde_json::from_value(serde_json::json!({
        "approvals":[{
            "id":"native:42", "session_id":"native", "kind":"command",
            "method":"item/commandExecution/requestApproval", "summary":"run",
            "command":"cargo fmt\u{1b}", "cwd":"/repo", "reason":"format\ncode",
            "files":["src/lib.rs"], "params":{}, "received_at":chrono::Utc::now()
        }]
    }))
    .unwrap();
    let tiles = local_watch_tiles(inventory, &[], Some(approvals), &[], false);
    let approval = |key: &str| {
        tiles
            .iter()
            .find(|t| t.key == key)
            .unwrap()
            .approval
            .as_ref()
    };
    assert!(approval("running").is_some_and(Approval::is_screen_only));
    assert!(approval("stopped").is_none());
    let Some(Approval::Request { id, summary }) = approval("native") else {
        panic!("missing native request")
    };
    assert_eq!(id, "native:42");
    assert!(!summary.chars().any(char::is_control));
    for part in ["cargo fmt", "/repo", "format code", "src/lib.rs"] {
        assert!(summary.contains(part));
    }
}

#[test]
fn local_watch_lists_native_sessions_under_their_own_committee() {
    let inventory: ipc::SessionsReply = serde_json::from_value(serde_json::json!({
        "rows": [],
        "local_rows": [{
            "session_id": "native-1", "primary": "agy-native", "alias": "lead",
            "committee": "west", "chair": true, "shown_name": "lead",
            "runtime": "agy", "dir": "/fixture", "working": true, "last_activity": chrono::Utc::now()
        }, {
            "session_id": "native-unbound", "primary": "agy-unbound", "alias": null,
            "committee": null, "chair": false, "shown_name": null,
            "runtime": "agy", "dir": "/elsewhere", "working": false, "last_activity": chrono::Utc::now()
        }],
        "orphans": []
    })).unwrap();
    let west = CommitteeId::new("west").unwrap();
    let east = CommitteeId::new("east").unwrap();
    let tiles = local_watch_tiles(
        inventory.clone(),
        &[],
        None,
        std::slice::from_ref(&west),
        false,
    );
    let session = &tiles[0];
    assert_eq!(session.alias, "west::lead");
    assert_eq!(session.title, "♛ west::lead · agy");
    assert_eq!(session.primary, "agy-native");
    assert_eq!(session.committee, "west");
    assert!(session.chair && session.tty.as_os_str().is_empty());
    assert_eq!(session.state, crate::host::view::State::Working);
    let all = local_watch_tiles(inventory.clone(), &[], None, &[], false);
    assert_eq!(all.len(), 1, "un-senated native sessions must be omitted");
    assert_eq!(all[0].primary, "agy-native");
    assert!(local_watch_tiles(inventory, &[], None, &[east], false).is_empty());

    let mut filtered = all.clone();
    filter_private_tiles(&mut filtered, std::slice::from_ref(&west), false);
    assert_eq!(filtered.len(), 1);
    filter_private_tiles(&mut filtered, std::slice::from_ref(&west), true);
    assert!(filtered.is_empty());
}

#[test]
fn watch_omits_unbound_hosted_sessions_even_if_listed_on_the_desk() {
    use crate::test_support::row;

    let mut unbound = row("codex-unbound", None, ipc::HostState::Running);
    unbound.committee = None;
    let bound = row("codex-bound", None, ipc::HostState::Running);
    let bound_key = bound.session_id.clone();
    let desk = [unbound.primary.clone(), bound.primary.clone()];
    let tiles = watch_tiles(vec![unbound, bound], &desk, None, &[], false);
    assert_eq!(tiles.len(), 1);
    assert_eq!(tiles[0].key, bound_key);
    assert!(tiles[0].pinned);
}

#[test]
fn watch_inventory_preserves_paused_and_stopped_for_live_filtering() {
    let row = |alias: &str, state: &str, paused: bool| {
        serde_json::from_value::<crate::ipc::SessionRow>(serde_json::json!({
            "host_id": senate_core::EventId::new(),
            "session_id": format!("session-{alias}"),
            "primary": alias,
            "alias": alias,
            "committee": "west",
            "runtime": "claude",
            "state": state,
            "paused": paused,
            "dir": "/fixture",
            "tty": "/fixture/tty"
        }))
        .expect("hosted session row")
    };
    let rows = || {
        vec![
            row("running", "running", false),
            row("paused", "stopped", true),
            row("stopped", "stopped", false),
        ]
    };
    let tiles = watch_tiles(rows(), &[], None, &[], false);
    assert_eq!(
        tiles.iter().map(|s| s.state).collect::<Vec<_>>(),
        [
            crate::host::view::State::Paused,
            crate::host::view::State::Running,
            crate::host::view::State::Stopped
        ]
    );
}

/// Return the picker choice's native session, including paused and stopped rows.
pub(super) fn pick_attach_session() -> anyhow::Result<Option<ipc::AttachTarget>> {
    let paths = Paths::from_env()?;
    let rt = runtime(false)?;
    let reply = rt.block_on(attach_choices(&paths))?;
    anyhow::ensure!(
        !reply.rows.is_empty(),
        "{}",
        cli_locale().pick(
            "没有托管会话；用 `senate spawn` 启动一个。",
            "no hosted sessions; use senate spawn to start one",
        )
    );
    require_picker_terminal("senate attach", &reply.rows, false)?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let chosen = rt.block_on(crate::host::pick_in(
        &session_choices(&reply.rows, locale),
        locale.pick("要连接到哪个会话？", "Attach to which session?"),
        locale,
    ))?;
    Ok(chosen
        .and_then(|primary| reply.rows.into_iter().find(|row| row.primary == primary))
        .map(|row| ipc::AttachTarget::Session {
            session_id: row.session_id,
        }))
}

pub(super) async fn attach_choices(paths: &Paths) -> anyhow::Result<ipc::SessionsReply> {
    Ok(ipc::request(
        &paths.socket(),
        &Request::AttachChoices,
        Duration::from_secs(1),
        Duration::from_secs(2),
    )
    .await?)
}

/// `senate attach` refused: another terminal holds the session. It names
/// that terminal (its device, and when someone last typed in it), says the
/// terminal now rings and flashes its title, and what to do.
fn attached_elsewhere(
    name: &str,
    tty: Option<&str>,
    typed_secs_ago: Option<u64>,
    locale: Locale,
) -> String {
    let device = tty.map(|t| t.trim_start_matches("/dev/").to_owned());
    let typed = typed_secs_ago.map(crate::sessions::short);
    let details = match (device, typed, locale) {
        (Some(d), Some(t), Locale::Zh) => format!("（{d}，{t}前有人输入）"),
        (Some(d), Some(t), Locale::En) => format!(" ({d}, last typed {t} ago)"),
        (Some(d), None, Locale::Zh) => format!("（{d}）"),
        (Some(d), None, Locale::En) => format!(" ({d})"),
        (None, Some(t), Locale::Zh) => format!("（{t}前有人输入）"),
        (None, Some(t), Locale::En) => format!(" (last typed {t} ago)"),
        (None, None, _) => String::new(),
    };
    match locale {
        Locale::Zh => format!(
            "{name} 已经在另一个终端里打开{details}；那个终端现在会响铃，标题闪烁「Senate: this terminal」。在那里按 Ctrl-] 断开；或用 `senate attach {name} --read-only` 在这里旁观，不打扰它；或用 `senate attach {name} --takeover` 把它从那个终端接管过来。"
        ),
        Locale::En => format!(
            "{name} is already attached in another terminal{details}; that terminal now rings and shows \
             \"Senate: this terminal\" in its title. Detach it there with Ctrl-], watch it here without \
             disturbing it with `senate attach {name} --read-only`, or take it over from that terminal \
             with `senate attach {name} --takeover`."
        ),
    }
}

/// `senate attach` ended because another terminal took the session with
/// `--takeover`; `tty` is the one that has it now, when known.
fn taken_over(name: &str, tty: Option<&str>, locale: Locale) -> String {
    let device = tty.map(|t| t.trim_start_matches("/dev/"));
    match (device, locale) {
        (Some(d), Locale::Zh) => format!(
            "另一个终端（{d}）接管了 {name}，这里已断开。要拿回来：`senate attach {name} --takeover`。"
        ),
        (None, Locale::Zh) => format!(
            "另一个终端接管了 {name}，这里已断开。要拿回来：`senate attach {name} --takeover`。"
        ),
        (Some(d), Locale::En) => format!(
            "Another terminal ({d}) took over {name}; this one is detached. \
             Take it back with `senate attach {name} --takeover`."
        ),
        (None, Locale::En) => format!(
            "Another terminal took over {name}; this one is detached. \
             Take it back with `senate attach {name} --takeover`."
        ),
    }
}

/// `--takeover` is for this machine's sessions: a paired machine's relay
/// cannot take an attachment from a terminal there.
fn refuse_remote_takeover(takeover: bool, machine: &Name, locale: Locale) -> anyhow::Result<()> {
    anyhow::ensure!(
        !takeover,
        "{}",
        match locale {
            Locale::Zh => format!(
                "--takeover 只能用于本机的会话；这个会话在 {machine} 上。请在那里按 Ctrl-] 断开另一个终端，或用 --read-only 旁观。"
            ),
            Locale::En => format!(
                "--takeover works on this machine's sessions; this one runs on {machine}. Detach the \
                 other terminal there with Ctrl-], or watch with --read-only."
            ),
        }
    );
    Ok(())
}

/// The picker's lines for `rows`, each named as `senate session list` names
/// it (its alias, or the short senator name), its committee leading the
/// rest of the line.
pub(super) fn session_choices(
    rows: &[ipc::SessionRow],
    locale: Locale,
) -> Vec<crate::host::Choice> {
    rows.iter()
        .map(|row| {
            let mut choice = crate::host::Choice::of_row_in(row, locale);
            choice.label = row.display_name(false);
            if let Some(committee) = &row.committee
                && !choice.label.contains("::")
            {
                choice.detail = format!("{committee} · {}", choice.detail);
            }
            choice
        })
        .collect()
}

/// `--attach` on spawn, restore or replace: refused before anything starts
/// when there is no terminal to attach, saying how to open it later.
pub(super) fn require_attach_terminal() -> anyhow::Result<()> {
    anyhow::ensure!(
        on_a_terminal(),
        "{}",
        cli_locale().pick(
            "--attach 需要 stdin 和 stdout 都是终端。去掉 --attach，之后在终端里用 `senate attach <名字>` 打开它。",
            "--attach needs a terminal on stdin and stdout. Leave it out, then open the session \
             from a terminal with `senate attach <name>`.",
        )
    );
    Ok(())
}

/// Before a list to choose from: without a terminal, say which sessions
/// `command` could take and how to name one.
pub(super) fn require_picker_terminal(
    command: &str,
    rows: &[ipc::SessionRow],
    all_flag: bool,
) -> anyhow::Result<()> {
    if on_a_terminal() {
        return Ok(());
    }
    anyhow::bail!("{}", picker_refusal(command, rows, all_flag, cli_locale()))
}

fn picker_refusal(
    command: &str,
    rows: &[ipc::SessionRow],
    all_flag: bool,
    locale: Locale,
) -> String {
    let names: Vec<String> = rows.iter().map(|row| row.display_name(false)).collect();
    let example = names.first().map_or("<name>", String::as_str);
    let all = if all_flag {
        locale.pick("（或 --all）", " (or --all)")
    } else {
        ""
    };
    let list = names.join(", ");
    match locale {
        Locale::Zh => format!(
            "不给名字时，`{command}` 在终端里列出会话供选择，而这里没有终端。请写出名字：`{command} {example}`{all}。可选：{list}。"
        ),
        Locale::En => format!(
            "Without a name, `{command}` lets you choose from a list, which needs a terminal. \
             Name one instead: `{command} {example}`{all}. To choose from: {list}."
        ),
    }
}

pub(super) async fn attach_launched(
    paths: &Paths,
    session_id: String,
    label: &str,
) -> anyhow::Result<()> {
    let info: ipc::AttachInfo = daemon_call(
        paths,
        &Request::AttachInfo {
            target: ipc::AttachTarget::Session { session_id },
        },
    )
    .await?;
    let tty = info
        .tty
        .context("the session launched but its terminal is no longer running")?;
    crate::host::attach(&tty, paths, label).await
}

pub(super) async fn attach_target(
    paths: &Paths,
    target: ipc::AttachTarget,
    label: Option<String>,
    read_only: bool,
) -> anyhow::Result<()> {
    attach_where_hosted(paths, target, label, read_only, false, None).await
}

/// Attach on the machine `found` names, saying so first.
async fn attach_elsewhere(
    paths: &Paths,
    found: machine_route::Found,
    selector: remote_cli::AttachSelector,
    read_only: bool,
    takeover: bool,
) -> anyhow::Result<()> {
    use remote_cli::AttachSelector;
    refuse_remote_takeover(
        takeover,
        &found.route.via,
        BridgeConfig::locale_at(&paths.config()),
    )?;
    eprintln!(
        "{}",
        found.route.notice(BridgeConfig::locale_at(&paths.config()))
    );
    // Its ID there names it exactly, whichever machine relays.
    let selector = found.session.map_or(selector, AttachSelector::Name);
    remote_cli::attach(paths, &found.route.via, selector, read_only).await
}

/// What became of a session sought on another machine of this machine's
/// cluster.
enum Relayed {
    /// Opened through this machine's daemon, and used to the end.
    Done(anyhow::Result<()>),
    /// It runs on another machine, but this machine's daemon did not open
    /// it: one from before it relayed terminals, or one that refused.
    NotOpened(anyhow::Error),
    /// The daemon lists it on no single other machine.
    NotListed,
}

/// `target` on another machine of this machine's cluster (a compute node
/// of this control plane, or this compute node's control plane or a
/// sibling node), opened through this machine's daemon, which relays it
/// over the cluster's own links: no pairing of this machine with that one
/// is needed.
async fn attach_through_cluster(
    paths: &Paths,
    target: machine_route::Target<'_>,
    read_only: bool,
    takeover: bool,
) -> anyhow::Result<Relayed> {
    let locale = BridgeConfig::locale_at(&paths.config());
    let rows = ipc::request::<ipc::SessionsReply>(
        &paths.socket(),
        &Request::Sessions,
        Duration::from_secs(1),
        Duration::from_secs(8),
    )
    .await
    .map(|reply| reply.rows)
    .unwrap_or_default();
    let hosted: Vec<machine_route::Hosted> = rows.iter().map(machine_route::Hosted::from).collect();
    let here = crate::remote::local_machine_name(paths);
    let machine_route::Location::Remote {
        machine,
        session: Some(session_id),
        via: None,
    } = machine_route::locate(&hosted, &here, target)
    else {
        return Ok(Relayed::NotListed);
    };
    refuse_remote_takeover(takeover, &Name::new(&machine)?, locale)?;
    if !read_only {
        super::require_attach_terminal()?;
    }
    eprintln!(
        "{}",
        locale.pick(
            format!("正在连接到 {machine}…"),
            format!("Connecting to {machine}…")
        )
    );
    let socket = paths.socket();
    let opened = async {
        ipc::IpcClient::connect(&socket, Duration::from_secs(1))
            .await?
            .session_terminal(session_id.clone(), !read_only, false)
            .await
    }
    .await;
    let stream = match opened {
        Ok(stream) => stream,
        Err(error) => return Ok(Relayed::NotOpened(error.into())),
    };
    let row = rows.iter().find(|row| row.session_id == session_id);
    if read_only {
        // The viewer opens its own watch: this one only proved the daemon
        // serves it.
        drop(stream);
        let session = relayed_tile(row, &session_id);
        return Ok(Relayed::Done(
            crate::host::view::watch_through_daemon(paths, session).await,
        ));
    }
    let label = row.map_or_else(
        || format!("{machine} · {session_id}"),
        |row| format!("{machine} · {} · {}", row.label(), row.runtime.as_str()),
    );
    use crate::host::diagnostics::{AttemptId, Trace};
    let trace = Trace::new(paths, AttemptId::new(), "client");
    Ok(Relayed::Done(
        crate::host::attach_through_daemon(&socket, session_id, stream, &label, trace).await,
    ))
}

/// The viewer's tile for session `session_id` on another machine, as this
/// machine's daemon lists it (`row`).
fn relayed_tile(row: Option<&ipc::SessionRow>, session_id: &str) -> crate::host::view::Session {
    let alias = row.map_or_else(|| session_id.to_owned(), ipc::SessionRow::label);
    let title = row.map_or_else(
        || alias.clone(),
        |row| {
            let chair = if row.chair { "♛ " } else { "" };
            format!(
                "{chair}{alias} · {} · {}",
                row.runtime.as_str(),
                row.model.label()
            )
        },
    );
    crate::host::view::Session {
        title,
        key: session_id.to_owned(),
        primary: row.map(|row| row.primary.to_string()).unwrap_or_default(),
        alias,
        approval: row.and_then(hosted_prompt),
        chair: row.is_some_and(|row| row.chair),
        committee: row
            .and_then(|row| row.committee.as_ref())
            .map(ToString::to_string)
            .unwrap_or_default(),
        ..Default::default()
    }
}

/// `target` (written `written`) on another machine: through this machine's
/// daemon when it lists it, else dialled on a paired machine. `false`:
/// no other machine has it.
async fn attach_on_another_machine(
    paths: &Paths,
    written: &str,
    target: machine_route::Target<'_>,
    selector: remote_cli::AttachSelector,
    (read_only, takeover): (bool, bool),
) -> anyhow::Result<bool> {
    let not_opened = match attach_through_cluster(paths, target, read_only, takeover).await? {
        Relayed::Done(result) => return result.map(|()| true),
        Relayed::NotOpened(error) => Some(error),
        Relayed::NotListed => None,
    };
    match (
        machine_route::find(paths, written, target).await,
        not_opened,
    ) {
        (Ok(Some(found)), _) => attach_elsewhere(paths, found, selector, read_only, takeover)
            .await
            .map(|()| true),
        (_, Some(error)) => {
            let locale = BridgeConfig::locale_at(&paths.config());
            Err(error.context(locale.pick(
                format!("本机守护进程无法打开 {written} 的终端"),
                format!("this machine's daemon could not open {written}'s terminal"),
            )))
        }
        (Err(error), None) => Err(error),
        (Ok(None), None) => Ok(false),
    }
}

/// [`attach_target`]; with `written` (the name as the person wrote it),
/// a session this machine does not have is looked for on the others and
/// opened where it runs.
async fn attach_where_hosted(
    paths: &Paths,
    target: ipc::AttachTarget,
    label: Option<String>,
    read_only: bool,
    takeover: bool,
    written: Option<&str>,
) -> anyhow::Result<()> {
    use crate::host::diagnostics::{AttemptId, Trace};
    use std::io::Write as _;
    let trace = Trace::new(paths, AttemptId::new(), "client");
    let selector = match &target {
        ipc::AttachTarget::Senator { senator } => senator.to_string(),
        ipc::AttachTarget::Session { session_id } => session_id.clone(),
    };
    let info = ipc::request::<ipc::AttachInfo>(
        &paths.socket(),
        &Request::AttachInfo { target },
        Duration::from_secs(1),
        Duration::from_secs(6),
    )
    .await;
    let info = match info {
        Ok(info) => info,
        Err(error) => {
            // Not here: the machine that hosts it, if one does.
            if let Some(written) = written {
                let target = machine_route::Target::Named(&selector);
                let named = remote_cli::AttachSelector::Name(selector.clone());
                let modes = (read_only, takeover);
                if attach_on_another_machine(paths, written, target, named, modes).await? {
                    return Ok(());
                }
            }
            if !read_only {
                let category = match error {
                    ipc::ClientError::Connect { .. } => "daemon_unreachable",
                    ipc::ClientError::Timeout => "target_lookup_timeout",
                    _ => "target_lookup_failed",
                };
                trace.event(
                    "failed",
                    serde_json::json!({"category": category, "stage": "target_lookup"}),
                );
            }
            return Err(error).with_context(|| format!("look up terminal for {selector}"));
        }
    };
    let label = label.unwrap_or_else(|| info.primary.to_string());
    if let Some(tty) = info.tty {
        if read_only {
            let row = ipc::request::<ipc::SessionsReply>(
                &paths.socket(),
                &Request::Sessions,
                Duration::from_secs(1),
                Duration::from_secs(2),
            )
            .await
            .ok()
            .and_then(|inventory| {
                inventory
                    .rows
                    .into_iter()
                    .find(|row| row.session_id == info.session_id)
            });
            let alias = row
                .as_ref()
                .map_or_else(|| label.clone(), ipc::SessionRow::label);
            let title = row.as_ref().map_or_else(
                || alias.clone(),
                |row| {
                    let chair = if row.chair { "♛ " } else { "" };
                    format!(
                        "{chair}{alias} · {} · {}",
                        row.runtime.as_str(),
                        row.model.label()
                    )
                },
            );
            let session = crate::host::view::Session {
                title,
                key: info.session_id,
                primary: info.primary.to_string(),
                alias,
                approval: row.as_ref().and_then(hosted_prompt),
                chair: row.as_ref().is_some_and(|row| row.chair),
                committee: row
                    .and_then(|row| row.committee)
                    .map(|committee| committee.to_string())
                    .unwrap_or_default(),
                tty,
                ..Default::default()
            };
            let secretary = LocalSecretary::options(paths, None, false);
            return crate::host::view::watch_one_with_secretary(session, secretary).await;
        }
        return match crate::host::attach_local_with(&tty, &label, trace, takeover).await {
            Err(error) if error.downcast_ref::<crate::host::TakenOver>().is_some() => {
                let rows: Option<ipc::SessionsReply> =
                    daemon_call(paths, &Request::Sessions).await.ok();
                let row = rows
                    .as_ref()
                    .and_then(|rows| rows.rows.iter().find(|r| r.session_id == info.session_id));
                let name = row.map_or_else(|| label.clone(), ipc::SessionRow::label);
                eprintln!(
                    "{}",
                    taken_over(
                        &name,
                        row.and_then(|r| r.viewer_tty.as_deref()),
                        BridgeConfig::locale_at(&paths.config()),
                    )
                );
                Ok(())
            }
            Err(error) if error.downcast_ref::<crate::host::Busy>().is_some() => {
                let rows: ipc::SessionsReply = daemon_call(paths, &Request::Sessions).await?;
                let row = rows.rows.iter().find(|r| r.session_id == info.session_id);
                let name = row.map_or_else(|| label.clone(), ipc::SessionRow::label);
                Err(anyhow::anyhow!(
                    "{}",
                    attached_elsewhere(
                        &name,
                        row.and_then(|r| r.viewer_tty.as_deref()),
                        row.and_then(|r| r.typed_secs_ago),
                        BridgeConfig::locale_at(&paths.config()),
                    )
                ))
            }
            other => other,
        };
    }
    anyhow::ensure!(
        !read_only,
        "{label}'s terminal is not running; use senate attach {label} to bring it back"
    );
    require_terminal(
        "senate attach",
        cli_locale().pick(
            "在终端里运行它；`senate session list` 不需要终端也能显示它的状态。",
            "Run it in a terminal; `senate session list` shows its state without one.",
        ),
    )?;
    let senator = AliasName::bare(info.primary);
    let locale = BridgeConfig::locale_at(&paths.config());
    let action = if info.paused && info.hibernation.is_none() {
        locale.pick(
            format!("正在恢复暂停的 {label}…"),
            format!("Resuming {label}…"),
        )
    } else {
        locale.pick(
            format!("正在重新打开 {label}…"),
            format!("Restoring {label}…"),
        )
    };
    eprintln!("{action}");
    let sleeping = info.hibernation.is_some();
    let native = if sleeping {
        let reply: ipc::ResumeReply = ipc::request(
            &paths.socket(),
            &Request::Wake {
                senator,
                attach: Some(info.session_id),
            },
            Duration::from_secs(1),
            REPLACE_TIMEOUT,
        )
        .await?;
        reply.session_id.context(locale.pick(
            "守护进程未返回唤醒后的会话 ID。",
            "The daemon did not return the restored session ID.",
        ))?
    } else if info.paused {
        let reply: ipc::ResumeReply = ipc::request(
            &paths.socket(),
            &Request::Resume { senator },
            Duration::from_secs(1),
            REPLACE_TIMEOUT,
        )
        .await?;
        reply
            .session_id
            .context("the daemon did not return the resumed session ID")?
    } else {
        let reply: SpawnReply = ipc::request(
            &paths.socket(),
            &Request::Restore {
                senator,
                session: SessionSelector::default(),
                model: ipc::HostedModel::default(),
            },
            Duration::from_secs(1),
            crate::host::REQUEST_TIMEOUT,
        )
        .await?;
        if let Some(warning) = &reply.model_warning {
            eprintln!("{warning}");
        }
        reply.session_id
    };
    std::io::stdout().flush()?;
    if sleeping {
        eprintln!("{}", locale.pick("已连接。", "Connected."));
    }
    attach_launched(paths, native, &label).await
}

pub(super) fn run_watch(args: WatchArgs, output: Output) -> anyhow::Result<()> {
    let secretary_peek = Paths::from_env()
        .map(|paths| crate::config::load_ui_config(&paths.config()).secretary_peek)
        .unwrap_or(false);
    watch(args, output, None, secretary_peek)
}

pub(super) fn run_watch_with_secretary_prompt(
    args: WatchArgs,
    output: Output,
    prompt: String,
) -> anyhow::Result<()> {
    let secretary_peek = Paths::from_env()
        .map(|paths| crate::config::load_ui_config(&paths.config()).secretary_peek)
        .unwrap_or(false);
    watch(args, output, Some(prompt), secretary_peek)
}

pub(super) fn watch(
    WatchArgs {
        all,
        machine,
        local,
        committee,
    }: WatchArgs,
    output: Output,
    initial_secretary_prompt: Option<String>,
    secretary_peek: bool,
) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    let rt = runtime(false)?;
    let bound = rt
        .block_on(binding::committee_here(
            &paths,
            None,
            &Settings::load(&paths.config()),
        ))
        .ok();
    let bound = bound
        .filter(|bound| committee.is_empty() || committee.contains(bound))
        .or_else(|| committee.first().cloned());
    // A remote watch cannot carry an initial Secretary prompt: that one
    // stays here unless --machine names a machine.
    let machine =
        crate::remote::target_machine(&paths, machine, local, initial_secretary_prompt.is_none())?;
    if let Some(machine) = machine {
        anyhow::ensure!(
            initial_secretary_prompt.is_none(),
            "{}",
            locale.pick(
                "远程查看不支持发送初始秘书消息。",
                "A remote watch does not support an initial Secretary prompt."
            )
        );
        return rt.block_on(remote_cli::watch(
            &paths,
            machine,
            all,
            committee,
            bound,
            output.verbose,
        ));
    }
    rt.block_on(crate::host::view::watch_all_with_secretary(
        &paths,
        all,
        bound,
        || {
            let paths = paths.clone();
            let committee = committee.clone();
            Box::pin(async move { hosted_sessions(&paths, &committee, output.verbose).await })
        },
        LocalSecretary::options(&paths, initial_secretary_prompt, secretary_peek),
    ))
}

struct LocalSecretary {
    paths: Paths,
    locale: Locale,
}

impl LocalSecretary {
    fn options(
        paths: &Paths,
        initial_secretary_prompt: Option<String>,
        secretary_peek: bool,
    ) -> WatchOptions {
        let anchor = match crate::config::load_ui_config(&paths.config()).overlay_position {
            crate::config::OverlayPosition::Left => OverlayAnchor::Left,
            crate::config::OverlayPosition::Right => OverlayAnchor::Right,
        };
        SecretaryOptions {
            initial_secretary_prompt,
            secretary_peek,
            bridge: Some(Arc::new(Self {
                paths: paths.clone(),
                locale: BridgeConfig::locale_at(&paths.config()),
            })),
        }
        .with_overlay_anchor(anchor)
    }

    async fn ensure(&self) -> anyhow::Result<ipc::DefaultSecretary> {
        // The daemon owns the person-only and user-presence checks. The
        // viewer is drawing in raw mode, so surface progress there.
        Ok(ipc::request(
            &self.paths.socket(),
            &Request::EnsureSecretary,
            Duration::from_secs(1),
            crate::host::REQUEST_TIMEOUT + crate::app_confirmation::LIFETIME,
        )
        .await?)
    }
}

impl SecretaryBridge for LocalSecretary {
    fn ask(
        &self,
        prompt: SecretaryPrompt,
        updates: UnboundedSender<SecretaryUpdate>,
    ) -> SecretaryCall<'_> {
        Box::pin(async move {
            let to_senator = prompt.senator.is_some();
            let (committee, recipient, body) = if let Some(senator) = prompt.senator {
                (
                    senator.committee,
                    Address::senator(&senator.primary),
                    prompt.text,
                )
            } else {
                if cfg!(target_os = "macos")
                    && BridgeConfig::user_presence_auth_at(&self.paths.config())
                {
                    let _ = updates.send(SecretaryUpdate::Progress {
                        status: self
                            .locale
                            .pick("请在宿主 Mac 上验证", "Authenticate on the hosting Mac")
                            .into(),
                        steps: Vec::new(),
                    });
                }
                let secretary = self.ensure().await?;
                let recipient =
                    Address::senator(secretary.senator.as_ref().unwrap_or(&secretary.alias));
                let body = match prompt.context {
                    Some(context) if context.committee.is_empty() => {
                        format!("{}\n\n[ctx: {}]", prompt.text, context.alias)
                    }
                    Some(context) => format!(
                        "{}\n\n[ctx: {} · {}]",
                        prompt.text, context.committee, context.alias
                    ),
                    None => prompt.text,
                };
                (secretary.committee, recipient, body)
            };
            let root = match prompt.thread {
                Some(thread) if thread.committee == committee => Some(thread.root),
                Some(_) => anyhow::bail!(
                    "{}",
                    self.locale.pick(
                        "会话所属委员会已变更。按 Ctrl+N 开始新话题。",
                        "The target's committee changed. Press Ctrl+N to start a new thread.",
                    )
                ),
                None => None,
            };
            // A person's request uses Say. Ask requires a bound agent session.
            let posted: ipc::Posted = daemon_call(
                &self.paths,
                &Request::Say {
                    session: SessionSelector::default(),
                    committee: Some(committee.clone()),
                    kind: if root.is_some() {
                        ipc::SayKind::Note
                    } else {
                        ipc::SayKind::Request
                    },
                    to: vec![recipient.clone()],
                    at: None,
                    body,
                    thread: root,
                    id: Some(senate_core::EventId::new()),
                },
            )
            .await?;
            anyhow::ensure!(
                posted.committee == committee,
                "message posted to an unexpected committee"
            );
            let root = root.unwrap_or(posted.seq);
            let recipients = if posted.to.is_empty() {
                vec![recipient]
            } else {
                posted.to
            };
            if updates
                .send(SecretaryUpdate::Thread(SecretaryThread {
                    committee: posted.committee.clone(),
                    root,
                }))
                .is_err()
            {
                return Ok(());
            }
            let request = Request::Thread {
                session: SessionSelector::default(),
                committee: Some(posted.committee),
                thread: root,
                mark_seen: false,
            };
            let poll = async {
                let mut last = posted.seq;
                let mut status = self.locale.pick("已发送", "Sent").to_owned();
                let mut steps = Vec::new();
                let mut clock = tokio::time::interval(Duration::from_secs(1));
                clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                let _ = updates.send(SecretaryUpdate::Progress {
                    status: status.clone(),
                    steps: Vec::new(),
                });
                loop {
                    clock.tick().await;
                    let reply: ipc::ThreadReply = daemon_call(&self.paths, &request).await?;
                    let previous = last;
                    let mut changed = false;
                    let mut answer = None;
                    let mut escalation = None;
                    for event in reply
                        .events
                        .into_iter()
                        .filter(|event| event.seq > previous)
                    {
                        last = last.max(event.seq);
                        if to_senator
                            && !recipients.contains(&event.from)
                            && !event
                                .on_behalf_of
                                .as_ref()
                                .is_some_and(|actor| recipients.contains(actor))
                        {
                            continue;
                        }
                        if event.kind == Kind::Answer {
                            if is_provisional(&event) {
                                status = event.body;
                                changed = true;
                            } else {
                                answer = Some(event.body);
                            }
                        } else if let Some(payload) = StatusPayload::of(&event) {
                            if payload.escalated_to.is_some() && payload.takeover.is_none() {
                                escalation = Some(payload.reason.unwrap_or_else(|| {
                                    self.locale
                                        .pick(
                                            "对方需要你的确认。",
                                            "The recipient needs your input.",
                                        )
                                        .into()
                                }));
                            } else if payload.withdraw || payload.takeover.is_some() {
                                escalation = None;
                            }
                            if let Some(label) = payload.phase.or(payload.title) {
                                status = label;
                                changed = true;
                            }
                            if let Some(items) = payload.steps {
                                steps = items
                                    .into_iter()
                                    .map(|step| {
                                        if step.done {
                                            format!("✓ {}", step.label)
                                        } else {
                                            step.label
                                        }
                                    })
                                    .collect();
                                changed = true;
                            }
                        }
                    }
                    if changed
                        && updates
                            .send(SecretaryUpdate::Progress {
                                status: status.clone(),
                                steps: steps.clone(),
                            })
                            .is_err()
                    {
                        return Ok(());
                    }
                    if let Some(answer) = answer {
                        let _ = updates.send(SecretaryUpdate::Reply(answer));
                        return Ok(());
                    }
                    if let Some(escalation) = escalation {
                        anyhow::bail!("{escalation}");
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(900), poll)
                .await
                .context(
                    self.locale
                        .pick("等待答复超时。", "Timed out waiting for a reply."),
                )?
        })
    }

    fn conferences(&self) -> SecretaryCall<'_, ConferenceList> {
        Box::pin(async move {
            daemon_call(
                &self.paths,
                &Request::Conference(ipc::ConferenceRequest::List {
                    session: ipc::SessionSelector::default(),
                }),
            )
            .await
        })
    }

    fn read_conference(&self, id: ConferenceId) -> SecretaryCall<'_, ConferenceDetail> {
        Box::pin(async move {
            daemon_call(
                &self.paths,
                &Request::Conference(ipc::ConferenceRequest::Get {
                    session: ipc::SessionSelector::default(),
                    id,
                }),
            )
            .await
        })
    }

    fn post_conference(&self, id: ConferenceId, body: String) -> SecretaryCall<'_> {
        Box::pin(async move {
            let _: PostConferenceEventResponse = ipc::request(
                &self.paths.socket(),
                &Request::Conference(ipc::ConferenceRequest::Post {
                    session: ipc::SessionSelector::default(),
                    id,
                    body,
                    to: Vec::new(),
                }),
                Duration::from_secs(1),
                crate::host::REQUEST_TIMEOUT,
            )
            .await?;
            Ok(())
        })
    }

    fn open_session(&self) -> SecretaryCall<'_> {
        Box::pin(async move {
            let secretary = self.ensure().await?;
            let label = format!("{}::{}", secretary.committee, secretary.alias);
            let senator = secretary.senator.map(AliasName::bare).unwrap_or(AliasName {
                committee: Some(secretary.committee),
                alias: secretary.alias,
            });
            attach_target(
                &self.paths,
                ipc::AttachTarget::Senator { senator },
                Some(label),
                false,
            )
            .await
        })
    }
}

pub(super) fn run_attach(
    machine: Option<Name>,
    local: bool,
    senator: Option<String>,
    session: Option<String>,
    read_only: bool,
    takeover: bool,
) -> anyhow::Result<()> {
    use remote_cli::AttachSelector;
    let paths = Paths::from_env()?;
    let locale = BridgeConfig::locale_at(&paths.config());
    // `--machine`, or `[remote] default_machine` for a named senator; the
    // picker and an exact --session (the app's) start on this machine.
    let machine = crate::remote::target_machine(
        &paths,
        machine,
        local,
        senator.is_some() && session.is_none(),
    )?;
    if let Some(machine) = machine {
        refuse_remote_takeover(takeover, &machine, locale)?;
        let target = if let Some(written) = senator {
            session_role::resolve(&paths, &written)?
                .map_or(AttachSelector::Name(written), |holder| {
                    AttachSelector::Role(holder.candidates)
                })
        } else {
            AttachSelector::Name(session.context("remote attach needs a session name")?)
        };
        return runtime(false)?.block_on(remote_cli::attach(&paths, &machine, target, read_only));
    }
    // With no machine named, a session that is not here is opened on the
    // machine that hosts it; `--local` keeps to this one.
    let (target, label, written) = match (session, senator) {
        (Some(session_id), _) => (
            ipc::AttachTarget::Session {
                session_id: session_id.clone(),
            },
            None,
            Some(session_id),
        ),
        (None, Some(name)) => {
            let target = match session_role::resolve(&paths, &name)? {
                Some(holder) => match holder.session_id.clone() {
                    Some(session_id) => ipc::AttachTarget::Session { session_id },
                    None => {
                        let attached = !local
                            && runtime(false)?.block_on(attach_on_another_machine(
                                &paths,
                                &name,
                                machine_route::Target::Role(&holder.candidates),
                                AttachSelector::Role(holder.candidates.clone()),
                                (read_only, takeover),
                            ))?;
                        if attached {
                            return Ok(());
                        }
                        anyhow::bail!(
                            "{}",
                            session_role::not_hosted(&name, &holder, local, locale)
                        );
                    }
                },
                None => {
                    let senator = pick_alias(name.parse()?).map_err(|error| {
                        if matches!(
                            error.downcast_ref::<ipc::ClientError>(),
                            Some(ipc::ClientError::Timeout)
                        ) {
                            let hint = cli_locale().pick(
                                "请重试，或用 `senate attach --session <会话 ID>` 直接打开已知会话。",
                                "Retry, or use `senate attach --session <session-id>` if you know the session ID.",
                            );
                            anyhow::anyhow!("{}\n  {hint}", describe_error(&error))
                        } else {
                            error
                        }
                    })?;
                    ipc::AttachTarget::Senator { senator }
                }
            };
            (target, Some(name.clone()), Some(name))
        }
        (None, None) => match pick_attach_session()? {
            Some(target) => (target, None, None),
            None => return Ok(()),
        },
    };
    let written = written.filter(|_| !local);
    runtime(false)?.block_on(attach_where_hosted(
        &paths,
        target,
        label,
        read_only,
        takeover,
        written.as_deref(),
    ))
}

#[cfg(test)]
#[test]
fn a_list_without_a_terminal_names_the_command_and_the_sessions() {
    use crate::ipc::HostState;
    use crate::test_support::row;
    let rows = [
        row("claude-1", Some("reviewer"), HostState::Running),
        row("codex-2", Some("builder"), HostState::Running),
    ];
    let en = picker_refusal("senate session resume", &rows, true, Locale::En);
    assert!(
        en.contains("`senate session resume reviewer` (or --all)")
            && en.contains("To choose from: reviewer, builder.")
            && !en.contains("attach"),
        "{en}"
    );
    let attach = picker_refusal("senate attach", &rows, false, Locale::En);
    assert!(
        attach.contains("`senate attach reviewer`.") && !attach.contains("--all"),
        "{attach}"
    );
    let zh = picker_refusal("senate session stop", &rows, true, Locale::Zh);
    assert!(
        zh.contains("`senate session stop reviewer`（或 --all）"),
        "{zh}"
    );
}

#[cfg(test)]
#[test]
fn the_picker_names_sessions_as_the_list_does() {
    use crate::ipc::HostState;
    use crate::test_support::row;
    let named = row("claude-1", Some("reviewer"), HostState::Running);
    let unnamed = row(
        "claude-5bde5f64-db8f-4881-bd49-7c2dd8107ed3",
        None,
        HostState::Stopped,
    );
    let choices = session_choices(&[named.clone(), unnamed.clone()], Locale::En);
    assert_eq!(choices[0].label, named.display_name(false));
    assert_eq!(choices[0].label, "reviewer");
    assert!(
        choices[0].detail.starts_with("refund-v2 · codex · running"),
        "{:?}",
        choices[0]
    );
    assert_eq!(choices[1].label, "claude-5bde5f64");
    assert!(choices[1].dim);
    assert_eq!(choices[1].primary, unnamed.primary);
}

#[cfg(test)]
#[test]
fn an_attach_held_elsewhere_says_where_and_what_to_do() {
    assert_eq!(
        attached_elsewhere("alpha::main", Some("/dev/ttys012"), Some(18), Locale::En),
        "alpha::main is already attached in another terminal (ttys012, last typed 18s ago); \
         that terminal now rings and shows \"Senate: this terminal\" in its title. Detach it there \
         with Ctrl-], watch it here without disturbing it with `senate attach alpha::main --read-only`, \
         or take it over from that terminal with `senate attach alpha::main --takeover`."
    );
    assert!(
        attached_elsewhere("alpha::main", None, None, Locale::En)
            .starts_with("alpha::main is already attached in another terminal; ")
    );
    let zh = attached_elsewhere("alpha::main", Some("/dev/ttys3"), Some(5), Locale::Zh);
    assert!(
        zh.contains("alpha::main 已经在另一个终端里打开（ttys3，5s前有人输入）")
            && zh.contains("`senate attach alpha::main --read-only`")
            && zh.contains("`senate attach alpha::main --takeover`"),
        "{zh}"
    );
}

#[cfg(test)]
#[test]
fn a_terminal_taken_over_says_by_whom_and_how_to_take_it_back() {
    assert_eq!(
        taken_over("alpha::main", Some("/dev/ttys004"), Locale::En),
        "Another terminal (ttys004) took over alpha::main; this one is detached. \
         Take it back with `senate attach alpha::main --takeover`."
    );
    assert!(
        taken_over("alpha::main", None, Locale::Zh).starts_with("另一个终端接管了 alpha::main")
    );
    let refused = refuse_remote_takeover(true, &"studio".parse().unwrap(), Locale::En)
        .unwrap_err()
        .to_string();
    assert!(refused.contains("runs on studio"), "{refused}");
    assert!(refuse_remote_takeover(false, &"studio".parse().unwrap(), Locale::En).is_ok());
}

#[cfg(test)]
#[test]
fn attach_takes_takeover_and_both_spellings_of_read_only() {
    use clap::Parser as _;
    let parse = |args: &[&str]| {
        super::Cli::try_parse_from(std::iter::once("senate").chain(args.iter().copied()))
    };
    for spelling in ["--read-only", "--readonly"] {
        assert!(parse(&["attach", "alpha", spelling]).is_ok(), "{spelling}");
    }
    assert!(parse(&["attach", "alpha", "--takeover"]).is_ok());
    let both = parse(&["attach", "alpha", "--takeover", "--readonly"]).err();
    assert_eq!(
        both.map(|error| error.kind()),
        Some(clap::error::ErrorKind::ArgumentConflict)
    );
}

#[tokio::test]
async fn attach_looks_on_other_machines_only_without_local() {
    use machine_route::tests::{cluster_listing, daemon, node_home};
    let not_here = || {
        ipc::Reply::err(ipc::IpcError::new(
            ipc::codes::NO_SESSION,
            "no local session record for that ID",
        ))
    };
    let target = || ipc::AttachTarget::Session {
        session_id: "s-agy-9".into(),
    };
    // `--local`: the daemon is asked for its own session and nothing more.
    let (_home, paths) = node_home();
    let served = daemon(&paths, vec![("attach_info", not_here())]);
    let (local, ()) = tokio::join!(
        attach_where_hosted(&paths, target(), None, true, false, None),
        served
    );
    let local = format!("{:#}", local.unwrap_err());
    assert!(
        local.contains("look up terminal for s-agy-9") && local.contains("no local session"),
        "{local}"
    );
    // Without it, the session is found on the control plane, and the
    // daemon asked to relay it; one from before it relayed terminals does
    // not, and the control plane is dialled directly (this fixture's
    // pairing has no keys, so the dial fails).
    let not_relayed = || {
        ipc::Reply::err(ipc::IpcError::bad_request(
            "unknown variant `session_terminal`",
        ))
    };
    let (_home, paths) = node_home();
    let served = daemon(
        &paths,
        vec![
            ("attach_info", not_here()),
            ("sessions", cluster_listing()),
            ("session_terminal", not_relayed()),
            ("sessions", cluster_listing()),
        ],
    );
    let (routed, ()) = tokio::join!(
        attach_where_hosted(&paths, target(), None, true, false, Some("s-agy-9")),
        served
    );
    let routed = format!("{:#}", routed.unwrap_err());
    assert!(
        routed.contains("paired machine studio") && !routed.contains("look up terminal"),
        "{routed}"
    );
    let (_home, paths) = node_home();
    // A takeover there is refused before anything is opened.
    let served = daemon(
        &paths,
        vec![("attach_info", not_here()), ("sessions", cluster_listing())],
    );
    let (relayed, ()) = tokio::join!(
        attach_where_hosted(&paths, target(), None, true, true, Some("s-agy-9")),
        served
    );
    let relayed = format!("{:#}", relayed.unwrap_err());
    assert!(relayed.contains("--takeover"), "{relayed}");
}

#[tokio::test]
async fn attach_relays_through_the_daemon_without_a_pairing() {
    use machine_route::tests::{cluster_listing, daemon, node_home};
    let (_home, paths) = node_home();
    std::fs::remove_file(paths.home().join("remote/machines/studio.json")).unwrap();
    let not_here = ipc::Reply::err(ipc::IpcError::new(
        ipc::codes::NO_SESSION,
        "no local session record for that ID",
    ));
    let refused = ipc::Reply::err(ipc::IpcError::new(
        ipc::codes::MACHINE_OFFLINE,
        "machine studio cannot be reached now",
    ));
    let served = daemon(
        &paths,
        vec![
            ("attach_info", not_here),
            ("sessions", cluster_listing()),
            ("session_terminal", refused),
            ("sessions", cluster_listing()),
        ],
    );
    let target = ipc::AttachTarget::Session {
        session_id: "s-agy-9".into(),
    };
    let (relayed, ()) = tokio::join!(
        attach_where_hosted(&paths, target, None, true, false, Some("s-agy-9")),
        served
    );
    let relayed = format!("{:#}", relayed.unwrap_err());
    assert!(
        relayed.contains("daemon could not open s-agy-9")
            && relayed.contains("machine studio cannot be reached now")
            && !relayed.contains("paired"),
        "{relayed}"
    );
}

#[tokio::test]
async fn secretary_uses_the_operator_ipc_and_polls_the_posted_thread() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let home = crate::testenv::short_tempdir().unwrap();
    let paths = Paths::new(home.path());
    let socket = crate::local::Listener::bind(paths.socket()).unwrap();
    let committee = CommitteeId::new("office").unwrap();
    let senator = SenatorName::new(Name::new("secretary-agent").unwrap()).unwrap();
    let server = async {
        let mut responses = Vec::new();
        responses.push(serde_json::json!({
            "committee": committee, "alias": "secretary", "senator": senator, "state": "running"
        }));
        responses.push(serde_json::json!({
            "committee": committee, "seq": 42, "to": ["senator::secretary-agent"], "duplicate": false
        }));
        responses.push(serde_json::json!({
            "committee": committee, "root": 42, "events": [{
                "seq": 43, "committee": committee, "id": senate_core::EventId::new(),
                "ts": chrono::Utc::now(), "kind": "answer", "from": "senator::secretary-agent",
                "body": "**Ready**", "thread": 42
            }]
        }));
        for (index, payload) in responses.into_iter().enumerate() {
            let (stream, _) = socket.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            match (index, serde_json::from_str::<Request>(&line).unwrap()) {
                (0, Request::EnsureSecretary) => {}
                (
                    1,
                    Request::Say {
                        session,
                        committee: scope,
                        kind: ipc::SayKind::Request,
                        to,
                        body,
                        thread: None,
                        ..
                    },
                ) => {
                    assert_eq!(session, SessionSelector::default());
                    assert_eq!(scope.as_ref(), Some(&committee));
                    assert_eq!(to, [Address::senator(&senator)]);
                    assert_eq!(body, "check status\n\n[ctx: alpha · builder]");
                }
                (
                    2,
                    Request::Thread {
                        session,
                        committee: scope,
                        thread,
                        mark_seen: false,
                    },
                ) => {
                    assert_eq!(session, SessionSelector::default());
                    assert_eq!(scope.as_ref(), Some(&committee));
                    assert_eq!(thread.0, 42);
                }
                (_, request) => panic!("unexpected request {request:?}"),
            }
            let response = format!(
                "{}\n",
                serde_json::to_string(&ipc::Reply::ok(&payload)).unwrap()
            );
            stream
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        }
    };
    let bridge = LocalSecretary {
        paths,
        locale: Locale::En,
    };
    let (updates, mut messages) = tokio::sync::mpsc::unbounded_channel();
    let ask = bridge.ask(
        SecretaryPrompt {
            text: "check status".into(),
            senator: None,
            context: Some(crate::host::view::SecretaryContext {
                committee: "alpha".into(),
                alias: "builder".into(),
            }),
            thread: None,
        },
        updates,
    );
    let ((), result) =
        tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(server, ask) })
            .await
            .unwrap();
    result.unwrap();
    let received: Vec<_> = std::iter::from_fn(|| messages.try_recv().ok()).collect();
    assert!(
        received
            .iter()
            .any(|update| matches!(update, SecretaryUpdate::Thread(thread) if thread.root.0 == 42))
    );
    assert!(received.iter().any(
        |update| matches!(update, SecretaryUpdate::Progress { status, .. } if status == "Sent")
    ));
    assert_eq!(
        received.last(),
        Some(&SecretaryUpdate::Reply("**Ready**".into()))
    );
}

#[tokio::test]
async fn native_senator_messages_use_their_committee_and_continue_the_posted_thread() {
    use crate::host::view::{SecretaryContext, SenatorTarget};
    use senate_core::{Seq, StatusState};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let home = crate::testenv::short_tempdir().unwrap();
    let paths = Paths::new(home.path());
    let socket = crate::local::Listener::bind(paths.socket()).unwrap();
    let east = CommitteeId::new("east").unwrap();
    let west = CommitteeId::new("west").unwrap();
    let senator: SenatorName = "agy-native".parse().unwrap();
    let recipient = Address::senator(&senator);
    let bridge = LocalSecretary {
        paths,
        locale: Locale::En,
    };
    let (updates, mut messages) = tokio::sync::mpsc::unbounded_channel();

    let prompt = |thread| SecretaryPrompt {
        text: "hello".into(),
        senator: Some(SenatorTarget {
            committee: west.clone(),
            primary: senator.clone(),
        }),
        context: Some(SecretaryContext {
            committee: "east".into(),
            alias: "unrelated".into(),
        }),
        thread,
    };
    let wrong = bridge.ask(
        prompt(Some(SecretaryThread {
            committee: east,
            root: Seq(3),
        })),
        updates.clone(),
    );
    let error = wrong.await.unwrap_err();
    assert!(error.to_string().contains("committee changed"));

    let server = async {
        let mut progress = StatusPayload::new(StatusState::Processing);
        progress.phase = Some("Checking".into());
        for seq in [42_u64, 52] {
            for is_send in [true, false] {
                let (stream, _) = socket.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request = serde_json::from_str::<Request>(&line).unwrap();
                let payload = match (is_send, request) {
                    (
                        true,
                        Request::Say {
                            session,
                            committee,
                            kind,
                            to,
                            at,
                            body,
                            thread,
                            ..
                        },
                    ) => {
                        assert_eq!(session, SessionSelector::default());
                        assert_eq!(committee.as_ref(), Some(&west));
                        assert_eq!(to.as_slice(), std::slice::from_ref(&recipient));
                        assert!(at.is_none());
                        assert_eq!(body, "hello");
                        if seq == 42 {
                            assert!(matches!(kind, ipc::SayKind::Request));
                            assert!(thread.is_none());
                        } else {
                            assert!(matches!(kind, ipc::SayKind::Note));
                            assert_eq!(thread, Some(Seq(42)));
                        }
                        serde_json::json!({"committee": west, "seq": seq, "to": [recipient], "duplicate": false})
                    }
                    (
                        false,
                        Request::Thread {
                            committee,
                            thread,
                            mark_seen: false,
                            ..
                        },
                    ) => {
                        assert_eq!(committee.as_ref(), Some(&west));
                        assert_eq!(thread, Seq(42));
                        let event = |event_seq, from, kind, body, meta| {
                            serde_json::json!({
                                "seq": event_seq, "committee": west, "id": senate_core::EventId::new(),
                                "ts": chrono::Utc::now(), "kind": kind, "from": from,
                                "body": body, "thread": 42, "meta": meta
                            })
                        };
                        serde_json::json!({"committee": west, "root": 42, "events": [
                            event(seq + 1, recipient.to_string(), "status", "", serde_json::json!({
                                (StatusPayload::META_KEY): progress.value()
                            })),
                            event(seq + 2, recipient.to_string(), "answer", "Ready", serde_json::json!({})),
                            event(seq + 3, "senator::other".into(), "answer", "Wrong reply", serde_json::json!({}))
                        ]})
                    }
                    (_, request) => panic!("unexpected request {request:?}"),
                };
                let response = format!(
                    "{}\n",
                    serde_json::to_string(&ipc::Reply::ok(&payload)).unwrap()
                );
                stream
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        }
    };
    let ask = async {
        bridge.ask(prompt(None), updates.clone()).await.unwrap();
        let Some(SecretaryUpdate::Thread(thread)) = messages.recv().await else {
            panic!("missing thread update");
        };
        assert_eq!(thread.committee, west);
        bridge.ask(prompt(Some(thread)), updates).await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(server, ask) })
        .await
        .unwrap();
    let received: Vec<_> = std::iter::from_fn(|| messages.try_recv().ok()).collect();
    assert!(received.iter().any(|update| matches!(
        update, SecretaryUpdate::Progress { status, .. } if status == "Checking"
    )));
    assert_eq!(
        received
            .iter()
            .filter_map(|update| match update {
                SecretaryUpdate::Reply(reply) => Some(reply.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["Ready", "Ready"]
    );
}

#[tokio::test]
async fn local_watch_lists_reads_and_posts_with_conference_ipc() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let home = crate::testenv::short_tempdir().unwrap();
    let paths = Paths::new(home.path());
    let socket = crate::local::Listener::bind(paths.socket()).unwrap();
    let id = ConferenceId::fresh();
    let now = chrono::Utc::now();
    let summary = serde_json::json!({
        "id": id, "topic": "Review", "convener": "speaker", "state": "in_session",
        "seats": [], "floor": senate_core::FloorState::default(), "created_at": now,
    });
    let server = async {
        for index in 0..3 {
            let (stream, _) = socket.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let request = serde_json::from_str::<Request>(&line).unwrap();
            let payload = match (index, request) {
                (0, Request::Conference(ipc::ConferenceRequest::List { session })) => {
                    assert_eq!(session, SessionSelector::default());
                    serde_json::json!({ "conferences": [&summary] })
                }
                (
                    1,
                    Request::Conference(ipc::ConferenceRequest::Get {
                        session,
                        id: read_id,
                    }),
                ) => {
                    assert_eq!(session, SessionSelector::default());
                    assert_eq!(read_id, id);
                    summary.clone()
                }
                (
                    2,
                    Request::Conference(ipc::ConferenceRequest::Post {
                        session,
                        id: post_id,
                        body,
                        to,
                    }),
                ) => {
                    assert_eq!(session, SessionSelector::default());
                    assert_eq!(post_id, id);
                    assert_eq!(body, "Please clarify");
                    assert!(to.is_empty());
                    serde_json::json!({
                        "event": {
                            "seq": 1, "committee": id.as_committee_id(), "id": senate_core::EventId::new(),
                            "ts": now, "kind": "note", "from": "speaker", "body": body
                        },
                        "floor": senate_core::FloorState::default(),
                    })
                }
                (_, request) => panic!("unexpected request {request:?}"),
            };
            let response = format!(
                "{}\n",
                serde_json::to_string(&ipc::Reply::ok(&payload)).unwrap()
            );
            stream
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        }
    };
    let bridge = LocalSecretary {
        paths,
        locale: Locale::En,
    };
    let calls = async {
        assert_eq!(bridge.conferences().await.unwrap().conferences[0].id, id);
        assert_eq!(
            bridge
                .read_conference(id.clone())
                .await
                .unwrap()
                .summary
                .topic,
            "Review"
        );
        bridge
            .post_conference(id.clone(), "Please clarify".into())
            .await
            .unwrap();
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(server, calls)
    })
    .await
    .unwrap();
}
