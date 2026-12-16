//! Read Commons data with the current user's identity. Never follow a redirect
//! with a device secret or a bearer credential.
use super::*;
use anyhow::{bail, ensure};
use chrono::{DateTime, Utc};
use reqwest::{Client, Url};
use senate_core::{
    AgentPresence, PresenceState,
    alias::CommitteeAliases,
    api::{CommitteeSeatInfo, ExternalBotSeatsPage, PresencePage, SetCommitteeSeat},
};
use serde::Deserialize;

pub(super) const DEFAULT_SERVER: &str = "https://commons.wenext.technology";

pub(super) fn client(base: &str) -> anyhow::Result<Client> {
    let url = Url::parse(base).map_err(|_| anyhow::anyhow!("无效的服务地址"))?;
    ensure!(
        url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && !base.contains('\\'),
        "请使用不含凭证、参数和片段的 HTTPS 地址"
    );
    Ok(Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()?)
}

struct Api {
    http: Client,
    base: String,
    token: String,
}

impl Api {
    fn load() -> anyhow::Result<Self> {
        let cfg = BridgeConfig::load(&Paths::from_env()?.config())
            .map_err(|_| anyhow::anyhow!("请检查 senate.toml 或运行 senate setup --commons"))?;
        let base = cfg.server_url.trim_end_matches('/').to_owned();
        ensure!(!cfg.token.is_empty(), "缺少个人凭据");
        Ok(Self {
            http: client(&base)?,
            base,
            token: cfg.token,
        })
    }
    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.http
            .get(format!("{}/v1/{path}", self.base))
            .bearer_auth(&self.token)
    }
    async fn presence(&self, c: &CommitteeId) -> anyhow::Result<Vec<AgentPresence>> {
        Ok(
            read::<PresencePage>(self.get(&format!("committees/{c}/presence")))
                .await?
                .agents,
        )
    }
    async fn unseat(&self, c: &CommitteeId, p: &AgentPresence) -> anyhow::Result<()> {
        let body = SetCommitteeSeat {
            senator: p.agent.clone(),
            action: CommitteeSeatAction::Unseat,
            id: EventId::new(),
            acted_by: None,
            duty: None,
            keep_alias: false,
        };
        let request = self
            .http
            .put(format!("{}/v1/committees/{c}/seat", self.base))
            .bearer_auth(&self.token)
            .json(&body);
        let result: CommitteeSeatInfo = read(request).await?;
        ensure!(
            result.committee == *c
                && result.senator == p.agent
                && result.action == CommitteeSeatAction::Unseat,
            "除席结果与请求不一致"
        );
        Ok(())
    }
}

async fn read<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> anyhow::Result<T> {
    let response = request.send().await?;
    ensure!(
        response.status().is_success(),
        "服务返回 {}，请检查账号权限和服务版本",
        response.status()
    );
    Ok(response.json().await?)
}

#[derive(Args)]
pub(super) struct Bots {
    /// 委员会 ID，默认使用当前工作区。
    committee: Option<CommitteeId>,
    /// 输出原始 JSON。
    #[arg(long)]
    json: bool,
}
pub(super) async fn bots(args: Bots) -> anyhow::Result<()> {
    let c = committee_here(args.committee).await?;
    let page: ExternalBotSeatsPage =
        read(Api::load()?.get(&format!("committees/{c}/bot-seats"))).await?;
    if args.json {
        return print_json(&page);
    }
    println!("{c} · Bot 席位 {}", page.seats.len());
    for s in page.seats {
        let label = s
            .display_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(s.alias.as_str());
        println!("{label}({}) · {}", s.bot_id, s.duty);
    }
    Ok(())
}

#[derive(Args)]
pub(super) struct Stats {
    /// 委员会 ID，默认使用当前工作区。
    committee: Option<CommitteeId>,
    /// 只统计提问或任务请求。
    #[arg(long,value_parser=["question","request"])]
    kind: Option<String>,
    /// 最近的事件条数（1 至 20000）。
    #[arg(long,default_value_t=100,value_parser=clap::value_parser!(u32).range(1..=20000))]
    limit: u32,
    /// 固定截止事件序号（含）。
    #[arg(long)]
    through_seq: Option<u64>,
    /// 输出原始 JSON。
    #[arg(long)]
    json: bool,
}

#[derive(Deserialize)]
struct Metrics {
    collaborations: u64,
    answered: u64,
    sent: u64,
    unanswered: u64,
    invalid_clock: u64,
    avg_ms: Option<f64>,
    p50_ms: Option<f64>,
    p95_ms: Option<f64>,
    max_ms: Option<f64>,
    slowest_thread: Option<u64>,
    slowest_answer: Option<u64>,
}
#[derive(Deserialize)]
struct Pair {
    from: String,
    to: String,
    from_label: Option<String>,
    to_label: Option<String>,
    stats: Metrics,
}
#[derive(Deserialize)]
struct Report {
    after_seq: u64,
    through_seq: u64,
    head_seq: u64,
    pairs: Vec<Pair>,
    total: Metrics,
}
fn duration(ms: Option<f64>) -> String {
    match ms {
        None => "—".into(),
        Some(n) if n < 1000. => format!("{n:.1}ms"),
        Some(n) => format!("{:.2}s", n / 1000.),
    }
}
fn render(name: &str, m: &Metrics) {
    println!(
        "{name} · 协作 {} 次 · 已回复 {}/{} · 未回复 {}",
        m.collaborations, m.answered, m.sent, m.unanswered
    );
    println!(
        "  平均 {}  P50 {}  P95 {}  最慢 {}",
        duration(m.avg_ms),
        duration(m.p50_ms),
        duration(m.p95_ms),
        duration(m.max_ms)
    );
    if let (Some(root), Some(answer)) = (m.slowest_thread, m.slowest_answer) {
        println!("  最慢线程 #{root}  首次回复 #{answer}");
    }
    if m.invalid_clock > 0 {
        println!("  已排除 {} 条时间倒序的样本", m.invalid_clock);
    }
}
pub(super) async fn stats(args: Stats) -> anyhow::Result<()> {
    let c = committee_here(args.committee).await?;
    let mut req = Api::load()?.get("directory/response-stats").query(&[
        ("committee", c.as_str()),
        ("limit", &args.limit.to_string()),
    ]);
    if let Some(kind) = args.kind {
        req = req.query(&[("kind", kind)]);
    }
    if let Some(seq) = args.through_seq {
        req = req.query(&[("through_seq", seq)]);
    }
    let data: serde_json::Value = read(req).await?;
    if args.json {
        return print_json(&data);
    }
    let report: Report = serde_json::from_value(data)?;
    println!(
        "{c} · 事件区间 ({}, {}] · 最新序号 {}",
        report.after_seq, report.through_seq, report.head_seq
    );
    for p in report.pairs {
        render(
            &format!(
                "{} → {}",
                p.from_label.unwrap_or(p.from),
                p.to_label.unwrap_or(p.to)
            ),
            &p.stats,
        );
    }
    render("合计", &report.total);
    Ok(())
}

fn age(raw: &str) -> Result<u64, String> {
    let (n, unit) = raw
        .split_at_checked(raw.len().saturating_sub(1))
        .ok_or("无效时长")?;
    let multiplier = match unit {
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return Err("请输入 30m、24h 或 7d 等时长".into()),
    };
    n.parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(multiplier))
        .ok_or_else(|| "无效时长".into())
}
#[derive(Args)]
pub(super) struct Filter {
    /// 仅列出失联或缺席且未暂停的席位。
    #[arg(long, conflicts_with = "all")]
    pub(super) offline: bool,
    /// 指定委员会 ID。
    #[arg(long, requires = "offline")]
    committee: Option<CommitteeId>,
    /// 最短离线时间，例如 30m、24h 或 7d。
    #[arg(long,requires="offline",value_parser=age,value_name="24h")]
    older_than: Option<u64>,
}
#[derive(Args)]
pub(super) struct Cleanup {
    /// 只处理离线编码会话。
    #[arg(long, required = true)]
    offline: bool,
    /// 指定委员会 ID。
    #[arg(long)]
    committee: Option<CommitteeId>,
    /// 最短离线时间，例如 30m、24h 或 7d。
    #[arg(long,value_parser=age,value_name="24h")]
    older_than: Option<u64>,
    /// 核对名单并在交互终端确认，默认只预览。
    #[arg(long)]
    apply: bool,
}

fn eligible(p: &AgentPresence, now: DateTime<Utc>, minimum: u64) -> bool {
    !p.paused
        && matches!(p.state, PresenceState::Absent | PresenceState::Disconnected)
        && (now - p.since)
            .to_std()
            .is_ok_and(|d| d.as_secs() >= minimum)
}
fn unchanged(p: &AgentPresence, old: &AgentPresence) -> bool {
    p.agent == old.agent
        && p.since == old.since
        && p.state == old.state
        && p.since_seq == old.since_seq
        && p.dir == old.dir
        && p.branch == old.branch
        && p.last_seen == old.last_seen
}

pub(super) async fn list(args: Filter, json: bool) -> anyhow::Result<()> {
    show(args.committee, args.older_than, json, false, false).await
}
pub(super) async fn cleanup(args: Cleanup) -> anyhow::Result<()> {
    ensure!(args.offline, "请指定 --offline");
    show(args.committee, args.older_than, false, true, args.apply).await
}

async fn show(
    named: Option<CommitteeId>,
    age: Option<u64>,
    json: bool,
    cleanup: bool,
    apply: bool,
) -> anyhow::Result<()> {
    let c = committee_here(named).await?;
    let api = Api::load()?;
    let minimum = age.unwrap_or_default();
    let mut rows = api.presence(&c).await?;
    let now = Utc::now();
    rows.retain(|p| eligible(p, now, minimum) && (!cleanup || p.agent.is_session_name()));
    rows.sort_by_key(|p| (p.since, p.agent.clone()));
    let aliases: CommitteeAliases = if rows.is_empty() {
        Default::default()
    } else {
        read(api.get("committee-aliases")).await?
    };
    if json {
        let mut agents = vec![];
        for p in &rows {
            let mut row = serde_json::to_value(p)?;
            row["aliases"] = serde_json::to_value(
                aliases
                    .iter()
                    .filter(|q| q.committee == c && q.primary == p.agent)
                    .map(|q| q.alias)
                    .collect::<Vec<_>>(),
            )?;
            agents.push(row);
        }
        return print_json(&serde_json::json!({"committee":c,"agents":agents}));
    }
    if cleanup && rows.len() > 30 {
        println!("本批仅处理最早离线的 30 个编码会话。");
        rows.truncate(30);
    }
    println!("{c} · 离线席位 {}", rows.len());
    for p in &rows {
        let alias = aliases
            .alias_of(&c, &p.agent)
            .map_or("", SenatorName::as_str);
        println!("{}  {alias}  {}  自 {}", p.agent, p.state.as_str(), p.since);
    }
    if !apply || rows.is_empty() {
        if cleanup && !rows.is_empty() {
            println!("仅预览。使用 --apply 重新核对并确认。");
        }
        return Ok(());
    }
    ensure!(on_a_terminal(), "请在交互终端核对名单");
    let start = std::time::Instant::now();
    print!("输入委员会 ID {c} 确认移除以上席位，回车取消：");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if answer.trim() != c.as_str() {
        println!("已取消");
        return Ok(());
    }
    let mut failures = 0;
    for old in rows {
        ensure!(
            start.elapsed() < Duration::from_secs(300),
            "已超过 5 分钟，请重新预览"
        );
        if !api
            .presence(&c)
            .await?
            .iter()
            .any(|p| unchanged(p, &old) && eligible(p, Utc::now(), minimum))
        {
            println!("跳过 {}，状态已变化", old.agent);
            continue;
        }
        match api.unseat(&c, &old).await {
            Ok(()) => println!("已移除 {}", old.agent),
            Err(e) => {
                failures += 1;
                eprintln!("移除 {} 失败：{e}", old.agent);
            }
        }
    }
    if failures > 0 {
        bail!("{failures} 个席位移除失败，请重新查询");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parser_defaults_and_constraints() -> anyhow::Result<()> {
        for request in [
            "senate setup --team QA --config-only --preview",
            "senate join dev --refresh-duty --preview",
            "senate committee response-stats dev --limit 1000 --through-seq 1329 --json",
            "senate committee bots dev",
            "senate senator list --offline --committee dev",
            "senate senator cleanup --offline --older-than 24h",
        ] {
            Cli::try_parse_from(request.split_whitespace())?;
        }
        for invalid in [
            "senate senator cleanup --apply",
            "senate senator list --offline --all",
            "senate committee response-stats --limit 0",
            "senate join dev --no-duty --duty test",
            "senate setup --local --team QA",
            "senate senator cleanup --offline --older-than 0h",
        ] {
            assert!(
                Cli::try_parse_from(invalid.split_whitespace()).is_err(),
                "{invalid}"
            );
        }
        Ok(())
    }

    #[test]
    fn cleanup_skips_pause_and_state_changes() -> anyhow::Result<()> {
        let old: AgentPresence = serde_json::from_value(serde_json::json!({
            "agent":"codex-abc","state":"absent","since":"2026-01-02T00:00:00Z","since_seq":1
        }))?;
        let now = old.since + chrono::Duration::hours(24);
        assert!(eligible(&old, now, age("24h").map_err(anyhow::Error::msg)?));
        assert!(!eligible(&old, now, 86401));
        let mut current = old.clone();
        current.paused = true;
        assert!(!eligible(&current, now, 0));
        current.paused = false;
        current.state = PresenceState::Online;
        assert!(!eligible(&current, now, 0));
        current.state = PresenceState::Absent;
        current.since = now;
        assert!(!unchanged(&current, &old));
        Ok(())
    }
}
