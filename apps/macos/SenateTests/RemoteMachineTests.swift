import AppKit
import Foundation
import Testing
@testable import Senate
import SenateCore

/// Remote Machines: the paired Macs kept, which Mac the app shows, Touch
/// ID only on a paired Mac, and `file:` links of a paired Mac copied, not
/// opened here.
@MainActor
@Suite struct RemoteMachineTests {
    let local = FakeCore()
    let remoteCore: FakeCore = {
        let core = FakeCore()
        core.remote = true
        return core
    }()
    let defaults: UserDefaults

    init() {
        let suite = "senate-tests-\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suite)!
        defaults.removePersistentDomain(forName: suite)
    }

    func machine(_ name: String, pin: Character = "a", expires: Int64? = nil, speaker: Bool = true) -> RemoteMachine {
        RemoteMachine(
            enrolled: EnrolledDevice(
                config: RemoteConfig(at: "192.168.1.20:9443", host: "h", cert: "c", key: "k"),
                deviceId: String(repeating: "d", count: 64),
                name: "macbook",
                hostPin: String(repeating: pin, count: 64),
                expires: expires,
                scopes: RemoteScopes(watch: true, attach: true, appRead: true, appControl: true, appSpeaker: speaker)
            ),
            name: name,
            fallbacks: ["10.126.0.2:9443"]
        )
    }

    func app(_ machines: [RemoteMachine] = [], made: @escaping (RemoteMachine) -> Void = { _ in }) -> AppModel {
        let local = self.local
        let remote = self.remoteCore
        return AppModel(
            makeCore: { local },
            makeRemoteCore: { machine in
                made(machine)
                return remote
            },
            defaults: defaults,
            notifications: false,
            machines: RemoteMachineStore(keychain: MemoryRemoteMachineKeychain(machines), defaults: defaults)
        )
    }

    @Test func legacyPairingIsVisibleUntilForgottenAndCurrentPairingWins() throws {
        let prefix = UUID().uuidString
        let old = SystemRemoteMachineKeychain(service: prefix + ".old", legacyService: prefix + ".unused")
        let current = SystemRemoteMachineKeychain(service: prefix + ".new", legacyService: old.service)
        let studio = machine("Studio")
        defer { current.delete(studio.id) }
        try old.save(studio)
        #expect(current.all() == [studio])
        var renewed = studio
        renewed.key = "renewed"
        try current.save(renewed)
        #expect(current.all() == [renewed])
        #expect(old.all() == [studio])
        current.delete(studio.id)
        #expect(current.all().isEmpty)
        #expect(old.all().isEmpty)
    }

    @Test func addressesAreAddressAndPort() {
        #expect(RemoteMachine.validAddress("192.168.1.20:9443"))
        #expect(RemoteMachine.validAddress("[fd00::2]:9443"))
        #expect(RemoteMachine.validAddress("studio.local:9443"))
        #expect(!RemoteMachine.validAddress("192.168.1.20"))
        #expect(!RemoteMachine.validAddress("fd00::2:9443"))
        #expect(!RemoteMachine.validAddress("host:0"))
        #expect(RemoteMachine.parseAddresses("10.0.0.2:9443, 192.168.1.20:9443\n") == ["10.0.0.2:9443", "192.168.1.20:9443"])
        #expect(RemoteMachine.parseAddresses("") == [])
        #expect(RemoteMachine.parseAddresses("10.0.0.2") == nil)
    }

    @Test func candidatesTryTheLastAddressFirstAndThenTheFixedOnes() {
        var studio = machine("Mac Studio")
        #expect(studio.candidates == ["192.168.1.20:9443", "10.126.0.2:9443"])
        studio.at = "10.126.0.2:9443"
        #expect(studio.candidates == ["10.126.0.2:9443"])
    }

    @Test func aPermanentGrantNeverExpires() {
        let permanent = machine("Mac Studio")
        #expect(permanent.expiresAt == nil)
        #expect(!permanent.expired(now: .distantFuture))
        let lapsed = machine("Old", pin: "b", expires: 1)
        #expect(lapsed.expired())
    }

    @Test func theStoreRemembersTheChoiceAndForgetsARemovedMac() throws {
        let studio = machine("Mac Studio")
        let keychain = MemoryRemoteMachineKeychain([studio])
        let store = RemoteMachineStore(keychain: keychain, defaults: defaults)
        #expect(store.selected == nil)
        store.select(studio.id)
        #expect(RemoteMachineStore(keychain: keychain, defaults: defaults).selected?.name == "Mac Studio")
        store.select("unknown")
        #expect(store.selectedId == studio.id)
        try store.rename(studio.id, to: "  Studio  ")
        try store.setFallbacks(studio.id, ["10.0.0.9:9443"])
        store.moved(studio.id, to: "10.0.0.9:9443")
        let kept = try #require(keychain.all().first)
        #expect(kept.name == "Studio" && kept.fallbacks == ["10.0.0.9:9443"] && kept.at == "10.0.0.9:9443")
        store.remove(studio.id)
        #expect(store.selected == nil && keychain.all().isEmpty)
        #expect(RemoteMachineStore(keychain: keychain, defaults: defaults).selectedId == nil)
    }

    @Test func renamingAPairedMacKeepsItAndRefusesAnEmptyName() throws {
        let studio = machine("Mac Studio")
        let air = machine("Air", pin: "b")
        let keychain = MemoryRemoteMachineKeychain([studio, air])
        let store = RemoteMachineStore(keychain: keychain, defaults: defaults)
        #expect(store.machines.map(\.name) == ["Air", "Mac Studio"])
        try store.rename(studio.id, to: "  Atelier ")
        #expect(store.machines.map(\.name) == ["Air", "Atelier"])
        try store.rename(studio.id, to: "   ")
        #expect(store.machine(studio.id)?.name == "Atelier")
        let again = RemoteMachineStore(keychain: keychain, defaults: defaults)
        #expect(again.machine(studio.id)?.name == "Atelier")
        #expect(again.machine(studio.id)?.hostPin == studio.hostPin)
    }

    @Test func switchingMakesTheRemoteCoreAndBackToThisMac() async throws {
        let studio = machine("Mac Studio")
        var made: [String] = []
        let app = app([studio]) { made.append($0.name) }
        #expect(!app.isRemote)
        #expect(app.core === local)
        app.switchMachine(to: studio.id)
        #expect(app.isRemote && app.remote?.name == "Mac Studio")
        #expect(app.core === remoteCore)
        #expect(made == ["Mac Studio"])
        #expect(app.machineName == "Mac Studio")
        app.switchMachine(to: nil)
        #expect(!app.isRemote && app.core === local)
        // Remembered: a new model shows the Mac chosen last.
        app.switchMachine(to: studio.id)
        let again = self.app([studio])
        #expect(again.isRemote)
    }

    @Test func touchIDOnlyForAPairedMacWithTheSpeakerGrant() async throws {
        let studio = machine("Mac Studio")
        let viewer = machine("Viewer", pin: "b", speaker: false)
        let app = app([studio, viewer])
        var asked: [String] = []
        app.verifyUserAction = { asked.append($0) }
        #expect(try await app.verifyUser("approve") == false)
        app.switchMachine(to: viewer.id)
        #expect(try await app.verifyUser("approve") == false)
        app.switchMachine(to: studio.id)
        #expect(try await app.verifyUser("approve") == true)
        #expect(asked == ["approve"])
        app.verifyUserAction = { _ in throw RemoteUserVerification.Failure.cancelled }
        await #expect(throws: RemoteUserVerification.Failure.self) { try await app.verifyUser("approve") }
    }

    @Test func aRemoteFileLinkIsItsPathNotALocalFile() {
        let url = URL(string: "file:///Users/studio/repo/README.md#L10")!
        #expect(ConversationPage.remotePath(url) == "/Users/studio/repo/README.md")
        #expect(ConversationPage.remotePath(URL(string: "https://example.com/a")!) == nil)
    }

    @Test func deviceNamesAreSlugs() {
        #expect(remoteDeviceSlug("Wendell’s MacBook Pro") == "wendells-macbook-pro")
        #expect(remoteDeviceSlug("———") == "mac")
    }
}
