//! A desk summons stays in its source log. The default secretary receives a
//! durable notice on its existing office stream and replies as a desk worker.

use senate_core::mention::Mention;
use serde::{Deserialize, Serialize};

use super::*;

pub(crate) const SUMMON: &str = "secretary_summon";
pub(crate) const DELIVERY: &str = "secretary_delivery";
const ALIAS: &str = "secretary";
const OFFICE: &str = "office";

#[derive(Deserialize, Serialize)]
struct SummonSource {
    committee: CommitteeId,
    seq: Seq,
    event_id: EventId,
}

fn source_key(notice: &EventId) -> String {
    format!("secretary-summon-source:{notice}")
}

fn office_committee() -> CommitteeId {
    CommitteeId::new(OFFICE).expect("valid office committee")
}

fn message(kind: &Kind) -> bool {
    matches!(
        kind,
        Kind::Question | Kind::Request | Kind::Note | Kind::Answer | Kind::Chat
    )
}

fn at_mention(body: &str, name: &str) -> bool {
    body.split(|c: char| !c.is_alphanumeric() && !"@:_-./".contains(c))
        .any(|word| word.trim_end_matches(['.', ':']) == name)
}

fn human_origin(roster: &Roster, event: &NewEvent) -> bool {
    if event.on_behalf_of.is_some() || event.meta.contains_key(meta::ORIGIN) {
        return false;
    }
    match &event.from {
        Address::Senator(sender) => roster.kind_of(sender) == senate_core::SenatorKind::Person,
        Address::Speaker => roster.office().is_some_and(|office| {
            office.kind == senate_core::SenatorKind::Person
                && event.meta.get(meta::ACTED_BY).and_then(|v| v.as_str())
                    == Some(office.speaker.name().as_str())
        }),
        _ => false,
    }
}

fn default_secretary(aliases: &CommitteeAliases, roster: &Roster) -> Option<SenatorName> {
    let alias = ALIAS.parse().ok()?;
    let worker = aliases.get(&office_committee(), &alias)?;
    let office = roster.office()?;
    office
        .agent_workers()
        .any(|agent| agent == worker)
        .then(|| worker.clone())
}

fn can_deliver(roster: &Roster, worker: &SenatorName, origin: &CommitteeId) -> bool {
    let office = office_committee();
    roster.owner_of(worker).is_some_and(|owner| {
        roster.can_read_committee(owner, origin) && roster.can_read_committee(owner, &office)
    })
}

impl ServerHub {
    /// Preserve the origin for callers that resolve an explicit office alias
    /// before constructing their message.
    pub(super) async fn resolve_secretary_summon(
        &self,
        name: &Locator,
        origin: &CommitteeId,
    ) -> Option<Address> {
        let alias = name.address().as_senator()?;
        if alias.as_str() != ALIAS || name.committee().is_some_and(|c| c.as_str() != OFFICE) {
            return None;
        }
        let aliases = self.aliases.read().await;
        if name.committee().is_none()
            && let Some(local) = aliases.get(origin, alias)
        {
            return Some(Address::senator(local));
        }
        if self.is_committee_private(origin).await.unwrap_or(true) {
            return None;
        }
        default_secretary(&aliases, &self.roster_now()).map(|worker| Address::senator(&worker))
    }

    pub(super) async fn add_secretary_summon(&self, event: &mut NewEvent) {
        // Never turn text from an external bot into an implicit office summons.
        if event.source.as_ref().is_some_and(|s| s.sender_is_bot) {
            return;
        }
        if !message(&event.kind) || event.from == Address::Committee {
            return;
        }
        if self
            .is_committee_private(&event.committee)
            .await
            .unwrap_or(true)
        {
            return;
        }
        let roster = self.roster_now();
        let aliases = self.aliases.read().await;
        let Ok(alias) = ALIAS.parse() else { return };
        let local = aliases.get(&event.committee, &alias);
        let default = default_secretary(&aliases, &roster);
        if local.is_none() && default.is_none() {
            return;
        }
        let address = Address::senator(&alias);
        let mut bare = event.to.contains(&address) || at_mention(&event.body, "@secretary");
        let mut qualified = at_mention(&event.body, "@office::secretary");
        for found in Mention::scan(&event.body) {
            let loc = found.mention.locator();
            if loc.senate().is_none() && loc.address() == &address {
                bare |= loc.committee().is_none();
                qualified |= loc.committee().is_some_and(|c| c.as_str() == OFFICE);
            }
        }
        if bare && let Some(target) = local.or(default.as_ref()) {
            let recipient = Address::senator(target);
            for to in event.to.iter_mut().filter(|to| **to == address) {
                *to = recipient.clone();
            }
            if !event.to.contains(&recipient) {
                event.to.push(recipient);
            }
        }
        if qualified && let Some(worker) = &default {
            let recipient = Address::senator(worker);
            if !event.to.contains(&recipient) {
                event.to.push(recipient);
            }
        }
        if let Some(worker) = default
            && event.to.contains(&Address::senator(&worker))
            && event.from.as_senator() != Some(&worker)
            && event.meta.get(meta::ACTED_BY).and_then(|v| v.as_str()) != Some(worker.as_str())
            && can_deliver(&roster, &worker, &event.committee)
        {
            let human = human_origin(&roster, event);
            event.meta.insert(SUMMON.into(), serde_json::json!(worker));
            event.meta.insert(DELIVERY.into(), serde_json::json!(human));
        }
    }

    /// A copy of the notification uses a deterministic ID. A retry of the
    /// source append can finish delivery after a partial failure.
    pub(super) async fn deliver_secretary_summon(&self, event: &Event) -> Result<(), HubError> {
        let Some(worker) = summoned_worker(event) else {
            return Ok(());
        };
        if event.committee.as_str() == OFFICE
            || !can_deliver(&self.roster_now(), &worker, &event.committee)
        {
            return Ok(());
        }
        let id = EventId::derived(
            0,
            &format!("secretary-summon:{}:{}", event.committee, event.id),
        );
        let source = SummonSource {
            committee: event.committee.clone(),
            seq: event.seq,
            event_id: event.id.clone(),
        };
        // The public office log contains only an opaque notice. Keep the
        // reference before publishing it so live delivery and replay can
        // authorize access to the source even after a roster change.
        self.store
            .put_registry(&source_key(&id), Some(serde_json::json!(source)))
            .await
            .map_err(log_error)?;
        let notice = NewEvent::new(office_committee(), Kind::Note, Address::Committee, "")
            .with_id(id)
            .to(Address::senator(&worker))
            .with_meta(DELIVERY, serde_json::Value::Null);
        self.commit(notice).await?;
        Ok(())
    }

    pub(crate) fn is_secretary_notice(event: &Event) -> bool {
        event.from == Address::Committee && event.meta.get(DELIVERY).is_some_and(|v| v.is_null())
    }

    pub(crate) async fn read_secretary_notice(
        &self,
        person: &Name,
        event: &mut Event,
    ) -> Result<(), HubError> {
        if !Self::is_secretary_notice(event) {
            return Ok(());
        }
        let recipients = std::mem::take(&mut event.to);
        let [Address::Senator(worker)] = recipients.as_slice() else {
            return Ok(());
        };
        let roster = self.roster_now();
        if roster.owner_of(worker) != Some(person) {
            return Ok(());
        }
        let source = self
            .store
            .registry_value(&source_key(&event.id))
            .await
            .map_err(log_error)?;
        let Some(source) =
            source.and_then(|value| serde_json::from_value::<SummonSource>(value).ok())
        else {
            return Ok(());
        };
        if !can_deliver(&roster, worker, &source.committee) {
            return Ok(());
        }
        let Some(source_event) = self.get(&source.committee, source.seq).await? else {
            return Ok(());
        };
        if source_event.id != source.event_id
            || summoned_worker(&source_event).as_ref() != Some(worker)
        {
            return Ok(());
        }
        // Recheck current authorization after the log and registry awaits.
        let roster = self.roster_now();
        let aliases = self.aliases.read().await;
        if roster.owner_of(worker) != Some(person)
            || !can_deliver(&roster, worker, &source.committee)
            || default_secretary(&aliases, &roster).as_ref() != Some(worker)
        {
            return Ok(());
        }
        let origin = Origin {
            locator: Locator::at(self.senate_path(), source.committee, source_event.from),
            thread: source_event.thread.unwrap_or(source.seq),
        };
        event.to = recipients;
        event.body = source_event.body;
        event.meta.insert(meta::ORIGIN.into(), origin.value());
        event.meta.insert(
            DELIVERY.into(),
            serde_json::json!({
                "seq": source.seq,
                "human": source_event.meta.get(DELIVERY) == Some(&serde_json::Value::Bool(true)),
            }),
        );
        Ok(())
    }

    /// Normal agent authorship would give the first replying agent a seat
    /// and could make it chair. A summoned desk worker signs as the office.
    pub(super) async fn sign_secretary_reply(&self, event: &mut NewEvent) -> Result<(), HubError> {
        let (Some(thread), Some(worker)) = (event.thread, event.from.as_senator()) else {
            return Ok(());
        };
        if event.committee.as_str() == OFFICE
            || !matches!(event.kind, Kind::Answer | Kind::Note)
            || event.on_behalf_of.is_some()
        {
            return Ok(());
        }
        let roster = self.roster_now();
        let aliases = self.aliases.read().await;
        if default_secretary(&aliases, &roster).as_ref() != Some(worker) {
            return Ok(());
        }
        drop(aliases);
        if self
            .thread(&event.committee, thread)
            .await?
            .iter()
            .any(|message| summoned_worker(message).as_ref() == Some(worker))
        {
            let roster = self.roster_now();
            let aliases = self.aliases.read().await;
            if default_secretary(&aliases, &roster).as_ref() != Some(worker) {
                return Ok(());
            }
            if !can_deliver(&roster, worker, &event.committee) {
                return Err(HubError::Rejected(format!(
                    "the secretary cannot read {}",
                    event.committee
                )));
            }
            event
                .meta
                .insert(meta::ACTED_BY.into(), serde_json::json!(worker));
            event.from = Address::Speaker;
        }
        Ok(())
    }
}

fn summoned_worker(event: &Event) -> Option<SenatorName> {
    event.meta.get(SUMMON)?.as_str()?.parse().ok()
}
