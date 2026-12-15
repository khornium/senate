import AppKit
import CodableKit
import CryptoKit
import Foundation
import Observation
import SwiftUI

/// Senate.app updating itself from the GitHub release, with nothing but
/// Foundation, CryptoKit and the system's own tools.
///
/// A check is one HTTPS GET of the latest release (no telemetry). Nothing is
/// fetched unless the person opted in: "Automatically check for updates"
/// (off until they turn it on), or a daemon `[update]` policy of `notify` or
/// `auto` that a local person confirmed (`effective`, never the file's
/// word alone: agents can write `senate.toml`). Opted in, it looks every
/// six hours while the app runs; and whenever asked (the Senate menu,
/// Settings). Installing downloads `Senate-<version>.dmg` (at most 512 MiB)
/// and `SHA256SUMS.txt`, refuses a DMG whose SHA-256 is not the one listed,
/// mounts it, refuses an app that is not Senate at that version or does
/// not satisfy Senate's Developer ID requirement (the app and both of its
/// helpers, each by its own identifier and team `C9389K29F8`), copies it
/// beside this one, checks the copy the same way again, and hands a small
/// script the swap: it waits for this app to quit, moves the new one into
/// place and opens it.
@Observable
final class AppUpdater {
    static let shared = AppUpdater()
    static let windowID = "update"
    nonisolated static let autoCheckKey = "autoCheckUpdates"
    nonisolated static let lastCheckKey = "lastUpdateCheck"
    nonisolated static let latestURL = URL(string: "https://api.github.com/repos/oops-rs/senate/releases/latest")!
    /// How long after a check the next one is due, while opted in.
    nonisolated static let checkInterval: TimeInterval = 6 * 60 * 60
    /// How often the background loop wakes to see whether a check is due
    /// (a Mac that slept through the due time checks soon after it wakes).
    nonisolated static let tickInterval: TimeInterval = 60 * 60
    /// The most a DMG may be: larger is refused, mid-download.
    nonisolated static let maxDmgBytes: Int64 = 512 * 1024 * 1024
    /// The most `SHA256SUMS.txt` may be.
    nonisolated static let maxSumsBytes: Int64 = 1024 * 1024
    /// Senate's Apple Developer team: the only signer accepted.
    nonisolated static let teamID = "C9389K29F8"
    /// The identifiers Senate's release signs with.
    nonisolated static let appIdentifier = "ai.elata.senate.macos"
    nonisolated static let helperIdentifiers = ["senate": "dev.senate.cli", "senated": "dev.senate.daemon"]

    nonisolated struct Release: Equatable, Sendable {
        let version: String
        let notes: String
        let page: URL
        let dmg: URL?
        let sums: URL?
        var dmgName: String { "Senate-\(version).dmg" }
        var installable: Bool { dmg != nil && sums != nil }
    }

    enum Phase: Equatable {
        case idle
        case checking
        case upToDate
        case available(Release)
        case downloading(Double)
        case verifying
        case installing
        case failed(String)
    }

    private(set) var phase: Phase = .idle
    /// Opens the update window; set by the app once it can open windows.
    @ObservationIgnored var present: (() -> Void)?
    let current: String
    /// The `[update]` mode in force on this Mac's daemon (`off`, `notify`,
    /// `auto`), as a local person confirmed it; `off` until read.
    var daemonMode = "off" {
        didSet {
            guard daemonMode != oldValue, optedIn else { return }
            Task { await self.checkIfDue() }
        }
    }
    @ObservationIgnored private let defaults: UserDefaults
    @ObservationIgnored private var periodic: Task<Void, Never>?

    init(
        current: String = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "0",
        defaults: UserDefaults = .standard
    ) {
        self.current = current
        self.defaults = defaults
    }

    /// Off until the person turns it on: no request leaves this Mac on its
    /// own before they do.
    var autoCheck: Bool {
        defaults.bool(forKey: Self.autoCheckKey)
    }

    /// The person asked for background checks: here, or by confirming a
    /// daemon policy that looks for releases.
    var optedIn: Bool { Self.optedIn(autoCheck: autoCheck, daemonMode: daemonMode) }

    nonisolated static func optedIn(autoCheck: Bool, daemonMode: String) -> Bool {
        autoCheck || daemonMode == "notify" || daemonMode == "auto"
    }

    var busy: Bool {
        switch phase {
        case .checking, .downloading, .verifying, .installing: true
        default: false
        }
    }

    nonisolated static func dueForCheck(auto: Bool, last: Date?, now: Date) -> Bool {
        guard auto else { return false }
        guard let last else { return true }
        return now.timeIntervalSince(last) >= checkInterval
    }

    /// A background check: only when opted in and one is due; quiet
    /// unless there is something new.
    func checkIfDue(now: Date = Date()) async {
        guard Self.dueForCheck(auto: optedIn, last: defaults.object(forKey: Self.lastCheckKey) as? Date, now: now) else { return }
        await check(manual: false)
    }

    /// Check now if due, then every `tickInterval` see whether one is due
    /// again, for as long as the app runs: a menu-bar app runs for weeks.
    /// Opted out, each tick does nothing at all. Once.
    func startPeriodicChecks() {
        guard periodic == nil else { return }
        periodic = Task { [weak self] in
            while !Task.isCancelled {
                await self?.checkIfDue()
                try? await Task.sleep(for: .seconds(Self.tickInterval))
            }
        }
    }

    func stopPeriodicChecks() {
        periodic?.cancel()
        periodic = nil
    }

    /// Ask GitHub for the latest release. A manual check always says what
    /// it found; an automatic one speaks only of a newer version.
    func check(manual: Bool) async {
        guard !busy else { present?(); return }
        if manual {
            phase = .checking
            present?()
        }
        do {
            let release = try await Self.fetchLatest(current: current)
            defaults.set(Date(), forKey: Self.lastCheckKey)
            if let release, Self.isNewer(release.version, than: current) {
                phase = .available(release)
                present?()
            } else {
                phase = manual ? .upToDate : .idle
            }
        } catch {
            Log.app.error("update check: \(error.localizedDescription, privacy: .public)")
            phase = manual ? .failed(L("update.check_failed", error.localizedDescription)) : .idle
        }
    }

    /// Later: put it away until the next check.
    func dismiss() {
        if !busy { phase = .idle }
    }

    /// Download, verify, stage and relaunch. Nothing of this app is touched
    /// until the new one has passed every check; then it quits.
    func install(_ release: Release) async {
        guard !busy, let dmgURL = release.dmg, let sumsURL = release.sums else { return }
        let target = Bundle.main.bundleURL
        do {
            try Self.checkReplaceable(target)
            phase = .downloading(0)
            let dir = FileManager.default.temporaryDirectory
                .appendingPathComponent("senate-update-\(UUID().uuidString)", isDirectory: true)
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            defer { try? FileManager.default.removeItem(at: dir) }
            let sumsFile = try await Self.download(sumsURL, to: dir.appendingPathComponent("SHA256SUMS.txt"),
                                                   current: current, limit: Self.maxSumsBytes)
            let sums = try String(contentsOf: sumsFile, encoding: .utf8)
            let dmg = try await Self.download(dmgURL, to: dir.appendingPathComponent(release.dmgName),
                                              current: current, limit: Self.maxDmgBytes) { [weak self] fraction in
                Task { @MainActor in
                    guard let self, case .downloading = self.phase else { return }
                    self.phase = .downloading(fraction)
                }
            }
            phase = .verifying
            let name = release.dmgName
            let version = release.version
            _ = try await Task.detached { try Self.verify(file: dmg, sums: sums, name: name) }.value
            let staged = try await Task.detached { try Self.stage(dmg: dmg, version: version, beside: target) }.value
            phase = .installing
            try Self.launchSwap(staged: staged, target: target)
            NSApplication.shared.terminate(nil)
        } catch {
            Log.app.error("update: \(error.localizedDescription, privacy: .public)")
            phase = .failed(error.localizedDescription)
        }
    }

    // MARK: Versions

    /// Whether `candidate` is a later version than `current` (semver, an
    /// optional leading `v`).
    nonisolated static func isNewer(_ candidate: String, than current: String) -> Bool {
        compare(candidate, current) == .orderedDescending
    }

    nonisolated static func compare(_ a: String, _ b: String) -> ComparisonResult {
        func parts(_ text: String) -> (core: [Int], pre: [Substring]?) {
            var text = Substring(text.trimmingCharacters(in: .whitespaces))
            if text.first == "v" || text.first == "V" { text = text.dropFirst() }
            text = text.split(separator: "+", maxSplits: 1, omittingEmptySubsequences: false).first ?? ""
            let split = text.split(separator: "-", maxSplits: 1, omittingEmptySubsequences: false)
            let core = (split.first ?? "").split(separator: ".").map { Int($0) ?? 0 }
            let pre = split.count > 1 ? split[1].split(separator: ".") : nil
            return (core, pre)
        }
        let (x, y) = (parts(a), parts(b))
        for i in 0..<max(x.core.count, y.core.count, 3) {
            let (l, r) = (i < x.core.count ? x.core[i] : 0, i < y.core.count ? y.core[i] : 0)
            if l != r { return l < r ? .orderedAscending : .orderedDescending }
        }
        switch (x.pre, y.pre) {
        case (nil, nil): return .orderedSame
        case (nil, _): return .orderedDescending
        case (_, nil): return .orderedAscending
        case let (l?, r?):
            for (p, q) in zip(l, r) where p != q {
                switch (Int(p), Int(q)) {
                case let (m?, n?): return m < n ? .orderedAscending : .orderedDescending
                case (_?, nil): return .orderedAscending
                case (nil, _?): return .orderedDescending
                case (nil, nil): return p < q ? .orderedAscending : .orderedDescending
                }
            }
            return l.count == r.count ? .orderedSame : (l.count < r.count ? .orderedAscending : .orderedDescending)
        }
    }

    // MARK: The release

    @Decodable
    fileprivate nonisolated struct GitHubRelease {
        @Decodable
        struct Asset {
            let name: String
            @CodableKey("browser_download_url")
            let url: URL
        }
        @CodableKey("tag_name")
        let tag: String
        let body: String?
        @CodableKey("html_url")
        let page: URL
        let assets: [Asset]
    }

    /// The release GitHub's `/releases/latest` describes, with its DMG and
    /// checksums when it has them.
    nonisolated static func parseRelease(_ data: Data) throws -> Release {
        let json = try JSONDecoder().decode(GitHubRelease.self, from: data)
        var version = json.tag
        if version.first == "v" || version.first == "V" { version.removeFirst() }
        let asset = { (name: String) in json.assets.first { $0.name == name }?.url }
        return Release(
            version: version,
            notes: shortNotes(json.body ?? ""),
            page: json.page,
            dmg: asset("Senate-\(version).dmg"),
            sums: asset("SHA256SUMS.txt")
        )
    }

    /// The release notes, cut to a readable length.
    nonisolated static func shortNotes(_ body: String, limit: Int = 800) -> String {
        let trimmed = body.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.count > limit else { return trimmed }
        return String(trimmed.prefix(limit)).trimmingCharacters(in: .whitespacesAndNewlines) + "…"
    }

    nonisolated static func request(_ url: URL, current: String) -> URLRequest {
        var request = URLRequest(url: url, timeoutInterval: 30)
        request.setValue("Senate-macOS/\(current)", forHTTPHeaderField: "User-Agent")
        if url.host == "api.github.com" {
            request.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
        }
        return request
    }

    /// The latest release; none when the repository has none.
    nonisolated static func fetchLatest(current: String) async throws -> Release? {
        let (data, response) = try await URLSession.shared.data(for: request(latestURL, current: current))
        let status = (response as? HTTPURLResponse)?.statusCode ?? 0
        if status == 404 { return nil }
        guard (200..<300).contains(status) else { throw Failure(L("update.http_status", Int64(status))) }
        return try parseRelease(data)
    }

    /// Download `url` to `destination`: at most `limit` bytes, refused by
    /// its announced length, cancelled as soon as more arrive, and checked
    /// again on the file.
    nonisolated static func download(
        _ url: URL, to destination: URL, current: String, limit: Int64,
        progress: (@Sendable (Double) -> Void)? = nil
    ) async throws -> URL {
        let tap = ProgressTap(progress, limit: limit)
        let file: URL
        let response: URLResponse
        do {
            (file, response) = try await URLSession.shared.download(for: request(url, current: current), delegate: tap)
        } catch {
            if tap.exceeded { throw Failure(L("update.too_large", url.lastPathComponent)) }
            throw error
        }
        let status = (response as? HTTPURLResponse)?.statusCode ?? 0
        guard (200..<300).contains(status) else {
            try? FileManager.default.removeItem(at: file)
            throw Failure(L("update.http_status", Int64(status)))
        }
        let size = (try? FileManager.default.attributesOfItem(atPath: file.path)[.size] as? Int64) ?? nil
        guard !tap.exceeded, !exceeds(limit: limit, announced: response.expectedContentLength, received: size ?? Int64.max) else {
            try? FileManager.default.removeItem(at: file)
            throw Failure(L("update.too_large", url.lastPathComponent))
        }
        try? FileManager.default.removeItem(at: destination)
        try FileManager.default.moveItem(at: file, to: destination)
        return destination
    }

    /// More than `limit` bytes were announced (`-1`: unknown) or received.
    nonisolated static func exceeds(limit: Int64, announced: Int64, received: Int64) -> Bool {
        announced > limit || received > limit
    }

    // MARK: Checks

    nonisolated struct Failure: LocalizedError, Equatable {
        let message: String
        init(_ message: String) { self.message = message }
        var errorDescription: String? { message }
    }

    /// The checksum `SHA256SUMS.txt` lists for `name` (`<hex>  <name>` or
    /// `<hex> *<name>`), lowercased.
    nonisolated static func expectedSum(_ sums: String, name: String) -> String? {
        for line in sums.split(whereSeparator: \.isNewline) {
            let fields = line.split(maxSplits: 1, whereSeparator: \.isWhitespace)
            guard fields.count == 2 else { continue }
            var file = fields[1].trimmingCharacters(in: .whitespaces)
            if file.hasPrefix("*") { file.removeFirst() }
            let hex = fields[0].lowercased()
            if file == name, hex.count == 64, hex.allSatisfy(\.isHexDigit) { return hex }
        }
        return nil
    }

    nonisolated static func sha256(of file: URL) throws -> String {
        let handle = try FileHandle(forReadingFrom: file)
        defer { try? handle.close() }
        var hasher = SHA256()
        while let chunk = try handle.read(upToCount: 1 << 20), !chunk.isEmpty {
            hasher.update(data: chunk)
        }
        return hasher.finalize().map { String(format: "%02x", $0) }.joined()
    }

    /// The file's SHA-256, when it is the one `sums` lists for `name`.
    @discardableResult
    nonisolated static func verify(file: URL, sums: String, name: String) throws -> String {
        guard let expected = expectedSum(sums, name: name) else { throw Failure(L("update.no_checksum", name)) }
        let actual = try sha256(of: file)
        guard actual == expected else { throw Failure(L("update.checksum_mismatch", name)) }
        return actual
    }

    /// Whether this app can be replaced where it is: not run from the DMG
    /// or from App Translocation, and its folder writable.
    nonisolated static func checkReplaceable(_ app: URL) throws {
        let path = app.standardizedFileURL.path
        if path.hasPrefix("/Volumes/") || path.contains("/AppTranslocation/") {
            throw Failure(L("update.move_to_applications"))
        }
        guard FileManager.default.isWritableFile(atPath: app.deletingLastPathComponent().path) else {
            throw Failure(L("update.not_writable", app.deletingLastPathComponent().path))
        }
    }

    /// Senate's Developer ID requirement for code signed as `identifier`,
    /// as `codesign -R` takes it (a leading `=`: the text itself, not a
    /// file): an Apple-anchored certificate whose leaf is Senate's team.
    nonisolated static func requirement(_ identifier: String) -> String {
        "=anchor apple generic and identifier \"\(identifier)\" and certificate leaf[subject.OU] = \"\(teamID)\""
    }

    /// The `codesign` runs a Senate.app must pass, each exit 0: the bundle
    /// valid, strictly and with everything nested in it; the bundle against
    /// Senate's requirement for the app; each helper against its own.
    nonisolated static func signatureChecks(app: URL) -> [[String]] {
        let helpers = app.appendingPathComponent("Contents/Helpers", isDirectory: true)
        return [
            ["--verify", "--deep", "--strict", app.path],
            ["--verify", "--strict", "-R", requirement(appIdentifier), app.path],
        ] + ["senate", "senated"].map { name in
            ["--verify", "--strict", "-R", requirement(helperIdentifiers[name]!), helpers.appendingPathComponent(name).path]
        }
    }

    /// The app at `app` is Senate at `version` (by its bundle) and passes
    /// every [`signatureChecks`]; else it throws.
    nonisolated static func verifyApp(_ app: URL, version: String) throws {
        guard let info = NSDictionary(contentsOf: app.appendingPathComponent("Contents/Info.plist")),
              info["CFBundleIdentifier"] as? String == appIdentifier,
              info["CFBundleShortVersionString"] as? String == version else {
            throw Failure(L("update.not_senate", version))
        }
        for args in signatureChecks(app: app) {
            let result = try ManagedDaemon.run(
                URL(fileURLWithPath: "/usr/bin/codesign"), args,
                environment: ProcessInfo.processInfo.environment, timeout: 120)
            guard result.status == 0 else {
                Log.app.error("update: codesign \(args.joined(separator: " "), privacy: .public): \(result.output, privacy: .public)")
                throw Failure(L("update.bad_signature"))
            }
        }
    }

    /// Mount the DMG, check its Senate.app, copy it beside `target` (the
    /// same volume, so the swap is a rename) and check the copy again: what
    /// is checked is what is swapped in. Returns the copy.
    nonisolated static func stage(dmg: URL, version: String, beside target: URL) throws -> URL {
        let attach = try ManagedDaemon.run(
            URL(fileURLWithPath: "/usr/bin/hdiutil"),
            ["attach", "-nobrowse", "-readonly", "-noautoopen", "-plist", dmg.path],
            environment: ProcessInfo.processInfo.environment, timeout: 120)
        guard attach.status == 0, let mount = mountPoint(attachPlist: attach.output) else {
            throw Failure(L("update.mount_failed"))
        }
        defer {
            _ = try? ManagedDaemon.run(URL(fileURLWithPath: "/usr/bin/hdiutil"), ["detach", mount, "-quiet", "-force"],
                                       environment: ProcessInfo.processInfo.environment, timeout: 60)
        }
        let app = URL(fileURLWithPath: mount).appendingPathComponent("Senate.app", isDirectory: true)
        try verifyApp(app, version: version)
        let staged = target.deletingLastPathComponent()
            .appendingPathComponent(".Senate-\(version)-\(UUID().uuidString.prefix(8)).app", isDirectory: true)
        let copy = try ManagedDaemon.run(
            URL(fileURLWithPath: "/usr/bin/ditto"), [app.path, staged.path],
            environment: ProcessInfo.processInfo.environment, timeout: 300)
        guard copy.status == 0 else {
            try? FileManager.default.removeItem(at: staged)
            throw Failure(L("update.not_writable", target.deletingLastPathComponent().path))
        }
        do {
            try verifyApp(staged, version: version)
        } catch {
            try? FileManager.default.removeItem(at: staged)
            throw error
        }
        return staged
    }

    /// The `mount-point` of the `hdiutil attach -plist` output.
    nonisolated static func mountPoint(attachPlist: String) -> String? {
        // hdiutil may print lines before the plist.
        guard let start = attachPlist.range(of: "<?xml") ?? attachPlist.range(of: "<plist"),
              let data = String(attachPlist[start.lowerBound...]).data(using: .utf8),
              let plist = try? PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any],
              let entities = plist["system-entities"] as? [[String: Any]] else { return nil }
        return entities.lazy.compactMap { $0["mount-point"] as? String }.first
    }

    /// The swap, run by `/bin/sh` once this app has quit: `$1` the pid to
    /// wait for, `$2` the staged app, `$3` the app to replace, `$4` where
    /// the old one goes meanwhile. A failed move puts the old app back; the
    /// app at `$3` is opened either way.
    nonisolated static let swapScript = """
        pid="$1"; staged="$2"; target="$3"; old="$4"
        i=0
        while kill -0 "$pid" 2>/dev/null; do
          i=$((i + 1))
          [ "$i" -gt 600 ] && { rm -rf "$staged"; exit 1; }
          sleep 0.1
        done
        if mv "$target" "$old"; then
          if mv "$staged" "$target"; then rm -rf "$old"; else mv "$old" "$target"; rm -rf "$staged"; fi
        else
          rm -rf "$staged"
        fi
        /usr/bin/open -n "$target"
        """

    nonisolated static func launchSwap(staged: URL, target: URL) throws {
        let old = target.deletingLastPathComponent()
            .appendingPathComponent(".Senate-old-\(UUID().uuidString.prefix(8)).app", isDirectory: true)
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/bin/sh")
        process.arguments = ["-c", swapScript, "senate-update",
                             String(ProcessInfo.processInfo.processIdentifier), staged.path, target.path, old.path]
        process.standardInput = FileHandle.nullDevice
        process.standardOutput = FileHandle.nullDevice
        process.standardError = FileHandle.nullDevice
        try process.run()
    }
}

/// Download progress, from the task's `Progress`; and the byte cap: the
/// task is cancelled once more than `limit` bytes are announced or arrive.
private nonisolated final class ProgressTap: NSObject, URLSessionTaskDelegate, @unchecked Sendable {
    private let report: (@Sendable (Double) -> Void)?
    private let limit: Int64
    private let lock = NSLock()
    private var observations: [NSKeyValueObservation] = []
    private var _exceeded = false
    /// The download was cut off for being larger than `limit`.
    var exceeded: Bool { lock.withLock { _exceeded } }

    init(_ report: (@Sendable (Double) -> Void)?, limit: Int64) {
        self.report = report
        self.limit = limit
    }

    func urlSession(_ session: URLSession, didCreateTask task: URLSessionTask) {
        let limit = self.limit
        let sizes = task.observe(\.countOfBytesReceived) { [weak self] task, _ in
            guard let self, AppUpdater.exceeds(limit: limit, announced: task.countOfBytesExpectedToReceive,
                                               received: task.countOfBytesReceived) else { return }
            self.lock.withLock { self._exceeded = true }
            task.cancel()
        }
        lock.withLock { observations.append(sizes) }
        guard let report else { return }
        let progress = task.progress.observe(\.fractionCompleted) { progress, _ in
            report(progress.fractionCompleted)
        }
        lock.withLock { observations.append(progress) }
    }
}

/// The Software Update window: what was found, the progress of an install,
/// or what went wrong.
struct UpdateView: View {
    let updater: AppUpdater
    @Environment(\.dismissWindow) private var dismissWindow
    @Environment(\.openURL) private var openURL

    var body: some View {
        HStack(alignment: .top, spacing: Theme.Space.l) {
            Image(nsImage: NSApplication.shared.applicationIconImage)
                .resizable()
                .frame(width: 64, height: 64)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: Theme.Space.m) {
                content
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(20)
        .frame(width: 480)
        .fixedSize(horizontal: false, vertical: true)
    }

    @ViewBuilder private var content: some View {
        switch updater.phase {
        case .idle, .checking:
            title(L("update.checking"))
            ProgressView().controlSize(.small)
        case .upToDate:
            title(L("update.up_to_date"))
            subtitle(L("update.up_to_date_detail", updater.current))
            buttons { Button(L("update.ok")) { close() }.keyboardShortcut(.defaultAction) }
        case let .available(release):
            title(L("update.available", release.version))
            subtitle(L("update.available_detail", updater.current))
            if !release.notes.isEmpty {
                ScrollView {
                    Text(notes(release.notes))
                        .font(.callout)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                .frame(maxHeight: 180)
            }
            buttons {
                Button(L("update.later")) { close() }
                    .keyboardShortcut(.cancelAction)
                if release.installable {
                    Button(L("update.install")) { Task { await updater.install(release) } }
                        .keyboardShortcut(.defaultAction)
                        .accessibilityIdentifier("update-install")
                } else {
                    Button(L("update.view_release")) { openURL(release.page) }
                        .keyboardShortcut(.defaultAction)
                }
            }
        case let .downloading(fraction):
            title(L("update.downloading"))
            ProgressView(value: fraction)
        case .verifying:
            title(L("update.verifying"))
            ProgressView().progressViewStyle(.linear)
        case .installing:
            title(L("update.installing"))
            ProgressView().progressViewStyle(.linear)
        case let .failed(message):
            title(L("update.failed"))
            subtitle(message)
            buttons {
                Button(L("update.close")) { close() }.keyboardShortcut(.cancelAction)
                Button(L("update.retry")) { Task { await updater.check(manual: true) } }
                    .keyboardShortcut(.defaultAction)
            }
        }
    }

    private func close() {
        updater.dismiss()
        dismissWindow(id: AppUpdater.windowID)
    }

    private func notes(_ text: String) -> AttributedString {
        (try? AttributedString(markdown: text, options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace)))
            ?? AttributedString(text)
    }

    private func title(_ text: String) -> some View {
        Text(verbatim: text).font(.headline)
    }

    private func subtitle(_ text: String) -> some View {
        Text(verbatim: text)
            .font(.callout)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
            .textSelection(.enabled)
    }

    private func buttons<B: View>(@ViewBuilder _ content: () -> B) -> some View {
        HStack {
            Spacer()
            content()
        }
    }
}
