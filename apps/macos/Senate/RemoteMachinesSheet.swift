import AppKit
import SenateCore
import SwiftUI

extension AppModel {
    /// Open Remote Machines: the paired Macs, pairing another, and which
    /// one the app shows.
    func showRemoteMachines() {
        NSApplication.shared.activate()
        openWindow?(id: RemoteMachinesView.windowID)
    }

    /// The Mac the app shows, for people: "This Mac" or the paired Mac's
    /// name.
    var machineName: String { remote?.name ?? L("remote.this_mac") }
}

/// Remote Machines (its own window, from the menu bar, the account menu or
/// the sidebar's remote banner): the Mac the app shows, this one or a
/// paired one such as a Mac Studio; each paired Mac's name, fixed LAN and
/// mesh addresses, grant and its end; and pairing another with the code
/// `senate setup remote pair` shows there.
struct RemoteMachinesView: View {
    static let windowID = "remote-machines"

    let app: AppModel
    @State private var pairing = RemotePairing()
    @State private var code = ""
    @State private var newName = ""
    @State private var newFallbacks = ""
    @State private var deviceName = remoteDeviceSlug(Host.current().localizedName ?? "mac")
    @State private var problem: String?
    @State private var removing: RemoteMachine?

    var body: some View {
        Form {
            Section {
                ShownMacRow(app: app, machine: nil)
                ForEach(app.machines.machines) { machine in
                    ShownMacRow(app: app, machine: machine)
                }
            } header: {
                Text(verbatim: L("remote.section.shown"))
            } footer: {
                Text(verbatim: L("remote.section.shown_footer"))
                    .foregroundStyle(.secondary)
            }

            ForEach(app.machines.machines) { machine in
                RemoteMachineDetail(app: app, machine: machine, problem: $problem) {
                    removing = machine
                }
            }

            pairSection

            if let problem {
                Section {
                    Label(problem, systemImage: "exclamationmark.triangle")
                        .foregroundStyle(Theme.danger)
                }
            }
        }
        .formStyle(.grouped)
        .frame(minWidth: 520, idealWidth: 560, minHeight: 480)
        .navigationTitle(L("remote.title"))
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
        .onDisappear { if case .paired = pairing.phase { pairing.cancel() } }
    }

    @ViewBuilder private var pairSection: some View {
        Section {
            switch pairing.phase {
            case .idle, .failed:
                TextField(L("remote.pair.code"), text: $code, axis: .vertical)
                    .lineLimit(2...4)
                    .font(Theme.Fonts.code)
                TextField(L("remote.pair.name"), text: $newName, prompt: Text(verbatim: "Mac Studio"))
                TextField(L("remote.pair.fallbacks"), text: $newFallbacks, prompt: Text(verbatim: "192.168.1.20:9443, 10.126.0.2:9443"))
                    .font(Theme.Fonts.code)
                TextField(L("remote.pair.device"), text: $deviceName)
                    .font(Theme.Fonts.code)
                if case let .failed(message) = pairing.phase {
                    Label(message, systemImage: "exclamationmark.triangle")
                        .foregroundStyle(Theme.danger)
                }
                HStack {
                    Button(L("remote.pair.paste")) {
                        code = NSPasteboard.general.string(forType: .string)?
                            .trimmingCharacters(in: .whitespacesAndNewlines) ?? code
                    }
                    Spacer()
                    Button(L("remote.pair.start")) { startPairing() }
                        .keyboardShortcut(.defaultAction)
                        .disabled(code.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
            case .connecting:
                HStack(spacing: Theme.Space.s) {
                    ProgressView().controlSize(.small)
                    Text(verbatim: L("remote.pair.connecting"))
                    Spacer()
                    Button(L("remote.pair.cancel")) { pairing.cancel() }
                }
            case let .comparing(comparison, scopes, expires):
                VStack(alignment: .leading, spacing: Theme.Space.s) {
                    Text(verbatim: L("remote.pair.compare"))
                    Text(verbatim: comparison)
                        .font(.system(.title, design: .monospaced, weight: .semibold))
                        .textSelection(.enabled)
                        .accessibilityLabel(comparison.map(String.init).joined(separator: " "))
                    LabeledContent(L("remote.grant"), value: scopes.summary)
                    LabeledContent(L("remote.until"), value: expires.map {
                        $0.formatted(date: .abbreviated, time: .shortened)
                    } ?? L("remote.permanent"))
                    HStack(spacing: Theme.Space.s) {
                        ProgressView().controlSize(.small)
                        Text(verbatim: L("remote.pair.waiting"))
                            .foregroundStyle(Theme.onSurfaceVariant)
                        Spacer()
                        Button(L("remote.pair.cancel")) { pairing.cancel() }
                    }
                }
            case let .paired(machine):
                Label(L("remote.pair.done", machine.name), systemImage: "checkmark.seal")
                    .foregroundStyle(Theme.success)
                HStack {
                    Button(L("remote.pair.another")) {
                        pairing.cancel()
                        code = ""
                        newName = ""
                        newFallbacks = ""
                    }
                    Spacer()
                    Button(L("remote.use", machine.name)) {
                        app.switchMachine(to: machine.id)
                        pairing.cancel()
                    }
                    .keyboardShortcut(.defaultAction)
                }
            }
        } header: {
            Text(verbatim: L("remote.pair.title"))
        } footer: {
            VStack(alignment: .leading, spacing: 4) {
                Text(verbatim: L("remote.pair.footer"))
                Text(verbatim: "senate setup remote pair --app-read --app-control --app-speaker --attach --expires never --qr")
                    .font(Theme.Fonts.code)
                    .textSelection(.enabled)
            }
            .foregroundStyle(.secondary)
        }
    }

    private func startPairing() {
        problem = nil
        guard let fallbacks = RemoteMachine.parseAddresses(newFallbacks) else {
            problem = L("remote.bad_address")
            return
        }
        let device = remoteDeviceSlug(deviceName)
        deviceName = device
        pairing.start(code: code, deviceName: device, name: newName, fallbacks: fallbacks, store: app.machines)
    }
}

/// A paired Mac's settings: its name, fixed addresses, grant, and Remove.
private struct RemoteMachineDetail: View {
    let app: AppModel
    let machine: RemoteMachine
    @Binding var problem: String?
    let remove: () -> Void
    @State private var name = ""
    @State private var fallbacks = ""

    var body: some View {
        Section {
            TextField(L("remote.pair.name"), text: $name)
                .onSubmit(saveName)
            LabeledContent(L("remote.address"), value: machine.at)
                .font(Theme.Fonts.code)
            TextField(L("remote.pair.fallbacks"), text: $fallbacks, prompt: Text(verbatim: "192.168.1.20:9443, 10.126.0.2:9443"))
                .font(Theme.Fonts.code)
                .onSubmit(saveFallbacks)
            LabeledContent(L("remote.grant"), value: machine.scopes.summary)
            LabeledContent(L("remote.until")) {
                if let expiresAt = machine.expiresAt {
                    Text(verbatim: machine.expired()
                        ? L("remote.expired")
                        : expiresAt.formatted(date: .abbreviated, time: .omitted))
                        .foregroundStyle(machine.expired() ? Theme.danger : Theme.onSurface)
                } else {
                    Text(verbatim: L("remote.permanent"))
                }
            }
            LabeledContent(L("remote.key"), value: String(machine.hostPin.prefix(16)))
                .font(Theme.Fonts.code)
            HStack {
                Button(L("remote.remove"), role: .destructive, action: remove)
                Spacer()
                if app.machines.selectedId != machine.id {
                    Button(L("remote.use", machine.name)) { app.switchMachine(to: machine.id) }
                }
            }
        } header: {
            Text(verbatim: machine.name)
        }
        .onAppear {
            name = machine.name
            fallbacks = machine.fallbacks.joined(separator: ", ")
        }
        .onChange(of: machine) { _, next in
            name = next.name
            fallbacks = next.fallbacks.joined(separator: ", ")
        }
    }

    private func saveName() {
        do {
            try app.machines.rename(machine.id, to: name)
            problem = nil
        } catch {
            problem = describe(error)
        }
    }

    private func saveFallbacks() {
        guard let parsed = RemoteMachine.parseAddresses(fallbacks) else {
            problem = L("remote.bad_address")
            return
        }
        do {
            try app.machines.setFallbacks(machine.id, parsed)
            problem = nil
        } catch {
            problem = describe(error)
        }
    }
}

/// The menu bar's Machine menu: the Mac the app shows, and Remote
/// Machines….
struct RemoteMachineMenu: View {
    let app: AppModel

    var body: some View {
        Menu {
            Toggle(isOn: Binding(get: { app.machines.selectedId == nil }, set: { if $0 { app.switchMachine(to: nil) } })) {
                Label(L("remote.this_mac"), systemImage: "laptopcomputer")
            }
            ForEach(app.machines.machines) { machine in
                Toggle(isOn: Binding(
                    get: { app.machines.selectedId == machine.id },
                    set: { if $0 { app.switchMachine(to: machine.id) } }
                )) {
                    Label(machine.name, systemImage: "desktopcomputer")
                }
            }
            Divider()
            Button(L("remote.manage")) { app.showRemoteMachines() }
        } label: {
            Label(L("remote.menu", app.machineName), systemImage: app.isRemote ? "desktopcomputer" : "laptopcomputer")
        }
    }
}

/// At the sidebar's foot while the app shows a paired Mac: which one, and
/// back to this Mac in one click.
struct RemoteMachineBanner: View {
    let store: CoreStore

    var body: some View {
        if let machine = store.app.remote {
            HStack(spacing: Theme.Space.s) {
                Image(systemName: "desktopcomputer")
                    .foregroundStyle(Theme.primary)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 1) {
                    Text(verbatim: machine.name)
                        .font(Theme.Fonts.label)
                        .foregroundStyle(Theme.onSurface)
                        .lineLimit(1)
                    Text(verbatim: store.state.online ? L("remote.banner.connected") : L("remote.banner.offline"))
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(1)
                }
                Spacer(minLength: 0)
                Button(L("remote.this_mac")) { store.app.switchMachine(to: nil) }
                    .buttonStyle(.pill(.tonal))
                    .help(L("remote.switch_back"))
            }
            .padding(.horizontal, Theme.Space.s)
            .padding(.vertical, 6)
            .background(Theme.primaryContainer.opacity(0.5), in: RoundedRectangle(cornerRadius: 8))
            .contextMenu {
                Button(L("remote.manage")) { store.app.showRemoteMachines() }
            }
            .padding(.horizontal, Theme.Space.s)
            .padding(.top, Theme.Space.s)
            .accessibilityElement(children: .combine)
            .accessibilityLabel(L("remote.banner.a11y", machine.name))
        }
    }
}

/// One choice of the Mac the app shows (Remote Machines, and Settings →
/// Machines): this Mac or a paired one, chosen with a click; a paired one
/// may offer Rename and Remove.
struct ShownMacRow: View {
    let app: AppModel
    let machine: RemoteMachine?
    /// A paired Mac offers Rename (what this Mac calls it).
    var renamable = false
    var onRemove: (() -> Void)?

    /// The kind of Mac, known for the one the app shows now (the machine
    /// of the daemon it talks to).
    private var hardware: String? {
        guard app.machines.selectedId == machine?.id else { return nil }
        return app.clusterMachines.first(where: \.isHere)?.hardware
    }

    var body: some View {
        let id = machine?.id
        let chosen = app.machines.selectedId == id
        HStack(spacing: Theme.Space.s) {
            Button {
                app.switchMachine(to: id)
            } label: {
                HStack(spacing: Theme.Space.s) {
                    Image(systemName: chosen ? "checkmark.circle.fill" : "circle")
                        .foregroundStyle(chosen ? Theme.primary : Theme.onSurfaceVariant)
                        .accessibilityHidden(true)
                    Image(systemName: MachineSymbol.of(hardware: hardware, controlPlane: machine != nil))
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(verbatim: machine?.name ?? L("remote.this_mac"))
                            .font(Theme.Fonts.row)
                        if let machine {
                            Text(verbatim: machine.at)
                                .font(Theme.Fonts.code)
                                .foregroundStyle(Theme.onSurfaceVariant)
                        }
                    }
                    Spacer(minLength: 0)
                    if chosen, app.state.online {
                        StatusDot(online: true, size: 8)
                    }
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityAddTraits(chosen ? .isSelected : [])
            if let machine, renamable {
                MachineRenameButton(
                    current: machine.name,
                    placeholder: machine.at,
                    footnote: L("machines.rename_paired_footer"),
                    identifier: "settings-machines-rename-\(machine.pinPrefix)"
                ) { name in
                    do {
                        try app.machines.rename(machine.id, to: name)
                        return nil
                    } catch {
                        return describe(error)
                    }
                }
            }
            if machine != nil, let onRemove {
                Button(role: .destructive, action: onRemove) {
                    Image(systemName: "minus.circle")
                }
                .buttonStyle(.borderless)
                .help(L("remote.remove"))
                .accessibilityLabel(L("remote.remove"))
            }
        }
    }
}
