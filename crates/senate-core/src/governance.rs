//! What a committee has enacted: [`proposal`](crate::proposal)s,
//! [`agenda`](crate::agenda)s and
//! [`standing_order`](crate::standing_order)s, folded together from its log
//! ([`GovernanceFold`]), and the text rules they share.
//!
//! An agenda or a standing order counts only when the event that carries it
//! is the server's: an agenda written by a person (directly, or as the
//! approval of a proposal), a standing order only as the approval of a
//! proposal enacting exactly that order (or a later state change of it).

use crate::action::ActionFold;
use crate::address::Address;
use crate::agenda::{AgendaFold, AgendaRecord};
use crate::event::{Event, meta};
use crate::ids::Seq;
use crate::proposal::{ProposalEffect, ProposalFold, ProposalState};
use crate::standing_order::{StandingOrderFold, StandingOrderRecord};
use crate::worker::is_display_control;

/// One display-safe line of 1..=`max` characters, not blank.
pub fn check_line(field: &str, text: &str, max: usize) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err(format!("{field} is empty"));
    }
    let chars = text.chars().count();
    if chars > max {
        return Err(format!("{field} is {chars} characters; at most {max}"));
    }
    if text.chars().any(is_display_control) {
        return Err(format!("{field} must be one line of printable text"));
    }
    Ok(())
}

/// Display-safe text of 1..=`max` characters, not blank: lines and tabs,
/// no other control or format characters.
pub fn check_block(field: &str, text: &str, max: usize) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err(format!("{field} is empty"));
    }
    let chars = text.chars().count();
    if chars > max {
        return Err(format!("{field} is {chars} characters; at most {max}"));
    }
    check_text(field, text)
}

/// Text with no control or format characters but line breaks and tabs.
pub fn check_text(field: &str, text: &str) -> Result<(), String> {
    if text
        .chars()
        .any(|c| !matches!(c, '\n' | '\t') && is_display_control(c))
    {
        return Err(format!("{field} holds control characters"));
    }
    Ok(())
}

/// Proposals, agendas and standing orders, folded from one committee's log
/// in seq order.
#[derive(Debug, Clone, Default)]
pub struct GovernanceFold {
    head: Seq,
    proposals: ProposalFold,
    actions: ActionFold,
    agendas: AgendaFold,
    orders: StandingOrderFold,
}

impl GovernanceFold {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn head(&self) -> Seq {
        self.head
    }

    pub fn proposals(&self) -> &ProposalFold {
        &self.proposals
    }

    pub fn agendas(&self) -> &AgendaFold {
        &self.agendas
    }

    /// Action dispatches, receipts, attested commits and outcome points.
    pub fn actions(&self) -> &ActionFold {
        &self.actions
    }

    pub fn orders(&self) -> &StandingOrderFold {
        &self.orders
    }

    /// Fold one event; one at or below [`Self::head`] is ignored.
    pub fn observe(&mut self, event: &Event) {
        if event.seq <= self.head {
            return;
        }
        self.head = event.seq;
        if event.is_simulated() {
            return;
        }
        self.proposals.observe(event);
        self.actions.observe(event);
        // Written as a person, never as an agent, the Speaker or the
        // server's other addresses.
        if !matches!(event.from, Address::Senator(_)) {
            return;
        }
        if event.meta.contains_key(meta::AGENDA)
            && let Some(record) = AgendaRecord::of(event)
            && self.agenda_is_backed(&record, event)
        {
            self.agendas.apply(record);
        }
        if event.meta.contains_key(meta::STANDING_ORDER)
            && let Some(record) = StandingOrderRecord::of(event)
            && self.order_is_backed(&record)
        {
            self.orders.apply(record);
        }
    }

    /// An agenda naming a proposal is that proposal's approved effect.
    fn agenda_is_backed(&self, record: &AgendaRecord, event: &Event) -> bool {
        let Some(root) = record.proposal else {
            return event.from.as_senator().map(|s| s.name()) == Some(&record.updated_by);
        };
        self.proposals.get(root).is_some_and(|p| {
            p.state == ProposalState::Approved
                && p.resolved_seq == Some(event.seq)
                && matches!(&p.effect, ProposalEffect::Agenda { spec } if spec.name == record.name)
        })
    }

    /// A standing order is the approved effect of the proposal it names.
    fn order_is_backed(&self, record: &StandingOrderRecord) -> bool {
        self.proposals.get(record.proposal).is_some_and(|p| {
            p.state == ProposalState::Approved
                && matches!(&p.effect, ProposalEffect::StandingOrder { spec } if spec.name == record.spec.name)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agenda::{AgendaSpec, AgendaState};
    use crate::event::{Kind, NewEvent};
    use crate::ids::{CommitteeId, Name};
    use crate::proposal::{ProposalPayload, ProposalVote};
    use crate::standing_order::{OrderSchedule, OrderScope, OrderState, StandingOrderSpec};
    use chrono::Utc;

    fn c() -> CommitteeId {
        CommitteeId::new("c").unwrap()
    }

    fn wendell() -> Name {
        Name::new("wendell").unwrap()
    }

    fn spec() -> StandingOrderSpec {
        StandingOrderSpec {
            name: Name::new("sync").unwrap(),
            title: "Sync".into(),
            prompt: "Sync it.".into(),
            scope: OrderScope::Advisory,
            schedule: Some(OrderSchedule {
                cron: "0 9 * * *".into(),
                tz: None,
                silent_when_green: false,
            }),
            intake: None,
            state: OrderState::Active,
        }
    }

    fn record(proposal: Seq) -> StandingOrderRecord {
        StandingOrderRecord {
            spec: spec(),
            revision: 1,
            approved_by: wendell(),
            proposal,
            state_changed_by: None,
            seq: Seq::ZERO,
            updated_at: Utc::now(),
        }
    }

    struct Log(GovernanceFold, u64);

    impl Log {
        fn push(&mut self, e: NewEvent) -> Event {
            self.1 += 1;
            let event = e.into_event(Seq(self.1), Utc::now());
            self.0.observe(&event);
            event
        }
    }

    #[test]
    fn an_order_counts_only_as_an_approved_proposals_effect() {
        let mut log = Log(GovernanceFold::new(), 0);
        let person = Address::senior(&wendell());
        // No proposal behind it: ignored.
        log.push(
            NewEvent::new(c(), Kind::Note, person.clone(), "forged")
                .with_meta(meta::STANDING_ORDER, record(Seq(99)).value()),
        );
        assert!(log.0.orders().get(&spec().name).is_none());

        let payload = ProposalPayload {
            v: 1,
            title: "Enact sync".into(),
            resolution: "Sync daily".into(),
            effect: ProposalEffect::StandingOrder { spec: spec() },
            origin_order: None,
            origin_order_rev: None,
            matters: Vec::new(),
            supersedes: None,
        };
        let root = log.push(
            NewEvent::new(c(), Kind::Note, "senator::claude".parse().unwrap(), "why")
                .with_meta(meta::PROPOSAL, payload.value()),
        );
        // An agenda claiming the same proposal is not its effect.
        let agenda = crate::agenda::AgendaRecord::new(
            AgendaSpec {
                name: Name::new("a").unwrap(),
                title: "A".into(),
                state: AgendaState::Active,
                body: String::new(),
            },
            wendell(),
            Some(root.seq),
        );
        log.push(
            NewEvent::new(c(), Kind::Note, person.clone(), "")
                .with_meta(meta::AGENDA, agenda.value()),
        );
        assert!(log.0.agendas().active().is_empty());

        log.push(
            NewEvent::new(c(), Kind::Note, person, "enacted")
                .in_thread(root.seq)
                .with_meta(meta::STANDING_ORDER, record(root.seq).value())
                .with_meta(
                    meta::PROPOSAL_VOTE,
                    ProposalVote::Approved {
                        by: wendell(),
                        revision: root.id.clone(),
                    }
                    .value(),
                ),
        );
        assert_eq!(log.0.orders().active().count(), 1);
        assert_eq!(log.0.orders().next_revision(&spec().name), 2);
    }
}
