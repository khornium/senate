//! Replay the same chat turns during startup and live processing. A platform
//! thread can predate its first Speaker mirror, and a relayed question creates
//! a new log root for replies in that same conversation.

use super::*;
use senate_core::EventId;

#[derive(Default)]
pub(super) struct BotTurns {
    log_roots: HashMap<Seq, Seq>,
    platform_roots: HashMap<(String, String), Seq>,
    counts: HashMap<Seq, u32>,
    last: Seq,
    current: u32,
}

impl BotTurns {
    pub(super) fn observe(&mut self, platform: &str, event: &Event) {
        if let Some(chat) = relayed_from(event)
            && let Some(&root) = self.log_roots.get(&chat)
        {
            self.log_roots.insert(event.seq, root);
        }
        if event.kind != Kind::Chat || event.seq <= self.last || event.is_simulated() {
            return;
        }
        let Some(source) = event.source.as_ref().filter(|s| s.platform == platform) else {
            return;
        };
        self.last = event.seq;
        self.current = 0;
        if !source.sender_is_bot && self.counts.is_empty() {
            return;
        }
        let mirror = event.mirror.as_ref();
        let refs = [
            event.meta.get(meta::THREAD_ROOT).and_then(Value::as_str),
            mirror.and_then(|m| m.thread_ref.as_deref()),
            event.meta.get(meta::REPLY_TO).and_then(Value::as_str),
            mirror.map(|m| m.message_ref.as_str()),
        ];
        let keys = refs
            .into_iter()
            .flatten()
            .filter(|r| !r.is_empty())
            .map(|r| (source.group_id.clone(), r.to_owned()));
        let root = event
            .thread
            .and_then(|seq| self.log_roots.get(&seq).copied())
            .or_else(|| {
                keys.clone()
                    .find_map(|key| self.platform_roots.get(&key).copied())
            })
            .unwrap_or(event.thread.unwrap_or(event.seq));
        if !source.sender_is_bot {
            self.counts.remove(&root);
            return;
        }
        if !event.is_directed_to(&Address::Speaker) {
            return;
        }
        self.log_roots.insert(event.seq, root);
        if let Some(seq) = event.thread {
            self.log_roots.insert(seq, root);
        }
        for key in keys {
            self.platform_roots.insert(key, root);
        }
        let count = self.counts.entry(root).or_default();
        *count = count.saturating_add(1);
        self.current = *count;
    }
}

#[derive(Default)]
pub(super) struct Cooldowns(HashMap<(String, String), (EventId, Instant)>);

impl Engine {
    pub(super) fn admit_bot(&mut self, chat: &Event, source: &Source) -> bool {
        let Some(id) = source.sender_bot_id.as_deref() else {
            return false;
        };
        let policy = &self.config.external_bots;
        if !chat.is_directed_to(&Address::Speaker)
            || chat.is_simulated()
            || source.platform != self.surface.platform()
            || !chat
                .from
                .as_guest()
                .is_some_and(|g| g.id() == id && g.platform() == source.platform)
            || !policy.allows(&chat.committee, id)
            || !self.committees.get(&chat.committee).is_some_and(|state| {
                let turns = &state.bot_turns;
                turns.last == chat.seq && (1..=policy.max_bot_hops).contains(&turns.current)
            })
            || !matches!(
                confirmation(&chat.body, &self.config.bot_name),
                Confirmation::Unclear
            )
        {
            return false;
        }
        // Interpretation and relay triage resume the same step. Charge that
        // event once, before starting any model call or posting to the group.
        let key = (source.group_id.clone(), id.to_owned());
        if let Some((event, at)) = self.bot_cooldowns.0.get(&key) {
            if event == &chat.id {
                return true;
            }
            if at.elapsed() < Duration::from_secs(policy.cooldown_secs) {
                return false;
            }
        }
        self.bot_cooldowns
            .0
            .insert(key, (chat.id.clone(), Instant::now()));
        true
    }
}

pub(super) fn read_only(decision: &Decision) -> bool {
    matches!(
        decision,
        Decision::Run {
            intent: Intent::None { .. }
                | Intent::Recall
                | Intent::Status
                | Intent::Remember { .. }
                | Intent::Relay {
                    kind: RelayKind::Question,
                    ..
                },
            ..
        }
    )
}
