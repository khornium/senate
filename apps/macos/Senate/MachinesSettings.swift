import SenateCore
import SwiftUI

/// Settings → Machines: the machines of the control plane the app reaches
/// (the control plane and its compute nodes, `core.machines()`), and the
/// Mac the app shows: this one or a paired one (`RemoteMachineStore`, the
/// same choice as the menu bar's Machine menu and Remote Machines).
struct MachinesSettings: View {
    let app: AppModel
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
                        ClusterMachineRow(machine: machine, remote: app.isRemote)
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
                    ShownMacRow(app: app, machine: machine) { removing = machine }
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
}

/// One machine of the control plane: its name and roles, its platform and
/// Senate, what it runs, and whether it is reached.
private struct ClusterMachineRow: View {
    let machine: MachineSummary
    /// The app shows a paired Mac: the machine it talks to is not this one.
    let remote: Bool

    var body: some View {
        HStack(alignment: .center, spacing: Theme.Space.s) {
            Image(systemName: MachineSymbol.of(controlPlane: machine.isLocal))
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
        }
        .padding(.vertical, 2)
        .accessibilityElement(children: .combine)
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
