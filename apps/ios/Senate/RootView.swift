import SenateCore
import SwiftUI

/// The app's shell. Pairing first, when there is no Mac yet. Then, folded
/// (an iPhone, or an iPhone Duo closed: compact width) four tabs — Inbox,
/// Secretary, Committees, History; unfolded (a Duo open, an iPad: regular
/// width) a sidebar mirroring the Mac's beside its content. Quick Jump
/// (⌘K, the magnifying glass) opens anything from anywhere.
struct RootView: View {
    @Environment(MachineStore.self) private var machines
    @Environment(CoreStore.self) private var store
    @Environment(Router.self) private var router
    @Environment(\.horizontalSizeClass) private var width

    var body: some View {
        @Bindable var router = router
        Group {
            if machines.machines.isEmpty {
                NavigationStack { PairingView(initialCode: router.pairingCode) }
            } else if width == .regular {
                SplitShell()
            } else {
                TabShell()
            }
        }
        // With no Mac yet, pairing is the whole screen, not a sheet over it.
        .sheet(isPresented: machines.machines.isEmpty ? .constant(false) : $router.pairing) {
            NavigationStack { PairingView(initialCode: router.pairingCode) }
        }
        .sheet(isPresented: $router.showingAccount) {
            NavigationStack { AccountSheet() }
        }
        .sheet(isPresented: $router.quickJump) {
            QuickJumpView()
        }
        .background {
            Button("") { if !machines.machines.isEmpty { router.quickJump = true } }
                .keyboardShortcut("k", modifiers: .command)
                .opacity(0)
                .accessibilityHidden(true)
        }
        .overlay(alignment: .top) { Banner() }
        .onChange(of: store.hidePrivate) { _, hidden in
            if hidden { redirectAwayFromHiddenPrivate() }
        }
        .onChange(of: store.state?.privateCommittees) { _, _ in
            if store.hidePrivate { redirectAwayFromHiddenPrivate() }
        }
    }

    private func redirectAwayFromHiddenPrivate() {
        let hidden = Set((store.state?.privateCommittees ?? []).filter(\.private).map(\.committee))
        guard !hidden.isEmpty else { return }
        if let c = router.committee, hidden.contains(c.name) {
            router.committee = nil
        }
        if let t = router.thread, hidden.contains(t.committee) {
            router.thread = nil
        }
        if let sid = router.session {
            let visible = store.state?.groups.flatMap(\.sessions).contains(where: { $0.sessionId == sid }) ?? false
            if !visible { router.session = nil }
        }
    }
}

/// The magnifying glass in a navigation bar: Quick Jump.
struct QuickJumpButton: View {
    @Environment(Router.self) private var router

    var body: some View {
        Button(String(localized: "Quick Jump"), systemImage: "magnifyingglass") { router.quickJump = true }
            .accessibilityIdentifier("quick-jump")
    }
}

extension View {
    /// Every page a stack can push, wherever it is pushed from.
    func senateDestinations() -> some View {
        self
            .navigationDestination(for: Router.ThreadRef.self) { ThreadDetailView(ref: $0) }
            .navigationDestination(for: Router.DeskRef.self) { DeskItemDetail(ref: $0) }
            .navigationDestination(for: Router.ProposalRef.self) { ProposalReaderView(ref: $0) }
            .navigationDestination(for: Router.CommitteeRef.self) { CommitteeDetailView(committee: $0.name) }
            .navigationDestination(for: String.self) { SessionDetailView(sessionId: $0) }
            .navigationDestination(for: Router.ConferenceRef.self) { ConferenceDetail(id: $0.id) }
            .navigationDestination(for: Router.PastRef.self) { PastSessionView(ref: $0) }
    }
}

/// Compact width: four bottom tabs — Inbox, Secretary, Committees, History.
struct TabShell: View {
    @Environment(Router.self) private var router
    @Environment(CoreStore.self) private var store

    var body: some View {
        @Bindable var router = router
        TabView(selection: $router.section) {
            Tab(Router.Section.inbox.title, systemImage: inboxSymbol, value: Router.Section.inbox) {
                NavigationStack {
                    InboxView()
                        .toolbar { ToolbarItem(placement: .topBarTrailing) { QuickJumpButton() } }
                        .senateDestinations()
                        .navigationDestination(item: $router.thread) { ThreadDetailView(ref: $0) }
                        .navigationDestination(item: $router.deskItem) { DeskItemDetail(ref: $0) }
                        .navigationDestination(item: $router.proposal) { ProposalReaderView(ref: $0) }
                }
            }
            .badge(Int(store.state?.inboxFeed.counts.needsMe ?? 0))

            Tab(Router.Section.secretary.title, systemImage: Router.Section.secretary.symbol, value: Router.Section.secretary) {
                NavigationStack {
                    SecretaryPage()
                        .senateDestinations()
                }
            }

            Tab(Router.Section.committees.title, systemImage: Router.Section.committees.symbol, value: Router.Section.committees) {
                NavigationStack {
                    CommitteesView()
                        .toolbar { ToolbarItem(placement: .topBarTrailing) { QuickJumpButton() } }
                        .senateDestinations()
                        .navigationDestination(item: $router.committee) { CommitteeDetailView(committee: $0.name) }
                        .navigationDestination(item: $router.session) { SessionDetailView(sessionId: $0) }
                        .navigationDestination(item: $router.conference) { ConferenceDetail(id: $0.id) }
                }
            }

            Tab(Router.Section.history.title, systemImage: Router.Section.history.symbol, value: Router.Section.history) {
                NavigationStack {
                    HistoryView()
                        .senateDestinations()
                        .navigationDestination(item: $router.past) { PastSessionView(ref: $0) }
                }
            }
        }
        .tabBarMinimizeBehavior(.onScrollDown)
        .onChange(of: router.past) { _, past in
            if past != nil, router.section != .history { router.section = .history }
        }
    }

    private var inboxSymbol: String {
        (store.state?.inboxFeed.counts.needsMe ?? 0) > 0 ? "tray.full" : "tray"
    }
}

/// Focus pins: the committees the person keeps in the sidebar's Focus band,
/// one per line (as the Mac's `FocusPins`).
enum FocusPins {
    static let key = "focusPinnedCommittees"

    static func list(_ stored: String) -> [String] {
        stored.split(separator: "\n").map(String.init)
    }

    static func toggled(_ stored: String, _ committee: String) -> String {
        var pins = list(stored)
        if let i = pins.firstIndex(of: committee) { pins.remove(at: i) } else { pins.append(committee) }
        return pins.joined(separator: "\n")
    }
}

/// Regular width (a Duo unfolded, an iPad): the Mac's sidebar — Inbox,
/// Secretary, History; Conferences; then committees in the working set's
/// bands (Needs You, Committees, Quiet) — beside the content.
struct SplitShell: View {
    enum SidebarSelection: Hashable {
        case inbox
        case secretary
        case history
        case committee(String)
        case session(String)
        case conference(String)
    }

    @Environment(Router.self) private var router
    @Environment(CoreStore.self) private var store
    @AppStorage(FocusPins.key) private var pins = ""
    @State private var selection: SidebarSelection? = .inbox
    @State private var spawning: CommitteeSheet?
    @State private var newCommittee = false
    @State private var governance: CommitteeSheet?
    @State private var unseating: SessionLine?
    @State private var quietExpanded = false
    @State private var conferencesExpanded = true
    /// Committees whose sessions are folded away.
    @State private var folded: Set<String> = []
    @State private var detailPath = NavigationPath()

    private var visibleGroups: [SessionGroup] {
        store.state?.visibleGroups(excluding: store.secretaryCommittee, showInactive: store.showInactive) ?? []
    }

    private var workingSet: WorkingSet {
        sidebarWorkingSet(groups: visibleGroups, pinned: FocusPins.list(pins))
    }

    private var shownConferences: [ConferenceSummaryView] {
        guard let state = store.state else { return [] }
        return store.showInactive ? state.conferences : state.activeConferences
    }

    /// Secretaries beside the default one, on its committee.
    private var otherSecretaries: [SessionLine] {
        let committee = store.secretaryCommittee
        let main = store.secretarySession?.sessionId
        return (store.state?.groups.first { $0.committee == committee }?.sessions ?? [])
            .filter { $0.sessionId != main && (store.showInactive || $0.active) }
    }

    /// The committee of what is selected.
    private var selectedCommittee: String? {
        switch selection {
        case let .committee(name): name
        case let .session(id): store.state?.groups.first { $0.sessions.contains { $0.sessionId == id } }?.committee
        default: nil
        }
    }

    var body: some View {
        @Bindable var router = router
        NavigationSplitView {
            sidebar
                .navigationSplitViewColumnWidth(min: 215, ideal: 242, max: 280)
        } detail: {
            NavigationStack(path: $detailPath) {
                detailRoot
                    .senateDestinations()
                    .navigationDestination(item: $router.thread) { ThreadDetailView(ref: $0) }
                    .navigationDestination(item: $router.deskItem) { DeskItemDetail(ref: $0) }
                    .navigationDestination(item: $router.proposal) { ProposalReaderView(ref: $0) }
                    .navigationDestination(item: $router.past) { PastSessionView(ref: $0) }
            }
        }
        .navigationSplitViewStyle(.balanced)
        .sheet(item: $spawning) { committee in
            NavigationStack { SpawnView(initialCommittee: committee.id.isEmpty ? nil : committee.id) }
        }
        .sheet(isPresented: $newCommittee) {
            NavigationStack { OpenCommitteeView { name in selection = .committee(name) } }
        }
        .sheet(item: $governance) { committee in
            NavigationStack { GovernanceScreen(committee: committee.id) }
        }
        .confirmationDialog(String(localized: "Unseat \(unseating?.shortName ?? "")?"),
                            isPresented: Binding(get: { unseating != nil }, set: { if !$0 { unseating = nil } }),
                            titleVisibility: .visible, presenting: unseating) { line in
            Button(String(localized: "Unseat"), role: .destructive) { Task { await unseat(line) } }
        } message: { line in
            Text("The senator leaves \(line.committee ?? "its committee"). Its session keeps running; seat it again to bring it back.")
        }
        .onChange(of: router.section, initial: true) { _, newSection in
            syncFromRouter(newSection)
        }
        .onChange(of: router.session, initial: true) { _, sessionId in
            if let sessionId {
                selection = .session(sessionId)
                router.session = nil
            }
        }
        .onChange(of: router.committee, initial: true) { _, committeeRef in
            if let committeeRef {
                selection = .committee(committeeRef.name)
                router.committee = nil
            }
        }
        .onChange(of: router.conference, initial: true) { _, confRef in
            if let confRef {
                selection = .conference(confRef.id)
                router.conference = nil
            }
        }
        .onChange(of: selection) { _, next in
            detailPath = NavigationPath()
            // What the sidebar shows chosen moves the tabs' section too, so
            // a fold back to compact width lands on the same place.
            switch next {
            case .inbox: if router.section != .inbox { router.section = .inbox }
            case .secretary: if router.section != .secretary { router.section = .secretary }
            case .history: if router.section != .history { router.section = .history }
            case .committee, .session, .conference: if router.section != .committees { router.section = .committees }
            case nil: break
            }
        }
    }

    // MARK: Sidebar

    private var sidebar: some View {
        let set = workingSet
        let quietSelected = set.quiet.contains { group in
            group.committee == selectedCommittee
        }
        return List(selection: $selection) {
            Section {
                Label {
                    Text(Router.Section.inbox.title)
                } icon: {
                    Image(systemName: (store.state?.inboxFeed.counts.needsMe ?? 0) > 0 ? "tray.full" : "tray")
                }
                .badge(badge(Int(store.state?.inboxFeed.counts.needsMe ?? 0)))
                .tag(SidebarSelection.inbox)

                HStack(spacing: 8) {
                    Label(Router.Section.secretary.title, systemImage: "sparkles")
                    Spacer()
                    if store.secretaryStarting {
                        ProgressView().controlSize(.small)
                    } else if let line = store.secretarySession {
                        SessionMark(runtime: line.runtime, status: line.status, size: 18)
                    }
                }
                .tag(SidebarSelection.secretary)

                ForEach(otherSecretaries, id: \.sessionId) { line in
                    SidebarSessionRow(line: line)
                        .padding(.leading, 14)
                        .tag(SidebarSelection.session(line.sessionId))
                }

                Label(Router.Section.history.title, systemImage: Router.Section.history.symbol)
                    .tag(SidebarSelection.history)
            }

            if let state = store.state, state.online {
                if !shownConferences.isEmpty {
                    Section(String(localized: "Conferences"), isExpanded: $conferencesExpanded) {
                        ForEach(shownConferences, id: \.id) { conf in
                            HStack(spacing: 8) {
                                Image(systemName: "bubble.left.and.bubble.right")
                                    .foregroundStyle(conf.state == "adjourned" ? Theme.onSurfaceVariant : Theme.committee)
                                Text(conf.topic).lineLimit(1)
                                Spacer()
                                Chip(conf.stateLabel, tone: conf.state == "adjourned" ? .neutral : .accent)
                            }
                            .tag(SidebarSelection.conference(conf.id))
                        }
                    }
                }

                if !set.needsYou.isEmpty {
                    Section {
                        committees(set.needsYou)
                    } header: {
                        Label(String(localized: "Needs You"), systemImage: "hand.raised.fill")
                            .foregroundStyle(Theme.attention)
                    }
                }

                if !set.focus.isEmpty {
                    Section(String(localized: "Committees")) {
                        committees(set.focus)
                    }
                }

                if !set.quiet.isEmpty {
                    Section(String(localized: "Quiet (\(set.quiet.count))"), isExpanded: Binding(
                        get: { quietExpanded || quietSelected },
                        set: { quietExpanded = $0 }
                    )) {
                        committees(set.quiet)
                    }
                }

                if set.needsYou.isEmpty && set.focus.isEmpty && set.quiet.isEmpty {
                    Section(String(localized: "Committees")) {
                        Text("No active committees").foregroundStyle(Theme.onSurfaceVariant)
                    }
                }
            } else {
                Section {
                    Label(store.state == nil ? String(localized: "Connecting…") : String(localized: "Not connected"),
                          systemImage: "wifi.exclamationmark")
                        .foregroundStyle(Theme.onSurfaceVariant)
                }
            }
        }
        .listStyle(.sidebar)
        .navigationTitle(store.machine?.name ?? "Senate")
        .toolbar {
            ToolbarItem(placement: .topBarLeading) {
                ProfileAvatarButton()
            }
            ToolbarItemGroup(placement: .topBarTrailing) {
                QuickJumpButton()
                Menu {
                    Button(String(localized: "New Session…"), systemImage: "plus.bubble") { spawning = CommitteeSheet(id: selectedCommittee ?? "") }
                    Button(String(localized: "New Committee…"), systemImage: "person.3") { newCommittee = true }
                } label: {
                    Image(systemName: "plus")
                }
                .disabled(!store.canControl || !store.online)
                .accessibilityLabel(String(localized: "New"))
            }
        }
        .refreshable { store.refresh() }
    }

    private func badge(_ n: Int) -> Text? {
        n > 0 ? Text("\(n)").foregroundStyle(Theme.attention) : nil
    }

    @ViewBuilder
    private func committees(_ groups: [SessionGroup]) -> some View {
        ForEach(groups, id: \.title) { group in
            if let committee = group.committee {
                let open = !folded.contains(committee) || selectedCommittee == committee && selection != .committee(committee)
                SidebarCommitteeRow(group: group, committee: committee, open: open,
                                    pinned: FocusPins.list(pins).contains(committee)) {
                    if folded.contains(committee) { folded.remove(committee) } else { folded.insert(committee) }
                }
                .tag(SidebarSelection.committee(committee))
                .contextMenu { committeeMenu(committee) }
                if open {
                    ForEach(group.sessions, id: \.sessionId) { line in
                        SidebarSessionRow(line: line)
                            .padding(.leading, 18)
                            .tag(SidebarSelection.session(line.sessionId))
                            .contextMenu { sessionMenu(line) }
                    }
                }
            } else {
                ForEach(group.sessions, id: \.sessionId) { line in
                    SidebarSessionRow(line: line)
                        .tag(SidebarSelection.session(line.sessionId))
                        .contextMenu { sessionMenu(line) }
                }
            }
        }
    }

    @ViewBuilder
    private func committeeMenu(_ committee: String) -> some View {
        let pinned = FocusPins.list(pins).contains(committee)
        Button(String(localized: "New Session…"), systemImage: "plus.bubble") { spawning = CommitteeSheet(id: committee) }
            .disabled(!store.canControl || !store.online)
        Button(pinned ? String(localized: "Unpin from Focus") : String(localized: "Pin to Focus"),
               systemImage: pinned ? "pin.slash" : "pin") {
            pins = FocusPins.toggled(pins, committee)
        }
        Button(String(localized: "Agendas & Orders"), systemImage: "building.columns") { governance = CommitteeSheet(id: committee) }
        Divider()
        if store.isPrivate(committee) {
            Button(String(localized: "Make Public"), systemImage: "lock.open") {
                Task { await store.makeCommitteePublic(committee) }
            }
            .disabled(!store.canSpeak)
        } else {
            Button(String(localized: "Make Private"), systemImage: "lock.fill") {
                Task { await store.makeCommitteePrivate(committee) }
            }
            .disabled(!store.canControl)
        }
    }

    @ViewBuilder
    private func sessionMenu(_ line: SessionLine) -> some View {
        if let hosted = line.hosted {
            if hosted.paused || hosted.hibernated {
                Button(String(localized: "Resume"), systemImage: "play") {
                    Task { await store.control(line.sessionId) { try await $0.resumeSession(label: hosted.label) } }
                }
            } else if hosted.running {
                Button(String(localized: "Pause"), systemImage: "pause") {
                    Task { await store.control(line.sessionId) { try await $0.pauseSession(label: hosted.label) } }
                }
            }
            if hosted.running || hosted.paused || hosted.hibernated {
                Button(String(localized: "Stop"), systemImage: "stop", role: .destructive) {
                    Task { await store.control(line.sessionId) { try await $0.stopSession(label: hosted.label) } }
                }
            } else {
                Button(String(localized: "Restore"), systemImage: "arrow.clockwise") {
                    Task { await store.control(line.sessionId) { try await $0.restoreSession(label: hosted.label) } }
                }
            }
            Divider()
        }
        Button(String(localized: "Copy Mention"), systemImage: "at") { UIPasteboard.general.string = line.mention }
        if line.committee != nil {
            Button(String(localized: "Unseat…"), systemImage: "person.fill.xmark", role: .destructive) { unseating = line }
                .disabled(!store.canSpeak)
        }
    }

    private func unseat(_ line: SessionLine) async {
        guard let committee = line.committee else { return }
        let senator = Mentions.id(line.mention)
        await store.speaker("unseat:\(senator)", reason: String(localized: "Unseat \(line.shortName) from \(committee)")) { core in
            try await core.unseatSenator(committee: committee, senator: senator, userVerified: true)
        }
    }

    // MARK: Detail

    @ViewBuilder
    private var detailRoot: some View {
        switch selection {
        case .inbox, .none:
            InboxView(showsProfileButton: false)
        case .secretary:
            SecretaryPage(showsProfileButton: false)
        case .history:
            HistoryView(showsProfileButton: false)
        case let .committee(name):
            CommitteeDetailView(committee: name)
        case let .session(sessionId):
            SessionDetailView(sessionId: sessionId)
        case let .conference(id):
            ConferenceDetail(id: id)
        }
    }

    private func syncFromRouter(_ section: Router.Section) {
        switch section {
        case .inbox:
            if selection != .inbox { selection = .inbox }
        case .secretary:
            if selection != .secretary { selection = .secretary }
        case .history:
            if selection != .history { selection = .history }
        case .committees:
            if let first = visibleGroups.compactMap(\.committee).first,
               case .inbox = selection ?? .inbox {
                selection = .committee(first)
            }
        }
    }
}

/// A sheet about one committee (`""`: none chosen).
struct CommitteeSheet: Identifiable, Hashable {
    let id: String
}

/// A committee's head in the sidebar: a chevron that folds its sessions,
/// its door (open while something there is live), private and pinned
/// marks, and what waits on the person there.
private struct SidebarCommitteeRow: View {
    @Environment(CoreStore.self) private var store
    let group: SessionGroup
    let committee: String
    let open: Bool
    let pinned: Bool
    let toggle: () -> Void

    var body: some View {
        HStack(spacing: 6) {
            Button(action: toggle) {
                Image(systemName: "chevron.right")
                    .font(.system(size: 10, weight: .semibold))
                    .foregroundStyle(.tertiary)
                    .rotationEffect(.degrees(open ? 90 : 0))
                    .frame(width: 16, height: 22)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .opacity(group.sessions.isEmpty ? 0 : 1)
            .disabled(group.sessions.isEmpty)
            .accessibilityLabel(open ? String(localized: "Fold") : String(localized: "Unfold"))
            Image(systemName: group.active ? "door.left.hand.open" : "door.left.hand.closed")
                .foregroundStyle(group.active ? Theme.committee : Theme.onSurfaceVariant)
                .frame(width: 20)
            Text(committee)
                .font(.subheadline.weight(.semibold))
                .lineLimit(1)
            if group.isPrivate || store.isPrivate(committee) {
                Image(systemName: "lock.fill")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .accessibilityLabel(String(localized: "Private"))
            }
            if pinned {
                Image(systemName: "pin.fill")
                    .font(.caption2)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .accessibilityLabel(String(localized: "Pinned"))
            }
            Spacer(minLength: 4)
            if group.waiting > 0 {
                Text("\(group.waiting)")
                    .font(.caption.weight(.semibold).monospacedDigit())
                    .foregroundStyle(Theme.attention)
                    .accessibilityLabel(String(localized: "\(group.waiting) waiting"))
            }
        }
    }
}

/// A session in the sidebar: its mark, short name, what it is doing, its
/// machine when there are several, a raised hand when it needs you, the
/// chair's crown.
struct SidebarSessionRow: View {
    @Environment(CoreStore.self) private var store
    let line: SessionLine

    private var subtitle: String? {
        if let duty = line.duty?.trimmingCharacters(in: .whitespacesAndNewlines), !duty.isEmpty { return duty }
        if let title = line.title?.trimmingCharacters(in: .whitespacesAndNewlines), !title.isEmpty,
           !title.hasPrefix("You are a senator in Senate"), title.caseInsensitiveCompare("resume") != .orderedSame {
            return title
        }
        return nil
    }

    var body: some View {
        HStack(spacing: 8) {
            SessionMark(runtime: line.runtime, status: line.status, size: 20)
            VStack(alignment: .leading, spacing: 0) {
                HStack(spacing: 4) {
                    Text(line.shortName)
                        .lineLimit(1)
                        .foregroundStyle(line.active ? Theme.onSurface : Theme.onSurfaceVariant)
                    if line.chair {
                        Image(systemName: "crown.fill")
                            .font(.caption2)
                            .foregroundStyle(Theme.speaker)
                            .accessibilityLabel(String(localized: "Chair"))
                    }
                }
                if let subtitle {
                    Text(subtitle)
                        .font(.caption)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(1)
                }
            }
            Spacer(minLength: 4)
            if line.status == .needsYou {
                Image(systemName: "hand.raised.fill")
                    .font(.caption)
                    .foregroundStyle(Theme.attention)
                    .accessibilityLabel(String(localized: "Needs you"))
            }
            if let machine = store.machineBadge(for: line) {
                MachineBadge(machine: machine)
            }
            if line.unread > 0 {
                Text("\(line.unread)")
                    .font(.caption2.weight(.semibold).monospacedDigit())
                    .foregroundStyle(Theme.primary)
            }
        }
    }
}

extension Router.Section {
    var title: String {
        switch self {
        case .inbox: String(localized: "Inbox")
        case .secretary: String(localized: "Secretary")
        case .committees: String(localized: "Committees")
        case .history: String(localized: "History")
        }
    }

    var symbol: String {
        switch self {
        case .inbox: "tray"
        case .secretary: "sparkles"
        case .committees: "person.3"
        case .history: "clock.arrow.circlepath"
        }
    }
}

/// The last failure, at the top for a few seconds.
struct Banner: View {
    @Environment(CoreStore.self) private var store

    var body: some View {
        if let text = store.banner {
            Text(text)
                .font(.callout)
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
                .floatingGlass(in: Capsule())
                .padding(.top, 8)
                .padding(.horizontal)
                .onTapGesture { store.banner = nil }
                .task(id: text) {
                    try? await Task.sleep(for: .seconds(5))
                    if store.banner == text { store.banner = nil }
                }
                .transition(.move(edge: .top).combined(with: .opacity))
                .accessibilityAddTraits(.isStaticText)
        }
    }
}

/// Offline: why, and a way to try now.
struct OfflineNotice: View {
    @Environment(CoreStore.self) private var store

    var body: some View {
        if let state = store.state, !state.online {
            ContentUnavailableView {
                Label(String(localized: "Not connected"), systemImage: "wifi.exclamationmark")
            } description: {
                Text(state.offlineReason ?? String(localized: "The Mac is not reachable on this network."))
            } actions: {
                Button(String(localized: "Try again")) { store.foreground() }
            }
        } else if store.machine == nil {
            ContentUnavailableView(String(localized: "No Mac selected"), systemImage: "desktopcomputer")
        } else if store.state == nil {
            ProgressView(String(localized: "Connecting…"))
        }
    }
}
