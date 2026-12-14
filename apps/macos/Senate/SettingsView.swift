import AppKit
import ServiceManagement
import SwiftUI
import SenateCore

/// Settings (⌘,, or the sidebar's account row): a sidebar of panes, like
/// System Settings, with the app's own preferences applied at once and
/// `senate.toml` saved with Save ([`ConfigEditor`]).
struct SettingsView: View {
    let app: AppModel
    @State private var editor = ConfigEditor()
    @AppStorage(SettingsTab.defaultsKey) private var tab = SettingsTab.general
    @State private var history = SettingsHistory(start: .general)
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        NavigationSplitView {
            List(SettingsTab.allCases, id: \.self, selection: selection) { tab in
                Label(tab.title, systemImage: tab.symbol)
                    .accessibilityIdentifier("settings-tab-\(tab.rawValue)")
            }
            .listStyle(.sidebar)
            .navigationSplitViewColumnWidth(min: 188, ideal: 204, max: 230)
            .toolbar(removing: .sidebarToggle)
        } detail: {
            pane
                .id(tab)
                .transition(reduceMotion ? .identity : .opacity)
                .navigationTitle(tab.title)
                .safeAreaInset(edge: .bottom) { ConfigSaveBar(editor: editor, app: app, raw: tab == .advanced) }
                .toolbar {
                    ToolbarItemGroup(placement: .navigation) {
                        ControlGroup {
                            Button { go(history.back()) } label: {
                                Image(systemName: "chevron.left")
                            }
                            .disabled(!history.canGoBack)
                            .keyboardShortcut("[", modifiers: .command)
                            .help(L("settings.back"))
                            .accessibilityLabel(L("settings.back"))
                            Button { go(history.forward()) } label: {
                                Image(systemName: "chevron.right")
                            }
                            .disabled(!history.canGoForward)
                            .keyboardShortcut("]", modifiers: .command)
                            .help(L("settings.forward"))
                            .accessibilityLabel(L("settings.forward"))
                        }
                        .controlGroupStyle(.navigation)
                    }
                }
        }
        .navigationSplitViewStyle(.balanced)
        // A sidebar window like Xcode's: back, forward and the pane's title in
        // one bar. The Settings scene ignores `.windowToolbarStyle` and keeps
        // the centered preference toolbar, so its window is set directly.
        .background(WindowReader { $0.toolbarStyle = .unified })
        .frame(minWidth: 720, idealWidth: 820, minHeight: 500, idealHeight: 580)
        .tint(Theme.primaryFill)
        .onAppear { history = SettingsHistory(start: tab) }
        .onChange(of: tab) { _, new in history.visit(new) }
        .task(id: app.senateHome) { await editor.load(home: app.senateHome) }
        .onAppear {
            // Pick up changes made elsewhere since Settings last showed.
            if !editor.isDirty && !editor.rawDirty {
                Task { await editor.load(home: app.senateHome) }
            }
        }
    }

    @ViewBuilder private var pane: some View {
        switch tab {
        case .general: GeneralSettings(app: app, editor: editor)
        case .notifications: NotificationsSettings(app: app, editor: editor)
        case .sessions: SessionsSettings(app: app, editor: editor)
        case .profiles: ProfilesSettings(app: app, editor: editor)
        case .machines: MachinesSettings(app: app, editor: editor)
        case .governance: GovernanceSettings(app: app, editor: editor)
        case .advanced: AdvancedSettings(app: app, editor: editor)
        }
    }

    /// The sidebar always has a pane selected: a click on empty space keeps it.
    private var selection: Binding<SettingsTab?> {
        Binding(get: { tab }, set: { if let new = $0 { select(new) } })
    }

    private func select(_ new: SettingsTab) {
        guard new != tab else { return }
        withAnimation(reduceMotion ? nil : .easeInOut(duration: 0.16)) { tab = new }
    }

    /// Back and forward move through history without adding to it: `visit`
    /// ignores the pane history already stands on.
    private func go(_ target: SettingsTab?) {
        if let target { select(target) }
    }
}

enum SettingsTab: String, CaseIterable {
    // The raw values are what `settings.tab` keeps: never renamed.
    case general, notifications, sessions, profiles, machines, governance, advanced

    static let defaultsKey = "settings.tab"

    var title: String {
        switch self {
        case .general: L("settings.tab_general")
        case .notifications: L("settings.tab_notifications")
        case .sessions: L("settings.tab_sessions")
        case .profiles: L("settings.tab_profiles")
        case .machines: L("settings.tab_machines")
        case .governance: L("settings.tab_governance")
        case .advanced: L("settings.tab_advanced")
        }
    }

    var symbol: String {
        switch self {
        case .general: "gearshape"
        case .notifications: "bell"
        case .sessions: "terminal"
        case .profiles: "person.2.crop.square.stack"
        case .machines: "desktopcomputer"
        case .governance: "shield"
        case .advanced: "doc.text"
        }
    }
}

/// The panes visited in Settings, for its back and forward buttons: a
/// browser's history, where a new visit drops what lay ahead.
struct SettingsHistory: Equatable {
    private(set) var entries: [SettingsTab]
    private(set) var index = 0

    init(start: SettingsTab) { entries = [start] }

    var current: SettingsTab { entries[index] }
    var canGoBack: Bool { index > 0 }
    var canGoForward: Bool { index < entries.count - 1 }

    mutating func visit(_ tab: SettingsTab) {
        guard tab != current else { return }
        entries.removeSubrange((index + 1)...)
        entries.append(tab)
        index = entries.count - 1
    }

    mutating func back() -> SettingsTab? {
        guard canGoBack else { return nil }
        index -= 1
        return current
    }

    mutating func forward() -> SettingsTab? {
        guard canGoForward else { return nil }
        index += 1
        return current
    }
}

extension View {
    /// A Settings pane's form: grouped, at a comfortable reading width in a
    /// wide window, its scroll edge softened under the toolbar.
    func settingsPane() -> some View {
        modifier(SettingsPaneStyle())
    }
}

private struct SettingsPaneStyle: ViewModifier {
    /// Past this, extra width becomes margin rather than longer rows.
    static let readingWidth: CGFloat = 640
    @State private var margin: CGFloat = 0

    func body(content: Content) -> some View {
        content
            .formStyle(.grouped)
            .contentMargins(.horizontal, margin, for: .scrollContent)
            .scrollEdgeEffectStyle(.soft, for: .vertical)
            .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { width in
                margin = max(0, (width - Self.readingWidth) / 2)
            }
    }
}

/// The app's own preferences (applied at once) and who this Mac is on the
/// Senate (`senate.toml`, saved with Save).
struct GeneralSettings: View {
    let app: AppModel
    let editor: ConfigEditor
    @State private var login = LoginItem()
    @AppStorage(CoreStore.homeKey) private var home = ""
    @AppStorage(InputBar.livePeekKey) private var secretaryLivePeek = true
    @AppStorage(AppUpdater.autoCheckKey) private var autoCheckUpdates = true
    var managed: ManagedDaemon = .forApp()
    var updater: AppUpdater = .shared
    @State private var draft = ""
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        Form {
            Section {
                Toggle(isOn: Bindable(app).showInDock) {
                    Text(verbatim: L("settings.show_in_dock"))
                    Text(verbatim: L("settings.show_in_dock_help"))
                }
                .disabled(!app.showInMenuBar)
                Toggle(isOn: Bindable(app).showInMenuBar) {
                    Text(verbatim: LFallback("settings.show_in_menu_bar", "Show in Menu Bar"))
                    Text(verbatim: LFallback("settings.show_in_menu_bar_help", "Keep the Senate status icon and quick menu in the macOS menu bar."))
                }
                .disabled(!app.showInDock)
                Toggle(L("settings.login"), isOn: Binding(
                    get: { login.enabled },
                    set: { login.set($0) }
                ))
                if let note = login.note {
                    Text(verbatim: note).font(.callout).foregroundStyle(.secondary)
                }
                Toggle(isOn: $secretaryLivePeek) {
                    Text(verbatim: L("settings.secretary_live_peek"))
                    Text(verbatim: L("settings.secretary_live_peek_help"))
                }
            } header: {
                Text(verbatim: LFallback("settings.app_preferences", "App Preferences"))
            } footer: {
                Text(verbatim: LFallback("settings.applies_immediately", "Changes above apply immediately."))
            }
            Section {
                Toggle(L("settings.updates_auto"), isOn: $autoCheckUpdates)
                LabeledContent(L("settings.updates_version")) {
                    HStack {
                        Text(verbatim: updater.current).foregroundStyle(.secondary)
                        if case let .available(release) = updater.phase {
                            Text(verbatim: L("settings.updates_available", release.version))
                                .foregroundStyle(Theme.primary)
                        }
                    }
                }
                HStack {
                    Spacer()
                    Button(L("update.check")) { Task { await updater.check(manual: true) } }
                        .disabled(updater.busy)
                        .accessibilityIdentifier("settings-check-updates")
                }
            } header: {
                Text(verbatim: L("settings.updates"))
            }
            Section {
                LabeledContent(L("settings.home_in_use")) {
                    Text(verbatim: app.senateHome ?? "—")
                        .textSelection(.enabled)
                        .foregroundStyle(.secondary)
                }
                if !homeLocked {
                    HStack {
                        TextField(L("settings.home"), text: $draft, prompt: Text(verbatim: L("settings.home_default")))
                        Button(L("settings.choose")) { choose() }
                    }
                    HStack {
                        Spacer()
                        Button(L("settings.home_reset")) {
                            draft = ""
                            apply()
                        }
                        .disabled(home.isEmpty)
                        Button(L("settings.home_apply")) { apply() }
                            .disabled(draft == home)
                    }
                }
            } header: {
                Text(verbatim: L("settings.home_section"))
            } footer: {
                Text(verbatim: L(homeLocked ? "settings.home_managed" : "settings.home_note"))
                    .accessibilityIdentifier("settings-home-footer")
            }
            if editor.draft != nil {
                ConnectionSection(editor: editor)
                WatchSection(editor: editor)
            }
            Section {
                LabeledContent(L("settings.logs")) {
                    Button(L("settings.logs_open")) {
                        NSApplication.shared.activate()
                        openWindow(id: LiveLogView.windowID)
                    }
                    .accessibilityIdentifier("settings-open-live-log")
                }
                Text(verbatim: L("settings.logs_note"))
                    .font(.callout).foregroundStyle(.secondary)
            }
        }
        .settingsPane()
        .onAppear {
            login.refresh()
            draft = home
        }
    }

    /// The Senate home is the one Senate.app set up and runs: shown, not
    /// changed here.
    private var homeLocked: Bool {
        ManagedDaemon.homeLocked(
            appManaged: managed.isAppManaged,
            manages: managed.manages(homeInUse: app.senateHome)
        )
    }

    private func apply() {
        home = draft.trimmingCharacters(in: .whitespaces)
        app.restart()
    }

    private func choose() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.showsHiddenFiles = true
        panel.directoryURL = URL(fileURLWithPath: draft.isEmpty ? NSHomeDirectory() + "/.senate" : draft)
        if panel.runModal() == .OK, let url = panel.url {
            draft = url.path
        }
    }
}

/// Notifications: what the app announces on this Mac (applied at once), and
/// whether the daemon notifies on the desktop (`senate.toml`, saved with Save).
struct NotificationsSettings: View {
    let app: AppModel
    let editor: ConfigEditor
    @State private var notificationsAllowed: Bool?
    @AppStorage(Notifier.Kind.thread.defaultsKey) private var notifyThreads = true
    @AppStorage(Notifier.Kind.approval.defaultsKey) private var notifyApprovals = true
    @AppStorage(Notifier.Kind.prompt.defaultsKey) private var notifyPrompts = true

    var body: some View {
        Form {
            Section {
                Toggle(L("settings.notify_threads"), isOn: $notifyThreads)
                Toggle(L("settings.notify_approvals"), isOn: $notifyApprovals)
                Toggle(L("settings.notify_prompts"), isOn: $notifyPrompts)
                if notificationsAllowed == false {
                    HStack {
                        Text(verbatim: L("settings.notify_off"))
                            .font(.callout).foregroundStyle(.secondary)
                        Spacer()
                        Button(L("settings.notify_allow")) {
                            Task {
                                if await app.requestNotifications() {
                                    notificationsAllowed = true
                                } else {
                                    Self.openNotificationSettings()
                                }
                            }
                        }
                    }
                }
            } header: {
                Text(verbatim: L("settings.notify_app_section"))
            } footer: {
                Text(verbatim: LFallback("settings.applies_immediately", "Changes above apply immediately."))
            }
            if editor.draft != nil {
                Section {
                    Toggle(isOn: editor.binding(\.notifyDesktop, default: true)) {
                        Text(verbatim: L("config.notify_desktop"))
                        Text(verbatim: L("config.notify_desktop_help"))
                    }
                } header: {
                    Text(verbatim: LFallback("config.daemon_section", "Daemon Configuration (senate.toml)"))
                } footer: {
                    Text(verbatim: LFallback("config.saved_with_save", "Saved to senate.toml when you click Save."))
                }
            }
        }
        .settingsPane()
        .task { notificationsAllowed = await app.notificationsAuthorized() }
    }

    static func openNotificationSettings() {
        if let url = URL(string: "x-apple.systempreferences:com.apple.Notifications-Settings.extension") {
            NSWorkspace.shared.open(url)
        }
    }
}

/// Launch at login, through the app's own login item (SMAppService).
@Observable
final class LoginItem {
    private(set) var enabled = false
    private(set) var note: String?

    init() { refresh() }

    func refresh() {
        let status = SMAppService.mainApp.status
        enabled = status == .enabled || status == .requiresApproval
        note = status == .requiresApproval ? L("settings.login_approve") : nil
    }

    func set(_ on: Bool) {
        do {
            if on {
                try SMAppService.mainApp.register()
            } else {
                try SMAppService.mainApp.unregister()
            }
            refresh()
        } catch {
            Log.app.error("login item: \(error.localizedDescription, privacy: .public)")
            refresh()
            note = L("settings.login_failed", error.localizedDescription)
        }
    }
}
