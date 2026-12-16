import Foundation
import Observation
import SenateCore

/// What the core says, in order, on the main actor.
nonisolated enum CoreEvent: Sendable {
    case state(AppState)
    case approval(ApprovalRequest)
    case person(PersonNote)
    case prompt(HostedSession)
}

/// The core's listener: its calls arrive on the core's threads and go on
/// as a stream. Snapshots newest-only: while one waits for the main actor,
/// a newer one replaces it ([`Latest`]), so a busy main actor never works
/// through a backlog of stale full states.
nonisolated final class CoreEvents: CoreListener {
    private let continuation: AsyncStream<CoreEvent>.Continuation
    private let latest = Latest<AppState>()

    init(_ continuation: AsyncStream<CoreEvent>.Continuation) {
        self.continuation = continuation
    }

    /// The event to act on for `event`: a state is the newest one given.
    func newest(_ event: CoreEvent) -> CoreEvent {
        guard case let .state(state) = event else { return event }
        return .state(latest.take() ?? state)
    }

    func onState(state: AppState) {
        if latest.put(state) { continuation.yield(.state(state)) }
    }
    func onApprovalRequested(approval: ApprovalRequest) { continuation.yield(.approval(approval)) }
    func onForPerson(note: PersonNote) { continuation.yield(.person(note)) }
    func onPromptWaiting(session: HostedSession) { continuation.yield(.prompt(session)) }
}

/// The paired Mac the app shows: its core, the latest state, and the
/// actions, each worded for the person when it fails. A Speaker-level act
/// asks for Face ID or Touch ID first and goes to the Mac marked verified.
@Observable
final class CoreStore {
    typealias MakeCore = (Machine) throws -> any AppCoreProtocol
    typealias VerifyUser = (String) async throws -> Void

    private(set) var state: AppState?
    private(set) var machine: Machine?
    /// The last action's failure, until shown.
    var banner: String?
    /// An action running, by what it is about (a button shows progress).
    private(set) var busy: Set<String> = []
    /// Notes sent to each session from the composer, until its transcript
    /// carries them: shown as pending bubbles at its foot.
    private(set) var sentNotes: [String: [SentLocal]] = [:]

    /// Whether inactive committees, stopped sessions, and adjourned conferences are shown.
    var showInactive: Bool {
        didSet { defaults.set(showInactive, forKey: Self.showInactiveKey) }
    }
    private static let showInactiveKey = "showInactive"

    /// Per-device demo/privacy mode: hides all private committees from UI,
    /// counts, and notifications on this iPhone/iPad (independent of Mac).
    var hidePrivate: Bool {
        didSet {
            defaults.set(hidePrivate, forKey: Self.hidePrivateKey)
            core?.setHidePrivate(hide: hidePrivate)
        }
    }
    private static let hidePrivateKey = "hidePrivateCommittees"

    // MARK: Default Secretary
    private(set) var secretary: SecretaryView?
    private(set) var secretaryStarting = false
    private(set) var secretaryError: String?
    var secretaryDraft = ""
    @ObservationIgnored private var secretarySeat = ""
    /// The machines of the Mac's control plane, as last read
    /// (`core.machines()`): the control plane first, then its compute
    /// nodes. Empty until read, or when the Mac cannot say.
    private(set) var clusterMachines: [MachineSummary] = []
    @ObservationIgnored private var clusterSeat = ""

    @ObservationIgnored private(set) var core: (any AppCoreProtocol)?
    /// The address the core reaches the Mac at now (`address:port`): one of
    /// the Mac's candidates ([`Machine.candidates`]).
    @ObservationIgnored private(set) var endpoint: String?
    /// Counts network path changes ([`networkChanged`]).
    private(set) var pathGeneration = 0
    /// The path generation the LAN address was last moved to on, so a LAN
    /// that does not reach the Mac is not tried again until the network
    /// changes ([`Rediscovery`]).
    @ObservationIgnored var lanTried: Int?
    @ObservationIgnored private var events: Task<Void, Never>?
    @ObservationIgnored private let makeCore: MakeCore
    @ObservationIgnored private let verifyUser: VerifyUser
    @ObservationIgnored private let defaults: UserDefaults
    @ObservationIgnored let notifier: Notifier?

    init(
        makeCore: @escaping MakeCore = CoreStore.remoteCore,
        verifyUser: @escaping VerifyUser = { try await BiometricAuth.verify(reason: $0) },
        notifier: Notifier? = Notifier(),
        defaults: UserDefaults = .standard
    ) {
        self.makeCore = makeCore
        self.verifyUser = verifyUser
        self.notifier = notifier
        self.defaults = defaults
        self.showInactive = defaults.bool(forKey: Self.showInactiveKey)
        self.hidePrivate = defaults.bool(forKey: Self.hidePrivateKey)
    }

    nonisolated static func remoteCore(_ machine: Machine) throws -> any AppCoreProtocol {
        try AppCore.newRemote(config: machine.config, language: Locale.preferredLanguages.first)
    }

    var online: Bool { state?.online ?? false }
    /// The grant: what the device may do on this Mac.
    var canRead: Bool { machine?.scopes.appRead ?? false }
    var canControl: Bool { machine?.scopes.appControl ?? false }
    var canSpeak: Bool { machine?.scopes.appSpeaker ?? false }
    var canWatch: Bool { machine?.scopes.watch ?? false }
    var canAttach: Bool { machine?.scopes.attach ?? false }

    /// The committee hosting the default secretary (`office` by default), hidden from Committees.
    var secretaryCommittee: String { secretary?.committee ?? "office" }
    var secretaryAlias: String { secretary?.alias ?? "secretary" }

    /// The secretary's active session on the paired Mac, if seated.
    var secretarySession: SessionLine? {
        guard let state else { return nil }
        return secretaryLine(in: state)
    }

    private func secretaryLine(in state: AppState) -> SessionLine? {
        guard secretary?.state != .elsewhere else { return nil }
        let committee = secretaryCommittee
        let alias = secretaryAlias
        for group in state.groups where group.committee == committee {
            if let line = group.sessions.first(where: { line in
                (secretary?.senator.map { line.mention.contains($0) } ?? false)
                    || line.shortName == alias
                    || line.displayName == alias
            }) {
                return line
            }
        }
        return nil
    }

    // MARK: Connection

    /// Show `machine`: a core of its own, connecting at once. Re-pairing the
    /// same Mac (`hostPin` unchanged) issues a new device ID, certificate or
    /// grant scopes and must reconnect immediately; non-credential metadata
    /// updates (`name`, `lanAt`) refresh in place.
    func connect(_ machine: Machine) {
        if let current = self.machine, core != nil,
           current.id == machine.id, current.deviceId == machine.deviceId,
           current.scopes == machine.scopes, current.cert == machine.cert, current.key == machine.key {
            self.machine = machine
            return
        }
        disconnect()
        self.machine = machine
        do {
            let core = try makeCore(machine)
            core.setHidePrivate(hide: hidePrivate)
            let (stream, continuation) = AsyncStream<CoreEvent>.makeStream()
            let listener = CoreEvents(continuation)
            try core.start(listener: listener)
            self.core = core
            endpoint = machine.config.at
            lanTried = nil
            // The first state follows within a moment.
            state = nil
            events = Task { [weak self] in
                for await event in stream {
                    self?.receive(listener.newest(event))
                }
            }
        } catch {
            banner = describe(error)
        }
    }

    /// Let go of the Mac: the core's connections end with it.
    func disconnect() {
        events?.cancel()
        events = nil
        core = nil
        endpoint = nil
        state = nil
        machine = nil
        busy = []
        sentNotes = [:]
        secretary = nil
        secretaryStarting = false
        secretaryError = nil
        secretarySeat = ""
        clusterMachines = []
        clusterSeat = ""
    }

    /// Back in front from the background: the connection may have died
    /// without a word while the app was suspended; make it again and read
    /// everything afresh. (Not after a Face ID sheet, Control Center or a
    /// banner: those leave the app inactive, not in the background.)
    func foreground() {
        core?.restartConnection()
    }

    /// The device's network path changed (Wi‑Fi ↔ cellular, a VPN): the
    /// connection over the old one may be dead; make it again now, and let
    /// the Mac's addresses be tried afresh on the new network.
    func networkChanged() {
        pathGeneration += 1
        lanTried = nil
        core?.restartConnection()
    }

    /// Reach the Mac at `at`, another of its addresses, from now on.
    @discardableResult
    func moved(to at: String) -> Bool {
        guard let core, (try? core.updateEndpoint(at: at)) == true else { return false }
        endpoint = at
        return true
    }

    private func receive(_ event: CoreEvent) {
        switch event {
        case let .state(s):
            // Names may have changed: mentions are split afresh.
            Mentions.shared.update()
            state = s
            let seat = secretaryLine(in: s).map { "\($0.sessionId) \($0.status)" } ?? "none"
            if s.online, seat != secretarySeat || secretary == nil {
                secretarySeat = seat
                Task { await refreshSecretary() }
            }
            // The machines read again on connecting and when the sessions
            // (and the machines they run on) come or go.
            let cluster = s.online ? Self.clusterSignature(s) : "offline"
            if cluster != clusterSeat {
                clusterSeat = cluster
                if s.online { Task { await refreshMachines() } }
            }
            notifier?.setBadge(Int(s.inboxFeed.counts.needsMe))
        case let .approval(a): notifier?.approval(a)
        case let .person(note): notifier?.person(note)
        case let .prompt(session): notifier?.prompt(session)
        }
    }

    // MARK: Sent notes

    /// A note went to `sessionId`: pending at its foot until it lands, then
    /// queued when it has not after a while.
    func noteSent(_ note: SentNote, text: String, to sessionId: String, at: Date = Date()) {
        sentNotes[sessionId, default: []].append(SentLocal(committee: note.committee, seq: note.seq, text: text, at: at))
        Task { [weak self] in
            try? await Task.sleep(for: .seconds(21))
            // Read again: a note still pending now says it is queued.
            if let notes = self?.sentNotes[sessionId] { self?.sentNotes[sessionId] = notes }
        }
    }

    /// The notes sent to `sessionId` its transcript `items` does not carry
    /// yet; those it carries are forgotten (on the next turn, not during
    /// the view update that asked).
    func unconfirmed(_ sessionId: String, in items: [TimelineEntry]) -> [SentLocal] {
        guard let notes = sentNotes[sessionId], !notes.isEmpty else { return [] }
        let left = SentLocal.unconfirmed(notes, in: items)
        if left.count != notes.count {
            Task { @MainActor in self.sentNotes[sessionId] = left.isEmpty ? nil : left }
        }
        return left
    }

    // MARK: Secretary

    func refreshSecretary() async {
        guard let core, online else { return }
        if let read = try? await core.defaultSecretary() {
            secretary = read
        }
    }

    // MARK: Private Committees

    func isPrivate(_ committee: String) -> Bool {
        state?.privateCommittees.contains(where: { $0.committee == committee && $0.private }) == true
            || state?.groups.first(where: { $0.committee == committee })?.isPrivate == true
            || state?.senates.first?.roster.first(where: { $0.committee == committee })?.isPrivate == true
    }

    func privateInfo(_ committee: String) -> PrivateCommitteeInfo? {
        state?.privateCommittees.first(where: { $0.committee == committee })
    }

    @discardableResult
    func makeCommitteePrivate(_ committee: String) async -> Bool {
        await control("privacy:\(committee)") { core in
            _ = try await core.makeCommitteePrivate(committee: committee)
        }
    }

    @discardableResult
    func makeCommitteePublic(_ committee: String) async -> Bool {
        await speaker("privacy:\(committee)", reason: String(localized: "Make \(committee) public")) { core in
            _ = try await core.makeCommitteePublic(committee: committee, userVerified: true)
        }
    }

    @discardableResult
    func addPrivateMember(_ committee: String, member: String) async -> Bool {
        await speaker(
            "privacy-member:\(committee):\(member)",
            reason: String(localized: "Allow \(member) into \(committee)")
        ) { core in
            _ = try await core.addPrivateMember(committee: committee, member: member, userVerified: true)
        }
    }

    @discardableResult
    func removePrivateMember(_ committee: String, member: String) async -> Bool {
        await control("privacy-member:\(committee):\(member)") { core in
            _ = try await core.removePrivateMember(committee: committee, member: member)
        }
    }

    /// Ask the secretary what the person wrote: starts or resumes it first if not running,
    /// waits briefly for its session to appear, then sends the note.
    /// Starting via `ensureSecretary` requires Speaker authorization on remote iOS.
    func askSecretary() async {
        let body = secretaryDraft
        guard !body.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            banner = String(localized: "Write a message first.")
            return
        }
        guard core != nil else {
            banner = String(localized: "Not connected to a Mac.")
            return
        }
        secretaryError = nil
        if secretary?.state != .running || secretarySession == nil {
            secretaryStarting = true
            defer { secretaryStarting = false }
            if let hosted = secretarySession?.hosted, hosted.paused || hosted.hibernated {
                let ok = await control("secretary") { try await $0.resumeSession(label: hosted.label) }
                if !ok {
                    await refreshSecretary()
                    return
                }
            } else {
                var started: SecretaryView?
                let ok = await speaker("secretary", reason: String(localized: "Start your secretary")) { core in
                    started = try await core.ensureSecretary(userVerified: true)
                }
                if let started { secretary = started }
                if !ok {
                    secretaryError = banner
                    await refreshSecretary()
                    return
                }
            }
            for _ in 0..<150 where secretarySession == nil {
                try? await Task.sleep(for: .milliseconds(100))
            }
        }
        guard let line = secretarySession else {
            secretaryError = String(localized: "Your secretary started, but its session hasn't appeared here yet. Try again in a moment.")
            return
        }
        var sent: SentNote?
        let ok = await control("say:\(line.sessionId)") { core in
            sent = try await core.say(sessionId: line.sessionId, body: body)
        }
        if ok, let sent { noteSent(sent, text: body, to: line.sessionId) }
        if ok {
            secretaryDraft = ""
            await refreshSecretary()
        }
    }

    /// Bring back a secretary stopped on purpose.
    func restoreSecretary() async {
        secretaryError = nil
        if let hosted = secretarySession?.hosted {
            await control("session:\(hosted.label)") { try await $0.restoreSession(label: hosted.label) }
        } else {
            let label = "\(secretaryCommittee)::\(secretaryAlias)"
            await control("session:\(label)") { try await $0.restoreSession(label: label) }
        }
        await refreshSecretary()
    }

    // MARK: Actions

    /// Run `op` on the core; a failure goes to the banner. `key` marks it
    /// busy meanwhile.
    @discardableResult
    func perform(_ key: String = "", _ op: (any AppCoreProtocol) async throws -> Void) async -> Bool {
        guard let core else {
            banner = String(localized: "Not connected to a Mac.")
            return false
        }
        busy.insert(key)
        defer { busy.remove(key) }
        do {
            try await op(core)
            return true
        } catch {
            banner = describe(error)
            return false
        }
    }

    /// A write as the person, which the device's grant must cover.
    @discardableResult
    func control(_ key: String = "", _ op: (any AppCoreProtocol) async throws -> Void) async -> Bool {
        guard canControl else {
            banner = String(localized: "This device may only read on this Mac. Pair it again with --ios to write.")
            return false
        }
        return await perform(key, op)
    }

    /// A Speaker-level act: the Speaker grant, then Face ID or Touch ID
    /// for `reason`, then `op` with the person verified.
    @discardableResult
    func speaker(_ key: String = "", reason: String, _ op: (any AppCoreProtocol) async throws -> Void) async -> Bool {
        guard canSpeak else {
            banner = String(localized: "This device has no Speaker grant on this Mac. Pair it again with --app-speaker.")
            return false
        }
        do {
            try await verifyUser(reason)
        } catch {
            banner = describe(error)
            return false
        }
        return await perform(key, op)
    }

    /// A read whose result the caller shows itself; errors are thrown, not
    /// put in the banner.
    func read<T>(_ op: (any AppCoreProtocol) async throws -> T) async throws -> T {
        guard let core else { throw CoreError.Invalid(message: String(localized: "Not connected to a Mac.")) }
        return try await op(core)
    }

    /// A write the grant must cover, its result and errors the caller's.
    func controlCall<T>(_ key: String, _ op: (any AppCoreProtocol) async throws -> T) async throws -> T {
        guard canControl else {
            throw CoreError.Invalid(message: String(localized: "This device may only read on this Mac. Pair it again with --ios to write."))
        }
        busy.insert(key)
        defer { busy.remove(key) }
        return try await read(op)
    }

    /// A Speaker-level act (the grant, then Face ID or Touch ID for
    /// `reason`) whose result and errors are the caller's: a proposal's
    /// vote, an agenda, an order's state or intake token. `op` is called
    /// with the person verified.
    func speakerCall<T>(_ key: String, reason: String, _ op: (any AppCoreProtocol) async throws -> T) async throws -> T {
        guard canSpeak else {
            throw CoreError.Invalid(message: String(localized: "This device has no Speaker grant on this Mac. Pair it again with --app-speaker."))
        }
        try await verifyUser(reason)
        busy.insert(key)
        defer { busy.remove(key) }
        return try await read(op)
    }

    /// Confirm a terminal attach on this device (Face ID / Touch ID), so
    /// the Mac attaches at once as it would for its own person. Needs the
    /// attach and Speaker grants; without them, or when the person
    /// declines, the attach goes ahead unconfirmed and the Mac asks there.
    func verifyAttach() async -> Bool {
        guard canAttach, canSpeak else { return false }
        do {
            try await verifyUser(String(localized: "Attach to this terminal on the Mac"))
            return true
        } catch {
            return false
        }
    }

    /// What to read again now (pull to refresh).
    func refresh() {
        try? core?.refresh()
        Task { await refreshMachines() }
    }

    // MARK: Machines

    func refreshMachines() async {
        guard let core, online else { return }
        guard let read = try? await core.machines(), self.core === core else { return }
        if read != clusterMachines { clusterMachines = read }
    }

    private static func clusterSignature(_ state: AppState) -> String {
        var count = 0
        var machines = Set<String>()
        for group in state.groups {
            count += group.sessions.count
            for line in group.sessions { machines.insert(line.machine ?? "") }
        }
        return "\(count) \(machines.sorted().joined(separator: ","))"
    }

    /// The machine of the Mac's daemon, when known.
    var hereMachineName: String? { clusterMachines.first(where: \.isHere)?.name }

    /// The machine a session's badge names: when more than one machine
    /// runs sessions, or the session names its own; nil otherwise.
    func machineBadge(for line: SessionLine) -> MachineSummary? {
        guard clusterMachines.count > 1 || line.machine != nil,
              let name = line.machine ?? hereMachineName else { return nil }
        return clusterMachines.first { $0.name == name }
            ?? MachineSummary(name: name, isLocal: false, isHere: false, online: true, os: "", arch: "",
                              version: "", sessionCount: 0, profiles: [])
    }

    func describe(_ error: any Error) -> String {
        if let error = error as? CoreError {
            switch error {
            case let .Invalid(message), let .Failed(message), let .Setup(message), let .Stale(message): return message
            case .NotStarted, .AlreadyStarted: return String(localized: "The connection is starting.")
            }
        }
        return error.localizedDescription
    }
}

extension SessionLine {
    /// Short display name under a committee, stripping `<committee>::` via `senate-app-core`.
    nonisolated var shortName: String {
        shortSessionName(displayName: displayName, committee: committee)
    }
}

extension AppState {
    /// Committees shown in the Committees tab/sidebar, hiding `excluding` (e.g. `office`)
    /// and optionally hiding inactive committees/sessions via `senate-app-core`.
    nonisolated func visibleGroups(excluding hiddenCommittee: String, showInactive: Bool) -> [SessionGroup] {
        visibleCommitteeGroups(
            groups: groups,
            secretaryCommittee: hiddenCommittee,
            showInactive: showInactive,
            query: nil
        )
    }

    nonisolated var activeConferences: [ConferenceSummaryView] {
        conferences.filter { $0.state != "adjourned" }
    }

    nonisolated var adjournedConferences: [ConferenceSummaryView] {
        conferences.filter { $0.state == "adjourned" }
    }
}
