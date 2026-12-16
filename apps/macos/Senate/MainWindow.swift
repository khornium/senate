import SwiftUI
import SenateCore

/// The window: a sidebar with Inbox, Approvals and each committee's
/// sessions on this machine, and beside it what is chosen. Nothing sits
/// above the content but what it needs at its top right.
struct MainWindow: View {
    @Bindable var store: CoreStore
    @AppStorage(InputBar.livePeekKey) private var livePeek = true
    @State private var columnVisibility: NavigationSplitViewVisibility = .automatic
    @State private var closePeek = false
    @State private var arrivals: [CoreStore.Place: ContinuousClock.Instant] = [:]
    @State private var peekGroups: Set<String> = []
    @State private var peekTarget: CoreStore.Place?
    @State private var lastArrival: ContinuousClock.Instant?

    private struct SidebarSnapshot: Equatable {
        let online: Bool
        let groups: [SessionGroup]
    }

    private var visibility: Binding<NavigationSplitViewVisibility> {
        Binding(get: { columnVisibility }, set: { value in
            if value != columnVisibility && !(closePeek && value == .doubleColumn) { keepSidebarOpen() }
            columnVisibility = value
        })
    }

    private var peekSnapshot: SidebarSnapshot? {
        livePeek ? SidebarSnapshot(online: store.state.online, groups: store.state.groups) : nil
    }

    var body: some View {
        NavigationSplitView(columnVisibility: visibility) {
            Sidebar(store: store, arrivals: arrivals, peekGroups: peekGroups, peekTarget: peekTarget,
                    onInteraction: keepSidebarOpen)
                .navigationSplitViewColumnWidth(min: 220, ideal: Theme.sidebarWidth, max: 340)
                .background {
                    if closePeek {
                        SidebarPeekInteraction(onInteraction: keepSidebarOpen).allowsHitTesting(false)
                    }
                }
        } detail: {
            // One stack for every page: a link inside a page pushes, the
            // sidebar starts it again, and the system draws Back. Beside it,
            // a second senator dragged from the sidebar (a split pane).
            SplitDetail(store: store) {
                NavigationStack(path: $store.path) {
                    framed(store.root)
                        .navigationDestination(for: CoreStore.Place.self) { framed($0) }
                }
            }
            // Wide enough that nothing in it wraps into a tall column.
            .frame(minWidth: 440, maxWidth: .infinity, maxHeight: .infinity)
            .safeAreaInset(edge: .top, spacing: 0) {
                if store.state.online && store.state.unsafeIgnoreExecutionAuth {
                    UnsafeModeBanner {
                        Task { _ = await store.setUnsafeIgnoreExecutionAuth(false) }
                    }
                }
            }
            .toolbar {
                if !store.state.online {
                    ToolbarItem(placement: .primaryAction) {
                        Button {
                            store.reconnect()
                        } label: {
                            Label(L("a11y.offline"), systemImage: "wifi.slash")
                                .foregroundStyle(Theme.attention)
                        }
                        .help(store.state.offlineReason ?? L("offline.retrying"))
                        .accessibilityLabel(L("a11y.offline"))
                    }
                }
                if store.state.online, let warning = store.activeCoreError {
                    ToolbarItem(placement: .primaryAction) {
                        CoreWarningToolbarItem(store: store, message: warning)
                    }
                }
            }
        }
        // The inspector, at the window's right as Xcode's: what the centre
        // shows in context, and what waits on you (⌥⌘I). On the split view,
        // not inside the detail column: there it stops the column's stack
        // from showing pages pushed on it. A page with nothing to inspect
        // folds it away, keeping the person's choice for the next.
        .inspector(isPresented: $store.inspectorPresented) {
            // What the focused pane shows, split or not.
            InspectorPanel(store: store.activePane)
                .inspectorColumnWidth(min: 260, ideal: 320, max: 460)
                .toolbar {
                    ToolbarSpacer(.flexible)
                    let waiting = store.state.online ? store.waitingCount : 0
                    InspectorToolbarItem(
                        store: store,
                        hasAttention: waiting > 0 && !store.inspectorPresented,
                        waitingCount: waiting
                    )
                }
        }
        .background { Shortcuts(store: store) }
        .onChange(of: peekSnapshot) { old, new in
            guard old?.online == true, new?.online == true, let old, store.input.recentlyActive else { return }
            showArrivals(SidebarArrivals(previous: old.groups, visible: store.sidebarGroups))
        }
        .onChange(of: store.committeeFocusRequests) { keepSidebarOpen() }
        .onChange(of: livePeek) { if !livePeek { endPeek() } }
        .sheet(item: $store.spawnTarget) { target in
            SpawnSessionSheet(store: store, target: target)
        }
        .sheet(item: $store.closeThreadTarget) { row in
            CloseThreadSheet(store: store, row: row, view: store.activePane.threadView(for: row) ?? store.activePane.focusedThreadView)
        }
        .onChange(of: store.state.online) { if !store.state.online { endPeek() } }
        .task(id: lastArrival) {
            guard let lastArrival else { return }
            do {
                try await ContinuousClock().sleep(until: lastArrival.advanced(by: .milliseconds(2500)))
            } catch { return }
            guard self.lastArrival == lastArrival else { return }
            endPeek()
        }
        .overlay(alignment: .top) {
            if let toast = store.toast {
                AppToastView(toast: toast) {
                    if store.toast?.id == toast.id { store.dismissToast() }
                }
                .id(toast.id)
                .frame(maxWidth: 520)
                .padding(.horizontal, Theme.Space.m)
                .padding(.top, Theme.Space.s)
            }
        }
        // The Quick Jump palette (⌘K), over the whole window (no dimming scrim;
        // click outside still dismisses).
        .overlay(alignment: .top) {
            if store.quickJumpShown {
                ZStack(alignment: .top) {
                    Color.clear
                        .ignoresSafeArea()
                        .contentShape(Rectangle())
                        .onTapGesture { store.quickJumpShown = false }
                        .accessibilityHidden(true)
                    QuickJumpView(store: store)
                        .padding(.horizontal, Theme.Space.xl)
                        .padding(.top, 72)
                }
            }
        }
    }

    private func showArrivals(_ new: SidebarArrivals) {
        guard !new.isEmpty else { return }
        let now = ContinuousClock.now
        lastArrival = now
        arrivals = arrivals.filter { $0.value.duration(to: now) < .seconds(1) }
        for group in new.committees { arrivals[.committee(group)] = now }
        for (group, sessions) in new.sessions {
            peekGroups.insert(group)
            for session in sessions { arrivals[.session(session)] = now }
        }
        if columnVisibility == .detailOnly {
            closePeek = true
            columnVisibility = .all
        }
        if closePeek {
            peekTarget = new.sessions.values.flatMap { $0 }.sorted().first.map(CoreStore.Place.session)
                ?? new.committees.sorted().first.map(CoreStore.Place.committee)
        }
    }

    private func keepSidebarOpen() {
        closePeek = false
        peekTarget = nil
    }

    private func endPeek() {
        if closePeek { columnVisibility = .detailOnly }
        keepSidebarOpen()
        peekGroups.removeAll()
        arrivals.removeAll()
        lastArrival = nil
    }

    @ViewBuilder private func framed(_ place: CoreStore.Place) -> some View {
        let sessionOwnsBottomBar: Bool = if case .session = place { true } else { false }
        let content = page(place)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            // The window's one editor, at the foot of the page shown: the
            // expanded preview, the task capsules, the input bar, bottom-up;
            // collapsed with no tasks, no height. Mounted by the top page
            // only (one bar, one model): a page pushed on the stack is hosted
            // over the whole column, so a bar outside the stack is hidden
            // under every page but the root. SessionPage mounts its own bar
            // inside the left Chat pane in Split mode so the Terminal keeps
            // full height.
            .safeAreaInset(edge: .bottom, spacing: 0) {
                if store.place == place, !sessionOwnsBottomBar { UnifiedBottomBar(store: store) }
            }
            .background(Theme.surface.ignoresSafeArea())
        // Inbox and an ended session supply their own visible title (and
        // subtitle). Other pages provide a window name.
        switch (place, store.state.online && store.setupError == nil) {
        case (.item, true), (.section(.inbox), true), (.section(.commissions), true), (.section(.approvals), true),
             (.past, true):
            content
        default:
            content.navigationTitle(title(place)).toolbar(removing: .title)
        }
    }

    /// The window's name, for Mission Control and VoiceOver; it is not drawn.
    private func title(_ place: CoreStore.Place) -> String {
        switch place {
        case let .thread(key):
            if let row = store.row(key) { return Mentions.shared.plain(row.title, committee: row.committee) }
        case let .session(id):
            if let s = store.session(id) { return s.displayName }
        case let .committee(name):
            return name.isEmpty ? L("sidebar.no_committee") : name
        case let .conference(id):
            return store.state.conferences.first(where: { $0.id == id })?.topic ?? L("tab.conferences")
        case .section(.senates):
            return store.state.person ?? Section.senates.title
        case let .section(section):
            return section.title
        case .secretary:
            return L("secretary.title")
        case let .scene(id):
            return store.scenes.scene(id)?.displayName ?? L("scenes.title")
        case .scenes:
            return L("scenes.title")
        case let .threads(committee):
            return committee
        case let .past(id):
            return store.history.row(id)?.name ?? L("tab.history")
        case let .desk(item):
            return DeskEntryDetail.title(item)
        case let .proposal(committee, root):
            if let p = store.openProposals.first(where: { $0.committee == committee && $0.rootSeq == root }) {
                return p.title
            }
            return L("proposal.page_title", committee, Int64(root))
        case .unavailable:
            return L("link.unavailable")
        case let .confirmSenate(other, _):
            return other.title
        case .item:
            break
        }
        return Section.inbox.title
    }

    private typealias Section = CoreStore.Section

    /// A page of the window, for the stack's root or a page pushed on it.
    @ViewBuilder private func page(_ place: CoreStore.Place) -> some View {
        if let problem = store.setupError {
            SetupProblemView(store: store, message: problem)
        } else if !store.state.online {
            OfflineView(store: store)
        } else {
            switch place {
            case let .thread(key):
                if let row = store.row(key) {
                    ThreadPage(store: store, row: row)
                } else if let error = store.threadError {
                    EmptyState(text: L("inbox.thread_failed"), detail: error)
                } else {
                    ProgressView().controlSize(.small)
                }
            case let .session(id):
                if let session = store.session(id) {
                    SessionPage(store: store, session: session)
                } else {
                    EmptyState(text: L("session.gone"))
                }
            case let .committee(name): CommitteePage(store: store, name: name)
            case .secretary: SecretaryPage(store: store)
            case let .scene(id):
                if let scene = store.scenes.scene(id) {
                    ScenePage(store: store, scene: scene).id(scene.id)
                } else {
                    EmptyState(text: L("scenes.gone"))
                }
            case .scenes: ScenesView(store: store)
            case let .threads(committee): CommitteeThreadsPage(store: store, committee: committee).id(committee)
            case .section(.history): HistoryView(store: store)
            case let .past(id): PastSessionPage(store: store, sessionId: id)
            case .item, .section(.inbox): InboxView(store: store)
            case .section(.commissions): InboxView(store: store, initialFilter: .sent)
            case .section(.conferences): ConferencesView(store: store)
            case let .conference(id): ConferenceRoomView(store: store, id: id).id(id)
            case .section(.approvals): InboxView(store: store, initialFilter: .needsMe)
            case let .desk(item): DeskEntryDetail(store: store, item: item).id(item.id)
            case let .proposal(committee, root):
                ProposalPage(store: store, committee: committee, root: root).id("\(committee):\(root)")
            case .section(.senates): SenatesView(store: store)
            case .unavailable: EmptyState(text: L("link.unavailable"), detail: L("link.unavailable_detail"))
            case let .confirmSenate(other, link): SenateSwitchPage(store: store, other: other, link: link)
            }
        }
    }
}

/// The window's right-hand inspector toggle (`sidebar.right`), placed at the
/// trailing edge of each page's toolbar after its own actions — matching
/// Xcode's rightmost inspector button.
struct InspectorToolbarItem: ToolbarContent {
    let store: CoreStore
    var hasAttention: Bool = false
    var waitingCount: Int = 0

    var body: some ToolbarContent {
        item
    }

    private var item: some ToolbarContent {
        ToolbarItem(placement: .primaryAction) {
            Button {
                store.inspectorShown.toggle()
            } label: {
                Label(L(store.inspectorPresented ? "inspector.hide" : "inspector.show"), systemImage: "sidebar.right")
                    .overlay(alignment: .topTrailing) {
                        if hasAttention {
                            Circle()
                                .fill(Theme.attention)
                                .frame(width: 6, height: 6)
                                .offset(x: 2, y: -2)
                        }
                    }
            }
            .help(L("inspector.toggle_help"))
            .accessibilityValue(waitingCount > 0 ? L("sidebar.waiting_count", Int64(waitingCount)) : "")
            .disabled(store.inspectorLayout.tabs.isEmpty)
        }
    }
}

/// ⌘1 Inbox, ⌘2 Secretary, ⌘3 Committees; ⌘K Quick Jump; ⌥⌘I the
/// inspector; ⌘⌥↑ and ⌘⌥↓ move between sessions;
/// ⌘R reads everything again, or tries the daemon now while it cannot be reached.
/// (⌘, is the store's: SwiftUI keeps that key for the Settings scene's own
/// menu item, which a menu-bar-only app has no menu bar to reach.)
/// Invisible buttons: the app has no menu bar of its own (it lives in the
/// status item).
private struct Shortcuts: View {
    let store: CoreStore

    var body: some View {
        ZStack {
            // ⌘1 Inbox, ⌘2 Secretary, ⌘3 Committees, ⌘R: the View menu's
            // while Senate is in the Dock; these buttons' in the menu bar only.
            if !store.showInDock {
                Button(CoreStore.Section.inbox.title) { store.select(.section(.inbox)) }
                    .keyboardShortcut("1", modifiers: .command)
                Button(L("sidebar.secretary")) { store.select(.secretary) }
                    .keyboardShortcut("2", modifiers: .command)
                Button(L("sidebar.committees")) { store.focusCommittees() }
                    .keyboardShortcut("3", modifiers: .command)
                Button(L("tab.history")) { store.select(.section(.history)) }
                    .keyboardShortcut("4", modifiers: .command)
                Button(L("nav.back")) { store.back() }
                    .keyboardShortcut("[")
                    .disabled(!store.canGoBack)
                Button(L("toolbar.refresh")) {
                    if store.state.online { store.refresh() } else { store.reconnect() }
                }
                .keyboardShortcut("r")
                Button(L("sidebar.new_session_menu")) {
                    if let committee = store.defaultSpawnCommittee {
                        store.spawnTarget = SpawnTarget(committee: committee)
                    }
                }
                .keyboardShortcut("n", modifiers: [.command, .shift])
                .disabled(!store.state.online || store.defaultSpawnCommittee == nil)
            }
            // ⌘K, ⌥⌘I, ⌃⌘W and zoom keys: the View menu's while Senate is in the Dock;
            // so are ⌘N and ⌘T (File).
            if !store.showInDock {
                Button(L("window.new")) { store.app.openNewWindow() }
                    .keyboardShortcut("n")
                Button(L("window.new_tab")) { store.app.openNewTab(from: store) }
                    .keyboardShortcut("t")
                Button(L("quickjump.title")) { store.quickJumpShown.toggle() }
                    .keyboardShortcut("k")
                Button(LFallback("input.summon", "Ask Secretary")) { store.summonSecretary() }
                    .keyboardShortcut("j")
                Button(LFallback("view.zoom_in", "Bigger")) { store.app.zoomIn() }
                    .keyboardShortcut("+", modifiers: .command)
                    .disabled(!store.app.canZoomIn)
                Button(LFallback("view.zoom_out", "Smaller")) { store.app.zoomOut() }
                    .keyboardShortcut("-", modifiers: .command)
                    .disabled(!store.app.canZoomOut)
                Button(LFallback("view.zoom_reset", "Actual Size")) { store.app.resetZoom() }
                    .keyboardShortcut("0", modifiers: .command)
                    .disabled(store.app.isDefaultZoom)
                Button(L(store.inspectorPresented ? "inspector.hide" : "inspector.show")) {
                    store.inspectorShown.toggle()
                }
                .keyboardShortcut("i", modifiers: [.command, .option])
                .disabled(store.inspectorLayout.tabs.isEmpty)
                Button(L("split.close")) { store.closeSplit() }
                    .keyboardShortcut("w", modifiers: [.control, .command])
                    .disabled(store.split == nil)
            }
            Button(L("sidebar.previous_session")) { store.moveSidebarSession(-1) }
                .keyboardShortcut(.upArrow, modifiers: [.command, .option])
            Button(L("sidebar.next_session")) { store.moveSidebarSession(1) }
                .keyboardShortcut(.downArrow, modifiers: [.command, .option])
            // ⌥⌘1…9: the n-th task's preview, in the capsules' order.
            ForEach(1..<10) { n in
                Button(LFallback("input.preview_task", "Preview Task %lld", Int64(n))) { store.previewTask(at: n - 1) }
                    .keyboardShortcut(KeyEquivalent(Character(String(n))), modifiers: [.command, .option])
            }
        }
        .opacity(0)
        .frame(width: 0, height: 0)
        .accessibilityHidden(true)
    }
}

/// The sidebar: the app's name, Inbox and Approvals, then one folding
/// group per committee with this machine's sessions on it (searched here),
/// and who you are at its foot.
private struct Sidebar: View {
    @Bindable var store: CoreStore
    let arrivals: [CoreStore.Place: ContinuousClock.Instant]
    let peekGroups: Set<String>
    let peekTarget: CoreStore.Place?
    let onInteraction: () -> Void
    @State private var conferencesExpanded = true
    /// The committees pinned to Focus (`FocusPins`).
    @AppStorage(FocusPins.key) private var pins = ""
    /// The quiet committees shown: opened by the person, or by choosing
    /// one of them elsewhere (Quick Jump, a link).
    @State private var quietExpanded = false
    @State private var unseatingSession: SessionLine?
    @FocusState private var listFocused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            ScrollViewReader { proxy in
                list.onChange(of: visiblePeekTarget, initial: true) { _, target in
                    if let target { proxy.scrollTo(target, anchor: .center) }
                }
            }
            Divider()
            RemoteMachineBanner(store: store)
            AccountRow(store: store)
        }
        .toolbar {
            ToolbarItem {
                Button {
                    store.quickJumpShown.toggle()
                } label: {
                    Label(L("quickjump.title"), systemImage: "magnifyingglass")
                }
                .help(L("quickjump.title"))
            }
        }
        .sheet(item: Binding(
            get: { store.privateMembersCommittee.map { PrivateMembersTarget(committee: $0) } },
            set: { store.privateMembersCommittee = $0?.committee }
        )) { target in
            PrivateMembersSheet(store: store, committee: target.committee)
        }
        .confirmationDialog(
            L(
                "session.unseat_title",
                unseatingSession.map { SessionPage.shortName(for: $0) } ?? "",
                unseatingSession?.committee ?? ""
            ),
            isPresented: Binding(
                get: { unseatingSession != nil },
                set: { if !$0 { unseatingSession = nil } }
            )
        ) {
            Button(L("session.unseat_confirm"), role: .destructive) {
                if let target = unseatingSession {
                    unseatingSession = nil
                    Task { _ = await store.unseatSenator(target) }
                }
            }
            Button(L("app.cancel"), role: .cancel) { unseatingSession = nil }
        } message: {
            Text(verbatim: L("session.unseat_message", unseatingSession?.committee ?? ""))
        }
        .onChange(of: store.committeeFocusRequests) { listFocused = true }
    }

    /// The Secretary seats besides the default one (none while offline).
    private var secretaries: [SessionLine] {
        store.state.online ? store.additionalSecretaries : []
    }

    private var list: some View {
        List(selection: place) {
            Section {
                // 1. Inbox (⌘1): merged Inbox + Approvals + Commissions.
                let inboxCount = store.state.online ? store.count(.inbox) : 0
                FixedRow(title: CoreStore.Section.inbox.title, count: inboxCount > 0 ? inboxCount : nil) {
                    FixedSymbol(name: inboxCount > 0 ? "tray.full" : "tray")
                        .contentTransition(.symbolEffect(.replace))
                }
                .tag(CoreStore.Place.section(.inbox))
                // 2. Secretary (⌘2): the machine's default secretary, alone
                // while it is the only one.
                if secretaries.isEmpty {
                    SecretaryRow(store: store)
                        .tag(CoreStore.Place.secretary)
                }
                // 3. History (⌘4): ended and stopped sessions, promoted above
                // the sidebar footer so AccountRow is not the sole entry point.
                FixedRow(title: CoreStore.Section.history.title) {
                    FixedSymbol(name: CoreStore.Section.history.symbol)
                }
                .tag(CoreStore.Place.section(.history))
            }
            // More Secretary seats (more secretaries, A2A seats on the
            // Secretary's committee): a section of their own, the default
            // one first. Each opens its own session page.
            if !secretaries.isEmpty {
                Section {
                    SecretaryRow(store: store)
                        .tag(CoreStore.Place.secretary)
                    ForEach(secretaries, id: \.sessionId) { line in
                        SecretarySeatRow(store: store, session: line)
                            .tag(CoreStore.Place.session(line.sessionId))
                    }
                } header: {
                    Text(verbatim: L("sidebar.secretaries"))
                }
            }
            // Offline, nothing is known: say nothing rather than "no sessions".
            if store.state.online {
                let conferences = store.sidebarConferences
                if !conferences.isEmpty {
                    Section(isExpanded: $conferencesExpanded) {
                        ForEach(conferences) { conference in
                            ConferenceSidebarGroup(store: store, conference: conference)
                        }
                    } header: {
                        Text(verbatim: L("sidebar.conferences"))
                    }
                }
                // The working set: flat List rows (never nested DisclosureGroup
                // with conflicting .id modifiers, which makes AppKit's
                // NSOutlineView stack recycled cells on top of each other when
                // sibling sections or rows change).
                let set = workingSet
                let needsYouRows = flatRows(band: "needs", groups: set.needsYou, brief: true)
                let focusRows = flatRows(band: "focus", groups: set.focus, brief: true)
                let quietRows = quietShown ? flatRows(band: "quiet", groups: set.quiet, brief: false) : []
                if !needsYouRows.isEmpty {
                    Section {
                        ForEach(needsYouRows) { item in
                            committeeItemRow(item)
                        }
                    } header: {
                        Text(verbatim: L("sidebar.needs_you"))
                            .foregroundStyle(Theme.attention)
                    }
                }
                Section {
                    ForEach(focusRows) { item in
                        committeeItemRow(item)
                    }
                    if set.needsYou.isEmpty && set.focus.isEmpty && set.quiet.isEmpty {
                        Text(verbatim: store.query.isEmpty ? L("sidebar.no_sessions") : L("sidebar.no_matches"))
                            .font(Theme.Fonts.row)
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .selectionDisabled()
                    }
                } header: {
                    HStack {
                        Text(verbatim: L("sidebar.committees"))
                        Spacer()
                        SidebarFilter(store: store)
                    }
                }
                if !set.quiet.isEmpty {
                    Section(isExpanded: Binding(
                        get: { quietShown },
                        set: { quietExpanded = $0 }
                    )) {
                        ForEach(quietRows) { item in
                            committeeItemRow(item)
                        }
                    } header: {
                        Text(verbatim: L("sidebar.quiet", Int64(set.quiet.count)))
                    }
                }
                // Archived committees, when asked for: under their own
                // heading, dimmed, not opened, each with Unarchive.
                if store.showArchived && !store.archived.isEmpty {
                    Section(L("sidebar.archived_heading")) {
                        ForEach(store.archived, id: \.self) { name in
                            ArchivedRow(store: store, committee: name)
                                .selectionDisabled()
                        }
                    }
                }
            }
        }
        .listStyle(.sidebar)
        .focused($listFocused)
        .onKeyPress { _ in
            if listFocused { onInteraction() }
            return .ignored
        }
        .onChange(of: selectedCommittee, initial: true) { _, committee in
            // Chosen from elsewhere: show where it is.
            if let committee, workingSet.quiet.contains(where: { $0.id == committee }) { quietExpanded = true }
        }
        // The shown committees' briefs, for their checkpoint lines: read
        // now, and again every minute while shown.
        .task(id: "\(store.state.online) \(briefCommittees)") {
            guard store.state.online else { return }
            let committees = briefCommittees
            while !Task.isCancelled {
                await CommitteeBriefs.shared.load(committees, core: store.core)
                try? await Task.sleep(for: .seconds(60))
            }
        }
        .environment(\.defaultMinListRowHeight, Theme.rowHeight)
        // The archived committees: read when asked for, and on reconnecting / privacy toggle.
        .task(id: "\(store.showArchived) \(store.state.online) \(store.hidePrivate)") { await store.loadArchived() }
        // The committees' threads, followed while online (loaded for CommitteePage).
        .task(id: "\(store.state.online) \(store.showInactive) \(store.state.groups.compactMap(\.committee)) \(store.secretaryCommittee)") {
            if store.state.online {
                let committees = nonSecretaryCommittees(
                    committees: store.state.groups.compactMap(\.committee),
                    secretaryCommittee: store.secretaryCommittee
                )
                await store.threads.start(committees: committees, archived: store.showInactive)
            } else {
                store.threads.stop()
            }
        }
    }

    private func isGroupOpen(_ group: SessionGroup) -> Bool {
        !store.query.isEmpty || peekGroups.contains(group.id) || !store.folded.contains(group.id)
    }

    private func flatRows(band: String, groups: [SessionGroup], brief: Bool) -> [SidebarCommitteeItem] {
        var rows: [SidebarCommitteeItem] = []
        rows.reserveCapacity(groups.count * 2)
        for group in groups {
            let open = isGroupOpen(group)
            rows.append(.header(band: band, group: group, open: open, brief: brief))
            if open {
                for session in group.sessions {
                    rows.append(.session(band: band, group: group, session: session))
                }
            }
        }
        return rows
    }

    @ViewBuilder
    private func committeeItemRow(_ item: SidebarCommitteeItem) -> some View {
        switch item {
        case let .header(_, group, open, brief):
            CommitteeHeaderRow(
                store: store,
                group: group,
                open: open,
                arrival: arrivals[.committee(group.id)],
                searching: !store.query.isEmpty,
                showsBrief: brief
            ) { store.spawnTarget = SpawnTarget(committee: $0) }
                .tag(CoreStore.Place.committee(group.id))
        case let .session(_, group, session):
            let brief = CommitteeBriefs.shared.brief(group.committee)
            SessionRow(
                session: session,
                committee: group.committee,
                arrival: arrivals[.session(session.sessionId)],
                subtitle: committeeSessionSubtitle(store: store, group: group, session: session, brief: brief),
                machine: store.app.machineBadge(for: session)
            )
            .padding(.leading, 18)
            .tag(CoreStore.Place.session(session.sessionId))
            .contextMenu {
                SessionMenu(store: store, session: session) {
                    unseatingSession = session
                }
            }
            // Dragged onto the content: open beside the main pane.
            .draggable(SessionDragPayload(
                sessionId: session.sessionId,
                name: session.shortDisplayName(in: group.committee)
            ))
        }
    }

    /// The store's committees in their bands (`senate-app-core`'s rule,
    /// the TUI's too).
    private var workingSet: WorkingSet {
        store.workingSet(pinned: FocusPins.list(pins))
    }

    /// While searching, every match shows.
    private var quietShown: Bool { quietExpanded || !store.query.isEmpty }

    /// The committees whose checkpoint lines show: Needs You and Focus.
    private var briefCommittees: [String] {
        let set = workingSet
        return (set.needsYou + set.focus).compactMap(\.committee)
    }

    /// The committee of what the sidebar has chosen.
    private var selectedCommittee: String? {
        switch store.root {
        case let .committee(name): name
        case let .session(id): store.session(id)?.committee
        default: nil
        }
    }

    private var visiblePeekTarget: String? {
        guard let peekTarget else { return nil }
        let set = workingSet
        let bands: [(String, [SessionGroup])] = [
            ("needs", set.needsYou),
            ("focus", set.focus),
            ("quiet", quietShown ? set.quiet : []),
        ]
        for (band, groups) in bands {
            switch peekTarget {
            case let .committee(id):
                if groups.contains(where: { $0.id == id }) { return "\(band):c:\(id)" }
            case let .session(id):
                if let group = groups.first(where: { isGroupOpen($0) && $0.sessions.contains { $0.sessionId == id } }) {
                    return "\(band):s:\(group.id):\(id)"
                }
            default:
                return nil
            }
        }
        return nil
    }

    /// The sidebar shows the stack's root (what was chosen in it; a page
    /// pushed above does not move it, which would start the stack again);
    /// choosing in it starts the window's navigation from there.
    private var place: Binding<CoreStore.Place?> {
        Binding(
            get: { store.root },
            set: { if let place = $0 { store.select(place) } }
        )
    }
}

/// One flattened row in a committee sidebar band: either a committee header
/// or one of its expanded sessions, each with a band-scoped identity.
private enum SidebarCommitteeItem: Identifiable {
    case header(band: String, group: SessionGroup, open: Bool, brief: Bool)
    case session(band: String, group: SessionGroup, session: SessionLine)

    var id: String {
        switch self {
        case let .header(band, group, _, _): "\(band):c:\(group.id)"
        case let .session(band, group, session): "\(band):s:\(group.id):\(session.sessionId)"
        }
    }
}

private func committeeSessionSubtitle(
    store: CoreStore, group: SessionGroup, session: SessionLine, brief: CommitteeBrief?
) -> String? {
    if let duty = store.duty(of: Mentions.id(session.mention), in: group.committee) {
        return duty
    }
    if let summary = brief?.checkpoint(for: session.mention)?.summary
        .trimmingCharacters(in: .whitespacesAndNewlines),
       !summary.isEmpty
    {
        return summary
    }
    if let title = session.title?.trimmingCharacters(in: .whitespacesAndNewlines),
       !title.isEmpty,
       !title.hasPrefix("You are a senator in Senate"),
       title.caseInsensitiveCompare("resume") != .orderedSame
    {
        return title
    }
    return nil
}

/// One committee header row with a disclosure button that toggles its
/// sessions as flat sibling rows in the sidebar list.
private struct CommitteeHeaderRow: View {
    @Bindable var store: CoreStore
    let group: SessionGroup
    let open: Bool
    let arrival: ContinuousClock.Instant?
    let searching: Bool
    var showsBrief = true
    var spawn: ((String) -> Void)?
    @AppStorage(FocusPins.key) private var pins = ""
    @State private var hovered = false

    var body: some View {
        let brief = CommitteeBriefs.shared.brief(group.committee)
        let pinned = group.committee.map { FocusPins.list(pins).contains($0) } ?? false
        HStack(spacing: 4) {
            Button {
                guard !searching, !group.sessions.isEmpty else { return }
                if open { store.folded.insert(group.id) } else { store.folded.remove(group.id) }
            } label: {
                Image(systemName: "chevron.right")
                    .font(.system(size: 10, weight: .semibold))
                    .foregroundStyle(.tertiary)
                    .rotationEffect(.degrees(open ? 90 : 0))
                    .frame(width: 14, height: 18)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .opacity(group.sessions.isEmpty ? 0 : 1)
            .disabled(group.sessions.isEmpty || searching)
            .accessibilityHidden(group.sessions.isEmpty)
            CommitteeHeaderLabel(
                store: store,
                group: group,
                open: open,
                expanded: open,
                arrival: arrival,
                hovered: hovered,
                headline: showsBrief ? brief?.checkpoints.first : nil,
                pinned: pinned,
                spawn: spawn
            )
        }
        .onHover { hovered = $0 }
        .help(group.committee.map { L("committees.open", $0) } ?? "")
        .contextMenu {
            if let committee = group.committee {
                OpenInNewWindowButton(store: store, place: .committee(committee))
                Divider()
            }
            if let committee = group.committee, let spawn {
                Button(L("sidebar.new_session_menu")) { spawn(committee) }
                    .disabled(!store.state.online)
            }
            if let committee = group.committee {
                Button(pinned ? L("sidebar.unpin_focus") : L("sidebar.pin_focus"),
                       systemImage: pinned ? "pin.slash" : "pin") {
                    pins = FocusPins.toggled(pins, committee)
                }
                Divider()
                let isPrivate = group.isPrivate || store.isPrivate(committee)
                if isPrivate {
                    Button(L("privacy.members"), systemImage: "person.2") {
                        store.privateMembersCommittee = committee
                    }
                    .disabled(!store.state.online)
                    Button(L("privacy.make_public"), systemImage: "lock.open") {
                        Task { await store.makeCommitteePublic(committee) }
                    }
                    .disabled(!store.state.online || store.isBusy("privacy:\(committee)"))
                } else {
                    Button(L("privacy.make_private"), systemImage: "lock.fill") {
                        Task { await store.makeCommitteePrivate(committee) }
                    }
                    .disabled(!store.state.online || store.isBusy("privacy:\(committee)"))
                }
            }
        }
    }
}

/// Reads `backgroundProminence` inside `DisclosureGroup`'s label cell so the
/// waiting count and status mark invert to white when the committee row is selected.
private struct CommitteeHeaderLabel: View {
    let store: CoreStore
    let group: SessionGroup
    let open: Bool
    let expanded: Bool
    let arrival: ContinuousClock.Instant?
    let hovered: Bool
    /// Its latest checkpoint, one line under its name.
    var headline: CheckpointLine?
    /// Pinned to Focus.
    var pinned = false
    let spawn: ((String) -> Void)?
    @Environment(\.backgroundProminence) private var backgroundProminence

    var body: some View {
        HStack(spacing: 6) {
            Image(systemName: group.committee != nil
                ? (open ? "door.left.hand.open" : "door.left.hand.closed")
                : "tray")
                .font(.system(size: 13, weight: .medium))
                .foregroundStyle(.secondary)
                .frame(width: 18)
                .contentTransition(.symbolEffect(.replace))
            VStack(alignment: .leading, spacing: 1) {
                HStack(spacing: 4) {
                    Text(verbatim: group.title)
                        .font(Theme.Fonts.row.weight(.semibold))
                        .foregroundStyle(group.committee == nil ? .secondary : .primary)
                        .lineLimit(1)
                        .modifier(SidebarArrivalSweep(arrival: arrival))
                    if group.isPrivate || group.committee.map({ store.isPrivate($0) }) == true {
                        Image(systemName: "lock.fill")
                            .font(.system(size: 8.5, weight: .semibold))
                            .foregroundStyle(.secondary)
                            .accessibilityLabel(L("privacy.private_badge"))
                    }
                    if pinned {
                        Image(systemName: "pin.fill")
                            .font(.system(size: 8))
                            .foregroundStyle(.tertiary)
                            .accessibilityLabel(L("sidebar.pinned"))
                    }
                }
                if let headline, !headline.summary.isEmpty {
                    CheckpointSubtitle(line: headline)
                }
            }
            Spacer(minLength: Theme.Space.xs)
            if !expanded, let status = group.status {
                StatusMark(status: status)
            }
            if hovered, let committee = group.committee, let spawn {
                Button {
                    spawn(committee)
                } label: {
                    Image(systemName: "plus")
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(.secondary)
                        .frame(width: 24, height: 24)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(L("sidebar.new_session", committee))
                .accessibilityLabel(L("sidebar.new_session", committee))
                .disabled(!store.state.online)
            }
            if group.waiting > 0 {
                Text(verbatim: "\(group.waiting)")
                    .font(Theme.Fonts.meta.weight(.semibold))
                    .monospacedDigit()
                    .foregroundStyle(backgroundProminence == .increased ? AnyShapeStyle(.primary) : AnyShapeStyle(Theme.attention))
                    .accessibilityLabel(L("sidebar.waiting_count", Int64(group.waiting)))
            }
        }
        .accessibilityActions {
            if let committee = group.committee, let spawn {
                Button(L("sidebar.new_session", committee)) { spawn(committee) }
                    .disabled(!store.state.online)
            }
        }
    }
}

private struct ConferenceSidebarGroup: View {
    private struct Delegate: Identifiable {
        let seat: ConferenceSeatView
        let session: SessionLine
        var id: String { seat.target }
    }

    let store: CoreStore
    let conference: ConferenceSummaryView
    @State private var expansion: Bool?

    var body: some View {
        let delegates = conference.seats.filter(\.ephemeral).compactMap { seat in
            store.conferenceDelegateSession(for: seat).map { Delegate(seat: seat, session: $0) }
        }
        DisclosureGroup(isExpanded: expanded) {
            ForEach(delegates) { delegate in
                let chat = CoreStore.Place.session(delegate.session.sessionId)
                if conference.isActive {
                    ConferenceDelegateRow(seat: delegate.seat, session: delegate.session).tag(chat)
                } else {
                    // The archived session may also have a tag in Committees.
                    Button { store.select(chat) } label: {
                        ConferenceDelegateRow(seat: delegate.seat, session: delegate.session)
                    }
                    .buttonStyle(.plain)
                    .selectionDisabled()
                }
            }
        } label: {
            ConferenceSidebarRow(conference: conference)
        }
        .tag(CoreStore.Place.conference(conference.id))
        .onChange(of: conference.isActive) { expansion = nil }
    }

    private var expanded: Binding<Bool> {
        Binding(get: { expansion ?? conference.isActive }, set: { expansion = $0 })
    }
}

private struct ConferenceSidebarRow: View {
    let conference: ConferenceSummaryView
    @Environment(\.backgroundProminence) private var backgroundProminence

    private var symbol: String {
        switch conference.state {
        case "in_session": "person.3.fill"
        case "convening": "person.3"
        default: "archivebox"
        }
    }

    private var tint: AnyShapeStyle {
        if backgroundProminence == .increased { return AnyShapeStyle(.primary) }
        switch conference.state {
        case "in_session": return AnyShapeStyle(.primary)
        case "convening": return AnyShapeStyle(Theme.attention)
        default: return AnyShapeStyle(.secondary)
        }
    }

    var body: some View {
        HStack(spacing: 7) {
            Image(systemName: symbol)
                .font(.system(size: 13))
                .foregroundStyle(tint)
                .frame(width: 20, height: 20)
                .accessibilityHidden(true)
            Text(verbatim: conference.topic)
                .font(Theme.Fonts.row.weight(.semibold))
                .foregroundStyle(conference.state == "adjourned" ? .secondary : .primary)
                .lineLimit(1)
            Spacer(minLength: Theme.Space.xs)
            Text(verbatim: "\(conference.seatedCount)/\(conference.seats.count)")
                .font(Theme.Fonts.meta)
                .monospacedDigit()
                .foregroundStyle(.secondary)
        }
        .help("\(conference.topic) · \(conference.stateLabel)")
        .accessibilityElement(children: .ignore)
        .accessibilityAddTraits(.isStaticText)
        .accessibilityLabel(conference.topic)
        .accessibilityValue("\(conference.stateLabel), \(L("conference.seats_count", Int64(conference.seatedCount), Int64(conference.seats.count)))")
    }
}

private struct ConferenceDelegateRow: View {
    let seat: ConferenceSeatView
    let session: SessionLine

    private var tint: Color {
        switch session.status {
        case .needsYou, .notResponding: Theme.attention
        case .working, .unread: Theme.success
        case .idle, .hibernated, .paused, .stopped: Theme.onSurfaceVariant
        }
    }

    var body: some View {
        HStack(spacing: 7) {
            Image(systemName: "arrow.triangle.branch")
                .foregroundStyle(tint)
                .accessibilityLabel(session.status.label)
            Text(verbatim: seat.committeeLabel)
                .lineLimit(1)
            Spacer(minLength: Theme.Space.xs)
            ConferenceSignoffBadge(status: seat.signoffStatus)
        }
        .font(Theme.Fonts.row)
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
    }
}

/// One session: its status, its short name, its runtime, and how long since it
/// last did something. Its title and directory are in the tooltip.
private struct SessionRow: View {
    let session: SessionLine
    let committee: String?
    var arrival: ContinuousClock.Instant?
    /// What it is on: its own title, else its latest checkpoint's line.
    var subtitle: String?
    /// The machine it runs on, when more than one runs sessions.
    var machine: MachineBadgeInfo?
    @Environment(\.backgroundProminence) private var backgroundProminence

    private var shownName: String {
        session.shortDisplayName(in: committee)
    }

    var body: some View {
        let waits = session.status == .needsYou
        let resting = session.status == .paused || session.status == .stopped || session.status == .hibernated
        HStack(spacing: 7) {
            SessionMark(runtime: session.runtime, status: session.status)
            VStack(alignment: .leading, spacing: 1) {
                Text(verbatim: shownName)
                    .font(Theme.Fonts.row.weight(session.status == .unread || waits ? .semibold : .regular))
                    .foregroundStyle(
                        waits && backgroundProminence != .increased
                            ? AnyShapeStyle(Theme.attention)
                            : session.active ? AnyShapeStyle(.primary) : AnyShapeStyle(.secondary)
                    )
                    .opacity(resting ? 0.7 : 1)
                    .lineLimit(1)
                    .modifier(SidebarArrivalSweep(arrival: arrival))
                if let subtitle, !subtitle.isEmpty {
                    Text(verbatim: subtitle)
                        .font(.system(size: 11))
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
            }
            Spacer(minLength: Theme.Space.xs)
            if let machine {
                MachinePill(info: machine, compact: true)
                    .layoutPriority(-1)
            }
            if session.hosted?.hostWarning != nil {
                Image(systemName: "exclamationmark.triangle")
                    .font(.system(size: 10, weight: .medium))
                    .foregroundStyle(backgroundProminence == .increased ? AnyShapeStyle(.primary) : AnyShapeStyle(Theme.attention))
            }
            if waits {
                Image(systemName: "hand.raised.fill")
                    .font(.system(size: 10))
                    .foregroundStyle(backgroundProminence == .increased ? AnyShapeStyle(.primary) : AnyShapeStyle(Theme.attention))
            }
            if session.chair {
                Image(systemName: "crown")
                    .font(.system(size: 10, weight: .medium))
                    .foregroundStyle(.secondary)
                    .help(L("committees.chair"))
            }
        }
        .help(tooltip)
        // One element, read as text as the sidebar's other rows are: its
        // name, then its state, runtime and how long since it did anything.
        .accessibilityElement(children: .ignore)
        .accessibilityAddTraits(.isStaticText)
        .accessibilityLabel(shownName)
        .accessibilityValue(accessibilityStatus)
    }

    private var accessibilityStatus: String {
        ["\(session.statusLabel), \(session.runtime), \(session.lastActivity.formatted(.relative(presentation: .named)))",
         subtitle,
         machine.map { L("machines.on", $0.name) },
         session.chair ? L("committees.chair") : nil,
         session.hosted?.attached == true ? L("sessions.attached") : nil,
         session.hosted?.hostWarning].compactMap { $0 }.joined(separator: ", ")
    }

    private var tooltip: String {
        var lines = [session.title.map { "\($0) · \(session.runtime)" } ?? "\(shownName) · \(session.runtime)"]
        var place = session.dir
        if let branch = session.branch { place += " · \(branch)" }
        lines.append(place)
        if let machine { lines.append(L("machines.on", machine.name)) }
        lines.append(session.statusLabel)
        if let warning = session.hosted?.hostWarning { lines.append(warning) }
        return lines.joined(separator: "\n")
    }
}

/// A session's right-click menu in the sidebar: what its page's buttons do.
private struct SessionMenu: View {
    let store: CoreStore
    let session: SessionLine
    var onUnseat: () -> Void = {}

    var body: some View {
        OpenInNewWindowButton(store: store, place: .session(session.sessionId))
        Button(L("session.open_split"), systemImage: "rectangle.split.2x1") {
            store.openSplit(session.sessionId)
        }
        Divider()
        if let h = session.hosted {
            if h.running {
                ForEach(SessionViewMode.allCases) { m in
                    Button {
                        store.sessionViewMode = m
                        store.select(.session(session.sessionId))
                    } label: {
                        Label(L("session.open_\(m.rawValue)"), systemImage: m.symbol)
                    }
                }
                Divider()
            }
            SessionActions(store: store, hosted: h, style: .menu)
            Divider()
        }
        if session.committee != nil {
            Button(role: .destructive) { onUnseat() } label: {
                Label(L("session.unseat"), systemImage: "person.badge.minus")
            }
            .disabled(!store.state.online)
            Divider()
        }
        CopySenator(label: session.hosted?.label, mention: session.mention)
    }
}

/// A sidebar row's Open in New Window: a window of its own on the page.
private struct OpenInNewWindowButton: View {
    let store: CoreStore
    let place: CoreStore.Place

    var body: some View {
        Button(L("window.open_new"), systemImage: "macwindow.badge.plus") {
            store.app.openNewWindow(place)
        }
    }
}

extension CoreStore.Section {
    var title: String {
        switch self {
        case .inbox: L("tab.inbox")
        case .commissions: L("tab.commissions")
        case .conferences: L("tab.conferences")
        case .approvals: L("tab.approvals")
        case .senates: L("tab.profile")
        case .history: L("tab.history")
        }
    }

    var symbol: String {
        switch self {
        case .inbox: "tray"
        case .commissions: "list.bullet.clipboard"
        case .conferences: "person.3"
        case .approvals: "checkmark.shield"
        case .senates: "person.crop.circle"
        case .history: "clock.arrow.circlepath"
        }
    }
}

/// The sidebar's filter options, on its Committees header: *Show
/// inactive* (stopped sessions, agents and committees no longer active,
/// here and on the pages that list them). Filled while a filter is on.
private struct SidebarFilter: View {
    @Bindable var store: CoreStore

    var body: some View {
        Menu {
            Toggle(L("roster.show_inactive"), isOn: $store.showInactive)
            Toggle(L("roster.show_archived"), isOn: $store.showArchived)
            Divider()
            Toggle(L("privacy.hide_private"), isOn: $store.hidePrivate)
        } label: {
            let on = store.showInactive || store.showArchived
            Image(systemName: on
                ? "line.3.horizontal.decrease.circle.fill"
                : "line.3.horizontal.decrease.circle")
                .foregroundStyle(on ? Theme.primary : Theme.onSurfaceVariant)
                .frame(width: 24, height: 24)
                .contentShape(Rectangle())
        }
        .menuStyle(.button)
        .buttonStyle(.plain)
        .menuIndicator(.hidden)
        .fixedSize()
        .help(L("sidebar.filter"))
        .accessibilityLabel(L("sidebar.filter"))
        .accessibilityValue([
            store.showInactive ? L("roster.show_inactive") : nil,
            store.showArchived ? L("roster.show_archived") : nil,
            store.hidePrivate ? L("privacy.hide_private") : nil,
        ].compactMap { $0 }.joined(separator: ", "))
    }
}

/// Who you are, at the sidebar's foot: one row (your initial with the
/// online dot, your name, the Senate's address), shown selected while your
/// profile is open. Choosing it opens the account popover: who you are,
/// then Profile, History, Settings… and About Senate.
private struct AccountRow: View {
    let store: CoreStore
    @State private var hovered = false
    @State private var showing = false
    @Environment(\.controlActiveState) private var controlActiveState

    var body: some View {
        let state = store.state
        let name = store.profile.name(state.person)
        let selected = store.place == .section(.senates)
        let active = controlActiveState != .inactive
        let emphasized = (selected || showing) && active
        Button {
            showing.toggle()
        } label: {
            // Who you are: your picture (with the online dot) and name; the
            // Senate's address is on the profile page.
            HStack(spacing: 10) {
                Avatar(name: name, online: state.online, size: 28, picture: store.profile.picture)
                Text(verbatim: name)
                    .font(Theme.Fonts.label)
                    .foregroundStyle(emphasized ? Theme.onSelection(active: true) : Theme.onSurface)
                    .lineLimit(1)
                    .truncationMode(.tail)
                Spacer(minLength: 0)
            }
            .padding(.horizontal, Theme.Space.s)
            .padding(.vertical, 6)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(selected || showing ? Theme.selection(active: active) : hovered ? Theme.containerHigh : .clear,
                        in: RoundedRectangle(cornerRadius: 8))
            .contentShape(RoundedRectangle(cornerRadius: 8))
        }
        .buttonStyle(.plain)
        .onHover { hovered = $0 }
        .help(state.online ? (state.senates.first?.serverUrl ?? "") : (state.offlineReason ?? ""))
        .accessibilityLabel(L("sidebar.account"))
        .accessibilityValue("\(name), \(state.online ? L("a11y.online") : L("a11y.offline"))")
        .accessibilityHint(L("sidebar.account_hint"))
        .accessibilityAddTraits(selected ? .isSelected : [])
        .popover(isPresented: $showing, arrowEdge: .top) {
            AccountPopover(store: store) { showing = false }
        }
        #if DEBUG
        .onReceive(NotificationCenter.default.publisher(for: Snapshot.openAccount)) { _ in showing = true }
        .onReceive(NotificationCenter.default.publisher(for: Snapshot.closeAccount)) { _ in showing = false }
        #endif
        .padding(.horizontal, Theme.Space.s)
        .padding(.vertical, Theme.Space.s)
    }
}

/// The account popover: who you are and where, then what you can do from
/// here, as a short list. Arrow keys move, Return chooses; choosing one, a
/// click outside or Escape closes it.
private struct AccountPopover: View {
    let store: CoreStore
    let close: () -> Void
    @FocusState private var focused: Int?

    private struct Action {
        let title: String
        let symbol: String
        let shortcut: String?
        let enabled: Bool
        let run: () -> Void
    }

    private var actions: [Action] {
        let state = store.state
        return [
            Action(title: L("account.profile"), symbol: "person.crop.circle", shortcut: nil, enabled: state.online) {
                store.select(.section(.senates))
            },
            Action(title: L("tab.history"), symbol: "clock.arrow.circlepath", shortcut: nil, enabled: state.online) {
                store.select(.section(.history))
            },
            Action(title: L("remote.manage"), symbol: store.app.isRemote ? "desktopcomputer" : "laptopcomputer",
                   shortcut: nil, enabled: true) {
                store.app.showRemoteMachines()
            },
            Action(title: L("menu.settings"), symbol: "gearshape", shortcut: "⌘,", enabled: true) {
                store.openSettings?()
            },
            Action(title: L("menu.about"), symbol: "info.circle", shortcut: nil, enabled: true) {
                About.show()
            },
        ]
    }

    var body: some View {
        let state = store.state
        let name = store.profile.name(state.person)
        let actions = actions
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            HStack(spacing: Theme.Space.m) {
                Avatar(name: name, online: state.online, size: 36, picture: store.profile.picture)
                VStack(alignment: .leading, spacing: 2) {
                    Text(verbatim: name)
                        .font(Theme.Fonts.heading)
                        .foregroundStyle(Theme.onSurface)
                    Text(verbatim: state.online
                        ? L("profile.online_at", Profile.place(state))
                        : (state.offlineReason ?? L("a11y.offline")))
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(2)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .padding(.horizontal, Theme.Space.s)
            .padding(.top, Theme.Space.xs)
            .accessibilityElement(children: .combine)
            Divider()
            VStack(spacing: 2) {
                ForEach(Array(actions.enumerated()), id: \.offset) { i, action in
                    Button {
                        guard action.enabled else { return }
                        close()
                        action.run()
                    } label: {
                        HStack(spacing: Theme.Space.s) {
                            Image(systemName: action.symbol)
                                .frame(width: 18)
                                .foregroundStyle(Theme.onSurfaceVariant)
                                .accessibilityHidden(true)
                            Text(verbatim: action.title)
                                .foregroundStyle(action.enabled ? Theme.onSurface : Theme.onSurfaceVariant)
                            Spacer(minLength: Theme.Space.m)
                            if let shortcut = action.shortcut {
                                Text(verbatim: shortcut)
                                    .foregroundStyle(Theme.onSurfaceVariant)
                                    .accessibilityHidden(true)
                            }
                        }
                        .font(Theme.Fonts.row)
                        .padding(.horizontal, Theme.Space.s)
                        .frame(height: 28)
                        .background(focused == i ? Theme.containerHigh : .clear, in: RoundedRectangle(cornerRadius: 6))
                        .contentShape(RoundedRectangle(cornerRadius: 6))
                    }
                    .buttonStyle(.plain)
                    .disabled(!action.enabled)
                    .focusable()
                    .focused($focused, equals: i)
                    .onHover { if $0 { focused = i } }
                    .accessibilityAddTraits(.isButton)
                }
            }
            .accessibilityElement(children: .contain)
            .accessibilityLabel(L("sidebar.account_menu"))
            .onMoveCommand { direction in
                let enabled = actions.indices.filter { actions[$0].enabled }
                guard !enabled.isEmpty else { return }
                let at = enabled.firstIndex(of: focused ?? -1)
                switch direction {
                case .down: focused = enabled[at.map { min($0 + 1, enabled.count - 1) } ?? 0]
                case .up: focused = enabled[at.map { max($0 - 1, 0) } ?? enabled.count - 1]
                default: break
                }
            }
            .onKeyPress(.return) {
                guard let i = focused, actions[i].enabled else { return .ignored }
                close()
                actions[i].run()
                return .handled
            }
        }
        .padding(Theme.Space.s)
        .frame(width: 260)
        .onAppear { focused = actions.firstIndex { $0.enabled } }
    }
}

/// The person's initial on the accent, with a dot for online or not.
struct Avatar: View {
    let name: String
    /// The online dot; nil: none.
    let online: Bool?
    var size: CGFloat = 28
    /// The picture set in the app (LocalProfile); nil: the initial.
    var picture: NSImage?

    var body: some View {
        let dotSize = size * 0.32
        ZStack(alignment: .bottomTrailing) {
            Group {
                if let picture {
                    Image(nsImage: picture)
                        .resizable()
                        .interpolation(.high)
                        .clipShape(Circle())
                } else {
                    Text(verbatim: String(name.prefix(1)).uppercased())
                        .font(.system(size: size * 0.46, weight: .semibold))
                        .foregroundStyle(Theme.onPrimaryContainer)
                        .frame(width: size, height: size)
                        .background(Theme.primaryContainer, in: Circle())
                }
            }
            .frame(width: size, height: size)
            .overlay(alignment: .bottomTrailing) {
                if online != nil {
                    Circle()
                        .frame(width: dotSize + 3.5, height: dotSize + 3.5)
                        .frame(width: dotSize, height: dotSize)
                        .offset(x: 2, y: 2)
                        .blendMode(.destinationOut)
                }
            }
            .compositingGroup()
            if let online {
                StatusDot(online: online, size: dotSize)
                    .offset(x: 2, y: 2)
            }
        }
        .accessibilityHidden(true)
    }
}

enum Profile {
    /// Where you are: the Senate's address while online.
    static func place(_ state: AppState) -> String {
        guard state.online else { return L("a11y.offline") }
        guard let address = state.senates.first?.serverUrl else { return L("a11y.online") }
        guard let url = URL(string: address), let host = url.host() else { return address }
        return url.port.map { "\(host):\($0)" } ?? host
    }
}

/// Persistent warning shown whenever local `[desk].unsafe_ignore_execution_auth`
/// bypass is enabled.
private struct UnsafeModeBanner: View {
    let turnOff: () -> Void

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: Theme.Space.s) {
            Image(systemName: "shield.slash.fill")
                .foregroundStyle(Theme.attention)
                .accessibilityHidden(true)
            Text(verbatim: L("banner.unsafe_mode"))
                .font(Theme.Fonts.text)
                .foregroundStyle(Theme.onSurface)
                .lineLimit(3)
            Spacer(minLength: Theme.Space.s)
            Button(L("banner.unsafe_turn_off"), action: turnOff)
                .buttonStyle(.bordered)
        }
        .padding(.horizontal, Theme.Space.l)
        .padding(.vertical, Theme.Space.s)
        .background(Theme.attentionContainer, in: RoundedRectangle(cornerRadius: Theme.Radius.card))
        .frame(maxWidth: Theme.composerWidth)
        .padding(.horizontal, Theme.Space.xl)
        .padding(.bottom, Theme.Space.s)
        .frame(maxWidth: .infinity)
    }
}

/// The pinned Secretary row: its glyph carries its state as a session's
/// does (working, needs you, paused, stopped), "starting" while a first
/// message starts it.
private struct SecretaryRow: View {
    let store: CoreStore

    var body: some View {
        let line = store.secretarySession
        let state = store.secretary?.state
        FixedRow(
            title: L("sidebar.secretary"),
            count: line.flatMap { $0.unread > 0 ? Int($0.unread) : nil },
            busy: store.secretaryStarting,
            value: store.secretaryStarting ? L("secretary.starting") : line?.status.label ?? state?.label
        ) {
            if let line {
                SessionMark(runtime: line.runtime, status: line.status)
            } else {
                FixedSymbol(name: "person.crop.circle")
            }
        }
    }
}

/// A Secretary seat besides the default one, in the sidebar's Secretaries
/// section: its name, its runtime mark carrying its state (A2A's own), and
/// what waits there.
private struct SecretarySeatRow: View {
    let store: CoreStore
    let session: SessionLine

    var body: some View {
        let s = session
        let attention = s.status == .needsYou || s.status == .notResponding
        FixedRow(
            title: s.shortDisplayName,
            count: s.unread > 0 ? Int(s.unread) : nil,
            value: [s.isA2A ? RuntimeMark.label(s.runtime) : nil, s.statusLabel]
                .compactMap { $0 }.joined(separator: ", "),
            tint: attention ? Theme.attention : nil
        ) {
            SessionMark(runtime: s.runtime, status: s.status)
        }
        .help(s.isA2A ? "\(s.displayName) · \(RuntimeMark.label(s.runtime))" : s.displayName)
        .accessibilityIdentifier("secretary-seat-\(s.sessionId)")
    }
}

/// A fixed row at the sidebar's top (Secretary, Inbox, Approvals): its
/// icon centred in the same 20-point column as the session rows' runtime
/// glyph, so every label starts on one line; its count right-aligned.
struct FixedRow<Icon: View>: View {
    let title: String
    var count: Int?
    var busy = false
    /// What VoiceOver reads after the name; the count when nil.
    var value: String?
    /// Optional title tint (ignored when selected over an accent background).
    var tint: Color? = nil
    @ViewBuilder let icon: Icon
    @Environment(\.backgroundProminence) private var backgroundProminence

    var body: some View {
        HStack(spacing: 7) {
            icon.frame(width: 20, height: 20)
            Text(verbatim: title)
                .font(Theme.Fonts.row)
                .foregroundStyle(
                    backgroundProminence == .increased
                        ? AnyShapeStyle(.primary)
                        : tint.map { AnyShapeStyle($0) } ?? AnyShapeStyle(.primary)
                )
                .lineLimit(1)
            Spacer(minLength: Theme.Space.xs)
            if busy {
                ProgressView().controlSize(.mini)
            } else if let count {
                Text(verbatim: String(count))
                    .font(Theme.Fonts.meta)
                    .monospacedDigit()
                    .foregroundStyle(.secondary)
            }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityAddTraits(.isStaticText)
        .accessibilityLabel(title)
        .accessibilityValue(value ?? count.map(String.init) ?? "")
    }
}

/// The fixed rows' symbols: one size, weight and rendering, in the label's
/// quiet colour rather than the sidebar's accent.
struct FixedSymbol: View {
    let name: String

    var body: some View {
        Image(systemName: name)
            .symbolRenderingMode(.monochrome)
            .font(.system(size: 14, weight: .regular))
            .imageScale(.medium)
            .foregroundStyle(.secondary)
            .accessibilityHidden(true)
    }
}

/// An archived committee in the sidebar (with "Show archived" on): its
/// name, dimmed, and Unarchive. It has no page to open.
private struct ArchivedRow: View {
    let store: CoreStore
    let committee: String

    var body: some View {
        let busy = store.isBusy("unarchive:\(committee)")
        HStack(spacing: 6) {
            Image(systemName: "archivebox")
                .font(.system(size: 12))
                .foregroundStyle(.secondary)
                .accessibilityHidden(true)
            Text(verbatim: committee)
                .font(Theme.Fonts.row.weight(.semibold))
                .foregroundStyle(.secondary)
                .lineLimit(1)
            Spacer(minLength: Theme.Space.xs)
            if busy {
                ProgressView().controlSize(.mini)
            } else {
                Button { Task { await store.unarchive(committee) } } label: {
                    Image(systemName: "arrow.uturn.backward.circle")
                        .foregroundStyle(.secondary)
                        .frame(width: 24, height: 24)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .help(L("committees.unarchive_help", committee))
                .accessibilityLabel(L("committees.unarchive"))
                .disabled(!store.state.online)
            }
        }
        .opacity(0.6)
        .contextMenu {
            Button(L("committees.unarchive")) { Task { await store.unarchive(committee) } }
                .disabled(busy || !store.state.online)
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(committee)
        .accessibilityValue(L("sidebar.archived"))
        .accessibilityIdentifier("archived-\(committee)")
    }
}

/// "codex → lead": who opened a thread and whom it is to, by name.
enum ThreadParties {
    static func line(_ t: CommitteeThread) -> String {
        let name = { (s: String) in
            Mentions.shared.plain(s.hasPrefix("[") ? s : "[\(s)]", committee: t.committee)
        }
        let to = t.addressees.prefix(2).map(name).joined(separator: ", ")
            + (t.addressees.count > 2 ? " +\(t.addressees.count - 2)" : "")
        return to.isEmpty ? name(t.opener) : "\(name(t.opener)) → \(to)"
    }
}

/// A thread's state as one small mark: waiting on a person (attention),
/// in progress, open, archived.
struct ThreadStateMark: View {
    let state: String
    let waiting: Bool
    @Environment(\.backgroundProminence) private var backgroundProminence

    var body: some View {
        let onAccent = backgroundProminence == .increased
        Image(systemName: waiting ? "hand.raised.fill" : state == "processing" ? "ellipsis.bubble" :
                state == "archived" ? "archivebox" : "bubble.left.and.bubble.right")
            .font(.system(size: 12))
            .foregroundStyle(onAccent ? Theme.onSelection(active: true) : waiting ? Theme.attention : state == "processing" ? Theme.primary : Theme.onSurfaceVariant)
            .accessibilityHidden(true)
    }

    static func label(_ state: String, waiting: Bool) -> String {
        waiting ? L("thread.state_waiting") : L("thread.state_\(state)")
    }
}

/// How the sidebar's committees catch up with the store's: new committees,
/// content changes, removals and closing at once; of the committees that
/// gain rows (new sessions, a new committee with sessions, or opening),
/// one a step. Rows inserted under more than one item of the outline in
/// one update make AppKit re-enter its row-height bookkeeping ("reentrant
/// operation in its NSTableView delegate"); one at a time it does not.
enum SidebarStaging {
    static func step(
        shown: [SessionGroup], opened: Set<String>, target: [SessionGroup], wantOpen: Set<String>
    ) -> (shown: [SessionGroup], opened: Set<String>) {
        let before = Dictionary(shown.map { ($0.id, Set($0.sessions.map(\.sessionId))) }, uniquingKeysWith: { a, _ in a })
        var grew = false
        var next: [SessionGroup] = []
        var nextOpen = opened.intersection(wantOpen)
        for group in target {
            let ids = Set(group.sessions.map(\.sessionId))
            let isOpen = wantOpen.contains(group.id)
            let opens = isOpen && !opened.contains(group.id)
            // Rows inserted: open, with sessions it did not show before
            // (opening an empty one inserts nothing).
            let gains = isOpen && !ids.isEmpty && (opens || before[group.id].map { !ids.isSubset(of: $0) } ?? true)
            if gains && grew {
                // Its turn comes next: as it was for now (not yet, when new).
                if let old = shown.first(where: { $0.id == group.id }) { next.append(old) }
                continue
            }
            if gains { grew = true }
            next.append(group)
            if isOpen { nextOpen.insert(group.id) }
        }
        return (next, nextOpen)
    }
}

/// Manage who may access a private committee.
private struct PrivateMembersTarget: Identifiable {
    let committee: String
    var id: String { committee }
}

private struct PrivateMembersSheet: View {
    let store: CoreStore
    let committee: String
    @Environment(\.dismiss) private var dismiss

    private var info: PrivateCommitteeInfo? { store.privateInfo(committee) }
    private var members: [String] { info?.members.sorted() ?? [] }
    private var owner: String? { info?.owner }
    private var candidates: [String] {
        let current = Set(members)
        return store.state.people.filter { !current.contains($0) }.sorted()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Label(L("privacy.members_title", committee), systemImage: "lock.fill")
                    .font(.headline)
                Spacer()
                Button(L("a11y.dismiss")) { dismiss() }
                    .keyboardShortcut(.cancelAction)
            }

            List {
                ForEach(members, id: \.self) { member in
                    HStack {
                        Text(verbatim: member)
                        if member == owner {
                            Text(verbatim: L("privacy.owner"))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        if member != owner {
                            Button(role: .destructive) {
                                Task { await store.removePrivateMember(committee, member: member) }
                            } label: {
                                Image(systemName: "minus.circle")
                            }
                            .buttonStyle(.plain)
                            .help(L("privacy.remove_member"))
                            .disabled(store.isBusy("privacy-member:\(committee):\(member)"))
                        }
                    }
                }
            }
            .frame(minHeight: 150)

            HStack {
                if candidates.isEmpty {
                    Text(verbatim: L("privacy.all_added"))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                } else {
                    Menu(L("privacy.add_member")) {
                        ForEach(candidates, id: \.self) { person in
                            Button(person) {
                                Task { await store.addPrivateMember(committee, member: person) }
                            }
                        }
                    }
                }
                Spacer()
                Button(L("privacy.make_public")) {
                    Task {
                        if await store.makeCommitteePublic(committee) {
                            dismiss()
                        }
                    }
                }
                .disabled(store.isBusy("privacy:\(committee)"))
            }
        }
        .padding(18)
        .frame(width: 380)
    }
}

/// The committees the person pinned to the sidebar's Focus band, one per
/// line in `@AppStorage`, in the order pinned.
enum FocusPins {
    static let key = "sidebar.focusPins"

    static func list(_ stored: String) -> [String] {
        stored.split(separator: "\n").map(String.init)
    }

    static func toggled(_ stored: String, _ committee: String) -> String {
        var pins = list(stored)
        if let i = pins.firstIndex(of: committee) { pins.remove(at: i) } else { pins.append(committee) }
        return pins.joined(separator: "\n")
    }
}

/// A checkpoint's line under a committee's name; `↻` when a question came
/// after it that nobody has answered.
struct CheckpointSubtitle: View {
    let line: CheckpointLine
    @Environment(\.backgroundProminence) private var backgroundProminence

    var body: some View {
        HStack(spacing: 3) {
            if line.stale {
                Image(systemName: "clock.arrow.circlepath")
                    .font(.system(size: 9, weight: .semibold))
                    .foregroundStyle(backgroundProminence == .increased ? AnyShapeStyle(.primary) : AnyShapeStyle(Theme.attention))
                    .help(L("brief.stale_help"))
                    .accessibilityLabel(L("brief.stale"))
            }
            Text(verbatim: line.summary)
                .font(.system(size: 11))
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
    }
}

/// Each committee's brief as last read, shared by the sidebar (checkpoint
/// lines) and the committee's page (its brief card).
@Observable
final class CommitteeBriefs {
    static let shared = CommitteeBriefs()
    /// A brief read this recently is not read again unless asked to.
    static let fresh: Duration = .seconds(30)

    private(set) var briefs: [String: CommitteeBrief] = [:]
    /// Committees whose last read failed.
    private(set) var failed: Set<String> = []
    @ObservationIgnored private var readAt: [String: ContinuousClock.Instant] = [:]

    func brief(_ committee: String?) -> CommitteeBrief? {
        committee.flatMap { briefs[$0] }
    }

    /// Read `committees`' briefs, skipping those read within `fresh`
    /// unless `force`.
    func load(_ committees: [String], core: (any AppCoreProtocol)?, force: Bool = false) async {
        guard let core = core as? AppCore else { return }
        for committee in committees {
            let now = ContinuousClock.now
            if !force, let at = readAt[committee], at.duration(to: now) < Self.fresh { continue }
            readAt[committee] = now
            do {
                let brief = try await committeeBrief(core: core, committee: committee)
                if briefs[committee] != brief { briefs[committee] = brief }
                failed.remove(committee)
            } catch {
                if briefs[committee] == nil { failed.insert(committee) }
            }
        }
    }
}

extension CommitteeBrief {
    /// The latest checkpoint of the agent `mention` names.
    func checkpoint(for mention: String) -> CheckpointLine? {
        checkpoints.first { $0.agent == mention }
    }
}
