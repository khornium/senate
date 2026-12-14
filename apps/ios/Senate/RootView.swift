import SenateCore
import SwiftUI

/// The app's shell. Pairing first, when there is no Mac yet. Then, folded
/// (an iPhone, or an iPhone Duo closed: compact width) a 3-tab bar of
/// Inbox, Secretary and Committees; unfolded (a Duo open, an iPad: regular
/// width) a sidebar mirroring macOS beside its content.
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

/// Compact width: three bottom tabs — Inbox, Secretary, Committees.
struct TabShell: View {
    @Environment(Router.self) private var router
    @Environment(CoreStore.self) private var store

    var body: some View {
        @Bindable var router = router
        TabView(selection: $router.section) {
            Tab(Router.Section.inbox.title, systemImage: Router.Section.inbox.symbol, value: Router.Section.inbox) {
                NavigationStack {
                    InboxView()
                        .navigationDestination(for: Router.ThreadRef.self) { ThreadDetailView(ref: $0) }
                        .navigationDestination(for: Router.DeskRef.self) { DeskItemDetail(ref: $0) }
                        .navigationDestination(for: Router.ProposalRef.self) { ProposalReaderView(ref: $0) }
                        .navigationDestination(item: $router.thread) { ThreadDetailView(ref: $0) }
                        .navigationDestination(item: $router.deskItem) { DeskItemDetail(ref: $0) }
                }
            }
            .badge(Int(store.state?.inboxFeed.counts.needsMe ?? 0))

            Tab(Router.Section.secretary.title, systemImage: Router.Section.secretary.symbol, value: Router.Section.secretary) {
                NavigationStack {
                    SecretaryPage()
                        .navigationDestination(for: Router.ThreadRef.self) { ThreadDetailView(ref: $0) }
                }
            }

            Tab(Router.Section.committees.title, systemImage: Router.Section.committees.symbol, value: Router.Section.committees) {
                NavigationStack {
                    CommitteesView()
                        .navigationDestination(for: Router.CommitteeRef.self) { CommitteeDetailView(committee: $0.name) }
                        .navigationDestination(for: String.self) { SessionDetailView(sessionId: $0) }
                        .navigationDestination(for: Router.ConferenceRef.self) { ConferenceDetail(id: $0.id) }
                        .navigationDestination(for: Router.ThreadRef.self) { ThreadDetailView(ref: $0) }
                        .navigationDestination(item: $router.committee) { CommitteeDetailView(committee: $0.name) }
                        .navigationDestination(item: $router.session) { SessionDetailView(sessionId: $0) }
                        .navigationDestination(item: $router.conference) { ConferenceDetail(id: $0.id) }
                }
            }
        }
    }
}

/// Regular width: streamlined sidebar mirroring macOS (Inbox, Secretary,
/// Committees + active Conferences), with Machines / Settings / Account in
/// the top-bar profile button.
struct SplitShell: View {
    enum SidebarSelection: Hashable {
        case inbox
        case secretary
        case committee(String)
        case session(String)
        case conference(String)
    }

    @Environment(Router.self) private var router
    @Environment(CoreStore.self) private var store
    @State private var selection: SidebarSelection? = .inbox
    @State private var spawning = false

    private var visibleGroups: [SessionGroup] {
        store.state?.visibleGroups(excluding: store.secretaryCommittee, showInactive: store.showInactive) ?? []
    }

    private var shownConferences: [ConferenceSummaryView] {
        guard let state = store.state else { return [] }
        return store.showInactive ? state.conferences : state.activeConferences
    }

    var body: some View {
        @Bindable var router = router
        NavigationSplitView {
            List(selection: $selection) {
                Section {
                    Label(Router.Section.inbox.title, systemImage: Router.Section.inbox.symbol)
                        .badge(Int(store.state?.inboxFeed.counts.needsMe ?? 0))
                        .tag(SidebarSelection.inbox)

                    HStack(spacing: 8) {
                        Label(Router.Section.secretary.title, systemImage: Router.Section.secretary.symbol)
                        Spacer()
                        if store.secretaryStarting {
                            ProgressView().controlSize(.small)
                        } else if let line = store.secretarySession {
                            StatusDot(status: line.status)
                        }
                    }
                    .tag(SidebarSelection.secretary)
                }

                if let state = store.state, state.online {
                    Section {
                        ForEach(visibleGroups, id: \.title) { group in
                            if let committee = group.committee {
                                HStack {
                                    Label(committee, systemImage: "person.3")
                                    if group.isPrivate || store.isPrivate(committee) {
                                        Image(systemName: "lock.fill")
                                            .font(.caption2.weight(.semibold))
                                            .foregroundStyle(.secondary)
                                    }
                                    Spacer()
                                    if group.waiting > 0 {
                                        Tag("\(group.waiting)", tint: .orange)
                                    }
                                }
                                .font(.subheadline.weight(.semibold))
                                .tag(SidebarSelection.committee(committee))
                            } else {
                                Text(group.title)
                                    .font(.caption.weight(.semibold))
                                    .foregroundStyle(.secondary)
                            }

                            ForEach(group.sessions, id: \.sessionId) { line in
                                SidebarSessionRow(line: line)
                                    .padding(.leading, group.committee == nil ? 0 : 12)
                                    .tag(SidebarSelection.session(line.sessionId))
                            }
                        }

                        ForEach(shownConferences, id: \.id) { conf in
                            HStack(spacing: 8) {
                                Image(systemName: "bubble.left.and.bubble.right")
                                    .foregroundStyle(conf.state == "adjourned" ? Color.secondary : Color.accentColor)
                                Text(conf.topic)
                                    .lineLimit(1)
                                Spacer()
                                Tag(conf.stateLabel, tint: conf.state == "adjourned" ? .gray : .blue)
                            }
                            .tag(SidebarSelection.conference(conf.id))
                        }
                    } header: {
                        Text(Router.Section.committees.title)
                    }
                }
            }
            .navigationTitle(store.machine?.name ?? "Senate")
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    ProfileAvatarButton()
                }
                ToolbarItem(placement: .primaryAction) {
                    Button(String(localized: "New session"), systemImage: "plus") { spawning = true }
                        .disabled(!store.canControl || !store.online)
                }
            }
            .sheet(isPresented: $spawning) { NavigationStack { SpawnView() } }
        } detail: {
            NavigationStack {
                detailRoot
                    .navigationDestination(for: Router.ThreadRef.self) { ThreadDetailView(ref: $0) }
                    .navigationDestination(for: Router.DeskRef.self) { DeskItemDetail(ref: $0) }
                    .navigationDestination(for: Router.ProposalRef.self) { ProposalReaderView(ref: $0) }
                    .navigationDestination(for: Router.CommitteeRef.self) { CommitteeDetailView(committee: $0.name) }
                    .navigationDestination(for: String.self) { SessionDetailView(sessionId: $0) }
                    .navigationDestination(for: Router.ConferenceRef.self) { ConferenceDetail(id: $0.id) }
                    .navigationDestination(item: $router.thread) { ThreadDetailView(ref: $0) }
                    .navigationDestination(item: $router.deskItem) { DeskItemDetail(ref: $0) }
            }
        }
        .onChange(of: router.section) { _, newSection in
            syncFromRouter(newSection)
        }
        .onChange(of: router.session) { _, sessionId in
            if let sessionId {
                selection = .session(sessionId)
                router.session = nil
            }
        }
        .onChange(of: router.committee) { _, committeeRef in
            if let committeeRef {
                selection = .committee(committeeRef.name)
                router.committee = nil
            }
        }
        .onChange(of: router.conference) { _, confRef in
            if let confRef {
                selection = .conference(confRef.id)
                router.conference = nil
            }
        }
    }

    @ViewBuilder
    private var detailRoot: some View {
        switch selection {
        case .inbox, .none:
            InboxView(showsProfileButton: false)
        case .secretary:
            SecretaryPage(showsProfileButton: false)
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
        case .committees:
            if let first = visibleGroups.compactMap(\.committee).first,
               case .inbox = selection ?? .inbox {
                selection = .committee(first)
            }
        }
    }
}

private struct SidebarSessionRow: View {
    @Environment(CoreStore.self) private var store
    let line: SessionLine

    var body: some View {
        HStack(spacing: 8) {
            StatusDot(status: line.status)
            Text(line.shortName)
                .lineLimit(1)
            if line.chair {
                Image(systemName: "star.fill")
                    .font(.caption2)
                    .foregroundStyle(.yellow)
            }
            Spacer()
            if let machine = store.machineBadge(for: line) {
                MachineBadge(machine: machine)
            }
            if line.unread > 0 {
                Tag("\(line.unread)", tint: .blue)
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
        }
    }

    var symbol: String {
        switch self {
        case .inbox: "tray"
        case .secretary: "person.crop.circle"
        case .committees: "person.3"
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
                .background(.thinMaterial, in: .capsule)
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
