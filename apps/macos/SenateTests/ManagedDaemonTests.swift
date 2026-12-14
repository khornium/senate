import Foundation
import Testing
@testable import Senate

/// The daemon Senate.app installs from its own binaries: when it offers to,
/// what installing does, when an app update syncs it, and the Settings lock.
struct ManagedDaemonTests {
    /// A sandbox: the app's Helpers (with a fake `senate` that records how it
    /// was run), Application Support, a home and `~/.local/bin`.
    private func sandbox(helpers: Bool = true, app: String = "/Applications/Senate.app", version: String = "0.26.0") throws -> (ManagedDaemon, URL) {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("senate-managed-\(UUID().uuidString)", isDirectory: true)
        let helpersDir = dir.appendingPathComponent("Senate.app/Contents/Helpers", isDirectory: true)
        try FileManager.default.createDirectory(at: helpersDir, withIntermediateDirectories: true)
        if helpers {
            let record = dir.appendingPathComponent("ran.txt").path
            let script = "#!/bin/sh\necho \"SENATE_HOME=$SENATE_HOME PATH=$PATH $*\" >> '\(record)'\n"
            for name in ManagedDaemon.binaries {
                let url = helpersDir.appendingPathComponent(name)
                try Data(script.utf8).write(to: url)
                try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: url.path)
            }
        }
        let managed = ManagedDaemon(
            helpers: helpersDir,
            root: dir.appendingPathComponent("Application Support/ai.elata.senate.macos", isDirectory: true),
            home: dir.appendingPathComponent("home/.senate", isDirectory: true),
            links: dir.appendingPathComponent("home/.local/bin", isDirectory: true),
            appVersion: version,
            app: URL(fileURLWithPath: app)
        )
        return (managed, dir)
    }

    @Test func installIsOfferedOnlyForAFreeDefaultHomeWithHelpers() throws {
        let (managed, _) = try sandbox()
        let home = managed.home.path
        #expect(managed.offer(homeInUse: home) == .install)
        #expect(managed.offer(homeInUse: home + "/") == .install)
        // Another home (SENATE_HOME, or one chosen in Settings): never.
        #expect(managed.offer(homeInUse: "/elsewhere/.senate") == nil)
        #expect(managed.offer(homeInUse: nil) == nil)
        // Someone set Senate up here by hand: theirs.
        try FileManager.default.createDirectory(at: managed.home, withIntermediateDirectories: true)
        try Data("[local]\n".utf8).write(to: managed.home.appendingPathComponent("senate.toml"))
        #expect(managed.offer(homeInUse: home) == nil)
        // The app set it up: offered again as a start.
        try managed.markHome()
        #expect(managed.isAppManaged)
        #expect(managed.offer(homeInUse: home) == .start)

        let (bare, _) = try sandbox(helpers: false)
        #expect(!bare.hasHelpers)
        #expect(bare.offer(homeInUse: bare.home.path) == nil)
    }

    @Test func installCopiesMarksRunsSetupAndLinksTheCLI() throws {
        let (managed, dir) = try sandbox()
        try managed.install(path: "/custom/bin:/usr/bin:/bin", person: "wendell")

        for name in ManagedDaemon.binaries {
            let path = managed.installed(name).path
            #expect(FileManager.default.isExecutableFile(atPath: path))
            let mode = try FileManager.default.attributesOfItem(atPath: path)[.posixPermissions] as? Int
            #expect(mode == 0o755)
            let link = managed.links.appendingPathComponent(name).path
            #expect(try FileManager.default.destinationOfSymbolicLink(atPath: link) == path)
        }
        #expect(managed.installedVersion == "0.26.0")
        #expect(managed.isAppManaged)
        let ran = try String(contentsOf: dir.appendingPathComponent("ran.txt"), encoding: .utf8)
        #expect(ran == "SENATE_HOME=\(managed.home.path) PATH=/custom/bin:/usr/bin:/bin setup --local --yes --person wendell\n")
    }

    @Test func anAppOutsideApplicationsPinsItselfThroughTheService() throws {
        let (managed, dir) = try sandbox(app: "/Users/me/Applications/Senate.app")
        try managed.install(path: "/usr/bin:/bin", person: "me")
        let ran = try String(contentsOf: dir.appendingPathComponent("ran.txt"), encoding: .utf8)
            .split(separator: "\n")
        #expect(ran.count == 2)
        #expect(ran.last?.hasSuffix(
            "setup service install --yes --senated \(managed.installed("senated").path) --app /Users/me/Applications/Senate.app") == true)
    }

    @Test func existingCLIInstallsAreNeverReplaced() throws {
        let (managed, _) = try sandbox()
        try FileManager.default.createDirectory(at: managed.links, withIntermediateDirectories: true)
        let mine = managed.links.appendingPathComponent("senate")
        try Data("mine".utf8).write(to: mine)
        // A broken link is still someone's.
        try FileManager.default.createSymbolicLink(
            atPath: managed.links.appendingPathComponent("senated").path, withDestinationPath: "/nowhere/senated")
        #expect(managed.linkCLI().isEmpty)
        #expect(try String(contentsOf: mine, encoding: .utf8) == "mine")
    }

    @Test func anAppUpdateSyncsTheBinariesAndRestartsTheService() throws {
        let (managed, dir) = try sandbox(version: "0.26.0")
        #expect(!managed.needsSync) // not app-managed yet
        try managed.install(path: "/usr/bin:/bin", person: "me")
        #expect(!managed.needsSync)

        let updated = ManagedDaemon(helpers: managed.helpers, root: managed.root, home: managed.home,
                                    links: managed.links, appVersion: "0.27.0", app: managed.app)
        #expect(updated.needsSync)
        try updated.sync(path: "/usr/bin:/bin")
        #expect(updated.installedVersion == "0.27.0")
        #expect(!updated.needsSync)
        let last = try String(contentsOf: dir.appendingPathComponent("ran.txt"), encoding: .utf8)
            .split(separator: "\n").last.map(String.init)
        #expect(last?.contains("setup service install --yes --senated \(managed.installed("senated").path)") == true)
    }

    @Test func aFailedSetupSaysWhatSenateSaid() throws {
        let (managed, _) = try sandbox()
        try Data("#!/bin/sh\necho 'no claude on PATH' >&2\nexit 3\n".utf8)
            .write(to: managed.bundled("senate"))
        #expect(throws: ManagedDaemon.Failure.self) {
            try managed.install(path: "/usr/bin:/bin", person: "me")
        }
        do {
            try managed.install(path: "/usr/bin:/bin", person: "me")
        } catch {
            #expect(error.localizedDescription == "no claude on PATH")
        }
        // Marked before setup ran: the window offers to start it again.
        #expect(managed.offer(homeInUse: managed.home.path) == .start)
    }

    @Test func settingsLockTheHomeOnlyWhenTheAppManagesTheOneInUse() {
        #expect(ManagedDaemon.homeLocked(appManaged: true, manages: true))
        #expect(!ManagedDaemon.homeLocked(appManaged: true, manages: false))
        #expect(!ManagedDaemon.homeLocked(appManaged: false, manages: true))
    }

    @Test func handlesAndPathsAreMadeSafe() {
        #expect(ManagedDaemon.handle("Wendell") == "wendell")
        #expect(ManagedDaemon.handle("john.doe_2") == "john-doe-2")
        #expect(ManagedDaemon.handle("--Zoë--") == "zo")
        #expect(ManagedDaemon.handle("王") == "me")
        #expect(ManagedDaemon.mergePath(["/a", "/b", ""], ["/b", "/c"]) == "/a:/b:/c")
    }
}
