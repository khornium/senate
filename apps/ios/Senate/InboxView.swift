import SenateCore
import SwiftUI

/// The iOS Inbox, grouped for a phone: the unified `InboxFeed` the Mac
/// renders (`senate-app-core`'s `inbox.rs`), narrowed by the core's own
/// filter, then split into what holds an agent at a permission (gates) and
/// the committee threads by how they stand.
struct InboxSections {
    let gates: [SessionGate]
    /// Open proposals awaiting the person's vote.
    let proposals: [ProposalSummaryView]
    let needsAction: [UnifiedThread]
    let inProgress: [UnifiedThread]
    let done: [UnifiedThread]
    let counts: InboxCounts

    var isEmpty: Bool {
        gates.isEmpty && proposals.isEmpty && needsAction.isEmpty && inProgress.isEmpty && done.isEmpty
    }

    /// Every thread, in the core's order (authorization first, then what
    /// needs the person, then what they sent).
    var threads: [UnifiedThread] { needsAction + inProgress + done }

    /// The Speaker's desk requests the person may decide now: what a batch
    /// approval covers.
    var deskBatch: [DocketEntry] { needsAction.compactMap(\.docket).filter(\.canDecide) }

    static func build(feed: InboxFeed, filter: Router.InboxFilter, committee: String? = nil,
                      kind: InboxKind = .all) -> InboxSections {
        var gates: [SessionGate] = []
        var proposals: [ProposalSummaryView] = []
        var needsAction: [UnifiedThread] = []
        var inProgress: [UnifiedThread] = []
        var done: [UnifiedThread] = []
        for item in filterInboxItems(feed: feed, filter: filter.core)
            where kind.admits(item.payload) && (committee == nil || item.payload.committee == committee) {
            switch item.payload {
            case let .gate(gate):
                gates.append(gate)
            case let .proposal(proposal):
                proposals.append(proposal)
            case let .thread(thread):
                switch thread.state {
                case .needsAction: needsAction.append(thread)
                case .inProgress: inProgress.append(thread)
                case .done: done.append(thread)
                }
            }
        }
        return InboxSections(gates: gates, proposals: proposals, needsAction: needsAction, inProgress: inProgress, done: done,
                             counts: feed.counts)
    }
}

/// What kind of item the Inbox's filter menu narrows to (the Mac's Type
/// filter).
enum InboxKind: String, CaseIterable, Identifiable, Hashable {
    case all, gates, proposals, escalations, threads

    var id: String { rawValue }

    var title: String {
        switch self {
        case .all: String(localized: "All")
        case .gates: String(localized: "Approvals & Gates")
        case .proposals: String(localized: "Proposals")
        case .escalations: String(localized: "Escalations & Desk")
        case .threads: String(localized: "Threads")
        }
    }

    var symbol: String {
        switch self {
        case .all: "tray"
        case .gates: "checkmark.shield"
        case .proposals: "building.columns"
        case .escalations: "arrow.up.forward.circle"
        case .threads: "number"
        }
    }

    func admits(_ payload: InboxItemPayload) -> Bool {
        switch (self, payload) {
        case (.all, _): true
        case (.gates, .gate): true
        case (.proposals, .proposal): true
        case let (.escalations, .thread(t)): t.docket != nil || t.needsAuthorization
        case let (.threads, .thread(t)): t.docket == nil && !t.needsAuthorization
        default: false
        }
    }
}

extension InboxItemPayload {
    /// The committee an item is on; nil for a Codex approval (no committee).
    var committee: String? {
        switch self {
        case let .gate(gate):
            if case let .prompt(hosted) = gate.kind { return hosted.committee }
            return nil
        case let .proposal(p): return p.committee
        case let .thread(t): return t.committee
        }
    }
}

extension InboxFeed {
    /// The committees the feed's items are on, sorted.
    var committees: [String] {
        Array(Set(items.compactMap(\.payload.committee))).sorted()
    }
}

extension Router.InboxFilter {
    /// The core's filter (`inbox.rs`'s `InboxFilter`).
    var core: InboxFilter {
        switch self {
        case .all: .all
        case .needsMe: .needsMe
        case .sent: .sent
        case .gates: .gates
        }
    }

    var title: String {
        switch self {
        case .all: String(localized: "All")
        case .needsMe: String(localized: "Needs Me")
        case .sent: String(localized: "Sent")
        case .gates: String(localized: "Gates")
        }
    }

    func count(_ counts: InboxCounts) -> Int {
        switch self {
        case .all: Int(counts.all)
        case .needsMe: Int(counts.needsMe)
        case .sent: Int(counts.sent)
        case .gates: Int(counts.gates)
        }
    }

    var emptyTitle: String {
        switch self {
        case .all: String(localized: "Nothing waits for you.")
        case .needsMe: String(localized: "Nothing needs you.")
        case .sent: String(localized: "No commissioned work.")
        case .gates: String(localized: "No approval waits.")
        }
    }

    var emptySymbol: String {
        switch self {
        case .all: "tray"
        case .needsMe: "person.crop.circle.badge.checkmark"
        case .sent: "paperplane"
        case .gates: "checkmark.shield"
        }
    }
}

/// Merged Inbox: permission gates (Face ID for Speaker acts), then the
/// committee threads that need the person, are in progress, or are done;
/// filter pills on top, swipe and context actions on each thread.
struct InboxView: View {
    @Environment(CoreStore.self) private var store
    @Environment(Router.self) private var router
    var showsProfileButton = true

    var body: some View {
        @Bindable var router = router
        Group {
            if let state = store.state, state.online {
                let sections = InboxSections.build(feed: state.inboxFeed, filter: router.inboxFilter,
                                                   committee: router.inboxCommittee, kind: router.inboxKind)
                List {
                    Section {
                        InboxFilterBar(selection: $router.inboxFilter, counts: sections.counts)
                            .listRowInsets(EdgeInsets(top: 6, leading: 16, bottom: 6, trailing: 16))
                            .listRowBackground(Color.clear)
                            .listRowSeparator(.hidden)
                    }

                    if sections.deskBatch.count >= 2 {
                        Section {
                            DeskBatchRow(entries: sections.deskBatch)
                        }
                    }
                    if !sections.gates.isEmpty {
                        Section(String(localized: "Approvals & Prompts")) {
                            ForEach(sections.gates, id: \.gateKey) { GateRow(gate: $0) }
                        }
                    }
                    if !sections.proposals.isEmpty {
                        Section(String(localized: "Proposals Awaiting Your Vote")) {
                            ForEach(sections.proposals, id: \.rootSeq) { proposal in
                                NavigationLink(value: Router.ProposalRef(committee: proposal.committee,
                                                                         root: proposal.rootSeq)) {
                                    ProposalInboxRow(proposal: proposal)
                                }
                            }
                        }
                    }
                    threadSection(String(localized: "Needs You"), sections.needsAction)
                    threadSection(String(localized: "In Progress"), sections.inProgress)
                    threadSection(String(localized: "Done"), sections.done)

                    if sections.isEmpty {
                        Section {
                            ContentUnavailableView(router.inboxFilter.emptyTitle,
                                                   systemImage: router.inboxFilter.emptySymbol)
                                .listRowBackground(Color.clear)
                        }
                    }
                }
                .refreshable { store.refresh() }
            } else {
                OfflineNotice()
            }
        }
        .navigationTitle(String(localized: "Inbox"))
        .toolbar {
            if showsProfileButton {
                ToolbarItem(placement: .topBarLeading) { ProfileAvatarButton() }
            }
            ToolbarItem(placement: .primaryAction) { filterMenu }
        }
    }

    /// Committee and Type, inline in one menu, tinted while either narrows
    /// the list (as the Mac's).
    private var filterMenu: some View {
        @Bindable var router = router
        let active = router.inboxCommittee != nil || router.inboxKind != .all
        return Menu {
            Picker(String(localized: "Type"), selection: $router.inboxKind) {
                ForEach(InboxKind.allCases) { kind in
                    Label(kind.title, systemImage: kind.symbol).tag(kind)
                }
            }
            .pickerStyle(.inline)
            Picker(String(localized: "Committee"), selection: $router.inboxCommittee) {
                Text(String(localized: "All Committees")).tag(String?.none)
                ForEach(store.state?.inboxFeed.committees ?? [], id: \.self) { c in
                    Text(c).tag(String?.some(c))
                }
            }
            .pickerStyle(.inline)
            if active {
                Divider()
                Button(String(localized: "Clear Filters")) {
                    router.inboxCommittee = nil
                    router.inboxKind = .all
                }
            }
        } label: {
            Label(String(localized: "Filter"), systemImage: FilterSymbol.name(active: active))
        }
        .tint(active ? Theme.primary : nil)
        .accessibilityIdentifier("inbox-filter")
    }

    @ViewBuilder
    private func link(_ thread: UnifiedThread) -> some View {
        switch thread.destination {
        case let .desk(ref): NavigationLink(value: ref) { InboxThreadRow(thread: thread) }
        case let .thread(ref): NavigationLink(value: ref) { InboxThreadRow(thread: thread) }
        }
    }

    @ViewBuilder
    private func threadSection(_ title: String, _ threads: [UnifiedThread]) -> some View {
        if !threads.isEmpty {
            Section(title) {
                ForEach(threads, id: \.id) { thread in
                    link(thread)
                        .inboxThreadActions(thread: thread, store: store)
                }
            }
        }
    }
}

private struct InboxFilterBar: View {
    @Binding var selection: Router.InboxFilter
    let counts: InboxCounts

    var body: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(Router.InboxFilter.allCases) { filter in
                    pill(filter)
                }
            }
        }
    }

    private func pill(_ filter: Router.InboxFilter) -> some View {
        let active = selection == filter
        let count = filter.count(counts)
        return Button {
            selection = filter
        } label: {
            HStack(spacing: 5) {
                Text(filter.title)
                if count > 0 {
                    Text("\(count)")
                        .font(.caption2.weight(.semibold))
                        .padding(.horizontal, 5)
                        .padding(.vertical, 1)
                        .background(active ? Theme.onPrimary.opacity(0.24) : Theme.containerHigh, in: .capsule)
                }
            }
            .font(.subheadline.weight(active ? .semibold : .regular))
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            .background(active ? Theme.primary : Theme.container, in: .capsule)
            .foregroundStyle(active ? Theme.onPrimary : Theme.onSurface)
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(active ? .isSelected : [])
    }
}

extension SessionGate {
    /// Stable within the feed: one gate per prompt or approval.
    var gateKey: String {
        switch kind {
        case let .prompt(hosted): "prompt:\(hosted.sessionId)"
        case let .toolApproval(approval): "approval:\(approval.id)"
        }
    }
}

extension UnifiedThread {
    /// Where the row opens: an item on the Speaker's desk opens the desk,
    /// as on the Mac; any other thread, the thread.
    var destination: InboxDestination {
        if let entry = docket { return .desk(Router.DeskRef(committee: entry.committee, seq: entry.seq)) }
        return .thread(Router.ThreadRef(committee: committee, root: rootSeq ?? 0))
    }

    /// `committee:root`, as a busy key.
    var busyKey: String { "\(committee):\(rootSeq ?? 0)" }
}

/// A row's navigation value: a desk item or a thread.
enum InboxDestination: Hashable {
    case desk(Router.DeskRef)
    case thread(Router.ThreadRef)
}

private extension View {
    /// Swipe and context actions on a thread with a root: Accept (when it
    /// waits on that), Take, Mark Done, Close. Desk decisions stay behind
    /// Face ID on the desk page.
    func inboxThreadActions(thread: UnifiedThread, store: CoreStore) -> some View {
        let root = thread.rootSeq
        let key = thread.busyKey
        let committee = thread.committee
        func run(_ what: String, _ op: @escaping (any AppCoreProtocol, UInt64) async throws -> Void) {
            guard let root else { return }
            Task { await store.control("\(what):\(key)") { try await op($0, root) } }
        }
        let disabled = !store.canControl || store.busy.contains(where: { $0.hasSuffix(key) })
        return self
            .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                if root != nil {
                    Button(String(localized: "Close"), systemImage: "archivebox", role: .destructive) {
                        run("close") { try await $0.close(committee: committee, thread: $1) }
                    }
                    .disabled(disabled)
                    if thread.awaitingAcceptance {
                        Button(String(localized: "Accept"), systemImage: "checkmark.seal") {
                            run("accept") { try await $0.accept(committee: committee, thread: $1) }
                        }
                        .tint(.green)
                        .disabled(disabled)
                    } else if thread.canTake {
                        Button(String(localized: "Take"), systemImage: "hand.raised") {
                            run("take") { try await $0.take(committee: committee, thread: $1) }
                        }
                        .tint(.blue)
                        .disabled(disabled)
                    }
                }
            }
            .swipeActions(edge: .leading, allowsFullSwipe: true) {
                if root != nil, thread.unread, let seen = thread.updated {
                    Button(String(localized: "Done"), systemImage: "checkmark.circle") {
                        run("read") { try await $0.markRead(committee: committee, thread: $1, seen: seen) }
                    }
                    .tint(.indigo)
                    .disabled(disabled)
                }
            }
            .contextMenu {
                if root != nil {
                    if thread.awaitingAcceptance {
                        Button(String(localized: "Accept"), systemImage: "checkmark.seal") {
                            run("accept") { try await $0.accept(committee: committee, thread: $1) }
                        }
                        .disabled(disabled)
                    }
                    if thread.unread, let seen = thread.updated {
                        Button(String(localized: "Done"), systemImage: "checkmark.circle") {
                            run("read") { try await $0.markRead(committee: committee, thread: $1, seen: seen) }
                        }
                        .disabled(disabled)
                    }
                    if thread.canTake {
                        Button(String(localized: "Take"), systemImage: "hand.raised") {
                            run("take") { try await $0.take(committee: committee, thread: $1) }
                        }
                        .disabled(disabled)
                    }
                    Button(String(localized: "Close"), systemImage: "archivebox", role: .destructive) {
                        run("close") { try await $0.close(committee: committee, thread: $1) }
                    }
                    .disabled(disabled)
                }
            }
    }
}

/// One committee thread: what it is, where and how it stands, what was
/// last said; a dot when unread.
struct InboxThreadRow: View {
    let thread: UnifiedThread

    private var symbol: String {
        switch thread.state {
        case .needsAction: thread.needsAuthorization ? "hand.raised" : "exclamationmark.circle"
        case .done: "checkmark.circle"
        case .inProgress: "arrow.triangle.2.circlepath"
        }
    }

    private var tint: Color {
        switch thread.state {
        case .needsAction: Theme.attention
        case .done: Theme.primary
        case .inProgress: Theme.onSurfaceVariant
        }
    }

    private var detail: String? {
        let parts = [thread.summary ?? thread.originLabel,
                     thread.nextOwner.map { String(localized: "Next: \(Mentions.shared.plain($0, committee: thread.committee))") }]
            .compactMap { $0 }.filter { !$0.isEmpty }
        return parts.isEmpty ? nil : Mentions.shared.plain(parts.joined(separator: " · "), committee: thread.committee)
    }

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Image(systemName: symbol)
                .foregroundStyle(tint)
                .frame(width: 18)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 6) {
                    Text(Mentions.shared.plain(thread.title, committee: thread.committee))
                        .font(.headline.weight(thread.unread ? .semibold : .regular))
                        .lineLimit(2)
                    if thread.unread {
                        Circle().fill(Theme.primary).frame(width: 8, height: 8)
                            .accessibilityLabel(String(localized: "Unread"))
                    }
                }
                if let detail {
                    Text(detail)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                }
                HStack(spacing: 6) {
                    Text(thread.committee).font(.caption2.monospaced())
                    if let seq = thread.rootSeq ?? thread.docket?.seq {
                        Text("#\(seq)").font(.caption2.monospaced()).foregroundStyle(.secondary)
                    }
                    if let entry = thread.docket { Chip(entry.kindLabel, tone: .agent) }
                    if thread.needsAuthorization { Chip(String(localized: "to decide"), tone: .attention) }
                    if thread.awaitingAcceptance { Chip(String(localized: "to accept"), tone: .attention) }
                    if let status = thread.statusLabel { Chip(status) }
                    if let phase = thread.phase { Chip(phase, tone: .accent) }
                    Spacer(minLength: 0)
                    Text(thread.since, style: .relative)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                .lineLimit(1)
            }
        }
        .padding(.vertical, 2)
    }
}

/// A small state chip, its tint read as one of the Theme's meanings (an
/// orange that waits is attention, a green that is live is success), so
/// every list reads in the same semantic colours as the Mac.
struct Tag: View {
    let text: String
    let tint: Color

    init(_ text: String, tint: Color) {
        self.text = text
        self.tint = tint
    }

    var body: some View {
        Chip(text, tone: tone)
    }

    private var tone: Chip.Tone {
        switch tint {
        case .orange, .yellow: .attention
        case .red: .danger
        case .green, .mint: .success
        case .blue, .accentColor, .indigo, .cyan: .accent
        case .purple: .agent
        default: .neutral
        }
    }
}

/// A gate: a permission prompt in a hosted terminal, or a Codex approval.
struct GateRow: View {
    let gate: SessionGate

    var body: some View {
        switch gate.kind {
        case let .prompt(hosted): PromptRow(session: hosted, actions: gate.actions)
        case let .toolApproval(approval): ApprovalRow(approval: approval, actions: gate.actions)
        }
    }
}

extension SessionGateAction {
    /// The decision an answer button sends; nil for Open Terminal.
    var decision: ApprovalDecision? {
        switch self {
        case .allow: .allow
        case .allowForSession: .allowForSession
        case .deny: .deny
        case .denyAndStop: .denyAndStop
        case .openTerminal: nil
        }
    }

    var title: String {
        switch self {
        case .allow: String(localized: "Allow once")
        case .allowForSession: String(localized: "Always")
        case .deny: String(localized: "Deny")
        case .denyAndStop: String(localized: "Deny and stop")
        case .openTerminal: String(localized: "Terminal")
        }
    }
}

/// A Codex approval: the gate's answers, each after Face ID.
struct ApprovalRow: View {
    @Environment(CoreStore.self) private var store
    let approval: ApprovalRequest
    var actions: [SessionGateAction] = [.allow, .deny]

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(approval.summary).font(.headline)
            if let command = approval.command {
                Text(command).font(Theme.Fonts.code).lineLimit(4)
                    .padding(8).background(Theme.containerHigh, in: .rect(cornerRadius: Theme.Radius.code))
            }
            if let cwd = approval.cwd { Text(cwd).font(.caption.monospaced()).foregroundStyle(.secondary) }
            if let reason = approval.reason { Text(reason).font(.subheadline) }
            ViewThatFits(in: .horizontal) {
                HStack { buttons }
                VStack(alignment: .leading) { buttons }
            }
        }
        .padding(.vertical, 4)
    }

    @ViewBuilder private var buttons: some View {
        ForEach(actions.compactMap { action in action.decision.map { (action, $0) } }, id: \.0) { action, decision in
            SpeakerButton(action.title, key: approval.id,
                          reason: String(localized: "\(action.title) for \(approval.summary)")) { core in
                try await core.approve(id: approval.id, decision: decision, userVerified: true)
            }
            .buttonStyle(.bordered)
            .tint(action == .allow ? Theme.primary : nil)
        }
    }
}

/// A permission prompt in a hosted terminal, answered as the person would
/// at the terminal.
struct PromptRow: View {
    @Environment(CoreStore.self) private var store
    @Environment(Router.self) private var router
    let session: HostedSession
    var actions: [SessionGateAction]? = nil

    private var answers: [(SessionGateAction, ApprovalDecision)] {
        let actions = actions ?? (session.promptAnswerable ? [.allow, .allowForSession, .deny] : [])
        return actions.compactMap { action in action.decision.map { (action, $0) } }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(session.displayName).font(.headline)
            Text(session.promptTool.map { String(localized: "Asks to run \($0)") } ?? String(localized: "Asks for permission"))
                .font(.subheadline)
            if let since = session.promptSince {
                Text(since, style: .relative).font(.caption).foregroundStyle(.secondary)
            }
            if !answers.isEmpty {
                HStack {
                    ForEach(answers, id: \.0) { action, decision in
                        SpeakerButton(action.title, key: session.sessionId,
                                      reason: String(localized: "\(action.title) for \(session.displayName)")) { core in
                            try await core.approveSession(label: session.label, decision: decision, userVerified: true)
                        }
                        .buttonStyle(.bordered)
                    }
                }
            } else {
                Text("Attach on Mac to answer this prompt.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            if actions?.contains(.openTerminal) == true, store.canWatch, session.running {
                Button(String(localized: "Open terminal"), systemImage: "terminal") {
                    router.open(URL(string: "senate://session/\(session.sessionId)?terminal=watch")!)
                }
                .font(.caption)
                .buttonStyle(.borderless)
            }
        }
    }
}

/// A Speaker-level act's button: shown disabled, with why, without the
/// Speaker grant; asks for Face ID or Touch ID when tapped.
struct SpeakerButton: View {
    @Environment(CoreStore.self) private var store
    let title: String
    let systemImage: String?
    let key: String
    let reason: String
    let action: (any AppCoreProtocol) async throws -> Void

    init(_ title: String, systemImage: String? = nil, key: String, reason: String,
         action: @escaping (any AppCoreProtocol) async throws -> Void) {
        self.title = title
        self.systemImage = systemImage
        self.key = key
        self.reason = reason
        self.action = action
    }

    var body: some View {
        Button {
            Task { await store.speaker(key, reason: reason, action) }
        } label: {
            HStack(spacing: 4) {
                if let systemImage { Image(systemName: systemImage) }
                Text(title)
                if !store.canSpeak { Image(systemName: "lock.fill").font(.caption2) }
            }
        }
        .disabled(store.busy.contains(key))
        .accessibilityHint(store.canSpeak
            ? String(localized: "Asks for Face ID or Touch ID")
            : String(localized: "This device has no Speaker grant"))
    }
}

/// `[desk].unsafe_ignore_execution_auth`: a Speaker-level switch.
struct UnsafeModeToggle: View {
    @Environment(CoreStore.self) private var store

    var body: some View {
        let on = store.state?.unsafeIgnoreExecutionAuth ?? false
        Toggle(isOn: Binding(get: { on }, set: { enabled in
            Task {
                await store.speaker("unsafe", reason: enabled
                    ? String(localized: "Let agents run without execution authorization")
                    : String(localized: "Require execution authorization again")) { core in
                    _ = try await core.setUnsafeIgnoreExecutionAuth(enabled: enabled, userVerified: true)
                }
            }
        })) {
            VStack(alignment: .leading) {
                Text("Ignore execution authorization")
                Text("Agents act without a granted authorization. Speaker only.")
                    .font(.caption).foregroundStyle(.secondary)
            }
        }
        .disabled(!store.canSpeak)
    }
}
