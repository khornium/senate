//! What the server refuses to store, by who is speaking.
//!
//! Two rules live here because both the HTTP API and the in-process hub
//! apply them: what no senator may write (the Speaker's and the server's own
//! keys), and what a sender that may not change state (a guest) may not write
//! at all.

use senate_core::{Address, Kind, NewEvent, meta};

pub(crate) const BRIDGE_KEYS: [&str; 1] = ["verified_origin"];

pub(crate) fn check_bridge_origin(event: &NewEvent, local: bool) -> Result<(), String> {
    if event.meta.contains_key("trigger") {
        return Err("meta.trigger is reserved for configured triggers".into());
    }
    if event.meta.contains_key(meta::DESK_WORKER_INTAKE) {
        return Err(format!(
            "meta.{} is written by the desk-worker intake endpoint",
            meta::DESK_WORKER_INTAKE
        ));
    }
    if !local
        && let Some(key) = BRIDGE_KEYS
            .iter()
            .find(|key| event.meta.contains_key(**key))
    {
        return Err(format!(
            "meta.{key} is reserved for the authenticated machine bridge"
        ));
    }
    Ok(())
}

/// Keys only the Speaker writes. A senator carrying one, whatever its value,
/// is refused, so no event in the log looks like one the Speaker wrote.
pub(crate) const SPEAKER_KEYS: [&str; 8] = [
    meta::BRIEF_TOP,
    meta::DIGEST,
    meta::TRIAGE,
    meta::OUTPUT_LEVEL,
    meta::WORK,
    meta::PROVISIONAL,
    // It takes a question for an offline child Senate off the desk.
    meta::CHILD_OFFLINE,
    // A forged step could steer or close a person's orchestration.
    meta::ORCHESTRATION,
];

/// Kinds that change state: a binding, a decision, a presence transition, a
/// checkpoint, a task's status, and a request (a work order: it asks someone
/// to *do* something).
const STATE_KINDS: [Kind; 6] = [
    Kind::Binding,
    Kind::Decision,
    Kind::Presence,
    Kind::Checkpoint,
    Kind::Status,
    Kind::Request,
];

/// Meta keys that carry or cause a state change: bindings, status, decision
/// proposals and what they supersede, checkpoints, presence, duties, the
/// committee's memory and digests, and everything
/// the Speaker writes (triage, level, work runs, provisional answers,
/// takeover), and an external bot seat change. [`meta::BOT_CALL_ID`] is
/// not one: it only correlates a solicited bot reply with its call.
pub(crate) const STATE_KEYS: [&str; 24] = [
    meta::DIGEST,
    meta::MEMORY,
    meta::BINDING,
    meta::DUTY,
    meta::STATUS,
    meta::PROPOSAL,
    meta::PROPOSED_BY,
    meta::SUPERSEDES,
    meta::CHECKPOINT,
    meta::PRESENCE,
    meta::BRIEF_TOP,
    meta::TRIAGE,
    meta::OUTPUT_LEVEL,
    meta::WORK,
    meta::PROVISIONAL,
    meta::TAKEOVER,
    meta::SEAT_GRANT,
    meta::SEAT_GRANT_REVOKE,
    meta::EXTERNAL_BOT_SEAT,
    meta::PROPOSAL_VOTE,
    meta::AGENDA,
    meta::STANDING_ORDER,
    meta::ORDER_RUN,
    meta::ACTION_DISPATCH,
];

/// Keys only the server's governance endpoints and order engine write: a
/// person's vote on a proposal, an enacted agenda or standing order, a
/// standing order's run (its execution provenance), and an approved
/// action's dispatch. Refused on every append over HTTP, whoever writes
/// it.
pub(crate) const GOVERNANCE_KEYS: [&str; 5] = [
    meta::PROPOSAL_VOTE,
    meta::AGENDA,
    meta::STANDING_ORDER,
    meta::ORDER_RUN,
    meta::ACTION_DISPATCH,
];

/// A sender that [may not change state](senate_core::Address::may_change_state)
/// (a guest) may ask and say things, and be answered; it may not write a
/// kind or a meta key that changes state. Bot provenance also constrains
/// what a privileged sender may relay.
pub(crate) fn check_may_change_state(event: &NewEvent) -> Result<(), String> {
    // Carry the restriction across Speaker relays and parent uplinks even
    // when the envelope itself is from a privileged address.
    if let Some(source) = event.source.as_ref().filter(|s| s.sender_is_bot) {
        let bot = |address: &Address| {
            address.as_guest().is_some_and(|guest| {
                guest.platform() == source.platform
                    && source.sender_bot_id.as_deref() == Some(guest.id())
            })
        };
        let permitted = match event.kind {
            Kind::Chat => {
                bot(&event.from)
                    && event.on_behalf_of.is_none()
                    && event.to.iter().all(|to| *to == Address::Speaker)
            }
            Kind::Question => {
                matches!(event.from, Address::Speaker | Address::Committee)
                    && event.on_behalf_of.as_ref().is_none_or(bot)
                    && !STATE_KEYS
                        .iter()
                        .any(|key| *key != meta::TRIAGE && event.meta.contains_key(*key))
            }
            // The Speaker records a bot's reply to a call it made: in the
            // call's thread, correlated by its call id, carrying nothing
            // that changes state. That the call exists, went to this bot and
            // carries this id is the committee writer's to check
            // (`unsolicited external bot answers are refused`).
            Kind::Answer => is_solicited_bot_answer_shape(event),
            _ => false,
        };
        if !permitted {
            return Err("external bots may only ask questions through the Speaker".into());
        }
    }
    if event.from.may_change_state() {
        return Ok(());
    }
    if STATE_KINDS.contains(&event.kind) {
        return Err(format!(
            "{} may ask questions and read answers, not write {} events",
            event.from, event.kind
        ));
    }
    if let Some(key) = STATE_KEYS.iter().find(|k| event.meta.contains_key(**k)) {
        return Err(format!(
            "{} may not change state: meta.{key} is refused",
            event.from
        ));
    }
    Ok(())
}

/// The one `answer` a bot-sourced event may be: the Speaker's record of a
/// solicited bot's reply, on behalf of that same bot, in a thread, with a
/// call id and no state key.
pub(crate) fn is_solicited_bot_answer_shape(event: &NewEvent) -> bool {
    let Some(source) = event.source.as_ref().filter(|s| s.sender_is_bot) else {
        return false;
    };
    event.kind == Kind::Answer
        && event.from == Address::Speaker
        && event.on_behalf_of.as_ref().is_some_and(|address| {
            address.as_guest().is_some_and(|guest| {
                guest.platform() == source.platform
                    && source.sender_bot_id.as_deref() == Some(guest.id())
            })
        })
        && event.thread.is_some()
        && event
            .meta
            .get(meta::BOT_CALL_ID)
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
        && !STATE_KEYS.iter().any(|key| event.meta.contains_key(*key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_private_route_accepts_verified_origin() {
        let note = NewEvent::new(
            "design".parse().unwrap(),
            Kind::Note,
            senate_core::Address::Speaker,
            "Fixture note",
        );
        assert!(check_bridge_origin(&note, false).is_ok());

        let stamped = note.with_meta("verified_origin", serde_json::json!("person-terminal"));
        assert!(check_bridge_origin(&stamped, true).is_ok());
        assert!(
            check_bridge_origin(&stamped, false)
                .unwrap_err()
                .contains("meta.verified_origin is reserved")
        );
    }

    fn bot_source(id: &str) -> senate_core::Source {
        senate_core::Source {
            platform: "feishu".into(),
            group_id: "g".into(),
            group_name: None,
            simulated: false,
            sender_is_bot: true,
            sender_bot_id: Some(id.into()),
            simulated_by: None,
        }
    }

    fn solicited() -> NewEvent {
        NewEvent::new(
            "design".parse().unwrap(),
            Kind::Answer,
            Address::Speaker,
            "好的",
        )
        .on_behalf_of("guest::feishu/ou_bot".parse().unwrap())
        .in_thread(senate_core::Seq(4))
        .with_source(bot_source("ou_bot"))
        .with_meta(meta::BOT_CALL_ID, serde_json::json!("bc0123456789ab"))
    }

    #[test]
    fn a_solicited_bot_answer_is_the_one_bot_answer_shape() {
        assert!(check_may_change_state(&solicited()).is_ok());
        assert!(is_solicited_bot_answer_shape(&solicited()));

        let refused = |event: NewEvent, why: &str| {
            assert!(check_may_change_state(&event).is_err(), "{why}");
        };
        let mut root = solicited();
        root.thread = None;
        refused(root, "a root");
        let mut no_call = solicited();
        no_call.meta.remove(meta::BOT_CALL_ID);
        refused(no_call, "no call id");
        refused(
            solicited().with_meta(meta::BOT_CALL_ID, serde_json::json!("  ")),
            "a blank call id",
        );
        for key in STATE_KEYS {
            refused(
                solicited().with_meta(key, serde_json::json!({})),
                "a state key",
            );
        }
        let mut other_bot = solicited();
        other_bot.on_behalf_of = Some("guest::feishu/ou_other".parse().unwrap());
        refused(other_bot, "another bot");
        let mut nobody = solicited();
        nobody.on_behalf_of = None;
        refused(nobody, "no bot named");
        let mut as_bot = solicited();
        as_bot.from = "guest::feishu/ou_bot".parse().unwrap();
        refused(as_bot, "the bot itself");
        let mut as_committee = solicited();
        as_committee.from = Address::Committee;
        refused(as_committee, "not the Speaker");
        // The call id is no state key: a bot's question may carry none of
        // them, and the solicited answer carries it.
        assert!(!STATE_KEYS.contains(&meta::BOT_CALL_ID));
        assert!(STATE_KEYS.contains(&meta::EXTERNAL_BOT_SEAT));
    }
}
