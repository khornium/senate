//! The mirror group's presence card: who is online, disconnected and
//! absent on the committee, on one card edited in place
//! ([`render::presence_card`]).
//!
//! An agent going online, disconnected or absent posts no line of its own:
//! a handful of seats dropping at once would be a handful of lines. Each
//! such transition schedules one refresh of the card instead. The alerts
//! keep their lines (a takeover, a reassignment, an agent back from
//! either; see [`takeover`](super::takeover)) and refresh the card too.
//!
//! - **Coalesced.** One refresh is pending per `(committee, mirror group)`,
//!   a card debounce after the first transition that asked for it. It
//!   renders the presence the hub has then, so every transition up to it
//!   lands with it.
//! - **Only when it changed.** The card is a function of the presence
//!   alone, with nothing relative to now. Its hash is kept beside its ref:
//!   a refresh that renders what the card shows sends nothing, also after
//!   a restart.
//! - **Durable.** The card's ref lives in the hub's registry under
//!   `presence-card:<committee>:<group>` ([`Stored`]), so a restarted
//!   Speaker edits the card it posted. A hub without a registry keeps it in
//!   memory, for this run only.
//! - **Posted once.** The post of generation `g` is keyed by the committee,
//!   the group and `g` ([`presence_card_operation_id`]). What it carries is
//!   written to the registry first, so a post repeated after a crash sends
//!   the same card under the same key, which the gateway answers with the
//!   card it already made; the content that moved on meanwhile follows as
//!   an update.
//! - **Posted again when gone.** An update the platform refuses (someone
//!   deleted the card, or it can no longer be edited) starts the next
//!   generation: a fresh card, whose ref replaces the old one. The surface
//!   does not say why it refused, so any refused update counts; if the
//!   fresh post is refused as well, the old ref is kept and the next
//!   transition tries both again.
//! - **Lines without cards.** A surface that cannot post or update a card
//!   is remembered for this run, and the group gets one line per refresh
//!   instead, naming the transitions since the last
//!   ([`render::presence_summary`]). The output level's choice of
//!   transitions applies to these lines as it did to the old ones; the
//!   card always shows every seat.
//!
//! Nothing here runs while an event is acted on: a surface or registry that
//! is down delays the card ([`STALL_RETRY`]) and never the committee.

use std::collections::BTreeMap;

use senate_core::Card;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use super::{
    CommitteeId, Duration, Engine, Outcome, PostTarget, STALL_RETRY, SenatorName, Seq, Stall,
    Timer, warn,
};
use crate::actor::SpeakerMsg;
use crate::ids::{card_hash, presence_card_operation_id};
use crate::render;

/// Where one group's card is kept in the hub's registry.
fn registry_key(committee: &CommitteeId, group: &str) -> String {
    format!("presence-card:{committee}:{group}")
}

/// One group's card as the registry keeps it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Stored {
    /// The card on the platform; `None` before the first post lands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message_ref: Option<String>,
    /// Which card this is: 0, then one more each time the card was gone.
    #[serde(default)]
    generation: u64,
    /// What the card shows ([`card_hash`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_hash: Option<String>,
    /// Updates that landed on this card: the next one's key names the
    /// next number.
    #[serde(default)]
    revision: u64,
    /// The card a post of this generation carries, written before it is
    /// sent: a post repeated after a crash sends this one again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    posting: Option<Card>,
}

/// One mirror group's presence card, for this run.
#[derive(Default)]
pub(super) struct PresenceBoard {
    timer: Option<(Instant, Timer)>,
    /// A transition was processed this run: a group without a card gets
    /// one. A restart alone only brings an existing card up to date.
    changed: bool,
    /// The surface has no cards here: a line per refresh instead.
    unsupported: bool,
    /// For that line: each agent's latest transition since the last one,
    /// as `(seq, its line)`.
    pending: BTreeMap<SenatorName, (Seq, String)>,
    /// The card, when the hub keeps no registry.
    memory: Stored,
}

impl PresenceBoard {
    fn schedule(
        &mut self,
        actor: &ractor::ActorRef<SpeakerMsg>,
        committee: &CommitteeId,
        group: &str,
        delay: Duration,
    ) {
        let due = Instant::now() + delay;
        if self
            .timer
            .as_ref()
            .is_some_and(|(scheduled, _)| *scheduled <= due)
        {
            return;
        }
        if let Some((_, timer)) = self.timer.take() {
            timer.abort();
        }
        let (committee, group) = (committee.clone(), group.to_owned());
        let timer = actor.send_after(delay, move || SpeakerMsg::PresenceCardDue {
            committee,
            group,
        });
        self.timer = Some((due, timer));
    }
}

impl Drop for PresenceBoard {
    fn drop(&mut self) {
        if let Some((_, timer)) = self.timer.take() {
            timer.abort();
        }
    }
}

impl Engine {
    /// `agent`'s presence changed at `seq`: refresh `group`'s card, a
    /// debounce from now unless a refresh is already due. `line` is what a
    /// surface without cards is told of it; `None` when it is told nothing
    /// (the transition had a line of its own, or the output level leaves it
    /// out), which also drops what was still to be said of the agent.
    pub(super) fn presence_changed(
        &mut self,
        committee: &CommitteeId,
        group: &str,
        agent: &SenatorName,
        seq: Seq,
        line: Option<String>,
    ) {
        let delay = self.card_debounce;
        let Some(state) = self.committees.get_mut(committee) else {
            return;
        };
        let board = state.presence_boards.entry(group.to_owned()).or_default();
        board.changed = true;
        match line {
            Some(line) => board.pending.insert(agent.clone(), (seq, line)),
            None => board.pending.remove(agent),
        };
        board.schedule(&self.myself, committee, group, delay);
    }

    /// After a restart: one refresh of the mirror group's card, which sends
    /// something only if the card shows other than the presence now (a
    /// transition processed just before the restart).
    pub(super) fn rearm_presence_card(&mut self, committee: &CommitteeId) {
        let delay = self.card_debounce;
        let Some(state) = self.committees.get_mut(committee) else {
            return;
        };
        if state.presence.is_empty() {
            return;
        }
        let Some(group) = state.mirror_group().map(|g| g.group_id.clone()) else {
            return;
        };
        state
            .presence_boards
            .entry(group.clone())
            .or_default()
            .schedule(&self.myself, committee, &group, delay);
    }

    pub(crate) async fn on_presence_card_due(&mut self, committee: CommitteeId, group: String) {
        self.catch_up(&committee).await;
        let Some(board) = self
            .committees
            .get_mut(&committee)
            .and_then(|state| state.presence_boards.get_mut(&group))
        else {
            return;
        };
        if board
            .timer
            .as_ref()
            .is_none_or(|(due, _)| *due > Instant::now())
        {
            return;
        }
        board.timer = None;
        if let Err(stall) = self.refresh_presence_card(&committee, &group).await {
            warn!(%committee, %group, error = %stall, "presence card deferred");
            if let Some(board) = self
                .committees
                .get_mut(&committee)
                .and_then(|state| state.presence_boards.get_mut(&group))
            {
                board.schedule(&self.myself, &committee, &group, STALL_RETRY);
            }
        }
    }

    async fn refresh_presence_card(
        &mut self,
        committee: &CommitteeId,
        group: &str,
    ) -> Result<(), Stall> {
        let Some(state) = self.committees.get_mut(committee) else {
            return Ok(());
        };
        if state.mirror_group().is_none_or(|g| g.group_id != group) {
            // No longer where agents' traffic goes: its card stays as it is.
            state.presence_boards.remove(group);
            return Ok(());
        }
        let Some(board) = state.presence_boards.get(group) else {
            return Ok(());
        };
        let (unsupported, create) = (board.unsupported, board.changed);
        if !unsupported {
            let l = self.locale(committee);
            let zone = self.config.zone_of(committee);
            let mut agents = self.hub.presence(committee).await?.agents;
            agents.retain(|p| p.agent != self.me);
            if agents.is_empty() {
                return Ok(());
            }
            let names = self.seat_names().with_presence(committee, &agents);
            let card = self.seat_names().display_card(
                Some(committee),
                &render::presence_card(l, names, committee, &agents, |ts| zone.stamp(ts)),
            );
            if self
                .sync_presence_card(committee, group, &card, create)
                .await?
            {
                if let Some(board) = self.presence_board(committee, group) {
                    board.changed = false;
                    board.pending.clear();
                }
                return Ok(());
            }
            self.cards_unsupported_once();
            if let Some(board) = self.presence_board(committee, group) {
                board.unsupported = true;
            }
        }
        self.post_presence_line(committee, group).await
    }

    fn presence_board(
        &mut self,
        committee: &CommitteeId,
        group: &str,
    ) -> Option<&mut PresenceBoard> {
        self.committees
            .get_mut(committee)?
            .presence_boards
            .get_mut(group)
    }

    /// Make `group`'s card show `card`: nothing when it does already, an
    /// update in place when it is there, a post when there is none and
    /// `create` allows one (or the one there is gone). False when the
    /// surface has no cards.
    async fn sync_presence_card(
        &mut self,
        committee: &CommitteeId,
        group: &str,
        card: &Card,
        mut create: bool,
    ) -> Result<bool, Stall> {
        let key = registry_key(committee, group);
        let hash = card_hash(card);
        let mut stored = self.load_presence_card(committee, group, &key).await?;
        // The card an update was refused for, until its replacement lands.
        let mut refused: Option<Stored> = None;
        // One pass updates or posts. A card found gone is posted again in a
        // second, and a post finished after a crash is brought up to date in
        // one more.
        for _ in 0..3 {
            if let Some(message_ref) = stored.message_ref.clone() {
                if stored.last_hash.as_deref() == Some(hash.as_str()) {
                    return Ok(true);
                }
                let revision = stored.revision + 1;
                let operation = presence_card_operation_id(
                    committee,
                    group,
                    stored.generation,
                    Some((revision, &hash)),
                );
                match self
                    .call(self.surface.update_card(&message_ref, card, &operation))
                    .await?
                {
                    Outcome::Done(()) => {
                        stored.last_hash = Some(hash);
                        stored.revision = revision;
                        self.save_presence_card(committee, group, &key, &stored)
                            .await?;
                        return Ok(true);
                    }
                    Outcome::Unsupported => return Ok(false),
                    Outcome::Refused => {
                        // Deleted, or no longer editable: a fresh card.
                        warn!(%committee, %group, "the presence card is gone; posting it again");
                        refused = Some(stored.clone());
                        stored = Stored {
                            generation: stored.generation + 1,
                            ..Stored::default()
                        };
                        create = true;
                    }
                }
            }
            let posting = match &stored.posting {
                Some(posting) => posting.clone(),
                None if !create => return Ok(true),
                None => {
                    stored.posting = Some(card.clone());
                    self.save_presence_card(committee, group, &key, &stored)
                        .await?;
                    card.clone()
                }
            };
            let operation = presence_card_operation_id(committee, group, stored.generation, None);
            let to = PostTarget::NewRoot {
                group_id: group.to_owned(),
            };
            match self
                .call(self.surface.post_card(to, &posting, &operation))
                .await?
            {
                Outcome::Done(posted) => {
                    refused = None;
                    stored = Stored {
                        message_ref: Some(posted.message_ref),
                        generation: stored.generation,
                        last_hash: Some(card_hash(&posting)),
                        revision: 0,
                        posting: None,
                    };
                    self.save_presence_card(committee, group, &key, &stored)
                        .await?;
                }
                Outcome::Unsupported => {
                    stored.posting = None;
                    self.save_presence_card(committee, group, &key, &stored)
                        .await?;
                    return Ok(false);
                }
                Outcome::Refused => {
                    // Passed, like any refused post. The next transition
                    // tries again under a key the gateway has not seen,
                    // after one more try at the card there was, if any:
                    // what was refused may have been this content.
                    stored = Stored {
                        generation: stored.generation + 1,
                        ..refused.take().unwrap_or_default()
                    };
                    self.save_presence_card(committee, group, &key, &stored)
                        .await?;
                    return Ok(true);
                }
            }
        }
        Ok(true)
    }

    async fn load_presence_card(
        &mut self,
        committee: &CommitteeId,
        group: &str,
        key: &str,
    ) -> Result<Stored, Stall> {
        if !self.has_registry().await {
            return Ok(self
                .presence_board(committee, group)
                .map(|board| board.memory.clone())
                .unwrap_or_default());
        }
        let entries = self.hub.registry(key).await?;
        let Some((_, value)) = entries.into_iter().find(|(k, _)| k == key) else {
            return Ok(Stored::default());
        };
        Ok(serde_json::from_value(value).unwrap_or_else(|error| {
            warn!(%key, %error, "an unreadable presence card entry; starting over");
            Stored::default()
        }))
    }

    async fn save_presence_card(
        &mut self,
        committee: &CommitteeId,
        group: &str,
        key: &str,
        stored: &Stored,
    ) -> Result<(), Stall> {
        if !self.has_registry().await {
            if let Some(board) = self.presence_board(committee, group) {
                board.memory = stored.clone();
            }
            return Ok(());
        }
        // Nothing to keep (a surface without cards): no entry at all.
        let value = (*stored != Stored::default())
            .then(|| serde_json::to_value(stored).unwrap_or_default());
        self.hub.put_registry(key, value).await?;
        Ok(())
    }

    /// Without cards: the transitions since the last line, as one line.
    async fn post_presence_line(
        &mut self,
        committee: &CommitteeId,
        group: &str,
    ) -> Result<(), Stall> {
        let l = self.locale(committee);
        let Some(board) = self.presence_board(committee, group) else {
            return Ok(());
        };
        board.changed = false;
        let mut pending: Vec<(Seq, String)> = board.pending.values().cloned().collect();
        pending.sort_by_key(|(seq, _)| *seq);
        let Some(through) = pending.last().map(|(seq, _)| *seq) else {
            return Ok(());
        };
        let lines: Vec<String> = pending.into_iter().map(|(_, line)| line).collect();
        // Keyed to the last transition it names: a retry is the same post.
        let operation = self.op_id(committee, through, &format!("{group}#presence"))?;
        let to = PostTarget::NewRoot {
            group_id: group.to_owned(),
        };
        self.post(
            Some(committee),
            to,
            &render::presence_summary(l, &lines),
            &operation,
        )
        .await?;
        if let Some(board) = self.presence_board(committee, group) {
            board.pending.retain(|_, (seq, _)| *seq > through);
        }
        Ok(())
    }
}
