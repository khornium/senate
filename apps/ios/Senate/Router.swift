import Foundation
import Observation

/// Where the app is: the 3-tab section shown (`Inbox`, `Secretary`, `Committees`),
/// what is open in it, and pairing links. Opened from a `senate://` link
/// (a pairing QR code, a notification) as well as by taps.
@Observable
final class Router {
    enum Section: String, CaseIterable, Identifiable, Hashable {
        case inbox, secretary, committees

        var id: String { rawValue }
    }

    /// The Inbox's filter pills, as the core's `InboxFilter` (inbox.rs).
    enum InboxFilter: String, CaseIterable, Identifiable, Hashable {
        case all, needsMe, sent, gates

        var id: String { rawValue }
    }

    /// A thread opened from anywhere.
    struct ThreadRef: Hashable {
        let committee: String
        let root: UInt64
    }

    /// A Speaker docket item opened from Inbox.
    struct DeskRef: Hashable {
        let committee: String
        let seq: UInt64
    }

    /// A proposal opened from Inbox or a committee's governance, read
    /// whole before a vote.
    struct ProposalRef: Hashable {
        let committee: String
        let root: UInt64
    }

    /// A committee opened from Committees or sidebar.
    struct CommitteeRef: Hashable {
        let name: String
    }

    /// A conference opened from Committees or sidebar.
    struct ConferenceRef: Hashable {
        let id: String
    }

    var section: Section = .inbox
    var inboxFilter: InboxFilter = .all
    var thread: ThreadRef?
    var deskItem: DeskRef?
    var session: String?
    var committee: CommitteeRef?
    var conference: ConferenceRef?
    /// The session's terminal to open with it (`?terminal=watch|attach`).
    var terminal: TerminalMode?
    /// A pairing code from a scanned link, waiting for the pairing sheet.
    var pairingCode: String?
    var pairing = false
    /// Pair with `pairingCode` without waiting for a tap (a live check).
    var autoPair = false
    /// Presents the top-bar Account / Machines / Settings sheet.
    var showingAccount = false

    /// `senate://pair?code=…`, `senate://thread/<committee>/<root>`,
    /// `senate://session/<id>`, `senate://committee/<name>`,
    /// `senate://conference/<id>`, `senate://<section>`.
    func open(_ url: URL) {
        guard url.scheme?.lowercased() == "senate" else { return }
        let parts = url.pathComponents.filter { $0 != "/" }
        switch url.host?.lowercased() {
        case "pair":
            pairingCode = url.absoluteString
            pairing = true
        case "thread":
            guard parts.count == 2, let root = UInt64(parts[1]) else { return }
            section = .inbox
            thread = ThreadRef(committee: parts[0], root: root)
        case "session":
            guard let id = parts.first else { return }
            section = .committees
            session = id
            terminal = URLComponents(url: url, resolvingAgainstBaseURL: false)?
                .queryItems?.first { $0.name == "terminal" }?.value.flatMap(TerminalMode.init(rawValue:))
        case "committee":
            guard let name = parts.first else { return }
            section = .committees
            committee = CommitteeRef(name: name)
        case "conference":
            guard let id = parts.first else { return }
            section = .committees
            conference = ConferenceRef(id: id)
        case "inbox":
            section = .inbox
            inboxFilter = .all
        case "approvals", "gates":
            section = .inbox
            inboxFilter = .gates
        case "docket", "needs-me":
            section = .inbox
            inboxFilter = .needsMe
        case "commissions", "sent":
            section = .inbox
            inboxFilter = .sent
        case "secretary":
            section = .secretary
        case "committees", "conferences", "sessions":
            section = .committees
        case "machines":
            showingAccount = true
        default:
            return
        }
    }
}
