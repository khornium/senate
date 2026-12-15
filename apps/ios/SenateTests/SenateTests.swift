import Foundation
import ImageIO
import Network
import SenateCore
import Testing
import UIKit
@testable import Senate

/// The keychain, in memory.
nonisolated final class MemoryKeychain: MachineKeychain, @unchecked Sendable {
    private let lock = NSLock()
    private var items: [String: Machine] = [:]

    func all() -> [Machine] { lock.withLock { Array(items.values) } }
    func save(_ machine: Machine) throws { lock.withLock { items[machine.id] = machine } }
    func delete(_ id: String) { _ = lock.withLock { items.removeValue(forKey: id) } }
}

func machine(pin: String = String(repeating: "ab", count: 32), name: String = "studio",
             speaker: Bool = false, control: Bool = true) -> Machine {
    Machine(enrolled: EnrolledDevice(
        config: RemoteConfig(at: "192.168.1.5:9443", host: "h", cert: "c", key: "k"),
        deviceId: String(repeating: "cd", count: 32), name: "phone", hostPin: pin,
        expires: Int64(Date.now.timeIntervalSince1970) + 3600,
        scopes: RemoteScopes(watch: true, attach: false, appRead: true, appControl: control, appSpeaker: speaker)
    ), name: name)
}

func makeSessionLine(
    id: String = "s-1",
    displayName: String = "commons::main",
    committee: String? = "commons",
    active: Bool = true,
    mention: String = "[senator::main]"
) -> SessionLine {
    SessionLine(
        sessionId: id,
        displayName: displayName,
        mention: mention,
        committee: committee,
        chair: false,
        runtime: "claude",
        model: nil,
        dir: "/tmp/repo",
        branch: "main",
        title: nil,
        status: active ? .idle : .stopped,
        statusLabel: active ? "idle" : "stopped",
        working: false,
        unread: 0,
        lastActivity: .now,
        active: active,
        hosted: nil,
        readable: true
    )
}

func makeInboxThread(
    committee: String = "commons",
    root: UInt64 = 1,
    title: String = "Thread",
    forPerson: Bool = true,
    toDecide: Bool = false
) -> InboxThread {
    InboxThread(
        committee: committee, root: root, updated: root, title: title,
        kind: "question", kindLabel: "Question", state: "suspended", stateLabel: "waiting",
        from: "[senator::main]", onBehalfOf: nil, to: [], since: .now, owner: nil,
        triage: nil, triageLabel: nil, reason: nil, escalatedTo: nil, takeover: nil,
        answered: false, forPerson: forPerson, asker: "[senator::main]", forAgents: [],
        escalated: toDecide, toDecide: toDecide, unread: true,
        newsFrom: nil, newsKind: nil, newsKindLabel: nil, newsLine: nil,
        phase: nil, artifacts: [], nextOwner: nil, awaitingAcceptance: false, linkedDownstream: nil
    )
}

func makeCommission(
    committee: String = "commons",
    root: UInt64 = 1,
    title: String = "Commission"
) -> CommissionThread {
    CommissionThread(
        committee: committee, root: root, updated: root, title: title,
        bucket: "in_progress", bucketLabel: "In progress", state: "processing", stateLabel: "in progress",
        owner: nil, summaryLine: nil, unread: false, since: .now,
        originLabel: nil, phase: nil, artifacts: [], nextOwner: nil,
        awaitingAcceptance: false, linkedDownstream: nil
    )
}

func makeConference(id: String, state: String) -> ConferenceSummaryView {
    ConferenceSummaryView(
        id: id, topic: "Topic \(id)", convener: "[senator::chair]",
        state: state, stateLabel: state, seats: [], linkedThreadsCount: 0,
        round: 1, agentHopsRemaining: 2, createdAt: .now, adjournedAt: nil, report: nil
    )
}

func makeAppState(
    inbox: [InboxThread] = [],
    commissions: [CommissionThread] = [],
    approvals: [ApprovalRequest] = [],
    docket: [DocketSenate] = [],
    groups: [SessionGroup] = [],
    conferences: [ConferenceSummaryView] = []
) -> AppState {
    let emptyFeed = InboxFeed(items: [], counts: InboxCounts(all: 0, needsMe: 0, sent: 0, gates: 0))
    var state = AppState(
        online: true, offlineReason: nil, person: "wendell", senates: [], agents: [],
        menu: MenuState(title: "", tooltip: "", pending: "", lines: [], docket: nil, prompts: nil, badge: nil),
        inbox: inbox, commissions: commissions, inboxFeed: emptyFeed, approvals: approvals, codex: [],
        docket: docket, sessions: [], groups: groups,
        counts: Counts(threads: UInt32(inbox.count), approvals: UInt32(approvals.count), codex: 0,
                       docket: 0, prompts: 0, forPerson: UInt32(inbox.filter(\.forPerson).count),
                       pending: UInt32(inbox.filter(\.forPerson).count + approvals.count)),
        unsafeIgnoreExecutionAuth: false, conferences: conferences, lastError: nil
    )
    state.inboxFeed = projectInboxFeed(state: state, agentFilter: nil, query: nil)
    return state
}

@MainActor
struct MachineStoreTests {
    @Test func pairingAddsSelectsAndRemembersTheMac() throws {
        let defaults = UserDefaults(suiteName: "machine-tests-\(UUID())")!
        let keychain = MemoryKeychain()
        let store = MachineStore(keychain: keychain, defaults: defaults)
        #expect(store.machines.isEmpty && store.selected == nil)
        let first = machine()
        try store.add(first)
        let second = machine(pin: String(repeating: "ef", count: 32), name: "laptop")
        try store.add(second)
        #expect(store.selected?.id == second.id)
        store.select(first.id)
        // A new store reads the keychain and the last selection back.
        let again = MachineStore(keychain: keychain, defaults: defaults)
        #expect(again.machines.map(\.name) == ["laptop", "studio"])
        #expect(again.selected?.id == first.id)
        #expect(again.matching(pinPrefix: String(repeating: "ef", count: 8))?.name == "laptop")
        let paired = first.at
        again.foundOnLAN(first.id, at: "10.0.0.7:9443")
        // The LAN address is preferred, the paired one (a mesh address) kept
        // for when the device roams off the LAN.
        let read = MachineStore(keychain: keychain, defaults: defaults).selected
        #expect(read?.lanAt == "10.0.0.7:9443")
        #expect(read?.at == paired)
        #expect(read?.candidates == ["10.0.0.7:9443", paired])
        #expect(read?.config.at == "10.0.0.7:9443")
        again.remove(first.id)
        #expect(again.selected?.id == second.id)
        #expect(keychain.all().count == 1)
    }

    @Test func aDeviceNameIsASlugTheMacAccepts() {
        #expect(deviceSlug("Wendell’s iPhone Duo") == "wendells-iphone-duo")
        #expect(deviceSlug("  ") == "iphone")
        #expect(deviceSlug("Ünïcode Pad 2") == "unicode-pad-2")
        #expect(deviceSlug(String(repeating: "a", count: 90)).count == 63)
    }

    @Test func theGrantReadsInAFewWords() {
        #expect(machine(speaker: true).scopes.summary.contains("Speaker"))
        #expect(!machine().scopes.summary.contains("Speaker"))
    }
}

/// A core that records what it is asked, for the store's gating.
nonisolated final class FakeCore: AppCoreProtocol, @unchecked Sendable {
    private let lock = NSLock()
    private var _calls: [String] = []
    private var listener: CoreListener?
    var calls: [String] { lock.withLock { _calls } }
    private func record(_ call: String) { lock.withLock { _calls.append(call) } }

    var secretaryToReturn = SecretaryView(
        committee: "office", alias: "secretary", senator: "secretary",
        state: .notRecorded, action: nil
    )
    var stateOnEnsure: AppState?
    /// `sessionDropPath` fails.
    var failDropPath = false
    /// What `sessionReadFileBytes` reads, by remote path.
    var files: [String: Data] = [:]

    func emitState(_ state: AppState) {
        listener?.onState(state: state)
    }

    func start(listener: CoreListener) throws {
        lock.withLock { self.listener = listener }
    }
    func snapshot() -> AppState { fatalError("not used") }
    func restartConnection() { record("restart") }
    func updateEndpoint(at: String) throws -> Bool { record("endpoint \(at)"); return true }
    func isRemote() -> Bool { true }
    func approve(id: String, decision: ApprovalDecision, userVerified: Bool) async throws {
        record("approve \(id) verified=\(userVerified)")
    }
    func reply(committee: String, thread: UInt64, body: String) async throws { record("reply \(body)") }
    func defaultSecretary() async throws -> SecretaryView { secretaryToReturn }
    func ensureSecretary(userVerified: Bool) async throws -> SecretaryView {
        record("ensureSecretary verified=\(userVerified)")
        let running = SecretaryView(committee: "office", alias: "secretary", senator: "secretary",
                                    state: .running, action: "started")
        secretaryToReturn = running
        if let stateOnEnsure { listener?.onState(state: stateOnEnsure) }
        return running
    }
    func say(sessionId: String, body: String) async throws -> SentNote {
        record("say \(sessionId):\(body)")
        return SentNote(committee: "office", seq: 1)
    }

    // Not used by these tests.
    func accept(committee _: String, thread _: UInt64) async throws {}
    func adjournConference(id _: String, summary _: String, decisions _: [String]) async throws -> ConferenceSummaryView { fatalError() }
    func approveSession(label _: String, decision _: ApprovalDecision, userVerified _: Bool) async throws {}
    func archivedCommittees() async throws -> [String] { [] }
    func askSession(sessionId: String, body: String) async throws -> SentNote {
        record("ask \(sessionId):\(body)")
        return SentNote(committee: "office", seq: 2)
    }
    func close(committee _: String, thread _: UInt64) async throws {}
    func committeeThreads(committee _: String, includeArchived _: Bool, limit _: UInt32?, cursor _: String?) async throws -> CommitteeThreadPage { fatalError() }
    func conferenceDetail(id _: String) async throws -> ConferenceDetailView { fatalError() }
    func deskDecide(committee _: String, seq _: UInt64, itemId _: String, id _: String, decision _: DeskChoice, userVerified _: Bool) async throws -> DeskOutcomeView { fatalError() }
    func deskItem(committee _: String, seq _: UInt64) async throws -> DeskItemView { fatalError() }
    func launchProfiles() async throws -> [LaunchProfileView] { [] }
    func machines() async throws -> [MachineSummary] { [] }
    func updateStatus() async throws -> UpdateStatusView { fatalError() }
    func confirmUpdatePolicy(userVerified _: Bool) async throws -> UpdateStatusView { fatalError() }
    func applyUpdate(version _: String?, restart _: Bool, machines _: [String], userVerified _: Bool) async throws -> UpdateApplyView { fatalError() }
    func markRead(committee _: String, thread _: UInt64, seen _: UInt64) async throws {}
    func newDeskActionId() -> String { "id" }
    func openAttach(sessionId _: String, rows _: UInt16, cols _: UInt16, listener _: TerminalListener, userVerified _: Bool) throws -> TerminalStream { fatalError() }
    func deskApproveBatch(items _: [DeskBatchItemInput], note _: String?, userVerified _: Bool) async throws -> [DeskBatchResultView] { [] }
    func stats(from _: String, to _: String, tz _: String) async throws -> StatsReport { fatalError() }
    func history(committee _: String?, before _: String?, limit _: UInt32) async throws -> HistoryPage { fatalError() }
    func searchSessions(query _: String, committee _: String?, cursor _: String?, limit _: UInt32) async throws -> SearchPage { fatalError() }
    func forgetSession(sessionId _: String) async throws {}
    func openWatch(sessionId _: String, listener _: TerminalListener) throws -> TerminalStream { fatalError() }
    func pauseSession(label _: String) async throws {}
    func postConferenceMessage(id _: String, body _: String) async throws -> ConferenceDetailView { fatalError() }
    func reconnect() throws {}
    func refresh() throws {}
    func restoreSession(label _: String) async throws {}
    func resumeSession(label _: String) async throws {}
    func senateHome() -> String { "" }
    func sessionDrop(sessionId: String, name: String, bytes: Data) async throws -> String {
        record("drop \(sessionId):\(name):\(bytes.count)")
        return "/Users/m/.senate/drops/\(sessionId)/\(name)"
    }
    func sessionDropPath(sessionId: String, localPath: String, fromTerminal: Bool, listener: (any TransferListener)?) async throws -> String {
        record("dropPath \(sessionId):\(localPath) terminal=\(fromTerminal)")
        if failDropPath { throw CoreError.Failed(message: "the Mac refused it") }
        listener?.onProgress(transferredBytes: 50, totalBytes: 100)
        listener?.onProgress(transferredBytes: 100, totalBytes: 100)
        return "/Users/m/.senate/drops/\(sessionId)/\((localPath as NSString).lastPathComponent)"
    }
    func sessionDropTerminalBytes(sessionId: String, name: String, bytes: Data, listener: (any TransferListener)?) async throws -> String {
        record("dropTerminal \(sessionId):\(name):\(bytes.count)")
        listener?.onProgress(transferredBytes: UInt64(bytes.count), totalBytes: UInt64(bytes.count))
        return "/Users/m/.senate/drops/\(sessionId)/\(name)"
    }
    func sessionFetchFile(sessionId: String, remotePath: String, destinationDir: String, listener: (any TransferListener)?) async throws -> FetchedSessionFile {
        record("fetch \(sessionId):\(remotePath)")
        if (remotePath as NSString).pathExtension.isEmpty { throw CoreError.Failed(message: "a folder is not a file") }
        let name = (remotePath as NSString).lastPathComponent
        let local = (destinationDir as NSString).appendingPathComponent(name)
        try Data("contents".utf8).write(to: URL(fileURLWithPath: local))
        listener?.onProgress(transferredBytes: 8, totalBytes: 8)
        return FetchedSessionFile(localPath: local, name: name, size: 8)
    }
    func sessionReadFileBytes(sessionId: String, remotePath: String, maxBytes: UInt64) async throws -> Data {
        record("read \(sessionId):\(remotePath) max=\(maxBytes)")
        guard let data = lock.withLock({ files[remotePath] }) else { throw CoreError.Failed(message: "no such file") }
        return data
    }
    func setProfileCard(document _: String) async throws {}
    func setAlias(senator: String, alias: String, committee: String?) async throws {
        record("alias \(senator)=\(alias)@\(committee ?? "-")")
    }
    func setUnsafeIgnoreExecutionAuth(enabled _: Bool, userVerified _: Bool) async throws -> Bool { false }
    func spawnSession(committee _: String, profile _: String?, runtime _: String?, cwd _: String, alias _: String?, prompt _: String?, machine _: String?) async throws -> SpawnedSession { fatalError() }
    func startConference(id _: String) async throws -> ConferenceSummaryView { fatalError() }
    func stopActivity(id _: UInt64) {}
    func stopSession(label _: String) async throws {}
    func stopTimeline(sessionId _: String) {}
    func take(committee _: String, thread _: UInt64) async throws {}
    func thread(committee _: String, thread _: UInt64) async throws -> ThreadView { fatalError() }
    func threadPeek(committee _: String, thread _: UInt64) async throws -> ThreadView { fatalError() }
    func timeline(sessionId _: String, before _: UInt64?, limit _: UInt32?) async throws -> TimelinePage { fatalError() }
    func unarchiveCommittee(committee _: String) async throws {}
    private var hiddenPrivate = false
    func setHidePrivate(hide: Bool) { lock.withLock { hiddenPrivate = hide } }
    func hidePrivate() -> Bool { lock.withLock { hiddenPrivate } }
    func openCommittee(committee _: String, `private` _: Bool) async throws {}
    func committeeVisibility(committee: String) async throws -> PrivateCommitteeInfo {
        PrivateCommitteeInfo(committee: committee, private: false, owner: nil, members: [])
    }
    func makeCommitteePrivate(committee: String) async throws -> PrivateCommitteeInfo {
        record("make_private \(committee)")
        return PrivateCommitteeInfo(committee: committee, private: true, owner: "alice", members: ["alice"])
    }
    func makeCommitteePublic(committee: String, userVerified: Bool) async throws -> PrivateCommitteeInfo {
        record("make_public \(committee) verified=\(userVerified)")
        return PrivateCommitteeInfo(committee: committee, private: false, owner: "alice", members: [])
    }
    func addPrivateMember(committee: String, member: String, userVerified: Bool) async throws -> PrivateCommitteeInfo {
        record("add_member \(committee) \(member) verified=\(userVerified)")
        return PrivateCommitteeInfo(committee: committee, private: true, owner: "alice", members: ["alice", member])
    }
    func removePrivateMember(committee: String, member: String) async throws -> PrivateCommitteeInfo {
        record("remove_member \(committee) \(member)")
        return PrivateCommitteeInfo(committee: committee, private: true, owner: "alice", members: ["alice"])
    }
    func unseatSenator(committee: String, senator: String, userVerified: Bool) async throws {
        record("unseat \(committee) \(senator) verified=\(userVerified)")
    }
    func watchActivity(committees _: [String]?, after _: [String: UInt64], listener _: ActivityListener) throws -> UInt64 { 0 }
    func watchTimeline(sessionId _: String, after _: UInt64, listener _: TimelineListener) throws {}

    // MARK: Governance

    /// Proposals by `committee:root`, as `proposalDetail` reads them.
    private var _proposals: [String: ProposalDetailView] = [:]
    var proposalDetails: [String: ProposalDetailView] {
        get { lock.withLock { _proposals } }
        set { lock.withLock { _proposals = newValue } }
    }
    private var _governance: CommitteeGovernanceView?
    var governance: CommitteeGovernanceView? {
        get { lock.withLock { _governance } }
        set { lock.withLock { _governance = newValue } }
    }
    private var _matters: [String: [PendingMatterItemView]] = [:]
    var pendingMatters: [String: [PendingMatterItemView]] {
        get { lock.withLock { _matters } }
        set { lock.withLock { _matters = newValue } }
    }
    /// The next governance call fails with this.
    var failGovernance: CoreError?

    /// Give a proposal a newer revision, as an agent revising it does.
    func revise(_ committee: String, _ root: UInt64) {
        guard var d = proposalDetails["\(committee):\(root)"] else { return }
        d.revisionCount += 1
        d.revision = "01JF3ZKQ7Y8N2B5C9XK3R\(d.revisionCount)"
        d.revisionShort = String(d.revision.suffix(6)).lowercased()
        proposalDetails["\(committee):\(root)"] = d
    }

    private func governanceCall(_ call: String) throws {
        record(call)
        if let failure = lock.withLock({ failGovernance }) { throw failure }
    }

    func proposals(committee: String, filter _: ProposalFilterView) async throws -> [ProposalSummaryView] {
        try governanceCall("proposals \(committee)")
        return proposalDetails.values.filter { $0.committee == committee }.map(\.summary)
    }

    func proposalDetail(committee: String, rootSeq: UInt64) async throws -> ProposalDetailView {
        try governanceCall("proposal-detail \(committee) \(rootSeq)")
        guard let d = proposalDetails["\(committee):\(rootSeq)"] else {
            throw CoreError.Failed(message: "no proposal #\(rootSeq)")
        }
        return d
    }

    func resolveProposal(committee: String, rootSeq: UInt64, expectedRevision: String, approve: Bool,
                         reason: String?, userVerified: Bool) async throws -> ProposalDetailView {
        try governanceCall("resolve \(committee) \(rootSeq) \(expectedRevision) \(approve ? "approve" : "reject")"
            + (reason.map { " \($0)" } ?? "") + " verified=\(userVerified)")
        let key = "\(committee):\(rootSeq)"
        guard var d = proposalDetails[key] else { throw CoreError.Failed(message: "no proposal #\(rootSeq)") }
        guard d.state == .open, d.revision == expectedRevision else {
            throw CoreError.Stale(message: "Proposal #\(rootSeq) has a newer revision (Rev \(d.revisionCount)).")
        }
        d.state = approve ? .approved : .rejected
        d.vote = ProposalVoteView(by: "alice", approved: approve, reason: reason, revision: expectedRevision, at: .now)
        // Approving an action also writes its dispatch to the seat.
        d.dispatchSeq = approve && d.effectKind == .action ? rootSeq + 51 : nil
        proposalDetails[key] = d
        return d
    }

    func committeeGovernance(committee: String) async throws -> CommitteeGovernanceView {
        try governanceCall("governance \(committee)")
        guard let governance else { throw CoreError.Failed(message: "no governance") }
        return governance
    }

    func saveAgenda(committee: String, name: String, title: String, active: Bool, body: String,
                    userVerified: Bool) async throws {
        try governanceCall("save-agenda \(committee) \(name) \(title) \(active) verified=\(userVerified)")
        let agenda = AgendaView(committee: committee, name: name, title: title, active: active, body: body,
                                updatedBy: "alice", proposal: nil, seq: 900, updatedAt: .now, readOnly: false)
        governance?.agendas.removeAll { $0.name == name }
        governance?.agendas.insert(agenda, at: 0)
    }

    func runOrderNow(committee: String, name: String, matters: [String]) async throws -> UInt64 {
        try governanceCall("run-order \(committee) \(name) \(matters.joined(separator: ","))")
        return 900
    }

    func setOrderState(committee: String, name: String, action: OrderLifecycleAction, userVerified: Bool) async throws {
        try governanceCall("order-state \(committee) \(name) \(action) verified=\(userVerified)")
        guard let i = governance?.orders.firstIndex(where: { $0.spec.name == name }) else { return }
        governance?.orders[i].spec.state = switch action {
        case .pause: .paused
        case .resume: .active
        case .revoke: .revoked
        }
    }

    func orderPendingMatters(committee: String, name: String) async throws -> [PendingMatterItemView] {
        try governanceCall("matters \(committee) \(name)")
        return pendingMatters[name] ?? []
    }

    func dismissOrderMatter(committee: String, name: String, matter: String) async throws {
        try governanceCall("dismiss-matter \(committee) \(name) \(matter)")
        pendingMatters[name]?.removeAll { $0.matter == matter }
    }

    func issueOrderIntakeToken(committee: String, name: String, label _: String?, userVerified: Bool) async throws -> String {
        try governanceCall("issue-token \(committee) \(name) verified=\(userVerified)")
        return "so1.01JF3ZKQ7Y8N2B5C9XK3QA.abababab"
    }
}

@MainActor
struct SpeakerGateTests {
    struct Refused: Error {}

    func store(speaker: Bool, control: Bool = true, verify: @escaping CoreStore.VerifyUser) -> (CoreStore, FakeCore) {
        let core = FakeCore()
        let store = CoreStore(
            makeCore: { _ in core },
            verifyUser: verify,
            notifier: nil,
            defaults: UserDefaults(suiteName: "store-tests-\(UUID())")!
        )
        store.connect(machine(speaker: speaker, control: control))
        return (store, core)
    }

    @Test func aSpeakerActNeedsTheGrantThenTheDevicesVerification() async {
        var asked: [String] = []
        let (granted, core) = store(speaker: true) { asked.append($0) }
        #expect(await granted.speaker(reason: "Allow it") { try await $0.approve(id: "a", decision: .allow, userVerified: true) })
        #expect(asked == ["Allow it"])
        #expect(core.calls.contains("approve a verified=true"))

        let (refused, refusedCore) = store(speaker: true) { _ in throw Refused() }
        #expect(!(await refused.speaker(reason: "Allow it") { try await $0.approve(id: "b", decision: .allow, userVerified: true) }))
        #expect(!refusedCore.calls.contains { $0.hasPrefix("approve b") })
        #expect(refused.banner != nil)

        var neverAsked = true
        let (ungranted, ungrantedCore) = store(speaker: false) { _ in neverAsked = false }
        #expect(!(await ungranted.speaker(reason: "Allow it") { try await $0.approve(id: "c", decision: .allow, userVerified: true) }))
        #expect(neverAsked, "no Face ID prompt for a device that may not act")
        #expect(ungrantedCore.calls.isEmpty)
        #expect(ungranted.banner?.contains("--app-speaker") == true)
    }

    @Test func aReadOnlyDeviceWritesNothing() async {
        let (store, core) = store(speaker: false, control: false) { _ in }
        #expect(!(await store.control { try await $0.reply(committee: "c", thread: 1, body: "hi") }))
        #expect(core.calls.isEmpty)
    }

    @Test func comingBackToTheForegroundAndMovingReconnect() {
        let (store, core) = store(speaker: false) { _ in }
        store.foreground()
        #expect(store.moved(to: "10.0.0.9:9443"))
        #expect(core.calls == ["restart", "endpoint 10.0.0.9:9443"])
        #expect(store.endpoint == "10.0.0.9:9443")
        // A network change reconnects too, and lets the LAN be tried again.
        store.lanTried = store.pathGeneration
        store.networkChanged()
        #expect(core.calls.last == "restart")
        #expect(store.lanTried == nil && store.pathGeneration == 1)
    }

    @Test func startingSecretaryVerifiesUserThenSaysMessage() async {
        var asked: [String] = []
        let (store, core) = store(speaker: true) { asked.append($0) }
        let seat = makeSessionLine(id: "s-sec", displayName: "office::secretary", committee: "office", mention: "[senator::secretary]")
        core.stateOnEnsure = makeAppState(groups: [
            SessionGroup(committee: "office", title: "office", waiting: 0, status: .idle, active: true, sessions: [seat]),
        ])
        store.secretaryDraft = "Check status"
        await store.askSecretary()
        #expect(!asked.isEmpty)
        #expect(core.calls.contains("ensureSecretary verified=true"))
        #expect(core.calls.contains("say s-sec:Check status"))
        #expect(store.secretaryDraft.isEmpty)
    }
}

@MainActor
struct LinkTests {
    @Test func linksOpenWhereTheySay() {
        let router = Router()
        #expect(Router.Section.allCases == [.inbox, .secretary, .committees, .history])

        router.open(URL(string: "senate://thread/refund-v2/118")!)
        #expect(router.thread == Router.ThreadRef(committee: "refund-v2", root: 118))
        #expect(router.section == .inbox)

        router.open(URL(string: "senate://session/s-claude")!)
        #expect(router.session == "s-claude" && router.section == .committees)

        router.open(URL(string: "senate://secretary")!)
        #expect(router.section == .secretary)

        router.open(URL(string: "senate://approvals")!)
        #expect(router.section == .inbox && router.inboxFilter == .gates)

        router.open(URL(string: "senate://docket")!)
        #expect(router.section == .inbox && router.inboxFilter == .needsMe)

        router.open(URL(string: "senate://commissions")!)
        #expect(router.section == .inbox && router.inboxFilter == .sent)

        router.open(URL(string: "senate://committee/commons")!)
        #expect(router.section == .committees && router.committee == Router.CommitteeRef(name: "commons"))

        router.open(URL(string: "senate://conference/conf-1")!)
        #expect(router.section == .committees && router.conference == Router.ConferenceRef(id: "conf-1"))

        router.open(URL(string: "senate://machines")!)
        #expect(router.showingAccount)

        router.open(URL(string: "senate://pair?code=abc")!)
        #expect(router.pairing && router.pairingCode == "senate://pair?code=abc")

        router.open(URL(string: "https://example.com/thread/x/1")!)
        #expect(router.section == .committees)
    }

    @Test func aScannedCodeIsOnlyAPairingCode() {
        #expect(ScannerController.looksLikePairing("senate://pair?code=eyJ2Ijo0"))
        #expect(ScannerController.looksLikePairing(String(repeating: "Ab-_9", count: 20)))
        #expect(!ScannerController.looksLikePairing("https://example.com"))
        #expect(!ScannerController.looksLikePairing("short"))
    }

    @Test func aBadPairingCodeIsRefusedByTheCore() {
        #expect(throws: CoreError.self) { try parseOfferCode(code: "senate://pair?code=%%%") }
    }

    @Test func resolvedAddressesAreWhatTheCoreParses() {
        let v4 = NWEndpoint.hostPort(host: .ipv4(IPv4Address("192.168.1.5")!), port: 9443)
        #expect(LANBrowser.address(v4) == "192.168.1.5:9443")
        let v6 = NWEndpoint.hostPort(host: .ipv6(IPv6Address("fd00::5")!), port: 9443)
        #expect(LANBrowser.address(v6) == "[fd00::5]:9443")
        #expect(LANBrowser.address(nil) == nil)
    }

    @Test func blockIdsFromThePageAreChecked() {
        #expect(ConversationMarkdown.isBlockId("12:3"))
        #expect(!ConversationMarkdown.isBlockId("12:"))
        #expect(!ConversationMarkdown.isBlockId("a:3"))
        #expect(!ConversationMarkdown.isBlockId("1:2:3"))
    }
}

struct RedesignModelTests {
    @Test func shortSessionNameStripsCommitteePrefix() {
        let prefixed = makeSessionLine(displayName: "commons::main", committee: "commons")
        #expect(prefixed.shortName == "main")

        let plain = makeSessionLine(displayName: "reviewer", committee: "commons")
        #expect(plain.shortName == "reviewer")

        let noCommittee = makeSessionLine(displayName: "commons::main", committee: nil)
        #expect(noCommittee.shortName == "commons::main")
    }

    @Test func visibleGroupsHidesOfficeAndFiltersInactive() {
        let office = SessionGroup(committee: "office", title: "office", waiting: 0, status: .idle, active: true,
                                  sessions: [makeSessionLine(id: "sec", displayName: "office::secretary", committee: "office")])
        let commons = SessionGroup(committee: "commons", title: "commons", waiting: 0, status: .idle, active: true,
                                   sessions: [
                                       makeSessionLine(id: "s1", displayName: "commons::main", committee: "commons", active: true),
                                       makeSessionLine(id: "s2", displayName: "commons::old", committee: "commons", active: false),
                                   ])
        let dormant = SessionGroup(committee: "dormant", title: "dormant", waiting: 0, status: .stopped, active: false,
                                   sessions: [makeSessionLine(id: "s3", displayName: "dormant::bot", committee: "dormant", active: false)])
        let state = makeAppState(
            groups: [office, commons, dormant],
            conferences: [makeConference(id: "c1", state: "in_session"), makeConference(id: "c2", state: "adjourned")]
        )

        let activeOnly = state.visibleGroups(excluding: "office", showInactive: false)
        #expect(activeOnly.map(\.committee) == ["commons"])
        #expect(activeOnly.first?.sessions.map(\.shortName) == ["main"])

        let withInactive = state.visibleGroups(excluding: "office", showInactive: true)
        #expect(withInactive.map(\.committee) == ["commons", "dormant"])
        #expect(withInactive.first?.sessions.map(\.shortName) == ["main", "old"])

        #expect(state.activeConferences.map(\.id) == ["c1"])
        #expect(state.adjournedConferences.map(\.id) == ["c2"])
    }

    @Test func mergedInboxDeduplicatesAndFiltersCleanly() {
        let approval = ApprovalRequest(id: "ap-1", thread: "t1", kind: "command", summary: "Run test",
                                       command: "cargo test", cwd: "/tmp", reason: nil, files: [], receivedAt: .now)
        let desk = makeInboxThread(committee: "commons", root: 10, title: "Escalate", forPerson: true, toDecide: true)
        let waiting = makeInboxThread(committee: "commons", root: 20, title: "Question", forPerson: true, toDecide: false)
        let agentOnly = makeInboxThread(committee: "commons", root: 30, title: "Agent work", forPerson: false, toDecide: false)
        let overlappingCommission = makeCommission(committee: "commons", root: 20, title: "Question")
        let distinctCommission = makeCommission(committee: "senate", root: 40, title: "Build iOS")

        let state = makeAppState(
            inbox: [desk, waiting, agentOnly],
            commissions: [overlappingCommission, distinctCommission],
            approvals: [approval]
        )

        let feed = state.inboxFeed
        // One gate (the approval); one row per thread, the commission on
        // root 20 merged into its waiting thread; agent-only work is shown
        // as the core projects it, never twice.
        let all = InboxSections.build(feed: feed, filter: .all)
        #expect(all.gates.map(\.gateKey) == ["approval:ap-1"])
        let roots = all.threads.compactMap(\.rootSeq)
        #expect(Set(roots).isSuperset(of: [10, 20, 40]))
        #expect(roots.count == Set(roots).count, "a thread is one row")
        #expect(all.threads.first?.rootSeq == 10, "what needs authorization comes first")
        #expect(all.counts.all == UInt32(all.gates.count + all.threads.count))
        #expect(all.counts.gates == 1)

        let gates = InboxSections.build(feed: feed, filter: .gates)
        #expect(gates.gates.count == 1 && gates.threads.isEmpty)

        let needsMe = InboxSections.build(feed: feed, filter: .needsMe)
        #expect(needsMe.gates.count == 1, "a gate always needs the person")
        let allNeedMe = needsMe.threads.allSatisfy { $0.needsMe }
        #expect(allNeedMe)
        #expect(needsMe.threads.contains { $0.rootSeq == 10 })
        #expect(Int(feed.counts.needsMe) == needsMe.gates.count + needsMe.threads.count)

        let sent = InboxSections.build(feed: feed, filter: .sent)
        let allMine = sent.threads.allSatisfy { $0.initiatedByMe }
        #expect(sent.gates.isEmpty && allMine)
        #expect(Set(sent.threads.compactMap(\.rootSeq)).isSuperset(of: [20, 40]))
        #expect(Int(feed.counts.sent) == sent.threads.count)

        // Desk items open the desk; others open their thread.
        let deskRow = UnifiedThread(
            id: "docket:s:commons:7", committee: "commons", rootSeq: nil, title: "Forward", since: .now,
            updated: nil, needsMe: true, needsAuthorization: true, initiatedByMe: false, state: .needsAction,
            unread: false, awaitingAcceptance: false, canTake: false, statusLabel: nil, summary: nil,
            originLabel: nil, phase: nil, artifacts: [], nextOwner: nil, linkedDownstream: nil,
            docket: DocketEntry(committee: "commons", seq: 7, rootSeq: nil, canDecide: true, canForward: true,
                                kindLabel: "request", by: "[senator::main]", body: "Forward", awaiting: "",
                                why: "", agents: [], targetCommittee: nil, targetSenator: nil, since: .now)
        )
        #expect(deskRow.destination == .desk(Router.DeskRef(committee: "commons", seq: 7)))
        #expect(all.threads.first { $0.rootSeq == 20 }?.destination
            == .thread(Router.ThreadRef(committee: "commons", root: 20)))
    }
}

struct ConversationRowsTests {
    @Test func reasoningRidesOnWhatItLedToAndCallsGroup() {
        func entry(_ seq: UInt64, _ body: EntryBody) -> TimelineEntry {
            TimelineEntry(seq: seq, at: nil, truncated: false, body: body)
        }
        let call = { (id: String) in
            ToolCall(callId: id, name: "bash", kind: "exec", status: "ok", statusLabel: "done", title: id,
                     cwd: nil, output: nil, exitCode: 0, diff: nil, mcp: nil)
        }
        let rows = ConversationRows.rows([
            entry(1, .user(text: "go")),
            entry(2, .reasoning(text: "plan")),
            entry(3, .tool(call: call("a"))),
            entry(4, .tool(call: call("b"))),
            entry(5, .reasoning(text: "so")),
            entry(6, .assistant(text: "done")),
        ])
        #expect(rows.map(\.id) == [1, 3, 6])
        #expect(rows[1].thinking == ["plan"])
        #expect(rows[2].thinking == ["so"])
        if case let .tools(members) = rows[1].kind {
            #expect(members.map(\.id) == [3, 4])
        } else {
            Issue.record("two calls back to back are one group")
        }
    }
}

/// The layer shared with the Mac (apps/shared/swift), as iOS builds it.
@MainActor
struct SharedLayerTests {
    private func rows(_ ids: [UInt64]) -> [ConversationDiff.Row] {
        ids.map { id in ConversationDiff.Row(id: id, value: id) { ["id": id] } }
    }

    @Test func thePageHearsResetsPrependsAndUpserts() {
        #expect(ConversationDiff.prepended([10, 11, 12], [1, 2, 10, 11, 12]) ?? (-1, -1) == (0, 2))
        #expect(ConversationDiff.prepended([10, 11], [10, 11, 12]) == nil)

        var diff = ConversationDiff()
        #expect(diff.op(rows([10, 11]), firstScreen: { [] }).op["type"] as? String == "reset")
        diff.commit(rows([10, 11]), state: ["hasOlder": true])
        #expect(diff.shows(10) && !diff.shows(9))
        #expect(diff.op(rows([8, 9, 10, 11]), firstScreen: { [] }).op["type"] as? String == "prepend")
        let newer = diff.op(rows([10, 11, 12]), firstScreen: { [] })
        #expect(newer.op["type"] as? String == "upsert")
        #expect((newer.op["rows"] as? [[String: Any]])?.count == 1, "only the new row")
        #expect(!diff.op(rows([10, 11]), firstScreen: { [] }).rowsChanged)
        diff.clear()
        #expect(diff.op(rows([10, 11]), firstScreen: { [] }).op["type"] as? String == "reset")
    }

    @Test func aSparseTailReadsOlderPagesUntilItFillsAScreen() async throws {
        func page(before: UInt64?) -> TimelinePage {
            let end = before ?? 101
            let items = (end - 3..<end).map { TimelineEntry(seq: $0, at: nil, truncated: false, body: .user(text: "\($0)")) }
            return TimelinePage(sessionId: "s", available: true, unavailable: nil, items: items, hasOlder: end - 3 > 1,
                                firstSeq: items.first?.seq, lastSeq: items.last?.seq, working: false, turns: [])
        }
        let t = SessionTimeline(sessionId: "s")
        var reads: [UInt64?] = []
        let available = try await t.readTail({ before in
            reads.append(before)
            return page(before: before)
        }, current: { true })
        #expect(available == true)
        #expect(reads == [nil, 98, 95])
        #expect(t.rows.count == 9 && t.firstSeq == 92 && t.lastSeq == 100)

        reads = []
        try await t.loadOlder({ before in
            reads.append(before)
            return page(before: before)
        }, current: { true })
        #expect(reads == [92, 89], "until a few more rows show")
        #expect(t.firstSeq == 86)

        let abandoned = SessionTimeline(sessionId: "s")
        #expect(try await abandoned.readTail({ page(before: $0) }, current: { false }) == nil)
    }

    @Test func aPersonsOwnSenateMessageIsTheirs() {
        let mine = SenateLine(committee: "c", seq: 1, thread: 7, from: "[senator::wendell]", kind: "request",
                              kindLabel: "request", text: "go")
        #expect(mine.isFromPerson("wendell"))
        #expect(!mine.isFromPerson("someone-else"))
        #expect(!mine.isFromPerson(nil))
    }

    @Test func aReplyPillOfUnknownCountSaysViewThread() {
        let pill = ThreadPill(committee: "c", root: 7, summary: nil, unread: false)
        #expect(pill.encoded["count"] as? Int == -1)
        #expect(pill.label == "View thread", "the key is in the iOS string catalog")
        #expect(Theme.contentFont.contains("SF Pro"))
        #expect(ConversationTheme.vars()["light-accent"] == "rgb(47 82 192)")
    }
}

/// A PNG of `width` by `height` pixels.
func makePNG(width: Int, height: Int) -> Data {
    let format = UIGraphicsImageRendererFormat()
    format.scale = 1
    return UIGraphicsImageRenderer(size: CGSize(width: width, height: height), format: format).pngData { ctx in
        UIColor.systemTeal.setFill()
        ctx.fill(CGRect(x: 0, y: 0, width: width, height: height))
    }
}

/// What a transfer reported, from the core's threads.
nonisolated final class Fractions: @unchecked Sendable {
    private let lock = NSLock()
    private var _all: [Double] = []
    var all: [Double] { lock.withLock { _all } }
    func add(_ f: Double) { lock.withLock { _all.append(f) } }
}

/// Attachments: the note's form, the terminal's paste, the paths a note
/// names, `file:` links.
@MainActor
struct AttachmentTests {
    @Test func theNoteNamesEachStagedFileOnALineOfItsOwnShellQuoted() {
        let body = Attachment.noteBody("  Look at these.\n", paths: ["/h/drops/a.png", "/h/drops/my shot.png", "/h/drops/it's.txt"])
        #expect(body == "Look at these.\n\n/h/drops/a.png\n'/h/drops/my shot.png'\n'/h/drops/it'\\''s.txt'")
        #expect(Attachment.noteBody("", paths: ["/h/drops/a.png"]) == "/h/drops/a.png", "files alone are a note")
        #expect(Attachment.noteBody("hi", paths: []) == "hi")
    }

    @Test func theTerminalGetsOneBracketedPasteThenASpace() {
        let paste = Attachment.terminalPaste(["/d/a.png", "/d/my dir"])
        #expect(paste == "\u{1b}[200~/d/a.png '/d/my dir'\u{1b}[201~ ")
    }

    @Test func dropImagesAreTheStandaloneImagePathsInADropsFolder() {
        let text = """
        Here:
        /Users/m/.senate/drops/s-1/shot.PNG
        '/Users/m/.senate/hosts/h1/drops/d/my photo.heic'
        /Users/m/repo/logo.png
        see /Users/m/.senate/drops/s-1/inline.png in text
        /Users/m/.senate/drops/s-1/notes.txt
        /drops/top.png
        """
        #expect(ConversationPage.dropImages(in: text) == [
            "/Users/m/.senate/drops/s-1/shot.PNG", "/Users/m/.senate/hosts/h1/drops/d/my photo.heic",
        ])
        #expect(!IOSThumbnails.isDropImage("/a/drops/../../etc/x.png"))
        #expect(!IOSThumbnails.isDropImage("/a/drops"))
        #expect(!IOSThumbnails.isDropImage("relative/drops/x.png"))
        let stripped = Attachment.stripImagePaths(in: "Look\n/a/drops/x.png\n/a/drops/y.png",
                                                  stripped: ["/a/drops/x.png"])
        #expect(stripped == "Look\n/a/drops/y.png")
    }

    @Test func aFileLinkNamesItsCleanPathOnTheSessionsMachine() {
        #expect(RemoteFileLink.path("file:///Users/m/repo/Sources/a%20b.swift#L12-L20") == "/Users/m/repo/Sources/a b.swift")
        #expect(RemoteFileLink.path("file:///Users/m/repo/README.md?plain=1") == "/Users/m/repo/README.md")
        #expect(RemoteFileLink.path("FILE://localhost/tmp/x.log") == "/tmp/x.log")
        #expect(RemoteFileLink.path("file://elsewhere/tmp/x.log") == nil, "another host's path is not one")
        #expect(RemoteFileLink.path("https://example.com/a") == nil)
        #expect(RemoteFileLink.path("file:///") == nil)
        #expect(RemoteFileLink.path("file:relative.txt") == nil)
    }

    @Test func aPickedFolderIsAFolderAndAnImageHasItsPicture() throws {
        let dir = try Attachment.stagingDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let folder = dir.appendingPathComponent("Assets", isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let image = dir.appendingPathComponent("shot.png")
        try makePNG(width: 40, height: 20).write(to: image)
        let a = Attachment.file(folder, scoped: false)
        #expect(a.isFolder && a.thumbnail == nil && a.name == "Assets")
        let b = Attachment.file(image, scoped: false)
        #expect(!b.isFolder && b.thumbnail != nil)

        let photo = try Attachment.photo(makePNG(width: 4, height: 4), index: 2, at: Date(timeIntervalSince1970: 0))
        #expect(photo.name.hasPrefix("photo-") && photo.name.hasSuffix("-2.png"))
        #expect(try Attachment.photo(makePNG(width: 4, height: 4), suggested: "IMG_0042").name == "IMG_0042.png")
        #expect(try Attachment.photo(makePNG(width: 4, height: 4), suggested: "../x").name.hasPrefix("photo-"))
    }

    @Test func aStagedCopyGoesWhenDiscarded() throws {
        let dir = try Attachment.stagingDirectory()
        let file = dir.appendingPathComponent("a.txt")
        try Data("x".utf8).write(to: file)
        Attachment.file(file, scoped: false, staged: true).discard()
        #expect(!FileManager.default.fileExists(atPath: dir.path))
        // A file the person picked is theirs: never removed.
        let mine = try Attachment.stagingDirectory()
        defer { try? FileManager.default.removeItem(at: mine) }
        let kept = mine.appendingPathComponent("b.txt")
        try Data("x".utf8).write(to: kept)
        Attachment.file(kept, scoped: false).discard()
        #expect(FileManager.default.fileExists(atPath: kept.path))
    }
}

/// The small pictures (a cache shared by the whole app) and the uploads
/// that fill it: one at a time.
@MainActor
@Suite(.serialized)
struct ThumbnailAndUploadTests {
    func store(control: Bool = true) -> (CoreStore, FakeCore) {
        let core = FakeCore()
        let store = CoreStore(makeCore: { _ in core }, verifyUser: { _ in }, notifier: nil,
                              defaults: UserDefaults(suiteName: "upload-tests-\(UUID())")!)
        store.connect(machine(control: control))
        return (store, core)
    }

    @Test func thumbnailsAreSmallBoundedAndServedByToken() throws {
        IOSThumbnails.reset()
        let png = makePNG(width: 2000, height: 1000)
        let small = try #require(IOSThumbnails.small(data: png))
        let source = try #require(CGImageSourceCreateWithData(small as CFData, nil))
        let props = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any]
        #expect(props?[kCGImagePropertyPixelWidth] as? Int == IOSThumbnails.maxPixels)
        #expect(props?[kCGImagePropertyPixelHeight] as? Int == IOSThumbnails.maxPixels / 2)
        #expect(IOSThumbnails.small(data: Data("not an image".utf8)) == nil)

        #expect(IOSThumbnails.remember(path: "/h/drops/s/a.png", data: png))
        let url = try #require(IOSThumbnails.url(for: "/h/drops/s/a.png"))
        #expect(url.hasPrefix("senate-app://thumb/"))
        #expect(IOSThumbnails.data(token: String(url.dropFirst("senate-app://thumb/".count))) == small)
        #expect(IOSThumbnails.data(token: "guess") == nil)

        let tiny = makePNG(width: 2, height: 2)
        for i in 0..<(IOSThumbnails.capacity + 20) {
            IOSThumbnails.remember(path: "/bounded/\(i).png", png: tiny)
        }
        #expect(IOSThumbnails.count == IOSThumbnails.capacity)
        #expect(IOSThumbnails.url(for: "/bounded/0.png") == nil, "the least recently used went")
        #expect(IOSThumbnails.url(for: "/bounded/\(IOSThumbnails.capacity + 19).png") != nil)
    }

    @Test func aDroppedImageIsReadOnceAPath() {
        IOSThumbnails.reset()
        #expect(IOSThumbnails.claim("/h/drops/s/x.png"))
        #expect(!IOSThumbnails.claim("/h/drops/s/x.png"), "already being read")
        IOSThumbnails.finish("/h/drops/s/x.png", ok: false)
        #expect(!IOSThumbnails.claim("/h/drops/s/x.png"), "unreadable: not read again")
        IOSThumbnails.remember(path: "/h/drops/s/y.png", png: makePNG(width: 2, height: 2))
        #expect(!IOSThumbnails.claim("/h/drops/s/y.png"), "already pictured")
    }

    @Test func theComposerUploadsFilesAndPhotosThenSaysTheirPaths() async throws {
        IOSThumbnails.reset()
        let (store, core) = store()
        let dir = try Attachment.stagingDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let folder = dir.appendingPathComponent("My Folder", isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let photo = try Attachment.photo(makePNG(width: 30, height: 30), suggested: "shot.png")
        guard case let .bytes(photoBytes) = photo.content else { Issue.record("a photo is its bytes"); return }
        let fractions = Fractions()
        let ok = await store.sendSessionNote(sessionId: "s-1", text: "Look", asking: false,
                                             files: [Attachment.file(folder, scoped: false), photo]) { fractions.add($0) }
        #expect(ok)
        #expect(core.calls == [
            "dropPath s-1:\(folder.path) terminal=false",
            "drop s-1:shot.png:\(photoBytes.count)",
            "say s-1:Look\n\n'/Users/m/.senate/drops/s-1/My Folder'\n/Users/m/.senate/drops/s-1/shot.png",
        ])
        #expect(fractions.all.last == 1)
        #expect(fractions.all.contains(0.25), "byte progress within the first of two")
        #expect(IOSThumbnails.url(for: "/Users/m/.senate/drops/s-1/shot.png") != nil, "the sent photo shows at once")
    }

    @Test func attachmentsAloneAreANoteAndAskWorksToo() async {
        let (store, core) = store()
        let photo = try! Attachment.photo(makePNG(width: 3, height: 3), suggested: "a.png")
        #expect(await store.sendSessionNote(sessionId: "s-2", text: "  ", asking: true, files: [photo]))
        #expect(core.calls.last == "ask s-2:/Users/m/.senate/drops/s-2/a.png")

        #expect(!(await store.sendSessionNote(sessionId: "s-2", text: " ", asking: false, files: [])))
        #expect(core.calls.count == 2, "nothing to send: nothing sent")
    }

    @Test func aRefusedUploadSendsNoNote() async throws {
        let (store, core) = store()
        core.failDropPath = true
        let dir = try Attachment.stagingDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let ok = await store.sendSessionNote(sessionId: "s-3", text: "hi", asking: false,
                                             files: [Attachment.file(dir, scoped: false)])
        #expect(!ok)
        #expect(!core.calls.contains { $0.hasPrefix("say") })
        #expect(store.banner == "the Mac refused it")

        let (readOnly, readOnlyCore) = self.store(control: false)
        #expect(!(await readOnly.sendSessionNote(sessionId: "s-3", text: "hi", asking: false, files: [])))
        #expect(readOnlyCore.calls.isEmpty)
    }

    @Test func theTerminalStagesFromTheTerminal() async throws {
        let (store, core) = store()
        let dir = try Attachment.stagingDirectory()
        defer { try? FileManager.default.removeItem(at: dir) }
        let photo = try Attachment.photo(makePNG(width: 3, height: 3), suggested: "p.png")
        let paths = await store.dropInTerminal(sessionId: "s-4", files: [Attachment.file(dir, scoped: false), photo])
        #expect(paths == ["/Users/m/.senate/drops/s-4/\(dir.lastPathComponent)", "/Users/m/.senate/drops/s-4/p.png"])
        #expect(core.calls.first == "dropPath s-4:\(dir.path) terminal=true")
        #expect(core.calls.last?.hasPrefix("dropTerminal s-4:p.png:") == true)
    }

    @Test func aFileLinkIsFetchedIntoAPreviewFolder() async throws {
        let (store, core) = store()
        let opener = RemoteFileOpener()
        var shown: URL?
        opener.presenter = { shown = $0 }
        opener.open("/Users/m/repo/README.md", sessionId: "s-5", store: store)
        #expect(opener.loading == "README.md")
        for _ in 0..<200 where opener.loading != nil { try await Task.sleep(for: .milliseconds(10)) }
        #expect(opener.loading == nil)
        #expect(core.calls == ["fetch s-5:/Users/m/repo/README.md"])
        let file = try #require(shown)
        #expect(file.lastPathComponent == "README.md")
        #expect(file.path.hasPrefix(RemoteFileOpener.previewRoot.path))
        #expect(try String(contentsOf: file, encoding: .utf8) == "contents")

        // Refused (a folder, outside the workspace): its path is copied.
        let refused = RemoteFileOpener()
        refused.presenter = { _ in Issue.record("nothing to show") }
        refused.open("/Users/m/repo", sessionId: "s-5", store: store)
        for _ in 0..<200 where refused.loading != nil { try await Task.sleep(for: .milliseconds(10)) }
        #expect(store.banner?.contains("a folder is not a file") == true)
        #expect(UIPasteboard.general.string == "/Users/m/repo")
    }
}
