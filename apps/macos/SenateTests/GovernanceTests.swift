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
