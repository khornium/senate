import SwiftUI
import SenateCore

/// One committee as a ledger, read top to bottom in one scroll: where it
/// stands now (the brief's opening line), what waits on you there (answered
/// inline), what was decided (or, before anything is, what agents noted as
/// decided, marked unconfirmed), the questions still open, the work in
/// flight grouped by how it stands, and its members, one row per seat with
/// their duty and latest checkpoint. A section with nothing in it is not
/// drawn. The toolbar starts a session here. The page of no committee lists
/// the sessions on none.
struct CommitteePage: View {
    @Bindable var store: CoreStore
    let name: String
    @State private var spawn: SpawnTarget?
    @State private var governance = false
    @State private var allDecisions = false
    @State private var allQuestions = false

    /// How many decisions or questions show before "Show all".
    private static let most = 5

    var body: some View {
        let roster = store.roster.first { $0.committee == name }
        let group = store.state.groups.first { ($0.committee ?? "") == name }
        let sessions = (group?.sessions ?? []).filter { store.showInactive || $0.active }
        let committeeName = name.isEmpty ? nil : name
        let brief = committeeName.flatMap { CommitteeBriefs.shared.brief($0) }
        let prompts = committeeName.map { c in store.prompts.filter { $0.committee == c } } ?? []
        let approvals = committeeName.map { c in
            store.permissionsWaiting.compactMap { item -> ApprovalRequest? in
                guard item.committee == c, case let .approval(a) = item.kind else { return nil }
                return a
            }
        } ?? []
        let directWaiting = store.waitingByCommittee.first { $0.committee == name }?.items ?? []
        let directIds = Set(directWaiting.map(\.id))
        let incomingDesk = committeeName.map { c in
            store.docketEntries
                .filter { $0.targetCommittee == c }
                .map { Waiting(kind: .docket($0)) }
                .filter { !directIds.contains($0.id) }
        } ?? []
        let waiting = (directWaiting + incomingDesk).sorted { $0.since < $1.since }
        let needsYouKeys = Set(waiting.compactMap { item -> String? in
            if case let .thread(t) = item.kind { return t.key }
            return nil
        })
        let committeeThreads = committeeName.map { store.threads.threads($0) } ?? []
        let work = WorkLedger(
            inbox: store.state.inbox.filter { $0.committee == name && !needsYouKeys.contains($0.key) },
            listed: committeeThreads,
            excluding: needsYouKeys
        )
        let seats = Seat.all(roster: roster, sessions: sessions, store: store)
        let hiddenSeats = (roster?.members.count ?? 0) - (roster?.members.filter { store.showInactive || $0.active }.count ?? 0)
        let title = name.isEmpty ? L("sidebar.no_committee") : name
        let subtitle = roster.map(Self.subtitle)

        let rowInsets = EdgeInsets(
            top: 2,
            leading: max(0, PageLayout.margin - Theme.Space.s),
            bottom: 2,
            trailing: max(0, PageLayout.margin - Theme.Space.s)
        )
        let headerInsets = EdgeInsets(top: 18, leading: PageLayout.margin, bottom: 4, trailing: PageLayout.margin)
        let top = brief?.top.flatMap { $0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : $0 }
        let confirmed = !(brief?.decisions.isEmpty ?? true)
        let decisions = (confirmed ? brief?.decisions : brief?.decisionNotes) ?? []
        let questions = brief?.openQuestions ?? []
        let needsYouCount = prompts.count + approvals.count + waiting.count

        // Native NSTableView-backed List: virtualizes hundreds of approvals,
        // waiting items, threads and members instead of laying them all out eagerly.
        List {
            // Now: where things stand, coming back after a day or two.
            if let top, let committeeName {
                Section {
                    LedgerNow(text: top, committee: committeeName)
                        .listRowInsets(rowInsets)
                        .listRowSeparator(.hidden)
                        .listRowBackground(Color.clear)
                } header: {
                    PageSectionHeader(L("ledger.now"))
                        .listRowInsets(headerInsets)
                }
            }

            if needsYouCount > 0 {
                Section {
                    ForEach(prompts, id: \.sessionId) { session in
                        TerminalPromptCard(store: store, session: session)
                            .listRowInsets(rowInsets)
                            .listRowSeparator(.hidden)
                            .listRowBackground(Color.clear)
                    }
                    ForEach(approvals) { approval in
                        ApprovalCard(store: store, approval: approval)
                            .listRowInsets(rowInsets)
                            .listRowSeparator(.hidden)
                            .listRowBackground(Color.clear)
                    }
                    ForEach(waiting) { item in
                        NeedsYouLedgerRow(store: store, item: item)
                            .listRowInsets(rowInsets)
                            .listRowSeparator(.hidden)
                            .listRowBackground(Color.clear)
                    }
                } header: {
                    PageSectionHeader(L("ledger.needs_you"), count: needsYouCount, tint: Theme.attention)
                        .listRowInsets(headerInsets)
                }
                .listSectionSeparator(.hidden)
            }

            if let committeeName, !decisions.isEmpty {
                let shown = allDecisions ? decisions : Array(decisions.prefix(Self.most))
                Section {
                    ForEach(shown, id: \.seq) { line in
                        HStack(alignment: .firstTextBaseline, spacing: Theme.Space.s) {
                            LedgerLine(by: line.by, text: line.text, at: line.at, committee: committeeName)
                            if !confirmed, let core = store.core as? AppCore {
                                Button {
                                    Task {
                                        do {
                                            try await recordDecision(
                                                core: core,
                                                committee: committeeName,
                                                thread: nil,
                                                summary: line.text
                                            )
                                            await CommitteeBriefs.shared.load([committeeName], core: core, force: true)
                                        } catch {
                                            store.actionError = describe(error)
                                        }
                                    }
                                } label: {
                                    Label(LFallback("ledger.record_decision", "Record"), systemImage: "checkmark.seal")
                                        .font(.system(size: 11, weight: .medium))
                                }
                                .buttonStyle(.bordered)
                                .controlSize(.small)
                                .help(LFallback("ledger.record_decision_help", "Confirm and record as an official committee decision"))
                            }
                        }
                        .listRowInsets(rowInsets)
                        .listRowSeparator(.hidden)
                        .listRowBackground(Color.clear)
                    }
                    if decisions.count > Self.most {
                        ShowMoreRow(expanded: $allDecisions, total: decisions.count)
                            .listRowInsets(rowInsets)
                            .listRowSeparator(.hidden)
                            .listRowBackground(Color.clear)
                    }
                } header: {
                    PageSectionHeader(L("brief.decisions"), count: confirmed ? decisions.count : nil) {
                        if !confirmed {
                            UnconfirmedTag()
                        }
                    }
                    .listRowInsets(headerInsets)
                }
                .listSectionSeparator(.hidden)
            }

            if let committeeName, !questions.isEmpty {
                let shown = allQuestions ? questions : Array(questions.prefix(Self.most))
                Section {
                    ForEach(shown, id: \.seq) { line in
                        LedgerLine(by: line.by, text: line.text, at: line.at, committee: committeeName) {
                            store.openThread(committee: committeeName, root: line.seq)
                        }
                        .listRowInsets(rowInsets)
                        .listRowSeparator(.hidden)
                        .listRowBackground(Color.clear)
                    }
                    if questions.count > Self.most {
                        ShowMoreRow(expanded: $allQuestions, total: questions.count)
                            .listRowInsets(rowInsets)
                            .listRowSeparator(.hidden)
                            .listRowBackground(Color.clear)
                    }
                } header: {
                    PageSectionHeader(L("brief.open_questions"), count: questions.count, tint: Theme.attention)
                        .listRowInsets(headerInsets)
                }
                .listSectionSeparator(.hidden)
            }

            if let committeeName, !work.isEmpty {
                Section {
                    ForEach(WorkLedger.Band.allCases, id: \.self) { band in
                        let items = work.items(band)
                        if !items.isEmpty {
                            WorkBandLabel(band: band, count: items.count)
                                .listRowInsets(EdgeInsets(top: 6, leading: max(0, PageLayout.margin - Theme.Space.s), bottom: 0, trailing: max(0, PageLayout.margin - Theme.Space.s)))
                                .listRowSeparator(.hidden)
                                .listRowBackground(Color.clear)
                            ForEach(items.prefix(WorkLedger.shown)) { item in
                                Group {
                                    switch item.source {
                                    case let .inbox(row): WorkRow(store: store, row: row)
                                    case let .listed(thread): CommitteeThreadRow(store: store, thread: thread)
                                    }
                                }
                                .listRowInsets(rowInsets)
                                .listRowSeparator(.hidden)
                                .listRowBackground(Color.clear)
                            }
                        }
                    }
                } header: {
                    PageSectionHeader(L("ledger.work"), count: work.count) {
                        if work.truncated || store.threads.more.contains(committeeName)
                            || committeeThreads.contains(where: { $0.state == "archived" }) {
                            Button(L("sidebar.threads_all")) {
                                store.place = .threads(committeeName)
                            }
                            .buttonStyle(.plain)
                            .font(Theme.Fonts.row)
                            .foregroundStyle(Theme.primary)
                        }
                    }
                    .listRowInsets(headerInsets)
                }
                .listSectionSeparator(.hidden)
            }

            if !seats.isEmpty {
                Section {
                    ForEach(seats) { seat in
                        SeatRow(store: store, seat: seat, committee: committeeName, brief: brief)
                            .listRowInsets(rowInsets)
                            .listRowSeparator(.hidden)
                            .listRowBackground(Color.clear)
                    }
                } header: {
                    PageSectionHeader(L("committees.members"), count: seats.count) {
                        InactiveNote(
                            store: store,
                            hidden: roster != nil ? hiddenSeats : (group?.sessions.count ?? 0) - sessions.count
                        )
                    }
                    .listRowInsets(headerInsets)
                }
                .listSectionSeparator(.hidden)
            }

            if top == nil && needsYouCount == 0 && decisions.isEmpty && questions.isEmpty
                && work.isEmpty && seats.isEmpty {
                QuietLine(name.isEmpty ? L("sidebar.no_sessions") : L("ledger.quiet"))
                    .listRowInsets(rowInsets)
                    .listRowSeparator(.hidden)
                    .listRowBackground(Color.clear)
            }
        }
        .listStyle(.plain)
        .scrollContentBackground(.hidden)
        .scrollIndicators(.automatic)
        .scrollEdgeEffectStyle(.soft, for: .top)
        .transaction {
            $0.animation = nil
            $0.disablesAnimations = true
        }
        .environment(\.mentionCommittee, committeeName)
        .navigationTitle(title)
        .navigationSubtitle(subtitle ?? "")
        .toolbar {
            if store.focusedThread == nil {
                ToolbarItem(placement: .navigation) {
                    TitleBlock(title: title, subtitle: subtitle)
                        .opacity(store.split != nil && store.splitFocused ? 0.65 : 1)
                }
                .sharedBackgroundVisibility(.hidden)
                ToolbarSpacer(.flexible)
                if let committeeName {
                    ToolbarItem(placement: .primaryAction) {
                        Button { spawn = SpawnTarget(committee: committeeName) } label: {
                            Label(L("sidebar.new_session_menu"), systemImage: "plus")
                        }
                        .help(L("sidebar.new_session", committeeName))
                        .disabled(!store.state.online)
                        .accessibilityIdentifier("committee-spawn")
                    }
                    ToolbarItem(placement: .primaryAction) {
                        Button { governance = true } label: {
                            Label(L("governance.button"), systemImage: "building.columns")
                        }
                        .help(L("governance.help", committeeName))
                        .disabled(!store.state.online)
                        .accessibilityIdentifier("committee-governance")
                    }
                    ToolbarItem(placement: .primaryAction) {
                        Menu {
                            Button { spawn = SpawnTarget(committee: committeeName) } label: {
                                Label(L("sidebar.new_session_menu"), systemImage: "plus.circle")
                            }
                            .disabled(!store.state.online)
                            Button { store.place = .threads(committeeName) } label: {
                                Label(L("sidebar.threads_all"), systemImage: "text.bubble")
                            }
                            Divider()
                            Toggle(isOn: $store.showInactive) {
                                Label(L("roster.show_inactive"), systemImage: "eye")
                            }
                            if let chair = roster?.chairId {
                                Divider()
                                Button { Mentions.copyText("[senator::\(chair)]") } label: {
                                    Label(L("mention.copy", "[senator::\(chair)]"), systemImage: "doc.on.doc")
                                }
                            }
                        } label: {
                            Label(L("committees.menu"), systemImage: "ellipsis")
                        }
                        .menuIndicator(.hidden)
                        .help(L("committees.menu"))
                        .accessibilityIdentifier("committee-menu")
                    }
                }
            }
        }
        .sheet(item: $spawn) { target in
            SpawnSessionSheet(store: store, target: target)
        }
        .sheet(isPresented: $governance) {
            if let committeeName { GovernanceSheet(store: store, committee: committeeName) }
        }
        .task(id: name) {
            allDecisions = false
            allQuestions = false
            if let committeeName, store.state.online {
                await CommitteeBriefs.shared.load([committeeName], core: store.core, force: true)
                await store.threads.loadIfNeeded(committeeName)
            }
        }
    }

    /// `Chair: ledger · 2 active`, under the committee's name in the title bar.
    static func subtitle(_ roster: RosterCommittee) -> String {
        let chair = roster.chairId.map { id in
            L("committees.subtitle_chair", roster.chairDisplayName ?? Mentions.shared.plain(
                "[senator::\(id)]", committee: roster.committee))
        } ?? L("senates.no_chair")
        return "\(chair) · \(L("committees.active", Int64(roster.activeMembers)))"
    }
}

/// The page's name and what it is, where the title bar puts a window's
/// title: the window's own title item is removed for the app's pages.
struct TitleBlock: View {
    let title: String
    var subtitle: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text(verbatim: title)
                .font(.headline)
                .lineLimit(1)
            if let subtitle, !subtitle.isEmpty {
                Text(verbatim: subtitle)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
        }
        .padding(.horizontal, Theme.Space.xs)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isHeader)
    }
}

/// A full-width page's side margin.
enum PageLayout {
    static let margin: CGFloat = 20
}

/// Section header matching `PageGroup`'s heading for native `List` sections.
private struct PageSectionHeader<Accessory: View>: View {
    let title: String
    var count: Int?
    var tint: Color = Theme.onSurfaceVariant
    @ViewBuilder let accessory: Accessory

    init(_ title: String, count: Int? = nil, tint: Color = Theme.onSurfaceVariant,
         @ViewBuilder accessory: () -> Accessory) {
        self.title = title
        self.count = count
        self.tint = tint
        self.accessory = accessory()
    }

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Text(verbatim: title)
                .font(Theme.Fonts.label)
                .foregroundStyle(tint)
                .accessibilityAddTraits(.isHeader)
            if let count, count > 0 {
                Text(verbatim: "\(count)")
                    .font(Theme.Fonts.meta)
                    .monospacedDigit()
                    .foregroundStyle(Theme.onSurfaceVariant.opacity(0.8))
            }
            Spacer(minLength: Theme.Space.m)
            accessory
        }
        .padding(.horizontal, Theme.Space.s)
        .padding(.bottom, 2)
    }
}

private extension PageSectionHeader where Accessory == EmptyView {
    init(_ title: String, count: Int? = nil, tint: Color = Theme.onSurfaceVariant) {
        self.init(title, count: count, tint: tint) { EmptyView() }
    }
}

/// A titled group of a full-width page: a quiet heading with its count and
/// an accessory on the right, then its rows.
struct PageGroup<Content: View, Accessory: View>: View {
    let title: String
    var count: Int?
    var tint: Color = Theme.onSurfaceVariant
    @ViewBuilder let content: Content
    @ViewBuilder let accessory: Accessory

    init(_ title: String, count: Int? = nil, tint: Color = Theme.onSurfaceVariant,
         @ViewBuilder content: () -> Content, @ViewBuilder accessory: () -> Accessory) {
        self.title = title
        self.count = count
        self.tint = tint
        self.content = content()
        self.accessory = accessory()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(verbatim: title)
                    .font(Theme.Fonts.label)
                    .foregroundStyle(tint)
                    .accessibilityAddTraits(.isHeader)
                if let count, count > 0 {
                    Text(verbatim: "\(count)")
                        .font(Theme.Fonts.meta)
                        .monospacedDigit()
                        .foregroundStyle(Theme.onSurfaceVariant.opacity(0.8))
                }
                Spacer(minLength: Theme.Space.m)
                accessory
            }
            .padding(.horizontal, Theme.Space.s)
            .padding(.bottom, 2)
            .overlay(alignment: .bottom) { Hairline() }
            content
        }
    }
}

extension PageGroup where Accessory == EmptyView {
    init(_ title: String, count: Int? = nil, tint: Color = Theme.onSurfaceVariant,
         @ViewBuilder content: () -> Content) {
        self.init(title, count: count, tint: tint, content: content) { EmptyView() }
    }
}

/// Rows one under another, a hairline between each, inset to where the
/// rows' text starts.
struct Hairlines<Data: RandomAccessCollection, ID: Hashable, Row: View>: View {
    let data: Data
    let id: KeyPath<Data.Element, ID>
    var inset: CGFloat
    @ViewBuilder let row: (Data.Element) -> Row

    init(_ data: Data, id: KeyPath<Data.Element, ID>, inset: CGFloat = Theme.Space.s,
         @ViewBuilder row: @escaping (Data.Element) -> Row) {
        self.data = data
        self.id = id
        self.inset = inset
        self.row = row
    }

    var body: some View {
        let first = data.first?[keyPath: id]
        VStack(alignment: .leading, spacing: 0) {
            ForEach(data, id: id) { element in
                row(element)
                    .overlay(alignment: .top) {
                        if element[keyPath: id] != first {
                            Hairline().padding(.leading, inset)
                        }
                    }
            }
        }
    }
}

/// The thinnest line the screen draws, in the separator colour.
struct Hairline: View {
    @Environment(\.displayScale) private var scale

    var body: some View {
        Rectangle()
            .fill(Theme.outline)
            .frame(height: 1 / max(scale, 1))
            .accessibilityHidden(true)
    }
}

/// One quiet line where a group has nothing.
private struct QuietLine: View {
    let text: String
    init(_ text: String) { self.text = text }

    var body: some View {
        Text(verbatim: text)
            .font(Theme.Fonts.meta)
            .foregroundStyle(Theme.onSurfaceVariant)
            .padding(.horizontal, Theme.Space.s)
            .padding(.vertical, Theme.Space.xs)
    }
}


// MARK: - Ledger

/// The brief's opening line: where the committee stands right now.
private struct LedgerNow: View {
    let text: String
    let committee: String

    var body: some View {
        Text(LedgerText.attributed(text, committee: committee))
            .font(Theme.Fonts.reading)
            .foregroundStyle(.primary)
            .lineLimit(6)
            .fixedSize(horizontal: false, vertical: true)
            .textSelection(.enabled)
            .padding(.horizontal, Theme.Space.s)
            .padding(.vertical, Theme.Space.xs)
            .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// A brief's words as people read them: mentions as names, its inline
/// Markdown (bold, code, links) drawn rather than spelled out.
enum LedgerText {
    static func plain(_ text: String, committee: String?) -> String {
        Mentions.shared.plain(text, committee: committee)
    }

    static func attributed(_ text: String, committee: String?) -> AttributedString {
        let plain = plain(text, committee: committee)
        let options = AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        return (try? AttributedString(markdown: plain, options: options)) ?? AttributedString(plain)
    }
}

/// "Noted by agents · unconfirmed": what the Decisions section holds while
/// no one has confirmed a decision.
struct UnconfirmedTag: View {
    var body: some View {
        Label(L("ledger.unconfirmed"), systemImage: "questionmark.circle")
            .labelStyle(.titleAndIcon)
            .font(Theme.Fonts.meta)
            .foregroundStyle(Theme.attention)
            .help(L("ledger.unconfirmed_help"))
    }
}

/// A decision, a note or a question: its words, then who and when. A
/// click opens it where there is somewhere to open (a question's thread),
/// else shows all of it.
private struct LedgerLine: View {
    let by: String
    let text: String
    let at: Date
    let committee: String
    var open: (() -> Void)?
    @State private var expanded = false
    @State private var hovered = false

    var body: some View {
        Button {
            if let open { open() } else { expanded.toggle() }
        } label: {
            HStack(alignment: .firstTextBaseline, spacing: Theme.Space.s) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(LedgerText.attributed(text, committee: committee))
                        .font(Theme.Fonts.row)
                        .foregroundStyle(.primary)
                        .multilineTextAlignment(.leading)
                        .lineLimit(expanded ? nil : 2)
                        .fixedSize(horizontal: false, vertical: expanded)
                    Text(verbatim: LedgerText.plain(by, committee: committee))
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                Spacer(minLength: Theme.Space.s)
                Ago(date: at)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(.secondary)
                if open != nil {
                    Image(systemName: "chevron.right")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(.tertiary)
                        .accessibilityHidden(true)
                }
            }
            .padding(.horizontal, Theme.Space.s)
            .padding(.vertical, 6)
            .background(hovered ? Theme.containerHigh : .clear, in: RoundedRectangle(cornerRadius: 6))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { hovered = $0 }
        .contextMenu {
            if let open { Button(L("approvals.open_thread"), action: open) }
            Button(L("ledger.copy_text")) { Mentions.copyText(LedgerText.plain(text, committee: committee)) }
        }
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isButton)
    }
}

/// "Show all 12" / "Show fewer" under a long section.
private struct ShowMoreRow: View {
    @Binding var expanded: Bool
    let total: Int

    var body: some View {
        Button {
            expanded.toggle()
        } label: {
            Text(verbatim: expanded ? L("ledger.show_fewer") : L("ledger.show_all", Int64(total)))
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.primary)
        }
        .buttonStyle(.plain)
        .padding(.horizontal, Theme.Space.s)
    }
}

/// A thread waiting on you, with its answer inline: Accept & Close when
/// delivered work waits on your acceptance (the row's own button), else
/// Reply, which opens the thread with the keyboard in its reply box.
private struct NeedsYouLedgerRow: View {
    let store: CoreStore
    let item: Waiting
    @State private var hovering = false

    var body: some View {
        ZStack(alignment: .trailing) {
            WaitingRow(store: store, item: item)
                .contextMenu {
                    if case let .thread(t) = item.kind {
                        if !t.awaitingAcceptance {
                            Button(L("inbox.reply")) {
                                store.openThreadFocus(committee: t.committee, seq: t.root)
                            }
                            .disabled(store.isBusy(t.key) || !store.state.online)
                            Divider()
                        }
                        InboxThreadContextMenu(store: store, thread: t)
                    }
                }
                .accessibilityActions {
                    if case let .thread(t) = item.kind, !t.awaitingAcceptance {
                        Button(L("inbox.reply")) {
                            store.openThreadFocus(committee: t.committee, seq: t.root)
                        }
                        .disabled(store.isBusy(t.key) || !store.state.online)
                    }
                }
            if case let .thread(t) = item.kind, !t.awaitingAcceptance, hovering {
                RowIconButton(
                    symbol: "arrowshape.turn.up.left",
                    label: L("inbox.reply")
                ) {
                    store.openThreadFocus(committee: t.committee, seq: t.root)
                }
                .help(L("ledger.reply_help"))
                .disabled(store.isBusy(t.key) || !store.state.online)
                .padding(.trailing, Theme.Space.s)
                .background(Theme.surface.opacity(0.92), in: RoundedRectangle(cornerRadius: 6, style: .continuous))
            }
        }
        .onHover { hovering = $0 }
    }
}

// MARK: - Work

/// The committee's work in flight, by how it stands: blocked first, then
/// delivered work waiting on acceptance, then what is in progress. Threads
/// waiting on you are under Needs You, not here; archived ones are on the
/// threads page.
struct WorkLedger {
    enum Band: CaseIterable {
        case blocked, awaiting, inProgress

        var title: String {
            switch self {
            case .blocked: L("ledger.blocked")
            case .awaiting: L("thread.pending_acceptance")
            case .inProgress: L("ledger.in_progress")
            }
        }

        var symbol: String {
            switch self {
            case .blocked: "exclamationmark.octagon"
            case .awaiting: "checkmark.seal"
            case .inProgress: "arrow.triangle.2.circlepath"
            }
        }

        var tint: Color {
            switch self {
            case .blocked: Theme.danger
            case .awaiting: Theme.attention
            case .inProgress: Theme.onSurfaceVariant
            }
        }
    }

    enum Source {
        /// A thread in the inbox: its phase, artifacts and hand-off known.
        case inbox(InboxThread)
        /// A thread of the committee no inbox holds.
        case listed(CommitteeThread)
    }

    struct Item: Identifiable {
        let id: String
        let source: Source
    }

    /// Rows a band shows; the rest are on the threads page.
    static let shown = 8

    private var bands: [Band: [Item]] = [:]

    init(inbox: [InboxThread], listed: [CommitteeThread], excluding: Set<String>) {
        var seen = excluding
        for row in inbox where row.state != "archived" {
            guard seen.insert(row.key).inserted else { continue }
            bands[Self.band(row), default: []].append(Item(id: row.key, source: .inbox(row)))
        }
        for thread in listed where thread.state != "archived" {
            let key = "\(thread.committee):\(thread.root)"
            guard seen.insert(key).inserted else { continue }
            let band: Band = thread.escalatedTo != nil || thread.state == "suspended" ? .blocked : .inProgress
            bands[band, default: []].append(Item(id: key, source: .listed(thread)))
        }
    }

    static func band(_ row: InboxThread) -> Band {
        if row.awaitingAcceptance { return .awaiting }
        if row.escalated || row.escalatedTo != nil || row.triage == "needs_human" || row.state == "suspended" {
            return .blocked
        }
        return .inProgress
    }

    func items(_ band: Band) -> [Item] { bands[band] ?? [] }
    var count: Int { bands.values.reduce(0) { $0 + $1.count } }
    var isEmpty: Bool { count == 0 }
    /// Some band has more than it shows.
    var truncated: Bool { bands.values.contains { $0.count > Self.shown } }
}

/// A band's name over its rows: `Blocked 2`.
private struct WorkBandLabel: View {
    let band: WorkLedger.Band
    let count: Int

    var body: some View {
        HStack(spacing: 5) {
            Image(systemName: band.symbol)
                .foregroundStyle(band.tint)
                .accessibilityHidden(true)
            Text(verbatim: band.title)
                .foregroundStyle(.secondary)
            Text(verbatim: "\(count)")
                .monospacedDigit()
                .foregroundStyle(.tertiary)
        }
        .font(Theme.Fonts.meta.weight(.semibold))
        .padding(.horizontal, Theme.Space.s)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isHeader)
    }
}

/// A thread in flight: its title, then `#57 · staging-verified · alice →
/// bob`, its artifacts, and where its work went downstream.
private struct WorkRow: View {
    let store: CoreStore
    let row: InboxThread
    @State private var hovered = false

    var body: some View {
        let c = row.committee
        let handoff = [row.owner, row.nextOwner]
            .compactMap { $0.map { Mentions.shared.plain($0, committee: c) } }
            .joined(separator: " → ")
        let meta = ["#\(row.root)", row.phase ?? row.stateLabel, handoff.isEmpty ? nil : handoff]
            .compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: " · ")
        HStack(alignment: .top, spacing: Theme.Space.s) {
            Button { store.openThreadFocus(committee: c, seq: row.root) } label: {
                VStack(alignment: .leading, spacing: 3) {
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        Text(verbatim: Mentions.shared.plain(row.title, committee: c))
                            .font(Theme.Fonts.text.weight(row.unread ? .semibold : .regular))
                            .foregroundStyle(.primary)
                            .lineLimit(1)
                        Spacer(minLength: Theme.Space.s)
                        Ago(date: row.since)
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(.secondary)
                    }
                    Text(verbatim: meta)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                    if !row.artifacts.isEmpty {
                        ArtifactStrip(artifacts: row.artifacts)
                    }
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityElement(children: .combine)
            .accessibilityAddTraits(.isButton)

        }
        .overlay(alignment: .bottomTrailing) {
            if let downstream = row.linkedDownstream {
                DownstreamLink(store: store, downstream: downstream)
            }
        }
        .padding(.horizontal, Theme.Space.s)
        .padding(.vertical, 7)
        .background(hovered ? Theme.containerHigh : .clear, in: RoundedRectangle(cornerRadius: 8))
        .onHover { hovered = $0 }
        .contextMenu {
            InboxThreadContextMenu(store: store, thread: row)
            Divider()
            Button(L("mention.copy", "#\(row.root)")) { Mentions.copyText("#\(row.root)") }
        }
    }
}

/// A thread's artifacts in a line: `commit 1a2b3c4`, `pr 42`, …
struct ArtifactStrip: View {
    let artifacts: [ArtifactItem]
    var most = 3

    var body: some View {
        HStack(spacing: 4) {
            ForEach(Array(artifacts.prefix(most).enumerated()), id: \.offset) { _, artifact in
                Text(verbatim: "\(artifact.label) \(artifact.value)")
                    .font(.system(size: 10.5, design: .monospaced))
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .padding(.horizontal, 5)
                    .padding(.vertical, 1.5)
                    .background(Theme.containerHigh, in: RoundedRectangle(cornerRadius: 4))
                    .textSelection(.enabled)
            }
            if artifacts.count > most {
                Text(verbatim: "+\(artifacts.count - most)")
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(.tertiary)
            }
        }
    }
}

/// Where a thread's work went on: `↳ qa #88 · processing · 2/5`.
private struct DownstreamLink: View {
    let store: CoreStore
    let downstream: LinkedDownstreamView

    var body: some View {
        let d = downstream
        let steps = d.stepsTotal > 0 ? " · \(d.stepsDone)/\(d.stepsTotal)" : ""
        Button {
            store.openThread(committee: d.committee, root: d.root)
        } label: {
            Label {
                Text(verbatim: "\(d.committee) #\(d.root) · \(d.phase ?? d.stateLabel)\(steps)")
            } icon: {
                Image(systemName: "arrow.turn.down.right")
            }
            .font(Theme.Fonts.meta)
            .foregroundStyle(Theme.primary)
            .lineLimit(1)
        }
        .buttonStyle(.plain)
        .help(L("thread.downstream"))
    }
}

// MARK: - Members

/// One seat of the committee: a member of its roster, with the session on
/// this Mac when there is one, or a session here no roster names.
struct Seat: Identifiable {
    let id: String
    let name: String
    /// `[senator::id]`.
    let mention: String
    let senatorId: String
    let session: SessionLine?
    let chair: Bool
    let active: Bool
    let presence: String?

    /// The roster's members (shown ones), each with its session, then the
    /// sessions no member claims: the chair first, then who needs you,
    /// then the active, then by name.
    @MainActor static func all(roster: RosterCommittee?, sessions: [SessionLine], store: CoreStore) -> [Seat] {
        var seats: [Seat] = []
        var claimed = Set<String>()
        for member in roster?.members ?? [] where store.showInactive || member.active {
            let mention = "[senator::\(member.senatorId)]"
            let session = member.sessionId.flatMap { store.session($0) }
                ?? sessions.first { $0.mention == mention }
            if let session { claimed.insert(session.sessionId) }
            seats.append(Seat(
                id: "member:\(member.senatorId)",
                name: member.displayName,
                mention: mention,
                senatorId: member.senatorId,
                session: session,
                chair: member.senatorId == roster?.chairId,
                active: member.active,
                presence: member.statusTitle ?? member.sessionState
            ))
        }
        for session in sessions where !claimed.contains(session.sessionId) {
            seats.append(Seat(
                id: "session:\(session.sessionId)",
                name: session.shortDisplayName(in: roster?.committee ?? session.committee),
                mention: session.mention,
                senatorId: Mentions.id(session.mention),
                session: session,
                chair: session.chair,
                active: session.active,
                presence: nil
            ))
        }
        return seats.sorted { a, b in
            if a.chair != b.chair { return a.chair }
            let na = a.session?.status == .needsYou, nb = b.session?.status == .needsYou
            if na != nb { return na }
            if a.active != b.active { return a.active }
            return a.name.localizedStandardCompare(b.name) == .orderedAscending
        }
    }
}

extension CoreStore {
    /// A senator's duty on a committee, when the Senate says it has one.
    func duty(of senatorId: String, in committee: String?) -> String? {
        guard let committee else { return nil }
        let duty = state.senates.lazy.flatMap(\.committees)
            .first { $0.committee == committee && $0.agent == senatorId }?.duty
        return duty.flatMap { $0.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty ? nil : $0 }
    }

    /// The threads on `committee` a senator owns or is handed next, not
    /// archived: from the inbox (with their phase), then the committee's
    /// own list.
    func work(of mention: String, in committee: String) -> [WorkLedger.Item] {
        let id = Mentions.id(mention)
        func mine(_ who: String?) -> Bool { who.map { Mentions.id($0) == id } ?? false }
        var seen = Set<String>()
        var items: [WorkLedger.Item] = []
        for row in state.inbox where row.committee == committee && row.state != "archived"
            && (mine(row.owner) || mine(row.nextOwner)) {
            if seen.insert(row.key).inserted { items.append(.init(id: row.key, source: .inbox(row))) }
        }
        for t in threads.threads(committee) where t.state != "archived" && mine(t.owner) {
            let key = "\(t.committee):\(t.root)"
            if seen.insert(key).inserted { items.append(.init(id: key, source: .listed(t))) }
        }
        return items
    }

    /// All threads in `committee` involving `mention` (as sender, addressee,
    /// owner, nextOwner, escalated target, takeover, or last author), both
    /// active and archived, sorted newest-first.
    func threadsInvolving(mention: String, in committee: String) -> [WorkLedger.Item] {
        let id = Mentions.id(mention)
        func involves(_ who: String?) -> Bool {
            guard let who, !who.isEmpty else { return false }
            return Mentions.id(who) == id
        }
        var seen = Set<String>()
        var entries: [(item: WorkLedger.Item, date: Date, seq: UInt64)] = []
        for row in state.inbox where row.committee == committee {
            let hit = involves(row.from)
                || involves(row.onBehalfOf)
                || row.to.contains(where: { involves($0) })
                || involves(row.owner)
                || involves(row.nextOwner)
                || involves(row.escalatedTo)
                || involves(row.takeover)
            if hit, seen.insert(row.key).inserted {
                entries.append((.init(id: row.key, source: .inbox(row)), row.since, row.updated))
            }
        }
        for t in threads.threads(committee) {
            let hit = involves(t.opener)
                || t.addressees.contains(where: { involves($0) })
                || involves(t.owner)
                || involves(t.escalatedTo)
                || involves(t.takeover)
                || involves(t.lastAuthor)
            let key = "\(t.committee):\(t.root)"
            if hit, seen.insert(key).inserted {
                entries.append((.init(id: key, source: .listed(t)), t.lastAt ?? .distantPast, t.lastSeq))
            }
        }
        entries.sort { a, b in
            if a.date != b.date { return a.date > b.date }
            return a.seq > b.seq
        }
        return entries.map(\.item)
    }
}

/// A seat on the committee page: who, their duty and how they are; their
/// latest checkpoint in a line (marked stale when a question came after
/// it unanswered); Open and Resume a click away. Disclosed, the checkpoint
/// in full: progress, the decisions and open questions they noted, the
/// branch it was taken on.
private struct SeatRow: View {
    let store: CoreStore
    let seat: Seat
    let committee: String?
    let brief: CommitteeBrief?
    @State private var expanded = false
    @State private var hovered = false

    var body: some View {
        let checkpoint = brief?.checkpoint(for: seat.mention)
        let duty = store.duty(of: seat.senatorId, in: committee)
        let notes = brief?.decisionNotes.filter { $0.by == seat.mention } ?? []
        let open = brief?.openQuestions.filter { $0.by == seat.mention } ?? []
        let discloses = checkpoint != nil || !notes.isEmpty || !open.isEmpty
        VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .center, spacing: Theme.Space.s) {
                Button {
                    if discloses { expanded.toggle() } else if let s = seat.session { store.place = .session(s.sessionId) }
                } label: {
                    HStack(alignment: .center, spacing: Theme.Space.s) {
                        mark
                        VStack(alignment: .leading, spacing: 2) {
                            headline(duty: duty)
                            if let checkpoint {
                                CheckpointSummary(line: checkpoint, committee: committee)
                            }
                        }
                        Spacer(minLength: Theme.Space.s)
                    }
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .disabled(!discloses && seat.session == nil)
                actions
                if discloses {
                    Button {
                        expanded.toggle()
                    } label: {
                        Image(systemName: "chevron.right")
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(.secondary)
                            .rotationEffect(.degrees(expanded ? 90 : 0))
                            .frame(width: 24, height: 24)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help(expanded ? L("ledger.hide_checkpoint") : L("ledger.show_checkpoint"))
                    .accessibilityLabel(expanded ? L("ledger.hide_checkpoint") : L("ledger.show_checkpoint"))
                }
            }
            if expanded {
                CheckpointDetail(
                    store: store, committee: committee, checkpoint: checkpoint,
                    branch: checkpoint?.branch ?? seat.session?.branch, notes: notes, open: open
                )
                .padding(.leading, 28)
            }
        }
        .padding(.horizontal, Theme.Space.s)
        .padding(.vertical, 7)
        .background(hovered ? Theme.containerHigh : .clear, in: RoundedRectangle(cornerRadius: 8))
        .onHover { hovered = $0 }
        .help(seat.session?.dir ?? seat.mention)
        .contextMenu {
            if let session = seat.session {
                Button(L("approvals.open_session")) { store.place = .session(session.sessionId) }
                if let h = session.hosted {
                    Divider()
                    SessionActions(store: store, hosted: h, style: .menu)
                }
                Divider()
                CopySenator(label: session.hosted?.label, mention: session.mention)
            } else {
                Button(L("mention.copy", seat.mention)) { Mentions.copyText(seat.mention) }
            }
        }
        .accessibilityElement(children: .contain)
    }

    @ViewBuilder private var mark: some View {
        if let session = seat.session {
            SessionMark(runtime: session.runtime, status: session.status)
        } else {
            StatusDot(online: seat.active, size: 7)
                .frame(width: 20, height: 20)
                .accessibilityHidden(true)
        }
    }

    private func headline(duty: String?) -> some View {
        let status = seat.session?.statusLabel ?? seat.presence ?? L(seat.active ? "a11y.online" : "roster.inactive")
        return HStack(alignment: .firstTextBaseline, spacing: 6) {
            Text(verbatim: seat.name)
                .font(Theme.Fonts.text.weight(seat.active ? .medium : .regular))
                .foregroundStyle(seat.active ? .primary : .secondary)
                .lineLimit(1)
            if seat.chair {
                Image(systemName: "crown")
                    .font(.system(size: 10, weight: .medium))
                    .foregroundStyle(Theme.attention)
                    .accessibilityLabel(L("committees.chair"))
                    .help(L("committees.chair"))
            }
            if let session = seat.session, session.sessionId == store.secretarySession?.sessionId {
                Image(systemName: "sparkles")
                    .font(.system(size: 10, weight: .medium))
                    .foregroundStyle(Theme.primary)
                    .accessibilityLabel(L("inspector.role_secretary"))
            }
            if let duty {
                Text(verbatim: duty)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .layoutPriority(-1)
                    .help(L("ledger.duty"))
            }
            Spacer(minLength: Theme.Space.xs)
            Text(verbatim: status)
                .font(Theme.Fonts.meta)
                .foregroundStyle(seat.session?.status == .needsYou ? Theme.attention : .secondary)
                .lineLimit(1)
            if let session = seat.session {
                Ago(date: session.lastActivity)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(.secondary)
            }
        }
    }

    /// Open the session; Resume one that is stopped.
    @ViewBuilder private var actions: some View {
        if let session = seat.session {
            if let h = session.hosted, !h.running {
                Button {
                    Task { _ = await store.resumeAny(h) }
                } label: {
                    Label(L("session.resume"), systemImage: "play.fill")
                }
                .controlSize(.small)
                .help(L("session.resume_help"))
                .disabled(store.isBusy("session:\(h.label)") || !store.state.online)
            }
            Button {
                store.place = .session(session.sessionId)
            } label: {
                Image(systemName: "arrow.right.circle.fill")
                    .font(.system(size: 14))
                    .symbolRenderingMode(.hierarchical)
                    .foregroundStyle(.secondary)
                    .frame(width: 24, height: 24)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .help(L("inspector.open_session", seat.name))
            .accessibilityLabel(L("inspector.open_session", seat.name))
        }
    }
}

/// A checkpoint in a line: `↻` when a question came after it unanswered.
struct CheckpointSummary: View {
    let line: CheckpointLine
    let committee: String?

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 4) {
            if line.stale {
                Label(L("brief.stale"), systemImage: "clock.arrow.circlepath")
                    .labelStyle(.titleAndIcon)
                    .font(Theme.Fonts.chip)
                    .foregroundStyle(Theme.attention)
                    .help(L("brief.stale_help"))
            }
            Text(verbatim: LedgerText.plain(line.summary, committee: committee))
                .font(Theme.Fonts.meta)
                .foregroundStyle(.secondary)
                .lineLimit(1)
            Text(verbatim: "·").foregroundStyle(.tertiary).font(Theme.Fonts.meta).accessibilityHidden(true)
            Ago(date: line.at)
                .font(Theme.Fonts.meta)
                .foregroundStyle(.tertiary)
        }
        .accessibilityElement(children: .combine)
    }
}

/// A checkpoint in full, read when disclosed: what was done and is next,
/// the decisions and questions its agent noted, the branch.
private struct CheckpointDetail: View {
    let store: CoreStore
    let committee: String?
    let checkpoint: CheckpointLine?
    let branch: String?
    let notes: [BriefLine]
    let open: [BriefLine]

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            if let checkpoint, let committee {
                part(L("ledger.progress")) {
                    CheckpointBody(store: store, committee: committee, line: checkpoint)
                }
            }
            if !notes.isEmpty {
                part(L("brief.decisions")) {
                    ForEach(notes, id: \.seq) { note in
                        Text(LedgerText.attributed(note.text, committee: committee))
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(.primary)
                            .fixedSize(horizontal: false, vertical: true)
                            .textSelection(.enabled)
                    }
                }
            }
            if !open.isEmpty {
                part(L("ledger.open")) {
                    ForEach(open, id: \.seq) { q in
                        Button {
                            if let committee { store.openThread(committee: committee, root: q.seq) }
                        } label: {
                            Text(verbatim: LedgerText.plain(q.text, committee: committee))
                                .font(Theme.Fonts.meta)
                                .foregroundStyle(Theme.primary)
                                .multilineTextAlignment(.leading)
                                .lineLimit(2)
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
            HStack(spacing: Theme.Space.m) {
                if let branch, !branch.isEmpty {
                    Label(branch, systemImage: "arrow.triangle.branch")
                        .font(.system(size: 11, design: .monospaced))
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                }
                if let checkpoint, let committee {
                    Button {
                        store.openThread(committee: committee, root: checkpoint.seq)
                    } label: {
                        Text(verbatim: L("ledger.open_checkpoint", Int64(checkpoint.seq)))
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(Theme.primary)
                    }
                    .buttonStyle(.plain)
                }
            }
        }
        .padding(Theme.Space.s)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.container, in: RoundedRectangle(cornerRadius: Theme.Radius.code))
    }

    private func part<Content: View>(_ title: String, @ViewBuilder content: () -> Content) -> some View {
        VStack(alignment: .leading, spacing: 3) {
            Text(verbatim: title)
                .font(Theme.Fonts.chip)
                .foregroundStyle(.secondary)
                .textCase(.uppercase)
                .accessibilityAddTraits(.isHeader)
            content()
        }
    }
}

/// A checkpoint's own words, read from the log the first time they are
/// shown; its one-line summary until then, or if they cannot be read.
private struct CheckpointBody: View {
    let store: CoreStore
    let committee: String
    let line: CheckpointLine

    var body: some View {
        let text = CheckpointBodies.shared.body(committee: committee, seq: line.seq) ?? line.summary
        Text(LedgerText.attributed(text, committee: committee))
            .font(Theme.Fonts.meta)
            .foregroundStyle(.primary)
            .fixedSize(horizontal: false, vertical: true)
            .textSelection(.enabled)
            .task(id: line.seq) {
                await CheckpointBodies.shared.load(committee: committee, seq: line.seq, core: store.core)
            }
    }
}

/// Checkpoints' words as read from the log, by `committee:seq`: a
/// checkpoint never changes, so each is read once.
@MainActor @Observable
final class CheckpointBodies {
    static let shared = CheckpointBodies()

    private(set) var bodies: [String: String] = [:]
    @ObservationIgnored private var reading: Set<String> = []

    func body(committee: String, seq: UInt64) -> String? {
        bodies["\(committee):\(seq)"]
    }

    func load(committee: String, seq: UInt64, core: (any AppCoreProtocol)?) async {
        let key = "\(committee):\(seq)"
        guard bodies[key] == nil, !reading.contains(key), let core else { return }
        reading.insert(key)
        defer { reading.remove(key) }
        guard let view = try? await core.threadPeek(committee: committee, thread: seq),
              let event = view.events.first(where: { $0.seq == seq }) else { return }
        let body = event.body.trimmingCharacters(in: .whitespacesAndNewlines)
        if !body.isEmpty { bodies[key] = body }
    }
}
