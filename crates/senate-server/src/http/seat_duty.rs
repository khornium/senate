//! Server-enforced seat admission, duty quality, duplicate-duty, and per-owner
//! seat-cap checks on a committee.
//!
//! 1. **Admission allowlist (`CommitteeSeatPolicy::allowed_principals` /
//!    `allowed_senators`)**: when configured (globally, per-committee in
//!    `senated.toml`, or via runtime `PUT /v1/committees/{c}/seat-policy`),
//!    ordinary agent seats outside the allowlist are refused with `403`.
//! 2. **Duty requirement (`seat_duty_policy = "require"`)**: a brand-new seat
//!    must carry a sound duty passing [`check_duty_quality`], and an active
//!    seat cannot clear its duty.
//! 3. **Duplicate duty (`DuplicateDutyPolicy`)**: defaults to `replace_own` —
//!    if another non-unseated agent on the committee holds the same normalized
//!    duty ([`duty_dedup_key`]):
//!    - `off`: allow;
//!    - `reject`: `409 Conflict` with conflicting seat(s) and `unseat` hint;
//!    - `replace_own`: if every conflict belongs to the same owner and is
//!      offline (not `online`), automatically `unseat` those stale seats (and
//!      release their committee aliases) before admitting the new seat; if any
//!      conflict is `online` or belongs to another person, return `409 Conflict`.
//! 4. **Per-owner seat cap (`max_seats_per_owner`)**: evaluated after
//!    `replace_own` frees any stale same-duty seat; refuses a new seat over the
//!    cap with `409 Conflict` listing the owner's current seats.
//!
//! People, the built-in session, the Speaker and every secretary are always
//! exempt ([`exempt`]).

use std::collections::BTreeSet;

use senate_core::api::PresencePage;
use senate_core::{
    Address, CommitteeId, CommitteeSeatAction, CommitteeSeatChange, DuplicateDutyPolicy,
    DutyPayload, EventId, Hub, Locale, Name, PresenceState, Roster, SenatorName,
    check_duty_quality, duty_dedup_key, duty_template, normalize_duty, seat_duty_exempt,
};

use super::{ApiFailure, AppState};

/// Whether the policy leaves `senator` alone: anyone but an agent's
/// ordinary seat.
fn exempt(roster: &Roster, senator: &SenatorName) -> bool {
    roster.built_in() == Some(senator)
        || seat_duty_exempt(senator, &roster.people(), roster.office().as_ref())
        || roster
            .secretaries()
            .values()
            .any(|secretaries| secretaries.contains(senator))
}

/// How the committee knows an agent's seat.
enum Seat {
    /// Never seen here: no presence, no explicit seat, no duty.
    New,
    /// Seated here, now or before.
    Known,
    /// Explicitly unseated.
    Unseated,
}

async fn seat(
    state: &AppState,
    committee: &CommitteeId,
    agent: &SenatorName,
    page: &PresencePage,
) -> Result<Seat, ApiFailure> {
    if state.hub.is_explicitly_unseated(committee, agent).await? {
        return Ok(Seat::Unseated);
    }
    let known = page.duties.contains_key(agent) || page.agents.iter().any(|p| &p.agent == agent);
    Ok(if known { Seat::Known } else { Seat::New })
}

fn required(locale: Locale) -> &'static str {
    locale.pick(
        "本 Senate 要求 Agent 席位声明职责（seat_duty_policy = \"require\"）",
        "this Senate requires a duty of every agent seat (seat_duty_policy = \"require\")",
    )
}

async fn display_seat(state: &AppState, committee: &CommitteeId, senator: &SenatorName) -> String {
    let aliases = state.hub.aliases().await;
    match aliases.alias_of(committee, senator) {
        Some(alias) => format!("{alias} ({senator})"),
        None => senator.to_string(),
    }
}

async fn unseat_target(state: &AppState, committee: &CommitteeId, senator: &SenatorName) -> String {
    let aliases = state.hub.aliases().await;
    match aliases.alias_of(committee, senator) {
        Some(alias) => alias.to_string(),
        None => senator.to_string(),
    }
}

/// Enforce `DuplicateDutyPolicy` for `agent` claiming `duty` on `committee`.
/// Under `ReplaceOwn`, automatically unseats conflicting offline seats owned by
/// the same owner and returns the set of seats removed so callers can exclude
/// them from seat-cap counts.
async fn enforce_duplicate_duty(
    state: &AppState,
    roster: &Roster,
    committee: &CommitteeId,
    agent: &SenatorName,
    duty: &str,
    policy: DuplicateDutyPolicy,
    page: &PresencePage,
) -> Result<BTreeSet<SenatorName>, ApiFailure> {
    if policy == DuplicateDutyPolicy::Off {
        return Ok(BTreeSet::new());
    }
    let key = duty_dedup_key(duty);
    if key.is_empty() {
        return Ok(BTreeSet::new());
    }

    struct Conflict {
        senator: SenatorName,
        owner: Option<Name>,
        online: bool,
    }

    let mut conflicts = Vec::new();
    for (other, other_duty) in &page.duties {
        if other == agent || exempt(roster, other) {
            continue;
        }
        if state.hub.is_explicitly_unseated(committee, other).await? {
            continue;
        }
        if duty_dedup_key(other_duty) != key {
            continue;
        }
        let online = page
            .agents
            .iter()
            .any(|p| &p.agent == other && p.state == PresenceState::Online);
        conflicts.push(Conflict {
            senator: other.clone(),
            owner: roster.owner_of(other).cloned(),
            online,
        });
    }

    if conflicts.is_empty() {
        return Ok(BTreeSet::new());
    }

    let owner = roster.owner_of(agent);
    if policy == DuplicateDutyPolicy::ReplaceOwn
        && let Some(owner_name) = owner
        && conflicts
            .iter()
            .all(|c| c.owner.as_ref() == Some(owner_name) && !c.online)
    {
        let mut replaced = BTreeSet::new();
        for c in &conflicts {
            let change = CommitteeSeatChange {
                senator: c.senator.clone(),
                action: CommitteeSeatAction::Unseat,
                by: owner_name.clone(),
            };
            state
                .hub
                .set_committee_seat(committee, change, EventId::new(), false)
                .await?;
            tracing::info!(
                %committee,
                replaced = %c.senator,
                incoming = %agent,
                owner = %owner_name,
                "auto-unseated offline seat with duplicate duty"
            );
            replaced.insert(c.senator.clone());
        }
        return Ok(replaced);
    }

    let locale = state.hub.locale();
    let mut descriptions = Vec::with_capacity(conflicts.len());
    for c in &conflicts {
        let shown = display_seat(state, committee, &c.senator).await;
        let state_label = match (c.online, locale) {
            (true, Locale::Zh) => "在线",
            (false, Locale::Zh) => "离线",
            (true, Locale::En) => "online",
            (false, Locale::En) => "offline",
        };
        let entry = match &c.owner {
            Some(o) => format!("{shown} ({o}, {state_label})"),
            None => format!("{shown} ({state_label})"),
        };
        descriptions.push(entry);
    }
    let first_target = unseat_target(state, committee, &conflicts[0].senator).await;
    let joined = descriptions.join(", ");
    let cmd = format!("senate senator unseat {first_target} --committee {committee}");
    Err(ApiFailure::conflict(locale.pick(
        format!(
            "委员会 `{committee}` 中已存在相同职责（duty）的席位：{joined}。请改用不同的职责，或先移除旧席位（`{cmd}`）。"
        ),
        format!(
            "committee `{committee}` already has a seat with the same duty: {joined}. Use a distinct duty, or unseat the existing seat first (`{cmd}`)."
        ),
    )))
}

/// `agent` is about to take a seat on `committee` (a stream, a heartbeat,
/// a cursor, an explicit join). Checks:
/// 1. Committee admission allowlist (`allowed_principals` / `allowed_senators`);
/// 2. Under `seat_duty_policy = "require"`, a brand-new seat must declare a
///    sound duty first;
/// 3. Duplicate-duty policy (`off` / `reject` / `replace_own`);
/// 4. Per-owner seat cap (`max_seats_per_owner`).
pub(super) async fn check_seat(
    state: &AppState,
    committee: &CommitteeId,
    agent: &SenatorName,
    offered: Option<&str>,
) -> Result<(), ApiFailure> {
    let roster = state.hub.roster_now();
    if exempt(&roster, agent) {
        return Ok(());
    }
    let locale = state.hub.locale();
    let owner = roster.owner_of(agent);
    let policy = state.hub.committee_seat_policy(committee).await?.effective;

    // 1. Committee admission allowlist.
    if !policy.allows_agent(owner, agent) {
        let who = Address::senator(agent).in_text();
        return Err(ApiFailure::forbidden(locale.pick(
            format!(
                "委员会 `{committee}` 的席位准入策略不允许 {who} 入席；请联系委员会管理员或 Senate 负责人调整策略（`senate committee policy {committee}`）。"
            ),
            format!(
                "committee `{committee}` seat policy does not admit {who}; ask the committee owner or Senate admin to update it (`senate committee policy {committee}`)."
            ),
        )));
    }

    let page = state.hub.presence(committee).await?;
    let current_seat = seat(state, committee, agent, &page).await?;

    // 2. Duty requirement for new seats under `seat_duty_policy = "require"`.
    let offered_clean = offered.map(normalize_duty).filter(|d| !d.is_empty());
    let mut write_offered_duty: Option<DutyPayload> = None;
    if state.hub.seat_duty_policy().is_require() && matches!(current_seat, Seat::New) {
        let who = Address::senator(agent).in_text();
        let Some(duty) = offered_clean.clone() else {
            return Err(ApiFailure::bad_request(locale.pick(
                format!(
                    "{}：{who} 在 `{committee}` 是新席位，还没有职责，不能入席。请先设置职责（`senate join {committee} --duty '…'`、`senate spawn --duty '…'` 或 `senate senator duty`）。{}",
                    required(locale),
                    duty_template(locale)
                ),
                format!(
                    "{}: {who} is new to `{committee}` and has no duty there, so it is not seated. Set one first (`senate join {committee} --duty '…'`, `senate spawn --duty '…'` or `senate senator duty`). {}",
                    required(locale),
                    duty_template(locale)
                ),
            )));
        };
        let payload = DutyPayload {
            senator: agent.clone(),
            duty,
        };
        payload.check().map_err(ApiFailure::bad_request)?;
        check_duty_quality(&payload.duty, locale).map_err(|e| refused_quality(locale, &e))?;
        write_offered_duty = Some(payload);
    }

    // 3. Duplicate-duty check (offered duty on join, or existing duty recorded
    //    for this seat on the committee).
    let effective_duty = offered_clean
        .as_deref()
        .or_else(|| page.duties.get(agent).map(String::as_str));
    let replaced = if let Some(duty) = effective_duty {
        enforce_duplicate_duty(
            state,
            &roster,
            committee,
            agent,
            duty,
            policy.effective_duplicate_duty(),
            &page,
        )
        .await?
    } else {
        BTreeSet::new()
    };

    // 4. Per-owner seat cap for newly seated agents (evaluated after
    //    `replace_own` has freed any stale duplicate-duty seats).
    let already_seated = page.agents.iter().any(|p| &p.agent == agent);
    if !already_seated && let (Some(limit), Some(owner_name)) = (policy.max_seats_per_owner, owner)
    {
        let mut owned_seats = Vec::new();
        for p in &page.agents {
            if &p.agent == agent || replaced.contains(&p.agent) || exempt(&roster, &p.agent) {
                continue;
            }
            if roster.owner_of(&p.agent) == Some(owner_name)
                && !state
                    .hub
                    .is_explicitly_unseated(committee, &p.agent)
                    .await?
            {
                owned_seats.push(p.agent.clone());
            }
        }
        if owned_seats.len() as u32 >= limit {
            let mut shown = Vec::with_capacity(owned_seats.len());
            for s in &owned_seats {
                shown.push(display_seat(state, committee, s).await);
            }
            let first_target = unseat_target(state, committee, &owned_seats[0]).await;
            let list = shown.join(", ");
            let cmd = format!("senate senator unseat {first_target} --committee {committee}");
            return Err(ApiFailure::conflict(locale.pick(
                format!(
                    "委员会 `{committee}` 限制每人最多同时注册 {limit} 个 Agent 席位，{owner_name} 当前已有：{list}。请先移除不再使用的席位（`{cmd}`）。"
                ),
                format!(
                    "committee `{committee}` allows at most {limit} active agent seat(s) per owner; {owner_name} already has: {list}. Unseat one first (`{cmd}`)."
                ),
            )));
        }
    }

    if let Some(payload) = write_offered_duty {
        state
            .hub
            .resolve_and_append(payload.note(committee.clone(), Address::senator(agent)))
            .await?;
    }
    Ok(())
}

fn refused_quality(locale: Locale, error: &senate_core::DutyQualityError) -> ApiFailure {
    ApiFailure::bad_request(locale.pick(
        format!("{}：{error}", required(locale)),
        format!("{}: {error}", required(locale)),
    ))
}

/// A duty note the sender may write ([`super::check_duty`]):
/// - Under `seat_duty_policy = "require"`, it neither clears the duty of an
///   agent seated on the committee nor sets one that says too little.
/// - Under `DuplicateDutyPolicy` (`reject` / `replace_own`), a non-empty duty
///   cannot collide with another active agent's duty on the same committee.
pub(super) async fn check_note(
    state: &AppState,
    roster: &Roster,
    committee: &CommitteeId,
    payload: &DutyPayload,
) -> Result<(), ApiFailure> {
    if exempt(roster, &payload.senator) {
        return Ok(());
    }
    let locale = state.hub.locale();
    let duty = normalize_duty(&payload.duty);
    let page = state.hub.presence(committee).await?;
    if !duty.is_empty() {
        if state.hub.seat_duty_policy().is_require() {
            check_duty_quality(&duty, locale).map_err(|e| refused_quality(locale, &e))?;
        }
        let policy = state.hub.committee_seat_policy(committee).await?.effective;
        if !state
            .hub
            .is_explicitly_unseated(committee, &payload.senator)
            .await?
        {
            enforce_duplicate_duty(
                state,
                roster,
                committee,
                &payload.senator,
                &duty,
                policy.effective_duplicate_duty(),
                &page,
            )
            .await?;
        }
        return Ok(());
    }
    if !state.hub.seat_duty_policy().is_require() {
        return Ok(());
    }
    if !matches!(
        seat(state, committee, &payload.senator, &page).await?,
        Seat::Known
    ) {
        // Unseated, or never here: nothing routes to it.
        return Ok(());
    }
    let who = Address::senator(&payload.senator).in_text();
    Err(ApiFailure::bad_request(locale.pick(
        format!(
            "{}：{who} 仍在 `{committee}` 入席，职责不能清空。请改设新的职责，或先让该席位退席。{}",
            required(locale),
            duty_template(locale)
        ),
        format!(
            "{}: {who} is seated on `{committee}`, so its duty is not cleared. Set another one, or unseat the agent first. {}",
            required(locale),
            duty_template(locale)
        ),
    )))
}
