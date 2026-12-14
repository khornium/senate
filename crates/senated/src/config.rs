//! `senated.toml`: the server's keys at the top level, then the sections the
//! assembly reads. Every key is documented in `config/senated.example.toml`.
//!
//! - The top level and `[roster]` / `[[tokens]]` are the server's
//!   ([`ServerConfig`]).
//! - `[model]` is how the built-in session reaches its model
//!   ([`ModelSettings`]): provider, model id, the NAME of the variable that
//!   holds the key, timeouts. The built-in session runs when a complete
//!   model is configured and something refers to it (see
//!   [`Assembly`](crate::Assembly)).
//! - The built-in session's behaviour is in `secretary.toml` beside this
//!   file, and `<committee>.secretary.toml` there for one committee
//!   ([`senate_speaker::secretary`] has the layers and the reloading).
//! - `[speaker.external_bots]` sets the default-off external bot policy.
//!   Other legacy `[speaker]` and `[secretary]` settings are refused.
//! - `[work]` gives the built-in session hands ([`WorkSection`]): a runner
//!   and a forge. It needs `[model]`. Work rules in `secretary.toml` default to
//!   the runner's `allowed_repos`.
//!
//! ```toml
//! [model]
//! provider = "anthropic"
//! model = "claude-sonnet-4-5"
//! api_key_env = "ANTHROPIC_API_KEY"   # the variable's NAME, never the key
//! deadline_secs = 45
//! triage_deadline_secs = 30
//! token_budget = 80000
//! ```
//!
//! An OpenAI-compatible gateway is reached by `base_url`, spoken to in
//! Chat Completions unless `wire = "responses"` says it serves OpenAI's
//! `v1/responses` (as some OpenAI-compatible gateways do):
//!
//! ```toml
//! [model]
//! base_url = "https://gateway.example.com/v1"
//! model = "gpt-6.1"
//! api_key_env = "GATEWAY_API_KEY"
//! wire = "responses"
//! ```
//!
//! Any other top-level section is left for a private layer to read from
//! [`ServerConfig::extra`]; the `senated` binary warns about it.
//!
//! # The built-in session's configuration on a machine
//!
//! `senated --machine` keeps it in the Senate home: `secretary.toml` and
//! `<committee>.secretary.toml` in `~/.senate/`, `[model]` (and, for
//! compatibility, `[secretary]` / `[speaker]`) in `senate.toml`. Load it
//! with [`load_secretary_home`] and hand it to
//! [`Assembly::secretary`](crate::Assembly::secretary):
//!
//! ```no_run
//! # fn f(home: &std::path::Path, data_dir: &std::path::Path) -> Result<(), senated::SenatedConfigError> {
//! let secretary = std::sync::Arc::new(senated::config::load_secretary_home(home, data_dir)?);
//! // Assembly::new(config).secretary(secretary) …
//! # let _ = secretary; Ok(()) }
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;

use senate_core::Locale;
use senate_server::{ConfigError, ServerConfig};
use senate_speaker::{BaseLayer, ModelSettings, SecretaryConfigs, WorkConfig};
use senate_work::{DockerRunner, DockerRunnerConfig, Forge, GhForge, GhForgeConfig, Runner};
use serde::Deserialize;

/// The sections this crate reads; anything else in [`ServerConfig::extra`]
/// belongs to someone else.
pub const KNOWN_SECTIONS: [&str; 6] = [
    "speaker",
    "model",
    "work",
    "chat_gateway",
    "a2a_senators",
    "acp_senators",
];

#[derive(Debug, thiserror::Error)]
pub enum SenatedConfigError {
    #[error(transparent)]
    Server(#[from] ConfigError),
    #[error("[{section}]: {source}")]
    Section {
        section: &'static str,
        #[source]
        source: toml::de::Error,
    },
    #[error("[{0}] must be a table")]
    NotATable(&'static str),
    #[error(
        "[work] needs the built-in session: configure its model in [model] (only the built-in session runs work)"
    )]
    WorkWithoutSpeaker,
    #[error("{0}")]
    Secretary(String),
    #[error("managed senators: {0}")]
    Managed(String),
    #[error("reading {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// `[work]`: what does the Speaker's coding work.
///
/// ```toml
/// [work.runner]
/// image = "senate-runner:latest"
/// work_root = "/var/lib/senate/runs"
/// allowed_repos = ["example/project"]
///
/// [work.forge]
/// kind = "github"
/// token_file = "/run/secrets/github-token"
/// repos = ["example/project"]
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WorkSection {
    pub runner: DockerRunnerConfig,
    #[serde(default)]
    pub forge: Option<ForgeSection>,
}

/// `[work.forge]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ForgeSection {
    /// GitHub through `gh`.
    Github(GhForgeConfig),
    /// No forge: the pushed branch is the deliverable.
    None,
}

impl WorkSection {
    /// The runner and the forge this section names. `None` for the forge:
    /// the branch is the deliverable.
    pub fn hands(&self) -> (Arc<dyn Runner>, Option<Arc<dyn Forge>>) {
        let runner: Arc<dyn Runner> = Arc::new(DockerRunner::new(self.runner.clone()));
        let forge: Option<Arc<dyn Forge>> = match &self.forge {
            Some(ForgeSection::Github(config)) => Some(Arc::new(GhForge::new(config.clone()))),
            Some(ForgeSection::None) | None => None,
        };
        (runner, forge)
    }
}

/// Everything `senated.toml` says.
///
/// `[model]` stays in [`ServerConfig::extra`] (checked at load,
/// [`SenatedConfig::model`]); the built-in session's own files are read
/// beside the configuration file ([`SenatedConfig::secretary_base`],
/// [`secretary_dir`]).
#[derive(Clone)]
pub struct SenatedConfig {
    pub managed: senate_machine::managed::Config,
    pub server: ServerConfig,
    /// `[work]`; `None`: the built-in session does no coding work.
    pub work: Option<WorkSection>,
}

/// The regular Senate routes authorize every seat operation as its owner.
pub(crate) fn seat_owner(
    seat: &senate_machine::managed::Seat,
    roster: &senate_core::RosterConfig,
) -> Result<senate_core::Name, String> {
    if roster
        .principals
        .iter()
        .any(|p| &p.handle == seat.name.name())
    {
        return Err(format!("{} is already a principal", seat.name));
    }
    let owner = roster
        .agents
        .iter()
        .find(|agent| agent.name == seat.name)
        .and_then(|agent| agent.owner.as_ref())
        .or(match roster.principals.as_slice() {
            [only] => Some(&only.handle),
            _ => None,
        })
        .ok_or_else(|| format!("declare the owner of {} in roster.agents", seat.name))?;
    let principal = roster
        .principals
        .iter()
        .find(|p| &p.handle == owner)
        .ok_or_else(|| format!("the owner of {} is missing from the roster", seat.name))?;
    if principal
        .committees
        .as_ref()
        .is_some_and(|allowed| !allowed.contains(&seat.committee))
    {
        return Err(format!(
            "{} cannot sit in {} under owner {owner}",
            seat.name, seat.committee
        ));
    }
    Ok(owner.clone())
}

impl SenatedConfig {
    /// Read, parse and validate a config file.
    pub fn load(path: &Path) -> Result<Self, SenatedConfigError> {
        let mut config = Self::from_server(ServerConfig::load(path)?)?;
        config.managed.resolve_paths(path);
        Ok(config)
    }

    /// Parse and validate config text.
    pub fn from_toml_str(text: &str) -> Result<Self, SenatedConfigError> {
        Self::from_server(ServerConfig::from_toml_str(text)?)
    }

    /// Read `[model]`, `[work]`, and managed senators out of a server config's
    /// other sections.
    pub fn from_server(server: ServerConfig) -> Result<Self, SenatedConfigError> {
        let work: Option<WorkSection> = server
            .extra
            .get("work")
            .cloned()
            .map(|value| {
                value
                    .try_into()
                    .map_err(|source| SenatedConfigError::Section {
                        section: "work",
                        source,
                    })
            })
            .transpose()?;
        // Validate the main-file model and external bot policy.
        BaseLayer::of_main_table(&server.extra, &server.data_dir, server.locale)
            .map_err(SenatedConfigError::Secretary)?;
        if work.is_some() && !server.extra.contains_key("model") {
            return Err(SenatedConfigError::WorkWithoutSpeaker);
        }
        let managed: senate_machine::managed::Config = toml::Value::Table(server.extra.clone())
            .try_into()
            .map_err(|source| SenatedConfigError::Section {
                section: "managed senators",
                source,
            })?;
        managed.validate().map_err(SenatedConfigError::Managed)?;
        // An embedding may supply its roster when assembling the server.
        if !server.roster.principals.is_empty() {
            for seat in managed.seats() {
                seat_owner(seat, &server.roster).map_err(SenatedConfigError::Managed)?;
            }
        }
        Ok(Self {
            managed,
            server,
            work,
        })
    }

    /// `[model]`, when the configuration has one (checked at load).
    pub fn model(&self) -> Option<ModelSettings> {
        self.server
            .extra
            .get("model")
            .and_then(|m| m.clone().try_into().ok())
    }

    /// What this configuration says for the built-in session: the layer
    /// under its files ([`BaseLayer`]). `main_file` names this
    /// configuration in what is shown.
    pub fn secretary_base(&self, main_file: Option<&Path>) -> BaseLayer {
        // Already validated in from_server. If an embedding later replaces
        // the table with invalid values, fall back to disabled defaults.
        let mut base = BaseLayer::of_main_table(
            &self.server.extra,
            &self.server.data_dir,
            self.server.locale,
        )
        .unwrap_or_else(|_| BaseLayer::new(&self.server.data_dir, self.server.locale));
        if let Some(work) = &self.work {
            // The rules for work default to the runner's repositories.
            let rules = WorkConfig::new(work.runner.allowed_repos.clone());
            if let Ok(table) = toml::Table::try_from(&rules) {
                base.deployment
                    .insert("work".into(), toml::Value::Table(table));
            }
        }
        if let Some(file) = main_file {
            base = base.with_main_file(file);
        }
        base
    }

    /// Top-level sections neither the server nor this crate reads: a private
    /// layer's, or a typo.
    pub fn other_sections(&self) -> Vec<&str> {
        self.server
            .extra
            .keys()
            .map(String::as_str)
            .filter(|key| !KNOWN_SECTIONS.contains(key))
            .collect()
    }
}

/// Where `secretary.toml` sits for `senated --config <file>`: beside it.
pub fn secretary_dir(config_file: &Path) -> PathBuf {
    match config_file.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// The built-in session's configuration for `senated --config <file>`:
/// `secretary.toml` beside `file`, over what `config` (read from `file`)
/// says.
pub fn load_secretary(config: &SenatedConfig, file: &Path) -> SecretaryConfigs {
    SecretaryConfigs::new(Some(secretary_dir(file)), config.secretary_base(Some(file)))
}

/// The built-in session's configuration on a developer machine
/// (`senated --machine`): `secretary.toml` and `<committee>.secretary.toml`
/// in the Senate home `home`, over `senate.toml`'s `[model]` (and, read
/// for compatibility, its `[secretary]` or `[speaker]` table) and its
/// `locale`; the model's workspaces under `data_dir` (the hosted Senate's).
/// No `senate.toml`, or none of these in it, is valid: the defaults.
pub fn load_secretary_home(
    home: &Path,
    data_dir: &Path,
) -> Result<SecretaryConfigs, SenatedConfigError> {
    let main = home.join("senate.toml");
    let table: toml::Table = match std::fs::read_to_string(&main) {
        Ok(text) => toml::from_str(&text)
            .map_err(|e| SenatedConfigError::Secretary(format!("{}: {e}", main.display())))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(source) => return Err(SenatedConfigError::Read { path: main, source }),
    };
    let locale = table
        .get("locale")
        .and_then(|v| v.as_str())
        .and_then(|l| l.parse::<Locale>().ok())
        .unwrap_or_default();
    let base = BaseLayer::of_main_table(&table, data_dir, locale)
        .map_err(|e| SenatedConfigError::Secretary(format!("{}: {e}", main.display())))?
        .with_main_file(&main);
    Ok(SecretaryConfigs::new(Some(home.to_path_buf()), base))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(extra: &str) -> Result<SenatedConfig, SenatedConfigError> {
        SenatedConfig::from_toml_str(&format!(
            r#"
listen = "127.0.0.1:0"
database_url = "memory:"
data_dir = "/var/lib/senate"
locale = "zh"

[[roster.principals]]
handle = "alice"

[[tokens]]
person = "alice"
token = "t"
{extra}
"#
        ))
    }

    /// The example config's commented-out sections, uncommented: `# key =`
    /// and `# [section]` lines become settings, `# # …` lines (comments
    /// inside the comment) are dropped.
    fn uncommented(example: &str, from: &str) -> String {
        let start = example.find(from).expect("the section in the example");
        example[start..]
            .lines()
            .filter(|l| !l.starts_with("# #"))
            .map(|l| l.strip_prefix("# ").unwrap_or(l.trim_start_matches('#')))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_example_config_and_its_optional_sections_parse() {
        const EXAMPLE: &str = include_str!("../../../config/senated.example.toml");
        let example = EXAMPLE.replace("\r\n", "\n");
        let plain = SenatedConfig::from_toml_str(&example).expect("the example as shipped");
        assert!(plain.model().is_none(), "no model unless [model] is set");
        assert!(plain.other_sections().is_empty());

        // `[model]` and `[work]` uncommented together with the roster's optional keys.
        let model_start = example.find("# [model]").expect("a [model] example");
        let model_end = model_start
            + example[model_start..]
                .find("\n# ----")
                .expect("the section ends");
        let roster_start = example.find("# [roster]\n").expect("a [roster] example");
        let roster_end = roster_start
            + example[roster_start..]
                .find("\n\n")
                .expect("the block ends");
        let work_start = example
            .find("# [work.runner]")
            .expect("a [work.runner] example");
        let full = format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            &example[..roster_start],
            uncommented(&example[..roster_end], "# [roster]"),
            &example[roster_end..model_start],
            uncommented(&example[..model_end], "# [model]"),
            &example[model_end..work_start],
            uncommented(&example, "# [work.runner]"),
        );
        let s = SenatedConfig::from_toml_str(&full).expect("the example, uncommented");
        let model = s.model().expect("[model]");
        assert_eq!(model.api_key_env.as_deref(), Some("ANTHROPIC_API_KEY"));
        let roster = s.server.roster().unwrap();
        assert!(roster.speaker().is_some());
        let work = s.work.expect("[work]");
        assert_eq!(work.runner.image, "senate-runner:latest");
        assert!(matches!(work.forge, Some(ForgeSection::Github(_))));
        assert!(work.hands().1.is_some());
    }

    #[test]
    fn no_sections_serve_the_log_alone() {
        let s = config("").unwrap();
        assert!(s.model().is_none());
        assert!(s.work.is_none());
    }

    #[test]
    fn external_bot_policy_reaches_the_committee_without_reviving_legacy_keys() {
        let settings = config(
            r#"
[speaker.external_bots]
enabled = true
allowed_bot_ids = ["global"]
[speaker.external_bots.committees]
refund = ["local"]
"#,
        )
        .unwrap();
        assert!(settings.other_sections().is_empty());
        let secretary = SecretaryConfigs::new(None, settings.secretary_base(None));
        let refund = "refund".parse().unwrap();
        let other = "other".parse().unwrap();
        let effective = secretary.effective(Some(&refund));
        let bots = &effective.speaker.external_bots;
        assert!(bots.allows(&refund, "local"));
        assert!(!bots.allows(&other, "local"));
        assert!(bots.allows(&other, "global"));
        assert_eq!((bots.max_bot_hops, bots.cooldown_secs), (2, 15));
        assert!(config("[speaker.external_bots]\nenable = true").is_err());
        assert!(config("[speaker]\nmode = 'agent'\n[speaker.external_bots]").is_err());
    }

    #[test]
    fn removed_speaker_and_secretary_sections_are_refused() {
        for section in ["speaker", "secretary"] {
            let err = config(&format!("[{section}]\nanswer_fallback_secs = 30\n"))
                .err()
                .expect("removed section must not be silently ignored");
            let msg = err.to_string();
            assert!(msg.contains(&format!("[{section}]")), "{msg}");
            assert!(msg.contains("[model]"), "{msg}");
            assert!(msg.contains("secretary.toml"), "{msg}");
        }
    }

    #[test]
    fn a_work_section_gives_the_speaker_hands() {
        let s = config(
            "[model]\n\
             [work.runner]\nimage = \"senate-runner:latest\"\nwork_root = \"/runs\"\n\
             allowed_repos = [\"o/r\"]\n\
             [work.forge]\nkind = \"github\"\ntoken_file = \"/run/secrets/gh\"\nrepos = [\"o/r\"]\n",
        )
        .unwrap();
        let work = s.work.clone().unwrap();
        assert!(
            matches!(&work.forge, Some(ForgeSection::Github(gh)) if gh.allowed_repos.allows("o/r"))
        );
        // The secretary base defaults work rules to the runner's repos.
        let base = s.secretary_base(None);
        assert!(base.deployment.contains_key("work"));

        let none = config(
            "[model]\n\
             [work.runner]\nimage = \"i\"\nwork_root = \"/runs\"\n[work.forge]\nkind = \"none\"\n",
        )
        .unwrap();
        assert!(none.work.unwrap().hands().1.is_none());

        assert!(matches!(
            config("[work.runner]\nimage = \"i\"\nwork_root = \"/r\"\n"),
            Err(SenatedConfigError::WorkWithoutSpeaker)
        ));
    }

    #[test]
    fn a_private_layers_section_is_kept_for_it() {
        let s = config("[model]\n[chat]\nendpoint = \"unix:///run/chat.sock\"\n").unwrap();
        assert_eq!(s.other_sections(), ["chat"]);
        assert!(s.server.extra["chat"].get("endpoint").is_some());
    }
}
