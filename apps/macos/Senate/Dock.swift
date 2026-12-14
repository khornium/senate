import AppKit
import SenateCore
import SwiftUI

/// Whether Senate shows in the Dock, and what that makes of it.
///
/// The bundle declares `LSUIElement` (menu-bar only), so nothing is in the
/// Dock until the app says so. At launch, in `applicationWillFinishLaunching`
/// (before the Dock is told the app is running), the setting picks the
/// policy: shown in the Dock (on, the default, also when nothing is stored
/// yet) makes it a regular app from its first frame, with a Dock icon, the
/// app switcher and a main menu; off leaves it menu-bar only, with no icon
/// flashing at launch. Changing the setting applies at once.
enum Dock {
    nonisolated static let key = "showInDock"

    /// The setting; on when nothing is stored (people upgrading included).
    nonisolated static func showsInDock(_ defaults: UserDefaults = .standard) -> Bool {
        defaults.object(forKey: key) == nil ? true : defaults.bool(forKey: key)
    }

    /// The activation policy for the setting.
    nonisolated static func policy(showInDock: Bool) -> NSApplication.ActivationPolicy {
        showInDock ? .regular : .accessory
    }

    /// Apply the setting to the running app.
    static func apply(showInDock: Bool) {
        let app = NSApplication.shared
        guard app.activationPolicy() != policy(showInDock: showInDock) else { return }
        app.setActivationPolicy(policy(showInDock: showInDock))
        if showInDock {
            // Made regular while running: come forward, so the menu bar is
            // Senate's and the windows stay in front.
            app.activate()
        }
    }

    /// The number beside the Dock icon: what waits on you, as beside the
    /// status item; none at zero.
    static func badge(_ count: Int) {
        let label = count > 0 ? String(count) : nil
        if NSApplication.shared.dockTile.badgeLabel != label {
            NSApplication.shared.dockTile.badgeLabel = label
        }
    }
}

/// The app's delegate: the policy before launch, the window on a Dock click,
/// and the status item kept when the last window closes.
final class AppDelegate: NSObject, NSApplicationDelegate {
    /// The one delegate. `NSApplication.shared.delegate` is SwiftUI's
    /// adaptor, not this, so the app reaches it here.
    private(set) static weak var shared: AppDelegate?

    override init() {
        super.init()
        Self.shared = self
    }

    /// Set by `SenateApp` once its model exists; links that came first
    /// are routed then.
    var app: AppModel? {
        didSet {
            guard let app, !early.isEmpty else { return }
            let waiting = early
            early = []
            route(waiting, in: app)
        }
    }
    /// `senate://` links delivered before the store was set (a link that
    /// launched the app).
    private var early: [URL] = []

    /// `senate://open/v1/…` links from the system: to the one router.
    /// They carry no proof of a click, so the router bounds activation.
    func application(_ application: NSApplication, open urls: [URL]) {
        guard let app else {
            early.append(contentsOf: urls.prefix(8))
            return
        }
        route(urls, in: app)
    }

    /// Links to the front window's router (a new window's, with none open);
    /// the router brings forward a window already showing where one leads.
    private func route(_ urls: [URL], in app: AppModel) {
        if let front = app.front {
            for url in urls { front.links.open(LinkRouter.delivered(url), provenance: .system) }
            return
        }
        app.withWindow { window in
            for url in urls { window.links.open(LinkRouter.delivered(url), provenance: .system) }
        }
    }

    /// The system's "open this URL" Apple Event, taken here rather than by
    /// SwiftUI (which would not route it to a menu-bar app's one window).
    @objc func openURLEvent(_ event: NSAppleEventDescriptor, reply: NSAppleEventDescriptor) {
        guard let text = event.paramDescriptor(forKeyword: keyDirectObject)?.stringValue,
              let url = URL(string: text) else { return }
        application(NSApplication.shared, open: [url])
    }

    func applicationWillFinishLaunching(_ notification: Notification) {
        NSApplication.shared.setActivationPolicy(Dock.policy(showInDock: !CoreStore.headless && Dock.showsInDock()))
    }

    /// Links: this handler, installed once SwiftUI has set up its own.
    func applicationDidFinishLaunching(_ notification: Notification) {
        NSAppleEventManager.shared().setEventHandler(
            self, andSelector: #selector(openURLEvent(_:reply:)),
            forEventClass: AEEventClass(kInternetEventClass), andEventID: AEEventID(kAEGetURL))
    }

    /// A click on the Dock icon brings the window back.
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
        if !hasVisibleWindows { app?.withWindow { _ in } }
        return true
    }

    /// Closing the window leaves the app running in the menu bar; ⌘Q quits.
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        false
    }
}

/// The main menu, while Senate is in the Dock. About with Senate's own
/// credits and Check for Updates…; the View menu's sections, Refresh and Find; the Session menu's
/// view modes (⌃⌘1–2), Stop (⌘.), Resume (⇧⌘R) and copies. Settings…, Quit,
/// Close, Edit (copy, paste, select all), Window and Help are the system's.
/// The same shortcuts work menu-bar only, from the window's own buttons.
struct SenateCommands: Commands {
    let app: AppModel
    /// The focused main window's store: what these commands act on.
    @FocusedValue(\.windowStore) private var focused

    /// The window acted on: the focused one, else the one last used.
    private var store: CoreStore? { focused ?? app.front }

    /// Do `body` in the window acted on, brought forward; with none open,
    /// in a new one.
    private func inWindow(_ body: @escaping (CoreStore) -> Void) {
        if let store {
            body(store)
            store.showWindow()
        } else {
            app.withWindow(body)
        }
    }

    var body: some Commands {
        CommandGroup(replacing: .appInfo) {
            Button(L("menu.about")) { About.show() }
            Button(L("update.check")) { Task { await AppUpdater.shared.check(manual: true) } }
                .disabled(AppUpdater.shared.busy)
        }
        CommandGroup(replacing: .help) {
            Button(L("menu.help")) {
                if let url = URL(string: "https://senate.elata.ai/docs/") {
                    NSWorkspace.shared.open(url)
                }
            }
        }
        // File: New Window (⌘N) opens on the Inbox; New Tab (⌘T) beside
        // the window acted on, in its tab bar; New Session… (⇧⌘N).
        CommandGroup(replacing: .newItem) {
            Button(L("window.new")) { app.openNewWindow() }
                .keyboardShortcut("n")
            Button(L("window.new_tab")) { app.openNewTab(from: store) }
                .keyboardShortcut("t")
            Divider()
            Button(L("sidebar.new_session_menu")) {
                inWindow { s in
                    if let committee = s.defaultSpawnCommittee {
                        s.spawnTarget = SpawnTarget(committee: committee)
                    }
                }
            }
            .keyboardShortcut("n", modifiers: [.command, .shift])
            .disabled(!app.state.online || store?.defaultSpawnCommittee == nil)
        }
        // Edit: Find in conversation or History (⌘F / ⌘G / ⇧⌘G).
        CommandGroup(after: .textEditing) {
            Divider()
            let canFindInConversation = store?.activeConversationPage != nil
            let canFindInHistory = store?.activePane.place == .section(.history)
            let findPage = store?.activeConversationPage
            let hasFindQuery = !(findPage?.find.query.isEmpty ?? true)
            Button(LFallback("menu.find", "Find…")) {
                if let page = store?.activeConversationPage {
                    page.showFind()
                } else if store?.activePane.place == .section(.history) {
                    store?.historyFindRequests += 1
                }
            }
            .keyboardShortcut("f")
            .disabled(!canFindInConversation && !canFindInHistory)
            Button(LFallback("menu.find_next", "Find Next")) {
                if let page = store?.activeConversationPage {
                    page.search(page.find.query, forward: true, again: true)
                }
            }
            .keyboardShortcut("g")
            .disabled(!hasFindQuery)
            Button(LFallback("menu.find_previous", "Find Previous")) {
                if let page = store?.activeConversationPage {
                    page.search(page.find.query, forward: false, again: true)
                }
            }
            .keyboardShortcut("g", modifiers: [.command, .shift])
            .disabled(!hasFindQuery)
        }
        CommandGroup(before: .sidebar) {
            Button(CoreStore.Section.inbox.title) {
                inWindow { $0.select(.section(.inbox)) }
            }
            .keyboardShortcut("1", modifiers: .command)
            Button(L("sidebar.secretary")) {
                inWindow { $0.select(.secretary) }
            }
            .keyboardShortcut("2", modifiers: .command)
            Button(L("sidebar.committees")) {
                inWindow { $0.focusCommittees() }
            }
            .keyboardShortcut("3", modifiers: .command)
            Button(L("tab.history")) {
                inWindow { $0.select(.section(.history)) }
            }
            .keyboardShortcut("4", modifiers: .command)
            Divider()
            Toggle(L("roster.show_inactive"), isOn: Binding(
                get: { app.showInactive },
                set: { app.showInactive = $0 }
            ))
            Toggle(L("roster.show_archived"), isOn: Binding(
                get: { store?.showArchived ?? false },
                set: { next in inWindow { $0.showArchived = next } }
            ))
            Toggle(L("privacy.hide_private"), isOn: Binding(
                get: { app.hidePrivate },
                set: { app.hidePrivate = $0 }
            ))
            .keyboardShortcut("p", modifiers: [.command, .shift])
            Divider()
            Button(L("nav.back")) { store?.back() }
                .keyboardShortcut("[")
                .disabled(store?.canGoBack != true)
            Divider()
            Button(L("toolbar.refresh")) {
                if app.state.online { app.refresh(report: store) } else { app.reconnect(report: store) }
            }
            .keyboardShortcut("r")
            Button(L("quickjump.title")) {
                inWindow { $0.quickJumpShown.toggle() }
            }
            .keyboardShortcut("k")
            Button(LFallback("input.summon", "Ask Secretary")) {
                inWindow { $0.summonSecretary() }
            }
            .keyboardShortcut("j")
            Divider()
            Button(LFallback("view.zoom_in", "Bigger")) { app.zoomIn() }
                .keyboardShortcut("+", modifiers: .command)
                .disabled(!app.canZoomIn)
            Button(LFallback("view.zoom_out", "Smaller")) { app.zoomOut() }
                .keyboardShortcut("-", modifiers: .command)
                .disabled(!app.canZoomOut)
            Button(LFallback("view.zoom_reset", "Actual Size")) { app.resetZoom() }
                .keyboardShortcut("0", modifiers: .command)
                .disabled(app.isDefaultZoom)
            Divider()
            Button(L(store?.inspectorPresented == true ? "inspector.hide" : "inspector.show")) {
                store?.inspectorShown.toggle()
            }
            .keyboardShortcut("i", modifiers: [.command, .option])
            .disabled(store?.inspectorLayout.tabs.isEmpty ?? true)
            let canOpenSplit = activeSession != nil
                && store?.split == nil
                && ((store?.detailWidth ?? 0) == 0 || (store?.detailWidth ?? 0) >= SplitPaneLayout.minSplitWidth)
            Button(L("session.open_split")) {
                if let s = activeSession { store?.openSplit(s.sessionId) }
            }
            .disabled(!canOpenSplit)
            Button(L("split.close")) { store?.closeSplit() }
                .keyboardShortcut("w", modifiers: [.control, .command])
                .disabled(store?.split == nil)
            Divider()
        }
        CommandMenu(LFallback("menu.session", "Session")) {
            let active = activeSession
            let hosted = active?.hosted
            let busy = hosted.map { app.isBusy("session:\($0.label)") } ?? false
            let online = app.state.online
            // A session with no running terminal shows its conversation;
            // an A2A seat has none at all. Keep every menu item visible and
            // disabled when inactive rather than hiding items dynamically.
            let terminal = online && active?.terminalAvailable == true && active?.isA2A != true
            // The focused pane's: a split pane has its own, else this window's.
            let split = store?.splitFocused == true ? store?.split : nil
            SessionModeItems(
                mode: Binding(
                    get: { terminal ? split?.mode ?? store?.sessionViewMode ?? .chat : .chat },
                    set: {
                        if let split {
                            split.mode = $0
                        } else {
                            store?.sessionViewMode = $0
                        }
                    }
                ),
                enabled: terminal
            )
            Divider()
            let canStop = hosted?.running == true && !busy && online
            let canResume = hosted != nil && hosted?.running == false && !busy && online
            Button(L("session.stop")) {
                if let h = hosted { Task { await store?.activePane.pause(h) } }
            }
            .keyboardShortcut(SessionShortcut.stop)
            .disabled(!canStop)
            Button(L("session.force_stop")) {
                if let h = hosted { Task { await store?.activePane.stop(h) } }
            }
            .disabled(!canStop)
            Button(L("session.resume")) {
                if let h = hosted { Task { await store?.activePane.resumeAny(h) } }
            }
            .keyboardShortcut(SessionShortcut.resume)
            .disabled(!canResume)
            Divider()
            let alias: String? = (active?.hosted?.label).flatMap { Mentions.isAlias($0) ? $0 : nil }
            Button(L("copy.senator_alias")) {
                if let alias { Mentions.copyText(alias) }
            }
            .keyboardShortcut(SessionShortcut.copyAlias)
            .disabled(alias == nil)
            Button(L("copy.senator_mention")) {
                if let s = active { Mentions.copyText(s.mention) }
            }
            .disabled(active == nil)
            Button(L("copy.session_id")) {
                if let s = active { Mentions.copyText(s.sessionId) }
            }
            .disabled(active == nil)
        }
        CommandMenu(LFallback("menu.actions", "Actions")) {
            let online = app.state.online
            let threadRow = store?.activeThreadRow
            let threadView = store?.activeThreadView
            let threadBusy = threadRow.map { app.isBusy($0.key) } ?? false
            let threadAwaiting = threadView?.awaitingAcceptance ?? (threadRow?.awaitingAcceptance == true)
            let threadArchived = (threadRow?.state ?? threadView?.state) == "archived"
            Button(L("commissions.accept_close")) {
                if let row = threadRow { Task { await store?.activePane.accept(row) } }
            }
            .disabled(threadRow == nil || !threadAwaiting || threadBusy || !online)
            Button(L("inbox.take")) {
                if let row = threadRow { Task { await store?.activePane.take(row) } }
            }
            .disabled(threadRow == nil || threadRow?.takeover != nil || threadBusy || !online)
            Button(LFallback("inbox.close_ellipsis", "Close…")) {
                if let row = threadRow { store?.closeThreadTarget = row }
            }
            .disabled(threadRow == nil || threadArchived || threadBusy || !online)
            Divider()
            let desk = store?.deskCommands
            Button(L("desk.forward_authorize_title")) { desk?.forwardAndAuthorize?() }
                .disabled(desk?.forwardAndAuthorize == nil || !online)
            Button(L("desk.forward_only_title")) { desk?.forwardOnly?() }
                .disabled(desk?.forwardOnly == nil || !online)
            Button(L("desk.refuse_title")) { desk?.refuse?() }
                .disabled(desk?.refuse == nil || !online)
            Divider()
            let conference = store?.activeConferenceSummary
            let confBusy = conference.map { app.isBusy("conf:\($0.id)") } ?? false
            Button(L("conference.start_without_absent")) {
                if let c = conference { Task { await store?.activePane.startConference(c.id) } }
            }
            .disabled(conference?.state != "convening" || confBusy || !online)
            Button(L("conference.adjourn")) {
                store?.conferenceAdjournRequests += 1
            }
            .disabled(conference == nil || conference?.state == "adjourned" || confBusy || !online)
        }
        CommandMenu(L("scenes.title")) {
            ForEach(app.scenes.scenes) { scene in
                Button(scene.displayName) {
                    inWindow { $0.select(.scene(scene.id)) }
                }
            }
            if !app.scenes.scenes.isEmpty { Divider() }
            Button(L("scenes.manage")) {
                inWindow { $0.select(.scenes) }
            }
        }
    }

    /// The session in the focused pane, split or not.
    private var activeSession: SessionLine? {
        guard let pane = store?.activePane, case let .session(id) = pane.place else { return nil }
        return pane.session(id)
    }
}
