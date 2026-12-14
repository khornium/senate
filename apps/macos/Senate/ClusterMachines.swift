import AppKit
import SenateCore
import SwiftUI

/// The control plane's machines (multi-machine): which one a session runs
/// on, whether that is this physical Mac, and what to show for it.
///
/// Two ideas of "local" meet here. `MachineSummary.isLocal` is the control
/// plane (the hub, a Mac Studio, say). `MachineSummary.isHere` is the
/// machine of the daemon this app talks to: the hub itself, or a MacBook
/// running `senated --node` whose daemon lists the hub's sessions too. And
/// while the app shows a paired Mac (`isRemote`), no session is on this one.
extension AppModel {
    /// The machine of the daemon the app talks to, when known.
    var hereMachineName: String? { clusterMachines.first(where: \.isHere)?.name }

    /// More than one machine runs sessions for this control plane.
    var hasMultipleMachines: Bool { clusterMachines.count > 1 }

    /// The machine `session` runs on, by name: its own, else the daemon's
    /// (nil when not known yet).
    func machineName(of session: SessionLine) -> String? {
        session.machine ?? hereMachineName
    }

    /// The session runs on this physical Mac, so its paths are this Mac's:
    /// never while a paired Mac is shown, else when it runs beside the
    /// daemon the app talks to.
    func isSessionOnThisMac(_ session: SessionLine) -> Bool {
        Self.isOnThisMac(machine: session.machine, here: hereMachineName, remote: isRemote)
    }

    nonisolated static func isOnThisMac(machine: String?, here: String?, remote: Bool) -> Bool {
        guard !remote else { return false }
        guard let machine else { return true }
        return machine == here
    }

    /// The machine a session's badge names; nil when there is nothing to
    /// tell apart (one machine, and the session on it).
    func machineBadge(for session: SessionLine) -> MachineBadgeInfo? {
        let elsewhere = session.machine != nil && session.machine != hereMachineName
        guard hasMultipleMachines || elsewhere, let name = machineName(of: session) else { return nil }
        let summary = clusterMachines.first { $0.name == name }
        return MachineBadgeInfo(
            name: name,
            controlPlane: summary?.isLocal ?? false,
            hardware: summary?.hardware,
            online: summary?.online ?? true,
            here: isSessionOnThisMac(session)
        )
    }

    /// Where a `file:` link or a directory of `session` is: on this Mac
    /// (nil), or the machine it names, for the note that the path was
    /// copied rather than opened.
    func remoteMachine(of session: SessionLine?) -> String? {
        guard let session else { return isRemote ? machineName : nil }
        guard !isSessionOnThisMac(session) else { return nil }
        return session.machine ?? remote?.name ?? machineName
    }
}

/// What a session's machine badge shows.
struct MachineBadgeInfo: Equatable {
    let name: String
    /// The control plane (drawn as a desktop); a compute node is a laptop.
    let controlPlane: Bool
    /// Its kind of Mac (`MachineSummary.hardware`), when it says.
    var hardware: String? = nil
    let online: Bool
    /// It runs on this physical Mac.
    let here: Bool

    var symbol: String { MachineSymbol.of(hardware: hardware, controlPlane: controlPlane) }
}

enum MachineSymbol {
    /// The Mac as it is (`MachineSummary.hardware`: `macstudio`, `macmini`,
    /// `macpro`, `imac`, `macbook`); when it does not say (an older Senate,
    /// not a Mac), the control plane is drawn as a desktop and a compute
    /// node as a laptop.
    static func of(hardware: String? = nil, controlPlane: Bool) -> String {
        switch hardware {
        case "macstudio": "macstudio"
        case "macmini": "macmini"
        case "macpro": "macpro.gen3"
        case "imac": "desktopcomputer"
        case "macbook": "laptopcomputer"
        default: controlPlane ? "desktopcomputer" : "laptopcomputer"
        }
    }
}

/// A machine as a small pill: its symbol and name, quiet unless the
/// machine is offline.
struct MachinePill: View {
    let info: MachineBadgeInfo
    /// In a row of the sidebar (smaller), or a header.
    var compact = false

    var body: some View {
        HStack(spacing: 3) {
            Image(systemName: info.symbol)
                .imageScale(.small)
            Text(verbatim: info.name)
                .lineLimit(1)
                .truncationMode(.middle)
        }
        .font(compact ? .system(size: 10, weight: .medium) : Theme.Fonts.chip)
        .foregroundStyle(info.online ? AnyShapeStyle(.secondary) : AnyShapeStyle(Theme.attention))
        .padding(.horizontal, compact ? 5 : 6)
        .padding(.vertical, compact ? 1 : 2)
        .background(.quaternary.opacity(0.6), in: Capsule())
        .fixedSize()
        .help(help)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(help)
    }

    private var help: String {
        info.online ? L("machines.on", info.name) : L("machines.on_offline", info.name)
    }
}

/// A path of a session on another machine: copied, with a note naming it.
@MainActor func copyPathOnMachine(_ path: String, machine: String, store: CoreStore?) {
    NSPasteboard.general.clearContents()
    NSPasteboard.general.setString(path, forType: .string)
    store?.showToast(L("remote.copied_path_on", machine, path), kind: .info)
}
