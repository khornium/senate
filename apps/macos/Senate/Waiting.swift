import Foundation
import SenateCore

/// One thing waiting on the person: a permission prompt in a hosted
/// terminal, a Codex approval request, a thread that waits on them (asked,
/// escalated or said to them), or an item put to the Speaker their agent
/// holds. The home view, the sidebar and the menu bar list the same items
/// in the same order.
struct Waiting: Identifiable {
    enum Kind {
        case prompt(HostedSession)
        case approval(ApprovalRequest)
        case thread(InboxThread)
        case docket(DocketEntry)
    }

    let kind: Kind
    /// The committee it is on; its mentions are named for it. A Codex
    /// approval is on its thread's committee, when that is known.
    let committee: String?
    /// Who asks, as a mention: the agent at the prompt or the approval,
    /// who escalated or asked, who put it to the Speaker.
    let asker: String?

    init(kind: Kind, committee: String? = nil, asker: String? = nil) {
        self.kind = kind
        switch kind {
        case let .prompt(session):
            self.committee = session.committee
            self.asker = session.mention
        case .approval:
            self.committee = committee
            self.asker = asker
        case let .thread(thread):
            self.committee = thread.committee
            self.asker = thread.asker
        case let .docket(entry):
            self.committee = entry.committee
            self.asker = entry.by
        }
    }

    var id: String {
        switch kind {
        case let .prompt(session): "prompt:\(session.label)"
        case let .approval(approval): "approval:\(approval.id)"
        case let .thread(thread): "thread:\(thread.key)"
        case let .docket(entry): "docket:\(entry.id)"
        }
    }

    /// Since when it has waited.
    var since: Date {
        switch kind {
        case let .prompt(session): session.promptSince ?? .now
        case let .approval(approval): approval.receivedAt
        case let .thread(thread): thread.since
        case let .docket(entry): entry.since
        }
    }

    var symbol: String {
        switch kind {
        case .prompt: "hand.raised"
        case .approval: "checkmark.shield"
        case let .thread(thread): thread.escalated ? "arrow.up.forward.circle" : "text.bubble"
        case .docket: "tray"
        }
    }

    /// What it is, in one line, as written (mentions still bracketed).
    var title: String {
        switch kind {
        case let .prompt(session): L("waiting.prompt", session.mention)
        case let .approval(approval): approval.summary
        case let .thread(thread): thread.title
        case let .docket(entry): firstLine(entry.body)
        }
    }

    /// What it asks, or what was last said in it, after who says it.
    var detail: String {
        switch kind {
        case let .prompt(session):
            return session.promptTool ?? L("waiting.prompt_detail")
        case let .approval(approval):
            return approval.command ?? approval.cwd ?? words(approval.kind)
        case let .thread(thread):
            let line = thread.newsLine ?? thread.kindLabel
            return "\(thread.asker): \(line)"
        case let .docket(entry):
            return entry.why
        }
    }

    /// What kind of thing it is, in a word: `request`, `escalated`, `to the Speaker`.
    var kindLabel: String? {
        switch kind {
        case .prompt, .approval: nil
        case let .thread(thread): thread.escalated ? L("inbox.escalated") : thread.kindLabel
        case .docket: L("waiting.to_speaker")
        }
    }

    /// It holds an agent at a permission, rather than being a thread.
    var isPermission: Bool {
        switch kind {
        case .prompt, .approval: true
        case .thread, .docket: false
        }
    }

    /// A thread with news you have not read.
    var unread: Bool {
        if case let .thread(thread) = kind { return thread.unread }
        return false
    }
}

/// The first line of a text.
func firstLine(_ text: String) -> String {
    text.split(whereSeparator: \.isNewline).first.map(String.init) ?? ""
}

/// The waiting items of one committee.
struct CommitteeWaiting: Identifiable {
    let committee: String
    let items: [Waiting]
    var id: String { committee }
}

extension AppModel {
    /// The hosted terminals with a permission prompt waiting.
    var prompts: [HostedSession] {
        state.sessions.filter { $0.promptSince != nil }
    }

    /// Threads that wait on the person, not on their agents.
    var personThreads: [InboxThread] {
        state.inbox.filter(\.forPerson)
    }

    /// The Inbox: threads that wait on the person for a reply, not for a
    /// yes or a no.
    var inboxThreads: [InboxThread] {
        state.inbox.filter { $0.forPerson && !$0.toDecide }
    }

    /// What the Speaker's desk puts to the person: escalations, and requests
    /// and decisions waiting on them. Listed among the approvals.
    var deskThreads: [InboxThread] {
        state.inbox.filter { $0.forPerson && $0.toDecide }
    }

    /// Everything waiting for a yes or a no: the Approvals badge.
    var approvalsCount: Int {
        prompts.count + state.approvals.count + deskThreads.count + docketEntries.count
    }

    /// Threads their agents are still working on: listed apart, not counted.
    var agentThreads: [InboxThread] {
        state.inbox.filter { !$0.forPerson }
    }

    /// What awaits the Speaker the person's agent holds, every Senate.
    var docketEntries: [DocketEntry] {
        state.docket.flatMap(\.committees).flatMap(\.items)
    }

    /// How many things wait on the person: the number beside the menu bar
    /// icon, and the length of `waiting`.
    var waitingCount: Int {
        prompts.count + state.approvals.count + personThreads.count + docketEntries.count
    }

    /// Everything waiting on the person, the most pressing first: what
    /// holds an agent at a permission, then each committee's threads and
    /// items for the Speaker.
    var waiting: [Waiting] {
        permissionsWaiting + waitingByCommittee.flatMap(\.items)
    }

    /// The threads and docket items waiting on the person, by committee:
    /// the committee that has waited longest first, each oldest first.
    var waitingByCommittee: [CommitteeWaiting] {
        let items = personThreads.map { Waiting(kind: .thread($0)) }
            + docketEntries.map { Waiting(kind: .docket($0)) }
        let groups = Dictionary(grouping: items) { $0.committee ?? "" }
        return groups
            .map { CommitteeWaiting(committee: $0.key, items: $0.value.sorted { $0.since < $1.since }) }
            .sorted { ($0.items.first?.since ?? .now, $0.committee) < ($1.items.first?.since ?? .now, $1.committee) }
    }

    /// The prompts and approvals of `waiting`.
    var permissionsWaiting: [Waiting] {
        let prompts = prompts
            .sorted { ($0.promptSince ?? .now) < ($1.promptSince ?? .now) }
            .map { Waiting(kind: .prompt($0)) }
        let approvals = state.approvals
            .sorted { $0.receivedAt < $1.receivedAt }
            .map { approval in
                let codex = state.codex.first { $0.thread == approval.thread }
                return Waiting(
                    kind: .approval(approval),
                    committee: codex?.committee,
                    asker: codex.map { "[senator::\($0.agent)]" }
                )
            }
        return prompts + approvals
    }

    /// The number of items that need attention in each section.
    func count(_ section: CoreStore.Section) -> Int {
        switch section {
        case .inbox: Int(state.inboxFeed.counts.needsMe)
        case .commissions: state.commissions.filter { $0.bucket != "in_progress" }.count
        case .conferences: state.conferences.count(where: \.isActive)
        case .approvals: approvalsCount
        case .senates, .history: 0
        }
    }

    /// Where a waiting item is answered: a prompt on its session's page, a
    /// thread itself, an approval or an item for the Speaker among the
    /// approvals.
    func destination(_ item: Waiting) -> CoreStore.Place {
        switch item.kind {
        case let .prompt(session): .session(session.sessionId)
        case .approval: .section(.approvals)
        case let .docket(entry): .desk(entry)
        case let .thread(thread): .thread(thread.key)
        }
    }
}

/// What waits, as every window reads it from the app's model.
extension CoreStore {
    var prompts: [HostedSession] { app.prompts }
    var personThreads: [InboxThread] { app.personThreads }
    var inboxThreads: [InboxThread] { app.inboxThreads }
    var deskThreads: [InboxThread] { app.deskThreads }
    var approvalsCount: Int { app.approvalsCount }
    var agentThreads: [InboxThread] { app.agentThreads }
    var docketEntries: [DocketEntry] { app.docketEntries }
    var waitingCount: Int { app.waitingCount }
    var waiting: [Waiting] { app.waiting }
    var waitingByCommittee: [CommitteeWaiting] { app.waitingByCommittee }
    var permissionsWaiting: [Waiting] { app.permissionsWaiting }
    func count(_ section: Section) -> Int { app.count(section) }
    func waitingMenu(now: Date = .now) -> WaitingMenu { app.waitingMenu(now: now) }

    /// Open the window on what waits: a prompt on its session's page, a
    /// thread itself, an approval or an item for the Speaker among the
    /// approvals.
    func open(_ item: Waiting) {
        place = destination(item)
        showWindow()
    }

    /// Where a waiting item is answered: a prompt on its session's page, a
    /// thread itself, an approval or an item for the Speaker among the
    /// approvals.
    func destination(_ item: Waiting) -> Place { app.destination(item) }
}

/// The menu bar's menu: one line saying how much waits, and the first few
/// items. Nothing else about Senate is in the menu.
struct WaitingMenu: Equatable {
    struct Row: Identifiable, Equatable {
        let item: Waiting
        /// What it is, with mentions as names.
        let title: String
        /// What it asks or where it is, who, and for how long.
        let subtitle: String
        /// SF Symbol identifying the item's kind in the menu bar sheet.
        let symbol: String

        var id: String { item.id }

        static func == (lhs: Row, rhs: Row) -> Bool {
            lhs.id == rhs.id && lhs.title == rhs.title && lhs.subtitle == rhs.subtitle && lhs.symbol == rhs.symbol
        }
    }

    /// How many items the menu lists before "Show All…".
    static let limit = 5

    /// `3 waiting on you`, `5+ waiting on you`, `Nothing waiting on you`, `Offline`.
    let header: String
    let rows: [Row]
    /// Everything that waits, when the menu shows only the first of it.
    let total: Int

    var truncated: Bool { rows.count < total }

    /// Once truncated (> limit), changes to `total` alone do not alter the
    /// rendered menu, so SwiftUI does not rebuild an open NSMenu while items
    /// keep arriving in the background.
    static func == (lhs: WaitingMenu, rhs: WaitingMenu) -> Bool {
        lhs.header == rhs.header && lhs.truncated == rhs.truncated && lhs.rows == rhs.rows
    }
}

extension AppModel {
    /// What the menu bar's menu shows now.
    func waitingMenu(now: Date = .now) -> WaitingMenu {
        if setupError != nil {
            return WaitingMenu(header: L("setup.title"), rows: [], total: 0)
        }
        guard state.online else {
            return WaitingMenu(header: L("menu.offline_short"), rows: [], total: 0)
        }
        let total = waitingCount
        guard total > 0 else {
            return WaitingMenu(header: L("menu.clear"), rows: [], total: 0)
        }
        let rows = waiting.prefix(WaitingMenu.limit).map { item in
            WaitingMenu.Row(
                item: item,
                title: Self.short(Mentions.shared.plain(item.title, committee: item.committee), 64),
                subtitle: Self.menuSubtitle(item, now: now),
                symbol: Self.menuSymbol(item)
            )
        }
        let header = total > WaitingMenu.limit
            ? L("menu.waiting_many", Int64(WaitingMenu.limit))
            : L("menu.waiting", Int64(total))
        return WaitingMenu(header: header, rows: rows, total: total)
    }

    private static func menuSymbol(_ item: Waiting) -> String {
        switch item.kind {
        case .prompt: "hand.raised"
        case .approval: "checkmark.shield"
        case .docket: "arrow.up.right.circle"
        case .thread: "bubble.left.and.bubble.right"
        }
    }

    private static func menuSubtitle(_ item: Waiting, now: Date) -> String {
        var parts: [String] = []
        switch item.kind {
        case let .prompt(session):
            if let tool = session.promptTool { parts.append(short(tool, 48)) }
            if let committee = session.committee { parts.append(committee) }
        case let .approval(approval):
            if let command = approval.command { parts.append(short(command, 48)) }
            if let asker = item.asker { parts.append(Mentions.shared.plain(asker, committee: item.committee)) }
        case let .thread(thread):
            parts.append(thread.committee)
            parts.append(Mentions.shared.plain(thread.asker, committee: thread.committee))
        case let .docket(entry):
            parts.append(entry.committee)
            parts.append(Mentions.shared.plain(entry.by, committee: entry.committee))
        }
        parts.append(Ago.text(item.since, now: now))
        return parts.joined(separator: " · ")
    }

    /// One line, no longer than `limit` characters: a menu grows as wide as
    /// its longest item.
    private static func short(_ text: String, _ limit: Int) -> String {
        let line = text.split(whereSeparator: \.isNewline).first.map(String.init) ?? ""
        return line.count > limit ? line.prefix(limit - 1) + "…" : line
    }
}

/// What the inspector's *Needs You* is scoped to: the committee (and the
/// senator) the centre shows. A global page (Inbox, History, the
/// Secretary) has no scope, and shows everything.
struct NeedsYouScope: Equatable {
    var committee: String?
    /// The senator the shown session speaks as, as a mention.
    var senator: String?
    /// The shown session, whose own prompt belongs to it.
    var sessionId: String?

    /// Whether an item waits in this scope: on its committee (or targeted
    /// to it across committees), asked by or addressed to its senator, or at
    /// its session's prompt.
    func contains(_ item: Waiting) -> Bool {
        if let committee {
            if item.committee == committee { return true }
            if case let .docket(entry) = item.kind, entry.targetCommittee == committee { return true }
        }
        if let senator {
            if item.asker == senator { return true }
            if case let .docket(entry) = item.kind {
                if entry.targetSenator == senator || entry.agents.contains(senator) { return true }
            }
        }
        if let sessionId, case let .prompt(session) = item.kind, session.sessionId == sessionId { return true }
        return false
    }

    /// The scope of a place: a session (its committee and senator), a
    /// committee, its threads, or a thread in it. Nil elsewhere.
    @MainActor static func of(_ place: CoreStore.Place, in store: CoreStore) -> NeedsYouScope? {
        switch place {
        case let .session(id):
            guard let s = store.session(id) else { return nil }
            return NeedsYouScope(committee: s.committee, senator: s.mention, sessionId: s.sessionId)
        case let .committee(name), let .threads(name):
            return name.isEmpty ? nil : NeedsYouScope(committee: name)
        case let .thread(key):
            guard let colon = key.lastIndex(of: ":") else { return nil }
            let committee = String(key[..<colon])
            return committee.isEmpty ? nil : NeedsYouScope(committee: committee)
        case let .desk(entry):
            return NeedsYouScope(committee: entry.committee)
        case let .proposal(committee, _):
            return NeedsYouScope(committee: committee)
        default:
            return nil
        }
    }
}

/// What *Needs You* lists: the items in scope, or everything on a global
/// page.
struct NeedsYouList {
    let permissions: [Waiting]
    let others: [Waiting]

    var isEmpty: Bool { permissions.isEmpty && others.isEmpty }

    init(permissions: [Waiting], others: [Waiting], scope: NeedsYouScope?) {
        guard let scope else {
            self.permissions = permissions
            self.others = others
            return
        }
        self.permissions = permissions.filter(scope.contains)
        self.others = others.filter(scope.contains)
    }
}

extension CoreStore {
    /// *Needs You* for the place shown, scoped to it.
    func needsYou() -> NeedsYouList {
        NeedsYouList(
            permissions: permissionsWaiting,
            others: waitingByCommittee.flatMap(\.items),
            scope: NeedsYouScope.of(place, in: self)
        )
    }
}
