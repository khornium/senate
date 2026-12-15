//! Chat-driven seat governance for the Speaker:
//! - `/unseat <agent-or-alias>` (`/除席`, `/移除`): unseat an agent from the
//!   bound committee and release its committee aliases. Allowed for the agent's
//!   owner, a committee owner, or a Senate owner (never agents, guests, or
//!   simulated chat).
//! - `/seat-policy [args]` (`/policy`, `/席位策略`, `/准入`): view or update
//!   the bound committee's seat admission and duplicate-duty policy. Viewing is
//!   open to committee members; mutating requires a committee owner or Senate
//!   owner (never agents, guests, or simulated chat) and human confirmation.
//! - `/bot-seat [list | add <alias> <bot_id> <duty> [timeout=60] [group=…] |
//!   remove <alias-or-bot_id>]` (`/bot`, `/外部席位`): the bound committee's
//!   external bot seats ([`senate_core::ExternalBotSeat`]). Listing is open
//!   to committee members; registering and removing require a committee
//!   owner or Senate owner (never bots, guests, or simulated chat) and human
//!   confirmation. The person who confirms answers for the bot. A bot
//!   mentioned natively in the message (`meta.mentions`) may stand for its
//!   id: `/bot add @iBot <duty>` seats it under an alias made from its name,
//!   `/bot add ibot @iBot <duty>` under `ibot`, and both keep its display
//!   name; `/bot rm @iBot` removes it.
//! - Auto-seeding initial committee owner on `/bind` when the committee has no
//!   configured or recorded owners yet.

use senate_core::api::CommitteeSeatPolicyInfo;
use senate_core::external_bot_seat::is_reserved_alias;
use senate_core::{
    Address, AgentPresence, CommitteeId, CommitteeSeatAction, CommitteeSeatChange,
    CommitteeSeatPolicy, CommitteeSeatPolicyChange, DuplicateDutyPolicy, Event, ExternalBotSeat,
    ExternalBotSeatChange, HubError, Locale, Name, SenatorName, meta,
};
use sha2::{Digest, Sha256};

use super::{ActionError, Engine, Flow, PendingAction, Settled, Stall, Waiting, derived_event_id};
use crate::brain::Intent;

/// What `/seat-policy <args>` asks to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SeatPolicyCommand {
    Show,
    Reset,
    Update(SeatPolicyPatch),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SeatPolicyPatch {
    pub default_alias_template: Option<Option<String>>,
    pub owners: Option<Option<Vec<Name>>>,
    pub allowed_principals: Option<Option<Vec<Name>>>,
    pub allowed_senators: Option<Option<Vec<SenatorName>>>,
    pub max_seats_per_owner: Option<Option<u32>>,
    pub duplicate_duty: Option<DuplicateDutyPolicy>,
}

fn is_clear_word(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "clear" | "none" | "any" | "unlimited" | "不限" | "清空" | "无"
    )
}

fn split_items(raw: &str) -> Vec<&str> {
    raw.split([',', '，', '、'])
        .map(|s| s.trim().trim_start_matches('@'))
        .filter(|s| !s.is_empty())
        .collect()
}

pub(super) fn parse_seat_policy_args(raw: &str, l: Locale) -> Result<SeatPolicyCommand, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("show") || trimmed == "查看" {
        return Ok(SeatPolicyCommand::Show);
    }
    if trimmed.eq_ignore_ascii_case("reset") || trimmed == "重置" {
        return Ok(SeatPolicyCommand::Reset);
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let mut patch = SeatPolicyPatch::default();
    let mut i = 0;
    while i < tokens.len() {
        let key = tokens[i].to_ascii_lowercase();
        let next = |idx: usize| -> Result<&str, String> {
            tokens.get(idx).copied().ok_or_else(|| {
                l.pick(
                    format!("`{}` 缺少参数值。{}", tokens[i], seat_policy_usage(l)),
                    format!("`{}` requires a value. {}", tokens[i], seat_policy_usage(l)),
                )
            })
        };
        match key.as_str() {
            "alias" | "default_alias_template" | "别名" => {
                let val = next(i + 1)?;
                i += 2;
                patch.default_alias_template = Some((!is_clear_word(val)).then(|| val.to_owned()));
            }
            "owners" | "owner" | "管理员" => {
                let val = next(i + 1)?;
                i += 2;
                if is_clear_word(val) {
                    patch.owners = Some(None);
                } else {
                    let mut list = Vec::new();
                    for item in split_items(val) {
                        let name = Name::new(item).map_err(|e| {
                            l.pick(
                                format!("无效的管理员用户名 `{item}`：{e}"),
                                format!("invalid owner handle `{item}`: {e}"),
                            )
                        })?;
                        list.push(name);
                    }
                    patch.owners = Some(Some(list));
                }
            }
            "allow" | "principals" | "allowed_principals" | "允许" => {
                let val = next(i + 1)?;
                i += 2;
                if is_clear_word(val) {
                    patch.allowed_principals = Some(None);
                } else {
                    let mut list = Vec::new();
                    for item in split_items(val) {
                        let name = Name::new(item).map_err(|e| {
                            l.pick(
                                format!("无效的用户名 `{item}`：{e}"),
                                format!("invalid principal handle `{item}`: {e}"),
                            )
                        })?;
                        list.push(name);
                    }
                    patch.allowed_principals = Some(Some(list));
                }
            }
            "senators" | "allowed_senators" | "特批" => {
                let val = next(i + 1)?;
                i += 2;
                if is_clear_word(val) {
                    patch.allowed_senators = Some(None);
                } else {
                    let mut list = Vec::new();
                    for item in split_items(val) {
                        let senator: SenatorName = item.parse().map_err(|e| {
                            l.pick(
                                format!("无效的席位名 `{item}`：{e}"),
                                format!("invalid senator name `{item}`: {e}"),
                            )
                        })?;
                        list.push(senator);
                    }
                    patch.allowed_senators = Some(Some(list));
                }
            }
            "max" | "max_seats" | "max_seats_per_owner" | "上限" => {
                let val = next(i + 1)?;
                i += 2;
                if is_clear_word(val) {
                    patch.max_seats_per_owner = Some(None);
                } else {
                    let n: u32 = val.parse().map_err(|_| {
                        l.pick(
                            format!("`max` 需要非负整数或 `unlimited`，收到 `{val}`。"),
                            format!(
                                "`max` expects a non-negative integer or `unlimited`, got `{val}`."
                            ),
                        )
                    })?;
                    patch.max_seats_per_owner = Some(Some(n));
                }
            }
            "duplicate" | "dup" | "duplicate_duty" | "重复职责" => {
                let val = next(i + 1)?;
                i += 2;
                let dup: DuplicateDutyPolicy = val.parse().map_err(|e| {
                    l.pick(
                        format!(
                            "无效的 duplicate 策略 `{val}`（可选：off / reject / replace_own）。"
                        ),
                        format!("{e}."),
                    )
                })?;
                patch.duplicate_duty = Some(dup);
            }
            other => {
                return Err(l.pick(
                    format!("不认识的策略项 `{other}`。{}", seat_policy_usage(l)),
                    format!(
                        "unknown seat-policy clause `{other}`. {}",
                        seat_policy_usage(l)
                    ),
                ));
            }
        }
    }
    Ok(SeatPolicyCommand::Update(patch))
}

pub(super) fn seat_policy_usage(l: Locale) -> &'static str {
    l.pick(
        "用法：/seat-policy [show | reset | owners <a,b|clear> | allow <a,b|clear> | senators <a,b|clear> | max <N|unlimited> | duplicate <off|reject|replace_own> | alias <{dir}-{branch}-{owner}|clear>]",
        "Usage: /seat-policy [show | reset | owners <a,b|clear> | allow <a,b|clear> | senators <a,b|clear> | max <N|unlimited> | duplicate <off|reject|replace_own> | alias <{dir}-{branch}-{owner}|clear>]",
    )
}

pub(super) fn format_policy_body(l: Locale, policy: &CommitteeSeatPolicy) -> String {
    let owners = match &policy.owners {
        Some(list) if !list.is_empty() => list
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", "),
        _ => l.pick(
            "（仅 Senate 负责人）".to_string(),
            "(Senate owners only)".to_string(),
        ),
    };
    let principals = match &policy.allowed_principals {
        None => l.pick("不限".to_string(), "any".to_string()),
        Some(list) if list.is_empty() => l.pick("禁止".to_string(), "none".to_string()),
        Some(list) => list
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", "),
    };
    let senators = match &policy.allowed_senators {
        None => l.pick("不限".to_string(), "any".to_string()),
        Some(list) if list.is_empty() => l.pick("无".to_string(), "none".to_string()),
        Some(list) => list
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", "),
    };
    let cap = policy
        .max_seats_per_owner
        .map(|n| n.to_string())
        .unwrap_or_else(|| l.pick("不限".to_string(), "unlimited".to_string()));
    let alias = policy
        .default_alias_template
        .as_deref()
        .unwrap_or(l.pick("未设置", "unset"));
    let dup = policy.effective_duplicate_duty();
    l.pick(
        format!(
            "委员会管理员 (owners)：{owners}\n允许归属人 (allowed_principals)：{principals}\n特批席位 (allowed_senators)：{senators}\n每人席位上限 (max_seats_per_owner)：{cap}\n相同职责策略 (duplicate_duty)：{dup}\n默认别名模板 (default_alias_template)：{alias}"
        ),
        format!(
            "owners: {owners}\nallowed_principals: {principals}\nallowed_senators: {senators}\nmax_seats_per_owner: {cap}\nduplicate_duty: {dup}\ndefault_alias_template: {alias}"
        ),
    )
}

pub(super) fn render_policy_info(l: Locale, info: &CommitteeSeatPolicyInfo) -> String {
    let source = if info.override_policy.is_some() {
        l.pick("运行时覆盖", "runtime override")
    } else {
        l.pick("服务端默认", "server default")
    };
    let header = l.pick(
        format!("委员会 `{}` 席位策略（{source}）：", info.committee),
        format!("Committee `{}` seat policy ({source}):", info.committee),
    );
    format!("{header}\n{}", format_policy_body(l, &info.effective))
}

pub(super) fn describe_unseat(
    l: Locale,
    committee: &CommitteeId,
    labels: &[String],
    skipped: &[String],
) -> String {
    let mut out = if labels.len() == 1 {
        let one = &labels[0];
        l.pick(
            format!("将 `{one}` 从委员会 `{committee}` 除席并释放其委员会别名"),
            format!("unseat `{one}` from `{committee}` and release its committee aliases"),
        )
    } else {
        let list = labels
            .iter()
            .map(|lbl| format!("- `{lbl}`"))
            .collect::<Vec<_>>()
            .join("\n");
        l.pick(
            format!(
                "将以下 {} 个 Agent 从委员会 `{committee}` 除席并释放其委员会别名：\n{list}",
                labels.len()
            ),
            format!(
                "unseat the following {} agents from `{committee}` and release their committee aliases:\n{list}",
                labels.len()
            ),
        )
    };
    if !skipped.is_empty() {
        let skip_list = skipped
            .iter()
            .map(|s| format!("- {s}"))
            .collect::<Vec<_>>()
            .join("\n");
        out.push_str(&l.pick(
            format!("\n\n已跳过以下 {} 项：\n{skip_list}", skipped.len()),
            format!("\n\nSkipped {} item(s):\n{skip_list}", skipped.len()),
        ));
    }
    out
}

fn format_unseat_label(
    aliases: &senate_core::alias::CommitteeAliases,
    committee: &CommitteeId,
    senator: &SenatorName,
) -> String {
    match aliases.alias_of(committee, senator) {
        Some(alias) if alias != senator => format!("{alias} ({senator})"),
        _ => senator.to_string(),
    }
}

fn format_freed_aliases(l: Locale, removed: &[SenatorName]) -> String {
    if removed.is_empty() {
        String::new()
    } else {
        let list = removed
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        l.pick(
            format!("，并已释放别名：{list}"),
            format!(", and freed aliases: {list}"),
        )
    }
}

pub(super) fn describe_seat_policy(
    l: Locale,
    committee: &CommitteeId,
    policy: Option<&CommitteeSeatPolicy>,
) -> String {
    match policy {
        None => l.pick(
            format!("重置委员会 `{committee}` 的席位策略覆盖（恢复服务端默认）"),
            format!("reset the runtime seat policy override of `{committee}` to server defaults"),
        ),
        Some(p) => l.pick(
            format!(
                "更新委员会 `{committee}` 的席位策略：\n{}",
                format_policy_body(l, p)
            ),
            format!(
                "update the seat policy of `{committee}`:\n{}",
                format_policy_body(l, p)
            ),
        ),
    }
}

pub(super) fn simulated_seat_governance(l: Locale) -> &'static str {
    l.pick(
        "模拟消息不能除席 Agent 或修改委员会席位策略；请在真实群聊中操作。",
        "Simulated messages cannot unseat agents or change committee seat policies; do this in a real chat.",
    )
}

/// What `/bot-seat <args>` asks to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BotSeatCommand {
    List,
    Add {
        alias: Name,
        bot_id: String,
        /// The bot's name as the platform shows it, when it was mentioned.
        display_name: Option<String>,
        duty: String,
        timeout: Option<u64>,
        group: Option<String>,
    },
    Remove {
        /// The alias, bot id or display name, as written (no `@`).
        target: String,
        /// The id of the bot `target` mentions natively, if it does.
        bot_id: Option<String>,
    },
}

/// A guest of this platform the message mentions natively, from
/// [`meta::MENTIONS`]: an external bot to seat, usually.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MentionedGuest {
    /// Its platform id (`ou_…`).
    pub(super) id: String,
    /// Its name as the platform shows it, without `@`.
    pub(super) name: String,
}

/// The guests of `platform` among a chat's `mentions` (its
/// [`meta::MENTIONS`]), the Speaker itself (`bot_name`) left out, each once.
pub(super) fn mentioned_guests(
    mentions: Option<&serde_json::Value>,
    platform: &str,
    bot_name: &str,
) -> Vec<MentionedGuest> {
    let mut out: Vec<MentionedGuest> = Vec::new();
    let Some(mentions) = mentions.and_then(|m| m.as_array()) else {
        return out;
    };
    for mention in mentions {
        let Some(Address::Guest(guest)) = mention
            .get("address")
            .and_then(|a| a.as_str())
            .and_then(|a| a.parse::<Address>().ok())
        else {
            continue;
        };
        let name = mention
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or_default()
            .trim()
            .trim_start_matches('@')
            .trim();
        if guest.platform() != platform
            || name.is_empty()
            || name.eq_ignore_ascii_case(bot_name.trim().trim_start_matches('@'))
            || out.iter().any(|m| m.id == guest.id())
        {
            continue;
        }
        out.push(MentionedGuest {
            id: guest.id().to_owned(),
            name: name.to_owned(),
        });
    }
    out
}

/// One word of `/bot-seat` arguments: a quoted string, a native mention
/// (whose name may have spaces), or a plain word.
#[derive(Debug)]
struct Arg {
    text: String,
    /// The mention it is (its index): `@<name>`, or the bot's own id.
    mention: Option<usize>,
    /// Written with a leading `@`.
    at: bool,
}

/// The mention `word` names: `@<name>`, or the bot's id with or without `@`.
fn mention_named(word: &str, mentions: &[MentionedGuest]) -> Option<usize> {
    let bare = word.trim_start_matches('@');
    mentions.iter().position(|m| m.id == bare).or_else(|| {
        word.starts_with('@')
            .then(|| mentions.iter().position(|m| m.name == bare))
            .flatten()
    })
}

/// Split `/bot-seat` arguments into words, keeping a quoted string and a
/// mention of a multi-word name (`@Ad Data Bot`) whole.
fn split_args(raw: &str, mentions: &[MentionedGuest]) -> Vec<Arg> {
    let mut out = Vec::new();
    let mut rest = raw.trim_start();
    while !rest.is_empty() {
        let open = rest.chars().next().unwrap_or(' ');
        let close = match open {
            '"' => Some('"'),
            '“' => Some('”'),
            '「' => Some('」'),
            _ => None,
        };
        if let Some(close) = close
            && let Some(len) = rest[open.len_utf8()..].find(close)
        {
            let inner = rest[open.len_utf8()..open.len_utf8() + len].trim();
            rest = &rest[open.len_utf8() + len + close.len_utf8()..];
            out.push(Arg {
                text: inner.to_owned(),
                mention: mention_named(inner, mentions),
                at: inner.starts_with('@'),
            });
            rest = rest.trim_start();
            continue;
        }
        if let Some(after) = rest.strip_prefix('@') {
            // The longest mentioned name this `@` starts, ending a word.
            let named = mentions
                .iter()
                .enumerate()
                .filter(|(_, m)| {
                    after.strip_prefix(m.name.as_str()).is_some_and(|tail| {
                        tail.is_empty() || tail.starts_with(char::is_whitespace)
                    })
                })
                .max_by_key(|(_, m)| m.name.len());
            if let Some((index, m)) = named {
                let len = 1 + m.name.len();
                out.push(Arg {
                    text: rest[..len].to_owned(),
                    mention: Some(index),
                    at: true,
                });
                rest = rest[len..].trim_start();
                continue;
            }
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let word = &rest[..end];
        out.push(Arg {
            text: word.to_owned(),
            mention: mention_named(word, mentions),
            at: word.starts_with('@'),
        });
        rest = rest[end..].trim_start();
    }
    out
}

/// An alias for a bot seated by its mention alone, from its `name`: ASCII
/// lowercased, anything a name cannot hold made `-`. When nothing usable
/// is left (or it is reserved), `bot-<8 hex of its id>`.
pub(super) fn alias_for(name: &str, bot_id: &str) -> Option<Name> {
    let mut slug = String::new();
    for c in name.trim().trim_start_matches('@').chars() {
        let c = if c.is_ascii_alphanumeric() {
            c.to_ascii_lowercase()
        } else if !c.is_ascii() && c.is_alphabetic() {
            c
        } else {
            '-'
        };
        if c == '-' && (slug.is_empty() || slug.ends_with('-')) {
            continue;
        }
        if slug.len() + c.len_utf8() > 63 {
            break;
        }
        slug.push(c);
    }
    Name::new(slug.trim_end_matches('-'))
        .ok()
        .filter(|alias| !is_reserved_alias(alias))
        .or_else(|| {
            let digest = hex::encode(Sha256::digest(bot_id.as_bytes()));
            Name::new(format!("bot-{}", &digest[..8])).ok()
        })
}

/// Whether `/bot-seat <args>` only lists.
pub(crate) fn bot_seat_is_list(args: &str) -> bool {
    let trimmed = args.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("list")
        || trimmed.eq_ignore_ascii_case("ls")
        || trimmed.eq_ignore_ascii_case("show")
        || trimmed == "查看"
        || trimmed == "列表"
}

fn bot_seat_usage(l: Locale) -> &'static str {
    l.pick(
        "用法：/外部席位 [list] | add <别名> <bot_id或@机器人> <职责> [timeout=60] [group=<群>] | add @机器人 <职责> | remove <别名、bot_id 或 @机器人>（也可用 /bot）",
        "Usage: /bot-seat [list] | add <alias> <bot_id-or-@bot> <duty> [timeout=60] [group=<group>] | add @bot <duty> | remove <alias, bot_id or @bot> (or /bot)",
    )
}

pub(super) fn parse_bot_seat_args(
    raw: &str,
    l: Locale,
    mentions: &[MentionedGuest],
) -> Result<BotSeatCommand, String> {
    if bot_seat_is_list(raw) {
        return Ok(BotSeatCommand::List);
    }
    let trimmed = raw.trim();
    let (verb, rest) = trimmed
        .split_once(char::is_whitespace)
        .map_or((trimmed, ""), |(v, r)| (v, r.trim()));
    match verb.to_ascii_lowercase().as_str() {
        "add" | "register" | "添加" | "登记" => {
            let mut timeout = None;
            let mut group = None;
            let mut words = Vec::new();
            for arg in split_args(rest, mentions) {
                if arg.mention.is_none()
                    && let Some(value) = arg.text.strip_prefix("timeout=")
                {
                    timeout = Some(value.parse::<u64>().map_err(|_| {
                        l.pick(
                            format!("无效的超时 `{value}`。{}", bot_seat_usage(l)),
                            format!("invalid timeout `{value}`. {}", bot_seat_usage(l)),
                        )
                    })?);
                } else if arg.mention.is_none()
                    && let Some(value) = arg.text.strip_prefix("group=")
                {
                    group = Some(value.to_owned());
                } else {
                    words.push(arg);
                }
            }
            let join = |args: &[Arg]| {
                args.iter()
                    .map(|a| a.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            // `add @Bot <duty>`: the mentioned bot, named after itself,
            // unless the next word names a bot too (`add <alias> <bot> …`).
            if let [first, second, ..] = words.as_slice()
                && first.at
                && let Some(index) = first.mention
                && second.mention.is_none()
                && !second.at
            {
                let bot = &mentions[index];
                let alias =
                    alias_for(&bot.name, &bot.id).ok_or_else(|| bot_seat_usage(l).to_owned())?;
                return Ok(BotSeatCommand::Add {
                    alias,
                    bot_id: bot.id.clone(),
                    display_name: Some(bot.name.clone()),
                    duty: join(&words[1..]),
                    timeout,
                    group,
                });
            }
            let [alias, bot, duty @ ..] = words.as_slice() else {
                return Err(bot_seat_usage(l).to_owned());
            };
            if duty.is_empty() {
                return Err(bot_seat_usage(l).to_owned());
            }
            let alias = match Name::new(alias.text.trim_start_matches('@')) {
                Ok(name) => name,
                Err(e) => match alias.mention.map(|i| &mentions[i]) {
                    Some(m) => {
                        alias_for(&m.name, &m.id).ok_or_else(|| bot_seat_usage(l).to_owned())?
                    }
                    None => {
                        return Err(l.pick(
                            format!("无效的别名 `{}`：{e}", alias.text),
                            format!("invalid alias `{}`: {e}", alias.text),
                        ));
                    }
                },
            };
            let (bot_id, display_name) = match bot.mention.map(|i| &mentions[i]) {
                Some(m) => (m.id.clone(), Some(m.name.clone())),
                None => (bot.text.trim_start_matches('@').to_owned(), None),
            };
            Ok(BotSeatCommand::Add {
                alias,
                bot_id,
                display_name,
                duty: join(duty),
                timeout,
                group,
            })
        }
        "remove" | "rm" | "unseat" | "移除" | "删除" if !rest.is_empty() => {
            let args = split_args(rest, mentions);
            let bot_id = match args.as_slice() {
                [only] => only.mention.map(|i| mentions[i].id.clone()),
                _ => None,
            };
            let target = match args.as_slice() {
                [only] => only.text.clone(),
                _ => rest.to_owned(),
            };
            Ok(BotSeatCommand::Remove {
                target: target.trim_start_matches('@').trim().to_owned(),
                bot_id,
            })
        }
        _ => Err(bot_seat_usage(l).to_owned()),
    }
}

fn format_bot_seat(l: Locale, seat: &ExternalBotSeat) -> String {
    let timeout = seat.effective_timeout_secs();
    let group = seat
        .group_id
        .as_deref()
        .map(|g| l.pick(format!("，群 {g}"), format!(", group {g}")))
        .unwrap_or_default();
    let actions = if seat.is_query_only() {
        l.pick("只读".to_owned(), "query-only".to_owned())
    } else {
        seat.actions.join(", ")
    };
    // Its name as the platform shows it, when that is not its alias.
    let (named_zh, named_en) = match seat
        .display_name
        .as_deref()
        .filter(|dn| *dn != seat.alias.as_str())
    {
        Some(dn) => (format!("{dn}，"), format!("{dn}, ")),
        None => (String::new(), String::new()),
    };
    l.pick(
        format!(
            "- `{}`（{named_zh}guest::{}/{}，第 {} 代，{actions}，超时 {timeout}s{group}，负责人 {}）：{}",
            seat.alias, seat.platform, seat.bot_id, seat.generation, seat.registered_by, seat.duty
        ),
        format!(
            "- `{}` ({named_en}guest::{}/{}, generation {}, {actions}, timeout {timeout}s{group}, answered for by {}): {}",
            seat.alias, seat.platform, seat.bot_id, seat.generation, seat.registered_by, seat.duty
        ),
    )
}

pub(super) fn describe_bot_seat(
    l: Locale,
    committee: &CommitteeId,
    change: &ExternalBotSeatChange,
) -> String {
    match change {
        ExternalBotSeatChange::Register(seat) => l.pick(
            format!(
                "为委员会 `{committee}` 登记外部机器人只读席位，并由你为它负责：\n{}",
                format_bot_seat(l, seat)
            ),
            format!(
                "register a query-only external bot seat on `{committee}`, answered for by you:\n{}",
                format_bot_seat(l, seat)
            ),
        ),
        ExternalBotSeatChange::Unseat {
            platform, bot_id, ..
        } => l.pick(
            format!("移除外部机器人 guest::{platform}/{bot_id} 在委员会 `{committee}` 的席位"),
            format!("remove external bot guest::{platform}/{bot_id} from `{committee}`"),
        ),
    }
}

/// `/unseat`'s target without what copying it may bring along: brackets,
/// a leading `@`, `senator::`.
fn unseat_target(raw: &str) -> &str {
    let target = raw.trim();
    let target = target
        .strip_prefix('[')
        .and_then(|t| t.strip_suffix(']'))
        .unwrap_or(target)
        .trim()
        .trim_start_matches('@');
    target.strip_prefix("senator::").unwrap_or(target).trim()
}

/// A short session id as written: six hex digits or more, hyphens allowed
/// (a UUID's start), lowercased.
fn short_id(text: &str) -> Option<String> {
    let text = text.trim();
    let digits = text.bytes().filter(u8::is_ascii_hexdigit).count();
    (digits >= 6
        && !text.starts_with('-')
        && text.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
    .then(|| text.to_ascii_lowercase())
}

/// A seat's label as a chat shows an unaliased session seat
/// (`alice·claude(fa627f4a)`, `alice·claude`, `claude-fa627f4a`), or a
/// part of it (`claude(fa627f4a)`, `(fa627f4a)`, `fa627f4a`).
#[derive(Debug, PartialEq, Eq)]
struct SeatLabel {
    owner: Option<String>,
    runtime: Option<String>,
    short: Option<String>,
}

impl SeatLabel {
    fn parse(target: &str) -> Option<Self> {
        let target = target.trim();
        // A trailing `(<short id>)`, ASCII or full-width.
        let (head, short) =
            match [('(', ')'), ('（', '）')]
                .into_iter()
                .find_map(|(open, close)| {
                    let inner = target.strip_suffix(close)?;
                    let at = inner.rfind(open)?;
                    Some((&inner[..at], &inner[at + open.len_utf8()..]))
                }) {
                Some((head, inner)) => (head.trim(), Some(short_id(inner)?)),
                None => (target, None),
            };
        let owned = head
            .split_once(['·', '・', '•'])
            .or_else(|| short.as_ref().and_then(|_| head.rsplit_once('.')));
        if let Some((owner, runtime)) = owned {
            let (owner, runtime) = (owner.trim(), runtime.trim());
            if owner.is_empty() || !is_runtime(runtime) {
                return None;
            }
            return Some(Self {
                owner: Some(owner.to_owned()),
                runtime: Some(runtime.to_owned()),
                short,
            });
        }
        if short.is_some() {
            return match head {
                "" => Some(Self {
                    owner: None,
                    runtime: None,
                    short,
                }),
                runtime if is_runtime(runtime) => Some(Self {
                    owner: None,
                    runtime: Some(runtime.to_owned()),
                    short,
                }),
                _ => None,
            };
        }
        if let Some((runtime, id)) = head.split_once('-')
            && is_runtime(runtime)
            && let Some(short) = short_id(id.strip_prefix("h-").unwrap_or(id))
        {
            return Some(Self {
                owner: None,
                runtime: Some(runtime.to_owned()),
                short: Some(short),
            });
        }
        short_id(head).map(|short| Self {
            owner: None,
            runtime: None,
            short: Some(short),
        })
    }

    /// Whether `agent` (run by `owner`) is the seat this labels; `is_owner`
    /// says whether a person is the owner as written.
    fn matches(
        &self,
        agent: &SenatorName,
        is_owner: impl Fn(&Name, &str) -> bool,
        owner: Option<&Name>,
    ) -> bool {
        let Some((runtime, id)) = agent
            .is_session_name()
            .then(|| agent.as_str().split_once('-'))
            .flatten()
        else {
            return false;
        };
        let id = id.strip_prefix("h-").unwrap_or(id).to_ascii_lowercase();
        self.owner
            .as_deref()
            .is_none_or(|said| owner.is_some_and(|owner| is_owner(owner, said)))
            && self
                .runtime
                .as_deref()
                .is_none_or(|said| said.eq_ignore_ascii_case(runtime))
            && self
                .short
                .as_deref()
                .is_none_or(|short| id.starts_with(short))
    }
}

/// A runtime as a seat's label names it: `claude`, `codex`.
fn is_runtime(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_alphanumeric())
}

impl Engine {
    pub(super) fn human_person(&self, from: &Address) -> Option<Name> {
        let Address::Senator(senator) = from else {
            return None;
        };
        self.roster
            .principal(senator.name())
            .filter(|p| p.kind.is_person())
            .map(|p| p.handle.clone())
    }

    /// The agent `/unseat <raw>` names on `committee`, as copied from
    /// `/status` or a Speaker message: an alias or primary name, either
    /// one qualified `<committee>::` (only this committee's), or a seat's
    /// label (`alice·claude(fa627f4a)`, `claude-fa627f4a`, a bare short id)
    /// matched among `candidates`, the agents on this committee, alone.
    /// A label two of them share names neither.
    fn resolve_direct_unseat_target(
        &self,
        aliases: &senate_core::alias::CommitteeAliases,
        committee: &CommitteeId,
        raw: &str,
        candidates: &[SenatorName],
        presence: &[AgentPresence],
        l: Locale,
    ) -> Result<Option<SenatorName>, String> {
        let person = || {
            l.pick(
                format!("`{raw}` 是人类成员，不能被除席。"),
                format!("`{raw}` is a person and cannot be unseated."),
            )
        };
        let target = unseat_target(raw);
        let (scoped, target) = match target.split_once("::") {
            Some((prefix, rest)) => {
                let rest = rest.strip_prefix("senator::").unwrap_or(rest).trim();
                if prefix.trim().is_empty() || rest.is_empty() || rest.contains("::") {
                    return Err(l.pick(
                        format!("`{raw}` 不是有效的 Agent 名称。"),
                        format!("`{raw}` is not an agent name."),
                    ));
                }
                let prefix = prefix.trim();
                if prefix != committee.as_str() {
                    return Err(l.pick(
                        format!(
                            "`{raw}` 指向其他委员会 `{prefix}`，当前群绑定的是 `{committee}`，不能跨委员会除席。"
                        ),
                        format!(
                            "`{raw}` names another committee `{prefix}`; `/unseat` here only affects `{committee}`."
                        ),
                    ));
                }
                (true, rest)
            }
            None => (false, target),
        };
        if let Ok(parsed) = target.parse::<SenatorName>() {
            if scoped {
                if let Some(primary) = aliases.get(committee, &parsed) {
                    return Ok(Some(primary.clone()));
                }
            } else {
                match aliases.resolve_bare(&parsed, Some(committee)) {
                    senate_core::alias::AliasMatch::One(primary)
                    | senate_core::alias::AliasMatch::Ambiguous {
                        own: Some(primary), ..
                    } => return Ok(Some(primary)),
                    senate_core::alias::AliasMatch::Ambiguous { own: None, .. } => {
                        return Err(l.pick(
                            format!("`{raw}` 对应多个不同委员会的别名，请改用完整的 Agent 名称。"),
                            format!(
                                "`{raw}` matches aliases on multiple committees; use the agent's primary name."
                            ),
                        ));
                    }
                    senate_core::alias::AliasMatch::NotAlias => {}
                }
            }
            if self.roster.is_agent(&parsed) {
                return Ok(Some(parsed));
            }
            if self.roster.is_person(&parsed) {
                return Err(person());
            }
        }
        let matched = self.unseat_label_matches(committee, target, candidates, presence);
        match matched.as_slice() {
            [one] => Ok(Some(one.clone())),
            [] if scoped || SeatLabel::parse(target).is_some() => Err(l.pick(
                format!("在委员会 `{committee}` 里找不到可移除的 Agent `{raw}`。"),
                format!("Could not find an agent `{raw}` to unseat on `{committee}`."),
            )),
            [] => Ok(None),
            several => {
                let names = several
                    .iter()
                    .map(|s| format!("`{s}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(l.pick(
                    format!("`{raw}` 匹配本委员会多个 Agent（{names}），请改用完整主名。"),
                    format!(
                        "`{raw}` matches multiple agents on `{committee}` ({names}); use the full agent name."
                    ),
                ))
            }
        }
    }

    /// The agents on `committee` (`/unseat` may name no other): those
    /// seated or present there and those with an alias there; never the
    /// Speaker, its built-in session, or a person.
    async fn unseat_candidates(
        &self,
        aliases: &senate_core::alias::CommitteeAliases,
        committee: &CommitteeId,
    ) -> (Vec<SenatorName>, Vec<AgentPresence>) {
        let presence = match self.hub.presence(committee).await {
            Ok(page) => page.agents,
            Err(_) => Vec::new(),
        };
        let mut candidates: Vec<SenatorName> = Vec::new();
        let all = self
            .hub
            .committee_agents(committee)
            .await
            .unwrap_or_default()
            .into_iter()
            .chain(presence.iter().map(|p| p.agent.clone()))
            .chain(
                aliases
                    .iter()
                    .filter(|q| q.committee == *committee)
                    .map(|q| q.primary),
            );
        for agent in all {
            if agent == self.me
                || self.roster.built_in() == Some(&agent)
                || self.roster.is_person(&agent)
                || candidates.contains(&agent)
            {
                continue;
            }
            candidates.push(agent);
        }
        (candidates, presence)
    }

    /// The `candidates` whose seat `target` labels: as a chat shows it
    /// on `committee`, or by owner, runtime and short id.
    fn unseat_label_matches(
        &self,
        committee: &CommitteeId,
        target: &str,
        candidates: &[SenatorName],
        presence: &[AgentPresence],
    ) -> Vec<SenatorName> {
        let names = self.seat_names().with_presence(committee, presence);
        let shown = target.to_lowercase();
        let label = SeatLabel::parse(target);
        candidates
            .iter()
            .filter(|agent| {
                names.agent(committee, agent).to_lowercase() == shown
                    || label.as_ref().is_some_and(|label| {
                        label.matches(
                            agent,
                            |owner, said| {
                                owner.as_str().eq_ignore_ascii_case(said)
                                    || names
                                        .person(owner)
                                        .is_some_and(|p| p.to_lowercase() == said.to_lowercase())
                            },
                            self.roster.owner_of(agent),
                        )
                    })
            })
            .cloned()
            .collect()
    }

    pub(super) async fn request_unseat(
        &mut self,
        chat: &Event,
        targets: &[String],
    ) -> Result<Flow, Stall> {
        // After a bind in an agent plan, the plan acts on the new committee;
        // the chat still reads in its own group's language.
        let committee = self.acting_committee(chat);
        let l = self.locale(&chat.committee);
        if chat.is_simulated() {
            return self.say(chat, simulated_seat_governance(l)).await;
        }
        let Some(person) = self.human_person(&chat.from) else {
            return self
                .say(
                    chat,
                    l.pick(
                        "只有已认证的人类成员可以移除 Agent 席位。",
                        "Only an authenticated human member may unseat an agent.",
                    ),
                )
                .await;
        };
        let mut cleaned = Vec::new();
        for entry in targets {
            for token in crate::syntax::parse_unseat_targets(entry) {
                if !cleaned.iter().any(|existing| existing == &token) {
                    cleaned.push(token);
                }
            }
        }
        if cleaned.is_empty() {
            return self
                .say(
                    chat,
                    l.pick(
                        "请指定要移除的 Agent 名称或别名，例如 `/unseat reviewer` 或 `/unseat agent1 agent2`。",
                        "Name one or more agents or aliases to unseat, e.g. `/unseat reviewer` or `/unseat agent1 agent2`.",
                    ),
                )
                .await;
        }

        let aliases = self.hub.aliases().await.unwrap_or_default();
        let may_govern = self.hub.may_govern_committee(&person, &committee).await?;
        let (candidates, presence) = self.unseat_candidates(&aliases, &committee).await;

        // Single target: preserve interactive `settle` fallback for fuzzy/owner names.
        if cleaned.len() == 1 {
            let raw = &cleaned[0];
            let senator = match self.resolve_direct_unseat_target(
                &aliases,
                &committee,
                raw,
                &candidates,
                &presence,
                l,
            ) {
                Ok(Some(agent)) => agent,
                Err(msg) => return self.say(chat, &msg).await,
                Ok(None) => {
                    let waiting = Waiting::Intent {
                        intent: Intent::Unseat {
                            targets: vec![raw.clone()],
                        },
                        said: raw.clone(),
                        confirm: true,
                    };
                    match self.settle(chat, raw, "", waiting).await? {
                        Settled::To(agent) if !self.roster.is_person(&agent) => agent,
                        Settled::To(_) => {
                            let msg = l.pick(
                                format!("`{raw}` 是人类成员，不能被除席。"),
                                format!("`{raw}` is a person and cannot be unseated."),
                            );
                            return self.say(chat, &msg).await;
                        }
                        Settled::Unknown | Settled::Child(_) => {
                            let msg = l.pick(
                                format!("在委员会 `{committee}` 里找不到可移除的 Agent `{raw}`。"),
                                format!(
                                    "Could not find an agent `{raw}` to unseat on `{committee}`."
                                ),
                            );
                            return self.say(chat, &msg).await;
                        }
                        Settled::Asked => return Ok(Flow::Done),
                    }
                }
            };

            if self.roster.built_in() == Some(&senator) || self.roster.is_person(&senator) {
                let msg = l.pick(
                    format!("`{senator}` 不是可除席的普通 Agent 席位。"),
                    format!("`{senator}` is not an ordinary agent seat and cannot be unseated."),
                );
                return self.say(chat, &msg).await;
            }

            let owns_agent = self.roster.owner_of(&senator) == Some(&person);
            if !owns_agent && !may_govern {
                let owner_hint = self
                    .roster
                    .owner_of(&senator)
                    .map(|o| format!(" ({o})"))
                    .unwrap_or_default();
                let msg = l.pick(
                    format!(
                        "无权移除 `{senator}`{owner_hint}：只有该 Agent 的归属人、本委员会管理员或当前 Senate 负责人可以执行除席。"
                    ),
                    format!(
                        "You are not authorized to unseat `{senator}`{owner_hint}: only its owner, a committee owner, or a Senate owner may unseat it."
                    ),
                );
                return self.say(chat, &msg).await;
            }

            let label = format_unseat_label(&aliases, &committee, &senator);
            self.restate_or_run(
                chat,
                PendingAction::Unseat {
                    committee,
                    senators: vec![senator],
                    labels: vec![label],
                    skipped: Vec::new(),
                },
                true,
            )
            .await?;
            return Ok(Flow::Done);
        }

        // Batch targets: validate each item, deduplicate by resolved senator,
        // and surface any skipped items explicitly instead of dropping them silently.
        let mut senators = Vec::new();
        let mut labels = Vec::new();
        let mut skipped = Vec::new();
        for raw in &cleaned {
            let resolved = match self.resolve_direct_unseat_target(
                &aliases,
                &committee,
                raw,
                &candidates,
                &presence,
                l,
            ) {
                Ok(Some(agent)) => agent,
                Ok(None) => {
                    skipped.push(l.pick(
                        format!("`{raw}`：找不到可移除的 Agent"),
                        format!("`{raw}`: agent not found"),
                    ));
                    continue;
                }
                Err(reason) => {
                    skipped.push(reason);
                    continue;
                }
            };
            if self.roster.built_in() == Some(&resolved) || self.roster.is_person(&resolved) {
                skipped.push(l.pick(
                    format!("`{resolved}`：不是可除席的普通 Agent 席位"),
                    format!("`{resolved}`: not an ordinary agent seat"),
                ));
                continue;
            }
            if senators.iter().any(|existing| existing == &resolved) {
                continue;
            }
            let owns_agent = self.roster.owner_of(&resolved) == Some(&person);
            if !owns_agent && !may_govern {
                let owner_hint = self
                    .roster
                    .owner_of(&resolved)
                    .map(|o| l.pick(format!("（归属人：{o}）"), format!(" (owner: {o})")))
                    .unwrap_or_default();
                skipped.push(l.pick(
                    format!("`{resolved}`：无权移除{owner_hint}"),
                    format!("`{resolved}`: not authorized{owner_hint}"),
                ));
                continue;
            }
            labels.push(format_unseat_label(&aliases, &committee, &resolved));
            senators.push(resolved);
        }

        if senators.is_empty() {
            let list = skipped
                .iter()
                .map(|s| format!("- {s}"))
                .collect::<Vec<_>>()
                .join("\n");
            let msg = l.pick(
                format!("没有可移除的目标：\n{list}"),
                format!("No agents can be unseated:\n{list}"),
            );
            return self.say(chat, &msg).await;
        }

        self.restate_or_run(
            chat,
            PendingAction::Unseat {
                committee,
                senators,
                labels,
                skipped,
            },
            true,
        )
        .await?;
        Ok(Flow::Done)
    }

    pub(super) async fn execute_unseat(
        &self,
        committee: &CommitteeId,
        senators: &[SenatorName],
        requester: &Address,
        trigger: &str,
    ) -> Result<String, ActionError> {
        let l = self.locale(committee);
        let Some(person) = self.human_person(requester) else {
            return Err(ActionError::Refused);
        };
        let may_govern = self
            .hub
            .may_govern_committee(&person, committee)
            .await
            .map_err(|e| ActionError::Retry(Stall::Hub(e)))?;

        if senators.len() == 1 {
            let senator = &senators[0];
            let owns_agent = self.roster.owner_of(senator) == Some(&person);
            if !owns_agent && !may_govern {
                return Err(ActionError::Refused);
            }
            let id = derived_event_id(&[
                "speaker-unseat",
                committee.as_str(),
                senator.as_str(),
                trigger,
            ]);
            let change = CommitteeSeatChange {
                senator: senator.clone(),
                action: CommitteeSeatAction::Unseat,
                by: person,
            };
            let info = self
                .hub
                .set_committee_seat(committee, change, id, false)
                .await
                .map_err(|e| match e {
                    HubError::Rejected(msg) => ActionError::NotRun(msg),
                    other => ActionError::Retry(Stall::Hub(other)),
                })?;
            let freed = format_freed_aliases(l, &info.removed_aliases);
            return Ok(l.pick(
                format!(
                    "已将 `{}` 从委员会 `{}` 除席（seq {}）{freed}。",
                    info.senator, info.committee, info.seq
                ),
                format!(
                    "Unseated `{}` from `{}` (seq {}){freed}.",
                    info.senator, info.committee, info.seq
                ),
            ));
        }

        let mut succeeded = Vec::new();
        let mut failed = Vec::new();
        for senator in senators {
            let owns_agent = self.roster.owner_of(senator) == Some(&person);
            if !owns_agent && !may_govern {
                failed.push(l.pick(
                    format!("`{senator}`：权限已变更，无权移除"),
                    format!("`{senator}`: not authorized"),
                ));
                continue;
            }
            let id = derived_event_id(&[
                "speaker-unseat",
                committee.as_str(),
                senator.as_str(),
                trigger,
            ]);
            let change = CommitteeSeatChange {
                senator: senator.clone(),
                action: CommitteeSeatAction::Unseat,
                by: person.clone(),
            };
            match self
                .hub
                .set_committee_seat(committee, change, id, false)
                .await
            {
                Ok(info) => {
                    let freed = format_freed_aliases(l, &info.removed_aliases);
                    succeeded.push(l.pick(
                        format!("- `{}`（seq {}）{freed}", info.senator, info.seq),
                        format!("- `{}` (seq {}){freed}", info.senator, info.seq),
                    ));
                }
                Err(HubError::Rejected(msg)) => {
                    failed.push(format!("`{senator}`: {msg}"));
                }
                Err(other) => return Err(ActionError::Retry(Stall::Hub(other))),
            }
        }

        if succeeded.is_empty() {
            let list = failed
                .iter()
                .map(|f| format!("- {f}"))
                .collect::<Vec<_>>()
                .join("\n");
            return Err(ActionError::NotRun(l.pick(
                format!("批量除席未能执行：\n{list}"),
                format!("Batch unseat could not run:\n{list}"),
            )));
        }

        let mut summary = l.pick(
            format!(
                "已从委员会 `{committee}` 批量除席 {} 个 Agent：\n{}",
                succeeded.len(),
                succeeded.join("\n")
            ),
            format!(
                "Unseated {} agents from `{committee}`:\n{}",
                succeeded.len(),
                succeeded.join("\n")
            ),
        );
        if !failed.is_empty() {
            let fail_list = failed
                .iter()
                .map(|f| format!("- {f}"))
                .collect::<Vec<_>>()
                .join("\n");
            summary.push_str(&l.pick(
                format!("\n\n以下 {} 项失败：\n{fail_list}", failed.len()),
                format!("\n\n{} item(s) failed:\n{fail_list}", failed.len()),
            ));
        }
        Ok(summary)
    }

    pub(super) async fn request_seat_policy(
        &mut self,
        chat: &Event,
        args: &str,
    ) -> Result<Flow, Stall> {
        // After a bind in an agent plan, the plan acts on the new committee;
        // the chat still reads in its own group's language.
        let committee = self.acting_committee(chat);
        let l = self.locale(&chat.committee);
        let cmd = match parse_seat_policy_args(args, l) {
            Ok(cmd) => cmd,
            Err(msg) => return self.say(chat, &msg).await,
        };
        if matches!(cmd, SeatPolicyCommand::Show) {
            let info = self.hub.committee_seat_policy(&committee).await?;
            return self.say(chat, &render_policy_info(l, &info)).await;
        }
        if chat.is_simulated() {
            return self.say(chat, simulated_seat_governance(l)).await;
        }
        let Some(person) = self.human_person(&chat.from) else {
            return self
                .say(
                    chat,
                    l.pick(
                        "只有已认证的人类管理员可以修改委员会席位策略。",
                        "Only an authenticated human owner may change a committee's seat policy.",
                    ),
                )
                .await;
        };
        if !self.hub.may_govern_committee(&person, &committee).await? {
            let msg = l.pick(
                format!(
                    "无权修改委员会 `{committee}` 的席位策略：只有当前 Senate 负责人或本委员会管理员可以操作。"
                ),
                format!(
                    "You are not authorized to change `{committee}`'s seat policy: only a Senate owner or committee owner may do so."
                ),
            );
            return self.say(chat, &msg).await;
        }

        let next_policy = match cmd {
            SeatPolicyCommand::Show => unreachable!(),
            SeatPolicyCommand::Reset => None,
            SeatPolicyCommand::Update(patch) => {
                let current = self.hub.committee_seat_policy(&committee).await?;
                let mut next = current.override_policy.unwrap_or(current.effective);
                if let Some(alias) = patch.default_alias_template {
                    next.default_alias_template = alias;
                }
                if let Some(owners) = patch.owners {
                    next.owners = owners;
                }
                if let Some(principals) = patch.allowed_principals {
                    next.allowed_principals = principals;
                }
                if let Some(senators) = patch.allowed_senators {
                    next.allowed_senators = senators;
                }
                if let Some(cap) = patch.max_seats_per_owner {
                    next.max_seats_per_owner = cap;
                }
                if let Some(dup) = patch.duplicate_duty {
                    next.duplicate_duty = Some(dup);
                }
                Some(next.normalized())
            }
        };

        self.restate_or_run(
            chat,
            PendingAction::SeatPolicy {
                committee,
                policy: next_policy,
            },
            true,
        )
        .await?;
        Ok(Flow::Done)
    }

    pub(super) async fn execute_seat_policy(
        &self,
        committee: &CommitteeId,
        policy: Option<&CommitteeSeatPolicy>,
        requester: &Address,
        trigger: &str,
    ) -> Result<String, ActionError> {
        let l = self.locale(committee);
        let Some(person) = self.human_person(requester) else {
            return Err(ActionError::Refused);
        };
        let may_govern = self
            .hub
            .may_govern_committee(&person, committee)
            .await
            .map_err(|e| ActionError::Retry(Stall::Hub(e)))?;
        if !may_govern {
            return Err(ActionError::Refused);
        }
        let id = derived_event_id(&["speaker-seat-policy", committee.as_str(), trigger]);
        let change = CommitteeSeatPolicyChange {
            policy: policy.cloned(),
            by: person,
        };
        let info = self
            .hub
            .set_committee_seat_policy(committee, change, id)
            .await
            .map_err(|e| match e {
                HubError::Rejected(msg) => ActionError::NotRun(msg),
                other => ActionError::Retry(Stall::Hub(other)),
            })?;
        Ok(render_policy_info(l, &info))
    }

    pub(super) async fn request_bot_seat(
        &mut self,
        chat: &Event,
        args: &str,
    ) -> Result<Flow, Stall> {
        // After a bind in an agent plan, the plan acts on the new committee;
        // the chat still reads in its own group's language.
        let committee = self.acting_committee(chat);
        let l = self.locale(&chat.committee);
        let mentions = mentioned_guests(
            chat.meta.get(meta::MENTIONS),
            self.surface.platform(),
            &self.config.bot_name,
        );
        let cmd = match parse_bot_seat_args(args, l, &mentions) {
            Ok(cmd) => cmd,
            Err(msg) => return self.say(chat, &msg).await,
        };
        if matches!(cmd, BotSeatCommand::List) {
            let fold = self.hub.external_bot_seats(&committee).await?;
            let now = chrono::Utc::now();
            let lines: Vec<String> = fold
                .active(now)
                .map(|seat| format_bot_seat(l, seat))
                .collect();
            let text = if lines.is_empty() {
                l.pick(
                    format!("委员会 `{committee}` 没有外部机器人席位。"),
                    format!("`{committee}` has no external bot seats."),
                )
            } else {
                l.pick(
                    format!(
                        "委员会 `{committee}` 的外部机器人席位：\n{}",
                        lines.join("\n")
                    ),
                    format!("External bot seats on `{committee}`:\n{}", lines.join("\n")),
                )
            };
            return self.say(chat, &text).await;
        }
        if chat.is_simulated() {
            return self.say(chat, simulated_seat_governance(l)).await;
        }
        let Some(person) = self.human_person(&chat.from) else {
            return self
                .say(
                    chat,
                    l.pick(
                        "只有已认证的人类管理员可以登记或移除外部机器人席位。",
                        "Only an authenticated human owner may register or remove external bot seats.",
                    ),
                )
                .await;
        };
        if !self.hub.may_govern_committee(&person, &committee).await? {
            let msg = l.pick(
                format!(
                    "无权修改委员会 `{committee}` 的外部机器人席位：只有当前 Senate 负责人或本委员会管理员可以操作。"
                ),
                format!(
                    "You are not authorized to change `{committee}`'s external bot seats: only a Senate owner or committee owner may do so."
                ),
            );
            return self.say(chat, &msg).await;
        }
        let platform = self.surface.platform().to_owned();
        let change = match cmd {
            BotSeatCommand::List => return Ok(Flow::Done),
            BotSeatCommand::Add {
                alias,
                bot_id,
                display_name,
                duty,
                timeout,
                group,
            } => {
                let seat = ExternalBotSeat {
                    platform,
                    bot_id,
                    alias,
                    display_name,
                    duty,
                    group_id: group,
                    registered_by: person,
                    generation: 0,
                    expires_at: None,
                    actions: Vec::new(),
                    reply_timeout_secs: timeout,
                };
                match seat.normalized() {
                    Ok(seat) => ExternalBotSeatChange::Register(seat),
                    Err(error) => {
                        let msg = format!("{error}. {}", bot_seat_usage(l));
                        return self.say(chat, &msg).await;
                    }
                }
            }
            BotSeatCommand::Remove { target, bot_id } => {
                let fold = self.hub.external_bot_seats(&committee).await?;
                let found = fold
                    .seats()
                    .find(|seat| {
                        seat.platform == platform
                            && (seat.alias.as_str() == target
                                || seat.bot_id == target
                                || seat.display_name.as_deref() == Some(target.as_str())
                                || bot_id.as_deref() == Some(seat.bot_id.as_str()))
                    })
                    .cloned();
                let Some(seat) = found else {
                    let msg = l.pick(
                        format!("委员会 `{committee}` 没有外部机器人席位 `{target}`。"),
                        format!("`{committee}` has no external bot seat `{target}`."),
                    );
                    return self.say(chat, &msg).await;
                };
                ExternalBotSeatChange::Unseat {
                    platform: seat.platform,
                    bot_id: seat.bot_id,
                    by: person,
                }
            }
        };
        self.restate_or_run(chat, PendingAction::BotSeat { committee, change }, true)
            .await?;
        Ok(Flow::Done)
    }

    pub(super) async fn execute_bot_seat(
        &self,
        committee: &CommitteeId,
        change: &ExternalBotSeatChange,
        requester: &Address,
        trigger: &str,
    ) -> Result<String, ActionError> {
        let l = self.locale(committee);
        let Some(person) = self.human_person(requester) else {
            return Err(ActionError::Refused);
        };
        if !self
            .hub
            .may_govern_committee(&person, committee)
            .await
            .map_err(|e| ActionError::Retry(Stall::Hub(e)))?
        {
            return Err(ActionError::Refused);
        }
        // Whoever confirms answers for it.
        let change = match change.clone() {
            ExternalBotSeatChange::Register(mut seat) => {
                seat.registered_by = person;
                ExternalBotSeatChange::Register(seat)
            }
            ExternalBotSeatChange::Unseat {
                platform, bot_id, ..
            } => ExternalBotSeatChange::Unseat {
                platform,
                bot_id,
                by: person,
            },
        };
        let id = derived_event_id(&["speaker-bot-seat", committee.as_str(), trigger]);
        let info = self
            .hub
            .set_external_bot_seat(committee, change, id)
            .await
            .map_err(|e| match e {
                HubError::Rejected(msg) => ActionError::NotRun(msg),
                other => ActionError::Retry(Stall::Hub(other)),
            })?;
        Ok(match info.change {
            ExternalBotSeatChange::Register(seat) => l.pick(
                format!(
                    "已登记外部机器人席位（seq {}）：\n{}",
                    info.seq,
                    format_bot_seat(l, &seat)
                ),
                format!(
                    "Registered the external bot seat (seq {}):\n{}",
                    info.seq,
                    format_bot_seat(l, &seat)
                ),
            ),
            ExternalBotSeatChange::Unseat {
                platform, bot_id, ..
            } => l.pick(
                format!(
                    "已移除外部机器人 guest::{platform}/{bot_id} 的席位（seq {}）。",
                    info.seq
                ),
                format!(
                    "Removed external bot guest::{platform}/{bot_id} (seq {}).",
                    info.seq
                ),
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn mentioned(pairs: &[(&str, &str)]) -> Vec<MentionedGuest> {
        pairs
            .iter()
            .map(|(id, name)| MentionedGuest {
                id: (*id).to_owned(),
                name: (*name).to_owned(),
            })
            .collect()
    }

    fn add(raw: &str, mentions: &[MentionedGuest]) -> (String, String, Option<String>, String) {
        match parse_bot_seat_args(raw, Locale::Zh, mentions).unwrap() {
            BotSeatCommand::Add {
                alias,
                bot_id,
                display_name,
                duty,
                ..
            } => (alias.to_string(), bot_id, display_name, duty),
            other => panic!("{other:?}"),
        }
    }

    fn owned(
        alias: &str,
        bot_id: &str,
        name: Option<&str>,
        duty: &str,
    ) -> (String, String, Option<String>, String) {
        (
            alias.to_owned(),
            bot_id.to_owned(),
            name.map(str::to_owned),
            duty.to_owned(),
        )
    }

    #[test]
    fn a_bot_is_added_by_id_by_alias_and_mention_or_by_mention_alone() {
        let ibot = mentioned(&[("ou_bot", "iBot")]);
        // As before: alias, id, duty; no mention, no name.
        assert_eq!(
            add("add ibot ou_bot 负责库存 timeout=30", &[]),
            owned("ibot", "ou_bot", None, "负责库存")
        );
        // An id that is a mentioned bot's keeps its name.
        assert_eq!(
            add("add ibot ou_bot 负责库存", &ibot),
            owned("ibot", "ou_bot", Some("iBot"), "负责库存")
        );
        // `<alias> @Bot <duty>`.
        assert_eq!(
            add("add ibot @iBot 负责库存", &ibot),
            owned("ibot", "ou_bot", Some("iBot"), "负责库存")
        );
        // `@Bot <duty>`: the alias is made from its name.
        assert_eq!(
            add("add @iBot 负责库存 查询", &ibot),
            owned("ibot", "ou_bot", Some("iBot"), "负责库存 查询")
        );
        // Without the mention recorded, `@iBot` is no bot: as before.
        assert!(parse_bot_seat_args("add @iBot 负责库存", Locale::Zh, &[]).is_err());
    }

    #[test]
    fn a_multi_word_bot_name_is_one_mention_quoted_or_not() {
        let ad = mentioned(&[("ou_ad", "Ad Data Bot")]);
        assert_eq!(
            add("add @Ad Data Bot 负责买量 group=g1", &ad),
            owned("ad-data-bot", "ou_ad", Some("Ad Data Bot"), "负责买量")
        );
        assert_eq!(
            add("add \"@Ad Data Bot\" 负责买量", &ad),
            owned("ad-data-bot", "ou_ad", Some("Ad Data Bot"), "负责买量")
        );
        assert_eq!(
            add("add ads @Ad Data Bot 负责买量", &ad),
            owned("ads", "ou_ad", Some("Ad Data Bot"), "负责买量")
        );
        // The longest name wins where one is the start of another.
        let both = mentioned(&[("ou_ad", "Ad"), ("ou_ads", "Ad Bot")]);
        assert_eq!(
            add("add @Ad Bot 负责买量", &both),
            owned("ad-bot", "ou_ads", Some("Ad Bot"), "负责买量")
        );
        assert_eq!(
            add("add @Ad 负责买量", &both),
            owned("ad", "ou_ad", Some("Ad"), "负责买量")
        );
    }

    #[test]
    fn a_mention_then_another_bot_is_an_alias_then_its_bot() {
        let two = mentioned(&[("ou_a", "Alpha"), ("ou_b", "Beta")]);
        // The second word names a bot: the first is the alias.
        assert_eq!(
            add("add @alpha @Beta 负责库存", &two),
            owned("alpha", "ou_b", Some("Beta"), "负责库存")
        );
        assert_eq!(
            add("add @Alpha ou_b 负责库存", &two),
            owned("alpha", "ou_b", Some("Beta"), "负责库存")
        );
    }

    #[test]
    fn an_alias_made_from_a_name_is_valid_or_falls_back_to_the_id() {
        assert_eq!(alias_for("iBot", "ou_x").unwrap().as_str(), "ibot");
        assert_eq!(
            alias_for("@Ad  Data_Bot!", "ou_x").unwrap().as_str(),
            "ad-data-bot"
        );
        assert_eq!(
            alias_for("库存机器人", "ou_x").unwrap().as_str(),
            "库存机器人"
        );
        let fallback = |name: &str| alias_for(name, "ou_x").unwrap().to_string();
        let expected = format!("bot-{}", &hex::encode(Sha256::digest(b"ou_x"))[..8]);
        for name in ["!!!", "Speaker", "all", "--"] {
            assert_eq!(fallback(name), expected, "{name}");
        }
    }

    #[test]
    fn a_bot_is_removed_by_alias_id_or_mention_and_listed_by_ls() {
        let ibot = mentioned(&[("ou_bot", "iBot")]);
        let remove = |raw: &str, mentions: &[MentionedGuest]| {
            parse_bot_seat_args(raw, Locale::En, mentions).unwrap()
        };
        assert_eq!(
            remove("rm ibot", &ibot),
            BotSeatCommand::Remove {
                target: "ibot".into(),
                bot_id: None
            }
        );
        assert_eq!(
            remove("rm @iBot", &ibot),
            BotSeatCommand::Remove {
                target: "iBot".into(),
                bot_id: Some("ou_bot".into())
            }
        );
        assert_eq!(
            remove("rm ou_bot", &[]),
            BotSeatCommand::Remove {
                target: "ou_bot".into(),
                bot_id: None
            }
        );
        for list in ["", "ls", "LS", "list", "查看"] {
            assert_eq!(remove(list, &[]), BotSeatCommand::List, "{list}");
        }
    }

    #[test]
    fn a_seat_shows_its_name_when_it_is_not_its_alias() {
        let mut seat = ExternalBotSeat {
            platform: "feishu".into(),
            bot_id: "ou_bot".into(),
            alias: Name::new("ibot").unwrap(),
            display_name: None,
            duty: "库存".into(),
            group_id: None,
            registered_by: Name::new("pm").unwrap(),
            generation: 1,
            expires_at: None,
            actions: Vec::new(),
            reply_timeout_secs: None,
        };
        let plain_zh = format_bot_seat(Locale::Zh, &seat);
        assert!(
            plain_zh.starts_with("- `ibot`（guest::feishu/ou_bot，"),
            "{plain_zh}"
        );
        seat.display_name = Some("ibot".into());
        assert_eq!(format_bot_seat(Locale::Zh, &seat), plain_zh);
        seat.display_name = Some("iBot".into());
        let zh = format_bot_seat(Locale::Zh, &seat);
        assert!(
            zh.starts_with("- `ibot`（iBot，guest::feishu/ou_bot，"),
            "{zh}"
        );
        let en = format_bot_seat(Locale::En, &seat);
        assert!(
            en.starts_with("- `ibot` (iBot, guest::feishu/ou_bot, "),
            "{en}"
        );
    }

    #[test]
    fn only_guests_of_this_platform_other_than_the_speaker_are_mentioned_bots() {
        let mentions = serde_json::json!([
            {"address": "guest::feishu/ou_speaker", "name": "Speaker"},
            {"address": "guest::feishu/ou_bot", "name": "@iBot", "is_bot": true},
            {"address": "guest::slack/U1", "name": "Other"},
            {"address": "senator::alice", "name": "alice"},
            {"address": "guest::feishu/ou_bot", "name": "iBot again"},
            {"address": "guest::feishu/ou_x"},
        ]);
        assert_eq!(
            mentioned_guests(Some(&mentions), "feishu", "Speaker"),
            mentioned(&[("ou_bot", "iBot")])
        );
    }
}
