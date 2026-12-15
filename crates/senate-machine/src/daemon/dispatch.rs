use super::*;

impl Shared {
    // The launch ID on the wire can predate agy naming or a conversation
    // switch. Authenticate the sending process here. The binding lock
    // protects the separate decision about which row (if any) to end.
    fn verify_host_end(
        &self,
        host_id: &EventId,
        peer: Option<u32>,
        fixture: bool,
    ) -> Result<(), IpcError> {
        let paths = Paths::new(&self.home);
        let verified = crate::host::host_owner(&paths, host_id).is_some_and(|owner| {
            (Some(owner.pid) == peer || (fixture && peer == Some(crate::testenv::fixture_owner())))
                && owner.live()
        });
        if verified
            && (self
                .store
                .session_for_host(host_id)
                .map_err(internal)?
                .is_some()
                || crate::host::running(&paths, host_id).map_err(IpcError::internal)?)
        {
            Ok(())
        } else {
            Err(IpcError::bad_request(
                "The caller is not the session's terminal host",
            ))
        }
    }

    /// Session-bearing launch requests (from an agent) may never supply ACP
    /// `permission_mode`, `trust_senate_tools`, or custom `command` directly;
    /// only the person's own terminal or a configured `[profiles.*]` may.
    pub(super) fn refuse_agent_acp_override(
        &self,
        session: &SessionSelector,
        model: &ipc::HostedModel,
    ) -> Option<Reply> {
        self.refuse_agent_acp_override_for(*session != SessionSelector::default(), model)
    }

    /// [`Self::refuse_agent_acp_override`] for a caller known to be an
    /// agent (`caller_is_agent`) or not.
    pub(super) fn refuse_agent_acp_override_for(
        &self,
        caller_is_agent: bool,
        model: &ipc::HostedModel,
    ) -> Option<Reply> {
        if caller_is_agent
            && (model.acp.permission_mode.is_some()
                || model.acp.trust_senate_tools
                || !model.acp.command.is_empty())
        {
            return Some(Reply::err(IpcError::new(
                codes::NOT_A_PERSON,
                self.locale.pick(
                    "只有人员可以直接指定 ACP 权限模式、工具信任或命令；代理请使用用户配置的 profile。",
                    "Only a person may set ACP permission_mode, trust_senate_tools, or command directly; agents must use a configured profile.",
                ),
            )));
        }
        None
    }

    // ---- IPC handlers ----------------------------------------------------

    pub(super) async fn dispatch(self: &Arc<Self>, request: Request) -> Reply {
        if let Some(refused) = self.companion_refusal(&request) {
            return Reply::err(refused);
        }
        if let Some(refused) = self.order_run_refusal(&request) {
            return Reply::err(refused);
        }
        match request {
            Request::Proposals {
                session,
                committee,
                state,
            } => wrap(on_heap(|| self.on_proposals(&session, committee, state)).await),
            Request::ProposalGet {
                session,
                committee,
                root_seq,
            } => wrap(on_heap(|| self.on_proposal_get(&session, committee, root_seq)).await),
            Request::ProposalSubmit {
                session,
                committee,
                thread,
                payload,
                body,
                id,
            } => wrap(
                on_heap(|| self.on_proposal_submit(&session, committee, thread, payload, body, id))
                    .await,
            ),
            Request::ProposalResolve {
                committee,
                root_seq,
                action,
                expected_revision,
            } => wrap(
                on_heap(|| self.on_proposal_resolve(committee, root_seq, action, expected_revision))
                    .await,
            ),
            Request::Agendas { session, committee } => {
                wrap(on_heap(|| self.on_agendas(&session, committee)).await)
            }
            Request::AgendaPut {
                committee,
                name,
                title,
                state,
                body,
            } => wrap(on_heap(|| self.on_agenda_put(committee, name, title, state, body)).await),
            Request::Orders { session, committee } => {
                wrap(on_heap(|| self.on_orders(&session, committee)).await)
            }
            Request::OrderMatters {
                session,
                committee,
                order,
            } => wrap(on_heap(|| self.on_order_matters(&session, committee, order)).await),
            Request::OrderRunComplete {
                session,
                outcome,
                summary,
                proposal_seq,
                handled_matters,
                run,
                committee,
            } => wrap(
                on_heap(|| {
                    self.on_order_run_complete(
                        &session,
                        outcome,
                        summary,
                        proposal_seq,
                        handled_matters,
                        run,
                        committee,
                    )
                })
                .await,
            ),
            Request::OrderRunNow {
                committee,
                name,
                matters,
            } => wrap(on_heap(|| self.on_order_run_now(committee, name, matters)).await),
            Request::OrderStatePut {
                committee,
                name,
                change,
            } => wrap(on_heap(|| self.on_order_state_put(committee, name, change)).await),
            Request::OrderMatterDelete {
                committee,
                name,
                matter,
            } => wrap(on_heap(|| self.on_order_matter_delete(committee, name, matter)).await),
            Request::OrderTokenManage {
                committee,
                name,
                admin,
            } => wrap(on_heap(|| self.on_order_token_manage(committee, name, admin)).await),
            Request::SetSecretarySession {
                target_session,
                senator,
                principal,
                appointed,
            } => wrap(
                on_heap(|| self.on_set_secretary_session(target_session, senator, principal, appointed)).await,
            ),
            Request::Desk { set } => wrap(on_heap(|| self.on_desk(set)).await),
            Request::SecretaryWork {
                session,
                principal,
                operation,
            } => wrap(on_heap(|| self.on_secretary_work(&session, principal, operation)).await),
            Request::Ping => Reply::ok(&Pong {
                protocol: ipc::PROTOCOL_VERSION,
                pid: std::process::id(),
                person: self.config.person.clone(),
                locale: self.locale,
                version: env!("CARGO_PKG_VERSION").to_string(),
                self_built: crate::app_confirmation::SELF_BUILT,
            }),
            Request::Aliases => {
                let result = self.api.aliases().await.map_err(server_error);
                if let Ok(aliases) = &result {
                    *lock(&self.display_aliases) = Some((Instant::now(), aliases.clone()));
                }
                wrap(result)
            }
            Request::OpenCommittee { committee, private } => {
                wrap(on_heap(|| self.on_open_committee(committee, private)).await)
            }
            Request::DeskOpenCommittee {
                session,
                committee,
                cwd,
                runtime,
                profile,
                alias,
                duty,
                prompt,
                model,
            } => {
                if let Some(reply) = self.refuse_agent_acp_override(&session, &model) {
                    return reply;
                }
                self.sessions_changed(wrap(
                    on_heap(|| {
                        self.on_desk_open_committee(
                            &session,
                            committee,
                            desk_open::ChairOrder {
                                cwd,
                                runtime,
                                profile,
                                alias,
                                duty,
                                prompt,
                                model,
                            },
                        )
                    })
                    .await,
                ))
            }
            Request::ArchiveCommittee {
                committee,
                archived,
                id,
            } => wrap(on_heap(|| self.on_archive_committee(committee, archived, id)).await),
            Request::CommitteeVisibility { committee } => {
                wrap(on_heap(|| self.on_committee_visibility(committee)).await)
            }
            Request::SetCommitteeVisibility {
                committee,
                action,
                id,
            } => wrap(on_heap(|| self.on_set_committee_visibility(committee, action, id)).await),
            Request::CommitteeSeatPolicy { committee } => {
                wrap(on_heap(|| self.on_committee_seat_policy(committee)).await)
            }
            Request::SetCommitteeSeatPolicy {
                committee,
                policy,
                id,
            } => wrap(on_heap(|| self.on_set_committee_seat_policy(committee, policy, id)).await),
            Request::Joint(joint) => match joint {
                ipc::JointRequest::Open { mandate } => {
                    wrap(on_heap(|| self.api.open_joint(&mandate)).await.map_err(server_error))
                }
                ipc::JointRequest::Dissolve { name, summary } => wrap(
                    on_heap(|| self.api.dissolve_joint(&name, summary.as_deref()))
                        .await
                        .map_err(server_error),
                ),
                ipc::JointRequest::List { session } => {
                    wrap(on_heap(|| self.joint_list(&session)).await)
                }
                ipc::JointRequest::Propose {
                    session,
                    mandate,
                    reason,
                } => wrap(on_heap(|| self.joint_propose(&session, mandate, reason)).await),
            },
            Request::ArchivedCommittees => wrap(
                self.api
                    .me()
                    .await
                    .map(|me| me.archived)
                    .map_err(server_error),
            ),
            Request::FindSession { senator } => wrap(on_heap(|| self.on_find_session(senator)).await),
            Request::Terminal { session, action } => {
                wrap(on_heap(|| self.on_terminal(&session, action)).await)
            }
            Request::DefaultSecretary => wrap(on_heap(|| self.on_default_secretary()).await),
            Request::EnsureSecretary => {
                self.sessions_changed(wrap(on_heap(|| self.on_ensure_secretary()).await))
            }
            Request::Roster => wrap(on_heap(|| self.on_roster()).await),
            Request::SetAlias { senator, alias, committee } => {
                wrap(on_heap(|| self.on_set_alias(senator, alias, committee)).await)
            }
            Request::RemoveAlias {
                primary,
                alias,
                committee,
            } => wrap(
                self.api
                    .remove_alias(&primary, &alias, committee.as_ref())
                    .await
                    .map(|()| {
                        self.forget_aliases();
                        serde_json::json!({})
                    })
                    .map_err(|error| match error.status() {
                        // No such route: a server from before aliases could be removed.
                        Some(404 | 405) => IpcError::bad_request(self.locale.pick(
                            "这个 Senate 的服务器版本太旧，不支持 senator unalias；请先升级它。",
                            "This Senate's server is too old for senator unalias; upgrade it first.",
                        )),
                        _ => server_error(error),
                    }),
            ),
            Request::Spawn {
                remote_caller,
                attempt_id,
                session,
                runtime,
                profile,
                committee,
                alias,
                duty,
                cwd,
                chair,
                secretary,
                prompt,
                model,
                machine,
            } => {
                // The front sends another machine's spawn over its node
                // tunnel, and this machine's own name as none.
                if let Some(machine) = machine {
                    return Reply::err(IpcError::bad_request(format!(
                        "no compute node {machine} is connected to this machine"
                    )));
                }
                if remote_caller.is_some() && (secretary || chair) {
                    return Reply::err(IpcError::new(codes::NOT_A_PERSON, "Remote agents cannot appoint a chair or secretary."));
                }
                if secretary && session != SessionSelector::default() {
                    return Reply::err(IpcError::new(codes::NOT_A_PERSON, self.locale.pick(
                        "只有人员可以任命办公桌秘书。", "Only a person may appoint a desk secretary.")));
                }
                if let Some(reply) = self.refuse_agent_acp_override_for(remote_caller.is_some() || session != SessionSelector::default(), &model) {
                    return reply;
                }
                let input = host_policy::SpawnInput {
                    runtime,
                    profile,
                    committee,
                    alias,
                    duty,
                    cwd,
                    chair,
                    secretary,
                    prompt,
                    model,
                };
                let result = match attempt_id {
                    Some(id) => on_heap(|| self.on_spawn_attempt(&session, remote_caller.as_ref(), input, &id)).await,
                    None => match self.resolve_spawn_order(input) {
                        Ok(order) => on_heap(|| async {
                            let auth = self.authorize_spawn(&session, remote_caller.as_ref()).await?;
                            self.spawn_authorized(&auth, order, None).await
                        }).await,
                        Err(error) => return Reply::err(error),
                    },
                };
                self.sessions_changed(wrap(result))
            }
            Request::RebindHost { host, to } => wrap(on_heap(|| self.repair_agy_binding(&host, &to)).await),
            Request::Restore {
                session,
                senator,
                model,
            } => {
                if let Some(reply) = self.refuse_agent_acp_override(&session, &model) {
                    return reply;
                }
                self.sessions_changed(wrap(on_heap(|| self.on_hosted_restore(&session, &senator, model)).await))
            }
            Request::Stop {
                session,
                senator,
                cleanup_worktree,
                force,
            } => self.sessions_changed(wrap(on_heap(|| self.on_hosted_stop(&session, &senator, force, cleanup_worktree)).await)),
            Request::Hibernate { senator } => self.sessions_changed(wrap(on_heap(|| self.hibernate(&senator,None)).await)),
            Request::Wake { senator,attach } => self.sessions_changed(wrap(on_heap(|| self.wake(&senator,attach.as_deref().map_or(hibernation::Trigger::Manual, hibernation::Trigger::Attach))).await)),
            Request::Pause {
                senator,
                force,
                timeout_secs,
            } => self.sessions_changed(wrap(on_heap(|| self.on_pause(&senator, force, timeout_secs)).await)),
            Request::RestartHost { senator, host, force } => {
                self.sessions_changed(wrap(on_heap(|| self.on_restart_host(&senator, &host, force)).await))
            }
            Request::Resume { senator } => {
                self.sessions_changed(wrap(on_heap(|| self.on_resume(&senator)).await))
            }
            Request::Replace {
                senator,
                prompt,
                model,
            } => self.sessions_changed(wrap(on_heap(|| self.on_replace(&senator, prompt, model)).await)),
            Request::AttachInfo { target } => wrap(on_heap(|| self.on_attach_info(target)).await),
            Request::AttachChoices => {
                self.refresh_display_aliases().await;
                let aliases = lock(&self.display_aliases).as_ref().map(|(_, a)| a.clone());
                wrap(on_heap(|| self.session_rows(false, aliases)).await)
            }
            Request::ResolveSessionRole { role } => wrap(on_heap(|| self.resolve_session_role(role)).await),
            Request::SessionRoleNames => wrap(self.session_role_names()),
            Request::Attach { senator } => wrap(on_heap(|| self.on_attach(senator)).await),
            Request::Receipt { committee, seq } => wrap(on_heap(|| self.receipt(&committee, seq)).await),
            Request::SetCommitteeSeat { committee, request } => {
                wrap(self.set_committee_seat(&committee, &request).await)
            }
            Request::Schedule { command } => wrap(self.api.schedule(&command, self.config.locale).await.map_err(server_error)),
            Request::DeskWorker { command } => wrap(self.api.desk_worker(&command).await.map_err(server_error)),
            Request::ServerHealth => match self.api.me().await {
                Ok(me) => wrap(Ok(ipc::ServerHealthReply {
                    me,
                    ahead: crate::doctor::cursors_ahead(&self.api, &self.store).await,
                })),
                Err(error) => Reply::err(server_error(error)),
            },
            Request::Status => wrap(self.on_status()),
            Request::NativeAuthorityCandidate { .. } | Request::AuthorizeNativeAuthority { .. } |
            Request::RemoteControl { .. } | Request::ObserveAdmin { .. } | Request::SetCard { .. } | Request::OpenViewer { .. } | Request::SessionTerminal { .. } => {
                Reply::err(IpcError::bad_request("local person socket only"))
            }
            Request::Profiles => wrap(self.launch_profiles()),
            Request::Sessions => wrap(on_heap(|| self.on_sessions(false)).await),
            Request::CommitteeThreads { committee, include_archived, limit, cursor } =>
                wrap(on_heap(|| self.on_committee_threads(committee, include_archived, limit, cursor)).await),
            Request::Stats { from, to, tz } => wrap(on_heap(|| self.on_stats(from, to, &tz)).await),
            Request::SessionHistory { committee, before, limit } =>
                wrap(on_heap(|| self.on_history(committee, before, limit)).await),
            Request::SessionSearch { query, committee, limit, cursor } =>
                wrap(on_heap(|| self.on_history_search(query, committee, limit, cursor)).await),
            Request::SessionForget { session_id } => {
                let forgotten = on_heap(|| self.on_history_forget(session_id.clone())).await;
                if forgotten.is_ok()
                    && crate::transfer::valid_session_id(&session_id)
                    && let Err(error) = crate::host::paste::remove_session_drops(
                        &crate::paths::Paths::new(&self.home),
                        &session_id,
                    )
                {
                    tracing::warn!(%error, "a forgotten session's drops were not removed");
                }
                wrap(forgotten)
            }
            Request::Timeline { session_id, direction, cursor, limit } =>
                wrap(on_heap(|| self.on_timeline(session_id, direction, cursor, limit)).await),
            Request::PruneHosts => wrap(on_heap(|| self.on_prune_hosts()).await),
            Request::CleanupPlan { scope } => wrap(on_heap(|| self.on_cleanup_plan(scope)).await),
            Request::CleanupApply { plan } => {
                self.sessions_changed(wrap(on_heap(|| self.on_cleanup_apply(*plan)).await))
            }
            Request::HookDropped(report) => {
                self.on_hook_dropped(report);
                Reply::ok(&())
            }
            Request::Hook(report) => wrap(on_heap(|| self.on_hook(report, false)).await),
            Request::SessionHook(report) => {
                let codex = report.runtime == Runtime::Codex;
                let reply = wrap(on_heap(|| self.on_hook(report, true)).await);
                if codex {
                    self.reconcile_approvals();
                }
                reply
            }
            Request::UpdateStatus => wrap(self.on_update_status()),
            Request::UpdatePolicyConfirm { expected } => {
                wrap(self.on_update_policy_confirm(expected))
            }
            // The front serves it: it is the machine's, and its nodes'.
            Request::UpdateApply { .. } => Reply::err(IpcError::bad_request(
                "updates are served by the daemon's front",
            )),
            // The front serves these: they span Senates.
            Request::VerifyHostOperator => Reply::ok(&()),
            Request::Machines => Reply::err(IpcError::bad_request(
                "the machine list is served by the daemon's front",
            )),
            Request::CallerSession | Request::Whoami { .. }
            | Request::DeskSessionItem { .. } | Request::DeskRespond { .. } | Request::DeskItem { .. }
            | Request::DeskDecide { .. }
            | Request::DeskApproveBatch { .. }
            | Request::Docket { .. }
            | Request::Route { .. }
            | Request::Cover { .. }
            | Request::Hold { .. }
            | Request::Refer { .. }
            | Request::Forward { .. }
            | Request::Authorize { .. }
            | Request::SpeakerAlias { .. }
            | Request::SpeakerUnseat { .. }
            | Request::Refuse { .. } => Reply::err(IpcError::bad_request(
                "a presiding request is served by the daemon's front",
            )),
            Request::SetChair {
                session,
                committee,
                senator,
            } => wrap(on_heap(|| self.on_set_chair(&session, committee, senator, None)).await),
            Request::ChairDocket { session } => wrap(on_heap(|| self.on_chair_docket(&session)).await),
            Request::ChairLedger { session } => wrap(on_heap(|| self.on_chair_ledger(&session)).await),
            Request::ChairRoute {
                session,
                seq,
                to,
                id,
            } => wrap(on_heap(|| self.on_chair_route(&session, seq, to, id)).await),
            Request::ChairCover {
                session,
                thread,
                body,
                agent,
                id,
            } => wrap(on_heap(|| self.on_chair_cover(&session, thread, body, agent, id)).await),
            Request::SecretaryCover {
                session,
                thread,
                body,
                agent,
                id,
            } => wrap(
                on_heap(|| self.on_secretary_cover(&session, thread, body, agent, id)).await,
            ),
            Request::ChairEscalate {
                session,
                seq,
                reason,
                id,
            } => wrap(on_heap(|| self.on_chair_escalate(&session, seq, reason, id)).await),
            Request::Send {
                session,
                kind,
                to,
                at,
                body,
                refs,
                id,
            } => wrap(
                on_heap(|| {
                    self.on_send(
                        &session,
                        super::roles::SendMessage {
                            kind,
                            to,
                            at,
                            body,
                            refs,
                            id,
                        },
                    )
                })
                .await,
            ),
            Request::Secretaries {
                session,
                action,
                for_,
                secretary,
                expires_at,
            } => wrap(
                on_heap(|| self.on_secretaries(&session, action, for_, secretary, expires_at)).await,
            ),
            Request::SetUnsafeMode { enabled } => wrap(self.on_set_unsafe_mode(enabled)),
            Request::SetReviewMode { scope, mode } => wrap(self.on_set_review_mode(&scope, mode)),
            Request::Waiting { session_id } => wrap(on_heap(|| self.on_waiting(&session_id)).await),
            Request::SessionEnd { session_id, .. } => {
                wrap(on_heap(|| self.on_session_end(&session_id, None)).await)
            }
            Request::HostedSessionEnd {
                session_id,
                host_id,
            } => wrap(on_heap(|| self.on_session_end(&session_id, Some(&host_id))).await),
            Request::AcpPermission {
                session_id,
                permission,
                change,
            } => wrap(self.on_acp_permission(&session_id, permission, change)),
            Request::HostedClaudeApproval {
                session_id,
                host_id,
                at,
                signal,
            } => wrap(
                on_heap(|| self.on_hosted_claude_approval(&session_id, &host_id, at, signal)).await,
            ),

            Request::Checkpoint {
                session,
                summary,
                progress,
                decisions,
                open,
                push,
                id,
            } => {
                let files = CheckpointFiles {
                    progress,
                    decisions,
                    open,
                };
                wrap(on_heap(|| self.on_checkpoint(&session, summary, files, push, id)).await)
            }
            Request::Conference(conference) => match conference {
                ipc::ConferenceRequest::Convene {
                    profile,
                    review,
                    session,
                    topic,
                    seats,
                    linked_threads,
                } => wrap(
                    on_heap(|| {
                        self.on_conference_convene(&session, topic, seats, linked_threads, review, profile)
                    })
                    .await,
                ),
                ipc::ConferenceRequest::List { session } => {
                    wrap(on_heap(|| self.on_conference_list(&session)).await)
                }
                ipc::ConferenceRequest::Get { session, id } => {
                    wrap(on_heap(|| self.on_conference_get(&session, id)).await)
                }
                ipc::ConferenceRequest::Rsvp {
                    session,
                    id,
                    action,
                } => wrap(on_heap(|| self.on_conference_rsvp(&session, id, action)).await),
                ipc::ConferenceRequest::Start { session, id } => {
                    wrap(on_heap(|| self.on_conference_start(&session, id)).await)
                }
                ipc::ConferenceRequest::Post {
                    session,
                    id,
                    body,
                    to,
                } => wrap(on_heap(|| self.on_conference_post(&session, id, body, to)).await),
                ipc::ConferenceRequest::Signoff {
                    session,
                    id,
                    stance,
                    note,
                    target,
                } => wrap(
                    on_heap(|| self.on_conference_signoff(&session, id, stance, note, target))
                        .await,
                ),
                ipc::ConferenceRequest::Escalate { session, id } => {
                    wrap(on_heap(|| self.on_conference_escalate(&session, id)).await)
                }
                ipc::ConferenceRequest::Adjourn {
                    decision,
                    session,
                    id,
                    summary,
                    decisions,
                    action_items,
                } => wrap(
                    on_heap(|| {
                        self.on_conference_adjourn(
                            &session,
                            id,
                            summary,
                            decisions,
                            action_items,
                            decision,
                        )
                    })
                    .await,
                ),
            },
            Request::Ask {
                session,
                to,
                body,
                refs,
                id,
                request,
                thread,
            } => wrap(
                on_heap(|| {
                    self.on_ask(
                        &session,
                        super::committee_ops::AskMessage {
                            to,
                            body,
                            refs,
                            id,
                            request,
                            thread,
                        },
                    )
                })
                .await,
            ),
            Request::Answer {
                session,
                thread,
                body,
                id,
                committee,
                agent,
                as_person,
            } => {
                let acting = Acting {
                    committee,
                    agent,
                    as_person,
                };
                wrap(on_heap(|| self.on_answer(&session, thread, body, id, acting)).await)
            }
            Request::CatchUp { session, limit } => wrap(on_heap(|| self.on_catch_up(&session, limit)).await),
            Request::Join { session, committee } => {
                wrap(on_heap(|| self.on_join(&session, committee, None)).await)
            }
            Request::JoinAs {
                session,
                committee,
                senator,
            } => wrap(on_heap(|| self.on_join(&session, committee, Some(senator))).await),
            Request::Search {
                session,
                query,
                limit,
                committee,
            } => wrap(on_heap(|| self.on_search(&session, committee, query, limit)).await),
            Request::Directory {
                session,
                query,
                committee,
            } => wrap(on_heap(|| async {
                self.api_for(&session)
                    .directory(&api::DirectoryQuery { query, committee })
                    .await
                    .map_err(server_error)
            }).await),
            Request::FederationMemory {
                session,
                query,
                limit,
                all,
                committees,
            } => wrap(on_heap(|| async {
                let committees = committees.map(|ids| {
                    ids.iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(",")
                });
                self.api_for(&session)
                    .federation_memory(&api::FederationMemoryQuery {
                        q: query,
                        limit,
                        all,
                        committees,
                    })
                    .await
                    .map_err(server_error)
            }).await),
            Request::Memory {
                session,
                query,
                limit,
                all,
                committee,
            } => wrap(on_heap(|| self.on_memory(&session, committee, query, limit, all)).await),
            Request::ParentContext { session, ask } => {
                wrap(on_heap(|| self.on_parent_context(&session, &ask)).await)
            }
            Request::MemoryEdit {
                session,
                committee,
                targets,
                text,
                id,
            } => wrap(
                on_heap(|| self.on_memory_edit(&session, committee, targets, text, id)).await,
            ),
            Request::Post {
                session,
                body,
                proposal,
                committee,
                agent,
                id,
            } => wrap(
                on_heap(|| self.on_post(&session, committee, agent, body, proposal, id)).await,
            ),
            Request::Duty {
                session,
                duty,
                senator,
                committee,
                as_person,
                id,
            } => wrap(
                on_heap(|| self.on_duty(&session, committee, senator, duty, as_person, id)).await,
            ),
            Request::Brief { session, committee } => wrap(on_heap(|| self.on_brief(&session, committee)).await),
            Request::Bound { session } => wrap(self.on_bound(&session)),
            Request::Task {
                session,
                thread,
                status,
                id,
                committee,
                agent,
                as_person,
            } => {
                let acting = Acting {
                    committee,
                    agent,
                    as_person,
                };
                wrap(on_heap(|| self.on_task(&session, thread, status, id, acting, None)).await)
            }
            Request::BatchReceipt {
                session,
                thread,
                status,
                receipt,
                id,
            } => {
                let acting = Acting {
                    committee: None,
                    agent: None,
                    as_person: false,
                };
                let receipt = Some(crate::ipc::TaskReceipt::Batch(receipt));
                wrap(on_heap(|| self.on_task(&session, thread, status, id, acting, receipt)).await)
            }
            Request::ActionReceipt {
                session,
                thread,
                status,
                receipt,
            } => {
                let acting = Acting {
                    committee: None,
                    agent: None,
                    as_person: false,
                };
                // The daemon writes it with the receipt's derived id.
                let receipt = Some(crate::ipc::TaskReceipt::Action(receipt));
                wrap(on_heap(|| self.on_task(&session, thread, status, None, acting, receipt)).await)
            }
            Request::Escalate {
                session,
                thread,
                to,
                reason,
                id,
            } => wrap(on_heap(|| self.on_escalate(&session, thread, to, reason, id)).await),
            Request::ThreadMutate { session, committee, thread, id, operation } => {
                wrap(on_heap(|| self.on_thread_mutate(&session, committee, thread, id, operation)).await)
            }
            Request::Take {
                session,
                thread,
                id,
                committee,
            } => wrap(on_heap(|| self.on_take(&session, thread, id, committee)).await),
            Request::BatchGrant {
                committee,
                thread,
                repo,
                base_sha,
                caller,
                seat,
                batches,
                actions,
                expires_at,
                evaluation,
                note,
                id,
            } => {
                let plan = senate_core::BatchPlan {
                    plan_id: id,
                    committee,
                    parent_root: thread,
                    evaluation_id: evaluation,
                    repo,
                    base_sha,
                    authorized_by: self.config.person.clone(),
                    authorized_caller: caller,
                    execution_seat: seat,
                    allowed_batches: batches,
                    allowed_actions: actions,
                    expires_at,
                };
                wrap(on_heap(|| self.on_batch_grant(plan, note)).await)
            }
            Request::BatchRevoke {
                committee,
                thread,
                plan,
                reason,
                id,
            } => wrap(on_heap(|| self.on_batch_revoke(committee, thread, plan, reason, id)).await),
            Request::SeatGrant {
                committee,
                target_seat,
                grantee,
                include_their_agents,
                expires_at,
                note,
                id,
            } => {
                let grant = senate_core::SeatGrant {
                    committee,
                    target_seat,
                    granted_by: self.config.person.clone(),
                    grantee,
                    include_their_agents,
                    expires_at,
                    note,
                };
                wrap(on_heap(|| self.on_seat_grant(grant, id)).await)
            }
            Request::SeatGrantRevoke {
                committee,
                grant_id,
                reason,
                id,
            } => wrap(on_heap(|| self.on_seat_grant_revoke(committee, grant_id, reason, id)).await),
            Request::SeatGrants { committee } => {
                wrap(on_heap(|| self.on_seat_grants(committee)).await)
            }
            Request::RecordDecision {
                committee,
                thread,
                summary,
                id,
            } => wrap(
                on_heap(|| self.on_record_decision(committee, thread, summary, id)).await,
            ),
            Request::Say {
                session,
                committee,
                kind,
                to,
                at,
                body,
                thread,
                id,
            } => wrap(
                on_heap(|| {
                    self.on_say(
                        &session,
                        super::committee_ops::SayMessage {
                            committee,
                            kind,
                            to,
                            at,
                            body,
                            thread,
                            id,
                        },
                    )
                })
                .await,
            ),
            Request::ChatSend {
                session,
                committee,
                request,
            } => wrap(on_heap(|| self.on_chat_send(&session, committee, request)).await),
            Request::ChatThread {
                session,
                committee,
                message_ref,
            } => wrap(
                on_heap(|| self.on_chat_thread(&session, committee, &message_ref)).await,
            ),
            Request::Thread {
                session,
                committee,
                thread,
                mark_seen,
            } => wrap(on_heap(|| self.on_thread(&session, committee, thread, mark_seen)).await),
            Request::Seen { committee, marks } => wrap(self.on_seen(&committee, &marks)),
            Request::Inbox {
                session,
                committee,
                agent,
                all,
            } => wrap(on_heap(|| self.on_inbox(&session, committee, agent, all)).await),
            Request::Approvals => Reply::ok(&ApprovalsReply {
                approvals: self.relay.list(),
            }),
            Request::Approve { id, decision } => wrap(
                self.answer_desktop_approval(&id, decision, None)
                    .await
                    .map(|approval| ApproveReply { approval, decision }),
            ),
            Request::ApproveSession { senator, decision } => {
                wrap(on_heap(|| self.on_approve_session(&senator, decision)).await)
            }
            // Served by the connection itself (`serve_connection`).
            Request::SessionDrop { .. } => Reply::err(IpcError::bad_request(
                "attachments require an upload connection on the local person socket",
            )),
            Request::SessionFileRead { .. } => Reply::err(IpcError::bad_request(
                "a file read requires its own connection on the local person socket",
            )),
            Request::Watch { .. } | Request::TimelineWatch { .. } | Request::ActivityWatch { .. } => Reply::err(IpcError::bad_request(
                "watch turns a connection into a stream; send it as the connection's request",
            )),
        }
    }
}

pub(super) async fn serve_ipc(
    shared: Arc<Front>,
    listener: local::Listener,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = shutdown.changed() => return,
        };
        match accepted {
            Ok((stream, _)) => {
                tokio::spawn(serve_connection(shared.clone(), stream, shutdown.clone()));
            }
            Err(e) => {
                tracing::warn!("accepting an IPC connection: {e}");
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    _ = shutdown.changed() => return,
                }
            }
        }
    }
}

pub(super) async fn send_ipc_line<T: Serialize>(
    write: &mut (impl tokio::io::AsyncWrite + Unpin + Send),
    value: &T,
) -> bool {
    use tokio::io::AsyncWriteExt;

    let Ok(mut line) = serde_json::to_vec(value) else {
        return false;
    };
    line.push(b'\n');
    write.write_all(&line).await.is_ok()
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn protected_operator_class(request: &Request) -> bool {
    #[cfg(target_os = "linux")]
    if !crate::linux_scope::available() {
        return false;
    }
    approval_guard::operator_only(request)
}

async fn serve_connection(
    shared: Arc<Front>,
    stream: local::Stream,
    shutdown: watch::Receiver<bool>,
) {
    use tokio::io::AsyncWriteExt;

    // Who is calling, from the socket: for the requests only a person makes.
    #[cfg(unix)]
    let (same_owner, peer) = {
        let credentials = stream.peer_cred().ok();
        let same_owner = credentials
            .as_ref()
            .is_some_and(|cred| cred.uid() == rustix::process::geteuid().as_raw());
        let peer = credentials
            .filter(|_| same_owner)
            .and_then(|cred| cred.pid())
            .and_then(|pid| u32::try_from(pid).ok());
        (same_owner, peer)
    };
    // The pipe's client as the kernel named it at accept, which also
    // checked that it runs as this user (crate::local).
    #[cfg(windows)]
    let (same_owner, peer) = (true, Some(stream.peer_pid()));
    #[cfg(target_os = "linux")]
    let linux_peer = if crate::linux_scope::available() {
        peer.and_then(|pid| crate::linux_scope::Peer::capture(&stream, pid).ok())
    } else {
        None
    };
    let (read, mut write) = stream.into_split();
    let mut reader = tokio::io::BufReader::new(read);
    loop {
        let (reply, last) = match ipc::read_line(&mut reader).await {
            Ok(None) => return,
            Ok(Some(line)) => {
                let fixture = shared.scope_fixture
                    || (cfg!(debug_assertions) && peer == Some(std::process::id()));
                #[cfg(target_os = "macos")]
                let (line, person_peer, session_peer, signed_app, remote_operator) = {
                    use crate::mac_scope::ProofKind;
                    if let Some((ticket, body)) = line
                        .strip_prefix("SCOPE1 ")
                        .and_then(|line| line.split_once(' '))
                    {
                        let attested = shared
                            .scope
                            .as_ref()
                            .and_then(|scope| scope.consume(ticket, body.as_bytes()))
                            .filter(|(sender, _)| Some(sender.pid) == peer);
                        (
                            body,
                            attested
                                .filter(|(_, kind)| {
                                    matches!(
                                        kind,
                                        ProofKind::Operator
                                            | ProofKind::App
                                            | ProofKind::RemoteOperator
                                    )
                                })
                                .map(|(sender, _)| sender.pid),
                            attested
                                .filter(|(_, kind)| *kind == ProofKind::Session)
                                .map(|(sender, _)| sender.pid),
                            attested.is_some_and(|(_, kind)| kind == ProofKind::App),
                            attested.is_some_and(|(_, kind)| kind == ProofKind::RemoteOperator),
                        )
                    } else {
                        let permitted = peer.filter(|_| {
                            fixture || (shared.scope.is_none() && !shared.user_presence_auth)
                        });
                        let remote_operator = permitted
                            .and_then(crate::mac_scope::behind_ssh)
                            .unwrap_or(false);
                        (
                            line.as_str(),
                            permitted,
                            peer.filter(|_| fixture),
                            false,
                            remote_operator,
                        )
                    }
                };
                #[cfg(target_os = "linux")]
                let (line, person_peer, session_peer, signed_app, remote_operator) = {
                    let known = if crate::linux_scope::available() {
                        linux_peer
                            .as_ref()
                            .and_then(crate::linux_scope::Peer::classify)
                    } else {
                        peer.map(|pid| (pid, false))
                    };
                    (
                        line.as_str(),
                        known.filter(|(_, hosted)| !hosted).map(|(pid, _)| pid),
                        known.map(|(pid, _)| pid),
                        false,
                        false,
                    )
                };
                // Windows: named-pipe peers outside hosted Job Objects are
                // eligible as person_peer after refuse_agent_caller ancestry
                // checks; OpenSSH (`sshd`) ancestry sets remote_operator.
                #[cfg(windows)]
                let (line, person_peer, session_peer, signed_app, remote_operator) = {
                    if fixture {
                        (line.as_str(), peer, peer, false, false)
                    } else {
                        let hosted = shared.scope.as_ref().is_some_and(|scope| {
                            peer.is_some_and(|pid| scope.contains_process(pid).unwrap_or(true))
                        });
                        let candidate = peer.filter(|_| !hosted);
                        let (person_peer, remote_operator) = match candidate {
                            Some(pid) => match crate::win_scope::behind_ssh(pid) {
                                Some(is_ssh) => (Some(pid), is_ssh),
                                None => (None, false),
                            },
                            None => (None, false),
                        };
                        (line.as_str(), person_peer, peer, false, remote_operator)
                    }
                };
                #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
                let (line, person_peer, session_peer, signed_app, remote_operator) =
                    (line.as_str(), peer, peer, false, false);
                let mut decoded = serde_json::from_str::<Request>(line);
                #[cfg(target_os = "macos")]
                let person_peer = if decoded
                    .as_ref()
                    .is_ok_and(approval_guard::advisory_host_action)
                {
                    person_peer.or(peer)
                } else {
                    person_peer
                };
                let origin = if signed_app { "app" } else { "person-terminal" };
                let join_refusal = match &decoded {
                    Ok(Request::Join { session, .. } | Request::JoinAs { session, .. }) => {
                        Box::pin(shared.register_for_join(session_peer, session, fixture))
                            .await
                            .err()
                    }
                    _ => None,
                };
                let identity_refusal = if matches!(
                    decoded,
                    Ok(Request::Spawn {
                        remote_caller: Some(_),
                        ..
                    })
                ) {
                    Some(IpcError::bad_request(
                        "remote_caller is reserved for node links",
                    ))
                } else if join_refusal.is_some() {
                    join_refusal
                } else if let Ok(Request::HostedSessionEnd { host_id, .. }) = &decoded {
                    shared
                        .primary()
                        .verify_host_end(host_id, session_peer, fixture)
                        .err()
                } else if fixture {
                    None
                } else {
                    decoded.as_mut().ok().and_then(|request| {
                        let role_proof = approval_guard::requires_role_proof(request);
                        if !approval_guard::request_effect(request).requires_operator()
                            && let Some(selector) = front::selector_mut(request)
                                .filter(|selector| **selector != SessionSelector::default())
                        {
                            let verified = if role_proof {
                                shared.verify_bound_selector(session_peer, selector)
                            } else {
                                shared.verify_selector_owner(session_peer, selector)
                            };
                            return match verified {
                                Ok(session_id) => {
                                    *selector = SessionSelector {
                                        session_id: Some(session_id),
                                        claude_pid: None,
                                    };
                                    None
                                }
                                Err(error) => Some(error),
                            };
                        }
                        approval_guard::session_id_claim(request).and_then(|id| {
                            let selector = SessionSelector {
                                session_id: Some(id.to_owned()),
                                claude_pid: None,
                            };
                            shared.verify_selector_owner(session_peer, &selector).err()
                        })
                    })
                };
                let diagnostic_paths;
                let viewer_trace = match &decoded {
                    Ok(Request::OpenViewer {
                        host,
                        writable,
                        attempt_id: Some(id),
                    }) => {
                        diagnostic_paths = Paths::new(&shared.primary().home);
                        let trace =
                            crate::host::diagnostics::Trace::new(&diagnostic_paths, *id, "daemon");
                        trace.event("request", serde_json::json!({
                            "host": host, "writable": writable, "peer_pid": peer, "caller_pid": person_peer,
                            "origin": if remote_operator { "ssh" } else { origin },
                        }));
                        Some(trace)
                    }
                    _ => None,
                };
                // A write in flight holds off a restart onto an update; once
                // the restart is decided, no new one starts.
                let counted = decoded.as_ref().is_ok_and(super::update::counts_as_write);
                let _write = counted.then(|| shared.update.write());
                match decoded {
                    Ok(_) if counted && shared.update.restarting() => {
                        (Reply::err(super::update::restarting_refusal()), false)
                    }
                    Ok(_) if let Some(error) = identity_refusal => (Reply::err(error), false),
                    Ok(request)
                        if shared.user_presence_auth
                            && remote_operator
                            && approval_guard::refused_behind_ssh(&request) =>
                    {
                        if let Some(trace) = viewer_trace {
                            trace.event("authorization", serde_json::json!({"outcome": "auth_refused", "reason": "ssh"}));
                        }
                        tracing::warn!("refused a person write from behind SSH");
                        (Reply::err(approval_guard::behind_ssh_refusal()), false)
                    }
                    // A desk worker asking for an execution authorization:
                    // its proxy, or the person's one-shot confirmation.
                    Ok(request) if approval_guard::person_confirmed_for_agent(&request) => {
                        let _confirming = shared.update.confirmation();
                        let reply = Box::pin(shared.agent_initiated_dispatch(
                            approval_guard::PresencePeer {
                                operator: person_peer,
                                session: session_peer,
                                signed_app,
                                remote_operator,
                            },
                            fixture,
                            request,
                            &mut reader,
                            shutdown.clone(),
                        ))
                        .await;
                        (reply, false)
                    }
                    Ok(request)
                        if crate::app_confirmation::required(&request)
                            && !approval_guard::advisory_host_action(&request)
                            && (!fixture
                                || crate::app_confirmation::fixture_requires_confirmation(
                                    &request,
                                )) =>
                    {
                        // The update's own confirmation is no blocker of
                        // the restart it asks for.
                        let _confirming = (!matches!(request, Request::UpdateApply { .. }))
                            .then(|| shared.update.confirmation());
                        let reply = Box::pin(approval_guard::VERIFIED_ORIGIN.scope(
                            origin,
                            shared.app_confirmed_dispatch(
                                approval_guard::PresencePeer {
                                    operator: person_peer,
                                    session: session_peer,
                                    signed_app,
                                    remote_operator,
                                },
                                request,
                                &mut reader,
                                shutdown.clone(),
                            ),
                        ))
                        .await;
                        (reply, false)
                    }
                    Ok(Request::RemoteControl { command }) => {
                        let reply = match shared
                            .refuse_agent_caller(
                                person_peer,
                                "remote_control",
                                "Use your Senate MCP tools or ask the person to manage remote device pairing from their own terminal",
                            )
                            .await
                        {
                            Err(error) => Reply::err(error),
                            Ok(()) => shared.dispatch_remote_control(command),
                        };
                        (reply, false)
                    }
                    Ok(Request::OpenViewer { host, writable, .. }) => {
                        let trace = viewer_trace;
                        let authorized = if shared.scope_fixture {
                            Ok(())
                        } else {
                            shared
                                .refuse_agent_caller(
                                    person_peer,
                                    "open_viewer",
                                    "Use your Senate MCP tools or ask the person to open the viewer from their own terminal",
                                )
                                .await
                        };
                        // Apply the same proof requirement as the broker even in fixtures.
                        let admitted = authorized.is_ok() && person_peer.is_some();
                        if let Some(trace) = trace {
                            trace.event("authorization", serde_json::json!({
                                "outcome": if admitted { "authorized" } else { "auth_refused" },
                            }));
                        }
                        let reply = match authorized {
                            Ok(()) => shared.broker_viewer(&host, writable, person_peer, trace).await,
                            Err(error) => Reply::err(error),
                        };
                        if let Some(trace) = trace {
                            let outcome = match reply.error.as_ref().map(|error| error.code.as_str()) {
                                None => "granted",
                                Some(codes::VIEWER_HOST_UNREACHABLE) => "host_unreachable",
                                Some(_) if !admitted => "auth_refused",
                                Some(_) => "broker_refused",
                            };
                            trace.event("broker_result", serde_json::json!({"outcome": outcome}));
                        }
                        (reply, false)
                    }
                    Ok(Request::Watch { app }) => {
                        if !shared.scope_fixture
                            && let Err(error) = shared
                                .refuse_agent_caller(
                                    person_peer,
                                    "watch",
                                    "Watch the Senate from your terminal or the Senate app",
                                )
                                .await
                        {
                            send_ipc_line(&mut write, &Reply::err(error)).await;
                            return;
                        }

                        // An app that shows notifications itself keeps the
                        // daemon quiet while it is connected.
                        let _guard = (app && (signed_app || shared.scope_fixture))
                            .then(|| AppClient::enter(shared.app_clients()));
                        serve_watch(&shared, reader, write, shutdown).await;
                        return;
                    }
                    Ok(request @ Request::SessionDrop { .. }) => {
                        let mut shutdown = shutdown.clone();
                        tokio::select! {
                            () = Box::pin(session_drop::serve(&shared, person_peer, request, reader, write)) => {}
                            _ = shutdown.changed() => {}
                        }
                        return;
                    }
                    Ok(request @ Request::SessionTerminal { .. }) => {
                        let mut shutdown = shutdown.clone();
                        tokio::select! {
                            () = Box::pin(session_terminal::serve(&shared, person_peer, request, reader, write)) => {}
                            _ = shutdown.changed() => {}
                        }
                        return;
                    }
                    Ok(request @ Request::SessionFileRead { .. }) => {
                        let mut shutdown = shutdown.clone();
                        tokio::select! {
                            () = Box::pin(session_drop::serve_read(&shared, person_peer, request, write)) => {}
                            _ = shutdown.changed() => {}
                        }
                        return;
                    }
                    Ok(Request::ActivityWatch { committees, after }) => {
                        match shared
                            .refuse_agent_caller(
                                person_peer,
                                "activity_watch",
                                "Read committee activity from your own terminal or the Senate app",
                            )
                            .await
                        {
                            Ok(()) => {
                                Box::pin(activity::serve(
                                    shared.primary(),
                                    committees,
                                    after,
                                    reader,
                                    write,
                                    shutdown,
                                ))
                                .await
                            }
                            Err(error) => {
                                send_ipc_line(&mut write, &Reply::err(error)).await;
                            }
                        }
                        return;
                    }
                    Ok(Request::TimelineWatch { session_id, after }) => {
                        match shared
                        .refuse_agent_caller(person_peer, "timeline_watch", "Stream session transcripts from your own terminal or the Senate app")
                        .await
                    {
                        Ok(()) if shared.node_of_session(&session_id).is_some() => {
                            Box::pin(shared.node_timeline_watch(&session_id, after, reader, write, shutdown)).await;
                        }
                        Ok(()) if let Some(hub) = shared.hub_of_session(&session_id) => {
                            Box::pin(shared.hub_timeline_watch(&hub, session_id, after, reader, write, shutdown)).await;
                        }
                    Ok(()) => {
                            session_timeline::serve(
                                shared.primary(),
                                session_id,
                                after,
                                reader,
                                write,
                                shutdown,
                            )
                            .await
                        }
                        Err(refused) => {
                            send_ipc_line(&mut write, &Reply::err(refused)).await;
                        }
                    }
                        return;
                    }
                    Ok(request @ (Request::Hook(_) | Request::SessionHook(_))) => {
                        let (mut report, native) = match request {
                            Request::Hook(report) => (report, false),
                            Request::SessionHook(report) => (report, true),
                            _ => unreachable!(),
                        };
                        let checked = shared
                            .bind_hook_process_claims(session_peer, &mut report)
                            .await
                            .and_then(|()| {
                                // A session Senate does not serve claims no
                                // process: its hook is answered with nothing.
                                if fixture || !shared.primary().serves_hook(&report)? {
                                    Ok(())
                                } else {
                                    shared.record_hook_owner(session_peer, &report, native)
                                }
                            });
                        let reply = match checked {
                            Ok(()) => {
                                let verified = if native {
                                    Request::SessionHook(report)
                                } else {
                                    Request::Hook(report)
                                };
                                Box::pin(shared.dispatch(verified)).await
                            }
                            Err(error) => Reply::err(error),
                        };
                        (reply, false)
                    }
                    Ok(Request::CallerSession) => (wrap(shared.caller_session(session_peer)), false),
                    Ok(Request::Whoami { session }) => {
                        let reply = Box::pin(shared.whoami(session_peer, &session))
                            .await
                            .map(|identity| {
                                let capabilities = crate::capabilities::for_identity(
                                    &identity,
                                    shared.primary().locale,
                                );
                                crate::ipc::WhoamiReply {
                                    identity,
                                    capabilities,
                                    seat: shared.seat_status(&session),
                                }
                            });
                        (wrap(reply), false)
                    }
                    Ok(Request::Sessions) => {
                        // Without a caller proof (an agent's, which does not
                        // ask for one) this is the agents' view, not a
                        // refusal worth a warning.
                        let person = person_peer.is_some()
                            && shared
                                .refuse_agent_caller(person_peer, "sessions", "Read session transcript titles from your own terminal or the Senate app")
                                .await
                                .is_ok();
                        (Box::pin(shared.sessions_view(person)).await, false)
                    }
                    Ok(Request::DeskDecide {
                        committee,
                        seq,
                        item_id,
                        id,
                        decision,
                    }) => {
                        let reply = match shared
                            .refuse_agent_caller(
                                person_peer,
                                "desk_decide",
                                "Use your Senate MCP tools or ask the person to decide a desk request from their own terminal or the Senate app",
                            )
                            .await
                        {
                            Ok(()) => wrap(
                                shared
                                    .primary()
                                    .on_desk_decide(committee, seq, item_id, id, decision, None)
                                    .await,
                            ),
                            Err(error) => Reply::err(error),
                        };
                        (reply, false)
                    }
                    Ok(Request::DeskApproveBatch { items, note }) => {
                        let reply = match shared
                            .refuse_agent_caller(
                                person_peer,
                                "desk_approve_batch",
                                "Use your Senate MCP tools or ask the person to decide a desk request from their own terminal or the Senate app",
                            )
                            .await
                        {
                            Ok(()) => wrap(
                                shared
                                    .primary()
                                    .on_desk_approve_batch(items, note)
                                    .await,
                            ),
                            Err(error) => Reply::err(error),
                        };
                        (reply, false)
                    }
                    // The person's own acts (see approval_guard::person_only):
                    // refused from inside a coding session's process tree. One
                    // boxed arm keeps this connection's future small.
                    Ok(Request::ObserveAdmin { .. } | Request::SetCard { .. }) if !same_owner => (
                        Reply::err(IpcError::bad_request(
                            "Observe grants require the daemon's local user",
                        )),
                        false,
                    ),
                    Ok(Request::SetCard {
                        session,
                        target,
                        document,
                    }) if session != SessionSelector::default() => {
                        let _binding = shared.primary().session_bindings.read().await;
                        let reply = match shared.primary().resolve_with_activity(&session, false) {
                            Ok(session) => {
                                let result = if fixture {
                                    shared.verify_card_session(peer, &session).await
                                } else {
                                    shared.verify_session_instance(session_peer, &session)
                                };
                                match result {
                                    Ok(()) => wrap(
                                        Box::pin(shared.set_observer_card(
                                            Some(session),
                                            target,
                                            &document,
                                        ))
                                        .await,
                                    ),
                                    Err(error) => Reply::err(error),
                                }
                            }
                            Err(error) => Reply::err(error),
                        };
                        (reply, false)
                    }
                    Ok(request) if let Some(guidance) = approval_guard::person_only_in(&request, shared.primary().config.locale) => (
                        Box::pin(approval_guard::VERIFIED_ORIGIN.scope(
                            origin,
                            shared.guarded_dispatch(person_peer, guidance, request),
                        ))
                        .await,
                        false,
                    ),
                    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
                    Ok(request) if !shared.scope_fixture && protected_operator_class(&request) => (
                        Box::pin(approval_guard::VERIFIED_ORIGIN.scope(
                            origin,
                            shared.guarded_dispatch(
                                person_peer,
                                "Use your Senate MCP tools or ask the person to run this command from their own terminal or the Senate app",
                                request,
                            ),
                        ))
                        .await,
                        false,
                    ),
                    Ok(request)
                        if !fixture && approval_guard::session_selector(&request).is_some() =>
                    {
                        (
                            Box::pin(
                                approval_guard::VERIFIED_ORIGIN
                                    .scope("session", shared.dispatch(request)),
                            )
                            .await,
                            false,
                        )
                    }
                    Ok(request) => {
                        let fallback_origin = if !fixture {
                            "unverified"
                        } else if approval_guard::session_selector(&request).is_some() {
                            "session"
                        } else {
                            origin
                        };
                        (
                            approval_guard::VERIFIED_ORIGIN
                                .scope(fallback_origin, shared.dispatch(request))
                                .await,
                            false,
                        )
                    }
                    Err(e) => (
                        Reply::err(IpcError::bad_request(format!("unreadable request: {e}"))),
                        false,
                    ),
                }
            }
            Err(e) => (Reply::err(IpcError::bad_request(e.to_string())), true),
        };
        let mut out = match serde_json::to_string(&reply) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("encoding an IPC reply: {e}");
                return;
            }
        };
        out.push('\n');
        if write.write_all(out.as_bytes()).await.is_err() || last {
            return;
        }
    }
}

/// A `watch` connection: the reply, a snapshot (status, pending
/// approvals), then every [`WatchEvent`] until the client closes or the
/// daemon stops. Anything the client sends is ignored.
pub(super) async fn serve_watch(
    shared: &Front,
    mut reader: impl tokio::io::AsyncBufRead + Unpin + Send,
    mut write: impl tokio::io::AsyncWrite + Unpin + Send,
    mut shutdown: watch::Receiver<bool>,
) {
    use tokio::io::AsyncWriteExt;

    async fn send<T: Serialize>(
        write: &mut (impl tokio::io::AsyncWrite + Unpin + Send),
        value: &T,
    ) -> bool {
        let Ok(mut line) = serde_json::to_string(value) else {
            return false;
        };
        line.push('\n');
        write.write_all(line.as_bytes()).await.is_ok()
    }

    // Subscribe before the snapshot, so nothing falls between the two.
    let mut events = shared.watch().subscribe();
    if !send(
        &mut write,
        &Reply::ok(&serde_json::json!({"watching": true})),
    )
    .await
    {
        return;
    }
    let mut snapshot = Vec::new();
    match shared.status() {
        Ok(status) => snapshot.push(WatchEvent::Status(Box::new(status))),
        Err(e) => tracing::debug!("status for a new watcher: {e}"),
    }
    snapshot.extend(
        shared
            .relay()
            .list()
            .into_iter()
            .map(|a| WatchEvent::ApprovalRequested(Box::new(a))),
    );
    for event in &snapshot {
        if !send(&mut write, event).await {
            return;
        }
    }
    loop {
        let event = tokio::select! {
            event = events.recv() => match event {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(missed)) => WatchEvent::Lagged { missed },
                Err(broadcast::error::RecvError::Closed) => return,
            },
            line = ipc::read_line(&mut reader) => match line {
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => return,
            },
            _ = shutdown.changed() => return,
        };
        if !send(&mut write, &event).await {
            return;
        }
    }
}

/// Start a handler's future on the heap, made in a frame of its own.
///
/// The daemon's dispatch is one `match` over every request, awaiting a
/// handler in each arm. An unoptimised build gives every one of those
/// futures its own place in dispatch's stack frame, used or not, and again
/// in each frame above it: about 750 KiB for dispatch alone, on a 2 MiB
/// worker stack, before a handler had run. Here the future exists only in
/// this function's frame, which is gone before the future is polled; the
/// caller keeps a pointer.
#[inline(never)]
pub(crate) fn on_heap<'a, T, F>(
    make: impl FnOnce() -> F,
) -> std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>
where
    F: Future<Output = T> + Send + 'a,
{
    Box::pin(make())
}

impl Shared {
    /// [`Request::UpdateStatus`]: the running version, the latest release
    /// this machine last saw, the `[update]` policy in force, and the
    /// update record. Looks nothing up on the network.
    fn on_update_status(&self) -> Result<ipc::UpdateStatusReply, IpcError> {
        use crate::update::{InstallFacts, UpdateStateRecord, newer_release, policy};
        let facts = InstallFacts::current(&self.home);
        let policy = policy::update_policy_status(&self.home, &facts)
            .map_err(|error| IpcError::internal(format!("{error:#}")))?;
        let state = UpdateStateRecord::load(&self.home)
            .map_err(|error| IpcError::internal(format!("{error:#}")))?;
        let current_version = env!("CARGO_PKG_VERSION").to_owned();
        let latest_version = state.first_seen.as_ref().map(|seen| seen.version.clone());
        let update_available = latest_version
            .as_deref()
            .is_some_and(|latest| newer_release(latest, &current_version));
        Ok(ipc::UpdateStatusReply {
            current_version,
            latest_version,
            update_available,
            policy,
            state,
        })
    }

    /// [`Request::UpdatePolicyConfirm`]: the person confirmed `[update]`
    /// in `senate.toml` (the guard made sure it is the person).
    fn on_update_policy_confirm(
        &self,
        expected: Option<crate::update::UpdateConfig>,
    ) -> Result<ipc::UpdatePolicyStatus, IpcError> {
        let facts = crate::update::InstallFacts::current(&self.home);
        crate::update::policy::confirm_update_policy(&self.home, expected, &facts)
            .map_err(|error| IpcError::bad_request(format!("{error:#}")))
    }
}

#[cfg(test)]
mod host_end_tests {
    use super::*;
    use crate::state::HostedRegistration;

    #[tokio::test]
    async fn host_end_follows_naming_and_switches_but_never_a_restored_host() -> anyhow::Result<()>
    {
        for (runtime, wire, named) in [
            (Runtime::Agy, "agy:", "agy:named"),
            (Runtime::Claude, "A", "B"),
        ] {
            let home = tempfile::tempdir()?;
            let front = machines::tests::test_front_with(home.path(), "studio", None).await;
            let shared = front.primary();
            let host = EventId::new();
            let dir = crate::host::directory(&Paths::new(home.path()), &host);
            std::fs::create_dir_all(&dir)?;
            let lock_file = std::fs::File::create_new(dir.join("owner"))?;
            lock_file.lock()?;
            let pid = std::process::id();
            assert!(shared.verify_host_end(&host, Some(pid), false).is_err());
            let owner =
                kernel_process::BoundProcess::capture(kernel_process::inspect(pid)?.identity)?;
            std::fs::write(dir.join("host-process"), serde_json::to_vec(&owner)?)?;
            let committee = CommitteeId::new("refund")?;
            let session = |id: &str| SessionUpsert {
                session_id: id.into(),
                cwd: home.path().to_owned(),
                git_root: None,
                branch: None,
                inferred_committee: None,
                socket: None,
                token: None,
                claude_pid: None,
                transcript_path: None,
                ancestor_pids: vec![],
                runtime,
                agent: "alice".parse().unwrap(),
                agent_source: crate::agent::AgentSource::Harness,
            };
            let register = |id, host: &EventId| {
                shared.store.register_hosted_session(
                    &session(id),
                    host,
                    &committee,
                    HostedRegistration {
                        cursor: None,
                        model: &ipc::HostedModel::default(),
                        review_mode: None,
                        private_codex: false,
                        project: Default::default(),
                    },
                )
            };
            if runtime == Runtime::Claude {
                let original = register(wire, &host)?;
                let notice = NewEvent::new(
                    committee.clone(),
                    Kind::Note,
                    Address::Committee,
                    "switched",
                );
                shared
                    .store
                    .switch_hosted_session(&original, &session(named), &host, &notice)?;
            } else {
                // A fresh agy registers only the name supplied by its first hook.
                register(named, &host)?;
            }
            assert_eq!(shared.store.session_host(wire)?, None);
            assert!(shared.verify_host_end(&host, None, false).is_err());
            assert!(shared.verify_host_end(&host, Some(pid + 1), false).is_err());
            let end = |wire: &str| Request::HostedSessionEnd {
                host_id: host.clone(),
                session_id: wire.into(),
            };
            shared.verify_host_end(&host, Some(pid), false).unwrap();
            assert!(shared.dispatch(end(wire)).await.ok);
            assert_eq!(
                shared.store.session(named)?.unwrap().state,
                SessionState::Ended
            );

            lock(&shared.explicit_departures).clear();
            let mut events = shared.watch.subscribe();
            shared.verify_host_end(&host, Some(pid), false).unwrap();
            assert!(shared.dispatch(end(wire)).await.ok);
            assert!(lock(&shared.explicit_departures).is_empty());
            assert!(events.try_recv().is_err());

            let replacement = EventId::new();
            register(named, &replacement)?;
            shared.keep_unmanaged_hook(
                serde_json::from_value(serde_json::json!({
                    "event":"user_prompt_submit", "runtime":runtime, "session_id":named, "cwd":"/w"
                }))?,
                true,
            );
            shared.verify_host_end(&host, Some(pid), false).unwrap();
            assert!(shared.dispatch(end(named)).await.ok);
            assert_eq!(shared.store.session_host(named)?, Some(replacement));
            assert_eq!(
                shared.store.session(named)?.unwrap().state,
                SessionState::Live
            );
            assert!(
                shared
                    .take_unmanaged_hook(&SessionSelector {
                        session_id: Some(named.into()),
                        claude_pid: None
                    })
                    .is_some()
            );
        }
        Ok(())
    }
}
