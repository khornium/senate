//! The read-only lookups an agent-mode run holds besides the log tools:
//! `committee_brief`, `committee_status`, `presence`, `tasks`, `checkpoint`,
//! `committee_seats` and `committee_governance`.
//!
//! Like `log_read` / `log_search` they are native tools over the [`Hub`],
//! bound to one committee by construction, and none has a side effect: each is
//! one or two hub reads rendered as text the model can cite. They are
//! registered on every workspace but offered only to `converse` runs (the
//! run's [`RunProfile`](basis::RunProfile) names them); the workspace's own
//! roster stays the two log tools, so `interpret`, `answer_on_behalf`,
//! `brief_top`, `triage` and `pick_agent` never see them.
//!
//! Presence, checkpoints and task threads are kept per agent, and a person
//! may have several agents, so these tools answer per agent, by its own
//! name (`claude`). Senators in their output are bracketed mentions:
//! `[senator::alice]` for a person, `[senator::claude]` for an agent.
//! Their text is read by the model only, and is English.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;

use basis::async_trait;
use basis::tools::{
    ParallelToolContext, RuntimeToolDescriptor, ToolDefinition, ToolExecutor, ToolResult,
};
use senate_core::{
    Address, AgentOf, CommitteeId, Hub, Locale, PresenceState, Principal, Roster, SenatorName,
    StatusState,
};
use serde_json::{Value, json};

use super::tools::{MAX_LIMIT, descriptor, limit, unavailable};
use super::{
    CHECKPOINT, COMMITTEE_BRIEF, COMMITTEE_GOVERNANCE, COMMITTEE_SEATS, COMMITTEE_STATUS, PRESENCE,
    TASKS,
};

/// Characters of the brief one `committee_brief` call returns.
const BRIEF_CHARS: usize = 6_000;
/// Characters of each checkpoint file `checkpoint` returns.
const CHECKPOINT_FILE_CHARS: usize = 1_500;

fn bound(committee: Option<&CommitteeId>) -> Result<&CommitteeId, String> {
    committee.ok_or_else(|| {
        "This group is not bound to a committee yet, so it has no status to look up.".to_owned()
    })
}

fn no_arguments() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "required": [],
        "additionalProperties": false
    })
}

fn cut(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

/// A senator as the model may write one: a person's handle or a name they
/// go by (`alice`, `Alice`, `@alice`), an agent's name (`claude`), or
/// either as an address or mention (`senator::claude`, `[senator::claude]`).
/// The roster says which it is ([`Roster::is_person`]).
fn senator_of(raw: &str, roster: &Roster) -> Option<SenatorName> {
    let raw = raw
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim();
    let bare = raw.strip_prefix("senator::").unwrap_or(raw);
    roster
        .resolve(bare)
        .map(Principal::path)
        .or_else(|| bare.trim_start_matches('@').parse().ok())
}

fn mention(path: &SenatorName) -> String {
    Address::senator(path).in_text()
}

fn mentions<'a>(paths: impl IntoIterator<Item = &'a SenatorName>) -> String {
    paths
        .into_iter()
        .map(mention)
        .collect::<Vec<_>>()
        .join(", ")
}

fn state_word(state: StatusState) -> &'static str {
    match state {
        StatusState::Processing => "processing",
        StatusState::Active => "active",
        StatusState::Suspended => "suspended",
        StatusState::Archived => "archived",
    }
}

fn parse_state(raw: &str) -> Option<StatusState> {
    match raw {
        "processing" => Some(StatusState::Processing),
        "active" => Some(StatusState::Active),
        "suspended" => Some(StatusState::Suspended),
        "archived" => Some(StatusState::Archived),
        _ => None,
    }
}

/// The fields every agent tool holds: the hub and the one committee it reads.
struct Scope {
    hub: Arc<dyn Hub>,
    committee: Option<CommitteeId>,
}

impl Scope {
    async fn roster(&self) -> Result<Roster, String> {
        self.hub.roster().await.map_err(unavailable)
    }
}

macro_rules! agent_tool {
    ($name:ident) => {
        pub(crate) struct $name(Scope);

        impl $name {
            pub(crate) fn new(hub: Arc<dyn Hub>, committee: Option<CommitteeId>) -> Self {
                Self(Scope { hub, committee })
            }
        }
    };
}

agent_tool!(CommitteeBrief);
agent_tool!(CommitteeStatus);
agent_tool!(Presence);
agent_tool!(Tasks);
agent_tool!(Checkpoint);
agent_tool!(CommitteeSeats);
agent_tool!(CommitteeGovernance);

/// A person as the tools write one: `[senator::alice]`.
fn person(handle: &senate_core::Name) -> String {
    Address::senior(handle).in_text()
}

/// A list of names, or `none`.
fn names_or_none<T: std::fmt::Display>(items: &[T]) -> String {
    if items.is_empty() {
        "none".to_owned()
    } else {
        items
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// One external bot seat, as both tools list it.
fn bot_seat_line(seat: &senate_core::ExternalBotSeat) -> String {
    let mut line = format!("- {}", seat.alias);
    if let Some(name) = seat
        .display_name
        .as_deref()
        .filter(|n| *n != seat.alias.as_str())
    {
        let _ = write!(line, " ({name})");
    }
    let _ = write!(
        line,
        " · guest::{}/{} · registered by {} · generation {} · timeout {}s",
        seat.platform,
        seat.bot_id,
        person(&seat.registered_by),
        seat.generation,
        seat.effective_timeout_secs()
    );
    if let Some(group) = &seat.group_id {
        let _ = write!(line, " · only in group {group}");
    }
    if seat.is_query_only() {
        line.push_str(" · query-only");
    } else {
        let _ = write!(line, " · actions {}", seat.actions.join(", "));
    }
    let _ = write!(line, " · duty {}", seat.duty);
    line
}

impl ToolDefinition for CommitteeSeats {
    fn descriptor(&self) -> RuntimeToolDescriptor {
        descriptor(
            COMMITTEE_SEATS,
            "Every seat on this committee, with the exact names to use: each agent's primary \
             name, its alias here, the label people are shown, its owner, its presence and its \
             duty; the seats child Senates hold here (relay to them as <child>::<senator>); and \
             the external bot seats. Look names up here before unseat, seat_policy or relay.",
            no_arguments(),
        )
    }
}

#[async_trait]
impl ToolExecutor for CommitteeSeats {
    async fn execute(&self, _ctx: ParallelToolContext, _input: Value) -> ToolResult {
        let committee = bound(self.0.committee.as_ref())?;
        let hub = &self.0.hub;
        let roster = self.0.roster().await?;
        let aliases = hub.aliases().await.map_err(unavailable)?;
        let children = hub.children().await.map_err(unavailable)?;
        let page = hub.presence(committee).await.map_err(unavailable)?;
        let mut agents: Vec<SenatorName> = Vec::new();
        let all = hub
            .committee_agents(committee)
            .await
            .map_err(unavailable)?
            .into_iter()
            .chain(page.agents.iter().map(|p| p.agent.clone()))
            .chain(
                aliases
                    .iter()
                    .filter(|q| q.committee == *committee)
                    .map(|q| q.primary),
            );
        for agent in all {
            if roster.built_in() == Some(&agent)
                || roster.is_person(&agent)
                || agents.contains(&agent)
            {
                continue;
            }
            agents.push(agent);
        }
        let names = crate::render::SeatNames {
            aliases: &aliases,
            presence: None,
            children: &children,
            roster: &roster,
        }
        .with_presence(committee, &page.agents);

        let mut out = format!("committee {committee}\nAgent seats:");
        if agents.is_empty() {
            out.push_str(" none");
        }
        for agent in &agents {
            let alias = aliases
                .alias_of(committee, agent)
                .map_or_else(|| "none".to_owned(), ToString::to_string);
            let owner = roster
                .owner_of(agent)
                .map_or_else(|| "none".to_owned(), person);
            let connected = if hub.is_agent_connected(committee, agent).await {
                "connected"
            } else {
                "not connected"
            };
            let _ = write!(
                out,
                "\n- {} · alias {alias} · shown {} · owner {owner} · {connected}",
                mention(agent),
                names.agent(committee, agent),
            );
            match page.agents.iter().find(|p| p.agent == *agent) {
                Some(p) => {
                    let _ = write!(
                        out,
                        " · {}",
                        senate_core::presence_label(p.state, p.paused, p.hosted, Locale::En)
                    );
                    if p.paused {
                        out.push_str(" · paused");
                    }
                    if let (PresenceState::Reassigned, Some(to)) = (p.state, &p.new_owner) {
                        let _ = write!(out, " · handed to {}", mention(to));
                    }
                }
                None => out.push_str(" · no presence yet"),
            }
            if let Some(duty) = page.duties.get(agent) {
                let _ = write!(out, " · duty {duty}");
            }
        }

        let now = chrono::Utc::now();
        let child_seats: Vec<_> = children
            .iter()
            .flat_map(|child| {
                child
                    .seats
                    .iter()
                    .filter(|seat| seat.committee == *committee)
                    .map(move |seat| (child, seat))
            })
            .collect();
        out.push_str("\nChild Senate seats:");
        if child_seats.is_empty() {
            out.push_str(" none");
        }
        for (child, seat) in child_seats {
            let shown = seat
                .alias
                .as_ref()
                .map_or_else(|| "none".to_owned(), ToString::to_string);
            let online = if child.is_online(now) {
                "child online"
            } else {
                "child offline"
            };
            let _ = write!(
                out,
                "\n- {}::{} · alias {shown} · {online} · {}",
                child.name,
                seat.senator,
                senate_core::presence_label(seat.presence, seat.paused, None, Locale::En)
            );
            if let Some(duty) = &seat.duty {
                let _ = write!(out, " · duty {duty}");
            }
        }

        let bots = hub
            .external_bot_seats(committee)
            .await
            .map_err(unavailable)?;
        let bots: Vec<_> = bots.active(now).collect();
        out.push_str("\nExternal bot seats:");
        if bots.is_empty() {
            out.push_str(" none");
        }
        for seat in bots {
            out.push('\n');
            out.push_str(&bot_seat_line(seat));
        }
        Ok(out)
    }
}

impl ToolDefinition for CommitteeGovernance {
    fn descriptor(&self) -> RuntimeToolDescriptor {
        descriptor(
            COMMITTEE_GOVERNANCE,
            "How this committee is governed now: its bound groups, the agent group's output \
             level, the seat policy in force (owners, who may take a seat, the seat limit per \
             person, the default alias, the duplicate-duty rule) and whether it overrides the \
             defaults, and its external bot seats.",
            no_arguments(),
        )
    }
}

#[async_trait]
impl ToolExecutor for CommitteeGovernance {
    async fn execute(&self, _ctx: ParallelToolContext, _input: Value) -> ToolResult {
        let committee = bound(self.0.committee.as_ref())?;
        let hub = &self.0.hub;
        let brief = hub.brief(committee).await.map_err(unavailable)?;
        let level = hub
            .tasks(committee)
            .await
            .map_err(unavailable)?
            .output_level();
        let info = hub
            .committee_seat_policy(committee)
            .await
            .map_err(unavailable)?;
        let mut out = format!("committee {committee}\nBound groups:");
        if brief.groups.is_empty() {
            out.push_str(" none");
        }
        for group in &brief.groups {
            let name = group.group_name.as_deref().unwrap_or(&group.group_id);
            let _ = write!(out, "\n- {name} ({}:{})", group.platform, group.group_id);
        }
        let level = match level {
            senate_core::OutputLevel::Answers => "answers",
            senate_core::OutputLevel::Status => "status",
            senate_core::OutputLevel::All => "all",
        };
        let _ = write!(out, "\nAgent group output level: {level}");

        let policy = &info.effective;
        let owners: Vec<String> = policy.owners.iter().flatten().map(person).collect();
        let principals = match &policy.allowed_principals {
            None => "anyone".to_owned(),
            Some(list) => names_or_none(list),
        };
        let senators = match &policy.allowed_senators {
            None => "not restricted by name".to_owned(),
            Some(list) => names_or_none(list),
        };
        let _ = write!(
            out,
            "\nSeat policy ({}):\n- committee owners: {}\n- people whose agents may take a \
             seat: {principals}\n- agents admitted by name: {senators}\n- seats per person: {}\n\
             - default alias: {}\n- duplicate duty: {}",
            if info.override_policy.is_some() {
                "this committee overrides the defaults"
            } else {
                "the defaults"
            },
            if owners.is_empty() {
                "none (Senate owners only)".to_owned()
            } else {
                owners.join(", ")
            },
            policy
                .max_seats_per_owner
                .map_or_else(|| "unlimited".to_owned(), |n| n.to_string()),
            policy.default_alias_template.as_deref().unwrap_or("unset"),
            policy
                .duplicate_duty
                .map_or_else(|| "off".to_owned(), |d| d.to_string()),
        );
        if let Some(by) = &info.updated_by {
            let _ = write!(out, "\n- last changed by {}", person(by));
        }

        let bots = hub
            .external_bot_seats(committee)
            .await
            .map_err(unavailable)?;
        let bots: Vec<_> = bots.active(chrono::Utc::now()).collect();
        let _ = write!(out, "\nExternal bot seats: {}", bots.len());
        for seat in bots {
            out.push('\n');
            out.push_str(&bot_seat_line(seat));
        }
        Ok(out)
    }
}

impl ToolDefinition for CommitteeBrief {
    fn descriptor(&self) -> RuntimeToolDescriptor {
        descriptor(
            COMMITTEE_BRIEF,
            "This committee's brief, built from its whole log: the top of mind, the decisions in \
             force (with seq), open questions, the bound groups, each agent's latest checkpoint \
             and presence (one person's agents each have their own), and who has been active.",
            no_arguments(),
        )
    }
}

#[async_trait]
impl ToolExecutor for CommitteeBrief {
    async fn execute(&self, _ctx: ParallelToolContext, _input: Value) -> ToolResult {
        let committee = bound(self.0.committee.as_ref())?;
        let brief = self.0.hub.brief(committee).await.map_err(unavailable)?;
        Ok(brief.to_markdown(Locale::En, BRIEF_CHARS))
    }
}

impl ToolDefinition for CommitteeStatus {
    fn descriptor(&self) -> RuntimeToolDescriptor {
        descriptor(
            COMMITTEE_STATUS,
            "Which groups this committee is bound to, and which agents are connected right now. \
             Pass `agents` to check some: a person's handle checks every agent seated under \
             them, an agent's name (claude) that one agent. null checks every agent known \
             to the committee (its presence, checkpoints and recent writers).",
            committee_status_schema(),
        )
    }
}

#[async_trait]
impl ToolExecutor for CommitteeStatus {
    async fn execute(&self, _ctx: ParallelToolContext, input: Value) -> ToolResult {
        let committee = bound(self.0.committee.as_ref())?;
        let brief = self.0.hub.brief(committee).await.map_err(unavailable)?;
        let asked: Vec<&str> = input
            .get("agents")
            .and_then(Value::as_array)
            .map(|list| list.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut agents: BTreeSet<SenatorName> = BTreeSet::new();
        let mut agentless: Vec<SenatorName> = Vec::new();
        let mut unknown: Vec<&str> = Vec::new();
        let roster = self.0.roster().await?;
        if asked.is_empty() {
            let people = roster.people();
            let present = brief.presence.iter().map(|p| p.agent.clone());
            let wrote = brief
                .participants
                .iter()
                .filter_map(|p| people.as_agent(&p.address).cloned());
            let checkpointed = brief.checkpoints.iter().map(|c| c.agent.clone());
            agents.extend(present.chain(wrote).chain(checkpointed));
        } else {
            for raw in asked {
                match senator_of(raw, &roster) {
                    Some(agent) if !roster.is_person(&agent) => {
                        agents.insert(agent);
                    }
                    Some(person) => {
                        let seated = roster.agents_of(person.name());
                        if seated.is_empty() {
                            agentless.push(person);
                        }
                        agents.extend(seated.into_iter().cloned());
                    }
                    None => unknown.push(raw),
                }
            }
        }

        let mut out = format!("committee {committee}\nBound groups:");
        if brief.groups.is_empty() {
            out.push_str(" none");
        }
        for group in &brief.groups {
            let name = group.group_name.as_deref().unwrap_or(&group.group_id);
            let _ = write!(out, "\n- {name} ({}:{})", group.platform, group.group_id);
        }
        let (mut online, mut offline) = (Vec::new(), Vec::new());
        for agent in &agents {
            if self.0.hub.is_agent_connected(committee, agent).await {
                online.push(agent);
            } else {
                offline.push(agent);
            }
        }
        let list = |paths: &[&SenatorName]| {
            if paths.is_empty() {
                "none".to_owned()
            } else {
                mentions(paths.iter().copied())
            }
        };
        let _ = write!(
            out,
            "\nOnline agents: {}\nOffline agents: {}",
            list(&online),
            list(&offline)
        );
        if !agentless.is_empty() {
            let _ = write!(out, "\nNo agent seated: {}", mentions(&agentless));
        }
        if !unknown.is_empty() {
            let _ = write!(out, "\nNot on the roster: {}", unknown.join(", "));
        }
        Ok(out)
    }
}

impl ToolDefinition for Presence {
    fn descriptor(&self) -> RuntimeToolDescriptor {
        descriptor(
            PRESENCE,
            "Each agent's presence on this committee, per agent (one person's agents each have \
             their own): online, disconnected, absent (lease expired), taken over by the \
             Speaker, or reassigned (and to whom), since when, and how far behind the log it is.",
            no_arguments(),
        )
    }
}

#[async_trait]
impl ToolExecutor for Presence {
    async fn execute(&self, _ctx: ParallelToolContext, _input: Value) -> ToolResult {
        let committee = bound(self.0.committee.as_ref())?;
        let page = self.0.hub.presence(committee).await.map_err(unavailable)?;
        if page.agents.is_empty() {
            return Ok("(no agent has any presence record yet)".to_owned());
        }
        let mut out = format!("committee {committee}, log at seq {}:", page.head);
        for p in &page.agents {
            let _ = write!(
                out,
                "\n- {} · {} · since {} (seq {})",
                mention(&p.agent),
                senate_core::presence_label(p.state, p.paused, p.hosted, Locale::En),
                p.since.format("%Y-%m-%d %H:%M UTC"),
                p.since_seq
            );
            if p.paused {
                out.push_str(
                    " · paused on purpose and expected back: what waits for it is delivered \
                     when it is resumed, so it may be answered as paused, to answer when resumed",
                );
            }
            if senate_core::manual_pull(p.state, p.hosted) {
                out.push_str(
                    " · runs outside Senate: nothing wakes it, it sees what waits for it only \
                     when it pulls (catch_up) in its own session",
                );
            }
            if let (PresenceState::Reassigned, Some(owner)) = (p.state, &p.new_owner) {
                let _ = write!(out, " · handed to {}", mention(owner));
            }
            if let Some(lag) = p.lag.filter(|l| *l > 0) {
                let _ = write!(out, " · {lag} events behind");
            }
        }
        Ok(out)
    }
}

impl ToolDefinition for Tasks {
    fn descriptor(&self) -> RuntimeToolDescriptor {
        descriptor(
            TASKS,
            "This committee's task threads (questions and requests to agents, and work runs), \
             longest in their state first: root seq, who asked whom, title, state, owner, and \
             whether it was answered, escalated or taken over. A task belongs to the agent it \
             was addressed to, not to that person's other agents.",
            tasks_schema(),
        )
    }
}

#[async_trait]
impl ToolExecutor for Tasks {
    async fn execute(&self, _ctx: ParallelToolContext, input: Value) -> ToolResult {
        let committee = bound(self.0.committee.as_ref())?;
        let state = match input.get("state").and_then(Value::as_str) {
            Some(raw) => Some(parse_state(raw).ok_or_else(|| format!("unknown state {raw:?}"))?),
            None => None,
        };
        let only = match input
            .get("agent")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        {
            Some(raw) => {
                let roster = self.0.roster().await?;
                Some(senator_of(raw, &roster).ok_or_else(|| {
                    format!(
                        "not a senator: {raw:?}; write a person's handle or an agent's name \
                         such as claude"
                    )
                })?)
            }
            None => None,
        };
        let board = self.0.hub.tasks(committee).await.map_err(unavailable)?;
        let mut threads = board.threads(state);
        if let Some(only) = &only {
            // An agent: its own threads. A person: those of any of their agents.
            let roster = self.0.roster().await?;
            let owner = roster.is_person(only).then(|| only.name());
            threads.retain(|t| {
                t.agents()
                    .any(|a| a == only || (owner.is_some() && roster.owner_of(a) == owner))
            });
        }
        if threads.is_empty() {
            return Ok("(no such tasks)".to_owned());
        }
        let mut out = String::new();
        for t in threads.into_iter().take(limit(&input)) {
            let to: Vec<String> = t.to.iter().map(Address::in_text).collect();
            let _ = write!(
                out,
                "seq {} · {} · {} → {} · {} (since seq {}) · {}",
                t.root,
                t.kind,
                t.on_behalf_of.as_ref().unwrap_or(&t.from).in_text(),
                to.join(", "),
                state_word(t.state),
                t.since,
                cut(&t.title, 80),
            );
            if let Some(owner) = &t.owner {
                let _ = write!(
                    out,
                    " · owner {} (session {})",
                    mention(&owner.agent),
                    owner.session
                );
            }
            out.push_str(if t.answered {
                " · answered"
            } else {
                " · not answered"
            });
            if let Some(to) = t.escalated_now() {
                let _ = write!(out, " · escalated to {}", Address::senior(to).in_text());
            }
            if let Some(by) = &t.takeover {
                let _ = write!(out, " · taken over by {}", Address::senior(by).in_text());
            }
            out.push('\n');
        }
        Ok(out.trim_end().to_owned())
    }
}

impl ToolDefinition for Checkpoint {
    fn descriptor(&self) -> RuntimeToolDescriptor {
        descriptor(
            CHECKPOINT,
            "One agent's latest checkpoint on this committee: its seq and time, branch and commit, \
             whether it was pushed, the summary, and its PROGRESS.md, DECISIONS.md and OPEN.md. \
             A checkpoint is one agent's own; name the agent (claude). A person's handle \
             is accepted only when that person has exactly one agent; otherwise the candidates \
             are listed and you call again with one of them.",
            checkpoint_schema(),
        )
    }
}

#[async_trait]
impl ToolExecutor for Checkpoint {
    async fn execute(&self, _ctx: ParallelToolContext, input: Value) -> ToolResult {
        let committee = bound(self.0.committee.as_ref())?;
        let raw = input
            .get("agent")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let roster = self.0.roster().await?;
        let senator = senator_of(raw, &roster).ok_or_else(|| {
            format!("not a senator: {raw:?}; write an agent's name such as claude")
        })?;
        let agent = if !roster.is_person(&senator) {
            senator
        } else {
            let person = mention(&senator);
            match crate::engine::agent_of(&roster, senator.name()) {
                AgentOf::One(agent) => agent,
                AgentOf::Several(candidates) => {
                    return Err(format!(
                        "{person} has several agents here: {}. A checkpoint is one agent's own: \
                         call checkpoint again with one of them.",
                        mentions(&candidates)
                    ));
                }
                AgentOf::None(_) => {
                    return Ok(format!(
                        "{person} has no agent seated here, so there is no checkpoint."
                    ));
                }
            }
        };
        let Some(record) = self
            .0
            .hub
            .latest_checkpoint(committee, &agent)
            .await
            .map_err(unavailable)?
        else {
            return Ok(format!(
                "{} has no checkpoint on {committee} yet.",
                mention(&agent)
            ));
        };
        let payload = &record.checkpoint;
        let mut out = format!(
            "Latest checkpoint of {}: seq {} · {} · {} · {}\n{}",
            mention(&agent),
            record.seq,
            record.ts.format("%Y-%m-%d %H:%M UTC"),
            payload.at(),
            if payload.pushed {
                "pushed"
            } else {
                "not pushed"
            },
            cut(&record.body, 300),
        );
        for (name, text) in [
            ("PROGRESS.md", &payload.files.progress),
            ("DECISIONS.md", &payload.files.decisions),
            ("OPEN.md", &payload.files.open),
        ] {
            let text = text
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map_or_else(
                    || "(no such file)".to_owned(),
                    |t| cut(t, CHECKPOINT_FILE_CHARS),
                );
            let _ = write!(out, "\n\n### {name}\n{text}");
        }
        Ok(out)
    }
}

fn committee_status_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "agents": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "Whom to check: a person's handle checks every agent seated under them (e.g. \"alice\"), an agent's name checks that one agent (e.g. \"codex\"). null for every agent known to the committee."
            }
        },
        "required": ["agents"],
        "additionalProperties": false
    })
}

fn tasks_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "state": {
                "type": ["string", "null"],
                "enum": ["processing", "active", "suspended", "archived", null],
                "description": "Only threads in this state; null for all. processing: new or in progress, not answered yet; active: answered, still open; suspended: parked on a person; archived: closed."
            },
            "agent": {
                "type": ["string", "null"],
                "description": "Only threads addressed to this agent (an agent's name, e.g. \"claude\"), or to any agent of this person (a handle, e.g. \"alice\"); null for every thread."
            },
            "limit": {
                "type": ["integer", "null"],
                "minimum": 1,
                "maximum": MAX_LIMIT,
                "description": "How many threads, at most (null for 20)."
            }
        },
        "required": ["state", "agent", "limit"],
        "additionalProperties": false
    })
}

fn checkpoint_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "agent": {
                "type": "string",
                "minLength": 1,
                "description": "The agent whose checkpoint to read, by its name, e.g. \"claude\". A person's handle (e.g. \"alice\") only when that person has exactly one agent."
            }
        },
        "required": ["agent"],
        "additionalProperties": false
    })
}

#[cfg(test)]
pub(super) fn schemas() -> Vec<Value> {
    vec![
        no_arguments(),
        committee_status_schema(),
        tasks_schema(),
        checkpoint_schema(),
    ]
}
