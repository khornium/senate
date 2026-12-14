import AppKit
import LocalAuthentication
import SwiftUI
import SenateCore

// The `senate.toml` panes of Settings. Labels say what a setting does, never
// the file's key; each pane saves through the shared `ConfigEditor`.

/// General: who this Mac is on the Senate.
struct ConnectionSection: View {
    let editor: ConfigEditor
    @State private var showToken = false

    /// The control plane this Mac is a compute node of: it reaches the
    /// Senate through it, so there is no server address or token to set.
    private var hub: String? { editor.draft?.isNode == true ? editor.draft?.nodeHub ?? "" : nil }

    var body: some View {
        Section {
            if let hub {
                LabeledContent(L("config.node_hub")) {
                    Text(verbatim: hub).textSelection(.enabled)
                }
                .accessibilityIdentifier("settings-node-hub")
            } else {
                serverFields
            }
            TextField(L("config.person"), text: editor.binding(\.person, default: ""))
            Picker(L("config.locale"), selection: editor.binding(\.locale, default: "en")) {
                Text(verbatim: "English").tag("en")
                Text(verbatim: "中文").tag("zh")
            }
        } header: {
            Text(verbatim: L("config.connection"))
        } footer: {
            if let hub {
                Text(verbatim: L("config.node_connection_help", hub))
            } else {
                Text(verbatim: L("config.connection_help"))
            }
        }
        Section {
            TextListEditor(items: editor.binding(\.committees, default: []), prompt: L("config.committee_prompt"))
        } header: {
            Text(verbatim: L("config.committees"))
        } footer: {
            Text(verbatim: L("config.committees_help"))
        }
    }

    @ViewBuilder private var serverFields: some View {
        TextField(L("config.server_url"), text: editor.binding(\.serverUrl, default: ""),
                  prompt: Text(verbatim: "https://senate.example.com"))
        LabeledContent(L("config.token")) {
            HStack {
                Group {
                    if showToken {
                        TextField(L("config.token"), text: editor.binding(\.token, default: ""))
                    } else {
                        SecureField(L("config.token"), text: editor.binding(\.token, default: ""))
                    }
                }
                .labelsHidden()
                Button {
                    showToken.toggle()
                } label: {
                    Image(systemName: showToken ? "eye.slash" : "eye")
                        .frame(width: 24, height: 24)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.borderless)
                .help(L(showToken ? "config.token_hide" : "config.token_show"))
                .accessibilityLabel(L(showToken ? "config.token_hide" : "config.token_show"))
            }
        }
    }
}

/// General: the terminal view, `senate watch`.
struct WatchSection: View {
    let editor: ConfigEditor

    var body: some View {
        Section {
            Toggle(isOn: editor.binding(\.secretaryPeek, default: true)) {
                Text(verbatim: L("config.secretary_peek"))
                Text(verbatim: L("config.secretary_peek_help"))
            }
            Picker(L("config.overlay_position"), selection: editor.binding(\.overlayPosition, default: "left")) {
                Text(verbatim: L("config.left")).tag("left")
                Text(verbatim: L("config.right")).tag("right")
            }
            Toggle(isOn: editor.binding(\.hidePrivate, default: false)) {
                Text(verbatim: L("config.hide_private"))
                Text(verbatim: L("config.hide_private_help"))
            }
        } header: {
            Text(verbatim: L("config.watch"))
        }
    }
}

/// Sessions: how hosted sessions start, stop and come back; branches,
/// worktrees and the agents' defaults.
struct SessionsSettings: View {
    let app: AppModel
    let editor: ConfigEditor

    var body: some View {
        Group {
            if editor.draft != nil { form } else { ConfigUnavailable(editor: editor) }
        }
    }

    private var limit: Binding<Bool> {
        Binding(
            get: { editor.draft?.hostedSessionLimit != nil },
            set: { editor.draft?.hostedSessionLimit = $0 ? 4 : nil }
        )
    }

    private var form: some View {
        Form {
            Section {
                Toggle(isOn: limit) {
                    Text(verbatim: L("config.limit"))
                    Text(verbatim: L("config.limit_help"))
                }
                if editor.draft?.hostedSessionLimit != nil {
                    Stepper(value: Binding(
                        get: { Int(editor.draft?.hostedSessionLimit ?? 0) },
                        set: { editor.draft?.hostedSessionLimit = UInt64(max(0, $0)) }
                    ), in: 0...64) {
                        Text(verbatim: L("config.limit_count", Int(editor.draft?.hostedSessionLimit ?? 0)))
                    }
                }
                Toggle(isOn: editor.binding(\.resumeOnStart, default: true)) {
                    Text(verbatim: L("config.resume_on_start"))
                    Text(verbatim: L("config.resume_on_start_help"))
                }
                Toggle(isOn: editor.binding(\.pauseOnShutdown, default: false)) {
                    Text(verbatim: L("config.pause_on_shutdown"))
                    Text(verbatim: L("config.pause_on_shutdown_help"))
                }
                Toggle(isOn: editor.binding(\.autoCheckpoint, default: true)) {
                    Text(verbatim: L("config.auto_checkpoint"))
                    Text(verbatim: L("config.auto_checkpoint_help"))
                }
                Toggle(isOn: editor.binding(\.resumeKeepPermissionSkips, default: false)) {
                    Text(verbatim: L("config.keep_skips"))
                    Text(verbatim: L("config.keep_skips_help"))
                }
            } header: {
                Text(verbatim: L("config.lifecycle"))
            }
            Section {
                Toggle(isOn: editor.binding(\.committeeFromBranch, default: false)) {
                    Text(verbatim: L("config.from_branch"))
                    Text(verbatim: L("config.from_branch_help", prefix))
                }
                TextField(L("config.branch_prefix"), text: editor.binding(\.branchPrefix, default: "senate"),
                          prompt: Text(verbatim: "senate"))
                Stepper(value: editor.binding(\.briefChars, default: 6000), in: 0...50_000, step: 1000) {
                    Text(verbatim: briefLabel)
                }
                Stepper(value: editor.binding(\.freeAfterDays, default: 30), in: 1...365) {
                    Text(verbatim: L("config.free_after", Int(editor.draft?.freeAfterDays ?? 30)))
                }
            } header: {
                Text(verbatim: L("config.git"))
            } footer: {
                Text(verbatim: L("config.git_help"))
            }
            Section {
                Toggle(isOn: editor.binding(\.chairOrchestrator, default: true)) {
                    Text(verbatim: L("config.chair_orchestrator"))
                    Text(verbatim: L("config.chair_orchestrator_help"))
                }
                Stepper(value: editor.binding(\.chairLedgerChars, default: 1200), in: 0...20_000, step: 400) {
                    Text(verbatim: chairLedgerLabel)
                }
            } header: {
                Text(verbatim: L("config.chair"))
            } footer: {
                Text(verbatim: L("config.chair_help"))
            }
            Section {
                PathField(title: L("config.worktrees_root"), path: editor.binding(\.worktreesRoot, default: nil),
                          directory: true, placeholder: L("config.worktrees_root_default"))
                FolderListEditor(items: editor.binding(\.trustedRepos, default: []))
            } header: {
                Text(verbatim: L("config.worktrees"))
            } footer: {
                Text(verbatim: L("config.worktrees_help"))
            }
            Section {
                TextField(L("config.duty"), text: editor.text(\.agentDuty),
                          prompt: Text(verbatim: L("config.duty_prompt")))
                ProfilePicker(title: L("config.conference_profile"), names: editor.profileNames,
                              selection: editor.binding(\.conferenceProfile, default: nil),
                              noneLabel: L("config.profile_default"))
                PathField(title: L("config.agy_bin"), path: editor.binding(\.agyBin, default: nil),
                          directory: false, placeholder: L("config.agy_bin_default"))
            } header: {
                Text(verbatim: L("config.defaults"))
            } footer: {
                Text(verbatim: L("config.defaults_help"))
            }
            Section {
                TextField("Claude Code", text: editor.binding(\.agentClaude, default: "claude"))
                TextField("Codex", text: editor.binding(\.agentCodex, default: "codex"))
                TextField("Antigravity", text: editor.binding(\.agentAgy, default: "agy"))
                TextField("ACP", text: editor.binding(\.agentAcp, default: "acp"))
            } header: {
                Text(verbatim: L("config.agent_names"))
            } footer: {
                Text(verbatim: L("config.agent_names_help"))
            }
        }
        .settingsPane()
    }

    private var prefix: String {
        let value = editor.draft?.branchPrefix ?? ""
        return value.isEmpty ? "senate" : value
    }

    private var briefLabel: String {
        let chars = Int(editor.draft?.briefChars ?? 0)
        return chars == 0 ? L("config.brief_off") : L("config.brief", chars)
    }

    private var chairLedgerLabel: String {
        let chars = Int(editor.draft?.chairLedgerChars ?? 0)
        return chars == 0 ? L("config.chair_ledger_off") : L("config.chair_ledger", chars)
    }
}

/// Profiles: named ways to start a hosted session.
struct ProfilesSettings: View {
    let app: AppModel
    let editor: ConfigEditor
    @State private var editing: ProfileEdit?

    var body: some View {
        Group {
            if editor.draft != nil { form } else { ConfigUnavailable(editor: editor) }
        }
        .sheet(item: $editing) { edit in
            LaunchProfileEditor(edit: edit, taken: Set(editor.profileNames).subtracting([edit.original ?? ""])) { saved in
                commit(saved, replacing: edit.original)
            }
        }
    }

    private var profiles: [ProfileSettings] { editor.draft?.profiles ?? [] }

    private var form: some View {
        Form {
            Section {
                if profiles.isEmpty {
                    Text(verbatim: L("config.profiles_none")).foregroundStyle(.secondary)
                }
                ForEach(profiles, id: \.name) { profile in
                    row(profile)
                }
            } header: {
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: L("config.profiles"))
                    Text(verbatim: L("config.profiles_help"))
                        .font(.callout).fontWeight(.regular).foregroundStyle(.secondary)
                }
            } footer: {
                HStack {
                    Spacer()
                    Button(L("config.profile_add")) {
                        editing = ProfileEdit(profile: Self.blank(name: freshName("profile")), original: nil)
                    }
                    .accessibilityIdentifier("config-profile-add")
                }
            }
        }
        .settingsPane()
    }

    /// One profile, as Xcode lists its agents: the runtime's mark in a tile,
    /// the name over what it starts, and a click to edit it.
    private func row(_ profile: ProfileSettings) -> some View {
        let edit = { editing = ProfileEdit(profile: profile, original: profile.name) }
        return HStack(spacing: 10) {
            Button(action: edit) {
                HStack(spacing: 10) {
                    RuntimeMark(runtime: profile.runtime, tint: .secondary, side: 16)
                        .frame(width: 28, height: 28)
                        .background(.quaternary, in: RoundedRectangle(cornerRadius: 7, style: .continuous))
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(verbatim: profile.name)
                        Text(verbatim: "\(LaunchProfileEditor.runtimeName(profile.runtime)) · \(summary(profile))")
                            .font(.callout).foregroundStyle(.secondary).lineLimit(1)
                    }
                    Spacer(minLength: 8)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityElement(children: .combine)
            .accessibilityHint(Text(verbatim: L("config.profile_edit_hint")))
            Menu {
                Button(L("config.edit"), action: edit)
                Button(L("config.duplicate")) { editing = ProfileEdit(profile: copy(of: profile), original: nil) }
                Divider()
                Button(L("config.delete"), role: .destructive) { remove(profile.name) }
            } label: {
                Image(systemName: "ellipsis.circle")
                    .foregroundStyle(.secondary)
                    .frame(width: 24, height: 24)
                    .contentShape(Rectangle())
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .fixedSize()
            .help(LFallback("config.profile_actions", "Profile Actions"))
            .accessibilityLabel(LFallback("config.profile_actions_for", "Actions for %@", profile.name))
            Button(action: edit) {
                Image(systemName: "chevron.right")
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(.tertiary)
                    .frame(width: 20, height: 24)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityHidden(true)
        }
        .padding(.vertical, 2)
        .contextMenu {
            Button(L("config.edit"), action: edit)
            Button(L("config.duplicate")) { editing = ProfileEdit(profile: copy(of: profile), original: nil) }
            Divider()
            Button(L("config.delete"), role: .destructive) { remove(profile.name) }
        }
    }

    private func summary(_ p: ProfileSettings) -> String {
        let parts = [p.model, p.effort, p.speed, p.reviewMode.map(ReviewModePicker.name)].compactMap { $0 }
        let head = parts.isEmpty ? L("config.profile_runtime_default") : parts.joined(separator: " · ")
        return p.note.isEmpty ? head : "\(head) — \(p.note)"
    }

    private func freshName(_ stem: String) -> String {
        let names = Set(editor.profileNames)
        if !names.contains(stem) { return stem }
        return (2...).lazy.map { "\(stem)-\($0)" }.first { !names.contains($0) } ?? stem
    }

    private func copy(of profile: ProfileSettings) -> ProfileSettings {
        var copy = profile
        copy.name = freshName(profile.name + "-copy")
        return copy
    }

    static func blank(name: String) -> ProfileSettings {
        ProfileSettings(
            name: name, runtime: "claude", model: nil, effort: nil, speed: nil, reviewMode: nil, note: "",
            command: [], agent: nil, permissionMode: nil, trustSenateTools: false
        )
    }

    private func commit(_ profile: ProfileSettings, replacing original: String?) {
        guard var list = editor.draft?.profiles else { return }
        if let original, let index = list.firstIndex(where: { $0.name == original }) {
            list[index] = profile
        } else {
            list.append(profile)
        }
        editor.draft?.profiles = list.sorted { $0.name < $1.name }
    }

    private func remove(_ name: String) {
        editor.draft?.profiles.removeAll { $0.name == name }
    }
}

struct ProfileEdit: Identifiable {
    let id = UUID()
    var profile: ProfileSettings
    /// The name it had, when it is an existing profile.
    let original: String?
}

/// The sheet that edits one launch profile.
struct LaunchProfileEditor: View {
    @State var edit: ProfileEdit
    let taken: Set<String>
    let done: (ProfileSettings) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var command = ""

    static let runtimes = ["claude", "codex", "agy", "acp"]
    static let permissionModes = ["ask", "auto_edits", "read_only", "allow_all"]

    static func runtimeName(_ runtime: String) -> String {
        switch runtime {
        case "codex": "Codex"
        case "agy": "Antigravity"
        case "acp": L("config.runtime_acp")
        default: "Claude Code"
        }
    }

    static func efforts(_ runtime: String) -> [String] {
        switch runtime {
        case "claude", "agy": ["low", "medium", "high", "xhigh", "max"]
        case "codex": ["low", "medium", "high", "xhigh"]
        default: []
        }
    }

    private var p: Binding<ProfileSettings> { $edit.profile }

    private var nameProblem: String? {
        let name = edit.profile.name.trimmingCharacters(in: .whitespaces)
        if name.isEmpty { return L("config.profile_name_empty") }
        if taken.contains(name) { return L("config.profile_name_taken") }
        return nil
    }

    var body: some View {
        VStack(spacing: 0) {
            Text(verbatim: edit.original == nil
                 ? LFallback("config.profile_new_title", "New Launch Profile")
                 : LFallback("config.profile_edit_title", "Edit Launch Profile"))
                .font(Theme.Fonts.heading)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding([.horizontal, .top], Theme.Space.l)
                .padding(.bottom, Theme.Space.s)
                .accessibilityAddTraits(.isHeader)
            Form {
                Section {
                    TextField(L("config.profile_name"), text: p.name)
                    if let nameProblem {
                        Text(verbatim: nameProblem).font(.callout).foregroundStyle(.red)
                    }
                    Picker(L("config.runtime"), selection: p.runtime) {
                        ForEach(Self.runtimes, id: \.self) { Text(verbatim: Self.runtimeName($0)).tag($0) }
                    }
                    TextField(L("config.note"), text: p.note, prompt: Text(verbatim: L("config.note_prompt")))
                }
                if edit.profile.runtime != "acp" {
                    Section {
                        TextField(L("config.model"), text: optional(\.model),
                                  prompt: Text(verbatim: L("config.model_prompt")))
                        Picker(L("config.effort"), selection: p.effort) {
                            Text(verbatim: L("config.profile_runtime_default")).tag(String?.none)
                            ForEach(Self.efforts(edit.profile.runtime), id: \.self) { Text(verbatim: $0).tag(String?.some($0)) }
                            if let effort = edit.profile.effort, !Self.efforts(edit.profile.runtime).contains(effort) {
                                Text(verbatim: effort).tag(String?.some(effort))
                            }
                        }
                        if edit.profile.runtime == "codex" {
                            Picker(L("config.speed"), selection: p.speed) {
                                Text(verbatim: L("config.profile_runtime_default")).tag(String?.none)
                                ForEach(["fast", "ultrafast", "flex", "default"], id: \.self) {
                                    Text(verbatim: $0).tag(String?.some($0))
                                }
                            }
                        }
                        ReviewModePicker(title: L("config.review_mode"), selection: p.reviewMode,
                                         noneLabel: L("config.review_machine_default"))
                    } header: {
                        Text(verbatim: L("config.model_section"))
                    }
                } else {
                    Section {
                        TextField(L("config.acp_agent"), text: optional(\.agent),
                                  prompt: Text(verbatim: L("config.acp_agent_prompt")))
                        TextField(L("config.acp_command"), text: $command,
                                  prompt: Text(verbatim: "gemini --experimental-acp"))
                        Picker(L("config.permission_mode"), selection: p.permissionMode) {
                            Text(verbatim: L("config.permission_ask")).tag(String?.none)
                            ForEach(Self.permissionModes.dropFirst(), id: \.self) {
                                Text(verbatim: L("config.permission_\($0)")).tag(String?.some($0))
                            }
                        }
                        Toggle(L("config.trust_senate_tools"), isOn: p.trustSenateTools)
                    } header: {
                        Text(verbatim: L("config.acp_section"))
                    } footer: {
                        Text(verbatim: L("config.acp_help"))
                    }
                }
            }
            .formStyle(.grouped)
            HStack {
                Spacer()
                Button(L("config.cancel"), role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button(L("config.done")) {
                    var profile = edit.profile
                    profile.name = profile.name.trimmingCharacters(in: .whitespaces)
                    profile.command = command.split(separator: " ").map(String.init)
                    if profile.runtime != "codex" { profile.speed = nil }
                    if profile.runtime == "acp" { profile.effort = nil; profile.model = nil; profile.reviewMode = nil }
                    done(profile)
                    dismiss()
                }
                .keyboardShortcut(.defaultAction)
                .disabled(nameProblem != nil)
            }
            .padding()
        }
        .frame(width: 460, height: 440)
        .onAppear { command = edit.profile.command.joined(separator: " ") }
    }

    private func optional(_ path: WritableKeyPath<ProfileSettings, String?>) -> Binding<String> {
        Binding(
            get: { edit.profile[keyPath: path] ?? "" },
            set: { edit.profile[keyPath: path] = $0.isEmpty ? nil : $0 }
        )
    }
}

/// A review mode (`[review_mode]`, a profile's `review_mode`), with "none"
/// for the default it falls back to.
struct ReviewModePicker: View {
    let title: String
    @Binding var selection: String?
    let noneLabel: String

    static let modes = ["plan", "manual", "accept_edits", "auto"]

    static func name(_ mode: String) -> String {
        modes.contains(mode) ? L("config.review_\(mode)") : mode
    }

    var body: some View {
        Picker(title, selection: $selection) {
            Text(verbatim: noneLabel).tag(String?.none)
            ForEach(Self.modes, id: \.self) { Text(verbatim: Self.name($0)).tag(String?.some($0)) }
            // A mode the file names that this version does not know.
            if let selection, !Self.modes.contains(selection) {
                Text(verbatim: selection).tag(String?.some(selection))
            }
        }
    }
}

/// Governance: how agents' actions are reviewed, who confirms what, and this
/// Mac's own Senate with its Speaker's desk.
struct GovernanceSettings: View {
    let app: AppModel
    let editor: ConfigEditor
    @State private var requireApprovalTouch = false
    @State private var updatingSecurity = false
    @State private var securityNotice: String?
    @State private var terminalID = ""
    @State private var terminalTeam = ""

    var body: some View {
        Form {
            if editor.draft != nil {
                Section {
                    ReviewModePicker(title: L("config.review_all"), selection: editor.binding(\.reviewModeDefault, default: nil),
                                     noneLabel: L("config.review_runtime_default"))
                    ReviewModePicker(title: "Claude Code", selection: editor.binding(\.reviewModeClaude, default: nil),
                                     noneLabel: L("config.review_use_default"))
                    ReviewModePicker(title: "Codex", selection: editor.binding(\.reviewModeCodex, default: nil),
                                     noneLabel: L("config.review_use_default"))
                    ReviewModePicker(title: "Antigravity", selection: editor.binding(\.reviewModeAgy, default: nil),
                                     noneLabel: L("config.review_use_default"))
                } header: {
                    Text(verbatim: L("config.review_mode"))
                } footer: {
                    Text(verbatim: L("config.review_help"))
                }
            }
            Section {
                Toggle(L("settings.touch_id_approvals"), isOn: Binding(
                    get: { requireApprovalTouch },
                    set: { value in Task { await updateApprovalTouch(value) } }
                ))
                .disabled(app.senateHome == nil || updatingSecurity)
                if let securityNotice {
                    Text(verbatim: securityNotice).font(.callout).foregroundStyle(.secondary)
                }
            } header: {
                Text(verbatim: L("settings.security"))
            } footer: {
                Text(verbatim: LFallback("settings.applies_immediately", "Changes above apply immediately."))
            }
            if editor.draft != nil {
                Section {
                    Toggle(isOn: Binding(
                        get: { editor.draft?.userPresenceAuth ?? true },
                        set: { value in Task { await setPresence(value) } }
                    )) {
                        Text(verbatim: L("config.presence"))
                        Text(verbatim: L("config.presence_help"))
                    }
                    ForEach(Array((editor.draft?.trustedTerminals ?? []).enumerated()), id: \.offset) { index, terminal in
                        HStack {
                            Image(systemName: "terminal").foregroundStyle(.secondary)
                            Text(verbatim: terminal.identifier)
                            if let team = terminal.team {
                                Text(verbatim: team).foregroundStyle(.secondary)
                            }
                            Spacer()
                            Button {
                                editor.draft?.trustedTerminals.remove(at: index)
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
                        TextField(L("config.terminal_id"), text: $terminalID, prompt: Text(verbatim: "com.vandyke.SecureCRT"))
                            .labelsHidden()
                        TextField(L("config.terminal_team"), text: $terminalTeam, prompt: Text(verbatim: L("config.terminal_team")))
                            .labelsHidden()
                            .frame(width: 140)
                        Button(L("config.add")) { addTerminal() }
                            .disabled(terminalID.trimmingCharacters(in: .whitespaces).isEmpty)
                    }
                } header: {
                    Text(verbatim: L("config.presence_section"))
                } footer: {
                    Text(verbatim: "\(L("config.terminals_help")) \(LFallback("config.saved_with_save", "Saved to senate.toml when you click Save."))")
                }
                Section {
                    Toggle(isOn: editor.binding(\.localEnabled, default: false)) {
                        Text(verbatim: L("config.local"))
                        Text(verbatim: L("config.local_help"))
                    }
                    // A compute node serves its control plane's Senate: one of
                    // its own would make two places decide for one person.
                    .disabled(editor.draft?.isNode == true && editor.draft?.localEnabled != true)
                    .accessibilityIdentifier("settings-local-toggle")
                    if editor.draft?.localEnabled == true {
                        TextField(L("config.local_name"), text: editor.text(\.localName),
                                  prompt: Text(verbatim: L("config.local_name_prompt", editor.draft?.person ?? "")))
                        TextField(L("config.local_speaker"), text: editor.text(\.localSpeaker),
                                  prompt: Text(verbatim: L("config.local_speaker_prompt")))
                        TextField(L("config.local_listen"), text: editor.text(\.localListen),
                                  prompt: Text(verbatim: "127.0.0.1:7979"))
                    }
                } header: {
                    Text(verbatim: L("config.local_section"))
                } footer: {
                    if editor.draft?.isNode == true {
                        Text(verbatim: L("config.local_node_footer", editor.draft?.nodeHub ?? ""))
                    } else {
                        Text(verbatim: L("config.local_footer"))
                    }
                }
                if editor.draft?.localEnabled == true {
                    Section {
                        TextListEditor(items: editor.binding(\.localSecretaries, default: []), prompt: L("config.secretary_prompt"))
                        ProfilePicker(title: L("config.secretary_profile"), names: editor.profileNames,
                                      selection: editor.binding(\.localSecretaryProfile, default: nil),
                                      noneLabel: L("config.profile_default"))
                    } header: {
                        Text(verbatim: L("config.desk"))
                    } footer: {
                        Text(verbatim: L("config.desk_help"))
                    }
                }
            }
        }
        .settingsPane()
        .task(id: app.senateHome) {
            if let home = app.senateHome {
                let security = await Task.detached { personSecurityStatus(home: home) }.value
                requireApprovalTouch = security.approvalTouchRequired
                securityNotice = security.notice
            }
        }
    }

    private func addTerminal() {
        let id = terminalID.trimmingCharacters(in: .whitespaces)
        let team = terminalTeam.trimmingCharacters(in: .whitespaces)
        guard !id.isEmpty else { return }
        editor.draft?.trustedTerminals.append(TrustedTerminalSettings(identifier: id, team: team.isEmpty ? nil : team))
        terminalID = ""
        terminalTeam = ""
    }

    /// Turning in-person confirmation off is itself confirmed in person.
    @MainActor
    private func setPresence(_ on: Bool) async {
        if !on {
            guard await Self.confirmInPerson(L("config.presence_off_reason")) else { return }
        }
        editor.draft?.userPresenceAuth = on
    }

    static func confirmInPerson(_ reason: String) async -> Bool {
        let context = LAContext()
        context.touchIDAuthenticationAllowableReuseDuration = 0
        return (try? await context.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason)) == true
    }

    @MainActor
    private func updateApprovalTouch(_ required: Bool) async {
        guard let home = app.senateHome, !updatingSecurity else { return }
        updatingSecurity = true
        defer { updatingSecurity = false }
        if !required {
            guard await Self.confirmInPerson(L("settings.touch_id_turn_off_reason")) else { return }
        }
        let changed = await Task.detached {
            setPersonApprovalTouch(home: home, required: required)
        }.value
        if changed {
            requireApprovalTouch = required
            securityNotice = nil
        } else {
            securityNotice = L("settings.security_verify_failed")
        }
    }
}

/// Advanced: the expert switch, and the file as text.
struct AdvancedSettings: View {
    let app: AppModel
    let editor: ConfigEditor

    var body: some View {
        Form {
            Section {
                Toggle(isOn: Binding(
                    get: { app.state.unsafeIgnoreExecutionAuth },
                    set: { value in Task { _ = await app.setUnsafeIgnoreExecutionAuth(value) } }
                )) {
                    Text(verbatim: L("settings.unsafe_ignore_auth"))
                    Text(verbatim: L("settings.unsafe_ignore_auth_help"))
                }
                .disabled(!app.state.online || app.isBusy("unsafe-mode"))
            } header: {
                Label(L("config.risky"), systemImage: "exclamationmark.triangle")
            } footer: {
                Text(verbatim: "\(L("config.risky_help")) \(LFallback("settings.applies_immediately", "Changes above apply immediately."))")
            }
            Section {
                CodeTextEditor(text: Bindable(editor).raw, editable: !editor.isDirty)
                    .frame(minHeight: 220)
                    .accessibilityIdentifier("config-raw")
                HStack {
                    Text(verbatim: editor.document?.path ?? "—")
                        .font(.callout).foregroundStyle(.secondary)
                        .lineLimit(1).truncationMode(.middle)
                        .textSelection(.enabled)
                    Spacer()
                    Button(L("config.reveal")) { reveal() }
                        .disabled(editor.document?.exists != true)
                }
            } header: {
                Text(verbatim: L("config.raw"))
            } footer: {
                Text(verbatim: L(editor.isDirty ? "config.fields_pending" : "config.raw_help"))
            }
        }
        .settingsPane()
    }

    private func reveal() {
        guard let path = editor.document?.path else { return }
        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: path)])
    }
}

/// Monospaced plain text with no smart quotes, dashes or corrections: a
/// curly quote would make the TOML unreadable.
struct CodeTextEditor: NSViewRepresentable {
    @Binding var text: String
    var editable = true

    func makeNSView(context: Context) -> NSScrollView {
        let scroll = NSTextView.scrollableTextView()
        guard let view = scroll.documentView as? NSTextView else { return scroll }
        view.delegate = context.coordinator
        view.font = .monospacedSystemFont(ofSize: NSFont.systemFontSize, weight: .regular)
        view.isRichText = false
        view.allowsUndo = true
        view.isAutomaticQuoteSubstitutionEnabled = false
        view.isAutomaticDashSubstitutionEnabled = false
        view.isAutomaticTextReplacementEnabled = false
        view.isAutomaticSpellingCorrectionEnabled = false
        view.isContinuousSpellCheckingEnabled = false
        view.textContainerInset = NSSize(width: 4, height: 6)
        view.string = text
        scroll.borderType = .noBorder
        scroll.drawsBackground = false
        return scroll
    }

    func updateNSView(_ scroll: NSScrollView, context: Context) {
        guard let view = scroll.documentView as? NSTextView else { return }
        if view.string != text { view.string = text }
        view.isEditable = editable
        view.textColor = editable ? .labelColor : .secondaryLabelColor
    }

    func makeCoordinator() -> Coordinator { Coordinator(text: $text) }

    final class Coordinator: NSObject, NSTextViewDelegate {
        var text: Binding<String>
        init(text: Binding<String>) { self.text = text }

        func textDidChange(_ notification: Notification) {
            guard let view = notification.object as? NSTextView else { return }
            text.wrappedValue = view.string
        }
    }
}
