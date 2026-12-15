import SenateCore
import SwiftUI

/// Settings → Machines: the machines of the control plane the app reaches
/// (the control plane and its compute nodes, `core.machines()`), and the
/// Mac the app shows: this one or a paired one (`RemoteMachineStore`, the
/// same choice as the menu bar's Machine menu and Remote Machines). This
/// Mac is renamed in `senate.toml` (saved through `editor`), a paired Mac
/// in this Mac's keychain.
struct MachinesSettings: View {
    let app: AppModel
    let editor: ConfigEditor
    @State private var refreshing = false
    @State private var removing: RemoteMachine?

    var body: some View {
        Form {
            Section {
                if app.clusterMachines.isEmpty {
                    Text(verbatim: L(app.state.online ? "machines.none" : "machines.offline_daemon"))
                        .foregroundStyle(.secondary)
                } else {
                    ForEach(app.clusterMachines, id: \.name) { machine in
                        ClusterMachineRow(machine: machine, remote: app.isRemote,
                                          editor: renamesHere(machine) ? editor : nil,
                                          update: updateAction(machine))
                    }
                    if fleetUpdates {
                        HStack {
                            if app.updating { ProgressView().controlSize(.small) }
                            Spacer()
                            Button(L("update.fleet_all")) {
                                Task { await app.applyUpdate(machines: FleetUpdate.targets(app.clusterMachines)) }
                            }
                            .disabled(app.updating || FleetUpdate.targets(app.clusterMachines).isEmpty)
                            .help(L("update.fleet_all_help"))
                            .accessibilityIdentifier("settings-machines-update-all")
                        }
                    }
                }
            } header: {
                HStack {
                    Text(verbatim: L("machines.section_cluster"))
                    Spacer()
                    if refreshing { ProgressView().controlSize(.small) }
                    Button {
                        Task {
                            refreshing = true
                            await app.refreshMachines()
                            refreshing = false
                        }
                    } label: {
                        Label(L("machines.refresh"), systemImage: "arrow.clockwise")
                    }
                    .labelStyle(.iconOnly)
                    .buttonStyle(.borderless)
                    .help(L("machines.refresh"))
                    .disabled(refreshing || !app.state.online)
                    .accessibilityIdentifier("settings-machines-refresh")
                }
            } footer: {
                Text(verbatim: L("machines.section_cluster_footer", app.machineName))
            }

            Section {
                ShownMacRow(app: app, machine: nil)
                ForEach(app.machines.machines) { machine in
                    ShownMacRow(app: app, machine: machine, renamable: true) { removing = machine }
                }
                HStack {
                    Spacer()
                    Button(L("machines.pair")) { app.showRemoteMachines() }
                        .accessibilityIdentifier("settings-machines-pair")
                }
            } header: {
                Text(verbatim: L("machines.section_shown"))
            } footer: {
                Text(verbatim: L("remote.section.shown_footer"))
            }
        }
        .settingsPane()
        .task(id: app.machines.selectedId) { await app.refreshMachines() }
        .confirmationDialog(
            L("remote.remove_title", removing?.name ?? ""),
            isPresented: Binding(get: { removing != nil }, set: { if !$0 { removing = nil } }),
            presenting: removing
        ) { machine in
            Button(L("remote.remove"), role: .destructive) {
                let shown = app.machines.selectedId == machine.id
                app.machines.remove(machine.id)
                if shown { app.restart() }
            }
        } message: { _ in
            Text(verbatim: L("remote.remove_message"))
        }
    }

    /// The daemon the app talks to is the control plane, with compute
    /// nodes: it can update them.
    private var fleetUpdates: Bool {
        app.hasMultipleMachines && FleetUpdate.hereIsControlPlane(app.clusterMachines)
    }

    /// A row's Update button, when it has one: the control plane (the
    /// daemon the app talks to) with a newer release, or a compute node
    /// that may be updated (`FleetUpdate.canUpdate`). Either way the
    /// control plane goes first, then the node; Touch ID asks first.
    private func updateAction(_ machine: MachineSummary) -> (() -> Void)? {
        guard FleetUpdate.hereIsControlPlane(app.clusterMachines), !app.updating else { return nil }
        if machine.isLocal {
            guard machine.updateAvailable != nil || app.updateStatus?.updateAvailable == true else { return nil }
            return { Task { await app.applyUpdate() } }
        }
        let controlPlane = app.clusterMachines.first(where: \.isLocal)?.version
        guard FleetUpdate.canUpdate(machine, controlPlaneVersion: controlPlane) else { return nil }
        return { Task { await app.applyUpdate(machines: [machine.name]) } }
    }

    /// The row of this very Mac, while the app shows it and its
    /// `senate.toml` reads field by field: renamed there.
    private func renamesHere(_ machine: MachineSummary) -> Bool {
        machine.isHere && !app.isRemote && editor.draft != nil
    }
}

/// A pencil that opens a small popover to rename a machine.
struct MachineRenameButton: View {
    /// The name the field starts with.
    let current: String
    let placeholder: String
    let footnote: String
    /// An empty name is a choice (back to the default), not a mistake.
    var allowsEmpty = false
    /// Why it cannot be renamed here, when it cannot: the button is off and
    /// says so.
    var disabledReason: String?
    var identifier = "machine-rename"
    /// Save `name`: nil when done, else why not.
    let rename: @MainActor (String) async -> String?

    @State private var showing = false
    @State private var name = ""
    @State private var problem: String?
    @State private var saving = false

    var body: some View {
        Button {
            name = current
            problem = nil
            showing = true
        } label: {
            Image(systemName: "pencil")
                .frame(width: 24, height: 24)
                .contentShape(Rectangle())
        }
        .buttonStyle(.borderless)
        .disabled(disabledReason != nil)
        .help(disabledReason ?? L("machines.rename"))
        .accessibilityLabel(L("machines.rename"))
        .accessibilityHint(disabledReason ?? "")
        .accessibilityIdentifier(identifier)
        .popover(isPresented: $showing, arrowEdge: .bottom) {
            VStack(alignment: .leading, spacing: Theme.Space.s) {
                Text(verbatim: L("machines.rename_title"))
                    .font(.headline)
                TextField(L("machines.rename_field"), text: $name, prompt: Text(verbatim: placeholder))
                    .textFieldStyle(.roundedBorder)
                    .onSubmit(commit)
                    .accessibilityIdentifier("\(identifier)-field")
                Text(verbatim: footnote)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                if let problem {
                    Label(problem, systemImage: "exclamationmark.triangle")
                        .font(.callout)
                        .foregroundStyle(Theme.danger)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
                HStack {
                    Spacer()
                    if saving { ProgressView().controlSize(.small) }
                    Button(L("config.cancel"), role: .cancel) { showing = false }
                        .keyboardShortcut(.cancelAction)
                    Button(L("machines.rename_save"), action: commit)
                        .keyboardShortcut(.defaultAction)
                        .disabled(saving || !canSave)
                }
            }
            .padding()
            .frame(width: 320)
        }
    }

    private var trimmed: String { name.trimmingCharacters(in: .whitespacesAndNewlines) }

    private var canSave: Bool { trimmed != current && (allowsEmpty || !trimmed.isEmpty) }

    private func commit() {
        guard canSave, !saving else { return }
        Task {
            saving = true
            defer { saving = false }
            if let why = await rename(trimmed) {
                problem = why
            } else {
                showing = false
            }
        }
    }
}

/// One machine of the control plane: its name and roles, its platform and
/// Senate, what it runs, and whether it is reached.
private struct ClusterMachineRow: View {
    let machine: MachineSummary
    /// The app shows a paired Mac: the machine it talks to is not this one.
    let remote: Bool
    /// This Mac's `senate.toml`, to rename it there; nil for any other row.
    var editor: ConfigEditor?
    /// Update it now; nil: no Update button.
    var update: (() -> Void)?

    var body: some View {
        HStack(alignment: .center, spacing: Theme.Space.s) {
            Image(systemName: MachineSymbol.of(hardware: machine.hardware, controlPlane: machine.isLocal))
                .font(.title3)
                .foregroundStyle(Theme.onSurfaceVariant)
                .frame(width: 28)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: Theme.Space.xs) {
                    Text(verbatim: machine.name)
                        .font(Theme.Fonts.row.weight(.medium))
                        .lineLimit(1)
                    ForEach(Array(MachineTag.tags(machine, remote: remote).enumerated()), id: \.offset) { _, tag in
                        Chip(text: tag.title, tone: tag == .thisMac ? .accent : .neutral)
                    }
                    if let chip = UpdateText.machineChip(machine) {
                        Chip(text: chip, tone: machine.updatePhase == "failed" ? .danger : .attention)
                    }
                }
                Text(verbatim: platform)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            Spacer(minLength: Theme.Space.s)
            VStack(alignment: .trailing, spacing: 3) {
                HStack(spacing: 5) {
                    StatusDot(online: machine.online, size: 7)
                    Text(verbatim: L(machine.online ? "machines.online" : "machines.offline"))
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(machine.online ? AnyShapeStyle(.secondary) : AnyShapeStyle(Theme.attention))
                }
                Text(verbatim: L("machines.counts", Int(machine.sessionCount), machine.profiles.count))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(.secondary)
                    .monospacedDigit()
            }
            if let update {
                Button(L("update.machine_update"), action: update)
                    .controlSize(.small)
                    .accessibilityIdentifier("settings-machines-update-\(machine.name)")
            }
            if let editor {
                MachineRenameButton(
                    current: editor.draft?.machineName ?? "",
                    placeholder: L("machines.rename_host_name"),
                    footnote: L("machines.rename_here_footer"),
                    allowsEmpty: true,
                    // The control plane lists a node by the name it joined
                    // with: a new one here alone would not match it.
                    disabledReason: editor.draft?.isNode == true ? L("machines.rename_node_help") : nil,
                    identifier: "settings-machines-rename-here"
                ) { name in
                    await editor.renameMachine(name)
                }
            }
        }
        .padding(.vertical, 2)
        .accessibilityElement(children: editor == nil && update == nil ? .combine : .contain)
    }

    private var platform: String {
        var parts = [String]()
        let os = [machine.os, machine.arch].filter { !$0.isEmpty }.joined(separator: " ")
        if !os.isEmpty { parts.append(os) }
        if !machine.version.isEmpty { parts.append(L("machines.version", machine.version)) }
        return parts.isEmpty ? "—" : parts.joined(separator: " · ")
    }
}

/// A machine's roles, as tags: the control plane or a node; and the one the
/// app talks to, which is this Mac unless a paired Mac is shown.
enum MachineTag: Equatable {
    case controlPlane, node, thisMac, connected

    static func tags(_ machine: MachineSummary, remote: Bool) -> [MachineTag] {
        var tags: [MachineTag] = [machine.isLocal ? .controlPlane : .node]
        if machine.isHere { tags.append(remote ? .connected : .thisMac) }
        return tags
    }

    var title: String {
        switch self {
        case .controlPlane: L("machines.tag_control_plane")
        case .node: L("machines.tag_node")
        case .thisMac: L("machines.tag_this_mac")
        case .connected: L("machines.tag_connected")
        }
    }
}
