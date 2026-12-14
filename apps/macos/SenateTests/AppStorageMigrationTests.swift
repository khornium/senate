import Foundation
import Testing
@testable import Senate

struct AppStorageMigrationTests {
    @Test func defaultsAreCopiedOnceWithoutOverwritingNewSettings() throws {
        let domain = UUID().uuidString
        let oldDomain = UUID().uuidString
        let defaults = try #require(UserDefaults(suiteName: domain))
        let old = try #require(UserDefaults(suiteName: oldDomain))
        defer {
            defaults.removePersistentDomain(forName: domain)
            old.removePersistentDomain(forName: oldDomain)
        }
        old.set(["one", "two"], forKey: "drafts")
        old.set(true, forKey: "showInDock")
        defaults.set(false, forKey: "showInDock")
        AppStorageMigration.migrateDefaults(to: defaults, domain: domain, from: oldDomain)
        #expect(defaults.stringArray(forKey: "drafts") == ["one", "two"])
        #expect(!defaults.bool(forKey: "showInDock"))
        #expect(defaults.bool(forKey: "ai.elata.senate.macos.migratedDefaults"))
        defaults.removeObject(forKey: "drafts")
        AppStorageMigration.migrateDefaults(to: defaults, domain: domain, from: oldDomain)
        #expect(defaults.object(forKey: "drafts") == nil)
        #expect(old.stringArray(forKey: "drafts") == ["one", "two"])
    }

    @Test func existingScenesAndManagedBinariesStayReachableIndependently() throws {
        let fm = FileManager.default
        let support = fm.temporaryDirectory.appendingPathComponent(UUID().uuidString, isDirectory: true)
        defer { try? fm.removeItem(at: support) }
        let old = support.appendingPathComponent("dev.senate.app", isDirectory: true)
        let new = support.appendingPathComponent("ai.elata.senate.macos", isDirectory: true)
        func root(_ directory: String) -> URL {
            AppStorageMigration.supportRoot(for: directory, in: support)
        }
        #expect(root("Scenes") == new)
        #expect(root("bin") == new)
        try fm.createDirectory(at: old.appendingPathComponent("Scenes/id/bundle"), withIntermediateDirectories: true)
        #expect(root("Scenes") == old)
        #expect(root("bin") == new)
        try fm.createDirectory(at: old.appendingPathComponent("bin"), withIntermediateDirectories: true)
        try Data("0.36.0".utf8).write(to: old.appendingPathComponent("bin/.managed-by-app"))
        try fm.createDirectory(at: new.appendingPathComponent("Scenes"), withIntermediateDirectories: true)
        #expect(root("Scenes") == new)
        #expect(root("bin") == old)
        #expect(fm.fileExists(atPath: root("bin").appendingPathComponent("bin/.managed-by-app").path))
    }
}
