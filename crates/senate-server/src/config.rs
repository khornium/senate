//! `senate-server.toml`. Every key is documented in this crate's
//! `config/senate-server.example.toml`; `senated` reads the same keys at the
//! top level of its own file (`config/senated.example.toml` at the
//! repository root).
//!
//! Two separate things are configured about people. The **roster**
//! (`[roster]`, a [`RosterConfig`]) says who exists: handles, names,
//! accounts on outside platforms, optionally agents seated from the start
//! and the agent named Speaker. The **tokens** (`[[tokens]]`) say
//! how a bearer token maps to one of those people. The first is the default
//! roster source, the second the default [`Authenticate`](crate::Authenticate);
//! a private layer replaces either without the other.
//!
//! Unknown top-level keys are not errors: sections other crates own (a
//! gateway's, the Speaker's) are kept in [`ServerConfig::extra`] for the
//! binary to hand on.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use senate_core::api::SSE_PING_SECS;
use senate_core::{
    CommitteeId, CommitteeSeatPolicy, DEFAULT_SENATE_NAME, Locale, Name, Roster, RosterConfig,
    SeatDutyPolicy, SenatePath, SenatorName,
};
use serde::Deserialize;

/// Server-wide and per-committee seat admission & duplicate-duty policy
/// (`[seat_policy]` in `senated.toml`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct SeatPolicyConfig {
    /// Default policy applied to every committee unless overridden.
    #[serde(flatten)]
    pub default: CommitteeSeatPolicy,
    /// Per-committee static overrides (`[seat_policy.committees.<id>]`).
    #[serde(default)]
    pub committees: std::collections::BTreeMap<CommitteeId, CommitteeSeatPolicy>,
}

impl SeatPolicyConfig {
    /// Static default policy for `committee` (per-committee config overlaid on
    /// top of server default).
    pub fn for_committee(&self, committee: &CommitteeId) -> CommitteeSeatPolicy {
        let base = self.default.normalized();
        match self.committees.get(committee) {
            Some(specific) => specific.merge_over(&base),
            None => base,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("parsing config: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid config: {0}")]
    Invalid(String),
}

#[derive(Clone, Deserialize)]
pub struct ServerConfig {
    #[serde(flatten)]
    pub triggers: senate_core::trigger::Config,
    /// This Senate's name: a slug that is not an address keyword. Absent:
    /// `senate` ([`DEFAULT_SENATE_NAME`]), so a configuration written
    /// before Senates had names still starts.
    #[serde(default)]
    pub name: Option<Name>,
    /// The path of the Senate above, when this Senate has one and knows it.
    #[serde(default)]
    pub parent: Option<SenatePath>,
    /// Address the HTTP API binds, e.g. `"0.0.0.0:7878"` or `"127.0.0.1:0"`.
    pub listen: String,
    /// `"memory:"` or `"sqlite:<path>"`.
    pub database_url: String,
    /// The language text for people is rendered in where the server renders
    /// any (see [`ServerHub::locale`](crate::ServerHub::locale)). Defaults to
    /// [`Locale::default`].
    #[serde(default)]
    pub locale: Locale,
    /// Whether an agent's seat declares a duty ([`SeatDutyPolicy`]): `off`
    /// (the default) asks for none, `warn` reminds a seat without one and
    /// keeps the Speaker from routing unaddressed questions to it,
    /// `require` also refuses a new agent seat without a sound duty and the
    /// clearing of an active one. Told to every client by `/v1/me`.
    #[serde(default, skip_serializing_if = "SeatDutyPolicy::is_off")]
    pub seat_duty_policy: SeatDutyPolicy,
    /// Seat admission & duplicate-duty policy (`[seat_policy]` and
    /// `[seat_policy.committees.<id>]`). Runtime overrides written through
    /// `PUT /v1/committees/{committee}/seat-policy` take precedence per committee.
    #[serde(default)]
    pub seat_policy: SeatPolicyConfig,
    /// Senate owners (administrators) authorized to govern committee seats and
    /// seat policies across this Senate (in addition to the Speaker in person
    /// and each committee's own owners). Private layers such as `commons` pass
    /// their admin handles here.
    #[serde(default)]
    pub owners: Vec<Name>,
    /// Where server-side components keep local state (the Speaker's
    /// workspaces live under `<data_dir>/speaker/`).
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    /// SSE keepalive interval. Defaults to [`SSE_PING_SECS`]; tests shorten it.
    #[serde(default = "default_ping_secs")]
    pub sse_ping_secs: u64,
    /// How long an open stream counts as a connected agent without a fresh
    /// heartbeat. Defaults to [`DEFAULT_PRESENCE_GRACE_SECS`]; tests shorten it.
    #[serde(default = "default_presence_grace_secs")]
    pub presence_grace_secs: u64,
    /// Seconds without a heartbeat before an `online` agent is
    /// `disconnected`. Defaults to
    /// [`PRESENCE_DISCONNECTED_SECS`](senate_core::continuity::PRESENCE_DISCONNECTED_SECS)
    /// (120); tests shorten it.
    #[serde(default = "default_presence_disconnected_secs")]
    pub presence_disconnected_secs: u64,
    /// Seconds without a heartbeat before an agent's lease expires and it is
    /// `absent`. Defaults to [`LEASE_SECS`](senate_core::continuity::LEASE_SECS)
    /// (900); must exceed `presence_disconnected_secs`.
    #[serde(default = "default_lease_secs")]
    pub lease_secs: u64,
    /// The people this Senate knows, optionally the agents already seated
    /// (each with its person), and the agent named Speaker.
    #[serde(default)]
    pub roster: RosterConfig,
    /// Bearer tokens, each naming a person in the roster.
    #[serde(default)]
    pub tokens: Vec<TokenConfig>,
    /// The obligation watchdog (`[watchdog]`): notes stalled task threads.
    #[serde(default)]
    pub watchdog: WatchdogConfig,
    /// Every other top-level key, e.g. a gateway's or the Speaker's section.
    #[serde(flatten)]
    pub extra: toml::Table,
}

/// `[watchdog]`: the server's proactive check on task-thread obligations
/// ([`crate::watchdog`]). It only ever writes a note in a stalled thread;
/// it never archives, cancels or retries anything.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WatchdogConfig {
    pub enabled: bool,
    /// Seconds between checks; at least 1.
    pub check_interval_secs: u64,
    /// Grace after a recipient is unseated or away, unanswered.
    pub orphan_grace_secs: u64,
    /// How long a released request may go without any status or answer
    /// from a recipient.
    pub request_silent_secs: u64,
    /// How long delivered work may await acceptance untouched.
    pub stale_acceptance_secs: u64,
    /// How long an action may stay `started` with no verified `completed`
    /// or `failed` receipt.
    pub action_started_secs: u64,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            check_interval_secs: 60,
            orphan_grace_secs: 120,
            request_silent_secs: 1_800,
            stale_acceptance_secs: 86_400,
            action_started_secs: 3_600,
        }
    }
}

impl WatchdogConfig {
    /// The interval between checks, never shorter than one second.
    pub fn check_interval(&self) -> Duration {
        Duration::from_secs(self.check_interval_secs.max(1))
    }
}

/// One `[[tokens]]` entry: a bearer token and the person it names. Exactly
/// one of `token` / `token_sha256` is set.
#[derive(Clone, Deserialize)]
pub struct TokenConfig {
    pub person: Name,
    /// Plaintext bearer token. Dev only: prefer `token_sha256` anywhere real.
    #[serde(default)]
    pub token: Option<String>,
    /// Lowercase or uppercase hex SHA-256 of the bearer token.
    #[serde(default)]
    pub token_sha256: Option<String>,
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("data")
}

fn default_ping_secs() -> u64 {
    SSE_PING_SECS
}

/// The default `presence_grace_secs`: two and a half of the bridge's 60 s
/// heartbeat intervals, so one late or lost heartbeat does not flap presence.
pub const DEFAULT_PRESENCE_GRACE_SECS: u64 = 150;

fn default_presence_grace_secs() -> u64 {
    DEFAULT_PRESENCE_GRACE_SECS
}

fn default_presence_disconnected_secs() -> u64 {
    senate_core::continuity::PRESENCE_DISCONNECTED_SECS
}

fn default_lease_secs() -> u64 {
    senate_core::continuity::LEASE_SECS
}

impl ServerConfig {
    /// Read, parse and validate a config file.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let mut config = Self::from_toml_str(&text)?;
        config.triggers.resolve_secret_files(path);
        Ok(config)
    }

    /// Parse and validate config text.
    pub fn from_toml_str(text: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(text).map_err(|error: toml::de::Error| {
            // TOML errors retain the entire input for Debug and quote a
            // source line in Display. Keep the location and reason only.
            let line = error
                .span()
                .and_then(|span| text.get(..span.start))
                .map(|prefix| prefix.bytes().filter(|&b| b == b'\n').count() + 1);
            let reason = redact_url(error.message());
            let message = match line {
                Some(line) => format!("line {line}: {reason}"),
                None => reason,
            };
            ConfigError::Parse(serde::de::Error::custom(message))
        })?;
        config.validate()?;
        Ok(config)
    }

    /// A config for tests and embedding: `memory:` store, ephemeral port,
    /// the given roster and tokens.
    pub fn new(roster: RosterConfig, tokens: Vec<TokenConfig>) -> Self {
        Self {
            triggers: Default::default(),
            name: None,
            parent: None,
            listen: "127.0.0.1:0".into(),
            database_url: senate_log::MEMORY_URL.into(),
            locale: Locale::default(),
            seat_duty_policy: SeatDutyPolicy::default(),
            seat_policy: SeatPolicyConfig::default(),
            owners: Vec::new(),
            data_dir: default_data_dir(),
            sse_ping_secs: SSE_PING_SECS,
            presence_grace_secs: DEFAULT_PRESENCE_GRACE_SECS,
            presence_disconnected_secs: default_presence_disconnected_secs(),
            lease_secs: default_lease_secs(),
            roster,
            tokens,
            watchdog: WatchdogConfig::default(),
            extra: toml::Table::new(),
        }
    }

    /// The checks on the timing keys alone: what a server built with its own
    /// authentication and roster still reads from the configuration.
    pub fn validate_intervals(&self) -> Result<(), ConfigError> {
        if self.sse_ping_secs == 0 {
            return Err(ConfigError::Invalid(
                "sse_ping_secs must be at least 1".into(),
            ));
        }
        if self.presence_grace_secs == 0 {
            return Err(ConfigError::Invalid(
                "presence_grace_secs must be at least 1".into(),
            ));
        }
        if self.presence_disconnected_secs == 0 {
            return Err(ConfigError::Invalid(
                "presence_disconnected_secs must be at least 1".into(),
            ));
        }
        if self.lease_secs <= self.presence_disconnected_secs {
            return Err(ConfigError::Invalid(format!(
                "lease_secs ({}) must exceed presence_disconnected_secs ({})",
                self.lease_secs, self.presence_disconnected_secs
            )));
        }
        Ok(())
    }

    /// This Senate's name: `name`, or [`DEFAULT_SENATE_NAME`].
    pub fn senate_name(&self) -> Name {
        self.name.clone().unwrap_or_else(|| {
            Name::new(DEFAULT_SENATE_NAME).unwrap_or_else(|_| unreachable!("a valid name"))
        })
    }

    /// Every check: the timing keys, the Senate's name, the roster's rules,
    /// and that each token names a person in the roster.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.triggers
            .validate(self.locale)
            .map_err(ConfigError::Invalid)?;
        self.validate_intervals()?;
        senate_core::check_not_keyword(self.senate_name().as_str(), "a Senate")
            .map_err(|e| ConfigError::Invalid(e.to_string()))?;
        let roster = self.roster()?;
        for token in &self.tokens {
            token.digest()?;
            if roster.principal(&token.person).is_none() {
                return Err(ConfigError::Invalid(format!(
                    "a token names {}, who is not in the roster",
                    token.person
                )));
            }
        }
        Ok(())
    }

    /// The configured roster, with the roster's own rules applied (people
    /// listed once, each agent run by one listed person, one name for one
    /// senator) and the Speaker read against `parent` (see
    /// [`ServerConfig::roster_with`]). A Speaker named like the built-in
    /// session's default name (`secretary`) is taken to be the built-in
    /// session: whether it runs is the daemon's to say, at start.
    pub fn roster(&self) -> Result<Roster, ConfigError> {
        let default = crate::office::default_built_in_name();
        let assumed = self
            .roster
            .speaker
            .as_ref()
            .filter(|s| s.id.senate().is_none() && s.id.name() == &default)
            .map(|_| default);
        self.roster_with(assumed)
    }

    /// The configured roster as it runs beside the built-in session
    /// `built_in` (`None`: it does not run): the Speaker read against
    /// `parent` (a Senate path must be the parent's; a bare name is the
    /// parent's senator when there is a parent), and the built-in session
    /// seated, the Speaker when nothing names one.
    pub fn roster_with(&self, built_in: Option<SenatorName>) -> Result<Roster, ConfigError> {
        crate::office::settle(
            self.roster.clone(),
            self.parent.as_ref(),
            built_in,
            self.locale,
        )
        .map(|(roster, _)| roster)
        .map_err(|e| match e {
            ConfigError::Invalid(message) => ConfigError::Invalid(format!("roster: {message}")),
            other => other,
        })
    }

    pub fn sse_ping_interval(&self) -> Duration {
        Duration::from_secs(self.sse_ping_secs)
    }

    pub fn presence_grace(&self) -> Duration {
        Duration::from_secs(self.presence_grace_secs)
    }

    pub(crate) fn lease_timing(&self) -> crate::actors::lease::LeaseTiming {
        crate::actors::lease::LeaseTiming {
            disconnected: Duration::from_secs(self.presence_disconnected_secs),
            lease: Duration::from_secs(self.lease_secs),
        }
    }
}

impl TokenConfig {
    /// A plaintext token naming `person`.
    pub fn with_token(person: Name, token: impl Into<String>) -> Self {
        Self {
            person,
            token: Some(token.into()),
            token_sha256: None,
        }
    }

    /// The SHA-256 of this token, from whichever form is configured.
    pub(crate) fn digest(&self) -> Result<[u8; 32], ConfigError> {
        match (&self.token, &self.token_sha256) {
            (Some(token), None) if !token.is_empty() => Ok(crate::auth::sha256(token)),
            (None, Some(hex_digest)) => {
                let bytes = hex::decode(hex_digest.trim()).map_err(|e| {
                    ConfigError::Invalid(format!(
                        "token for {}: token_sha256 is not hex: {e}",
                        self.person
                    ))
                })?;
                bytes.try_into().map_err(|_| {
                    ConfigError::Invalid(format!(
                        "token for {}: token_sha256 must be 32 bytes (64 hex chars)",
                        self.person
                    ))
                })
            }
            (Some(_), None) => Err(ConfigError::Invalid(format!(
                "token for {}: token is empty",
                self.person
            ))),
            _ => Err(ConfigError::Invalid(format!(
                "token for {}: set exactly one of token or token_sha256",
                self.person
            ))),
        }
    }
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("listen", &self.listen)
            .field("database_url", &redact_url(&self.database_url))
            .field("data_dir", &self.data_dir)
            .field("sse_ping_secs", &self.sse_ping_secs)
            .field("presence_grace_secs", &self.presence_grace_secs)
            .field(
                "presence_disconnected_secs",
                &self.presence_disconnected_secs,
            )
            .field("lease_secs", &self.lease_secs)
            .field("locale", &self.locale)
            .field("seat_duty_policy", &self.seat_duty_policy)
            .field("seat_policy", &self.seat_policy)
            .field("owners", &self.owners)
            .field("roster", &self.roster)
            .field("tokens", &self.tokens)
            .field("watchdog", &self.watchdog)
            .field("extra", &self.extra.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl fmt::Debug for TokenConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenConfig")
            .field("person", &self.person)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field(
                "token_sha256",
                &self.token_sha256.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Omit the entire query and fragment (which may hold credentials)
/// and hide the password in a URL's user info:
/// `scheme://user:secret@host/path` → `scheme://user:***@host/path`.
pub fn redact_url(url: &str) -> String {
    let url = url.split_once(['?', '#']).map_or(url, |(base, _)| base);
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let Some((userinfo, host)) = rest.rsplit_once('@') else {
        return url.to_string();
    };
    match userinfo.split_once(':') {
        Some((user, _)) => format!("{scheme}://{user}:***@{host}"),
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const EXAMPLE: &str = include_str!("../config/senate-server.example.toml");

    fn name(s: &str) -> Name {
        Name::new(s).unwrap()
    }

    #[test]
    fn example_config_parses_and_keeps_extra_sections() {
        let config = ServerConfig::from_toml_str(EXAMPLE).unwrap();
        assert_eq!(config.tokens.len(), 2);
        let roster = config.roster().unwrap();
        let alice = roster.resolve("Alice").unwrap();
        assert_eq!(alice.handle.as_str(), "alice");
        assert_eq!(alice.account_ids("chat").collect::<Vec<_>>(), ["u_alice"]);
        assert!(roster.principal(&name("bob")).is_some());
        assert_eq!(roster.agents().len(), 1, "claude is seated from the start");
        let claude: senate_core::SenatorName = "claude".parse().unwrap();
        assert_eq!(roster.owner_of(&claude), Some(&name("alice")));
        assert_eq!(roster.named_speaker(), None);
        assert_eq!(config.senate_name().as_str(), DEFAULT_SENATE_NAME);
        assert_eq!(config.parent, None);
        assert_eq!(config.sse_ping_secs, SSE_PING_SECS);
        assert_eq!(config.presence_grace(), Duration::from_secs(150));
        assert_eq!(config.locale, Locale::default());
        assert!(config.extra.contains_key("gateway"));
    }

    #[test]
    fn the_locale_the_senate_name_and_the_speaker_come_from_config() {
        let config = ServerConfig::from_toml_str(
            r#"
            name = "north-desk"
            parent = "acme"
            listen = "127.0.0.1:0"
            database_url = "memory:"
            locale = "en"

            [roster]
            speaker = "claude"
            agents = [{ name = "claude", owner = "alice" }]

            [[roster.principals]]
            handle = "alice"

            [[roster.principals]]
            handle = "bob"
            "#,
        )
        .unwrap();
        assert_eq!(config.locale, Locale::En);
        assert_eq!(config.senate_name(), name("north-desk"));
        assert_eq!(
            config.parent.as_ref().map(ToString::to_string).as_deref(),
            Some("acme")
        );
        // A bare name in a Senate with a parent is the parent's senator.
        let roster = config.roster().unwrap();
        assert_eq!(roster.named_speaker(), None);
        assert_eq!(
            roster.speaker().map(|s| s.id.to_string()).as_deref(),
            Some("/acme::senator::claude")
        );
        assert_eq!(
            roster.owner_of(&"claude".parse().unwrap()),
            Some(&name("alice"))
        );
        let bad = "listen = 'x'\ndatabase_url = 'memory:'\nlocale = 'fr'";
        assert!(matches!(
            ServerConfig::from_toml_str(bad),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn a_senate_name_that_is_a_keyword_or_not_a_slug_is_refused() {
        let text =
            |senate: &str| format!("name = '{senate}'\nlisten = 'x'\ndatabase_url = 'memory:'");
        for keyword in ["senator", "speaker", "committee", "guest"] {
            assert!(
                matches!(
                    ServerConfig::from_toml_str(&text(keyword)),
                    Err(ConfigError::Invalid(_))
                ),
                "accepted: {keyword}"
            );
        }
        for bad in ["North Desk", "acme/north-desk"] {
            assert!(
                matches!(
                    ServerConfig::from_toml_str(&text(bad)),
                    Err(ConfigError::Parse(_))
                ),
                "accepted: {bad}"
            );
        }
        assert!(ServerConfig::from_toml_str(&text("north-desk")).is_ok());
    }

    #[test]
    fn intervals_must_be_positive() {
        for key in [
            "sse_ping_secs",
            "presence_grace_secs",
            "presence_disconnected_secs",
        ] {
            let text = format!("listen = 'x'\ndatabase_url = 'memory:'\n{key} = 0");
            assert!(
                matches!(
                    ServerConfig::from_toml_str(&text),
                    Err(ConfigError::Invalid(_))
                ),
                "accepted {key} = 0"
            );
        }
        let text = "listen = 'x'\ndatabase_url = 'memory:'\npresence_grace_secs = 2";
        let config = ServerConfig::from_toml_str(text).unwrap();
        assert_eq!(config.presence_grace(), Duration::from_secs(2));
        assert_eq!(config.lease_secs, 900);
        let text = "listen = 'x'\ndatabase_url = 'memory:'\nlease_secs = 120";
        assert!(
            matches!(
                ServerConfig::from_toml_str(text),
                Err(ConfigError::Invalid(_))
            ),
            "the lease must outlast the disconnect"
        );
    }

    #[test]
    fn unknown_sections_are_kept_not_rejected() {
        let config = ServerConfig::from_toml_str(
            r#"
            listen = "127.0.0.1:0"
            database_url = "memory:"

            [gateway]
            addr = "http://127.0.0.1:50051"

            [speaker]
            answer_fallback_secs = 60
            "#,
        )
        .unwrap();
        let gateway = config.extra["gateway"].as_table().unwrap();
        assert_eq!(gateway["addr"].as_str(), Some("http://127.0.0.1:50051"));
        let speaker = config.extra["speaker"].as_table().unwrap();
        assert_eq!(speaker["answer_fallback_secs"].as_integer(), Some(60));
        assert!(!config.extra.contains_key("listen"));
        assert_eq!(config.data_dir, PathBuf::from("data"));
    }

    #[test]
    fn tokens_are_validated() {
        let roster = "[roster]\n[[roster.principals]]\nhandle = \"alice\"\n";
        let bad = [
            // neither
            "[[tokens]]\nperson = \"alice\"",
            // both
            "[[tokens]]\nperson = \"alice\"\ntoken = \"t\"\ntoken_sha256 = \"00\"",
            // not hex
            "[[tokens]]\nperson = \"alice\"\ntoken_sha256 = \"zz\"",
            // wrong length
            "[[tokens]]\nperson = \"alice\"\ntoken_sha256 = \"abcd\"",
            // empty
            "[[tokens]]\nperson = \"alice\"\ntoken = \"\"",
            // a person the roster does not list
            "[[tokens]]\nperson = \"mallory\"\ntoken = \"t\"",
        ];
        for tokens in bad {
            let text =
                format!("listen = \"127.0.0.1:0\"\ndatabase_url = \"memory:\"\n{tokens}\n{roster}");
            assert!(
                matches!(
                    ServerConfig::from_toml_str(&text),
                    Err(ConfigError::Invalid(_))
                ),
                "accepted: {tokens}"
            );
        }
        let bad_name = "listen = \"x\"\ndatabase_url = \"memory:\"\n[[tokens]]\nperson = \"Al/ice\"\ntoken = \"t\"";
        assert!(matches!(
            ServerConfig::from_toml_str(bad_name),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn a_roster_that_breaks_its_rules_is_refused() {
        // A person listed twice; an agent whose person is not listed; one
        // name run by two people; an agent named like a person; a named
        // Speaker nobody runs, with several people listed.
        let alice_and_bob =
            "[[roster.principals]]\nhandle = \"alice\"\n[[roster.principals]]\nhandle = \"bob\"";
        for roster in [
            "[[roster.principals]]\nhandle = \"alice\"\n[[roster.principals]]\nhandle = \"alice\"".to_string(),
            "agents = [{ name = \"copilot\", owner = \"bob\" }]\n[[roster.principals]]\nhandle = \"alice\"".to_string(),
            format!("agents = [{{ name = \"claude\", owner = \"alice\" }}, {{ name = \"claude\", owner = \"bob\" }}]\n{alice_and_bob}"),
            format!("agents = [{{ name = \"bob\", owner = \"alice\" }}]\n{alice_and_bob}"),
            format!("speaker = \"claude\"\n{alice_and_bob}"),
        ] {
            let text = format!("listen = 'x'\ndatabase_url = 'memory:'\n[roster]\n{roster}");
            assert!(
                matches!(
                    ServerConfig::from_toml_str(&text),
                    Err(ConfigError::Invalid(_))
                ),
                "accepted: {roster}"
            );
        }
        // A path inside an agent's name is not a name at all.
        let nested = "listen = 'x'\ndatabase_url = 'memory:'\n[roster]\nagents = [{ name = \"alice/claude\", owner = \"alice\" }]\n[[roster.principals]]\nhandle = \"alice\"";
        assert!(matches!(
            ServerConfig::from_toml_str(nested),
            Err(ConfigError::Parse(_))
        ));
    }

    #[test]
    fn parse_errors_do_not_quote_url_credentials() {
        let text =
            "listen = 'x'\ndatabase_url = 'postgres://user:pw@db/log?password=hidden&token=secret";
        let error = ServerConfig::from_toml_str(text).unwrap_err();
        for shown in [error.to_string(), format!("{error:?}")] {
            assert!(
                !shown.contains("hidden") && !shown.contains("secret") && !shown.contains("pw@")
            );
            assert!(shown.contains("line 2"));
        }
    }

    #[test]
    fn debug_redacts_secrets() {
        let mut config = ServerConfig::new(
            RosterConfig::default(),
            vec![TokenConfig::with_token(name("alice"), "s3cret-token")],
        );
        config.database_url =
            "postgres://senate:pw@db:5432/senate?password=hidden&token=abc@xyz".into();
        assert_eq!(redact_url("sqlite:log?token=secret"), "sqlite:log");
        let debug = format!("{config:?}");
        assert!(!debug.contains("s3cret-token"), "{debug}");
        assert!(!debug.contains(":pw@"), "{debug}");
        assert!(
            !debug.contains("hidden") && !debug.contains("abc@xyz"),
            "{debug}"
        );
        assert!(debug.contains("postgres://senate:***@db:5432/senate"));
    }
}
