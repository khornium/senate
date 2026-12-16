import AppKit
import Foundation
import Observation
import SwiftUI
import SenateCore

/// One window's store: what it shows (its page, its stack, the thread or
/// conversation open, its sidebar and inspector), over the app's shared
/// `AppModel` (the one core, its latest `AppState`, the actions in
/// flight). Every action goes to the core; its result comes back as state,
/// to every window.
///
/// The core is reached only through `AppCoreProtocol`, UniFFI's protocol
/// for `AppCore`: the app's one door to the daemon (tests pass a fake).
@Observable
final class CoreStore {
    static let windowID = "main"
    /// Set (non-empty) to open the window at launch (development).
    static let showEnv = "SENATE_APP_SHOW"

    /// Makes the core: the real one reads `$SENATE_HOME`, else `~/.senate`.
    typealias MakeCore = () throws -> any AppCoreProtocol
    /// Makes the core for a paired Mac (RemoteMachineStore.swift).
    typealias MakeRemoteCore = (RemoteMachine) throws -> any AppCoreProtocol

    /// The window's fixed pages. Inbox and Approvals head the sidebar;
    /// Senates opens from the account menu at its foot.
    enum Section: String, CaseIterable, Hashable {
        case inbox, commissions, conferences, approvals, senates, history
    }

    /// What the window shows: a page, a thread, a session, a committee.
    enum Place: Hashable {
        case section(Section)
        /// A thread waiting on you, by `InboxThread.key`.
        case thread(String)
        /// A session on this machine, by its session id.
        case session(String)
        /// A committee's page, by name.
        case committee(String)
        /// A multi-party cross-committee conference room, by `conf-<ulid>`.
        case conference(String)
        /// The machine's default secretary: its session's page once it runs.
        case secretary
        /// An installed scene, by its identity: the Senate's activity as
        /// that scene draws it.
        case scene(String)
        /// The scenes: what they are, adding, updating and removing them.
        case scenes
        /// Every thread of a committee (the sidebar's "Show all").
        case threads(String)
        /// An ended or stopped session from History, read-only, by its id.
        case past(String)
        /// An item on the Speaker's desk, inspected (forward, refuse) or
        /// read where it cannot be acted on.
        case desk(DocketEntry)
        /// A proposal, read whole before a vote (`ProposalPage`).
        case proposal(committee: String, root: UInt64)
        /// A waiting item that is not a thread (a prompt, an approval, an
        /// item for the Speaker), by its `Waiting.id`: choosing it opens
        /// where it is answered.
        case item(String)
        /// What a `senate://` link pointed at is not here (missing,
        /// deleted, unreadable, or on another machine).
        case unavailable
        /// A link for another Senate served here, with the link: the
        /// person confirms before it is shown.
        case confirmSenate(LinkRouter.SenateSwitch, String)
    }

    /// The app's shared model: the core, its state, what is in flight.
    @ObservationIgnored let app: AppModel
    /// The latest snapshot from the core, the same in every window.
    var state: AppState { app.state }
    /// The core could not start (a bad Senate home); `connect()` retries.
    var setupError: String? { app.setupError }
    private(set) var toast: AppToast?
    private(set) var dismissedCoreError: String?
    /// Files being staged in a session's drops from this window's editor,
    /// by session: what the editor's caption says meanwhile.
    var drops: [String: DropProgress] = [:]

    /// The error toast, also used by existing action handlers.
    var actionError: String? {
        get { toast?.kind == .error ? toast?.message : nil }
        set {
            if let newValue {
                showToast(newValue)
            } else if toast?.kind == .error {
                dismissToast()
            }
        }
    }

    var activeCoreError: String? {
        state.lastError == dismissedCoreError ? nil : state.lastError
    }

    func dismissCoreError() { dismissedCoreError = state.lastError }

    func showToast(_ message: String, kind: AppToast.Kind = .error) {
        toast = AppToast(kind: kind, message: message)
    }

    func dismissToast() { toast = nil }

    /// The page shown. Set from within a page (a link, a card, a button)
    /// it is pushed on the window's navigation stack; the sidebar sets the
    /// stack's root instead (`select`), and Back pops (`back`).
    var place: Place = .section(.inbox) {
        didSet {
            if !navigating, place != oldValue {
                navigating = true
                path.append(place)
                navigating = false
            }
            placeChanged(from: oldValue)
        }
    }
    /// The stack's root: what the sidebar chose.
    private(set) var root: Place = .section(.inbox)
    /// The pages pushed above the root, the shown one last: the detail
    /// column's NavigationStack path.
    var path: [Place] = [] {
        didSet {
            guard !navigating, path != oldValue else { return }
            // The system's Back (or a pop to the root): show the new top.
            show(path.last ?? root)
        }
    }
    @ObservationIgnored private var navigating = false
    /// Show only the threads for (or escalated past) this agent's path;
    /// `nil` is every agent.
    var agentFilter: String?
    /// The inbox search field.
    var search = ""
    /// The open thread as last read, and a failure to read it.
    private(set) var thread: ThreadView?
    private(set) var threadError: String?
    /// The open conference room as last read, and a failure to read it.
    private(set) var conference: ConferenceDetailView?
    private(set) var conferenceError: String?
    /// The open session's conversation, as read and followed.
    var timeline: SessionTimeline?
    /// Notes sent to a session from its composer, by session id, not yet
    /// in its conversation: shown at its foot until the session's own card
    /// for them (the same committee and seq) arrives. Kept across pages
    /// and windows, not across a restart.
    var sentNotes: [String: [SentLocal]] { app.sentNotes }
    /// Sessions' conversations left for a page pushed above them, by
    /// session id: Back shows them as they were.
    @ObservationIgnored var parked: [String: SessionTimeline] = [:]
    /// Committees folded in the sidebar.
    var folded: Set<String> = [] {
        didSet { defaults.set(Array(folded), forKey: Self.foldedKey) }
    }
    private static let foldedKey = "foldedCommittees"
    /// Show agents, sessions and committees that are no longer active
    /// (the roster's own rule, from the core): every window's. Off by
    /// default; remembered.
    var showInactive: Bool {
        get { app.showInactive }
        set { app.showInactive = newValue }
    }
    /// Per-device demo/privacy mode (`⇧⌘P`): hides every private committee from
    /// this device's UI, counts, and notifications.
    var hidePrivate: Bool {
        get { app.hidePrivate }
        set { app.hidePrivate = newValue }
    }
    /// When set, presents the Private Members management sheet for this committee.
    var privateMembersCommittee: String?
    /// List the archived committees in this window's sidebar, dimmed, each
    /// with Unarchive. Off by default; the last choice is a new window's.
    /// The roster leaves them out.
    var showArchived = false {
        didSet {
            defaults.set(showArchived, forKey: Self.showArchivedKey)
            if !showArchived { archived = [] }
        }
    }
    private static let showArchivedKey = "showArchived"
    /// The archived committees, by name, read while `showArchived` is on.
    private(set) var archived: [String] = []
    /// Show Senate in the Dock (a regular app with a main menu), or keep it
    /// in the menu bar only. On unless turned off; applies at once.
    var showInDock: Bool {
        get { app.showInDock }
        set { app.showInDock = newValue }
    }
    /// The window's inspector (its right column), shown or not; the last
    /// choice is a new window's. Unset, it starts open on a screen wide
    /// enough for three columns.
    var inspectorShown = true {
        didSet { defaults.set(inspectorShown, forKey: Self.inspectorKey) }
    }
    private static let inspectorKey = "inspectorShown"
    /// The inspector's tab last picked for each family of subject (Session A
    /// to Session B stays on *Committee*); remembered.
    var inspectorTabs: [InspectorFamily: InspectorTab] = [:] {
        didSet {
            let raw = Dictionary(uniqueKeysWithValues: inspectorTabs.map { ($0.key.rawValue, $0.value.rawValue) })
            defaults.set(raw, forKey: Self.inspectorTabsKey)
        }
    }
    private static let inspectorTabsKey = "inspectorTabs"
    /// The tabs the inspector offers for what the centre shows.
    var inspectorLayout: InspectorLayout { InspectorLayout.of(self) }
    /// The inspector's tab here: the family's pick when offered, else the
    /// first offered. Setting it is the pick for this family; on a page
    /// with nothing to inspect it changes nothing.
    var inspectorTab: InspectorTab {
        get { inspectorLayout.tab(chosen: inspectorTabs) }
        set {
            guard let family = inspectorLayout.family else { return }
            inspectorTabs[family] = newValue
        }
    }
    /// Whether the inspector shows: the person's choice (`inspectorShown`),
    /// on a page with something to inspect. A page with no tabs folds it
    /// away without touching the choice, so the next subject opens it as
    /// it was; closing it there is not a choice either.
    var inspectorPresented: Bool {
        get { inspectorShown && !activePane.inspectorLayout.tabs.isEmpty }
        set {
            guard !activePane.inspectorLayout.tabs.isEmpty else { return }
            inspectorShown = newValue
        }
    }
    /// The Inbox's filter and committee: one value for its toolbar and for
    /// the Secretary's app control. Kept across pages.
    var inboxFilter: InboxView.Filter = .all
    var inboxCommittee: String?
    /// The Inbox filter menu's Type: permissions, escalations or threads.
    var inboxItemType: InboxView.ItemType = .all
    /// The Quick Jump palette (⌘K) is open.
    var quickJumpShown = false
    /// The main pane's Chat | Terminal view mode: per-window in memory so
    /// multiple windows and separate test processes never interfere.
    var sessionViewMode: SessionViewMode = .chat
    /// A second session beside the window's main pane (`SplitPane`): its
    /// own store over the same app model. Nil while the window is unsplit.
    var split: SplitPane?
    /// The split pane, not the main one, has the window's focus: what the
    /// Session menu, the inspector and the keyboard follow.
    var splitFocused = false
    /// The window whose split pane this store is: what it opens beyond its
    /// one session goes there (`splitForward`).
    @ObservationIgnored weak var splitHost: CoreStore?
    /// The window's one bottom editor: its target, every target's draft,
    /// and the tasks it started.
    let input: InputBar
    /// Asks HistoryView to focus its search field (`Edit > Find…`, ⌘F).
    var historyFindRequests = 0
    /// Asks the sidebar to focus the Committees list (⌘3).
    var committeeFocusRequests = 0
    /// Sheet target for starting a new hosted session (`File > New Session…`,
    /// sidebar committee `+`, or committee toolbar `+`).
    var spawnTarget: SpawnTarget?
    /// Sheet target for closing a thread (`Actions > Close…`, thread toolbar,
    /// or focused thread overlay).
    var closeThreadTarget: InboxThread?
    /// Asks `ConferenceRoomView` to open `AdjournSheet` (`Actions > Adjourn…`).
    var conferenceAdjournRequests = 0
    /// Active DeskEntryDetail toolbar actions mirrored to the menu bar.
    var deskCommands: DeskCommandBridge?
    /// Latest measured width of the window's detail column (guards splitting
    /// below `SplitPaneLayout.minSplitWidth`).
    var detailWidth: CGFloat = 0
    /// Keys of rows with an action in flight, in any window.
    var busy: Set<String> { app.busy }

    /// The conversation web page currently shown in the active pane, if any.
    var activeConversationPage: ConversationPage? {
        let pane = activePane
        if pane.focusedThread != nil { return pane.focusPage }
        switch pane.place {
        case .session, .secretary, .thread, .conference, .past:
            return pane.page
        default:
            return nil
        }
    }

    /// Committee preselected by `File > New Session…` (⇧⌘N).
    var defaultSpawnCommittee: String? {
        if let committee = InspectorSubject.of(activePane).committee, !committee.isEmpty {
            return committee
        }
        if let first = roster.first?.committee, !first.isEmpty { return first }
        return state.groups.compactMap(\.committee).first(where: { !$0.isEmpty })
    }

    /// Current thread shown in the active pane (either focused overlay or full page).
    var activeThreadRow: InboxThread? {
        let pane = activePane
        if let focus = pane.focusedThread { return pane.row(focus.key) }
        if case let .thread(key) = pane.place { return pane.row(key) }
        return nil
    }

    /// Current thread's view in the active pane, if loaded.
    var activeThreadView: ThreadView? {
        let pane = activePane
        if let focus = pane.focusedThread { return pane.readThread(committee: focus.committee, root: focus.seq) }
        if case let .thread(key) = pane.place { return pane.readThread(key) }
        return nil
    }

    /// Current conference summary shown in the active pane, if any.
    var activeConferenceSummary: ConferenceSummaryView? {
        let pane = activePane
        guard case let .conference(id) = pane.place else { return nil }
        if let detail = pane.conference, detail.summary.id == id { return detail.summary }
        return pane.state.conferences.first { $0.id == id }
    }

    /// The core, shared by every window.
    var core: (any AppCoreProtocol)? { app.core }
    var openSettings: OpenSettingsAction? { app.openSettings }
    /// History: ended and stopped sessions, and the search.
    let history = HistoryModel()
    /// The committees' threads, for the sidebar (every window's).
    var threads: ThreadsModel { app.threads }
    /// A search match to show once its session is open.
    var reveal: Reveal?
    /// The name and picture set in this app.
    var profile: LocalProfile { app.profile }
    /// `senate://open/v1/…` links: the one validator and router.
    let links = LinkRouter()
    /// The installed scenes.
    var scenes: SceneLibrary { app.scenes }
    /// Each scene's page, kept while it stays installed (by scene id).
    @ObservationIgnored var scenePages: [String: (page: SceneWebPage, list: ObserveList)] = [:]
    /// The conversation page: one web view, kept, for sessions and threads
    /// in this window.
    var page: ConversationPage {
        if let madePage { return madePage }
        let made = ConversationPage(store: self)
        madePage = made
        return made
    }
    @ObservationIgnored private var madePage: ConversationPage?
    /// The thread opened over this pane's page, as Messages opens a reply
    /// thread over the conversation: nil when none. Each pane (a split
    /// pane has a store of its own) has its own.
    private(set) var focusedThread: FocusedThread?
    /// The focused thread as last read, and a failure to read it.
    private(set) var focusedThreadView: ThreadView?
    private(set) var focusedThreadError: String?
    /// The focused thread's own web page: the timeline's stays where it is
    /// (and where the reader was in it) under the overlay. Made the first
    /// time a thread is focused.
    var focusPage: ConversationPage {
        if let madeFocusPage { return madeFocusPage }
        let made = ConversationPage(store: self)
        madeFocusPage = made
        return made
    }
    @ObservationIgnored private var madeFocusPage: ConversationPage?
    @ObservationIgnored private let defaults: UserDefaults
    /// The window this store shows in, once it is on screen.
    @ObservationIgnored private(set) weak var window: NSWindow?
    @ObservationIgnored private var windowObservers: [any NSObjectProtocol] = []
    /// The window closed: nothing of it is followed any more.
    @ObservationIgnored private(set) var closed = false
    /// The core's last warning as this window last saw it.
    @ObservationIgnored private var seenCoreError: String?
    /// The sidebar's projections, by what they were made from.
    @ObservationIgnored private var sidebarCache: (key: SidebarKey, groups: [SessionGroup])?
    @ObservationIgnored private var workingSetCache: (key: SidebarKey, pinned: [String], set: WorkingSet)?
    @ObservationIgnored private var inboxFeedCache: (key: String, feed: InboxFeed)?
    /// The open conference as last read: its summary then, and when.
    @ObservationIgnored private var conferenceSeen: (id: String, summary: ConferenceSummaryView?,
                                                     at: ContinuousClock.Instant)?

    /// A window's store over the app's model, opened on `place` (else the
    /// Inbox).
    init(app: AppModel, place: Place? = nil) {
        self.app = app
        defaults = app.defaults
        input = InputBar(defaults: app.defaults)
        showArchived = defaults.bool(forKey: Self.showArchivedKey)
        folded = Set(defaults.stringArray(forKey: Self.foldedKey) ?? [])
        inspectorShown = defaults.object(forKey: Self.inspectorKey) != nil
            ? defaults.bool(forKey: Self.inspectorKey)
            : (NSScreen.main?.visibleFrame.width ?? 0) >= 1440
        inspectorTabs = (defaults.dictionary(forKey: Self.inspectorTabsKey) as? [String: String] ?? [:])
            .reduce(into: [:]) { tabs, pair in
                if let family = InspectorFamily(rawValue: pair.key), let tab = InspectorTab(rawValue: pair.value) {
                    tabs[family] = tab
                }
            }
        seenCoreError = app.state.lastError
        history.store = self
        links.store = self
        app.register(self)
        if let place { select(place) }
    }

    /// A store with a model of its own (one window's app: the tests).
    convenience init(
        makeCore: @escaping MakeCore = CoreStore.realCore,
        defaults: UserDefaults = .standard,
        notifications: Bool = true,
        scenes: SceneLibrary? = nil
    ) {
        self.init(app: AppModel(makeCore: makeCore, defaults: defaults, notifications: notifications, scenes: scenes))
    }

    /// Set to `1` for a run that only connects to its daemon
    /// (scripts/deploy/stage-check.sh runs the release's app beside the installed
    /// one so): no Dock icon, no notifications, and an empty scene folder of
    /// its own, so it changes nothing of the installed app's.
    nonisolated static let headlessEnv = "SENATE_APP_HEADLESS"
    nonisolated static var headless: Bool { ProcessInfo.processInfo.environment[headlessEnv] == "1" }

    /// The person's scenes; under test or headless, an empty folder of the
    /// run's own.
    static func defaultScenes() -> SceneLibrary {
        if ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] != nil || headless {
            let dir = FileManager.default.temporaryDirectory.appendingPathComponent("senate-scenes-\(UUID().uuidString)", isDirectory: true)
            return SceneLibrary(root: dir, development: nil)
        }
        let library = SceneLibrary(builtIn: SceneLibrary.builtInFolder())
        library.loadBuiltIn()
        return library
    }

    /// A scene's page (made once, kept), with its list.
    func scenePage(_ scene: InstalledScene) -> (page: SceneWebPage, list: ObserveList) {
        if let kept = scenePages[scene.id], kept.page.scene == scene { return kept }
        scenePages[scene.id]?.page.close()
        let storage = SceneStorage(folder: scenes.storageFolder(scene.id), senate: state.senates.first?.key ?? "local")
        let made = (page: SceneWebPage(scene: scene, store: self, storage: storage), list: ObserveList())
        scenePages[scene.id] = made
        return made
    }

    /// Close the page of a scene that changed or went.
    func dropScenePage(_ id: String) {
        scenePages.removeValue(forKey: id)?.page.close()
    }

    /// Settings' Senate home; empty or unset is `$SENATE_HOME`, else
    /// `~/.senate`.
    nonisolated static let homeKey = "senateHome"

    /// The real core. The Senate home: `$SENATE_HOME` when set (development
    /// runs), else the one chosen in Settings, else `~/.senate`. The
    /// language is the one the bundle was localized into, so the core's
    /// sentences and the app's labels agree.
    nonisolated static func realCore() throws -> any AppCoreProtocol {
        let env = ProcessInfo.processInfo.environment["SENATE_HOME"].flatMap { $0.isEmpty ? nil : $0 }
        let chosen = UserDefaults.standard.string(forKey: homeKey).flatMap { $0.isEmpty ? nil : $0 }
        return try AppCore(senateHome: env == nil ? chosen : nil, language: appLanguage())
    }

    /// The core for a paired Mac, reached over its remote listener with
    /// this Mac's key for it.
    nonisolated static func remoteCore(_ machine: RemoteMachine) throws -> any AppCoreProtocol {
        try AppCore.newRemote(config: machine.config(), language: appLanguage())
    }

    /// The Senate home the core uses.
    var senateHome: String? { app.senateHome }

    /// The app itself, not the unit tests' host and not a headless run:
    /// what may install a daemon or look for updates.
    nonisolated static var isAppRun: Bool {
        ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] == nil && !headless
    }

    // MARK: The daemon Senate.app manages (ManagedDaemon)

    /// Install and start the daemon from the app's own binaries (or start
    /// an app-managed one again), then reach it.
    func installManagedDaemon(_ managed: ManagedDaemon = .forApp()) async throws {
        try await app.installManagedDaemon(managed)
    }

    /// Start over with another Senate home (Settings): every window starts
    /// again on its Inbox, over a new core.
    func restart() { app.restart() }

    /// The core went: this window lets go of what it read of the old one.
    func restarted() {
        input.reset()
        // Scene pages hold the old Senate's grants and storage: closed.
        for id in Array(scenePages.keys) { dropScenePage(id) }
        thread = nil
        closeThreadFocus()
        place = .section(.inbox)
    }

    /// Make and start the core. After a setup error, tries again.
    func connect() { app.connect() }

    /// The agents whose inbox the app can read: the active ones, and any
    /// with something waiting, unless inactive ones are shown too.
    var inboxAgents: [AgentInfo] {
        state.agents.filter { $0.inbox && (showInactive || $0.active || $0.pending > 0) }
    }

    /// Every committee of the primary Senate with its chair and members,
    /// as the core's roster reads them. A daemon too old to read the roster
    /// gives the chairs alone.
    var roster: [RosterCommittee] {
        guard let senate = state.senates.first else { return [] }
        if !senate.roster.isEmpty { return senate.roster }
        return senate.chairs.map { chair in
            RosterCommittee(
                committee: chair.committee,
                chairId: chair.chair.map(Mentions.id),
                chairDisplayName: nil, chairLive: false, activeMembers: 0, pending: 0, members: []
            )
        }
    }

    /// Whether a committee is worth showing without "Show inactive": an
    /// active member or chair, or something waiting on the person there.
    func isActive(_ committee: RosterCommittee) -> Bool {
        committee.activeMembers > 0 || committee.chairLive
            || waitingByCommittee.contains { $0.committee == committee.committee }
    }

    /// The search, trimmed; empty when not searching.
    var query: String { search.trimmingCharacters(in: .whitespaces) }

    /// The `committee:root` keys of the threads escalated to the person,
    /// which the Inbox's Type filter counts as escalations.
    var escalatedThreadKeys: Set<String> {
        Set(state.inbox.lazy.filter(\.escalated).map(\.key))
    }

    /// The inbox, narrowed to one agent when a filter is set and to what
    /// matches the search. A thread put to the person waits on them
    /// whichever agent it was for, so it stays in every agent's view.
    var inbox: [InboxThread] {
        var threads = state.inbox
        if let filter = agentFilter {
            threads = threads.filter { $0.forAgents.contains(filter) || $0.escalated }
        }
        let query = search.trimmingCharacters(in: .whitespaces)
        if !query.isEmpty {
            threads = threads.filter { t in
                [t.title, t.committee, t.from, t.newsLine ?? "", String(t.root)]
                    .contains { $0.localizedStandardContains(query) }
            }
        }
        return threads
    }

    /// Open an item that is not a thread where it is answered.
    /// Choose from the sidebar: a new root, nothing above it.
    func select(_ p: Place) {
        navigating = true
        defer { navigating = false }
        root = p
        path = []
        place = p
    }

    /// Back one page; past entries for what no longer exists. False when
    /// there is nowhere to go back to.
    @discardableResult
    func back() -> Bool {
        guard !path.isEmpty else { return false }
        navigating = true
        path.removeLast()
        while let top = path.last, !exists(top) { path.removeLast() }
        navigating = false
        show(path.last ?? root)
        return true
    }

    var canGoBack: Bool { !path.isEmpty }

    private func show(_ p: Place) {
        navigating = true
        defer { navigating = false }
        place = p
    }

    /// Whether a page still has something to show (a session gone from
    /// this machine and from History, say, has not).
    func exists(_ p: Place) -> Bool {
        switch p {
        case let .session(id): session(id) != nil
        case let .past(id): history.row(id) != nil || session(id) != nil
        case let .scene(id): scenes.scene(id) != nil
        case .item: false
        default: true
        }
    }

    private func placeChanged(from old: Place) {
        if let host = splitHost, splitForward(from: old, to: host) { return }
        if case let .item(id) = place {
            // A waiting item is not a page: it opens where it is answered,
            // and is not kept on the stack.
            navigating = true
            path.removeAll { if case .item = $0 { true } else { false } }
            if root == place { root = old }
            navigating = false
            if let item = waiting.first(where: { $0.id == id }) {
                open(item)
            } else {
                show(old)
            }
            return
        }
        // Anywhere else, the next thread the person opens is theirs to read.
        if case let .thread(key) = place, key == unreadShown {} else { unreadShown = nil }
        if case let .thread(key) = place, !state.inbox.contains(where: { $0.key == key }),
           thread.map({ "\($0.committee):\($0.root)" }) != key,
           let colon = key.lastIndex(of: ":"), let root = UInt64(key[key.index(after: colon)...]) {
            threadError = nil
            Task { await loadThread(committee: String(key[..<colon]), root: root) }
        }
        if case let .thread(key) = place, unreadShown != key { threads.markSeen(key) }
        if case let .conference(id) = place {
            conferenceError = nil
            if conference?.summary.id != id { conference = nil }
            Task { await loadConference(id) }
        }
        if old != place {
            // A thread focused over the page left belongs to that page.
            closeThreadFocus()
            input.pageChanged()
            syncTimeline()
        }
    }

    /// A split pane shows one session at a time: another session (a link
    /// to it) takes its place with nothing stacked; any other page goes to
    /// the window's main pane, and the split pane stays on its session.
    /// True when the page went to `host`.
    private func splitForward(from old: Place, to host: CoreStore) -> Bool {
        if case .session = place {
            if !path.isEmpty {
                navigating = true
                root = place
                path = []
                navigating = false
            }
            return false
        }
        let target = place
        navigating = true
        path = []
        root = old
        navigating = false
        if case .session = old { show(old) }
        host.place = target
        return true
    }

    /// The open thread, while it is in the inbox.
    var selectedThread: String? {
        if case let .thread(key) = place { return key }
        return nil
    }

    /// The selected thread's row: its inbox row, else one made from what
    /// was read of it (a thread no longer, or never, in the inbox).
    var selectedRow: InboxThread? {
        selectedThread.flatMap(row)
    }

    /// A thread's row by its key: its inbox row, else one made from what
    /// was read of it.
    func row(_ key: String) -> InboxThread? {
        if let row = state.inbox.first(where: { $0.key == key }) { return row }
        guard let read = readThread(key) else { return nil }
        return InboxThread(read: read)
    }

    /// A thread as last read here, by its key: the open thread's page, else
    /// the thread focused over this pane.
    func readThread(_ key: String) -> ThreadView? {
        for view in [thread, focusedThreadView] {
            if let view, "\(view.committee):\(view.root)" == key { return view }
        }
        return nil
    }

    /// A thread as last read here, by its committee and root.
    func readThread(committee: String, root: UInt64) -> ThreadView? {
        readThread("\(committee):\(root)")
    }

    /// Open a thread by its committee and root, whether or not it waits on
    /// you: what is not in the inbox is read first (`placeChanged`).
    func openThread(committee: String, root: UInt64) {
        place = .thread("\(committee):\(root)")
    }

    /// The open session, while this machine has it.
    var selectedSession: SessionLine? {
        switch place {
        case let .session(id): session(id)
        case .secretary:
            secretary?.state == .running && !secretaryStarting ? secretarySession : nil
        default: nil
        }
    }

    func session(_ id: String) -> SessionLine? { app.session(id) }

    /// The fixed pages at the head of the sidebar.
    var sections: [Section] { [.inbox] }

    /// The committee that hosts the machine's default secretary (`"office"` by
    /// default), hidden from the sidebar's Committees list because Secretary
    /// lives in its own top row.
    var secretaryCommittee: String {
        secretary?.committee ?? secretarySession?.committee ?? "office"
    }

    /// The Secretary seats besides the default one: the other sessions on
    /// the Secretary's committee (more secretaries, A2A seats). Empty for
    /// the one personal Secretary, which keeps its single row.
    var additionalSecretaries: [SessionLine] {
        Self.additionalSecretaries(
            groups: state.groups,
            committee: secretaryCommittee,
            primary: secretarySession?.sessionId,
            showInactive: showInactive
        )
    }

    /// The sessions on `committee` other than `primary`, by name: inactive
    /// ones only with Show inactive, unless something waits on the person.
    nonisolated static func additionalSecretaries(
        groups: [SessionGroup], committee: String, primary: String?, showInactive: Bool
    ) -> [SessionLine] {
        var seen = Set<String>()
        return groups.lazy.flatMap(\.sessions)
            .filter { s in
                s.committee == committee && s.sessionId != primary
                    && (showInactive || s.active || s.status == .needsYou)
                    && seen.insert(s.sessionId).inserted
            }
            .sorted { $0.displayName.localizedStandardCompare($1.displayName) == .orderedAscending }
    }

    /// What the sidebar's projections are computed from; a projection is
    /// made again only when one of these changes, not on every `body`.
    struct SidebarKey: Equatable {
        var generation: Int
        var showInactive: Bool
        var query: String
        var secretaryCommittee: String
    }

    private var sidebarKey: SidebarKey {
        SidebarKey(generation: app.stateGeneration, showInactive: showInactive, query: query,
                   secretaryCommittee: secretaryCommittee)
    }

    /// The sidebar's committees, with temporary delegates filed under their
    /// active conference. The full session tree still backs SessionPage.
    /// Cached: the core's projection (a call into the core over every
    /// session) is made once per state and filter, not per `body`.
    var sidebarGroups: [SessionGroup] {
        let key = sidebarKey
        if let cached = sidebarCache, cached.key == key { return cached.groups }
        let groups = projectSidebarGroups()
        sidebarCache = (key, groups)
        return groups
    }

    /// The sidebar's committees in their bands for `pinned` (the core's
    /// rule, the TUI's too), cached as `sidebarGroups` is.
    func workingSet(pinned: [String]) -> WorkingSet {
        let key = sidebarKey
        if let cached = workingSetCache, cached.key == key, cached.pinned == pinned { return cached.set }
        let set = sidebarWorkingSet(groups: sidebarGroups, pinned: pinned)
        workingSetCache = (key, pinned, set)
        return set
    }

    private func projectSidebarGroups() -> [SessionGroup] {
        let delegates = Set(state.conferences.lazy.filter(\.isActive)
            .flatMap(\.seats).filter(\.ephemeral).compactMap(\.participant))
        let groups = delegates.isEmpty ? state.groups : state.groups.map { group in
            var group = group
            let remaining = group.sessions.filter { !delegates.contains($0.mention) }
            if remaining.count != group.sessions.count {
                group.sessions = remaining
                let statuses = Set(remaining.map(\.status))
                group.status = [.needsYou, .notResponding, .working, .unread, .idle, .hibernated, .paused, .stopped]
                    .first { statuses.contains($0) }
            }
            return group
        }
        return visibleCommitteeGroups(
            groups: groups,
            secretaryCommittee: secretaryCommittee,
            showInactive: showInactive,
            query: query.isEmpty ? nil : query
        )
    }

    /// Canonical prioritized, deduplicated unified Inbox projection from `senate-app-core`.
    /// Filtered ones cached per state and filter, like `sidebarGroups`.
    var inboxFeed: InboxFeed {
        if agentFilter == nil && query.isEmpty {
            return state.inboxFeed
        }
        let key = "\(app.stateGeneration)\u{1}\(agentFilter ?? "")\u{1}\(query)"
        if let cached = inboxFeedCache, cached.key == key { return cached.feed }
        let feed = projectInboxFeed(
            state: state,
            agentFilter: agentFilter,
            query: query.isEmpty ? nil : query
        )
        inboxFeedCache = (key, feed)
        return feed
    }

    /// Active conferences and, with Show inactive, their archives.
    var sidebarConferences: [ConferenceSummaryView] {
        let q = query
        return state.conferences.filter { conf in
            (showInactive || conf.isActive)
                && (q.isEmpty
                    || conf.topic.localizedCaseInsensitiveContains(q)
                    || conf.id.localizedCaseInsensitiveContains(q)
                    || conf.convener.localizedCaseInsensitiveContains(q)
                    || conf.seats.contains {
                        $0.target.localizedCaseInsensitiveContains(q)
                            || ($0.committee?.localizedCaseInsensitiveContains(q) ?? false)
                            || ($0.participant?.localizedCaseInsensitiveContains(q) ?? false)
                    })
        }
    }

    /// Match the wire identity used by both the seat and the session tree.
    /// Session IDs are the navigation keys, and only readable sessions have chat.
    func conferenceDelegateSession(for seat: ConferenceSeatView) -> SessionLine? {
        guard seat.ephemeral || seat.status == "delegate", let participant = seat.participant else { return nil }
        return state.groups.lazy.flatMap(\.sessions).first { $0.readable && $0.mention == participant }
    }

    /// Every session visible in the sidebar's Committees list, top to bottom.
    var sidebarSessions: [SessionLine] {
        sidebarGroups.flatMap(\.sessions)
    }

    /// Focus and open Committees (⌘3): selects the current committee or first
    /// visible committee, unfolds it, and focuses the sidebar list.
    func focusCommittees() {
        let currentCommittee: String? = switch place {
        case let .committee(name): name
        case let .session(id): session(id)?.committee
        case let .threads(name): name
        case let .thread(key): key.split(separator: ":").first.map(String.init)
        default: nil
        }
        let hidden = secretaryCommittee
        if let currentCommittee, currentCommittee != hidden,
           sidebarGroups.contains(where: { ($0.committee ?? "") == currentCommittee }) {
            folded.remove(currentCommittee)
            select(.committee(currentCommittee))
        } else if let first = sidebarGroups.first(where: { $0.committee != nil }) ?? sidebarGroups.first {
            folded.remove(first.id)
            select(.committee(first.committee ?? ""))
        } else if let firstRoster = roster.first(where: { $0.committee != hidden && isActive($0) })
                    ?? roster.first(where: { $0.committee != hidden }) {
            select(.committee(firstRoster.committee))
        } else if let firstConf = sidebarConferences.first {
            select(.conference(firstConf.id))
        }
        committeeFocusRequests += 1
    }

    /// The session above (`-1`) or below (`+1`) the open one in the sidebar's
    /// visible Committees list; from anywhere else, the first or the last.
    func moveSidebarSession(_ step: Int) {
        let all = sidebarSessions
        guard !all.isEmpty else { return }
        if case let .session(id) = place, let i = all.firstIndex(where: { $0.sessionId == id }) {
            let j = min(max(i + step, 0), all.count - 1)
            place = .session(all[j].sessionId)
        } else {
            place = .session((step > 0 ? all.first : all.last)!.sessionId)
        }
        if let key = all.first(where: { if case let .session(id) = place { $0.sessionId == id } else { false } })?.committee {
            folded.remove(key)
        }
    }

    // MARK: From the core

    func handle(_ event: CoreEvent) { app.handle(event) }

    /// The core said something new (`AppModel.apply`): what this window
    /// shows follows it.
    func stateChanged() {
        if state.lastError != seenCoreError {
            seenCoreError = state.lastError
            dismissedCoreError = nil
        }
        if let filter = agentFilter, !state.agents.contains(where: { $0.path == filter }) {
            agentFilter = nil
        }
        if let timeline, let line = session(timeline.sessionId) {
            timeline.working = line.working || timeline.working && line.status == .working
        }
        if case .secretary = place { syncTimeline() }
        if case let .conference(id) = place, conferenceChanged(id) {
            Task { await loadConference(id) }
        }
        if hidePrivate { redirectAwayFromHiddenPrivate() }
    }

    /// Names of private committees known to this person (used for lock badges,
    /// member management, and auto-redirecting when `hidePrivate` is enabled).
    var privateCommitteeNames: Set<String> {
        Set(state.privateCommittees.filter(\.private).map(\.committee))
    }

    func isPrivate(_ committee: String) -> Bool {
        privateCommitteeNames.contains(committee)
            || state.groups.first(where: { $0.committee == committee })?.isPrivate == true
            || roster.first(where: { $0.committee == committee })?.isPrivate == true
    }

    func privateInfo(_ committee: String) -> PrivateCommitteeInfo? {
        state.privateCommittees.first(where: { $0.committee == committee })
    }

    /// If `hidePrivate` is active and this window (main pane, split pane, or
    /// focused thread) is showing something from a private committee, leave it
    /// immediately so nothing leaks on screen.
    func redirectAwayFromHiddenPrivate() {
        guard hidePrivate else { return }
        let hidden = privateCommitteeNames
        guard !hidden.isEmpty else { return }
        if isPlacePrivate(place, hidden: hidden) {
            select(.section(.inbox))
        }
        if let split, isPlacePrivate(split.store.place, hidden: hidden) {
            closeSplit()
        }
        if let focused = focusedThread, hidden.contains(focused.committee) {
            focusedThread = nil
        }
        if let modal = privateMembersCommittee, hidden.contains(modal) {
            privateMembersCommittee = nil
        }
    }

    private func isPlacePrivate(_ target: Place, hidden: Set<String>) -> Bool {
        switch target {
        case let .committee(name), let .threads(name):
            return hidden.contains(name)
        case let .thread(key):
            if let colon = key.firstIndex(of: ":") {
                return hidden.contains(String(key[..<colon]))
            }
            return false
        case let .session(sessionId):
            // If the session is no longer in visible state (filtered out by hidePrivate),
            // or explicitly belongs to a hidden committee, leave it.
            if let line = session(sessionId) {
                return line.committee.map { hidden.contains($0) } ?? false
            }
            return state.online
        default:
            return false
        }
    }

    // MARK: The default secretary

    /// The machine's default secretary, as last read (nil: not read yet).
    var secretary: SecretaryView? { app.secretary }
    /// A first message on its way: the secretary started, then seated.
    var secretaryStarting: Bool { app.secretaryStarting }
    /// Why it could not be started, in the daemon's words.
    var secretaryError: String? { app.secretaryError }

    /// Its session on this machine, when it has one.
    var secretarySession: SessionLine? { app.secretarySession }

    func refreshSecretary() async { await app.refreshSecretary() }

    /// Ask the secretary what the person wrote: start it first when it does
    /// not run (the daemon's ensure, as the person), wait for its session to
    /// be seated here, then say it as the composer does.
    func askSecretary() async {
        let key = draftKey(.secretaryIntro)
        let body = input.draft(key).text
        guard !body.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            actionError = L("error.empty_reply")
            return
        }
        guard let core else { return }
        app.secretaryError = nil
        if secretary?.state != .running || secretarySession == nil {
            app.secretaryStarting = true
            defer {
                app.secretaryStarting = false
                app.syncTimelines()
            }
            do {
                app.secretary = try await core.ensureSecretary(
                    userVerified: app.verifyUser(L("remote.verify.secretary"))
                )
            } catch {
                app.secretaryError = describe(error)
                await refreshSecretary()
                return
            }
            // The daemon publishes the sessions after it; a minute at most.
            for _ in 0..<600 where secretarySession == nil {
                try? await Task.sleep(for: .milliseconds(100))
            }
        }
        guard let line = secretarySession else {
            app.secretaryError = L("secretary.not_seated")
            return
        }
        if await run("say:\(line.sessionId)", { core in
            try await core.say(sessionId: line.sessionId, body: body)
        }) {
            input.clearSent(key, text: body)
        }
    }

    /// Bring back a secretary stopped on purpose.
    func restoreSecretary() async {
        app.secretaryError = nil
        if let hosted = secretarySession?.hosted {
            await restore(hosted)
        } else {
            await run("session:office::secretary") { core in
                try await core.restoreSession(label: "\(self.secretary?.committee ?? "office")::\(self.secretary?.alias ?? "secretary")")
            }
        }
        await refreshSecretary()
    }

    // MARK: Notifications

    /// What a person did with a notification, in this window
    /// (`AppModel.perform` chooses the window).
    func perform(_ action: NotificationAction) async {
        switch action {
        case let .openThread(committee, root):
            place = .thread("\(committee):\(root)")
            showWindow()
        case .reply, .take, .approve:
            await app.act(action, report: self)
        case .openApprovals:
            show(.approvals)
        case let .openSession(sessionId):
            // That exact session's page; if it has gone, the approvals, and why.
            if session(sessionId) != nil {
                place = .session(sessionId)
                showWindow()
            } else {
                actionError = L("error.prompt_gone")
                show(.approvals)
            }
        case let .attach(sessionId):
            // That exact session, and only while its prompt still waits:
            // never whatever holds its alias now.
            guard let session = waitingSession(sessionId) else {
                actionError = L("error.prompt_gone")
                show(.approvals)
                return
            }
            attach(session)
        }
    }

    /// The hosted session with this id, if a prompt still waits in it.
    func waitingSession(_ sessionId: String) -> HostedSession? { app.waitingSession(sessionId) }

    /// Ask for notification permission (Settings).
    func requestNotifications() async -> Bool { await app.requestNotifications() }

    func notificationsAuthorized() async -> Bool { await app.notificationsAuthorized() }

    // MARK: Window

    /// This store's window is on screen: what it is told when it becomes
    /// key or closes.
    func attach(window: NSWindow) {
        guard self.window !== window, !closed else { return }
        self.window = window
        for observer in windowObservers { NotificationCenter.default.removeObserver(observer) }
        let center = NotificationCenter.default
        windowObservers = [
            center.addObserver(forName: NSWindow.didBecomeKeyNotification, object: window, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated {
                    guard let self else { return }
                    self.app.becameKey(self)
                }
            },
            center.addObserver(forName: NSWindow.willCloseNotification, object: window, queue: .main) { [weak self] _ in
                MainActor.assumeIsolated { self?.close() }
            },
        ]
        if window.isKeyWindow { app.becameKey(self) }
        app.attached(self, to: window)
    }

    /// The window closed: stop following its conversation, let go of its
    /// web views, and leave the app's windows.
    func close() {
        guard !closed else { return }
        closed = true
        closeSplit()
        for observer in windowObservers { NotificationCenter.default.removeObserver(observer) }
        windowObservers = []
        if let timeline { app.timelines.stop(core: core, sessionId: timeline.sessionId, owner: self) }
        timeline = nil
        parked = [:]
        reveal = nil
        quickJumpShown = false
        for id in Array(scenePages.keys) { dropScenePage(id) }
        closeThreadFocus()
        for page in [madePage, madeFocusPage].compactMap({ $0 }) {
            page.web.stopLoading()
            page.web.configuration.userContentController.removeAllScriptMessageHandlers()
            page.web.removeFromSuperview()
        }
        madePage = nil
        madeFocusPage = nil
        app.unregister(self)
    }

    func show(_ section: Section) {
        place = .section(section)
        showWindow()
    }

    /// Bring this window forward, on whatever it last showed.
    func showWindow() {
        if let window {
            if window.isMiniaturized { window.deminiaturize(nil) }
            window.makeKeyAndOrderFront(nil)
        }
        NSApplication.shared.activate()
    }

    /// The home view itself: everything that waits, no thread open.
    func showHome() {
        place = .section(.inbox)
        showWindow()
    }

    // MARK: Actions

    /// Try to reach the daemon now rather than after the current wait.
    func reconnect() { app.reconnect(report: self) }

    func refresh() { app.refresh(report: self) }

    /// Read the open thread (which marks it seen). Called when it is
    /// chosen and whenever its row says something new was said.
    func deskItem(_ entry: DocketEntry) async throws -> DeskItemView {
        guard let core else { throw CoreError.NotStarted }
        return try await core.deskItem(committee: entry.committee, seq: entry.seq)
    }

    func newDeskActionId() throws -> String {
        guard let core else { throw CoreError.NotStarted }
        return core.newDeskActionId()
    }

    /// Decide an item on the Speaker's desk: forward, refuse, answer as the
    /// Speaker, or close. A retry sends the same `id`.
    func decideDeskItem(_ entry: DocketEntry, itemId: String, id: String, choice: DeskChoice) async throws -> DeskOutcomeView {
        guard let core else { throw CoreError.NotStarted }
        let verified = try await app.verifyUser(L("remote.verify.desk"))
        return try await core.deskDecide(committee: entry.committee, seq: entry.seq, itemId: itemId, id: id, decision: choice, userVerified: verified)
    }

    /// One-step confirm/refuse for a desk item from the Inspector context menu.
    func quickDecideDesk(_ entry: DocketEntry, authorize: Bool) async {
        await run("desk:\(entry.committee):\(entry.seq)") { core in
            let detail = try await core.deskItem(committee: entry.committee, seq: entry.seq)
            let actionId = core.newDeskActionId()
            let choice: DeskChoice
            if authorize {
                if detail.actions.contains(.forwardAndAuthorize) {
                    choice = .forwardAndAuthorize(note: nil)
                } else {
                    choice = .forward
                }
            } else {
                choice = .refuse(reason: L("desk.refuse_title"))
            }
            _ = try await core.deskDecide(
                committee: entry.committee,
                seq: entry.seq,
                itemId: detail.eventId,
                id: actionId,
                decision: choice,
                userVerified: app.verifyUser(L("remote.verify.desk"))
            )
        }
    }

    /// Toggle local receiver-side opt-in bypass for unverified cross-committee execution requests.
    func setUnsafeIgnoreExecutionAuth(_ enabled: Bool) async -> Bool {
        await app.setUnsafeIgnoreExecutionAuth(enabled, report: self)
    }

    func loadThread(_ row: InboxThread) async {
        await loadThread(committee: row.committee, root: row.root)
    }

    /// A thread a link showed without the person's click: read without
    /// moving its read marker, until they open it themselves.
    @ObservationIgnored var unreadShown: String?

    func loadThread(committee: String, root: UInt64) async {
        guard let core else { return }
        let key = "\(committee):\(root)"
        let peek = unreadShown == key
        do {
            let view = try await Perf.measure("thread", "#\(root)") {
                peek ? try await core.threadPeek(committee: committee, thread: root)
                    : try await core.thread(committee: committee, thread: root)
            }
            guard selectedThread == key else { return }
            thread = view
            threadError = nil
        } catch {
            guard selectedThread == key else { return }
            threadError = describe(error)
        }
    }

    /// The thread shown for `row`: the one read for it, if that is it.
    func threadView(for row: InboxThread) -> ThreadView? {
        readThread(committee: row.committee, root: row.root)
    }

    // MARK: Thread focus

    /// Open a thread over this pane's page, iMessage-style: the page stays
    /// (scrolled where it was) behind a frosted backdrop, nothing is pushed
    /// on the stack, and the inspector follows the thread until it closes.
    func openThreadFocus(committee: String, seq: UInt64) {
        let next = FocusedThread(committee: committee, seq: seq)
        guard focusedThread != next else { return }
        focusedThread = next
        focusedThreadError = nil
        if let view = focusedThreadView, view.committee != committee || view.root != seq {
            focusedThreadView = nil
        }
        Task { await loadFocusedThread() }
    }

    /// Back to the page under the focused thread, as it was.
    func closeThreadFocus() {
        guard focusedThread != nil || focusedThreadView != nil || focusedThreadError != nil else { return }
        focusedThread = nil
        focusedThreadView = nil
        focusedThreadError = nil
    }

    /// Leave the overlay for the focused thread's own page.
    func expandThreadFocus() {
        guard let focus = focusedThread else { return }
        closeThreadFocus()
        openThread(committee: focus.committee, root: focus.seq)
    }

    /// Read the focused thread (the person opened it: it is marked read).
    func loadFocusedThread() async {
        guard let core, let focus = focusedThread else { return }
        do {
            let view = try await core.thread(committee: focus.committee, thread: focus.seq)
            guard focusedThread == focus else { return }
            focusedThreadView = view
            focusedThreadError = nil
            threads.remember(view)
            threads.markSeen(focus.key)
        } catch {
            guard focusedThread == focus else { return }
            focusedThreadError = describe(error)
        }
    }

    /// Reply in the focused thread with what is written to it.
    func sendFocusedReply() async {
        guard let focus = focusedThread else { return }
        let key = draftKey(.thread(committee: focus.committee, root: focus.seq))
        let body = input.draft(key).text
        if await reply(committee: focus.committee, root: focus.seq, body: body, key: focus.key) {
            input.clearSent(key, text: body)
            await loadFocusedThread()
        }
    }

    func sendReply(_ thread: InboxThread) async {
        await sendReply(committee: thread.committee, root: thread.root)
    }

    /// Reply in a thread with what is written to it.
    func sendReply(committee: String, root: UInt64) async {
        let key = draftKey(.thread(committee: committee, root: root))
        let body = input.draft(key).text
        if await reply(committee: committee, root: root, body: body, key: "\(committee):\(root)") {
            input.clearSent(key, text: body)
            if let row = row("\(committee):\(root)") {
                await loadThread(row)
            } else {
                await loadThread(committee: committee, root: root)
            }
        }
    }

    /// Reply in a thread as the person; `key` is the row that waits.
    @discardableResult
    func reply(committee: String, root: UInt64, body: String, key: String) async -> Bool {
        guard !body.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            actionError = L("error.empty_reply")
            return false
        }
        return await run(key) { core in
            try await core.reply(committee: committee, thread: root, body: body)
        }
    }

    func take(_ thread: InboxThread) async {
        await take(committee: thread.committee, root: thread.root)
    }

    func take(committee: String, root: UInt64) async {
        await run("\(committee):\(root)") { core in
            try await core.take(committee: committee, thread: root)
        }
    }

    func close(_ thread: InboxThread) async {
        await close(committee: thread.committee, root: thread.root)
    }

    @discardableResult
    func close(committee: String, root: UInt64) async -> Bool {
        let ok = await run("\(committee):\(root)") { core in
            try await core.close(committee: committee, thread: root)
        }
        if ok { await threads.refresh(committee) }
        return ok
    }

    @discardableResult
    func markRead(committee: String, root: UInt64, seen: UInt64) async -> Bool {
        let ok = await run("\(committee):\(root)") { core in
            try await core.markRead(committee: committee, thread: root, seen: seen)
        }
        if ok { threads.markSeen("\(committee):\(root)") }
        return ok
    }

    func accept(_ thread: InboxThread) async {
        await accept(committee: thread.committee, root: thread.root)
    }

    @discardableResult
    func accept(committee: String, root: UInt64) async -> Bool {
        let ok = await run("\(committee):\(root)") { core in
            try await core.accept(committee: committee, thread: root)
        }
        if ok {
            await threads.refresh(committee)
            await loadThread(committee: committee, root: root)
        }
        return ok
    }

    @discardableResult
    func setAlias(senator: String, alias: String, committee: String?) async -> Bool {
        let trimmed = alias.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return false }
        return await run("alias:\(senator)") { core in
            try await core.setAlias(senator: senator, alias: trimmed, committee: committee)
        }
    }

    /// Whether the open conference is to be read again on a new state: its
    /// summary changed (a round, a seat, its state, a report), or it was
    /// last read a while ago (a post the summary does not carry). Not on
    /// every snapshot of unrelated sessions.
    private func conferenceChanged(_ id: String) -> Bool {
        let summary = state.conferences.first { $0.id == id }
        let now = ContinuousClock.now
        if let seen = conferenceSeen, seen.id == id, seen.summary == summary,
           now - seen.at < .seconds(5) {
            return false
        }
        conferenceSeen = (id, summary, now)
        return true
    }

    func loadConference(_ id: String) async {
        guard let core else { return }
        do {
            let detail = try await core.conferenceDetail(id: id)
            guard case let .conference(current) = place, current == id else { return }
            conference = detail
            conferenceError = nil
        } catch {
            guard case let .conference(current) = place, current == id else { return }
            conferenceError = describe(error)
        }
    }

    func startConference(_ id: String) async {
        await run("conf:\(id)") { core in
            _ = try await core.startConference(id: id)
        }
        await loadConference(id)
    }

    func sendConferenceMessage(_ id: String) async {
        let key = draftKey(.conference(id))
        let body = input.draft(key).text
        guard !body.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            actionError = L("error.empty_reply")
            return
        }
        var updated: ConferenceDetailView?
        let ok = await run("conf:\(id)") { core in
            updated = try await core.postConferenceMessage(id: id, body: body)
        }
        if ok {
            input.clearSent(key, text: body)
            if let updated { conference = updated }
        }
    }

    func adjournConference(_ id: String, summary: String, decisions: [String]) async {
        let ok = await run("conf:\(id)") { core in
            _ = try await core.adjournConference(id: id, summary: summary, decisions: decisions)
        }
        if ok {
            await loadConference(id)
        }
    }

    @discardableResult
    func decide(_ approval: ApprovalRequest, _ decision: ApprovalDecision) async -> Bool {
        await run("approval:\(approval.id)") { core in
            try await core.approve(
                id: approval.id, decision: decision,
                userVerified: app.verifyUser(L("remote.verify.approval"))
            )
        }
    }

    /// Open a hosted session's built-in terminal inside this window.
    func attach(_ session: HostedSession) {
        if sessionViewMode == .chat {
            sessionViewMode = .terminal
        }
        select(.session(session.sessionId))
        showWindow()
    }

    /// Force Stop: end its terminal now, without waiting for a checkpoint.
    @discardableResult
    func stop(_ session: HostedSession) async -> Bool {
        await run("session:\(session.label)") { core in
            try await core.stopSession(label: session.label)
        }
    }

    /// Answer the permission prompt waiting in a hosted terminal, as the
    /// person: the daemon answers it as they would there, and notes it in
    /// the committee log.
    @discardableResult
    func decide(_ session: HostedSession, _ decision: ApprovalDecision) async -> Bool {
        await run("session:\(session.label)") { core in
            try await core.approveSession(
                label: session.label, decision: decision,
                userVerified: app.verifyUser(L("remote.verify.approval"))
            )
        }
    }

    /// Stop, as the person sees it: ask it for a checkpoint, then stop it;
    /// `resumeAny` brings it back where it was.
    @discardableResult
    func pause(_ session: HostedSession) async -> Bool {
        await run("session:\(session.label)") { core in
            try await core.pauseSession(label: session.label)
        }
    }

    /// Say what the person wrote to a session's senator, as them: a note in
    /// its committee's log, delivered to the session.
    func say(to session: SessionLine) async {
        let key = draftKey(.session(session.sessionId))
        let draft = input.draft(key)
        let text = draft.text
        let files = draft.attachments
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !files.isEmpty else {
            actionError = L("error.empty_reply")
            return
        }
        if await sendSessionNote(to: session, text: text, files: files) {
            input.clearSent(key, text: text, attachments: files)
        }
    }

    /// Post the session composer’s note, including any staged attachments.
    func sendSessionNote(to session: SessionLine, text: String, files: [Attachment]) async -> Bool {
        let id = session.sessionId
        let key = "say:\(id)"
        guard !isBusy(key) else { return false }
        var sent: SentNote?
        var body = text
        guard await run(key, { core in
            // Each file staged in the session's drops, one after another;
            // the note names where the agent reads them.
            let paths = try await self.stage(files, sessionId: id, core: core)
            body = Attachment.noteBody(text, paths: paths)
            sent = try await core.say(sessionId: id, body: body)
        }), let sent else { return false }
        app.sentNotes[id, default: []].append(
            SentLocal(committee: sent.committee, seq: sent.seq, text: body, at: Date())
        )
        // Not delivered by then: shown as queued.
        Task { @MainActor [weak app] in
            try? await Task.sleep(for: .seconds(21))
            if let notes = app?.sentNotes[id] { app?.sentNotes[id] = notes }
        }
        return true
    }

    /// The notes sent to a session still to show: those its conversation
    /// does not carry yet (as a card with the same committee and seq).
    /// What it carries is dropped.
    func unconfirmed(_ sessionId: String, in items: [TimelineEntry]) -> [SentLocal] {
        guard let notes = sentNotes[sessionId], !notes.isEmpty else { return [] }
        let carried = Set(items.compactMap { item -> String? in
            guard case let .senate(m) = item.body, let c = m.committee, let seq = m.seq else { return nil }
            return "\(c)#\(seq)"
        })
        let left = notes.filter { !carried.contains("\($0.committee)#\($0.seq)") }
        if left.count != notes.count {
            // Not during the view update that asked: on the next turn.
            Task { @MainActor in self.app.sentNotes[sessionId] = left.isEmpty ? nil : left }
        }
        return left
    }

    @discardableResult
    func restore(_ session: HostedSession) async -> Bool {
        await run("session:\(session.label)") { core in
            try await core.restoreSession(label: session.label)
        }
    }

    @discardableResult
    func resume(_ session: HostedSession) async -> Bool {
        await run("session:\(session.label)") { core in
            try await core.resumeSession(label: session.label)
        }
    }

    /// The one Resume a stopped session offers: a paused or hibernated one
    /// resumes/wakes via `resumeSession`, a stopped or ended one is restored.
    @discardableResult
    func resumeAny(_ session: HostedSession) async -> Bool {
        if session.paused || session.hibernated { return await resume(session) }
        return await restore(session)
    }

    /// The control plane's machines as last read (`AppModel.clusterMachines`).
    var machines: [MachineSummary] { app.clusterMachines }
    var hereMachineName: String? { app.hereMachineName }
    var hasMultipleMachines: Bool { app.hasMultipleMachines }
    func isSessionOnThisMac(_ session: SessionLine) -> Bool { app.isSessionOnThisMac(session) }
    func refreshMachines() async { await app.refreshMachines() }

    /// The launch profiles the daemon's machine has (none when it cannot say).
    func launchProfiles() async -> [LaunchProfileView] {
        guard let core else { return [] }
        return (try? await core.launchProfiles()) ?? []
    }

    /// Start a hosted session on `committee` in `cwd`, as the person: with a
    /// launch profile or a runtime, an optional alias and first prompt, on
    /// `machine` (nil: the daemon's own). Nil when it did not start
    /// (`actionError` says why).
    func spawnSession(
        committee: String, profile: String?, runtime: String?, cwd: String, alias: String?, prompt: String?,
        machine: String? = nil
    ) async -> SpawnedSession? {
        var spawned: SpawnedSession?
        _ = await run("spawn:\(committee)") { core in
            spawned = try await core.spawnSession(
                committee: committee, profile: profile, runtime: runtime, cwd: cwd, alias: alias, prompt: prompt,
                machine: machine)
        }
        if let warning = spawned?.modelWarning { actionError = warning }
        return spawned
    }

    /// Open a session just started once this machine lists it (the daemon
    /// publishes its sessions a moment after it starts one; ten seconds at
    /// most).
    func openWhenListed(_ sessionId: String) async {
        for _ in 0..<100 where session(sessionId) == nil {
            try? await Task.sleep(for: .milliseconds(100))
        }
        if session(sessionId) != nil { place = .session(sessionId) }
    }

    /// Every directory a session on this machine runs in, for choosing
    /// where a new one starts.
    var sessionDirectories: [String] {
        Array(Set(state.sessions.map(\.dir))).sorted()
    }

    /// The directories sessions on `machine` run in (nil: the daemon's
    /// own machine), for choosing where a new one starts there.
    func sessionDirectories(on machine: String?) -> [String] {
        let target = machine ?? hereMachineName
        var dirs = Set<String>()
        for group in state.groups {
            for line in group.sessions where !line.dir.isEmpty {
                let on = line.machine ?? hereMachineName
                if on == target || (line.machine == nil && machine == nil) { dirs.insert(line.dir) }
            }
        }
        return dirs.sorted()
    }

    private func runInTerminal(_ command: (any AppCoreProtocol) throws -> TerminalCommand) {
        guard let core else { return }
        do {
            try Terminal.run(command(core))
            actionError = nil
        } catch {
            actionError = describe(error)
        }
    }

    func isBusy(_ key: String) -> Bool { app.isBusy(key) }

    @discardableResult
    /// Read the archived committees (while "Show archived" is on).
    func loadArchived() async {
        guard showArchived, let core else { return }
        do {
            let names = try await core.archivedCommittees()
            if showArchived { archived = names.sorted() }
        } catch {
            actionError = describe(error)
        }
    }

    /// Unarchive a committee: the Speaker in person only, which the server
    /// checks; a refusal is shown as it says. It comes back among the
    /// committees with the core's next state.
    @discardableResult
    func unarchive(_ committee: String) async -> Bool {
        let ok = await run("unarchive:\(committee)") { core in
            try await core.unarchiveCommittee(committee: committee)
        }
        if ok { archived.removeAll { $0 == committee } }
        await loadArchived()
        return ok
    }

    @discardableResult
    func makeCommitteePrivate(_ committee: String) async -> Bool {
        await run("privacy:\(committee)") { core in
            _ = try await core.makeCommitteePrivate(committee: committee)
        }
    }

    @discardableResult
    func makeCommitteePublic(_ committee: String) async -> Bool {
        await run("privacy:\(committee)") { core in
            _ = try await core.makeCommitteePublic(
                committee: committee, userVerified: app.verifyUser(L("remote.verify.privacy"))
            )
        }
    }

    @discardableResult
    func addPrivateMember(_ committee: String, member: String) async -> Bool {
        await run("privacy-member:\(committee):\(member)") { core in
            _ = try await core.addPrivateMember(
                committee: committee, member: member,
                userVerified: app.verifyUser(L("remote.verify.privacy"))
            )
        }
    }

    @discardableResult
    func removePrivateMember(_ committee: String, member: String) async -> Bool {
        await run("privacy-member:\(committee):\(member)") { core in
            _ = try await core.removePrivateMember(committee: committee, member: member)
        }
    }

    @discardableResult
    func unseatSenator(_ session: SessionLine) async -> Bool {
        guard let committee = session.committee else { return false }
        let senator = Mentions.id(session.mention)
        return await run("unseat:\(committee):\(senator)") { core in
            try await core.unseatSenator(
                committee: committee, senator: senator,
                userVerified: app.verifyUser(L("remote.verify.unseat"))
            )
        }
    }

    /// Run an action on the core, its error shown in this window.
    @discardableResult
    func run(_ key: String, _ op: (any AppCoreProtocol) async throws -> Void) async -> Bool {
        await app.run(key, report: self, op)
    }
}

extension ConferenceSummaryView {
    var isActive: Bool { state == "convening" || state == "in_session" }
    var seatedCount: Int { seats.count { $0.participant != nil } }
}

extension ConferenceSeatView {
    var committeeLabel: String { committee ?? target }
}

/// What the core tells the app, in the order it says it.
enum CoreEvent: Sendable {
    case state(AppState)
    case approval(ApprovalRequest)
    case person(PersonNote)
    case prompt(HostedSession)
}

/// The core's listener: called on the core's threads, it only yields each
/// callback into the stream `CoreStore` reads on the main actor. States
/// newest-only: one that arrives while another waits replaces it
/// (`Latest`), so a main actor busy with a frame never works through a
/// backlog of stale snapshots one by one.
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

/// An error as the user should read it. What the core words (`Invalid`,
/// `Failed`) is already in the app's language.
func describe(_ error: Error) -> String {
    switch error {
    case let e as CoreError:
        switch e {
        case .NotStarted: L("error.not_started")
        case .AlreadyStarted: L("error.already_started")
        case let .Invalid(message), let .Failed(message), let .Setup(message), let .Stale(message): message
        }
    default:
        error.localizedDescription
    }
}

extension AppState {
    /// Before the core's first snapshot.
    nonisolated static let placeholder = AppState(
        online: false,
        offlineReason: nil,
        person: nil,
        senates: [],
        agents: [],
        menu: MenuState(
            title: L("menu.offline"),
            tooltip: L("menu.offline"),
            pending: L("menu.daemon_down"),
            lines: [],
            docket: nil,
            prompts: nil,
            badge: nil
        ),
        inbox: [],
        commissions: [],
        inboxFeed: InboxFeed(items: [], counts: InboxCounts(all: 0, needsMe: 0, sent: 0, gates: 0, proposals: 0)),
        approvals: [],
        codex: [],
        docket: [],
        sessions: [],
        groups: [],
        counts: Counts(threads: 0, approvals: 0, codex: 0, docket: 0, prompts: 0, forPerson: 0, pending: 0),
        unsafeIgnoreExecutionAuth: false,
        conferences: [],
        lastError: nil
    )
}

extension ConferenceSummaryView: @retroactive Identifiable {}

extension InboxThread {
    /// A thread that is in no inbox, as its read says: its title, kind and
    /// state, and nothing waiting on anyone.
    init(read view: ThreadView) {
        let root = view.events.first { $0.seq == view.root } ?? view.events.first
        self.init(
            committee: view.committee, root: view.root, updated: view.events.last?.seq ?? view.root,
            title: view.title, kind: root?.kind ?? "", kindLabel: view.kindLabel,
            state: view.state ?? "active", stateLabel: view.stateLabel ?? "",
            from: root?.by ?? "", onBehalfOf: nil, to: root?.to ?? [], since: root?.at ?? .now,
            owner: nil, triage: nil, triageLabel: nil, reason: nil, escalatedTo: nil, takeover: nil,
            answered: false, forPerson: false, asker: root?.by ?? "", forAgents: [], escalated: false,
            toDecide: false, unread: false, newsFrom: nil, newsKind: nil, newsKindLabel: nil, newsLine: nil,
            phase: view.phase, artifacts: view.artifacts, nextOwner: view.nextOwner,
            awaitingAcceptance: view.awaitingAcceptance, linkedDownstream: nil)
    }
}

extension InboxThread: @retroactive Identifiable {
    /// Unique across committees: what drafts and busy rows are keyed by.
    var key: String { "\(committee):\(root)" }
    public var id: String { key }
}

extension ApprovalRequest: @retroactive Identifiable {}

extension CodexThreadInfo: @retroactive Identifiable {
    public var id: String { thread }
}

extension SenateInfo: @retroactive Identifiable {
    public var id: String { key }
}

extension AgentInfo: @retroactive Identifiable {
    public var id: String { "\(senate)|\(path)" }
}

extension CommitteeLine: @retroactive Identifiable {
    public var id: String { "\(agent)|\(committee)" }
}

extension DocketSenate: @retroactive Identifiable {
    public var id: String { senate }
}

extension DocketCommittee: @retroactive Identifiable {
    public var id: String { committee }
}

extension DocketEntry: @retroactive Identifiable {
    public var id: String { "\(committee):\(seq)" }
}

extension RosterCommittee: @retroactive Identifiable {
    public var id: String { committee }
}

extension RosterMember: @retroactive Identifiable {
    public var id: String { senatorId }
}

extension SeatLine: @retroactive Identifiable {
    public var id: String { agent }
}

extension SessionLine {
    /// Short session name inside a committee section (e.g. `main` instead of
    /// `commons::main` when inside `commons`; falls back to `displayName` if
    /// there is no committee or no matching prefix).
    var shortDisplayName: String {
        shortSessionName(displayName: displayName, committee: committee)
    }

    func shortDisplayName(in groupCommittee: String?) -> String {
        shortSessionName(displayName: displayName, committee: groupCommittee ?? committee)
    }
}

/// A note sent to a session from the app, until its conversation shows it.
struct SentLocal: Equatable {
    let committee: String
    let seq: UInt64
    let text: String
    let at: Date

    /// Not delivered after a little while: the session is not taking it
    /// now (stopped, busy); it waits in its queue.
    func queued(now: Date) -> Bool { now.timeIntervalSince(at) > 20 }
}
