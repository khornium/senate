//! `senate machines`: this control plane and its compute nodes.

use std::fmt::Write as _;

use chrono::{DateTime, Utc};
use senate_core::Locale;

use super::{Paths, Request, daemon_call, print_json, runtime};
use crate::BridgeConfig;
use crate::ipc::{MachineInfo, MachinesReply};

/// The widest the PROFILES cell grows before the rest are counted.
const PROFILE_COLUMNS: usize = 32;

fn width(text: &str) -> usize {
    crate::acp::tui::visible_width(text)
}

pub(super) fn run(json: bool) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let reply: MachinesReply = runtime(false)?.block_on(daemon_call(&paths, &Request::Machines))?;
    if json {
        return print_json(&reply);
    }
    let locale = BridgeConfig::locale_at(&paths.config());
    println!("{}", render(&reply, Utc::now(), locale));
    Ok(())
}

/// One line a machine, under a header, in aligned columns.
fn render(reply: &MachinesReply, now: DateTime<Utc>, locale: Locale) -> String {
    if reply.machines.is_empty() {
        return locale
            .pick("没有已知的机器。", "No machines known.")
            .to_owned();
    }
    let header = [
        locale.pick("名称", "NAME"),
        locale.pick("状态", "STATUS"),
        locale.pick("角色", "ROLE"),
        locale.pick("系统/架构", "OS/ARCH"),
        locale.pick("会话", "SESSIONS"),
        locale.pick("启动配置", "PROFILES"),
    ];
    let lines: Vec<[String; 6]> = reply
        .machines
        .iter()
        .map(|machine| {
            [
                machine.name.clone(),
                with_update(
                    status(machine, machine.name == reply.local, now, locale),
                    machine,
                    locale,
                ),
                role(machine, locale),
                os_arch(machine),
                machine.session_count.to_string(),
                profiles(machine),
            ]
        })
        .collect();
    let mut widths = header.map(width);
    for line in &lines {
        for (w, cell) in widths.iter_mut().zip(line) {
            *w = (*w).max(width(cell));
        }
    }
    let mut out = String::new();
    let mut row = |cells: [&str; 6]| {
        let mut line = String::new();
        for (cell, w) in cells.iter().zip(widths) {
            let pad = w.saturating_sub(width(cell));
            let _ = write!(line, "{cell}{}  ", " ".repeat(pad));
        }
        out.push_str(line.trim_end());
        out.push('\n');
    };
    row(header);
    for line in &lines {
        row(line.each_ref().map(String::as_str));
    }
    out.trim_end().to_owned()
}

/// `here`: the machine that answered (a node lists its control plane's
/// machines, itself among them).
fn status(machine: &MachineInfo, here: bool, now: DateTime<Utc>, locale: Locale) -> String {
    if machine.online {
        return if here {
            locale.pick("在线（本机）", "online (here)")
        } else {
            locale.pick("在线", "online")
        }
        .to_owned();
    }
    let offline = locale.pick("离线", "offline");
    match machine
        .last_seen
        .and_then(|at| DateTime::<Utc>::from_timestamp(at, 0))
    {
        Some(at) => {
            let ago = crate::sessions::short((now - at).num_seconds().max(0).unsigned_abs());
            locale.pick(
                format!("{offline}（{ago}前）"),
                format!("{offline} ({ago} ago)"),
            )
        }
        None => offline.to_owned(),
    }
}

/// `status`, and where the machine's update stands when there is
/// something to say: an update in progress or failed, else a newer
/// release it knows of.
fn with_update(status: String, machine: &MachineInfo, locale: Locale) -> String {
    match update_note(machine, locale) {
        Some(note) => locale.pick(format!("{status}，{note}"), format!("{status}, {note}")),
        None => status,
    }
}

fn update_note(machine: &MachineInfo, locale: Locale) -> Option<String> {
    match machine.update_phase.as_deref() {
        Some("staged" | "swapped") => {
            return Some(locale.pick("更新中…", "updating…").to_owned());
        }
        Some("failed") => return Some(locale.pick("更新失败", "update failed").to_owned()),
        _ => {}
    }
    let version = machine
        .update_available
        .as_deref()
        .filter(|version| !version.is_empty())?;
    let version = version.trim_start_matches('v');
    Some(locale.pick(format!("可更新到 v{version}"), format!("update v{version}")))
}

fn role(machine: &MachineInfo, locale: Locale) -> String {
    if machine.is_local {
        locale.pick("控制平面", "control plane")
    } else {
        locale.pick("节点", "node")
    }
    .to_owned()
}

fn os_arch(machine: &MachineInfo) -> String {
    match (machine.os.as_str(), machine.arch.as_str()) {
        ("", "") => "-".to_owned(),
        (os, "") => os.to_owned(),
        ("", arch) => arch.to_owned(),
        (os, arch) => format!("{os}/{arch}"),
    }
}

/// The profile names, comma-joined while they fit [`PROFILE_COLUMNS`];
/// the rest as a count.
fn profiles(machine: &MachineInfo) -> String {
    if machine.profiles.is_empty() {
        return "-".to_owned();
    }
    let mut out = String::new();
    let mut shown = 0;
    for profile in &machine.profiles {
        let more = machine.profiles.len() - shown;
        let sep = if shown == 0 { "" } else { ", " };
        let room = if more > 1 {
            PROFILE_COLUMNS - 5
        } else {
            PROFILE_COLUMNS
        };
        if shown > 0 && width(&out) + sep.len() + width(&profile.name) > room {
            break;
        }
        out.push_str(sep);
        out.push_str(&profile.name);
        shown += 1;
    }
    if shown < machine.profiles.len() {
        let _ = write!(out, " +{}", machine.profiles.len() - shown);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::NodeProfile;

    fn machine(name: &str, is_local: bool, online: bool) -> MachineInfo {
        MachineInfo {
            name: name.to_owned(),
            is_local,
            online,
            os: "macos".to_owned(),
            arch: "aarch64".to_owned(),
            version: "0.35.0".to_owned(),
            connected_at: None,
            last_seen: None,
            profiles: Vec::new(),
            trusted_repos: Vec::new(),
            session_count: 0,
            hardware: None,
            update_capable: false,
            update_available: None,
            update_phase: None,
        }
    }

    fn profile(name: &str) -> NodeProfile {
        NodeProfile {
            name: name.to_owned(),
            runtime: "claude".to_owned(),
            note: String::new(),
        }
    }

    #[test]
    fn each_machine_is_one_aligned_line_the_control_plane_first() {
        let now = Utc::now();
        let mut studio = machine("studio", true, true);
        studio.session_count = 3;
        studio.profiles = vec![profile("review"), profile("docs")];
        let mut mini = machine("mini", false, true);
        mini.arch = "x86_64".to_owned();
        mini.os = "linux".to_owned();
        mini.session_count = 1;
        let mut laptop = machine("laptop", false, false);
        laptop.last_seen = Some((now - chrono::Duration::hours(3)).timestamp());
        laptop.os = String::new();
        laptop.arch = String::new();
        let reply = MachinesReply {
            local: "studio".to_owned(),
            machines: vec![studio, mini, laptop],
        };
        let text = render(&reply, now, Locale::En);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert_eq!(
            lines[0].split_whitespace().collect::<Vec<_>>(),
            ["NAME", "STATUS", "ROLE", "OS/ARCH", "SESSIONS", "PROFILES"]
        );
        let column = |name: &str| lines[0].find(name).unwrap();
        let cell =
            |line: &str, from: &str, to: &str| line[column(from)..column(to)].trim().to_owned();
        assert_eq!(cell(lines[1], "STATUS", "ROLE"), "online (here)");
        assert_eq!(cell(lines[1], "ROLE", "OS/ARCH"), "control plane");
        assert_eq!(cell(lines[1], "OS/ARCH", "SESSIONS"), "macos/aarch64");
        assert_eq!(cell(lines[1], "SESSIONS", "PROFILES"), "3");
        assert_eq!(&lines[1][column("PROFILES")..], "review, docs");
        assert!(lines[2].starts_with("mini "), "{text}");
        assert_eq!(cell(lines[2], "STATUS", "ROLE"), "online");
        assert_eq!(cell(lines[2], "ROLE", "OS/ARCH"), "node");
        assert_eq!(cell(lines[2], "OS/ARCH", "SESSIONS"), "linux/x86_64");
        assert!(lines[2].ends_with('-'), "{text}");
        assert_eq!(cell(lines[3], "STATUS", "ROLE"), "offline (3h ago)");
        assert_eq!(cell(lines[3], "OS/ARCH", "SESSIONS"), "-");
        assert!(text.lines().all(|line| line.len() <= 80), "{text}");
    }

    #[test]
    fn many_profiles_are_cut_to_a_count() {
        let mut node = machine("mini", false, true);
        node.profiles = [
            "review",
            "docs",
            "fast",
            "deep-thinker",
            "triage",
            "release",
        ]
        .map(profile)
        .to_vec();
        let cell = profiles(&node);
        assert!(cell.len() <= PROFILE_COLUMNS, "{cell}");
        assert!(cell.starts_with("review, docs, fast"), "{cell}");
        assert_eq!(cell, "review, docs, fast +3");
        node.profiles.truncate(1);
        assert_eq!(profiles(&node), "review");
        node.profiles = vec![profile(&"x".repeat(40))];
        assert_eq!(profiles(&node), "x".repeat(40), "one name is never dropped");
    }

    #[test]
    fn the_status_says_where_an_update_stands() {
        let now = Utc::now();
        let mut studio = machine("studio", true, true);
        studio.update_available = Some("0.38.0".to_owned());
        let mut mini = machine("mini", false, true);
        mini.update_available = Some("v0.38.0".to_owned());
        mini.update_phase = Some("swapped".to_owned());
        let mut laptop = machine("laptop", false, true);
        laptop.update_phase = Some("failed".to_owned());
        let mut quiet = machine("quiet", false, true);
        quiet.update_phase = Some("idle".to_owned());
        quiet.update_available = Some(String::new());
        let reply = MachinesReply {
            local: "studio".to_owned(),
            machines: vec![studio, mini, laptop, quiet],
        };
        let text = render(&reply, now, Locale::En);
        let lines: Vec<&str> = text.lines().collect();
        let column = |name: &str| lines[0].find(name).unwrap();
        let cell = |line: &str| line[column("STATUS")..column("ROLE")].trim().to_owned();
        assert_eq!(cell(lines[1]), "online (here), update v0.38.0");
        assert_eq!(cell(lines[2]), "online, updating…");
        assert_eq!(cell(lines[3]), "online, update failed");
        assert_eq!(cell(lines[4]), "online");
        assert_eq!(
            &lines[1][column("ROLE")..column("OS/ARCH")],
            "control plane  "
        );
        let zh = render(&reply, now, Locale::Zh);
        assert!(zh.contains("可更新到 v0.38.0"), "{zh}");
        assert!(zh.contains("更新中…"), "{zh}");
    }

    #[test]
    fn no_machines_says_so() {
        assert_eq!(
            render(&MachinesReply::default(), Utc::now(), Locale::En),
            "No machines known."
        );
    }
}
