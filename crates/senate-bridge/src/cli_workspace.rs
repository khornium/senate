//! Local-only repository inspection for seat registration. Never use arbitrary
//! README text, source snippets or paths as instructions for another agent.
use super::*;
use crate::config::AgentDefaults;
use anyhow::ensure;
use senate_core::committee_seat::{WORKSPACE_ALIAS, workspace_owner};
use senate_core::{CommitteeSeatPolicy, SeatNamingContext};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

#[derive(Args)]
pub(super) struct Options {
    /// 只展示工作区、别名和职责，不绑定、不发布。
    #[arg(long)]
    preview: bool,
    /// 跳过默认职责，重新分析仓库。
    #[arg(long, conflicts_with_all=["duty","no_duty"])]
    refresh_duty: bool,
    /// 不主动发布职责。
    #[arg(long, conflicts_with = "duty")]
    no_duty: bool,
    /// 在普通终端指定已注册的原始会话 ID。
    #[arg(long)]
    session: Option<String>,
    /// 核对席位所有者，不切换账号。
    #[arg(long)]
    owner: Option<Name>,
}

fn valid(s: &str) -> bool {
    !s.trim().is_empty() && s.chars().count() <= 300 && !s.chars().any(char::is_control)
}

pub(super) fn join(
    opts: Options,
    committee: Option<CommitteeId>,
    alias: Option<String>,
    mut duty: Option<String>,
    private: bool,
    output: Output,
) -> anyhow::Result<()> {
    if let Some(id) = &opts.session {
        ensure!(
            valid(id) && !id.starts_with(['-', ':']) && !id.starts_with("senator::"),
            "需要原始会话 ID"
        );
        for key in ["CODEX_THREAD_ID", "CLAUDE_CODE_SESSION_ID"] {
            if let Ok(current) = std::env::var(key) {
                ensure!(
                    current.is_empty() || &current == id,
                    "指定的会话与当前编码会话不一致"
                );
            }
        }
    }
    let paths = Paths::from_env()?;
    let cfg = if paths.config().try_exists()? {
        Some(
            BridgeConfig::load_unchecked(&paths.config())
                .map_err(|_| anyhow::anyhow!("请检查本机 senate.toml"))?,
        )
    } else {
        None
    };
    let analyze = opts.refresh_duty
        || opts.preview
        || cfg.as_ref().is_some_and(|cfg| {
            cfg.agent.workspace_analysis.unwrap_or_else(|| {
                cfg.server_url.trim_end_matches('/') == commons::DEFAULT_SERVER
                    || cfg.agent.team.is_some()
                    || !cfg.agent.workspace_duties.is_empty()
            })
        });
    if let Some(owner) = &opts.owner {
        ensure!(
            cfg.as_ref().is_some_and(|cfg| cfg.person == *owner) || opts.preview,
            "请使用已登录账号"
        );
    }
    if analyze && (committee.is_some() || opts.preview || opts.refresh_duty) {
        let root = std::env::current_dir()?;
        let dir = root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let defaults = cfg.as_ref().map(|c| c.agent.clone()).unwrap_or_default();
        let inferred = duty.is_none() && !opts.no_duty;
        if inferred {
            duty = describe(&root, dir, &defaults, opts.refresh_duty);
        }
        if let Some(text) = &duty {
            ensure!(valid(text), "职责必须为 1 至 300 个字符的单行文本");
        }
        if opts.preview {
            let owner = opts
                .owner
                .as_ref()
                .or_else(|| cfg.as_ref().map(|c| &c.person))
                .context("请先配置账号或指定 --owner")?;
            let pinned = fs::read_to_string(root.join(".senate/agent")).ok();
            if let Some(name) = alias.as_deref().or(pinned.as_deref()) {
                println!("固定别名：{}（优先显示）", binding::parse_pin(name.trim())?);
            } else {
                let (branch, display) = runtime(false)?.block_on(async {
                    let branch = crate::checkpoint::branch(&root).await;
                    let display = match cfg.as_ref() {
                        Some(c) if opts.owner.is_none() && c.person == *owner => {
                            preview_display(c).await
                        }
                        _ => None,
                    };
                    (branch, display)
                });
                let label = preview_alias(owner, display.as_deref(), dir, branch.as_deref())
                    .context("无法生成工作区别名，请指定 --alias")?;
                println!("{label}");
            }
            if let Some(team) = defaults.team {
                println!("所属团队：{team}");
            }
            println!("席位职责：{}", duty.as_deref().unwrap_or("保留原职责"));
            return Ok(());
        }
        if inferred && duty.is_some() && opts.session.is_none() && session_from_env().is_none() {
            eprintln!(
                "未检测到唯一编码会话，仅绑定工作区。请在目标会话中运行 senate join 或指定 --session。"
            );
            duty = None;
        }
    }
    run_join(committee, opts.session, alias, duty, private, output)
}

// An offline preview still works with the handle. Never send repository hints.
async fn preview_display(cfg: &BridgeConfig) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Profile {
        person: Name,
        person_names: senate_core::PersonNames,
    }
    let base = cfg.server_url.trim_end_matches('/');
    let profile = commons::client(base)
        .ok()?
        .get(format!("{base}/v1/me"))
        .timeout(std::time::Duration::from_secs(3))
        .bearer_auth(&cfg.token)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json::<Profile>()
        .await
        .ok()?;
    if profile.person != cfg.person {
        return None;
    }
    profile.person_names.get(&cfg.person).map(str::to_owned)
}

fn preview_alias(
    owner: &Name,
    display: Option<&str>,
    dir: &str,
    branch: Option<&str>,
) -> Option<String> {
    CommitteeSeatPolicy {
        default_alias_template: Some(WORKSPACE_ALIAS.into()),
        ..Default::default()
    }
    .render_default_alias(&SeatNamingContext {
        owner: Some(workspace_owner(owner, display)),
        dir: Some(dir),
        branch,
        runtime: None,
    })
}

fn describe(root: &Path, dir: &str, defaults: &AgentDefaults, refresh: bool) -> Option<String> {
    let mut fields = Vec::new();
    if let Some(team) = &defaults.team {
        fields.push(format!("所属团队：{team}"));
    }
    if dir.chars().count() <= 64
        && !dir.is_empty()
        && dir
            .chars()
            .all(|c| c.is_alphanumeric() || "._-".contains(c))
    {
        fields.push(format!("负责仓库：{dir}"));
    }
    if let Some(rule) = defaults.workspace_duties.get(dir) {
        fields.push(rule.trim_end_matches('。').to_owned());
    } else if dir.eq_ignore_ascii_case("api-test") {
        fields.push("角色：接口自动化执行 Agent。负责根据需求文档生成接口自动化脚本，调试并执行接口自动化脚本".into());
    } else if !refresh && let Some(duty) = defaults.duty() {
        return Some(duty.to_owned());
    } else {
        let mut repo = Repo::default();
        repo.scan(root);
        if repo.languages.is_empty() && repo.features.is_empty() && repo.stack.is_empty() {
            return None;
        }
        if !repo.languages.is_empty() {
            repo.features.insert("代码分析、开发与故障排查");
        }
        if repo
            .stack
            .iter()
            .any(|k| matches!(*k, "Playwright" | "pytest" | "JUnit"))
        {
            repo.features.insert("自动化测试");
        }
        if repo.features.is_empty() {
            repo.features.insert("项目依赖与构建分析");
        }
        if !repo.areas.is_empty() {
            fields.push(format!(
                "涉及模块：{}",
                repo.areas
                    .into_iter()
                    .take(5)
                    .collect::<Vec<_>>()
                    .join("、")
            ));
        }
        fields.push(format!(
            "可提供能力：{}",
            repo.features.into_iter().collect::<Vec<_>>().join("、")
        ));
        let mut langs = repo.languages.into_iter().collect::<Vec<_>>();
        langs.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        let tech = langs
            .into_iter()
            .take(3)
            .map(|(l, _)| l)
            .chain(repo.stack)
            .take(8)
            .collect::<Vec<_>>();
        if !tech.is_empty() {
            fields.push(format!("技术栈：{}", tech.join("、")));
        }
    }
    let mut duty = String::new();
    for field in fields {
        if duty.chars().count() + field.chars().count() < 300 {
            duty.push_str(&field);
            duty.push('。');
        }
    }
    Some(duty)
}

#[derive(Default)]
struct Repo {
    languages: BTreeMap<&'static str, usize>,
    features: BTreeSet<&'static str>,
    stack: BTreeSet<&'static str>,
    areas: BTreeSet<&'static str>,
    manifests: usize,
}
fn skip(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "target"
                | "vendor"
                | "node_modules"
                | "dist"
                | "build"
                | "out"
                | "coverage"
                | "generated"
                | "third_party"
                | "venv"
                | "__pycache__"
                | "rtk"
        )
}
impl Repo {
    fn scan(&mut self, root: &Path) {
        if root.ancestors().any(|p| p.join(".git").exists()) {
            let Ok(out) = std::process::Command::new("git")
                .args(["ls-files", "-z", "--cached", "--", "."])
                .current_dir(root)
                .output()
            else {
                return;
            };
            if !out.status.success() {
                return;
            }
            for raw in out.stdout.split(|b| *b == 0).take(30000) {
                let Ok(s) = std::str::from_utf8(raw) else {
                    continue;
                };
                if !s.is_empty() && !s.split('/').any(skip) {
                    self.inspect(root, Path::new(s));
                }
            }
        } else {
            let mut queue = vec![PathBuf::new()];
            let mut count = 0;
            for _ in 0..1500 {
                let Some(dir) = queue.pop() else { break };
                let Ok(files) = fs::read_dir(root.join(&dir)) else {
                    continue;
                };
                for file in files.flatten() {
                    count += 1;
                    if count > 30000 {
                        return;
                    }
                    let name = file.file_name();
                    if skip(&name.to_string_lossy()) {
                        continue;
                    }
                    let Ok(kind) = file.file_type() else { continue };
                    if kind.is_dir() {
                        queue.push(dir.join(name));
                    } else if kind.is_file() {
                        self.inspect(root, &dir.join(name));
                    }
                }
            }
        }
    }

    fn inspect(&mut self, root: &Path, path: &Path) {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if self.manifests < 32
            && matches!(
                name.as_str(),
                "pom.xml"
                    | "build.gradle"
                    | "build.gradle.kts"
                    | "package.json"
                    | "cargo.toml"
                    | "go.mod"
                    | "pyproject.toml"
                    | "requirements.txt"
            )
        {
            self.manifests += 1;
            let file = root.join(path);
            if !file.is_symlink()
                && file.is_file()
                && file
                    .canonicalize()
                    .is_ok_and(|p| root.canonicalize().is_ok_and(|r| p.starts_with(r)))
                && let Ok(file) = fs::File::open(file)
            {
                let mut body = String::new();
                if file.take(65536).read_to_string(&mut body).is_ok() {
                    let body = body.to_ascii_lowercase();
                    for (key, label) in [
                        ("spring-boot", "Spring Boot"),
                        ("spring-cloud", "Spring Cloud"),
                        ("mybatis", "MyBatis"),
                        ("redis", "Redis"),
                        ("mysql", "MySQL"),
                        ("postgres", "PostgreSQL"),
                        ("kafka", "Kafka"),
                        ("rabbitmq", "RabbitMQ"),
                        ("grpc", "gRPC"),
                        ("tonic", "gRPC"),
                        ("axum", "Axum"),
                        ("fastapi", "FastAPI"),
                        ("django", "Django"),
                        ("react", "React"),
                        ("vue", "Vue"),
                        ("next", "Next.js"),
                        ("playwright", "Playwright"),
                        ("pytest", "pytest"),
                        ("junit", "JUnit"),
                    ] {
                        if body.contains(key) {
                            self.stack.insert(label);
                        }
                    }
                }
            }
        }
        let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
        let lang = match ext {
            "rs" => "Rust",
            "py" => "Python",
            "java" => "Java",
            "kt" => "Kotlin",
            "go" => "Go",
            "cs" => "C#",
            "php" => "PHP",
            "rb" => "Ruby",
            "swift" => "Swift",
            "ts" | "tsx" => "TypeScript",
            "js" | "jsx" => "JavaScript",
            "vue" => "Vue",
            "dart" => "Dart",
            "cpp" => "C++",
            "c" => "C",
            "proto" | "sql" => "",
            _ => return,
        };
        if !lang.is_empty() {
            *self.languages.entry(lang).or_default() += 1;
        }
        let mut text = String::new();
        for c in path.to_string_lossy().chars() {
            if c.is_ascii_uppercase() {
                text.push(' ');
            }
            text.push(c.to_ascii_lowercase());
        }
        for word in text.split(|c: char| !c.is_alphanumeric()) {
            match word {
                "test" | "tests" | "spec" | "e2e" => {
                    self.features.insert("测试用例设计与回归验证");
                }
                "controller" | "controllers" | "api" | "routes" | "gateway" | "handler"
                | "proto" => {
                    self.features.insert("接口开发与联调");
                }
                "sql" | "mapper" | "repository" | "migrations" => {
                    self.features.insert("数据访问与 SQL 排查");
                }
                "vue" | "tsx" | "jsx" => {
                    self.features.insert("前端页面与组件开发");
                }
                "swift" | "dart" | "android" => {
                    self.features.insert("移动端开发");
                }
                _ => {}
            }
            let area = match word {
                "order" | "orders" | "订单" => "订单",
                "payment" | "payments" | "pay" | "支付" => "支付",
                "refund" | "refunds" | "退款" => "退款",
                "stock" | "inventory" | "库存" => "库存",
                "product" | "products" | "sku" | "catalog" | "商品" => "商品",
                "shipping" | "logistics" | "物流" => "物流",
                "user" | "users" | "account" | "accounts" | "用户" => "用户账户",
                "auth" | "oauth" | "authentication" | "authorization" | "鉴权" => "权限认证",
                "campaign" | "promotion" | "营销" => "营销",
                "feishu" | "lark" | "飞书" => "飞书消息接入",
                "dial" => "Dial 集成",
                "senate" | "senated" | "senator" | "speaker" => "Agent 协作",
                "enrollment" | "enroll" => "设备注册",
                "handoff" => "任务交接",
                "knowledge" | "recall" => "知识检索",
                "report" | "reports" | "报表" => "报表",
                "billing" | "计费" => "计费",
                "notification" | "notifications" | "通知" => "通知",
                "autotest" | "automation" | "自动化测试" => "自动化测试",
                "evaluator" | "evaluation" => "测试评估",
                "approval" | "审批" => "审批流程",
                "workflow" | "工作流" => "工作流",
                "stats" | "statistics" => "协作统计",
                "coupon" | "coupons" | "优惠券" => "优惠券",
                "settlement" | "结算" => "结算",
                "invoice" | "发票" => "发票",
                _ => continue,
            };
            self.areas.insert(area);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_uses_workspace_alias() -> anyhow::Result<()> {
        let owner = Name::new("alice")?;
        assert_eq!(
            preview_alias(&owner, Some("李小明"), "api-test", Some("feat/API")).as_deref(),
            Some("李小明·api-test·feat-api")
        );
        assert_eq!(
            preview_alias(&owner, None, "api-test", None).as_deref(),
            Some("alice·api-test")
        );
        Ok(())
    }

    #[test]
    fn project_rules_precede_profile_and_preserve_manual_overrides() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut defaults = AgentDefaults {
            team: Some("QA".into()),
            duty: Some("默认".into()),
            ..Default::default()
        };
        let text = describe(root.path(), "api-test", &defaults, false).context("missing role")?;
        assert!(text.contains("所属团队：QA") && text.contains("接口自动化执行 Agent"));
        assert_eq!(
            describe(root.path(), "api-test-utils", &defaults, false).as_deref(),
            Some("默认")
        );
        defaults
            .workspace_duties
            .insert("api-test".into(), "自定义".into());
        assert!(
            describe(root.path(), "api-test", &defaults, true)
                .is_some_and(|s| s.ends_with("自定义。"))
        );
        Ok(())
    }

    #[test]
    fn only_curated_terms_are_published() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        fs::create_dir(dir.join("vendor"))?;
        fs::write(dir.join("vendor/Stock.tsx"), "")?;
        fs::write(dir.join("OrderController.java"), "private content")?;
        fs::write(dir.join("pom.xml"), "spring-boot private")?;
        let text =
            describe(dir, "demo", &AgentDefaults::default(), true).context("missing duty")?;
        assert!(text.contains("订单") && text.contains("Spring Boot") && text.contains("接口开发"));
        assert!(!text.contains("库存") && !text.contains("private"));
        Ok(())
    }
}
