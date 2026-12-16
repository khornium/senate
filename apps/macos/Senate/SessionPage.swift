import AppKit
import SenateCore
import SwiftUI

/// One session on this machine: who and where it is, what can be done with
/// it, and its conversation as the runtime's transcript has it, followed
/// live, or its embedded terminal for hosted sessions.
struct SessionPage: View {
    @Bindable var store: CoreStore
    let session: SessionLine
    /// The split pane it is shown in, beside the window's main pane; nil
    /// for the window's own page. A pane has its own Chat | Terminal and
    /// a compact header in place of the window's toolbar.
    var pane: SplitPane?

    /// Short display name with any leading `committee::` qualifier stripped
    /// (e.g. `commons::main` -> `main`), keeping `displayName` when `committee == nil`.
    nonisolated static func shortName(for session: SessionLine) -> String {
        shortSessionName(displayName: session.displayName, committee: session.committee)
    }

    var body: some View {
        SessionPageContent(store: store, session: session, pane: pane)
            .id(session.sessionId)
    }
}

/// How a hosted session's page shows it: its conversation (timeline and
/// composer), or its terminal, each full-bleed. Remembered across sessions
/// and launches; a session with no running terminal shows its
/// conversation. Two sessions side by side are a split pane
/// (`SplitPane`), not a mode.
enum SessionViewMode: String, CaseIterable, Identifiable {
    case chat, terminal

    static let key = "sessionViewMode"

    /// By its stored name. `split` (the same session's chat and terminal
    /// side by side, gone) reads as Chat, so an upgrade keeps working.
    init?(rawValue: String) {
        switch rawValue {
        case "chat", "split": self = .chat
        case "terminal": self = .terminal
        default: return nil
        }
    }

    /// The mode remembered in `defaults`, Chat when none (or unknown).
    static func stored(in defaults: UserDefaults = .standard) -> SessionViewMode {
        defaults.string(forKey: key).flatMap(SessionViewMode.init(rawValue:)) ?? .chat
    }

    var id: String { rawValue }

    var title: String {
        switch self {
        case .chat: L("session.mode_chat")
        case .terminal: L("session.mode_terminal")
        }
    }

    var symbol: String {
        switch self {
        case .chat: "bubble.left.and.bubble.right"
        case .terminal: "apple.terminal"
        }
    }

    var showsTerminal: Bool { self == .terminal }

    /// ⌃⌘1 Chat, ⌃⌘2 Terminal: the Session menu's and the page's view
    /// menu's.
    var shortcut: KeyboardShortcut {
        switch self {
        case .chat: KeyboardShortcut("1", modifiers: [.control, .command])
        case .terminal: KeyboardShortcut("2", modifiers: [.control, .command])
        }
    }
}

/// The session's keys, shown beside its items in the Session menu and the
/// page's menus: ⌘. Stop (as Xcode's), ⇧⌘R Resume, ⇧⌘C Copy Senator Alias.
/// Force Stop has none: it does not wait for a checkpoint.
enum SessionShortcut {
    static let stop = KeyboardShortcut(".", modifiers: .command)
    static let resume = KeyboardShortcut("r", modifiers: [.command, .shift])
    static let copyAlias = KeyboardShortcut("c", modifiers: [.command, .shift])
}

/// Chat and Terminal as menu items, the one shown checked, each
/// with its key: in the Session menu and the page's view menu.
struct SessionModeItems: View {
    @Binding var mode: SessionViewMode
    let enabled: Bool

    var body: some View {
        ForEach(SessionViewMode.allCases) { m in
            Toggle(isOn: Binding(get: { mode == m }, set: { if $0 { mode = m } })) {
                Label(m.title, systemImage: m.symbol)
            }
            .keyboardShortcut(m.shortcut)
            .disabled(!enabled)
        }
    }
}

/// The Senate-themed working verbs the TUI shows (`Deliberating…`,
/// `审议中…`), from the core so both say the same. The step counts 15-second
/// periods of the clock, so a view drawn again keeps its verb.
enum WorkingVerb {
    static let period: TimeInterval = 15

    static func step(at date: Date) -> UInt64 {
        UInt64(max(date.timeIntervalSinceReferenceDate, 0) / period)
    }

    static func text(seed: String, at date: Date = .now) -> String {
        workingVerb(seed: seed, step: step(at: date), locale: appLanguage())
    }

    /// When the current period began: what a periodic timeline starts from
    /// so it ticks as the verb changes.
    static func periodStart(at date: Date = .now) -> Date {
        Date(timeIntervalSinceReferenceDate: Double(step(at: date)) * period)
    }
}

/// A working verb that moves on every 15 seconds.
struct WorkingVerbText: View {
    let seed: String

    var body: some View {
        TimelineView(.periodic(from: WorkingVerb.periodStart(), by: WorkingVerb.period)) { context in
            Text(verbatim: WorkingVerb.text(seed: seed, at: context.date))
        }
    }
}

/// Chat | Terminal as a native segmented control, for the session page's
/// toolbar and a split pane's header. Its keys (⌃⌘1–2) are on
/// `SessionModeItems`.
struct SessionModePicker: View {
    @Binding var mode: SessionViewMode
    let enabled: Bool

    var body: some View {
        Picker(L("session.mode_help"), selection: $mode) {
            ForEach(SessionViewMode.allCases) { m in
                Image(systemName: m.symbol)
                    .accessibilityLabel(m.title)
                    .help(m.title)
                    .tag(m)
            }
        }
        .pickerStyle(.segmented)
        .labelsHidden()
        .fixedSize()
        .disabled(!enabled)
        .help(L("session.mode_help"))
        .accessibilityIdentifier("session-mode")
    }
}

private struct SessionPageContent: View {
    @Bindable var store: CoreStore
    let session: SessionLine
    let pane: SplitPane?

    /// Whether this page's pane has the window's focus (always, unsplit):
    /// only that pane's terminal takes the keyboard.
    @Environment(\.paneFocused) private var paneFocused
    @State private var terminalActivated = false
    @State private var terminalController = EmbeddedTerminalController()
    /// The page's width: the prompt above the input card takes its margins.
    @State private var contentWidth: CGFloat = 0
    @State private var confirmUnseat = false

    /// The session has a terminal to show: hosted, running, and not an A2A
    /// seat (which has none: chat only).
    private var terminalAvailable: Bool { session.terminalAvailable }

    /// The mode chosen: the split pane's own, else this window's.
    private var chosenMode: SessionViewMode {
        get { pane?.mode ?? store.sessionViewMode }
        nonmutating set {
            if let pane { pane.mode = newValue } else { store.sessionViewMode = newValue }
        }
    }

    /// What the page shows: the mode chosen, while there is a terminal.
    private var mode: SessionViewMode { terminalAvailable ? chosenMode : .chat }

    /// The machine that runs this session when it is not this Mac: the
    /// paired Mac, or another machine of this Mac's cluster (a compute
    /// node, or a node's control plane or sibling).
    private var remoteHostName: String? { store.app.remoteMachine(of: session) }

    /// Its terminal comes as a stream from the machine that runs it (the
    /// daemon relays it), not from `senate attach` on this Mac.
    private var usesStreamTerminal: Bool { remoteHostName != nil }

    private var modeBinding: Binding<SessionViewMode> {
        Binding(get: { mode }, set: { chosenMode = $0 })
    }

    var body: some View {
        // One tree for both modes, each full-bleed: the terminal's view is
        // never made again by a switch.
        ZStack(alignment: .topLeading) {
            conversation
                .background(Theme.surface)
                .opacity(mode == .terminal ? 0 : 1)
                .allowsHitTesting(mode != .terminal)
                .accessibilityHidden(mode == .terminal)

            if usesStreamTerminal, session.hosted != nil, terminalActivated {
                // Another machine's session: its terminal over the network.
                RemoteTerminalPane(store: store, sessionId: session.sessionId, machineName: remoteHostName,
                                   isActive: mode.showsTerminal)
                    .opacity(mode.showsTerminal ? 1 : 0)
                    .allowsHitTesting(mode.showsTerminal)
                    .accessibilityHidden(!mode.showsTerminal)
            } else if let hosted = session.hosted, terminalActivated {
                EmbeddedTerminalView(
                    controller: terminalController,
                    isActive: mode.showsTerminal,
                    onShowConversation: { chosenMode = .chat },
                    onReconnect: {
                        terminalController.reconnect(core: store.core, label: hosted.label, sessionId: session.sessionId,
                                                     uploadsFiles: store.app.remoteMachine(of: session) != nil)
                    }
                )
                .opacity(mode.showsTerminal ? 1 : 0)
                .allowsHitTesting(mode.showsTerminal)
                .accessibilityHidden(!mode.showsTerminal)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            if mode == .terminal, store.place == .session(session.sessionId) {
                UnifiedBottomBar(store: store)
            }
        }
        .safeAreaInset(edge: .top, spacing: 0) {
            if let pane {
                SplitPaneHeader(store: store, session: session, pane: pane, mode: modeBinding)
            }
        }
        .environment(\.mentionCommittee, session.committee)
        // The Session menu's keys while Senate is in the Dock; these
        // buttons' in the menu bar only. The window's page has them: a
        // split pane's go through the Session menu to the focused pane.
        .background {
            if !store.showInDock, pane == nil {
                SessionKeys(store: store, session: session, mode: modeBinding, terminalAvailable: terminalAvailable)
            }
        }
        .toolbar {
            if pane == nil && store.focusedThread == nil {
                SessionToolbar(
                    store: store,
                    session: session,
                    mode: modeBinding,
                    onUnseat: { confirmUnseat = true }
                )
            }
        }
        .confirmationDialog(
            L("session.unseat_title", SessionPage.shortName(for: session), session.committee ?? ""),
            isPresented: $confirmUnseat
        ) {
            Button(L("session.unseat_confirm"), role: .destructive) {
                Task { _ = await store.unseatSenator(session) }
            }
            Button(L("app.cancel"), role: .cancel) {}
        } message: {
            Text(verbatim: L("session.unseat_message", session.committee ?? ""))
        }
        .onAppear {
            terminalController.setFontScale(store.app.textZoom)
            follow(mode)
        }
        .onChange(of: store.app.textZoom) { _, zoom in
            terminalController.setFontScale(zoom)
        }
        .onChange(of: mode) { _, next in follow(next) }
        .onChange(of: paneFocused) { follow(mode) }
        // The terminal alone is a browse page for the bottom editor: ⌘J
        // summons it, Esc gives the keyboard back to the terminal.
        .onChange(of: mode, initial: true) { _, next in
            if next == .terminal {
                store.input.terminalSession = session.sessionId
            } else if store.input.terminalSession == session.sessionId {
                store.input.terminalSession = nil
            }
        }
        .onChange(of: terminalAvailable) { _, available in
            if !available {
                terminalActivated = false
                terminalController.terminate()
            }
        }
        .onDisappear {
            terminalController.terminate()
            if store.input.terminalSession == session.sessionId { store.input.terminalSession = nil }
        }
    }

    /// The conversation and what waits in it; the window's bottom editor
    /// says things to the session.
    private var conversation: some View {
        let liveWork = store.timeline?.sessionId == session.sessionId && store.timeline?.working == true
        let isWorking = session.status == .working
            || (liveWork && (session.status == .idle || session.status == .unread))
        return VStack(spacing: 0) {
            Group {
                if session.isA2A {
                    // Its threads, each opening over the page.
                    A2AThreadTimeline(store: store, session: session)
                } else {
                    SessionConversation(
                        store: store,
                        session: session,
                        onOpenTerminal: terminalAvailable ? { chosenMode = .terminal } : nil
                    )
                }
            }
            // Reserved fixed-height status slot right above the composer so
            // users see working state without looking up to the title bar,
            // and the timeline never shifts or flickers when turns start/end.
            HStack(spacing: 6) {
                if isWorking {
                    WorkingRing()
                        .frame(width: 12, height: 12)
                    WorkingVerbText(seed: session.sessionId)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                }
                Spacer(minLength: 0)
            }
            .frame(height: 28)
            .frame(maxWidth: UnifiedBottomBar.maxWidth)
            .padding(.horizontal, UnifiedBottomBar.margin(width: contentWidth) + 6)
            .frame(maxWidth: .infinity)
            .accessibilityElement(children: .combine)
            .accessibilityHidden(!isWorking)
            if let hosted = session.hosted, hosted.promptSince != nil {
                // Edge to edge and curve for curve with the input card below.
                PromptBlock(store: store, session: hosted, tinted: true)
                    .frame(maxWidth: UnifiedBottomBar.maxWidth)
                    .padding(.horizontal, UnifiedBottomBar.margin(width: contentWidth))
                    .padding(.bottom, Theme.Space.s)
                    .frame(maxWidth: .infinity)
            }
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            if mode != .terminal, store.place == .session(session.sessionId) {
                UnifiedBottomBar(store: store)
            }
        }
        .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { contentWidth = $0 }
    }

    /// Start the terminal the first time a mode shows it (it then stays
    /// attached while the page is open), and give it the keyboard while it
    /// shows in the focused pane.
    private func follow(_ mode: SessionViewMode) {
        if mode.showsTerminal, usesStreamTerminal, session.hosted != nil {
            // RemoteTerminalPane opens and focuses its own.
            terminalActivated = true
        } else if mode.showsTerminal, let hosted = session.hosted {
            terminalActivated = true
            terminalController.ensureStarted(core: store.core, label: hosted.label, sessionId: session.sessionId,
                                             uploadsFiles: store.app.remoteMachine(of: session) != nil)
            terminalController.setFocused(paneFocused)
        } else {
            terminalController.setFocused(false)
        }
    }
}

/// The session's keys as invisible buttons, for a menu-bar-only Senate,
/// which has no Session menu to carry them.
private struct SessionKeys: View {
    let store: CoreStore
    let session: SessionLine
    @Binding var mode: SessionViewMode
    let terminalAvailable: Bool

    var body: some View {
        ZStack {
            if !session.isA2A {
                SessionModeItems(mode: $mode, enabled: store.state.online && terminalAvailable)
            }
            if let h = session.hosted, store.state.online, !store.isBusy("session:\(h.label)") {
                if h.running {
                    Button(L("session.stop")) { Task { await store.pause(h) } }
                        .keyboardShortcut(SessionShortcut.stop)
                } else {
                    Button(L("session.resume")) { Task { await store.resumeAny(h) } }
                        .keyboardShortcut(SessionShortcut.resume)
                }
            }
            if let label = session.hosted?.label, Mentions.isAlias(label) {
                Button(L("copy.senator_alias")) { Mentions.copyText(label) }
                    .keyboardShortcut(SessionShortcut.copyAlias)
            }
        }
        .opacity(0)
        .frame(width: 0, height: 0)
        .accessibilityHidden(true)
    }
}

/// Stop or Resume, as the hosted session's state allows: pill buttons in
/// the page's header, icons on its toolbar, items in the sidebar's menu.
/// Stop asks for a checkpoint first; Force Stop, which does not wait, is
/// only in menus. Resume picks up a paused session at its checkpoint and
/// restores a stopped one: one verb either way.
struct SessionActions: View {
    enum Style { case buttons, menu, toolbar }

    let store: CoreStore
    let hosted: HostedSession
    let style: Style
    @State private var optionHeld = false

    var body: some View {
        let h = hosted
        if h.running {
            if style == .toolbar {
                let forcing = optionHeld
                Button(role: forcing ? .destructive : nil) {
                    let force = NSEvent.modifierFlags.contains(.option)
                    Task {
                        if force {
                            await store.stop(h)
                        } else {
                            await store.pause(h)
                        }
                    }
                } label: {
                    Label(
                        forcing ? L("session.force_stop") : L("session.stop"),
                        systemImage: forcing ? "xmark.octagon.fill" : "stop.fill"
                    )
                    .foregroundStyle(forcing ? Color.red : Color.primary)
                }
                .help(forcing ? L("session.force_stop_help") : L("session.stop_help"))
                .onModifierKeysChanged(mask: .option) { _, new in
                    optionHeld = new.contains(.option)
                }
            } else {
                action(L("session.stop"), "stop.fill", help: L("session.stop_help")) { await store.pause(h) }
                if style == .menu {
                    action(L("session.force_stop"), "xmark.octagon.fill", help: L("session.force_stop_help"), danger: true) {
                        await store.stop(h)
                    }
                }
            }
        } else {
            action(L("session.resume"), "play.fill", help: L("session.resume_help"), filled: true, decisive: true) {
                await store.resumeAny(h)
            }
        }
    }

    @ViewBuilder
    private func action(
        _ title: String, _ symbol: String, help: String, filled: Bool = false, danger: Bool = false,
        decisive: Bool = false,
        _ run: @escaping () async -> Void
    ) -> some View {
        switch style {
        case .toolbar:
            // Every action is its icon, what it does in the tooltip; the
            // page's one decisive action (Resume) is tinted.
            if decisive {
                Button { Task { await run() } } label: { Label(title, systemImage: symbol) }
                    .buttonStyle(.borderedProminent)
                    .help(help)
            } else {
                Button { Task { await run() } } label: { Label(title, systemImage: symbol) }
                    .help(help)
            }
        case .buttons:
            if danger {
                Button(title, role: .destructive) { Task { await run() } }
                    .buttonStyle(.bordered)
                    .help(help)
            } else if filled {
                Button(title) { Task { await run() } }
                    .buttonStyle(.borderedProminent)
                    .tint(Theme.primaryFill)
                    .help(help)
            } else {
                Button(title) { Task { await run() } }
                    .buttonStyle(.bordered)
                    .help(help)
            }
        case .menu:
            Button(role: danger ? .destructive : nil) { Task { await run() } } label: {
                Label(title, systemImage: symbol)
            }
            .help(help)
        }
    }
}

/// A session's status as one small mark, most urgent first: a prompt waits
/// (attention), a message for it is not getting through (an attention
/// ring), it works (a turning ring), it said something you have not read
/// (accent), idle, paused, stopped.
struct StatusMark: View {
    let status: SessionStatus
    @Environment(\.backgroundProminence) private var backgroundProminence

    var body: some View {
        let onAccent = backgroundProminence == .increased
        Group {
            switch status {
            case .needsYou:
                Circle().fill(onAccent ? Color.white : Theme.attention)
                    .frame(width: 8, height: 8)
                    .padding(2)
                    .overlay { Circle().stroke((onAccent ? Color.white : Theme.attention).opacity(0.35), lineWidth: 2) }
            case .notResponding:
                Circle().stroke(onAccent ? Color.white : Theme.attention, lineWidth: 1.6).frame(width: 8, height: 8)
            case .working:
                WorkingRing()
            case .unread:
                Circle().fill(onAccent ? Color.white : Theme.primary).frame(width: 8, height: 8)
            case .idle:
                Circle().fill((onAccent ? Color.white : Theme.onSurfaceVariant).opacity(0.45)).frame(width: 7, height: 7)
            case .hibernated:
                Image(systemName: "moon.zzz.fill")
                    .font(.system(size: 8, weight: .bold))
                    .foregroundStyle(.secondary)
            case .paused:
                Image(systemName: "pause.fill")
                    .font(.system(size: 8, weight: .bold))
                    .foregroundStyle(.secondary)
            case .stopped:
                Circle().stroke((onAccent ? Color.white : Theme.onSurfaceVariant).opacity(0.6), lineWidth: 1.2).frame(width: 7, height: 7)
            }
        }
        .frame(width: 12, height: 12)
        .accessibilityLabel(status.label)
    }
}

extension SessionStatus {
    var label: String {
        switch self {
        case .needsYou: L("status.needs_you")
        case .notResponding: L("status.not_responding")
        case .working: L("status.working")
        case .unread: L("status.unread")
        case .idle: L("status.idle")
        case .hibernated: L("status.hibernated")
        case .paused: L("status.paused")
        case .stopped: L("status.stopped")
        }
    }

    var tint: Color {
        switch self {
        case .needsYou, .notResponding: Theme.attention
        case .working, .unread: Theme.primary
        case .idle, .hibernated, .paused, .stopped: Theme.onSurfaceVariant
        }
    }
}

/// A quiet ring that turns while a session works (static under Reduce Motion).
private struct WorkingRing: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.backgroundProminence) private var backgroundProminence

    private var strokeColor: Color {
        backgroundProminence == .increased ? .white : Theme.primary
    }

    var body: some View {
        if reduceMotion {
            Circle()
                .trim(from: 0, to: 0.72)
                .stroke(strokeColor, style: StrokeStyle(lineWidth: 1.6, lineCap: .round))
                .frame(width: 9, height: 9)
        } else {
            TimelineView(.animation) { context in
                let angle = (context.date.timeIntervalSinceReferenceDate / 1.1)
                    .truncatingRemainder(dividingBy: 1) * 360
                Circle()
                    .trim(from: 0, to: 0.72)
                    .stroke(strokeColor, style: StrokeStyle(lineWidth: 1.6, lineCap: .round))
                    .frame(width: 9, height: 9)
                    .rotationEffect(.degrees(angle))
            }
        }
    }
}

/// A session's one leading mark: its runtime glyph, carrying its status.
/// Needs you: the glyph in the attention colour with a dot at its corner.
/// Working: the glyph's own frame carries the progress, a segment of its
/// outline travelling round it (WorkingRuntimeMark). Unread: an accent dot
/// at its corner.
/// Idle: the glyph as it is. Paused: dimmed, with a pause badge. Stopped:
/// faint. The names after it line up in one column.
struct SessionMark: View {
    let runtime: String
    let status: SessionStatus
    /// Its square; the glyph inside keeps its 14-in-20 proportion.
    var size: CGFloat = 20
    @Environment(\.backgroundProminence) private var backgroundProminence
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        let glyph = size * 14 / 20
        let onAccent = backgroundProminence == .increased
        let isWorking = status == .working
        // A symbol mark (A2A) has no frame to travel round: it pulses.
        let symbol = RuntimeMark.symbol(runtime) != nil
        ZStack {
            RuntimeMark(runtime: runtime, tint: onAccent ? .white : status.tint, side: glyph)
                .opacity(isWorking && !symbol ? 0 : 1)
                .symbolEffect(.pulse, isActive: isWorking && symbol && !reduceMotion)
                .animation(reduceMotion ? nil : .easeInOut(duration: 0.25), value: status)
            if isWorking && !symbol {
                // Keep the NSViewRepresentable out of SwiftUI's animation
                // transaction; otherwise NSToolbarItem / NSHostingView animates
                // its initial frame from (0, 0) into place (left-to-right slide).
                WorkingRuntimeMark(runtime: runtime, side: glyph)
                    .transaction { $0.animation = nil }
            }
        }
        .opacity(status == .stopped ? 0.4 : (status == .paused || status == .hibernated) ? 0.6 : 1)
        .frame(width: size, height: size)
        .overlay(alignment: .topTrailing) {
            badgeCutout
                .offset(x: 2, y: -1)
                .blendMode(.destinationOut)
        }
        .compositingGroup()
        .overlay(alignment: .topTrailing) {
            badge(onAccent: onAccent)
                .offset(x: 2, y: -1)
                .transition(.scale(scale: 0.6).combined(with: .opacity))
                .animation(reduceMotion ? nil : .easeInOut(duration: 0.25), value: status)
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("\(RuntimeMark.label(runtime)), \(status.label)")
    }

    @ViewBuilder private var badgeCutout: some View {
        switch status {
        case .needsYou, .notResponding, .unread:
            Circle()
                .frame(width: 10, height: 10)
                .frame(width: 7, height: 7)
        case .hibernated, .paused:
            Circle()
                .frame(width: 12, height: 12)
                .frame(width: 9, height: 9)
        case .working, .idle, .stopped:
            EmptyView()
        }
    }

    @ViewBuilder private func badge(onAccent: Bool) -> some View {
        switch status {
        case .needsYou, .notResponding: dot(onAccent ? .white : Theme.attention)
        case .unread: dot(onAccent ? .white : Theme.primary)
        case .hibernated:
            ZStack {
                Circle()
                    .fill(onAccent ? Color.white : Theme.onSurfaceVariant)
                Image(systemName: "moon.fill")
                    .font(.system(size: 5, weight: .black))
                    .blendMode(.destinationOut)
            }
            .compositingGroup()
            .frame(width: 9, height: 9)
        case .paused:
            ZStack {
                Circle()
                    .fill(onAccent ? Color.white : Theme.onSurfaceVariant)
                Image(systemName: "pause.fill")
                    .font(.system(size: 5, weight: .black))
                    .blendMode(.destinationOut)
            }
            .compositingGroup()
            .frame(width: 9, height: 9)
        case .working, .idle, .stopped: EmptyView()
        }
    }

    private func dot(_ color: Color) -> some View {
        Circle().fill(color)
            .frame(width: 7, height: 7)
    }
}

/// The runtime a session runs, as a small glyph in the text's colour
/// (`RuntimeClaude`, `RuntimeCodex`, `RuntimeAgy`, else a terminal); its
/// name is in the tooltip. One asset per runtime, so a real mark can
/// replace a glyph by swapping its file (Assets.xcassets/RUNTIME-ICONS.md).
struct RuntimeMark: View {
    let runtime: String
    var tint: Color = Theme.onSurfaceVariant
    var side: CGFloat = 14

    var body: some View {
        Group {
            if let symbol = Self.symbol(runtime) {
                Image(systemName: symbol)
                    .resizable()
                    .scaledToFit()
                    .fontWeight(.semibold)
                    .padding(side * 0.04)
            } else {
                Image(Self.asset(runtime))
                    .renderingMode(.template)
                    .resizable()
                    .interpolation(.high)
            }
        }
        .frame(width: side, height: side)
        .foregroundStyle(tint)
        .help(Self.label(runtime))
        .accessibilityLabel(Self.label(runtime))
    }

    /// A runtime drawn as an SF Symbol rather than an asset: an A2A agent.
    static func symbol(_ runtime: String) -> String? {
        A2A.isA2A(runtime: runtime) ? A2A.symbol : nil
    }

    /// The runtime's name as shown: `A2A` for an A2A agent, else as it is.
    static func label(_ runtime: String) -> String {
        A2A.isA2A(runtime: runtime) ? L("runtime.a2a") : runtime
    }

    static func asset(_ runtime: String) -> String {
        switch runtime {
        case "claude": "RuntimeClaude"
        case "codex": "RuntimeCodex"
        case "agy": "RuntimeAgy"
        default: "RuntimeTerminal"
        }
    }
}

// MARK: - The conversation

/// The conversation: the window's one web page (`ConversationPage`), shown for
/// this session, filling the full vertical height cleanly.
private struct SessionConversation: View {
    @Bindable var store: CoreStore
    let session: SessionLine
    var onOpenTerminal: (() -> Void)?

    var body: some View {
        let t = store.timeline.flatMap { $0.sessionId == session.sessionId ? $0 : nil }
        VStack(spacing: 0) {
            if let t, !t.loading, !t.available || !session.readable {
                Nothing(
                    text: t.unavailable ?? L("session.unreadable"),
                    hosted: session.hosted,
                    store: store,
                    onOpenTerminal: onOpenTerminal
                )
                .frame(maxWidth: Theme.readingWidth)
                .padding(Theme.Space.xl)
                Spacer()
            } else {
                ConversationPane(store: store, source: .session(session.sessionId))
            }
        }
    }
}

/// Why there is nothing to read, and the way to see it anyway.
struct Nothing: View {
    let text: String
    let hosted: HostedSession?
    let store: CoreStore
    var onOpenTerminal: (() -> Void)? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            Text(verbatim: text)
                .font(Theme.Fonts.text)
                .foregroundStyle(Theme.onSurfaceVariant)
                .fixedSize(horizontal: false, vertical: true)
            if let hosted {
                HStack(spacing: Theme.Space.s) {
                    if let onOpenTerminal {
                        Button(L("sessions.attach"), action: onOpenTerminal)
                            .buttonStyle(.borderedProminent)
                            .tint(Theme.primaryFill)
                    } else {
                        Button(L("sessions.attach")) { store.attach(hosted) }
                            .buttonStyle(.borderedProminent)
                            .tint(Theme.primaryFill)
                    }
                }
            }
        }
        .card()
    }
}

/// Compact session toolbar: mark, short name and inline chips on the
/// leading edge; on the trailing edge the Chat | Terminal segmented
/// control on its own, then lifecycle actions and the ⋯ menu. The menus
/// show the session's keys.
struct SessionToolbar: ToolbarContent {
    let store: CoreStore
    let session: SessionLine
    @Binding var mode: SessionViewMode
    var onUnseat: () -> Void = {}

    var body: some ToolbarContent {
        let s = session
        let liveWork = store.timeline?.sessionId == s.sessionId && store.timeline?.working == true
        let status = liveWork && (s.status == .idle || s.status == .unread) ? SessionStatus.working : s.status
        let unfocused = store.split != nil && store.splitFocused
        ToolbarItem(placement: .navigation) {
            HStack(spacing: Theme.Space.s) {
                SessionMark(runtime: s.runtime, status: status, size: 28)
                VStack(alignment: .leading, spacing: 1) {
                    SenatorName(name: SessionPage.shortName(for: s), id: Mentions.id(s.mention))
                        .font(.headline)
                        .lineLimit(1)
                    HStack(spacing: 4) {
                        if let committee = s.committee {
                            Button {
                                store.place = .committee(committee)
                            } label: {
                                Text(verbatim: committee)
                                    .lineLimit(1)
                            }
                            .buttonStyle(.plain)
                            .help(L("committees.open", committee))
                            Text(verbatim: "·")
                        }
                        if s.chair {
                            Text(L("committees.chair"))
                            Text(verbatim: "·")
                        }
                        if status == .working {
                            WorkingVerbText(seed: s.sessionId)
                                .lineLimit(1)
                        } else {
                            Text(verbatim: status == s.status ? s.statusLabel : status.label)
                                .lineLimit(1)
                        }
                        if s.hosted == nil {
                            Text(verbatim: "·")
                            Text(L("session.yours"))
                        }
                        if let machine = store.app.machineBadge(for: s) {
                            MachinePill(info: machine, compact: true)
                                .padding(.leading, 2)
                        }
                    }
                    .font(.caption)
                    .foregroundStyle(Theme.onSurfaceVariant)
                }
            }
            .opacity(unfocused ? 0.65 : 1)
            .padding(.horizontal, Theme.Space.xs)
        }
        .sharedBackgroundVisibility(.hidden)
        ToolbarSpacer(.flexible)
        if let h = s.hosted, !s.isA2A {
            // Chat | Terminal, a segmented control on its own: the ⌃⌘1–2
            // keys are the Session menu's and the page's. An A2A seat has
            // no terminal: chat only, no switch.
            ToolbarItem(placement: .primaryAction) {
                SessionModePicker(mode: $mode, enabled: store.state.online && h.running)
            }
            ToolbarSpacer(.fixed)
        }
        ToolbarItemGroup(placement: .primaryAction) {
            if let h = s.hosted {
                if store.isBusy("session:\(h.label)") { ProgressView().controlSize(.small) }
                SessionActions(store: store, hosted: h, style: .toolbar)
                    .disabled(store.isBusy("session:\(h.label)") || !store.state.online)
            }
            Menu {
                // Stop / Resume is already on the toolbar beside ⋯ (with
                // Option-click for Force Stop); only non-toolbar actions live here.
                if let h = s.hosted, h.running {
                    let disabled = store.isBusy("session:\(h.label)") || !store.state.online
                    Button(role: .destructive) { Task { await store.stop(h) } } label: {
                        Label(L("session.force_stop"), systemImage: "xmark.octagon.fill")
                    }
                    .help(L("session.force_stop_help"))
                    .disabled(disabled)
                    Divider()
                }
                if let committee = s.committee {
                    let busy = store.isBusy("unseat:\(committee):\(Mentions.id(s.mention))") || !store.state.online
                    Button(role: .destructive) { onUnseat() } label: {
                        Label(L("session.unseat"), systemImage: "person.badge.minus")
                    }
                    .disabled(busy)
                    Divider()
                }
                if let label = s.hosted?.label, Mentions.isAlias(label) {
                    Button { Mentions.copyText(label) } label: {
                        Label(L("copy.senator_alias"), systemImage: "at")
                    }
                    .keyboardShortcut(SessionShortcut.copyAlias)
                }
                Button { Mentions.copyText(Mentions.id(s.mention)) } label: {
                    Label(L("copy.senator_id"), systemImage: "person.text.rectangle")
                }
                Button { Mentions.copyText(s.sessionId) } label: {
                    Label(L("copy.session_id"), systemImage: "doc.on.doc")
                }
            } label: {
                Label(L("thread.more"), systemImage: "ellipsis")
            }
            .menuIndicator(.hidden)
        }
    }
}
