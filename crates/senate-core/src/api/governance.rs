//! Wire types of the governance endpoints: proposals, agendas, standing
//! orders and their intake.
//!
//! | Route | Who |
//! | --- | --- |
//! | `GET /v1/committees/{c}/proposals[?state=open\|approved\|rejected\|all]` | committee access |
//! | `GET /v1/committees/{c}/proposals/{root_seq}` | committee access |
//! | `POST /v1/committees/{c}/proposals/{root_seq}/resolve` | a person (see below) |
//! | `GET /v1/committees/{c}/agendas` | committee access |
//! | `PUT /v1/committees/{c}/agendas/{name}` | a person who governs the committee |
//! | `GET /v1/committees/{c}/orders` | committee access |
//! | `POST /v1/committees/{c}/orders/{name}/run` | a person with committee access |
//! | `PUT /v1/committees/{c}/orders/{name}/state` | a person who governs the committee |
//! | `GET /v1/committees/{c}/orders/{name}/matters` | committee access |
//! | `DELETE /v1/committees/{c}/orders/{name}/matters/{matter}` | a person with committee access |
//! | `POST /v1/committees/{c}/orders/{name}/tokens` | a person who governs the committee |
//! | `POST /v1/committees/{c}/orders/{name}/intake` | an `so1.` capability token only |
//! | `POST /v1/orders/runs/claim` | committee access, per run |
//! | `POST /v1/committees/{c}/orders/{name}/runs/{run_id}/complete` | committee access |
//!
//! "A person" is a principal of kind person: never a team, a service, an
//! agent, a guest or a bot. Who governs a committee is its owner or a
//! Senate owner; on the `office` committee, agendas and standing orders are
//! the Senate owner's alone.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::agenda::{AgendaRecord, AgendaState};
use crate::ids::{CommitteeId, EventId, Name, Seq};
use crate::proposal::{OrderRejectionNote, ProposalSummary};
use crate::standing_order::{OrderRunOutcome, OrderScope, StandingOrderRecord};

pub use crate::proposal::ProposalRecord as ProposalDetail;

/// The committee that holds the Senate's own business: agendas and
/// standing orders there are enacted by a Senate owner.
pub const OFFICE_COMMITTEE: &str = "office";

/// What a person does with a proposal: `"approve"`, or
/// `{"reject": {"reason": "…"}}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ProposalAction {
    Approve,
    Reject {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

/// `POST .../proposals/{root_seq}/resolve`. `expected_revision` is the
/// revision the person read; any other current revision is 409 with the
/// current one, so the reader refreshes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveProposalRequest {
    pub action: ProposalAction,
    pub expected_revision: EventId,
}

/// The event the resolution wrote, and the proposal after it. Approving
/// an action proposal also writes its dispatch, a root `request` to the
/// seat: `dispatch_seq`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolveProposalResponse {
    pub event_seq: Seq,
    pub proposal: ProposalDetail,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_seq: Option<Seq>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStateFilter {
    #[default]
    Open,
    Approved,
    Rejected,
    All,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalsQuery {
    #[serde(default)]
    pub state: ProposalStateFilter,
}

/// Proposals, newest first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalsPage {
    pub committee: CommitteeId,
    pub head: Seq,
    pub proposals: Vec<ProposalSummary>,
}

/// Every agenda, most recently set first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgendasPage {
    pub committee: CommitteeId,
    pub agendas: Vec<AgendaRecord>,
}

/// `PUT .../agendas/{name}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutAgendaRequest {
    pub title: String,
    #[serde(default)]
    pub state: AgendaState,
    #[serde(default)]
    pub body: String,
}

/// One pending matter of an order's intake pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMatterView {
    pub matter: String,
    /// The latest delivery's id.
    pub id: String,
    pub body: String,
    /// Bumped by every delivery that changes it.
    pub generation: u64,
    pub received_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// In the active run now.
    #[serde(default)]
    pub in_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMattersPage {
    pub committee: CommitteeId,
    pub order: Name,
    pub matters: Vec<PendingMatterView>,
}

/// The run an order has in flight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveOrderRun {
    pub run_id: EventId,
    pub run_seq: Seq,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matters: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_by: Option<Name>,
}

/// An order with how it is running.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrderView {
    pub order: StandingOrderRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_run: Option<ActiveOrderRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_outcome: Option<OrderRunOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_tick: Option<DateTime<Utc>>,
    pub pending: usize,
    /// The oldest pending matters' keys, at most ten.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_matters: Vec<String>,
    /// People's recent rejections that the next run carries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejections: Vec<OrderRejectionNote>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrdersPage {
    pub committee: CommitteeId,
    pub orders: Vec<OrderView>,
}

/// `POST .../orders/{name}/run`: run now, carrying these pending matters
/// (all pending, up to the batch limit, when empty).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunOrderRequest {
    #[serde(default)]
    pub matters: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOrderResponse {
    pub run_id: EventId,
    pub run_seq: Seq,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matters: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderStateChange {
    Pause,
    Resume,
    Revoke,
}

/// `PUT .../orders/{name}/state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutOrderStateRequest {
    pub change: OrderStateChange,
}

/// `POST .../orders/{name}/tokens`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum OrderTokenAdmin {
    Issue {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    Rotate {
        id: EventId,
    },
    Revoke {
        id: EventId,
    },
    List,
}

/// An intake grant, never with its secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderGrantView {
    pub id: EventId,
    pub committee: CommitteeId,
    pub order: Name,
    pub issued_by: Name,
    pub created_at: DateTime<Utc>,
    pub revoked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderTokenResponse {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<OrderGrantView>,
    /// The new token (`so1.<grant_id>.<hex>`), shown once, on issue and
    /// rotate only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

/// `POST .../orders/{name}/intake`, with `Authorization: Bearer so1.…`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderIntakePayload {
    /// The delivery's idempotency key: 1..=128 printable ASCII.
    pub id: String,
    /// What it is about; the same matter coalesces. Defaults to `id`.
    #[serde(default)]
    pub matter: Option<String>,
    /// At most 16 KiB.
    pub body: String,
}

/// `201` on first delivery, `200` on a retry of the same payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderIntakeReceipt {
    pub id: String,
    pub matter: String,
    pub order: Name,
    pub duplicate: bool,
    /// It waits in the pending pool.
    pub queued: bool,
    /// The run it set off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_seq: Option<Seq>,
}

/// `POST /v1/orders/runs/claim`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimOrderRunRequest {
    pub machine: Name,
}

/// A worktree run, claimed by the machine that runs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimedOrderRun {
    pub committee: CommitteeId,
    pub order: Name,
    pub order_rev: u64,
    pub proposal: Seq,
    pub run_id: EventId,
    pub run_seq: Seq,
    pub scope: OrderScope,
    pub title: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matters: Vec<PendingMatterView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejections: Vec<OrderRejectionNote>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimOrderRunResponse {
    pub run: Option<ClaimedOrderRun>,
}

/// `POST .../orders/{name}/runs/{run_id}/complete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompleteOrderRunRequest {
    pub outcome: OrderRunOutcome,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub proposal_seq: Option<Seq>,
    #[serde(default)]
    pub commit_sha: Option<String>,
    /// The matters it dealt with; empty means every matter it carried
    /// (none on `failed`).
    #[serde(default)]
    pub handled_matters: Vec<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteOrderRunResponse {
    pub recovered: bool,
    /// The completion note, unless a green run was silent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_seq: Option<Seq>,
    /// Matters still pending.
    pub pending: usize,
    /// The follow-up run it set off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_up_seq: Option<Seq>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn requests_parse_strictly() {
        let r: ResolveProposalRequest = serde_json::from_value(json!({
            "action": {"reject": {"reason": "not now"}},
            "expected_revision": EventId::new().to_string(),
        }))
        .unwrap();
        assert!(matches!(r.action, ProposalAction::Reject { .. }));
        let approve: ProposalAction = serde_json::from_value(json!("approve")).unwrap();
        assert_eq!(approve, ProposalAction::Approve);
        assert!(
            serde_json::from_value::<OrderIntakePayload>(
                json!({"id": "a", "body": "b", "extra": 1})
            )
            .is_err()
        );
        let admin: OrderTokenAdmin =
            serde_json::from_value(json!({"action": "issue", "label": "ci"})).unwrap();
        assert!(matches!(admin, OrderTokenAdmin::Issue { .. }));
    }
}
