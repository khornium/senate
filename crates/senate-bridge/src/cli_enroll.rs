//! Optional team onboarding with a browser grant. The app secret never
//! leaves the server. Existing credentials can only be sent to their issuer.
use super::*;
use anyhow::{bail, ensure};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use std::{fs, io, path::Path, time::Instant};
use toml_edit::{DocumentMut, Item, Table, value};

#[derive(Args, Default)]
#[group(id = "Enrollment")]
pub(super) struct Options {
    /// 连接 Commons 并通过浏览器进行设备授权。
    #[arg(long,conflicts_with_all=["local","person"])]
    commons: bool,
    /// 所属团队，不授予额外权限。
    #[arg(long,conflicts_with_all=["local","person"])]
    team: Option<String>,
    /// 默认职责。
    #[arg(long,conflicts_with_all=["local","person"])]
    duty: Option<String>,
    /// Commons HTTPS 服务地址。
    #[arg(long,conflicts_with_all=["local","person","config_only"])]
    server: Option<String>,
    /// 仅修改已有账号的团队和职责，不访问网络或安装服务。
    #[arg(long,conflicts_with_all=["local","person"])]
    config_only: bool,
}
impl Options {
    pub(super) fn requested(&self, path: &Path, local: bool, person: bool) -> bool {
        self.commons
            || self.team.is_some()
            || self.server.is_some()
            || self.duty.is_some()
            || self.config_only
            || (!local
                && !person
                && BridgeConfig::load_unchecked(path).is_ok_and(|c| {
                    c.server_url.trim_end_matches('/') == commons::DEFAULT_SERVER
                        || (!c.server_url.is_empty() && c.agent.workspace_analysis == Some(true))
                }))
    }
}

fn field<'a>(doc: &'a DocumentMut, key: &str) -> anyhow::Result<Option<&'a str>> {
    doc.get(key)
        .map(|v| v.as_str().context("配置项类型错误"))
        .transpose()
}
fn update(doc: &mut DocumentMut, team: &str, duty: Option<&str>) -> anyhow::Result<()> {
    ensure!(
        !team.is_empty() && team.chars().count() <= 80 && !team.chars().any(char::is_control),
        "团队须为 1 至 80 个可打印字符"
    );
    if doc.get("agent").is_none() {
        doc["agent"] = Item::Table(Table::new());
    }
    let agent = doc["agent"]
        .as_table_like_mut()
        .context("[agent] 必须是配置表")?;
    let previous = agent
        .get("team")
        .map(|v| v.as_str().context("无效团队"))
        .transpose()?
        .unwrap_or_default();
    let old = agent
        .get("duty")
        .map(|v| v.as_str().context("无效职责"))
        .transpose()?;
    let prefix = format!("所属团队：{previous}。");
    if let Some(text) = duty.or_else(|| old.and_then(|s| s.strip_prefix(&prefix))) {
        let rendered = format!("所属团队：{team}。{}", text.trim());
        ensure!(
            !text.trim().is_empty()
                && rendered.chars().count() <= 300
                && !rendered.chars().any(char::is_control),
            "职责须为单行非空文本，含团队前缀最多 300 字符"
        );
        agent.insert("duty", value(rendered));
    }
    agent.insert("team", value(team));
    agent.insert("workspace_analysis", value(true));
    Ok(())
}

fn save(path: &Path, original: Option<&str>, content: &str) -> anyhow::Result<()> {
    if original == Some(content) {
        return Ok(());
    }
    let parent = path.parent().context("无效的配置路径")?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(content.as_bytes())?;
    file.as_file().sync_all()?;
    if let Some(old) = original {
        ensure!(
            !path.is_symlink() && fs::read_to_string(path)? == old,
            "配置已被修改，请重新运行"
        );
        file.persist(path).map_err(|e| e.error)?;
    } else {
        file.persist_noclobber(path).map_err(|e| e.error)?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct Ticket {
    request: String,
    device_secret: String,
    user_code: String,
}
#[derive(Deserialize)]
struct Grant {
    person: Name,
    token: String,
    #[serde(default)]
    rotated: bool,
    token_id: Option<i64>,
}
#[derive(Deserialize)]
struct Me {
    person: Name,
}

async fn verify(http: &Client, base: &str, person: &str, token: &str) -> anyhow::Result<bool> {
    ensure!(
        token.bytes().all(|b| b.is_ascii_graphic()),
        "无效的设备凭据"
    );
    let res = http
        .get(format!("{base}/v1/me"))
        .bearer_auth(token)
        .send()
        .await?;
    if res.status() == StatusCode::UNAUTHORIZED {
        return Ok(false);
    }
    ensure!(
        res.status().is_success(),
        "无法验证现有凭据（{}）",
        res.status()
    );
    ensure!(
        res.json::<Me>().await?.person.as_str() == person,
        "服务端账号与本地账号不一致，未写入配置"
    );
    Ok(true)
}

fn hex_field(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|c| c.is_ascii_hexdigit())
}
fn browser(url: &str) {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("rundll32.exe");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(not(windows))]
    let mut cmd = std::process::Command::new(if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    });
    let _ = cmd.arg(url).spawn();
}

async fn authorize(http: &Client, base: &str, doc: &mut DocumentMut) -> anyhow::Result<()> {
    let expected = field(doc, "person")?;
    if let (Some(person), Some(token)) = (expected, field(doc, "token")?)
        && !token.is_empty()
        && verify(http, base, person, token).await?
    {
        println!("连接验证通过 · {person}");
        return Ok(());
    }
    let res = http
        .post(format!("{base}/v1/device/start"))
        .json(&serde_json::json!({}))
        .send()
        .await?;
    ensure!(
        res.status() != StatusCode::NOT_FOUND,
        "服务端未启用设备授权，请检查设备登录开关和反向代理"
    );
    ensure!(
        res.status() == StatusCode::OK,
        "发起授权失败：{}",
        res.status()
    );
    let ticket: Ticket = res.json().await?;
    ensure!(
        hex_field(&ticket.request, 48)
            && hex_field(&ticket.device_secret, 48)
            && hex_field(&ticket.user_code, 8),
        "无效的设备授权请求"
    );
    let url = format!("{base}/v1/device/verify?request={}", ticket.request);
    println!(
        "请在本机浏览器输入验证码 {} 并完成飞书授权（5 分钟内有效）。\n{url}",
        ticket.user_code
    );
    browser(&url);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(300) {
        let res=http.post(format!("{base}/v1/device/claim")).json(&serde_json::json!({
            "request":ticket.request,"device_secret":ticket.device_secret,"expected_person":expected
        })).send().await?;
        match res.status() {
            StatusCode::ACCEPTED => {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            StatusCode::OK => {}
            StatusCode::CONFLICT => bail!("账号不匹配，已保留原配置"),
            other => bail!("设备授权失败：{other}"),
        }
        let grant: Grant = res.json().await?;
        ensure!(
            expected.is_none_or(|p| p == grant.person.as_str()) && !grant.token.is_empty(),
            "授权账号不匹配或凭据无效"
        );
        ensure!(
            verify(http, base, grant.person.as_str(), &grant.token).await?,
            "新凭据验证失败"
        );
        if grant.rotated {
            println!("已达到设备凭据上限，最早的动态凭据已失效。");
        }
        if let Some(id) = grant.token_id {
            println!("已签发设备 Token #{id}，可在飞书通过 /revoke 吊销。");
        }
        doc["person"] = value(grant.person.to_string());
        doc["token"] = value(grant.token);
        doc["server_url"] = value(base);
        if doc.get("locale").is_none() {
            doc["locale"] = value("zh");
        }
        return Ok(());
    }
    bail!("设备授权超时")
}

pub(super) fn run(
    options: Options,
    path: &Path,
    preview: bool,
    yes: bool,
    output: Output,
) -> anyhow::Result<()> {
    ensure!(!path.is_symlink(), "配置路径不得为软链接");
    let original = if path.try_exists()? {
        Some(fs::read_to_string(path)?)
    } else {
        None
    };
    let mut doc = original
        .as_deref()
        .unwrap_or_default()
        .parse::<DocumentMut>()
        .map_err(|_| anyhow::anyhow!("senate.toml 格式有误"))?;
    ensure!(
        original.is_none() || field(&doc, "person")?.is_some(),
        "本地配置缺少 person"
    );
    ensure!(
        !options.config_only || original.is_some(),
        "请先完成设备授权"
    );
    let existing = field(&doc, "server_url")?.map(|s| s.trim_end_matches('/'));
    let base = options
        .server
        .as_deref()
        .or(existing)
        .unwrap_or(commons::DEFAULT_SERVER)
        .trim_end_matches('/')
        .to_owned();
    if !options.config_only {
        ensure!(
            original.is_none() || existing == Some(&base),
            "服务地址与已有配置不一致，不发送凭据"
        );
        commons::client(&base)?;
    }
    let old = doc
        .get("agent")
        .and_then(|a| a.get("team"))
        .and_then(Item::as_str)
        .unwrap_or_default();
    let mut team = options.team.unwrap_or_default();
    if team.is_empty() && !preview && !yes && on_a_terminal() {
        print!("所属团队（回车保留 {old}）：");
        io::stdout().flush()?;
        io::stdin().read_line(&mut team)?;
    }
    let team = if team.trim().is_empty() {
        old.to_owned()
    } else {
        team.trim().to_owned()
    };
    if preview && team.is_empty() {
        println!("请使用 --team 指定团队，未修改配置");
        return Ok(());
    }
    update(&mut doc, &team, options.duty.as_deref())?;
    println!("所属团队：{team}");
    if !options.config_only {
        println!("验证身份并配置客户端及服务：{base}");
    }
    if preview {
        return Ok(());
    }
    if !yes {
        ensure!(
            on_a_terminal(),
            "非交互模式请用 --yes 确认配置，或 --preview 预览"
        );
        print!("执行配置？[y/N] ");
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
    if !options.config_only {
        runtime(false)?
            .block_on(async { authorize(&commons::client(&base)?, &base, &mut doc).await })?;
    }
    let updated = doc.to_string();
    toml::from_str::<BridgeConfig>(&updated)
        .map_err(|_| anyhow::anyhow!("生成的配置无法由 Senate 读取，已保留原配置"))?;
    save(path, original.as_deref(), &updated)?;
    if !options.config_only {
        super::onboarding::finish_remote(output)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_profile_and_detects_external_edits() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("senate.toml");
        let source = "# retained\nperson='alice'\ntoken='mock'\n[agent]\nduty='manual'\n";
        save(&path, None, source)?;
        let mut doc = source.parse::<DocumentMut>()?;
        update(&mut doc, "QA", None)?;
        assert_eq!(doc["agent"]["duty"].as_str(), Some("manual"));
        update(&mut doc, "QA", Some("测试"))?;
        update(&mut doc, "Team2", None)?;
        assert_eq!(doc["agent"]["duty"].as_str(), Some("所属团队：Team2。测试"));
        save(&path, Some(source), &doc.to_string())?;
        assert!(save(&path, Some(source), source.trim()).is_err());
        assert!(fs::read_to_string(&path)?.contains("# retained"));
        assert_eq!(
            BridgeConfig::load_unchecked(&path)?.agent.team.as_deref(),
            Some("Team2")
        );
        Ok(())
    }

    #[test]
    fn enrollment_rejects_non_https_and_malformed_ticket() {
        for bad in [
            "http://example.test",
            "https://user@example.test",
            "https://example.test?x=y",
            "https://example.test/#x",
        ] {
            assert!(commons::client(bad).is_err());
        }
        assert!(!hex_field("abcd&123", 8));
        assert!(!hex_field("123", 8));
        assert!(hex_field("abcde123", 8));
    }
}
