//! Which machine hosts an existing session, so a command about one needs
//! no `--machine`.
//!
//! A senator runs on one machine of the cluster. The daemon's `sessions`
//! lists every connected machine's (each row with its machine), and a
//! paired machine lists its own and its compute nodes'. [`locate`] reads
//! either; [`route`] picks the paired machine to dial: the host itself
//! when it is paired here, else the machine whose listing showed it, else
//! this compute node's control plane, which relays a terminal to any of
//! its nodes.

use anyhow::bail;
use senate_core::{Locale, Name, SenatorName};

use super::{Paths, remote_cli};
use crate::ipc::{self, Request};
use crate::remote;

/// What a command names.
#[derive(Debug, Clone, Copy)]
pub(super) enum Target<'a> {
    /// A role's eligible holders, in desk order.
    Role(&'a [SenatorName]),
    /// A senator's name, alias or committee-qualified alias, or a session
    /// ID, as written.
    Named(&'a str),
}

/// A hosted session as a listing shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Hosted {
    /// The machine it runs on; `None`: the one that answered.
    pub machine: Option<String>,
    /// The paired machine whose listing this is; `None`: this machine's
    /// daemon.
    pub via: Option<Name>,
    pub session: String,
    pub primary: String,
    pub alias: Option<String>,
    pub label: String,
    pub shown_name: Option<String>,
    pub running: bool,
}

impl From<&ipc::SessionRow> for Hosted {
    fn from(row: &ipc::SessionRow) -> Self {
        Self {
            machine: row.machine.clone(),
            via: None,
            session: row.session_id.clone(),
            primary: row.primary.to_string(),
            alias: row.alias.as_ref().map(ToString::to_string),
            label: row.label(),
            shown_name: row.shown_name.clone(),
            running: row.is_running(),
        }
    }
}

impl Hosted {
    /// A row of paired machine `via`'s listing.
    pub(super) fn listed(row: &remote::Row, via: &Name) -> Self {
        Self {
            machine: Some(row.machine.clone().unwrap_or_else(|| via.to_string())),
            via: Some(via.clone()),
            session: row.session.clone(),
            primary: row.primary.clone(),
            alias: row.alias.clone(),
            label: row.label.clone(),
            shown_name: None,
            running: row.running,
        }
    }

    /// Named exactly: its session ID, its senator, or its qualified alias.
    fn is(&self, written: &str) -> bool {
        self.session == written || self.primary == written || self.label == written
    }

    /// Named by a bare alias or the name a listing shows.
    fn answers_to(&self, written: &str) -> bool {
        self.alias.as_deref() == Some(written) || self.shown_name.as_deref() == Some(written)
    }

    fn is_here(&self, here: &str) -> bool {
        self.via.is_none()
            && self
                .machine
                .as_deref()
                .is_none_or(|machine| machine == here)
    }
}

/// Where a target's session is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Location {
    /// On this machine: its own daemon serves it.
    Here,
    /// On one other machine.
    Remote {
        machine: String,
        /// Its ID there, when exactly one session there matches.
        session: Option<String>,
        /// The paired machine whose listing showed it, if one did.
        via: Option<Name>,
    },
    /// On two or more other machines: the person's to choose.
    Several(Vec<String>),
    /// In no listing.
    Unknown,
}

/// Where `target` is among `hosted`, on the machine named `here`.
///
/// A session here wins, as it did before machines were looked up. Among
/// other machines a running session wins over a stopped record; a role
/// follows its first holder in desk order that runs, else the first that
/// is hosted, as the daemon chooses on its own machine.
pub(super) fn locate(hosted: &[Hosted], here: &str, target: Target<'_>) -> Location {
    let matches: Vec<&Hosted> = match &target {
        Target::Role(candidates) => {
            let of = |senator: &SenatorName| {
                hosted
                    .iter()
                    .filter(|row| row.primary == senator.as_str())
                    .collect::<Vec<_>>()
            };
            candidates
                .iter()
                .map(of)
                .find(|rows| rows.iter().any(|row| row.running))
                .or_else(|| candidates.iter().map(of).find(|rows| !rows.is_empty()))
                .unwrap_or_default()
        }
        Target::Named(written) => {
            let exact: Vec<_> = hosted.iter().filter(|row| row.is(written)).collect();
            if exact.is_empty() {
                hosted
                    .iter()
                    .filter(|row| row.answers_to(written))
                    .collect()
            } else {
                exact
            }
        }
    };
    if matches.is_empty() {
        return Location::Unknown;
    }
    if matches.iter().any(|row| row.is_here(here)) {
        return Location::Here;
    }
    let running: Vec<&Hosted> = matches.iter().copied().filter(|row| row.running).collect();
    let pool = if running.is_empty() { matches } else { running };
    let machine_of = |row: &Hosted| row.machine.clone().unwrap_or_else(|| here.to_owned());
    let mut machines: Vec<String> = pool.iter().map(|row| machine_of(row)).collect();
    machines.sort();
    machines.dedup();
    match machines.as_slice() {
        [machine] => {
            let mut sessions: Vec<&str> = pool.iter().map(|row| row.session.as_str()).collect();
            sessions.sort_unstable();
            sessions.dedup();
            Location::Remote {
                machine: machine.clone(),
                session: match sessions.as_slice() {
                    [session] => Some((*session).to_owned()),
                    _ => None,
                },
                via: pool.iter().find_map(|row| row.via.clone()),
            }
        }
        _ => Location::Several(machines),
    }
}

/// How to reach a session on another machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Route {
    /// The machine the session runs on.
    pub host: String,
    /// The paired machine to dial: the host, or one that relays to it.
    pub via: Name,
}

impl Route {
    /// The line said before connecting.
    pub(super) fn notice(&self, locale: Locale) -> String {
        if self.host == self.via.as_str() {
            locale.pick(
                format!("正在连接到 {}…", self.host),
                format!("Connecting to {}…", self.host),
            )
        } else {
            locale.pick(
                format!("正在通过 {} 连接到 {}…", self.via, self.host),
                format!("Connecting to {} via {}…", self.host, self.via),
            )
        }
    }
}

/// The paired machine to dial for a session on `host`: `host` itself when
/// it is among `paired`; else `seen_via`, whose listing showed it; else
/// `hub`, this compute node's control plane, when paired. `None`: this
/// machine has no way there.
pub(super) fn route(
    host: &str,
    seen_via: Option<&Name>,
    paired: &[Name],
    hub: Option<&Name>,
) -> Option<Route> {
    let is_paired = |name: &&Name| paired.contains(name);
    let via = paired
        .iter()
        .find(|name| name.as_str() == host)
        .or_else(|| seen_via.filter(is_paired))
        .or_else(|| hub.filter(is_paired))?;
    Some(Route {
        host: host.to_owned(),
        via: via.clone(),
    })
}

/// `written` is on `machines`: which one is the person's to say.
pub(super) fn several(written: &str, machines: &[String], locale: Locale) -> String {
    let list = machines.join(", ");
    locale.pick(
        format!(
            "{written} 在多台机器上有托管会话（{list}）。请用 `senate attach --machine <机器> {written}` 指定一台。"
        ),
        format!(
            "{written} has hosted sessions on {list}. Choose one with `senate attach --machine <machine> {written}`"
        ),
    )
}

/// `written` runs on `host`, and nothing paired here reaches it.
pub(super) fn unroutable(written: &str, host: &str, locale: Locale) -> String {
    locale.pick(
        format!(
            "{written} 运行在 {host} 上，但本机没有可到达它的配对。请用 `senate setup remote connect {host}` 配对，或在 {host} 上运行此命令。"
        ),
        format!(
            "{written} runs on {host}, and this machine has no paired route to it. Pair it with `senate setup remote connect {host}`, or run this on {host}"
        ),
    )
}

/// A session found on another machine, and the way to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Found {
    pub route: Route,
    /// Its ID there, when exactly one session matched.
    pub session: Option<String>,
}

/// This compute node's control plane (`[node] hub`), if it is one.
fn hub(paths: &Paths) -> Option<Name> {
    crate::config::NodeConfig::load(&paths.config())
        .ok()
        .flatten()
        .map(|node| node.hub)
}

/// Every connected machine's sessions, as this machine's daemon lists
/// them; none when it does not answer.
async fn cluster(paths: &Paths) -> Vec<Hosted> {
    ipc::request::<ipc::SessionsReply>(
        &paths.socket(),
        &Request::Sessions,
        std::time::Duration::from_secs(1),
        std::time::Duration::from_secs(8),
    )
    .await
    .map(|reply| reply.rows.iter().map(Hosted::from).collect())
    .unwrap_or_default()
}

/// The other machine that hosts `target` (written `written`), and the way
/// to it. `None`: it is here, or in no listing. Fails when it is on
/// several machines, or on one nothing paired here reaches.
///
/// The daemon's own listing is asked first; a paired machine that is not
/// of this cluster is asked only when that listing does not have it.
pub(super) async fn find(
    paths: &Paths,
    written: &str,
    target: Target<'_>,
) -> anyhow::Result<Option<Found>> {
    let locale = crate::BridgeConfig::locale_at(&paths.config());
    let here = remote::local_machine_name(paths);
    let mut location = locate(&cluster(paths).await, &here, target);
    if location == Location::Unknown {
        let listed: Vec<Hosted> = remote_cli::listings(paths)
            .await
            .into_iter()
            .flat_map(|(via, rows)| {
                rows.iter()
                    .map(|row| Hosted::listed(row, &via))
                    .collect::<Vec<_>>()
            })
            // A control plane lists this node's own sessions too.
            .filter(|row| row.machine.as_deref() != Some(here.as_str()))
            .collect();
        location = locate(&listed, &here, target);
    }
    match location {
        Location::Here | Location::Unknown => Ok(None),
        Location::Several(machines) => bail!("{}", several(written, &machines, locale)),
        Location::Remote {
            machine,
            session,
            via,
        } => {
            let Some(route) = route(
                &machine,
                via.as_ref(),
                &remote::names(paths),
                hub(paths).as_ref(),
            ) else {
                bail!("{}", unroutable(written, &machine, locale));
            };
            Ok(Some(Found { route, session }))
        }
    }
}

/// The ID of `target`'s session on another connected machine, when this
/// machine's daemon lists exactly one: for what the daemon serves on a
/// session's own machine by its ID (its conversation).
pub(super) async fn session_elsewhere(paths: &Paths, target: Target<'_>) -> Option<String> {
    let here = remote::local_machine_name(paths);
    match locate(&cluster(paths).await, &here, target) {
        Location::Remote { session, .. } => session,
        _ => None,
    }
}

/// The other machine `row` runs on, if it is not this one (`here`).
pub(super) fn elsewhere<'a>(row: &'a ipc::SessionRow, here: &str) -> Option<&'a str> {
    row.machine.as_deref().filter(|machine| *machine != here)
}

/// What to say when a command the daemon serves only on a session's own
/// machine names one on `machine`: `command` is what to run there.
pub(super) fn only_on_its_machine(
    label: &str,
    machine: &str,
    command: &str,
    locale: Locale,
) -> String {
    locale.pick(
        format!(
            "{label} 运行在 {machine} 上，此操作暂不支持跨机器转发。请在 {machine} 上运行 `{command}`。"
        ),
        format!(
            "{label} runs on {machine}, and this is not relayed between machines yet. Run `{command}` on {machine}"
        ),
    )
}

/// A graceful stop of `label` on `machine` is not relayed; a stop at once
/// is.
pub(super) fn graceful_stop_elsewhere(label: &str, machine: &str, locale: Locale) -> String {
    locale.pick(
        format!(
            "{label} 运行在 {machine} 上，带检查点的停止暂不支持跨机器转发。请在 {machine} 上运行 `senate session stop {label}`，或在本机用 `senate session stop --force {label}` 立即停止。"
        ),
        format!(
            "{label} runs on {machine}, and a stop with a checkpoint is not relayed between machines yet. Run `senate session stop {label}` on {machine}, or stop it at once from here with `senate session stop --force {label}`"
        ),
    )
}

/// `error`, with where `senator` runs when it is on another machine: a
/// command the daemon serves only on the session's own machine failed
/// here. `command` is what to run there.
pub(super) async fn explain_elsewhere(
    paths: &Paths,
    senator: &str,
    command: &str,
    error: anyhow::Error,
) -> anyhow::Error {
    let here = remote::local_machine_name(paths);
    let location = locate(&cluster(paths).await, &here, Target::Named(senator));
    let Location::Remote { machine, .. } = location else {
        return error;
    };
    let locale = crate::BridgeConfig::locale_at(&paths.config());
    error.context(only_on_its_machine(senator, &machine, command, locale))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::ipc::HostState;
    use crate::test_support::row;

    fn name(text: &str) -> Name {
        Name::new(text).unwrap()
    }

    fn senator(text: &str) -> SenatorName {
        text.parse().unwrap()
    }

    /// A row of the daemon's listing: `alias` on committee `refund-v2`,
    /// on `machine` (`None`: the machine that answered).
    fn hosted(primary: &str, alias: Option<&str>, machine: Option<&str>, running: bool) -> Hosted {
        let mut row = row(
            primary,
            alias,
            if running {
                HostState::Running
            } else {
                HostState::Stopped
            },
        );
        row.machine = machine.map(str::to_owned);
        Hosted::from(&row)
    }

    fn remote_at(machine: &str, session: &str) -> Location {
        Location::Remote {
            machine: machine.into(),
            session: Some(session.into()),
            via: None,
        }
    }

    #[test]
    fn a_role_held_on_one_other_machine_is_found_there() {
        // A compute node's listing: its own rows carry its name.
        let rows = [
            hosted("claude-1", Some("builder"), Some("macbook"), true),
            hosted("agy-9", Some("main"), Some("studio"), true),
        ];
        let chair = [senator("agy-9")];
        assert_eq!(
            locate(&rows, "macbook", Target::Role(&chair)),
            remote_at("studio", "s-agy-9")
        );
        // Held here: this machine's own daemon serves it.
        let local = [senator("claude-1")];
        assert_eq!(
            locate(&rows, "macbook", Target::Role(&local)),
            Location::Here
        );
        // On a control plane, its own rows name no machine.
        let rows = [hosted("agy-9", Some("main"), None, true)];
        assert_eq!(
            locate(&rows, "studio", Target::Role(&chair)),
            Location::Here
        );
        // Hosted nowhere.
        assert_eq!(
            locate(&rows, "studio", Target::Role(&[senator("codex-3")])),
            Location::Unknown
        );
    }

    #[test]
    fn a_role_follows_desk_order_and_prefers_a_running_holder() {
        let rows = [
            hosted("first", None, Some("mini"), false),
            hosted("second", None, Some("studio"), true),
        ];
        let desk = [senator("first"), senator("second")];
        // The first holder is only a stopped record: the running one wins.
        assert_eq!(
            locate(&rows, "macbook", Target::Role(&desk)),
            remote_at("studio", "s-second")
        );
        // Both run: the desk's order decides, with no ambiguity.
        let rows = [
            hosted("first", None, Some("mini"), true),
            hosted("second", None, Some("studio"), true),
        ];
        assert_eq!(
            locate(&rows, "macbook", Target::Role(&desk)),
            remote_at("mini", "s-first")
        );
    }

    #[test]
    fn a_senator_is_found_by_session_name_alias_or_shown_name() {
        let mut lead = hosted("codex-7", Some("studio-lead"), Some("studio"), true);
        lead.shown_name = Some("lead".into());
        let rows = [
            hosted("claude-1", Some("builder"), Some("macbook"), true),
            lead,
        ];
        for written in [
            "s-codex-7",
            "codex-7",
            "refund-v2::studio-lead",
            "studio-lead",
            "lead",
        ] {
            assert_eq!(
                locate(&rows, "macbook", Target::Named(written)),
                remote_at("studio", "s-codex-7"),
                "{written}"
            );
        }
        assert_eq!(
            locate(&rows, "macbook", Target::Named("builder")),
            Location::Here
        );
        assert_eq!(
            locate(&rows, "macbook", Target::Named("nobody")),
            Location::Unknown
        );
    }

    #[test]
    fn a_session_here_wins_over_the_same_name_elsewhere() {
        let rows = [
            hosted("claude-1", Some("builder"), Some("macbook"), false),
            hosted("codex-2", Some("builder"), Some("studio"), true),
        ];
        assert_eq!(
            locate(&rows, "macbook", Target::Named("builder")),
            Location::Here
        );
        // An exact name is not confused with another's alias.
        let rows = [
            hosted("builder", None, Some("studio"), true),
            hosted("codex-2", Some("builder"), Some("mini"), true),
        ];
        assert_eq!(
            locate(&rows, "macbook", Target::Named("builder")),
            remote_at("studio", "s-builder")
        );
    }

    #[test]
    fn a_name_on_two_other_machines_is_the_persons_to_choose() {
        let rows = [
            hosted("claude-1", Some("builder"), Some("studio"), true),
            hosted("codex-2", Some("builder"), Some("mini"), true),
        ];
        let location = locate(&rows, "macbook", Target::Named("builder"));
        assert_eq!(
            location,
            Location::Several(vec!["mini".into(), "studio".into()])
        );
        let Location::Several(machines) = location else {
            unreachable!()
        };
        let en = several("builder", &machines, Locale::En);
        assert!(
            en.contains("mini, studio") && en.contains("senate attach --machine <machine> builder"),
            "{en}"
        );
        assert!(several("builder", &machines, Locale::Zh).contains("--machine"));
        // Only one of them runs: no question.
        let rows = [
            hosted("claude-1", Some("builder"), Some("studio"), true),
            hosted("codex-2", Some("builder"), Some("mini"), false),
        ];
        assert_eq!(
            locate(&rows, "macbook", Target::Named("builder")),
            remote_at("studio", "s-claude-1")
        );
        // Two sessions by that name on one machine: that machine says so.
        let rows = [
            hosted("claude-1", Some("builder"), Some("studio"), true),
            hosted("codex-2", Some("builder"), Some("studio"), true),
        ];
        assert_eq!(
            locate(&rows, "macbook", Target::Named("builder")),
            Location::Remote {
                machine: "studio".into(),
                session: None,
                via: None
            }
        );
    }

    #[test]
    fn a_paired_machines_listing_names_itself_and_its_nodes() {
        let studio = name("studio");
        let listed = |session: &str, primary: &str, machine: Option<&str>| {
            Hosted::listed(
                &remote::Row {
                    hibernation: None,
                    attention_tier: None,
                    attention_since: None,
                    chair: false,
                    session: session.into(),
                    label: format!("ops::{primary}"),
                    alias: Some(primary.into()),
                    primary: primary.into(),
                    runtime: "claude".into(),
                    running: true,
                    paused: false,
                    attached: false,
                    machine: machine.map(str::to_owned),
                },
                &studio,
            )
        };
        let rows = [
            listed("s1", "main", None),
            listed("s2", "docs", Some("mini")),
        ];
        assert_eq!(
            locate(&rows, "laptop", Target::Named("ops::main")),
            Location::Remote {
                machine: "studio".into(),
                session: Some("s1".into()),
                via: Some(studio.clone()),
            }
        );
        // A node of the paired machine: reached through that machine.
        let location = locate(&rows, "laptop", Target::Named("docs"));
        assert_eq!(
            location,
            Location::Remote {
                machine: "mini".into(),
                session: Some("s2".into()),
                via: Some(studio.clone()),
            }
        );
        assert_eq!(
            route("mini", Some(&studio), std::slice::from_ref(&studio), None),
            Some(Route {
                host: "mini".into(),
                via: studio,
            })
        );
    }

    #[test]
    fn a_route_dials_the_host_when_paired_else_the_control_plane() {
        let (studio, mini) = (name("studio"), name("mini"));
        // The host is paired here: dial it.
        assert_eq!(
            route(
                "studio",
                None,
                &[studio.clone(), mini.clone()],
                Some(&studio)
            ),
            Some(Route {
                host: "studio".into(),
                via: studio.clone(),
            })
        );
        // Another compute node: this node's control plane relays to it.
        let relayed = route("mini", None, std::slice::from_ref(&studio), Some(&studio)).unwrap();
        assert_eq!(
            relayed,
            Route {
                host: "mini".into(),
                via: studio.clone(),
            }
        );
        assert_eq!(relayed.notice(Locale::En), "Connecting to mini via studio…");
        assert_eq!(relayed.notice(Locale::Zh), "正在通过 studio 连接到 mini…");
        let direct = route("studio", None, std::slice::from_ref(&studio), Some(&studio)).unwrap();
        assert_eq!(direct.notice(Locale::En), "Connecting to studio…");
        assert_eq!(direct.notice(Locale::Zh), "正在连接到 studio…");
        // Paired with it directly as well: no relay.
        assert_eq!(
            route("mini", None, &[studio.clone(), mini.clone()], Some(&studio))
                .unwrap()
                .via,
            mini
        );
        // Not a compute node, or its control plane is not paired: no way.
        assert_eq!(
            route("mini", None, std::slice::from_ref(&studio), None),
            None
        );
        assert_eq!(route("mini", None, &[], Some(&studio)), None);
        let en = unroutable("webway::chair", "mini", Locale::En);
        assert!(
            en.contains("runs on mini") && en.contains("senate setup remote connect mini"),
            "{en}"
        );
    }

    /// A compute node `macbook` of control plane `studio`, paired with it
    /// alone (the pairing's file names it; no test dials it).
    pub(crate) fn node_home() -> (tempfile::TempDir, Paths) {
        let home = crate::testenv::short_tempdir().unwrap();
        let paths = Paths::new(home.path());
        std::fs::write(
            paths.config(),
            "[remote]\nmachine_name = \"macbook\"\n\n[node]\nhub = \"studio\"\n",
        )
        .unwrap();
        let machines = paths.home().join("remote").join("machines");
        std::fs::create_dir_all(&machines).unwrap();
        std::fs::write(machines.join("studio.json"), "{}").unwrap();
        (home, paths)
    }

    /// The node's daemon, listening from now: answers each request in
    /// turn with `replies` (the request's `op` first, to check), then
    /// stops listening, so a request not expected fails at once.
    pub(crate) fn daemon(
        paths: &Paths,
        replies: Vec<(&'static str, ipc::Reply)>,
    ) -> impl Future<Output = ()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let socket = crate::local::Listener::bind(paths.socket()).unwrap();
        async move {
            for (op, reply) in replies {
                let (stream, _) = socket.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let asked: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(asked["op"], op, "{line}");
                let line = format!("{}\n", serde_json::to_string(&reply).unwrap());
                stream.get_mut().write_all(line.as_bytes()).await.unwrap();
            }
        }
    }

    /// The cluster as the node's daemon lists it: one session here, the
    /// chair on the control plane, a senator on another node.
    pub(crate) fn cluster_listing() -> ipc::Reply {
        let on = |primary: &str, alias: &str, machine: &str| {
            let mut row = row(primary, Some(alias), HostState::Running);
            row.machine = Some(machine.to_owned());
            row
        };
        ipc::Reply::ok(&ipc::SessionsReply {
            rows: vec![
                on("claude-1", "builder", "macbook"),
                on("agy-9", "main", "studio"),
                on("codex-7", "docs", "mini"),
            ],
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn a_compute_node_finds_the_chair_on_its_control_plane() {
        let (_home, paths) = node_home();
        let chair = [senator("agy-9")];
        let daemon = daemon(&paths, vec![("sessions", cluster_listing())]);
        let (found, ()) = tokio::join!(find(&paths, "webway::chair", Target::Role(&chair)), daemon);
        assert_eq!(
            found.unwrap(),
            Some(Found {
                route: Route {
                    host: "studio".into(),
                    via: name("studio"),
                },
                session: Some("s-agy-9".into()),
            })
        );
    }

    #[tokio::test]
    async fn a_compute_node_reaches_another_node_through_its_control_plane() {
        // `mini` is not paired here: the control plane's pairing relays.
        let (_home, paths) = node_home();
        let served = daemon(&paths, vec![("sessions", cluster_listing())]);
        let (found, ()) = tokio::join!(
            find(&paths, "docs", Target::Named("refund-v2::docs")),
            served
        );
        let found = found.unwrap().unwrap();
        assert_eq!(
            found.route,
            Route {
                host: "mini".into(),
                via: name("studio"),
            }
        );
        assert_eq!(found.session.as_deref(), Some("s-codex-7"));
        // By its session ID too, as `--session` names it.
        let (_home, paths) = node_home();
        let served = daemon(&paths, vec![("sessions", cluster_listing())]);
        let (found, ()) = tokio::join!(
            find(&paths, "s-codex-7", Target::Named("s-codex-7")),
            served
        );
        assert_eq!(found.unwrap().unwrap().route.host, "mini");
    }

    #[tokio::test]
    async fn a_session_here_or_nowhere_is_not_routed() {
        for written in ["builder", "nobody"] {
            let (_home, paths) = node_home();
            let served = daemon(&paths, vec![("sessions", cluster_listing())]);
            let (found, ()) = tokio::join!(find(&paths, written, Target::Named(written)), served);
            assert_eq!(found.unwrap(), None, "{written}");
        }
    }

    #[tokio::test]
    async fn a_host_with_no_paired_route_says_how_to_get_one() {
        // Not a compute node, and paired with nothing.
        let home = crate::testenv::short_tempdir().unwrap();
        let paths = Paths::new(home.path());
        std::fs::write(paths.config(), "[remote]\nmachine_name = \"studio\"\n").unwrap();
        let mut there = row("codex-7", Some("docs"), HostState::Running);
        there.machine = Some("mini".into());
        let listing = ipc::Reply::ok(&ipc::SessionsReply {
            rows: vec![there],
            ..Default::default()
        });
        let served = daemon(&paths, vec![("sessions", listing)]);
        let (found, ()) = tokio::join!(find(&paths, "docs", Target::Named("docs")), served);
        let error = found.unwrap_err().to_string();
        assert!(
            error.contains("docs runs on mini")
                && error.contains("senate setup remote connect mini"),
            "{error}"
        );
    }

    #[test]
    fn a_row_elsewhere_is_one_another_machine_names() {
        let mut there = row("codex-2", Some("builder"), HostState::Running);
        assert_eq!(elsewhere(&there, "macbook"), None);
        there.machine = Some("macbook".into());
        assert_eq!(elsewhere(&there, "macbook"), None);
        there.machine = Some("studio".into());
        assert_eq!(elsewhere(&there, "macbook"), Some("studio"));
        let said = only_on_its_machine(
            "refund-v2::builder",
            "studio",
            "senate session resume refund-v2::builder",
            Locale::En,
        );
        assert!(
            said.contains("runs on studio")
                && said.contains("`senate session resume refund-v2::builder` on studio"),
            "{said}"
        );
        // A stop at once is relayed, so a graceful one names it.
        let stop = graceful_stop_elsewhere("refund-v2::builder", "studio", Locale::En);
        assert!(
            stop.contains("`senate session stop refund-v2::builder` on studio")
                && stop.contains("`senate session stop --force refund-v2::builder`"),
            "{stop}"
        );
        assert!(
            graceful_stop_elsewhere("refund-v2::builder", "studio", Locale::Zh).contains("--force")
        );
    }
}
