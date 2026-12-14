//! External bot seats: a platform bot (another team's assistant in a chat
//! group) given an addressable, accountable, query-only seat on a committee.
//!
//! The bot never becomes a senator. On the wire it stays
//! `guest::<platform>/<bot_id>` ([`Address::Guest`]), so it is never a person
//! and may never change state. What the seat adds is accountability and
//! reach:
//!
//! - an **alias** the Speaker can route a question to (`ibot`),
//! - a **duty** it answers for,
//! - a mandatory human principal (`registered_by`) who answers for it,
//! - a **generation**, bumped on every (re-)registration of the same
//!   `(platform, bot_id)`, so a reply to a call made under an earlier
//!   registration is never attributed to the current one,
//! - an optional expiry and a reply deadline for solicited calls,
//! - explicit enumerated `actions` (none by default: query-only).
//!
//! Changes are [`ExternalBotSeatChange`]s, written only by the server
//! (`from: committee`) as a `note` carrying [`meta::EXTERNAL_BOT_SEAT`]; the
//! [`ExternalBotSeatFold`] ignores the same meta from anyone else.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{Address, CommitteeId, Event, EventId, Guest, Kind, Name, NewEvent, Seq, meta};

/// Longest bot id, in bytes.
pub const MAX_BOT_ID_LEN: usize = 128;
/// Longest duty, in characters.
pub const MAX_BOT_DUTY_CHARS: usize = 280;
/// The reply deadline of a solicited call when the seat sets none.
pub const DEFAULT_BOT_REPLY_TIMEOUT_SECS: u64 = 60;
/// The shortest and longest reply deadline a seat may set.
pub const MIN_BOT_REPLY_TIMEOUT_SECS: u64 = 5;
pub const MAX_BOT_REPLY_TIMEOUT_SECS: u64 = 300;

/// Aliases no external bot seat may take: they name the Speaker, the chair,
/// the committee or everyone.
const RESERVED_ALIASES: [&str; 5] = ["speaker", "chair", "committee", "all", "here"];

/// One external bot's seat on a committee.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalBotSeat {
    /// The platform slug (`feishu`), lowercase.
    pub platform: String,
    /// The platform's id of the bot, as its gateway hands it out.
    pub bot_id: String,
    /// What the committee calls it (`ibot`).
    pub alias: Name,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// What it answers for.
    pub duty: String,
    /// The one platform group it may be called in, when restricted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// The person who answers for it.
    pub registered_by: Name,
    /// Bumped on every registration of the same `(platform, bot_id)`; set by
    /// the server, whatever a request says.
    #[serde(default)]
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// Enumerated action ids it may be asked to perform. Empty: query-only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
    /// How long a solicited call waits for its reply (clamped
    /// [`MIN_BOT_REPLY_TIMEOUT_SECS`]..=[`MAX_BOT_REPLY_TIMEOUT_SECS`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_timeout_secs: Option<u64>,
}

/// Why an [`ExternalBotSeat`] is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExternalBotSeatError {
    #[error("platform must be a lowercase slug: {0:?}")]
    Platform(String),
    #[error(
        "bot id must be 1-{MAX_BOT_ID_LEN} chars with no `/` or whitespace, usable as a guest id: {0:?}"
    )]
    BotId(String),
    #[error("alias `{0}` is reserved")]
    ReservedAlias(String),
    #[error("duty must be 1-{MAX_BOT_DUTY_CHARS} characters")]
    Duty,
    #[error("group id must not be blank")]
    Group,
    #[error("action ids must be non-empty slugs: {0:?}")]
    Action(String),
}

impl ExternalBotSeat {
    /// The bot as an address: `guest::<platform>/<bot_id>`.
    pub fn address(&self) -> Option<Address> {
        Guest::new(&self.platform, &self.bot_id)
            .ok()
            .map(Address::Guest)
    }

    /// Whether `address` is this bot.
    pub fn is(&self, address: &Address) -> bool {
        address
            .as_guest()
            .is_some_and(|g| g.platform() == self.platform && g.id() == self.bot_id)
    }

    /// Active at `now`: not expired.
    pub fn is_active_at(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_none_or(|at| now < at)
    }

    /// Query-only: no enumerated action.
    pub fn is_query_only(&self) -> bool {
        self.actions.is_empty()
    }

    /// The reply deadline of a solicited call, in seconds.
    pub fn effective_timeout_secs(&self) -> u64 {
        self.reply_timeout_secs
            .map_or(DEFAULT_BOT_REPLY_TIMEOUT_SECS, |secs| {
                secs.clamp(MIN_BOT_REPLY_TIMEOUT_SECS, MAX_BOT_REPLY_TIMEOUT_SECS)
            })
    }

    /// The name people see: the display name, else the alias.
    pub fn shown(&self) -> &str {
        self.display_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.alias.as_str())
    }

    /// Whether it may be called in `group_id`.
    pub fn allows_group(&self, group_id: &str) -> bool {
        self.group_id.as_deref().is_none_or(|g| g == group_id)
    }

    /// Check and canonicalize: trim, lowercase the platform, clamp the
    /// timeout, sort and deduplicate the actions. The generation is left as
    /// is (the server sets it).
    pub fn normalized(mut self) -> Result<Self, ExternalBotSeatError> {
        let platform = self.platform.trim().to_ascii_lowercase();
        if Name::new(platform.as_str())
            .ok()
            .is_none_or(|n| !n.is_slug())
        {
            return Err(ExternalBotSeatError::Platform(self.platform));
        }
        self.platform = platform;
        let bot_id = self.bot_id.trim().to_owned();
        if bot_id.is_empty()
            || bot_id.len() > MAX_BOT_ID_LEN
            || bot_id.contains('/')
            || bot_id.chars().any(char::is_whitespace)
            || Guest::new(&self.platform, &bot_id).is_err()
        {
            return Err(ExternalBotSeatError::BotId(self.bot_id));
        }
        self.bot_id = bot_id;
        if is_reserved_alias(&self.alias) {
            return Err(ExternalBotSeatError::ReservedAlias(self.alias.to_string()));
        }
        let duty = self.duty.trim().to_owned();
        if duty.is_empty() || duty.chars().count() > MAX_BOT_DUTY_CHARS {
            return Err(ExternalBotSeatError::Duty);
        }
        self.duty = duty;
        self.display_name = self
            .display_name
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if let Some(group) = &self.group_id {
            let group = group.trim();
            if group.is_empty() {
                return Err(ExternalBotSeatError::Group);
            }
            self.group_id = Some(group.to_owned());
        }
        let mut actions = Vec::with_capacity(self.actions.len());
        for action in &self.actions {
            let id = action.trim().to_ascii_lowercase();
            let valid = !id.is_empty()
                && id.len() <= 64
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
            if !valid {
                return Err(ExternalBotSeatError::Action(action.clone()));
            }
            if !actions.contains(&id) {
                actions.push(id);
            }
        }
        actions.sort();
        self.actions = actions;
        self.reply_timeout_secs = self
            .reply_timeout_secs
            .map(|secs| secs.clamp(MIN_BOT_REPLY_TIMEOUT_SECS, MAX_BOT_REPLY_TIMEOUT_SECS));
        Ok(self)
    }
}

/// Whether `alias` is one no external bot seat may take.
pub fn is_reserved_alias(alias: &Name) -> bool {
    let lower = alias.as_str().to_lowercase();
    RESERVED_ALIASES.contains(&lower.as_str())
}

/// A server-authored change to a committee's external bot seats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "action")]
pub enum ExternalBotSeatChange {
    Register(ExternalBotSeat),
    Unseat {
        platform: String,
        bot_id: String,
        by: Name,
    },
}

impl ExternalBotSeatChange {
    /// The person who made the change.
    pub fn by(&self) -> &Name {
        match self {
            Self::Register(seat) => &seat.registered_by,
            Self::Unseat { by, .. } => by,
        }
    }

    pub fn key(&self) -> (&str, &str) {
        match self {
            Self::Register(seat) => (&seat.platform, &seat.bot_id),
            Self::Unseat {
                platform, bot_id, ..
            } => (platform, bot_id),
        }
    }

    pub fn event(&self, committee: CommitteeId, id: EventId, body: String) -> NewEvent {
        NewEvent::new(committee, Kind::Note, Address::Committee, body)
            .with_id(id)
            .with_meta(
                meta::EXTERNAL_BOT_SEAT,
                serde_json::to_value(self).unwrap_or_default(),
            )
    }

    /// The change `event` records: only the server's own.
    pub fn of(event: &Event) -> Option<Self> {
        if event.from != Address::Committee || event.kind != Kind::Note {
            return None;
        }
        serde_json::from_value(event.meta.get(meta::EXTERNAL_BOT_SEAT)?.clone()).ok()
    }
}

/// A committee's external bot seats, folded from its log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalBotSeatFold {
    /// The latest generation per `(platform, bot_id)`, seated or not.
    generations: BTreeMap<(String, String), u64>,
    /// Seated bots, by `(platform, bot_id)`, with the seq that seated them.
    seated: BTreeMap<(String, String), (Seq, ExternalBotSeat)>,
}

impl ExternalBotSeatFold {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observe(&mut self, event: &Event) {
        let Some(change) = ExternalBotSeatChange::of(event) else {
            return;
        };
        let (platform, bot_id) = change.key();
        let key = (platform.to_owned(), bot_id.to_owned());
        match change {
            ExternalBotSeatChange::Register(seat) => {
                let latest = self.generations.entry(key.clone()).or_default();
                // A forged or replayed lower generation never rolls one back.
                let generation = seat.generation.max(*latest + 1);
                *latest = generation;
                self.seated
                    .insert(key, (event.seq, ExternalBotSeat { generation, ..seat }));
            }
            ExternalBotSeatChange::Unseat { .. } => {
                self.seated.remove(&key);
            }
        }
    }

    /// The generation the next registration of `(platform, bot_id)` gets.
    pub fn next_generation(&self, platform: &str, bot_id: &str) -> u64 {
        self.generations
            .get(&(platform.to_owned(), bot_id.to_owned()))
            .copied()
            .unwrap_or(0)
            + 1
    }

    /// Every seated bot, expired or not.
    pub fn seats(&self) -> impl Iterator<Item = &ExternalBotSeat> {
        self.seated.values().map(|(_, seat)| seat)
    }

    /// The bots seated and active at `now`.
    pub fn active(&self, now: DateTime<Utc>) -> impl Iterator<Item = &ExternalBotSeat> {
        self.seats().filter(move |seat| seat.is_active_at(now))
    }

    /// The seat of `(platform, bot_id)`, expired or not.
    pub fn get(&self, platform: &str, bot_id: &str) -> Option<&ExternalBotSeat> {
        self.seated
            .get(&(platform.to_owned(), bot_id.to_owned()))
            .map(|(_, seat)| seat)
    }

    /// The active seat of `address`, a guest.
    pub fn of_address(&self, address: &Address, now: DateTime<Utc>) -> Option<&ExternalBotSeat> {
        let guest = address.as_guest()?;
        self.get(guest.platform(), guest.id())
            .filter(|seat| seat.is_active_at(now))
    }

    /// The active seat called `alias` (or whose bot id is `alias`).
    pub fn by_alias(&self, alias: &str, now: DateTime<Utc>) -> Option<&ExternalBotSeat> {
        let alias = alias.trim().trim_start_matches('@');
        self.active(now)
            .find(|seat| seat.alias.as_str() == alias)
            .or_else(|| self.active(now).find(|seat| seat.bot_id == alias))
    }

    /// Active seats `registered_by` answers for.
    pub fn count_registered_by(&self, person: &Name, now: DateTime<Utc>) -> usize {
        self.active(now)
            .filter(|seat| &seat.registered_by == person)
            .count()
    }
}

/// The deterministic correlation token of one solicited call: the same
/// call (committee, the chat it serves, the hop, the bot and its seat's
/// generation) always gets the same token, so a retried append is the same
/// call, and a re-registered bot's calls are new ones.
pub fn bot_call_id(
    committee: &CommitteeId,
    chat_seq: Seq,
    hop: u32,
    bot_id: &str,
    generation: u64,
) -> String {
    let key = format!("{committee}\0{chat_seq}\0{hop}\0{bot_id}\0{generation}");
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("bc{:012x}", hash & 0xffff_ffff_ffff)
}

/// The [`meta::BOT_CALL_ID`] an event carries, when it carries a usable one.
pub fn bot_call_id_of(event: &Event) -> Option<&str> {
    event
        .meta
        .get(meta::BOT_CALL_ID)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn committee() -> CommitteeId {
        CommitteeId::new("refund").unwrap()
    }

    fn seat(alias: &str) -> ExternalBotSeat {
        ExternalBotSeat {
            platform: "feishu".into(),
            bot_id: "ou_bot".into(),
            alias: Name::new(alias).unwrap(),
            display_name: None,
            duty: "answers inventory questions".into(),
            group_id: None,
            registered_by: Name::new("wendell").unwrap(),
            generation: 0,
            expires_at: None,
            actions: Vec::new(),
            reply_timeout_secs: None,
        }
    }

    fn at(change: &ExternalBotSeatChange, seq: u64) -> Event {
        change
            .event(committee(), EventId::new(), String::new())
            .into_event(Seq(seq), Utc::now())
    }

    #[test]
    fn a_seat_is_validated_and_normalized() {
        let mut raw = seat("ibot");
        raw.platform = " Feishu ".into();
        raw.bot_id = " ou_bot ".into();
        raw.duty = "  answers  ".into();
        raw.actions = vec!["Lookup".into(), "lookup".into(), "a.b".into()];
        raw.reply_timeout_secs = Some(1);
        let normal = raw.normalized().unwrap();
        assert_eq!(normal.platform, "feishu");
        assert_eq!(normal.bot_id, "ou_bot");
        assert_eq!(normal.duty, "answers");
        assert_eq!(normal.actions, ["a.b", "lookup"]);
        assert_eq!(normal.reply_timeout_secs, Some(5));
        assert_eq!(normal.effective_timeout_secs(), 5);
        assert!(!normal.is_query_only());
        assert_eq!(seat("x").effective_timeout_secs(), 60);
        assert!(seat("x").is_query_only());

        for alias in ["speaker", "chair", "committee", "all", "here"] {
            assert!(matches!(
                seat(alias).normalized(),
                Err(ExternalBotSeatError::ReservedAlias(_))
            ));
        }
        for bad in ["", "a/b", "a b", &"x".repeat(129)] {
            let mut s = seat("ibot");
            s.bot_id = bad.into();
            assert!(
                matches!(s.normalized(), Err(ExternalBotSeatError::BotId(_))),
                "{bad:?}"
            );
        }
        let mut s = seat("ibot");
        s.duty = "x".repeat(281);
        assert_eq!(s.normalized(), Err(ExternalBotSeatError::Duty));
        let mut s = seat("ibot");
        s.platform = "飞书".into();
        assert!(matches!(
            s.normalized(),
            Err(ExternalBotSeatError::Platform(_))
        ));
        let address = seat("ibot").address().unwrap();
        assert_eq!(address.to_string(), "guest::feishu/ou_bot");
        assert!(!address.may_change_state());
    }

    #[test]
    fn the_fold_ignores_forgeries_bumps_generations_and_expires() {
        let mut fold = ExternalBotSeatFold::new();
        let register = ExternalBotSeatChange::Register(seat("ibot"));
        let mut forged = at(&register, 1);
        forged.from = Address::Speaker;
        fold.observe(&forged);
        assert_eq!(fold.seats().count(), 0);

        fold.observe(&at(&register, 2));
        let now = Utc::now();
        assert_eq!(fold.by_alias("ibot", now).unwrap().generation, 1);
        assert_eq!(fold.by_alias("@ou_bot", now).unwrap().generation, 1);
        assert_eq!(fold.next_generation("feishu", "ou_bot"), 2);

        // Re-registering bumps the generation, whatever the change says.
        fold.observe(&at(&register, 3));
        assert_eq!(fold.get("feishu", "ou_bot").unwrap().generation, 2);

        let unseat = ExternalBotSeatChange::Unseat {
            platform: "feishu".into(),
            bot_id: "ou_bot".into(),
            by: Name::new("wendell").unwrap(),
        };
        fold.observe(&at(&unseat, 4));
        assert!(fold.by_alias("ibot", now).is_none());
        // Unseated and back: still a new generation.
        fold.observe(&at(&register, 5));
        assert_eq!(fold.get("feishu", "ou_bot").unwrap().generation, 3);

        let mut expiring = seat("old");
        expiring.bot_id = "ou_old".into();
        expiring.expires_at = Some(now + chrono::Duration::seconds(10));
        fold.observe(&at(&ExternalBotSeatChange::Register(expiring), 6));
        assert!(fold.by_alias("old", now).is_some());
        assert!(
            fold.by_alias("old", now + chrono::Duration::seconds(11))
                .is_none()
        );
        let wendell = Name::new("wendell").unwrap();
        assert_eq!(fold.count_registered_by(&wendell, now), 2);
        assert_eq!(
            fold.count_registered_by(&wendell, now + chrono::Duration::seconds(11)),
            1
        );
    }

    #[test]
    fn call_ids_are_deterministic_per_call_and_generation() {
        let c = committee();
        let a = bot_call_id(&c, Seq(7), 2, "ou_bot", 1);
        assert_eq!(a, bot_call_id(&c, Seq(7), 2, "ou_bot", 1));
        assert_ne!(a, bot_call_id(&c, Seq(7), 2, "ou_bot", 2));
        assert_ne!(a, bot_call_id(&c, Seq(7), 3, "ou_bot", 1));
        assert!(a.starts_with("bc") && a.len() == 14);
    }
}
