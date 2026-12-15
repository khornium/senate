import SenateCore
import SwiftUI

/// Top-bar profile/avatar button opening Account, Paired Macs, and Settings.
struct ProfileAvatarButton: View {
    @Environment(CoreStore.self) private var store
    @Environment(Router.self) private var router

    private var initial: String? {
        guard let person = store.state?.person?.trimmingCharacters(in: .whitespacesAndNewlines),
              let first = person.first else { return nil }
        return String(first).uppercased()
    }

    var body: some View {
        Button {
            router.showingAccount = true
        } label: {
            ZStack(alignment: .bottomTrailing) {
                if let initial {
                    Text(initial)
                        .font(.caption.weight(.semibold))
                        .frame(width: 28, height: 28)
                        .background(Color.accentColor.opacity(0.16), in: Circle())
                        .foregroundStyle(Color.accentColor)
                } else {
                    Image(systemName: "person.crop.circle")
                        .font(.title3)
                }
                Circle()
                    .fill(store.online ? .green : .red)
                    .frame(width: 8, height: 8)
                    .overlay { Circle().stroke(.background, lineWidth: 1.5) }
            }
        }
        .accessibilityLabel(String(localized: "Account & Settings"))
    }
}

/// Account, Paired Macs, and Settings (replacing the old More tab).
struct AccountSheet: View {
    @Environment(MachineStore.self) private var machines
    @Environment(CoreStore.self) private var store
    @Environment(Router.self) private var router
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        @Bindable var store = store
        List {
            Section(String(localized: "Account")) {
                if let person = store.state?.person {
                    LabeledContent(String(localized: "Person"), value: person)
                }
                if let machine = machines.selected {
                    LabeledContent(String(localized: "Grant"), value: machine.scopes.summary)
                    if let expiresAt = machine.expiresAt {
                        LabeledContent(
                            machine.expired() ? String(localized: "Grant expired") : String(localized: "Grant until"),
                            value: expiresAt.formatted(date: .abbreviated, time: .omitted)
                        )
                        .foregroundStyle(machine.expired() ? .red : .primary)
                    } else {
                        LabeledContent(String(localized: "Grant until"), value: String(localized: "Permanent"))
                    }
                }
            }

            if store.online {
                Section {
                    NavigationLink {
                        ProfileStatsView()
                    } label: {
                        Label(String(localized: "Activity"), systemImage: "chart.bar.xaxis")
                    }
                }
            }

            Section(String(localized: "Macs")) {
                MachineSwitcher()
                NavigationLink {
                    MachinesView()
                } label: {
                    Label(String(localized: "Manage Macs"), systemImage: "desktopcomputer")
                }
                Button(String(localized: "Pair another Mac"), systemImage: "plus") {
                    dismiss()
                    router.pairingCode = nil
                    router.pairing = true
                }
                Button(String(localized: "Reconnect"), systemImage: "arrow.clockwise") {
                    store.foreground()
                }
                .disabled(store.machine == nil)
            }

            Section(String(localized: "Settings")) {
                Toggle(String(localized: "Show inactive sessions & committees"), isOn: $store.showInactive)
                Toggle(String(localized: "Hide private committees"), isOn: $store.hidePrivate)
                if store.online {
                    UnsafeModeToggle()
                }
            }
        }
        .navigationTitle(String(localized: "Account & Settings"))
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .confirmationAction) {
                Button(String(localized: "Done")) { dismiss() }
            }
        }
    }
}

/// Which Mac the app shows.
struct MachineSwitcher: View {
    @Environment(MachineStore.self) private var machines
    @Environment(CoreStore.self) private var store

    var body: some View {
        if machines.machines.count > 1 {
            Picker(String(localized: "Mac"), selection: Binding(
                get: { machines.selectedId ?? "" },
                set: { machines.select($0) }
            )) {
                ForEach(machines.machines) { Text($0.name).tag($0.id) }
            }
        } else if let machine = machines.selected {
            LabeledContent(String(localized: "Mac"), value: machine.name)
        }
        HStack {
            Circle().fill(store.online ? .green : .red).frame(width: 8, height: 8)
            Text(store.online ? String(localized: "Connected") : String(localized: "Offline"))
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }
}

/// The paired Macs: rename, forget, pair another; and what Bonjour finds.
struct MachinesView: View {
    @Environment(MachineStore.self) private var machines
    @Environment(LANBrowser.self) private var browser
    @Environment(Router.self) private var router

    var body: some View {
        List {
            Section(String(localized: "Paired")) {
                ForEach(machines.machines) { machine in
                    Button {
                        machines.select(machine.id)
                    } label: {
                        VStack(alignment: .leading, spacing: 3) {
                            HStack {
                                Text(machine.name).font(.headline)
                                if machine.id == machines.selectedId { Image(systemName: "checkmark") }
                            }
                            Text(machine.candidates.joined(separator: " · ")).font(.caption.monospaced())
                            Text(machine.scopes.summary).font(.caption)
                            Text(machine.grantText)
                                .font(.caption2)
                                .foregroundStyle(machine.expired() ? .red : .secondary)
                        }
                    }
                    .foregroundStyle(.primary)
                }
                .onDelete { offsets in
                    for i in offsets { machines.remove(machines.machines[i].id) }
                }
                Button(String(localized: "Pair another Mac"), systemImage: "plus") {
                    router.showingAccount = false
                    router.pairingCode = nil
                    router.pairing = true
                }
            }
            Section {
                ForEach(browser.found) { mac in
                    HStack {
                        Text(mac.name)
                        Spacer()
                        if let pin = mac.pinPrefix, machines.matching(pinPrefix: pin) != nil {
                            Text("paired").font(.caption).foregroundStyle(.secondary)
                        }
                    }
                }
                if browser.found.isEmpty {
                    Text(browser.problem ?? String(localized: "No Mac with remote access on this network."))
                        .foregroundStyle(.secondary)
                }
            } header: {
                Text("On this network")
            } footer: {
                Text("A Mac lists here while its remote listener is on. Pair it with senate setup remote pair --ios --qr there.")
            }
        }
        .navigationTitle(String(localized: "Macs"))
    }
}
