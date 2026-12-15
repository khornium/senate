//! Machine onboarding, from a missing profile through live doctor checks.
use std::io::{self, Write as _};

use anyhow::Context as _;
use clap::Args;
use senate_core::Name;

use super::{
    BridgeConfig, Output, Paths, ServiceCmd, cli_help, detected_install_options, init, install,
    on_a_terminal, run_doctor, run_service, runtime, service, service_spec,
};

#[derive(Args)]
pub(super) struct Options {
    #[command(flatten)]
    commons: super::enroll::Options,
    #[arg(long, help = cli_help::locale().pick("新建个人本机配置（默认）。", "Create a local profile if missing (the default)."))]
    local: bool,
    #[arg(long, help = cli_help::locale().pick("新配置使用的用户名，默认为登录名。", "Handle for a new profile (default: login name)."))]
    person: Option<Name>,
    #[arg(long, conflicts_with = "dry_run", help = cli_help::locale().pick("确认并执行配置。", "Apply setup without prompting."))]
    yes: bool,
    #[arg(long, visible_alias="preview", help = cli_help::locale().pick("仅预览，不提示确认。", "Preview without prompting."))]
    dry_run: bool,
}

pub(super) fn finish_remote(output: Output) -> anyhow::Result<()> {
    run(
        Options {
            local: true,
            person: None,
            yes: true,
            dry_run: false,
            commons: Default::default(),
        },
        output,
    )
}

pub(super) fn run(options: Options, output: Output) -> anyhow::Result<()> {
    let paths = Paths::from_env()?;
    let config = paths.config();
    if options
        .commons
        .requested(&config, options.local, options.person.is_some())
    {
        return super::enroll::run(
            options.commons,
            &config,
            options.dry_run,
            options.yes,
            output,
        );
    }
    let locale = BridgeConfig::locale_at(&config);
    let missing = !config.try_exists()?;
    let interactive = !options.dry_run && !options.yes && on_a_terminal();
    let exe = std::env::current_exe()?.canonicalize()?;
    let opts = detected_install_options(&crate::paths::without_verbatim(&exe), &paths, locale)?;
    let plan = install::detected_plan(&opts)?;
    let clients: Vec<_> = [
        (plan.claude.is_some(), "Claude Code"),
        (plan.codex.is_some(), "Codex"),
        (plan.agy.is_some(), "agy"),
    ]
    .into_iter()
    .filter_map(|(found, name)| found.then_some(name))
    .collect();
    let ask_person = missing && interactive && options.person.is_none();
    let mut person = options.person.or_else(|| {
        std::env::var(if cfg!(windows) { "USERNAME" } else { "USER" })
            .ok()?
            .parse()
            .ok()
    });
    if ask_person {
        let default = person.as_ref().map(ToString::to_string).unwrap_or_default();
        print!(
            "{}",
            locale.pick(
                format!("本机配置的用户名 [{default}]："),
                format!("Handle for the new local profile [{default}]: ")
            )
        );
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        if !line.trim().is_empty() {
            person = Some(line.trim().parse()?);
        }
    }
    if missing {
        let handle = person
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "<person>".into());
        println!(
            "{}",
            locale.pick(
                format!("为 {handle} 创建本机配置：{}", config.display()),
                format!("Create local profile for {handle} at {}", config.display())
            )
        );
    } else {
        BridgeConfig::load_unchecked(&config)?;
        println!(
            "{}",
            locale.pick(
                format!("使用已有配置：{}", config.display()),
                format!("Use existing profile at {}", config.display())
            )
        );
    }
    if !clients.is_empty() {
        let names = clients.join(", ");
        println!(
            "{}",
            locale.pick(
                format!("配置客户端：{names}"),
                format!("Configure harnesses: {names}")
            )
        );
    }
    println!(
        "{}",
        locale.pick(
            "检查守护进程服务，按需安装并启动，然后运行 doctor。",
            "Check the daemon service, install and start it if needed, then run doctor."
        )
    );
    if !options.yes {
        if !interactive {
            println!(
                "{}",
                locale.pick(
                    "预览完成。加 --yes 执行配置。",
                    "Preview complete. Add --yes to apply."
                )
            );
            return Ok(());
        }
        print!(
            "{}",
            locale.pick("执行以上配置？[y/N] ", "Apply this setup? [y/N] ")
        );
        io::stdout().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if !matches!(
            answer.trim().to_ascii_lowercase().as_str(),
            "y" | "yes" | "是"
        ) {
            return Ok(());
        }
    }
    super::require_host_operator()?;
    let (spec, _) = service_spec()?;
    let senated =
        service::locate_senated(&exe, std::env::var_os("PATH").as_deref()).context(locale.pick(
            "未找到 senated，请与 senate 一起安装。",
            "Install senated alongside senate or put it on PATH.",
        ))?;
    if missing {
        let person = person.context(locale.pick(
            "用 --person 指定本机配置的用户名。",
            "Supply a valid handle with --person for the new local profile.",
        ))?;
        init::init_local(
            &paths,
            &init::LocalProfile {
                person,
                speaker: None,
                locale,
                listen: init::DEFAULT_LOCAL_LISTEN.into(),
                user_presence_auth: None,
            },
        )?;
    }
    runtime(false)?.block_on(plan.setup_detected(&opts, &config, |line| println!("{line}")))?;
    let service = service::plan_install(&spec, &senated);
    if !service.unchanged
        || !service.copies.iter().all(|copy| copy.is_current())
        || service::status(&spec, &service::SystemManager).running != Some(true)
    {
        run_service(
            ServiceCmd::Install {
                yes: true,
                senated: Some(senated),
                app: None,
            },
            output,
        )?;
    }
    run_doctor(false, false)?;
    println!(
        "{}",
        locale.pick(
            "Senate 已就绪。在仓库中运行 senate join。",
            "Senate is ready. Run senate join in your repository."
        )
    );
    Ok(())
}
