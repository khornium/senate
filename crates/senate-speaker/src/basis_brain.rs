//! The [`Brain`] on basis.
//!
//! One `basis::Workspace` per committee, at `<data_dir>/speaker/<committee>/`
//! (plus `_unbound/` for groups bound to none; `_` cannot start a committee
//! id, so the names never collide). Each is opened with:
//!
//! - `without_discovery()`: nothing in the directory or the home config
//!   reaches the prompt or the roster; the Speaker's posture is all stated
//!   here.
//! - `SystemPrompt::Replace(<persona>)`: concise, never invents decisions,
//!   says when unsure, cites seq numbers, tells people how to address it
//!   (`@<bot_name>`), and writes what people read in the committee's
//!   language. Prompts are English; every run replaces the persona through
//!   its [`RunProfile`] with one for the input's [`Locale`], so the language
//!   follows the call, not the workspace.
//! - `ShellAccess::Denied`, no file tools on its runtime
//!   (`FileToolProfile::None`), no delegation, and
//!   `ToolRoster::only(["log_read", "log_search"])`: the model can read the
//!   committee's log and nothing else.
//! - Two native tools over the [`Hub`], bound to that one committee.
//!
//! - Seven more read-only native tools for agent mode (`committee_brief`,
//!   `committee_status`, `presence`, `tasks`, `checkpoint`,
//!   `committee_seats`, `committee_governance`), registered on
//!   every workspace but outside its roster: only a `converse` run is
//!   offered them, through its [`RunProfile`] (roster and persona), so the
//!   other runs never see them. They answer per agent: a person may
//!   have several agents, each with its own presence, checkpoints and tasks.
//!
//! `converse` (agent mode) is a typed turn like `interpret`
//! (`speaker_turn`: `reply`, `actions[]`, `awaiting_reply`, each action read
//! by the interpret rules) with all seven read-only tools and a larger tool
//! budget. It plans; it never acts: every action goes back to the engine.
//!
//! **External tools.** An embedder may attach an
//! [`ExternalToolProvider`](crate::ExternalToolProvider)
//! ([`BasisBrain::with_external_tools`]): its tools are registered on every
//! workspace, offered to `converse` runs only, and called with the
//! [`ExternalToolContext`](crate::ExternalToolContext) the engine built for
//! the turn ([`Conversation::tool_context`]). They are the only tools a
//! Speaker run may hold that act outside Senate; the persona says when to
//! use them (`prompt::external_tools`).
//!
//! `triage` is a typed turn with no tools at all (`speaker_triage`: three
//! probabilities and a reason), bounded by `triage_deadline_secs`; the
//! threshold is applied to its probabilities, not taken from the model.
//!
//! `pick_agent` is a typed turn of the same kind (`speaker_pick`: an agent
//! path or null, and a reason), under the same deadline: given the task, who
//! asked, and per candidate its presence, its latest checkpoint and its open
//! task threads, it names one candidate or asks. Null is [`Pick::Ask`]; a
//! name that is not a candidate goes back to the model to correct.
//!
//! **Validated output.** Every typed turn goes through [`typed`]: the
//! answering tool's candidate is decoded and checked by its wire's
//! `validate` (an enum value, a required field, a listed candidate) before
//! it may end the run, and a rejection is the tool's error, so the model
//! corrects itself in the same turn, at most [`MAX_CORRECTIONS`] times.
//! Checks that need what the model does not see (digest refs, who agreed)
//! stay with the engine.
//!
//! `interpret` is a typed turn (`run.output::<IntentWire>()` with the
//! hand-written schema in `prompt`) that keeps its two log tools, so the
//! model can look something up before it decides; `answer_on_behalf` is an
//! ordinary tool-using turn whose final message is the answer (in a
//! takeover, from that agent's own checkpoint files, the brief and the log
//! only, with a first line of [`NOT_COVERED`](prompt::NOT_COVERED) when they
//! do not cover the question), and `brief_top` an ordinary turn over the
//! brief alone (the prompt holds all it needs; the log tools stay in reach
//! but are not asked for). Every run is bounded by a deadline, a tool
//! budget, and a token budget, and every basis failure becomes a
//! [`BrainError`].
//!
//! **Tiers.** Every call runs on the committee's model tiers in order
//! ([`ModelSettings::tiers`]): the model, the model once more, then the
//! `[model] fallback` when one is configured; the first answer wins, each
//! failed attempt and the tier that answered are logged. A quick call
//! (triage, pick, crossing, offline) is bounded by the triage deadline as a
//! whole, so a timeout leaves no room for another tier but a fast failure
//! does. When every tier fails the Speaker falls back to its fixed syntax
//! (or, for a pick, to [`rule_pick`](crate::rule_pick)); with no model at
//! all the error is [`BrainError::NoModel`].
//!
//! **Self-check.** [`BasisBrain::check_model`] probes each model on the
//! same code paths ([`probe`]).
//!
//! **Configuration per committee.** Everything a run is bounded by, the
//! persona's bot name and language, the model, and this Senate's extra
//! instructions (appended after the persona's rules, never replacing them)
//! come from the built-in session's configuration for the run's committee
//! ([`SecretaryConfigs`]). Each committee's workspace is opened for the model
//! in force there and opened again, for that committee alone, when its model
//! changes.
//!
//! `decide_crossing` is a typed turn without tools (`speaker_crossing`:
//! forward, refuse with a reason, or leave), under the triage deadline. So
//! is `decide_offline` (`speaker_offline`: answer with its text, or hold),
//! for a question put to a child Senate that is offline.
//!
//! **History is durable**, under `<data_dir>/speaker/history`
//! (`RuntimeBuilder::with_store_dir`). No run is ever resumed — each call is a
//! fresh run built from the log, which stays the only memory — so the store
//! is a record, not state: it is the audit trail for "why did the Speaker
//! relay that", and unlike the ephemeral store it does not hold every run's
//! transcript in the server's memory for the life of the process.

mod agent_tools;
pub(crate) mod external_tool;
pub(crate) mod probe;
pub(crate) mod prompt;
mod tools;

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use basis::runtime::FileToolProfile;
use basis::{
    AllowAll, Bound, Config, Event as BasisEvent, EventSink, ModelSelector, NullSink,
    OutputAttempt, OutputDecision, OutputSpec, PreparedRun, PromptPart, RunOutcome, RunProfile,
    RunReport, RunSpec, Runtime, RuntimeBuilder, ShellAccess, SystemPrompt, ToolRoster,
    TurnOptions, Workspace,
};
use senate_core::{Brief, CommitteeId, Hub, Locale, TriagePayload};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::brain::{
    AgentTurn, Agreement, AgreementInput, Answer, Brain, BrainError, Conversation, Crossing,
    CrossingInput, DigestInput, DigestOut, FollowupDecision, Intent, Offline, OfflineInput,
    OrchestrationFollowup, Pick, PickInput, Question, TriageInput, Utterance,
};
use crate::config::SpeakerConfig;
use crate::external::{ExternalToolProvider, ExternalTools};
use crate::secretary::{Effective, ModelSettings, SecretaryConfigs, Tier};
use agent_tools::{
    Checkpoint, CommitteeBrief, CommitteeGovernance, CommitteeSeats, CommitteeStatus, Presence,
    Tasks,
};
pub use probe::{CheckResult, ModelReport, ModelVerdict, QUICK_MEASURE, TierReport};
use prompt::{
    AgentTurnWire, AgreementWire, CrossingWire, DigestWire, FollowupWire, IntentWire, OfflineWire,
    PickWire, TriageWire,
};
use tools::{LogRead, LogSearch, MemorySearch};

/// The two tool names the Speaker's model is offered.
pub const LOG_READ: &str = "log_read";
pub const LOG_SEARCH: &str = "log_search";
/// The committee's memory ([`senate_core::memory`]), searched before the log.
pub const MEMORY_SEARCH: &str = "committee_memory";
/// The read-only tools an agent-mode (`converse`) run holds besides the log.
pub const COMMITTEE_BRIEF: &str = "committee_brief";
pub const COMMITTEE_STATUS: &str = "committee_status";
pub const PRESENCE: &str = "presence";
pub const TASKS: &str = "tasks";
pub const CHECKPOINT: &str = "checkpoint";
/// Every seat on the committee, with the exact names to act on.
pub const COMMITTEE_SEATS: &str = "committee_seats";
/// The committee's groups, output level, seat policy and bot seats.
pub const COMMITTEE_GOVERNANCE: &str = "committee_governance";
/// Every tool a `converse` run is offered (and the answering tool).
pub const AGENT_TOOLS: [&str; 10] = [
    MEMORY_SEARCH,
    LOG_READ,
    LOG_SEARCH,
    COMMITTEE_BRIEF,
    COMMITTEE_STATUS,
    PRESENCE,
    TASKS,
    CHECKPOINT,
    COMMITTEE_SEATS,
    COMMITTEE_GOVERNANCE,
];

const UNBOUND_WORKSPACE: &str = "_unbound";
/// Memory points looked up for a question or a conversation turn.
const KNOWN_POINTS: usize = 5;
/// Tool calls one run may make before it must answer.
const TOOL_BUDGET: usize = 8;
/// Tool calls one agent-mode turn may make: it may need the brief, a
/// checkpoint and a couple of log reads before it plans.
const AGENT_TOOL_BUDGET: usize = 16;
/// Tool calls one agent-mode turn may make when an [`ExternalToolProvider`] is
/// mounted, so external search/read chains have room to converge before the
/// terminal answering tool.
const AGENT_EXTERNAL_TOOL_BUDGET: usize = 24;
/// Answering-tool calls a typed turn without other tools may make: its
/// answer and the corrections it may need (every call counts against the
/// run's tool budget, a rejected one too).
const ANSWER_CALLS: usize = 1 + MAX_CORRECTIONS;

/// Makes the private runtime each workspace runs on: provider, credential,
/// history. The Brain adds its own posture on top (no file tools, no
/// delegation), whatever the recipe says.
pub type RuntimeRecipe = Arc<dyn Fn() -> RuntimeBuilder + Send + Sync>;

/// [`RuntimeRecipe`] for one model's settings: the provider, endpoint and
/// key `[model]` names. An error makes the committee's calls fail (the
/// Speaker falls back to its fixed syntax) until its model changes.
pub type ModelRecipe = Arc<dyn Fn(&ModelSettings) -> Result<RuntimeBuilder, String> + Send + Sync>;

/// A committee's workspaces, one per model it runs on (its tiers'
/// connections), by [`ModelSettings::connection_key`].
type Opened = HashMap<String, Arc<Workspace>>;

pub struct BasisBrain {
    hub: Arc<dyn Hub>,
    /// The configuration per committee, re-read by the engine.
    secretary: Arc<SecretaryConfigs>,
    config: Config,
    recipe: ModelRecipe,
    workspaces: Mutex<HashMap<String, Opened>>,
    /// Tools from outside Senate, offered in `converse` runs.
    external: Option<ExternalTools>,
    /// The context of each `converse` run that may call them.
    runs: external_tool::Runs,
}

impl BasisBrain {
    /// The production Brain on one fixed configuration: provider and
    /// credential from `config`'s model keys, else basis's usual
    /// environment and global config (`ANTHROPIC_API_KEY`, `BASIS_BASE_URL`,
    /// …), durable history under `<data_dir>/speaker/history`.
    pub fn new(config: &SpeakerConfig, hub: Arc<dyn Hub>) -> Self {
        Self::on_secretary(Arc::new(SecretaryConfigs::fixed(config.clone())), hub)
    }

    /// The production Brain on the built-in session's configuration, per
    /// committee: each committee's model is built from its `[model]`
    /// ([`basis_runtime`]), with durable history under
    /// `<data_dir>/speaker/history`.
    pub fn on_secretary(secretary: Arc<SecretaryConfigs>, hub: Arc<dyn Hub>) -> Self {
        Self::on_secretary_with(secretary, hub, None)
    }

    /// The production Brain for [`check_model`](Self::check_model) alone:
    /// no provider retries, so a check fails with the provider's own reason
    /// (a refused connection, a rejected request) rather than a deadline
    /// spent retrying it.
    pub fn for_probe(secretary: Arc<SecretaryConfigs>, hub: Arc<dyn Hub>) -> Self {
        Self::on_secretary_with(secretary, hub, Some(0))
    }

    fn on_secretary_with(
        secretary: Arc<SecretaryConfigs>,
        hub: Arc<dyn Hub>,
        retries: Option<usize>,
    ) -> Self {
        let speaker_dir = secretary.effective(None).speaker.speaker_dir();
        let history = speaker_dir.join("history");
        // The global config may name a provider or endpoint; a workspace
        // opened without discovery would not read it, so it is read here.
        let discovered = Config::discover_default(&speaker_dir).unwrap_or_default();
        let runtime_config = discovered.clone();
        let mut brain = Self::with_models(
            secretary,
            hub,
            Arc::new(move |settings: &ModelSettings| {
                let runtime = basis_runtime(settings, &runtime_config, history.clone())?;
                Ok(match retries {
                    Some(budget) => runtime.with_provider_retry_budget(budget),
                    None => runtime,
                })
            }),
        );
        brain.config = discovered;
        brain
    }

    /// A Brain on runtimes `recipe` makes (tests, or a host with its own
    /// provider), on one fixed configuration. Opens nothing until the first
    /// call.
    pub fn with_runtime(config: &SpeakerConfig, hub: Arc<dyn Hub>, recipe: RuntimeRecipe) -> Self {
        Self::with_models(
            Arc::new(SecretaryConfigs::fixed(config.clone())),
            hub,
            Arc::new(move |_: &ModelSettings| Ok(recipe())),
        )
    }

    /// A Brain on the built-in session's configuration whose runtimes
    /// `recipe` makes from each committee's model.
    pub fn with_models(
        secretary: Arc<SecretaryConfigs>,
        hub: Arc<dyn Hub>,
        recipe: ModelRecipe,
    ) -> Self {
        Self {
            hub,
            secretary,
            config: Config::default(),
            recipe,
            workspaces: Mutex::new(HashMap::new()),
            external: None,
            runs: external_tool::Runs::default(),
        }
    }

    /// Offer `provider`'s tools in agent-mode (`converse`) turns, beside the
    /// Speaker's own. Its tools are read now: one named like a Speaker tool
    /// ([`is_reserved_tool_name`](crate::is_reserved_tool_name)), named
    /// invalidly, or named twice is left out with a warning. Attach it before
    /// the first call: workspaces already open do not get the tools.
    #[must_use]
    pub fn with_external_tools(mut self, provider: Arc<dyn ExternalToolProvider>) -> Self {
        let tools = ExternalTools::new(provider);
        info!(tools = ?tools.names().collect::<Vec<_>>(), "external tools attached");
        self.external = Some(tools);
        self
    }

    /// The names of the external tools offered, in order.
    pub fn external_tool_names(&self) -> Vec<String> {
        self.external
            .iter()
            .flat_map(ExternalTools::names)
            .map(str::to_owned)
            .collect()
    }

    /// The configuration in force for `committee`, as last refreshed.
    fn settings(&self, committee: Option<&CommitteeId>) -> Arc<Effective> {
        self.secretary.effective(committee)
    }

    /// `committee`'s workspace on `model` (one of its tiers), opened on
    /// first use. Workspaces on a model no tier names any more are closed.
    async fn workspace(
        &self,
        committee: Option<&CommitteeId>,
        model: &ModelSettings,
    ) -> Result<Arc<Workspace>, BrainError> {
        let settings = self.settings(committee);
        let connection = model.connection_key();
        let key = committee.map_or_else(|| UNBOUND_WORKSPACE.to_owned(), ToString::to_string);
        let mut workspaces = self.workspaces.lock().await;
        let opened = workspaces.entry(key.clone()).or_default();
        if let Some(workspace) = opened.get(&connection) {
            return Ok(Arc::clone(workspace));
        }
        // New, or its model changed: drop what no tier runs on, open this.
        let live: Vec<String> = settings
            .model
            .iter()
            .flat_map(ModelSettings::tiers)
            .map(|tier| tier.model.connection_key())
            .collect();
        opened.retain(|c, _| live.contains(c));
        let path = settings.speaker.speaker_dir().join(&key);
        tokio::fs::create_dir_all(&path).await.map_err(|e| {
            BrainError::Unavailable(format!("cannot create {}: {e}", path.display()))
        })?;
        let runtime = (self.recipe)(model)
            .map_err(BrainError::Unavailable)?
            .with_file_tools(FileToolProfile::None)
            .with_delegation_depth(0);
        let mut builder = Workspace::builder(&path)
            .without_discovery()
            .with_config(self.config.clone())
            .with_runtime_builder(runtime)
            .with_system_prompt(SystemPrompt::Replace(
                self.persona(committee, settings.speaker.locale_of_opt(committee)),
            ))
            .with_shell(ShellAccess::Denied)
            .with_tool_roster(ToolRoster::only([MEMORY_SEARCH, LOG_READ, LOG_SEARCH]))
            .with_tool(MemorySearch::new(Arc::clone(&self.hub), committee.cloned()))
            .with_tool(LogRead::new(Arc::clone(&self.hub), committee.cloned()))
            .with_tool(LogSearch::new(Arc::clone(&self.hub), committee.cloned()))
            .with_tool(CommitteeBrief::new(
                Arc::clone(&self.hub),
                committee.cloned(),
            ))
            .with_tool(CommitteeStatus::new(
                Arc::clone(&self.hub),
                committee.cloned(),
            ))
            .with_tool(Presence::new(Arc::clone(&self.hub), committee.cloned()))
            .with_tool(Tasks::new(Arc::clone(&self.hub), committee.cloned()))
            .with_tool(Checkpoint::new(Arc::clone(&self.hub), committee.cloned()))
            .with_tool(CommitteeSeats::new(
                Arc::clone(&self.hub),
                committee.cloned(),
            ))
            .with_tool(CommitteeGovernance::new(
                Arc::clone(&self.hub),
                committee.cloned(),
            ))
            .with_tool(probe::ProbeDigest);
        if let Some(external) = &self.external {
            for def in &external.defs {
                builder = builder.with_tool(external_tool::ExternalTool::new(
                    def.clone(),
                    Arc::clone(&external.provider),
                    self.runs.clone(),
                ));
            }
        }
        if let Some(model) = &model.model {
            builder = builder.with_model(ModelSelector::Id(model.clone()));
        }
        let workspace = Arc::new(
            builder
                .open()
                .await
                .map_err(|e| BrainError::Unavailable(format!("cannot open the workspace: {e}")))?,
        );
        workspaces
            .entry(key)
            .or_default()
            .insert(connection, Arc::clone(&workspace));
        Ok(workspace)
    }

    /// What the committee knows that bears on `text`, looked up before the
    /// run so memory always comes first; empty when unbound or unreadable.
    async fn known(&self, committee: Option<&CommitteeId>, text: &str) -> String {
        let Some(committee) = committee else {
            return String::new();
        };
        match self
            .hub
            .memory_search(committee, text, KNOWN_POINTS, false)
            .await
        {
            Ok(hits) if !hits.is_empty() => tools::render_memory(&hits),
            Ok(_) => String::new(),
            Err(error) => {
                tracing::debug!(%committee, %error, "no memory for this run");
                String::new()
            }
        }
    }

    /// The persona of every run but `converse`, with this committee's extra
    /// instructions after its rules.
    fn persona(&self, committee: Option<&CommitteeId>, locale: Locale) -> String {
        let settings = self.settings(committee);
        prompt::with_instructions(
            prompt::persona(committee, &settings.speaker.bot_name, locale),
            settings.instructions.as_deref(),
        )
    }

    /// The persona for one run, in the language of its input.
    fn speaking(&self, committee: Option<&CommitteeId>, locale: Locale) -> RunProfile {
        RunProfile::new().with_system_prompt(SystemPrompt::Replace(self.persona(committee, locale)))
    }

    fn bounded(
        &self,
        spec: RunSpec,
        name: &str,
        committee: Option<&CommitteeId>,
        model: &ModelSettings,
    ) -> RunSpec {
        let bounds = self.bounds(committee, model);
        spec.with_session_name(name)
            .with_deadline(bounds.deadline)
            .with_tool_budget(TOOL_BUDGET)
            .with_token_budget(bounds.tokens)
    }

    /// A typed turn with no tools but its answer, bounded by the triage
    /// deadline.
    fn quick(
        &self,
        name: &str,
        committee: &CommitteeId,
        locale: Locale,
        model: &ModelSettings,
    ) -> RunSpec {
        let triage = self.bounds(Some(committee), model).triage;
        self.quick_within_deadline(name, committee, locale, model, triage)
    }

    /// [`quick`](Self::quick) bounded by `deadline` instead of the triage
    /// deadline: the model check measures how long a quick call takes.
    fn quick_within_deadline(
        &self,
        name: &str,
        committee: &CommitteeId,
        locale: Locale,
        model: &ModelSettings,
        deadline: Duration,
    ) -> RunSpec {
        let bounds = self.bounds(Some(committee), model);
        RunSpec::default()
            .with_session_name(name)
            .with_deadline(deadline)
            .with_tool_budget(ANSWER_CALLS)
            .with_token_budget(bounds.tokens)
            .with_profile(self.speaking(Some(committee), locale))
    }

    /// What one run on `model` is bounded by: its own keys, else the
    /// committee's configuration.
    fn bounds(&self, committee: Option<&CommitteeId>, model: &ModelSettings) -> Bounds {
        let speaker = &self.settings(committee).speaker;
        Bounds {
            deadline: model
                .deadline_secs
                .map_or_else(|| speaker.brain_deadline(), Duration::from_secs),
            triage: model
                .triage_deadline_secs
                .map_or_else(|| speaker.triage_deadline(), Duration::from_secs),
            tokens: model.token_budget.unwrap_or(speaker.brain_token_budget),
        }
    }

    /// `attempt` on each of `committee`'s tiers in order
    /// ([`ModelSettings::tiers`]: the model, one retry, the fallback) until
    /// one answers. A quick call (`within`: the triage deadline) is bounded
    /// by it as a whole, so it never holds its committee longer; a fast
    /// failure still leaves room for the next tier. Every failed attempt is
    /// logged, and so is the tier that answered.
    async fn tiered<T, F, Fut>(
        &self,
        call: &'static str,
        committee: Option<&CommitteeId>,
        within: Option<Duration>,
        attempt: F,
    ) -> Result<T, BrainError>
    where
        F: Fn(Tier) -> Fut,
        Fut: Future<Output = Result<T, BrainError>>,
    {
        let Some(model) = self.settings(committee).model.clone() else {
            return Err(BrainError::NoModel);
        };
        let started = Instant::now();
        let tiers = model.tiers();
        let mut failure = None;
        for tier in tiers {
            let label = tier.label;
            let model_id = tier.model.model.clone().unwrap_or_default();
            let result = match within.map(|w| w.saturating_sub(started.elapsed())) {
                Some(left) if left.is_zero() => break,
                Some(left) => tokio::time::timeout(left, attempt(tier))
                    .await
                    .unwrap_or_else(|_| {
                        Err(BrainError::Unavailable(format!(
                            "no result within {} s",
                            within.unwrap_or_default().as_secs()
                        )))
                    }),
                None => attempt(tier).await,
            };
            match result {
                Ok(value) => {
                    info!(call, tier = label, model = %model_id, committee = ?committee.map(CommitteeId::as_str), "the brain answered");
                    return Ok(value);
                }
                Err(error) => {
                    warn!(call, tier = label, model = %model_id, committee = ?committee.map(CommitteeId::as_str), %error, "a brain attempt failed");
                    failure = Some(error);
                }
            }
        }
        Err(failure.unwrap_or_else(|| {
            BrainError::Unavailable(format!(
                "no result within {} s",
                within.unwrap_or_default().as_secs()
            ))
        }))
    }
}

/// What one run is bounded by.
struct Bounds {
    deadline: Duration,
    triage: Duration,
    tokens: u64,
}

/// The runtime for `settings` on basis: the provider, endpoint and key it
/// names (the key read from the variable `api_key_env` names), the rest
/// from `config` and the environment as basis resolves them, history in
/// `history`.
pub fn basis_runtime(
    settings: &ModelSettings,
    config: &Config,
    history: PathBuf,
) -> Result<RuntimeBuilder, String> {
    let mut builder = Runtime::builder()
        .with_config(config)
        .with_store_dir(history);
    if let Some(provider) = &settings.provider {
        builder =
            builder.with_provider(basis::provider::parse(provider).map_err(|e| e.to_string())?);
    }
    if let Some(url) = &settings.base_url {
        builder = builder.with_base_url(url.clone());
        if let Some(wire) = &settings.wire {
            builder = builder.with_wire(crate::secretary::wire_of(wire)?);
        }
    }
    if let Some(var) = &settings.api_key_env {
        let key = std::env::var(var)
            .ok()
            .filter(|k| !k.is_empty())
            .ok_or_else(|| format!("the environment variable {var} is not set"))?;
        builder = builder.with_api_key(key);
    }
    Ok(builder)
}

/// One attempt of each call, on one tier's model. The probe
/// ([`BasisBrain::check_model`]) runs these same functions.
impl BasisBrain {
    pub(crate) async fn interpret_on(
        &self,
        model: &ModelSettings,
        utterance: &Utterance,
    ) -> Result<Intent, BrainError> {
        let work = utterance.work;
        let committee = utterance.committee.as_ref();
        let workspace = self.workspace(committee, model).await?;
        let spec = self
            .bounded(RunSpec::default(), "speaker-interpret", committee, model)
            .with_tool_budget(TOOL_BUDGET + MAX_CORRECTIONS)
            .with_profile(self.speaking(committee, utterance.locale));
        let mut run = workspace
            .prepare(spec)
            .map_err(|e| BrainError::Unavailable(e.to_string()))?;
        let wire: IntentWire = typed(
            &mut run,
            "interpret",
            prompt::interpret(utterance),
            prompt::intent_spec(work),
            move |wire: &IntentWire| wire.validate(work),
        )
        .await?;
        Ok(wire.into_intent())
    }

    async fn answer_on(
        &self,
        model: &ModelSettings,
        question: &Question,
    ) -> Result<Answer, BrainError> {
        let takeover = question.takeover.is_some();
        let committee = Some(&question.committee);
        let workspace = self.workspace(committee, model).await?;
        let known = self.known(committee, &question.event.body).await;
        let spec = self
            .bounded(
                RunSpec::new(prompt::answer(question, &known)),
                "speaker-answer",
                committee,
                model,
            )
            .with_profile(self.speaking(committee, question.locale));
        let mut run = workspace
            .prepare(spec)
            .map_err(|e| BrainError::Unavailable(e.to_string()))?;
        let report = run
            .execute_with_approver(NullSink, AllowAll)
            .await
            .map_err(|e| BrainError::Unavailable(e.to_string()))?;
        let text = final_text(report)?;
        Ok(if takeover {
            prompt::takeover_answer(&text)
        } else {
            Answer::covered(text)
        })
    }

    async fn agreement_on(
        &self,
        model: &ModelSettings,
        input: &AgreementInput,
    ) -> Result<Option<Agreement>, BrainError> {
        let committee = Some(&input.committee);
        let workspace = self.workspace(committee, model).await?;
        let spec = self
            .bounded(RunSpec::default(), "speaker-agreement", committee, model)
            .with_tool_budget(ANSWER_CALLS)
            .with_profile(self.speaking(committee, input.locale));
        let mut run = workspace
            .prepare(spec)
            .map_err(|e| BrainError::Unavailable(e.to_string()))?;
        // Who agreed and the refs are checked by the engine against the burst.
        let wire: AgreementWire = typed(
            &mut run,
            "agreement",
            prompt::agreement(input),
            prompt::agreement_spec(),
            |_: &AgreementWire| Ok(()),
        )
        .await?;
        Ok(wire.into_agreement())
    }

    async fn digest_on(
        &self,
        model: &ModelSettings,
        input: &DigestInput,
    ) -> Result<DigestOut, BrainError> {
        let committee = Some(&input.committee);
        let workspace = self.workspace(committee, model).await?;
        let spec = self
            .bounded(RunSpec::default(), "speaker-digest", committee, model)
            .with_tool_budget(ANSWER_CALLS)
            .with_profile(self.speaking(committee, input.locale));
        let mut run = workspace
            .prepare(spec)
            .map_err(|e| BrainError::Unavailable(e.to_string()))?;
        // Every seq is checked by the engine against what it showed.
        let wire: DigestWire = typed(
            &mut run,
            "digest",
            prompt::digest(input),
            prompt::digest_spec(),
            |_: &DigestWire| Ok(()),
        )
        .await?;
        Ok(wire.into_out())
    }

    async fn brief_top_on(
        &self,
        model: &ModelSettings,
        brief: &Brief,
        edits: &str,
        locale: Locale,
    ) -> Result<String, BrainError> {
        let committee = Some(&brief.committee);
        let workspace = self.workspace(committee, model).await?;
        let spec = self
            .bounded(
                RunSpec::new(prompt::brief_top(brief, edits, locale)),
                "speaker-brief-top",
                committee,
                model,
            )
            .with_profile(self.speaking(committee, locale));
        let mut run = workspace
            .prepare(spec)
            .map_err(|e| BrainError::Unavailable(e.to_string()))?;
        let report = run
            .execute_with_approver(NullSink, AllowAll)
            .await
            .map_err(|e| BrainError::Unavailable(e.to_string()))?;
        final_text(report)
    }

    pub(crate) async fn triage_on(
        &self,
        model: &ModelSettings,
        input: &TriageInput,
    ) -> Result<TriagePayload, BrainError> {
        let triage = self.bounds(Some(&input.committee), model).triage;
        self.triage_within(model, input, triage).await
    }

    /// [`triage_on`](Self::triage_on) bounded by `deadline`.
    pub(crate) async fn triage_within(
        &self,
        model: &ModelSettings,
        input: &TriageInput,
        deadline: Duration,
    ) -> Result<TriagePayload, BrainError> {
        let workspace = self.workspace(Some(&input.committee), model).await?;
        let spec = self.quick_within_deadline(
            "speaker-triage",
            &input.committee,
            input.locale,
            model,
            deadline,
        );
        let mut run = workspace
            .prepare(spec)
            .map_err(|e| BrainError::Unavailable(e.to_string()))?;
        let wire: TriageWire = typed(
            &mut run,
            "triage",
            prompt::triage(input),
            prompt::triage_spec(),
            TriageWire::validate,
        )
        .await?;
        Ok(wire.into_payload())
    }

    async fn converse_on(
        &self,
        model: &ModelSettings,
        conversation: &Conversation,
    ) -> Result<AgentTurn, BrainError> {
        let committee = conversation.utterance.committee.clone();
        let settings = self.settings(committee.as_ref());
        let max_actions = settings.speaker.agent_max_actions;
        let workspace = self.workspace(committee.as_ref(), model).await?;
        let known = self
            .known(committee.as_ref(), &conversation.utterance.text)
            .await;
        let external = self
            .external
            .as_ref()
            .map_or(&[][..], |e| e.defs.as_slice());
        let mut persona = prompt::agent_persona(
            committee.as_ref(),
            &settings.speaker.bot_name,
            conversation.utterance.locale,
            max_actions,
        );
        if !external.is_empty() {
            persona.push_str(&prompt::external_tools(external));
        }
        let roster = AGENT_TOOLS
            .iter()
            .copied()
            .chain(external.iter().map(|d| d.name.as_str()));
        let profile = RunProfile::new()
            .with_tool_roster(ToolRoster::only(roster))
            .with_system_prompt(SystemPrompt::Replace(prompt::with_instructions(
                persona,
                settings.instructions.as_deref(),
            )));
        let tool_budget = settings
            .speaker
            .agent_tool_budget
            .map(|n| n.max(1))
            .unwrap_or(if external.is_empty() {
                AGENT_TOOL_BUDGET
            } else {
                AGENT_EXTERNAL_TOOL_BUDGET
            });
        // The external tools find who asked (and their remaining call budget)
        // by this run's session name.
        let guard = (!external.is_empty()).then(|| {
            self.runs.enter(
                "speaker-converse",
                conversation.tool_context.clone(),
                tool_budget,
            )
        });
        let session = guard
            .as_ref()
            .map_or("speaker-converse", external_tool::RunGuard::session_name);
        let spec = self
            .bounded(RunSpec::default(), session, committee.as_ref(), model)
            .with_tool_budget(tool_budget + MAX_CORRECTIONS)
            .with_profile(profile);
        let mut run = workspace
            .prepare(spec)
            .map_err(|e| BrainError::Unavailable(e.to_string()))?;
        let work = conversation.utterance.work;
        match typed_with_fallback(
            &mut run,
            "converse",
            prompt::converse(conversation, max_actions, &known),
            prompt::agent_turn_spec(max_actions, work),
            move |wire: &AgentTurnWire| wire.validate(work, max_actions),
        )
        .await?
        {
            TypedOutcome::Accepted(wire) => Ok(wire.into_turn()),
            TypedOutcome::ProseFallback(text) => {
                warn!("converse completed without terminal tool; using final_message prose");
                Ok(AgentTurn::say(text))
            }
            TypedOutcome::BudgetExhausted(bound) => {
                warn!(
                    bound = bound.type_tag(),
                    "converse exhausted budget before terminal tool"
                );
                Ok(AgentTurn::say(budget_exhausted_reply(
                    conversation.utterance.locale,
                )))
            }
        }
    }

    pub(crate) async fn pick_on(
        &self,
        model: &ModelSettings,
        input: &PickInput,
    ) -> Result<Pick, BrainError> {
        let triage = self.bounds(Some(&input.committee), model).triage;
        self.pick_within(model, input, triage).await
    }

    /// [`pick_on`](Self::pick_on) bounded by `deadline`.
    pub(crate) async fn pick_within(
        &self,
        model: &ModelSettings,
        input: &PickInput,
        deadline: Duration,
    ) -> Result<Pick, BrainError> {
        let workspace = self.workspace(Some(&input.committee), model).await?;
        let spec = self.quick_within_deadline(
            "speaker-pick",
            &input.committee,
            input.locale,
            model,
            deadline,
        );
        let mut run = workspace
            .prepare(spec)
            .map_err(|e| BrainError::Unavailable(e.to_string()))?;
        let candidates = input.candidates.clone();
        let wire: PickWire = typed(
            &mut run,
            "pick",
            prompt::pick(input, chrono::Utc::now()),
            prompt::pick_spec(),
            move |wire: &PickWire| wire.validate(&candidates),
        )
        .await?;
        Ok(wire.into_pick(&input.candidates))
    }

    async fn crossing_on(
        &self,
        model: &ModelSettings,
        input: &CrossingInput,
    ) -> Result<Crossing, BrainError> {
        let workspace = self.workspace(Some(&input.committee), model).await?;
        let spec = self.quick("speaker-crossing", &input.committee, input.locale, model);
        let mut run = workspace
            .prepare(spec)
            .map_err(|e| BrainError::Unavailable(e.to_string()))?;
        let wire: CrossingWire = typed(
            &mut run,
            "crossing",
            prompt::crossing(input),
            prompt::crossing_spec(),
            CrossingWire::validate,
        )
        .await?;
        Ok(wire.into_crossing())
    }

    async fn offline_on(
        &self,
        model: &ModelSettings,
        input: &OfflineInput,
    ) -> Result<Offline, BrainError> {
        let workspace = self.workspace(Some(&input.committee), model).await?;
        let spec = self.quick("speaker-offline", &input.committee, input.locale, model);
        let mut run = workspace
            .prepare(spec)
            .map_err(|e| BrainError::Unavailable(e.to_string()))?;
        let wire: OfflineWire = typed(
            &mut run,
            "offline",
            prompt::offline(input, chrono::Utc::now()),
            prompt::offline_spec(),
            OfflineWire::validate,
        )
        .await?;
        Ok(wire.into_offline())
    }

    async fn followup_on(
        &self,
        model: &ModelSettings,
        input: &OrchestrationFollowup,
    ) -> Result<FollowupDecision, BrainError> {
        let committee = Some(&input.committee);
        let workspace = self.workspace(committee, model).await?;
        let spec = self
            .bounded(RunSpec::default(), "speaker-followup", committee, model)
            .with_tool_budget(ANSWER_CALLS)
            .with_profile(self.speaking(committee, input.locale));
        let mut run = workspace
            .prepare(spec)
            .map_err(|e| BrainError::Unavailable(e.to_string()))?;
        let checked = input.clone();
        let wire: FollowupWire = typed(
            &mut run,
            "followup",
            prompt::followup(input),
            prompt::followup_spec(input.must_conclude),
            move |wire: &FollowupWire| wire.validate(&checked),
        )
        .await?;
        Ok(wire.into_decision())
    }

    /// The triage deadline of `committee`: what a quick call's tiers share.
    fn quick_within(&self, committee: &CommitteeId) -> Option<Duration> {
        Some(self.settings(Some(committee)).speaker.triage_deadline())
    }
}

#[async_trait]
impl Brain for BasisBrain {
    async fn interpret(&self, utterance: Utterance) -> Result<Intent, BrainError> {
        let committee = utterance.committee.clone();
        self.tiered("interpret", committee.as_ref(), None, |tier| {
            let utterance = &utterance;
            async move { self.interpret_on(&tier.model, utterance).await }
        })
        .await
    }

    async fn answer_on_behalf(&self, question: Question) -> Result<Answer, BrainError> {
        self.tiered("answer", Some(&question.committee), None, |tier| {
            let question = &question;
            async move { self.answer_on(&tier.model, question).await }
        })
        .await
    }

    async fn brief_top(&self, brief: &Brief, locale: Locale) -> Result<String, BrainError> {
        self.brief_top_with_edits(brief, "", locale).await
    }

    async fn brief_top_with_edits(
        &self,
        brief: &Brief,
        edits: &str,
        locale: Locale,
    ) -> Result<String, BrainError> {
        self.tiered(
            "brief_top",
            Some(&brief.committee),
            None,
            |tier| async move { self.brief_top_on(&tier.model, brief, edits, locale).await },
        )
        .await
    }

    async fn triage(&self, input: TriageInput) -> Result<TriagePayload, BrainError> {
        let within = self.quick_within(&input.committee);
        self.tiered("triage", Some(&input.committee), within, |tier| {
            let input = &input;
            async move { self.triage_on(&tier.model, input).await }
        })
        .await
    }

    async fn converse(&self, conversation: Conversation) -> Result<AgentTurn, BrainError> {
        let committee = conversation.utterance.committee.clone();
        self.tiered("converse", committee.as_ref(), None, |tier| {
            let conversation = &conversation;
            async move { self.converse_on(&tier.model, conversation).await }
        })
        .await
    }

    async fn pick_agent(&self, input: PickInput) -> Result<Pick, BrainError> {
        if input.candidates.is_empty() {
            return Ok(Pick::Ask);
        }
        let within = self.quick_within(&input.committee);
        self.tiered("pick", Some(&input.committee), within, |tier| {
            let input = &input;
            async move { self.pick_on(&tier.model, input).await }
        })
        .await
    }

    async fn decide_crossing(&self, input: CrossingInput) -> Result<Crossing, BrainError> {
        let within = self.quick_within(&input.committee);
        self.tiered("crossing", Some(&input.committee), within, |tier| {
            let input = &input;
            async move { self.crossing_on(&tier.model, input).await }
        })
        .await
    }

    async fn spot_agreement(&self, input: AgreementInput) -> Result<Option<Agreement>, BrainError> {
        self.tiered("agreement", Some(&input.committee), None, |tier| {
            let input = &input;
            async move { self.agreement_on(&tier.model, input).await }
        })
        .await
    }

    async fn digest(&self, input: DigestInput) -> Result<DigestOut, BrainError> {
        self.tiered("digest", Some(&input.committee), None, |tier| {
            let input = &input;
            async move { self.digest_on(&tier.model, input).await }
        })
        .await
    }

    fn orchestrates(&self, committee: &CommitteeId) -> bool {
        let settings = self.settings(Some(committee));
        settings.speaker.orchestration.enabled && settings.model.is_some()
    }

    async fn orchestrate_followup(
        &self,
        input: OrchestrationFollowup,
    ) -> Result<FollowupDecision, BrainError> {
        self.tiered("followup", Some(&input.committee), None, |tier| {
            let input = &input;
            async move { self.followup_on(&tier.model, input).await }
        })
        .await
    }

    async fn decide_offline(&self, input: OfflineInput) -> Result<Offline, BrainError> {
        let within = self.quick_within(&input.committee);
        self.tiered("offline", Some(&input.committee), within, |tier| {
            let input = &input;
            async move { self.offline_on(&tier.model, input).await }
        })
        .await
    }
}

/// Why a typed turn has no value: the run's own reason, with its cause
/// chain (a refused connection, the gateway's words), when it has one.
/// Corrections one typed turn may make: a candidate the validator rejects
/// goes back to the model as the answering tool's error, at most this many
/// times; the next rejection ends the turn as [`BrainError::Invalid`].
pub(crate) const MAX_CORRECTIONS: usize = 2;

enum TypedOutcome<W> {
    Accepted(W),
    /// The model emitted a non-empty plain-text final message instead of
    /// calling the terminal tool.
    ProseFallback(String),
    /// The run exhausted its tool or token budget without a final message.
    BudgetExhausted(Bound),
}

fn budget_exhausted_reply(locale: Locale) -> String {
    locale
        .pick(
            "本轮检索步骤或上下文预算已用完，未能收口生成最终回复。请缩小问题范围或拆分成更具体的子问题再试。",
            "This turn reached its lookup or context budget before producing a final answer. Please narrow the question or split it into a smaller follow-up.",
        )
        .to_owned()
}

struct ProseCaptureSink {
    terminal_tool: String,
    saw_non_terminal_tool: bool,
    saw_terminal_attempt: bool,
    delta: String,
    last_message: Option<String>,
}

impl ProseCaptureSink {
    fn new(terminal_tool: String) -> Self {
        Self {
            terminal_tool,
            saw_non_terminal_tool: false,
            saw_terminal_attempt: false,
            delta: String::new(),
            last_message: None,
        }
    }

    fn into_final_prose(self) -> Option<String> {
        // Only degrade to prose when the model actually did tool work and then
        // answered in plain text without attempting the terminal tool (so a
        // schema-rejected terminal call or a broken zero-tool model still fails).
        if !self.saw_non_terminal_tool || self.saw_terminal_attempt {
            return None;
        }
        self.last_message
            .or_else(|| (!self.delta.trim().is_empty()).then_some(self.delta))
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    }
}

impl EventSink for ProseCaptureSink {
    fn emit(&mut self, event: BasisEvent) -> std::io::Result<()> {
        match event {
            BasisEvent::AssistantDelta { text } => self.delta.push_str(&text),
            BasisEvent::AssistantMessage { text } => {
                self.delta.clear();
                if !text.trim().is_empty() {
                    self.last_message = Some(text);
                }
            }
            BasisEvent::ToolQueued { tool_name, .. } => {
                if tool_name == self.terminal_tool {
                    self.saw_terminal_attempt = true;
                } else {
                    self.saw_non_terminal_tool = true;
                }
                // Preamble emitted before a tool call is not a final answer.
                self.delta.clear();
                self.last_message = None;
            }
            _ => {}
        }
        Ok(())
    }
}

async fn typed_with_fallback<W, C>(
    run: &mut PreparedRun,
    call: &'static str,
    prompt: String,
    spec: OutputSpec,
    check: C,
) -> Result<TypedOutcome<W>, BrainError>
where
    W: DeserializeOwned + 'static,
    C: Fn(&W) -> Result<(), String> + Send + Sync + 'static,
{
    let reservation = spec.reserve();
    let tool = reservation.tool_name().to_owned();
    let (options, cancel) = TurnOptions::cancellable();
    let rejected = Arc::new(AtomicUsize::new(0));
    let last = Arc::new(std::sync::Mutex::new(String::new()));
    let validator = {
        let rejected = Arc::clone(&rejected);
        let last = Arc::clone(&last);
        let tool = tool.clone();
        move |candidate: &Value| {
            let verdict = serde_json::from_value::<W>(candidate.clone())
                .map_err(|e| format!("The answer does not fit the schema: {e}."))
                .and_then(|wire| check(&wire));
            let Err(reason) = verdict else {
                return OutputDecision::Accept(candidate.clone());
            };
            let round = rejected.fetch_add(1, Ordering::SeqCst) + 1;
            info!(call, round, reason = %reason, "speaker answer rejected");
            reason.clone_into(&mut last.lock().expect("last rejection"));
            if round > MAX_CORRECTIONS {
                cancel.cancel();
            }
            OutputDecision::Reject(format!(
                "{reason} Call {tool} again with a corrected answer."
            ))
        }
    };
    let attempt = run
        .output_parts_validated_with_options::<W, _, _, _>(
            vec![PromptPart::text(prompt)],
            reservation,
            validator,
            ProseCaptureSink::new(tool),
            AllowAll,
            options,
        )
        .await
        .map_err(|e| BrainError::Unavailable(e.to_string()))?;
    let corrections = rejected.load(Ordering::SeqCst);
    match attempt.output {
        OutputAttempt::Accepted(wire) => {
            if corrections > 0 {
                info!(
                    call,
                    corrections, "speaker answer accepted after correction"
                );
            }
            Ok(TypedOutcome::Accepted(wire))
        }
        OutputAttempt::Mismatch(error) => Err(BrainError::Invalid(error.to_string())),
        OutputAttempt::Missing if corrections > 0 => {
            let reason = last.lock().expect("last rejection").clone();
            warn!(call, corrections, reason = %reason, "speaker answer never corrected");
            Err(BrainError::Invalid(format!(
                "{call}: no valid answer after {corrections} rejected: {reason}"
            )))
        }
        OutputAttempt::Missing => {
            let prose = attempt
                .report
                .final_message
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .or_else(|| attempt.report.sink.into_final_prose());
            if let Some(text) = prose {
                return Ok(TypedOutcome::ProseFallback(text));
            }
            if let Some(bound @ (Bound::ToolBudget | Bound::TokenBudget)) =
                attempt.report.stopped_by
            {
                return Ok(TypedOutcome::BudgetExhausted(bound));
            }
            let why = match attempt.report.outcome {
                RunOutcome::Error { message } => message,
                _ => attempt
                    .report
                    .failure
                    .map_or_else(|| "the run ended".to_owned(), |f| format!("{f:?}")),
            };
            Err(BrainError::Unavailable(format!(
                "no answer through the terminal tool: {why}"
            )))
        }
    }
}

/// One typed turn whose answer is checked before it may end the run.
///
/// The candidate is decoded as `W` and then put to `check`; either failing
/// is returned to the model as the answering tool's error, so it corrects
/// itself in the same turn (what a schema cannot say, such as "one of the
/// listed agents", is said here). After [`MAX_CORRECTIONS`] the next
/// rejection cancels the turn. Each rejection, and an answer accepted after
/// one, is logged.
pub(crate) async fn typed<W, C>(
    run: &mut PreparedRun,
    call: &'static str,
    prompt: String,
    spec: OutputSpec,
    check: C,
) -> Result<W, BrainError>
where
    W: DeserializeOwned + 'static,
    C: Fn(&W) -> Result<(), String> + Send + Sync + 'static,
{
    let reservation = spec.reserve();
    let tool = reservation.tool_name().to_owned();
    let (options, cancel) = TurnOptions::cancellable();
    let rejected = Arc::new(AtomicUsize::new(0));
    let last = Arc::new(std::sync::Mutex::new(String::new()));
    let validator = {
        let rejected = Arc::clone(&rejected);
        let last = Arc::clone(&last);
        let tool = tool.clone();
        move |candidate: &Value| {
            let verdict = serde_json::from_value::<W>(candidate.clone())
                .map_err(|e| format!("The answer does not fit the schema: {e}."))
                .and_then(|wire| check(&wire));
            let Err(reason) = verdict else {
                return OutputDecision::Accept(candidate.clone());
            };
            let round = rejected.fetch_add(1, Ordering::SeqCst) + 1;
            info!(call, round, reason = %reason, "speaker answer rejected");
            reason.clone_into(&mut last.lock().expect("last rejection"));
            if round > MAX_CORRECTIONS {
                cancel.cancel();
            }
            OutputDecision::Reject(format!(
                "{reason} Call {tool} again with a corrected answer."
            ))
        }
    };
    let attempt = run
        .output_parts_validated_with_options::<W, _, _, _>(
            vec![PromptPart::text(prompt)],
            reservation,
            validator,
            NullSink,
            AllowAll,
            options,
        )
        .await
        .map_err(|e| BrainError::Unavailable(e.to_string()))?;
    let corrections = rejected.load(Ordering::SeqCst);
    match attempt.output {
        OutputAttempt::Accepted(wire) => {
            if corrections > 0 {
                info!(
                    call,
                    corrections, "speaker answer accepted after correction"
                );
            }
            Ok(wire)
        }
        // The validator decoded the same value, so this is not expected.
        OutputAttempt::Mismatch(error) => Err(BrainError::Invalid(error.to_string())),
        OutputAttempt::Missing if corrections > 0 => {
            let reason = last.lock().expect("last rejection").clone();
            warn!(call, corrections, reason = %reason, "speaker answer never corrected");
            Err(BrainError::Invalid(format!(
                "{call}: no valid answer after {corrections} rejected: {reason}"
            )))
        }
        OutputAttempt::Missing => {
            let why = match attempt.report.outcome {
                RunOutcome::Error { message } => message,
                _ => attempt
                    .report
                    .failure
                    .map_or_else(|| "the run ended".to_owned(), |f| format!("{f:?}")),
            };
            Err(BrainError::Unavailable(format!(
                "no answer through the terminal tool: {why}"
            )))
        }
    }
}

/// The final message of an ordinary turn, or why there is none.
fn final_text<S>(report: RunReport<S>) -> Result<String, BrainError> {
    if let RunOutcome::Error { message } = &report.outcome {
        return Err(BrainError::Unavailable(message.clone()));
    }
    report
        .final_message
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .ok_or_else(|| BrainError::Invalid("the run ended without an answer".into()))
}
