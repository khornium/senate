import AppKit
import SwiftUI
import SenateCore

/// The Senate menu-bar app: a status item with the number waiting on you
/// and a menu of just those items, and windows with everything else (the
/// threads, the approvals, the sessions, the docket of a Senate your agent
/// presides over, the Senates served, Settings): as many as the person
/// opens (⌘N, ⌘T, Open in New Window), each on its own page.
/// Everything shown comes from the Rust core, through the app's one
/// `AppModel`; each window has its own `CoreStore`.
@main
struct SenateApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate
    @State private var app: AppModel

    init() {
        if ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] == nil {
            AppStorageMigration.migrateDefaults()
        }
        _app = State(initialValue: AppModel.forApp())
        Diagnostics.shared.start()
        Perf.watchMainThread()
        // Toolbar actions are icons with their titles in tooltips: show
        // those promptly (AppKit's default waits about a second).
        UserDefaults.standard.register(defaults: ["NSInitialToolTipDelay": 350])
    }

    var body: some Scene {
        MenuBarExtra(isInserted: Bindable(app).showInMenuBar) {
            MenuContent(app: app)
        } label: {
            MenuBarLabel(app: app)
        }
        // The windows wait to be opened from the menu (or ⌘N) while the menu
        // bar extra is shown; when the user hides the menu bar extra, present
        // the window at launch so the app is immediately reachable.
        WindowGroup("Senate", id: CoreStore.windowID, for: WindowTarget.self) { $target in
            // Native scrollers on lists; the conversation, the terminal and
            // scenes hide their own (the turn scrubber stands in for them).
            MainWindowScene(app: app, target: target)
                .frame(minWidth: 760, minHeight: 460)
        }
        .defaultSize(width: 1120, height: 740)
        .windowToolbarStyle(.unified)
        .defaultLaunchBehavior(app.showInMenuBar ? .suppressed : .presented)

        .commands { SenateCommands(app: app) }

        // The daemon's log, live, opened from Settings.
        Window(L("livelog.title"), id: LiveLogView.windowID) {
            LiveLogView(app: app)
        }
        .defaultSize(width: 820, height: 520)
        .windowToolbarStyle(.unifiedCompact)
        .restorationBehavior(.disabled)
        .defaultLaunchBehavior(.suppressed)

        // Software Update: what a check found, and an install's progress.
        Window(L("update.window_title"), id: AppUpdater.windowID) {
            UpdateView(updater: AppUpdater.shared)
        }
        .windowResizability(.contentSize)
        .restorationBehavior(.disabled)
        .defaultLaunchBehavior(.suppressed)

        // Remote Machines: the paired Macs, and which one the app shows.
        Window(L("remote.title"), id: RemoteMachinesView.windowID) {
            RemoteMachinesView(app: app)
        }
        .defaultSize(width: 560, height: 640)
        .restorationBehavior(.disabled)
        .defaultLaunchBehavior(.suppressed)

        Settings {
            SettingsView(app: app)
                .onAppear { delegate.app = app }
        }
        .windowResizability(.contentMinSize)
    }
}

/// One main window: its own store over the app's model, made once per
/// window, opened on its target. The menu bar's commands act on the
/// focused one; closing it lets go of what it followed.
struct MainWindowScene: View {
    let app: AppModel
    let target: WindowTarget?
    /// The window's store, made on the first body (not in `init`, which
    /// SwiftUI may call for values it throws away: a store follows what it
    /// shows from the moment it is made).
    @State private var made = Made()
    @Environment(\.openWindow) private var openWindow
    @Environment(\.openSettings) private var openSettings

    final class Made {
        var store: CoreStore?
    }

    var body: some View {
        let store = made.store ?? CoreStore(app: app, place: target?.place)
        if made.store == nil { made.store = store }
        return MainWindow(store: store)
            .focusedSceneValue(\.windowStore, store)
            .background(WindowReader { store.attach(window: $0) })
            .task {
                app.attach(openWindow: openWindow, openSettings: openSettings)
                AppDelegate.shared?.app = app
            }
    }
}

/// Hands its window to `found` once it is in one.
struct WindowReader: NSViewRepresentable {
    let found: (NSWindow) -> Void

    func makeNSView(context: Context) -> ReaderView {
        let view = ReaderView()
        view.found = found
        return view
    }

    func updateNSView(_ view: ReaderView, context: Context) {
        view.found = found
    }

    final class ReaderView: NSView {
        var found: ((NSWindow) -> Void)?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            if let window { found?(window) }
        }
    }
}

/// The status item: an icon, and the number waiting on you next to it
/// (threads, Codex approvals and terminal prompts) when there is any.
struct MenuBarLabel: View {
    let app: AppModel
    @Environment(\.openWindow) private var openWindow
    @Environment(\.openSettings) private var openSettings

    var body: some View {
        let count = app.state.online ? app.waitingCount : 0
        HStack(spacing: 3) {
            // The chamber mark, one colour (a template, as the menu bar
            // wants); dimmed while the daemon is out of reach.
            Image("SenateGlyph")
                .renderingMode(.template)
                .opacity(app.state.online ? 1 : 0.45)
            if count > 0 {
                Text(verbatim: String(count))
            }
        }
        .help(app.state.menu.tooltip)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Senate")
        .accessibilityValue(app.waitingMenu().header)
        .task {
            // Hand the model the window opener, for notifications and `SENATE_APP_SHOW`,
            // and to the delegate, for a click on the Dock icon.
            app.attach(openWindow: openWindow, openSettings: openSettings)
            AppDelegate.shared?.app = app
        }
    }
}

/// The status item's menu: up to 5 waiting items (capped so background
/// churn above 5 never rebuilds an open NSMenu), common navigation entries,
/// tools, and Quit.
struct MenuContent: View {
    let app: AppModel
    @Environment(\.openWindow) private var openWindow
    @Environment(\.openSettings) private var openSettings

    var body: some View {
        WaitingMenuBody(menu: app.waitingMenu(), app: app)
            .equatable()
        Divider()
        Button {
            // The front window, on whatever it shows; else a new one.
            app.withWindow { _ in }
        } label: {
            Label(L("menu.open"), systemImage: "macwindow")
        }
        .keyboardShortcut("o")
        Button {
            app.openNewWindow()
        } label: {
            Label(L("window.new"), systemImage: "macwindow.badge.plus")
        }
        .keyboardShortcut("n")
        Button {
            app.show(.section(.inbox))
        } label: {
            let hasInbox = app.state.online && app.count(.inbox) > 0
            Label(CoreStore.Section.inbox.title, systemImage: hasInbox ? "tray.full" : "tray")
        }
        .keyboardShortcut("1")
        Button {
            app.show(.secretary)
        } label: {
            Label(L("sidebar.secretary"), systemImage: "sparkles")
        }
        .keyboardShortcut("2")
        Button {
            app.withWindow { $0.summonSecretary() }
        } label: {
            Label(LFallback("input.summon", "Ask Secretary"), systemImage: "bubble.left.and.text.bubble.right")
        }
        .keyboardShortcut("j")
        Button {
            app.withWindow { $0.quickJumpShown = true }
        } label: {
            Label(L("quickjump.title"), systemImage: "magnifyingglass")
        }
        .keyboardShortcut("k")
        Button {
            app.show(.section(.history))
        } label: {
            Label(L("tab.history"), systemImage: "clock")
        }
        let committees = app.state.groups.compactMap(\.committee)
        if app.state.online, !committees.isEmpty {
            Menu {
                ForEach(committees, id: \.self) { committee in
                    Button(committee) {
                        app.show(.committee(committee))
                    }
                }
            } label: {
                Label(L("sidebar.committees"), systemImage: "building.columns")
            }
        }
        if !app.scenes.scenes.isEmpty {
            Menu {
                ForEach(app.scenes.scenes) { scene in
                    Button(scene.displayName) {
                        app.show(.scene(scene.id))
                    }
                }
                Divider()
                Button(L("scenes.manage")) {
                    app.show(.scenes)
                }
            } label: {
                Label(L("scenes.title"), systemImage: "square.grid.2x2")
            }
        }
        RemoteMachineMenu(app: app)
        Divider()
        Button {
            if app.state.online { app.refresh() } else { app.reconnect() }
        } label: {
            Label(L("toolbar.refresh"), systemImage: "arrow.clockwise")
        }
        .keyboardShortcut("r")
        Button {
            NSApplication.shared.activate()
            openWindow(id: LiveLogView.windowID)
        } label: {
            Label(L("livelog.title"), systemImage: "doc.text")
        }
        Button {
            Task { await AppUpdater.shared.check(manual: true) }
        } label: {
            Label(L("update.check"), systemImage: "arrow.triangle.2.circlepath")
        }
        .disabled(AppUpdater.shared.busy)
        Button {
            NSApplication.shared.activate()
            openSettings()
        } label: {
            Label(L("menu.settings"), systemImage: "gearshape")
        }
        .keyboardShortcut(",")
        Divider()
        Button {
            NSApplication.shared.terminate(nil)
        } label: {
            Label(L("menu.quit"), systemImage: "power")
        }
        .keyboardShortcut("q")
    }
}

/// Equatable waiting section for `MenuContent` so SwiftUI skips rebuilding
/// the NSMenu when the count stays above `WaitingMenu.limit` and the top
/// rows have not changed.
private struct WaitingMenuBody: View, Equatable {
    let menu: WaitingMenu
    let app: AppModel

    static func == (lhs: WaitingMenuBody, rhs: WaitingMenuBody) -> Bool {
        lhs.menu == rhs.menu
    }

    var body: some View {
        Text(verbatim: menu.header)
        ForEach(menu.rows) { row in
            Button {
                app.show(app.destination(row.item), push: true)
            } label: {
                Image(systemName: row.symbol)
                Text(verbatim: row.title)
                Text(verbatim: row.subtitle)
            }
        }
        if menu.truncated {
            Button {
                app.show(.section(.inbox))
            } label: {
                Label(L("menu.show_all"), systemImage: "tray.full")
            }
        }
    }
}

/// The standard About panel, with what Senate is.
enum About {
    static func show() {
        NSApplication.shared.activate()
        NSApplication.shared.orderFrontStandardAboutPanel(options: [
            .credits: NSAttributedString(
                string: L("about.credits"),
                attributes: [
                    .font: NSFont.systemFont(ofSize: NSFont.smallSystemFontSize),
                    .foregroundColor: NSColor.secondaryLabelColor,
                ]
            ),
        ])
    }
}
