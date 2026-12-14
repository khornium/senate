import SwiftUI
import SenateCore

struct InboxView: View {
    enum Filter: String, CaseIterable, Hashable {
        case all, needsMe, sent, gates

        var title: String { L("inbox.filter.\(rawValue)") }

        var core: InboxFilter {
            switch self {
            case .all: .all
            case .needsMe: .needsMe
            case .sent: .sent
            case .gates: .gates
            }
        }

        var empty: String {
            switch self {
            case .all: L("inbox.empty.all")
            case .needsMe: L("inbox.empty.needsMe")
            case .sent: L("commissions.empty")
            case .gates: L("inbox.empty.gates")
            }
        }
    }

    /// What kind of item a row is, for the filter menu's Type: what holds
    /// an agent at a permission; what is escalated or put to the person to
    /// decide (an escalation, a forward to authorize, an item at the
    /// Speaker's desk); every other thread.
    enum ItemType: String, CaseIterable, Hashable {
        case all, permissions, escalations, threads

        var title: String { L("inbox.type.\(rawValue)") }
    }

    @Bindable var store: CoreStore
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    /// The filter a page opens with (Commissions, Approvals); nil keeps the
    /// one in use. The filter and committee are the store's: the toolbar
    /// and the Secretary's app control set the same values.
    var initialFilter: Filter?

    init(store: CoreStore, initialFilter: Filter? = nil) {
        self.store = store
        self.initialFilter = initialFilter
    }

    var body: some View {
        let feed = store.inboxFeed
        let codex = store.state.codex
        let filter = store.inboxFilter
        // A committee chosen with nothing in it still narrows (to none, as
        // said): the Secretary's filter reports zero honestly.
        let selectedCommittee = store.inboxCommittee
        let committees = Array(Set(store.state.inboxFeed.committees(codex: codex) + [selectedCommittee].compactMap { $0 }))
            .sorted()
        let itemType = store.inboxItemType
        let items = feed.items(
            matching: filter.core, committee: selectedCommittee, type: itemType,
            escalated: store.escalatedThreadKeys, codex: codex
        )
        Group {
            if items.isEmpty {
                let isFiltered = !store.query.isEmpty || selectedCommittee != nil || store.agentFilter != nil
                    || itemType != .all
                Text(verbatim: isFiltered ? L("inbox.empty.no_matches") : filter.empty)
                    .font(Theme.Fonts.heading)
                    .foregroundStyle(Theme.onSurface)
                    .multilineTextAlignment(.center)
                    .padding(Theme.Space.xl)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                InboxList(store: store, items: items, isOnline: store.state.online)
                    .id(filter)
            }
        }
        .navigationTitle(L("tab.inbox"))
        .task(id: initialFilter) {
            if let initialFilter { store.inboxFilter = initialFilter }
        }
        .toolbar {
            ToolbarItem(placement: .principal) {
                Picker(L("inbox.filters"), selection: $store.inboxFilter) {
                    ForEach(Filter.allCases, id: \.self) { item in
                        Text(verbatim: item.title).tag(item)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
                .accessibilityIdentifier("inbox-view-filter")
            }
            // Type always narrows something; Committee and Agent only show
            // when there is more than one to choose from.
            let agents = store.inboxAgents
            ToolbarSpacer(.flexible)
            ToolbarItem(placement: .primaryAction) {
                filterMenu(committees: committees, agents: agents, selectedCommittee: selectedCommittee)
            }
        }
    }

    private func filterMenu(committees: [String], agents: [AgentInfo], selectedCommittee: String?) -> some View {
        let active = selectedCommittee != nil || store.agentFilter != nil || store.inboxItemType != .all
        return Menu {
            // An inline picker is its own titled section in a menu: no
            // Section around it, or its title shows twice.
            Picker(L("inbox.filter.type"), selection: $store.inboxItemType) {
                ForEach(ItemType.allCases, id: \.self) { type in
                    Text(verbatim: type.title).tag(type)
                }
            }
            .pickerStyle(.inline)
            if committees.count > 1 || selectedCommittee != nil {
                Picker(L("inbox.filter.committee"), selection: $store.inboxCommittee) {
                    Text(verbatim: L("inbox.filter.all_committees")).tag(String?.none)
                    ForEach(committees, id: \.self) { name in
                        Text(verbatim: name).tag(Optional(name))
                    }
                }
                .pickerStyle(.inline)
            }
            if agents.count > 1 {
                Picker(L("inbox.agent"), selection: $store.agentFilter) {
                    Text(verbatim: L("inbox.all_agents")).tag(String?.none)
                    ForEach(agents) { agent in
                        Text(verbatim: agent.pending > 0 ? "\(agent.displayName) (\(agent.pending))" : agent.displayName)
                            .help(agent.path)
                            .tag(Optional(agent.path))
                    }
                }
                .pickerStyle(.inline)
            }
            if active {
                Divider()
                Button(L("inbox.filter.clear")) {
                    store.inboxCommittee = nil
                    store.agentFilter = nil
                    store.inboxItemType = .all
                }
            }
        } label: {
            Label(L("inbox.filters"), systemImage: FilterSymbol.name(active: active))
                .foregroundStyle(active ? Theme.primary : .primary)
                .contentTransition(.symbolEffect(.replace))
                .animation(reduceMotion ? nil : .default, value: active)
        }
        .menuIndicator(.hidden)
        .help(L("inbox.filters"))
        .accessibilityValue(FilterSymbol.spoken(active: active))
        .accessibilityIdentifier("inbox-scope-filter")
    }
}

private struct InboxList: View {
    let store: CoreStore
    let items: [InboxItem]
    let isOnline: Bool

    var body: some View {
        let busy = store.busy
        // Native NSTableView-backed List: true cell virtualization & recycling
        // even when hundreds of approvals/threads arrive live.
        List(items, id: \.id) { item in
            row(item.payload, busy: busy)
                .frame(maxWidth: 840, alignment: .leading)
                .frame(maxWidth: .infinity, alignment: .center)
                .listRowInsets(EdgeInsets(top: 3, leading: 16, bottom: 3, trailing: 16))
                .listRowSeparator(.hidden)
                .listRowBackground(Color.clear)
        }
        .listStyle(.plain)
        .scrollContentBackground(.hidden)
        .scrollIndicators(.automatic)
        .scrollEdgeEffectStyle(.soft, for: .top)
        .transaction {
            $0.animation = nil
            $0.disablesAnimations = true
        }
    }

    @ViewBuilder private func row(_ payload: InboxItemPayload, busy: Set<String>) -> some View {
        switch payload {
        case let .gate(gate):
            switch gate.kind {
            case let .prompt(hosted):
                TerminalPromptCard(store: store, session: hosted, gate: gate)
            case let .toolApproval(approval):
                ApprovalCard(store: store, approval: approval, gate: gate)
            }
        case let .proposal(proposal):
            ProposalRow(store: store, proposal: proposal)
        case let .thread(thread):
            let isBusy = thread.rootSeq.map { busy.contains("\(thread.committee):\($0)") } ?? false
            UnifiedThreadRow(store: store, item: thread, isBusy: isBusy, isOnline: isOnline)
        }
    }
}

extension InboxFeed {
    func committees(codex: [CodexThreadInfo]) -> [String] {
        let codexCommittees = Self.codexCommitteeMap(codex)
        return Set(items.compactMap { $0.committee(codexCommittees: codexCommittees) }).sorted()
    }

    /// The feed narrowed by the segmented filter, then the committee and
    /// the item type the filter menu chose. `escalated` holds the
    /// `committee:root` keys of threads escalated to the person.
    /// Filtered directly in Swift (matching `senate_app_core::inbox::InboxItem::matches`)
    /// so body evaluations never serialize hundreds of items across UniFFI.
    func items(
        matching filter: InboxFilter, committee: String?, type: InboxView.ItemType = .all,
        escalated: Set<String> = [], codex: [CodexThreadInfo]
    ) -> [InboxItem] {
        let codexCommittees = committee != nil ? Self.codexCommitteeMap(codex) : [:]
        return items.filter { item in
            item.matches(filter)
                && (committee == nil || item.committee(codexCommittees: codexCommittees) == committee)
                && (type == .all || item.itemType(escalated: escalated) == type)
        }
    }

    private static func codexCommitteeMap(_ codex: [CodexThreadInfo]) -> [String: String] {
        var map: [String: String] = [:]
        map.reserveCapacity(codex.count)
        for info in codex where map[info.thread] == nil {
            if let c = info.committee { map[info.thread] = c }
        }
        return map
    }
}

extension InboxItem {
    /// Mirror of `senate_app_core::inbox::InboxItem::matches`.
    func matches(_ filter: InboxFilter) -> Bool {
        switch (filter, payload) {
        case (.all, _), (.gates, .gate), (.needsMe, .gate), (.needsMe, .proposal):
            return true
        case let (.needsMe, .thread(thread)):
            return thread.needsMe
        case let (.sent, .thread(thread)):
            return thread.initiatedByMe
        default:
            return false
        }
    }

    /// Which of the filter menu's types it is (never `.all`).
    func itemType(escalated: Set<String>) -> InboxView.ItemType {
        switch payload {
        case .gate: return .permissions
        // Put to the person to decide.
        case .proposal: return .escalations
        case let .thread(thread):
            let key = thread.rootSeq.map { "\(thread.committee):\($0)" }
            if thread.docket != nil || thread.needsAuthorization || key.map(escalated.contains) == true {
                return .escalations
            }
            return .threads
        }
    }
}

private extension InboxItem {
    func committee(codexCommittees: [String: String]) -> String? {
        switch payload {
        case let .thread(thread): thread.committee
        case let .proposal(proposal): proposal.committee
        case let .gate(gate):
            switch gate.kind {
            case let .prompt(hosted): hosted.committee
            case let .toolApproval(approval): codexCommittees[approval.thread]
            }
        }
    }
}

/// Context menu for a thread in Inbox: Take, Accept & Close / Mark Done, Archive/Close.
/// The filter menu's symbol, filled while a filter narrows the list; and
/// what VoiceOver says of it, since the tint alone shows that.
enum FilterSymbol {
    static func name(active: Bool) -> String {
        active ? "line.3.horizontal.decrease.circle.fill" : "line.3.horizontal.decrease"
    }

    static func spoken(active: Bool) -> String {
        active ? L("a11y.filtered") : ""
    }
}

struct InboxThreadContextMenu: View {
    let store: CoreStore
    let thread: InboxThread

    var body: some View {
        let busy = store.isBusy(thread.key)
        if thread.awaitingAcceptance {
            Button(L("commissions.accept_close")) { Task { await store.accept(thread) } }
                .disabled(busy || !store.state.online)
        }
        if thread.unread {
            Button(L("inbox.done")) {
                Task { await store.markRead(committee: thread.committee, root: thread.root, seen: thread.updated) }
            }
            .disabled(busy || !store.state.online)
        }
        Button(L("inbox.take")) { Task { await store.take(thread) } }
            .disabled(thread.takeover != nil || busy || !store.state.online)
        Button(L("inbox.archive"), role: .destructive) { Task { await store.close(thread) } }
            .disabled(busy || !store.state.online)
    }
}

/// A committee's name over what waits on you there, with its chair; it
/// opens the committee.
struct CommitteeHeader: View {
    let store: CoreStore
    let committee: String
    let count: Int

    var body: some View {
        let chair = store.roster.first { $0.committee == committee }
        Button {
            store.place = .committee(committee)
        } label: {
            HStack(spacing: 6) {
                Text(verbatim: committee)
                    .font(Theme.Fonts.row.weight(.semibold))
                    .foregroundStyle(Theme.onSurface)
                Text(verbatim: "\(count)")
                    .font(Theme.Fonts.row)
                    .foregroundStyle(Theme.onSurfaceVariant)
                if let chair, let id = chair.chairId {
                    Text(verbatim: "·").foregroundStyle(Theme.onSurfaceVariant)
                    ChairName(name: chair.chairDisplayName, id: id, live: chair.chairLive, committee: committee,
                              copyable: false)
                        .font(Theme.Fonts.row)
                }
                Spacer(minLength: 0)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .padding(.top, Theme.Space.l)
        .padding(.leading, Theme.Space.xs)
        .help(L("committees.open", committee))
        .accessibilityAddTraits(.isHeader)
    }
}

/// One waiting item: what it is, what it asks or what was last said, where
/// and for how long. The whole row opens it, with quick Done/Archive actions
/// on thread rows.
struct WaitingRow: View {
    let store: CoreStore
    let item: Waiting
    /// Say which committee it is on (where rows are not grouped by one).
    var showsCommittee = false
    @State private var hovered = false

    /// What VoiceOver says after the title.
    private var spoken: String {
        var parts = [Mentions.shared.plain(item.detail, committee: item.committee)]
        if let committee = item.committee { parts.append(committee) }
        parts.append(item.since.formatted(.relative(presentation: .named)))
        if item.unread { parts.append(L("a11y.unread")) }
        return parts.joined(separator: ", ")
    }

    var body: some View {
        HStack(alignment: .top, spacing: Theme.Space.s) {
            Button {
                store.open(item)
            } label: {
                HStack(alignment: .top, spacing: Theme.Space.m) {
                    Image(systemName: item.symbol)
                        .font(.system(size: 14))
                        .foregroundStyle(item.isPermission ? Theme.attention : Theme.onSurfaceVariant)
                        .frame(width: 20, height: 20)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 2) {
                        HStack(alignment: .firstTextBaseline, spacing: 6) {
                            MentionText(item.title)
                                .font(Theme.Fonts.text.weight(item.unread ? .semibold : .medium))
                                .foregroundStyle(Theme.onSurface)
                                .lineLimit(1)
                            if item.unread {
                                Circle()
                                    .fill(Theme.primary)
                                    .frame(width: 7, height: 7)
                                    .accessibilityLabel(L("a11y.unread"))
                            }
                        }
                        MentionText(item.detail)
                            .font(item.isPermission ? Theme.Fonts.code : Theme.Fonts.row)
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .lineLimit(2)
                            .multilineTextAlignment(.leading)
                    }
                    Spacer(minLength: Theme.Space.m)
                    HStack(spacing: 6) {
                        if let kind = item.kindLabel {
                            Text(verbatim: kind)
                        }
                        if showsCommittee, let committee = item.committee {
                            Text(verbatim: committee)
                        }
                        Ago(date: item.since)
                    }
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .lineLimit(1)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .environment(\.mentionCommittee, item.committee)
            // One element, named as it reads: mentions as names, not as written.
            .accessibilityElement(children: .ignore)
            .accessibilityAddTraits(.isButton)
            .accessibilityLabel(Mentions.shared.plain(item.title, committee: item.committee))
            .accessibilityValue(spoken)
            // Done and Archive show on hover; VoiceOver has them always.
            .accessibilityActions {
                if case let .thread(t) = item.kind, !store.isBusy(t.key), store.state.online {
                    InboxThreadContextMenu(store: store, thread: t)
                }
            }

            if case let .thread(t) = item.kind {
                let busy = store.isBusy(t.key)
                if t.awaitingAcceptance {
                    Button(L("commissions.accept_close")) {
                        Task { await store.accept(t) }
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .disabled(busy || !store.state.online)
                } else if t.unread && (t.state == "active" || hovered) {
                    Button {
                        Task { await store.markRead(committee: t.committee, root: t.root, seen: t.updated) }
                    } label: {
                        Image(systemName: "checkmark.circle")
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .frame(width: 24, height: 24)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help(L("inbox.done_help"))
                    .accessibilityLabel(L("inbox.done"))
                    .disabled(busy || !store.state.online)
                }
                if hovered || busy {
                    Button {
                        Task { await store.close(t) }
                    } label: {
                        Image(systemName: "archivebox")
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .frame(width: 24, height: 24)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help(L("inbox.archive_help"))
                    .accessibilityLabel(L("inbox.archive"))
                    .disabled(busy || !store.state.online)
                }
            }
        }
        .padding(.horizontal, Theme.Space.m)
        .padding(.vertical, 10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            hovered ? Theme.container : .clear,
            in: RoundedRectangle(cornerRadius: Theme.Radius.card)
        )
        .contentShape(RoundedRectangle(cornerRadius: Theme.Radius.card))
        .onHover { hovered = $0 }
    }
}
