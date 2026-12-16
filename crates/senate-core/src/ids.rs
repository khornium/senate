//! Identifiers. Each is a validated newtype serialized as its plain string or
//! number, so the wire stays readable (`"committee": "refund-v2"`, `"seq": 118`).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdError {
    #[error("{kind} must be 1-63 chars of [a-z0-9-], starting with a letter or digit: {value:?}")]
    InvalidSlug { kind: &'static str, value: String },
    #[error(
        "{kind} must be 1-63 bytes of [a-z0-9-] or letters of a script without case (such as 架构师), starting with a letter or digit: {value:?}"
    )]
    InvalidName { kind: &'static str, value: String },
    #[error("event id must be a ULID: {0:?}")]
    InvalidEventId(String),
}

fn valid_slug(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_LEN
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// The longest id or name, in bytes. A CJK letter takes three.
const MAX_LEN: usize = 63;

/// A name: a slug, or a word in a script without case (`架构师`, `前端-1`).
///
/// ASCII is exactly the slug set, so every ASCII name is lowercase as
/// before. Beyond ASCII only letters with no case are taken: CJK, kana,
/// Hangul, Thai, Arabic, Devanagari and the like. That leaves out
/// whitespace, punctuation, symbols, every delimiter of an address or a
/// mention (`[ ] : / @ * \ " ' # ? & · │`), zero-width and control
/// characters, combining marks on their own, non-ASCII digits, and the
/// cased scripts (Latin with accents, Greek, Cyrillic, fullwidth Latin)
/// whose letters pass for ASCII ones (`wеndell` with a Cyrillic `е`). No
/// two names differ only by case, and none starts with `-`, so a name is
/// never read as a command-line flag or a path step.
fn valid_name(s: &str) -> bool {
    let mut chars = s.chars();
    !s.is_empty()
        && s.len() <= MAX_LEN
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || uncased_letter(c))
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || uncased_letter(c))
}

/// A non-ASCII letter of a script without case, and not one of the
/// Hangul fillers, letters that draw nothing.
pub(crate) fn uncased_letter(c: char) -> bool {
    !c.is_ascii()
        && c.is_alphabetic()
        && !c.is_uppercase()
        && !c.is_lowercase()
        && !matches!(
            c,
            '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}' | '\u{3164}' | '\u{FFA0}'
        )
}

macro_rules! slug_id {
    ($(#[$meta:meta])* $name:ident, $kind:literal) => {
        validated_id!($(#[$meta])* $name, $kind, valid_slug, InvalidSlug);
    };
}

macro_rules! validated_id {
    ($(#[$meta:meta])* $name:ident, $kind:literal, $valid:ident, $error:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, IdError> {
                let value = value.into();
                if $valid(&value) {
                    Ok(Self(value))
                } else {
                    Err(IdError::$error { kind: $kind, value })
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl FromStr for $name {
            type Err = IdError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::new(s)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let s = String::deserialize(deserializer)?;
                Self::new(s).map_err(serde::de::Error::custom)
            }
        }
    };
}

slug_id!(
    /// The unit of work, e.g. `refund-v2`: one log, its members, its threads.
    CommitteeId,
    "committee id"
);

validated_id!(
    /// One segment of a [`SenatorName`](crate::SenatorName): a person's
    /// handle (`wendell`), an agent's name (`claude`) or an alias
    /// (`架构师`). A Senate's name is a `Name` too, but one in a
    /// [`SenatePath`](crate::SenatePath) must also be a slug
    /// ([`Name::is_slug`]): it is a directory and a URL segment.
    Name,
    "senator name",
    valid_name,
    InvalidName
);

impl Name {
    /// Only senator addresses may contain workspace alias separators.
    /// Keep person handles, Senate names and other Name inputs unchanged.
    pub(crate) fn senator_segment(value: &str) -> Result<Self, IdError> {
        if value.len() <= MAX_LEN && value.contains('·') && value.split('·').all(valid_name) {
            return Ok(Self(value.to_owned()));
        }
        Self::new(value)
    }

    /// Maximum UTF-8 byte length of a name, including any collision suffix.
    pub const MAX_BYTES: usize = MAX_LEN;

    /// Whether this name is also a slug: `[a-z0-9-]`, as a committee id is.
    pub fn is_slug(&self) -> bool {
        valid_slug(self.as_str())
    }
}

/// Position in one committee's log. Assigned by the committee's single
/// writer, so it is a total order within that committee and starts at 1.
/// `Seq(0)` is the "before everything" cursor.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Seq(pub u64);

impl Seq {
    pub const ZERO: Seq = Seq(0);

    pub fn next(self) -> Seq {
        Seq(self.0 + 1)
    }
}

impl fmt::Display for Seq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for Seq {
    type Err = std::num::ParseIntError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse().map(Seq)
    }
}

/// Writer-chosen idempotency key for one event. A retry of an append carries
/// the same id, and the log answers with the event already stored rather than
/// a second copy.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventId(ulid::Ulid);

impl EventId {
    pub fn new() -> Self {
        Self(ulid::Ulid::new())
    }

    /// A deterministic id: the ULID whose time part is `ts_ms` and whose
    /// random part is a stable hash of `key`. Two writers that derive an id
    /// from the same facts get the same id, so the log stores the event once.
    /// The time part, in milliseconds since the epoch.
    pub fn timestamp_ms(&self) -> u64 {
        self.0.timestamp_ms()
    }

    pub fn derived(ts_ms: u64, key: &str) -> Self {
        // FNV-1a, twice with different offsets: stable across builds and
        // platforms, unlike `std`'s hasher.
        fn fnv(seed: u64, bytes: &[u8]) -> u64 {
            let mut h = seed;
            for b in bytes {
                h ^= u64::from(*b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
            h
        }
        let hi = fnv(0xcbf2_9ce4_8422_2325, key.as_bytes());
        let lo = fnv(0x8422_2325_cbf2_9ce4, key.as_bytes());
        let random = (u128::from(hi) << 64 | u128::from(lo)) & ((1u128 << 80) - 1);
        Self(ulid::Ulid::from_parts(ts_ms & ((1 << 48) - 1), random))
    }
}

impl Default for EventId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for EventId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for EventId {
    type Err = IdError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        ulid::Ulid::from_string(s)
            .map(Self)
            .map_err(|_| IdError::InvalidEventId(s.to_string()))
    }
}

impl Serialize for EventId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.to_string())
    }
}

impl<'de> Deserialize<'de> for EventId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_validate() {
        assert!(CommitteeId::new("refund-v2").is_ok());
        assert!(CommitteeId::new("").is_err());
        assert!(CommitteeId::new("-x").is_err());
        assert!(CommitteeId::new("Refund").is_err());
        assert!(Name::new("wendell").is_ok());
        assert!(Name::new("a/b").is_err());
        assert!(Name::new("a:b").is_err());
    }

    #[test]
    fn a_name_may_be_a_word_in_a_script_without_case() {
        for s in [
            "架构师",
            "前端-1",
            "小秘",
            "1号",
            "ハル",
            "개발자",
            "w-架构",
        ] {
            let name = Name::new(s).unwrap();
            assert!(!name.is_slug(), "{s:?}");
        }
        assert!(Name::new("wendell").unwrap().is_slug());
        // 21 CJK letters are 63 bytes; one more is too long.
        assert!(Name::new("架".repeat(21)).is_ok());
        assert!(Name::new("架".repeat(22)).is_err());
        for s in [
            // Case, and the cased scripts whose letters pass for ASCII.
            "Foo",
            "架构师A",
            "wеndell",
            "café",
            "Ａdmin",
            "ａdmin",
            "δ",
            // A flag or a path step.
            "-架构",
            "_架构",
            ".架构",
            "架构/x",
            "..",
            // Delimiters of an address, a mention or a URL.
            "架构:师",
            "[架构]",
            "架构]",
            "@架构",
            "架构*",
            "架构\\x",
            "架\"构",
            "架'构",
            "架#构",
            "架?构",
            "架&构",
            "架·构",
            "架│构",
            "架 构",
            "架_构",
            "架%构",
            // Characters that draw nothing or are not letters.
            "架\u{200B}构",
            "架\u{200D}构",
            "\u{3164}",
            "架\u{FEFF}",
            "架\u{0301}",
            "架\n",
            "１号",
            "架\u{0661}",
        ] {
            assert!(Name::new(s).is_err(), "{s:?}");
        }
        // Committee ids stay slugs.
        assert!(CommitteeId::new("架构").is_err());
    }

    #[test]
    fn event_id_round_trips() {
        let id = EventId::new();
        let json = serde_json::to_string(&id).unwrap();
        let back: EventId = serde_json::from_str(&json).unwrap();
        assert_eq!(id, back);
        assert!("nope".parse::<EventId>().is_err());
    }

    #[test]
    fn derived_ids_are_stable() {
        assert_eq!(EventId::derived(1, "k"), EventId::derived(1, "k"));
        assert_ne!(EventId::derived(1, "k"), EventId::derived(1, "j"));
    }
}

/// The names among `known` closest to `written`, best first, at most
/// `limit`: what a mistyped committee (or Senate) name was probably meant
/// to be. A name counts as close when it shares most of `written`'s
/// `-`-separated words, or is a few edits away; nothing is offered for a
/// name like none of them.
pub fn closest_names<'a>(
    written: &str,
    known: impl IntoIterator<Item = &'a str>,
    limit: usize,
) -> Vec<String> {
    let words = |s: &str| -> Vec<String> {
        s.to_lowercase()
            .split(['-', '_', '/', '.'])
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let mine = words(written);
    let mut scored: Vec<(usize, usize, &str)> = known
        .into_iter()
        .filter(|k| *k != written)
        .filter_map(|k| {
            let theirs = words(k);
            let shared = mine.iter().filter(|w| theirs.contains(w)).count();
            let distance = edit_distance(&written.to_lowercase(), &k.to_lowercase());
            let close = distance <= 3.max(written.chars().count() / 4)
                || (!mine.is_empty() && shared * 2 >= mine.len() && shared > 0);
            close.then_some((shared, distance, k))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(b.2)));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, _, k)| k.to_owned())
        .collect()
}

/// "no committee `X` in /path", with the closest of `known` committees:
/// what both a server and a bridge say of a committee that is not there.
pub fn no_committee(
    path: &crate::SenatePath,
    target: &CommitteeId,
    known: &[CommitteeId],
) -> String {
    let close = closest_names(target.as_str(), known.iter().map(CommitteeId::as_str), 3);
    if close.is_empty() {
        format!("no committee `{target}` in {path}")
    } else {
        let list = close
            .iter()
            .map(|c| format!("`{c}`"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("no committee `{target}` in {path}; did you mean {list}?")
    }
}

/// Levenshtein distance by characters.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = if ca == *cb {
                prev
            } else {
                1 + prev.min(row[j]).min(row[j + 1])
            };
            prev = cur;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod closest_tests {
    use super::closest_names;

    #[test]
    fn a_mistyped_committee_finds_what_it_meant() {
        let known = [
            "yoki-ios-wendell-feat-iphone-duo-modal",
            "lama-ludo-ios-feat-iphone-duo-main",
            "senate",
            "refund-v2",
        ];
        let found = closest_names("yoki-ios-feat-iphone-duo-modal", known, 3);
        assert_eq!(
            found[0], "yoki-ios-wendell-feat-iphone-duo-modal",
            "{found:?}"
        );
        assert!(
            found.len() <= 3 && !found.contains(&"senate".to_owned()),
            "{found:?}"
        );
        assert_eq!(closest_names("refund-v3", known, 3), ["refund-v2"]);
        assert!(closest_names("zzz-unrelated", known, 3).is_empty());
        assert!(
            closest_names("senate", known, 3).is_empty(),
            "itself is not a suggestion"
        );
    }
}
