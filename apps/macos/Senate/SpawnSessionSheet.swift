import AppKit
import SwiftUI
import SenateCore

/// What the sidebar's quick spawn starts a session on.
struct SpawnTarget: Identifiable, Equatable {
    let committee: String
    var id: String { committee }
}

/// A new hosted session on this Mac, from a committee's `+` in the sidebar:
/// a launch profile or a runtime, the committee (filled in), a directory, a
/// name and a first prompt. Started as the person (the daemon's spawn);
/// once this machine lists it, its page opens.
struct SpawnSessionSheet: View {
    let store: CoreStore
    let target: SpawnTarget
    @Environment(\.dismiss) private var dismiss

    /// This daemon's own profiles (with their models).
    @State private var localProfiles: [LaunchProfileView] = []
    /// The machine it starts on, by name; empty: the daemon's own.
    @State private var machine = ""
    @State private var profile = ""
    @State private var runtime = "claude"
    @State private var committee = ""
    @State private var cwd = ""
    @State private var alias = ""
    @State private var prompt = ""
    @State private var starting = false
    @State private var failure: String?

    private var committees: [String] {
        var all = store.roster.map(\.committee)
        for g in store.state.groups { if let c = g.committee, !all.contains(c) { all.append(c) } }
        if !all.contains(target.committee) { all.append(target.committee) }
        return all.sorted()
    }

    private var ready: Bool {
        !committee.isEmpty && !cwd.trimmingCharacters(in: .whitespaces).isEmpty && !starting && store.state.online
            && SpawnMachineChoice.online(machine, in: store.machines)
    }

    /// The profiles the chosen machine offers.
    private var profiles: [LaunchProfileView] {
        SpawnMachineChoice.profiles(
            on: machine, machines: store.machines, here: store.hereMachineName, local: localProfiles)
    }

    /// The directory is on another machine than this Mac: typed, not
    /// chosen in this Mac's Finder.
    private var pathElsewhere: Bool {
        SpawnMachineChoice.pathElsewhere(machine: machine, here: store.hereMachineName, remote: store.app.isRemote)
    }

    /// The name of the machine the directory is on, for people.
    private var targetName: String {
        machine.isEmpty ? (store.hereMachineName ?? store.app.machineName) : machine
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text(verbatim: L("spawn.title", committee.isEmpty ? target.committee : committee))
                .font(Theme.Fonts.heading)
                .padding([.horizontal, .top], Theme.Space.l)
                .padding(.bottom, Theme.Space.s)
            Form {
                if store.hasMultipleMachines {
                    Section {
                        Picker(L("spawn.machine"), selection: $machine) {
                            ForEach(store.machines, id: \.name) { m in
                                MachineChoiceLabel(machine: m, remote: store.app.isRemote).tag(m.name)
                                    .disabled(!m.online)
                            }
                        }
                        .accessibilityIdentifier("spawn-machine")
                    } footer: {
                        if !SpawnMachineChoice.online(machine, in: store.machines) {
                            Text(verbatim: L("spawn.machine_offline", machine))
                                .foregroundStyle(Theme.attention)
                        }
                    }
                }
                Section {
                    Picker(L("spawn.profile"), selection: $profile) {
                        Text(verbatim: L("spawn.no_profile")).tag("")
                        ForEach(profiles, id: \.name) { p in
                            Text(verbatim: SpawnMachineChoice.label(p)).tag(p.name)
                        }
                    }
                    if profile.isEmpty {
                        Picker(L("spawn.runtime"), selection: $runtime) {
                            Text(verbatim: "Claude Code").tag("claude")
                            Text(verbatim: "Codex").tag("codex")
                            Text(verbatim: "Antigravity").tag("agy")
                        }
                    } else if let note = profiles.first(where: { $0.name == profile })?.note, !note.isEmpty {
                        Text(verbatim: note)
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(Theme.onSurfaceVariant)
                    }
                }
                Section {
                    Picker(L("spawn.committee"), selection: $committee) {
                        ForEach(committees, id: \.self) { Text(verbatim: $0).tag($0) }
                    }
                    HStack(spacing: Theme.Space.xs) {
                        TextField(L("spawn.directory"), text: $cwd, prompt: Text(verbatim: L("spawn.directory_placeholder")))
                            .font(Theme.Fonts.code)
                        let dirs = store.sessionDirectories(on: machine.isEmpty ? nil : machine)
                        if !dirs.isEmpty {
                            Menu {
                                ForEach(dirs, id: \.self) { dir in Button(dir) { cwd = dir } }
                            } label: {
                                Image(systemName: "clock")
                            }
                            .menuIndicator(.hidden)
                            .fixedSize()
                            .help(L("spawn.recent"))
                            .accessibilityLabel(L("spawn.recent"))
                        }
                        if !pathElsewhere {
                            Button(L("spawn.choose")) { choose() }
                        }
                    }
                } footer: {
                    if pathElsewhere {
                        Text(verbatim: L("spawn.directory_on", targetName))
                            .foregroundStyle(.secondary)
                    }
                }
                Section {
                    TextField(L("spawn.alias"), text: $alias, prompt: Text(verbatim: L("spawn.optional")))
                    TextField(L("spawn.prompt"), text: $prompt, prompt: Text(verbatim: L("spawn.optional")), axis: .vertical)
                        .lineLimit(2...6)
                }
            }
            .formStyle(.grouped)
            .frame(minHeight: 330)
            if let failure {
                Text(verbatim: failure)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.danger)
                    .fixedSize(horizontal: false, vertical: true)
                    .padding(.horizontal, Theme.Space.l)
            }
            HStack(spacing: Theme.Space.s) {
                Spacer()
                if starting { ProgressView().controlSize(.small) }
                Button(L("link.cancel")) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button(L("spawn.start")) { start() }
                    .keyboardShortcut(.defaultAction)
                    .buttonStyle(.borderedProminent)
                    .disabled(!ready)
            }
            .padding(Theme.Space.l)
        }
        .frame(width: 460)
        .task {
            if committee.isEmpty { committee = target.committee }
            if cwd.isEmpty {
                let here = store.state.groups.first { $0.committee == target.committee }?.sessions.first?.dir
                cwd = here ?? store.sessionDirectories.first ?? ""
            }
            if machine.isEmpty, let here = store.hereMachineName { machine = here }
            localProfiles = await store.launchProfiles()
            await store.refreshMachines()
            if machine.isEmpty, let here = store.hereMachineName { machine = here }
        }
        .onChange(of: machine) { old, new in
            // A profile the newly chosen machine does not have goes.
            if !profile.isEmpty, !profiles.contains(where: { $0.name == profile }) { profile = "" }
            // A directory of the machine left behind gives way to one of
            // the machine chosen, when it has any.
            guard !old.isEmpty else { return }
            if cwd.isEmpty || store.sessionDirectories(on: old).contains(cwd),
               let first = store.sessionDirectories(on: new.isEmpty ? nil : new).first {
                cwd = first
            }
        }
    }

    private func choose() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = false
        if !cwd.isEmpty { panel.directoryURL = URL(fileURLWithPath: cwd, isDirectory: true) }
        if panel.runModal() == .OK, let url = panel.url { cwd = url.path }
    }

    private func start() {
        starting = true
        failure = nil
        Task {
            let spawned = await store.spawnSession(
                committee: committee,
                profile: profile.isEmpty ? nil : profile,
                runtime: profile.isEmpty ? runtime : nil,
                cwd: cwd,
                alias: alias.trimmingCharacters(in: .whitespaces).isEmpty ? nil : alias.trimmingCharacters(in: .whitespaces),
                prompt: prompt.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : prompt,
                machine: SpawnMachineChoice.spawnMachine(machine, here: store.hereMachineName)
            )
            starting = false
            guard let spawned else {
                failure = store.actionError
                return
            }
            store.folded.remove(committee)
            dismiss()
            await store.openWhenListed(spawned.sessionId)
        }
    }
}

/// A machine in the spawn sheet's picker: its symbol, name and what it is.
private struct MachineChoiceLabel: View {
    let machine: MachineSummary
    let remote: Bool

    var body: some View {
        Label {
            Text(verbatim: title)
        } icon: {
            Image(systemName: MachineSymbol.of(hardware: machine.hardware, controlPlane: machine.isLocal))
        }
    }

    private var title: String {
        var parts = [machine.name]
        parts += MachineTag.tags(machine, remote: remote).filter { $0 != .node }.map(\.title)
        if !machine.online { parts.append(L("machines.offline")) }
        return parts.joined(separator: " · ")
    }
}

/// The spawn sheet's choice of machine, as rules the tests read.
enum SpawnMachineChoice {
    /// The profiles `machine` offers: the daemon's own (with their models)
    /// for its own machine, else what the control plane lists for it.
    static func profiles(
        on machine: String, machines: [MachineSummary], here: String?, local: [LaunchProfileView]
    ) -> [LaunchProfileView] {
        if machine.isEmpty || machine == here { return local }
        return machines.first { $0.name == machine }?.profiles ?? []
    }

    /// What `spawnSession` is given: nil for the daemon's own machine.
    static func spawnMachine(_ machine: String, here: String?) -> String? {
        machine.isEmpty || machine == here ? nil : machine
    }

    /// The directory is on another machine than this physical Mac.
    static func pathElsewhere(machine: String, here: String?, remote: Bool) -> Bool {
        remote || !(machine.isEmpty || machine == here)
    }

    /// A machine not listed (an older daemon, or none chosen) counts as
    /// online: the daemon says if it is not.
    static func online(_ machine: String, in machines: [MachineSummary]) -> Bool {
        machines.first { $0.name == machine }?.online ?? true
    }

    /// A profile as the picker shows it; a node names no model.
    static func label(_ profile: LaunchProfileView) -> String {
        [profile.name, profile.runtime, profile.model].compactMap { $0 }.joined(separator: " · ")
    }
}
