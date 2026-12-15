use chrono::{Duration, TimeZone, Utc};
use serde_json::json;

use super::*;
use crate::batch_plan::{BatchStage, ReconcileReason};
use crate::event::Source;
use crate::proposal::{ProposalFold, ProposalPayload, ProposalVote};
use crate::roster::People;
use crate::task::needs_triage;

const SHA: &str = "0a6e8a10c0ffee0a6e8a10c0ffee0a6e8a10c0ff";

fn committee() -> CommitteeId {
    "senate".parse().unwrap()
}

fn name(s: &str) -> Name {
    Name::new(s).unwrap()
}

fn seat(s: &str) -> SenatorName {
    s.parse().unwrap()
}

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 15, 9, 0, 0).unwrap()
}

fn spec() -> ActionSpec {
    ActionSpec {
        seat: seat("deployer"),
        action: name("deploy-site"),
        params: BTreeMap::from([
            ("target".to_owned(), "senate-website".to_owned()),
            ("env".to_owned(), "production".to_owned()),
        ]),
        commit_sha: Some(SHA.to_owned()),
        expires_at: Some(t0() + Duration::hours(1)),
    }
}

#[test]
fn the_canonical_rendering_is_exact_and_in_key_order() {
    assert_eq!(
        spec().render_canonical(),
        format!(
            "action: deploy-site\nseat: senator::deployer\ncommit_sha: {SHA}\n\
             expires_at: 2026-12-15T10:00:00Z\nparams:\n  env: production\n  target: senate-website"
        )
    );
    let bare = ActionSpec {
        seat: seat("deployer"),
        action: name("restart"),
        params: BTreeMap::new(),
        commit_sha: None,
        expires_at: None,
    };
    assert_eq!(
        bare.render_canonical(),
        "action: restart\nseat: senator::deployer\nparams: (none)"
    );
}

#[test]
fn hidden_characters_render_as_visible_escapes() {
    let mut s = spec();
    s.params = BTreeMap::from([
        // A right-to-left override that would flip "txt.exe" on screen.
        ("file".to_owned(), "inv\u{202E}exe.txt".to_owned()),
        ("isolate".to_owned(), "a\u{2066}b\u{2069}".to_owned()),
        ("marks".to_owned(), "\u{200E}\u{200F}\u{061C}".to_owned()),
        (
            "zw".to_owned(),
            "pay\u{200B}pal\u{200C}\u{200D}\u{FEFF}".to_owned(),
        ),
        ("ctl".to_owned(), "a\tb\u{7}c\u{1b}[31m".to_owned()),
        ("slash".to_owned(), "C:\\u{202e}".to_owned()),
    ]);
    let rendered = s.render_canonical();
    assert!(
        rendered.contains("  file: inv\\u{202e}exe.txt"),
        "{rendered}"
    );
    assert!(
        rendered.contains("  isolate: a\\u{2066}b\\u{2069}"),
        "{rendered}"
    );
    assert!(
        rendered.contains("  marks: \\u{200e}\\u{200f}\\u{61c}"),
        "{rendered}"
    );
    assert!(
        rendered.contains("  zw: pay\\u{200b}pal\\u{200c}\\u{200d}\\u{feff}"),
        "{rendered}"
    );
    assert!(
        rendered.contains("  ctl: a\\u{9}b\\u{7}c\\u{1b}[31m"),
        "{rendered}"
    );
    // A literal backslash is doubled: it never reads as an escape.
    assert!(rendered.contains("  slash: C:\\\\u{202e}"), "{rendered}");
    assert!(
        !rendered.chars().any(is_hidden_char_but_newline),
        "{rendered}"
    );
    // Every param is its own line.
    assert_eq!(rendered.lines().count(), 4 + 1 + 6);
}

fn is_hidden_char_but_newline(c: char) -> bool {
    c != '\n' && is_hidden_char(c)
}

#[test]
fn every_bidi_and_zero_width_character_is_hidden() {
    for c in ('\u{202A}'..='\u{202E}')
        .chain('\u{2066}'..='\u{2069}')
        .chain(['\u{200E}', '\u{200F}', '\u{061C}', '\u{FEFF}'])
        .chain('\u{200B}'..='\u{200D}')
    {
        assert!(is_hidden_char(c), "{c:?}");
        assert_eq!(
            escape_visible(&c.to_string()),
            format!("\\u{{{:x}}}", c as u32)
        );
    }
    assert_eq!(
        escape_visible("plain ascii, 中文 ok"),
        "plain ascii, 中文 ok"
    );
}

#[test]
fn a_valid_spec_passes() {
    spec().validate().unwrap();
    let mut long = spec();
    long.commit_sha = Some("ab".repeat(32));
    long.validate().unwrap();
}

#[test]
fn validation_bounds_every_field() {
    let refuse = |f: &dyn Fn(&mut ActionSpec), what: &str| {
        let mut s = spec();
        f(&mut s);
        let err = s.validate().unwrap_err();
        assert!(err.contains(what), "{what}: {err}");
    };
    refuse(&|s| s.action = name("中文"), "slug");
    refuse(
        &|s| {
            s.params = (0..=MAX_ACTION_PARAMS)
                .map(|i| (format!("k{i}"), "v".to_owned()))
                .collect();
        },
        "at most 32 params",
    );
    refuse(
        &|s| {
            s.params.insert("has space".into(), "v".into());
        },
        "param key",
    );
    refuse(
        &|s| {
            s.params.insert(String::new(), "v".into());
        },
        "param key",
    );
    refuse(
        &|s| {
            s.params.insert("k".repeat(65), "v".into());
        },
        "param key",
    );
    refuse(
        &|s| {
            s.params.insert("ключ".into(), "v".into());
        },
        "param key",
    );
    refuse(
        &|s| {
            s.params.insert("multi".into(), "one\ntwo".into());
        },
        "single line",
    );
    refuse(
        &|s| {
            s.params.insert("cr".into(), "one\rtwo".into());
        },
        "single line",
    );
    refuse(
        &|s| {
            s.params = BTreeMap::from([("big".to_owned(), "x".repeat(16 * 1024))]);
        },
        "bytes",
    );
    refuse(
        &|s| s.commit_sha = Some("abc1234".into()),
        "full Git commit id",
    );
    refuse(
        &|s| s.commit_sha = Some("g".repeat(40)),
        "full Git commit id",
    );
    refuse(&|s| s.commit_sha = Some(SHA.to_uppercase()), "lowercase");
    // At the byte cap exactly: allowed.
    let mut at_cap = spec();
    at_cap.params = BTreeMap::from([("k".to_owned(), "x".repeat(16 * 1024 - 1))]);
    at_cap.validate().unwrap();
    let mut keys = spec();
    keys.params = BTreeMap::from([("A.b_c-9".to_owned(), String::new())]);
    keys.validate().unwrap();
}

#[test]
fn a_seat_is_a_flat_primary_name_never_a_guest_or_keyword() {
    let mut value = spec().value();
    for bad in [
        "guest::feishu:ou_1",
        "guest",
        "speaker",
        "senator::x",
        "a/b",
        "",
        "Deployer",
    ] {
        value["seat"] = json!(bad);
        assert!(
            serde_json::from_value::<ActionSpec>(value.clone()).is_err(),
            "{bad:?}"
        );
    }
    value["seat"] = json!("deployer");
    assert_eq!(serde_json::from_value::<ActionSpec>(value).unwrap(), spec());
}

#[test]
fn expiry_is_at_or_after() {
    let s = spec();
    let at = s.expires_at.unwrap();
    assert!(!s.expired(at - Duration::seconds(1)));
    assert!(s.expired(at));
    assert!(s.expired(at + Duration::seconds(1)));
    let mut never = spec();
    never.expires_at = None;
    assert!(!never.expired(at + Duration::days(365)));
}

#[test]
fn the_effect_is_tagged_action_and_validated() {
    let effect = ProposalEffect::Action { spec: spec() };
    assert_eq!(effect.kind(), "action");
    let value = serde_json::to_value(&effect).unwrap();
    assert_eq!(value["kind"], "action");
    assert_eq!(value["spec"]["action"], "deploy-site");
    assert!(value["spec"].get("impact").is_none());
    assert_eq!(
        serde_json::from_value::<ProposalEffect>(value).unwrap(),
        effect
    );
    effect.validate().unwrap();
    let mut bad = spec();
    bad.commit_sha = Some("abc".into());
    let err = ProposalEffect::Action { spec: bad }.validate().unwrap_err();
    assert!(err.starts_with("effect.spec:"), "{err}");
}

// ---- dispatch ----

struct Log {
    events: Vec<Event>,
    fold: ProposalFold,
}

impl Log {
    fn new() -> Self {
        Self {
            events: Vec::new(),
            fold: ProposalFold::new(),
        }
    }

    fn push(&mut self, e: NewEvent) -> Event {
        let seq = Seq(self.events.len() as u64 + 1);
        let event = e.into_event(seq, t0());
        self.fold.observe(&event);
        self.events.push(event.clone());
        event
    }
}

fn payload(spec: ActionSpec) -> ProposalPayload {
    ProposalPayload {
        v: 1,
        title: "Deploy the site".into(),
        resolution: "Deploy exactly this commit".into(),
        effect: ProposalEffect::Action { spec },
        origin_order: None,
        origin_order_rev: None,
        matters: Vec::new(),
        supersedes: None,
    }
}

/// A proposal opened and approved by wendell; the dispatch derived from it.
fn approved(log: &mut Log) -> (ProposalRecord, ActionDispatchPayload) {
    let root = log.push(
        NewEvent::new(
            committee(),
            Kind::Note,
            Address::senator(&seat("claude")),
            "why",
        )
        .with_meta(meta::PROPOSAL, payload(spec()).value()),
    );
    log.push(
        NewEvent::new(
            committee(),
            Kind::Note,
            Address::senior(&name("wendell")),
            "",
        )
        .in_thread(root.seq)
        .with_meta(
            meta::PROPOSAL_VOTE,
            ProposalVote::Approved {
                by: name("wendell"),
                revision: root.id.clone(),
            }
            .value(),
        ),
    );
    let record = log.fold.get(root.seq).unwrap().clone();
    assert_eq!(record.state, ProposalState::Approved);
    let dispatch = ActionDispatchPayload::for_proposal(&record, name("wendell")).unwrap();
    (record, dispatch)
}

#[test]
fn the_dispatch_id_is_derived_from_the_proposal_and_revision() {
    let (p, r1, r2) = (EventId::new(), EventId::new(), EventId::new());
    assert_eq!(
        ActionDispatchPayload::dispatch_id(&p, &r1),
        ActionDispatchPayload::dispatch_id(&p, &r1)
    );
    assert_ne!(
        ActionDispatchPayload::dispatch_id(&p, &r1),
        ActionDispatchPayload::dispatch_id(&p, &r2)
    );
    assert_ne!(
        ActionDispatchPayload::dispatch_id(&p, &r1),
        ActionDispatchPayload::dispatch_id(&EventId::new(), &r1)
    );
}

#[test]
fn the_dispatch_event_is_a_root_request_to_exactly_the_seat() {
    let mut log = Log::new();
    let (record, dispatch) = approved(&mut log);
    let event = dispatch.event(committee());
    assert_eq!(event.kind, Kind::Request);
    assert_eq!(event.thread, None);
    assert_eq!(event.from, Address::senior(&name("wendell")));
    assert_eq!(event.to, vec![Address::senator(&seat("deployer"))]);
    assert_eq!(event.body, spec().render_canonical());
    assert_eq!(
        event.id,
        ActionDispatchPayload::dispatch_id(&record.root_id, &record.revision)
    );
    let stored = log.push(event);
    assert_eq!(
        ActionDispatchPayload::counts_for(&stored, &record),
        Some(dispatch)
    );
    assert!(is_action_dispatch(&stored));
}

#[test]
fn a_dispatch_counts_only_with_the_derived_id_and_the_approved_spec() {
    let mut log = Log::new();
    let (record, dispatch) = approved(&mut log);
    // Another id.
    let wrong_id = log.push(dispatch.event(committee()).with_id(EventId::new()));
    assert!(ActionDispatchPayload::counts_for(&wrong_id, &record).is_none());
    // Another spec.
    let mut forged = dispatch.clone();
    forged.spec.params.insert("env".into(), "staging".into());
    let wrong_spec = log.push(forged.event(committee()));
    assert!(ActionDispatchPayload::counts_for(&wrong_spec, &record).is_none());
    // Another addressee.
    let mut wrong_to = dispatch.event(committee());
    wrong_to.to = vec![Address::senator(&seat("other"))];
    let wrong_to = log.push(wrong_to);
    assert!(ActionDispatchPayload::counts_for(&wrong_to, &record).is_none());
    // An open proposal counts nothing.
    let mut open = record.clone();
    open.state = ProposalState::Open;
    let good = log.push(dispatch.event(committee()));
    assert!(ActionDispatchPayload::counts_for(&good, &open).is_none());
    assert!(ActionDispatchPayload::counts_for(&good, &record).is_some());
    // A reply in a thread is no dispatch.
    let reply = log.push(dispatch.event(committee()).in_thread(Seq(1)));
    assert!(ActionDispatchPayload::of(&reply).is_none());
}

#[test]
fn a_dispatch_skips_triage() {
    let mut log = Log::new();
    let (_, dispatch) = approved(&mut log);
    let people = People::new([name("wendell")]);
    let root = log.push(dispatch.event(committee()));
    assert!(!needs_triage(&root, &people));
    // The same request without the server's payload is triaged.
    let mut plain = dispatch.event(committee()).with_id(EventId::new());
    plain.meta.remove(meta::ACTION_DISPATCH);
    let plain = log.push(plain);
    assert!(needs_triage(&plain, &people));
}

// ---- receipts ----

fn receipt(root: &Event, phase: BatchReceiptPhase) -> NewEvent {
    let r = ActionReceipt::for_dispatch(
        root,
        phase,
        Some("https://ci.example/run/7".into()),
        Some("deployed".into()),
    )
    .unwrap();
    NewEvent::new(
        committee(),
        Kind::Status,
        Address::senator(&seat("deployer")),
        "",
    )
    .with_id(ActionReceipt::event_id(&root.id, phase))
    .in_thread(root.seq)
    .with_meta(meta::ACTION_RECEIPT, r.value())
}

fn dispatched() -> (Log, Event) {
    let mut log = Log::new();
    let (_, dispatch) = approved(&mut log);
    let root = log.push(dispatch.event(committee()));
    (log, root)
}

#[test]
fn a_receipt_verifies_only_from_the_seat_as_itself_in_the_thread() {
    let (mut log, root) = dispatched();
    let good = log.push(receipt(&root, BatchReceiptPhase::Started));
    assert_eq!(
        ActionReceipt::verified(&good, &root).unwrap().phase,
        BatchReceiptPhase::Started
    );

    let mut other = receipt(&root, BatchReceiptPhase::Completed);
    other.from = Address::senator(&seat("intruder"));
    assert!(ActionReceipt::verified(&log.push(other), &root).is_none());

    let proxied = receipt(&root, BatchReceiptPhase::Completed)
        .on_behalf_of(Address::senior(&name("wendell")));
    assert!(ActionReceipt::verified(&log.push(proxied), &root).is_none());

    let mut sourced = receipt(&root, BatchReceiptPhase::Completed);
    sourced.source = Some(
        serde_json::from_value::<Source>(json!({"platform": "feishu", "group_id": "g"})).unwrap(),
    );
    assert!(ActionReceipt::verified(&log.push(sourced), &root).is_none());

    let elsewhere = receipt(&root, BatchReceiptPhase::Completed).in_thread(Seq(1));
    assert!(ActionReceipt::verified(&log.push(elsewhere), &root).is_none());

    let mut wrong_action = receipt(&root, BatchReceiptPhase::Completed);
    let mut r = ActionReceipt::of_new(&wrong_action).unwrap();
    r.action = name("rollback");
    wrong_action
        .meta
        .insert(meta::ACTION_RECEIPT.into(), r.value());
    assert!(ActionReceipt::verified(&log.push(wrong_action), &root).is_none());

    let mut wrong_id = receipt(&root, BatchReceiptPhase::Completed);
    let mut r = ActionReceipt::of_new(&wrong_id).unwrap();
    r.dispatch_id = EventId::new();
    wrong_id.meta.insert(meta::ACTION_RECEIPT.into(), r.value());
    assert!(ActionReceipt::verified(&log.push(wrong_id), &root).is_none());

    let mut multiline = receipt(&root, BatchReceiptPhase::Completed);
    let mut r = ActionReceipt::of_new(&multiline).unwrap();
    r.detail = Some("one\ntwo".into());
    multiline
        .meta
        .insert(meta::ACTION_RECEIPT.into(), r.value());
    assert!(ActionReceipt::verified(&log.push(multiline), &root).is_none());
}

#[test]
fn receipt_shape_is_bounded() {
    let (_, root) = dispatched();
    let base =
        ActionReceipt::for_dispatch(&root, BatchReceiptPhase::Completed, None, None).unwrap();
    base.check().unwrap();
    let with = |evidence: Option<&str>, detail: Option<&str>| ActionReceipt {
        evidence_ref: evidence.map(str::to_owned),
        detail: detail.map(str::to_owned),
        ..base.clone()
    };
    with(Some("run-7"), Some("ok")).check().unwrap();
    assert!(with(Some(" run-7"), None).check().is_err());
    assert!(with(Some(""), None).check().is_err());
    assert!(with(Some(&"e".repeat(201)), None).check().is_err());
    assert!(with(None, Some(&"d".repeat(501))).check().is_err());
    assert!(with(None, Some("a\u{202E}b")).check().is_err());
    // A seat never reports "uncertain".
    let mut value = base.value();
    value["phase"] = json!("uncertain");
    assert!(serde_json::from_value::<ActionReceipt>(value).is_err());
}

#[test]
fn receipt_ids_are_derived_per_phase() {
    let id = EventId::new();
    assert_eq!(
        ActionReceipt::event_id(&id, BatchReceiptPhase::Started),
        ActionReceipt::event_id(&id, BatchReceiptPhase::Started)
    );
    assert_ne!(
        ActionReceipt::event_id(&id, BatchReceiptPhase::Started),
        ActionReceipt::event_id(&id, BatchReceiptPhase::Completed)
    );
}

#[test]
fn progress_starts_granted_and_moves_only_on_verified_receipts() {
    let (mut log, root) = dispatched();
    let stage = |log: &Log| {
        action_progress(&root, &log.events, BatchDelivery::Unknown)
            .unwrap()
            .stage
    };
    assert_eq!(stage(&log), BatchStage::Granted);
    assert_eq!(
        action_progress(&root, &log.events, BatchDelivery::Delivered)
            .unwrap()
            .stage,
        BatchStage::Delivered
    );
    log.push(receipt(&root, BatchReceiptPhase::Started));
    assert_eq!(stage(&log), BatchStage::Started);
    log.push(receipt(&root, BatchReceiptPhase::Completed));
    assert_eq!(stage(&log), BatchStage::Completed);

    // Failed.
    let (mut log, root2) = dispatched();
    log.push(receipt(&root2, BatchReceiptPhase::Failed));
    assert_eq!(
        action_progress(&root2, &log.events, BatchDelivery::Unknown)
            .unwrap()
            .stage,
        BatchStage::Failed
    );
}

#[test]
fn unverified_activity_means_reconcile() {
    let (mut log, root) = dispatched();
    log.push(
        NewEvent::new(
            committee(),
            Kind::Answer,
            Address::senator(&seat("deployer")),
            "done, trust me",
        )
        .in_thread(root.seq),
    );
    let p = action_progress(&root, &log.events, BatchDelivery::Unknown).unwrap();
    assert_eq!(p.reconcile, Some(ReconcileReason::UnverifiedActivity));

    let (mut log, root) = dispatched();
    let mut forged = receipt(&root, BatchReceiptPhase::Completed);
    forged.from = Address::senator(&seat("intruder"));
    log.push(forged);
    let p = action_progress(&root, &log.events, BatchDelivery::Unknown).unwrap();
    assert_eq!(p.reconcile, Some(ReconcileReason::UnverifiedReceipt));

    // Not an action dispatch at all.
    let plain = log.events[0].clone();
    assert!(action_progress(&plain, &log.events, BatchDelivery::Unknown).is_none());
}

#[test]
fn verified_receipts_lists_only_sound_ones_in_order() {
    let (mut log, root) = dispatched();
    log.push(receipt(&root, BatchReceiptPhase::Started));
    let mut forged = receipt(&root, BatchReceiptPhase::Failed);
    forged.from = Address::senator(&seat("intruder"));
    log.push(forged);
    log.push(receipt(&root, BatchReceiptPhase::Completed));
    let phases: Vec<_> = verified_receipts(&root, &log.events)
        .map(|(_, r)| r.phase)
        .collect();
    assert_eq!(
        phases,
        [BatchReceiptPhase::Started, BatchReceiptPhase::Completed]
    );
}

// ---- fold, attestation, outcome ----

use crate::standing_order::{OrderRunCompletion, OrderRunOutcome, order_sender};

fn completion(order: &str, proposal: Seq, sha: &str) -> NewEvent {
    NewEvent::new(
        committee(),
        Kind::Note,
        order_sender(&name(order)),
        "run done",
    )
    .in_thread(Seq(1))
    .with_meta(
        meta::ORDER_RUN,
        OrderRunPayload::Completed(OrderRunCompletion {
            run_id: EventId::new(),
            order: name(order),
            outcome: OrderRunOutcome::Finding,
            summary: None,
            proposal_seq: Some(proposal),
            commit_sha: Some(sha.to_owned()),
            handled_matters: Vec::new(),
            error: None,
            recovered: false,
            by: name("wendell"),
        })
        .value(),
    )
}

#[test]
fn the_fold_keeps_dispatches_and_verified_receipts() {
    let (mut log, root) = dispatched();
    let mut fold = ActionFold::new();
    log.push(receipt(&root, BatchReceiptPhase::Started));
    let mut forged = receipt(&root, BatchReceiptPhase::Completed);
    forged.from = Address::senator(&seat("intruder"));
    log.push(forged);
    let done = log.push(receipt(&root, BatchReceiptPhase::Failed));
    for e in &log.events {
        fold.observe(e);
    }
    assert_eq!(fold.dispatch_seq(&root.id), Some(root.seq));
    assert_eq!(fold.dispatch(root.seq).unwrap().id, root.id);
    assert_eq!(fold.receipts(root.seq).len(), 2);
    let (seq, terminal) = fold.terminal(root.seq).unwrap();
    assert_eq!(
        (*seq, terminal.phase),
        (done.seq, BatchReceiptPhase::Failed)
    );
    assert!(fold.dispatch_seq(&EventId::new()).is_none());
}

#[test]
fn approval_needs_the_run_to_attest_the_same_commit() {
    let mut log = Log::new();
    let mut p = payload(spec());
    p.origin_order = Some(name("website-sync"));
    let root = log.push(
        NewEvent::new(
            committee(),
            Kind::Note,
            Address::senator(&seat("claude")),
            "why",
        )
        .with_meta(meta::PROPOSAL, p.value()),
    );
    let record = log.fold.get(root.seq).unwrap().clone();
    let mut fold = ActionFold::new();
    let refusal = attestation_refusal(&fold, &record).unwrap();
    assert!(refusal.contains("no completed run"), "{refusal}");

    // Another order's run, and the right order's run for another proposal.
    for e in [
        log.push(completion("other", root.seq, SHA)),
        log.push(completion("website-sync", Seq(999), SHA)),
    ] {
        fold.observe(&e);
    }
    assert!(attestation_refusal(&fold, &record).is_some());

    // The run attests a different commit.
    fold.observe(&log.push(completion("website-sync", root.seq, &"b".repeat(40))));
    let refusal = attestation_refusal(&fold, &record).unwrap();
    assert!(refusal.contains("not 0a6e8a10"), "{refusal}");

    // It attests the same commit (in upper case, as a daemon may print it).
    fold.observe(&log.push(completion("website-sync", root.seq, &SHA.to_uppercase())));
    assert!(attestation_refusal(&fold, &record).is_none());

    // A completion not from the order engine's sender does not count.
    let mut fold = ActionFold::new();
    let mut forged = completion("website-sync", root.seq, SHA);
    forged.from = Address::senator(&seat("claude"));
    fold.observe(&log.push(forged));
    assert!(attestation_refusal(&fold, &record).is_some());

    // No origin order or no commit: nothing to bind.
    let mut free = record.clone();
    free.origin_order = None;
    assert!(attestation_refusal(&ActionFold::new(), &free).is_none());
    let mut no_sha = record;
    no_sha.effect = ProposalEffect::Action {
        spec: ActionSpec {
            commit_sha: None,
            ..spec()
        },
    };
    assert!(attestation_refusal(&ActionFold::new(), &no_sha).is_none());
}

#[test]
fn the_outcome_point_is_one_bounded_line() {
    let (mut log, root) = dispatched();
    let done = log.push(receipt(&root, BatchReceiptPhase::Completed));
    let dispatch = ActionDispatchPayload::of(&root).unwrap();
    let r = ActionReceipt::verified(&done, &root).unwrap();
    let line = outcome_point(&dispatch, &r);
    assert_eq!(
        line,
        "Action deploy-site by [senator::deployer] completed @ 0a6e8a10c0ff, target senate-website; evidence https://ci.example/run/7; approved by wendell"
    );
    let mut long = r.clone();
    long.evidence_ref = Some("e".repeat(200));
    let line = outcome_point(&dispatch, &long);
    assert_eq!(line.chars().count(), MAX_OUTCOME_POINT_CHARS);
    assert!(line.ends_with('…'));
    assert!(!line.contains('\n'));
    assert_eq!(outcome_memory_id(&root.id), outcome_memory_id(&root.id));
    assert_ne!(outcome_memory_id(&root.id), root.id);
}
