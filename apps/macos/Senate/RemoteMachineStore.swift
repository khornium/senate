import AppKit
import Foundation
import LocalAuthentication
import Network
import Observation
import Security
import SenateCore

/// A Mac this one is paired with and can show instead of itself (a Mac
/// Studio that runs the Senate): where it listens, its pinned certificate,
/// this Mac's key for it, fixed addresses to try when Bonjour cannot find
/// it (its LAN or mesh address), and what it granted. Kept in the keychain.
nonisolated struct RemoteMachine: Codable, Identifiable, Hashable, Sendable {
    struct Scopes: Codable, Hashable, Sendable {
        var watch: Bool
        var attach: Bool
        var appRead: Bool
        var appControl: Bool
        var appSpeaker: Bool
    }

    /// The Mac's key pin: its identity, whatever its address.
    var hostPin: String
    /// What the person calls it ("Mac Studio").
    var name: String
    /// Where it answered last, `address:port`.
    var at: String
    /// Fixed LAN or mesh (EasyTier) addresses, `address:port`, tried in
    /// turn while the last one does not answer.
    var fallbacks: [String]
    var host: String
    var cert: String
    var key: String
    var deviceId: String
    var deviceName: String
    /// When the grant ends, Unix seconds; nil for a permanent machine
    /// grant (`senate setup remote pair --expires never`).
    var expires: Int64?
    var scopes: Scopes

    var id: String { hostPin }

    /// What its Bonjour record names: the first 16 hex digits of the pin.
    var pinPrefix: String { String(hostPin.prefix(16)) }

    func config(at address: String? = nil) -> RemoteConfig {
        RemoteConfig(at: address ?? at, host: host, cert: cert, key: key)
    }

    var expiresAt: Date? { expires.map { Date(timeIntervalSince1970: TimeInterval($0)) } }

    func expired(now: Date = .now) -> Bool { expiresAt.map { $0 <= now } ?? false }

    /// Every address to try, the last one that answered first.
    var candidates: [String] {
        var seen = Set<String>()
        return ([at] + fallbacks).filter { seen.insert($0).inserted }
    }

    /// The grant on Touch ID: Speaker-level acts and attaching.
    var verifiesOnThisMac: Bool { scopes.appSpeaker }

    init(enrolled device: EnrolledDevice, name: String, fallbacks: [String] = []) {
        hostPin = device.hostPin
        self.name = name
        at = device.config.at
        self.fallbacks = fallbacks
        host = device.config.host
        cert = device.config.cert
        key = device.config.key
        deviceId = device.deviceId
        deviceName = device.name
        expires = device.expires
        scopes = Scopes(device.scopes)
    }

    /// `address:port` as the core takes it: an IPv4 address or host name,
    /// or an IPv6 address in brackets, and a nonzero port.
    static func validAddress(_ text: String) -> Bool {
        let text = text.trimmingCharacters(in: .whitespaces)
        guard let colon = text.lastIndex(of: ":"),
              let port = UInt16(text[text.index(after: colon)...]), port > 0 else { return false }
        let host = text[..<colon]
        if host.hasPrefix("[") { return host.hasSuffix("]") && host.count > 2 }
        return !host.isEmpty && !host.contains(":") && !host.contains(" ")
    }

    /// Addresses typed one per line or separated by commas; nil when one
    /// is not `address:port`.
    static func parseAddresses(_ text: String) -> [String]? {
        let parts = text.split(whereSeparator: { $0 == "," || $0.isNewline })
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
        return parts.allSatisfy(validAddress) ? parts : nil
    }
}

extension RemoteMachine.Scopes {
    nonisolated init(_ s: RemoteScopes) {
        self.init(watch: s.watch, attach: s.attach, appRead: s.appRead, appControl: s.appControl,
                  appSpeaker: s.appSpeaker)
    }

    /// The grant in a few words, for the machine list.
    var summary: String {
        var parts: [String] = []
        if appRead { parts.append(L("remote.scope.read")) }
        if appControl { parts.append(L("remote.scope.write")) }
        if appSpeaker { parts.append(L("remote.scope.speaker")) }
        if watch { parts.append(L("remote.scope.watch")) }
        if attach { parts.append(L("remote.scope.attach")) }
        return parts.joined(separator: " · ")
    }
}

// MARK: The keychain

/// Where paired Macs are kept.
nonisolated protocol RemoteMachineKeychain: Sendable {
    func all() -> [RemoteMachine]
    func save(_ machine: RemoteMachine) throws
    func delete(_ id: String)
}

/// The login keychain: one generic password per paired Mac (its key pin
/// the account), holding its addresses, certificates and this Mac's
/// private key for it. Never synchronized to other devices.
nonisolated struct SystemRemoteMachineKeychain: RemoteMachineKeychain {
    struct Failure: LocalizedError {
        let status: OSStatus
        var errorDescription: String? {
            (SecCopyErrorMessageString(status, nil) as String?) ?? "keychain error \(status)"
        }
    }

    var service = "ai.elata.senate.macos.machines"
    var legacyService = "dev.senate.macos.machines"

    private func query(_ id: String? = nil, service: String) -> [String: Any] {
        var q: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrSynchronizable as String: false,
        ]
        if let id { q[kSecAttrAccount as String] = id }
        return q
    }

    func all() -> [RemoteMachine] {
        // Avoid a Keychain permission prompt for a legacy private key when
        // we already have the current pairing for that Mac.
        let current = machines(in: service)
        return current + machines(in: legacyService, excluding: Set(current.map(\.id)))
    }

    private func machines(in service: String, excluding known: Set<String> = []) -> [RemoteMachine] {
        // The accounts first, then each item's data: a file-based keychain
        // returns no data for more than one item at a time.
        var q = query(service: service)
        q[kSecMatchLimit as String] = kSecMatchLimitAll
        q[kSecReturnAttributes as String] = true
        var result: CFTypeRef?
        guard SecItemCopyMatching(q as CFDictionary, &result) == errSecSuccess,
              let items = result as? [[String: Any]] else { return [] }
        let decoder = JSONDecoder()
        return items.compactMap { item in
            guard let account = item[kSecAttrAccount as String] as? String, !known.contains(account) else { return nil }
            var one = query(account, service: service)
            one[kSecMatchLimit as String] = kSecMatchLimitOne
            one[kSecReturnData as String] = true
            var data: CFTypeRef?
            guard SecItemCopyMatching(one as CFDictionary, &data) == errSecSuccess,
                  let data = data as? Data else { return nil }
            return try? decoder.decode(RemoteMachine.self, from: data)
        }
    }

    func save(_ machine: RemoteMachine) throws {
        let data = try JSONEncoder().encode(machine)
        let attributes: [String: Any] = [
            kSecValueData as String: data,
            kSecAttrLabel as String: "Senate · \(machine.name)",
        ]
        var status = SecItemUpdate(query(machine.id, service: service) as CFDictionary, attributes as CFDictionary)
        if status == errSecItemNotFound {
            status = SecItemAdd(query(machine.id, service: service).merging(attributes) { $1 } as CFDictionary, nil)
        }
        guard status == errSecSuccess else { throw Failure(status: status) }
    }

    func delete(_ id: String) {
        for source in [service, legacyService] {
            SecItemDelete(query(id, service: source) as CFDictionary)
        }
    }
}

/// Paired Macs in memory only: the tests' models, which touch no keychain.
nonisolated final class MemoryRemoteMachineKeychain: RemoteMachineKeychain, @unchecked Sendable {
    private let lock = NSLock()
    private var items: [String: RemoteMachine] = [:]

    init(_ machines: [RemoteMachine] = []) {
        for machine in machines { items[machine.id] = machine }
    }

    func all() -> [RemoteMachine] { lock.withLock { Array(items.values) } }
    func save(_ machine: RemoteMachine) throws { lock.withLock { items[machine.id] = machine } }
    func delete(_ id: String) { _ = lock.withLock { items.removeValue(forKey: id) } }
}

// MARK: The store

/// The paired Macs, and which Mac the app shows: this one (nil) or one of
/// them. The choice is remembered.
@Observable
final class RemoteMachineStore {
    private(set) var machines: [RemoteMachine] = []
    /// The paired Mac the app shows; nil: this Mac.
    private(set) var selectedId: String?

    @ObservationIgnored private let keychain: any RemoteMachineKeychain
    @ObservationIgnored private let defaults: UserDefaults
    nonisolated static let selectedKey = "remoteMachine"

    init(keychain: any RemoteMachineKeychain = SystemRemoteMachineKeychain(), defaults: UserDefaults = .standard) {
        self.keychain = keychain
        self.defaults = defaults
        machines = keychain.all().sorted(by: Self.order)
        selectedId = defaults.string(forKey: Self.selectedKey).flatMap { id in
            machines.contains { $0.id == id } ? id : nil
        }
    }

    private static func order(_ a: RemoteMachine, _ b: RemoteMachine) -> Bool {
        a.name.localizedStandardCompare(b.name) == .orderedAscending
    }

    var selected: RemoteMachine? { machines.first { $0.id == selectedId } }

    func machine(_ id: String) -> RemoteMachine? { machines.first { $0.id == id } }

    /// Show `id`, or this Mac for nil.
    func select(_ id: String?) {
        guard id == nil || machines.contains(where: { $0.id == id }) else { return }
        selectedId = id
        defaults.set(id, forKey: Self.selectedKey)
    }

    /// Keep a new pairing (or a renewed one for the same Mac).
    func add(_ machine: RemoteMachine) throws {
        try keychain.save(machine)
        machines.removeAll { $0.id == machine.id }
        machines.append(machine)
        machines.sort(by: Self.order)
    }

    /// The Mac answered at another address: remember it there.
    func moved(_ id: String, to at: String) {
        guard let i = machines.firstIndex(where: { $0.id == id }), machines[i].at != at else { return }
        machines[i].at = at
        try? keychain.save(machines[i])
    }

    func rename(_ id: String, to name: String) throws {
        let name = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty, let i = machines.firstIndex(where: { $0.id == id }) else { return }
        var machine = machines[i]
        machine.name = name
        try keychain.save(machine)
        machines[i] = machine
        machines.sort(by: Self.order)
    }

    func setFallbacks(_ id: String, _ fallbacks: [String]) throws {
        guard let i = machines.firstIndex(where: { $0.id == id }) else { return }
        var machine = machines[i]
        machine.fallbacks = fallbacks
        try keychain.save(machine)
        machines[i] = machine
    }

    /// Forget a Mac and this Mac's key for it. Revoking the grant is that
    /// Mac's (`senate setup remote revoke`).
    func remove(_ id: String) {
        keychain.delete(id)
        machines.removeAll { $0.id == id }
        if selectedId == id { select(nil) }
    }
}

// MARK: Pairing

/// One pairing in progress: the pairing code a Mac shows (`senate setup
/// remote pair --app-read --app-control --attach [--app-speaker]
/// [--expires never]`), then the comparison code to type there, then the
/// paired Mac.
@Observable
final class RemotePairing {
    enum Phase: Equatable {
        case idle
        case connecting
        /// Type `code` on the Mac; it grants `scopes` until `expires` (nil:
        /// permanent).
        case comparing(code: String, scopes: RemoteMachine.Scopes, expires: Date?)
        case failed(String)
        case paired(RemoteMachine)
    }

    private(set) var phase: Phase = .idle
    @ObservationIgnored private var task: Task<Void, Never>?

    var running: Bool {
        switch phase {
        case .connecting, .comparing: true
        default: false
        }
    }

    /// Pair with the Mac `code` offers, as `deviceName`, and keep it as
    /// `name` with `fallbacks` in `store`.
    func start(code: String, deviceName: String, name: String, fallbacks: [String], store: RemoteMachineStore) {
        cancel()
        let code = code.trimmingCharacters(in: .whitespacesAndNewlines)
        let offer: PairingOfferView
        do {
            offer = try parseOfferCode(code: code)
        } catch {
            phase = .failed(describe(error))
            return
        }
        phase = .connecting
        task = Task { [weak self] in
            let listener = RemoteEnrollEvents()
            let comparisons = Task { @MainActor [weak self] in
                for await (code, scopes, expires) in listener.stream {
                    self?.phase = .comparing(
                        code: code, scopes: RemoteMachine.Scopes(scopes),
                        expires: expires.map { Date(timeIntervalSince1970: TimeInterval($0)) }
                    )
                }
            }
            defer { comparisons.cancel() }
            do {
                let device = try await enrollRemote(code: code, deviceName: deviceName, listener: listener)
                let label = name.trimmingCharacters(in: .whitespacesAndNewlines)
                let machine = RemoteMachine(enrolled: device, name: label.isEmpty ? offer.at : label, fallbacks: fallbacks)
                try store.add(machine)
                self?.phase = .paired(machine)
            } catch is CancellationError {
                self?.phase = .idle
            } catch {
                self?.phase = .failed(describe(error))
            }
        }
    }

    func cancel() {
        task?.cancel()
        task = nil
        phase = .idle
    }
}

/// The comparison code, from the core's thread to the sheet.
nonisolated final class RemoteEnrollEvents: EnrollListener {
    let stream: AsyncStream<(String, RemoteScopes, Int64?)>
    private let continuation: AsyncStream<(String, RemoteScopes, Int64?)>.Continuation

    init() {
        (stream, continuation) = AsyncStream.makeStream()
    }

    func onComparison(code: String, scopes: RemoteScopes, expires: Int64?) {
        continuation.yield((code, scopes, expires))
    }
}

/// A lowercase device name a Mac accepts (letters, digits, `-`), from this
/// Mac's own name.
nonisolated func remoteDeviceSlug(_ name: String) -> String {
    let folded = name.folding(options: [.diacriticInsensitive, .caseInsensitive], locale: .current).lowercased()
    var out = ""
    for ch in folded.unicodeScalars where !"'’`".unicodeScalars.contains(ch) {
        if ("a"..."z").contains(ch) || ("0"..."9").contains(ch) {
            out.unicodeScalars.append(ch)
        } else if !out.isEmpty, !out.hasSuffix("-") {
            out.append("-")
        }
    }
    while out.hasSuffix("-") { out.removeLast() }
    if out.isEmpty { out = "mac" }
    return String(out.prefix(63))
}

// MARK: Touch ID

/// Touch ID (or the login password) before a Speaker-level act or an
/// attach on a paired Mac: with this Mac's Speaker grant there, that Mac
/// takes it for its own person's confirmation.
nonisolated enum RemoteUserVerification {
    enum Failure: LocalizedError {
        case unavailable(String)
        case cancelled

        var errorDescription: String? {
            switch self {
            case let .unavailable(why): L("remote.verify.unavailable", why)
            case .cancelled: L("remote.verify.cancelled")
            }
        }
    }

    static func verify(reason: String) async throws {
        let context = LAContext()
        context.localizedCancelTitle = L("remote.verify.cancel")
        var error: NSError?
        guard context.canEvaluatePolicy(.deviceOwnerAuthentication, error: &error) else {
            throw Failure.unavailable(error?.localizedDescription ?? "")
        }
        do {
            guard try await context.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason) else {
                throw Failure.cancelled
            }
        } catch let error as LAError where [.userCancel, .appCancel, .systemCancel, .userFallback].contains(error.code) {
            throw Failure.cancelled
        }
    }
}

// MARK: Finding the Mac

/// Keeps a remote core pointed at its Mac: Bonjour first (`_senate._tcp`,
/// matched by the Mac's pin prefix, so only that Mac is ever taken), and
/// while the core stays offline, the machine's fixed LAN and mesh
/// addresses in turn. The pinned certificate decides either way.
@MainActor
final class RemoteReach {
    private let machineId: String
    private weak var core: (any AppCoreProtocol)?
    private let store: RemoteMachineStore
    private let online: () -> Bool
    private var browser: NWBrowser?
    private var rotation: Task<Void, Never>?
    private var resolving = false
    /// Wi‑Fi ↔ Ethernet, another network, a VPN: reconnect at once.
    private let network = NetworkWatch()
    private var wake: (any NSObjectProtocol)?

    init(machine: RemoteMachine, core: any AppCoreProtocol, store: RemoteMachineStore, online: @escaping () -> Bool) {
        machineId = machine.id
        self.core = core
        self.store = store
        self.online = online
    }

    func start() {
        browse()
        // A connection made before the network changed, or before the Mac
        // slept, may be dead without a word: make it again now rather than
        // waiting out its keepalives.
        network.start { [weak self] in self?.reconnect("the network changed") }
        wake = NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.didWakeNotification, object: nil, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.reconnect("the Mac woke") }
        }
        rotation = Task { [weak self] in
            var next = 1
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(12))
                guard let self, !Task.isCancelled else { return }
                guard !self.online(), let machine = self.store.machine(self.machineId) else {
                    next = 1
                    continue
                }
                let candidates = machine.candidates
                guard candidates.count > 1 else { continue }
                let address = candidates[next % candidates.count]
                next += 1
                Log.app.info("remote: trying \(address, privacy: .public)")
                _ = try? self.core?.updateEndpoint(at: address)
            }
        }
    }

    private func reconnect(_ why: String) {
        Log.app.info("remote: reconnecting, \(why, privacy: .public)")
        core?.restartConnection()
    }

    func stop() {
        network.stop()
        if let wake { NSWorkspace.shared.notificationCenter.removeObserver(wake) }
        wake = nil
        browser?.cancel()
        browser = nil
        rotation?.cancel()
        rotation = nil
    }

    private func browse() {
        guard let prefix = store.machine(machineId)?.pinPrefix else { return }
        let parameters = NWParameters()
        parameters.includePeerToPeer = false
        let browser = NWBrowser(for: .bonjourWithTXTRecord(type: "_senate._tcp", domain: nil), using: parameters)
        browser.browseResultsChangedHandler = { [weak self] results, _ in
            let match = results.first { result in
                if case let .bonjour(txt) = result.metadata { return txt["host_pin"] == prefix }
                return false
            }
            guard let endpoint = match?.endpoint else { return }
            Task { @MainActor in await self?.found(endpoint) }
        }
        browser.start(queue: .main)
        self.browser = browser
    }

    private func found(_ endpoint: NWEndpoint) async {
        guard !resolving else { return }
        resolving = true
        defer { resolving = false }
        guard let address = await Self.resolve(endpoint) else { return }
        guard let core else { return }
        if (try? core.updateEndpoint(at: address)) == true {
            Log.app.info("remote: found on the local network at \(address, privacy: .public)")
        }
        store.moved(machineId, to: address)
    }

    /// The address a service resolves to now, `address:port`.
    nonisolated static func resolve(_ endpoint: NWEndpoint, timeout: Duration = .seconds(5)) async -> String? {
        let connection = NWConnection(to: endpoint, using: .tcp)
        let once = RemoteOnce<String?>()
        return await withCheckedContinuation { continuation in
            once.set(continuation)
            connection.stateUpdateHandler = { state in
                switch state {
                case .ready:
                    once.finish(address(connection.currentPath?.remoteEndpoint))
                    connection.cancel()
                case .failed, .cancelled:
                    once.finish(nil)
                default:
                    break
                }
            }
            connection.start(queue: .global(qos: .userInitiated))
            Task {
                try? await Task.sleep(for: timeout)
                once.finish(nil)
                connection.cancel()
            }
        }
    }

    /// `address:port` for a resolved endpoint; brackets around IPv6, and
    /// no scoped link-local address (the core cannot pin its interface).
    nonisolated static func address(_ endpoint: NWEndpoint?) -> String? {
        guard case let .hostPort(host, port) = endpoint else { return nil }
        switch host {
        case let .ipv4(ip):
            return "\(ip):\(port.rawValue)"
        case let .ipv6(ip):
            let text = "\(ip)"
            guard !text.contains("%") else { return nil }
            return "[\(text)]:\(port.rawValue)"
        case let .name(name, _):
            return "\(name):\(port.rawValue)"
        @unknown default:
            return nil
        }
    }
}

/// A continuation resumed once, from whichever callback comes first.
nonisolated final class RemoteOnce<T: Sendable>: @unchecked Sendable {
    private let lock = NSLock()
    private var continuation: CheckedContinuation<T, Never>?
    private var pending: T?
    private var done = false

    func set(_ continuation: CheckedContinuation<T, Never>) {
        lock.lock()
        defer { lock.unlock() }
        if done, let pending {
            continuation.resume(returning: pending)
            self.pending = nil
        } else {
            self.continuation = continuation
        }
    }

    func finish(_ value: T) {
        lock.lock()
        defer { lock.unlock() }
        guard !done else { return }
        done = true
        if let continuation {
            continuation.resume(returning: value)
            self.continuation = nil
        } else {
            pending = value
        }
    }
}
