//! `senate setup node`: make this machine a compute node of a control
//! plane, and show how it stands.

use std::io::{self, Write as _};

use anyhow::{Context, bail};
use clap::Subcommand;

use crate::BridgeConfig;
use crate::config::{NodeConfig, join_node};
use crate::ipc::{MachinesReply, Request, StatusReply};
use crate::paths::Paths;
use crate::remote::{self, Client};
use senate_core::Name;

#[derive(Subcommand)]
pub(super) enum Command {
    /// Pair with a control plane as its compute node and set [node].
    ///
    /// On the control plane, make the code with
    /// `senate setup remote pair --node --expires never`. This pairs with
    /// it, checks that the grant is a node grant, and writes
    /// `[node] hub = "<name>"` to senate.toml. Restart senated after.
    #[command(after_help = "Examples:
  senate setup node join <code> --name studio
  senate setup node join <code> --name studio \\
      --address studio.mesh:7443 --replace-local")]
    Join {
        /// The pairing code, or its senate://pair link (read from stdin
        /// when left out).
        code: Option<String>,
        /// The control plane's name here (its paired machine profile).
        #[arg(long, default_value = "hub")]
        name: Name,
        /// This machine's name on the control plane (default: its
        /// [remote] machine_name, else its host name).
        #[arg(long)]
        device: Option<Name>,
        /// Another host:port the control plane answers at, tried when its
        /// paired address does not connect (repeatable).
        #[arg(long = "address", value_name = "HOST:PORT")]
        addresses: Vec<String>,
        /// Remove this machine's own [local] Senate from senate.toml.
        #[arg(long)]
        replace_local: bool,
    },
    /// Show whether this machine is a compute node and its connection.
    Status {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

pub(super) fn run(command: Command) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    match command {
        Command::Join {
            code,
            name,
            device,
            addresses,
            replace_local,
        } => join(&paths, code, name, device, addresses, replace_local),
        Command::Status { json } => status(&paths, json),
    }
}

fn join(
    paths: &Paths,
    code: Option<String>,
    hub: Name,
    device: Option<Name>,
    addresses: Vec<String>,
    replace_local: bool,
) -> anyhow::Result<()> {
    let locale = BridgeConfig::locale_at(&paths.config());
    let config_path = paths.config();
    let text = std::fs::read_to_string(&config_path).with_context(|| {
        format!(
            "{} is missing: write it with `person = \"<your handle>\"` (as on the control plane) first",
            config_path.display()
        )
    })?;
    let node = NodeConfig {
        hub: hub.clone(),
        addresses,
    };
    let device = device.unwrap_or_else(|| {
        remote::local_machine_name(paths)
            .parse()
            .unwrap_or_else(|_| hub.clone())
    });
    let changes_name = remote::local_machine_name(paths) != device.as_str();
    // Everything that would refuse the file, before anything is paired.
    let joined = join_node(&text, &node, changes_name.then_some(&device), replace_local)
        .map_err(anyhow::Error::msg)?;
    node.validate(
        &Default::default(),
        &BridgeConfig::new("", "", device.clone()),
    )
    .map_err(anyhow::Error::msg)?;
    if remote::paired(paths, &hub) {
        bail!(
            "{hub} is already paired here; pick another --name, or forget it first by removing ~/.senate/remote/machines/{hub}.json"
        );
    }
    let code = match code {
        Some(code) => code,
        None => {
            print!(
                "{}",
                locale.pick(
                    "请粘贴控制面的配对码：",
                    "Paste the control plane's pairing code: "
                )
            );
            io::stdout().flush()?;
            let mut value = String::new();
            io::stdin().read_line(&mut value)?;
            value.trim().to_owned()
        }
    };
    anyhow::ensure!(!code.is_empty(), "no code entered");
    let rt = super::runtime(false)?;
    rt.block_on(crate::daemon::approval_guard::check_host_process_tree(
        locale,
    ))?;
    let granted = rt.block_on(Client::pair(paths, &hub, device.clone(), &code))?;
    if !granted.scopes.node {
        let _ = remote::forget(paths, &hub);
        bail!(
            "{hub} granted this machine no node grant: on the control plane, make the code with `senate setup remote pair --node --expires never`, revoke this device there (`senate setup remote revoke {}`), and join again",
            granted.id
        );
    }
    std::fs::write(&config_path, joined)
        .with_context(|| format!("writing {}", config_path.display()))?;
    println!(
        "{}",
        locale.pick(
            format!(
                "已作为 {device} 加入控制面 {hub}（{}）。重启 senated 以节点模式运行：senate setup service restart",
                granted.expiry_text()
            ),
            format!(
                "Joined control plane {hub} as {device} ({}). Restart senated to run as its node: senate setup service restart",
                granted.expiry_text()
            ),
        )
    );
    Ok(())
}

#[derive(serde::Serialize)]
struct NodeView {
    node_mode: bool,
    hub: Option<String>,
    addresses: Vec<String>,
    machine: String,
    daemon_running: bool,
    connected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    machines: Option<MachinesReply>,
}

fn status(paths: &Paths, json: bool) -> anyhow::Result<()> {
    let node = NodeConfig::load(&paths.config())?;
    let rt = super::runtime(false)?;
    let status: Option<StatusReply> = rt
        .block_on(super::daemon_call(paths, &Request::Status))
        .ok();
    let machines: Option<MachinesReply> = status.as_ref().and_then(|_| {
        rt.block_on(super::daemon_call(paths, &Request::Machines))
            .ok()
    });
    let live = status.as_ref().and_then(|status| status.node.clone());
    let view = NodeView {
        node_mode: node.is_some(),
        hub: node.as_ref().map(|node| node.hub.to_string()),
        addresses: node
            .as_ref()
            .map(|node| node.addresses.clone())
            .unwrap_or_default(),
        machine: live.as_ref().map_or_else(
            || remote::local_machine_name(paths),
            |live| live.machine.clone(),
        ),
        daemon_running: status.is_some(),
        connected: live.as_ref().map(|live| live.connected),
        machines,
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&view)?);
        return Ok(());
    }
    print!("{}", render(&view));
    Ok(())
}

fn render(view: &NodeView) -> String {
    let mut out = String::new();
    let Some(hub) = &view.hub else {
        out.push_str("Node mode: off (no [node] in senate.toml)\n");
        out.push_str(&format!("This machine: {}\n", view.machine));
        out.push_str("Join a control plane: senate setup node join <code> --name <hub>\n");
        return out;
    };
    out.push_str(&format!("Node mode: on, control plane {hub}\n"));
    out.push_str(&format!("This machine: {}\n", view.machine));
    if !view.addresses.is_empty() {
        out.push_str(&format!(
            "Fallback addresses: {}\n",
            view.addresses.join(", ")
        ));
    }
    let link = match (view.daemon_running, view.connected) {
        (false, _) => "daemon not running (senate setup service status)",
        (true, Some(true)) => "connected",
        (true, Some(false)) => "not connected (reconnecting)",
        (true, None) => "daemon not in node mode yet (restart senated)",
    };
    out.push_str(&format!("Control plane: {link}\n"));
    if let Some(machines) = &view.machines {
        for machine in &machines.machines {
            let state = if machine.online { "online" } else { "offline" };
            out.push_str(&format!(
                "  {:<20} {:<8} {} session(s)\n",
                machine.name, state, machine.session_count
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_says_whether_the_node_is_connected() {
        let mut view = NodeView {
            node_mode: true,
            hub: Some("studio".into()),
            addresses: vec!["studio.mesh:7443".into()],
            machine: "laptop".into(),
            daemon_running: true,
            connected: Some(true),
            machines: None,
        };
        let text = render(&view);
        assert!(text.contains("control plane studio"));
        assert!(text.contains("Control plane: connected"));
        assert!(text.contains("studio.mesh:7443"));
        view.connected = Some(false);
        assert!(render(&view).contains("reconnecting"));
        view.daemon_running = false;
        assert!(render(&view).contains("not running"));
        view.hub = None;
        assert!(render(&view).contains("Node mode: off"));
        assert!(render(&view).lines().all(|line| line.chars().count() <= 80));
    }
}
