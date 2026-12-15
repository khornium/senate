import CryptoKit
import Foundation
import Testing
@testable import Senate

/// Senate.app's own updater: versions, the release it reads, the checksum
/// it insists on, and when it looks.
@MainActor
struct AppUpdaterTests {
    @Test func versionsCompareAsSemverWithAnOptionalV() {
        #expect(AppUpdater.isNewer("0.26.0", than: "0.25.0"))
        #expect(AppUpdater.isNewer("v0.26.0", than: "0.25.0"))
        #expect(AppUpdater.isNewer("0.25.10", than: "0.25.9"))
        #expect(AppUpdater.isNewer("1.0.0", than: "0.99.99"))
        #expect(AppUpdater.isNewer("0.26", than: "0.25.9"))
        #expect(!AppUpdater.isNewer("0.25.0", than: "v0.25.0"))
        #expect(!AppUpdater.isNewer("0.24.9", than: "0.25.0"))
        // A pre-release comes before its release.
        #expect(AppUpdater.isNewer("0.26.0", than: "0.26.0-rc.1"))
        #expect(!AppUpdater.isNewer("0.26.0-rc.1", than: "0.26.0"))
        #expect(AppUpdater.isNewer("0.26.0-rc.2", than: "0.26.0-rc.1"))
        #expect(AppUpdater.isNewer("0.26.0-rc.10", than: "0.26.0-rc.9"))
        #expect(AppUpdater.compare("0.26.0+build.5", "0.26.0") == .orderedSame)
    }

    @Test func checksumsAreReadAsSha256sumWritesThem() {
        let a = String(repeating: "a", count: 64)
        let b = String(repeating: "B", count: 64)
        let sums = """
            \(a)  senate-v0.26.0-aarch64-apple-darwin.tar.gz
            \(b) *Senate-0.26.0.dmg
            short  other.txt
            """
        #expect(AppUpdater.expectedSum(sums, name: "Senate-0.26.0.dmg") == b.lowercased())
        #expect(AppUpdater.expectedSum(sums, name: "senate-v0.26.0-aarch64-apple-darwin.tar.gz") == a)
        #expect(AppUpdater.expectedSum(sums, name: "Senate-0.25.0.dmg") == nil)
        #expect(AppUpdater.expectedSum(sums, name: "other.txt") == nil)
    }

    @Test func aDmgIsAcceptedOnlyWithItsListedChecksum() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("senate-update-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let file = dir.appendingPathComponent("Senate-0.26.0.dmg")
        let bytes = Data((0..<3_000_000).map { UInt8($0 % 251) })
        try bytes.write(to: file)
        let digest = SHA256.hash(data: bytes).map { String(format: "%02x", $0) }.joined()

        #expect(try AppUpdater.verify(file: file, sums: "\(digest)  Senate-0.26.0.dmg\n", name: "Senate-0.26.0.dmg") == digest)
        let wrong = String(repeating: "0", count: 64)
        #expect(throws: AppUpdater.Failure(L("update.checksum_mismatch", "Senate-0.26.0.dmg"))) {
            try AppUpdater.verify(file: file, sums: "\(wrong)  Senate-0.26.0.dmg\n", name: "Senate-0.26.0.dmg")
        }
        #expect(throws: AppUpdater.Failure(L("update.no_checksum", "Senate-0.26.0.dmg"))) {
            try AppUpdater.verify(file: file, sums: "\(digest)  Senate-0.25.0.dmg\n", name: "Senate-0.26.0.dmg")
        }
    }

    @Test func theLatestReleaseNamesItsDmgAndChecksums() throws {
        let json = """
            {"tag_name": "v0.26.0", "body": "**Faster** start.", "html_url": "https://github.com/oops-rs/senate/releases/tag/v0.26.0",
             "assets": [
               {"name": "senate-v0.26.0-aarch64-apple-darwin.tar.gz", "browser_download_url": "https://example.com/a.tar.gz"},
               {"name": "Senate-0.26.0.dmg", "browser_download_url": "https://example.com/Senate-0.26.0.dmg"},
               {"name": "SHA256SUMS.txt", "browser_download_url": "https://example.com/SHA256SUMS.txt"}
             ]}
            """
        let release = try AppUpdater.parseRelease(Data(json.utf8))
        #expect(release.version == "0.26.0")
        #expect(release.notes == "**Faster** start.")
        #expect(release.dmg?.absoluteString == "https://example.com/Senate-0.26.0.dmg")
        #expect(release.sums?.absoluteString == "https://example.com/SHA256SUMS.txt")
        #expect(release.installable)

        let bare = try AppUpdater.parseRelease(Data("""
            {"tag_name": "v0.27.0", "body": null, "html_url": "https://github.com/oops-rs/senate/releases/tag/v0.27.0", "assets": []}
            """.utf8))
        #expect(!bare.installable)
        #expect(bare.notes.isEmpty)
        #expect(AppUpdater.shortNotes(String(repeating: "x", count: 900), limit: 10) == "xxxxxxxxxx…")
    }

    @Test func requestsIdentifyTheAppAndNothingElse() {
        let request = AppUpdater.request(AppUpdater.latestURL, current: "0.25.0")
        #expect(request.value(forHTTPHeaderField: "User-Agent") == "Senate-macOS/0.25.0")
        #expect(request.value(forHTTPHeaderField: "Accept") == "application/vnd.github+json")
        #expect(request.url?.absoluteString == "https://api.github.com/repos/oops-rs/senate/releases/latest")
    }

    @Test func backgroundChecksComeEverySixHoursOnlyWhenOptedIn() {
        let now = Date()
        #expect(AppUpdater.checkInterval == 6 * 60 * 60)
        #expect(AppUpdater.dueForCheck(auto: true, last: nil, now: now))
        #expect(!AppUpdater.dueForCheck(auto: true, last: now.addingTimeInterval(-3600), now: now))
        #expect(!AppUpdater.dueForCheck(auto: true, last: now.addingTimeInterval(-5 * 3600), now: now))
        #expect(AppUpdater.dueForCheck(auto: true, last: now.addingTimeInterval(-6 * 3600), now: now))
        #expect(!AppUpdater.dueForCheck(auto: false, last: nil, now: now))
        #expect(!AppUpdater.dueForCheck(auto: false, last: now.addingTimeInterval(-30 * 86400), now: now))
    }

    /// Wendell's rule: nothing leaves this Mac on its own until the person
    /// opts in, here or by confirming a daemon policy that looks.
    @Test func automaticChecksAreOffUntilThePersonOptsIn() async {
        let defaults = UserDefaults(suiteName: "senate.tests.updater.\(UUID().uuidString)")!
        let updater = AppUpdater(current: "0.25.0", defaults: defaults)
        #expect(!updater.autoCheck)
        #expect(!updater.optedIn)
        #expect(updater.daemonMode == "off")
        // Opted out: a background check does nothing, not even record one.
        await updater.checkIfDue()
        #expect(updater.phase == .idle)
        #expect(defaults.object(forKey: AppUpdater.lastCheckKey) == nil)

        defaults.set(true, forKey: AppUpdater.autoCheckKey)
        #expect(updater.autoCheck && updater.optedIn)
        defaults.set(false, forKey: AppUpdater.autoCheckKey)
        #expect(!updater.optedIn)

        #expect(!AppUpdater.optedIn(autoCheck: false, daemonMode: "off"))
        #expect(AppUpdater.optedIn(autoCheck: false, daemonMode: "notify"))
        #expect(AppUpdater.optedIn(autoCheck: false, daemonMode: "auto"))
        #expect(AppUpdater.optedIn(autoCheck: true, daemonMode: "off"))
        #expect(!AppUpdater.optedIn(autoCheck: false, daemonMode: "bogus"))
    }

    /// Senate's Developer ID requirement, exactly: Apple's anchor, the
    /// product's identifier, team C9389K29F8; the app checked deep and
    /// strict, then itself and each helper against its own requirement.
    @Test func signaturesAreCheckedAgainstSenatesDesignatedRequirements() {
        #expect(AppUpdater.requirement("ai.elata.senate.macos")
            == #"=anchor apple generic and identifier "ai.elata.senate.macos" and certificate leaf[subject.OU] = "C9389K29F8""#)
        #expect(AppUpdater.requirement("dev.senate.cli")
            == #"=anchor apple generic and identifier "dev.senate.cli" and certificate leaf[subject.OU] = "C9389K29F8""#)
        #expect(AppUpdater.requirement("dev.senate.daemon")
            == #"=anchor apple generic and identifier "dev.senate.daemon" and certificate leaf[subject.OU] = "C9389K29F8""#)
        let app = URL(fileURLWithPath: "/Applications/.Senate-0.38.0-ab.app")
        #expect(AppUpdater.signatureChecks(app: app) == [
            ["--verify", "--deep", "--strict", "/Applications/.Senate-0.38.0-ab.app"],
            ["--verify", "--strict", "-R", AppUpdater.requirement("ai.elata.senate.macos"),
             "/Applications/.Senate-0.38.0-ab.app"],
            ["--verify", "--strict", "-R", AppUpdater.requirement("dev.senate.cli"),
             "/Applications/.Senate-0.38.0-ab.app/Contents/Helpers/senate"],
            ["--verify", "--strict", "-R", AppUpdater.requirement("dev.senate.daemon"),
             "/Applications/.Senate-0.38.0-ab.app/Contents/Helpers/senated"],
        ])
    }

    /// An unsigned (or ad hoc signed) bundle that says it is Senate at the
    /// right version is refused all the same.
    @Test func anAppThatIsNotSignedBySenateIsRefused() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("senate-verify-\(UUID().uuidString)")
        let app = dir.appendingPathComponent("Senate.app")
        let contents = app.appendingPathComponent("Contents")
        try FileManager.default.createDirectory(at: contents.appendingPathComponent("Helpers"), withIntermediateDirectories: true)
        let plist: NSDictionary = ["CFBundleIdentifier": "ai.elata.senate.macos", "CFBundleShortVersionString": "0.38.0"]
        try plist.write(to: contents.appendingPathComponent("Info.plist"))
        #expect(throws: AppUpdater.Failure(L("update.bad_signature"))) {
            try AppUpdater.verifyApp(app, version: "0.38.0")
        }
        // Another version, or another bundle: not Senate at that version.
        #expect(throws: AppUpdater.Failure(L("update.not_senate", "0.39.0"))) {
            try AppUpdater.verifyApp(app, version: "0.39.0")
        }
    }

    @Test func downloadsAreCappedByWhatIsAnnouncedAndWhatArrives() {
        #expect(AppUpdater.maxDmgBytes == 512 * 1024 * 1024)
        let cap = AppUpdater.maxDmgBytes
        #expect(!AppUpdater.exceeds(limit: cap, announced: -1, received: 0))
        #expect(!AppUpdater.exceeds(limit: cap, announced: cap, received: cap))
        #expect(AppUpdater.exceeds(limit: cap, announced: cap + 1, received: 0))
        #expect(AppUpdater.exceeds(limit: cap, announced: -1, received: cap + 1))
    }

    @Test func theMountPointIsReadFromHdiutilsPlist() {
        let output = """
            Checksumming…
            <?xml version="1.0" encoding="UTF-8"?>
            <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
            <plist version="1.0"><dict><key>system-entities</key><array>
              <dict><key>dev-entry</key><string>/dev/disk9</string></dict>
              <dict><key>dev-entry</key><string>/dev/disk9s1</string><key>mount-point</key><string>/Volumes/Senate 0.26.0</string></dict>
            </array></dict></plist>
            """
        #expect(AppUpdater.mountPoint(attachPlist: output) == "/Volumes/Senate 0.26.0")
        #expect(AppUpdater.mountPoint(attachPlist: "hdiutil: attach failed") == nil)
    }

    @Test func anAppOnTheDiskImageOrTranslocatedIsNotReplaced() {
        #expect(throws: AppUpdater.Failure.self) {
            try AppUpdater.checkReplaceable(URL(fileURLWithPath: "/Volumes/Senate 0.25.0/Senate.app"))
        }
        #expect(throws: AppUpdater.Failure.self) {
            try AppUpdater.checkReplaceable(URL(fileURLWithPath: "/private/var/folders/x/AppTranslocation/ABC/d/Senate.app"))
        }
        let dir = FileManager.default.temporaryDirectory
        #expect(throws: Never.self) {
            try AppUpdater.checkReplaceable(dir.appendingPathComponent("Senate.app"))
        }
    }

    /// The swap script, run for real: it waits for the pid, swaps the
    /// bundles and removes the old one.
    @Test func theSwapReplacesTheAppOnceThePidIsGone() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("senate-swap-\(UUID().uuidString)")
        let target = dir.appendingPathComponent("Senate.app")
        let staged = dir.appendingPathComponent(".Senate-new.app")
        let old = dir.appendingPathComponent(".Senate-old.app")
        try FileManager.default.createDirectory(at: target, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: staged, withIntermediateDirectories: true)
        try Data("old".utf8).write(to: target.appendingPathComponent("v"))
        try Data("new".utf8).write(to: staged.appendingPathComponent("v"))
        // `open -n` on a fake bundle fails harmlessly; replace it so the test opens nothing.
        let script = AppUpdater.swapScript.replacingOccurrences(of: "/usr/bin/open -n", with: "true")
        let result = try ManagedDaemon.run(
            URL(fileURLWithPath: "/bin/sh"), ["-c", script, "sh", "999999", staged.path, target.path, old.path],
            environment: [:], timeout: 10)
        #expect(result.status == 0)
        #expect(try String(contentsOf: target.appendingPathComponent("v"), encoding: .utf8) == "new")
        #expect(!FileManager.default.fileExists(atPath: staged.path))
        #expect(!FileManager.default.fileExists(atPath: old.path))
    }
}
