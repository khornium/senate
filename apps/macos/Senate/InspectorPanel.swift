import AppKit
import SwiftUI
import SenateCore

/// The window's inspector, at its right as Xcode's is: up to three icon tabs,
/// declared by what the centre shows (`InspectorLayout`). The first (ⓘ) is
/// the subject itself: a session's facts and controls, a thread's, a
/// committee's or a conference's. *Committee* is the session's or thread's
/// committee: its threads, members and roles. *Needs You* is what waits on
/// the person there: permission prompts and approvals answered right here,
/// then escalations and threads put to them, each opening where it is
/// answered. A page with nothing to inspect (Profile, Scenes) has no tabs,
/// and the inspector folds away while it shows.
struct InspectorPanel: View {
    @Bindable var store: CoreStore

    var body: some View {
        let subject = InspectorSubject.of(store)
        let layout = InspectorLayout.of(place: store.place, subject: subject)
        Group {
            switch layout.tab(chosen: store.inspectorTabs) {
            case .context:
                InspectorScroll {
                    InspectorContext(store: store, subject: subject)
                }
            case .committee:
                InspectorScroll {
                    if let committee = subject.committee {
                        CommitteeFacts(store: store, committee: committee)
                        CommitteeContext(store: store, committee: committee, currentThread: subject.thread)
                    }
                }
            case .needsYou:
                // A list of its own, so a two-finger swipe decides a row.
                InspectorNeedsYou(store: store)
            }
        }
        .safeAreaInset(edge: .top, spacing: 0) {
            if !layout.tabs.isEmpty {
                InspectorTabBar(
                    tab: $store.inspectorTab,
                    tabs: layout.tabs,
                    family: layout.family,
                    waiting: store.state.online ? store.waitingCount : 0
                )
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(L("inspector.title"))
    }
}

/// An inspector tab's scrolling column, inset as Xcode's.
private struct InspectorScroll<Content: View>: View {
    @ViewBuilder let content: Content

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                content
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 10)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .scrollEdgeEffectStyle(.soft, for: .top)
    }
}

/// One of the inspector's tabs. `context` is the subject's own (its raw
/// value is the one remembered before the tabs became per subject).
enum InspectorTab: String, CaseIterable, Identifiable {
    case context, committee, needsYou

    var id: String { rawValue }

    /// Its name where no subject says more (the Secretary's receipts).
    var title: String {
        switch self {
        case .context: L("inspector.tab_context")
        case .committee: L("inspector.tab_committee")
        case .needsYou: L("inspector.tab_needs")
        }
    }

    /// Its name over a family of subjects: ⓘ is *Session*, *Thread*, ...
    func title(in family: InspectorFamily?) -> String {
        guard self == .context, let family else { return title }
        return switch family {
        case .session: L("inspector.tab_session")
        case .a2a: L("inspector.tab_a2a")
        case .thread: L("inspector.tab_thread")
        case .committee: L("inspector.tab_committee")
        case .conference: L("inspector.tab_conference")
        case .history: L("inspector.tab_history")
        case .global: title
        }
    }

    var symbol: String {
        switch self {
        case .context: "info.circle"
        case .committee: "building.columns"
        case .needsYou: "hand.raised"
        }
    }
}

/// Subjects whose inspector reads alike: the tab picked on one is the tab
/// the next opens on (Session A to Session B stays on *Committee*).
enum InspectorFamily: String, CaseIterable {
    case session, thread, committee, conference, history
    /// An A2A seat: its own ⓘ (`A2A`), apart from a session's.
    case a2a
    /// A global page (the Inbox, Approvals): only *Needs You*.
    case global
}

/// The tabs the inspector offers for what the centre shows, in Xcode's
/// order, and the family whose remembered tab picks among them.
struct InspectorLayout: Equatable {
    var family: InspectorFamily?
    var tabs: [InspectorTab]

    /// Nothing to inspect: no tabs, and the inspector folds away.
    static let empty = InspectorLayout(family: nil, tabs: [])

    @MainActor static func of(_ store: CoreStore) -> InspectorLayout {
        of(place: store.place, subject: InspectorSubject.of(store))
    }

    static func of(place: CoreStore.Place, subject: InspectorSubject) -> InspectorLayout {
        switch place {
        case .section(.senates), .scenes, .scene, .unavailable, .confirmSenate:
            return .empty
        case .section(.history), .past:
            return InspectorLayout(family: .history, tabs: [.context, .needsYou])
        default:
            break
        }
        switch subject {
        case let .session(s):
            return InspectorLayout(
                family: s.isA2A ? .a2a : .session,
                tabs: s.committee == nil ? [.context, .needsYou] : [.context, .committee, .needsYou]
            )
        case .thread:
            return InspectorLayout(family: .thread, tabs: [.context, .committee, .needsYou])
        case .committee:
            return InspectorLayout(family: .committee, tabs: [.context, .needsYou])
        case .conference:
            return InspectorLayout(family: .conference, tabs: [.context, .needsYou])
        case .none:
            return InspectorLayout(family: .global, tabs: [.needsYou])
        }
    }

    /// The tab shown: the one last picked for this family when offered here,
    /// else the first offered (the pick is kept for when it is offered again).
    func tab(chosen: [InspectorFamily: InspectorTab]) -> InspectorTab {
        let pick = family.flatMap { chosen[$0] } ?? .context
        return tabs.contains(pick) ? pick : tabs.first ?? pick
    }
}

struct InspectorTabBar: View {
    @Binding var tab: InspectorTab
    let tabs: [InspectorTab]
    let family: InspectorFamily?
    let waiting: Int
    /// Counts up as more come to wait: the hand wiggles once each time.
    @State private var arrivals = 0
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        Group {
            if tabs.count <= 1, let sole = tabs.first {
                let label = sole == .needsYou
                    ? InspectorTabBar.needsYouLabel(waiting: waiting)
                    : sole.title(in: family)
                HStack(spacing: 6) {
                    if sole == .needsYou {
                        Image(systemName: sole.symbol)
                            .symbolEffect(.wiggle, value: arrivals)
                            .symbolEffectsRemoved(reduceMotion)
                            .foregroundStyle(.secondary)
                            .accessibilityHidden(true)
                    } else {
                        Image(systemName: sole.symbol)
                            .foregroundStyle(.secondary)
                            .accessibilityHidden(true)
                    }
                    Text(verbatim: label)
                        .font(.system(size: 12, weight: .semibold))
                        .foregroundStyle(.secondary)
                    Spacer(minLength: 0)
                }
                .padding(.horizontal, 12)
                .padding(.top, 8)
                .padding(.bottom, 6)
                .accessibilityElement(children: .combine)
                .accessibilityAddTraits(.isHeader)
            } else {
                // Every tab is an icon, as Xcode's inspector tabs are; how many wait
                // is said to VoiceOver and in the tooltip, never drawn as text.
                let picker = Picker(L("inspector.title"), selection: $tab) {
                    ForEach(tabs) { item in
                        let label = item == .needsYou
                            ? InspectorTabBar.needsYouLabel(waiting: waiting)
                            : item.title(in: family)
                        Label {
                            Text(verbatim: label)
                        } icon: {
                            if item == .needsYou {
                                Image(systemName: item.symbol)
                                    .symbolEffect(.wiggle, value: arrivals)
                                    .symbolEffectsRemoved(reduceMotion)
                            } else {
                                Image(systemName: item.symbol)
                            }
                        }
                        .labelStyle(.iconOnly)
                        .accessibilityLabel(label)
                        .help(label)
                        .tag(item)
                    }
                }
                Group {
                    #if compiler(>=6.4)
                    if #available(macOS 27.0, *) {
                        picker
                            .pickerStyle(.tabs)
                            .labelsHidden()
                            .controlSize(.large)
                            .buttonSizing(.flexible)
                            .accessibilityIdentifier("inspector-tab-picker")
                    } else {
                        segmentedFallback(picker)
                    }
                    #else
                    segmentedFallback(picker)
                    #endif
                }
                .padding(.horizontal, 12)
                .padding(.top, 4)
                .padding(.bottom, 8)
            }
        }
        .onChange(of: waiting) { old, new in if new > old { arrivals += 1 } }
    }

    /// `Needs You`, with how many wait when any do: `Needs You (12)`.
    static func needsYouLabel(waiting: Int) -> String {
        guard waiting > 0 else { return InspectorTab.needsYou.title }
        let count = waiting > 99 ? "99+" : String(waiting)
        return "\(InspectorTab.needsYou.title) (\(count))"
    }

    @ViewBuilder
    private func segmentedFallback<Content: View>(_ picker: Content) -> some View {
        picker
            .pickerStyle(.segmented)
            .labelsHidden()
            .controlSize(.large)
            .buttonSizing(.flexible)
            .accessibilityIdentifier("inspector-tab-picker")
    }
}

// MARK: - Context

/// What the inspector is about: the centre's session, committee, thread or conference.
enum InspectorSubject {
    case session(SessionLine)
    case committee(String)
    case thread(committee: String, root: UInt64)
    case conference(String)
    case none

    var committee: String? {
        switch self {
        case let .session(s): s.committee
        case let .committee(name): name
        case let .thread(committee, _): committee
        case .conference, .none: nil
        }
    }

    /// The thread it is, to mark in its committee's list.
    var thread: UInt64? {
        if case let .thread(_, root) = self { return root }
        return nil
    }

    @MainActor static func of(_ store: CoreStore) -> InspectorSubject {
        // A thread focused over the page is what the person is reading:
        // the inspector follows it, and goes back to the page's subject
        // when it closes.
        if let focus = store.focusedThread {
            return .thread(committee: focus.committee, root: focus.seq)
        }
        switch store.place {
        case let .session(id):
            if let s = store.session(id) { return .session(s) }
        case .secretary:
            if let s = store.secretarySession { return .session(s) }
            return .committee(store.secretaryCommittee)
        case let .committee(name), let .threads(name):
            if !name.isEmpty { return .committee(name) }
        case let .thread(key):
            if let colon = key.lastIndex(of: ":"), let root = UInt64(key[key.index(after: colon)...]) {
                return .thread(committee: String(key[..<colon]), root: root)
            }
        case let .desk(entry):
            return .thread(committee: entry.committee, root: entry.rootSeq ?? entry.seq)
        case let .proposal(committee, root):
            return .thread(committee: committee, root: root)
        case let .conference(id):
            return .conference(id)
        default:
            break
        }
        return .none
    }
}

private struct InspectorContext: View {
    @Bindable var store: CoreStore
    let subject: InspectorSubject

    var body: some View {
        switch subject {
        case .none:
            if let item = store.history.selected {
                HistoryItemInspectorFacts(store: store, item: item)
            } else {
                InspectorEmpty(
                    symbol: "sidebar.right",
                    text: L("inspector.nothing_selected"),
                    detail: L("inspector.nothing_selected_detail")
                )
            }
        case let .session(s) where s.isA2A:
            A2AFacts(store: store, session: s)
        case let .session(s):
            // Only the session: its committee is the *Committee* tab's.
            SessionFacts(store: store, session: s)
        case let .committee(name):
            CommitteeFacts(store: store, committee: name)
            CommitteeContext(store: store, committee: name, currentThread: nil)
        case let .thread(committee, root):
            // Only the thread: its committee is the *Committee* tab's.
            ThreadFacts(store: store, committee: committee, root: root)
        case let .conference(id):
            ConferenceFacts(store: store, id: id)
        }
    }
}

/// A titled group of the inspector, matching Xcode's compact section header
/// with a hairline divider above it.
/// Compact typography shared across the Inspector panel, sourced from `Theme.Fonts.Inspector`.
private typealias InspectorFonts = Theme.Fonts.Inspector

private struct InspectorGroup<Content: View>: View {
    let title: String
    var count: Int?
    var showsDivider = true
    @ViewBuilder let content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if showsDivider {
                Divider()
                    .padding(.bottom, 2)
            }
            HStack(spacing: 4) {
                Text(verbatim: title)
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(.secondary)
                    .accessibilityAddTraits(.isHeader)
                if let count {
                    Text(verbatim: String(count))
                        .font(.system(size: 11))
                        .monospacedDigit()
                        .foregroundStyle(.tertiary)
                }
                Spacer(minLength: 0)
            }
            VStack(alignment: .leading, spacing: 3) {
                content
            }
        }
    }
}

/// An Xcode-style inspector row: right-aligned muted label beside its value.
private struct Fact<Value: View>: View {
    let label: String
    /// It holds a button (an arrow, Copy): its parts stay separate for
    /// VoiceOver rather than read as one.
    var actionable = false
    @ViewBuilder let value: Value

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Text(verbatim: label)
                .font(.system(size: 11))
                .foregroundStyle(.secondary)
                .frame(width: 76, alignment: .trailing)
                .lineLimit(1)
            value
                .font(.system(size: 11.5))
                .foregroundStyle(.primary)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
        .padding(.vertical, 1.5)
        .accessibilityElement(children: actionable ? .contain : .combine)
    }
}

/// A fact's value with Xcode's trailing go-to arrow: the arrow reveals or
/// opens what the value names.
private struct FactLink<Value: View>: View {
    let help: String
    let action: () -> Void
    @ViewBuilder let value: Value

    var body: some View {
        HStack(alignment: .center, spacing: 4) {
            value
            Spacer(minLength: 0)
            Button(action: action) {
                Image(systemName: "arrow.right.circle.fill")
                    .font(.system(size: 12))
                    .symbolRenderingMode(.hierarchical)
                    .foregroundStyle(.secondary)
                    .frame(width: 24, height: 24)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .help(help)
            .accessibilityLabel(help)
        }
    }
}

/// Reveal a folder in a Finder window rooted at it.
@MainActor func revealInFinder(_ dir: String) {
    NSWorkspace.shared.selectFile(nil, inFileViewerRootedAtPath: dir)
}

/// A row of the inspector that opens something: hovered, it lights.
private struct InspectorRowButton<Label: View>: View {
    var selected = false
    let action: () -> Void
    @ViewBuilder let label: Label
    @State private var hovered = false
    @Environment(\.controlActiveState) private var controlActiveState

    var body: some View {
        let active = controlActiveState != .inactive
        let emphasized = selected && active
        Button(action: action) {
            label
                .foregroundStyle(emphasized ? Theme.onSelection(active: true) : .primary)
                .environment(\.backgroundProminence, emphasized ? .increased : .standard)
                .padding(.horizontal, Theme.Space.xs)
                .padding(.vertical, 5)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(
                    selected ? Theme.selection(active: active) : hovered ? Theme.containerHigh : .clear,
                    in: RoundedRectangle(cornerRadius: 6)
                )
                .contentShape(RoundedRectangle(cornerRadius: 6))
        }
        .buttonStyle(.plain)
        .onHover { hovered = $0 }
    }
}

private struct InspectorEmpty: View {
    let symbol: String
    let text: String
    var detail: String?

    var body: some View {
        VStack(spacing: Theme.Space.s) {
            Image(systemName: symbol)
                .font(.system(size: 22, weight: .light))
                .foregroundStyle(Theme.onSurfaceVariant)
                .accessibilityHidden(true)
            Text(verbatim: text)
                .font(Theme.Fonts.label)
                .foregroundStyle(Theme.onSurface)
            if let detail {
                Text(verbatim: detail)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .multilineTextAlignment(.center)
        .frame(maxWidth: .infinity)
        .padding(.vertical, Theme.Space.xxl)
    }
}

/// The open session: who the senator is (as Xcode's Identity inspector
/// reads), then its workspace and runtime, in Xcode's two-column
/// right-aligned grid. Read-only: the core has no alias or duty setter yet.
private struct SessionFacts: View {
    let store: CoreStore
    let session: SessionLine

    var body: some View {
        let s = session
        let roster = s.committee.flatMap { c in store.roster.first { $0.committee == c } }
        InspectorGroup(title: L("inspector.senator"), showsDivider: false) {
            SessionAliasFact(store: store, session: s)
            Fact(label: L("inspector.senator_id")) {
                Text(verbatim: Mentions.id(s.mention))
                    .font(.system(size: 11, design: .monospaced))
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .textSelection(.enabled)
                    .help(Mentions.id(s.mention))
            }
            if let committee = s.committee {
                Fact(label: LFallback("summary.committee", "Committee"), actionable: true) {
                    FactLink(help: L("committees.open", committee)) {
                        store.place = .committee(committee)
                    } value: {
                        Text(verbatim: committee).foregroundStyle(Theme.committee)
                    }
                }
            }
            Fact(label: L("inspector.role")) {
                Text(verbatim: L(s.chair ? "inspector.role_chair" : "inspector.role_member"))
            }
            if let duty = store.duty(of: Mentions.id(s.mention), in: s.committee) {
                Fact(label: L("ledger.duty")) {
                    Text(verbatim: duty)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
            }
            if !s.chair, let roster, let chairId = roster.chairId {
                ChairFact(store: store, roster: roster, chairId: chairId)
            }
            Fact(label: L("inspector.status")) {
                if let detail = s.hosted?.statusDetail, !detail.isEmpty {
                    Text(verbatim: "\(s.statusLabel) · \(detail)")
                } else {
                    Text(verbatim: s.statusLabel)
                }
            }
            if let note = s.hosted?.autoResumeNote, !note.isEmpty {
                Fact(label: LFallback("inspector.auto_resume", "Auto-resume")) {
                    Text(verbatim: note)
                        .foregroundStyle(Theme.attention)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Fact(label: L("inspector.session_id"), actionable: true) {
                HStack(alignment: .center, spacing: 4) {
                    Text(verbatim: s.sessionId)
                        .font(.system(size: 11, design: .monospaced))
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .textSelection(.enabled)
                        .help(s.sessionId)
                    Spacer(minLength: 0)
                    CopyButton(text: s.sessionId, label: L("copy.session_id"), side: 24)
                        .font(.system(size: 10.5))
                        .foregroundStyle(.secondary)
                        .buttonStyle(.plain)
                }
            }
            if let started = s.hosted?.startedAt {
                Fact(label: L("inspector.started")) {
                    Text(started, format: .dateTime.month(.abbreviated).day().hour().minute())
                }
            }
            Fact(label: L("inspector.last_activity")) {
                TimedMention(date: s.lastActivity) { L("session.active_ago", $0) }
            }
            Fact(label: L("inspector.runtime")) {
                Text(verbatim: [s.runtime, s.model].compactMap { $0 }.joined(separator: " · "))
                    .textSelection(.enabled)
            }
            if let badge = store.app.machineBadge(for: s) {
                Fact(label: L("inspector.machine")) {
                    HStack(spacing: Theme.Space.xs) {
                        MachinePill(info: badge)
                        if badge.here {
                            Text(verbatim: L("machines.tag_this_mac"))
                                .foregroundStyle(.secondary)
                        }
                    }
                }
            }
            let elsewhere = store.app.remoteMachine(of: s)
            Fact(label: L("inspector.directory"), actionable: true) {
                FactLink(help: elsewhere.map { L("inspector.copy_remote_path", $0) } ?? L("inspector.reveal_in_finder")) {
                    // A directory on another machine: its path, not this
                    // Mac's folder of the same name.
                    if let elsewhere {
                        copyPathOnMachine(s.dir, machine: elsewhere, store: store)
                    } else {
                        revealInFinder(s.dir)
                    }
                } value: {
                    Text(verbatim: s.dir)
                        .font(InspectorFonts.mono)
                        .lineLimit(3)
                        .truncationMode(.middle)
                        .textSelection(.enabled)
                        .help(s.dir)
                }
            }
            if let branch = s.branch {
                Fact(label: L("inspector.branch")) {
                    Label(branch, systemImage: "arrow.triangle.branch")
                        .font(InspectorFonts.mono)
                        .textSelection(.enabled)
                }
            }
            if let warning = s.hosted?.hostWarning {
                Fact(label: L("inspector.warning")) {
                    Text(verbatim: warning)
                        .foregroundStyle(Theme.attention)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        if let committee = s.committee {
            SessionStanding(store: store, session: s, committee: committee)
        }
    }
}

/// The session's alias row with inline editing (`senate alias`).
private struct SessionAliasFact: View {
    let store: CoreStore
    let session: SessionLine
    @State private var editing = false
    @State private var draft = ""
    @FocusState private var focused: Bool

    private var senatorId: String { Mentions.id(session.mention) }
    private var busy: Bool { store.isBusy("alias:\(senatorId)") }

    /// The bare alias name (without a `committee::` prefix), or empty when the
    /// session has no alias yet.
    private var currentAlias: String {
        let name = session.displayName
        if name == senatorId { return "" }
        if let range = name.range(of: "::", options: .backwards) {
            return String(name[range.upperBound...])
        }
        return name
    }

    var body: some View {
        Fact(label: L("inspector.alias"), actionable: true) {
            if editing {
                HStack(spacing: 4) {
                    TextField(L("inspector.alias"), text: $draft)
                        .textFieldStyle(.roundedBorder)
                        .controlSize(.small)
                        .font(.system(size: 11.5))
                        .focused($focused)
                        .disabled(busy)
                        .onSubmit { save() }
                        .onExitCommand { cancel() }
                    Button { save() } label: {
                        Image(systemName: "checkmark")
                            .font(.system(size: 10.5, weight: .semibold))
                            .frame(width: 24, height: 24)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .foregroundStyle(Theme.primary)
                    .disabled(busy || draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    .help(LFallback("config.save", "Save"))
                    .accessibilityLabel(LFallback("config.save", "Save"))
                    Button { cancel() } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: 10.5, weight: .semibold))
                            .frame(width: 24, height: 24)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .foregroundStyle(.secondary)
                    .disabled(busy)
                    .help(L("close.cancel"))
                    .accessibilityLabel(L("close.cancel"))
                }
            } else {
                HStack(alignment: .center, spacing: 4) {
                    Text(verbatim: session.displayName)
                        .fontWeight(.medium)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .textSelection(.enabled)
                    Spacer(minLength: 0)
                    if busy {
                        ProgressView().controlSize(.mini)
                    } else if store.state.online {
                        Button {
                            draft = currentAlias
                            editing = true
                            focused = true
                        } label: {
                            Image(systemName: "pencil")
                                .font(.system(size: 10.5))
                                .foregroundStyle(.secondary)
                                .frame(width: 24, height: 24)
                                .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .help(LFallback("inspector.edit_alias", "Rename alias"))
                        .accessibilityLabel(LFallback("inspector.edit_alias", "Rename alias"))
                    }
                }
            }
        }
        .onChange(of: session.sessionId) { editing = false }
    }

    private func save() {
        let next = draft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !next.isEmpty else { return }
        if next == currentAlias {
            editing = false
            return
        }
        Task {
            let ok = await store.setAlias(senator: senatorId, alias: next, committee: session.committee)
            if ok { editing = false }
        }
    }

    private func cancel() {
        editing = false
        focused = false
    }
}

/// An A2A seat: who it is and its duty, how it stands, how many threads it
/// has open; then its agent card (endpoint, skills, the committees it may
/// work in), shown as not reported until the core carries them.
private struct A2AFacts: View {
    let store: CoreStore
    let session: SessionLine

    var body: some View {
        let s = session
        let committee = s.committee
        let threads = committee.map { A2A.threads(for: s, in: store.threads.threads($0)) } ?? []
        let active = threads.filter { $0.state != "archived" }.count
        InspectorGroup(title: L("inspector.a2a_seat"), showsDivider: false) {
            Fact(label: L("inspector.alias")) {
                HStack(spacing: 4) {
                    Image(systemName: A2A.symbol)
                        .foregroundStyle(Theme.primary)
                        .accessibilityHidden(true)
                    Text(verbatim: s.displayName)
                        .fontWeight(.medium)
                        .textSelection(.enabled)
                }
            }
            Fact(label: L("inspector.senator_id")) {
                Text(verbatim: Mentions.id(s.mention))
                    .font(.system(size: 11, design: .monospaced))
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .textSelection(.enabled)
                    .help(Mentions.id(s.mention))
            }
            if let committee {
                Fact(label: LFallback("summary.committee", "Committee"), actionable: true) {
                    FactLink(help: L("committees.open", committee)) {
                        store.place = .committee(committee)
                    } value: {
                        Text(verbatim: committee).foregroundStyle(Theme.committee)
                    }
                }
            }
            Fact(label: L("ledger.duty")) {
                if let duty = s.duty ?? store.duty(of: Mentions.id(s.mention), in: committee) {
                    Text(verbatim: duty)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                } else {
                    Text(verbatim: L("inspector.a2a_not_reported")).foregroundStyle(.tertiary)
                }
            }
            Fact(label: L("inspector.status")) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: s.statusLabel)
                    if let error = s.a2aError, !error.isEmpty {
                        Text(verbatim: error)
                            .font(.system(size: 11))
                            .foregroundStyle(Theme.attention)
                            .fixedSize(horizontal: false, vertical: true)
                            .textSelection(.enabled)
                    }
                }
            }
            Fact(label: L("inspector.a2a_active_threads")) {
                Text(verbatim: String(active)).monospacedDigit()
            }
            Fact(label: L("inspector.last_activity")) {
                TimedMention(date: s.lastActivity) { L("session.active_ago", $0) }
            }
        }
        InspectorGroup(title: L("inspector.a2a_card")) {
            ForEach(A2ACardField.allCases, id: \.self) { field in
                Fact(label: field.label) {
                    if let value = field.value(for: s) {
                        Text(verbatim: value)
                            .font(field.font)
                            .fixedSize(horizontal: false, vertical: true)
                            .textSelection(.enabled)
                    } else {
                        Text(verbatim: L("inspector.a2a_not_reported")).foregroundStyle(.tertiary)
                    }
                }
            }
        }
        if let committee {
            SessionStanding(store: store, session: s, committee: committee)
        }
    }
}

/// What an A2A seat's agent card says, once the core reports it.
enum A2ACardField: CaseIterable {
    case url, skills, allowedCommittees

    var label: String {
        switch self {
        case .url: L("inspector.a2a_url")
        case .skills: L("inspector.a2a_skills")
        case .allowedCommittees: L("inspector.a2a_committees")
        }
    }

    var font: Font {
        switch self {
        case .url: .system(size: 11, design: .monospaced)
        case .skills, .allowedCommittees: .system(size: 12)
        }
    }

    func value(for session: SessionLine) -> String? {
        switch self {
        case .url:
            session.a2aUrl.flatMap { $0.isEmpty ? nil : $0 }
        case .skills:
            session.a2aSkills.isEmpty ? nil : session.a2aSkills.joined(separator: ", ")
        case .allowedCommittees:
            session.allowedCommittees.isEmpty ? nil : session.allowedCommittees.joined(separator: ", ")
        }
    }
}

/// Where the session's senator stands on its committee: their latest
/// checkpoint, the threads they own or are handed next, and the decisions
/// in force there (or, before any, what agents noted, marked unconfirmed).
/// Each group is left out when it has nothing.
private struct SessionStanding: View {
    let store: CoreStore
    let session: SessionLine
    let committee: String

    var body: some View {
        let brief = CommitteeBriefs.shared.brief(committee)
        let checkpoint = brief?.checkpoint(for: session.mention)
        let related = store.threadsInvolving(mention: session.mention, in: committee)
        let confirmed = !(brief?.decisions.isEmpty ?? true)
        let decisions = (confirmed ? brief?.decisions : brief?.decisionNotes) ?? []
        // A stack, not a group: its task runs even when nothing is shown yet.
        VStack(alignment: .leading, spacing: 12) {
            if let checkpoint {
                InspectorGroup(title: L("inspector.checkpoint")) {
                    VStack(alignment: .leading, spacing: 3) {
                        Text(LedgerText.attributed(checkpoint.summary, committee: committee))
                            .font(.system(size: 11.5))
                            .foregroundStyle(.primary)
                            .lineLimit(4)
                            .fixedSize(horizontal: false, vertical: true)
                            .textSelection(.enabled)
                        HStack(spacing: 6) {
                            if checkpoint.stale {
                                Label(L("brief.stale"), systemImage: "clock.arrow.circlepath")
                                    .foregroundStyle(Theme.attention)
                                    .help(L("brief.stale_help"))
                            }
                            Ago(date: checkpoint.at)
                            if let branch = checkpoint.branch, !branch.isEmpty {
                                Label(branch, systemImage: "arrow.triangle.branch")
                                    .lineLimit(1)
                                    .truncationMode(.middle)
                            }
                            Spacer(minLength: 0)
                            Button {
                                store.openThread(committee: committee, root: checkpoint.seq)
                            } label: {
                                Text(verbatim: "#\(checkpoint.seq)")
                                    .foregroundStyle(Theme.primary)
                            }
                            .buttonStyle(.plain)
                            .help(L("ledger.open_checkpoint", Int64(checkpoint.seq)))
                        }
                        .font(.system(size: 10.5))
                        .foregroundStyle(.secondary)
                    }
                    .padding(.horizontal, Theme.Space.xs)
                }
            }
            if !related.isEmpty {
                InspectorGroup(title: L("inspector.threads"), count: related.count) {
                    ForEach(related) { item in
                        InspectorWorkRow(store: store, item: item, committee: committee)
                    }
                }
            }
            if !decisions.isEmpty {
                InspectorDecisions(decisions: decisions, confirmed: confirmed, committee: committee)
            }
        }
        .task(id: committee) {
            await CommitteeBriefs.shared.load([committee], core: store.core)
            await store.threads.loadIfNeeded(committee)
        }
    }
}

/// A thread involving the senator, in the inspector: opens in Thread Focus
/// over the main content rather than leaving the session.
private struct InspectorWorkRow: View {
    let store: CoreStore
    let item: WorkLedger.Item
    let committee: String

    var body: some View {
        let (root, title, meta, state, waiting, at): (UInt64, String, String, String, Bool, Date?) = switch item.source {
        case let .inbox(row):
            (row.root, row.title, ["#\(row.root)", row.phase ?? row.stateLabel,
                                   row.nextOwner.map { "→ " + Mentions.shared.plain($0, committee: committee) }]
                .compactMap { $0 }.joined(separator: " · "),
             row.state, row.forPerson || row.escalated, row.since)
        case let .listed(t):
            (t.root, t.title, "#\(t.root) · " + ThreadStateMark.label(t.state, waiting: t.waitsOn != nil),
             t.state, t.waitsOn != nil && t.state != "archived", t.lastAt)
        }
        let focused = store.focusedThread?.committee == committee && store.focusedThread?.seq == root
        InspectorRowButton(selected: focused) {
            store.openThreadFocus(committee: committee, seq: root)
        } label: {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                ThreadStateMark(state: state, waiting: waiting)
                VStack(alignment: .leading, spacing: 1) {
                    Text(verbatim: Mentions.shared.plain(title, committee: committee))
                        .font(InspectorFonts.row)
                        .foregroundStyle(.primary)
                        .lineLimit(2)
                    Text(verbatim: meta)
                        .font(InspectorFonts.meta)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                Spacer(minLength: 0)
                if let at {
                    Ago(date: at)
                        .font(InspectorFonts.meta)
                        .foregroundStyle(.secondary)
                }
            }
        }
    }
}

/// The decisions in force on a committee, newest first; before any is
/// recorded, what agents noted as decided, marked unconfirmed.
private struct InspectorDecisions: View {
    let decisions: [BriefLine]
    let confirmed: Bool
    let committee: String

    var body: some View {
        InspectorGroup(title: L("inspector.decisions_in_force"), count: confirmed ? decisions.count : nil) {
            if !confirmed {
                UnconfirmedTag()
                    .font(.system(size: 10.5))
                    .padding(.horizontal, Theme.Space.xs)
            }
            ForEach(decisions.prefix(3), id: \.seq) { line in
                Text(LedgerText.attributed(line.text, committee: committee))
                    .font(.system(size: 11.5))
                    .foregroundStyle(.primary)
                    .lineLimit(4)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
                    .help(LedgerText.plain(line.by, committee: committee))
                    .padding(.horizontal, Theme.Space.xs)
                    .padding(.vertical, 1)
            }
        }
    }
}

/// A committee's chair, with an arrow to the chair's session when this Mac
/// has it, else to the committee.
private struct ChairFact: View {
    let store: CoreStore
    let roster: RosterCommittee
    let chairId: String

    var body: some View {
        let session = roster.members.first { $0.senatorId == chairId }?.sessionId.flatMap { store.session($0) }
        Fact(label: L("inspector.chair"), actionable: true) {
            FactLink(help: session.map { L("inspector.open_session", $0.displayName) }
                     ?? L("committees.open", roster.committee)) {
                if let session { store.place = .session(session.sessionId) }
                else { store.place = .committee(roster.committee) }
            } value: {
                ChairName(name: roster.chairDisplayName, id: chairId, live: roster.chairLive,
                          committee: roster.committee, copyable: false)
            }
        }
    }
}

/// The open committee: its chair and how many are active.
private struct CommitteeFacts: View {
    let store: CoreStore
    let committee: String

    var body: some View {
        let roster = store.roster.first { $0.committee == committee }
        VStack(alignment: .leading, spacing: Theme.Space.xs) {
            Text(verbatim: committee)
                .font(Theme.Fonts.heading)
                .foregroundStyle(Theme.committee)
                .lineLimit(1)
            if let roster {
                Text(verbatim: L("committees.active", Int64(roster.activeMembers)))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
            }
        }
        .padding(.horizontal, Theme.Space.xs)
        if let roster, let chairId = roster.chairId {
            ChairFact(store: store, roster: roster, chairId: chairId)
            if let duty = store.duty(of: chairId, in: committee) {
                Fact(label: L("ledger.duty")) {
                    Text(verbatim: duty)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
            }
        }
        CommitteeStanding(store: store, committee: committee)
        let sessions = store.state.groups.first { $0.committee == committee }?.sessions ?? []
        let liveDirs = sessions
            .filter { $0.status != .stopped && !$0.dir.isEmpty }
            .map(\.dir)
        let dirs = Array(Set(liveDirs.isEmpty
            ? sessions.map(\.dir).filter { !$0.isEmpty && FileManager.default.fileExists(atPath: $0) }
            : liveDirs
        )).sorted()
        if !dirs.isEmpty {
            InspectorGroup(title: L("inspector.workspace")) {
                ForEach(dirs, id: \.self) { dir in
                    FactLink(help: L("inspector.reveal_in_finder")) {
                        revealInFinder(dir)
                    } value: {
                        Text(verbatim: dir)
                            .font(InspectorFonts.mono)
                            .foregroundStyle(Theme.onSurface)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .textSelection(.enabled)
                            .help(dir)
                    }
                    .padding(.horizontal, Theme.Space.xs)
                    .padding(.vertical, 2)
                }
            }
        }
    }
}

/// How a committee stands, in counts: what waits on you, the work in
/// flight, the questions open, the decisions in force; then the active
/// conferences it sits in. A count of nothing is not drawn.
private struct CommitteeStanding: View {
    let store: CoreStore
    let committee: String

    var body: some View {
        let brief = CommitteeBriefs.shared.brief(committee)
        let waiting = (store.waitingByCommittee.first { $0.committee == committee }?.items.count ?? 0)
            + store.prompts.filter { $0.committee == committee }.count
        let inFlight = Set(store.state.inbox.filter { $0.committee == committee && $0.state != "archived" }.map(\.key))
            .union(store.threads.threads(committee).filter { $0.state != "archived" }.map { "\($0.committee):\($0.root)" })
            .count
        let questions = brief?.openQuestions.count ?? 0
        let decisions = brief?.decisions.count ?? 0
        let notes = decisions == 0 ? brief?.decisionNotes.count ?? 0 : 0
        let conferences = store.state.conferences.filter { c in
            c.isActive && c.seats.contains { $0.committee == committee }
        }
        if waiting + inFlight + questions + decisions + notes > 0 || !conferences.isEmpty {
            InspectorGroup(title: L("inspector.standing")) {
                if waiting > 0 {
                    Fact(label: L("ledger.needs_you")) {
                        Text(verbatim: "\(waiting)").monospacedDigit().foregroundStyle(Theme.attention)
                    }
                }
                if inFlight > 0 {
                    Fact(label: L("ledger.work"), actionable: true) {
                        FactLink(help: L("sidebar.threads_all")) {
                            store.place = .threads(committee)
                        } value: {
                            Text(verbatim: "\(inFlight)").monospacedDigit()
                        }
                    }
                }
                if questions > 0 {
                    Fact(label: L("brief.open_questions")) {
                        Text(verbatim: "\(questions)").monospacedDigit()
                    }
                }
                if decisions > 0 {
                    Fact(label: L("brief.decisions")) {
                        Text(verbatim: "\(decisions)").monospacedDigit()
                    }
                } else if notes > 0 {
                    Fact(label: L("brief.decisions")) {
                        Text(verbatim: L("ledger.noted_count", Int64(notes)))
                            .foregroundStyle(.secondary)
                    }
                }
                ForEach(conferences, id: \.id) { conference in
                    Fact(label: LFallback("summary.conference_title", "Conference"), actionable: true) {
                        FactLink(help: conference.topic) {
                            store.place = .conference(conference.id)
                        } value: {
                            Text(verbatim: conference.topic)
                                .lineLimit(2)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                }
            }
        }
    }
}

/// The open thread: its title, state, parties, artifacts and linked downstream
/// in Xcode's two-column right-aligned inspector grid.
private struct ThreadFacts: View {
    let store: CoreStore
    let committee: String
    let root: UInt64

    var body: some View {
        let row = store.row("\(committee):\(root)")
        let view = row.flatMap { store.threadView(for: $0) }
        let listed = store.threads.threads(committee).first { $0.root == root }
        let phase = row?.phase ?? view?.phase
        let artifacts = (row?.artifacts.isEmpty == false ? row?.artifacts : nil) ?? view?.artifacts ?? []
        let nextOwner = row?.nextOwner ?? view?.nextOwner
        let awaiting = (row?.awaitingAcceptance == true) || (view?.awaitingAcceptance == true)

        VStack(alignment: .leading, spacing: Theme.Space.s) {
            VStack(alignment: .leading, spacing: Theme.Space.xs) {
                Text(verbatim: Mentions.shared.plain(row?.title ?? listed?.title ?? "#\(root)", committee: committee))
                    .font(Theme.Fonts.heading)
                    .foregroundStyle(Theme.onSurface)
                    .lineLimit(3)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
                // How it stands, in plain secondary text: no pills.
                let standing = [row?.stateLabel ?? listed.map { ThreadStateMark.label($0.state, waiting: $0.waitsOn != nil) }, row?.kindLabel]
                    .compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: " · ")
                if awaiting || !standing.isEmpty {
                    HStack(spacing: 4) {
                        if awaiting {
                            Text(verbatim: L("thread.pending_acceptance"))
                                .foregroundStyle(Theme.attention)
                                .fontWeight(.medium)
                            if !standing.isEmpty { Text(verbatim: "·").accessibilityHidden(true) }
                        }
                        Text(verbatim: standing)
                            .foregroundStyle(row?.forPerson == true ? Theme.attention : Theme.onSurfaceVariant)
                    }
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .lineLimit(1)
                }
            }
            .padding(.horizontal, Theme.Space.xs)

            InspectorGroup(title: LFallback("summary.thread_title", "Thread"), showsDivider: false) {
                Fact(label: "ID") {
                    Text(verbatim: "#\(root)")
                        .font(.system(size: 11, design: .monospaced))
                        .textSelection(.enabled)
                }
                Fact(label: LFallback("summary.committee", "Committee"), actionable: true) {
                    FactLink(help: L("committees.open", committee)) {
                        store.place = .committee(committee)
                    } value: {
                        Text(verbatim: committee).foregroundStyle(Theme.committee)
                    }
                }
                if let phase, !phase.isEmpty {
                    Fact(label: L("inspector.phase")) {
                        Text(verbatim: phase)
                            .fontWeight(.medium)
                            .textSelection(.enabled)
                    }
                }
                if awaiting {
                    Fact(label: L("inspector.acceptance")) {
                        Text(verbatim: L("thread.pending_acceptance"))
                            .foregroundStyle(Theme.attention)
                    }
                }
                if let row {
                    Fact(label: LFallback("summary.from", "From")) {
                        MentionText(row.onBehalfOf.map { L("inbox.from_for", row.from, $0) } ?? row.from)
                    }
                    if !row.to.isEmpty {
                        Fact(label: LFallback("summary.to", "To")) {
                            MentionText(row.to.joined(separator: ", "))
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    }
                    if let owner = row.owner {
                        Fact(label: LFallback("summary.owner", "Owner")) {
                            MentionText(owner)
                        }
                    }
                    if let takeover = row.takeover {
                        Fact(label: LFallback("summary.takeover", "Taken over")) {
                            MentionText(takeover)
                        }
                    }
                    if let nextOwner {
                        Fact(label: L("thread.next_owner")) {
                            MentionText(nextOwner)
                        }
                    }
                    if let escalated = row.escalatedTo {
                        Fact(label: LFallback("summary.escalated_to", "Escalated")) {
                            MentionText(escalated)
                        }
                    }
                    if let reason = row.reason {
                        Fact(label: LFallback("summary.reason", "Reason")) {
                            Text(verbatim: reason)
                                .fixedSize(horizontal: false, vertical: true)
                                .textSelection(.enabled)
                        }
                    }
                    if let downstream = row.linkedDownstream {
                        let dPhase = downstream.phase.map { " · \($0)" } ?? ""
                        let dSteps = downstream.stepsTotal > 0 ? " · \(downstream.stepsDone)/\(downstream.stepsTotal)" : ""
                        Fact(label: L("thread.downstream")) {
                            Button {
                                store.openThread(committee: downstream.committee, root: downstream.root)
                            } label: {
                                Text(verbatim: "\(downstream.committee) #\(downstream.root) · \(downstream.stateLabel)\(dPhase)\(dSteps)")
                                    .foregroundStyle(Theme.primary)
                                    .multilineTextAlignment(.leading)
                            }
                            .buttonStyle(.plain)
                        }
                    }
                    Fact(label: LFallback("summary.last_activity", "Last activity")) {
                        Ago(date: row.since)
                    }
                } else if let listed {
                    Fact(label: LFallback("summary.from", "From")) {
                        Text(verbatim: ThreadParties.line(listed))
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    Fact(label: L("inspector.status")) {
                        Text(verbatim: ThreadStateMark.label(listed.state, waiting: listed.waitsOn != nil))
                    }
                    if let owner = listed.owner {
                        Fact(label: LFallback("summary.owner", "Owner")) {
                            MentionText(owner)
                        }
                    }
                    if let waitsOn = listed.waitsOn {
                        Fact(label: L("inspector.waits_on")) {
                            MentionText(waitsOn)
                        }
                    }
                    if let escalated = listed.escalatedTo {
                        Fact(label: LFallback("summary.escalated_to", "Escalated")) {
                            MentionText(escalated)
                        }
                    }
                    if let at = listed.lastAt {
                        Fact(label: LFallback("summary.last_activity", "Last activity")) {
                            Ago(date: at)
                        }
                    }
                }
            }

            if !artifacts.isEmpty {
                InspectorGroup(title: LFallback("summary.artifacts", "Artifacts"), count: artifacts.count) {
                    VStack(alignment: .leading, spacing: Theme.Space.xs) {
                        ForEach(artifacts, id: \.self) { artifact in
                            Text(verbatim: "\(artifact.label): \(artifact.value)")
                                .font(.system(size: 11, design: .monospaced))
                                .foregroundStyle(Theme.onSurfaceVariant)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 3)
                                .background(Theme.containerHigh, in: RoundedRectangle(cornerRadius: 6))
                                .textSelection(.enabled)
                        }
                    }
                }
            }
        }
        .environment(\.mentionCommittee, committee)
    }
}

/// The open conference: its metadata and seat statuses in Xcode's
/// two-column right-aligned inspector grid.
private struct ConferenceFacts: View {
    let store: CoreStore
    let id: String

    private var summary: ConferenceSummaryView? {
        if let detail = store.conference, detail.summary.id == id {
            return detail.summary
        }
        return store.state.conferences.first { $0.id == id }
    }

    private func badgeColor(_ status: String) -> Color {
        switch status {
        case "seated", "delegate": Theme.primary
        case "absent": Theme.onSurfaceVariant
        default: Theme.attention
        }
    }

    var body: some View {
        if let summary {
            InspectorGroup(title: LFallback("summary.conference_title", "Conference"), showsDivider: false) {
                Fact(label: LFallback("summary.conference_title", "Conference")) {
                    Text(verbatim: summary.topic)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
                Fact(label: "ID") {
                    Text(verbatim: summary.id)
                        .font(.system(size: 11, design: .monospaced))
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .textSelection(.enabled)
                        .help(summary.id)
                }
                Fact(label: LFallback("summary.convener", "Convener")) {
                    MentionText(summary.convener)
                }
                if summary.round > 0 {
                    Fact(label: LFallback("summary.round", "Round")) {
                        Text(verbatim: "\(summary.round)")
                    }
                }
                Fact(label: LFallback("summary.last_activity", "Last activity")) {
                    Ago(date: summary.adjournedAt ?? summary.createdAt)
                }
            }

            if !summary.seats.isEmpty {
                InspectorGroup(title: LFallback("summary.seats", "Seats"), count: summary.seats.count) {
                    VStack(alignment: .leading, spacing: Theme.Space.xs) {
                        ForEach(summary.seats, id: \.target) { seat in
                            let color = badgeColor(seat.status)
                            HStack(spacing: 6) {
                                Text(verbatim: seat.target)
                                    .font(Theme.Fonts.meta.weight(.medium))
                                    .foregroundStyle(Theme.onSurface)
                                Text(verbatim: "·")
                                    .foregroundStyle(Theme.onSurfaceVariant)
                                Text(verbatim: seat.statusLabel)
                                    .font(Theme.Fonts.meta)
                                    .foregroundStyle(color)
                                if let participant = seat.participant {
                                    Text(verbatim: Mentions.shared.plain(participant, committee: seat.committee))
                                        .font(Theme.Fonts.meta)
                                        .foregroundStyle(Theme.onSurfaceVariant)
                                        .lineLimit(1)
                                }
                                Spacer(minLength: 0)
                            }
                            .padding(.horizontal, 8)
                            .padding(.vertical, 4)
                            .background(color.opacity(0.10), in: RoundedRectangle(cornerRadius: 6))
                        }
                    }
                }
            }
        } else {
            InspectorEmpty(symbol: "person.3", text: L("tab.conferences"))
        }
    }
}

/// How many of a committee's threads the inspector lists, and when it
/// offers the rest.
enum InspectorThreads {
    static let shown = 8

    /// `Show all threads` only when some are not listed: more than shown,
    /// or more than the app has read.
    static func showsAll(total: Int, displayed: Int, hasMore: Bool) -> Bool {
        hasMore || total > displayed
    }
}

/// A committee's threads (opening one shows it in the centre) and its
/// members with their roles; a member with a session here opens it.
private struct CommitteeContext: View {
    @Bindable var store: CoreStore
    let committee: String
    let currentThread: UInt64?

    var body: some View {
        let visible = store.threads.threads(committee)
            .filter { store.showInactive || $0.state != "archived" }
        let threads = visible.prefix(InspectorThreads.shown)
        InspectorGroup(title: L("inspector.threads"), count: threads.isEmpty ? nil : threads.count) {
            if threads.isEmpty {
                Text(verbatim: L("inspector.no_threads"))
                    .font(InspectorFonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .padding(.horizontal, Theme.Space.xs)
            }
            ForEach(Array(threads), id: \.root) { t in
                InspectorRowButton(selected: t.root == currentThread) {
                    store.openThread(committee: t.committee, root: t.root)
                } label: {
                    InspectorThreadLabel(thread: t, unread: store.threads.unread(t))
                }
                .help(ThreadStateMark.label(t.state, waiting: t.waitsOn != nil))
            }
            if InspectorThreads.showsAll(
                total: visible.count, displayed: threads.count,
                hasMore: store.threads.more.contains(committee)
            ) {
                Button(L("inspector.show_all")) { store.place = .threads(committee) }
                    .buttonStyle(.plain)
                    .font(InspectorFonts.meta)
                    .foregroundStyle(Theme.primary)
                    .padding(.horizontal, Theme.Space.xs)
                    .padding(.top, 2)
            }
        }
        .task(id: committee) { await store.threads.loadIfNeeded(committee) }

        let roster = store.roster.first { $0.committee == committee }
        let members = (roster?.members ?? [])
            .filter { store.showInactive || $0.active }
            .sorted { a, b in
                let ca = a.senatorId == roster?.chairId, cb = b.senatorId == roster?.chairId
                if ca != cb { return ca }
                if a.active != b.active { return a.active }
                return a.displayName.localizedStandardCompare(b.displayName) == .orderedAscending
            }
        InspectorGroup(title: L("inspector.members"), count: members.isEmpty ? nil : members.count) {
            if members.isEmpty {
                Text(verbatim: L("inspector.no_members"))
                    .font(InspectorFonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .padding(.horizontal, Theme.Space.xs)
            }
            ForEach(members) { member in
                let session = member.sessionId.flatMap { store.session($0) }
                let current = if case let .session(id) = store.place { id == session?.sessionId } else { false }
                MemberRow(
                    member: member,
                    session: session,
                    chair: member.senatorId == roster?.chairId,
                    secretarySessionID: store.secretarySession?.sessionId,
                    selected: current,
                    compact: true
                ) { id in
                    store.place = .session(id)
                }
            }
        }
    }
}

/// A thread row's label inside `InspectorRowButton`, adapting text contrast
/// when rendered over an active `selectedContentBackgroundColor` fill.
private struct InspectorThreadLabel: View {
    let thread: CommitteeThread
    let unread: Bool
    @Environment(\.backgroundProminence) private var backgroundProminence
    @Environment(\.colorSchemeContrast) private var contrast

    var body: some View {
        let onAccent = backgroundProminence == .increased
        let primary = onAccent ? Theme.onSelection(active: true) : Theme.onSurface
        let secondary = onAccent
            ? Theme.onSelection(active: true).opacity(contrast == .increased ? 1.0 : 0.92)
            : Theme.onSurfaceVariant
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            ThreadStateMark(state: thread.state, waiting: thread.waitsOn != nil && thread.state != "archived")
            VStack(alignment: .leading, spacing: 1) {
                Text(verbatim: Mentions.shared.plain(thread.title, committee: thread.committee))
                    .font(InspectorFonts.row.weight(unread ? .semibold : .regular))
                    .foregroundStyle(primary)
                    .lineLimit(2)
                Text(verbatim: ThreadParties.line(thread))
                    .font(InspectorFonts.meta)
                    .foregroundStyle(secondary)
                    .lineLimit(1)
            }
            Spacer(minLength: 0)
            if let at = thread.lastAt {
                Ago(date: at)
                    .font(InspectorFonts.meta)
                    .foregroundStyle(secondary)
            }
        }
    }
}

// MARK: - Needs You

/// Everything waiting on the person: what holds an agent at a permission
/// first (answered here), then what is put to them (opened where it is
/// answered). On a committee, a thread in it or a session, only what waits
/// there; on a global page, everything. The Sidebar's Inbox holds the rest.
/// A native list, so a two-finger swipe decides a row: Allow, or Accept &
/// Close / Mark Done, from the leading edge; Deny or Archive from the
/// trailing. The same actions are in each row's menu. The column is narrow,
/// so a hovered row only lights: no icons over its title and time.
private struct InspectorNeedsYou: View {
    @Bindable var store: CoreStore

    /// Symmetric row insets for rounded hover highlights in the Inspector.
    private static let insets = EdgeInsets(top: 1, leading: 6, bottom: 1, trailing: 6)

    var body: some View {
        let scope = NeedsYouScope.of(store.place, in: store)
        let list = store.needsYou()
        List {
            Group {
                if !store.state.online {
                    InspectorEmpty(symbol: "wifi.slash", text: L("a11y.offline"))
                } else if list.isEmpty, let scope {
                    InspectorEmpty(
                        symbol: "checkmark.circle",
                        text: L("inspector.scope_clear", scope.committee ?? L("inspector.scope_here"))
                    )
                } else if list.isEmpty {
                    InspectorEmpty(
                        symbol: "checkmark.circle",
                        text: L("inspector.all_clear"),
                        detail: L("inspector.all_clear_detail")
                    )
                }
            }
            .listRowSeparator(.hidden)
            if store.state.online && !list.isEmpty {
                if !list.permissions.isEmpty {
                    Section {
                        ForEach(list.permissions) { item in
                            PermissionRow(store: store, item: item)
                                .listRowInsets(Self.insets)
                        }
                    } header: {
                        NeedsYouHeader(title: L("inspector.permissions"), count: list.permissions.count)
                    }
                }
                if !list.others.isEmpty {
                    Section {
                        ForEach(list.others) { item in
                            NeedsYouRow(store: store, item: item)
                                .listRowInsets(Self.insets)
                        }
                    } header: {
                        NeedsYouHeader(title: L("inspector.escalations"), count: list.others.count)
                    }
                }
            }
        }
        .listStyle(.plain)
        .scrollContentBackground(.hidden)
        .scrollEdgeEffectStyle(.soft, for: .top)
        .rowHoverActions(false)
    }
}

/// A Needs You section's title and count, as the inspector's groups read.
private struct NeedsYouHeader: View {
    let title: String
    let count: Int

    var body: some View {
        HStack(spacing: 4) {
            Text(verbatim: title)
                .font(.system(size: 11, weight: .semibold))
                .foregroundStyle(.secondary)
            Text(verbatim: String(count))
                .font(.system(size: 11))
                .monospacedDigit()
                .foregroundStyle(.tertiary)
        }
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isHeader)
    }
}

/// A permission prompt or a Codex approval: Allow from the leading edge,
/// Deny from the trailing. Neither on a full swipe: a permission is
/// decided on purpose.
private struct PermissionRow: View {
    let store: CoreStore
    let item: Waiting

    var body: some View {
        let online = store.state.online
        switch item.kind {
        case let .prompt(session):
            let disabled = store.isBusy("session:\(session.label)") || !online
            TerminalPromptCard(store: store, session: session)
                .swipeActions(edge: .leading, allowsFullSwipe: false) {
                    if session.promptAnswerable {
                        Button { decide(session, .allow) } label: {
                            Label(L("prompt.allow"), systemImage: "checkmark.circle.fill")
                        }
                        .tint(Theme.successFill)
                        .disabled(disabled)
                    } else {
                        Button { store.attach(session) } label: {
                            Label(L("prompt.attach"), systemImage: "terminal")
                        }
                        .tint(Theme.primaryFill)
                        .disabled(disabled)
                    }
                }
                .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                    if session.promptAnswerable {
                        Button { decide(session, .deny) } label: {
                            Label(L("prompt.deny"), systemImage: "xmark.circle")
                        }
                        .tint(Theme.dangerFill)
                        .disabled(disabled)
                    }
                }
                .contextMenu {
                    if session.promptAnswerable {
                        Button { decide(session, .allow) } label: {
                            Label(L("prompt.allow"), systemImage: "checkmark.circle.fill")
                        }
                        .disabled(disabled)
                        Button(role: .destructive) { decide(session, .deny) } label: {
                            Label(L("prompt.deny"), systemImage: "xmark.circle")
                        }
                        .disabled(disabled)
                    } else {
                        Button { store.attach(session) } label: {
                            Label(L("prompt.attach"), systemImage: "terminal")
                        }
                        .disabled(disabled)
                    }
                }
        case let .approval(approval):
            let disabled = store.isBusy("approval:\(approval.id)") || !online
            ApprovalCard(store: store, approval: approval)
                .swipeActions(edge: .leading, allowsFullSwipe: false) {
                    Button { decide(approval, .allow) } label: {
                        Label(L("approvals.allow"), systemImage: "checkmark.circle.fill")
                    }
                    .tint(Theme.successFill)
                    .disabled(disabled)
                }
                .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                    Button { decide(approval, .deny) } label: {
                        Label(L("approvals.deny"), systemImage: "xmark.circle")
                    }
                    .tint(Theme.dangerFill)
                    .disabled(disabled)
                }
                .contextMenu {
                    Button { decide(approval, .allow) } label: {
                        Label(L("approvals.allow"), systemImage: "checkmark.circle.fill")
                    }
                    .disabled(disabled)
                    Button(role: .destructive) { decide(approval, .deny) } label: {
                        Label(L("approvals.deny"), systemImage: "xmark.circle")
                    }
                    .disabled(disabled)
                }
        case .thread, .docket:
            EmptyView()
        }
    }

    private func decide(_ session: HostedSession, _ decision: ApprovalDecision) {
        Task { _ = await store.decide(session, decision) }
    }

    private func decide(_ approval: ApprovalRequest, _ decision: ApprovalDecision) {
        Task { _ = await store.decide(approval, decision) }
    }
}

/// An escalation or thread put to the person: it opens where it is
/// answered. A thread swipes to Accept & Close (or Mark Done) from the
/// leading edge and to Archive from the trailing; the same are in its menu
/// and its VoiceOver actions.
private struct NeedsYouRow: View {
    let store: CoreStore
    let item: Waiting

    var body: some View {
        let thread: InboxThread? = if case let .thread(t) = item.kind { t } else { nil }
        let docket: DocketEntry? = if case let .docket(d) = item.kind { d } else { nil }
        let busy = thread.map { store.isBusy($0.key) }
            ?? docket.map { store.isBusy("desk:\($0.committee):\($0.seq)") }
            ?? false
        let disabled = busy || !store.state.online
        HoverActionsRow {
            Button { store.open(item) } label: {
                WaitingLine(item: item).contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityActions {
                if let thread { actions(thread, disabled: disabled, icons: false) }
            }
        } actions: {
            if let thread { actions(thread, disabled: disabled, icons: true) }
        }
        .contextMenu {
            if let thread {
                InboxThreadContextMenu(store: store, thread: thread)
            } else if let docket {
                Button {
                    Task { await store.quickDecideDesk(docket, authorize: true) }
                } label: {
                    Label(L("desk.forward_authorize_title"), systemImage: "checkmark.seal.fill")
                }
                .disabled(disabled)
                Button(role: .destructive) {
                    Task { await store.quickDecideDesk(docket, authorize: false) }
                } label: {
                    Label(L("desk.refuse_title"), systemImage: "xmark.circle")
                }
                .disabled(disabled)
                Divider()
                Button { store.open(item) } label: {
                    Label(LFallback("common.open", "Open"), systemImage: "arrow.up.right")
                }
            }
        }
        .swipeActions(edge: .leading, allowsFullSwipe: true) {
            if let thread {
                if thread.awaitingAcceptance {
                    Button { accept(thread) } label: {
                        Label(L("commissions.accept_close"), systemImage: "checkmark.circle")
                    }
                    .tint(Theme.successFill)
                    .disabled(disabled)
                } else if thread.unread {
                    Button { markDone(thread) } label: {
                        Label(L("inbox.done"), systemImage: "checkmark.circle")
                    }
                    .tint(Theme.primaryFill)
                    .disabled(disabled)
                }
            }
        }
        .swipeActions(edge: .trailing, allowsFullSwipe: true) {
            if let thread {
                Button { archive(thread) } label: {
                    Label(L("inbox.archive"), systemImage: "archivebox")
                }
                .tint(Theme.attentionFill)
                .disabled(disabled)
            }
        }
    }

    /// Accept & Close or Mark Done, then Archive: as icons for the pointer,
    /// as named buttons for VoiceOver.
    @ViewBuilder private func actions(_ thread: InboxThread, disabled: Bool, icons: Bool) -> some View {
        if thread.awaitingAcceptance {
            action(icons, "checkmark.circle", L("commissions.accept_close"), Theme.primary) { accept(thread) }
                .disabled(disabled)
        } else if thread.unread {
            action(icons, "checkmark.circle", L("inbox.done"), Theme.onSurfaceVariant) { markDone(thread) }
                .disabled(disabled)
        }
        action(icons, "archivebox", L("inbox.archive"), Theme.onSurfaceVariant) { archive(thread) }
            .disabled(disabled)
    }

    @ViewBuilder private func action(
        _ icon: Bool, _ symbol: String, _ label: String, _ tint: Color, _ run: @escaping () -> Void
    ) -> some View {
        if icon {
            RowIconButton(symbol: symbol, label: label, tint: tint, action: run)
        } else {
            Button(label, action: run)
        }
    }

    private func accept(_ thread: InboxThread) {
        Task { await store.accept(thread) }
    }

    private func markDone(_ thread: InboxThread) {
        Task { await store.markRead(committee: thread.committee, root: thread.root, seen: thread.updated) }
    }

    private func archive(_ thread: InboxThread) {
        Task { await store.close(thread) }
    }
}

/// One waiting item in a line: its mark, what it is, who and how long.
struct WaitingLine: View {
    let item: Waiting

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Image(systemName: item.symbol)
                .font(.system(size: 12))
                .foregroundStyle(Theme.attention)
                .frame(width: 16)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 1) {
                Text(verbatim: Mentions.shared.plain(item.title, committee: item.committee))
                    .font(Theme.Fonts.row.weight(item.unread ? .semibold : .regular))
                    .foregroundStyle(Theme.onSurface)
                    .lineLimit(1)
                Text(verbatim: [item.kindLabel, item.committee].compactMap { $0 }.joined(separator: " · "))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .lineLimit(1)
            }
            Spacer(minLength: 0)
            Ago(date: item.since)
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.onSurfaceVariant)
        }
        .accessibilityElement(children: .combine)
    }
}
