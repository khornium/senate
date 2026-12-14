//! The Speaker's multi-hop orchestration of one person's question, as the
//! log records it ([`meta::ORCHESTRATION`]).
//!
//! A person asks the Speaker in a group; the Speaker relays it to one seat
//! or several (hop 1), and when every seat of a hop has answered it decides
//! whether a next seat must take it further (hop 2, …) or whether it can
//! close with a short synthesis that natively mentions the person who
//! asked. Every step is an event the Speaker writes, carrying an
//! [`OrchestrationMeta`]:
//!
//! - **dispatch**: a root `question` / `request` relayed to the seats of a
//!   hop, with [`meta::RELAYED_FROM`] naming the person's `chat`.
//! - **conclude**: the Speaker's closing `note` (a root, addressed to
//!   nobody): the synthesis the person is mentioned with. Nothing follows
//!   it; an orchestration is closed once one is in the log.
//!
//! The state of an orchestration (who asked, which hop it is on, which
//! seats answered) is folded from these events and the answers in their
//! threads, so a restarted Speaker resumes where the log says it was.
//! Only the Speaker's events count; the server refuses the key from anyone
//! else.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Address, Event, Seq, meta};

/// The most hops one orchestration may take, whatever is configured.
pub const MAX_HOPS_LIMIT: u32 = 6;

/// Which step of an orchestration an event is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrationStage {
    /// A relay to the seats of hop [`OrchestrationMeta::hop`].
    Dispatch,
    /// The Speaker's closing synthesis.
    Conclude,
}

/// `meta.orchestration`: on a Speaker relay, or on its closing note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrchestrationMeta {
    /// The person's `chat` that started it: the orchestration's key.
    pub chat_seq: Seq,
    /// Who asked: whom the closing synthesis mentions.
    pub asker: Address,
    /// 1-based: the hop this relay is (on a conclusion, the last hop).
    pub hop: u32,
    /// The most hops this orchestration may take.
    pub max_hops: u32,
    pub stage: OrchestrationStage,
    /// On a later hop's relay: one line people read on the hand-off, as
    /// the Speaker wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// On a conclusion: the seats (as people are shown them) that had not
    /// answered when it closed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending: Vec<String>,
}

impl OrchestrationMeta {
    pub const META_KEY: &'static str = meta::ORCHESTRATION;

    /// The orchestration step `event` is, when the Speaker wrote it.
    pub fn of(event: &Event) -> Option<Self> {
        if event.from != Address::Speaker {
            return None;
        }
        serde_json::from_value(event.meta.get(meta::ORCHESTRATION)?.clone()).ok()
    }

    /// The payload as a `meta` value.
    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// `max_hops` within `1..=`[`MAX_HOPS_LIMIT`].
    pub fn clamp_hops(max_hops: u32) -> u32 {
        max_hops.clamp(1, MAX_HOPS_LIMIT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CommitteeId, Guest, Kind, Name, NewEvent};
    use serde_json::json;

    fn committee() -> CommitteeId {
        CommitteeId::new("refund-v2").expect("committee")
    }

    fn payload(asker: Address) -> OrchestrationMeta {
        OrchestrationMeta {
            chat_seq: Seq(7),
            asker,
            hop: 2,
            max_hops: 3,
            stage: OrchestrationStage::Dispatch,
            note: Some("A answered; B checks the deploy".into()),
            pending: Vec::new(),
        }
    }

    #[test]
    fn it_round_trips_for_a_person_and_a_guest() {
        for asker in [
            Address::senior(&Name::new("pm").expect("name")),
            Address::Guest(Guest::new("feishu", "ou_123").expect("guest")),
        ] {
            let meta = payload(asker);
            let event = NewEvent::new(committee(), Kind::Question, Address::Speaker, "q")
                .with_meta(meta::ORCHESTRATION, meta.value())
                .into_event(Seq(9), chrono::Utc::now());
            assert_eq!(OrchestrationMeta::of(&event), Some(meta));
        }
    }

    #[test]
    fn the_wire_is_compact_and_reads_older_shapes() {
        let mut meta = payload(Address::senior(&Name::new("pm").expect("name")));
        meta.note = None;
        assert_eq!(
            meta.value(),
            json!({
                "chat_seq": 7,
                "asker": "senator::pm",
                "hop": 2,
                "max_hops": 3,
                "stage": "dispatch"
            })
        );
        let conclude: OrchestrationMeta = serde_json::from_value(json!({
            "chat_seq": 7, "asker": "guest::feishu/ou_123", "hop": 1, "max_hops": 3,
            "stage": "conclude", "pending": ["codex"]
        }))
        .expect("parses");
        assert_eq!(conclude.stage, OrchestrationStage::Conclude);
        assert_eq!(conclude.pending, vec!["codex".to_owned()]);
    }

    #[test]
    fn only_the_speakers_count() {
        let meta = payload(Address::senior(&Name::new("pm").expect("name")));
        let forged = NewEvent::new(
            committee(),
            Kind::Note,
            Address::senior(&Name::new("mallory").expect("name")),
            "x",
        )
        .with_meta(meta::ORCHESTRATION, meta.value())
        .into_event(Seq(9), chrono::Utc::now());
        assert_eq!(OrchestrationMeta::of(&forged), None);
    }

    #[test]
    fn hops_are_clamped() {
        assert_eq!(OrchestrationMeta::clamp_hops(0), 1);
        assert_eq!(OrchestrationMeta::clamp_hops(3), 3);
        assert_eq!(OrchestrationMeta::clamp_hops(99), MAX_HOPS_LIMIT);
    }
}
