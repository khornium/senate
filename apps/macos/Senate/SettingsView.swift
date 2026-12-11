import AppKit
import ServiceManagement
import SwiftUI
import SenateCore

/// Settings (⌘,, or the sidebar's account row): the app's own preferences,
/// applied at once, and `senate.toml` in tabs, saved with Save
/// ([`ConfigEditor`]).
struct SettingsView: View {
    let app: AppModel
    @State private var editor = ConfigEditor()
    @AppStorage(SettingsTab.defaultsKey) private var tab = SettingsTab.general

    var body: some View {
        TabView(selection: $tab) {
            Tab(L("settings.tab_general"), systemImage: "gearshape", value: SettingsTab.general) {
                GeneralSettings(app: app, editor: editor)
            }
            Tab(L("settings.tab_sessions"), systemImage: "terminal", value: SettingsTab.sessions) {
                SessionsSettings(app: app, editor: editor)
            }
            Tab(L("settings.tab_profiles"), systemImage: "person.2.crop.square.stack", value: SettingsTab.profiles) {
                ProfilesSettings(app: app, editor: editor)
            }
            Tab(L("settings.tab_governance"), systemImage: "shield", value: SettingsTab.governance) {
                GovernanceSettings(app: app, editor: editor)
            }
            Tab(L("settings.tab_advanced"), systemImage: "doc.text", value: SettingsTab.advanced) {
                AdvancedSettings(app: app, editor: editor)
            }
        }
        .frame(width: 640, height: 540)
        .tint(Theme.primaryFill)
        .task(id: app.senateHome) { await editor.load(home: app.senateHome) }
        .onAppear {
            // Pick up changes made elsewhere since Settings last showed.
            if !editor.isDirty && !editor.rawDirty {
                Task { await editor.load(home: app.senateHome) }
            }
        }
    }
}

enum SettingsTab: String {
    case general, sessions, profiles, governance, advanced

    static let defaultsKey = "settings.tab"
}

/// The app's own preferences (applied at once) and who this Mac is on the
/// Senate (`senate.toml`, saved with Save).
struct GeneralSettings: View {
    let app: AppModel
    let editor: ConfigEditor
    @State private var login = LoginItem()
    @State private var notificationsAllowed: Bool?
    @AppStorage(Notifier.Kind.thread.defaultsKey) private var notifyThreads = true
    @AppStorage(Notifier.Kind.approval.defaultsKey) private var notifyApprovals = true
    @AppStorage(Notifier.Kind.prompt.defaultsKey) private var notifyPrompts = true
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
            }
            Section {
                Toggle(L("settings.notify_threads"), isOn: $notifyThreads)
                Toggle(L("settings.notify_approvals"), isOn: $notifyApprovals)
                Toggle(L("settings.notify_prompts"), isOn: $notifyPrompts)
                if editor.draft != nil {
                    Toggle(isOn: editor.binding(\.notifyDesktop, default: true)) {
                        Text(verbatim: L("config.notify_desktop"))
                        Text(verbatim: L("config.notify_desktop_help"))
                    }
                }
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
                Text(verbatim: L("settings.notifications"))
            }
            if editor.draft != nil {
                ConnectionSection(editor: editor)
                WatchSection(editor: editor)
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
                            .keyboardShortcut(.defaultAction)
                    }
                }
            } header: {
                Text(verbatim: L("settings.home_section"))
            } footer: {
                Text(verbatim: L(homeLocked ? "settings.home_managed" : "settings.home_note"))
                    .accessibilityIdentifier("settings-home-footer")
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
        .formStyle(.grouped)
        .safeAreaInset(edge: .bottom) { ConfigSaveBar(editor: editor, app: app) }
        .task { notificationsAllowed = await app.notificationsAuthorized() }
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

    static func openNotificationSettings() {
        if let url = URL(string: "x-apple.systempreferences:com.apple.Notifications-Settings.extension") {
            NSWorkspace.shared.open(url)
        }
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
