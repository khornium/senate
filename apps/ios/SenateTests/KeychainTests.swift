import Foundation
import Security
import Testing
@testable import Senate

@Test func keychainRetainsLegacyMachinesUntilForgotten() throws {
    let prefix = UUID().uuidString
    let old = Keychain(service: prefix + ".old", legacyService: prefix + ".unused")
    let current = Keychain(service: prefix + ".new", legacyService: old.service)
    let paired = machine()
    let other = machine(pin: String(repeating: "cd", count: 32), name: "laptop")
    defer {
        current.delete(paired.id)
        current.delete(other.id)
    }
    try old.save(other)
    // Derive the signing prefix from a throwaway item so this also runs
    // with Local.xcconfig. Seed the old app's actual private access group.
    let probe: [String: Any] = [
        kSecClass as String: kSecClassGenericPassword,
        kSecAttrService as String: old.service,
        kSecAttrAccount as String: other.id,
        kSecReturnAttributes as String: true,
    ]
    var result: CFTypeRef?
    try #require(SecItemCopyMatching(probe as CFDictionary, &result) == errSecSuccess)
    let attrs = try #require(result as? [String: Any])
    let group = try #require(attrs[kSecAttrAccessGroup as String] as? String)
    let team = try #require(group.split(separator: ".").first)
    let legacy: [String: Any] = [
        kSecClass as String: kSecClassGenericPassword,
        kSecAttrService as String: old.service,
        kSecAttrAccount as String: paired.id,
        kSecAttrAccessGroup as String: "\(team).dev.senate.ios",
        kSecValueData as String: try JSONEncoder().encode(paired),
        kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
    ]
    try #require(SecItemAdd(legacy as CFDictionary, nil) == errSecSuccess)
    #expect(Set(current.all()) == [paired, other])
    var renamed = paired
    renamed.name = "new name"
    try current.save(renamed)
    #expect(Set(current.all()) == [renamed, other])
    #expect(old.all().contains(paired))
    current.delete(paired.id)
    #expect(current.all() == [other])
    #expect(old.all() == [other])
}
