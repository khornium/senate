//! The configuration and runtime operations supported by a setup client.
use super::*;

pub(super) trait HarnessSetup {
    fn config_plan(location: &Path, opts: &InstallOptions) -> anyhow::Result<Self>
    where
        Self: Sized;
    fn changed(&self) -> bool;
    fn apply_config(&self, opts: &InstallOptions) -> anyhow::Result<()>;
    fn runtime(&self) -> runtime::HarnessRuntime<'_> {
        runtime::HarnessRuntime::None
    }
}

impl HarnessSetup for ClaudePlan {
    fn config_plan(dir: &Path, opts: &InstallOptions) -> anyhow::Result<Self> {
        let path = dir.join("settings.json");
        let (existed, mut settings, settings_order) = match std::fs::read_to_string(&path) {
            Ok(text) if text.trim().is_empty() => (true, json!({}), KeyOrder::default()),
            Ok(text) => (
                true,
                serde_json::from_str(&text).with_context(|| {
                    format!(
                        "{} is not valid JSON; fix it first (nothing was changed)",
                        path.display()
                    )
                })?,
                KeyOrder::of(&text),
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (false, json!({}), KeyOrder::default())
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let changes = merge_settings(&mut settings, &opts.exe_str()).map_err(anyhow::Error::msg)?;
        Ok(ClaudePlan {
            settings_path: path,
            settings_existed: existed,
            settings_after: settings,
            settings_order,
            settings_changes: changes,
            mcp: mcp_plan(opts)?,
            command: command_plan(opts),
        })
    }
    fn changed(&self) -> bool {
        !self.settings_changes.is_empty()
            || self.mcp != McpPlan::Present
            || self.command == CommandPlan::Write
    }
    fn apply_config(&self, opts: &InstallOptions) -> anyhow::Result<()> {
        if !self.settings_changes.is_empty() {
            write_settings(
                &self.settings_path,
                self.settings_existed,
                &self.settings_after,
                &self.settings_order,
            )?;
        }
        if self.command == CommandPlan::Write {
            let path = opts.command_path();
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("creating {}", dir.display()))?;
            }
            replace_file(&path, &command_md(opts.locale), None)
                .with_context(|| format!("writing {}", path.display()))?;
        }
        match &self.mcp {
            McpPlan::Present => {}
            McpPlan::Add => run_claude(opts, &add_args(opts))?,
            McpPlan::Replace { .. } => {
                run_claude(opts, &remove_args())?;
                run_claude(opts, &add_args(opts))?;
            }
        }
        Ok(())
    }
}

impl HarnessSetup for codex::CodexPlan {
    fn config_plan(path: &Path, opts: &InstallOptions) -> anyhow::Result<Self> {
        codex::plan(path, &opts.exe_str())
    }
    fn changed(&self) -> bool {
        !self.changes.is_empty()
    }
    fn apply_config(&self, _: &InstallOptions) -> anyhow::Result<()> {
        write_config(&self.path, self.existed, &self.after)
    }
    fn runtime(&self) -> runtime::HarnessRuntime<'_> {
        runtime::HarnessRuntime::Codex {
            home: self.path.parent(),
        }
    }
}

impl HarnessSetup for agy::AgyPlan {
    fn config_plan(path: &Path, opts: &InstallOptions) -> anyhow::Result<Self> {
        agy::plan(path, &opts.exe_str())
    }
    fn changed(&self) -> bool {
        self.changes() != 0
    }
    fn apply_config(&self, _: &InstallOptions) -> anyhow::Result<()> {
        agy::apply(self)
    }
}
