import AppKit
import SwiftUI
import SenateCore

/// `senate.toml` in Settings: the file as read, a draft the tabs edit, and an
/// explicit Save / Revert, so a half-typed address or token never reaches
/// the file. The core checks a save the way the daemon reads the file,
/// writes only what changed (comments and every other table stay), and
/// refuses one made against a file that changed meanwhile.
@Observable
final class ConfigEditor {
    private(set) var document: ConfigDocument?
    /// What the tabs edit; `nil` until the file reads field by field.
    var draft: ConfigSettings?
    /// The Advanced tab's text.
    var raw = ""
    private(set) var error: String?
    private(set) var busy = false
    /// The last save needs the background service to start again.
    private(set) var restartNeeded = false
    private(set) var restarting = false
    private(set) var home: String?

    var isDirty: Bool { draft != nil && draft != document?.settings }
    var rawDirty: Bool { raw != (document?.raw ?? "") }

    /// Read the file of `home` (again), dropping unsaved changes.
    func load(home: String?) async {
        self.home = home
        guard let home else {
            document = nil
            draft = nil
            raw = ""
            return
        }
        do {
            let doc = try await Task.detached { try loadBridgeConfig(home: home) }.value
            take(doc)
            error = nil
        } catch {
            self.error = Self.message(error)
        }
    }

    func revert() async {
        await load(home: home)
    }

    func save() async {
        guard let home, let document, let draft, !busy else { return }
        // A save of the fields reads the file back, which would drop the text.
        guard !rawDirty else {
            error = L("config.raw_pending")
            return
        }
        await run { try saveBridgeConfig(home: home, revision: document.revision, settings: draft) }
    }

    func saveRaw() async {
        guard let home, let document, !busy else { return }
        guard !isDirty else {
            error = L("config.fields_pending")
            return
        }
        let raw = raw
        await run { try saveRawBridgeConfig(home: home, revision: document.revision, raw: raw) }
    }

    /// Name this machine among its control plane's machines (`[remote]
    /// machine_name`; empty: its host name) and save at once, with Save's
    /// checks and restart notice. Nil when saved; else why not, the draft's
    /// name put back (the caller shows why).
    func renameMachine(_ name: String) async -> String? {
        guard draft != nil else { return error ?? L("config.unavailable") }
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        let wanted: String? = trimmed.isEmpty ? nil : trimmed
        let previous = draft?.machineName
        draft?.machineName = wanted
        await save()
        if error == nil, document?.settings?.machineName == wanted { return nil }
        let why = error ?? L("config.unavailable")
        draft?.machineName = previous
        error = nil
        return why
    }

    private func run(_ body: @escaping @Sendable () throws -> ConfigSaved) async {
        busy = true
        defer { busy = false }
        do {
            let saved = try await Task.detached { try body() }.value
            take(saved.document)
            restartNeeded = restartNeeded || saved.restartRequired
            error = nil
        } catch {
            self.error = Self.message(error)
        }
    }

    private func take(_ doc: ConfigDocument) {
        document = doc
        draft = doc.settings
        raw = doc.raw
    }

    /// Restart the service Senate.app installed, then reconnect.
    func restart(managed: ManagedDaemon, app: AppModel) async {
        guard !restarting else { return }
        restarting = true
        defer { restarting = false }
        do {
            let path = ManagedDaemon.loginPath()
            try await Task.detached {
                try managed.runSenate(["setup", "service", "restart"], path: path)
            }.value
            restartNeeded = false
            error = nil
            app.reconnect()
        } catch {
            self.error = Self.message(error)
        }
    }

    static func message(_ error: Error) -> String {
        switch error as? CoreError {
        case let .Invalid(message), let .Failed(message), let .Setup(message), let .Stale(message):
            return message
        default:
            return error.localizedDescription
        }
    }

    /// A binding into the draft (a stand-in value while there is none).
    func binding<T>(_ path: WritableKeyPath<ConfigSettings, T>, default fallback: T) -> Binding<T> {
        Binding(
            get: { self.draft?[keyPath: path] ?? fallback },
            set: { self.draft?[keyPath: path] = $0 }
        )
    }

    /// Optional text as a plain field: empty means "not set".
    func text(_ path: WritableKeyPath<ConfigSettings, String?>) -> Binding<String> {
        Binding(
            get: { self.draft?[keyPath: path] ?? "" },
            set: { self.draft?[keyPath: path] = $0.isEmpty ? nil : $0 }
        )
    }

    var profileNames: [String] { (draft?.profiles ?? []).map(\.name) }
}

/// The bar under each `senate.toml` tab: unsaved changes, a save's error,
/// and a restart the change needs.
struct ConfigSaveBar: View {
    let editor: ConfigEditor
    let app: AppModel
    var managed: ManagedDaemon = .forApp()
    /// The Advanced tab saves the text, not the fields.
    var raw = false

    private var dirty: Bool { raw ? editor.rawDirty : editor.isDirty }

    var body: some View {
        if dirty || editor.error != nil || editor.restartNeeded {
            VStack(alignment: .leading, spacing: 8) {
                if let error = editor.error {
                    Label {
                        Text(verbatim: error).textSelection(.enabled)
                    } icon: {
                        Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(.orange)
                    }
                    .font(.callout)
                    .accessibilityIdentifier("config-error")
                }
                HStack {
                    if editor.restartNeeded && !dirty {
                        Label(L("config.restart_needed"), systemImage: "arrow.clockwise.circle")
                            .font(.callout).foregroundStyle(.secondary)
                        Spacer()
                        if managed.manages(homeInUse: app.senateHome) {
                            Button(L("config.restart_now")) {
                                Task { await editor.restart(managed: managed, app: app) }
                            }
                            .buttonStyle(.borderedProminent)
                            .disabled(editor.restarting)
                        } else {
                            Text(verbatim: "senate setup service restart")
                                .font(.callout.monospaced()).textSelection(.enabled)
                        }
                    } else {
                        Text(verbatim: L(dirty ? "config.unsaved" : "config.not_saved"))
                            .font(.callout).foregroundStyle(.secondary)
                        Spacer()
                        Button(L("config.revert")) { Task { await editor.revert() } }
                            .disabled(editor.busy || !dirty)
                        Button(L("config.save")) {
                            Task {
                                raw ? await editor.saveRaw() : await editor.save()
                                if let hide = editor.document?.settings?.hidePrivate {
                                    app.syncHidePrivateFromConfig(hide)
                                }
                            }
                        }
                        .buttonStyle(.borderedProminent)
                        .keyboardShortcut("s", modifiers: .command)
                        .disabled(editor.busy || !dirty)
                        .accessibilityIdentifier("config-save")
                    }
                }
            }
            .padding(.horizontal, 20)
            .padding(.vertical, 10)
            .background(.bar)
        }
    }
}

/// Shown in place of a tab's fields when the file does not read field by
/// field (missing, or broken): the Advanced tab still edits it.
struct ConfigUnavailable: View {
    let editor: ConfigEditor

    var body: some View {
        ContentUnavailableView {
            Label(L("config.unavailable"), systemImage: "doc.badge.gearshape")
        } description: {
            if let error = editor.document?.error {
                Text(verbatim: L("config.unavailable_broken", error))
            } else if editor.document?.exists == false {
                Text(verbatim: L("config.unavailable_missing"))
            } else {
                Text(verbatim: editor.error ?? L("config.unavailable_offline"))
            }
        }
    }
}

/// A list of short texts with + and − (committees, secretaries).
struct TextListEditor: View {
    @Binding var items: [String]
    let prompt: String
    @State private var adding = ""

    var body: some View {
        ForEach(Array(items.enumerated()), id: \.offset) { index, item in
            HStack {
                Text(verbatim: item)
                Spacer()
                Button {
                    items.remove(at: index)
                } label: {
                    Image(systemName: "minus.circle.fill")
                        .foregroundStyle(.secondary)
                        .frame(width: 24, height: 24)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.borderless)
                .help(L("config.remove"))
                .accessibilityLabel(L("config.remove"))
            }
        }
        HStack {
            TextField(L("config.add"), text: $adding, prompt: Text(verbatim: prompt))
                .labelsHidden()
                .onSubmit(add)
            Button(L("config.add"), action: add)
                .disabled(adding.trimmingCharacters(in: .whitespaces).isEmpty)
        }
    }

    private func add() {
        let value = adding.trimmingCharacters(in: .whitespaces)
        guard !value.isEmpty, !items.contains(value) else { return }
        items.append(value)
        adding = ""
    }
}

/// A list of folders with a + that opens a folder picker.
struct FolderListEditor: View {
    @Binding var items: [String]

    var body: some View {
        ForEach(Array(items.enumerated()), id: \.offset) { index, item in
            HStack {
                Image(systemName: "folder").foregroundStyle(.secondary)
                Text(verbatim: item).lineLimit(1).truncationMode(.middle)
                Spacer()
                Button {
                    items.remove(at: index)
                } label: {
                    Image(systemName: "minus.circle.fill")
                        .foregroundStyle(.secondary)
                        .frame(width: 24, height: 24)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.borderless)
                .help(L("config.remove"))
                .accessibilityLabel(L("config.remove"))
            }
        }
        HStack {
            Spacer()
            Button(L("config.add_folder")) {
                if let path = PathPicker.choose(directory: true), !items.contains(path) {
                    items.append(path)
                }
            }
        }
    }
}

/// A path shown with Choose… and a way back to the default.
struct PathField: View {
    let title: String
    @Binding var path: String?
    let directory: Bool
    let placeholder: String

    var body: some View {
        LabeledContent(title) {
            HStack {
                Text(verbatim: path ?? placeholder)
                    .lineLimit(1).truncationMode(.middle)
                    .foregroundStyle(path == nil ? .secondary : .primary)
                if path != nil {
                    Button {
                        path = nil
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .foregroundStyle(.secondary)
                            .frame(width: 24, height: 24)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.borderless)
                    .help(L("config.use_default"))
                    .accessibilityLabel(L("config.use_default"))
                }
                Button(L("settings.choose")) {
                    if let chosen = PathPicker.choose(directory: directory, from: path) {
                        path = chosen
                    }
                }
            }
        }
    }
}

enum PathPicker {
    @MainActor
    static func choose(directory: Bool, from start: String? = nil) -> String? {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = directory
        panel.canChooseFiles = !directory
        panel.allowsMultipleSelection = false
        panel.showsHiddenFiles = true
        if let start {
            panel.directoryURL = URL(fileURLWithPath: start)
        }
        return panel.runModal() == .OK ? panel.url?.path : nil
    }
}

/// A picker of the launch profiles, with "none" for the default.
struct ProfilePicker: View {
    let title: String
    let names: [String]
    @Binding var selection: String?
    let noneLabel: String

    var body: some View {
        Picker(title, selection: $selection) {
            Text(verbatim: noneLabel).tag(String?.none)
            ForEach(names, id: \.self) { name in
                Text(verbatim: name).tag(String?.some(name))
            }
            // A profile the file names that is not (or no longer) defined.
            if let selection, !names.contains(selection) {
                Text(verbatim: selection).tag(String?.some(selection))
            }
        }
    }
}
