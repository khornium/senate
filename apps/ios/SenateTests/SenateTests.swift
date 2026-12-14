import Foundation
import Network
import SenateCore
import Testing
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
        again.moved(first.id, to: "10.0.0.7:9443")
        #expect(MachineStore(keychain: keychain, defaults: defaults).selected?.at == "10.0.0.7:9443")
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
    func askSession(sessionId _: String, body _: String) async throws -> SentNote { fatalError() }
    func close(committee _: String, thread _: UInt64) async throws {}
    func committeeThreads(committee _: String, includeArchived _: Bool, limit _: UInt32?, cursor _: String?) async throws -> CommitteeThreadPage { fatalError() }
    func conferenceDetail(id _: String) async throws -> ConferenceDetailView { fatalError() }
    func deskDecide(committee _: String, seq _: UInt64, itemId _: String, id _: String, decision _: DeskChoice, userVerified _: Bool) async throws -> DeskOutcomeView { fatalError() }
    func deskItem(committee _: String, seq _: UInt64) async throws -> DeskItemView { fatalError() }
    func launchProfiles() async throws -> [LaunchProfileView] { [] }
    func machines() async throws -> [MachineSummary] { [] }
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
    func sessionDrop(sessionId _: String, name _: String, bytes _: Data) async throws -> String { "" }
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
        #expect(store.machine?.at == "10.0.0.9:9443")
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
        #expect(Router.Section.allCases == [.inbox, .secretary, .committees])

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
