import Foundation
import SenateCore

// The Secretary's control of the app (design §4, §6).
//
// Only a request the person addressed to the Secretary is read for app
// control; a note to a senator is sent as written. What a request says is
// read here, on this side, before anything is posted: a clear navigation,
// Inbox filter or inspector change is done at once (and never starts the
// Secretary), a change to the Senate becomes a proposal the person
// confirms, and everything else goes to the Secretary as a question with
// the page it was asked from frozen into it.

// MARK: - The frozen source

/// What a Secretary request is about, frozen when the person submits it:
/// the page, its committee, session, thread or conference, the Inbox's
/// filter and the inspector. Whatever runs later reads this, not the page
/// shown then.
struct SecretaryRequestContext: Equatable {
    let id: UUID
    let senate: String
    let person: String?
    let place: CoreStore.Place
    let committee: String?
    let session: String?
    /// `committee:root`.
    let thread: String?
    let conference: String?
    let inboxFilter: InboxView.Filter
    let inboxCommittee: String?
    let inspectorShown: Bool
    let inspectorTab: InspectorTab
    /// The page in words: `payments · lead`, `payments #184`.
    let detail: String?

    /// The `[ctx: …]` a Secretary prompt carries: the page, the Inbox's
    /// filter when it was the Inbox, and the request's id.
    var line: String {
        var parts: [String] = []
        if let detail { parts.append(detail) }
        if place == .section(.inbox) {
            parts.append(["inbox: \(inboxFilter.rawValue)", inboxCommittee].compactMap { $0 }.joined(separator: " / "))
        }
        parts.append("req \(id.uuidString.prefix(8).lowercased())")
        return parts.joined(separator: " · ")
    }

    /// The prompt as posted to the Secretary.
    func body(_ prompt: String) -> String { "\(prompt)\n\n[ctx: \(line)]" }
}

/// The view state app control changes and Undo restores.
struct ViewSnapshot: Equatable {
    var place: CoreStore.Place
    var inboxFilter: InboxView.Filter
    var inboxCommittee: String?
    var inspectorShown: Bool
    var inspectorTab: InspectorTab
}

// MARK: - Actions

/// Where a navigation goes.
enum SecretaryDestination: Hashable {
    case inbox, history, secretary
    case committee(String)
    case session(id: String, alias: String, committee: String?)
    case thread(committee: String, root: UInt64)
    case conference(id: String, topic: String)

    var place: CoreStore.Place {
        switch self {
        case .inbox: .section(.inbox)
        case .history: .section(.history)
        case .secretary: .secretary
        case let .committee(name): .committee(name)
        case let .session(id, _, _): .session(id)
        case let .thread(committee, root): .thread("\(committee):\(root)")
        case let .conference(id, _): .conference(id)
        }
    }

    /// `payments / lead`, `payments / #184`, `Inbox`.
    var title: String {
        switch self {
        case .inbox: L("tab.inbox")
        case .history: L("tab.history")
        case .secretary: L("sidebar.secretary")
        case let .committee(name): name
        case let .session(_, alias, committee): committee.map { "\($0) / \(alias)" } ?? alias
        case let .thread(committee, root): "\(committee) / #\(root)"
        case let .conference(_, topic): topic
        }
    }
}

/// What a Secretary request asks of the app, typed.
enum SecretaryAppAction: Equatable {
    case navigate(SecretaryDestination)
    /// Idempotent: the same command twice is the same filter.
    case setInboxFilter(InboxView.Filter, committee: String?)
    case setInspector(shown: Bool, tab: InspectorTab?)
    /// A question for the Secretary, posted with its frozen source.
    case query(String)
    /// A change to the Senate: shown, run only once the person confirms.
    case proposeChange(SecretaryProposal)
    /// Several things answer to what was named: the person picks one.
    case choose([SecretaryAppAction])
    /// Named something that is not here.
    case notFound(String)

    /// A choice's button.
    var title: String {
        switch self {
        case let .navigate(destination): destination.title
        case let .proposeChange(proposal): proposal.target
        case let .setInboxFilter(filter, committee): [committee, filter.title].compactMap { $0 }.joined(separator: " / ")
        default: ""
        }
    }
}

/// A change the Secretary proposes: one-shot, bound to the person and
/// Senate it was made for, the objects it names as they were when it was
/// shown, and the request it came from.
struct SecretaryProposal: Identifiable, Equatable {
    /// The session verbs the app shows: Stop (a checkpoint first), Force
    /// Stop (now) and Resume (a paused session at its checkpoint, a stopped
    /// one restored). "Pause" and "restore" are read as Stop and Resume.
    enum SessionVerb: String, Equatable {
        case stop, forceStop, resume

        /// Whether a session in this state can take it.
        func applies(to session: HostedSession) -> Bool {
            switch self {
            case .stop: session.running
            case .forceStop: session.running || session.hibernated
            case .resume: !session.running
            }
        }
    }

    enum Change: Equatable {
        case approval(ApprovalRequest, ApprovalDecision)
        case prompt(HostedSession, ApprovalDecision)
        case session(HostedSession, SessionVerb)
        /// A fixed list, as it was when shown.
        case archive([InboxThread])
    }

    let id = UUID()
    let change: Change
    /// The Senate and person it was made for.
    let identity: String
    let source: SecretaryRequestContext
    /// Shown again because what it names changed since.
    var note: String?
    /// Consumed: its button is spent.
    var confirmed = false

    /// The button: what is done, with its real scope.
    var verb: String {
        switch change {
        case let .approval(_, decision), let .prompt(_, decision):
            decision == .deny ? LFallback("app.proposal.deny", "Deny") : LFallback("app.proposal.allow", "Allow Once")
        case let .session(_, verb):
            switch verb {
            case .stop: LFallback("app.proposal.stop", "Stop Session")
            case .forceStop: LFallback("app.proposal.force_stop", "Force Stop Session")
            case .resume: LFallback("app.proposal.resume", "Resume Session")
            }
        case let .archive(threads):
            LFallback("app.proposal.archive", "Archive %lld Threads", threads.count)
        }
    }

    /// What it acts on, by name.
    var target: String {
        switch change {
        case let .approval(approval, _): approval.command ?? approval.summary
        case let .prompt(session, _): "\(Self.name(session)) · \(session.promptTool ?? "")"
        case let .session(session, _): Self.name(session)
        case let .archive(threads): threads.map { "\($0.committee) / #\($0.root)" }.joined(separator: ", ")
        }
    }

    /// Each object, one line (a batch lists them all).
    var targets: [String] {
        switch change {
        case let .archive(threads): threads.map { "\($0.committee) / #\($0.root) \($0.title)" }
        default: [target]
        }
    }

    var count: Int {
        if case let .archive(threads) = change { return threads.count }
        return 1
    }

    /// What follows from it.
    var impact: String {
        switch change {
        case let .approval(_, decision), let .prompt(_, decision):
            decision == .deny
                ? LFallback("app.impact.deny", "The request is refused; the turn goes on.")
                : LFallback("app.impact.allow", "Runs this once; the next request asks again.")
        case let .session(_, verb):
            switch verb {
            case .stop: LFallback("app.impact.stop", "It leaves a checkpoint, then stops; Resume brings it back.")
            case .forceStop: LFallback("app.impact.force_stop", "It stops now, without a checkpoint; its current task is interrupted.")
            case .resume: LFallback("app.impact.resume", "It continues where it was.")
            }
        case .archive:
            LFallback("app.impact.archive", "They leave the Inbox; their committee keeps them.")
        }
    }

    static func name(_ session: HostedSession) -> String {
        let alias = shortSessionName(displayName: session.displayName, committee: session.committee)
        return session.committee.map { "\($0) / \(alias)" } ?? alias
    }

    /// The same change, re-read: a new one-shot id.
    func refreshed(_ change: Change) -> SecretaryProposal {
        var next = SecretaryProposal(change: change, identity: identity, source: source)
        next.note = LFallback("app.proposal.changed", "Changed since it was proposed: review again.")
        return next
    }
}

/// One line above the task capsules: what app control did.
struct ActionReceipt: Identifiable, Equatable {
    enum Tone: Equatable { case success, info, failure }

    struct Undo: Equatable {
        /// `Undo` for a filter, `Back` for a navigation.
        let label: String
        let before: ViewSnapshot
        /// What it left: Undo applies only while the view is still so (a
        /// change by hand makes it stale).
        let after: ViewSnapshot
    }

    let id = UUID()
    let tone: Tone
    let text: String
    var undo: Undo?
    /// Ambiguous: the person picks one (it stays until they do).
    var choices: [SecretaryAppAction] = []
    var source: SecretaryRequestContext?

    /// It fades on its own unless it asks something.
    var fades: Bool { choices.isEmpty }
}

// MARK: - Reading a request

/// What the app knows by name, for reading a request.
struct SecretaryCatalog {
    struct Session: Equatable {
        let id: String
        let alias: String
        let committee: String?
        let hosted: HostedSession?
    }

    var committees: [String] = []
    var sessions: [Session] = []
    var threads: [InboxThread] = []
    var conferences: [ConferenceSummaryView] = []
    var approvals: [ApprovalRequest] = []
    /// The Secretary's own session: going to it is going to the Secretary.
    var secretarySession: String?
}

/// Reads a request to the Secretary as an app action, when it is plainly
/// one: a verb, the things it names, and nothing else. Anything more is a
/// question for the Secretary (`.query`), so a misreading errs toward
/// asking, never toward acting.
enum SecretaryCommand {
    static func parse(_ text: String, catalog: SecretaryCatalog, context: SecretaryRequestContext,
                      identity: String) -> SecretaryAppAction {
        var scan = Scan(text)
        guard !scan.rest.isEmpty else { return .query(text) }
        let roots = scan.threadRoots()
        let committees = scan.names(catalog.committees)
        let aliases = scan.names(Array(Set(catalog.sessions.map(\.alias))))

        // A change to the Senate: proposed, never done here.
        if let change = changeVerb(&scan) {
            let proposal = propose(change, roots: roots, committees: committees, aliases: aliases, scan: &scan,
                                   catalog: catalog, context: context, identity: identity)
            return scan.clear ? proposal : .query(text)
        }
        if scan.take(["inspector", "检查器"]) {
            let hide = scan.take(["hide", "close", "关闭", "隐藏", "收起"])
            _ = scan.take(["show", "open", "switch to", "switch", "打开", "显示", "切到", "切换到", "切换"])
            let tab = inspectorTab(&scan)
            guard scan.clear, roots.isEmpty, committees.isEmpty, aliases.isEmpty else { return .query(text) }
            return .setInspector(shown: !hide, tab: hide ? nil : tab)
        }
        if scan.take(["filter", "only show", "show only", "just show", "only", "只看", "只显示", "筛选", "过滤"]) {
            let filter = inboxFilter(&scan)
            _ = scan.take(["inbox", "收件箱"])
            guard scan.clear, roots.isEmpty, aliases.isEmpty, committees.count <= 1,
                  filter != nil || !committees.isEmpty else { return .query(text) }
            return .setInboxFilter(filter ?? context.inboxFilter,
                                   committee: committees.first ?? (filter == .all ? nil : context.inboxCommittee))
        }
        if scan.take(["open", "go to", "goto", "switch to", "jump to", "take me to", "show",
                      "打开", "切换到", "切到", "跳到", "转到", "进入", "回到", "去"]) {
            let destination = navigate(&scan, roots: roots, committees: committees, aliases: aliases,
                                       catalog: catalog, context: context)
            return scan.clear ? destination : .query(text)
        }
        return .query(text)
    }

    // MARK: Navigation

    private static func navigate(
        _ scan: inout Scan, roots: [UInt64], committees: [String], aliases: [String],
        catalog: SecretaryCatalog, context: SecretaryRequestContext
    ) -> SecretaryAppAction {
        _ = scan.take(["approval", "审批"])
        if let root = roots.first, roots.count == 1, aliases.isEmpty {
            return thread(root, committee: committees.first, catalog: catalog, context: context)
        }
        guard roots.isEmpty else { return .query(scan.text) }
        if scan.take(["inbox", "收件箱"]) { return .navigate(.inbox) }
        if scan.take(["history", "历史"]) { return .navigate(.history) }
        if aliases.isEmpty, committees.isEmpty, scan.take(["secretary", "秘书"]) { return .navigate(.secretary) }
        if let alias = aliases.first, aliases.count == 1 {
            let matches = catalog.sessions.filter { $0.alias == alias && (committees.isEmpty || committees.contains($0.committee ?? "")) }
            let actions = matches.map { match -> SecretaryAppAction in
                match.id == catalog.secretarySession
                    ? .navigate(.secretary) : .navigate(.session(id: match.id, alias: match.alias, committee: match.committee))
            }
            return one(actions, else: alias)
        }
        if let committee = committees.first, committees.count == 1, aliases.isEmpty {
            return .navigate(.committee(committee))
        }
        if scan.take(["conference", "会议"]) {
            let topic = scan.rest.trimmingCharacters(in: .whitespaces)
            let matches = catalog.conferences.filter { !topic.isEmpty && $0.topic.lowercased().contains(topic) }
            scan.rest = ""
            return one(matches.map { .navigate(.conference(id: $0.id, topic: $0.topic)) }, else: topic)
        }
        return .query(scan.text)
    }

    /// `#184`: in the named committee, else the one the request was made
    /// from, else wherever the Inbox has it (listing choices when two do).
    private static func thread(_ root: UInt64, committee: String?, catalog: SecretaryCatalog,
                               context: SecretaryRequestContext) -> SecretaryAppAction {
        if let committee { return .navigate(.thread(committee: committee, root: root)) }
        let found = catalog.threads.filter { $0.root == root }
        if let context = context.committee, found.isEmpty || found.contains(where: { $0.committee == context }) {
            return .navigate(.thread(committee: context, root: root))
        }
        return one(found.map { .navigate(.thread(committee: $0.committee, root: $0.root)) }, else: "#\(root)")
    }

    private static func one(_ actions: [SecretaryAppAction], else name: String) -> SecretaryAppAction {
        switch actions.count {
        case 0: .notFound(name)
        case 1: actions[0]
        default: .choose(actions)
        }
    }

    // MARK: Changes

    private enum ChangeVerb { case decide(ApprovalDecision), session(SecretaryProposal.SessionVerb), archive }

    private static func changeVerb(_ scan: inout Scan) -> ChangeVerb? {
        if scan.take(["approve", "allow", "批准", "允许", "放行", "同意"]) { return .decide(.allow) }
        if scan.take(["deny", "reject", "refuse", "拒绝", "驳回"]) { return .decide(.deny) }
        // Force first: "force stop" also says "stop".
        if scan.take(["force stop", "force-stop", "立即强制停止", "强制停止", "强行停止", "强制终止", "立即停止"]) {
            return .session(.forceStop)
        }
        if scan.take(["stop", "pause", "停止", "终止", "暂停"]) { return .session(.stop) }
        if scan.take(["resume", "restore", "restart", "恢复", "继续", "重启"]) { return .session(.resume) }
        if scan.take(["archive", "归档"]) { return .archive }
        return nil
    }

    private static func propose(
        _ verb: ChangeVerb, roots: [UInt64], committees: [String], aliases: [String], scan: inout Scan,
        catalog: SecretaryCatalog, context: SecretaryRequestContext, identity: String
    ) -> SecretaryAppAction {
        func proposal(_ change: SecretaryProposal.Change) -> SecretaryAppAction {
            .proposeChange(SecretaryProposal(change: change, identity: identity, source: context))
        }
        // The sessions named: by alias (and committee), else the one the
        // request was made from ("stop this session").
        func sessions() -> [SecretaryCatalog.Session] {
            if aliases.isEmpty {
                guard committees.isEmpty, let id = context.session else { return [] }
                return catalog.sessions.filter { $0.id == id }
            }
            guard aliases.count == 1 else { return [] }
            return catalog.sessions.filter {
                $0.alias == aliases[0] && $0.hosted != nil && (committees.isEmpty || committees.contains($0.committee ?? ""))
            }
        }
        switch verb {
        case let .decide(decision):
            guard roots.isEmpty else { return .notFound(roots.map { "#\($0)" }.joined(separator: " ")) }
            if let approval = catalog.approvals.first(where: { scan.take([$0.id.lowercased()]) }) {
                return proposal(.approval(approval, decision))
            }
            let waiting = sessions().compactMap(\.hosted).filter { $0.promptTool != nil }
            return one(waiting.map { proposal(.prompt($0, decision)) }, else: aliases.first ?? "")
        case let .session(verb):
            guard roots.isEmpty else { return .query(scan.text) }
            let hosted = sessions().compactMap(\.hosted)
            guard !hosted.isEmpty else { return .notFound(aliases.first ?? "") }
            let able = hosted.filter { verb.applies(to: $0) }
            guard !able.isEmpty else {
                return .notFound(hosted.map(SecretaryProposal.name).joined(separator: ", "))
            }
            return one(able.map { proposal(.session($0, verb)) }, else: aliases.first ?? "")
        case .archive:
            guard aliases.isEmpty else { return .query(scan.text) }
            let threads: [InboxThread]
            if !roots.isEmpty {
                let scope = committees.first ?? context.committee
                threads = roots.compactMap { root in
                    let found = catalog.threads.filter { $0.root == root && (scope == nil || $0.committee == scope) }
                    return found.count == 1 ? found[0] : nil
                }
                guard threads.count == roots.count else {
                    return .notFound(roots.map { "#\($0)" }.joined(separator: " "))
                }
            } else if scan.take(["answered", "已回答", "已答复", "已完成"]) {
                guard committees.count <= 1 else { return .query(scan.text) }
                threads = catalog.threads.filter { $0.answered && (committees.isEmpty || $0.committee == committees[0]) }
                guard !threads.isEmpty else { return .notFound(committees.first ?? "") }
            } else {
                return .query(scan.text)
            }
            return proposal(.archive(threads))
        }
    }

    // MARK: Words

    private static func inspectorTab(_ scan: inout Scan) -> InspectorTab? {
        if scan.take(["needs you", "needsyou", "needs me", "待处理", "需要你", "待你处理", "待我处理"]) { return .needsYou }
        if scan.take(["context", "上下文"]) { return .context }
        return nil
    }

    private static func inboxFilter(_ scan: inout Scan) -> InboxView.Filter? {
        if scan.take(["needs me", "needsme", "need me", "waiting on me", "待我处理", "需要我", "等我"]) { return .needsMe }
        if scan.take(["gates", "gate", "approvals", "审批", "权限"]) { return .gates }
        if scan.take(["sent", "已发送", "我发出", "发出"]) { return .sent }
        if scan.take(["all", "everything", "全部", "所有"]) { return .all }
        return nil
    }
}

/// The request's text as it is read: each word or name taken out once
/// matched; `clear` when what is left says nothing more.
private struct Scan {
    let text: String
    var rest: String

    init(_ text: String) {
        self.text = text
        var folded = text.lowercased()
        for mark in ["，", "。", "、", "！", "？", "：", "；", "「", "」", "“", "”", ",", ".", "!", "?", ":", ";", "\"", "'", "/", "·"] {
            folded = folded.replacingOccurrences(of: mark, with: " ")
        }
        rest = folded.split(whereSeparator: \.isWhitespace).joined(separator: " ")
    }

    /// Take out the first of `words` found (a Latin word on its word
    /// boundaries); whether one was.
    mutating func take(_ words: [String]) -> Bool {
        for word in words {
            if let range = find(word) {
                rest.replaceSubrange(range, with: " ")
                return true
            }
        }
        return false
    }

    /// The names found, longest first, each taken out.
    mutating func names(_ names: [String]) -> [String] {
        var found: [String] = []
        for name in names.filter({ !$0.isEmpty }).sorted(by: { $0.count > $1.count }) {
            if let range = find(name.lowercased()) {
                rest.replaceSubrange(range, with: " ")
                found.append(name)
            }
        }
        return found
    }

    /// `#184`, each taken out.
    mutating func threadRoots() -> [UInt64] {
        var roots: [UInt64] = []
        while let hash = rest.firstIndex(of: "#") {
            let digits = rest[rest.index(after: hash)...].prefix(while: \.isASCII).prefix(while: \.isNumber)
            guard let root = UInt64(digits) else {
                rest.replaceSubrange(hash...hash, with: " ")
                continue
            }
            roots.append(root)
            rest.replaceSubrange(hash..<digits.endIndex, with: " ")
        }
        return roots
    }

    private func find(_ word: String) -> Range<String.Index>? {
        var from = rest.startIndex
        while let range = rest.range(of: word, range: from..<rest.endIndex) {
            let latin = word.first.map(Self.isLatin) ?? false
            let before = range.lowerBound == rest.startIndex ? nil : rest[rest.index(before: range.lowerBound)]
            let after = range.upperBound == rest.endIndex ? nil : rest[range.upperBound]
            if !latin || (!(before.map(Self.isLatin) ?? false) && !(after.map(Self.isLatin) ?? false)) {
                return range
            }
            from = rest.index(after: range.lowerBound)
        }
        return nil
    }

    private static func isLatin(_ c: Character) -> Bool { c.isASCII && (c.isLetter || c.isNumber || c == "-" || c == "_") }

    /// Words that only carry the command: what may be left over.
    private static let fillers: Set<String> = [
        "the", "a", "an", "to", "of", "in", "on", "for", "please", "me", "my", "page", "tab", "view", "now", "this",
        "current", "session", "sessions", "thread", "threads", "committee", "and", "s", "pls", "up",
    ]
    private static let cjkFillers = [
        "一下", "给我", "页面", "标签", "当前", "这个", "会话", "线程", "委员会", "那个", "请", "把", "的", "吧", "吗", "呢",
        "页", "中", "里", "在", "了", "个", "项", "帮我", "我",
    ]

    var clear: Bool {
        var left = rest
        for filler in Self.cjkFillers { left = left.replacingOccurrences(of: filler, with: " ") }
        return left.split(whereSeparator: \.isWhitespace).allSatisfy { Self.fillers.contains(String($0)) }
    }
}

// MARK: - The store

extension CoreStore {
    /// The Senate and person app control acts for.
    var actionIdentity: String { "\(senateScope)|\(state.person ?? "")" }

    var viewSnapshot: ViewSnapshot {
        ViewSnapshot(place: place, inboxFilter: inboxFilter, inboxCommittee: inboxCommittee,
                     inspectorShown: inspectorShown, inspectorTab: inspectorTab)
    }

    /// Freeze the page a Secretary request is made from.
    func freezeRequestContext() -> SecretaryRequestContext {
        var session: String?, thread: String?, conference: String?
        switch place {
        case let .session(id): session = id
        case let .thread(key): thread = key
        case let .conference(id): conference = id
        default: break
        }
        return SecretaryRequestContext(
            id: UUID(), senate: senateScope, person: state.person, place: place, committee: secretaryContext?.committee,
            session: session, thread: thread, conference: conference, inboxFilter: inboxFilter,
            inboxCommittee: inboxCommittee, inspectorShown: inspectorShown, inspectorTab: inspectorTab,
            detail: secretaryContext?.detail)
    }

    /// What the app knows by name now.
    var secretaryCatalog: SecretaryCatalog {
        var catalog = SecretaryCatalog()
        var seen = Set<String>()
        for line in state.groups.flatMap(\.sessions) where seen.insert(line.sessionId).inserted {
            catalog.sessions.append(.init(id: line.sessionId, alias: line.shortDisplayName, committee: line.committee,
                                          hosted: state.sessions.first { $0.sessionId == line.sessionId } ?? line.hosted))
        }
        for hosted in state.sessions where seen.insert(hosted.sessionId).inserted {
            catalog.sessions.append(.init(
                id: hosted.sessionId, alias: shortSessionName(displayName: hosted.displayName, committee: hosted.committee),
                committee: hosted.committee, hosted: hosted))
        }
        catalog.threads = state.inbox
        catalog.conferences = state.conferences
        catalog.approvals = state.approvals
        catalog.secretarySession = secretarySession?.sessionId
        var committees = Set(roster.map(\.committee))
        committees.formUnion(catalog.sessions.compactMap(\.committee))
        committees.formUnion(state.inbox.map(\.committee))
        committees.formUnion(state.inboxFeed.committees(codex: state.codex))
        catalog.committees = committees.filter { !$0.isEmpty }.sorted()
        return catalog
    }

    /// The editor's text, addressed to the Secretary, read as app control.
    /// True when it was (and is done or proposed): nothing is posted, so
    /// the Secretary is neither asked nor started. False: a question, to
    /// send as one.
    func runAppControl(_ target: InputTarget) -> Bool {
        guard inputShowsSparkle(target) else { return false }
        let key = draftKey(target)
        // Files go with a request to the Secretary, never to an app action.
        guard input.draft(key).attachments.isEmpty || !inputTakesAttachments(target) else { return false }
        let submitted = input.draft(key).text
        let text = submitted.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return false }
        let context = freezeRequestContext()
        let action = SecretaryCommand.parse(text, catalog: secretaryCatalog, context: context, identity: actionIdentity)
        if case .query = action { return false }
        input.clearSent(key, text: submitted)
        perform(action, context: context)
        return true
    }

    /// Do an app action, as of the request it came from.
    func perform(_ action: SecretaryAppAction, context: SecretaryRequestContext) {
        let before = viewSnapshot
        func done(_ text: String, undo label: String) {
            input.show(ActionReceipt(tone: .success, text: text,
                                     undo: .init(label: label, before: before, after: viewSnapshot), source: context))
        }
        switch action {
        case let .navigate(destination):
            place = destination.place
            done(LFallback("app.receipt.opened", "Opened · %@", destination.title),
                 undo: LFallback("app.back", "Back"))
        case let .setInboxFilter(filter, committee):
            if place != .section(.inbox) { place = .section(.inbox) }
            inboxFilter = filter
            inboxCommittee = committee
            let shown = inboxFeed.items(
                matching: filter.core, committee: committee, type: inboxItemType,
                escalated: escalatedThreadKeys, codex: state.codex
            ).count
            let scope = [committee, filter.title].compactMap { $0 }.joined(separator: " / ")
            done(LFallback("app.receipt.filtered", "Filtered · %@ · %lld shown", scope, shown),
                 undo: LFallback("app.undo", "Undo"))
        case let .setInspector(shown, tab):
            inspectorShown = shown
            if let tab { inspectorTab = tab }
            done(shown ? LFallback("app.receipt.inspector", "Inspector · %@", inspectorTab.title)
                       : LFallback("app.receipt.inspector_hidden", "Inspector hidden"),
                 undo: LFallback("app.undo", "Undo"))
        case let .proposeChange(proposal):
            input.propose(proposal)
        case let .choose(choices):
            input.show(ActionReceipt(tone: .info, text: LFallback("app.receipt.which", "Which one?"),
                                     choices: choices, source: context))
        case let .notFound(name):
            input.show(ActionReceipt(tone: .failure, text: LFallback("app.receipt.not_found", "Not found: %@", name),
                                     source: context))
        case .query:
            break
        }
    }

    /// A receipt's choice: done as of the request the receipt answers.
    func choose(_ action: SecretaryAppAction, from receipt: ActionReceipt) {
        input.dismissReceipt(receipt.id)
        perform(action, context: receipt.source ?? freezeRequestContext())
    }

    /// Whether a receipt's Undo still applies: nothing was changed by hand
    /// since.
    func canUndo(_ receipt: ActionReceipt) -> Bool {
        receipt.undo.map { $0.after == viewSnapshot } ?? false
    }

    /// Undo / Back: the view as it was before the action, if it is still
    /// as the action left it.
    func undo(_ receipt: ActionReceipt) {
        guard let undo = receipt.undo, canUndo(receipt) else {
            input.dismissReceipt(receipt.id)
            return
        }
        inboxFilter = undo.before.inboxFilter
        inboxCommittee = undo.before.inboxCommittee
        inspectorShown = undo.before.inspectorShown
        inspectorTab = undo.before.inspectorTab
        if place != undo.before.place {
            // Back off the page the action pushed, else go there.
            if !path.isEmpty, (path.dropLast().last ?? root) == undo.before.place {
                back()
            } else {
                place = undo.before.place
            }
        }
        input.dismissReceipt(receipt.id)
    }

    // MARK: Confirmation

    /// Confirm: spent at once (a second click does nothing), checked
    /// against the Senate as it is now, then run through the person's own
    /// actions. What changed since is shown again, not run.
    func confirmProposal(_ id: UUID) async {
        guard let proposal = input.consume(id) else { return }
        guard proposal.identity == actionIdentity else {
            input.finish(id, with: ActionReceipt(
                tone: .failure, text: LFallback("app.receipt.identity", "Another Senate or person now: nothing was done."),
                source: proposal.source))
            return
        }
        switch recheck(proposal) {
        case let .stale(what):
            input.finish(id, with: ActionReceipt(
                tone: .info, text: LFallback("app.receipt.stale", "Already handled · %@", what), source: proposal.source))
        case let .changed(change):
            input.finish(id, with: nil)
            input.propose(proposal.refreshed(change))
        case .current:
            input.finish(id, with: await execute(proposal))
        }
    }

    func cancelProposal(_ id: UUID) { input.cancel(id) }

    private enum Recheck { case current, stale(String), changed(SecretaryProposal.Change) }

    /// The proposal's objects as they are now.
    private func recheck(_ proposal: SecretaryProposal) -> Recheck {
        switch proposal.change {
        case let .approval(approval, _):
            return state.approvals.contains { $0.id == approval.id } ? .current : .stale(proposal.target)
        case let .prompt(session, decision):
            guard let now = state.sessions.first(where: { $0.sessionId == session.sessionId }),
                  now.promptTool != nil else { return .stale(proposal.target) }
            return now.promptTool == session.promptTool && now.promptSince == session.promptSince
                ? .current : .changed(.prompt(now, decision))
        case let .session(session, verb):
            guard let now = state.sessions.first(where: { $0.sessionId == session.sessionId }),
                  verb.applies(to: now) else { return .stale(proposal.target) }
            return now.running == session.running
                && now.paused == session.paused
                && now.hibernated == session.hibernated
                ? .current : .changed(.session(now, verb))
        case let .archive(threads):
            let now = threads.compactMap { thread in state.inbox.first { $0.key == thread.key } }
            if now.isEmpty { return .stale(proposal.target) }
            let same = now.count == threads.count && zip(now, threads).allSatisfy { $0.updated == $1.updated }
            return same ? .current : .changed(.archive(now))
        }
    }

    /// Run a confirmed change; its receipt says what really happened.
    private func execute(_ proposal: SecretaryProposal) async -> ActionReceipt {
        func receipt(_ ok: Bool, _ done: String) -> ActionReceipt {
            ActionReceipt(tone: ok ? .success : .failure,
                          text: ok ? done : LFallback("app.receipt.failed", "Failed · %@", "\(proposal.verb) · \(proposal.target)"),
                          source: proposal.source)
        }
        switch proposal.change {
        case let .approval(approval, decision):
            let ok = await decide(approval, decision)
            return receipt(ok, decided(decision, proposal.target))
        case let .prompt(session, decision):
            let ok = await decide(session, decision)
            return receipt(ok, decided(decision, proposal.target))
        case let .session(session, verb):
            let name = SecretaryProposal.name(session)
            switch verb {
            case .stop:
                return receipt(await pause(session), LFallback("app.receipt.stopped", "Stopped · %@", name))
            case .forceStop:
                return receipt(await stop(session), LFallback("app.receipt.force_stopped", "Force stopped · %@", name))
            case .resume:
                return receipt(await resumeAny(session), LFallback("app.receipt.resumed", "Resumed · %@", name))
            }
        case let .archive(threads):
            // One at a time; what failed is named, so a retry is only those.
            var failed: [InboxThread] = []
            for thread in threads {
                if !(await close(committee: thread.committee, root: thread.root)) { failed.append(thread) }
            }
            if failed.isEmpty {
                return receipt(true, LFallback("app.receipt.archived", "Archived %lld threads", threads.count))
            }
            let names = failed.map { "#\($0.root)" }.joined(separator: " ")
            return ActionReceipt(
                tone: .failure,
                text: LFallback("app.receipt.partial", "Archived %lld of %lld · failed: %@",
                                threads.count - failed.count, threads.count, names),
                source: proposal.source)
        }
    }

    private func decided(_ decision: ApprovalDecision, _ target: String) -> String {
        decision == .deny ? LFallback("app.receipt.denied", "Denied · %@", target)
            : LFallback("app.receipt.allowed", "Allowed once · %@", target)
    }
}
