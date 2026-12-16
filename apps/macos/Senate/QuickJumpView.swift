import AppKit
import SwiftUI
import SenateCore

/// One place Quick Jump can open.
struct QuickJumpItem: Identifiable, Equatable {
    enum Kind: Equatable { case place, secretary, committee, session, thread }

    let id: String
    let kind: Kind
    let title: String
    let subtitle: String
    let symbol: String
    let place: CoreStore.Place
    /// The committee to unfold in the sidebar when it opens (a session's).
    var committee: String?
    /// Runtime & status for session rows so they show the real `SessionMark`.
    var runtime: String?
    var sessionStatus: SessionStatus?
}

/// Quick Jump's list and its fuzzy filter.
enum QuickJump {
    /// The most results listed.
    static let limit = 60

    /// Everything Quick Jump can open, in the order it lists them unfiltered:
    /// the Inbox and the Secretary, then sessions (what waits on you first),
    /// committees, and the committees' open threads.
    static func items(_ store: CoreStore) -> [QuickJumpItem] {
        let hasInbox = store.state.online && store.count(.inbox) > 0
        var out: [QuickJumpItem] = [
            QuickJumpItem(id: "inbox", kind: .place, title: CoreStore.Section.inbox.title,
                          subtitle: L("quickjump.kind_place"), symbol: hasInbox ? "tray.full" : "tray",
                          place: .section(.inbox)),
            QuickJumpItem(id: "secretary", kind: .secretary, title: L("sidebar.secretary"),
                          subtitle: store.secretarySession?.statusLabel ?? L("quickjump.kind_secretary"),
                          symbol: "sparkles", place: .secretary),
        ]
        guard store.state.online else { return out }
        let secretaryId = store.secretarySession?.sessionId
        let sessions = store.state.groups.flatMap(\.sessions)
            .filter { (store.showInactive || $0.active) && $0.sessionId != secretaryId }
            .sorted { rank($0) != rank($1) ? rank($0) < rank($1) : $0.lastActivity > $1.lastActivity }
        out += sessions.map { s in
            QuickJumpItem(
                id: "session:\(s.sessionId)", kind: .session, title: s.shortDisplayName,
                subtitle: [s.committee, s.runtime, s.statusLabel].compactMap { $0 }.joined(separator: " › "),
                symbol: s.isA2A ? A2A.symbol : s.hosted != nil ? "apple.terminal" : "text.bubble",
                place: .session(s.sessionId), committee: s.committee ?? "",
                runtime: s.runtime, sessionStatus: s.status
            )
        }
        var committees: [String] = []
        for c in store.roster where store.showInactive || store.isActive(c) { committees.append(c.committee) }
        for g in store.state.groups { if let c = g.committee, !committees.contains(c) { committees.append(c) } }
        out += committees.map { c in
            QuickJumpItem(id: "committee:\(c)", kind: .committee, title: c, subtitle: L("quickjump.kind_committee"),
                          symbol: "door.left.hand.closed", place: .committee(c))
        }
        var seen = Set<String>()
        let waiting = store.state.inbox.filter(\.forPerson).map {
            ($0.key, $0.title, $0.committee, $0.stateLabel)
        }
        let hiddenPrivate = store.hidePrivate ? store.privateCommitteeNames : []
        let listed = store.threads.rows.values.flatMap { $0 }
            .filter { $0.state != "archived" && !hiddenPrivate.contains($0.committee) }
            .sorted { $0.lastSeq > $1.lastSeq }
            .map { (ThreadsModel.key($0), $0.title, $0.committee, ThreadStateMark.label($0.state, waiting: $0.waitsOn != nil)) }
        for (key, title, committee, state) in waiting + listed where seen.insert(key).inserted {
            out.append(QuickJumpItem(
                id: "thread:\(key)", kind: .thread, title: Mentions.shared.plain(title, committee: committee),
                subtitle: [committee, state].filter { !$0.isEmpty }.joined(separator: " › "),
                symbol: "bubble.left.and.bubble.right", place: .thread(key)
            ))
        }
        return out
    }

    /// What waits first, then what works, then the rest.
    private static func rank(_ s: SessionLine) -> Int {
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
                // Supports `senatemain`, `senate main`, `senate::main`, `smain`.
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
    /// match at the start count more.
    nonisolated static func score(_ query: String, _ text: String) -> Int? {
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
        // A shorter text matched as well is the closer one.
        return score * 100 - min(t.count, 99)
    }

    /// Character offsets in `text` matched by `query`, for bolding hits like
    /// Xcode's Open Quickly.
    nonisolated static func matchedOffsets(_ query: String, in text: String) -> Set<Int> {
        let q = Array(query.folding(options: [.caseInsensitive, .diacriticInsensitive, .widthInsensitive], locale: nil))
            .filter { !$0.isWhitespace }
        guard !q.isEmpty else { return [] }
        let chars = Array(text)
        var hits = Set<Int>()
        var qi = 0
        for (i, ch) in chars.enumerated() where qi < q.count {
            let folded = String(ch).folding(options: [.caseInsensitive, .diacriticInsensitive, .widthInsensitive], locale: nil)
            if folded.first == q[qi] {
                hits.insert(i)
                qi += 1
            }
        }
        return qi == q.count ? hits : []
    }
}

/// The Quick Jump palette (⌘K), modeled on Xcode's Open Quickly:
/// Liquid Glass floating panel, two-line rows with matched-character
/// highlighting, native keyboard navigation (↑ ↓ Return Esc).
struct QuickJumpView: View {
    private enum Row: Identifiable, Equatable {
        case item(QuickJumpItem)
        case ask(String)

        var id: String {
            switch self {
            case let .item(item): item.id
            case .ask: "__ask_secretary__"
            }
        }
    }

    let store: CoreStore
    @State private var query = ""
    @State private var selectedID: String?
    @State private var lastHoverLocation: CGPoint?
    @State private var suppressHoverUntilMove = false
    @FocusState private var focused: Bool

    private var askText: String? {
        let text = query.trimmingCharacters(in: .whitespacesAndNewlines)
        return text.isEmpty ? nil : text
    }

    private var canAsk: Bool { store.state.online }

    private func rows() -> [Row] {
        let filtered = QuickJump.filter(QuickJump.items(store), query: query)
        var out = filtered.map(Row.item)
        if let askText, canAsk {
            out.append(.ask(askText))
        }
        return out
    }

    var body: some View {
        let currentRows = rows()
        let activeID = resolvedSelectedID(in: currentRows)

        VStack(spacing: 0) {
            HStack(spacing: 10) {
                Image(systemName: "magnifyingglass")
                    .font(.system(size: 18, weight: .regular))
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
                TextField(L("quickjump.placeholder"), text: $query)
                    .textFieldStyle(.plain)
                    .font(.system(size: 19))
                    .focused($focused)
                    .onSubmit { choose(activeID, in: currentRows) }
                    .accessibilityIdentifier("quick-jump-field")
                if !query.isEmpty {
                    Button {
                        query = ""
                        focused = true
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .font(.system(size: 15))
                            .foregroundStyle(.secondary)
                            .frame(width: 24, height: 24)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(L("inbox.filter.clear"))
                }
            }
            .padding(.horizontal, 18)
            .frame(height: 54)

            Divider()

            if currentRows.isEmpty {
                Text(verbatim: L("quickjump.empty"))
                    .font(Theme.Fonts.row)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, minHeight: 84)
            } else {
                ScrollViewReader { proxy in
                    ScrollView {
                        LazyVStack(spacing: 2) {
                            ForEach(currentRows) { row in
                                let isSelected = row.id == activeID
                                rowView(row, selected: isSelected)
                                    .id(row.id)
                                    .contentShape(Rectangle())
                                    .onTapGesture { activate(row) }
                                    .onContinuousHover(coordinateSpace: .named("quick-jump-list")) { phase in
                                        switch phase {
                                        case let .active(location):
                                            if let last = lastHoverLocation {
                                                let moved = abs(last.x - location.x) > 0.5 || abs(last.y - location.y) > 0.5
                                                guard moved else { return }
                                                lastHoverLocation = location
                                                suppressHoverUntilMove = false
                                                if selectedID != row.id { selectedID = row.id }
                                            } else {
                                                lastHoverLocation = location
                                                if !suppressHoverUntilMove, selectedID != row.id { selectedID = row.id }
                                            }
                                        case .ended:
                                            break
                                        }
                                    }
                            }
                        }
                        .padding(8)
                    }
                    .coordinateSpace(.named("quick-jump-list"))
                    .frame(maxHeight: 380)
                    .onChange(of: activeID) { _, id in
                        if let id { proxy.scrollTo(id) }
                    }
                }
            }
        }
        .frame(maxWidth: 620)
        .fixedSize(horizontal: false, vertical: true)
        .glassEffect(.regular, in: RoundedRectangle(cornerRadius: 20, style: .continuous))
        .shadow(color: .black.opacity(0.18), radius: 28, y: 12)
        .onChange(of: query) {
            selectedID = rows().first?.id
        }
        .onKeyPress(.upArrow) {
            move(-1, in: rows())
            return .handled
        }
        .onKeyPress(.downArrow) {
            move(1, in: rows())
            return .handled
        }
        .onKeyPress(.escape) {
            store.quickJumpShown = false
            return .handled
        }
        .onAppear {
            focused = true
            selectedID = rows().first?.id
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(L("quickjump.title"))
        .accessibilityAddTraits(.isModal)
    }

    @ViewBuilder
    private func rowView(_ row: Row, selected: Bool) -> some View {
        switch row {
        case let .item(item):
            QuickJumpRow(item: item, query: query, selected: selected)
        case let .ask(text):
            QuickJumpAskRow(text: text, selected: selected)
                .accessibilityIdentifier("quick-jump-ask-secretary")
        }
    }

    private func resolvedSelectedID(in rows: [Row]) -> String? {
        if let selectedID, rows.contains(where: { $0.id == selectedID }) {
            return selectedID
        }
        return rows.first?.id
    }

    private func move(_ delta: Int, in rows: [Row]) {
        guard !rows.isEmpty else { return }
        suppressHoverUntilMove = true
        let current = resolvedSelectedID(in: rows)
            .flatMap { id in rows.firstIndex { $0.id == id } } ?? 0
        let next = (current + delta + rows.count) % rows.count
        selectedID = rows[next].id
    }

    private func choose(_ id: String?, in rows: [Row]) {
        guard let id, let row = rows.first(where: { $0.id == id }) else { return }
        activate(row)
    }

    private func activate(_ row: Row) {
        switch row {
        case let .item(item):
            store.quickJumpShown = false
            if let committee = item.committee { store.folded.remove(committee) }
            store.select(item.place)
        case let .ask(text):
            store.summonSecretary(text: text)
        }
    }
}

/// Xcode Open Quickly–style two-line row: crisp leading icon, matched-character
/// bolded title on line 1, quiet breadcrumb subtitle on line 2.
private struct QuickJumpRow: View {
    let item: QuickJumpItem
    let query: String
    let selected: Bool
    @Environment(\.colorSchemeContrast) private var contrast

    private var selectedForeground: Color { Color(nsColor: .alternateSelectedControlTextColor) }
    private var selectedBackground: Color { Color(nsColor: .selectedContentBackgroundColor) }

    var body: some View {
        HStack(spacing: 12) {
            leadingIcon
                .frame(width: 26, height: 26)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text(highlightedTitle)
                    .font(.system(size: 14))
                    .foregroundStyle(selected ? selectedForeground : Color.primary)
                    .lineLimit(1)
                if !item.subtitle.isEmpty {
                    Text(verbatim: item.subtitle)
                        .font(.system(size: 12))
                        .foregroundStyle(selected
                            ? selectedForeground.opacity(contrast == .increased ? 1.0 : 0.92)
                            : Color.secondary)
                        .lineLimit(1)
                }
            }
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(
            selected ? selectedBackground : .clear,
            in: RoundedRectangle(cornerRadius: 12, style: .continuous)
        )
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(selected ? [.isButton, .isSelected] : .isButton)
    }

    @ViewBuilder private var leadingIcon: some View {
        if let runtime = item.runtime, let status = item.sessionStatus {
            SessionMark(runtime: runtime, status: status, size: 22)
                .environment(\.backgroundProminence, selected ? .increased : .standard)
        } else {
            Image(systemName: item.symbol)
                .font(.system(size: 16, weight: .medium))
                .foregroundStyle(selected ? selectedForeground : Color.secondary)
        }
    }

    private var highlightedTitle: AttributedString {
        let trimmed = query.trimmingCharacters(in: .whitespaces)
        let hits = QuickJump.matchedOffsets(trimmed, in: item.title)
        guard !hits.isEmpty else {
            var attr = AttributedString(item.title)
            attr.font = .system(size: 14, weight: .medium)
            return attr
        }
        var out = AttributedString()
        for (i, ch) in item.title.enumerated() {
            var piece = AttributedString(String(ch))
            piece.font = .system(size: 14, weight: hits.contains(i) ? .bold : .regular)
            out.append(piece)
        }
        return out
    }
}

private struct QuickJumpAskRow: View {
    let text: String
    let selected: Bool
    @Environment(\.colorSchemeContrast) private var contrast

    private var selectedForeground: Color { Color(nsColor: .alternateSelectedControlTextColor) }
    private var selectedBackground: Color { Color(nsColor: .selectedContentBackgroundColor) }

    var body: some View {
        HStack(spacing: 12) {
            Image(systemName: "sparkles")
                .font(.system(size: 16, weight: .medium))
                .foregroundStyle(selected ? selectedForeground : Color.accentColor)
                .frame(width: 26, height: 26)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text(verbatim: L("quickjump.ask_secretary", text))
                    .font(.system(size: 14, weight: .medium))
                    .foregroundStyle(selected ? selectedForeground : Color.primary)
                    .lineLimit(1)
                Text(verbatim: L("sidebar.secretary"))
                    .font(.system(size: 12))
                    .foregroundStyle(selected
                        ? selectedForeground.opacity(contrast == .increased ? 1.0 : 0.92)
                        : Color.secondary)
                    .lineLimit(1)
            }
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(
            selected ? selectedBackground : .clear,
            in: RoundedRectangle(cornerRadius: 12, style: .continuous)
        )
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(selected ? [.isButton, .isSelected] : .isButton)
    }
}
