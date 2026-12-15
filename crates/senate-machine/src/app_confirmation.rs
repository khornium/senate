//! Per-request confirmation from the signed macOS application.

use senate_core::{EventId, Locale};
use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::Paths;

pub const LIFETIME: Duration = Duration::from_secs(60);

#[derive(Serialize, Deserialize)]
pub struct Prompt {
    pub id: EventId,
    pub display: String,
    pub reason: String,
    pub age_seconds: u64,
}

#[cfg(target_os = "macos")]
pub(crate) use queue::{ConfirmedRequest, EnqueueError, Queue};

#[cfg(target_os = "macos")]
mod queue {
    use super::*;
    use crate::ipc::Request;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;
    use tokio::sync::oneshot;

    const CAPACITY: usize = 16;
    const APP_RECENCY: Duration = Duration::from_secs(5);
    /// The most a prompt's display text runs to.
    const DISPLAY_LIMIT: usize = 16 * 1024;

    #[derive(Default)]
    pub(crate) struct Queue {
        state: Mutex<State>,
        helper: tokio::sync::Mutex<()>,
    }

    #[derive(Default)]
    struct State {
        last_app_poll: Option<Instant>,
        waiting: BTreeMap<EventId, Pending>,
    }

    pub(crate) struct ConfirmedRequest(Request);

    impl ConfirmedRequest {
        pub(crate) fn into_request(self) -> Request {
            self.0
        }
    }

    struct Pending {
        request: Request,
        display: String,
        reason: String,
        created: Instant,
        result: oneshot::Sender<Option<ConfirmedRequest>>,
    }

    pub(crate) struct Ticket {
        id: EventId,
        queue: Arc<Queue>,
        pub(crate) reply: oneshot::Receiver<Option<ConfirmedRequest>>,
    }

    #[derive(Debug, Eq, PartialEq)]
    pub(crate) enum EnqueueError {
        AppUnavailable,
        Busy,
        RequestTooLarge,
    }

    impl State {
        fn expire(&mut self, now: Instant) {
            self.waiting
                .retain(|_, item| now.duration_since(item.created) < LIFETIME);
        }
    }

    impl Queue {
        pub(crate) fn accept_signed_app(&self, request: Request) -> ConfirmedRequest {
            ConfirmedRequest(request)
        }

        pub(crate) async fn authenticate_helper(
            &self,
            home: &std::path::Path,
            request: Request,
            reason: &str,
        ) -> Option<ConfirmedRequest> {
            let _exclusive = self.helper.try_lock().ok()?;
            macos::authenticate_helper(home, reason)
                .await
                .then_some(ConfirmedRequest(request))
        }

        #[cfg(test)]
        pub(crate) fn enqueue(
            self: &Arc<Self>,
            request: Request,
            reason: &str,
        ) -> Result<Ticket, EnqueueError> {
            self.enqueue_with_detail(request, reason, None)
        }

        pub(crate) fn enqueue_with_detail(
            self: &Arc<Self>,
            request: Request,
            reason: &str,
            detail: Option<&str>,
        ) -> Result<Ticket, EnqueueError> {
            let value =
                serde_json::to_value(&request).map_err(|_| EnqueueError::RequestTooLarge)?;
            let display =
                serde_json::to_string_pretty(&value).map_err(|_| EnqueueError::RequestTooLarge)?;
            // Keep untrusted text visibly escaped in the signed app's prompt.
            let mut escaped = String::with_capacity(display.len());
            for ch in display.chars() {
                if ch.is_ascii() {
                    escaped.push(ch);
                } else {
                    escaped.extend(ch.escape_unicode());
                }
            }
            let display = match detail.filter(|text| !text.is_empty()) {
                Some(extra) => {
                    let mut escaped_extra = String::with_capacity(extra.len());
                    for ch in extra.chars() {
                        if ch.is_ascii() {
                            escaped_extra.push(ch);
                        } else {
                            escaped_extra.extend(ch.escape_unicode());
                        }
                    }
                    format!("{reason}\n\n{escaped_extra}\n\n{escaped}")
                }
                None => format!("{reason}\n\n{escaped}"),
            };
            // The request dump is detail for an app that shows it; the reason
            // is what the person approves. A request too large to show (a
            // cleanup plan of a whole Senate) is shown by its reason alone,
            // never refused for its size.
            let display = if display.len() > DISPLAY_LIMIT {
                format!(
                    "{reason}\n\n(the request, {} bytes, is too large to show here)",
                    escaped.len()
                )
            } else {
                display
            };
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            let now = Instant::now();
            state.expire(now);
            if !state
                .last_app_poll
                .is_some_and(|last| now.duration_since(last) < APP_RECENCY)
            {
                return Err(EnqueueError::AppUnavailable);
            }
            if state.waiting.len() >= CAPACITY {
                return Err(EnqueueError::Busy);
            }
            let id = EventId::new();
            let (result, reply) = oneshot::channel();
            state.waiting.insert(
                id.clone(),
                Pending {
                    request,
                    display,
                    reason: reason.to_owned(),
                    created: now,
                    result,
                },
            );
            Ok(Ticket {
                id,
                queue: self.clone(),
                reply,
            })
        }

        #[cfg(debug_assertions)]
        pub(crate) fn confirm_fixture(&self) -> Option<bool> {
            self.answer_fixture(true).map(|(answered, _)| answered)
        }

        /// Answer the oldest prompt as the app would, with its reason.
        #[cfg(debug_assertions)]
        pub(crate) fn answer_fixture(&self, approved: bool) -> Option<(bool, String)> {
            self.poll()
                .first()
                .map(|prompt| (self.respond(&prompt.id, approved), prompt.reason.clone()))
        }

        /// The prompts waiting, counted as the app polls them (which also
        /// makes the app present for the next five seconds).
        #[cfg(debug_assertions)]
        pub(crate) fn pending_fixture(&self) -> usize {
            self.poll().len()
        }

        // Only messages from the code-authenticated app reach these methods.
        pub(super) fn poll(&self) -> Vec<Prompt> {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            let now = Instant::now();
            state.last_app_poll = Some(now);
            state.expire(now);
            let mut waiting: Vec<_> = state.waiting.iter().collect();
            waiting.sort_by_key(|(_, pending)| pending.created);
            waiting
                .into_iter()
                .map(|(id, item)| Prompt {
                    id: id.clone(),
                    display: item.display.clone(),
                    reason: item.reason.clone(),
                    age_seconds: now.duration_since(item.created).as_secs(),
                })
                .collect()
        }

        pub(super) fn respond(&self, id: &EventId, approved: bool) -> bool {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.expire(Instant::now());
            let Some(pending) = state.waiting.remove(id) else {
                return false;
            };
            pending
                .result
                .send(approved.then_some(ConfirmedRequest(pending.request)))
                .is_ok()
        }
    }

    impl Drop for Ticket {
        fn drop(&mut self) {
            self.queue
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .waiting
                .remove(&self.id);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn approval_is_bound_to_one_queued_request() {
            let queue = Arc::new(Queue::default());
            assert!(matches!(
                queue.enqueue(Request::Ping, "test terminal"),
                Err(EnqueueError::AppUnavailable)
            ));
            assert!(queue.poll().is_empty());
            let mut first = queue.enqueue(Request::Ping, "test terminal").unwrap();
            let mut second = queue.enqueue(Request::Status, "test terminal").unwrap();
            assert_ne!(first.id, second.id);
            assert!(!queue.respond(&EventId::new(), true));
            assert!(queue.respond(&first.id, true));
            assert!(matches!(
                first.reply.try_recv(),
                Ok(Some(ConfirmedRequest(Request::Ping)))
            ));
            assert!(!queue.respond(&first.id, true));
            assert!(queue.respond(&second.id, false));
            assert!(matches!(second.reply.try_recv(), Ok(None)));
        }

        #[test]
        fn dropped_or_expired_requests_cannot_be_approved() {
            let queue = Arc::new(Queue::default());
            queue.poll();
            let dropped = queue.enqueue(Request::Ping, "test terminal").unwrap();
            let id = dropped.id.clone();
            drop(dropped);
            assert!(!queue.respond(&id, true));
            let expired = queue.enqueue(Request::Ping, "test terminal").unwrap();
            queue
                .state
                .lock()
                .unwrap()
                .waiting
                .get_mut(&expired.id)
                .unwrap()
                .created -= LIFETIME;
            assert!(!queue.respond(&expired.id, true));
        }

        #[test]
        fn a_request_too_large_to_show_is_shown_by_its_reason() {
            // A whole Senate's cleanup plan runs to about 100 KB.
            let queue = Arc::new(Queue::default());
            queue.poll();
            let big = Request::SetCard {
                session: Default::default(),
                target: crate::ipc::CardTarget::Own,
                document: "x".repeat(100_000),
            };
            let mut ticket = queue
                .enqueue(big, "Senate cleanup: unseat 110")
                .expect("a large request is still put to the app");
            let prompt = queue.poll().pop().expect("the app sees it");
            assert!(
                prompt.display.len() <= DISPLAY_LIMIT,
                "{}",
                prompt.display.len()
            );
            assert!(prompt.display.starts_with("Senate cleanup: unseat 110"));
            assert_eq!(prompt.reason, "Senate cleanup: unseat 110");
            assert!(queue.respond(&ticket.id, true));
            assert!(matches!(
                ticket.reply.try_recv(),
                Ok(Some(ConfirmedRequest(Request::SetCard { .. })))
            ));
        }

        #[test]
        fn enqueue_with_detail_keeps_reason_short_and_preserves_detail_in_display() {
            let queue = Arc::new(Queue::default());
            queue.poll();
            let reason = "forward and authorize office #272 for lama-ludo-ios::main once";
            let detail = "Secretary: [senator::codex-01a216b1]\nSummary: https://example.com/pr/23";
            let mut ticket = queue
                .enqueue_with_detail(Request::Ping, reason, Some(detail))
                .expect("prompt queued");
            let prompt = queue.poll().pop().expect("the app sees it");
            assert_eq!(prompt.reason, reason);
            assert!(!prompt.reason.contains("https://"));
            assert!(prompt.display.starts_with(reason));
            assert!(prompt.display.contains("https://example.com/pr/23"));
            assert!(queue.respond(&ticket.id, true));
            assert!(matches!(
                ticket.reply.try_recv(),
                Ok(Some(ConfirmedRequest(Request::Ping)))
            ));
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn request_reason(
    request: &crate::ipc::Request,
    requester: &str,
    locale: Locale,
) -> String {
    use crate::ipc::Request;
    use senate_observe::AdminRequest;
    let action = match request {
        Request::ApproveSession { senator, decision } => locale.pick(
            format!("对 {senator} 的权限提示执行 {decision:?}"),
            format!("{decision:?} permission prompt for {senator}"),
        ),
        Request::Approve { id, decision } => locale.pick(
            format!("对权限提示 {id} 执行 {decision:?}"),
            format!("{decision:?} permission prompt {id}"),
        ),
        Request::AuthorizeNativeAuthority { session_id, .. } => locale.pick(
            format!("授权本地席位 {session_id}"),
            format!("Authorize native seat {session_id}"),
        ),
        Request::DeskWorker {
            command:
                senate_core::worker::Admin::Issue {
                    worker,
                    committees,
                    desk_inbox,
                },
        } => {
            let names = committees
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let mut scopes = Vec::new();
            if !names.is_empty() {
                scopes.push(locale.pick(format!("委员会 {names}"), format!("committees {names}")));
            }
            if let Some(inbox) = desk_inbox {
                scopes.push(locale.pick(
                    format!("{inbox} 的桌面收件"),
                    format!("desk intake in {inbox}"),
                ));
            }
            let joined = scopes.join(locale.pick("和", " and "));
            locale.pick(
                format!("为 {worker} 签发限定范围的桌面工作者凭据（{joined}）"),
                format!("Issue a scoped desk-worker credential for {worker} with {joined}"),
            )
        }
        Request::DeskWorker {
            command: senate_core::worker::Admin::Rotate { id },
        } => locale.pick(
            format!("轮换桌面工作者凭据 {id} 的密钥"),
            format!("Rotate the secret for desk-worker credential {id}"),
        ),
        Request::DeskWorker {
            command: senate_core::worker::Admin::Revoke { id },
        } => locale.pick(
            format!("吊销桌面工作者凭据 {id}"),
            format!("Revoke desk-worker credential {id}"),
        ),
        Request::ObserveAdmin {
            command: AdminRequest::Create { grant },
        } => {
            let committees = if grant.all_committees {
                locale.pick("所有委员会", "all committees").into()
            } else {
                grant
                    .committees
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            locale.pick(
                format!(
                    "为 {committees} 创建名为 {:?} 的 Observe {:?} 访问授权",
                    grant.name, grant.scope
                ),
                format!(
                    "Create Observe {:?} access named {:?} for {committees}",
                    grant.scope, grant.name
                ),
            )
        }
        Request::ObserveAdmin {
            command: AdminRequest::Publish { committee, seq, .. },
        } => locale.pick(
            format!("向符合条件的观察者发布 {committee} #{seq} 的预览"),
            format!("Publish the preview of {committee} #{seq} to eligible observers"),
        ),
        Request::CleanupApply { plan } => plan.summary(locale),
        Request::Secretaries {
            action,
            for_,
            secretary,
            expires_at,
            ..
        } => {
            let principal = for_
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| locale.pick("所选主体", "the selected principal").into());
            let secretary = secretary
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| locale.pick("该 secretary", "the secretary").into());
            match action {
                crate::ipc::SecretaryOp::GrantProxy => {
                    let ttl = expires_at
                        .map(|ts| {
                            locale.pick(
                                format!("，有效期至 {}", ts.to_rfc3339()),
                                format!(" until {}", ts.to_rfc3339()),
                            )
                        })
                        .unwrap_or_default();
                    locale.pick(
                        format!("为 {principal} 向 {secretary} 授予执行代理权限{ttl}"),
                        format!("Grant execution proxy to {secretary} for {principal}{ttl}"),
                    )
                }
                crate::ipc::SecretaryOp::RevokeProxy => locale.pick(
                    format!("撤销 {secretary} 为 {principal} 持有的执行代理权限"),
                    format!("Revoke execution proxy from {secretary} for {principal}"),
                ),
                _ => locale.pick(
                    format!("为 {principal} 对 secretary {secretary} 执行 {action:?}"),
                    format!("{action:?} {secretary} as a secretary for {principal}"),
                ),
            }
        }
        Request::SetUnsafeMode { enabled: true } => locale
            .pick(
                "启用 unsafe_ignore_execution_auth（绕过本地执行授权检查）",
                "Enable unsafe_ignore_execution_auth (bypass local execution authorization check)",
            )
            .into(),
        Request::SetUnsafeMode { enabled: false } => locale
            .pick(
                "关闭 unsafe_ignore_execution_auth",
                "Disable unsafe_ignore_execution_auth",
            )
            .into(),
        Request::SetSecretarySession {
            target_session,
            senator,
            appointed,
            ..
        } => {
            let who = senator
                .as_ref()
                .map(ToString::to_string)
                .or_else(|| target_session.clone())
                .unwrap_or_else(|| locale.pick("该会话", "the session").into());
            if *appointed {
                locale.pick(
                    format!("任命 {who} 加入 secretary 团队"),
                    format!("Appoint {who} on the secretary team"),
                )
            } else {
                locale.pick(
                    format!("将 {who} 移出 secretary 团队"),
                    format!("Dismiss {who} on the secretary team"),
                )
            }
        }
        Request::EnsureSecretary => locale
            .pick(
                "启动或恢复默认 secretary",
                "Start or restore the default secretary",
            )
            .into(),
        Request::Desk { set: Some(_) } => locale
            .pick(
                "更改 Speaker 的桌面工作者",
                "Change the Speaker's desk workers",
            )
            .into(),
        Request::DeskDecide {
            committee,
            seq,
            decision: crate::ipc::DeskDecision::ForwardAndAuthorize { .. },
            ..
        } => locale.pick(
            format!("转发并授权执行桌面事项 {committee} #{seq}"),
            format!("Forward and authorize execution for desk item {committee} #{seq}"),
        ),
        Request::DeskApproveBatch { items, .. } => {
            let list = items
                .iter()
                .map(|i| format!("{} #{}", i.committee, i.seq))
                .collect::<Vec<_>>()
                .join(", ");
            let n = items.len();
            locale.pick(
                format!("一次性转发并授权执行 {n} 个桌面事项：{list}"),
                format!("Forward and authorize execution for {n} desk items once: {list}"),
            )
        }
        Request::DeskDecide { committee, seq, .. } => locale.pick(
            format!("裁决桌面事项 {committee} #{seq}"),
            format!("Decide desk item {committee} #{seq}"),
        ),
        Request::Forward {
            committee,
            seq,
            authorize: true,
            ..
        } => locale.pick(
            format!("转发并授权桌面事项 {committee} #{seq}"),
            format!("Forward and authorize desk item {committee} #{seq}"),
        ),
        Request::Forward { committee, seq, .. } => locale.pick(
            format!("转发桌面事项 {committee} #{seq}"),
            format!("Forward desk item {committee} #{seq}"),
        ),
        Request::Refuse { committee, seq, .. } => locale.pick(
            format!("拒绝桌面事项 {committee} #{seq}"),
            format!("Refuse desk item {committee} #{seq}"),
        ),
        Request::ThreadMutate {
            committee,
            thread,
            operation,
            ..
        } => match operation {
            senate_core::api::ThreadOperation::Forward { to, .. } => locale.pick(
                format!("转发并授权 {committee} #{thread} 给 {to}"),
                format!("Forward and authorize {committee} #{thread} for {to}"),
            ),
            senate_core::api::ThreadOperation::Authorize { refuse: true } => locale.pick(
                format!("拒绝授权 {committee} #{thread}"),
                format!("Refuse execution authorization for {committee} #{thread}"),
            ),
            _ => locale.pick(
                format!("授权执行 {committee} #{thread}"),
                format!("Authorize execution of {committee} #{thread}"),
            ),
        },
        Request::Authorize { committee, seq, .. } => locale.pick(
            format!("授权执行已转发请求 {committee} #{seq}"),
            format!("Authorize execution of forwarded request {committee} #{seq}"),
        ),
        Request::DeskOpenCommittee { committee, .. } => locale.pick(
            format!("开启委员会 {committee} 并启动其主席"),
            format!("Open committee {committee} and start its chair"),
        ),
        Request::SetChair {
            committee, senator, ..
        } => match committee {
            Some(committee) => locale.pick(
                format!("任命 {senator} 为 {committee} 主席"),
                format!("Appoint {senator} as chair of {committee}"),
            ),
            None => locale.pick(
                format!("任命 {senator} 为主席"),
                format!("Appoint {senator} as chair"),
            ),
        },
        Request::Spawn {
            committee,
            chair,
            secretary,
            ..
        } => {
            let role = match (*chair, *secretary) {
                (true, true) => locale.pick("主席兼 secretary", "chair and secretary"),
                (true, false) => locale.pick("主席", "chair"),
                (false, true) => "secretary",
                (false, false) => locale.pick("参议员", "senator"),
            };
            locale.pick(
                format!("在 {committee} 上启动{role}"),
                format!("Spawn a {role} on {committee}"),
            )
        }
        Request::SpeakerAlias {
            committee,
            senator,
            alias,
            ..
        } => locale.pick(
            format!("在 {committee} 上为 {senator} 设置别名 {alias}"),
            format!("Set alias {alias} for {senator} on {committee}"),
        ),
        Request::SpeakerUnseat {
            committee, senator, ..
        } => locale.pick(
            format!("将 {senator} 从 {committee} 撤席"),
            format!("Unseat {senator} from {committee}"),
        ),
        Request::BatchGrant {
            committee,
            repo,
            base_sha,
            seat,
            batches,
            expires_at,
            ..
        } => {
            let sha = &base_sha[..base_sha.len().min(12)];
            let n = batches.len();
            let at = expires_at.format("%Y-%m-%d %H:%M UTC");
            locale.pick(
                format!("在 {committee} 授予批次计划：{repo}@{sha}，{n} 个批次给 {seat} 执行，{at} 过期"),
                format!("Grant batch plan on {committee}: {repo}@{sha}, {n} batch(es) for {seat}, expires {at}"),
            )
        }
        Request::BatchRevoke {
            committee, plan, ..
        } => locale.pick(
            format!("撤销 {committee} 上的批次计划 {plan}"),
            format!("Revoke batch plan {plan} on {committee}"),
        ),
        Request::SeatGrant {
            committee,
            target_seat,
            grantee,
            include_their_agents,
            expires_at,
            ..
        } => {
            let scope = if *include_their_agents {
                locale.pick("及其名下 agent", " and their agents")
            } else {
                ""
            };
            match expires_at {
                Some(ts) => {
                    let at = ts.format("%Y-%m-%d %H:%M UTC");
                    locale.pick(
                        format!(
                            "在 {committee} 将席位 {target_seat} 授权给 {grantee}{scope}，{at} 过期"
                        ),
                        format!(
                            "Grant seat {target_seat} on {committee} to {grantee}{scope}, expires {at}"
                        ),
                    )
                }
                None => locale.pick(
                    format!(
                        "在 {committee} 将席位 {target_seat} 永久授权给 {grantee}{scope}（不过期）"
                    ),
                    format!(
                        "Permanently grant seat {target_seat} on {committee} to {grantee}{scope} (never expires)"
                    ),
                ),
            }
        }
        Request::SeatGrantRevoke {
            committee,
            grant_id,
            ..
        } => locale.pick(
            format!("撤销 {committee} 上的席位授权 {grant_id}"),
            format!("Revoke seat grant {grant_id} on {committee}"),
        ),
        Request::Joint(crate::ipc::JointRequest::Open { mandate }) => locale.pick(
            format!("确认联席授权 {}", mandate.command()),
            format!("Confirm joint mandate {}", mandate.command()),
        ),
        Request::Joint(crate::ipc::JointRequest::Dissolve { name, .. }) => locale.pick(
            format!("解散联席委员会 {name}"),
            format!("Dissolve joint committee {name}"),
        ),
        Request::ArchiveCommittee {
            committee,
            archived,
            ..
        } => {
            if *archived {
                locale.pick(
                    format!("归档委员会 {committee}"),
                    format!("Archive committee {committee}"),
                )
            } else {
                locale.pick(
                    format!("取消归档委员会 {committee}"),
                    format!("Unarchive committee {committee}"),
                )
            }
        }
        Request::SetCommitteeVisibility {
            committee, action, ..
        } => match action {
            crate::ipc::CommitteeVisibilityOp::MakePrivate => locale.pick(
                format!("将委员会 {committee} 设为私密"),
                format!("Make committee {committee} private"),
            ),
            crate::ipc::CommitteeVisibilityOp::MakePublic => locale.pick(
                format!("将私密委员会 {committee} 恢复为公开"),
                format!("Make private committee {committee} public"),
            ),
            crate::ipc::CommitteeVisibilityOp::AddMember { member } => locale.pick(
                format!("允许 {member} 访问私密委员会 {committee}"),
                format!("Allow {member} into private committee {committee}"),
            ),
            crate::ipc::CommitteeVisibilityOp::RemoveMember { member } => locale.pick(
                format!("从私密委员会 {committee} 移除 {member}"),
                format!("Remove {member} from private committee {committee}"),
            ),
        },
        Request::RemoteControl { command } => match command {
            crate::remote::Control::PrepareEnable { listen } => locale.pick(
                format!("在 {listen} 上准备远程机器访问"),
                format!("Prepare remote machine access on {listen}"),
            ),
            crate::remote::Control::Pair { .. } => locale
                .pick("创建远程设备配对码", "Create a remote device pairing offer")
                .into(),
            crate::remote::Control::PrepareEnroll => locale
                .pick(
                    "准备远程设备注册以供管理员批准",
                    "Prepare remote device enrollment for administrator approval",
                )
                .into(),
            _ => locale
                .pick("管理远程机器访问", "Manage remote machine access")
                .into(),
        },
        other => serde_json::to_value(other)
            .ok()
            .and_then(|value| value["op"].as_str().map(|op| op.replace('_', " ")))
            .unwrap_or_else(|| locale.pick("Senate 操作", "Senate action").into()),
    };
    let action: String = action
        .chars()
        .take(110)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    locale.pick(
        format!("{action} — 请求方：{requester}"),
        format!("{action} — requested by {requester}"),
    )
}

#[cfg(target_os = "macos")]
pub fn run_presence_helper() -> anyhow::Result<()> {
    macos::run_presence_helper()
}

#[cfg(target_os = "macos")]
#[derive(Serialize, Deserialize)]
struct AppMessage {
    home: std::path::PathBuf,
    command: AppCommand,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum AppCommand {
    Poll,
    Respond { id: EventId, approved: bool },
    ApprovalTouch { required: bool },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum AppReply {
    Prompts { prompts: Vec<Prompt> },
    Recorded { recorded: bool },
    WrongHome,
}

/// The name registered by the launchd service configuration for one home.
#[cfg(target_os = "macos")]
pub(crate) fn service_name(home: &std::path::Path) -> String {
    use sha2::{Digest, Sha256};
    use std::os::unix::ffi::OsStrExt;

    let home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    let digest = Sha256::digest(home.as_os_str().as_bytes());
    format!(
        "dev.senate.senated.person-approval.{}",
        hex::encode(&digest[..12])
    )
}

/// Whether this binary was built with the `self-built` feature: only for
/// building `Senate.app` itself from source without Senate's Developer ID
/// certificate (a plain `cargo install senate senated` needs no feature and
/// pairs with the official app). Code identity is then the signing
/// identifier alone (either app ID or `dev.senate.daemon`; ad-hoc
/// signatures qualify) and no CDHash pin is compared. Never enabled in
/// official releases.
pub const SELF_BUILT: bool = cfg!(feature = "self-built");

/// `[security] unsafe_allow_mixed_app` as this process fixed it, once
/// (startup-only): `None` until fixed.
static UNSAFE_MIXED_APP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

/// Fix this process's `[security] unsafe_allow_mixed_app`, as the daemon
/// does from its configuration when it starts. The first value fixed
/// stays: a later call, or a later change to senate.toml, changes nothing
/// until the process restarts. Returns the value in force.
pub fn fix_unsafe_mixed_app(enabled: bool) -> bool {
    *UNSAFE_MIXED_APP.get_or_init(|| enabled)
}

/// This process's `unsafe_allow_mixed_app`, fixed from `home`'s senate.toml
/// on first use (the CLI and the app read it as they first reach the
/// daemon).
pub fn unsafe_mixed_app_at(home: &std::path::Path) -> bool {
    *UNSAFE_MIXED_APP
        .get_or_init(|| crate::BridgeConfig::unsafe_allow_mixed_app_at(&Paths::new(home).config()))
}

/// This process's `unsafe_allow_mixed_app`; `false` until it is fixed.
pub fn unsafe_mixed_app() -> bool {
    UNSAFE_MIXED_APP.get().copied().unwrap_or(false)
}

/// The app's notice while this process runs with `unsafe_allow_mixed_app`
/// (macOS, a build that checks code identity); `None` otherwise.
pub fn unsafe_mixed_app_status(paths: &Paths) -> Option<String> {
    #[cfg(target_os = "macos")]
    return (unsafe_mixed_app_at(paths.home()) && code_identity()).then(|| {
        unsafe_mixed_app_notice(crate::BridgeConfig::locale_at(&paths.config())).to_owned()
    });
    #[cfg(not(target_os = "macos"))]
    {
        let _ = paths;
        None
    }
}

/// What a person reads while `unsafe_allow_mixed_app` is on.
pub fn unsafe_mixed_app_notice(locale: Locale) -> &'static str {
    locale.pick(
        "[UNSAFE] 已启用 unsafe_allow_mixed_app：官方与自行构建（self-built）的 senate、senated 与 Senate.app 互相接受，Senate 代码仅以签名标识识别，不再校验 Developer ID 与 CDHash 固定。以你的用户身份运行的任何程序都可签名为 ai.elata.senate.macos 或 dev.senate.app 充当应用；托管会话中的进程仍被拒绝，Touch ID 与仅限本人的守卫不变。仅用于开发 Senate，完成后请在 senate.toml 中移除并重启 senated 与 Senate.app。",
        "[UNSAFE] unsafe_allow_mixed_app is enabled: official and self-built senate, senated and Senate.app accept each other, and Senate code is recognized by its signing identifier alone, without Developer ID or CDHash pinning. Any program running as your user can sign itself ai.elata.senate.macos or dev.senate.app and act as the app; processes in hosted sessions are still refused, and Touch ID and the person-only guards are unchanged. Use it only to develop Senate: remove it from senate.toml and restart senated and Senate.app when done.",
    )
}

/// The `daemon.build` doctor check: `None` when this build and the
/// daemon's match and `unsafe_allow_mixed_app` is off on both sides. With
/// it on in both, a mismatch is accepted and reported as a warning.
pub fn build_check(
    daemon_self_built: bool,
    daemon_mixed: bool,
    local_mixed: bool,
    locale: Locale,
) -> Option<crate::doctor::Check> {
    use crate::doctor::Check;
    const ID: &str = "daemon.build";
    let mismatch = mixed_build_notice(daemon_self_built, locale);
    if daemon_mixed && local_mixed {
        let found = match mismatch {
            Some(notice) => format!("{} {notice}", unsafe_mixed_app_notice(locale)),
            None => unsafe_mixed_app_notice(locale).to_owned(),
        };
        return Some(Check::warn(ID, found, None::<String>));
    }
    let restart = locale.pick(
        "重启 senated 与 Senate.app，使 senate.toml 中的 unsafe_allow_mixed_app 在两端生效",
        "Restart senated and Senate.app so both read unsafe_allow_mixed_app from senate.toml",
    );
    match mismatch {
        Some(notice) => Some(Check::fail(
            ID,
            notice,
            (daemon_mixed || local_mixed).then_some(restart),
        )),
        None if daemon_mixed || local_mixed => Some(Check::warn(
            ID,
            unsafe_mixed_app_notice(locale),
            Some(restart),
        )),
        None => None,
    }
}

/// What a person reads when the running daemon's build differs from this
/// one's. A release build (the official Developer ID release, or a plain
/// `cargo install`) and a `self-built` one (for developing Senate.app from
/// source) refuse each other, so the remedy is one kind for all of them.
pub fn mixed_build_notice(daemon_self_built: bool, locale: Locale) -> Option<String> {
    let kind = |self_built: bool| {
        if self_built {
            locale.pick("自行构建（self-built）", "self-built")
        } else {
            locale.pick(
                "发布构建（官方或 cargo install）",
                "a release build (official or cargo install)",
            )
        }
    };
    (daemon_self_built != SELF_BUILT).then(|| {
        let (ours, theirs) = (kind(SELF_BUILT), kind(daemon_self_built));
        locale.pick(
            format!(
                "此构建为{ours}，但运行中的 senated 为{theirs}。发布构建与以 --features self-built 构建的程序互相拒绝：请用官方发布或 cargo install senate senated 安装 senate 与 senated（可与官方 Senate.app 配合），或在从源码构建 Senate.app 时将三者全部以 --features self-built 构建（Senate.app 使用 SENATE_SELF_BUILT=1）。"
            ),
            format!(
                "This build is {ours} but the running senated is {theirs}. Release builds and --features self-built builds refuse each other: install senate and senated from the official release or with cargo install senate senated (either pairs with the official Senate.app), or, to build Senate.app from source, build all three with --features self-built (SENATE_SELF_BUILT=1 for Senate.app)."
            ),
        )
    })
}

/// What a person reads when the daemon's code did not satisfy this build's
/// requirement: a mixed official/self-built install, or a stale pin.
pub fn daemon_identity_notice(locale: Locale) -> &'static str {
    locale.pick(
        "运行中的 senated 的代码签名与已固定的 CDHash 或此构建不符。不要混用发布构建与自行构建（self-built）的程序；若它们同属一类，请运行 senate setup service install --yes 重新安装服务。",
        "The running senated's code signature does not match its pinned CDHash or this build. Do not mix release and self-built binaries; if they are all one kind, reinstall the service with senate setup service install --yes.",
    )
}

/// Senate's public Apple Developer Team ID: the team an official
/// `Senate.app` is signed by. Every build that checks
/// code identity requires it of the app unless `SENATE_PERSON_TEAM_ID`
/// names another at compile time (a fork signing its own `Senate.app`).
pub const OFFICIAL_APP_TEAM_ID: &str = "C9389K29F8";

/// Current and pre-migration Senate.app signing identifiers.
pub const APP_IDENTIFIER: &str = "ai.elata.senate.macos";
pub const LEGACY_APP_IDENTIFIER: &str = "dev.senate.app";

/// The signing identifier of `senated`.
pub const DAEMON_IDENTIFIER: &str = "dev.senate.daemon";

/// The signing identifier of the `senate` command in a release.
pub const CLI_IDENTIFIER: &str = "dev.senate.cli";

/// Whether this build checks code identity at all. Every release build does
/// (`cargo install` included, with no feature or variable), as do a
/// `self-built` build and one with `SENATE_PERSON_TEAM_ID`. A debug build
/// (`cargo test`, the `perf` profile) without either stays unsigned, so its
/// fixtures stand in for the daemon outside launchd.
#[cfg(target_os = "macos")]
pub fn code_identity() -> bool {
    !cfg!(debug_assertions) || SELF_BUILT || explicit_team().is_some()
}

/// The team `SENATE_PERSON_TEAM_ID` named at compile time, when it is a
/// valid one (ten of `A-Z0-9`).
#[cfg(target_os = "macos")]
pub(crate) fn explicit_team() -> Option<&'static str> {
    option_env!("SENATE_PERSON_TEAM_ID").filter(|team| valid_team(team))
}

/// The Developer ID team `Senate.app` must be signed by.
#[cfg(target_os = "macos")]
pub(crate) fn app_team() -> &'static str {
    explicit_team().unwrap_or(OFFICIAL_APP_TEAM_ID)
}

#[cfg(target_os = "macos")]
fn valid_team(team: &str) -> bool {
    team.len() == 10
        && team
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Whether this build holds code to Developer ID and CDHash pins (it checks
/// code identity and is not `self-built`), or was given a team explicitly.
#[cfg(all(target_os = "macos", test))]
pub(crate) fn strict_identity() -> bool {
    explicit_team().is_some() || (code_identity() && !SELF_BUILT)
}

/// Poll the trusted local daemon for CLI approvals. A mismatched daemon, an
/// absent signed service, and an unavailable platform all yield no prompts.
pub fn pending(paths: &Paths) -> Vec<Prompt> {
    match call(paths, AppCommand::Poll) {
        Some(AppReply::Prompts { prompts }) => prompts,
        _ => Vec::new(),
    }
}

/// Record a decision on an immutable queued request, by its server-issued ID.
pub fn respond(paths: &Paths, id: EventId, approved: bool) -> bool {
    matches!(
        call(paths, AppCommand::Respond { id, approved }),
        Some(AppReply::Recorded { recorded: true })
    )
}

pub fn set_approval_touch(paths: &Paths, required: bool) -> bool {
    matches!(
        call(paths, AppCommand::ApprovalTouch { required }),
        Some(AppReply::Recorded { recorded: true })
    )
}

pub fn security_status(paths: &Paths) -> (bool, Option<String>) {
    #[cfg(target_os = "macos")]
    return {
        let locale = crate::BridgeConfig::locale_at(&paths.config());
        (
            macos::approvals_require_touch(paths.home()),
            macos::change_notice(paths.home(), locale).or_else(|| {
                daemon_refused(paths).then(|| daemon_identity_notice(locale).to_owned())
            }),
        )
    };
    #[cfg(not(target_os = "macos"))]
    {
        let _ = paths;
        (false, None)
    }
}

#[cfg(target_os = "macos")]
fn call(paths: &Paths, command: AppCommand) -> Option<AppReply> {
    let message = AppMessage {
        home: paths.home().canonicalize().ok()?,
        command,
    };
    macos::call(
        &service_name(&message.home),
        &serde_json::to_vec(&message).ok()?,
        &message.home,
        true,
    )
}

/// Whether the daemon's service answered but its code did not satisfy this
/// build's requirement: the sign of a mixed official/self-built install.
#[cfg(target_os = "macos")]
fn daemon_refused(paths: &Paths) -> bool {
    let Ok(home) = paths.home().canonicalize() else {
        return false;
    };
    let Ok(message) = serde_json::to_vec(&AppMessage {
        home: home.clone(),
        command: AppCommand::Poll,
    }) else {
        return false;
    };
    matches!(
        macos::exchange(&service_name(&home), &message, &home, false),
        Err(macos::CallFailure::Requirement)
    )
}

#[cfg(not(target_os = "macos"))]
fn call(_: &Paths, _: AppCommand) -> Option<AppReply> {
    None
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub mod macos {
    use super::*;
    use std::ffi::{CString, c_char, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::ptr::NonNull;
    use std::sync::Arc;

    // A timed-out XPC caller does not cancel synchronous Security.framework
    // work. Never queue waiting workers on the same pool trust evaluation
    // needs for progress. Each listener has its own small budget.
    pub(crate) struct VerificationSlots(tokio::sync::Semaphore);

    impl Default for VerificationSlots {
        fn default() -> Self {
            Self(tokio::sync::Semaphore::new(8))
        }
    }

    impl VerificationSlots {
        pub(crate) fn enter(&self) -> Option<tokio::sync::SemaphorePermit<'_>> {
            self.0.try_acquire().ok()
        }
    }

    struct Context {
        slots: VerificationSlots,
        home: PathBuf,
        queue: Arc<Queue>,
    }

    unsafe extern "C" {
        fn senate_accessibility_trusted() -> bool;
        fn senate_device_owner_authenticated(reason: *const c_char) -> bool;
        fn senate_guest_team(pid: i32, text: *mut c_char, size: usize) -> bool;
        pub(crate) fn senate_xpc_listen(
            name: *const c_char,
            requirement: *const c_char,
            context: *mut c_void,
            drop_context: extern "C" fn(*mut c_void),
            handle: extern "C" fn(*mut c_void, *const u8, usize, *mut c_void, *const u32),
        ) -> *mut c_void;
        fn senate_xpc_stop(listener: *mut c_void);
        pub(crate) fn senate_xpc_send_reply(reply: *mut c_void, bytes: *const u8, len: usize);
        fn senate_xpc_call(
            name: *const c_char,
            requirement: *const c_char,
            request: *const u8,
            size: usize,
            reply_size: *mut usize,
            status: *mut i32,
        ) -> *mut u8;
        fn senate_guest_signing(
            pid: i32,
            identifier: *mut c_char,
            identifier_size: usize,
            team: *mut c_char,
            team_size: usize,
        );
        fn senate_code_hash_path(
            path: *const c_char,
            requirement: *const c_char,
            hash: *mut u8,
        ) -> bool;
        fn senate_code_hash_guest(
            audit: *const u32,
            pid: i32,
            requirement: *const c_char,
            hash: *mut u8,
        ) -> bool;
    }

    pub(crate) struct Listener(pub(crate) NonNull<c_void>);

    // libxpc permits cancellation and release from any queue.
    unsafe impl Send for Listener {}

    impl Drop for Listener {
        fn drop(&mut self) {
            // The handle is owned by this listener and is released exactly once.
            unsafe { senate_xpc_stop(self.0.as_ptr()) };
        }
    }

    /// The code requirement for `identifier` in this build: `None` when it
    /// checks no code identity (an unsigned debug build).
    pub(crate) fn requirement(identifier: &str) -> Option<CString> {
        if !code_identity() {
            return None;
        }
        CString::new(requirement_text(
            identifier,
            SELF_BUILT,
            mixed(),
            app_team(),
        ))
        .ok()
    }

    /// Whether code is known by its signing identifier alone, with no
    /// CDHash pin: a `self-built` build, or a build with code identity
    /// under `[security] unsafe_allow_mixed_app`.
    pub(crate) fn identifier_only() -> bool {
        SELF_BUILT || mixed()
    }

    /// `unsafe_allow_mixed_app` as fixed in this process, for a build that
    /// checks code identity at all: an unsigned build stays without.
    fn mixed() -> bool {
        unsafe_mixed_app() && code_identity()
    }

    /// The code requirement for `identifier`.
    ///
    /// Both signing identifiers of `Senate.app` require Apple's anchor and
    /// `app_team` outside `self_built` and `mixed`. The separate CDHash
    /// check still limits approval to the exact app pinned at install.
    ///
    /// `senated` (`dev.senate.daemon`) is its identifier, whoever signed it:
    /// Developer ID or ad hoc (`senate setup service install` signs a
    /// `cargo install`ed one). What makes it Senate's daemon is the exact
    /// CDHash of `<home>/bin/senated` pinned at install, which
    /// [`exchange`] and [`pin_matches`] add; with no pin recorded,
    /// [`exchange`] falls back to [`unpinned_daemon_requirement`].
    pub(crate) fn requirement_text(
        identifier: &str,
        self_built: bool,
        mixed: bool,
        app_team: &str,
    ) -> String {
        let identity = match identifier {
            APP_IDENTIFIER | LEGACY_APP_IDENTIFIER => format!(
                "(identifier \"{APP_IDENTIFIER}\" or identifier \"{LEGACY_APP_IDENTIFIER}\")"
            ),
            _ => format!("identifier \"{identifier}\""),
        };
        if mixed || identifier == DAEMON_IDENTIFIER {
            // `unsafe_allow_mixed_app`, or the daemon: any valid signature
            // with the identifier, Developer ID or ad hoc.
            return identity;
        }
        if self_built {
            // Any valid signature (ad hoc included) with the identifier, but
            // never Apple-anchored code: an official Developer ID app and a
            // self-built one refuse each other.
            return format!("{identity} and !anchor apple generic");
        }
        format!(
            "anchor apple generic and {identity} and certificate leaf[subject.OU] = \"{app_team}\""
        )
    }

    /// The daemon requirement while no CDHash is pinned: Developer ID from
    /// the app's team, as before any install recorded a pin. An ad hoc
    /// `dev.senate.daemon` is only trusted by its pinned CDHash.
    pub(crate) fn unpinned_daemon_requirement(app_team: &str) -> String {
        format!(
            "anchor apple generic and identifier \"{DAEMON_IDENTIFIER}\" and certificate leaf[subject.OU] = \"{app_team}\""
        )
    }

    /// `requirement` narrowed to the pinned daemon CDHashes: the current
    /// pin, and the one it replaced while a `senate update` waits for the
    /// service to restart.
    pub(crate) fn pinned_daemon_requirement(requirement: &str, pins: &InstalledCode) -> String {
        let cdhash = |hash: &[u8; 20]| format!("cdhash H\"{}\"", hex::encode(hash));
        match pins.prior_daemon {
            Some(prior) if prior != pins.daemon => format!(
                "{requirement} and ({} or {})",
                cdhash(&pins.daemon),
                cdhash(&prior)
            ),
            _ => format!("{requirement} and {}", cdhash(&pins.daemon)),
        }
    }

    const PIN_NAME: &str = "presence-code.json";

    /// Whether running or on-disk code that satisfied its requirement (with
    /// CDHash `actual`) matches the pinned CDHash. A `self-built` build pins
    /// no CDHash: satisfying the identifier requirement is the match, so a
    /// rebuilt binary is accepted.
    pub(crate) fn pin_matches(actual: Option<[u8; 20]>, pinned: [u8; 20]) -> bool {
        if identifier_only() {
            actual.is_some()
        } else {
            actual == Some(pinned)
        }
    }

    /// [`pin_matches`] for the daemon: its current pin, or the prior one a
    /// `senate update` left accepted until the service restarts.
    pub(crate) fn daemon_pin_matches(actual: Option<[u8; 20]>, pins: &InstalledCode) -> bool {
        pin_matches(actual, pins.daemon)
            || pins
                .prior_daemon
                .is_some_and(|prior| pin_matches(actual, prior))
    }

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub(crate) struct InstalledCode {
        app: Option<(PathBuf, [u8; 20])>,
        daemon: [u8; 20],
        #[serde(default)]
        approval_touch_id: bool,
        /// The daemon CDHash `daemon` replaced when `senate update` synced
        /// `<home>/bin/senated`: still accepted, so the old daemon proves
        /// `senate setup service restart`, until the new one runs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior_daemon: Option<[u8; 20]>,
    }

    fn installed(home: &Path) -> Option<InstalledCode> {
        serde_json::from_slice(&std::fs::read(home.join(PIN_NAME)).ok()?).ok()
    }

    fn accepted(home: &Path) -> Option<InstalledCode> {
        let database = Paths::new(home).state_db();
        let connection = rusqlite::Connection::open_with_flags(
            database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .ok()?;
        connection.busy_timeout(Duration::from_millis(100)).ok()?;
        let data: Vec<u8> = connection
            .query_row(
                "SELECT record FROM presence_identity WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .ok()?;
        serde_json::from_slice(&data).ok()
    }

    fn trusted_code(home: &Path) -> Option<InstalledCode> {
        accepted(home)
    }

    fn record_accepted(home: &Path, code: &InstalledCode) -> anyhow::Result<()> {
        let database = Paths::new(home).state_db();
        let connection = rusqlite::Connection::open(database)?;
        connection.busy_timeout(Duration::from_secs(2))?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS presence_identity(
                id INTEGER PRIMARY KEY CHECK(id = 1), record BLOB NOT NULL
            )",
        )?;
        connection.execute(
            "INSERT INTO presence_identity (id, record) VALUES (1, ?)
             ON CONFLICT(id) DO UPDATE SET record = excluded.record",
            [serde_json::to_vec(code)?],
        )?;
        Ok(())
    }

    fn write_install(home: &Path, code: &InstalledCode) -> anyhow::Result<()> {
        use std::io::Write as _;
        let mut file = tempfile::NamedTempFile::new_in(home)?;
        serde_json::to_writer(&mut file, code)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(home.join(PIN_NAME))?;
        record_accepted(home, code)
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct PinChange {
        candidate: Option<InstalledCode>,
        prior: Option<InstalledCode>,
    }

    pub(crate) fn pending_change(home: &Path) -> Option<PinChange> {
        let candidate = installed(home);
        let prior = accepted(home);
        (candidate != prior || (candidate.is_none() && home.join(PIN_NAME).exists()))
            .then_some(PinChange { candidate, prior })
    }

    pub(crate) fn change_notice(home: &Path, locale: Locale) -> Option<String> {
        pending_change(home)?;
        let observed = std::fs::metadata(home.join(PIN_NAME))
            .and_then(|metadata| metadata.modified())
            .map_or_else(
                |_| chrono::Utc::now(),
                chrono::DateTime::<chrono::Utc>::from,
            );
        let date = observed.format("%Y-%m-%d");
        Some(locale.pick(
            format!("受信任的应用或审批策略于 {date} 发生变更，请确认这是由你安装的。"),
            format!(
                "The trusted app or approval policy changed on {date}. Confirm that you installed it."
            ),
        ))
    }

    pub(crate) fn accept_change(home: &Path, change: &PinChange) -> anyhow::Result<()> {
        use anyhow::Context as _;
        unsafe_mixed_app_at(home);
        anyhow::ensure!(
            pending_change(home).as_ref() == Some(change),
            "Trust changed while waiting for authentication"
        );
        let code = change
            .candidate
            .as_ref()
            .or(change.prior.as_ref())
            .context("The installed code pin is missing. Reinstall the service.")?;
        let daemon_rule =
            requirement(DAEMON_IDENTIFIER).context("missing daemon signing requirement")?;
        anyhow::ensure!(
            daemon_pin_matches(guest_hash(None, std::process::id(), &daemon_rule), code),
            "The daemon does not match the new pin. Reinstall the service."
        );
        if let Some((path, hash)) = &code.app {
            let app_rule =
                requirement(APP_IDENTIFIER).context("missing app signing requirement")?;
            anyhow::ensure!(
                pin_matches(hash_path(path, &app_rule), *hash),
                "The app does not match the new code pin"
            );
        }
        if change.candidate.is_none() {
            write_install(home, code)
        } else {
            record_accepted(home, code)
        }
    }

    pub(crate) fn approvals_require_touch(home: &Path) -> bool {
        pending_change(home).is_some()
            || trusted_code(home).is_some_and(|code| code.approval_touch_id)
    }

    fn hash_path(path: &Path, requirement: &std::ffi::CStr) -> Option<[u8; 20]> {
        let path = CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut hash = [0; 20];
        unsafe { senate_code_hash_path(path.as_ptr(), requirement.as_ptr(), hash.as_mut_ptr()) }
            .then_some(hash)
    }

    pub(crate) fn guest_hash(
        audit: Option<&[u32; 8]>,
        pid: u32,
        requirement: &std::ffi::CStr,
    ) -> Option<[u8; 20]> {
        let mut hash = [0; 20];
        let audit = audit.map_or(std::ptr::null(), |token| token.as_ptr());
        let pid = i32::try_from(pid).ok()?;
        unsafe { senate_code_hash_guest(audit, pid, requirement.as_ptr(), hash.as_mut_ptr()) }
            .then_some(hash)
    }

    pub(crate) fn trusted_app(home: &Path, audit: &[u32; 8]) -> bool {
        unsafe_mixed_app_at(home);
        if identifier_only() {
            return self_built_app(home, audit);
        }
        let Some((_, expected)) = trusted_code(home).and_then(|pins| pins.app) else {
            return false;
        };
        requirement(APP_IDENTIFIER).is_some_and(|requirement| {
            guest_hash(Some(audit), audit[5], &requirement) == Some(expected)
        })
    }

    /// The `self-built` (and `unsafe_allow_mixed_app`) app check. Without a
    /// Developer ID or a CDHash pin, the app is any live process of this
    /// user, outside every hosted session, whose valid signature carries
    /// either app identifier. No pin record is needed, so a rebuilt app
    /// is accepted.
    fn self_built_app(home: &Path, audit: &[u32; 8]) -> bool {
        audit[1] == rustix::process::geteuid().as_raw()
            && audit[5] > 1
            && !crate::mac_scope::hosted_peer(home, audit)
            && requirement(APP_IDENTIFIER)
                .is_some_and(|rule| guest_hash(Some(audit), audit[5], &rule).is_some())
    }

    pub(crate) fn signing_team(pid: u32) -> Option<String> {
        let pid = i32::try_from(pid).ok()?;
        let mut team = [0; 32];
        unsafe { senate_guest_team(pid, team.as_mut_ptr(), team.len()) }.then(|| {
            unsafe { std::ffi::CStr::from_ptr(team.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        })
    }

    pub(crate) fn signed_app(pid: u32) -> bool {
        requirement(APP_IDENTIFIER).is_some_and(|rule| guest_hash(None, pid, &rule).is_some())
    }

    pub(crate) fn signed_daemon(pid: u32) -> bool {
        requirement(DAEMON_IDENTIFIER).is_some_and(|rule| guest_hash(None, pid, &rule).is_some())
    }

    pub(crate) fn has_daemon_pin(home: &Path) -> bool {
        trusted_code(home).is_some()
    }

    pub fn pin_doctor(home: &Path, l: Locale) -> crate::doctor::Check {
        use crate::doctor::Check;

        const ID: &str = "person_presence.app";
        let fix = l.pick(
            "运行 senate setup service install --yes --app /path/to/Senate.app",
            "Run senate setup service install --yes --app /path/to/Senate.app",
        );
        if let Some(notice) = change_notice(home, l) {
            return Check::fail(ID, notice, Some(fix));
        }
        if unsafe_mixed_app_at(home) && mixed() {
            return Check::warn(ID, unsafe_mixed_app_notice(l), None::<String>);
        }
        if SELF_BUILT {
            return Check::info(
                ID,
                l.pick(
                    "self-built 构建：已绕过 Developer ID 与 CDHash 代码固定；应用以签名标识 ai.elata.senate.macos 或 dev.senate.app 识别，托管会话中的进程仍被拒绝",
                    "Self-built: Developer ID and CDHash pinning are bypassed; the app is recognized by its signing identifier ai.elata.senate.macos or dev.senate.app, and processes in hosted sessions are still refused",
                ),
            );
        }
        let Some((path, expected)) = trusted_code(home).and_then(|pins| pins.app) else {
            return Check::warn(
                ID,
                l.pick(
                    "尚未固定 Senate 应用代码签名",
                    "No Senate app code is pinned",
                ),
                Some(fix),
            );
        };
        let Some(requirement) = requirement(APP_IDENTIFIER) else {
            return Check::warn(
                ID,
                l.pick(
                    "此构建没有 Apple 签名团队",
                    "This build has no Apple signing team",
                ),
                Some(fix),
            );
        };
        if hash_path(&path, &requirement) != Some(expected) {
            return Check::warn(
                ID,
                l.pick(
                    "已安装的 Senate 应用与固定签名不匹配",
                    "The installed Senate app does not match the pin",
                ),
                Some(fix),
            );
        }
        if !crate::kernel_process::running_pids()
            .into_iter()
            .any(|pid| {
                crate::kernel_process::executable(pid)
                    .is_ok_and(|program| program.starts_with(&path))
                    && guest_hash(None, pid, &requirement) == Some(expected)
            })
        {
            return Check::warn(
                ID,
                l.pick(
                    "已固定的 Senate 应用未运行",
                    "The pinned Senate app is not running",
                ),
                Some(l.pick("打开已安装的 Senate 应用", "Open the installed Senate app")),
            );
        }
        Check::ok(
            ID,
            l.pick(
                "运行中的 Senate 应用与已安装的代码固定签名一致",
                "The running Senate app matches its installed code pin",
            ),
        )
    }

    pub fn accessibility_doctor(l: Locale) -> crate::doctor::Check {
        use crate::doctor::Check;
        const ID: &str = "person_presence.accessibility";
        let help = l.pick(
            "请在系统设置中检查各终端的辅助功能与自动化权限",
            "Check Accessibility and Automation for each terminal in System Settings",
        );
        if unsafe { senate_accessibility_trusted() } {
            Check::warn(
                ID,
                l.pick(
                    "macOS 授予了此调用进程辅助功能权限",
                    "macOS trusts this invoking process for Accessibility",
                ),
                Some(help),
            )
        } else {
            Check::ok(
                ID,
                l.pick(
                    "macOS 未授予此调用进程辅助功能权限（未检查其他应用的授权）。",
                    "macOS does not trust this invoking process for Accessibility. Other applications' grants were not checked.",
                ),
            )
        }
    }

    pub fn app_copies_doctor(home: &Path, l: Locale) -> Option<crate::doctor::Check> {
        use std::os::unix::ffi::OsStringExt as _;
        unsafe_mixed_app_at(home);
        if identifier_only() {
            // No CDHash is pinned, so no copy is "unpinned".
            return None;
        }
        let (pinned, expected) = trusted_code(home)?.app?;
        let rule = requirement(APP_IDENTIFIER)?;
        let result = std::process::Command::new("/usr/bin/mdfind")
            .arg("-0")
            .arg(format!(
                "(kMDItemCFBundleIdentifier == '{APP_IDENTIFIER}' || kMDItemCFBundleIdentifier == '{LEGACY_APP_IDENTIFIER}')"
            ))
            .output()
            .ok()?;
        if !result.status.success() {
            return None;
        }
        // Prefer current copies before truncating the diagnostic. Spotlight
        // metadata is only a hint; verify every candidate against the team rule.
        let current = CString::new(format!("identifier \"{APP_IDENTIFIER}\"")).ok()?;
        let mut others: Vec<_> = result
            .stdout
            .split(|byte| *byte == 0)
            .filter(|bytes| !bytes.is_empty())
            .take(64)
            .map(|bytes| PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec())))
            .filter(|path| path != &pinned)
            .filter(|path| hash_path(path, &rule).is_some_and(|hash| hash != expected))
            .collect();
        others.sort_by_cached_key(|path| hash_path(path, &current).is_none());
        let others: Vec<_> = others
            .into_iter()
            .take(8)
            .map(|path| format!("{path:?}"))
            .collect();
        (!others.is_empty()).then(|| {
            let joined = others.join(", ");
            crate::doctor::Check::warn(
                "person_presence.app_copies",
                l.pick(
                    format!("Spotlight 发现了代码哈希未固定的同团队签名 Senate 应用：{joined}"),
                    format!(
                        "Spotlight found team-signed Senate apps with an unpinned code hash: {joined}"
                    ),
                ),
                Some(l.pick(
                    "检查这些副本并打开已固定的 Senate 应用",
                    "Review the copies and open the pinned Senate app",
                )),
            )
        })
    }

    pub(crate) fn trusted_helper(home: &Path, pid: u32) -> bool {
        let Some(pins) = trusted_code(home) else {
            return false;
        };
        requirement(DAEMON_IDENTIFIER).is_some_and(|requirement| {
            daemon_pin_matches(guest_hash(None, pid, &requirement), &pins)
        })
    }

    pub(super) async fn authenticate_helper(home: &Path, reason: &str) -> bool {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt as _;

        let Ok(executable) = std::env::current_exe() else {
            return false;
        };
        let Ok(mut child) = tokio::process::Command::new(executable)
            .arg("--person-presence-helper")
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        else {
            return false;
        };
        if !child.id().is_some_and(|pid| {
            if accepted(home).is_some() {
                return trusted_helper(home, pid);
            }
            let Some(rule) = requirement(DAEMON_IDENTIFIER) else {
                return false;
            };
            let Some(candidate) = installed(home) else {
                return false;
            };
            daemon_pin_matches(guest_hash(None, std::process::id(), &rule), &candidate)
                && daemon_pin_matches(guest_hash(None, pid, &rule), &candidate)
        }) {
            return false;
        }
        let Some(mut input) = child.stdin.take() else {
            return false;
        };
        if input.write_all(reason.as_bytes()).await.is_err() {
            return false;
        }
        drop(input);
        child.wait().await.is_ok_and(|status| status.success())
    }

    pub(super) fn run_presence_helper() -> anyhow::Result<()> {
        use std::io::Read as _;

        let requirement = requirement(DAEMON_IDENTIFIER)
            .ok_or_else(|| anyhow::anyhow!("Missing daemon signing requirement"))?;
        let own_signature = guest_hash(None, std::process::id(), &requirement);
        let parent = std::os::unix::process::parent_id();
        anyhow::ensure!(
            own_signature.is_some() && guest_hash(None, parent, &requirement) == own_signature,
            "The presence helper requires its signed daemon parent"
        );
        let mut reason = Vec::new();
        std::io::stdin().take(4097).read_to_end(&mut reason)?;
        anyhow::ensure!(
            (1..=4096).contains(&reason.len()),
            "Invalid authentication request"
        );
        let reason = CString::new(reason)?;
        anyhow::ensure!(
            unsafe { senate_device_owner_authenticated(reason.as_ptr()) },
            "Authentication declined or unavailable"
        );
        Ok(())
    }

    pub fn install_pins(home: &Path, app: Option<&Path>, daemon: &Path) -> anyhow::Result<()> {
        use anyhow::Context as _;
        unsafe_mixed_app_at(home);

        if !code_identity() {
            anyhow::ensure!(
                app.is_none(),
                "This debug build checks no code identity: build senate and senated with --release to pin Senate.app"
            );
            return Ok(());
        }
        let daemon_rule =
            requirement(DAEMON_IDENTIFIER).context("Invalid daemon signing requirement")?;
        let daemon = hash_path(daemon, &daemon_rule).with_context(|| {
            format!(
                "{} is not signed as {DAEMON_IDENTIFIER}. Reinstall the service with senate setup service install --yes, which signs its copy of senated",
                daemon.display()
            )
        })?;
        let app = app
            .map(|path| -> anyhow::Result<_> {
                let path = path
                    .canonicalize()
                    .context("locating the installed Senate app")?;
                let app_rule =
                    requirement(APP_IDENTIFIER).context("Invalid app signing requirement")?;
                let hash = hash_path(&path, &app_rule).with_context(|| {
                    if SELF_BUILT {
                        format!("A self-built Senate.app must be signed (ad hoc is enough) with the identifier {APP_IDENTIFIER} or {LEGACY_APP_IDENTIFIER}")
                    } else {
                        format!(
                            "Senate.app must be signed by team {} with identifier {APP_IDENTIFIER} or {LEGACY_APP_IDENTIFIER}. Install the official Senate.app, or build senate and senated with --features self-built to pair with a Senate.app built from source",
                            app_team()
                        )
                    }
                })?;
                Ok((path, hash))
            })
            .transpose()?;
        let approval_touch_id = accepted(home).is_some_and(|code| code.approval_touch_id);
        write_install(
            home,
            &InstalledCode {
                app,
                daemon,
                approval_touch_id,
                prior_daemon: None,
            },
        )
    }

    /// Whether `path` is signed as `dev.senate.daemon` (Developer ID or ad
    /// hoc).
    pub fn has_daemon_code_identity(path: &Path) -> bool {
        CString::new(format!("identifier \"{DAEMON_IDENTIFIER}\""))
            .ok()
            .is_some_and(|rule| hash_path(path, &rule).is_some())
    }

    /// Give the `senated` at `staged` (a new file nothing runs yet, renamed
    /// into place afterwards) the daemon's code identity: an ad hoc
    /// signature with the identifier `dev.senate.daemon`. A binary that
    /// already has it (an official Developer ID build, or one signed
    /// before) is left as it is. Returns whether it signed.
    ///
    /// Only ever a file about to be renamed over its destination: the
    /// kernel caches a mapped file's signature, so code is never re-signed
    /// in place.
    pub fn ensure_daemon_code_identity(staged: &Path) -> anyhow::Result<bool> {
        use anyhow::Context as _;
        if has_daemon_code_identity(staged) {
            return Ok(false);
        }
        let out = std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--identifier", DAEMON_IDENTIFIER])
            .arg(staged)
            .stdin(std::process::Stdio::null())
            .output()
            .context("running /usr/bin/codesign")?;
        anyhow::ensure!(
            out.status.success(),
            "codesign could not sign {} as {DAEMON_IDENTIFIER}: {}",
            staged.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        anyhow::ensure!(
            has_daemon_code_identity(staged),
            "{} is not signed as {DAEMON_IDENTIFIER} after codesign",
            staged.display()
        );
        Ok(true)
    }

    /// Give the `senated` at `path` the daemon's code identity without
    /// writing into it: a copy beside it is signed and renamed over it.
    /// Nothing is written when it already has it.
    pub fn sign_daemon_by_replacing(path: &Path) -> anyhow::Result<()> {
        use anyhow::Context as _;
        if has_daemon_code_identity(path) {
            return Ok(());
        }
        let dir = path.parent().context("senated has no directory")?;
        let staged = tempfile::Builder::new()
            .prefix(".senated.")
            .suffix(".new")
            .tempfile_in(dir)
            .with_context(|| format!("staging a copy in {}", dir.display()))?
            .into_temp_path();
        std::fs::copy(path, &staged).with_context(|| format!("copying {}", path.display()))?;
        std::fs::set_permissions(&staged, std::fs::metadata(path)?.permissions())?;
        ensure_daemon_code_identity(&staged)?;
        staged
            .persist(path)
            .with_context(|| format!("replacing {}", path.display()))?;
        Ok(())
    }

    /// After `senate update` synced `<home>/bin/senated` to `daemon`: pin
    /// its CDHash in place of the old one, keeping the app pin and the
    /// Touch ID policy. The CDHash of the daemon still running stays
    /// accepted (`prior_daemon`) so it proves `senate setup service
    /// restart`. Nothing changes when nothing is pinned, or the build
    /// checks no code identity.
    ///
    /// The running daemon is not known here: see
    /// [`refresh_daemon_pin_for`] and [`next_daemon_pins`].
    pub fn refresh_daemon_pin(home: &Path, daemon: &Path) -> anyhow::Result<bool> {
        refresh_daemon_pin_for(home, daemon, None)
    }

    /// [`refresh_daemon_pin`], given the CDHash of the daemon running now
    /// (`running`: the daemon itself passes its own) when it is known.
    pub fn refresh_daemon_pin_for(
        home: &Path,
        daemon: &Path,
        running: Option<[u8; 20]>,
    ) -> anyhow::Result<bool> {
        use anyhow::Context as _;
        unsafe_mixed_app_at(home);
        if !code_identity() || identifier_only() {
            return Ok(false);
        }
        let Some(code) = accepted(home) else {
            return Ok(false);
        };
        let rule = requirement(DAEMON_IDENTIFIER).context("Invalid daemon signing requirement")?;
        let hash = hash_path(daemon, &rule).with_context(|| {
            format!("{} is not signed as {DAEMON_IDENTIFIER}", daemon.display())
        })?;
        let Some(next) = next_daemon_pins(&code, hash, running) else {
            return Ok(false);
        };
        write_install(home, &next)?;
        Ok(true)
    }

    /// The pins once `<home>/bin/senated` has CDHash `staged`, with the
    /// daemon still running at `running` (when known): `None` when nothing
    /// changes.
    ///
    /// `prior_daemon` is the one slot for the daemon that keeps running
    /// until the service restarts, so it must always be that daemon, never
    /// whatever was pinned last. Staging twice before a restart (v1 runs,
    /// v2 then v3 are staged) keeps v1, so the daemon running still proves
    /// itself. With `running` unknown, a prior pin not yet settled is the
    /// daemon still running (a daemon drops it as it starts,
    /// [`settle_daemon_pin`]); else the current pin is.
    pub(crate) fn next_daemon_pins(
        code: &InstalledCode,
        staged: [u8; 20],
        running: Option<[u8; 20]>,
    ) -> Option<InstalledCode> {
        let live = running.unwrap_or_else(|| match code.prior_daemon {
            Some(prior) if prior != code.daemon => prior,
            _ => code.daemon,
        });
        let next = InstalledCode {
            daemon: staged,
            prior_daemon: (live != staged).then_some(live),
            ..code.clone()
        };
        (next != *code).then_some(next)
    }

    /// The pinned CDHash of the daemon still running after a swap (hex):
    /// what [`next_daemon_pins`] keeps as `prior_daemon`.
    pub fn prior_daemon_cdhash(home: &Path) -> Option<String> {
        accepted(home)
            .and_then(|code| code.prior_daemon)
            .map(hex::encode)
    }

    /// The CDHash of this process, as `dev.senate.daemon` (the daemon
    /// passes its own to [`refresh_daemon_pin_for`]).
    pub fn own_daemon_cdhash() -> Option<[u8; 20]> {
        requirement(DAEMON_IDENTIFIER).and_then(|rule| guest_hash(None, std::process::id(), &rule))
    }

    /// After a verified upgrade replaced the `Senate.app` at `app` (the
    /// path that is pinned): pin the new app's CDHash in its place, keeping
    /// the daemon pins and the Touch ID policy. Only an official app
    /// (Developer ID, team `C9389K29F8`) replacing an official app already
    /// pinned at that path is re-pinned; anything else changes nothing and
    /// returns `false`. An app installed by hand still needs `senate setup
    /// service install --app`.
    pub fn refresh_app_pin(home: &Path, app: &Path) -> anyhow::Result<bool> {
        use anyhow::Context as _;
        unsafe_mixed_app_at(home);
        if !code_identity() || identifier_only() {
            return Ok(false);
        }
        let Some(code) = accepted(home) else {
            return Ok(false);
        };
        let Some((pinned_path, pinned_hash)) = code.app.clone() else {
            return Ok(false);
        };
        let app = app
            .canonicalize()
            .with_context(|| format!("locating {}", app.display()))?;
        if pinned_path != app {
            return Ok(false);
        }
        verify_developer_id(&app, APP_IDENTIFIER)?;
        let rule = requirement(APP_IDENTIFIER).context("Invalid app signing requirement")?;
        let hash = hash_path(&app, &rule)
            .with_context(|| format!("{} is not the official Senate.app", app.display()))?;
        if hash == pinned_hash {
            return Ok(false);
        }
        write_install(
            home,
            &InstalledCode {
                app: Some((app, hash)),
                ..code
            },
        )?;
        Ok(true)
    }

    /// The Developer ID requirement an official release meets for
    /// `identifier`: Apple's anchor, the identifier, and Senate's team
    /// (`C9389K29F8`), whatever this build was compiled to trust.
    pub fn developer_id_requirement(identifier: &str) -> String {
        format!(
            "anchor apple generic and identifier \"{identifier}\" and certificate leaf[subject.OU] = \"{OFFICIAL_APP_TEAM_ID}\""
        )
    }

    /// Check the program or `.app` bundle at `path` on disk against
    /// [`developer_id_requirement`] for `identifier`, strictly: a bundle
    /// with every nested piece of code too. Returns its CDHash.
    pub fn verify_developer_id(path: &Path, identifier: &str) -> anyhow::Result<[u8; 20]> {
        let text = developer_id_requirement(identifier);
        let rule = CString::new(text.clone())?;
        let hash = hash_path(path, &rule).ok_or_else(|| {
            anyhow::anyhow!(
                "{} is not signed with Senate's Developer ID as {identifier} (team {OFFICIAL_APP_TEAM_ID}); nothing installed was changed",
                path.display()
            )
        })?;
        if path.is_dir() {
            let out = std::process::Command::new("/usr/bin/codesign")
                .args(["--verify", "--strict", "--deep"])
                .arg(format!("-R={text}"))
                .arg(path)
                .stdin(std::process::Stdio::null())
                .output()
                .map_err(|error| anyhow::anyhow!("running /usr/bin/codesign: {error}"))?;
            anyhow::ensure!(
                out.status.success(),
                "{} failed strict verification as {identifier}: {}",
                path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(hash)
    }

    /// Whether the program or bundle at `path` is signed with Senate's
    /// Developer ID as `identifier`.
    pub fn is_developer_id(path: &Path, identifier: &str) -> bool {
        CString::new(developer_id_requirement(identifier))
            .ok()
            .is_some_and(|rule| hash_path(path, &rule).is_some())
    }

    /// Whether this process is an official Senate program: signed with
    /// Senate's Developer ID as the command, the daemon or the app.
    pub fn running_developer_id() -> bool {
        let text = format!(
            "anchor apple generic and certificate leaf[subject.OU] = \"{OFFICIAL_APP_TEAM_ID}\" and (identifier \"{CLI_IDENTIFIER}\" or identifier \"{DAEMON_IDENTIFIER}\" or identifier \"{APP_IDENTIFIER}\")"
        );
        CString::new(text)
            .ok()
            .is_some_and(|rule| guest_hash(None, std::process::id(), &rule).is_some())
    }

    /// As the pinned daemon starts: drop the prior CDHash a `senate
    /// update` left accepted, now that the new one runs.
    pub(crate) fn settle_daemon_pin(home: &Path) {
        let Some(code) = accepted(home).filter(|code| code.prior_daemon.is_some()) else {
            return;
        };
        if pending_change(home).is_some() {
            return;
        }
        let own = requirement(DAEMON_IDENTIFIER)
            .and_then(|rule| guest_hash(None, std::process::id(), &rule));
        if own == Some(code.daemon) {
            let settled = InstalledCode {
                prior_daemon: None,
                ..code
            };
            if let Err(error) = write_install(home, &settled) {
                tracing::warn!(%error, "could not drop the prior daemon pin");
            }
        }
    }

    pub(crate) fn listen(paths: &Paths, queue: Arc<Queue>) -> Option<Listener> {
        unsafe_mixed_app_at(paths.home());
        let name = CString::new(service_name(paths.home())).ok()?;
        let requirement = requirement(APP_IDENTIFIER)?;
        let context = Box::new(Context {
            slots: VerificationSlots::default(),
            home: paths.home().canonicalize().ok()?,
            queue,
        });
        // C takes ownership of the context on all paths. The two C strings
        // are live until the setup call returns.
        let listener = unsafe {
            senate_xpc_listen(
                name.as_ptr(),
                requirement.as_ptr(),
                Box::into_raw(context).cast(),
                drop_context,
                handle,
            )
        };
        NonNull::new(listener).map(Listener)
    }

    extern "C" fn drop_context(context: *mut c_void) {
        // C invokes this finalizer once, after all peer callbacks finish.
        drop(unsafe { Box::from_raw(context.cast::<Context>()) });
    }

    extern "C" fn handle(
        context: *mut c_void,
        bytes: *const u8,
        len: usize,
        reply: *mut c_void,
        audit: *const u32,
    ) {
        // libxpc owns the input and reply objects for the duration of this
        // callback. The listener's context outlives its peer connections.
        let context = unsafe { &*context.cast::<Context>() };
        let bytes = unsafe { std::slice::from_raw_parts(bytes, len) };
        let Ok(message) = serde_json::from_slice::<AppMessage>(bytes) else {
            return;
        };
        let audit = unsafe { &*audit.cast::<[u32; 8]>() };
        let Some(_slot) = context.slots.enter() else {
            return;
        };
        let response = if message.home != context.home || !trusted_app(&context.home, audit) {
            AppReply::WrongHome
        } else {
            match message.command {
                AppCommand::Poll => AppReply::Prompts {
                    prompts: context.queue.poll(),
                },
                AppCommand::Respond { id, approved } => AppReply::Recorded {
                    recorded: context.queue.respond(&id, approved),
                },
                AppCommand::ApprovalTouch { required } => AppReply::Recorded {
                    recorded: update_approval_touch(&context.home, required).is_ok(),
                },
            }
        };
        if let Ok(data) = serde_json::to_vec(&response) {
            // xpc_dictionary_set_data copies these bytes into the reply.
            unsafe { senate_xpc_send_reply(reply, data.as_ptr(), data.len()) };
        }
    }

    fn update_approval_touch(home: &Path, required: bool) -> anyhow::Result<()> {
        use anyhow::Context as _;
        anyhow::ensure!(
            pending_change(home).is_none(),
            "The installed pin or approval policy changed"
        );
        let mut code = accepted(home).context("No approved app policy")?;
        code.approval_touch_id = required;
        write_install(home, &code)
    }

    pub(crate) fn call<T: serde::de::DeserializeOwned>(
        service: &str,
        message: &[u8],
        home: &Path,
        require_pin: bool,
    ) -> Option<T> {
        serde_json::from_slice(&exchange(service, message, home, require_pin).ok()?).ok()
    }

    /// Why the daemon's Mach service gave no reply.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum CallFailure {
        /// This build checks no code identity (an unsigned debug build).
        NoTeam,
        /// The pin is required and none is recorded.
        NoPin,
        /// An oversized message, an allocation failure, or a bad requirement.
        Local,
        /// No such Mach service, or the connection was invalidated.
        Lookup,
        /// The service's code did not satisfy the daemon requirement and pin.
        Requirement,
        TimedOut,
        Interrupted,
        Malformed,
    }

    /// One request and its raw reply over the daemon's Mach service. The
    /// service must be `dev.senate.daemon` with the installed CDHash pin;
    /// with none recorded, a Developer ID daemon of the app's team.
    pub(crate) fn exchange(
        service: &str,
        message: &[u8],
        home: &Path,
        require_pin: bool,
    ) -> Result<Vec<u8>, CallFailure> {
        let name = CString::new(service).map_err(|_| CallFailure::Local)?;
        unsafe_mixed_app_at(home);
        let mut requirement = requirement(DAEMON_IDENTIFIER).ok_or(CallFailure::NoTeam)?;
        // A self-built daemon (or any, under `unsafe_allow_mixed_app`) has
        // no CDHash pin: its identifier is its identity.
        let pin = if identifier_only() {
            None
        } else {
            trusted_code(home)
        };
        if let Some(pin) = pin {
            requirement = CString::new(pinned_daemon_requirement(
                requirement.to_str().map_err(|_| CallFailure::Local)?,
                &pin,
            ))
            .map_err(|_| CallFailure::Local)?;
        } else if require_pin && !identifier_only() {
            return Err(CallFailure::NoPin);
        } else if !identifier_only() {
            // Nothing pinned yet: only a Developer ID daemon, never an ad
            // hoc `dev.senate.daemon` without its pinned CDHash.
            requirement = CString::new(unpinned_daemon_requirement(app_team()))
                .map_err(|_| CallFailure::Local)?;
        }
        let mut size = 0;
        let mut status = 0;
        // The arguments remain live until the synchronous XPC call returns.
        let data = unsafe {
            senate_xpc_call(
                name.as_ptr(),
                requirement.as_ptr(),
                message.as_ptr(),
                message.len(),
                &mut size,
                &mut status,
            )
        };
        let Some(data) = NonNull::new(data) else {
            return Err(match status {
                2 => CallFailure::Lookup,
                3 => CallFailure::Requirement,
                4 => CallFailure::TimedOut,
                5 => CallFailure::Interrupted,
                6 => CallFailure::Malformed,
                _ => CallFailure::Local,
            });
        };
        // C allocated the response with malloc, and `size` is its length.
        let bytes = unsafe { std::slice::from_raw_parts(data.as_ptr(), size) }.to_vec();
        unsafe { libc::free(data.as_ptr().cast()) };
        Ok(bytes)
    }

    /// What a running process presents as its signing identifier and team,
    /// valid or not, for diagnostics.
    pub(crate) fn signing_of(pid: u32) -> (String, String) {
        let Ok(pid) = i32::try_from(pid) else {
            return Default::default();
        };
        let mut identifier = [0 as c_char; 256];
        let mut team = [0 as c_char; 32];
        // Both buffers are writable for their full sizes and NUL-terminated.
        unsafe {
            senate_guest_signing(
                pid,
                identifier.as_mut_ptr(),
                identifier.len(),
                team.as_mut_ptr(),
                team.len(),
            );
        }
        let text = |buffer: &[c_char]| {
            unsafe { std::ffi::CStr::from_ptr(buffer.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        };
        (text(&identifier), text(&team))
    }

    #[cfg(test)]
    #[test]
    fn apple_signature_and_code_directory_hash_are_independent_requirements() {
        let app = Path::new("/System/Applications/Utilities/Terminal.app");
        let base = r#"anchor apple and identifier "com.apple.Terminal""#;
        let rule = CString::new(base).unwrap();
        let actual = hash_path(app, &rule).expect("macOS Terminal has a valid platform signature");
        let rule = CString::new(format!("{base} and cdhash H\"{}\"", hex::encode(actual))).unwrap();
        assert_eq!(hash_path(app, &rule), Some(actual));
        let rule =
            CString::new(format!("{base} and cdhash H\"{}\"", hex::encode([0; 20]))).unwrap();
        assert_eq!(hash_path(app, &rule), None);
    }

    #[cfg(test)]
    #[test]
    fn a_missing_or_reset_preference_does_not_silently_clear_touch_policy() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let approved = InstalledCode {
            app: None,
            daemon: [37; 20],
            approval_touch_id: true,
            prior_daemon: None,
        };
        write_install(dir.path(), &approved)?;
        assert!(pending_change(dir.path()).is_none());
        assert!(approvals_require_touch(dir.path()));
        std::fs::remove_file(dir.path().join(PIN_NAME))?;
        assert!(pending_change(dir.path()).is_some());
        assert!(approvals_require_touch(dir.path()));
        assert_eq!(accepted(dir.path()), Some(approved));
        Ok(())
    }

    /// The requirement text for each mode: the app is held to Developer ID
    /// (Senate's team by default) unless `self_built` refuses Apple-anchored
    /// code or `unsafe_allow_mixed_app` drops the anchor; the daemon is its
    /// identifier in every mode, its CDHash pinned on top.
    #[cfg(test)]
    #[test]
    fn the_app_requires_developer_id_and_the_daemon_its_identifier() {
        let official = requirement_text(APP_IDENTIFIER, false, false, OFFICIAL_APP_TEAM_ID);
        assert_eq!(
            official,
            "anchor apple generic and (identifier \"ai.elata.senate.macos\" or identifier \"dev.senate.app\") and certificate leaf[subject.OU] = \"C9389K29F8\""
        );
        assert!(
            requirement_text(APP_IDENTIFIER, false, false, "ABCDE12345")
                .ends_with("subject.OU] = \"ABCDE12345\""),
            "SENATE_PERSON_TEAM_ID overrides the app's team"
        );
        assert_eq!(
            requirement_text(APP_IDENTIFIER, true, false, OFFICIAL_APP_TEAM_ID),
            "(identifier \"ai.elata.senate.macos\" or identifier \"dev.senate.app\") and !anchor apple generic"
        );
        assert_eq!(
            requirement_text(APP_IDENTIFIER, false, true, OFFICIAL_APP_TEAM_ID),
            "(identifier \"ai.elata.senate.macos\" or identifier \"dev.senate.app\")"
        );
        for (self_built, mixed) in [(false, false), (true, false), (false, true), (true, true)] {
            assert_eq!(
                requirement_text(DAEMON_IDENTIFIER, self_built, mixed, OFFICIAL_APP_TEAM_ID),
                "identifier \"dev.senate.daemon\""
            );
        }
        assert_eq!(
            unpinned_daemon_requirement(OFFICIAL_APP_TEAM_ID),
            "anchor apple generic and identifier \"dev.senate.daemon\" and certificate leaf[subject.OU] = \"C9389K29F8\""
        );
        assert_eq!(app_team(), explicit_team().unwrap_or(OFFICIAL_APP_TEAM_ID));
        let pins = InstalledCode {
            app: None,
            daemon: [0xab; 20],
            approval_touch_id: false,
            prior_daemon: None,
        };
        let one = pinned_daemon_requirement("identifier \"dev.senate.daemon\"", &pins);
        assert_eq!(
            one,
            format!(
                "identifier \"dev.senate.daemon\" and cdhash H\"{}\"",
                "ab".repeat(20)
            )
        );
        let two = pinned_daemon_requirement(
            "identifier \"dev.senate.daemon\"",
            &InstalledCode {
                prior_daemon: Some([0xcd; 20]),
                ..pins
            },
        );
        assert!(
            two.ends_with(&format!(
                "and (cdhash H\"{}\" or cdhash H\"{}\")",
                "ab".repeat(20),
                "cd".repeat(20)
            )),
            "{two}"
        );
    }

    /// Under `unsafe_allow_mixed_app` an Apple-anchored (official) signature
    /// and an ad hoc (self-built) one both satisfy their identifier, while
    /// the strict self-built app requirement refuses the official one and
    /// another identifier is refused either way.
    #[cfg(test)]
    #[test]
    fn mixed_requirement_accepts_official_and_ad_hoc_code_by_identifier_only() {
        let rule = |text: String| CString::new(text).unwrap();
        let terminal = Path::new("/System/Applications/Utilities/Terminal.app");
        let mixed = rule(requirement_text(
            "com.apple.Terminal",
            false,
            true,
            OFFICIAL_APP_TEAM_ID,
        ));
        assert!(
            hash_path(terminal, &mixed).is_some(),
            "official code accepted"
        );
        let strict = rule(requirement_text(
            "com.apple.Terminal",
            true,
            false,
            OFFICIAL_APP_TEAM_ID,
        ));
        assert_eq!(
            hash_path(terminal, &strict),
            None,
            "strict self-built refuses it"
        );
        let app = rule(requirement_text(
            APP_IDENTIFIER,
            false,
            true,
            OFFICIAL_APP_TEAM_ID,
        ));
        assert_eq!(
            hash_path(terminal, &app),
            None,
            "another identifier is refused"
        );

        let (identifier, _) = signing_of(std::process::id());
        if !identifier.is_empty() {
            // The test binary is linker-signed ad hoc, as a self-built one is.
            let exe = std::env::current_exe().unwrap();
            let own = rule(requirement_text(
                &identifier,
                false,
                true,
                OFFICIAL_APP_TEAM_ID,
            ));
            assert!(hash_path(&exe, &own).is_some(), "ad hoc code accepted");
            assert_eq!(hash_path(&exe, &app), None, "another identifier is refused");
            let official = rule(requirement_text(&identifier, false, false, "ABCDE12345"));
            assert_eq!(
                hash_path(&exe, &official),
                None,
                "strict official refuses ad hoc"
            );
        }
    }

    /// A small Mach-O in `dir`, as a fresh `cargo install` leaves one: a
    /// valid signature without the daemon's identifier.
    #[cfg(test)]
    fn unsigned_daemon_copy(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::copy("/usr/bin/true", &path).unwrap();
        let status = std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--identifier", "senated-0123abcd"])
            .arg(&path)
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        path
    }

    /// `service install` signs a fresh `cargo install`ed `senated` as
    /// `dev.senate.daemon`, and leaves one that already is untouched.
    #[cfg(test)]
    #[test]
    fn a_cargo_built_senated_is_signed_as_the_daemon_and_a_signed_one_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let staged = unsigned_daemon_copy(dir.path(), "senated");
        let rule = c"identifier \"dev.senate.daemon\"";
        assert_eq!(hash_path(&staged, rule), None);
        assert!(ensure_daemon_code_identity(&staged).unwrap(), "signed");
        let hash = hash_path(&staged, rule).expect("signed as dev.senate.daemon");
        let signed = std::fs::read(&staged).unwrap();
        assert!(!ensure_daemon_code_identity(&staged).unwrap(), "left alone");
        assert_eq!(std::fs::read(&staged).unwrap(), signed, "not rewritten");
        assert_eq!(hash_path(&staged, rule), Some(hash));

        // Signed by replacing, never in place: a new file, same identity.
        let other = unsigned_daemon_copy(dir.path(), "other");
        let inode =
            |path: &Path| std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(path).unwrap());
        let before = inode(&other);
        sign_daemon_by_replacing(&other).unwrap();
        assert_ne!(inode(&other), before, "renamed over, not rewritten");
        assert!(has_daemon_code_identity(&other));
        let after = inode(&other);
        sign_daemon_by_replacing(&other).unwrap();
        assert_eq!(inode(&other), after, "nothing to do the second time");
    }

    /// An ad hoc `dev.senate.daemon` is accepted by its pinned CDHash and
    /// refused under any other. Both ad hoc app IDs are refused by the
    /// Developer ID app requirement unless `self_built` or `mixed`.
    #[cfg(test)]
    #[test]
    fn an_ad_hoc_daemon_is_known_by_its_pinned_cdhash_and_an_ad_hoc_app_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = unsigned_daemon_copy(dir.path(), "senated");
        ensure_daemon_code_identity(&daemon).unwrap();
        let base = requirement_text(DAEMON_IDENTIFIER, false, false, OFFICIAL_APP_TEAM_ID);
        let actual = hash_path(&daemon, &CString::new(base.clone()).unwrap()).unwrap();
        let pins = |daemon: [u8; 20], prior_daemon| InstalledCode {
            app: None,
            daemon,
            approval_touch_id: false,
            prior_daemon,
        };
        let pinned =
            |code: &InstalledCode| CString::new(pinned_daemon_requirement(&base, code)).unwrap();
        assert_eq!(
            hash_path(&daemon, &pinned(&pins(actual, None))),
            Some(actual)
        );
        assert_eq!(hash_path(&daemon, &pinned(&pins([7; 20], None))), None);
        assert_eq!(
            hash_path(&daemon, &pinned(&pins([7; 20], Some(actual)))),
            Some(actual),
            "the prior pin is still accepted until the service restarts"
        );
        assert_eq!(
            hash_path(
                &daemon,
                &CString::new(unpinned_daemon_requirement(OFFICIAL_APP_TEAM_ID)).unwrap()
            ),
            None,
            "an ad hoc daemon is never trusted without its pin"
        );

        let app_rule = |self_built, mixed| {
            CString::new(requirement_text(
                APP_IDENTIFIER,
                self_built,
                mixed,
                OFFICIAL_APP_TEAM_ID,
            ))
            .unwrap()
        };
        for (id, accepted) in [
            (APP_IDENTIFIER, true),
            (LEGACY_APP_IDENTIFIER, true),
            ("ai.elata.senate.macos.other", false),
        ] {
            let app = dir.path().join(id);
            std::fs::copy("/usr/bin/true", &app).unwrap();
            assert!(
                std::process::Command::new("/usr/bin/codesign")
                    .args(["--force", "--sign", "-", "--identifier", id])
                    .arg(&app)
                    .stderr(std::process::Stdio::null())
                    .status()
                    .unwrap()
                    .success()
            );
            assert_eq!(
                hash_path(&app, &app_rule(false, false)),
                None,
                "official refuses ad hoc {id}"
            );
            assert_eq!(
                hash_path(&app, &app_rule(true, false)).is_some(),
                accepted,
                "self-built {id}"
            );
            assert_eq!(
                hash_path(&app, &app_rule(false, true)).is_some(),
                accepted,
                "mixed {id}"
            );
        }
    }

    /// Trap 7: `prior_daemon` is one slot, for the daemon still running.
    /// Staging v2 then v3 before the service restarts keeps v1 (running)
    /// accepted; it never becomes whatever was pinned last.
    #[cfg(test)]
    #[test]
    fn staging_twice_before_a_restart_keeps_the_running_daemon_pinned() {
        let (v1, v2, v3) = ([1; 20], [2; 20], [3; 20]);
        let code = |daemon, prior_daemon| InstalledCode {
            app: Some((PathBuf::from("/Applications/Senate.app"), [9; 20])),
            daemon,
            approval_touch_id: true,
            prior_daemon,
        };
        let settled = code(v1, None);
        let first = next_daemon_pins(&settled, v2, None).unwrap();
        assert_eq!(first, code(v2, Some(v1)));
        // Again before a restart: v1 still runs and stays accepted.
        let second = next_daemon_pins(&first, v3, None).unwrap();
        assert_eq!(second, code(v3, Some(v1)));
        assert!(
            daemon_pin_matches(Some(v1), &second),
            "running v1 proves itself"
        );
        assert!(daemon_pin_matches(Some(v3), &second));
        assert!(!daemon_pin_matches(Some(v2), &second));
        // The daemon names itself when it knows: the same answer.
        assert_eq!(next_daemon_pins(&first, v3, Some(v1)), Some(second.clone()));
        // Nothing to change: the same staged copy again.
        assert_eq!(next_daemon_pins(&second, v3, None), None);
        // v2 restarted (it passes its own hash): v2 is the one kept.
        assert_eq!(
            next_daemon_pins(&code(v2, None), v3, Some(v2)),
            Some(code(v3, Some(v2)))
        );
        // Staging the running daemon's own copy leaves no prior pin.
        assert_eq!(
            next_daemon_pins(&code(v2, Some(v1)), v1, Some(v1)),
            Some(code(v1, None))
        );
        // App pin and Touch ID policy are kept throughout.
        assert!(second.approval_touch_id);
        assert_eq!(second.app, settled.app);
    }

    /// Release code is checked against Senate's Developer ID requirement:
    /// Apple's anchor, the exact identifier, and team `C9389K29F8`. Ad hoc
    /// code with the right identifier, Apple's own code, and unsigned files
    /// are all refused.
    #[cfg(test)]
    #[test]
    fn release_code_must_meet_senates_developer_id_requirement() {
        assert_eq!(
            developer_id_requirement(DAEMON_IDENTIFIER),
            "anchor apple generic and identifier \"dev.senate.daemon\" and certificate leaf[subject.OU] = \"C9389K29F8\""
        );
        assert!(developer_id_requirement(CLI_IDENTIFIER).contains("\"dev.senate.cli\""));
        assert!(developer_id_requirement(APP_IDENTIFIER).contains("\"ai.elata.senate.macos\""));
        let dir = tempfile::tempdir().unwrap();
        // Ad hoc, with the daemon's identifier.
        let daemon = unsigned_daemon_copy(dir.path(), "senated");
        ensure_daemon_code_identity(&daemon).unwrap();
        assert!(has_daemon_code_identity(&daemon));
        assert!(!is_developer_id(&daemon, DAEMON_IDENTIFIER));
        let error = verify_developer_id(&daemon, DAEMON_IDENTIFIER).unwrap_err();
        assert!(error.to_string().contains("C9389K29F8"), "{error}");
        // Ad hoc, with the command's identifier.
        let cli = dir.path().join("senate");
        std::fs::copy("/usr/bin/true", &cli).unwrap();
        assert!(
            std::process::Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-", "--identifier", CLI_IDENTIFIER])
                .arg(&cli)
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        );
        assert!(verify_developer_id(&cli, CLI_IDENTIFIER).is_err());
        // Apple-anchored, but Apple's: the wrong team and identifier.
        assert!(!is_developer_id(Path::new("/usr/bin/true"), CLI_IDENTIFIER));
        let terminal = Path::new("/System/Applications/Utilities/Terminal.app");
        if terminal.is_dir() {
            assert!(verify_developer_id(terminal, APP_IDENTIFIER).is_err());
        }
        // Not code at all.
        let text = dir.path().join("not-code");
        std::fs::write(&text, b"#!/bin/sh\necho hi\n").unwrap();
        assert!(verify_developer_id(&text, DAEMON_IDENTIFIER).is_err());
        assert!(verify_developer_id(&dir.path().join("missing"), DAEMON_IDENTIFIER).is_err());
        // A test binary is not an official Senate program.
        assert!(!running_developer_id());
    }

    /// A self-built build knows code by its signing identifier alone, ad hoc
    /// signatures included, and refuses Apple-anchored (official) code; an
    /// official build keeps its team requirement and CDHash pins.
    #[cfg(test)]
    #[test]
    fn self_built_identity_is_the_identifier_and_refuses_official_code() {
        let terminal = Path::new("/System/Applications/Utilities/Terminal.app");
        if SELF_BUILT {
            let rule = requirement("com.apple.Terminal").expect("an identifier requirement");
            assert!(
                rule.to_str().unwrap().contains("!anchor apple generic"),
                "{rule:?}"
            );
            assert_eq!(
                hash_path(terminal, &rule),
                None,
                "Apple-anchored code is refused"
            );
            let (identifier, _) = signing_of(std::process::id());
            if !identifier.is_empty() {
                let exe = std::env::current_exe().unwrap();
                let own = requirement(&identifier).unwrap();
                assert!(
                    hash_path(&exe, &own).is_some(),
                    "ad hoc code with its identifier"
                );
                let app = requirement(APP_IDENTIFIER).unwrap();
                assert_eq!(hash_path(&exe, &app), None, "another identifier is refused");
            }
            assert!(
                pin_matches(Some([1; 20]), [2; 20]),
                "a rebuilt binary is accepted"
            );
        } else {
            assert!(!pin_matches(Some([1; 20]), [2; 20]));
            assert!(pin_matches(Some([2; 20]), [2; 20]));
            if !code_identity() {
                assert!(requirement(APP_IDENTIFIER).is_none());
            }
        }
        assert!(
            !pin_matches(None, [2; 20]),
            "code that fails its requirement never matches"
        );
    }

    /// The self-built app check fails closed: a token it cannot place
    /// outside every hosted session is not the app.
    #[cfg(test)]
    #[test]
    fn self_built_app_check_fails_closed_on_an_unplaceable_peer() {
        let dir = tempfile::tempdir().unwrap();
        let mut audit = [0_u32; 8];
        audit[1] = rustix::process::geteuid().as_raw();
        audit[5] = std::process::id();
        assert!(crate::mac_scope::hosted_peer(dir.path(), &audit));
        assert!(!trusted_app(dir.path(), &audit));
        assert!(!self_built_app(dir.path(), &audit));
    }

    #[cfg(test)]
    #[test]
    fn pin_doctor_reports_self_built_instead_of_missing_pins() {
        use crate::doctor::Status;
        let dir = tempfile::tempdir().unwrap();
        let check = pin_doctor(dir.path(), Locale::En);
        if SELF_BUILT {
            assert_eq!(check.status, Status::Info, "{check:?}");
            assert!(check.found.contains("Self-built"), "{check:?}");
            let zh = pin_doctor(dir.path(), Locale::Zh);
            assert!(zh.found.contains("self-built"), "{zh:?}");
            assert!(app_copies_doctor(dir.path(), Locale::En).is_none());
        } else {
            assert_eq!(check.status, Status::Warn, "{check:?}");
        }
    }
}

/// Whether a bridge request may wait on local authorization.
pub fn required(request: &crate::ipc::Request) -> bool {
    use crate::daemon::approval_guard::{RequestEffect, request_effect};

    request_effect(request) == RequestEffect::Presence
}

/// The unsigned, disposable integration fixtures exercise the existing
/// operational handlers directly. Keep prior signed-consent tests gated.
pub(crate) fn fixture_requires_confirmation(request: &crate::ipc::Request) -> bool {
    use crate::ipc::Request;
    matches!(
        request,
        Request::ObserveAdmin {
            command: senate_observe::AdminRequest::Create { grant },
        } if grant.scope == senate_observe::Scope::Lines
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::Request;
    use senate_observe::{AdminRequest, LinePolicy};

    /// Official and self-built builds refuse each other, and the person is
    /// told so in both languages, whichever side is which.
    #[test]
    fn a_mixed_official_and_self_built_install_is_named() {
        assert_eq!(mixed_build_notice(SELF_BUILT, Locale::En), None);
        let en = mixed_build_notice(!SELF_BUILT, Locale::En).expect("a mismatch is refused");
        assert!(
            en.contains("official or cargo install")
                && en.contains("self-built")
                && en.contains("refuse each other"),
            "{en}"
        );
        let (ours, theirs) = if SELF_BUILT {
            ("is self-built", "senated is a release build")
        } else {
            ("is a release build", "senated is self-built")
        };
        assert!(en.contains(ours) && en.contains(theirs), "{en}");
        let zh = mixed_build_notice(!SELF_BUILT, Locale::Zh).unwrap();
        assert!(zh.contains("官方") && zh.contains("self-built"), "{zh}");
        assert!(daemon_identity_notice(Locale::En).contains("Do not mix"));
        assert!(daemon_identity_notice(Locale::Zh).contains("不要混用"));
    }

    /// `daemon.build`: a mismatch fails unless both this process and the
    /// daemon run with `unsafe_allow_mixed_app`, which turns it into an
    /// `[UNSAFE]` warning; the setting on is always reported.
    #[test]
    fn the_doctor_build_check_reports_unsafe_mixed_mode() {
        use crate::doctor::Status;
        assert!(build_check(SELF_BUILT, false, false, Locale::En).is_none());

        let refused = build_check(!SELF_BUILT, false, false, Locale::En).unwrap();
        assert_eq!(refused.status, Status::Fail);
        assert!(refused.found.contains("refuse each other"), "{refused:?}");
        assert!(refused.fix.is_none());

        for (daemon, local) in [(true, false), (false, true)] {
            let half = build_check(!SELF_BUILT, daemon, local, Locale::En).unwrap();
            assert_eq!(half.status, Status::Fail, "{half:?}");
            assert!(half.fix.unwrap().contains("Restart senated"));
        }

        let mixed = build_check(!SELF_BUILT, true, true, Locale::En).unwrap();
        assert_eq!(mixed.status, Status::Warn);
        assert!(
            mixed
                .found
                .starts_with("[UNSAFE] unsafe_allow_mixed_app is enabled"),
            "{mixed:?}"
        );
        assert!(mixed.found.contains("refuse each other"), "{mixed:?}");

        let same = build_check(SELF_BUILT, true, true, Locale::Zh).unwrap();
        assert_eq!(same.status, Status::Warn);
        assert!(
            same.found
                .starts_with("[UNSAFE] 已启用 unsafe_allow_mixed_app"),
            "{same:?}"
        );
        assert!(unsafe_mixed_app_notice(Locale::En).contains("hosted sessions are still refused"));
    }

    /// The daemon says which kind it is, and an older daemon that does not
    /// say is official.
    #[test]
    fn the_daemon_reports_its_build_kind() {
        let pong: crate::ipc::Pong = serde_json::from_value(serde_json::json!({
            "protocol": 1, "pid": 1, "person": "alice", "locale": "en", "version": "0.1.0"
        }))
        .unwrap();
        assert!(!pong.self_built);
        let mut value = serde_json::to_value(&pong).unwrap();
        assert!(value.get("self_built").is_none());
        value["self_built"] = true.into();
        assert!(
            serde_json::from_value::<crate::ipc::Pong>(value)
                .unwrap()
                .self_built
        );
    }

    /// A grant is the person's own act on Touch ID, never an agent's or a
    /// remote one's, and the prompt names its trusted scope; revoking only
    /// takes authority away.
    #[test]
    fn a_batch_grant_needs_the_person_and_says_its_scope() {
        use crate::daemon::approval_guard::{
            RequestEffect, always_requires_touch, person_only, refused_behind_ssh, request_effect,
        };
        let expires = chrono::DateTime::parse_from_rfc3339("2026-12-11T18:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let grant = Request::BatchGrant {
            committee: "senate".parse().unwrap(),
            thread: senate_core::Seq(12),
            repo: "oops-rs/office".into(),
            base_sha: "0a6e8a10c0ffee0a6e8a10c0ffee0a6e8a10c0ff".into(),
            caller: "claude-1".parse().unwrap(),
            seat: "codex-2".parse().unwrap(),
            batches: vec!["a".into(), "b".into(), "c".into()],
            actions: vec![senate_core::BatchAction::Test],
            expires_at: expires,
            evaluation: None,
            note: None,
            id: EventId::new(),
        };
        let plan = EventId::new();
        let revoke = Request::BatchRevoke {
            committee: "senate".parse().unwrap(),
            thread: senate_core::Seq(12),
            plan: plan.clone(),
            reason: None,
            id: EventId::new(),
        };
        assert_eq!(request_effect(&grant), RequestEffect::Presence);
        assert!(required(&grant) && always_requires_touch(&grant));
        assert_eq!(request_effect(&revoke), RequestEffect::Operator);
        assert!(refused_behind_ssh(&revoke));
        for r in [&grant, &revoke] {
            assert!(person_only(r).is_some_and(|m| m.contains("senate batch")));
        }
        #[cfg(target_os = "macos")]
        {
            let en = request_reason(&grant, "alice", Locale::En);
            for part in [
                "senate",
                "oops-rs/office@0a6e8a10c0ff",
                "3 batch(es)",
                "codex-2",
                "2026-12-11 18:00 UTC",
            ] {
                assert!(en.contains(part), "{part}: {en}");
            }
            let zh = request_reason(&grant, "alice", Locale::Zh);
            assert!(zh.contains("3 个批次") && zh.contains("codex-2"), "{zh}");
            let en = request_reason(&revoke, "alice", Locale::En);
            assert!(
                en.contains(&plan.to_string()) && en.contains("senate"),
                "{en}"
            );
        }
    }

    #[test]
    fn a_seat_grant_needs_local_presence_touch_and_rejects_remote_paired_devices() {
        use crate::daemon::approval_guard::{
            RequestEffect, always_requires_touch, person_only, refused_behind_ssh, request_effect,
        };
        let expires = chrono::DateTime::parse_from_rfc3339("2026-12-30T18:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let grant_id = EventId::new();
        let grant = Request::SeatGrant {
            committee: "senate".parse().unwrap(),
            target_seat: "codex-01a2".parse().unwrap(),
            grantee: "bob".parse().unwrap(),
            include_their_agents: true,
            expires_at: Some(expires),
            note: Some("pair debugging".into()),
            id: grant_id.clone(),
        };
        let permanent = Request::SeatGrant {
            committee: "senate".parse().unwrap(),
            target_seat: "codex-01a2".parse().unwrap(),
            grantee: "bob".parse().unwrap(),
            include_their_agents: false,
            expires_at: None,
            note: None,
            id: EventId::new(),
        };
        assert_eq!(request_effect(&permanent), RequestEffect::Presence);
        assert!(required(&permanent) && always_requires_touch(&permanent));
        let revoke = Request::SeatGrantRevoke {
            committee: "senate".parse().unwrap(),
            grant_id: grant_id.clone(),
            reason: Some("done".into()),
            id: EventId::new(),
        };
        assert_eq!(request_effect(&grant), RequestEffect::Presence);
        assert!(required(&grant) && always_requires_touch(&grant));
        assert_eq!(request_effect(&revoke), RequestEffect::Operator);
        assert!(refused_behind_ssh(&revoke));
        for r in [&grant, &revoke] {
            assert!(person_only(r).is_some_and(|m| m.contains("senate seat")));
        }
        #[cfg(target_os = "macos")]
        {
            assert!(request_reason(&permanent, "alice", Locale::Zh).contains("永久"));
            assert!(request_reason(&permanent, "alice", Locale::En).contains("never expires"));
            let en = request_reason(&grant, "alice", Locale::En);
            for part in [
                "senate",
                "codex-01a2",
                "bob",
                "and their agents",
                "2026-12-30 18:00 UTC",
            ] {
                assert!(en.contains(part), "{part}: {en}");
            }
            let zh = request_reason(&grant, "alice", Locale::Zh);
            assert!(
                zh.contains("codex-01a2") && zh.contains("bob") && zh.contains("及其名下 agent"),
                "{zh}"
            );
            let en_rev = request_reason(&revoke, "alice", Locale::En);
            assert!(
                en_rev.contains(&grant_id.to_string()) && en_rev.contains("senate"),
                "{en_rev}"
            );
        }
    }

    #[test]
    fn sensitive_requests_do_not_accept_client_assertions_of_presence() {
        let request: Request = serde_json::from_value(serde_json::json!({
            "op": "approve",
            "id": "fixture",
            "decision": "allow",
            "authenticated": true
        }))
        .unwrap();
        assert!(required(&request));
        assert!(required(&Request::EnsureSecretary));
        assert!(required(&Request::ObserveAdmin {
            command: AdminRequest::Publish {
                committee: "senate".parse().unwrap(),
                seq: senate_core::Seq(1),
                reviewed: senate_observe::Preview {
                    committee: "senate".parse().unwrap(),
                    event_id: EventId::new(),
                    line: "preview".into(),
                },
            },
        }));
        assert!(!required(&Request::ObserveAdmin {
            command: AdminRequest::Revoke {
                id: "fixture".into()
            },
        }));
        assert!(!required(&Request::ObserveAdmin {
            command: AdminRequest::Withdraw {
                committee: "senate".parse().unwrap(),
                seq: senate_core::Seq(1),
            },
        }));
        assert!(required(&Request::DeskWorker {
            command: senate_core::worker::Admin::Rotate { id: EventId::new() },
        }));
        assert!(!required(&Request::DeskWorker {
            command: senate_core::worker::Admin::Revoke { id: EventId::new() },
        }));
        assert!(required(&Request::RemoteControl {
            command: crate::remote::Control::PrepareEnroll,
        }));
        assert!(!required(&Request::ObserveAdmin {
            command: AdminRequest::List
        }));
        assert!(!required(&Request::RemoteControl {
            command: crate::remote::Control::Devices
        }));
        assert!(!required(&Request::SetCard {
            session: crate::ipc::SessionSelector::default(),
            target: crate::ipc::CardTarget::Own,
            document: "{}".into(),
        }));
        assert!(!required(&Request::SetCard {
            session: crate::ipc::SessionSelector {
                session_id: Some("session".into()),
                claude_pid: None,
            },
            target: crate::ipc::CardTarget::Own,
            document: "{}".into(),
        }));
        assert!(!required(&Request::Status));
        assert!(!required(&Request::Sessions));
    }

    #[test]
    fn caller_fields_cannot_authorize_either_line_policy() {
        for policy in [LinePolicy::Auto, LinePolicy::Published] {
            let value = serde_json::json!({
                "op": "observe_admin",
                "command": {
                    "action": "create",
                    "grant": {
                        "name": "test",
                        "scope": "lines",
                        "lines": policy,
                        "all_committees": false,
                        "origins": [],
                        "topology": false,
                        "auto_confirmed": true,
                    },
                },
            });
            let request = serde_json::from_value::<Request>(value).unwrap();
            assert!(required(&request));
            let Request::ObserveAdmin {
                command: AdminRequest::Create { grant },
            } = request
            else {
                panic!("expected an Observe grant request");
            };
            assert!(
                serde_json::to_value(grant)
                    .unwrap()
                    .get("auto_confirmed")
                    .is_none()
            );
        }
    }
}
