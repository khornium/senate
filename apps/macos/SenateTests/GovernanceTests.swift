import Foundation
import Testing
@testable import Senate
import SenateCore

/// Governance in the app: open proposals in Needs You, the reader's vote
/// on the revision it shows, and the committee's Governance sheet.
@MainActor
@Suite struct GovernanceTests {
    let core = FakeCore()
    let defaults: UserDefaults

    init() {
        let suite = "senate-governance-\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suite)!
        defaults.removePersistentDomain(forName: suite)
    }

    func store(_ state: AppState? = nil) -> CoreStore {
        let core = self.core
        let store = CoreStore(makeCore: { core }, defaults: defaults, notifications: false)
        if let state { store.handle(.state(synced(state))) }
        return store
    }

    /// As the core sends it: the Inbox projected from the snapshot.
    func synced(_ state: AppState) -> AppState {
        var s = state
        s.inboxFeed = projectInboxFeed(state: s, agentFilter: nil, query: nil)
        return s
    }

    func withProposals(_ proposals: [ProposalSummaryView], inbox: [InboxThread] = []) -> AppState {
        var s = online(inbox)
        s.openProposals = proposals
        s.counts.proposals = UInt32(proposals.count)
        return s
    }

    // MARK: Needs You

    @Test func openProposalsAreInNeedsYouAsDecisions() {
        let order = proposalDetail(300, "Enact nightly audit").summary
        let decision = proposalDetail(310, "Raise the cap", committee: "payments", effect: .decision).summary
        let store = store(withProposals([order, decision], inbox: [thread(300, "Enact nightly audit"),
                                                                   thread(5, "Which env?")]))
        let feed = store.state.inboxFeed
        #expect(feed.counts.proposals == 2)
        let needsMe = feed.items(matching: .needsMe, committee: nil, codex: [])
        let ids = needsMe.map(\.id)
        #expect(ids.contains("proposal:refund-v2:300"))
        #expect(ids.contains("proposal:payments:310"))
        // The proposal's own thread is the proposal item, not a second row.
        #expect(!feed.items.map(\.id).contains("thread:refund-v2:300"))
        #expect(feed.items.map(\.id).contains("thread:refund-v2:5"))
        // Not something the person sent, nor a permission.
        #expect(!feed.items(matching: .sent, committee: nil, codex: []).contains { $0.id.hasPrefix("proposal:") })
        #expect(!feed.items(matching: .gates, committee: nil, codex: []).contains { $0.id.hasPrefix("proposal:") })
        // The filter menu: put to the person to decide, on its committee.
        let item = needsMe.first { $0.id == "proposal:payments:310" }!
        #expect(item.itemType(escalated: []) == .escalations)
        #expect(feed.items(matching: .needsMe, committee: "payments", codex: []).map(\.id) == ["proposal:payments:310"])
        #expect(feed.committees(codex: []).contains("payments"))
    }

    @Test func choosingAProposalOpensTheReader() {
        let store = store(withProposals([proposalDetail(300, "Enact nightly audit").summary]))
        store.openProposal(committee: "refund-v2", root: 300)
        #expect(store.place == .proposal(committee: "refund-v2", root: 300))
        // A page of the window, not one restored in a window of its own.
        #expect(WindowTarget(store.place) == nil)
        #expect(InspectorSubject.of(store).committee == "refund-v2")
    }

    // MARK: The reader

    @Test func approveNamesTheRevisionRead() async {
        core.proposalDetails["refund-v2:300"] = proposalDetail(300, "Enact nightly audit")
        let store = store(withProposals([]))
        let reader = ProposalReader(store: store, committee: "refund-v2", root: 300)
        await reader.load()
        #expect(reader.detail?.orderSpec?.prompt.contains("Flag any above 1,000 EUR") == true)
        #expect(reader.canVote)
        await reader.approve()
        #expect(core.calls.contains("resolve refund-v2 300 01JF3ZKQ7Y8N2B5C9XK3QA approve"))
        #expect(reader.detail?.state == .approved)
        #expect(reader.detail?.vote?.approved == true)
        #expect(!reader.canVote)
        #expect(reader.actionError == nil && reader.staleNotice == nil)
    }

    @Test func aNewerRevisionIsReadAgainNotVotedOn() async {
        core.proposalDetails["refund-v2:300"] = proposalDetail(300, "Enact nightly audit")
        let store = store(withProposals([]))
        let reader = ProposalReader(store: store, committee: "refund-v2", root: 300)
        await reader.load()
        let read = reader.detail!.revision
        core.revise("refund-v2", 300)
        await reader.approve()
        #expect(core.calls.contains("resolve refund-v2 300 \(read) approve"))
        // Told why, and shown the new revision, still open.
        #expect(reader.staleNotice?.contains("newer revision") == true)
        #expect(reader.detail?.revisionCount == 2)
        #expect(reader.detail?.revision != read)
        #expect(reader.detail?.state == .open)
        #expect(reader.actionError == nil)
        #expect(reader.canVote)
        // The next vote names the new one.
        await reader.approve()
        #expect(reader.detail?.state == .approved)
        #expect(reader.staleNotice == nil)
    }

    @Test func rejectCarriesItsReasonTrimmed() async {
        core.proposalDetails["refund-v2:310"] = proposalDetail(310, "Raise the cap", effect: .decision)
        let store = store(withProposals([]))
        let reader = ProposalReader(store: store, committee: "refund-v2", root: 310)
        await reader.load()
        #expect(reader.detail?.orderSpec == nil)
        await reader.reject(reason: "  not now \n")
        #expect(core.calls.contains("resolve refund-v2 310 01JF3ZKQ7Y8N2B5C9XK3QA reject not now"))
        #expect(reader.detail?.state == .rejected)
        #expect(reader.detail?.vote?.reason == "not now")
    }

    @Test func aRejectionWithNoReasonSendsNone() async {
        core.proposalDetails["refund-v2:310"] = proposalDetail(310, "Raise the cap", effect: .decision)
        let store = store(withProposals([]))
        let reader = ProposalReader(store: store, committee: "refund-v2", root: 310)
        await reader.load()
        await reader.reject(reason: "   ")
        #expect(core.calls.contains("resolve refund-v2 310 01JF3ZKQ7Y8N2B5C9XK3QA reject"))
    }

    @Test func aRefusedVoteSaysWhyAndALegacyProposalCannotBeVoted() async {
        core.proposalDetails["refund-v2:300"] = proposalDetail(300, "Enact nightly audit")
        core.proposalDetails["refund-v2:200"] = proposalDetail(200, "Old form", effect: .decision, legacy: true)
        let store = store(withProposals([]))
        let reader = ProposalReader(store: store, committee: "refund-v2", root: 300)
        await reader.load()
        core.failNext = .Failed(message: "Touch ID was cancelled")
        await reader.approve()
        #expect(reader.actionError == "Touch ID was cancelled")
        #expect(reader.detail?.state == .open)

        let legacy = ProposalReader(store: store, committee: "refund-v2", root: 200)
        await legacy.load()
        #expect(!legacy.canVote)
        await legacy.approve()
        #expect(!core.calls.contains { $0.hasPrefix("resolve refund-v2 200") })

        let missing = ProposalReader(store: store, committee: "refund-v2", root: 999)
        await missing.load()
        #expect(missing.error == "no proposal #999")
    }

    @Test func contractLinesSayHowAnOrderRuns() {
        let spec = orderSpec()
        #expect(spec.scheduleLine.hasPrefix("0 3 * * * · Europe/Berlin"))
        #expect(spec.intakeLine.contains("5") && spec.intakeLine.contains("50"))
        var manual = spec
        manual.cron = nil
        manual.hasIntake = false
        #expect(manual.scheduleLine == L("order.schedule.none"))
        #expect(manual.intakeLine == L("order.intake.none"))
    }

    // MARK: Action proposals

    @Test func anActionProposalIsInNeedsYouWithItsOwnBadge() {
        let action = proposalDetail(320, "Deploy the refund fix", effect: .action).summary
        #expect(action.effectKind == .action)
        let store = store(withProposals([action]))
        let needsMe = store.state.inboxFeed.items(matching: .needsMe, committee: nil, codex: [])
        #expect(needsMe.map(\.id).contains("proposal:refund-v2:320"))
        #expect(ProposalEffectKind.action.symbol == "bolt.shield")
        #expect(ProposalEffectKind.action.title == (appLanguage().hasPrefix("zh") ? "动作" : "Action"))
        // Its own words, not another kind's.
        let others: [ProposalEffectKind] = [.decision, .agenda, .standingOrder]
        #expect(!others.map(\.title).contains(ProposalEffectKind.action.title))
        #expect(!others.map(\.symbol).contains(ProposalEffectKind.action.symbol))
    }

    @Test func theReaderShowsAnActionsExactCanonicalTextThenItsDispatch() async throws {
        core.proposalDetails["refund-v2:320"] = proposalDetail(320, "Deploy the refund fix", effect: .action)
        let store = store(withProposals([]))
        let reader = ProposalReader(store: store, committee: "refund-v2", root: 320)
        await reader.load()
        let spec = try #require(reader.detail?.actionSpec)
        #expect(reader.detail?.orderSpec == nil && reader.detail?.agendaSpec == nil)
        // The core's bytes, shown as they are: hidden characters escaped,
        // none of them raw.
        #expect(spec.canonical == actionSpec().canonical)
        #expect(spec.canonical.hasPrefix("action: deploy\nseat: senator::deployer\n"))
        #expect(spec.canonical.hasSuffix("  region: eu\\u{200b}-west\n  target: prod\\u{202e}gnp.exe"))
        #expect(!spec.canonical.unicodeScalars.contains { [0x202E, 0x200B].contains($0.value) })
        #expect(spec.params.map(\.key) == ["region", "target"])
        #expect(reader.detail?.dispatchSeq == nil)
        #expect(reader.canVote)

        await reader.approve()
        #expect(core.calls.contains("resolve refund-v2 320 01JF3ZKQ7Y8N2B5C9XK3QA approve"))
        #expect(reader.detail?.state == .approved)
        #expect(reader.detail?.dispatchSeq == 371)
        #expect(reader.detail?.actionSpec == spec)
        #expect(L("action.dispatched", spec.seat, Int64(371)).contains("senator::deployer"))
    }

    @Test func rejectingAnActionDispatchesNothing() async {
        core.proposalDetails["refund-v2:320"] = proposalDetail(320, "Deploy the refund fix", effect: .action)
        let store = store(withProposals([]))
        let reader = ProposalReader(store: store, committee: "refund-v2", root: 320)
        await reader.load()
        await reader.reject(reason: "wrong commit")
        #expect(reader.detail?.state == .rejected)
        #expect(reader.detail?.dispatchSeq == nil)
    }

    @Test func anActionsFieldsSayWhoRunsWhatUntilWhen() {
        let spec = actionSpec()
        let before = Date(timeIntervalSince1970: 1_800_000_000)
        #expect(!spec.expired(at: before))
        let rows = spec.contractRows(now: before)
        #expect(rows.map { $0.label } == [L("action.seat"), L("action.commit"), L("action.expires")])
        #expect(rows[0].value == "senator::deployer")
        #expect(rows[1].value == "0123456789abcdef0123456789abcdef01234567")
        #expect(!rows[2].value.contains(L("action.expired")))
        // At its expiry it is expired, and says so.
        let at = Date(timeIntervalSince1970: 1_893_553_445)
        #expect(spec.expired(at: at))
        #expect(spec.contractRows(now: at)[2].value.hasSuffix(L("action.expired")))
        // No commit, no expiry: the seat alone, never expired.
        var bare = actionSpec(expiresAt: nil)
        bare.commitSha = nil
        #expect(!bare.expired())
        #expect(bare.contractRows().map { $0.value } == ["senator::deployer"])
    }

    @Test func touchIDNamesTheActionApproved() {
        let action = proposalDetail(320, "Deploy", effect: .action)
        let approving = CoreStore.verifyReason(action, approve: true)
        #expect(approving.contains("deploy") && approving.contains("senator::deployer"))
        #expect(CoreStore.verifyReason(action, approve: false) == L("remote.verify.proposal"))
        #expect(CoreStore.verifyReason(proposalDetail(300, "Audit"), approve: true) == L("remote.verify.proposal"))
    }

    @Test func everyActionLabelIsTranslated() {
        for key in ["proposal.effect.action", "action.contract", "action.seat", "action.commit", "action.expires",
                    "action.expired", "action.expired_notice", "action.params", "action.params_none",
                    "action.canonical", "action.copy_canonical", "remote.verify.action"] {
            #expect(L(key) != key, "\(key) is missing")
        }
    }

    // MARK: The Governance sheet

    @Test func governanceLoadsAndActs() async {
        core.governance = governanceView()
        core.pendingMatters["nightly-audit"] = ["REF-1", "REF-2", "REF-3"].map(pendingMatter)
        let store = store(withProposals([]))
        let model = GovernanceModel(store: store, committee: "refund-v2")
        await model.load()
        #expect(model.view?.officeAgendas.first?.readOnly == true)
        #expect(model.view?.agendas.count == 2)
        #expect(!model.isOffice)

        // New and closed agendas.
        #expect(await model.saveAgenda(name: "launch", title: "Launch", active: true, body: "Ship it."))
        #expect(core.calls.contains("save-agenda refund-v2 launch Launch true"))
        #expect(model.view?.agendas.first?.name == "launch")
        #expect(await model.saveAgenda(name: "q4-refunds", title: "Q4 refunds", active: false, body: ""))
        #expect(model.view?.agendas.first { $0.name == "q4-refunds" }?.active == false)

        // Run now, pause, resume.
        #expect(await model.runNow("nightly-audit", matters: ["REF-2"]))
        #expect(core.calls.contains("run-order refund-v2 nightly-audit REF-2"))
        #expect(model.started["nightly-audit"] == 900)
        #expect(await model.setState("nightly-audit", .pause))
        #expect(model.view?.orders.first?.spec.state == .paused)
        #expect(await model.setState("nightly-audit", .resume))
        #expect(model.view?.orders.first?.spec.state == .active)

        // The backlog, a dismissal.
        await model.loadMatters("nightly-audit")
        #expect(model.matters["nightly-audit"]?.count == 3)
        #expect(await model.dismiss("nightly-audit", matter: "REF-2"))
        #expect(core.calls.contains("dismiss-matter refund-v2 nightly-audit REF-2"))
        #expect(model.matters["nightly-audit"]?.map(\.matter) == ["REF-1", "REF-3"])

        // A token, shown once.
        #expect(await model.issueToken("nightly-audit", label: nil))
        #expect(model.issuedToken["nightly-audit"]?.hasPrefix("so1.") == true)
        model.forgetToken("nightly-audit")
        #expect(model.issuedToken["nightly-audit"] == nil)
    }

    @Test func aRefusedGovernanceActIsShown() async {
        core.governance = governanceView()
        let store = store(withProposals([]))
        let model = GovernanceModel(store: store, committee: "refund-v2")
        await model.load()
        core.failNext = .Failed(message: "the Senate server answered 403 forbidden: not yours")
        #expect(!(await model.setState("nightly-audit", .revoke)))
        #expect(model.error?.contains("403") == true)
        #expect(model.view?.orders.first?.spec.state == .active)
        core.failNext = .Stale(message: "changed meanwhile")
        #expect(!(await model.runNow("nightly-audit")))
        #expect(model.error == "changed meanwhile")
        #expect(describe(CoreError.Stale(message: "changed meanwhile")) == "changed meanwhile")
    }

    @Test func agendaDraftsNeedANameAndATitle() {
        var draft = AgendaDraft(isNew: true)
        #expect(!draft.isValid)
        draft.name = "launch"
        #expect(!draft.isValid)
        draft.title = "Launch"
        #expect(draft.isValid)
        draft.name = "bad name!"
        #expect(!draft.isValid)
        let edit = AgendaDraft(governanceView().agendas[0])
        #expect(!edit.isNew && edit.id == "q4-refunds" && edit.isValid)
    }
}
