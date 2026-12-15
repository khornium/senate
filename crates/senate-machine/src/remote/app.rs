//! What the Senate app may ask over a paired device's connection
//! (protocol v5), and with which grant.
//!
//! Three tiers, granted on this Mac at pairing: `app_read` (what the app
//! shows), `app_control` (the person's routine writes and session
//! lifecycle) and `app_speaker` (what the signed app here asks the person
//! to confirm: desk decisions, execution authorizations, approvals). A
//! Speaker-level call also needs the device to say it verified its user
//! just before (Face ID / Touch ID); the device's grant is what makes that
//! word count, so a device without `app_speaker` gets nothing from it.
//!
//! Anything else is refused, and so is any request naming a session: an
//! app acts as the person, never as one of the person's agents. Device
//! pairing and revocation (`remote_control`) stay on this Mac.

use crate::ipc::{Request, SecretaryOp};

use super::Scopes;

/// The grant a request needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppScope {
    Read,
    Control,
    Speaker,
}

impl AppScope {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Control => "control",
            Self::Speaker => "speaker",
        }
    }

    pub(crate) fn granted(self, scopes: &Scopes) -> bool {
        match self {
            Self::Read => scopes.app_read,
            Self::Control => scopes.app_control,
            Self::Speaker => scopes.app_speaker,
        }
    }
}

/// Why a request is not served.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Not something the app may ask from another device.
    NotRemote,
    /// The device's grant does not cover it.
    NoGrant(AppScope),
    /// A Speaker-level act without the device's user verification.
    Unverified,
}

impl Refusal {
    /// The scope the audit records for it.
    pub(crate) fn scope(self) -> &'static str {
        match self {
            Self::NoGrant(scope) => scope.as_str(),
            Self::Unverified => AppScope::Speaker.as_str(),
            Self::NotRemote => "none",
        }
    }

    pub(crate) fn outcome(self) -> &'static str {
        match self {
            Self::NotRemote => "not_remote",
            Self::NoGrant(_) => "no_grant",
            Self::Unverified => "unverified",
        }
    }

    pub(crate) fn message(self) -> String {
        match self {
            Self::NotRemote => "this request is not available from a paired device".into(),
            Self::NoGrant(scope) => format!("device has no app_{} grant", scope.as_str()),
            Self::Unverified => {
                "confirm with Face ID or Touch ID on the device for this Speaker action".into()
            }
        }
    }
}

/// The grant `request` needs, or `None` when no paired device may ask it.
pub(crate) fn required_scope(request: &Request) -> Option<AppScope> {
    use AppScope::{Control, Read, Speaker};

    if crate::daemon::approval_guard::session_selector(request).is_some() {
        return None;
    }
    Some(match request {
        Request::Ping
        | Request::Status
        | Request::Profiles
        | Request::Machines
        | Request::Sessions
        | Request::Stats { .. }
        | Request::SessionHistory { .. }
        | Request::SessionSearch { .. }
        | Request::Timeline { .. }
        | Request::CommitteeThreads { .. }
        | Request::ArchivedCommittees
        | Request::DefaultSecretary
        | Request::Roster
        | Request::Aliases
        | Request::Approvals
        | Request::Inbox { .. }
        | Request::Docket { .. }
        | Request::DeskItem { .. }
        | Request::Conference(
            crate::ipc::ConferenceRequest::List { .. } | crate::ipc::ConferenceRequest::Get { .. },
        )
        | Request::Search { .. }
        | Request::Brief { .. }
        | Request::ChatThread { .. }
        | Request::Desk { set: None }
        | Request::SeatGrants { .. }
        | Request::CommitteeVisibility { .. }
        | Request::CommitteeSeatPolicy { .. }
        | Request::Directory { .. }
        | Request::Memory { .. }
        | Request::Joint(crate::ipc::JointRequest::List { .. })
        | Request::Thread {
            mark_seen: false, ..
        }
        | Request::Secretaries {
            action: SecretaryOp::List,
            ..
        }
        | Request::Proposals { .. }
        | Request::ProposalGet { .. }
        | Request::Agendas { .. }
        | Request::Orders { .. }
        | Request::OrderMatters { .. }
        // What is installed, what is known, and the `[update]` policy in
        // force here. Looks nothing up on the network.
        | Request::UpdateStatus => Read,

        Request::ThreadMutate { operation, .. } if operation.requires_execution_authority() => {
            Speaker
        }

        Request::Thread {
            mark_seen: true, ..
        }
        | Request::Seen { .. }
        | Request::Answer { .. }
        | Request::Take { .. }
        | Request::RecordDecision { .. }
        | Request::Task { .. }
        | Request::ThreadMutate { .. }
        | Request::Say { .. }
        | Request::Ask { .. }
        | Request::Post { .. }
        | Request::Send { .. }
        | Request::Escalate { .. }
        | Request::Duty { .. }
        | Request::Conference(
            crate::ipc::ConferenceRequest::Convene { .. }
            | crate::ipc::ConferenceRequest::Rsvp { .. }
            | crate::ipc::ConferenceRequest::Signoff { .. }
            | crate::ipc::ConferenceRequest::Escalate { .. }
            | crate::ipc::ConferenceRequest::Start { .. }
            | crate::ipc::ConferenceRequest::Post { .. }
            | crate::ipc::ConferenceRequest::Adjourn { .. },
        )
        | Request::Hibernate { .. } | Request::Wake { .. } | Request::Pause { .. }
        | Request::Resume { .. }
        | Request::Stop { .. }
        | Request::Restore { .. }
        | Request::Spawn {
            chair: false,
            secretary: false,
            ..
        }
        | Request::SetAlias { .. }
        | Request::RemoveAlias { .. }
        | Request::SetCard { .. }
        | Request::SessionForget { .. }
        | Request::Replace { .. }
        | Request::OpenCommittee { .. }
        | Request::SetCommitteeVisibility {
            action:
                crate::ipc::CommitteeVisibilityOp::MakePrivate
                | crate::ipc::CommitteeVisibilityOp::RemoveMember { .. },
            ..
        }
        | Request::RestartHost { .. }
        | Request::Joint(crate::ipc::JointRequest::Propose { .. })
        // The person opens or revises a proposal, reports an advisory run
        // they handled, runs an order they enacted, or dismisses a matter.
        | Request::ProposalSubmit { .. }
        | Request::OrderRunComplete { .. }
        | Request::OrderRunNow { .. }
        | Request::OrderMatterDelete { .. } => Control,

        Request::DeskDecide { .. }
        | Request::DeskApproveBatch { .. }
        | Request::Forward { .. }
        | Request::Authorize { .. }
        | Request::Refuse { .. }
        | Request::Approve { .. }
        | Request::ApproveSession { .. }
        | Request::SetUnsafeMode { .. }
        | Request::EnsureSecretary
        | Request::SetChair { .. }
        | Request::Spawn { .. }
        | Request::Desk { set: Some(_) }
        | Request::Secretaries { .. }
        // Speaker-level here (archiving a committee) or acts on who holds
        // authority: seat and batch grants and their revocation, review
        // modes, joint mandates, secretaries and seats.
        | Request::ArchiveCommittee { .. }
        | Request::SetCommitteeVisibility {
            action:
                crate::ipc::CommitteeVisibilityOp::MakePublic
                | crate::ipc::CommitteeVisibilityOp::AddMember { .. },
            ..
        }
        | Request::SeatGrant { .. }
        | Request::SeatGrantRevoke { .. }
        | Request::BatchGrant { .. }
        | Request::BatchRevoke { .. }
        | Request::SetReviewMode { .. }
        | Request::Joint(
            crate::ipc::JointRequest::Open { .. } | crate::ipc::JointRequest::Dissolve { .. },
        )
        | Request::SetSecretarySession { .. }
        | Request::SetCommitteeSeat { .. }
        | Request::SetCommitteeSeatPolicy { .. }
        // Governance that binds the committee or lets an order run (and
        // hand out intake capabilities): verified on the device.
        | Request::ProposalResolve { .. }
        | Request::AgendaPut { .. }
        | Request::OrderStatePut { .. }
        | Request::OrderTokenManage { .. }
        // Replacing Senate's own programs and restarting the daemon, and
        // raising what the daemon may do on its own: the person, verified
        // on the device. The daemon then asks for Touch ID here as well.
        | Request::UpdateApply { .. }
        | Request::UpdatePolicyConfirm { .. } => Speaker,

        // Notably `session_drop` (an upload connection whose reply is a
        // path on this Mac's disk) and `remote_control` (pairing).
        _ => return None,
    })
}

/// Whether a paired device with `scopes` may make `request`.
pub(crate) fn admit(
    request: &Request,
    scopes: &Scopes,
    user_verified: bool,
) -> Result<AppScope, Refusal> {
    let scope = required_scope(request).ok_or(Refusal::NotRemote)?;
    if !scope.granted(scopes) {
        return Err(Refusal::NoGrant(scope));
    }
    if scope == AppScope::Speaker && !user_verified {
        return Err(Refusal::Unverified);
    }
    Ok(scope)
}

/// The request's `op`, for the audit.
pub(crate) fn kind(request: &Request) -> String {
    serde_json::to_value(request)
        .ok()
        .and_then(|value| value.get("op")?.as_str().map(str::to_owned))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::approval_guard::{RequestEffect, request_effect};
    use crate::ipc::SessionSelector;

    fn request(value: serde_json::Value) -> Request {
        serde_json::from_value(value).unwrap()
    }

    fn all() -> Scopes {
        Scopes {
            app_read: true,
            app_control: true,
            app_speaker: true,
            ..Scopes::default()
        }
    }

    /// A paired app opens a terminal with `attach` and `watch` calls,
    /// never as an app request.
    #[test]
    fn a_session_terminal_is_no_app_request() {
        let terminal = request(serde_json::json!({
            "op": "session_terminal", "session_id": "s-1", "attach": true
        }));
        assert_eq!(required_scope(&terminal), None);
        assert_eq!(admit(&terminal, &all(), true), Err(Refusal::NotRemote));
    }

    #[test]
    fn each_tier_needs_its_own_grant_and_speaker_acts_need_verification() {
        let read = request(serde_json::json!({"op": "status"}));
        let write = request(serde_json::json!({
            "op": "answer", "session": {}, "thread": 3, "body": "ok", "committee": "senate"
        }));
        let decide = request(serde_json::json!({"op": "set_unsafe_mode", "enabled": true}));
        let reader = Scopes {
            app_read: true,
            ..Scopes::default()
        };
        assert_eq!(admit(&read, &reader, false), Ok(AppScope::Read));
        assert_eq!(
            admit(&write, &reader, false),
            Err(Refusal::NoGrant(AppScope::Control))
        );
        assert_eq!(
            admit(&read, &Scopes::default(), false),
            Err(Refusal::NoGrant(AppScope::Read))
        );
        assert_eq!(admit(&write, &all(), false), Ok(AppScope::Control));
        assert_eq!(admit(&decide, &all(), false), Err(Refusal::Unverified));
        assert_eq!(admit(&decide, &all(), true), Ok(AppScope::Speaker));
        // Verification is no grant of its own.
        let controller = Scopes {
            app_control: true,
            ..reader
        };
        assert_eq!(
            admit(&decide, &controller, true),
            Err(Refusal::NoGrant(AppScope::Speaker))
        );
        // The pre-v5 terminal grants give nothing here.
        let terminal = Scopes {
            watch: true,
            attach: true,
            ..Scopes::default()
        };
        assert!(admit(&read, &terminal, true).is_err());
    }

    #[test]
    fn governance_reads_and_writes_need_their_grants() {
        let rev = "01JZ0000000000000000000001";
        let cases = [
            (
                serde_json::json!({"op": "proposals", "committee": "senate"}),
                AppScope::Read,
            ),
            (
                serde_json::json!({"op": "proposal_get", "committee": "senate", "root_seq": 4}),
                AppScope::Read,
            ),
            (
                serde_json::json!({"op": "agendas", "committee": "office"}),
                AppScope::Read,
            ),
            (
                serde_json::json!({"op": "orders", "committee": "senate"}),
                AppScope::Read,
            ),
            (
                serde_json::json!({"op": "order_matters", "committee": "senate", "order": "sync"}),
                AppScope::Read,
            ),
            (
                serde_json::json!({
                    "op": "proposal_submit", "committee": "senate", "body": "",
                    "payload": {"v": 1, "title": "t", "resolution": "r", "effect": {"kind": "decision"}}
                }),
                AppScope::Control,
            ),
            (
                serde_json::json!({
                    "op": "order_run_complete", "committee": "senate", "outcome": "finding", "run": 9
                }),
                AppScope::Control,
            ),
            (
                serde_json::json!({"op": "order_run_now", "committee": "senate", "name": "sync"}),
                AppScope::Control,
            ),
            (
                serde_json::json!({
                    "op": "order_matter_delete", "committee": "senate", "name": "sync", "matter": "m1"
                }),
                AppScope::Control,
            ),
            (
                serde_json::json!({
                    "op": "proposal_resolve", "committee": "senate", "root_seq": 4,
                    "action": "approve", "expected_revision": rev
                }),
                AppScope::Speaker,
            ),
            (
                serde_json::json!({
                    "op": "proposal_resolve", "committee": "senate", "root_seq": 4,
                    "action": {"reject": {"reason": "no"}}, "expected_revision": rev
                }),
                AppScope::Speaker,
            ),
            (
                serde_json::json!({
                    "op": "agenda_put", "committee": "senate", "name": "q1", "title": "Q1"
                }),
                AppScope::Speaker,
            ),
            (
                serde_json::json!({
                    "op": "order_state_put", "committee": "senate", "name": "sync", "change": "resume"
                }),
                AppScope::Speaker,
            ),
            (
                serde_json::json!({
                    "op": "order_token_manage", "committee": "senate", "name": "sync",
                    "admin": {"action": "issue", "label": "ci"}
                }),
                AppScope::Speaker,
            ),
        ];
        for (value, scope) in cases {
            let req = request(value.clone());
            assert_eq!(required_scope(&req), Some(scope), "{value}");
            // Speaker acts also need the device's user verification.
            let expected = if scope == AppScope::Speaker {
                Err(Refusal::Unverified)
            } else {
                Ok(scope)
            };
            assert_eq!(admit(&req, &all(), false), expected, "{value}");
            assert_eq!(admit(&req, &all(), true), Ok(scope), "{value}");
            let without = Scopes {
                app_read: scope != AppScope::Read,
                app_control: scope != AppScope::Control,
                app_speaker: scope != AppScope::Speaker,
                ..Scopes::default()
            };
            assert_eq!(
                admit(&req, &without, true),
                Err(Refusal::NoGrant(scope)),
                "{value}"
            );
        }
        // An app acts as the person, never as one of its agents.
        let as_session = request(serde_json::json!({
            "op": "order_run_complete", "session": {"session_id": "s"}, "outcome": "clear"
        }));
        assert!(admit(&as_session, &all(), true).is_err());
    }

    #[test]
    fn update_status_is_a_read_and_applying_or_confirming_is_a_verified_speaker_act() {
        let status = request(serde_json::json!({"op": "update_status"}));
        assert_eq!(required_scope(&status), Some(AppScope::Read));
        let reader = Scopes {
            app_read: true,
            ..Scopes::default()
        };
        assert_eq!(admit(&status, &reader, false), Ok(AppScope::Read));
        assert_eq!(
            admit(&status, &Scopes::default(), true),
            Err(Refusal::NoGrant(AppScope::Read))
        );
        for value in [
            serde_json::json!({"op": "update_apply"}),
            serde_json::json!({"op": "update_apply", "version": "0.38.0", "restart": true}),
            serde_json::json!({"op": "update_apply", "machines": ["macbook"]}),
            serde_json::json!({"op": "update_policy_confirm"}),
            serde_json::json!({
                "op": "update_policy_confirm", "expected": {"mode": "auto", "remote": true}
            }),
        ] {
            let req = request(value.clone());
            assert_eq!(required_scope(&req), Some(AppScope::Speaker), "{value}");
            assert_eq!(
                admit(&req, &all(), false),
                Err(Refusal::Unverified),
                "{value}"
            );
            assert_eq!(admit(&req, &all(), true), Ok(AppScope::Speaker), "{value}");
            let controller = Scopes {
                app_control: true,
                ..reader
            };
            assert_eq!(
                admit(&req, &controller, true),
                Err(Refusal::NoGrant(AppScope::Speaker)),
                "{value}"
            );
        }
    }

    #[test]
    fn a_batched_desk_approval_is_a_verified_speaker_act() {
        let batch = request(serde_json::json!({
            "op": "desk_approve_batch",
            "items": [{"committee": "billing", "seq": 4, "item_id": "01JZ0000000000000000000000", "id": "01JZ0000000000000000000001"}]
        }));
        assert_eq!(required_scope(&batch), Some(AppScope::Speaker));
        assert_eq!(admit(&batch, &all(), false), Err(Refusal::Unverified));
        assert_eq!(admit(&batch, &all(), true), Ok(AppScope::Speaker));
    }

    #[test]
    fn recording_a_decision_is_a_control_act_like_saying() {
        let decide = request(serde_json::json!({
            "op": "record_decision", "committee": "senate", "summary": "Ship it"
        }));
        let say =
            request(serde_json::json!({"op": "say", "session": {}, "kind": "note", "body": "hi"}));
        assert_eq!(required_scope(&decide), Some(AppScope::Control));
        assert_eq!(required_scope(&decide), required_scope(&say));
        assert_eq!(admit(&decide, &all(), false), Ok(AppScope::Control));
    }

    #[test]
    fn pairing_agent_requests_and_session_selectors_stay_local() {
        for value in [
            serde_json::json!({"op": "remote_control", "command": {"op": "devices"}}),
            serde_json::json!({"op": "remote_control", "command": {"op": "pair", "scopes": {"watch": true, "attach": true}, "valid_secs": 60}}),
            serde_json::json!({"op": "watch", "app": true}),
            serde_json::json!({"op": "prune_hosts"}),
            serde_json::json!({"op": "checkpoint", "session": {"session_id": "s"}}),
            // An upload whose reply is a path on this Mac's disk.
            serde_json::json!({"op": "session_drop", "session_id": "s", "name": "a.png", "size": 1}),
            serde_json::json!({"op": "rebind_host", "host": "01JZ0000000000000000000000", "to": "s"}),
        ] {
            let request = serde_json::from_value::<Request>(value).expect("valid request");
            assert_eq!(admit(&request, &all(), true), Err(Refusal::NotRemote));
        }
        let as_agent = request(serde_json::json!({
            "op": "answer", "session": {"session_id": "agent"}, "thread": 3, "body": "ok"
        }));
        assert_eq!(admit(&as_agent, &all(), true), Err(Refusal::NotRemote));
        assert_eq!(
            crate::daemon::approval_guard::session_selector(&as_agent),
            Some(&SessionSelector {
                session_id: Some("agent".into()),
                claude_pid: None,
            })
        );
        // What the person may do from the device is never a session's.
        for value in [
            serde_json::json!({"op": "directory", "session": {"session_id": "agent"}}),
            serde_json::json!({"op": "memory", "session": {"session_id": "agent"}}),
            serde_json::json!({"op": "set_card", "session": {"session_id": "agent"}, "target": {"kind": "own"}, "document": "x"}),
            serde_json::json!({"op": "joint", "do": "propose", "session": {"session_id": "agent"}, "mandate": {"name": "audit", "committees": ["a", "b"]}, "reason": "r"}),
            serde_json::json!({"op": "joint", "do": "list", "session": {"session_id": "agent"}}),
        ] {
            let request = serde_json::from_value::<Request>(value.clone()).expect("a request");
            assert!(
                crate::daemon::approval_guard::session_selector(&request).is_some(),
                "{value}"
            );
            assert_eq!(
                admit(&request, &all(), true),
                Err(Refusal::NotRemote),
                "{value}"
            );
        }
    }

    /// What the person does on this Mac they do from the device too, each
    /// with the grant it needs: reads, routine writes, and the Speaker's
    /// acts (grants, review modes, joint mandates, seats) only verified.
    #[test]
    fn remote_scope_matrix_matches_the_persons_own_reach() {
        let read = Scopes {
            app_read: true,
            ..Scopes::default()
        };
        let control = Scopes {
            app_control: true,
            ..read
        };
        let cases = [
            (
                serde_json::json!({"op": "seat_grants", "committee": "senate"}),
                AppScope::Read,
            ),
            (
                serde_json::json!({"op": "directory", "session": {}}),
                AppScope::Read,
            ),
            (
                serde_json::json!({"op": "memory", "session": {}}),
                AppScope::Read,
            ),
            (
                serde_json::json!({"op": "set_alias", "alias": "x", "senator": "y"}),
                AppScope::Control,
            ),
            (
                serde_json::json!({"op": "remove_alias", "primary": "y", "alias": "x"}),
                AppScope::Control,
            ),
            (
                serde_json::json!({"op": "set_card", "session": {}, "target": {"kind": "own"}, "document": "x"}),
                AppScope::Control,
            ),
            (
                serde_json::json!({"op": "session_forget", "session_id": "s"}),
                AppScope::Control,
            ),
            (
                serde_json::json!({"op": "replace", "senator": "main"}),
                AppScope::Control,
            ),
            (
                serde_json::json!({"op": "open_committee", "committee": "senate"}),
                AppScope::Control,
            ),
            (
                serde_json::json!({"op": "restart_host", "senator": "main", "host": "01JZ0000000000000000000000", "force": false}),
                AppScope::Control,
            ),
            (
                serde_json::json!({"op": "archive_committee", "committee": "senate", "archived": true}),
                AppScope::Speaker,
            ),
            (
                serde_json::json!({
                    "op": "seat_grant",
                    "committee": "senate",
                    "target_seat": "codex-01a2",
                    "grantee": "bob",
                    "expires_at": "2026-12-30T18:00:00Z",
                    "id": "01JZ0000000000000000000000"
                }),
                AppScope::Speaker,
            ),
            (
                serde_json::json!({
                    "op": "seat_grant_revoke",
                    "committee": "senate",
                    "grant_id": "01JZ0000000000000000000000",
                    "id": "01JZ0000000000000000000001"
                }),
                AppScope::Speaker,
            ),
            (
                serde_json::json!({"op": "set_review_mode"}),
                AppScope::Speaker,
            ),
            (
                serde_json::json!({
                    "op": "set_committee_seat", "committee": "senate", "senator": "bob",
                    "action": "join", "id": "01JZ0000000000000000000000"
                }),
                AppScope::Speaker,
            ),
            (
                serde_json::json!({"op": "joint", "do": "list", "session": {}}),
                AppScope::Read,
            ),
            (
                serde_json::json!({
                    "op": "joint", "do": "propose", "session": {},
                    "mandate": {"name": "audit", "committees": ["a", "b"]}, "reason": "r"
                }),
                AppScope::Control,
            ),
            (
                serde_json::json!({
                    "op": "joint", "do": "open",
                    "mandate": {"name": "audit", "committees": ["a", "b"]}
                }),
                AppScope::Speaker,
            ),
            (
                serde_json::json!({"op": "joint", "do": "dissolve", "name": "audit"}),
                AppScope::Speaker,
            ),
        ];
        let mut checked = 0;
        for (value, scope) in cases {
            let Ok(request) = serde_json::from_value::<Request>(value.clone()) else {
                panic!("{value} should be a request");
            };
            assert_eq!(required_scope(&request), Some(scope), "{value}");
            // As in `speaker_tier_is_exactly_the_presence_effect`.
            let effect = request_effect(&request);
            if effect == RequestEffect::Presence {
                assert_eq!(scope, AppScope::Speaker, "{value}");
            } else if scope == AppScope::Speaker {
                assert!(effect.requires_operator(), "{value}");
            }
            match scope {
                AppScope::Read => {
                    assert_eq!(admit(&request, &read, false), Ok(scope), "{value}");
                    assert_eq!(
                        admit(&request, &Scopes::default(), true),
                        Err(Refusal::NoGrant(scope)),
                        "{value}"
                    );
                }
                AppScope::Control => {
                    assert_eq!(admit(&request, &control, false), Ok(scope), "{value}");
                    assert_eq!(
                        admit(&request, &read, true),
                        Err(Refusal::NoGrant(scope)),
                        "{value}"
                    );
                }
                AppScope::Speaker => {
                    assert_eq!(admit(&request, &all(), true), Ok(scope), "{value}");
                    assert_eq!(
                        admit(&request, &all(), false),
                        Err(Refusal::Unverified),
                        "{value}"
                    );
                    assert_eq!(
                        admit(&request, &control, true),
                        Err(Refusal::NoGrant(scope)),
                        "{value}"
                    );
                }
            }
            checked += 1;
        }
        assert_eq!(checked, 19);
    }

    /// Whatever the signed app on this Mac must have the person confirm
    /// needs the Speaker grant and verification from a device too, and
    /// nothing the person could do without that confirmation does.
    #[test]
    fn speaker_tier_is_exactly_the_presence_effect() {
        for value in [
            serde_json::json!({"op": "status"}),
            serde_json::json!({"op": "sessions"}),
            serde_json::json!({"op": "approvals"}),
            serde_json::json!({"op": "roster"}),
            serde_json::json!({"op": "thread", "session": {}, "thread": 1}),
            serde_json::json!({"op": "thread", "session": {}, "thread": 1, "mark_seen": true}),
            serde_json::json!({"op": "say", "session": {}, "kind": "note", "body": "hi"}),
            serde_json::json!({"op": "take", "session": {}, "thread": 1}),
            serde_json::json!({"op": "pause", "senator": "main"}),
            serde_json::json!({"op": "stop", "senator": "main"}),
            serde_json::json!({"op": "desk"}),
            serde_json::json!({"op": "desk", "set": ["alice"]}),
            serde_json::json!({"op": "approve", "id": "a", "decision": "allow"}),
            serde_json::json!({"op": "approve_session", "senator": "main", "decision": "allow"}),
            serde_json::json!({"op": "set_unsafe_mode", "enabled": true}),
            serde_json::json!({"op": "set_unsafe_mode", "enabled": false}),
            serde_json::json!({"op": "ensure_secretary"}),
            serde_json::json!({"op": "authorize", "committee": "senate", "seq": 4}),
            serde_json::json!({"op": "forward", "session": {}, "committee": "senate", "seq": 4}),
            serde_json::json!({"op": "refuse", "session": {}, "committee": "senate", "seq": 4, "reason": "no"}),
            serde_json::json!({"op": "secretaries", "session": {}, "action": "list"}),
            serde_json::json!({"op": "secretaries", "session": {}, "action": "grant_proxy"}),
            serde_json::json!({"op": "secretaries", "session": {}, "action": "remove"}),
            serde_json::json!({"op": "spawn", "committee": "senate", "cwd": "/tmp"}),
            serde_json::json!({"op": "spawn", "committee": "senate", "cwd": "/tmp", "chair": true}),
        ] {
            let request = request(value.clone());
            let Some(scope) = required_scope(&request) else {
                panic!("{value} should be available remotely");
            };
            let effect = request_effect(&request);
            if effect == RequestEffect::Presence {
                assert_eq!(scope, AppScope::Speaker, "{value}");
            } else if scope == AppScope::Speaker {
                // Only acts that shrink authority sit above their local
                // effect (disabling unsafe mode, removing a secretary).
                assert!(effect.requires_operator(), "{value}");
            }
        }
    }
}
