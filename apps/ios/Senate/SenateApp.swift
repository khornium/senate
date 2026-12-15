import SwiftUI

/// Senate on iPhone and iPad: the Senate app for a Mac paired over the
/// local network (`senate setup remote pair --ios --qr` on the Mac).
@main
struct SenateApp: App {
    @State private var machines = MachineStore()
    @State private var store = CoreStore()
    @State private var browser = LANBrowser()
    @State private var router = Router()
    @State private var network = NetworkWatch()
    /// The app went to the background since it was last active: only coming
    /// back from there reconnects, never `.inactive → .active` (after a
    /// Face ID sheet, Control Center or a banner), which would cut the
    /// connection under a vote or an attach that is going on.
    @State private var backgrounded = false
    @Environment(\.scenePhase) private var phase

    var body: some Scene {
        WindowGroup {
            RootView()
                .environment(machines)
                .environment(store)
                .environment(browser)
                .environment(router)
                .onOpenURL { router.open($0) }
                .task {
                    #if DEBUG
                    // A live check's pairing: the code a test machine offers,
                    // straight into the pairing sheet (and paired at once).
                    if let code = ProcessInfo.processInfo.environment["SENATE_PAIR_CODE"] {
                        router.pairingCode = code
                        router.autoPair = ProcessInfo.processInfo.environment["SENATE_PAIR_AUTO"] == "1"
                        router.pairing = true
                    }
                    if let link = ProcessInfo.processInfo.environment["SENATE_OPEN"], let url = URL(string: link) {
                        router.open(url)
                    }
                    #endif
                    store.notifier?.requestAuthorization()
                    store.notifier?.opened = { router.open($0) }
                    if let machine = machines.selected { store.connect(machine) }
                    // Wi‑Fi ↔ cellular, a VPN: reconnect at once over the new path.
                    network.start { store.networkChanged() }
                }
                .onChange(of: machines.selectedId) {
                    if let machine = machines.selected { store.connect(machine) } else { store.disconnect() }
                }
                .onChange(of: phase) { _, phase in
                    switch phase {
                    case .active:
                        browser.start()
                        if backgrounded {
                            backgrounded = false
                            store.foreground()
                        }
                    case .background:
                        backgrounded = true
                        browser.stop()
                    default:
                        break
                    }
                }
                .task(id: Rediscovery.Key(found: browser.found, online: store.online, machine: machines.selectedId,
                                          path: store.pathGeneration)) {
                    await Rediscovery.follow(machines: machines, store: store, browser: browser)
                }
        }
    }
}

/// Keeping the core on the best address of the selected Mac, of those it
/// has ([`Machine.candidates`]): its LAN address while Bonjour lists it
/// (coming home moves there, once per network), and the address it was
/// paired at (a mesh address) when it is off the LAN or the LAN does not
/// reach it. The pinned key decides at either whether it is the one.
enum Rediscovery {
    struct Key: Hashable {
        let found: [FoundMac]
        let online: Bool
        let machine: String?
        let path: Int
    }

    static func follow(machines: MachineStore, store: CoreStore, browser: LANBrowser) async {
        guard let machine = machines.selected else { return }
        guard let mac = browser.found.first(where: { $0.pinPrefix == machine.pinPrefix }) else {
            // Not on this LAN (roaming): while offline, the paired address.
            guard !store.online else { return }
            try? await Task.sleep(for: .seconds(3))
            guard !Task.isCancelled, !store.online, store.endpoint != machine.at else { return }
            store.moved(to: machine.at)
            return
        }
        if store.online {
            // Reached elsewhere (over a mesh) and back on its LAN: prefer
            // the LAN, once per network, unless already there.
            guard store.lanTried != store.pathGeneration, store.endpoint != machine.lanAt else { return }
        } else {
            // Give a reconnect at the current address its moment first.
            try? await Task.sleep(for: .seconds(1))
            guard !Task.isCancelled, !store.online else { return }
        }
        guard let at = await LANBrowser.resolve(mac.endpoint), !Task.isCancelled else { return }
        if at != store.endpoint {
            store.lanTried = store.pathGeneration
            if store.moved(to: at) { machines.foundOnLAN(machine.id, at: at) }
            return
        }
        // Already there and offline: the LAN does not reach it (a guest
        // network); the paired address may.
        guard !store.online else { return }
        try? await Task.sleep(for: .seconds(3))
        guard !Task.isCancelled, !store.online, store.endpoint != machine.at else { return }
        store.moved(to: machine.at)
    }
}
