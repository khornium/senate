import Foundation

nonisolated enum AppStorageMigration {
    static let current = "ai.elata.senate.macos"
    static let legacy = "dev.senate.app"
    static let migratedDefaults = "ai.elata.senate.macos.migratedDefaults"

    /// Read only the old app's own domain, excluding global and registered
    /// defaults. Keep any settings already written under the new identifier.
    static func migrateDefaults(to defaults: UserDefaults = .standard,
                                domain: String = current, from oldDomain: String = legacy) {
        let existing = defaults.persistentDomain(forName: domain) ?? [:]
        guard existing[migratedDefaults] as? Bool != true,
              let old = UserDefaults(suiteName: oldDomain) else { return }
        for (key, value) in old.persistentDomain(forName: oldDomain) ?? [:] where existing[key] == nil {
            defaults.set(value, forKey: key)
        }
        defaults.set(true, forKey: migratedDefaults)
    }

    /// Keep each existing directory in place during a rolling upgrade.
    /// Copying bin would leave launchd and CLI symlinks pointing at stale
    /// helpers. Two scene libraries would diverge as scenes change.
    static func supportRoot(for directory: String, in support: URL) -> URL {
        let primary = support.appendingPathComponent(current, isDirectory: true)
        let old = support.appendingPathComponent(legacy, isDirectory: true)
        let fm = FileManager.default
        if !fm.fileExists(atPath: primary.appendingPathComponent(directory).path),
           fm.fileExists(atPath: old.appendingPathComponent(directory).path) {
            return old
        }
        return primary
    }
}
