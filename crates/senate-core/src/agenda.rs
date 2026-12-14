//! Agendas (议程): what the committee has put on its table, by name. A
//! person sets one directly, or approves a proposal that sets it; either
//! way it is a `note` carrying [`meta::AGENDA`] ([`AgendaRecord`]), written
//! only by the server. The latest record of a name wins.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{Event, Kind, meta};
use crate::governance::{check_line, check_text};
use crate::ids::{Name, Seq};

/// Most characters of an agenda's title.
pub const MAX_AGENDA_TITLE_CHARS: usize = 160;
/// Most bytes of an agenda's Markdown body.
pub const MAX_AGENDA_BODY_BYTES: usize = 16 * 1024;
/// Active agendas the brief shows.
pub const MAX_BRIEF_AGENDAS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgendaState {
    #[default]
    Active,
    Closed,
}

/// An agenda as proposed or set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgendaSpec {
    pub name: Name,
    pub title: String,
    #[serde(default)]
    pub state: AgendaState,
    /// Markdown, at most [`MAX_AGENDA_BODY_BYTES`].
    #[serde(default)]
    pub body: String,
}

impl AgendaSpec {
    pub fn validate(&self) -> Result<(), String> {
        check_line("title", &self.title, MAX_AGENDA_TITLE_CHARS)?;
        if self.body.len() > MAX_AGENDA_BODY_BYTES {
            return Err(format!(
                "agenda body is {} bytes; at most {MAX_AGENDA_BODY_BYTES}",
                self.body.len()
            ));
        }
        check_text("body", &self.body)
    }
}

/// An agenda as set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgendaRecord {
    pub name: Name,
    pub title: String,
    pub state: AgendaState,
    #[serde(default)]
    pub body: String,
    /// The person who set it, or who approved the proposal that did.
    pub updated_by: Name,
    /// The proposal that set it, if one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<Seq>,
    /// The event's seq (set when read from the log).
    #[serde(default)]
    pub seq: Seq,
    /// The event's time (set when read from the log).
    #[serde(default)]
    pub updated_at: DateTime<Utc>,
}

impl AgendaRecord {
    pub fn new(spec: AgendaSpec, updated_by: Name, proposal: Option<Seq>) -> Self {
        Self {
            name: spec.name,
            title: spec.title,
            state: spec.state,
            body: spec.body,
            updated_by,
            proposal,
            seq: Seq::ZERO,
            updated_at: DateTime::<Utc>::default(),
        }
    }

    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// The record an event carries, with its seq and time.
    pub fn of(event: &Event) -> Option<Self> {
        if event.kind != Kind::Note {
            return None;
        }
        let mut record: Self =
            serde_json::from_value(event.meta.get(meta::AGENDA)?.clone()).ok()?;
        AgendaSpec {
            name: record.name.clone(),
            title: record.title.clone(),
            state: record.state,
            body: record.body.clone(),
        }
        .validate()
        .ok()?;
        record.seq = event.seq;
        record.updated_at = event.ts;
        Some(record)
    }
}

/// Agendas folded from a committee's log, by name.
#[derive(Debug, Clone, Default)]
pub struct AgendaFold {
    agendas: BTreeMap<Name, AgendaRecord>,
}

impl AgendaFold {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply(&mut self, record: AgendaRecord) {
        self.agendas.insert(record.name.clone(), record);
    }

    pub fn get(&self, name: &Name) -> Option<&AgendaRecord> {
        self.agendas.get(name)
    }

    /// Every agenda, most recently set first.
    pub fn all(&self) -> Vec<&AgendaRecord> {
        let mut all: Vec<_> = self.agendas.values().collect();
        all.sort_by_key(|a| std::cmp::Reverse(a.seq));
        all
    }

    /// Active agendas, most recently set first.
    pub fn active(&self) -> Vec<&AgendaRecord> {
        let mut active = self.all();
        active.retain(|a| a.state == AgendaState::Active);
        active
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Address, CommitteeId, NewEvent};

    fn spec(title: &str) -> AgendaSpec {
        AgendaSpec {
            name: Name::new("q1-launch").unwrap(),
            title: title.into(),
            state: AgendaState::Active,
            body: "## Scope\n\n- ship".into(),
        }
    }

    #[test]
    fn validation_bounds_title_and_body() {
        spec("Q1 launch").validate().unwrap();
        assert!(spec("").validate().is_err());
        assert!(spec(&"x".repeat(161)).validate().is_err());
        let mut big = spec("ok");
        big.body = "x".repeat(MAX_AGENDA_BODY_BYTES + 1);
        assert!(big.validate().is_err());
    }

    #[test]
    fn the_latest_record_of_a_name_wins() {
        let committee = CommitteeId::new("c").unwrap();
        let mut fold = AgendaFold::new();
        let by = Name::new("wendell").unwrap();
        for (seq, state) in [(1, AgendaState::Active), (2, AgendaState::Closed)] {
            let record = AgendaRecord::new(
                AgendaSpec {
                    state,
                    ..spec("Q1")
                },
                by.clone(),
                None,
            );
            let event = NewEvent::new(committee.clone(), Kind::Note, Address::senior(&by), "")
                .with_meta(meta::AGENDA, record.value())
                .into_event(Seq(seq), Utc::now());
            fold.apply(AgendaRecord::of(&event).unwrap());
        }
        assert!(fold.active().is_empty());
        assert_eq!(fold.all()[0].seq, Seq(2));
    }
}
