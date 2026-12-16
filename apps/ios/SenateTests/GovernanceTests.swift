import Foundation
import SenateCore
import Testing
@testable import Senate

extension ProposalDetailView {
    nonisolated var summary: ProposalSummaryView {
        ProposalSummaryView(
            committee: committee, rootSeq: rootSeq, title: title, effectKind: effectKind, author: author,
            authorDisplay: authorDisplay, state: state, legacy: legacy, revision: revision,
            revisionShort: revisionShort, revisionCount: revisionCount, originOrder: originOrder, vote: vote,
            openedAt: createdAt, updatedAt: updatedAt)
    }
}

nonisolated func orderSpec(_ name: String = "nightly-audit", state: OrderStateView = .active) -> OrderSpecView {
    OrderSpecView(
        name: name, title: "Nightly refund audit",
        prompt: "Audit yesterday's refunds.\n\n1. Flag any above 1,000 EUR.",
        advisory: false, scopeLabel: "Worktree: alice-mac · refund-service", machine: "alice-mac",
        repo: "refund-service", cron: "0 3 * * *", tz: "Europe/Berlin", silentWhenGreen: true, hasIntake: true,
        intakeDispatch: .onSchedule, batchLimit: 5, maxPending: 50, state: state)
}

/// The action an action proposal hands `deployer`, as the core renders it:
/// hidden characters (a bidi override, a zero-width space) escaped.
nonisolated func actionSpec(expiresAt: Date? = Date(timeIntervalSince1970: 1_893_553_445)) -> ActionSpecView {
    ActionSpecView(
        seat: "senator::deployer", action: "deploy",
        params: [ActionParamView(key: "region", value: "eu\\u{200b}-west"),
                 ActionParamView(key: "target", value: "prod\\u{202e}gnp.exe")],
        commitSha: "0123456789abcdef0123456789abcdef01234567", expiresAt: expiresAt,
        canonical: """
        action: deploy
        seat: senator::deployer
        commit_sha: 0123456789abcdef0123456789abcdef01234567
        expires_at: 2030-01-02T03:04:05Z
        params:
          region: eu\\u{200b}-west
          target: prod\\u{202e}gnp.exe
        """)
}

nonisolated func proposalDetail(
    _ root: UInt64, _ title: String, committee: String = "refund-v2",
    effect: ProposalEffectKind = .standingOrder, legacy: Bool = false
) -> ProposalDetailView {
    ProposalDetailView(
        committee: committee, rootSeq: root, revision: "01JF3ZKQ7Y8N2B5C9XK3QA", revisionShort: "9xk3qa",
        revisionCount: 1, title: title, author: "[senator::claude]", authorDisplay: "claude",
        createdAt: Date(timeIntervalSince1970: 1000), updatedAt: Date(timeIntervalSince1970: 1000), state: .open,
        legacy: legacy, resolution: "Resolve: \(title)", effectKind: effect, agendaSpec: nil,
        orderSpec: effect == .standingOrder ? orderSpec() : nil, actionSpec: effect == .action ? actionSpec() : nil,
        bodyMarkdown: "## Why\n\nIt needs **you**.",
        bodyTruncated: false, bodyHtml: "<h2>Why</h2>", originOrder: "triage", originOrderRev: 3,
        matters: ["REF-1"], supersedes: nil, vote: nil, resolvedSeq: nil, dispatchSeq: nil)
}

nonisolated func governanceView(committee: String = "refund-v2") -> CommitteeGovernanceView {
    let agenda = { (c: String, name: String, title: String, active: Bool, readOnly: Bool) in
        AgendaView(committee: c, name: name, title: title, active: active, body: "\(title), in detail.",
                   updatedBy: "alice", proposal: nil, seq: 40, updatedAt: .now, readOnly: readOnly)
    }
    let order = StandingOrderView(
        committee: committee, spec: orderSpec(), revision: 2, approvedBy: "alice", proposal: 250,
        stateChangedBy: nil, updatedAt: .now, activeRun: nil, lastRunAt: .now, lastOutcome: .finding,
        nextTick: .now.addingTimeInterval(3600), pending: 2, pendingMatters: ["REF-1", "REF-2"],
        rejections: [OrderRejectionView(proposalSeq: 260, title: "Refund everything", rejectedBy: "alice",
                                        reason: "too broad", at: .now)])
    return CommitteeGovernanceView(
        committee: committee,
        officeAgendas: [agenda("office", "security", "Security first", true, true)],
        agendas: [agenda(committee, "q4-refunds", "Q4 refunds", true, false)],
        orders: [order], proposals: [])
}

nonisolated func pendingMatter(_ key: String) -> PendingMatterItemView {
    PendingMatterItemView(matter: key, id: "\(key)-d1", body: "Refund \(key) looks off.", generation: 1,
                          receivedAt: .now, updatedAt: .now, inRun: false)
}

@MainActor
struct GovernanceTests {
    struct Refused: Error {}

    func store(speaker: Bool = true, control: Bool = true,
               verify: @escaping CoreStore.VerifyUser = { _ in }) async -> (CoreStore, FakeCore) {
        let core = FakeCore()
        let store = CoreStore(makeCore: { _ in core }, verifyUser: verify, notifier: nil,
                              defaults: UserDefaults(suiteName: "governance-tests-\(UUID())")!)
        store.connect(machine(speaker: speaker, control: control))
        core.emitState(makeAppState())
        // The state reaches the store through its event stream.
        for _ in 0..<1000 where !store.online { await Task.yield() }
        #expect(store.online)
        return (store, core)
    }

    @Test func openProposalsAreTheirOwnInboxSectionAndNeedThePerson() {
        var state = makeAppState()
        state.openProposals = [proposalDetail(300, "Nightly audit").summary]
        state.inboxFeed = projectInboxFeed(state: state, agentFilter: nil, query: nil)
        let all = InboxSections.build(feed: state.inboxFeed, filter: .all)
        #expect(all.proposals.map(\.rootSeq) == [300])
        #expect(!all.isEmpty)
        #expect(InboxSections.build(feed: state.inboxFeed, filter: .needsMe).proposals.count == 1)
        #expect(InboxSections.build(feed: state.inboxFeed, filter: .sent).proposals.isEmpty)
        #expect(state.inboxFeed.counts.proposals == 1)
    }

    @Test func approveVerifiesThePersonAndNamesTheRevisionRead() async {
        var asked: [String] = []
        let (store, core) = await self.store { asked.append($0) }
        core.proposalDetails = ["refund-v2:300": proposalDetail(300, "Nightly audit")]
        let reader = ProposalReader(store: store, committee: "refund-v2", root: 300)
        await reader.load()
        #expect(reader.detail?.revisionBadge.contains("9xk3qa") == true)
        #expect(reader.canVote)
        await reader.approve()
        #expect(asked.count == 1)
        #expect(core.calls.contains("resolve refund-v2 300 01JF3ZKQ7Y8N2B5C9XK3QA approve verified=true"))
        #expect(reader.detail?.state == .approved)
        #expect(!reader.canVote)
    }

    @Test func aNewerRevisionIsReadAgainNotVotedOn() async {
        let (store, core) = await self.store()
        core.proposalDetails = ["refund-v2:300": proposalDetail(300, "Nightly audit")]
        let reader = ProposalReader(store: store, committee: "refund-v2", root: 300)
        await reader.load()
        core.revise("refund-v2", 300)
        await reader.approve()
        #expect(reader.staleNotice?.contains("newer revision") == true)
        #expect(reader.detail?.revisionCount == 2)
        #expect(reader.detail?.state == .open)
        #expect(reader.actionError == nil)
        // The second tap names the revision now shown.
        await reader.approve()
        #expect(core.calls.last == "resolve refund-v2 300 01JF3ZKQ7Y8N2B5C9XK3R2 approve verified=true")
        #expect(reader.staleNotice == nil)
    }

    @Test func rejectCarriesItsReasonTrimmedOrNone() async {
        let (store, core) = await self.store()
        core.proposalDetails = ["refund-v2:300": proposalDetail(300, "Nightly audit"),
                                "refund-v2:310": proposalDetail(310, "Ship it", effect: .decision)]
        let first = ProposalReader(store: store, committee: "refund-v2", root: 300)
        await first.load()
        await first.reject(reason: "  too broad \n")
        #expect(core.calls.contains("resolve refund-v2 300 01JF3ZKQ7Y8N2B5C9XK3QA reject too broad verified=true"))
        let second = ProposalReader(store: store, committee: "refund-v2", root: 310)
        await second.load()
        await second.reject(reason: "   ")
        #expect(core.calls.contains("resolve refund-v2 310 01JF3ZKQ7Y8N2B5C9XK3QA reject verified=true"))
    }

    @Test func noVoteWithoutTheSpeakerGrantOrFaceIDOrOnALegacyProposal() async {
        let (ungranted, ungrantedCore) = await store(speaker: false)
        ungrantedCore.proposalDetails = ["refund-v2:300": proposalDetail(300, "Nightly audit")]
        let reader = ProposalReader(store: ungranted, committee: "refund-v2", root: 300)
        await reader.load()
        #expect(!reader.canVote)

        let (declined, declinedCore) = await store { _ in throw Refused() }
        declinedCore.proposalDetails = ["refund-v2:300": proposalDetail(300, "Nightly audit")]
        let refused = ProposalReader(store: declined, committee: "refund-v2", root: 300)
        await refused.load()
        await refused.approve()
        #expect(!declinedCore.calls.contains { $0.hasPrefix("resolve") })
        #expect(refused.actionError != nil)
        #expect(refused.detail?.state == .open)

        let (store, core) = await self.store()
        core.proposalDetails = ["refund-v2:280": proposalDetail(280, "Old form", effect: .decision, legacy: true)]
        let legacy = ProposalReader(store: store, committee: "refund-v2", root: 280)
        await legacy.load()
        #expect(!legacy.canVote)

        // Re-pairing the same Mac (same hostPin) with --app-speaker unlocks
        // voting immediately without cold-restarting the app.
        var repaired = machine(speaker: true, control: true)
        repaired.deviceId = "dev-repaired-speaker"
        repaired.cert = "NEW-SPEAKER-CERT"
        ungranted.connect(repaired)
        ungrantedCore.emitState(makeAppState())
        for _ in 0..<1000 where !ungranted.online { await Task.yield() }
        #expect(ungranted.canSpeak)
        #expect(reader.canVote)
    }

    @Test func displayResolutionTrimsLeadingDuplicateHeadingOnlyWhenFollowedByBody() {
        var multi = proposalDetail(1305, "Dolmen High-Bandwidth Relay Policy:", effect: .decision)
        multi.resolution = "Dolmen High-Bandwidth Relay Policy:\n\n1. Adopt Modified Mode A v1."
        #expect(multi.displayResolution == "1. Adopt Modified Mode A v1.")

        var single = proposalDetail(1306, "Ship v0.38.0.", effect: .decision)
        single.resolution = "Ship v0.38.0."
        #expect(single.displayResolution == "Ship v0.38.0.")
    }

    // MARK: Action proposals

    @Test func anActionProposalIsInTheInboxWithItsOwnBadge() {
        var state = makeAppState()
        state.openProposals = [proposalDetail(320, "Deploy the refund fix", effect: .action).summary]
        state.inboxFeed = projectInboxFeed(state: state, agentFilter: nil, query: nil)
        let needsMe = InboxSections.build(feed: state.inboxFeed, filter: .needsMe)
        #expect(needsMe.proposals.map(\.rootSeq) == [320])
        #expect(needsMe.proposals.first?.effectKind == .action)
        #expect(ProposalEffectKind.action.symbol == "bolt.shield")
        let zh = Locale.preferredLanguages.first?.hasPrefix("zh") == true
        #expect(ProposalEffectKind.action.title == (zh ? "动作" : "Action"))
        let others: [ProposalEffectKind] = [.decision, .agenda, .standingOrder]
        #expect(!others.map(\.title).contains(ProposalEffectKind.action.title))
        #expect(!others.map(\.symbol).contains(ProposalEffectKind.action.symbol))
    }

    @Test func approvingAnActionShowsItsExactTextNamesItForFaceIDAndReportsTheDispatch() async throws {
        var asked: [String] = []
        let (store, core) = await self.store { asked.append($0) }
        core.proposalDetails = ["refund-v2:320": proposalDetail(320, "Deploy the refund fix", effect: .action)]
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
        #expect(reader.canVote)

        await reader.approve()
        // Face ID names the action and the seat it is handed to.
        #expect(asked.count == 1)
        #expect(asked.first?.contains("deploy") == true)
        #expect(asked.first?.contains("senator::deployer") == true)
        #expect(core.calls.contains("resolve refund-v2 320 01JF3ZKQ7Y8N2B5C9XK3QA approve verified=true"))
        #expect(reader.detail?.state == .approved)
        #expect(reader.detail?.dispatchSeq == 371)
        #expect(reader.detail?.actionSpec == spec)
    }

    @Test func noActionIsApprovedWhenFaceIDIsDeclined() async {
        let (store, core) = await self.store { _ in throw Refused() }
        core.proposalDetails = ["refund-v2:320": proposalDetail(320, "Deploy the refund fix", effect: .action)]
        let reader = ProposalReader(store: store, committee: "refund-v2", root: 320)
        await reader.load()
        await reader.approve()
        #expect(!core.calls.contains { $0.hasPrefix("resolve") })
        #expect(reader.actionError != nil)
        #expect(reader.detail?.state == .open)
        #expect(reader.detail?.dispatchSeq == nil)
    }

    @Test func faceIDReasonsNameWhatIsDecided() {
        let action = proposalDetail(320, "Deploy", effect: .action)
        let order = proposalDetail(300, "Nightly audit")
        #expect(ProposalReader.verifyReason(action, approve: true).contains("deploy"))
        #expect(!ProposalReader.verifyReason(order, approve: true).contains("deploy"))
        #expect(ProposalReader.verifyReason(action, approve: false) == ProposalReader.verifyReason(
            proposalDetail(320, "Other", effect: .decision), approve: false))
    }

    @Test func anActionsFieldsSayWhoRunsWhatUntilWhen() {
        let spec = actionSpec()
        let before = Date(timeIntervalSince1970: 1_800_000_000)
        #expect(!spec.expired(at: before))
        let rows = spec.contractRows(now: before)
        #expect(rows.count == 3)
        #expect(rows[0].value == "senator::deployer")
        #expect(rows[1].value == "0123456789abcdef0123456789abcdef01234567")
        let expiredWord = String(localized: "expired")
        #expect(!rows[2].value.contains(expiredWord))
        let at = Date(timeIntervalSince1970: 1_893_553_445)
        #expect(spec.expired(at: at))
        #expect(spec.contractRows(now: at)[2].value.hasSuffix(expiredWord))
        var bare = actionSpec(expiresAt: nil)
        bare.commitSha = nil
        #expect(!bare.expired())
        #expect(bare.contractRows().map { $0.value } == ["senator::deployer"])
    }

    @Test func contractLinesSayHowAnOrderRuns() {
        let spec = orderSpec()
        #expect(spec.scheduleLine.contains("0 3 * * *"))
        #expect(spec.scheduleLine.contains("Europe/Berlin"))
        #expect(spec.intakeLine.contains("5"))
        var manual = spec
        manual.cron = nil
        manual.hasIntake = false
        #expect(manual.scheduleLine != spec.scheduleLine)
        #expect(manual.intakeLine != spec.intakeLine)
    }

    @Test func governanceLoadsAndActs() async {
        var asked: [String] = []
        let (store, core) = await self.store { asked.append($0) }
        core.governance = governanceView()
        core.pendingMatters = ["nightly-audit": [pendingMatter("REF-1"), pendingMatter("REF-2")]]
        let model = GovernanceModel(store: store, committee: "refund-v2")
        await model.load()
        #expect(model.view?.officeAgendas.first?.readOnly == true)
        #expect(model.view?.orders.first?.spec.name == "nightly-audit")

        #expect(await model.saveAgenda(name: "q4-refunds", title: "Q4 refunds", active: false, body: "x"))
        #expect(core.calls.contains("save-agenda refund-v2 q4-refunds Q4 refunds false verified=true"))
        #expect(model.view?.agendas.first { $0.name == "q4-refunds" }?.active == false)

        #expect(await model.runNow("nightly-audit"))
        #expect(model.started["nightly-audit"] == 900)

        #expect(await model.setState("nightly-audit", .pause))
        #expect(model.view?.orders.first?.spec.state == .paused)

        await model.loadMatters("nightly-audit")
        #expect(model.matters["nightly-audit"]?.count == 2)
        #expect(await model.dismiss("nightly-audit", matter: "REF-1"))
        #expect(model.matters["nightly-audit"]?.map(\.matter) == ["REF-2"])

        #expect(await model.issueToken("nightly-audit"))
        #expect(model.issuedToken["nightly-audit"]?.hasPrefix("so1.") == true)
        model.forgetToken("nightly-audit")
        #expect(model.issuedToken["nightly-audit"] == nil)

        // Agenda, order state and token are Speaker acts: one Face ID each.
        #expect(asked.count == 3)
        #expect(core.calls.contains("order-state refund-v2 nightly-audit pause verified=true"))
        #expect(core.calls.contains("issue-token refund-v2 nightly-audit verified=true"))
    }

    @Test func aReadOnlyDeviceReadsGovernanceButActsOnNothing() async {
        let (store, core) = await self.store(speaker: false, control: false)
        core.governance = governanceView()
        let model = GovernanceModel(store: store, committee: "refund-v2")
        await model.load()
        #expect(model.view != nil)
        #expect(!(await model.runNow("nightly-audit")))
        #expect(!(await model.setState("nightly-audit", .revoke)))
        #expect(!(await model.issueToken("nightly-audit")))
        #expect(model.error != nil)
        #expect(!core.calls.contains { $0.hasPrefix("run-order") || $0.hasPrefix("order-state") || $0.hasPrefix("issue-token") })
    }

    @Test func aRefusedGovernanceActIsShown() async {
        let (store, core) = await self.store()
        core.governance = governanceView()
        let model = GovernanceModel(store: store, committee: "refund-v2")
        await model.load()
        core.failGovernance = .Failed(message: "the Senate server answered 409 conflict: order is revoked")
        #expect(!(await model.runNow("nightly-audit")))
        #expect(model.error?.contains("revoked") == true)
    }
}
