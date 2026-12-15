import Foundation

/// The `senate` and `senated` Senate.app carries in `Contents/Helpers`, and
/// the daemon it installs and keeps current from them, for someone who has
/// no Senate yet.
///
/// The binaries are copied to `~/Library/Application Support/ai.elata.senate.macos/bin`
/// (a path that outlives app updates, which the service points at). The
/// Senate home is the default `~/.senate`, the one place every client
/// already looks: the CLI, and the MCP server and hooks `senate setup`
/// writes for Claude Code, Codex and agy, carry no `SENATE_HOME`, so a home
/// anywhere else would leave them talking to no daemon.
///
/// A `.managed-by-app` marker in `bin/` holds the app version the service
/// last ran from: written only once the service was installed on the new
/// binaries, so a sync that failed half way is tried again. One in the home
/// says Senate.app set it up. `senate update` refuses either
/// (crates/senate-bridge/src/update.rs): Senate.app updates them.
nonisolated struct ManagedDaemon: Sendable {
    static let marker = ".managed-by-app"
    static let binaries = ["senate", "senated"]

    /// `Senate.app/Contents/Helpers`.
    let helpers: URL
    /// `~/Library/Application Support/ai.elata.senate.macos`.
    let root: URL
    /// The Senate home it sets up: `~/.senate`.
    let home: URL
    /// Where the convenience links go: `~/.local/bin`.
    let links: URL
    /// The running app's version (`CFBundleShortVersionString`).
    let appVersion: String
    /// The running app's bundle, pinned as the app that may answer the
    /// daemon's authentication requests.
    let app: URL

    var bin: URL { root.appendingPathComponent("bin", isDirectory: true) }
    func installed(_ name: String) -> URL { bin.appendingPathComponent(name) }
    func bundled(_ name: String) -> URL { helpers.appendingPathComponent(name) }

    static func forApp() -> ManagedDaemon {
        let user = FileManager.default.homeDirectoryForCurrentUser
        let support = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? user.appendingPathComponent("Library/Application Support", isDirectory: true)
        return ManagedDaemon(
            helpers: Bundle.main.bundleURL.appendingPathComponent("Contents/Helpers", isDirectory: true),
            root: AppStorageMigration.supportRoot(for: "bin", in: support),
            home: user.appendingPathComponent(".senate", isDirectory: true),
            links: user.appendingPathComponent(".local/bin", isDirectory: true),
            appVersion: Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "0",
            app: Bundle.main.bundleURL
        )
    }

    // MARK: What is there

    /// The app carries both helpers (a release build; a development build
    /// carries none).
    var hasHelpers: Bool {
        Self.binaries.allSatisfy { FileManager.default.isExecutableFile(atPath: bundled($0).path) }
    }

    /// Senate.app set up the home.
    var isAppManaged: Bool {
        FileManager.default.fileExists(atPath: home.appendingPathComponent(Self.marker).path)
    }

    /// The home has no profile: nobody has set Senate up here.
    var homeIsFree: Bool {
        !["senate.toml", "bridge.toml"].contains {
            FileManager.default.fileExists(atPath: home.appendingPathComponent($0).path)
        }
    }

    /// The app version the installed binaries came from, if the app put them there.
    var installedVersion: String? {
        (try? String(contentsOf: bin.appendingPathComponent(Self.marker), encoding: .utf8))?
            .trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// Whether `homeInUse` (the core's Senate home) is the one this manages.
    func manages(homeInUse: String?) -> Bool {
        guard let homeInUse else { return false }
        return URL(fileURLWithPath: homeInUse).standardizedFileURL.path == home.standardizedFileURL.path
    }

    /// What the offline window offers, for the home the core uses: to
    /// install, when nobody has set Senate up there; to start again, when
    /// the app did; nothing for a Senate someone set up by hand.
    enum Offer: Equatable { case install, start }

    func offer(homeInUse: String?) -> Offer? {
        guard hasHelpers, manages(homeInUse: homeInUse) else { return nil }
        if isAppManaged { return .start }
        return homeIsFree ? .install : nil
    }

    /// The app is newer than the binaries it installed (it was updated):
    /// copy them again and restart the service on them. Only ever forward:
    /// an older Senate.app (another copy, a rollback) never puts an older
    /// `senated` in place of a newer one.
    var needsSync: Bool {
        isAppManaged && hasHelpers && Self.syncs(from: installedVersion, to: appVersion)
    }

    /// Whether the binaries of `installed` (nil: none recorded) are
    /// replaced by the app's at `app`: strictly newer only.
    static func syncs(from installed: String?, to app: String) -> Bool {
        AppUpdater.isNewer(app, than: installed ?? "0")
    }

    /// Senate.app and the daemon it talks to run different versions on an
    /// install the app does not manage (set up with the CLI, or updated
    /// apart): who is behind.
    enum Drift: Equatable {
        /// The daemon (and the CLI beside it) is older than the app: offer
        /// to update it to the app's version.
        case daemonBehind(app: String, daemon: String)
        /// The app is older than the daemon: it updates itself.
        case appBehind(app: String, daemon: String)
    }

    /// The drift between this app and a daemon reporting `daemonVersion`;
    /// nil when they agree, the daemon's version is unknown, or the app
    /// syncs the daemon itself (`appManaged`: `needsSync`).
    static func drift(appVersion: String, daemonVersion: String?, appManaged: Bool) -> Drift? {
        guard !appManaged, let daemonVersion, !daemonVersion.isEmpty else { return nil }
        if AppUpdater.isNewer(appVersion, than: daemonVersion) {
            return .daemonBehind(app: appVersion, daemon: daemonVersion)
        }
        if AppUpdater.isNewer(daemonVersion, than: appVersion) {
            return .appBehind(app: appVersion, daemon: daemonVersion)
        }
        return nil
    }

    /// Whether Settings shows the home as the app's own, not to be changed there.
    static func homeLocked(appManaged: Bool, manages: Bool) -> Bool { appManaged && manages }

    // MARK: Doing it

    struct Failure: LocalizedError {
        let message: String
        var errorDescription: String? { message }
    }

    /// Install and start: copy the binaries, mark the home, run
    /// `senate setup --local --yes` (the profile, the harness integrations,
    /// the service), record the version, and link the CLI into
    /// `~/.local/bin` where nothing is. Also how an app-managed daemon that
    /// stopped is started again: setup changes only what is missing.
    func install(path: String, person: String) throws {
        try copyHelpers()
        try markHome()
        try runSenate(["setup", "--local", "--yes", "--person", person], path: path)
        // Setup pins /Applications/Senate.app as the app that may answer the
        // daemon's authentication requests; an app anywhere else pins itself.
        if app.standardizedFileURL.path != "/Applications/Senate.app" {
            try installService(path: path)
        }
        try writeVersionMarker()
        linkCLI()
    }

    /// After an app update: the new binaries, the service reinstalled so it
    /// runs the new `senated`, then the version recorded. A failure leaves
    /// the old version recorded, so the next launch tries again.
    func sync(path: String) throws {
        try copyHelpers()
        try installService(path: path)
        try writeVersionMarker()
    }

    private func installService(path: String) throws {
        try runSenate(
            ["setup", "service", "install", "--yes", "--senated", installed("senated").path, "--app", app.path],
            path: path
        )
    }

    /// Copy both helpers into `bin/` (each beside the old one under a
    /// temporary name, then renamed over it: a running `senated` keeps the
    /// file it started from), mode 0755. The version is recorded apart
    /// (`writeVersionMarker`), once the service runs on them.
    func copyHelpers() throws {
        let fm = FileManager.default
        try fm.createDirectory(at: bin, withIntermediateDirectories: true)
        for name in Self.binaries {
            let staged = bin.appendingPathComponent(".\(name).new")
            try? fm.removeItem(at: staged)
            try fm.copyItem(at: bundled(name), to: staged)
            try fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: staged.path)
            if rename(staged.path, installed(name).path) != 0 {
                throw Failure(message: "could not install \(installed(name).path): \(String(cString: strerror(errno)))")
            }
        }
    }

    /// Record the app version the installed binaries came from.
    func writeVersionMarker() throws {
        try Data((appVersion + "\n").utf8).write(to: bin.appendingPathComponent(Self.marker), options: .atomic)
    }

    /// The home (0700, as senate makes it) and its marker.
    func markHome() throws {
        try FileManager.default.createDirectory(
            at: home, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        try Data("Senate.app\n".utf8).write(to: home.appendingPathComponent(Self.marker), options: .atomic)
    }

    /// `~/.local/bin/senate` and `senated`, linked to the app's binaries,
    /// each only where there is nothing at all (not even a broken link):
    /// an install someone made is never replaced.
    @discardableResult
    func linkCLI() -> [String] {
        let fm = FileManager.default
        try? fm.createDirectory(at: links, withIntermediateDirectories: true)
        var made: [String] = []
        for name in Self.binaries {
            let link = links.appendingPathComponent(name)
            guard (try? fm.attributesOfItem(atPath: link.path)) == nil else { continue }
            if (try? fm.createSymbolicLink(at: link, withDestinationURL: installed(name))) != nil {
                made.append(link.path)
            }
        }
        return made
    }

    /// Run the installed `senate` with the person's PATH (the service keeps
    /// it, to find `claude`, `codex` and `git`), for the managed home (the
    /// service writes no `SENATE_HOME` when that is the default `~/.senate`).
    func runSenate(_ args: [String], path: String) throws {
        var env = ProcessInfo.processInfo.environment
        env["PATH"] = path
        env["NO_COLOR"] = "1"
        env["SENATE_HOME"] = home.path
        let result = try Self.run(installed("senate"), args, environment: env, timeout: 180)
        guard result.status == 0 else {
            let detail = result.output.trimmingCharacters(in: .whitespacesAndNewlines)
            throw Failure(message: detail.isEmpty ? "senate \(args.prefix(3).joined(separator: " ")) exited with \(result.status)" : detail)
        }
    }

    // MARK: Helpers

    /// A Senate handle from the login name: lowercase letters, digits and
    /// `-`, never empty.
    static func handle(_ login: String) -> String {
        let mapped = login.lowercased().unicodeScalars.map { scalar -> Character in
            let c = Character(scalar)
            return (c.isASCII && (c.isLetter || c.isNumber)) ? c : "-"
        }
        let trimmed = String(mapped)
            .split(separator: "-", omittingEmptySubsequences: true)
            .joined(separator: "-")
        return trimmed.isEmpty ? "me" : trimmed
    }

    /// The person's PATH, as their login shell sets it (an app launched from
    /// the Finder gets only the system's), with the usual tool folders after it.
    static func loginPath() -> String {
        let user = FileManager.default.homeDirectoryForCurrentUser.path
        let fallback = ["\(user)/.local/bin", "/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        let shell = ProcessInfo.processInfo.environment["SHELL"].flatMap { $0.isEmpty ? nil : $0 } ?? "/bin/zsh"
        let tag = "__SENATE_PATH__"
        var found: [String] = []
        if let result = try? run(URL(fileURLWithPath: shell), ["-ilc", "printf '\\n\(tag)%s\\n' \"$PATH\""],
                                 environment: ProcessInfo.processInfo.environment, timeout: 8),
           let line = result.output.split(separator: "\n").last(where: { $0.hasPrefix(tag) }) {
            found = line.dropFirst(tag.count).split(separator: ":").map(String.init)
        }
        return mergePath(found, fallback)
    }

    static func mergePath(_ first: [String], _ then: [String]) -> String {
        var seen = Set<String>()
        return (first + then).filter { !$0.isEmpty && seen.insert($0).inserted }.joined(separator: ":")
    }

    /// Run `exe` to its end (or `timeout`), its output in a file rather than
    /// a pipe: whatever it leaves running cannot hold the read open.
    static func run(_ exe: URL, _ args: [String], environment: [String: String], timeout: TimeInterval) throws -> (status: Int32, output: String) {
        let log = FileManager.default.temporaryDirectory.appendingPathComponent("senate-run-\(UUID().uuidString).log")
        FileManager.default.createFile(atPath: log.path, contents: nil)
        defer { try? FileManager.default.removeItem(at: log) }
        let handle = try FileHandle(forWritingTo: log)
        defer { try? handle.close() }
        let process = Process()
        process.executableURL = exe
        process.arguments = args
        process.environment = environment
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = handle
        process.standardError = handle
        let done = DispatchSemaphore(value: 0)
        process.terminationHandler = { _ in done.signal() }
        try process.run()
        if done.wait(timeout: .now() + timeout) == .timedOut {
            process.terminate()
            _ = done.wait(timeout: .now() + 2)
            throw Failure(message: "\(exe.lastPathComponent) \(args.first ?? "") did not finish within \(Int(timeout)) s")
        }
        let output = (try? String(contentsOf: log, encoding: .utf8)) ?? ""
        return (process.terminationStatus, output)
    }
}
