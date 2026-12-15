import AppKit
import Foundation
import Observation
import SwiftUI
import SenateCore

/// What every window shares: the one Rust `AppCore` and its connection,
/// the latest `AppState`, the actions in flight, the default secretary,
/// notes sent and not yet shown, the scenes and the committees' threads.
/// One per app.
///
/// Each window has its own `CoreStore` (what it shows, its stack, its
/// conversation page); the stores read the shared state from here and
/// act through the one core. The menu bar, Settings and the notifications
/// reach a window through `show(_:)`.
@Observable
final class AppModel {
    @ObservationIgnored private let makeCore: CoreStore.MakeCore
    @ObservationIgnored private let makeRemoteCore: CoreStore.MakeRemoteCore
    @ObservationIgnored private(set) var core: (any AppCoreProtocol)?
    @ObservationIgnored private var events: Task<Void, Never>?
    @ObservationIgnored let defaults: UserDefaults
    @ObservationIgnored private let notifier = Notifier()
    @ObservationIgnored private(set) var openWindow: OpenWindowAction?
    @ObservationIgnored private(set) var openSettings: OpenSettingsAction?

    private(set) var state: AppState = .placeholder {
        didSet { stateGeneration &+= 1 }
    }
    /// Counts the states applied: what a projection of `state` is cached
    /// by (`CoreStore.sidebarGroups`), compared instead of the state.
    private(set) var stateGeneration = 0
    /// The core could not start (a bad Senate home); `connect()` retries.
    private(set) var setupError: String?
    /// Keys of rows with an action in flight, in any window.
    private(set) var busy: Set<String> = []
    /// Notes sent to a session from a composer, by session id, not yet in
    /// its conversation (`CoreStore.unconfirmed`).
    var sentNotes: [String: [SentLocal]] = [:]

    /// Show agents, sessions and committees that are no longer active
    /// (the roster's own rule, from the core). Off by default; remembered.
    var showInactive = false {
        didSet { defaults.set(showInactive, forKey: Self.showInactiveKey) }
    }
    private static let showInactiveKey = "showInactive"
    /// Demo/privacy mode (`[ui] hide_private` in `senate.toml`, mirrored in
    /// UserDefaults for immediate cold-start filtering): hides all private
    /// committees from every view, sidebar (GUI & TUI), badge, and notification.
    var hidePrivate = false {
        didSet {
            defaults.set(hidePrivate, forKey: Self.hidePrivateKey)
            core?.setHidePrivate(hide: hidePrivate)
            if hidePrivate {
                for window in windows { window.redirectAwayFromHiddenPrivate() }
            }
            if !syncingHidePrivateFromConfig, applyDock, let home = core?.senateHome() {
                let value = hidePrivate
                Task.detached {
                    guard let doc = try? loadBridgeConfig(home: home),
                          doc.exists,
                          var settings = doc.settings,
                          settings.hidePrivate != value
                    else { return }
                    settings.hidePrivate = value
                    _ = try? saveBridgeConfig(home: home, revision: doc.revision, settings: settings)
                }
            }
        }
    }
    @ObservationIgnored private var syncingHidePrivateFromConfig = false
    private static let hidePrivateKey = "hidePrivateCommittees"

    func syncHidePrivateFromConfig(_ hide: Bool) {
        guard hidePrivate != hide else { return }
        syncingHidePrivateFromConfig = true
        hidePrivate = hide
        syncingHidePrivateFromConfig = false
    }
    /// Show Senate in the Dock (a regular app with a main menu), or keep it
    /// in the menu bar only. On unless turned off; applies at once.
    var showInDock = true {
        didSet {
            if !showInDock && !showInMenuBar {
                showInMenuBar = true
            }
            defaults.set(showInDock, forKey: Dock.key)
            if applyDock { Dock.apply(showInDock: showInDock) }
        }
    }
    /// Show Senate's status item in the menu bar. On by default; cannot be off
    /// while `showInDock` is also off so the user always has an entry point.
    var showInMenuBar = true {
        didSet {
            if !showInMenuBar && !showInDock {
                showInMenuBar = true
                return
            }
            defaults.set(showInMenuBar, forKey: Self.showInMenuBarKey)
        }
    }
    static let showInMenuBarKey = "showInMenuBar"

    /// Reading & terminal text zoom factor (80%–200%, persisted across launches).
    nonisolated static let textZoomKey = "textZoom"
    nonisolated static let minTextZoom: Double = 0.8
    nonisolated static let maxTextZoom: Double = 2.0
    nonisolated static let textZoomStep: Double = 0.1
    nonisolated static let defaultTextZoom: Double = 1.0

    var textZoom: Double = 1.0 {
        didSet {
            let clamped = Self.clampTextZoom(textZoom)
            if abs(clamped - textZoom) > 0.0001 {
                textZoom = clamped
                return
            }
            defaults.set(clamped, forKey: Self.textZoomKey)
        }
    }

    var canZoomIn: Bool { textZoom < Self.maxTextZoom - 0.001 }
    var canZoomOut: Bool { textZoom > Self.minTextZoom + 0.001 }
    var isDefaultZoom: Bool { abs(textZoom - Self.defaultTextZoom) < 0.001 }

    func zoomIn() { textZoom = Self.clampTextZoom(textZoom + Self.textZoomStep) }
    func zoomOut() { textZoom = Self.clampTextZoom(textZoom - Self.textZoomStep) }
    func resetZoom() { textZoom = Self.defaultTextZoom }

    nonisolated static func clampTextZoom(_ value: Double) -> Double {
        let clamped = min(max(value, minTextZoom), maxTextZoom)
        return (clamped * 10).rounded() / 10
    }

    /// Whether changing `showInDock` changes the running app (not for the
    /// tests' models).
    @ObservationIgnored private var applyDock = false
    @ObservationIgnored private var backgroundServicesStarted = false

    /// The machine's default secretary, as last read (nil: not read yet).
    var secretary: SecretaryView?
    /// A first message on its way: the secretary started, then seated.
    var secretaryStarting = false
    /// Why it could not be started, in the daemon's words.
    var secretaryError: String?
    @ObservationIgnored private var secretarySeat = ""

    /// The paired Macs (RemoteMachineStore.swift), and which Mac the app
    /// shows.
    let machines: RemoteMachineStore
    /// The paired Mac the core reaches now; nil: this Mac.
    private(set) var remote: RemoteMachine?
    /// The app shows a paired Mac (a Mac Studio), not this one.
    var isRemote: Bool { remote != nil }
    /// The machines of the control plane the core reaches, as last read
    /// (`core.machines()`): the control plane first, then its compute
    /// nodes. Empty until read, or when the daemon cannot say.
    var clusterMachines: [MachineSummary] = []
    @ObservationIgnored private var clusterSeat = ""
    /// The daemon's update status, as last read (`core.updateStatus()`):
    /// its version, the release it knows of, its `[update]` policy and
    /// where its update stands. Nil until read, or when it cannot say.
    var updateStatus: UpdateStatusView?
    /// What the last `applyUpdate` said, for Settings to show.
    var updateApplied: UpdateApplyView?
    /// Touch ID before a Speaker-level act or an attach on a paired Mac.
    @ObservationIgnored var verifyUserAction: (String) async throws -> Void = { try await RemoteUserVerification.verify(reason: $0) }
    @ObservationIgnored private var reach: RemoteReach?

    /// The name and picture set in this app.
    let profile = LocalProfile()
    /// The installed scenes.
    let scenes: SceneLibrary
    /// The committees' threads, for every window's sidebar.
    let threads: ThreadsModel
    /// The core's one timeline watch per session, shared by the windows
    /// that show it.
    @ObservationIgnored let timelines = TimelineWatches()

    init(
        makeCore: @escaping CoreStore.MakeCore = CoreStore.realCore,
        makeRemoteCore: @escaping CoreStore.MakeRemoteCore = CoreStore.remoteCore,
        defaults: UserDefaults = .standard,
        notifications: Bool = true,
        scenes: SceneLibrary? = nil,
        machines: RemoteMachineStore? = nil
    ) {
        self.makeCore = makeCore
        self.makeRemoteCore = makeRemoteCore
        self.defaults = defaults
        // The tests' models keep their paired Macs in memory.
        self.machines = machines ?? RemoteMachineStore(
            keychain: notifications ? SystemRemoteMachineKeychain() : MemoryRemoteMachineKeychain(),
            defaults: defaults
        )
        self.scenes = scenes ?? CoreStore.defaultScenes()
        threads = ThreadsModel(defaults: defaults)
        showInactive = defaults.bool(forKey: Self.showInactiveKey)
        hidePrivate = defaults.bool(forKey: Self.hidePrivateKey)
        showInDock = Dock.showsInDock(defaults)
        let savedMenuBar = defaults.object(forKey: Self.showInMenuBarKey) == nil
            ? true : defaults.bool(forKey: Self.showInMenuBarKey)
        showInMenuBar = showInDock ? savedMenuBar : true
        let savedZoom = defaults.object(forKey: Self.textZoomKey) as? Double ?? Self.defaultTextZoom
        textZoom = Self.clampTextZoom(savedZoom)
        applyDock = notifications
        threads.app = self
        if notifications {
            notifier.handle = { [weak self] action in await self?.perform(action) }
            notifier.setUp()
        }
        connect()
    }

    /// The app's model. As the unit tests' host, the app connects to
    /// nothing and posts nothing: the tests make their own.
    static func forApp() -> AppModel {
        if ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] != nil {
            return AppModel(makeCore: { throw CoreError.Setup(message: "testing") }, notifications: false)
        }
        return AppModel(notifications: !CoreStore.headless)
    }

    deinit {
        events?.cancel()
    }

    /// The Senate home the core uses.
    var senateHome: String? { core?.senateHome() }

    // MARK: The core

    /// Make and start the core. After a setup error, tries again.
    func connect() {
        guard core == nil else { return }
        let (stream, continuation) = AsyncStream.makeStream(of: CoreEvent.self)
        let listener = CoreEvents(continuation)
        do {
            // This Mac's daemon, or the paired Mac chosen instead.
            let machine = machines.selected
            let core = try machine.map(makeRemoteCore) ?? makeCore()
            core.setHidePrivate(hide: hidePrivate)
            state = core.snapshot()
            try core.start(listener: listener)
            self.core = core
            remote = machine
            setupError = nil
            if let machine {
                let reach = RemoteReach(machine: machine, core: core, store: machines) { [weak self] in
                    self?.state.online ?? false
                }
                reach.start()
                self.reach = reach
            }
            if applyDock, machine == nil {
                let home = core.senateHome()
                Task { [weak self] in
                    let hide = await Task.detached { () -> Bool? in
                        guard let doc = try? loadBridgeConfig(home: home),
                              doc.exists
                        else { return nil }
                        return doc.settings?.hidePrivate
                    }.value
                    if let hide {
                        self?.syncHidePrivateFromConfig(hide)
                    }
                }
            }
        } catch {
            continuation.finish()
            remote = machines.selected
            setupError = describe(error)
            Log.app.error("the core could not start: \(self.setupError ?? "", privacy: .public)")
            return
        }
        // The core's callbacks, in the order it made them, on the main actor;
        // of the states, the newest when the main actor gets to one.
        events = Task { [weak self] in
            for await event in stream {
                guard let self else { return }
                self.handle(listener.newest(event))
            }
        }
    }

    /// Start over with another Senate home (Settings): the old core and its
    /// connection go, every window back to its Inbox, a new one connects.
    func restart() {
        events?.cancel()
        events = nil
        reach?.stop()
        reach = nil
        timelines.reset()
        core = nil
        remote = nil
        state = .placeholder
        clusterMachines = []
        clusterSeat = ""
        updateStatus = nil
        updateApplied = nil
        for window in windows { window.restarted() }
        connect()
    }

    /// Show a paired Mac (its id), or this Mac (nil): a core of its own,
    /// every window back to its Inbox.
    func switchMachine(to id: String?) {
        guard id != machines.selectedId || core == nil else { return }
        machines.select(id)
        restart()
    }

    /// Before a Speaker-level act: on a paired Mac that granted this Mac
    /// the Speaker's acts, Touch ID here, which that Mac takes for its own
    /// person's confirmation (true). On this Mac, or without that grant,
    /// false: the daemon asks the person as before.
    func verifyUser(_ reason: String) async throws -> Bool {
        guard let remote, remote.verifiesOnThisMac else { return false }
        try await verifyUserAction(reason)
        return true
    }

    /// Try to reach the daemon now rather than after the current wait.
    func reconnect(report: CoreStore? = nil) {
        guard let core else {
            connect()
            return
        }
        do { try core.reconnect() } catch { (report ?? front)?.actionError = describe(error) }
    }

    func refresh(report: CoreStore? = nil) {
        guard let core else { return }
        do { try core.refresh() } catch { (report ?? front)?.actionError = describe(error) }
        Task { await refreshMachines() }
    }

    /// Read the control plane's machines again (`clusterMachines`).
    func refreshMachines() async {
        guard let core, state.online else { return }
        guard let read = try? await core.machines(), self.core === core else { return }
        if read != clusterMachines { clusterMachines = read }
    }

    // MARK: Updates

    /// Read the daemon's update status again (`updateStatus`). On this
    /// Mac, its confirmed `[update]` mode is what opts the app's own
    /// release checks in (`AppUpdater.daemonMode`); a paired Mac's never
    /// does.
    func refreshUpdateStatus(updater: AppUpdater? = nil) async {
        guard let core, state.online else { return }
        guard let read = try? await core.updateStatus(), self.core === core else { return }
        if read != updateStatus { updateStatus = read }
        if !isRemote { Self.updater(updater)?.daemonMode = read.policy.effective.mode }
    }

    /// The updater a daemon policy opts in: the one given, else the app's
    /// own when it runs as the app (never a test host's).
    private static func updater(_ given: AppUpdater?) -> AppUpdater? {
        given ?? (CoreStore.isAppRun ? AppUpdater.shared : nil)
    }

    /// The person confirms the `[update]` policy `senate.toml` asks for
    /// (Touch ID here first on a paired Mac; the daemon asks on its own).
    @discardableResult
    func confirmUpdatePolicy(report: CoreStore? = nil, updater: AppUpdater? = nil) async -> Bool {
        await run("update-policy", report: report) { core in
            let status = try await core.confirmUpdatePolicy(
                userVerified: self.verifyUser(L("remote.verify.update_policy")))
            self.updateStatus = status
            if !self.isRemote { Self.updater(updater)?.daemonMode = status.policy.effective.mode }
        }
    }

    /// Install a release on the daemon's machine, then on the compute nodes
    /// `machines`, each restarting onto it once idle: the person's own act
    /// (Touch ID). `version` nil: the latest.
    @discardableResult
    func applyUpdate(version: String? = nil, machines: [String] = [], report: CoreStore? = nil) async -> Bool {
        let done = await run("update-apply", report: report) { core in
            self.updateApplied = try await core.applyUpdate(
                version: version, restart: true, machines: machines,
                userVerified: self.verifyUser(L("remote.verify.update_apply")))
        }
        await refreshUpdateStatus()
        await refreshMachines()
        return done
    }

    /// Whether an update is on its way now (Settings' buttons wait).
    var updating: Bool { busy.contains("update-apply") || busy.contains("update-policy") }

    /// This app and the daemon it shows run different versions on an
    /// install the app does not sync itself (`ManagedDaemon.Drift`); nil
    /// for a paired Mac, whose daemon is not this app's.
    func updateDrift(_ managed: ManagedDaemon = .forApp()) -> ManagedDaemon.Drift? {
        guard !isRemote, let status = updateStatus else { return nil }
        let synced = managed.isAppManaged && managed.manages(homeInUse: senateHome)
        return ManagedDaemon.drift(appVersion: managed.appVersion, daemonVersion: status.currentVersion,
                                   appManaged: synced)
    }

    func handle(_ event: CoreEvent) {
        switch event {
        case let .state(next): Perf.measure("apply", "\(next.inbox.count) threads") { apply(next) }
        case let .approval(approval): notifier.approvalRequested(approval)
        case let .person(note): notifier.forPerson(note)
        case let .prompt(session): notifier.promptWaiting(session)
        }
    }

    private func apply(_ next: AppState) {
        Mentions.shared.update()
        // An approval answered anywhere takes its banner down.
        let still = Set(next.approvals.map(\.id))
        for gone in state.approvals.map(\.id) where !still.contains(gone) {
            notifier.withdrawApproval(gone)
        }
        state = next
        if next.online { Perf.online() }
        if applyDock { Dock.badge(state.online ? waitingCount : 0) }
        for window in windows { window.stateChanged() }
        // The secretary read again when its session comes, goes or changes.
        let seat = secretaryLine(in: next).map { "\($0.sessionId) \($0.status)" } ?? "none"
        if state.online, seat != secretarySeat || secretary == nil {
            secretarySeat = seat
            Task { await refreshSecretary() }
        }
        // The machines read again on connecting and when the sessions (and
        // so the machines they run on) come or go.
        let cluster = next.online ? clusterSignature(next) : "offline"
        if cluster != clusterSeat {
            clusterSeat = cluster
            if next.online {
                Task {
                    await refreshMachines()
                    await refreshUpdateStatus()
                }
            }
        }
    }

    private func clusterSignature(_ state: AppState) -> String {
        var count = 0
        var machines = Set<String>()
        for group in state.groups {
            count += group.sessions.count
            for line in group.sessions { machines.insert(line.machine ?? "") }
        }
        return "\(count) \(machines.sorted().joined(separator: ","))"
    }

    func isBusy(_ key: String) -> Bool { busy.contains(key) }

    /// Run an action on the core, marked busy under `key` meanwhile. Its
    /// error is shown in `report`'s window (else the front one).
    @discardableResult
    func run(_ key: String, report: CoreStore? = nil, _ op: (any AppCoreProtocol) async throws -> Void) async -> Bool {
        guard let core else { return false }
        busy.insert(key)
        defer { busy.remove(key) }
        do {
            try await op(core)
            (report ?? front)?.actionError = nil
            return true
        } catch {
            let message = describe(error)
            (report ?? front)?.actionError = message
            Log.app.notice("\(key, privacy: .public): \(message, privacy: .public)")
            return false
        }
    }

    /// A session on this machine, by its id.
    func session(_ id: String) -> SessionLine? {
        for group in state.groups {
            if let s = group.sessions.first(where: { $0.sessionId == id }) { return s }
        }
        return nil
    }

    // MARK: The daemon Senate.app manages (ManagedDaemon)

    /// Install and start the daemon from the app's own binaries (or start
    /// an app-managed one again), then reach it.
    func installManagedDaemon(_ managed: ManagedDaemon = .forApp()) async throws {
        let person = ManagedDaemon.handle(NSUserName())
        try await Task.detached {
            try managed.install(path: ManagedDaemon.loginPath(), person: person)
        }.value
        reconnect()
    }

    /// At launch: when the app's binaries changed since it installed its
    /// daemon (the app was updated), put the new ones in and restart the
    /// service on them.
    func syncManagedDaemon(_ managed: ManagedDaemon = .forApp()) async {
        guard managed.needsSync, managed.manages(homeInUse: senateHome) else { return }
        do {
            try await Task.detached { try managed.sync(path: ManagedDaemon.loginPath()) }.value
            reconnect()
        } catch {
            Log.app.error("managed daemon sync: \(error.localizedDescription, privacy: .public)")
            front?.actionError = error.localizedDescription
        }
    }

    /// Toggle local receiver-side opt-in bypass for unverified cross-committee execution requests.
    func setUnsafeIgnoreExecutionAuth(_ enabled: Bool, report: CoreStore? = nil) async -> Bool {
        await run("unsafe-mode", report: report) { core in
            _ = try await core.setUnsafeIgnoreExecutionAuth(
                enabled: enabled, userVerified: self.verifyUser(L("remote.verify.unsafe_mode"))
            )
        }
    }

    // MARK: The default secretary

    /// Its session on this machine, when it has one.
    var secretarySession: SessionLine? { secretaryLine(in: state) }

    private func secretaryLine(in state: AppState) -> SessionLine? {
        let committee = secretary?.committee ?? "office"
        let alias = secretary?.alias ?? "secretary"
        guard secretary?.state != .elsewhere else { return nil }
        for group in state.groups {
            if let line = group.sessions.first(where: { line in
                line.committee == committee
                    && (secretary?.senator.map { line.mention.contains($0) } ?? false || line.displayName == alias)
            }) {
                return line
            }
        }
        return nil
    }

    func refreshSecretary() async {
        guard let core, state.online else { return }
        if let read = try? await core.defaultSecretary() {
            secretary = read
            syncTimelines()
        }
    }

    /// Every window follows the conversation it shows now (the
    /// secretary's session came or went).
    func syncTimelines() {
        for window in windows { window.syncTimeline() }
    }

    // MARK: Notifications

    /// What a person did with a notification, done in a window: the one
    /// already showing where it leads, else the front one, else a new one.
    func perform(_ action: NotificationAction) async {
        let place: CoreStore.Place? = switch action {
        case let .openThread(committee, root): .thread("\(committee):\(root)")
        case .openApprovals: .section(.approvals)
        case let .openSession(sessionId), let .attach(sessionId): .session(sessionId)
        case .reply, .take, .approve: nil
        }
        if let target = place.flatMap(window(showing:)) ?? front {
            await target.perform(action)
        } else if place != nil {
            withWindow(showing: place) { window in Task { await window.perform(action) } }
        } else {
            await act(action, report: nil)
        }
    }

    /// A notification's answer that shows nothing: reply, take, approve.
    func act(_ action: NotificationAction, report: CoreStore?) async {
        switch action {
        case let .reply(committee, root, body):
            guard !body.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                (report ?? front)?.actionError = L("error.empty_reply")
                return
            }
            await run("\(committee):\(root)", report: report) { core in
                try await core.reply(committee: committee, thread: root, body: body)
            }
        case let .take(committee, root):
            await run("\(committee):\(root)", report: report) { core in
                try await core.take(committee: committee, thread: root)
            }
        case let .approve(id, allow):
            await run("approval:\(id)", report: report) { core in
                try await core.approve(
                    id: id, decision: allow ? .allow : .deny,
                    userVerified: self.verifyUser(L("remote.verify.approval"))
                )
            }
        case .openThread, .openApprovals, .openSession, .attach:
            break
        }
    }

    /// The hosted session with this id, if a prompt still waits in it.
    func waitingSession(_ sessionId: String) -> HostedSession? {
        state.sessions.first { $0.sessionId == sessionId && $0.promptSince != nil }
    }

    /// Ask for notification permission (Settings).
    func requestNotifications() async -> Bool {
        await notifier.requestAuthorization()
    }

    func notificationsAuthorized() async -> Bool {
        await notifier.authorized()
    }

    // MARK: Windows

    /// The windows' stores, by the order they were made. Weak: a window
    /// closed lets its store go.
    @ObservationIgnored private var registered: [WeakStore] = []
    /// The store of the main window last made key.
    @ObservationIgnored private weak var lastKey: CoreStore?
    /// What to do in the next window to open (made for it).
    @ObservationIgnored private var pending: [(CoreStore) -> Void] = []
    /// A window opened as a tab of this one (⌘T).
    @ObservationIgnored private weak var tabParent: NSWindow?

    private struct WeakStore {
        weak var store: CoreStore?
    }

    /// Every open window's store, oldest first.
    var windows: [CoreStore] {
        registered.compactMap(\.store).filter { !$0.closed }
    }

    /// The windows on screen (with an `NSWindow`), oldest first.
    var shownWindows: [CoreStore] {
        windows.filter { $0.window != nil }
    }

    /// The window the person works in: the main window last made key
    /// (the key one, while a main window is), else the newest on screen.
    var front: CoreStore? {
        let shown = shownWindows
        if let lastKey, shown.contains(where: { $0 === lastKey }) { return lastKey }
        return shown.last
    }

    /// The window already showing `place`, if any (the front one first).
    func window(showing place: CoreStore.Place) -> CoreStore? {
        if let front, front.place == place { return front }
        return shownWindows.first { $0.place == place }
    }

    func register(_ store: CoreStore) {
        registered.removeAll { $0.store == nil }
        registered.append(WeakStore(store: store))
    }

    func unregister(_ store: CoreStore) {
        registered.removeAll { $0.store == nil || $0.store === store }
        if lastKey === store { lastKey = nil }
    }

    /// A window's store has its `NSWindow`: what waited for a window runs
    /// in it, and a tab asked for joins its window.
    func attached(_ store: CoreStore, to window: NSWindow) {
        if let parent = tabParent, parent !== window {
            tabParent = nil
            // Already its tab when the system tabs new windows itself.
            if parent.tabbedWindows?.contains(window) != true {
                parent.addTabbedWindow(window, ordered: .above)
            }
            window.makeKeyAndOrderFront(nil)
        }
        let waiting = pending
        pending = []
        for body in waiting { body(store) }
    }

    /// The window became key: what the menu and notifications act on.
    func becameKey(_ store: CoreStore) {
        lastKey = store
    }

    /// Hand the model the scenes' window and Settings openers (from the
    /// menu bar label or first main window).
    func attach(openWindow: OpenWindowAction, openSettings: OpenSettingsAction) {
        let first = self.openWindow == nil
        self.openWindow = openWindow
        self.openSettings = openSettings
        if !backgroundServicesStarted {
            backgroundServicesStarted = true
            Task { await PersonApprovalPresenter.watch(app: self) }
            if CoreStore.isAppRun {
                Task {
                    AppUpdater.shared.present = {
                        NSApplication.shared.activate()
                        openWindow(id: AppUpdater.windowID)
                    }
                    await self.syncManagedDaemon()
                    // Nothing is fetched unless the person opted in.
                    AppUpdater.shared.startPeriodicChecks()
                }
            }
        }
        guard first else { return }
        // ⌘, opens Settings from any of the app's windows.
        NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] event in
            let command = event.modifierFlags.intersection(.deviceIndependentFlagsMask) == .command
            // The comma key by its place too: an input method may type "，" there.
            guard command, event.charactersIgnoringModifiers == "," || event.keyCode == 43 else { return event }
            MainActor.assumeIsolated { self?.openSettings?() }
            return nil
        }
        // The Markdown store, warmed off the main thread. (The page itself
        // loads when first shown: a web view loaded outside a window does
        // not draw once it is put in one.)
        _ = ConversationPage.markdown
        var develop = ProcessInfo.processInfo.environment[CoreStore.showEnv].map { !$0.isEmpty } ?? false
        develop = develop || Perf.mode == "1" || Perf.sessionTourOn
        #if DEBUG
        develop = develop || Snapshot.directory != nil
        #endif
        guard develop else { return }
        withWindow { store in
            store.show(.inbox)
            Perf.tour(store)
            Perf.sessionTour(store)
            #if DEBUG
            if let dir = Snapshot.directory { Snapshot.run(store, into: dir) }
            #endif
        }
    }

    /// Show `place` from outside a window (the menu bar, a notification, a
    /// shortcut, an intent): the window already showing it is brought
    /// forward; else the front window shows it (as its sidebar would, or
    /// pushed on its stack); else a new window opens on it.
    func show(_ place: CoreStore.Place, push: Bool = false) {
        if let shown = window(showing: place) {
            shown.showWindow()
            return
        }
        withWindow(showing: place) { store in
            if push { store.place = place } else { store.select(place) }
        }
    }

    /// Run `body` in the front window, brought forward; with none, in a new
    /// window (opened on `place`, when given) once it is up.
    func withWindow(showing place: CoreStore.Place? = nil, _ body: @escaping (CoreStore) -> Void) {
        if let front {
            body(front)
            front.showWindow()
            return
        }
        pending.append(body)
        open(place.flatMap(WindowTarget.init))
        NSApplication.shared.activate()
    }

    /// Open a new window, on `place` when given (Open in New Window, ⌘N).
    func openNewWindow(_ place: CoreStore.Place? = nil) {
        open(place.flatMap(WindowTarget.init))
        NSApplication.shared.activate()
    }

    /// Open a new window as a tab of `parent`'s (⌘T).
    func openNewTab(from parent: CoreStore?) {
        tabParent = parent?.window
        open(nil)
    }

    private func open(_ target: WindowTarget?) {
        guard let openWindow else { return }
        if let target {
            openWindow(id: CoreStore.windowID, value: target)
        } else {
            openWindow(id: CoreStore.windowID)
        }
    }
}

/// What a new window opens on: a place it can be restored to. `nonce`
/// makes every request its own window (SwiftUI brings forward a window
/// already presenting an equal value).
struct WindowTarget: Codable, Hashable {
    enum Kind: String, Codable {
        case section, thread, session, committee, conference, secretary, scenes, scene, threads, past
    }

    let kind: Kind
    let value: String
    var nonce = UUID()

    init(kind: Kind, value: String = "") {
        self.kind = kind
        self.value = value
    }

    /// The window target for a place; nil for what is not a page of its
    /// own (an item, a desk entry, a link's confirmation).
    init?(_ place: CoreStore.Place) {
        switch place {
        case let .section(s): self.init(kind: .section, value: s.rawValue)
        case let .thread(key): self.init(kind: .thread, value: key)
        case let .session(id): self.init(kind: .session, value: id)
        case let .committee(name): self.init(kind: .committee, value: name)
        case let .conference(id): self.init(kind: .conference, value: id)
        case .secretary: self.init(kind: .secretary)
        case .scenes: self.init(kind: .scenes)
        case let .scene(id): self.init(kind: .scene, value: id)
        case let .threads(name): self.init(kind: .threads, value: name)
        case let .past(id): self.init(kind: .past, value: id)
        case .desk, .item, .proposal, .unavailable, .confirmSenate: return nil
        }
    }

    var place: CoreStore.Place? {
        switch kind {
        case .section: CoreStore.Section(rawValue: value).map(CoreStore.Place.section)
        case .thread: .thread(value)
        case .session: .session(value)
        case .committee: .committee(value)
        case .conference: .conference(value)
        case .secretary: .secretary
        case .scenes: .scenes
        case .scene: .scene(value)
        case .threads: .threads(value)
        case .past: .past(value)
        }
    }
}

extension FocusedValues {
    /// The focused main window's store: what the menu bar's commands act on.
    @Entry var windowStore: CoreStore?
}

/// The core keeps one timeline watch per session (a second replaces the
/// first, and stopping is by session). Windows showing the same session
/// share that one watch: each subscribes with its own listener, and the
/// watch stops when the last one leaves.
@MainActor
final class TimelineWatches {
    private struct Watch {
        let generation: Int
        var subscribers: [ObjectIdentifier: any TimelineListener]
        let pump: Task<Void, Never>
    }

    private var watches: [String: Watch] = [:]
    private var generation = 0

    /// Sessions watched now, with how many windows follow each (tests).
    var followers: [String: Int] { watches.mapValues(\.subscribers.count) }

    /// Follow `sessionId` from after `after` for `owner`. Watched already,
    /// the core's watch starts again from `after` (what the others are
    /// sent again they merge in place), so the newcomer misses nothing.
    func watch(
        core: any AppCoreProtocol, sessionId: String, after: UInt64, owner: AnyObject, listener: any TimelineListener
    ) throws {
        generation += 1
        let current = generation
        let (stream, continuation) = AsyncStream.makeStream(of: TimelineEvent.self)
        try core.watchTimeline(sessionId: sessionId, after: after, listener: TimelineEvents(continuation))
        var subscribers = watches[sessionId]?.subscribers ?? [:]
        watches[sessionId]?.pump.cancel()
        subscribers[ObjectIdentifier(owner)] = listener
        let pump = Task { [weak self] in
            for await event in stream {
                guard let self, let watch = self.watches[sessionId], watch.generation == current else { return }
                if case .end = event { self.watches[sessionId] = nil }
                for listener in watch.subscribers.values {
                    switch event {
                    case let .delta(delta): listener.onDelta(delta: delta)
                    case let .end(error): listener.onEnd(error: error)
                    }
                }
            }
        }
        watches[sessionId] = Watch(generation: current, subscribers: subscribers, pump: pump)
    }

    /// `owner` no longer follows `sessionId`; the core's watch stops with
    /// the last.
    func stop(core: (any AppCoreProtocol)?, sessionId: String, owner: AnyObject) {
        guard var watch = watches[sessionId] else {
            core?.stopTimeline(sessionId: sessionId)
            return
        }
        watch.subscribers[ObjectIdentifier(owner)] = nil
        if watch.subscribers.isEmpty {
            watch.pump.cancel()
            watches[sessionId] = nil
            core?.stopTimeline(sessionId: sessionId)
        } else {
            watches[sessionId] = watch
        }
    }

    /// The core went (another Senate home): nothing is watched.
    func reset() {
        for watch in watches.values { watch.pump.cancel() }
        watches = [:]
    }
}
