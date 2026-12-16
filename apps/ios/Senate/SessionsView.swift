import SenateCore
import SwiftUI

/// A session in a list: its mark (runtime and status), its name with the
/// chair's crown, what it is doing, where it runs, how long ago.
struct SessionRow: View {
    @Environment(CoreStore.self) private var store
    let line: SessionLine
    var shortName = false

    var body: some View {
        HStack(spacing: 12) {
            SessionMark(runtime: line.runtime, status: line.status, size: 26)
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 5) {
                    Text(shortName ? line.shortName : line.displayName)
                        .font(Theme.Fonts.heading)
                        .foregroundStyle(line.active ? Theme.onSurface : Theme.onSurfaceVariant)
                        .lineLimit(1)
                    if line.chair {
                        Image(systemName: "crown.fill").font(.caption2).foregroundStyle(Theme.speaker)
                            .accessibilityLabel(String(localized: "Chair"))
                    }
                    if line.status == .needsYou {
                        Image(systemName: "hand.raised.fill").font(.caption2).foregroundStyle(Theme.attention)
                    }
                    if line.unread > 0 { Chip("\(line.unread)", tone: .accent) }
                }
                Text(line.duty ?? line.title ?? line.statusLabel)
                    .font(.subheadline)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .lineLimit(1)
                HStack(spacing: 4) {
                    Text(line.runtime)
                    if let model = line.model { Text("· \(model)") }
                    if let branch = line.branch { Text("· \(branch)") }
                }
                .font(.caption2.monospaced())
                .foregroundStyle(Theme.onSurfaceVariant)
                .lineLimit(1)
            }
            Spacer(minLength: 4)
            VStack(alignment: .trailing, spacing: 4) {
                Text(line.lastActivity, style: .relative).font(.caption2).foregroundStyle(Theme.onSurfaceVariant)
                if let machine = store.machineBadge(for: line) { MachineBadge(machine: machine) }
            }
        }
        .padding(.vertical, 2)
    }
}

extension MachineSummary {
    /// The SF Symbol of the Mac as it is (`hardware`: `macstudio`, `macmini`,
    /// `macpro`, `imac`, `macbook`); when it does not say (an older Senate),
    /// the control plane is a desktop and a compute node a laptop.
    var symbol: String {
        switch hardware {
        case "macstudio": "macstudio"
        case "macmini": "macmini"
        case "macpro": "macpro.gen3"
        case "imac": "desktopcomputer"
        case "macbook": "laptopcomputer"
        default: isLocal ? "desktopcomputer" : "laptopcomputer"
        }
    }
}

/// The machine a session runs on, as a small quiet pill: its symbol (the
/// Mac as it is) and name.
struct MachineBadge: View {
    let machine: MachineSummary

    var body: some View {
        Label {
            Text(machine.name).lineLimit(1)
        } icon: {
            Image(systemName: machine.symbol)
        }
        .labelStyle(.titleAndIcon)
        .font(.caption2.weight(.medium))
        .foregroundStyle(machine.online ? Theme.onSurfaceVariant : Theme.attention)
        .padding(.horizontal, 6)
        .padding(.vertical, 2)
        .background(Theme.containerHigh, in: Capsule())
        .fixedSize()
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(machine.online
            ? String(localized: "On \(machine.name)")
            : String(localized: "On \(machine.name) (offline)"))
    }
}

/// Chat | Terminal: a running session's conversation, or its terminal
/// right in the page (as the Mac's session page).
enum SessionViewMode: String, CaseIterable, Identifiable {
    case chat, terminal

    var id: String { rawValue }

    var title: String {
        switch self {
        case .chat: String(localized: "Chat")
        case .terminal: String(localized: "Terminal")
        }
    }

    var symbol: String {
        switch self {
        case .chat: "bubble.left.and.bubble.right"
        case .terminal: "apple.terminal"
        }
    }
}

/// A session's page, opened from Committees, the sidebar or a link.
struct SessionDetailView: View {
    let sessionId: String

    var body: some View {
        SessionDetailBody(sessionId: sessionId)
    }
}

/// A session's page (Secretary's too): its conversation on the shared page
/// under the floating composer — or, while it runs, its terminal (Chat |
/// Terminal) — what holds it at a permission just above the card, the
/// working verb while it works, Find and the turn scrubber, and its
/// controls in the title's menu.
struct SessionDetailBody: View {
    @Environment(CoreStore.self) private var store
    @Environment(Router.self) private var router
    let sessionId: String
    var titleOverride: String? = nil
    var showsProfileButton = false

    @State private var follower = TimelineFollower()
    @State private var box = PageBox()
    /// A thread opened from a reply pill or a Senate card, over the page.
    @State private var focusedThread: Router.ThreadRef?
    @State private var text = ""
    @State private var mode: ComposerMode = .say
    @State private var viewMode: SessionViewMode = .chat
    @State private var terminalMode: TerminalMode = .watch
    @State private var showInfo = false
    @State private var unseating = false
    /// Photos, files and folders to send with the next note.
    @State private var attachments: [Attachment] = []
    @State private var pickingPhotos = false
    @State private var pickingFiles = false
    @State private var upload = UploadMeter()
    @State private var opener = RemoteFileOpener()
    /// The safe area under the page: the composer dock, the home indicator,
    /// the keyboard.
    @State private var bottomInset: CGFloat = 0

    private var page: ConversationPage { box.page }

    private var line: SessionLine? {
        store.state?.groups.lazy.flatMap(\.sessions).first { $0.sessionId == sessionId }
    }

    private var shownTitle: String {
        titleOverride ?? line?.shortName ?? ""
    }

    private var working: Bool {
        line?.status == .working || follower.timeline?.working == true
    }

    /// What holds the session at a permission now: its gate in the Inbox
    /// (a prompt or a Codex approval), else its hosted prompt.
    private var gate: SessionGate? {
        store.state?.inboxFeed.items.lazy.compactMap { item -> SessionGate? in
            guard case let .gate(gate) = item.payload, gate.session == sessionId else { return nil }
            return gate
        }.first
    }

    private var showsTerminal: Bool {
        viewMode == .terminal && line?.terminalAvailable == true
    }

    var body: some View {
        Group {
            if showsTerminal {
                TerminalPane(sessionId: sessionId, mode: $terminalMode)
                    .transition(.opacity)
            } else if let line, line.isA2A {
                A2AThreadTimeline(session: line) { focusedThread = $0 }
                    .safeAreaInset(edge: .bottom, spacing: 0) { dock }
            } else {
                chat
            }
        }
        .navigationTitle(shownTitle)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar { toolbar }
        .background { shortcuts }
        .attachmentPickers(photos: $pickingPhotos, files: $pickingFiles) { attachments += $0 }
        .task(id: sessionId) {
            guard let core = store.core else { return }
            await follower.follow(sessionId, committee: line?.committee, core: core) { [store] in store.state?.person }
        }
        .onDisappear { follower.stop() }
        .onAppear(perform: openRequestedTerminal)
        .onChange(of: router.terminal) { openRequestedTerminal() }
        .onChange(of: line?.terminalAvailable) { _, available in
            if available != true, viewMode == .terminal { viewMode = .chat }
        }
        .sheet(item: $focusedThread) { ref in
            ThreadSheet(ref: ref)
        }
        .confirmationDialog(String(localized: "Unseat \(shownTitle)?"), isPresented: $unseating, titleVisibility: .visible) {
            Button(String(localized: "Unseat"), role: .destructive) { Task { await unseat() } }
        } message: {
            Text("The senator leaves \(line?.committee ?? "its committee"). Its session keeps running; seat it again to bring it back.")
        }
    }

    // MARK: Chat

    private var chat: some View {
        let pending = follower.timeline.map { store.unconfirmed(sessionId, in: $0.items) } ?? []
        // The last row ends 12 above the card (and above the working line
        // while it shows).
        let clear = bottomInset + 12 + (working && gate == nil ? 34 : 0)
        return ConversationView(
            content: follower.timeline.map { .session($0) },
            person: store.state?.person,
            openThread: { committee, root in focusedThread = Router.ThreadRef(committee: committee, root: root) },
            loadOlder: { Task { await follower.loadOlder() } },
            core: store.core,
            openFile: { [store, opener, sessionId] path in opener.open(path, sessionId: sessionId, store: store) },
            page: page,
            bottomInset: clear,
            pending: pending,
            pageShowsWorking: false
        )
        .underBottomBars($bottomInset)
        .overlay(alignment: .trailing) {
            if page.turns.markers.count >= 2 {
                TurnScrubber(markers: page.turns.markers, activeID: page.turns.activeID) { page.jumpToTurn($0) }
                    .frame(width: 44)
                    .padding(.vertical, 12)
                    .padding(.bottom, clear)
                    .ignoresSafeArea(.all, edges: .bottom)
            }
        }
        .overlay(alignment: .top) {
            if page.find.visible {
                FindBar(find: page.find, search: { page.search($0, forward: $1, again: $2) }, close: page.closeFind)
                    .padding(.top, 8)
                    .padding(.horizontal, 12)
                    .transition(.move(edge: .top).combined(with: .opacity))
            }
        }
        .overlay { RemoteFileHUD(opener: opener).animation(.default, value: opener.loading) }
        .overlay {
            if let t = follower.timeline, !t.loading, let why = t.available ? t.error : (t.unavailable ?? "") {
                ContentUnavailableView(
                    String(localized: "No conversation to show"),
                    systemImage: "text.bubble",
                    description: Text(why.isEmpty ? String(localized: "Senate cannot read this session's transcript.") : why)
                )
            }
        }
        .safeAreaInset(edge: .bottom, spacing: 0) { dock }
        .animation(.snappy(duration: 0.2), value: page.find.visible)
    }

    // MARK: The dock

    private var dock: some View {
        ComposerDock {
            if let gate {
                SessionGateCard(gate: gate, openTerminal: openTerminal)
                    .transition(.move(edge: .bottom).combined(with: .opacity))
            } else if let hosted = line?.hosted, hosted.promptSince != nil {
                SessionGateCard(hosted: hosted, openTerminal: openTerminal)
                    .transition(.move(edge: .bottom).combined(with: .opacity))
            }
        } card: {
            ComposerCard(
                text: $text,
                placeholder: mode == .ask
                    ? String(localized: "Ask \(shownTitle)")
                    : String(localized: "Say to \(shownTitle)"),
                enabled: store.canControl,
                caption: caption,
                mode: line?.isA2A == true ? nil : $mode,
                attachments: $attachments,
                upload: upload,
                attach: ComposerAttach(
                    photos: { pickingPhotos = true },
                    files: { pickingFiles = true },
                    paste: {
                        if let image = Attachment.pasted() { attachments.append(image) }
                        else { store.banner = String(localized: "There is no image on the clipboard.") }
                    }
                ),
                mentions: mentions
            ) {
                await send()
            }
            .overlay(alignment: .topTrailing) {
                if working && gate == nil && line?.hosted?.promptSince == nil {
                    Color.clear.frame(height: 0)
                        .overlay(alignment: .bottomTrailing) {
                            WorkingLine(seed: sessionId)
                                .padding(.bottom, 8)
                                .padding(.trailing, 4)
                                .transition(.opacity)
                        }
                }
            }
            .attachmentDrop(enabled: store.canControl && !upload.running) { attachments += $0 }
        }
        .animation(.snappy(duration: 0.2), value: gate?.summary)
        .animation(.easeInOut(duration: 0.25), value: working)
    }

    private var caption: String? {
        if upload.running { return upload.label }
        if line?.hosted?.hibernated == true { return String(localized: "Hibernated · wakes on demand") }
        if line?.hosted?.paused == true { return String(localized: "Paused · a note resumes it") }
        if line?.active == false { return String(localized: "Stopped") }
        return nil
    }

    private var mentions: [MentionCandidate] {
        let committee = line?.committee
        return ComposerMentions.candidates(
            groups: store.state?.groups ?? [],
            committee: committee,
            roster: store.state?.senates.first?.roster.first { $0.committee == committee }
        ).filter { $0.insert != line?.mention }
    }

    /// Say or ask what is written, with the staged attachments uploaded
    /// first (their progress in the card).
    private func send() async {
        let body = text
        let question = mode == .ask
        let files = attachments
        let meter = upload
        if !files.isEmpty { meter.start(files) }
        let ok = await store.sendSessionNote(sessionId: sessionId, text: body, asking: question, files: files) { f in
            Task { @MainActor in meter.update(f) }
        }
        meter.finish()
        if ok {
            if text == body { text = "" }
            files.forEach { $0.discard() }
            attachments.removeAll { file in files.contains(file) }
        }
    }

    // MARK: Terminal

    private func openTerminal() {
        guard line?.terminalAvailable == true else { return }
        if gate != nil || line?.hosted?.promptSince != nil, store.canAttach { terminalMode = .attach }
        withAnimation(.easeInOut(duration: 0.2)) { viewMode = .terminal }
    }

    /// A link (`?terminal=watch|attach`) asked for the terminal.
    private func openRequestedTerminal() {
        guard let mode = router.terminal, router.session == sessionId || router.session == nil else { return }
        router.terminal = nil
        terminalMode = mode
        viewMode = .terminal
    }

    // MARK: Toolbar

    @ToolbarContentBuilder
    private var toolbar: some ToolbarContent {
        if showsProfileButton {
            ToolbarItem(placement: .topBarLeading) {
                ProfileAvatarButton()
            }
        }
        ToolbarItem(placement: .principal) {
            Button { showInfo = true } label: { titleBlock }
                .buttonStyle(.plain)
                .popover(isPresented: $showInfo) {
                    if let line {
                        SessionInfoPopover(line: line)
                            .presentationCompactAdaptation(.popover)
                    }
                }
                .accessibilityHint(String(localized: "Shows the session's details"))
        }
        if line?.terminalAvailable == true {
            ToolbarItem(placement: .topBarTrailing) {
                Picker(String(localized: "View"), selection: Binding(
                    get: { viewMode },
                    set: { next in withAnimation(.easeInOut(duration: 0.2)) { viewMode = next } }
                )) {
                    ForEach(SessionViewMode.allCases) { m in
                        Image(systemName: m.symbol).accessibilityLabel(m.title).tag(m)
                    }
                }
                .pickerStyle(.segmented)
                .fixedSize()
                .accessibilityIdentifier("session-mode")
            }
        }
        ToolbarItem(placement: .topBarTrailing) {
            menu
        }
    }

    private var titleBlock: some View {
        HStack(spacing: 8) {
            if let line {
                SessionMark(runtime: line.runtime, status: line.status, size: 22)
            }
            VStack(alignment: .leading, spacing: 0) {
                HStack(spacing: 4) {
                    Text(shownTitle).font(.headline).lineLimit(1)
                    if line?.chair == true {
                        Image(systemName: "crown.fill").font(.caption2).foregroundStyle(Theme.speaker)
                    }
                }
                if let line {
                    HStack(spacing: 4) {
                        if let committee = line.committee, titleOverride == nil {
                            Text(committee).font(.caption2.monospaced())
                            Text("·").font(.caption2)
                        }
                        Text(line.statusLabel).font(.caption2).lineLimit(1)
                    }
                    .foregroundStyle(Theme.onSurfaceVariant)
                }
            }
        }
    }

    private var menu: some View {
        Menu {
            if !showsTerminal, line?.isA2A != true {
                Button(String(localized: "Find in Conversation…"), systemImage: "magnifyingglass") { page.showFind() }
            }
            if let line {
                Button(String(localized: "Info"), systemImage: "info.circle") { showInfo = true }
                if let hosted = line.hosted {
                    if line.terminalAvailable {
                        Section(String(localized: "Terminal")) {
                            Button(String(localized: "Watch"), systemImage: "eye") {
                                terminalMode = .watch
                                viewMode = .terminal
                            }
                            .disabled(!store.canWatch)
                            Button(String(localized: "Attach"), systemImage: "keyboard") {
                                terminalMode = .attach
                                viewMode = .terminal
                            }
                            .disabled(!store.canAttach)
                        }
                    }
                    Section {
                        if hosted.paused || hosted.hibernated {
                            lifecycle(String(localized: "Resume"), "play") { try await $0.resumeSession(label: hosted.label) }
                        } else if hosted.running {
                            lifecycle(String(localized: "Pause"), "pause") { try await $0.pauseSession(label: hosted.label) }
                        }
                        if hosted.running || hosted.paused || hosted.hibernated {
                            lifecycle(String(localized: "Stop"), "stop", role: .destructive) {
                                try await $0.stopSession(label: hosted.label)
                            }
                        } else {
                            lifecycle(String(localized: "Restore"), "arrow.clockwise") {
                                try await $0.restoreSession(label: hosted.label)
                            }
                        }
                    }
                }
                Section {
                    Button(String(localized: "Copy Mention"), systemImage: "at") {
                        UIPasteboard.general.string = line.mention
                    }
                    if line.committee != nil {
                        Button(String(localized: "Unseat…"), systemImage: "person.fill.xmark", role: .destructive) {
                            unseating = true
                        }
                        .disabled(!store.canSpeak)
                    }
                }
            }
        } label: {
            Image(systemName: "ellipsis")
        }
        .accessibilityLabel(String(localized: "More"))
    }

    /// The hardware keyboard's: ⌘F finds, ⌃⌘1 chat, ⌃⌘2 terminal.
    private var shortcuts: some View {
        ZStack {
            Button("") { if !showsTerminal { page.showFind() } }
                .keyboardShortcut("f", modifiers: .command)
            Button("") { viewMode = .chat }
                .keyboardShortcut("1", modifiers: [.control, .command])
            Button("") { if line?.terminalAvailable == true { viewMode = .terminal } }
                .keyboardShortcut("2", modifiers: [.control, .command])
        }
        .opacity(0)
        .accessibilityHidden(true)
    }

    private func lifecycle(_ title: String, _ symbol: String, role: ButtonRole? = nil,
                           _ op: @escaping (any AppCoreProtocol) async throws -> Void) -> some View {
        Button(title, systemImage: symbol, role: role) {
            Task { await store.control(sessionId, op) }
        }
        .disabled(!store.canControl)
    }

    /// Take the senator off its committee (a Speaker act, after Face ID).
    private func unseat() async {
        guard let line, let committee = line.committee else { return }
        let senator = Mentions.id(line.mention)
        await store.speaker("unseat:\(senator)", reason: String(localized: "Unseat \(line.shortName) from \(committee)")) { core in
            try await core.unseatSenator(committee: committee, senator: senator, userVerified: true)
        }
    }
}

/// What holds a session at a permission, just above the composer, in the
/// card's own curve: what it asks, and its answers (Allow once, Always,
/// Deny — each a Speaker act after Face ID — and Terminal).
struct SessionGateCard: View {
    @Environment(CoreStore.self) private var store
    let title: String
    let detail: String?
    let since: Date?
    let actions: [SessionGateAction]
    let answer: (SessionGateAction, ApprovalDecision) -> (key: String, reason: String,
                                                          op: (any AppCoreProtocol) async throws -> Void)
    let openTerminal: () -> Void

    init(gate: SessionGate, openTerminal: @escaping () -> Void) {
        switch gate.kind {
        case let .prompt(hosted):
            title = hosted.promptTool.map { String(localized: "Asks to run \($0)") } ?? String(localized: "Asks for permission")
            detail = gate.summary.isEmpty ? nil : gate.summary
            since = hosted.promptSince ?? gate.since
            answer = { action, decision in
                (hosted.sessionId, String(localized: "\(action.title) for \(hosted.displayName)"),
                 { try await $0.approveSession(label: hosted.label, decision: decision, userVerified: true) })
            }
        case let .toolApproval(approval):
            title = approval.summary
            detail = approval.command ?? approval.reason
            since = approval.receivedAt
            answer = { action, decision in
                (approval.id, String(localized: "\(action.title) for \(approval.summary)"),
                 { try await $0.approve(id: approval.id, decision: decision, userVerified: true) })
            }
        }
        actions = gate.actions
        self.openTerminal = openTerminal
    }

    init(hosted: HostedSession, openTerminal: @escaping () -> Void) {
        title = hosted.promptTool.map { String(localized: "Asks to run \($0)") } ?? String(localized: "Asks for permission")
        detail = hosted.statusDetail
        since = hosted.promptSince
        actions = (hosted.promptAnswerable ? [.allow, .allowForSession, .deny] : []) + (hosted.running ? [.openTerminal] : [])
        answer = { action, decision in
            (hosted.sessionId, String(localized: "\(action.title) for \(hosted.displayName)"),
             { try await $0.approveSession(label: hosted.label, decision: decision, userVerified: true) })
        }
        self.openTerminal = openTerminal
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Image(systemName: "hand.raised.fill")
                    .foregroundStyle(Theme.attention)
                VStack(alignment: .leading, spacing: 3) {
                    Text(verbatim: title)
                        .font(Theme.Fonts.heading)
                        .foregroundStyle(Theme.onSurface)
                        .lineLimit(2)
                    if let detail, !detail.isEmpty {
                        Text(verbatim: detail)
                            .font(Theme.Fonts.code)
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .lineLimit(3)
                    }
                }
                Spacer(minLength: 4)
                if let since {
                    Text(since, style: .relative)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(1)
                }
            }
            if actions.contains(where: { $0.decision != nil }) || actions.contains(.openTerminal) {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 8) {
                        ForEach(actions, id: \.self) { action in
                            button(action)
                        }
                    }
                }
                .scrollClipDisabled()
            } else {
                Text("Attach on the Mac to answer this prompt.")
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .floatingGlass(in: RoundedRectangle(cornerRadius: ComposerCard.cornerRadius, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: ComposerCard.cornerRadius, style: .continuous)
                .strokeBorder(Theme.attention.opacity(0.35), lineWidth: 1)
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("session-gate")
    }

    @ViewBuilder private func button(_ action: SessionGateAction) -> some View {
        if let decision = action.decision {
            let (key, reason, op) = answer(action, decision)
            Button {
                Task { await store.speaker(key, reason: reason, op) }
            } label: {
                HStack(spacing: 4) {
                    Text(action.title)
                    if !store.canSpeak { Image(systemName: "lock.fill").font(.caption2) }
                }
            }
            .buttonStyle(.pill(action == .allow ? .filled : action == .deny || action == .denyAndStop ? .danger : .tonal))
            .disabled(store.busy.contains(key))
        } else {
            Button(action: openTerminal) {
                Label(action.title, systemImage: "apple.terminal")
            }
            .buttonStyle(.pill)
            .disabled(!store.canWatch)
        }
    }
}

/// Lower-frequency session metadata shown on demand in an info popover,
/// with the seat's alias on its committee, which the person may change
/// (`senate alias`).
private struct SessionInfoPopover: View {
    @Environment(CoreStore.self) private var store
    let line: SessionLine
    @State private var alias = ""
    @State private var saved = false

    private var senator: String { Mentions.id(line.mention) }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                SessionMark(runtime: line.runtime, status: line.status, size: 22)
                Text(line.displayName).font(.headline)
            }
            if let title = line.title, !title.isEmpty {
                Text(title).font(.subheadline).foregroundStyle(.secondary)
            }
            if let warning = line.hosted?.hostWarning {
                Text(warning).font(.caption).foregroundStyle(.orange)
            }
            Divider()
            if line.committee != nil {
                aliasField
                Divider()
            }
            if let machine = store.machineBadge(for: line) {
                LabeledContent(String(localized: "Machine"), value: machine.name)
                    .font(.caption.monospaced())
            }
            LabeledContent(String(localized: "Directory"), value: line.dir)
                .font(.caption.monospaced())
            if let branch = line.branch {
                LabeledContent(String(localized: "Branch"), value: branch)
                    .font(.caption.monospaced())
            }
            let runtimeModel = [line.runtime, line.model].compactMap { $0 }.joined(separator: " · ")
            LabeledContent(String(localized: "Runtime"), value: runtimeModel)
                .font(.caption.monospaced())
            if let committee = line.committee {
                LabeledContent(String(localized: "Committee"), value: committee)
                    .font(.caption.monospaced())
            }
            LabeledContent(String(localized: "Session ID"), value: line.sessionId)
                .font(.caption.monospaced())
            LabeledContent(String(localized: "Last activity"), value: line.lastActivity.formatted(date: .omitted, time: .shortened))
                .font(.caption)
            Divider()
            Button(String(localized: "Copy session ID"), systemImage: "doc.on.doc") {
                UIPasteboard.general.string = line.sessionId
            }
            .font(.subheadline)
        }
        .padding()
        .frame(minWidth: 260, maxWidth: 340)
        .onAppear { alias = line.shortName }
    }

    /// The alias on the session's committee, saved on the Mac.
    private var aliasField: some View {
        let next = alias.trimmingCharacters(in: .whitespacesAndNewlines)
        let busy = store.busy.contains("alias:\(senator)")
        return VStack(alignment: .leading, spacing: 4) {
            Text(String(localized: "Alias")).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
            HStack(spacing: 8) {
                TextField(String(localized: "Alias"), text: $alias)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .font(.subheadline.monospaced())
                    .textFieldStyle(.roundedBorder)
                    .onSubmit { save() }
                    .onChange(of: alias) { saved = false }
                if busy {
                    ProgressView()
                } else if saved {
                    Image(systemName: "checkmark.circle.fill").foregroundStyle(Theme.success)
                        .accessibilityLabel(String(localized: "Saved"))
                } else {
                    Button(String(localized: "Save")) { save() }
                        .disabled(!store.canControl || next.isEmpty || next == line.shortName)
                }
            }
        }
    }

    private func save() {
        let next = alias.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !next.isEmpty, next != line.shortName else { return }
        let senator = senator
        let committee = line.committee
        Task {
            saved = await store.control("alias:\(senator)") { core in
                try await core.setAlias(senator: senator, alias: next, committee: committee)
            }
        }
    }
}

/// A new hosted session on the Mac: a launch profile or a runtime, a
/// committee, a directory there, a name and a first prompt.
struct SpawnView: View {
    @Environment(CoreStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    var initialCommittee: String? = nil

    /// The Mac's own profiles (with their models).
    @State private var localProfiles: [LaunchProfileView] = []
    /// The machine it starts on, by name; empty: the Mac's own.
    @State private var machine = ""
    @State private var profile = ""
    @State private var runtime = "claude"
    @State private var committee = ""
    @State private var cwd = ""
    @State private var alias = ""
    @State private var prompt = ""
    @State private var starting = false

    private var committees: [String] {
        let all = Array(Set((store.state?.groups ?? []).compactMap(\.committee))).sorted()
        let nonOffice = nonSecretaryCommittees(committees: all, secretaryCommittee: store.secretaryCommittee)
        return nonOffice.isEmpty ? all : nonOffice
    }

    /// The directories sessions on the chosen machine run in.
    private var directories: [String] {
        let here = store.hereMachineName
        let target = machine.isEmpty ? here : machine
        var dirs = Set<String>()
        for group in store.state?.groups ?? [] {
            for line in group.sessions where !line.dir.isEmpty && (line.machine ?? here) == target {
                dirs.insert(line.dir)
            }
        }
        return dirs.sorted()
    }

    /// The profiles the chosen machine offers: the Mac's own, or what its
    /// control plane lists for a node (no model).
    private var profiles: [LaunchProfileView] {
        if machine.isEmpty || machine == store.hereMachineName { return localProfiles }
        return store.clusterMachines.first { $0.name == machine }?.profiles ?? []
    }

    private var machineOnline: Bool {
        store.clusterMachines.first { $0.name == machine }?.online ?? true
    }

    /// The machine named for people: the chosen one, else the Mac's.
    private var targetName: String {
        machine.isEmpty ? (store.hereMachineName ?? String(localized: "the Mac")) : machine
    }

    var body: some View {
        Form {
            if store.clusterMachines.count > 1 {
                Section {
                    Picker(String(localized: "Machine"), selection: $machine) {
                        ForEach(store.clusterMachines, id: \.name) { m in
                            Label {
                                Text(m.online ? m.name : String(localized: "\(m.name) (offline)"))
                            } icon: {
                                Image(systemName: m.symbol)
                            }
                            .tag(m.name)
                            .disabled(!m.online)
                        }
                    }
                } footer: {
                    if !machineOnline {
                        Text("\(machine) is offline. Start the session on another machine, or wait until it reconnects.")
                            .foregroundStyle(.orange)
                    }
                }
            }
            Section(String(localized: "How")) {
                Picker(String(localized: "Profile"), selection: $profile) {
                    Text("None").tag("")
                    ForEach(profiles, id: \.name) { p in
                        Text([p.name, p.runtime, p.model].compactMap { $0 }.joined(separator: " · ")).tag(p.name)
                    }
                }
                if profile.isEmpty {
                    Picker(String(localized: "Runtime"), selection: $runtime) {
                        Text("Claude Code").tag("claude")
                        Text("Codex").tag("codex")
                        Text("Antigravity").tag("agy")
                    }
                } else if let note = profiles.first(where: { $0.name == profile })?.note, !note.isEmpty {
                    Text(note).font(.caption).foregroundStyle(.secondary)
                }
            }
            Section {
                Picker(String(localized: "Committee"), selection: $committee) {
                    ForEach(committees, id: \.self) { Text($0).tag($0) }
                }
                TextField(String(localized: "Directory on the Mac"), text: $cwd)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .font(.body.monospaced())
                if !directories.isEmpty {
                    Menu(String(localized: "Recent directories")) {
                        ForEach(directories, id: \.self) { dir in Button(dir) { cwd = dir } }
                    }
                }
            } header: {
                Text("Where")
            } footer: {
                if store.clusterMachines.count > 1 {
                    Text("A directory on \(targetName).")
                }
            }
            Section(String(localized: "Optional")) {
                TextField(String(localized: "Name (alias)"), text: $alias)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                TextField(String(localized: "First prompt"), text: $prompt, axis: .vertical)
                    .lineLimit(2...6)
            }
        }
        .navigationTitle(String(localized: "New session"))
        .toolbar {
            ToolbarItem(placement: .cancellationAction) {
                Button(String(localized: "Cancel")) { dismiss() }
            }
            ToolbarItem(placement: .confirmationAction) {
                if starting {
                    ProgressView()
                } else {
                    Button(String(localized: "Start")) { start() }
                        .disabled(committee.isEmpty || cwd.trimmingCharacters(in: .whitespaces).isEmpty || !machineOnline)
                }
            }
        }
        .task {
            if committee.isEmpty { committee = initialCommittee ?? committees.first ?? "" }
            if cwd.isEmpty { cwd = directories.first ?? "" }
            if machine.isEmpty, let here = store.hereMachineName { machine = here }
            if let core = store.core { localProfiles = (try? await core.launchProfiles()) ?? [] }
            await store.refreshMachines()
            if machine.isEmpty, let here = store.hereMachineName { machine = here }
        }
        .onChange(of: machine) {
            // A profile the newly chosen machine does not have goes.
            if !profile.isEmpty, !profiles.contains(where: { $0.name == profile }) { profile = "" }
        }
    }

    private func start() {
        starting = true
        Task {
            let ok = await store.control("spawn") { core in
                _ = try await core.spawnSession(
                    committee: committee, profile: profile.isEmpty ? nil : profile,
                    runtime: profile.isEmpty ? runtime : nil, cwd: cwd,
                    alias: alias.isEmpty ? nil : alias, prompt: prompt.isEmpty ? nil : prompt,
                    machine: machine.isEmpty || machine == store.hereMachineName ? nil : machine)
            }
            starting = false
            if ok { dismiss() }
        }
    }
}
