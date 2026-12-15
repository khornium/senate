import Foundation
import Testing
@testable import Senate
import SenateCore

/// Updating from the app through the core: the daemon's status and policy,
/// the person confirming a raised policy, installing on this machine and
/// on the compute nodes that opted in, and the words Settings uses.
@MainActor
@Suite struct UpdateTests {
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

    /// An updater that checked just now: opting it in fetches nothing.
    func updater() -> AppUpdater {
        defaults.set(Date(), forKey: AppUpdater.lastCheckKey)
        return AppUpdater(current: "0.37.2", defaults: defaults)
    }

    /// The app online, its first reads done.
    func goOnline(_ app: AppModel) async throws {
        core.push(online())
        for _ in 0..<400 where !(app.state.online && app.updateStatus != nil) {
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(app.state.online)
    }

    @Test func theStatusIsReadOnceOnlineAndOptsInOnlyByTheConfirmedPolicy() async throws {
        let app = app()
        let updater = updater()
        try await goOnline(app)
        #expect(core.calls.contains("updateStatus"), "read on connecting")
        await app.refreshUpdateStatus(updater: updater)
        let status = try #require(app.updateStatus)
        #expect(status.currentVersion == "0.37.2")
        #expect(status.policy.pendingConfirmation == updateConfig("auto", remote: true))
        // The file asks for auto, but nobody confirmed it: still off here.
        #expect(updater.daemonMode == "off")
        #expect(!updater.optedIn)
        app.restart()
        #expect(app.updateStatus == nil)
    }

    @Test func confirmingThePolicyPutsItInForce() async throws {
        let app = app()
        let updater = updater()
        try await goOnline(app)
        await app.refreshUpdateStatus(updater: updater)
        #expect(await app.confirmUpdatePolicy(updater: updater))
        #expect(core.calls.contains("confirmUpdatePolicy false"), "this Mac: the daemon asks the person itself")
        let status = try #require(app.updateStatus)
        #expect(status.policy.pendingConfirmation == nil)
        #expect(status.policy.effective == updateConfig("auto", remote: true))
        #expect(updater.daemonMode == "auto")
        #expect(updater.optedIn)
        updater.stopPeriodicChecks()
    }

    @Test func applyingInstallsHereThenOnTheNodesAndRestarts() async throws {
        let app = app()
        try await goOnline(app)
        #expect(await app.applyUpdate(machines: ["air"]))
        #expect(core.applied.count == 1)
        let call = try #require(core.applied.first)
        #expect(call.version == nil)
        #expect(call.restart)
        #expect(call.machines == ["air"])
        #expect(!call.userVerified)
        #expect(app.updateApplied?.version == "0.38.0")
        #expect(app.updateApplied?.notes == ["air: requested"])
        #expect(app.updateStatus?.phase == "swapped")
        let swapped = try #require(app.updateStatus)
        #expect(swapped.restartPending)
        #expect(UpdateText.phase(swapped) == L("update.phase_swapped", "0.38.0"))
    }

    @Test func aRefusedUpdateSaysWhatTheDaemonSaid() async throws {
        let app = app()
        let store = CoreStore(app: app)
        try await goOnline(app)
        core.failNext = CoreError.Failed(message: "not signed with Senate's Developer ID")
        #expect(!(await app.applyUpdate(report: store)))
        #expect(store.actionError == "not signed with Senate's Developer ID")
    }

    @Test func onlyReachedOptedInNodesThatAreBehindAreUpdated() {
        let machines = [
            machineSummary("studio", controlPlane: true, here: true, version: "0.38.0"),
            machineSummary("air", version: "0.37.2", updateCapable: true),
            machineSummary("mini", version: "0.38.0", updateCapable: true, updateAvailable: "0.38.1"),
            machineSummary("pro", version: "0.37.0", updateCapable: false),
            machineSummary("old", online: false, version: "0.36.0", updateCapable: true),
            machineSummary("busy", version: "0.37.2", updateCapable: true, updatePhase: "swapped"),
            machineSummary("same", version: "0.38.0", updateCapable: true),
        ]
        #expect(FleetUpdate.hereIsControlPlane(machines))
        #expect(FleetUpdate.targets(machines) == ["air", "mini"])
        // The app talks to a node: it does not update the fleet.
        let onANode = [machineSummary("studio", controlPlane: true), machineSummary("air", here: true)]
        #expect(!FleetUpdate.hereIsControlPlane(onANode))
    }

    @Test func settingsNameThePolicyAndEachMachinesUpdate() {
        #expect(UpdateText.mode("off") == L("update.mode_off"))
        #expect(UpdateText.mode("notify") == L("update.mode_notify"))
        #expect(UpdateText.mode("auto") == L("update.mode_auto"))
        #expect(UpdateText.policy(updateConfig("notify")) == L("update.policy_remote_off", L("update.mode_notify")))
        #expect(UpdateText.policy(updateConfig("auto", remote: true)) == L("update.policy_remote_on", L("update.mode_auto")))
        #expect(UpdateText.machineChip(machineSummary("air", updateAvailable: "0.38.0")) == L("update.machine_available", "0.38.0"))
        #expect(UpdateText.machineChip(machineSummary("air", updatePhase: "failed")) == L("update.machine_failed"))
        #expect(UpdateText.machineChip(machineSummary("air")) == nil)
        var failed = fakeUpdateStatus()
        failed.phase = "failed"
        failed.phaseError = "checksum mismatch"
        #expect(UpdateText.phase(failed) == L("update.phase_failed", "0.38.0", "checksum mismatch"))
        #expect(UpdateText.phase(fakeUpdateStatus()) == nil)
    }
}
