import Foundation
import Testing
@testable import Senate
import SenateCore

/// Multi-machine: which sessions are on this physical Mac (a node's daemon
/// lists the control plane's too), what a `file:` link of a session on
/// another machine does, the badges, the spawn sheet's machine and its
/// profiles, and Settings → Machines.
@MainActor
@Suite struct MultiMachineTests {
    let core = FakeCore()
    let defaults: UserDefaults

    init() {
        let suite = "senate-tests-\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suite)!
        defaults.removePersistentDomain(forName: suite)
    }

    func app() -> AppModel {
        let core = self.core
        return AppModel(makeCore: { core }, defaults: defaults, notifications: false,
                        machines: RemoteMachineStore(keychain: MemoryRemoteMachineKeychain([]), defaults: defaults))
    }

    func line(_ name: String, on machine: String?) -> SessionLine {
        var line = sessionLine(name)
        line.machine = machine
        return line
    }

    @Test func onTheControlPlaneItsOwnSessionsAreHereAndANodesAreNot() {
        let app = app()
        app.clusterMachines = [
            machineSummary("studio", controlPlane: true, here: true),
            machineSummary("air"),
        ]
        #expect(app.hereMachineName == "studio")
        #expect(app.hasMultipleMachines)
        #expect(app.isSessionOnThisMac(line("a", on: nil)))
        #expect(app.isSessionOnThisMac(line("b", on: "studio")))
        #expect(!app.isSessionOnThisMac(line("c", on: "air")))
        #expect(app.remoteMachine(of: line("c", on: "air")) == "air")
        #expect(app.remoteMachine(of: line("a", on: nil)) == nil)
    }

    /// A MacBook running `senated --node`: its daemon names every session's
    /// machine, the control plane's included, and the app talks to it
    /// locally (not a paired Mac), yet the Studio's paths are not here.
    @Test func onANodeTheControlPlanesSessionsAreElsewhereThoughTheAppIsLocal() {
        let app = app()
        app.clusterMachines = [
            machineSummary("studio", controlPlane: true),
            machineSummary("air", here: true),
        ]
        #expect(!app.isRemote)
        #expect(app.hereMachineName == "air")
        let studio = line("s", on: "studio")
        #expect(!app.isSessionOnThisMac(studio))
        #expect(app.remoteMachine(of: studio) == "studio")
        #expect(app.isSessionOnThisMac(line("n", on: "air")))
        #expect(app.remoteMachine(of: line("n", on: "air")) == nil)
    }

    /// On the control plane (not a paired Mac), a compute node's session
    /// opens its terminal through this Mac's daemon, attached at once: its
    /// person is proven here, so no Touch ID is asked and no grant read.
    /// The terminal follows the app's text zoom.
    @Test func aComputeNodesTerminalOpensThroughThisMacsDaemon() async {
        let app = app()
        app.clusterMachines = [
            machineSummary("studio", controlPlane: true, here: true),
            machineSummary("macbook"),
        ]
        #expect(!app.isRemote)
        #expect(app.remoteMachine(of: line("n", on: "macbook")) == "macbook")
        let controller = RemoteTerminalController()
        await controller.open(app: app, sessionId: "node-session-1", machineName: "macbook")
        #expect(core.calls.contains("openAttach node-session-1 verified=true"))
        #expect(!core.calls.contains { $0.hasPrefix("openWatch") })
        // The daemon's refusal is what the pane says, with a reconnect.
        #expect(controller.ended)
        #expect(controller.status?.contains("machine unreachable") == true)
        #expect(controller.drops.uploadsFiles)
        controller.setFontScale(1.5)
        #expect(controller.fontScale == AppModel.clampTextZoom(1.5))
        // A session on this Mac has no stream terminal to open.
        let here = RemoteTerminalController()
        await here.open(app: app, sessionId: "local-1", machineName: nil)
        #expect(here.ended)
        #expect(!core.calls.contains("openAttach local-1 verified=true"))
    }

    @Test func aSessionOnANamedMachineIsElsewhereUntilTheMachinesAreRead() {
        let app = app()
        #expect(app.hereMachineName == nil)
        #expect(!app.isSessionOnThisMac(line("s", on: "studio")))
        #expect(app.isSessionOnThisMac(line("l", on: nil)))
    }

    @Test func aPairedMacsSessionsAreNeverOnThisMac() {
        #expect(!AppModel.isOnThisMac(machine: nil, here: "studio", remote: true))
        #expect(!AppModel.isOnThisMac(machine: "studio", here: "studio", remote: true))
        #expect(AppModel.isOnThisMac(machine: "studio", here: "studio", remote: false))
        #expect(AppModel.isOnThisMac(machine: nil, here: nil, remote: false))
    }

    @Test func oneMachineShowsNoBadgeAndSeveralNameEach() {
        let app = app()
        app.clusterMachines = [machineSummary("studio", controlPlane: true, here: true)]
        #expect(app.machineBadge(for: line("a", on: nil)) == nil)
        app.clusterMachines.append(machineSummary("air", online: false))
        let local = try? #require(app.machineBadge(for: line("a", on: nil)))
        #expect(local == MachineBadgeInfo(name: "studio", controlPlane: true, online: true, here: true))
        #expect(local?.symbol == "desktopcomputer")
        let node = app.machineBadge(for: line("b", on: "air"))
        #expect(node == MachineBadgeInfo(name: "air", controlPlane: false, online: false, here: false))
        #expect(node?.symbol == "laptopcomputer")
    }

    @Test func aMachineIsDrawnAsTheMacItIs() {
        #expect(MachineSymbol.of(hardware: "macstudio", controlPlane: true) == "macstudio")
        #expect(MachineSymbol.of(hardware: "macstudio", controlPlane: false) == "macstudio")
        #expect(MachineSymbol.of(hardware: "macmini", controlPlane: false) == "macmini")
        #expect(MachineSymbol.of(hardware: "macpro", controlPlane: true) == "macpro.gen3")
        #expect(MachineSymbol.of(hardware: "imac", controlPlane: false) == "desktopcomputer")
        #expect(MachineSymbol.of(hardware: "macbook", controlPlane: true) == "laptopcomputer")
        // An older Senate, or a kind this app does not know: by its role.
        #expect(MachineSymbol.of(hardware: nil, controlPlane: true) == "desktopcomputer")
        #expect(MachineSymbol.of(hardware: "vision", controlPlane: false) == "laptopcomputer")

        let app = app()
        app.clusterMachines = [
            machineSummary("studio", controlPlane: true, here: true, hardware: "macstudio"),
            machineSummary("air", hardware: "macbook"),
        ]
        #expect(app.machineBadge(for: line("a", on: nil))?.symbol == "macstudio")
        #expect(app.machineBadge(for: line("b", on: "air"))?.symbol == "laptopcomputer")
    }

    @Test func theMachinesAreReadOnceOnlineAndForgottenOnRestart() async throws {
        core.machineList = [machineSummary("studio", controlPlane: true, here: true), machineSummary("air")]
        let app = app()
        core.push(online())
        for _ in 0..<200 where app.clusterMachines.count != 2 {
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(app.clusterMachines.map(\.name) == ["studio", "air"])
        #expect(core.machinesAsked >= 1)
        app.restart()
        #expect(app.clusterMachines.isEmpty)
    }

    // MARK: The spawn sheet's machine

    @Test func theChosenMachinesProfilesAreOffered() {
        let opus = LaunchProfileView(name: "opus", runtime: "claude", model: "claude-opus-5-5", note: "")
        let codex = LaunchProfileView(name: "codex-high", runtime: "codex", model: nil, note: "")
        let machines = [
            machineSummary("studio", controlPlane: true, here: true),
            machineSummary("air", profiles: [codex]),
        ]
        // This daemon's own: its profiles with their models.
        #expect(SpawnMachineChoice.profiles(on: "studio", machines: machines, here: "studio", local: [opus]) == [opus])
        #expect(SpawnMachineChoice.profiles(on: "", machines: machines, here: nil, local: [opus]) == [opus])
        // A node's, as the control plane lists them (no model).
        #expect(SpawnMachineChoice.profiles(on: "air", machines: machines, here: "studio", local: [opus]) == [codex])
        #expect(SpawnMachineChoice.profiles(on: "gone", machines: machines, here: "studio", local: [opus]).isEmpty)
        #expect(SpawnMachineChoice.label(codex) == "codex-high · codex")
        #expect(SpawnMachineChoice.label(opus) == "opus · claude · claude-opus-5-5")
    }

    @Test func theSpawnGoesToTheChosenMachineAndItsPathIsTyped() {
        #expect(SpawnMachineChoice.spawnMachine("studio", here: "studio") == nil)
        #expect(SpawnMachineChoice.spawnMachine("", here: nil) == nil)
        #expect(SpawnMachineChoice.spawnMachine("air", here: "studio") == "air")
        #expect(!SpawnMachineChoice.pathElsewhere(machine: "studio", here: "studio", remote: false))
        #expect(SpawnMachineChoice.pathElsewhere(machine: "air", here: "studio", remote: false))
        // A paired Mac's paths are never this Mac's.
        #expect(SpawnMachineChoice.pathElsewhere(machine: "studio", here: "studio", remote: true))
        let machines = [machineSummary("studio", controlPlane: true, here: true), machineSummary("air", online: false)]
        #expect(SpawnMachineChoice.online("studio", in: machines))
        #expect(!SpawnMachineChoice.online("air", in: machines))
        #expect(SpawnMachineChoice.online("", in: machines))
    }

    @Test func theStoreSpawnsOnTheMachineGiven() async {
        let store = CoreStore(makeCore: { [core] in core }, defaults: defaults, notifications: false)
        _ = await store.spawnSession(
            committee: "refund-v2", profile: nil, runtime: "claude", cwd: "/work", alias: nil, prompt: nil,
            machine: "air")
        #expect(core.spawnedOn == .some("air"))
    }

    @Test func recentDirectoriesAreTheChosenMachines() async throws {
        core.machineList = [machineSummary("studio", controlPlane: true, here: true), machineSummary("air")]
        let store = CoreStore(makeCore: { [core] in core }, defaults: defaults, notifications: false)
        var a = line("a", on: nil)
        a.dir = "/studio/repo"
        var b = line("b", on: "air")
        b.dir = "/Users/me/air-repo"
        var state = online()
        state.groups = groups([a, b])
        core.push(state)
        for _ in 0..<200 where store.state.groups.isEmpty || store.machines.count != 2 {
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(store.sessionDirectories(on: nil) == ["/studio/repo"])
        #expect(store.sessionDirectories(on: "studio") == ["/studio/repo"])
        #expect(store.sessionDirectories(on: "air") == ["/Users/me/air-repo"])
    }

    // MARK: Settings → Machines

    @Test func theMachinesPaneIsListedAndOlderSavedPanesStillOpen() {
        #expect(SettingsTab(rawValue: "machines") == .machines)
        #expect(SettingsTab.allCases.contains(.machines))
        for raw in ["general", "notifications", "sessions", "profiles", "governance", "advanced"] {
            #expect(SettingsTab(rawValue: raw)?.rawValue == raw)
        }
        #expect(Set(SettingsTab.allCases.map(\.symbol)).count == SettingsTab.allCases.count)
    }

    @Test func theMachineTagsSayControlPlaneNodeAndThisMac() {
        let hub = machineSummary("studio", controlPlane: true, here: true)
        #expect(MachineTag.tags(hub, remote: false) == [.controlPlane, .thisMac])
        // Shown from a paired Mac: the Studio is the one connected to, not
        // this Mac.
        #expect(MachineTag.tags(hub, remote: true) == [.controlPlane, .connected])
        #expect(MachineTag.tags(machineSummary("air"), remote: false) == [.node])
    }
}
