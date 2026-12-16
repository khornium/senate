import Foundation
@testable import Senate
import SenateCore

/// A core that talks to no daemon: it records what the store asks of it
/// and lets a test push states the way the Rust core would.
nonisolated final class FakeCore: AppCoreProtocol, @unchecked Sendable {
    // The store calls on the main actor; the tests read after awaiting.
    private let lock = NSLock()
    private var _calls: [String] = []
    private var listener: CoreListener?
    var failNext: CoreError?
    var threadView: ThreadView?
    /// Held until released: the action in flight.
    var gate: CheckedContinuation<Void, Never>?
    var holdActions = false

    var calls: [String] {
        lock.withLock { _calls }
    }

    private func record(_ call: String) throws {
        lock.withLock { _calls.append(call) }
        if let error = failNext {
            failNext = nil
            throw error
        }
    }

    /// As the core does after every change.
    func push(_ state: AppState) {
        var synced = state
        if synced.online {
            synced.inboxFeed = projectInboxFeed(state: synced, agentFilter: nil, query: nil)
        }
        listener?.onState(state: synced)
    }

    func pushNote(_ note: PersonNote) {
        listener?.onForPerson(note: note)
    }

    private func hold() async {
        guard holdActions else { return }
        await withCheckedContinuation { gate = $0 }
    }

    func release() {
        gate?.resume()
        gate = nil
    }

    // MARK: Governance

    /// Proposals by `committee:root`, as `proposalDetail` reads them.
    var proposalDetails: [String: ProposalDetailView] = [:]
    /// What `committeeGovernance` answers.
    var governance: CommitteeGovernanceView?
    /// Pending matters by order name.
    var pendingMatters: [String: [PendingMatterItemView]] = [:]

    /// Give a proposal a newer revision, as an agent revising it does.
    func revise(_ committee: String, _ root: UInt64) {
        lock.withLock {
            guard var d = proposalDetails["\(committee):\(root)"] else { return }
            d.revisionCount += 1
            d.revision = "01JF3ZKQ7Y8N2B5C9XK3R\(d.revisionCount)"
            d.revisionShort = String(d.revision.suffix(6)).lowercased()
            proposalDetails["\(committee):\(root)"] = d
        }
    }

    // MARK: AppCoreProtocol

    func deskItem(committee: String, seq: UInt64) async throws -> DeskItemView {
        try record("desk-item \(committee) \(seq)")
        let item = ThreadEvent(seq: seq, kind: "request", kindLabel: "Request", by: "tester", via: nil,
                               to: ["speaker"], body: "Full request", at: Date(), mine: false, status: nil,
                               executionAuthBadge: nil, executionAuthMode: nil)
        let thread = ThreadView(committee: committee, root: seq, title: "Full request",
                                state: nil, stateLabel: nil, kindLabel: "Request",
                                phase: nil, artifacts: [], nextOwner: nil, awaitingAcceptance: false, events: [item])
        // As the fake daemon: 60 and 61 a request between committees (all
        // options), 62 nothing to do here, 63 a question (answer, close).
        let actions: [DeskAction] = switch seq {
        case 62: []
        case 63: [.answer, .close]
        default: [.forwardAndAuthorize, .forward, .refuse, .answer, .close]
        }
        return DeskItemView(eventId: "source-item", item: item, thread: thread, origin: nil,
                            destination: seq == 63 ? nil : "payments::senator::ledger",
                            destinationLabel: seq == 63 ? nil : "ledger in payments", blocked: nil,
                            actions: actions, waitsOn: seq == 62 ? "Only the Speaker (wendell) can act on this" : nil)
    }

    func deskDecide(committee: String, seq: UInt64, itemId: String, id: String, decision: DeskChoice, userVerified: Bool) async throws -> DeskOutcomeView {
        let word: String = switch decision {
        case .forward: "forward"
        case .forwardAndAuthorize: "forward-and-authorize"
        case let .refuse(reason): reason
        case .answer: "answer"
        case .close: "close"
        }
        try record("desk-decide \(committee) \(seq) \(id) \(word)")
        let kind: DeskOutcomeKind = switch decision {
        case .forward, .forwardAndAuthorize: .delivered
        case .refuse: .refused
        case .answer: .answered
        case .close: .closed
        }
        let away = kind == .delivered || kind == .refused
        return DeskOutcomeView(kind: kind, delivered: kind == .delivered,
                               destination: away ? "payments::senator::ledger" : "",
                               destinationLabel: away ? "ledger in payments" : "",
                               committee: away ? "payments" : committee,
                               seq: kind == .answered ? 77 : kind == .closed ? 78 : 75, reason: nil)
    }
    func newDeskActionId() -> String { "desk-test-action" }
    func setUnsafeIgnoreExecutionAuth(enabled: Bool, userVerified: Bool) async throws -> Bool {
        try record("set-unsafe \(enabled)")
        return enabled
    }

    /// A paired Mac's core (RemoteMachineStore), as `AppCore.newRemote`
    /// makes one; else this Mac's own.
    var remote = false
    /// Where `updateEndpoint` pointed it last.
    var endpoint: String?
    func isRemote() -> Bool { remote }
    func askSession(sessionId: String, body: String) async throws -> SentNote {
        try record("ask \(sessionId) \(body)")
        return SentNote(committee: "refund-v2", seq: 1)
    }
    func launchProfiles() async throws -> [LaunchProfileView] { [] }
    /// What `machines()` answers: the control plane's machines.
    var machineList: [MachineSummary] = []
    /// How often `machines()` was asked (not among `calls`: the store asks
    /// on its own when it connects).
    private(set) var machinesAsked = 0
    func machines() async throws -> [MachineSummary] {
        lock.withLock { machinesAsked += 1 }
        return machineList
    }
    /// What `updateStatus()` answers; `confirmUpdatePolicy` and
    /// `applyUpdate` change it as the daemon would.
    var update = fakeUpdateStatus()
    /// What each `applyUpdate` was given, in order.
    private(set) var applied: [(version: String?, restart: Bool, machines: [String], userVerified: Bool)] = []
    func updateStatus() async throws -> UpdateStatusView {
        try record("updateStatus")
        return update
    }
    func confirmUpdatePolicy(userVerified: Bool) async throws -> UpdateStatusView {
        try record("confirmUpdatePolicy \(userVerified)")
        if let pending = update.policy.pendingConfirmation {
            update.policy.accepted = pending
            update.policy.effective = pending
            update.policy.pendingConfirmation = nil
        }
        return update
    }
    func applyUpdate(version: String?, restart: Bool, machines: [String], userVerified: Bool) async throws -> UpdateApplyView {
        try record("applyUpdate \(version ?? "latest") \(machines.joined(separator: ","))")
        lock.withLock { applied.append((version, restart, machines, userVerified)) }
        let target = version ?? update.latestVersion ?? update.currentVersion
        update.phase = "swapped"
        update.phaseVersion = target
        update.restartPending = true
        return UpdateApplyView(version: target, phase: "swapped", restartRequired: !restart, stagedAppPath: nil,
                               notes: machines.map { "\($0): requested" })
    }
    /// The machine the last `spawnSession` was given.
    var spawnedOn: String??
    func spawnSession(committee: String, profile: String?, runtime: String?, cwd: String, alias: String?, prompt: String?, machine: String?) async throws -> SpawnedSession {
        spawnedOn = .some(machine)
        throw CoreError.Invalid(message: "local core")
    }
    func updateEndpoint(at: String) throws -> Bool {
        guard remote else { return false }
        defer { endpoint = at }
        return endpoint != at
    }
    func restartConnection() {}
    // A `TerminalStream` is the Rust core's own: the fake records the
    // open and refuses it, as a daemon that cannot reach the machine would.
    func openWatch(sessionId: String, listener: TerminalListener) throws -> TerminalStream {
        try record("openWatch \(sessionId)")
        throw CoreError.Failed(message: "machine unreachable")
    }
    func openAttach(sessionId: String, rows: UInt16, cols: UInt16, listener: TerminalListener, userVerified: Bool) throws -> TerminalStream {
        try record("openAttach \(sessionId) verified=\(userVerified)")
        throw CoreError.Failed(message: "machine unreachable")
    }
    func deskApproveBatch(items: [DeskBatchItemInput], note: String?, userVerified: Bool) async throws -> [DeskBatchResultView] {
        try record("approve batch \(items.map { "\($0.committee)#\($0.seq)" }.joined(separator: ","))")
        return items.map { DeskBatchResultView(committee: $0.committee, seq: $0.seq, outcome: nil, error: nil) }
    }

    func approve(id: String, decision: ApprovalDecision, userVerified: Bool) async throws {
        try record("approve \(id) \(decision)")
    }
    func approveSession(label: String, decision: ApprovalDecision, userVerified: Bool) async throws {
        try record("approve-session \(label) \(decision)")
    }
    func resumeSession(label: String) async throws {
        try record("resume \(label)")
    }
    func attachTerminal(label: String) throws -> TerminalCommand {
        try record("attach \(label)")
        return TerminalCommand(argv: ["senate", "attach", label], cwd: nil, shellLine: "", appleScript: "")
    }
    func attachTerminalForSession(sessionId: String) -> TerminalCommand {
        try? record("attach-session \(sessionId)")
        return TerminalCommand(argv: ["senate", "attach", "--session=\(sessionId)"],
                               cwd: nil, shellLine: "", appleScript: "")
    }
    func close(committee: String, thread: UInt64) async throws {
        try record("close \(committee) \(thread)")
    }
    func markRead(committee: String, thread: UInt64, seen: UInt64) async throws {
        try record("read \(committee) \(thread) \(seen)")
    }
    func reconnect() throws { try record("reconnect") }
    func refresh() throws { try record("refresh") }
    /// The archived committees; Unarchive takes one off.
    var archived: [String] = []
    func stats(from: String, to: String, tz: String) async throws -> StatsReport {
        try record("stats \(from) \(to) \(tz)")
        var hours = Array(repeating: UInt64(0), count: 24)
        hours[14] = 15
        return StatsReport(
            days: [StatsDay(
                date: to, sessions: 2, sessionsStarted: 1, activeSecs: 2340, prompts: 5,
                agentTurns: 6, toolCalls: 12, commands: 4, edits: 5, mcpCalls: 2,
                messages: 5, threadsOpened: 2, threadsClosed: 1, threadsTaken: 0,
                threadsAnswered: 1, approvalsDecided: 1
            )],
            hours: hours, currentStreak: 1, longestStreak: 1,
            topCommittees: [StatsRank(name: "refund-v2", count: 2340)],
            topRepos: [StatsRank(name: "refund-service", count: 2340)],
            indexing: false, indexed: nil, total: nil,
            notes: ["Fixture uses recorded activity."]
        )
    }
    func archivedCommittees() async throws -> [String] {
        try record("archived")
        return lock.withLock { archived }
    }
    func sessionDrop(sessionId: String, name: String, bytes: Data) async throws -> String {
        try record("drop \(sessionId) \(name) \(bytes.count)")
        return "/tmp/senate-fake/drops/fixture/\(name)"
    }
    /// What `sessionReadFileBytes` and `sessionFetchFile` serve, by remote
    /// path; anything else is refused as the daemon would.
    var remoteFiles: [String: Data] {
        get { lock.withLock { _remoteFiles } }
        set { lock.withLock { _remoteFiles = newValue } }
    }
    private var _remoteFiles: [String: Data] = [:]
    func sessionDropPath(sessionId: String, localPath: String, fromTerminal: Bool,
                         listener: (any TransferListener)?) async throws -> String {
        let name = (localPath as NSString).lastPathComponent
        try record("dropPath \(sessionId) \(name) terminal=\(fromTerminal)")
        listener?.onProgress(transferredBytes: 0, totalBytes: 10)
        listener?.onProgress(transferredBytes: 10, totalBytes: 10)
        return "/tmp/senate-fake/drops/\(sessionId)/d1/\(name)"
    }
    func sessionDropTerminalBytes(sessionId: String, name: String, bytes: Data,
                                  listener: (any TransferListener)?) async throws -> String {
        try record("dropTerminal \(sessionId) \(name) \(bytes.count)")
        listener?.onProgress(transferredBytes: UInt64(bytes.count), totalBytes: UInt64(bytes.count))
        return "/tmp/senate-fake/drops/\(sessionId)/d2/\(name)"
    }
    func sessionFetchFile(sessionId: String, remotePath: String, destinationDir: String,
                          listener: (any TransferListener)?) async throws -> FetchedSessionFile {
        try record("fetch \(sessionId) \(remotePath)")
        guard let data = remoteFiles[remotePath] else {
            throw CoreError.Failed(message: "only the session's own drops and workspace files can be read")
        }
        let name = (remotePath as NSString).lastPathComponent
        let local = URL(fileURLWithPath: destinationDir).appendingPathComponent(name)
        try data.write(to: local)
        listener?.onProgress(transferredBytes: UInt64(data.count), totalBytes: UInt64(data.count))
        return FetchedSessionFile(localPath: local.path, name: name, size: UInt64(data.count))
    }
    func sessionReadFileBytes(sessionId: String, remotePath: String, maxBytes: UInt64) async throws -> Data {
        try record("read \(sessionId) \(remotePath) \(maxBytes)")
        guard let data = remoteFiles[remotePath], UInt64(data.count) <= maxBytes else {
            throw CoreError.Failed(message: "only the session's own drops and workspace files can be read")
        }
        return data
    }
    func unarchiveCommittee(committee: String) async throws {
        try record("unarchive:\(committee)")
        lock.withLock { archived.removeAll { $0 == committee } }
    }
    private var hiddenPrivate = false
    func setHidePrivate(hide: Bool) { lock.withLock { hiddenPrivate = hide } }
    func hidePrivate() -> Bool { lock.withLock { hiddenPrivate } }
    func openCommittee(committee: String, `private`: Bool) async throws {
        try record("open:\(committee):\(`private`)")
    }
    func committeeVisibility(committee: String) async throws -> PrivateCommitteeInfo {
        try record("visibility:\(committee)")
        return PrivateCommitteeInfo(committee: committee, private: false, owner: nil, members: [])
    }
    func makeCommitteePrivate(committee: String) async throws -> PrivateCommitteeInfo {
        try record("make_private:\(committee)")
        return PrivateCommitteeInfo(committee: committee, private: true, owner: "alice", members: ["alice"])
    }
    func makeCommitteePublic(committee: String, userVerified: Bool) async throws -> PrivateCommitteeInfo {
        try record("make_public:\(committee):\(userVerified)")
        return PrivateCommitteeInfo(committee: committee, private: false, owner: "alice", members: [])
    }
    func addPrivateMember(committee: String, member: String, userVerified: Bool) async throws -> PrivateCommitteeInfo {
        try record("add_private_member:\(committee):\(member):\(userVerified)")
        return PrivateCommitteeInfo(committee: committee, private: true, owner: "alice", members: ["alice", member])
    }
    func removePrivateMember(committee: String, member: String) async throws -> PrivateCommitteeInfo {
        try record("remove_private_member:\(committee):\(member)")
        return PrivateCommitteeInfo(committee: committee, private: true, owner: "alice", members: ["alice"])
    }
    func unseatSenator(committee: String, senator: String, userVerified: Bool) async throws {
        try record("unseat:\(committee):\(senator):\(userVerified)")
    }
    func reply(committee: String, thread: UInt64, body: String) async throws {
        await hold()
        try record("reply \(committee) \(thread) \(body)")
    }
    func restoreSession(label: String) async throws { try record("restore \(label)") }
    /// History: 12 ended sessions, three committees, newest first.
    var historyRows: [HistoryRow] = (0..<12).map(FakeCore.pastRow)
    static func pastRow(_ i: Int) -> HistoryRow {
        let started = Date(timeIntervalSinceNow: Double(-3600 * (i + 2)))
        let last = Date(timeIntervalSinceNow: Double(-3600 * (i + 1)))
        let runtime = i % 2 == 0 ? "claude" : "codex"
        return HistoryRow(sessionId: "past-\(i)", name: "past-\(i)", label: "c\(i % 3)::past-\(i)",
                          committee: "c\(i % 3)", runtime: runtime, model: nil, dir: "/tmp", branch: nil,
                          title: "Title \(i)", startedAt: started, lastActivity: last,
                          readable: i != 5, restorable: i != 5, itemCount: 4)
    }
    /// Searches answered as partial (indexing) this many times first.
    var indexingFor = 0
    func history(committee: String?, before: String?, limit: UInt32) async throws -> HistoryPage {
        try record("history \(committee ?? "-") \(before ?? "-")")
        let rows = historyRows.filter { committee == nil || $0.committee == committee }
        let from = Int(before ?? "0") ?? 0
        let page = Array(rows.dropFirst(from).prefix(Int(limit)))
        return HistoryPage(rows: page, next: from + page.count < rows.count ? String(from + page.count) : nil)
    }
    func searchSessions(query: String, committee: String?, cursor: String?, limit: UInt32) async throws -> SearchPage {
        try record("search \(query)")
        let hits = [SearchHit(sessionId: "past-3", seq: 2, kind: .reply, snippet: "about \(query) here", at: Date(), live: false)]
        if indexingFor > 0 {
            indexingFor -= 1
            return SearchPage(hits: [], next: nil, indexing: true, indexed: 3, total: 10)
        }
        return SearchPage(hits: hits, next: nil, indexing: false, indexed: nil, total: nil)
    }
    func forgetSession(sessionId: String) async throws {
        try record("forget \(sessionId)")
        historyRows.removeAll { $0.sessionId == sessionId }
    }
    var secretary = SecretaryView(committee: "office", alias: "secretary", senator: nil, state: .notRecorded, action: nil)
    func defaultSecretary() async throws -> SecretaryView { secretary }
    /// Grants issued so far (each gets the next id: `fake`, `fake-2`, …).
    var observeIssued = 0
    func observeGrant(name: String, topology: Bool) async throws -> ObserveGrant {
        try record("observe grant \(name)\(topology ? " topology" : "")")
        observeIssued += 1
        let id = observeIssued == 1 ? "fake" : "fake-\(observeIssued)"
        observeGrantList.append(ObserveGrantInfo(id: id, name: name, expiresAt: "2099-01-01T00:00:00Z"))
        return ObserveGrant(url: "http://127.0.0.1:1", token: "obs1_\(id)", id: id, expiresAt: "2099-01-01T00:00:00Z")
    }
    /// Profile cards written, as sent.
    var cards: [String] = []
    func setProfileCard(document: String) async throws {
        try record("card \(document)")
        cards.append(document)
    }

    func setAlias(senator: String, alias: String, committee: String?) async throws {
        try record("alias \(senator)=\(alias)@\(committee ?? "-")")
    }
    func ensureSecretary(userVerified: Bool) async throws -> SecretaryView {
        try record("ensure secretary")
        secretary.state = .running
        secretary.senator = "claude-secretary"
        secretary.action = "started"
        return secretary
    }
    func senateHome() -> String { "/tmp/fake-senate" }
    func snapshot() -> AppState { .placeholder }
    func start(listener: CoreListener) throws {
        try record("start")
        self.listener = listener
    }
    func stopSession(label: String) async throws {
        try record("stop \(label)")
        await hold()
    }
    func take(committee: String, thread: UInt64) async throws {
        try record("take \(committee) \(thread)")
    }
    func accept(committee: String, thread: UInt64) async throws {
        try record("accept \(committee) \(thread)")
    }
    /// Threads the daemon cannot read (deleted, or not the person's).
    var missingThreads: Set<UInt64> = []
    func thread(committee: String, thread: UInt64) async throws -> ThreadView {
        try record("thread \(committee) \(thread)")
        if missingThreads.contains(thread) { throw CoreError.Failed(message: "no thread \(thread)") }
        return threadView ?? ThreadView(committee: committee, root: thread, title: "", state: nil, stateLabel: nil, kindLabel: "", phase: nil, artifacts: [], nextOwner: nil, awaitingAcceptance: false, events: [])
    }
    func threadPeek(committee: String, thread: UInt64) async throws -> ThreadView {
        try record("peek \(committee) \(thread)")
        if missingThreads.contains(thread) { throw CoreError.Failed(message: "no thread \(thread)") }
        return threadView ?? ThreadView(committee: committee, root: thread, title: "", state: nil, stateLabel: nil, kindLabel: "", phase: nil, artifacts: [], nextOwner: nil, awaitingAcceptance: false, events: [])
    }
    var observeGrantList: [ObserveGrantInfo] = []
    func observeEndpoint() async throws -> ObserveEndpoint {
        try record("observe endpoint")
        return ObserveEndpoint(id: "this-mac", url: "http://127.0.0.1:1")
    }
    func observeGrants() async throws -> [ObserveGrantInfo] {
        try record("observe grants")
        return observeGrantList
    }
    func observeRevoke(id: String) async throws {
        try record("observe revoke \(id)")
        observeGrantList.removeAll { $0.id == id }
    }
    var committeeThreadRows: [CommitteeThread] = []
    private var activityListeners: [UInt64: ActivityListener] = [:]
    private var nextActivityWatch: UInt64 = 1

    func committeeThreads(committee: String, includeArchived: Bool, limit: UInt32?, cursor: String?) async throws -> CommitteeThreadPage {
        try record("committee-threads \(committee)")
        let before = cursor.flatMap(UInt64.init) ?? UInt64.max
        let rows = committeeThreadRows.filter {
            $0.committee == committee && $0.lastSeq < before && (includeArchived || $0.state != "archived")
        }.sorted { $0.lastSeq > $1.lastSeq }
        let page = Array(rows.prefix(max(1, Int(limit ?? 40))))
        return CommitteeThreadPage(
            rows: page, nextCursor: rows.count > page.count ? page.last.map { String($0.lastSeq) } : nil)
    }

    func watchActivity(committees: [String]?, after: [String: UInt64], listener: ActivityListener) throws -> UInt64 {
        try record("watch-activity")
        return lock.withLock {
            let id = nextActivityWatch
            nextActivityWatch += 1
            activityListeners[id] = listener
            return id
        }
    }

    func stopActivity(id: UInt64) {
        lock.withLock {
            _calls.append("unwatch-activity \(id)")
            activityListeners.removeValue(forKey: id)
        }
    }

    func pushActivity(_ batch: ActivityBatch) {
        let listeners = lock.withLock { Array(activityListeners.values) }
        for listener in listeners {
            listener.onBatch(batch: batch)
        }
    }

    /// What `timeline` returns, by session id.
    var timelines: [String: TimelinePage] = [:]
    /// The listener of the session watched last.
    var timelineListener: TimelineListener?

    func timeline(sessionId: String, before: UInt64?, limit: UInt32?) async throws -> TimelinePage {
        try record("timeline \(sessionId) \(before.map(String.init) ?? "tail")")
        return timelines[sessionId] ?? TimelinePage(
            sessionId: sessionId, available: false, unavailable: "none", items: [], hasOlder: false,
            firstSeq: nil, lastSeq: nil, working: false)
    }
    func watchTimeline(sessionId: String, after: UInt64, listener: TimelineListener) throws {
        try record("watch \(sessionId) \(after)")
        timelineListener = listener
    }
    func stopTimeline(sessionId: String) {
        lock.withLock { _calls.append("unwatch \(sessionId)") }
    }
    /// What `say` answers: the log's committee and seq for the note.
    var nextSent = SentNote(committee: "refund-v2", seq: 300)
    var sayError: CoreError?
    func say(sessionId: String, body: String) async throws -> SentNote {
        try record("say \(sessionId) \(body)")
        if let sayError { throw sayError }
        return nextSent
    }
    func pauseSession(label: String) async throws {
        try record("pause \(label)")
        await hold()
    }

    /// This machine's Observe installation id; `nil`: no Observe here.
    var installationId: String? = "this-mac"
    func observeInstallationId() async throws -> String {
        try record("observe-identity")
        guard let installationId else { throw CoreError.Failed(message: "Observe requires a machine-hosted Senate") }
        return installationId
    }
    /// Observe seat selectors, by `committee::selector`, and the senators
    /// they mean.
    var seats: [String: String] = [:]
    func observeSeatIdentity(id: String, committee: String) async throws -> String? {
        try record("observe-seat \(committee) \(id)")
        return seats["\(committee)::\(id)"]
    }
    /// Observe History ids (`obs-…`) and the local sessions they mean.
    var historyIds: [String: String] = [:]
    func observeHistorySession(id: String) async throws -> String? {
        try record("observe-history \(id)")
        return historyIds[id]
    }

    func watchTerminal() -> TerminalCommand {
        TerminalCommand(argv: [], cwd: nil, shellLine: "", appleScript: "")
    }

    var conferences: [String: ConferenceDetailView] = [:]

    func conferenceDetail(id: String) async throws -> ConferenceDetailView {
        try record("conference-detail \(id)")
        guard let detail = conferences[id] else {
            throw CoreError.Failed(message: "no conference \(id)")
        }
        return detail
    }

    func startConference(id: String) async throws -> ConferenceSummaryView {
        try record("conference-start \(id)")
        guard var detail = conferences[id] else {
            throw CoreError.Failed(message: "no conference \(id)")
        }
        detail.summary.state = "in_session"
        detail.summary.stateLabel = "In Session"
        conferences[id] = detail
        return detail.summary
    }

    func postConferenceMessage(id: String, body: String) async throws -> ConferenceDetailView {
        try record("conference-post \(id) \(body)")
        guard var detail = conferences[id] else {
            throw CoreError.Failed(message: "no conference \(id)")
        }
        let seq = UInt64(detail.events.count + 1)
        detail.events.append(ThreadEvent(
            seq: seq, kind: "note", kindLabel: "Note", by: "[senator::alice]", via: nil,
            to: [], body: body, at: Date(), mine: true, status: nil,
            executionAuthBadge: nil, executionAuthMode: nil))
        conferences[id] = detail
        return detail
    }

    func adjournConference(id: String, summary: String, decisions: [String]) async throws -> ConferenceSummaryView {
        try record("conference-adjourn \(id) \(summary)")
        guard var detail = conferences[id] else {
            throw CoreError.Failed(message: "no conference \(id)")
        }
        detail.summary.state = "adjourned"
        detail.summary.stateLabel = "Adjourned"
        detail.summary.adjournedAt = Date()
        detail.summary.report = ConferenceReportView(summary: summary, decisions: decisions, actionItems: [])
        conferences[id] = detail
        return detail.summary
    }
}

extension FakeCore {
    func proposals(committee: String, filter: ProposalFilterView) async throws -> [ProposalSummaryView] {
        try record("proposals \(committee)")
        return proposalDetails.values.filter { $0.committee == committee }.map(\.summary)
    }

    func proposalDetail(committee: String, rootSeq: UInt64) async throws -> ProposalDetailView {
        try record("proposal-detail \(committee) \(rootSeq)")
        guard let d = lock.withLock({ proposalDetails["\(committee):\(rootSeq)"] }) else {
            throw CoreError.Failed(message: "no proposal #\(rootSeq)")
        }
        return d
    }

    func resolveProposal(committee: String, rootSeq: UInt64, expectedRevision: String, approve: Bool,
                         reason: String?, userVerified: Bool) async throws -> ProposalDetailView {
        try record("resolve \(committee) \(rootSeq) \(expectedRevision) \(approve ? "approve" : "reject")"
            + (reason.map { " \($0)" } ?? ""))
        await hold()
        let key = "\(committee):\(rootSeq)"
        guard var d = lock.withLock({ proposalDetails[key] }) else {
            throw CoreError.Failed(message: "no proposal #\(rootSeq)")
        }
        guard d.state == .open, d.revision == expectedRevision else {
            throw CoreError.Stale(message: "Proposal #\(rootSeq) has a newer revision (Rev \(d.revisionCount)).")
        }
        d.state = approve ? .approved : .rejected
        d.vote = ProposalVoteView(by: "alice", approved: approve, reason: reason, revision: expectedRevision, at: .now)
        // Approving an action also writes its dispatch to the seat.
        d.dispatchSeq = approve && d.effectKind == .action ? rootSeq + 51 : nil
        let resolved = d
        lock.withLock { proposalDetails[key] = resolved }
        return resolved
    }

    func committeeGovernance(committee: String) async throws -> CommitteeGovernanceView {
        try record("governance \(committee)")
        guard let governance else { throw CoreError.Failed(message: "no governance") }
        return governance
    }

    func saveAgenda(committee: String, name: String, title: String, active: Bool, body: String,
                    userVerified: Bool) async throws {
        try record("save-agenda \(committee) \(name) \(title) \(active)")
        let agenda = AgendaView(committee: committee, name: name, title: title, active: active, body: body,
                                updatedBy: "alice", proposal: nil, seq: 900, updatedAt: .now, readOnly: false)
        governance?.agendas.removeAll { $0.name == name }
        governance?.agendas.insert(agenda, at: 0)
    }

    func runOrderNow(committee: String, name: String, matters: [String]) async throws -> UInt64 {
        try record("run-order \(committee) \(name) \(matters.joined(separator: ","))")
        return 900
    }

    func setOrderState(committee: String, name: String, action: OrderLifecycleAction, userVerified: Bool) async throws {
        try record("order-state \(committee) \(name) \(action)")
        guard let i = governance?.orders.firstIndex(where: { $0.spec.name == name }) else { return }
        governance?.orders[i].spec.state = switch action {
        case .pause: .paused
        case .resume: .active
        case .revoke: .revoked
        }
    }

    func orderPendingMatters(committee: String, name: String) async throws -> [PendingMatterItemView] {
        try record("matters \(committee) \(name)")
        return pendingMatters[name] ?? []
    }

    func dismissOrderMatter(committee: String, name: String, matter: String) async throws {
        try record("dismiss-matter \(committee) \(name) \(matter)")
        pendingMatters[name]?.removeAll { $0.matter == matter }
    }

    func issueOrderIntakeToken(committee: String, name: String, label: String?, userVerified: Bool) async throws -> String {
        try record("issue-token \(committee) \(name)")
        return "so1.01JF3ZKQ7Y8N2B5C9XK3QA.abababab"
    }
}

extension ProposalDetailView {
    nonisolated var summary: ProposalSummaryView {
        ProposalSummaryView(
            committee: committee, rootSeq: rootSeq, title: title, effectKind: effectKind, author: author,
            authorDisplay: authorDisplay, state: state, legacy: legacy, revision: revision,
            revisionShort: revisionShort, revisionCount: revisionCount, originOrder: originOrder, vote: vote,
            openedAt: createdAt, updatedAt: updatedAt)
    }
}

/// A standing order's contract, as a proposal or an order carries it.
func orderSpec(_ name: String = "nightly-audit", state: OrderStateView = .active) -> OrderSpecView {
    OrderSpecView(
        name: name, title: "Nightly refund audit",
        prompt: "Audit yesterday's refunds.\n\n1. Flag any above 1,000 EUR.\n2. Open a proposal for each pattern.",
        advisory: false, scopeLabel: "Worktree: alice-mac · refund-service", machine: "alice-mac",
        repo: "refund-service", cron: "0 3 * * *", tz: "Europe/Berlin", silentWhenGreen: true, hasIntake: true,
        intakeDispatch: .onSchedule, batchLimit: 5, maxPending: 50, state: state)
}

/// The action an action proposal hands `deployer`, as the core renders it:
/// hidden characters (a bidi override, a zero-width space) escaped.
func actionSpec(expiresAt: Date? = Date(timeIntervalSince1970: 1_893_553_445)) -> ActionSpecView {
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

/// An open proposal, read whole.
func proposalDetail(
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

/// The Governance sheet's read of refund-v2.
func governanceView(committee: String = "refund-v2") -> CommitteeGovernanceView {
    let agenda = { (c: String, name: String, title: String, active: Bool, readOnly: Bool) in
        AgendaView(committee: c, name: name, title: title, active: active, body: "\(title), in detail.",
                   updatedBy: "alice", proposal: nil, seq: 40, updatedAt: .now, readOnly: readOnly)
    }
    let order = StandingOrderView(
        committee: committee, spec: orderSpec(), revision: 2, approvedBy: "alice", proposal: 250,
        stateChangedBy: nil, updatedAt: .now, activeRun: nil, lastRunAt: .now, lastOutcome: .finding,
        nextTick: .now.addingTimeInterval(3600), pending: 3, pendingMatters: ["REF-1", "REF-2", "REF-3"],
        rejections: [OrderRejectionView(proposalSeq: 260, title: "Refund everything", rejectedBy: "alice",
                                        reason: "too broad", at: .now)])
    return CommitteeGovernanceView(
        committee: committee,
        officeAgendas: [agenda("office", "security", "Security first", true, true)],
        agendas: [agenda(committee, "q4-refunds", "Q4 refunds", true, false),
                  agenda(committee, "ledger", "Ledger", false, false)],
        orders: [order], proposals: [])
}

/// A pending intake matter.
func pendingMatter(_ key: String) -> PendingMatterItemView {
    PendingMatterItemView(matter: key, id: "\(key)-d1", body: "Refund \(key) looks off.", generation: 1,
                          receivedAt: .now, updatedAt: .now, inRun: false)
}

/// A thread waiting on alice (`forPerson`), or only on her agents.
func thread(
    _ root: UInt64,
    _ title: String,
    committee: String = "refund-v2",
    for agents: [String] = ["claude"],
    escalated: Bool = false,
    news: String? = nil,
    forPerson: Bool = true,
    toDecide: Bool? = nil
) -> InboxThread {
    InboxThread(
        committee: committee, root: root, updated: root, title: title,
        kind: "question", kindLabel: "question", state: "suspended", stateLabel: "suspended",
        from: "[senator::claude]", onBehalfOf: nil, to: agents.map { "[senator::\($0)]" },
        since: .now, owner: nil, triage: nil, triageLabel: nil, reason: nil, escalatedTo: nil,
        takeover: nil, answered: false, forPerson: forPerson, asker: "[senator::claude]", forAgents: agents, escalated: escalated, toDecide: toDecide ?? (forPerson && escalated), unread: news != nil,
        newsFrom: news.map { _ in "[senator::claude]" }, newsKind: nil, newsKindLabel: nil,
        newsLine: news, phase: nil, artifacts: [], nextOwner: nil, awaitingAcceptance: false, linkedDownstream: nil
    )
}

func agent(_ path: String, pending: UInt32 = 0, active: Bool = true) -> AgentInfo {
    AgentInfo(
        displayName: path, active: active, path: path, mention: "[senator::\(path)]", senate: "", runtime: "claude",
        sessions: 1, pending: pending, presiding: false, inbox: true
    )
}

/// Online as alice, with these threads and agents.
func online(_ inbox: [InboxThread] = [], agents: [AgentInfo] = [], docket: Bool = false) -> AppState {
    var s = AppState.placeholder
    s.online = true
    s.person = "alice"
    s.inbox = inbox
    s.agents = agents
    s.counts.threads = UInt32(inbox.count)
    s.menu.docket = docket ? "Docket: 1 awaiting the Speaker" : nil
    return s
}

/// A hosted terminal with a permission prompt that has waited `waited` seconds.
func prompting(_ name: String, tool: String = "cargo publish", waited: TimeInterval = 60) -> HostedSession {
    HostedSession(
        displayName: name, active: true, label: "refund-v2::\(name)", sessionId: "s-\(name)", mention: "[senator::\(name)]",
        committee: "refund-v2", runtime: "claude", model: nil, dir: "/work",
        running: true, startedAt: nil, attached: false, typedSecsAgo: nil,
        promptTool: tool, promptSince: Date.now.addingTimeInterval(-waited), promptAnswerable: true,
        paused: false, hostWarning: nil)
}

/// A Codex approval request received `waited` seconds ago.
func approval(_ id: String, _ summary: String, command: String? = nil, waited: TimeInterval = 30) -> ApprovalRequest {
    ApprovalRequest(
        id: id, thread: "019a-thread", kind: "command", summary: summary, command: command,
        cwd: "/work", reason: nil, files: [], receivedAt: Date.now.addingTimeInterval(-waited))
}

/// An item put to the Speaker on `committee`.
func docketEntry(_ seq: UInt64, _ body: String, committee: String = "payments") -> DocketEntry {
    DocketEntry(
        committee: committee, seq: seq, rootSeq: seq, canDecide: true, canForward: true, kindLabel: "question", by: "[senator::auditor]", body: body,
        awaiting: "addressed", why: "addressed to the Speaker", agents: [], since: .now)
}

/// The docket of the one Senate, holding these items.
func docket(_ entries: [DocketEntry]) -> [DocketSenate] {
    let committees = Dictionary(grouping: entries, by: \.committee).map {
        DocketCommittee(committee: $0.key, items: $0.value, seats: [])
    }
    return [DocketSenate(senate: "alice-desk", title: "alice-desk", speaker: nil, committees: committees)]
}

/// The one Senate, with this roster and these chairs.
func senate(roster: [RosterCommittee], chairs: [ChairLine] = []) -> SenateInfo {
    SenateInfo(
        key: "alice-desk", title: "alice-desk", senate: "alice-desk", primary: true,
        serverUrl: "http://127.0.0.1:7001", me: "[senator::alice]", speaker: nil, speakerIsYou: false, presidingAgent: nil,
        committees: [], roster: roster, chairs: chairs, children: [], uplink: nil)
}

func committee(_ name: String, chair: String? = nil, live: Bool = false, members: [(String, Bool)] = []) -> RosterCommittee {
    RosterCommittee(
        committee: name, chairId: chair, chairDisplayName: chair, chairLive: live,
        activeMembers: UInt32(members.filter(\.1).count), pending: 0,
        members: members.map { RosterMember(senatorId: $0.0, displayName: $0.0, active: $0.1,
                                               runtime: nil, sessionState: $0.1 ? "idle" : "away",
                                               statusTitle: nil, sessionId: nil) })
}

/// A session on this machine; hosted (with a prompt) when `prompt` is set.
func sessionLine(
    _ name: String, committee: String? = "refund-v2", status: SessionStatus = .idle,
    active: Bool = true, hosted: HostedSession? = nil
) -> SessionLine {
    SessionLine(
        sessionId: hosted?.sessionId ?? "s-\(name)", displayName: name, mention: "[senator::\(name)]",
        committee: committee, chair: false, runtime: "claude", model: nil, dir: "/work", branch: nil,
        title: nil, status: status, statusLabel: "\(status)", working: status == .working, unread: 0,
        lastActivity: .now, active: active, hosted: hosted, readable: true)
}

/// The sidebar's tree: these sessions under their committees.
func groups(_ sessions: [SessionLine]) -> [SessionGroup] {
    Dictionary(grouping: sessions, by: \.committee).map { committee, lines in
        SessionGroup(
            committee: committee, title: committee ?? "No committee", waiting: 0,
            status: lines.map(\.status).min { $0.rank < $1.rank }, active: lines.contains(where: \.active),
            sessions: lines)
    }
    .sorted { ($0.committee ?? "~") < ($1.committee ?? "~") }
}

extension SessionStatus {
    var rank: Int {
        switch self {
        case .needsYou: 0
        case .notResponding: 1
        case .working: 2
        case .unread: 3
        case .idle: 4
        case .hibernated: 5
        case .paused: 6
        case .stopped: 7
        }
    }
}

/// A timeline entry: what the person said, or the agent's reply.
func entry(_ seq: UInt64, _ text: String, user: Bool = false) -> TimelineEntry {
    TimelineEntry(seq: seq, at: nil, truncated: false, body: user ? .user(text: text) : .assistant(text: text))
}

/// A machine of the control plane, as `machines()` answers.
func machineSummary(
    _ name: String, controlPlane: Bool = false, here: Bool = false, online: Bool = true,
    profiles: [LaunchProfileView] = [], hardware: String? = nil, version: String = "0.34.1",
    updateCapable: Bool = false, updateAvailable: String? = nil, updatePhase: String? = nil
) -> MachineSummary {
    MachineSummary(
        name: name, isLocal: controlPlane, isHere: here, online: online, os: "macos", arch: "aarch64",
        version: version, sessionCount: 1, profiles: profiles, hardware: hardware,
        updateCapable: updateCapable, updateAvailable: updateAvailable, updatePhase: updatePhase)
}

/// An `[update]` policy, as the core reports it.
nonisolated func updateConfig(_ mode: String, remote: Bool = false) -> UpdateConfigView {
    UpdateConfigView(mode: mode, remote: remote)
}

/// `updateStatus()` of a daemon running 0.37.2 that knows of 0.38.0, whose
/// `senate.toml` asks for `auto` with `remote` a person never confirmed: in
/// force, `off`.
nonisolated func fakeUpdateStatus(current: String = "0.37.2", pending: UpdateConfigView? = updateConfig("auto", remote: true)) -> UpdateStatusView {
    UpdateStatusView(
        currentVersion: current, latestVersion: "0.38.0", updateAvailable: true,
        policy: UpdatePolicyView(
            configured: pending ?? updateConfig("off"), accepted: updateConfig("off"), effective: updateConfig("off"),
            pendingConfirmation: pending, clampReason: nil, clampDetail: nil, configError: nil, capable: true),
        phase: "available", phaseVersion: "0.38.0", phaseError: nil, restartPending: false,
        stagedAppPath: nil, highWaterVersion: nil, lastCheckedAt: nil)
}
