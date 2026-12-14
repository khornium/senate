import SenateCore
import SwiftUI

/// History, as on the Mac (`HistoryStore.swift`): the machine's ended and
/// stopped sessions, newest first, read a page at a time; a search across
/// past and live conversations; and what can be done with one (read it,
/// restore it, forget it).
@Observable
final class HistoryModel {
    /// What has been read so far, newest first.
    private(set) var rows: [HistoryRow] = []
    private(set) var next: String?
    private(set) var loading = false
    private(set) var loadedOnce = false
    private(set) var error: String?
    /// Only this committee (`""`: sessions on none); nil: all.
    var committee: String? {
        didSet { if committee != oldValue { Task { await reload() } } }
    }
    /// Only this runtime; nil: all.
    var runtime: String?
    static let runtimes = ["claude", "codex", "agy", "acp", "a2a"]

    /// The search, and what it found.
    var query = "" {
        didSet { if query != oldValue { scheduleSearch() } }
    }
    private(set) var hits: [SearchHit] = []
    private(set) var searching = false
    /// The daemon is still indexing: hits are partial.
    private(set) var indexing = false
    @ObservationIgnored private var searchTask: Task<Void, Never>?
    @ObservationIgnored weak var store: CoreStore?
    static let page: UInt32 = 40

    var filtering: Bool { committee != nil || runtime != nil }

    func clearFilters() {
        committee = nil
        runtime = nil
    }

    /// Rows as shown: the runtime filter applied.
    var shown: [HistoryRow] { Self.filter(rows, runtime: runtime) }

    func row(_ sessionId: String) -> HistoryRow? { rows.first { $0.sessionId == sessionId } }

    nonisolated static func filter(_ rows: [HistoryRow], runtime: String?) -> [HistoryRow] {
        guard let runtime else { return rows }
        return rows.filter { $0.runtime.lowercased() == runtime.lowercased() }
    }

    /// Rows by the day they were last active, newest day first, each day's
    /// rows newest first.
    nonisolated static func days(_ rows: [HistoryRow], calendar: Calendar = .current) -> [(day: Date, rows: [HistoryRow])] {
        let grouped = Dictionary(grouping: rows) { calendar.startOfDay(for: $0.lastActivity) }
        return grouped.keys.sorted(by: >).map { day in
            (day, grouped[day, default: []].sorted { $0.lastActivity > $1.lastActivity })
        }
    }

    /// A day's heading: Today, Yesterday, a weekday this week, else the date.
    nonisolated static func title(for day: Date, now: Date = .now, calendar: Calendar = .current) -> String {
        if calendar.isDate(day, inSameDayAs: now) { return String(localized: "Today") }
        if let yesterday = calendar.date(byAdding: .day, value: -1, to: calendar.startOfDay(for: now)),
           calendar.isDate(day, inSameDayAs: yesterday) { return String(localized: "Yesterday") }
        if let week = calendar.date(byAdding: .day, value: -6, to: calendar.startOfDay(for: now)), day >= week {
            return day.formatted(.dateTime.weekday(.wide))
        }
        return day.formatted(date: .abbreviated, time: .omitted)
    }

    // MARK: Reading

    func reload() async {
        rows = []
        next = nil
        loadedOnce = false
        await loadMore()
    }

    func loadMore() async {
        guard let core = store?.core, !loading, !loadedOnce || next != nil else { return }
        loading = true
        defer { loading = false }
        do {
            let page = try await core.history(committee: committee, before: loadedOnce ? next : nil, limit: Self.page)
            rows.append(contentsOf: page.rows.filter { row in !rows.contains { $0.sessionId == row.sessionId } })
            next = page.next
            loadedOnce = true
            error = nil
        } catch {
            self.error = store?.describe(error) ?? error.localizedDescription
        }
    }

    // MARK: Search

    private func scheduleSearch() {
        searchTask?.cancel()
        let q = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !q.isEmpty else {
            hits = []
            searching = false
            indexing = false
            return
        }
        searchTask = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(250))
            guard !Task.isCancelled else { return }
            await self?.search(q)
        }
    }

    private func search(_ q: String) async {
        guard let core = store?.core else { return }
        searching = true
        defer { searching = false }
        // While the daemon indexes, the hits are partial: ask again.
        for _ in 0..<40 {
            guard !Task.isCancelled, q == query.trimmingCharacters(in: .whitespacesAndNewlines) else { return }
            do {
                let page = try await core.searchSessions(query: q, committee: committee, cursor: nil, limit: 50)
                hits = page.hits
                indexing = page.indexing
                error = nil
                guard page.indexing else { return }
            } catch {
                self.error = store?.describe(error) ?? error.localizedDescription
                return
            }
            try? await Task.sleep(for: .seconds(1.5))
        }
    }

    // MARK: Acting on one

    /// Forget its record: it leaves History; the agent's own transcript
    /// stays where its runtime keeps it.
    @discardableResult
    func forget(_ row: HistoryRow) async -> Bool {
        guard let store else { return false }
        let ok = await store.control("forget:\(row.sessionId)") { core in
            try await core.forgetSession(sessionId: row.sessionId)
        }
        if ok { rows.removeAll { $0.sessionId == row.sessionId } }
        return ok
    }

    /// Restore it: once it runs again it leaves History; true when its
    /// live session is there to open.
    func restore(_ row: HistoryRow) async -> Bool {
        guard let store else { return false }
        let ok = await store.control("session:\(row.label)") { core in
            try await core.restoreSession(label: row.label)
        }
        guard ok else { return false }
        rows.removeAll { $0.sessionId == row.sessionId }
        for _ in 0..<150 where !store.hasSession(row.sessionId) {
            try? await Task.sleep(for: .milliseconds(100))
        }
        return store.hasSession(row.sessionId)
    }
}

extension CoreStore {
    func hasSession(_ sessionId: String) -> Bool {
        state?.groups.contains { $0.sessions.contains { $0.sessionId == sessionId } } ?? false
    }
}

/// History: ended and stopped sessions by day; a search of past and live
/// conversations; committee and runtime filters; swipe to forget.
struct HistoryView: View {
    @Environment(CoreStore.self) private var store
    @Environment(Router.self) private var router
    var showsProfileButton = true
    @State private var model = HistoryModel()

    var body: some View {
        @Bindable var model = model
        Group {
            if let state = store.state, state.online {
                if !model.query.trimmingCharacters(in: .whitespaces).isEmpty {
                    results
                } else {
                    list
                }
            } else {
                OfflineNotice()
            }
        }
        .navigationTitle(String(localized: "History"))
        .searchable(text: $model.query, prompt: Text(String(localized: "Search conversations")))
        .toolbar {
            if showsProfileButton {
                ToolbarItem(placement: .topBarLeading) { ProfileAvatarButton() }
            }
            ToolbarItem(placement: .primaryAction) { filterMenu }
        }
        .task {
            model.store = store
            if !model.loadedOnce { await model.reload() }
        }
        .refreshable { await model.reload() }
    }

    private var committees: [String] {
        var all = Set(model.rows.map { $0.committee ?? "" })
        for group in store.state?.groups ?? [] { if let c = group.committee { all.insert(c) } }
        return all.sorted()
    }

    private var filterMenu: some View {
        @Bindable var model = model
        return Menu {
            Picker(String(localized: "Committee"), selection: $model.committee) {
                Text(String(localized: "All Committees")).tag(String?.none)
                ForEach(committees, id: \.self) { c in
                    Text(c.isEmpty ? String(localized: "No committee") : c).tag(String?.some(c))
                }
            }
            .pickerStyle(.inline)
            Picker(String(localized: "Runtime"), selection: $model.runtime) {
                Text(String(localized: "All Runtimes")).tag(String?.none)
                ForEach(HistoryModel.runtimes, id: \.self) { r in
                    Text(r).tag(String?.some(r))
                }
            }
            .pickerStyle(.inline)
            if model.filtering {
                Divider()
                Button(String(localized: "Clear Filters")) { model.clearFilters() }
            }
        } label: {
            Label(String(localized: "Filters"), systemImage: FilterSymbol.name(active: model.filtering))
        }
        .tint(model.filtering ? Theme.primary : nil)
    }

    private var list: some View {
        let days = HistoryModel.days(model.shown)
        return List {
            if days.isEmpty {
                if model.loading || !model.loadedOnce {
                    ProgressView().frame(maxWidth: .infinity).listRowBackground(Color.clear)
                } else {
                    ContentUnavailableView(
                        model.filtering ? String(localized: "Nothing matches these filters.") : String(localized: "No ended sessions yet."),
                        systemImage: "clock.arrow.circlepath",
                        description: Text(model.error ?? String(localized: "Sessions that end or are stopped are kept here, to read or restore."))
                    )
                    .listRowBackground(Color.clear)
                }
            }
            ForEach(days, id: \.day) { day in
                Section(HistoryModel.title(for: day.day)) {
                    ForEach(day.rows, id: \.sessionId) { row in
                        NavigationLink(value: Router.PastRef(sessionId: row.sessionId, row: row)) {
                            HistoryRowView(row: row)
                        }
                        .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                            Button(String(localized: "Forget"), systemImage: "trash", role: .destructive) {
                                Task { await model.forget(row) }
                            }
                            .disabled(!store.canControl)
                        }
                        .swipeActions(edge: .leading) {
                            if row.restorable {
                                Button(String(localized: "Restore"), systemImage: "arrow.clockwise") {
                                    Task { await restore(row) }
                                }
                                .tint(Theme.primaryFill)
                                .disabled(!store.canControl)
                            }
                        }
                        .contextMenu {
                            if row.restorable {
                                Button(String(localized: "Restore"), systemImage: "arrow.clockwise") { Task { await restore(row) } }
                                    .disabled(!store.canControl)
                            }
                            Button(String(localized: "Copy session ID"), systemImage: "doc.on.doc") {
                                UIPasteboard.general.string = row.sessionId
                            }
                            Button(String(localized: "Forget"), systemImage: "trash", role: .destructive) {
                                Task { await model.forget(row) }
                            }
                            .disabled(!store.canControl)
                        }
                    }
                }
            }
            if model.next != nil {
                HStack {
                    Spacer()
                    if model.loading { ProgressView() } else { Text("Loading more…").foregroundStyle(Theme.onSurfaceVariant) }
                    Spacer()
                }
                .listRowBackground(Color.clear)
                .onAppear { Task { await model.loadMore() } }
            }
        }
    }

    private var results: some View {
        List {
            if model.indexing {
                Label(String(localized: "Still indexing: more may turn up."), systemImage: "hourglass")
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
            }
            if model.hits.isEmpty {
                if model.searching {
                    ProgressView().frame(maxWidth: .infinity).listRowBackground(Color.clear)
                } else {
                    ContentUnavailableView.search(text: model.query)
                        .listRowBackground(Color.clear)
                }
            }
            ForEach(Array(model.hits.enumerated()), id: \.offset) { _, hit in
                Button { open(hit) } label: {
                    SearchHitRow(hit: hit, name: name(of: hit))
                }
                .buttonStyle(.plain)
            }
        }
    }

    private func name(of hit: SearchHit) -> String {
        if let line = store.state?.groups.lazy.flatMap(\.sessions).first(where: { $0.sessionId == hit.sessionId }) {
            return [line.committee, line.shortName].compactMap { $0 }.joined(separator: " › ")
        }
        if let row = model.row(hit.sessionId) {
            return [row.committee, row.name].compactMap { $0 }.joined(separator: " › ")
        }
        return String(hit.sessionId.prefix(12))
    }

    private func open(_ hit: SearchHit) {
        if hit.live || store.hasSession(hit.sessionId) {
            router.open(session: hit.sessionId)
        } else {
            router.past = Router.PastRef(sessionId: hit.sessionId, row: model.row(hit.sessionId))
        }
    }

    private func restore(_ row: HistoryRow) async {
        if await model.restore(row) { router.open(session: row.sessionId) }
    }
}

private struct HistoryRowView: View {
    let row: HistoryRow

    var body: some View {
        HStack(spacing: 12) {
            SessionMark(runtime: row.runtime, status: .stopped, size: 26)
            VStack(alignment: .leading, spacing: 2) {
                Text(row.name).font(Theme.Fonts.heading).lineLimit(1)
                if let title = row.title, !title.isEmpty {
                    Text(title).font(.subheadline).foregroundStyle(Theme.onSurfaceVariant).lineLimit(1)
                }
                HStack(spacing: 4) {
                    if let committee = row.committee { Text(committee) }
                    Text("· \(row.runtime)")
                    if let branch = row.branch { Text("· \(branch)") }
                }
                .font(.caption2.monospaced())
                .foregroundStyle(Theme.onSurfaceVariant)
                .lineLimit(1)
            }
            Spacer(minLength: 4)
            VStack(alignment: .trailing, spacing: 4) {
                Text(row.lastActivity, format: .dateTime.hour().minute())
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(Theme.onSurfaceVariant)
                if row.restorable { Chip(String(localized: "restorable"), tone: .accent) }
            }
        }
        .padding(.vertical, 2)
    }
}

private struct SearchHitRow: View {
    let hit: SearchHit
    let name: String

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Image(systemName: hit.kind == .user ? "person.fill" : hit.kind == .tool ? "wrench.and.screwdriver" : "text.bubble")
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .font(.caption)
                Text(name).font(Theme.Fonts.label).lineLimit(1)
                if hit.live { Chip(String(localized: "live"), tone: .success) }
                Spacer(minLength: 0)
                if let at = hit.at {
                    Text(at, style: .relative).font(.caption2).foregroundStyle(Theme.onSurfaceVariant)
                }
            }
            Text(hit.snippet)
                .font(.subheadline)
                .foregroundStyle(Theme.onSurface)
                .lineLimit(3)
        }
        .padding(.vertical, 2)
        .contentShape(Rectangle())
    }
}

/// An ended session's conversation, read only, with Restore when it can
/// run again.
struct PastSessionView: View {
    @Environment(CoreStore.self) private var store
    @Environment(Router.self) private var router
    let ref: Router.PastRef
    @State private var timeline: SessionTimeline?
    @State private var box = PageBox()
    @State private var restoring = false

    var body: some View {
        ConversationView(
            content: timeline.map { .session($0) },
            person: store.state?.person,
            loadOlder: { Task { await loadOlder() } },
            core: store.core,
            page: box.page
        )
        .overlay {
            if let t = timeline, !t.loading, let why = t.available ? t.error : (t.unavailable ?? "") {
                ContentUnavailableView(String(localized: "No conversation to show"), systemImage: "text.bubble",
                                       description: Text(why.isEmpty ? String(localized: "Senate cannot read this session's transcript.") : why))
            } else if timeline?.loading != false {
                ProgressView()
            }
        }
        .navigationTitle(ref.row?.name ?? String(ref.sessionId.prefix(12)))
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            if ref.row?.restorable == true {
                ToolbarItem(placement: .primaryAction) {
                    Button {
                        Task { await restore() }
                    } label: {
                        if restoring { ProgressView() } else { Label(String(localized: "Restore"), systemImage: "arrow.clockwise") }
                    }
                    .disabled(!store.canControl || restoring)
                }
            }
        }
        .task(id: ref.sessionId) { await load() }
    }

    private func load() async {
        guard let core = store.core else { return }
        let t = SessionTimeline(sessionId: ref.sessionId)
        t.committee = ref.row?.committee
        timeline = t
        let id = ref.sessionId
        do {
            _ = try await t.readTail({ before in
                try await core.timeline(sessionId: id, before: before, limit: SessionTimeline.page)
            }, current: { timeline === t })
        } catch {
            t.loading = false
            t.error = store.describe(error)
        }
    }

    private func loadOlder() async {
        guard let core = store.core, let t = timeline else { return }
        let id = ref.sessionId
        try? await t.loadOlder({ before in
            try await core.timeline(sessionId: id, before: before, limit: SessionTimeline.page)
        }, current: { timeline === t })
    }

    private func restore() async {
        guard let row = ref.row else { return }
        restoring = true
        defer { restoring = false }
        let model = HistoryModel()
        model.store = store
        if await model.restore(row) { router.open(session: row.sessionId) }
    }
}
