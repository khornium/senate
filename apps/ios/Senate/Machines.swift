import Foundation
import Observation
import SenateCore

/// A paired Mac, as the app keeps it in the keychain: where it was last
/// reached, its pinned certificate, this device's key for it, and what the
/// Mac granted.
nonisolated struct Machine: Codable, Identifiable, Hashable, Sendable {
    struct Scopes: Codable, Hashable, Sendable {
        var watch: Bool
        var attach: Bool
        var appRead: Bool
        var appControl: Bool
        var appSpeaker: Bool
    }

    /// The Mac's key pin: its identity, whatever its address.
    var hostPin: String
    /// What the person calls it (its Bonjour name when found there).
    var name: String
    /// Where it was paired (`address:port`): kept whatever Bonjour finds,
    /// so off the LAN the app can still reach it there (a mesh address).
    var at: String
    /// Where Bonjour last found it on a LAN, preferred while it answers.
    var lanAt: String?
    var host: String
    var cert: String
    var key: String
    var deviceId: String
    var deviceName: String
    /// When the grant ends, Unix seconds; nil for a permanent grant
    /// (`senate setup remote pair --expires never`), until revoked.
    var expires: Int64?
    var scopes: Scopes

    var id: String { hostPin }

    /// Where to reach it first: the LAN address when one was found, else
    /// where it was paired. [`Rediscovery`] moves to the other when that
    /// does not answer.
    var config: RemoteConfig { RemoteConfig(at: candidates[0], host: host, cert: cert, key: key) }

    /// Every address known for it, the preferred first: its LAN address,
    /// then where it was paired.
    var candidates: [String] {
        var seen = Set<String>()
        return [lanAt, at].compactMap { $0 }.filter { seen.insert($0).inserted }
    }

    /// What its Bonjour record names.
    var pinPrefix: String { String(hostPin.prefix(16)) }

    var expiresAt: Date? { expires.map { Date(timeIntervalSince1970: TimeInterval($0)) } }

    func expired(now: Date = .now) -> Bool { expiresAt.map { $0 <= now } ?? false }

    /// The grant's end in a few words: permanent, expired, or its date.
    var grantText: String {
        guard let expiresAt else { return String(localized: "Permanent grant") }
        return expired()
            ? String(localized: "Grant expired")
            : String(localized: "Grant until \(expiresAt.formatted(date: .abbreviated, time: .omitted))")
    }

    init(enrolled device: EnrolledDevice, name: String) {
        hostPin = device.hostPin
        self.name = name
        at = device.config.at
        host = device.config.host
        cert = device.config.cert
        key = device.config.key
        deviceId = device.deviceId
        deviceName = device.name
        expires = device.expires
        scopes = Scopes(device.scopes)
    }
}

extension Machine.Scopes {
    nonisolated init(_ s: RemoteScopes) {
        self.init(watch: s.watch, attach: s.attach, appRead: s.appRead, appControl: s.appControl,
                  appSpeaker: s.appSpeaker)
    }

    /// The grant in a few words, for the machine list.
    var summary: String {
        var parts: [String] = []
        if appRead { parts.append(String(localized: "read")) }
        if appControl { parts.append(String(localized: "write")) }
        if appSpeaker { parts.append(String(localized: "Speaker")) }
        if watch { parts.append(String(localized: "watch")) }
        if attach { parts.append(String(localized: "attach")) }
        return parts.joined(separator: " · ")
    }
}

/// The paired Macs, and the one the app shows.
@Observable
final class MachineStore {
    private(set) var machines: [Machine] = []
    private(set) var selectedId: String?

    @ObservationIgnored private let keychain: any MachineKeychain
    @ObservationIgnored private let defaults: UserDefaults
    private static let selectedKey = "selectedMachine"

    init(keychain: any MachineKeychain = Keychain(), defaults: UserDefaults = .standard) {
        self.keychain = keychain
        self.defaults = defaults
        machines = keychain.all().sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
        selectedId = defaults.string(forKey: Self.selectedKey).flatMap { id in
            machines.contains { $0.id == id } ? id : nil
        } ?? machines.first?.id
    }

    var selected: Machine? { machines.first { $0.id == selectedId } }

    func select(_ id: String) {
        guard machines.contains(where: { $0.id == id }) else { return }
        selectedId = id
        defaults.set(id, forKey: Self.selectedKey)
    }

    /// Keep a new pairing (or a renewed one for the same Mac) and show it.
    func add(_ machine: Machine) throws {
        try keychain.save(machine)
        machines.removeAll { $0.id == machine.id }
        machines.append(machine)
        machines.sort { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
        select(machine.id)
    }

    /// Bonjour found the Mac on the LAN at `at`: preferred from now on,
    /// next to (never instead of) the address it was paired at.
    func foundOnLAN(_ id: String, at: String) {
        guard let i = machines.firstIndex(where: { $0.id == id }), machines[i].lanAt != at else { return }
        machines[i].lanAt = at
        try? keychain.save(machines[i])
    }

    func rename(_ id: String, to name: String) {
        let name = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty, let i = machines.firstIndex(where: { $0.id == id }) else { return }
        machines[i].name = name
        try? keychain.save(machines[i])
    }

    /// Forget a Mac and this device's key for it. Revoking the grant is
    /// the Mac's (`senate setup remote revoke`).
    func remove(_ id: String) {
        keychain.delete(id)
        machines.removeAll { $0.id == id }
        if selectedId == id {
            selectedId = machines.first?.id
            defaults.set(selectedId, forKey: Self.selectedKey)
        }
    }

    /// The paired Mac a Bonjour record with this pin prefix names.
    func matching(pinPrefix: String) -> Machine? {
        machines.first { $0.pinPrefix == pinPrefix }
    }
}

/// A lowercase device name the Mac accepts (letters, digits, `-`), from
/// this device's own name.
nonisolated func deviceSlug(_ name: String) -> String {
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
    if out.isEmpty || !(out.first?.isLetter ?? false || out.first?.isNumber ?? false) { out = "iphone" }
    return String(out.prefix(63))
}
