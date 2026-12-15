import SenateCore
import SwiftUI

/// Settings → General → Updates: this app's own release checks (off until
/// the person turns them on), and the daemon's side: its version, its
/// `[update]` policy as in force (a raise waits for the person, shown with
/// Confirm Policy…), the app and daemon out of step on an install the app
/// does not sync, and where an update stands.
struct UpdatesSection: View {
    let app: AppModel
    var updater: AppUpdater = .shared
    var managed: ManagedDaemon = .forApp()
    @AppStorage(AppUpdater.autoCheckKey) private var autoCheckUpdates = false

    var body: some View {
        Section {
            Toggle(isOn: $autoCheckUpdates) {
                Text(verbatim: L("settings.updates_auto"))
                Text(verbatim: L("settings.updates_auto_help"))
            }
            .accessibilityIdentifier("settings-updates-auto")
            LabeledContent(L("settings.updates_version")) {
                HStack {
                    Text(verbatim: updater.current).foregroundStyle(.secondary)
                    if case let .available(release) = updater.phase {
                        Text(verbatim: L("settings.updates_available", release.version))
                            .foregroundStyle(Theme.primary)
                    }
                }
            }
            if let status = app.updateStatus {
                daemon(status)
            }
            HStack {
                Spacer()
                Button(L("update.check")) { Task { await updater.check(manual: true) } }
                    .disabled(updater.busy)
                    .accessibilityIdentifier("settings-check-updates")
            }
        } header: {
            Text(verbatim: L("settings.updates"))
        } footer: {
            Text(verbatim: L("settings.updates_footer"))
        }
    }

    @ViewBuilder private func daemon(_ status: UpdateStatusView) -> some View {
        LabeledContent(L(app.isRemote ? "update.daemon_version_remote" : "update.daemon_version")) {
            HStack {
                Text(verbatim: status.currentVersion).foregroundStyle(.secondary)
                if status.updateAvailable, let latest = status.latestVersion {
                    Text(verbatim: L("settings.updates_available", latest))
                        .foregroundStyle(Theme.primary)
                }
            }
        }
        LabeledContent(L("update.policy")) {
            Text(verbatim: UpdateText.policy(status.policy.effective))
                .foregroundStyle(.secondary)
                .accessibilityIdentifier("settings-update-policy")
        }
        if let detail = status.policy.clampDetail {
            note(detail)
        }
        if let error = status.policy.configError {
            warning(L("update.policy_error", error))
        }
        if let pending = status.policy.pendingConfirmation {
            banner(L("update.policy_pending", UpdateText.policy(pending), UpdateText.policy(status.policy.effective))) {
                Button(L("update.policy_confirm")) { Task { await app.confirmUpdatePolicy() } }
                    .disabled(app.updating)
                    .accessibilityIdentifier("settings-update-confirm-policy")
            }
        }
        switch app.updateDrift(managed) {
        case let .daemonBehind(appVersion, daemonVersion):
            banner(L("update.drift_daemon_behind", daemonVersion, appVersion)) {
                Button(L("update.drift_update_daemon", appVersion)) {
                    Task { await app.applyUpdate(version: appVersion) }
                }
                .disabled(app.updating)
                .accessibilityIdentifier("settings-update-daemon")
            }
        case let .appBehind(appVersion, daemonVersion):
            banner(L("update.drift_app_behind", appVersion, daemonVersion)) {
                Button(L("update.check")) { Task { await updater.check(manual: true) } }
                    .disabled(updater.busy)
            }
        case nil:
            if status.updateAvailable, let latest = status.latestVersion, !status.restartPending {
                HStack {
                    Spacer()
                    Button(L("update.daemon_install", latest)) { Task { await app.applyUpdate(version: latest) } }
                        .disabled(app.updating)
                        .accessibilityIdentifier("settings-update-daemon-install")
                }
            }
        }
        if let phase = UpdateText.phase(status) {
            note(phase)
        }
        if app.updating {
            HStack(spacing: Theme.Space.s) {
                ProgressView().controlSize(.small)
                Text(verbatim: L("update.daemon_installing")).font(.callout).foregroundStyle(.secondary)
            }
        } else if let applied = app.updateApplied {
            ForEach(Array(applied.notes.enumerated()), id: \.offset) { _, line in note(line) }
        }
    }

    private func note(_ text: String) -> some View {
        Text(verbatim: text)
            .font(.callout)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
            .textSelection(.enabled)
    }

    private func warning(_ text: String) -> some View {
        Label(text, systemImage: "exclamationmark.triangle")
            .font(.callout)
            .foregroundStyle(Theme.attention)
            .fixedSize(horizontal: false, vertical: true)
            .textSelection(.enabled)
    }

    private func banner<B: View>(_ text: String, @ViewBuilder action: () -> B) -> some View {
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            Label(text, systemImage: "exclamationmark.shield")
                .font(.callout)
                .foregroundStyle(Theme.attention)
                .fixedSize(horizontal: false, vertical: true)
            HStack {
                Spacer()
                action()
            }
        }
        .padding(.vertical, 2)
    }
}

/// The words for an update policy and where an update stands.
enum UpdateText {
    /// `off`, `notify` or `auto`, as Settings names it.
    static func mode(_ mode: String) -> String {
        switch mode {
        case "notify": L("update.mode_notify")
        case "auto": L("update.mode_auto")
        default: L("update.mode_off")
        }
    }

    /// The mode, and whether the control plane may update the machine.
    static func policy(_ config: UpdateConfigView) -> String {
        L(config.remote ? "update.policy_remote_on" : "update.policy_remote_off", mode(config.mode))
    }

    /// What the daemon's update phase means for the person; nil when there
    /// is nothing to say.
    static func phase(_ status: UpdateStatusView) -> String? {
        if let staged = status.stagedAppPath, !staged.isEmpty {
            return L("update.phase_app_staged", status.phaseVersion ?? "")
        }
        switch status.phase {
        case "staged": return L("update.phase_staged", status.phaseVersion ?? "")
        case "swapped": return L("update.phase_swapped", status.phaseVersion ?? "")
        case "failed": return L("update.phase_failed", status.phaseVersion ?? "", status.phaseError ?? "")
        default: return nil
        }
    }

    /// A machine's update, as its row's chip: a release it knows of, or
    /// where its update stands.
    static func machineChip(_ machine: MachineSummary) -> String? {
        switch machine.updatePhase {
        case "staged", "swapped": return L("update.machine_installing")
        case "failed": return L("update.machine_failed")
        default: break
        }
        if let available = machine.updateAvailable { return L("update.machine_available", available) }
        return nil
    }
}

/// Which machines of the control plane an update goes to.
enum FleetUpdate {
    /// The daemon the app talks to is the control plane: only it updates
    /// its compute nodes.
    static func hereIsControlPlane(_ machines: [MachineSummary]) -> Bool {
        machines.contains { $0.isLocal && $0.isHere }
    }

    /// A compute node an update may be sent to now: reached, opted in on
    /// its own Mac (`[update] remote`, confirmed there), and behind: a newer
    /// release it knows of, or older than the control plane.
    static func canUpdate(_ machine: MachineSummary, controlPlaneVersion: String?) -> Bool {
        guard !machine.isLocal, machine.online, machine.updateCapable else { return false }
        if machine.updatePhase == "staged" || machine.updatePhase == "swapped" { return false }
        if machine.updateAvailable != nil { return true }
        guard let controlPlaneVersion, !machine.version.isEmpty else { return false }
        return AppUpdater.isNewer(controlPlaneVersion, than: machine.version)
    }

    /// Every compute node "Update All Opted-In Machines" sends the update
    /// to, in the control plane's order.
    static func targets(_ machines: [MachineSummary]) -> [String] {
        let controlPlane = machines.first(where: \.isLocal)?.version
        return machines.filter { canUpdate($0, controlPlaneVersion: controlPlane) }.map(\.name)
    }
}
