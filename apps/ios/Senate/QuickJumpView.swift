import SenateCore
import SwiftUI

/// One place Quick Jump can open.
struct QuickJumpItem: Identifiable, Equatable {
    enum Target: Hashable {
        case section(Router.Section)
        case session(String)
        case committee(String)
        case conference(String)
        case thread(Router.ThreadRef)
        case desk(Router.DeskRef)
        case proposal(Router.ProposalRef)
    }

    let id: String
    let title: String
    let subtitle: String
    let symbol: String
    let target: Target
    /// A session's committee: `committee::name` matches it too.
    var committee: String?
    /// A session's runtime and status, for its mark.
    var runtime: String?
    var status: SessionStatus?
}

/// Quick Jump's list and its fuzzy filter (the Mac's `QuickJump`).
enum QuickJump {
    static let limit = 60

    /// Everything Quick Jump can open, in the order it lists them
    /// unfiltered: Inbox, Secretary and History; sessions (what waits on
    /// you first); committees and conferences; open proposals; threads.
    static func items(state: AppState?, secretaryId: String?, secretaryCommittee: String,
                      showInactive: Bool) -> [QuickJumpItem] {
        let needsMe = Int(state?.inboxFeed.counts.needsMe ?? 0)
        var out: [QuickJumpItem] = [
            QuickJumpItem(id: "inbox", title: String(localized: "Inbox"),
                          subtitle: needsMe > 0 ? String(localized: "\(needsMe) need you") : String(localized: "Place"),
                          symbol: needsMe > 0 ? "tray.full" : "tray", target: .section(.inbox)),
            QuickJumpItem(id: "secretary", title: String(localized: "Secretary"), subtitle: String(localized: "Place"),
                          symbol: "sparkles", target: .section(.secretary)),
            QuickJumpItem(id: "history", title: String(localized: "History"), subtitle: String(localized: "Place"),
                          symbol: "clock.arrow.circlepath", target: .section(.history)),
        ]
        guard let state, state.online else { return out }
        let sessions = state.groups.flatMap(\.sessions)
            .filter { (showInactive || $0.active) && $0.sessionId != secretaryId }
            .sorted { rank($0) != rank($1) ? rank($0) < rank($1) : $0.lastActivity > $1.lastActivity }
        out += sessions.map { s in
            QuickJumpItem(id: "session:\(s.sessionId)", title: s.shortName,
                          subtitle: [s.committee, s.runtime, s.statusLabel].compactMap { $0 }.joined(separator: " › "),
                          symbol: s.isA2A ? A2A.symbol : "apple.terminal", target: .session(s.sessionId),
                          committee: s.committee, runtime: s.runtime, status: s.status)
        }
        var committees: [String] = []
        for g in state.groups {
            if let c = g.committee, c != secretaryCommittee, !committees.contains(c), showInactive || g.active {
                committees.append(c)
            }
        }
        out += committees.map { c in
            QuickJumpItem(id: "committee:\(c)", title: c, subtitle: String(localized: "Committee"),
                          symbol: "door.left.hand.closed", target: .committee(c))
        }
        out += state.conferences.filter { showInactive || $0.state != "adjourned" }.map { c in
            QuickJumpItem(id: "conference:\(c.id)", title: c.topic, subtitle: String(localized: "Conference › \(c.stateLabel)"),
                          symbol: "bubble.left.and.bubble.right", target: .conference(c.id))
        }
        for item in state.inboxFeed.items {
            switch item.payload {
            case let .proposal(p):
                out.append(QuickJumpItem(id: "proposal:\(p.committee):\(p.rootSeq)",
                                         title: Mentions.shared.plain(p.title, committee: p.committee),
                                         subtitle: [p.committee, String(localized: "Proposal")].joined(separator: " › "),
                                         symbol: "building.columns",
                                         target: .proposal(Router.ProposalRef(committee: p.committee, root: p.rootSeq))))
            case let .thread(t):
                let target: QuickJumpItem.Target
                if let entry = t.docket {
                    target = .desk(Router.DeskRef(committee: entry.committee, seq: entry.seq))
                } else if let root = t.rootSeq {
                    target = .thread(Router.ThreadRef(committee: t.committee, root: root))
                } else { continue }
                out.append(QuickJumpItem(id: "thread:\(t.id)", title: Mentions.shared.plain(t.title, committee: t.committee),
                                         subtitle: [t.committee, t.statusLabel].compactMap { $0 }.joined(separator: " › "),
                                         symbol: t.docket != nil ? "building.columns.circle" : "number", target: target))
            case .gate:
                continue
            }
        }
        return out
    }

    /// What waits first, then what works, then the rest.
    static func rank(_ s: SessionLine) -> Int {
        switch s.status {
        case .needsYou, .notResponding: 0
        case .working, .unread: 1
        case .idle: 2
        case .hibernated, .paused, .stopped: 3
        }
    }

    /// The items that match `query`, best first (unfiltered, as they are).
    static func filter(_ items: [QuickJumpItem], query: String) -> [QuickJumpItem] {
        let q = query.trimmingCharacters(in: .whitespaces)
        guard !q.isEmpty else { return Array(items.prefix(limit)) }
        let scored = items.enumerated().compactMap { i, item -> (Int, Int, QuickJumpItem)? in
            let title = score(q, item.title)
            let qualified: Int? = {
                guard let c = item.committee, !c.isEmpty else { return nil }
                // `senatemain`, `senate main`, `senate::main`, `smain`.
                return score(q, "\(c)::\(item.title)").map { $0 - 50 }
            }()
            let subtitle = score(q, item.subtitle).map { $0 / 3 }
            let combined = score(q, "\(item.title) \(item.subtitle)").map { $0 / 2 }
            guard let best = [title, qualified, subtitle, combined].compactMap({ $0 }).max() else { return nil }
            return (best, i, item)
        }
        return scored
            .sorted { $0.0 != $1.0 ? $0.0 > $1.0 : $0.1 < $1.1 }
            .prefix(limit)
            .map(\.2)
    }

    /// How well `query` matches `text` as a fuzzy subsequence (letters in
    /// order, not necessarily together), ignoring case and accents; nil
    /// when it does not. A run of letters, a letter starting a word and a
    /// match at the start count more; a shorter text matched as well is
    /// the closer one.
    static func score(_ query: String, _ text: String) -> Int? {
        let fold: (String) -> [Character] = {
            Array($0.folding(options: [.caseInsensitive, .diacriticInsensitive, .widthInsensitive], locale: nil))
        }
        let q = fold(query).filter { !$0.isWhitespace }
        let t = fold(text)
        guard !q.isEmpty else { return 0 }
        guard q.count <= t.count else { return nil }
        var score = 0
        var qi = 0
        var previous = -2
        for (ti, c) in t.enumerated() where qi < q.count {
            guard c == q[qi] else { continue }
            var points = 1
            if ti == previous + 1 { points += 5 }
            if ti == 0 {
                points += 8
            } else if " :-_/.·[@›".contains(t[ti - 1]) {
                points += 6
            }
            score += points
            previous = ti
            qi += 1
        }
        guard qi == q.count else { return nil }
        return score * 100 - min(t.count, 99)
    }
}

extension Router {
    /// Go where a Quick Jump item points.
    func go(_ target: QuickJumpItem.Target) {
        switch target {
        case let .section(section):
            self.section = section
        case let .session(id):
            open(session: id)
        case let .committee(name):
            section = .committees
            committee = CommitteeRef(name: name)
        case let .conference(id):
            section = .committees
            conference = ConferenceRef(id: id)
        case let .thread(ref):
            section = .inbox
            thread = ref
        case let .desk(ref):
            section = .inbox
            deskItem = ref
        case let .proposal(ref):
            section = .inbox
            proposal = ref
        }
    }
}

/// Quick Jump (⌘K): one field, everything that can be opened, the best
/// match first; a tap goes there.
struct QuickJumpView: View {
    @Environment(CoreStore.self) private var store
    @Environment(Router.self) private var router
    @Environment(\.dismiss) private var dismiss
    @State private var query = ""
    @FocusState private var focused: Bool

    var body: some View {
        let items = QuickJump.items(state: store.state, secretaryId: store.secretarySession?.sessionId,
                                    secretaryCommittee: store.secretaryCommittee, showInactive: store.showInactive)
        let shown = QuickJump.filter(items, query: query)
        NavigationStack {
            List {
                ForEach(shown) { item in
                    Button { pick(item) } label: { row(item) }
                        .buttonStyle(.plain)
                }
                if shown.isEmpty {
                    ContentUnavailableView.search(text: query).listRowBackground(Color.clear)
                }
            }
            .listStyle(.plain)
            .safeAreaInset(edge: .top, spacing: 0) {
                HStack(spacing: 8) {
                    Image(systemName: "magnifyingglass").foregroundStyle(Theme.onSurfaceVariant)
                    TextField(String(localized: "Jump to a session, committee, thread…"), text: $query)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .submitLabel(.go)
                        .focused($focused)
                        .onSubmit { if let first = shown.first { pick(first) } }
                        .accessibilityIdentifier("quick-jump-field")
                }
                .font(.title3)
                .padding(.horizontal, 16)
                .frame(height: 52)
                .floatingGlass(in: Capsule())
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
            }
            .navigationTitle(String(localized: "Quick Jump"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(String(localized: "Cancel")) { dismiss() }
                        .keyboardShortcut(.escape, modifiers: [])
                }
            }
        }
        .onAppear { focused = true }
        .presentationDetents([.large])
    }

    private func row(_ item: QuickJumpItem) -> some View {
        HStack(spacing: 12) {
            if let runtime = item.runtime, let status = item.status {
                SessionMark(runtime: runtime, status: status, size: 26)
            } else {
                Image(systemName: item.symbol)
                    .font(.system(size: 15, weight: .medium))
                    .foregroundStyle(Theme.primary)
                    .frame(width: 26, height: 26)
                    .background(Theme.primaryContainer.opacity(0.6), in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            }
            VStack(alignment: .leading, spacing: 1) {
                Text(item.title).font(Theme.Fonts.heading).lineLimit(1)
                Text(item.subtitle).font(Theme.Fonts.meta).foregroundStyle(Theme.onSurfaceVariant).lineLimit(1)
            }
            Spacer(minLength: 0)
        }
        .padding(.vertical, 2)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
    }

    private func pick(_ item: QuickJumpItem) {
        dismiss()
        router.go(item.target)
    }
}
