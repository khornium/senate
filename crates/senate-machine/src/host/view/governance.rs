//! Proposals, agendas and standing orders as text: what `senate proposal`,
//! `senate agenda`, `senate order` and `senate brief` print, and what the
//! Proposal reader and the Brief of `senate watch` show.
//!
//! Everything here is Markdown in the person's locale, from the daemon's
//! replies alone: no I/O, so the command line and the viewer say the same
//! thing about the same proposal. A standing order's `prompt` is always
//! shown whole and verbatim (fenced), apart from the proposal's prose, so
//! the person approves exactly what each run will be asked to do.

use std::fmt::Write as _;

use chrono::{DateTime, Utc};
use senate_core::api::{OrderView, PendingMatterView, ProposalDetail};
use senate_core::{
    AgendaRecord, AgendaSpec, AgendaState, EventId, IntakeDispatch, Locale, OrderRunOutcome,
    OrderScope, OrderState, ProposalEffect, ProposalState, ProposalSummary, ProposalVote,
    StandingOrderSpec,
};

/// Most characters of one office agenda's excerpt above a Brief.
const OFFICE_EXCERPT: usize = 280;

/// The last eight characters of a revision id: enough to tell revisions
/// of one proposal apart at a glance.
pub fn short_revision(id: &EventId) -> String {
    let text = id.to_string();
    let cut = text.len().saturating_sub(8);
    text[cut..].to_owned()
}

/// `decision`, `agenda`, `standing_order` or `action` in words.
pub fn effect_label(kind: &str, l: Locale) -> &'static str {
    match kind {
        "agenda" => l.pick("议程", "agenda"),
        "standing_order" => l.pick("常设令", "standing order"),
        "action" => l.pick("动作", "action"),
        _ => l.pick("决定", "decision"),
    }
}

pub fn state_label(state: ProposalState, l: Locale) -> &'static str {
    match state {
        ProposalState::Open => l.pick("待表决", "open"),
        ProposalState::Approved => l.pick("已批准", "approved"),
        ProposalState::Rejected => l.pick("已否决", "rejected"),
    }
}

pub fn order_state_label(state: OrderState, l: Locale) -> &'static str {
    match state {
        OrderState::Active => l.pick("生效", "active"),
        OrderState::Paused => l.pick("已暂停", "paused"),
        OrderState::Revoked => l.pick("已撤销", "revoked"),
    }
}

pub fn outcome_label(outcome: OrderRunOutcome, l: Locale) -> &'static str {
    match outcome {
        OrderRunOutcome::Clear => l.pick("无异常", "clear"),
        OrderRunOutcome::Finding => l.pick("有发现", "finding"),
        OrderRunOutcome::Failed => l.pick("失败", "failed"),
    }
}

/// Where an order's runs are carried out.
pub fn scope_text(scope: &OrderScope, l: Locale) -> String {
    match scope {
        OrderScope::Advisory => l
            .pick("咨询（交给委员会主席）", "advisory (to the chair)")
            .into(),
        OrderScope::Worktree { machine, repo } => l.pick(
            format!("工作树 {repo} @ {machine}"),
            format!("worktree {repo} @ {machine}"),
        ),
    }
}

/// `cron 0 9 * * 1-5 (Asia/Shanghai), silent when green`.
pub fn schedule_text(spec: &StandingOrderSpec, l: Locale) -> Option<String> {
    let schedule = spec.schedule.as_ref()?;
    let mut out = format!("cron `{}`", schedule.cron);
    let _ = write!(out, " ({})", schedule.tz.as_deref().unwrap_or("UTC"));
    if schedule.silent_when_green {
        out.push_str(l.pick("，无异常时不留言", ", silent when green"));
    }
    Some(out)
}

/// `immediate, batch 10, at most 100 pending`.
pub fn intake_text(spec: &StandingOrderSpec, l: Locale) -> Option<String> {
    let intake = spec.intake?;
    let dispatch = match intake.dispatch {
        IntakeDispatch::Immediate => l.pick("到达即运行", "immediate"),
        IntakeDispatch::OnSchedule => l.pick("按计划批量运行", "on schedule"),
    };
    Some(l.pick(
        format!(
            "{dispatch}，每次最多 {} 项，最多积压 {} 项",
            intake.batch_limit, intake.max_pending
        ),
        format!(
            "{dispatch}, batch {}, at most {} pending",
            intake.batch_limit, intake.max_pending
        ),
    ))
}

/// A fence longer than any run of backticks in `text`, so the text shows
/// verbatim whatever it holds.
fn fence(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for ch in text.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat(longest.max(2) + 1)
}

/// `text` whole, in a fenced block.
fn verbatim(out: &mut String, text: &str) {
    let fence = fence(text);
    let _ = write!(
        out,
        "{fence}text\n{}\n{fence}\n",
        text.trim_end_matches('\n')
    );
}

/// A standing order's terms: name, scope, when it runs, and its prompt
/// whole.
pub fn order_spec_markdown(spec: &StandingOrderSpec, l: Locale) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "- {}: `{}`", l.pick("名称", "Name"), spec.name);
    let _ = writeln!(out, "- {}: {}", l.pick("标题", "Title"), spec.title.trim());
    let _ = writeln!(
        out,
        "- {}: {}",
        l.pick("执行范围", "Scope"),
        scope_text(&spec.scope, l)
    );
    let _ = writeln!(
        out,
        "- {}: {}",
        l.pick("计划", "Schedule"),
        schedule_text(spec, l).unwrap_or_else(|| l.pick("无", "none").into())
    );
    let _ = writeln!(
        out,
        "- {}: {}",
        l.pick("外部事项", "Intake"),
        intake_text(spec, l).unwrap_or_else(|| l.pick("无", "none").into())
    );
    if spec.state != OrderState::Active {
        let _ = writeln!(
            out,
            "- {}: {}",
            l.pick("状态", "State"),
            order_state_label(spec.state, l)
        );
    }
    let _ = write!(
        out,
        "\n{}\n\n",
        l.pick(
            "**每次运行的指令（完整原文）：**",
            "**What each run is asked to do (whole prompt):**"
        )
    );
    verbatim(&mut out, &spec.prompt);
    out
}

fn agenda_spec_markdown(spec: &AgendaSpec, l: Locale) -> String {
    let mut out = String::new();
    let state = match spec.state {
        AgendaState::Active => l.pick("生效", "active"),
        AgendaState::Closed => l.pick("关闭", "closed"),
    };
    let _ = writeln!(out, "- {}: `{}`", l.pick("名称", "Name"), spec.name);
    let _ = writeln!(out, "- {}: {}", l.pick("标题", "Title"), spec.title.trim());
    let _ = writeln!(out, "- {}: {state}", l.pick("状态", "State"));
    if !spec.body.trim().is_empty() {
        out.push('\n');
        out.push_str(spec.body.trim());
        out.push('\n');
    }
    out
}

fn vote_line(vote: &ProposalVote, l: Locale) -> String {
    match vote {
        ProposalVote::Approved { by, revision } => l.pick(
            format!("{by} 批准了修订 {}", short_revision(revision)),
            format!("approved by {by} (revision {})", short_revision(revision)),
        ),
        ProposalVote::Rejected {
            by,
            revision,
            reason,
        } => {
            let reason = reason
                .as_deref()
                .filter(|r| !r.trim().is_empty())
                .map(|r| format!(": {}", r.trim()))
                .unwrap_or_default();
            l.pick(
                format!("{by} 否决了修订 {}{reason}", short_revision(revision)),
                format!(
                    "rejected by {by} (revision {}){reason}",
                    short_revision(revision)
                ),
            )
        }
    }
}

/// One proposal whole, as the person reads it before voting: header
/// (`#seq`, revision, author, effect, state), the resolution, the effect's
/// terms (a standing order's prompt whole), then the Markdown body.
/// `full_ids` writes the whole revision id (the command line's `--revision`
/// takes it).
pub fn proposal_markdown(d: &ProposalDetail, l: Locale, full_ids: bool) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# #{} {}", d.root_seq, d.title.trim());
    out.push('\n');
    let revision = if full_ids {
        d.revision.to_string()
    } else {
        short_revision(&d.revision)
    };
    let _ = writeln!(
        out,
        "- {}: {} · {}",
        l.pick("效力", "Effect"),
        effect_label(d.effect.kind(), l),
        state_label(d.state, l)
    );
    let _ = writeln!(
        out,
        "- {}: #{} · `{revision}`",
        l.pick("修订", "Revision"),
        d.revision_count
    );
    let _ = writeln!(
        out,
        "- {}: {}",
        l.pick("提出者", "Author"),
        d.author.in_text()
    );
    let _ = writeln!(
        out,
        "- {}: {} · {}: {}",
        l.pick("提出于", "Opened"),
        d.opened_at.format("%Y-%m-%d %H:%M UTC"),
        l.pick("更新于", "updated"),
        d.updated_at.format("%Y-%m-%d %H:%M UTC")
    );
    if let Some(seq) = d.supersedes {
        let _ = writeln!(out, "- {}: seq {seq}", l.pick("取代", "Supersedes"));
    }
    if let Some(order) = &d.origin_order {
        let rev = d
            .origin_order_rev
            .map(|r| format!(" r{r}"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "- {}: `{order}`{rev}",
            l.pick("来自常设令", "From standing order")
        );
    }
    if !d.matters.is_empty() {
        let _ = writeln!(
            out,
            "- {}: {}",
            l.pick("相关事项", "Matters"),
            d.matters.join(", ")
        );
    }
    if let Some(vote) = &d.vote {
        let _ = writeln!(out, "- {}: {}", l.pick("结果", "Vote"), vote_line(vote, l));
    }
    if d.legacy {
        let _ = writeln!(
            out,
            "- {}",
            l.pick(
                "旧式议案：没有修订快照，不能在此表决",
                "Legacy proposal: no revision snapshot, not voted here"
            )
        );
    }
    let _ = write!(out, "\n## {}\n\n", l.pick("决议", "Resolution"));
    for line in d.resolution.trim().lines() {
        let _ = writeln!(out, "> {line}");
    }
    match &d.effect {
        ProposalEffect::Decision => {}
        ProposalEffect::Agenda { spec } => {
            let _ = write!(out, "\n## {}\n\n", l.pick("议程", "Agenda"));
            out.push_str(&agenda_spec_markdown(spec, l));
        }
        ProposalEffect::StandingOrder { spec } => {
            let _ = write!(out, "\n## {}\n\n", l.pick("常设令", "Standing order"));
            out.push_str(&order_spec_markdown(spec, l));
        }
        ProposalEffect::Action { spec } => {
            let _ = write!(out, "\n## {}\n\n", l.pick("动作", "Action"));
            verbatim(&mut out, &spec.render_canonical());
        }
    }
    let _ = write!(out, "\n## {}\n\n", l.pick("说明", "Body"));
    if d.body.trim().is_empty() {
        let _ = writeln!(out, "_{}_", l.pick("（无）", "(none)"));
    } else {
        out.push_str(d.body.trim_end());
        out.push('\n');
    }
    out
}

/// One proposal in a list: `#12 · standing order · open · r2 · title`.
pub fn proposal_row(p: &ProposalSummary, l: Locale) -> String {
    let mut out = format!(
        "#{} · {} · {} · r{} · {}",
        p.root_seq,
        effect_label(&p.effect, l),
        state_label(p.state, l),
        p.revision_count,
        p.title.trim()
    );
    let _ = write!(out, " ({})", p.author.in_text());
    if let Some(order) = &p.origin_order {
        let _ = write!(out, " ← {order}");
    }
    out
}

/// The first line of `text` with words in it, at most `max` characters.
fn excerpt(text: &str, max: usize) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let line: String = line.chars().filter(|c| !c.is_control()).collect();
    Some(line.chars().take(max).collect())
}

/// The `## Senate Agenda (office)` section above a committee's Brief: the
/// active office agendas (at most [`senate_core::MAX_BRIEF_AGENDAS`]),
/// most recently set first. `None` with none active.
pub fn office_agendas_markdown(agendas: &[AgendaRecord], l: Locale) -> Option<String> {
    let active: Vec<&AgendaRecord> = agendas
        .iter()
        .filter(|a| a.state == AgendaState::Active)
        .take(senate_core::MAX_BRIEF_AGENDAS)
        .collect();
    if active.is_empty() {
        return None;
    }
    let mut out = String::from(l.pick("## 全院议程 (office)\n\n", "## Senate Agenda (office)\n\n"));
    for agenda in active {
        let _ = write!(out, "- **{}** (`{}`)", agenda.title.trim(), agenda.name);
        if let Some(text) = excerpt(&agenda.body, OFFICE_EXCERPT) {
            let _ = write!(out, ": {text}");
        }
        out.push('\n');
    }
    Some(out)
}

/// Every agenda of a committee, state and body (first lines).
pub fn agendas_markdown(heading: &str, agendas: &[AgendaRecord], l: Locale) -> String {
    let mut out = format!("## {heading}\n\n");
    if agendas.is_empty() {
        let _ = writeln!(out, "{}", l.pick("（无）", "(none)"));
        return out;
    }
    for a in agendas {
        let state = match a.state {
            AgendaState::Active => l.pick("生效", "active"),
            AgendaState::Closed => l.pick("已关闭", "closed"),
        };
        let _ = write!(out, "- **{}** (`{}`, {state})", a.title.trim(), a.name);
        if let Some(seq) = a.proposal {
            let _ = write!(out, " · {} #{seq}", l.pick("议案", "proposal"));
        }
        let _ = write!(out, " · {}", a.updated_by);
        out.push('\n');
        for line in a
            .body
            .lines()
            .filter(|line| !line.trim().is_empty())
            .take(6)
        {
            let _ = writeln!(out, "  {line}");
        }
    }
    out
}

/// `3m`, `2h`, `5d`; in the future `in 3m`.
pub fn relative(ts: DateTime<Utc>, now: DateTime<Utc>, l: Locale) -> String {
    let secs = (now - ts).num_seconds();
    let span = |s: i64| match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    };
    if secs >= 0 {
        l.pick(format!("{} 前", span(secs)), format!("{} ago", span(secs)))
    } else {
        l.pick(format!("{} 后", span(-secs)), format!("in {}", span(-secs)))
    }
}

/// How an order is running, in one line: state, active run or last
/// outcome, next tick, pending matters.
pub fn order_runtime(view: &OrderView, l: Locale, now: DateTime<Utc>) -> String {
    let mut parts = vec![order_state_label(view.order.spec.state, l).to_owned()];
    if let Some(run) = &view.active_run {
        parts.push(l.pick(
            format!(
                "运行中（seq {}，{}）",
                run.run_seq,
                relative(run.started_at, now, l)
            ),
            format!(
                "running (seq {}, {})",
                run.run_seq,
                relative(run.started_at, now, l)
            ),
        ));
    } else if let Some(outcome) = view.last_outcome {
        let when = view
            .last_run_at
            .map(|at| format!(" {}", relative(at, now, l)))
            .unwrap_or_default();
        parts.push(l.pick(
            format!("上次{}{when}", outcome_label(outcome, l)),
            format!("last {}{when}", outcome_label(outcome, l)),
        ));
    } else {
        parts.push(l.pick("尚未运行", "never run").into());
    }
    if let Some(next) = view.next_tick {
        parts.push(l.pick(
            format!("下次 {}", relative(next, now, l)),
            format!("next {}", relative(next, now, l)),
        ));
    }
    if view.pending > 0 {
        parts.push(l.pick(
            format!("积压 {} 项", view.pending),
            format!("{} pending", view.pending),
        ));
    }
    parts.join(" · ")
}

/// The standing orders of a committee, one entry each: name, title,
/// scope, how it runs.
pub fn orders_markdown(
    committee: &str,
    orders: &[OrderView],
    l: Locale,
    now: DateTime<Utc>,
) -> String {
    let mut out = l.pick(
        format!("## {committee} 的常设令\n\n"),
        format!("## Standing orders of {committee}\n\n"),
    );
    if orders.is_empty() {
        let _ = writeln!(out, "{}", l.pick("（无）", "(none)"));
        return out;
    }
    for view in orders {
        let spec = &view.order.spec;
        let _ = writeln!(
            out,
            "- **{}** (`{}`, r{}) · {}",
            spec.title.trim(),
            spec.name,
            view.order.revision,
            scope_text(&spec.scope, l)
        );
        let mut how = Vec::new();
        how.extend(schedule_text(spec, l));
        how.extend(
            intake_text(spec, l).map(|i| l.pick(format!("外部事项：{i}"), format!("intake: {i}"))),
        );
        if !how.is_empty() {
            let _ = writeln!(out, "  {}", how.join(" · "));
        }
        let _ = writeln!(out, "  {}", order_runtime(view, l, now));
    }
    out
}

/// One order whole: terms, prompt, how it runs, recent rejections and
/// pending matters.
pub fn order_markdown(
    view: &OrderView,
    matters: Option<&[PendingMatterView]>,
    l: Locale,
    now: DateTime<Utc>,
) -> String {
    let record = &view.order;
    let mut out = format!(
        "# {} (`{}`)\n\n",
        record.spec.title.trim(),
        record.spec.name
    );
    let _ = writeln!(
        out,
        "- {}: r{} · {} #{} · {} {}",
        l.pick("修订", "Revision"),
        record.revision,
        l.pick("议案", "proposal"),
        record.proposal,
        l.pick("批准人", "approved by"),
        record.approved_by
    );
    if let Some(by) = &record.state_changed_by {
        let _ = writeln!(out, "- {}: {by}", l.pick("状态变更人", "State changed by"));
    }
    let _ = writeln!(
        out,
        "- {}: {}",
        l.pick("运行", "Runtime"),
        order_runtime(view, l, now)
    );
    if let Some(run) = &view.active_run {
        let _ = writeln!(
            out,
            "- {}: `{}`{}{}",
            l.pick("当前运行", "Active run"),
            run.run_id,
            run.claimed_by
                .as_ref()
                .map(|m| format!(" @ {m}"))
                .unwrap_or_default(),
            if run.matters.is_empty() {
                String::new()
            } else {
                format!(" · {}", run.matters.join(", "))
            }
        );
    }
    out.push('\n');
    out.push_str(&order_spec_markdown(&record.spec, l));
    if !view.rejections.is_empty() {
        let _ = write!(
            out,
            "\n## {}\n\n",
            l.pick("近期被否决的议案", "Recent rejections")
        );
        for r in &view.rejections {
            let reason = r
                .reason
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|s| format!(": {}", s.trim()))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "- #{} {} ({}, {}){reason}",
                r.proposal_seq,
                r.title.trim(),
                r.rejected_by,
                relative(r.at, now, l)
            );
        }
    }
    let _ = write!(out, "\n## {}\n\n", l.pick("待处理事项", "Pending matters"));
    match matters {
        Some([]) => {
            let _ = writeln!(out, "{}", l.pick("（无）", "(none)"));
        }
        Some(matters) => {
            for m in matters {
                out.push_str(&matter_line(m, l, now));
                out.push('\n');
            }
        }
        None if view.pending_matters.is_empty() => {
            let _ = writeln!(out, "{}", l.pick("（无）", "(none)"));
        }
        None => {
            for key in &view.pending_matters {
                let _ = writeln!(out, "- `{key}`");
            }
        }
    }
    out
}

/// One pending matter: key, generation, age, whether a run carries it,
/// and its body's first line.
pub fn matter_line(m: &PendingMatterView, l: Locale, now: DateTime<Utc>) -> String {
    let mut out = format!(
        "- `{}` · g{} · {}",
        m.matter,
        m.generation,
        relative(m.updated_at, now, l)
    );
    if m.in_run {
        out.push_str(l.pick(" · 运行中", " · in run"));
    }
    if let Some(text) = excerpt(&m.body, 120) {
        let _ = write!(out, ": {text}");
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use senate_core::{Name, OrderIntake, OrderSchedule, Seq};

    pub(crate) fn order_spec(prompt: &str) -> StandingOrderSpec {
        StandingOrderSpec {
            name: Name::new("nightly-audit").unwrap(),
            title: "Nightly audit".into(),
            prompt: prompt.into(),
            scope: OrderScope::Worktree {
                machine: Name::new("mini").unwrap(),
                repo: "oops-rs/senate".into(),
            },
            schedule: Some(OrderSchedule {
                cron: "0 3 * * *".into(),
                tz: Some("Asia/Shanghai".into()),
                silent_when_green: true,
            }),
            intake: Some(OrderIntake {
                dispatch: IntakeDispatch::OnSchedule,
                batch_limit: 5,
                max_pending: 50,
            }),
            state: OrderState::Active,
        }
    }

    pub(crate) fn detail(effect: ProposalEffect, body: &str) -> ProposalDetail {
        let now = Utc::now();
        ProposalDetail {
            root_seq: Seq(77),
            root_id: EventId::new(),
            author: "senator::claude-a".parse().unwrap(),
            legacy: false,
            title: "Run the audit nightly".into(),
            resolution: "Enact the nightly audit order.".into(),
            effect,
            body: body.into(),
            matters: vec![],
            origin_order: None,
            origin_order_rev: None,
            supersedes: None,
            revision: EventId::new(),
            revision_count: 2,
            state: ProposalState::Open,
            vote: None,
            resolved_seq: None,
            opened_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn a_standing_order_proposal_shows_its_prompt_whole_and_verbatim() {
        let prompt = "Audit every crate.\n```\nnot a fence end\n```\nThen report.";
        let d = detail(
            ProposalEffect::StandingOrder {
                spec: order_spec(prompt),
            },
            "## Why\nDrift.",
        );
        let en = proposal_markdown(&d, Locale::En, true);
        assert!(en.starts_with("# #77 Run the audit nightly"), "{en}");
        assert!(en.contains(&format!("#2 · `{}`", d.revision)), "{en}");
        assert!(en.contains("standing order · open"), "{en}");
        assert!(en.contains("> Enact the nightly audit order."), "{en}");
        assert!(en.contains("worktree oops-rs/senate @ mini"), "{en}");
        assert!(en.contains("cron `0 3 * * *` (Asia/Shanghai), silent when green"));
        assert!(
            en.contains("on schedule, batch 5, at most 50 pending"),
            "{en}"
        );
        // The prompt sits whole inside a fence its own backticks cannot end.
        assert!(en.contains(&format!("````text\n{prompt}\n````")), "{en}");
        assert!(en.contains("## Body\n\n## Why\nDrift."), "{en}");
        let short = proposal_markdown(&d, Locale::En, false);
        assert!(short.contains(&format!("`{}`", short_revision(&d.revision))));
        assert!(!short.contains(&d.revision.to_string()));
        let zh = proposal_markdown(&d, Locale::Zh, false);
        assert!(zh.contains("常设令 · 待表决"), "{zh}");
        assert!(zh.contains("每次运行的指令（完整原文）"), "{zh}");
    }

    fn action_spec() -> senate_core::ActionSpec {
        let mut params = std::collections::BTreeMap::new();
        // A bidi override and a zero-width space a reader must see.
        params.insert("target".to_owned(), "prod\u{202e}gnp.exe".to_owned());
        params.insert("tag".to_owned(), "v1\u{200b}.2 ```` x".to_owned());
        senate_core::ActionSpec {
            seat: "deployer".parse().unwrap(),
            action: Name::new("deploy").unwrap(),
            params,
            commit_sha: Some("0123456789abcdef0123456789abcdef01234567".into()),
            expires_at: None,
        }
    }

    #[test]
    fn an_action_proposal_shows_its_canonical_spec_whole_with_hidden_characters_escaped() {
        let spec = action_spec();
        let d = detail(
            ProposalEffect::Action { spec: spec.clone() },
            "## Why\nShip it.",
        );
        let canonical = spec.render_canonical();
        let en = proposal_markdown(&d, Locale::En, true);
        assert!(en.contains("action · open"), "{en}");
        assert!(en.contains("## Action\n\n"), "{en}");
        // Whole, in a fence its own backtick run cannot end.
        assert!(
            en.contains(&format!("`````text\n{canonical}\n`````")),
            "{en}"
        );
        assert!(en.contains("seat: senator::deployer"), "{en}");
        assert!(
            en.contains("commit_sha: 0123456789abcdef0123456789abcdef01234567"),
            "{en}"
        );
        // Hidden characters show as escapes; none reaches the reader raw.
        assert!(en.contains("target: prod\\u{202e}gnp.exe"), "{en}");
        assert!(en.contains("tag: v1\\u{200b}.2"), "{en}");
        assert!(!en.contains('\u{202e}') && !en.contains('\u{200b}'), "{en}");
        let zh = proposal_markdown(&d, Locale::Zh, false);
        assert!(zh.contains("动作 · 待表决"), "{zh}");
        assert!(zh.contains("## 动作"), "{zh}");
        assert!(zh.contains(&canonical), "{zh}");
    }

    #[test]
    fn an_action_proposal_row_names_its_effect() {
        let d = detail(
            ProposalEffect::Action {
                spec: action_spec(),
            },
            "",
        );
        let summary = ProposalSummary {
            root_seq: d.root_seq,
            title: "Deploy \u{202e}fix".into(),
            effect: d.effect.kind().to_owned(),
            author: d.author.clone(),
            state: d.state,
            legacy: false,
            revision: d.revision.clone(),
            revision_count: d.revision_count,
            origin_order: Some(Name::new("nightly-audit").unwrap()),
            vote: None,
            opened_at: d.opened_at,
            updated_at: d.updated_at,
        };
        let en = proposal_row(&summary, Locale::En);
        assert!(en.starts_with("#77 · action · open · r2 · Deploy"), "{en}");
        assert!(en.ends_with("← nightly-audit"), "{en}");
        let zh = proposal_row(&summary, Locale::Zh);
        assert!(zh.starts_with("#77 · 动作 · 待表决 · r2"), "{zh}");
    }

    #[test]
    fn office_agendas_show_only_active_ones() {
        let agenda = |name: &str, state| {
            AgendaRecord::new(
                AgendaSpec {
                    name: Name::new(name).unwrap(),
                    title: format!("T {name}"),
                    state,
                    body: "\n\nFirst line\nsecond".into(),
                },
                Name::new("wendell").unwrap(),
                None,
            )
        };
        let all = [
            agenda("q1", AgendaState::Active),
            agenda("old", AgendaState::Closed),
        ];
        let en = office_agendas_markdown(&all, Locale::En).unwrap();
        assert!(en.starts_with("## Senate Agenda (office)"), "{en}");
        assert!(en.contains("- **T q1** (`q1`): First line"), "{en}");
        assert!(!en.contains("old"), "{en}");
        let zh = office_agendas_markdown(&all, Locale::Zh).unwrap();
        assert!(zh.starts_with("## 全院议程 (office)"), "{zh}");
        assert_eq!(office_agendas_markdown(&all[1..], Locale::En), None);
    }
}
