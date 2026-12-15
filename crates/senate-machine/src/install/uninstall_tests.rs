#![allow(clippy::unwrap_used)]

use super::*;

const EXE: &str = if cfg!(windows) {
    "C:/opt/bin/senate"
} else {
    "/opt/bin/senate"
};
const OLD_EXE: &str = if cfg!(windows) {
    "C:/old/senate"
} else {
    "/old/senate"
};
const OLD_BRIDGE: &str = if cfg!(windows) {
    "C:/old/senate-bridge"
} else {
    "/old/senate-bridge"
};
const NEW_EXE: &str = if cfg!(windows) {
    "C:/new/bin/senate"
} else {
    "/new/bin/senate"
};

fn options(dir: &Path) -> InstallOptions {
    let claude = dir.join("claude");
    InstallOptions {
        exe: EXE.into(),
        user_config: claude.join(".claude.json"),
        claude_dir: claude,
        config_dir_env: None,
        claude_bin: dir.join("nonexistent-claude"),
        codex_config: Some(dir.join("codex").join("config.toml")),
        gemini_dir: Some(dir.join("gemini")),
        locale: Locale::En,
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// Install everything into a fake home, as `setup install --yes` would
/// write the files (the Claude MCP server goes through the CLI, so it is
/// written into `.claude.json` by hand).
fn installed(dir: &Path) -> InstallOptions {
    let opts = options(dir);
    std::fs::create_dir_all(&opts.claude_dir).unwrap();
    let plan = super::super::plan(&opts).unwrap();
    for client in plan.harnesses(None) {
        client.apply_config(&opts).unwrap();
    }
    write_settings(
        &plan.claude.settings_path,
        plan.claude.settings_existed,
        &plan.claude.settings_after,
        &plan.claude.settings_order,
    )
    .unwrap();
    std::fs::create_dir_all(opts.command_path().parent().unwrap()).unwrap();
    std::fs::write(opts.command_path(), command_md(Locale::En)).unwrap();
    std::fs::write(
        &opts.user_config,
        serde_json::to_string(&json!({"mcpServers": {
            "senate": {"type": "stdio", "command": EXE, "args": ["mcp"]},
            "other": {"command": "/usr/bin/other", "args": []}
        }}))
        .unwrap(),
    )
    .unwrap();
    opts
}

fn state(opts: &InstallOptions, harness: Harness) -> HarnessState {
    statuses(opts)
        .into_iter()
        .find(|s| s.harness == harness)
        .unwrap()
        .state
        .unwrap()
}

#[test]
fn claude_hooks_go_and_the_persons_stay() {
    let mut settings = json!({
        "model": "opus",
        "crossSessionInbound": "accept",
        "hooks": {
            "SessionStart": [
                {"matcher": "startup", "hooks": [{"type": "command", "command": "echo hi"}]},
                {"hooks": [{"type": "command", "command": format!("{OLD_BRIDGE} hook session-start")}]}
            ],
            "Stop": [{"hooks": [
                {"type": "command", "command": "say done"},
                {"type": "command", "command": format!("{EXE} hook stop --runtime claude")}
            ]}],
            "PreToolUse": [{"hooks": [{"type": "command", "command": format!("{EXE} hook session-start")}]}]
        }
    });
    let removed = strip_claude_hooks(&mut settings, Path::new(EXE)).unwrap();
    assert_eq!(removed.len(), 2, "{removed:?}");
    assert_eq!(
        settings["hooks"]["SessionStart"],
        json!([{"matcher": "startup", "hooks": [{"type": "command", "command": "echo hi"}]}])
    );
    assert_eq!(
        settings["hooks"]["Stop"],
        json!([{"hooks": [{"type": "command", "command": "say done"}]}]),
        "a group shared with the person's hook keeps theirs"
    );
    assert!(
        settings["hooks"].get("PreToolUse").is_some(),
        "only the events Senate installs are touched"
    );
    assert_eq!(settings["model"], "opus");
    assert!(
        strip_claude_hooks(&mut settings, Path::new(EXE))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn claude_cross_session_setting_is_the_persons_without_senate() {
    let dir = tempfile::tempdir().unwrap();
    let opts = options(dir.path());
    std::fs::create_dir_all(&opts.claude_dir).unwrap();
    std::fs::write(opts.settings_path(), r#"{"crossSessionInbound": "accept"}"#).unwrap();
    let plan = plan(&opts, true).unwrap();
    assert!(plan.claude.as_ref().unwrap().settings.removed.is_empty());
}

#[test]
fn uninstall_removes_only_senates_entries_and_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let opts = installed(dir.path());
    let codex_path = opts.codex_config.clone().unwrap();
    let gemini = opts.gemini_dir.clone().unwrap();
    let agy_cfg = gemini.join("config");

    // The person's own entries, beside Senate's.
    let mut codex_text = std::fs::read_to_string(&codex_path).unwrap();
    codex_text.insert_str(
        0,
        "# mine\nmodel = \"gpt-6\"\n\n[mcp_servers.other]\nurl = \"https://other.example/mcp\" # keep me\n\n",
    );
    codex_text.push_str(
        "\n[[hooks.Stop]]\n[[hooks.Stop.hooks]]\ntype = \"command\"\ncommand = \"say done\"\n",
    );
    std::fs::write(&codex_path, &codex_text).unwrap();
    let mut mcp = read_json(&agy_cfg.join("mcp_config.json"));
    mcp["mcpServers"]["other"] = json!({"url": "https://x"});
    std::fs::write(agy_cfg.join("mcp_config.json"), mcp.to_string()).unwrap();
    let mut hooks = read_json(&agy_cfg.join("hooks.json"));
    hooks["lint"] = json!({"PostToolUse": [{"command": "./lint.sh"}]});
    std::fs::write(agy_cfg.join("hooks.json"), hooks.to_string()).unwrap();
    let agy_settings = gemini.join("antigravity-cli").join("settings.json");
    let mut grants = read_json(&agy_settings);
    grants["permissions"]["allow"] = json!(["command(ls)", agy::GRANT]);
    std::fs::write(&agy_settings, grants.to_string()).unwrap();
    let mut claude = read_json(&opts.settings_path());
    claude["hooks"]["Stop"].as_array_mut().unwrap().insert(
        0,
        json!({"hooks": [{"type": "command", "command": "say done"}]}),
    );
    std::fs::write(opts.settings_path(), claude.to_string()).unwrap();

    for harness in Harness::ALL {
        assert_eq!(state(&opts, harness), HarnessState::Current, "{harness:?}");
    }

    // A dry run names each removal and writes nothing.
    let dry = plan(&opts, true).unwrap();
    assert!(!dry.is_noop());
    let text = render(&dry, &opts, false);
    assert!(
        text.contains("(dry run: nothing is written without --yes)"),
        "{text}"
    );
    assert!(
        text.contains("nonexistent-claude") && text.contains("mcp remove --scope user senate"),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "- hooks.SessionStart: {EXE} hook session-start --runtime claude"
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!("- mcp_servers.senate: {EXE} mcp --runtime codex")),
        "{text}"
    );
    assert!(
        text.contains("- permissions.allow: mcp(senate/*)"),
        "{text}"
    );
    for theirs in [
        "other.example",
        "say done",
        "lint.sh",
        "command(ls)",
        "echo hi",
    ] {
        assert!(!text.contains(theirs), "{theirs}: {text}");
    }
    assert_eq!(std::fs::read_to_string(&codex_path).unwrap(), codex_text);

    // Apply without the Claude MCP server (that is the `claude` CLI's).
    let mut files_only = dry.clone();
    files_only.claude.as_mut().unwrap().mcp = Entry::Absent;
    apply(&files_only, &opts).unwrap();

    let claude = read_json(&opts.settings_path());
    assert_eq!(
        claude,
        json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "say done"}]}]}})
    );
    assert!(!opts.command_path().exists());
    assert!(opts.settings_path().with_extension("json.bak").exists());

    let codex = std::fs::read_to_string(&codex_path).unwrap();
    assert!(codex.starts_with("# mine\nmodel = \"gpt-6\""), "{codex}");
    assert!(
        codex.contains("url = \"https://other.example/mcp\" # keep me"),
        "{codex}"
    );
    assert!(!codex.contains("senate"), "{codex}");
    let parsed: toml::Value = codex.parse().unwrap();
    assert_eq!(
        parsed["hooks"]["Stop"][0]["hooks"][0]["command"].as_str(),
        Some("say done")
    );
    assert!(parsed["hooks"].get("state").is_none(), "{codex}");

    let mcp = read_json(&agy_cfg.join("mcp_config.json"));
    assert_eq!(mcp, json!({"mcpServers": {"other": {"url": "https://x"}}}));
    let hooks = read_json(&agy_cfg.join("hooks.json"));
    assert_eq!(
        hooks,
        json!({"lint": {"PostToolUse": [{"command": "./lint.sh"}]}})
    );
    assert_eq!(
        read_json(&agy_settings)["permissions"]["allow"],
        json!(["command(ls)"])
    );

    // Again: nothing left of Senate's but the Claude server the CLI removes.
    let again = plan(&opts, true).unwrap();
    assert!(!again.codex.as_ref().unwrap().found());
    assert!(!again.agy.as_ref().unwrap().found());
    let claude = again.claude.as_ref().unwrap();
    assert!(claude.settings.removed.is_empty() && claude.command == Entry::Absent);
    std::fs::write(&opts.user_config, r#"{"mcpServers": {}}"#).unwrap();
    let done = plan(&opts, true).unwrap();
    assert!(done.is_noop());
    assert!(render(&done, &opts, false).contains("Nothing to remove"));
    for harness in Harness::ALL {
        assert_eq!(state(&opts, harness), HarnessState::Missing, "{harness:?}");
    }
}

#[test]
fn foreign_senate_entries_are_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let opts = options(dir.path());
    let codex = opts.codex_config.clone().unwrap();
    std::fs::create_dir_all(codex.parent().unwrap()).unwrap();
    let original = "[mcp_servers.senate]\ncommand = \"/usr/bin/other-senate-tool\"\n";
    std::fs::write(&codex, original).unwrap();
    let cfg = opts.gemini_dir.clone().unwrap().join("config");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(
        cfg.join("hooks.json"),
        r#"{"senate": {"Stop": [{"command": "./mine.sh"}]}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(&opts.claude_dir).unwrap();
    std::fs::write(
        &opts.user_config,
        r#"{"mcpServers": {"senate": {"command": "npx", "args": ["senate-mcp"]}}}"#,
    )
    .unwrap();
    std::fs::create_dir_all(opts.command_path().parent().unwrap()).unwrap();
    std::fs::write(opts.command_path(), "my own /senate").unwrap();

    let plan = plan(&opts, true).unwrap();
    assert!(plan.is_noop(), "{plan:#?}");
    let text = render(&plan, &opts, false);
    assert!(text.contains("kept mcp_servers.senate"), "{text}");
    assert!(text.contains("kept MCP server `senate`"), "{text}");
    assert!(
        !text.contains("other-senate-tool")
            && !text.contains("npx")
            && !text.contains("senate-mcp")
    );
    assert!(text.contains("kept hooks.json: senate"), "{text}");
    apply(&plan, &opts).unwrap();
    assert_eq!(std::fs::read_to_string(&codex).unwrap(), original);
    assert!(opts.command_path().exists());
    for harness in Harness::ALL {
        assert_eq!(state(&opts, harness), HarnessState::Foreign, "{harness:?}");
    }
}

#[test]
fn a_user_hook_after_senates_keeps_its_codex_trust() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let installed = codex::plan(&path, EXE).unwrap();
    std::fs::write(&path, &installed.after).unwrap();
    let key = |g: usize| {
        format!(
            "{}:stop:{g}:0",
            std::path::absolute(&path).unwrap().display()
        )
    };
    let mut text = installed.after.clone();
    text.push_str(&format!(
        "\n[[hooks.Stop]]\n[[hooks.Stop.hooks]]\ntype = \"command\"\ncommand = \"say done\"\n\n[hooks.state.'{}']\ntrusted_hash = \"sha256:mine\"\n",
        key(1)
    ));
    std::fs::write(&path, &text).unwrap();
    let parsed: toml::Value = text.parse().unwrap();
    assert!(
        parsed["hooks"]["state"].get(key(0)).is_some(),
        "install trusted its own hook"
    );

    let removal = plan_codex(&path, Path::new(EXE)).unwrap();
    assert!(
        removal
            .trust
            .contains(&format!("- hooks.state.'{}'", key(0))),
        "{:?}",
        removal.trust
    );
    let after: toml::Value = removal.after.parse().unwrap();
    let states = after["hooks"]["state"].as_table().unwrap();
    assert_eq!(states.len(), 1, "{}", removal.after);
    assert_eq!(
        states[&key(0)]["trusted_hash"].as_str(),
        Some("sha256:mine")
    );
    assert_eq!(
        after["hooks"]["Stop"][0]["hooks"][0]["command"].as_str(),
        Some("say done")
    );
}

#[test]
fn inline_codex_hooks_are_removed_too() {
    let mut doc: DocumentMut = format!(
        "hooks.SessionStart = [{{ hooks = [{{ type = \"command\", command = \"{OLD_EXE} hook session-start --codex\" }}] }}, {{ hooks = [{{ type = \"command\", command = \"echo hi\" }}] }}]\n"
    )
    .parse()
    .unwrap();
    let cfg_path = if cfg!(windows) {
        "C:/x/config.toml"
    } else {
        "/x/config.toml"
    };
    let (removed, _, mcp) = strip_codex(&mut doc, cfg_path).unwrap();
    assert_eq!(removed.len(), 1, "{removed:?}");
    assert_eq!(mcp, Entry::Absent);
    let parsed: toml::Value = doc.to_string().parse().unwrap();
    assert_eq!(parsed["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
    assert_eq!(
        parsed["hooks"]["SessionStart"][0]["hooks"][0]["command"].as_str(),
        Some("echo hi")
    );
}

#[test]
fn doctor_states_follow_the_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut opts = installed(dir.path());
    // Another binary path: everything Senate wrote is outdated.
    opts.exe = NEW_EXE.into();
    for harness in Harness::ALL {
        assert_eq!(state(&opts, harness), HarnessState::Outdated, "{harness:?}");
    }
    opts.codex_config = None;
    opts.gemini_dir = None;
    opts.claude_bin = "surely-not-on-path-claude".into();
    for harness in Harness::ALL {
        assert_eq!(
            state(&opts, harness),
            HarnessState::NotInstalled,
            "{harness:?}"
        );
    }
}

#[test]
fn odd_shapes_are_refused_and_nothing_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let opts = options(dir.path());
    let codex = opts.codex_config.clone().unwrap();
    std::fs::create_dir_all(codex.parent().unwrap()).unwrap();
    std::fs::write(&codex, "hooks = 1\n").unwrap();
    assert!(plan(&opts, false).is_err());
    std::fs::write(&codex, "").unwrap();
    std::fs::create_dir_all(&opts.claude_dir).unwrap();
    std::fs::write(opts.settings_path(), r#"{"hooks": []}"#).unwrap();
    assert!(plan(&opts, true).is_err());
}

/// `--yes` removes the Claude server through the `claude` CLI.
#[cfg(unix)]
#[test]
fn the_claude_server_is_removed_through_its_cli() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let mut opts = installed(dir.path());
    let log = dir.path().join("claude.log");
    let bin = dir.path().join("claude-cli");
    std::fs::write(
        &bin,
        format!("#!/bin/sh\necho \"$@\" >> '{}'\n", log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    opts.claude_bin = bin;
    let plan = plan(&opts, true).unwrap();
    apply(&plan, &opts).unwrap();
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "mcp remove --scope user senate\n"
    );
}

#[test]
fn hooks_with_other_home_environment_are_never_migrated_or_removed() {
    let dir = tempfile::tempdir().unwrap();
    let opts = options(dir.path());
    let other = dir.path().join("other");
    let handler = |runtime: &str| {
        json!({
            "type": "command",
            "command": runtime_hook_command(OLD_EXE, "stop", runtime),
            "env": {"SENATE_HOME":other}
        })
    };
    let mut claude = json!({"hooks":{"Stop":[{"hooks":[handler("claude")]}]}});
    let mut agy = json!({"senate":{"Stop":[handler("agy")]}});
    let mut codex: DocumentMut = toml::to_string(&json!({
        "hooks":{"Stop":[{"hooks":[handler("codex")]}]}
    }))
    .unwrap()
    .parse()
    .unwrap();
    merge_settings(&mut claude, EXE).unwrap();
    agy::merge_hooks(&mut agy, EXE).unwrap();
    codex::merge(&mut codex, EXE).unwrap();
    strip_claude_hooks(&mut claude, &opts.exe).unwrap();
    strip_agy_hooks(&opts.exe, &mut agy, &mut vec![]).unwrap();
    strip_codex_for(&mut codex, "config.toml", &opts.exe).unwrap();
    assert_eq!(claude["hooks"]["Stop"][0]["hooks"][0], handler("claude"));
    assert_eq!(agy["senate"]["Stop"][0], handler("agy"));
    assert_eq!(
        codex::user_config(&codex).unwrap()["hooks"]["Stop"][0]["hooks"][0],
        handler("codex")
    );
}
