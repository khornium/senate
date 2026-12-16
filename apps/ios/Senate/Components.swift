import SenateCore
import SwiftUI

// The pieces every iOS screen is built from, after the Mac's
// (apps/macos/Senate/Components.swift): a chip, a button, a session's mark
// are the same shape wherever they appear, in the shared Theme's tokens.

/// A small capsule that names a state or a place.
struct Chip: View {
    enum Tone { case neutral, accent, attention, danger, success, agent }

    let text: String
    var tone: Tone = .neutral

    init(_ text: String, tone: Tone = .neutral) {
        self.text = text
        self.tone = tone
    }

    var body: some View {
        Text(verbatim: text)
            .font(Theme.Fonts.chip)
            .lineLimit(1)
            .padding(.horizontal, 7)
            .padding(.vertical, 2)
            .foregroundStyle(foreground)
            .background(background, in: Capsule())
    }

    private var foreground: Color {
        switch tone {
        case .neutral: Theme.onSurfaceVariant
        case .accent: Theme.onPrimaryContainer
        case .attention: Theme.attention
        case .danger: Theme.danger
        case .success: Theme.success
        case .agent: Theme.agent
        }
    }

    private var background: Color {
        switch tone {
        case .neutral: Theme.containerHigh
        case .accent: Theme.primaryContainer
        case .attention: Theme.attentionContainer
        case .danger: Theme.dangerContainer
        case .success: Theme.successContainer
        case .agent: Theme.agent.opacity(0.14)
        }
    }
}

/// The app's buttons: capsules. One `filled` button at most in a view; the
/// rest `tonal`; what refuses or closes `danger`; `glass` floats over the
/// conversation (the pills above the composer).
struct PillButtonStyle: ButtonStyle {
    enum Kind { case filled, tonal, danger, success, glass }

    var kind: Kind = .tonal
    @Environment(\.isEnabled) private var enabled
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    func makeBody(configuration: Configuration) -> some View {
        let label = configuration.label
            .font(Theme.Fonts.label)
            .lineLimit(1)
            .padding(.horizontal, 14)
            .frame(minHeight: 34)
            .foregroundStyle(foreground)
            .contentShape(Capsule())
            .opacity(enabled ? (configuration.isPressed ? 0.7 : 1) : 0.45)
        if kind == .glass, !reduceTransparency {
            label.glassEffect(.regular.interactive(), in: .capsule)
        } else {
            label.background(background, in: Capsule())
        }
    }

    private var foreground: Color {
        switch kind {
        case .filled: Theme.onPrimary
        case .tonal, .glass: Theme.onSurface
        case .danger: Theme.danger
        case .success: Theme.success
        }
    }

    private var background: Color {
        switch kind {
        case .filled: Theme.primary
        case .tonal, .danger, .success: Theme.containerHigh
        case .glass: Theme.bright
        }
    }
}

extension ButtonStyle where Self == PillButtonStyle {
    static var pill: PillButtonStyle { PillButtonStyle() }
    static func pill(_ kind: PillButtonStyle.Kind) -> PillButtonStyle { PillButtonStyle(kind: kind) }
}

extension View {
    /// Set apart as one object on the surface.
    func card(padding: CGFloat = Theme.Space.l) -> some View {
        self
            .padding(padding)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Theme.container, in: RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous))
    }

    /// Floats over the conversation: Liquid Glass, or (Reduce Transparency)
    /// the bright surface with a hairline.
    func floatingGlass<S: InsettableShape>(in shape: S) -> some View {
        modifier(FloatingGlass(shape: shape))
    }
}

private struct FloatingGlass<S: InsettableShape>: ViewModifier {
    let shape: S
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    func body(content: Content) -> some View {
        if reduceTransparency {
            content
                .background(Theme.bright, in: shape)
                .overlay { shape.strokeBorder(Theme.outline, lineWidth: 0.5) }
        } else {
            content.glassEffect(.regular, in: shape)
        }
    }
}

// MARK: - Status

extension SessionStatus {
    /// What the status means, in its colour: attention when it waits on
    /// you, danger when it does not answer, success while it works, the
    /// accent when unread, quiet otherwise.
    var tint: Color {
        switch self {
        case .needsYou: Theme.attention
        case .notResponding: Theme.danger
        case .working: Theme.success
        case .unread: Theme.primary
        case .idle, .hibernated, .paused, .stopped: Theme.onSurfaceVariant
        }
    }

    var label: String {
        switch self {
        case .needsYou: String(localized: "Needs you")
        case .notResponding: String(localized: "Not responding")
        case .working: String(localized: "Working")
        case .unread: String(localized: "Unread")
        case .idle: String(localized: "Idle")
        case .hibernated: String(localized: "Hibernated")
        case .paused: String(localized: "Paused")
        case .stopped: String(localized: "Stopped")
        }
    }
}

/// A session's status as a small dot (lists that only need the colour).
struct StatusDot: View {
    let status: SessionStatus
    var size: CGFloat = 8

    var body: some View {
        Circle()
            .fill(status.tint)
            .opacity(status == .stopped ? 0.5 : 1)
            .frame(width: size, height: size)
            .accessibilityLabel(status.label)
    }
}

/// A quiet ring that turns while a session works (static under Reduce Motion).
struct WorkingRing: View {
    var size: CGFloat = 10
    var tint: Color = Theme.primary
    var lineWidth: CGFloat = 1.6
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        if reduceMotion {
            ring(angle: 0)
        } else {
            TimelineView(.animation) { context in
                ring(angle: (context.date.timeIntervalSinceReferenceDate / 1.1).truncatingRemainder(dividingBy: 1) * 360)
            }
        }
    }

    private func ring(angle: Double) -> some View {
        Circle()
            .trim(from: 0, to: 0.72)
            .stroke(tint, style: StrokeStyle(lineWidth: lineWidth, lineCap: .round))
            .frame(width: size, height: size)
            .rotationEffect(.degrees(angle))
            .accessibilityHidden(true)
    }
}

/// A runtime as a glyph: Claude, Codex, Antigravity, an A2A agent, any
/// other terminal.
enum RuntimeGlyph {
    static func symbol(_ runtime: String) -> String {
        switch runtime.lowercased() {
        case "claude": "asterisk"
        case "codex": "chevron.left.forwardslash.chevron.right"
        case "agy", "antigravity", "gemini": "atom"
        case "acp": "point.3.filled.connected.trianglepath.dotted"
        case A2A.runtime: A2A.symbol
        default: "apple.terminal"
        }
    }

    static func label(_ runtime: String) -> String {
        switch runtime.lowercased() {
        case "claude": "Claude Code"
        case "codex": "Codex"
        case "agy", "antigravity": "Antigravity"
        case A2A.runtime: "A2A"
        default: runtime
        }
    }
}

/// A session's one leading mark: its runtime glyph in a soft square,
/// carrying its status. Needs you / not responding / unread: a dot at the
/// corner; working: the ring turning round it; paused: dimmed with a pause
/// badge; stopped: faint.
struct SessionMark: View {
    let runtime: String
    let status: SessionStatus
    var size: CGFloat = 22

    var body: some View {
        ZStack {
            RoundedRectangle(cornerRadius: size * 0.3, style: .continuous)
                .fill(status == .working ? Theme.successContainer : Theme.containerHigh)
            Image(systemName: RuntimeGlyph.symbol(runtime))
                .font(.system(size: size * 0.48, weight: .semibold))
                .foregroundStyle(status == .working ? Theme.success : status == .needsYou ? Theme.attention : Theme.onSurfaceVariant)
            if status == .working {
                WorkingRing(size: size + 4, tint: Theme.success, lineWidth: 1.4)
            }
        }
        .frame(width: size, height: size)
        .opacity(status == .stopped ? 0.45 : (status == .paused || status == .hibernated) ? 0.65 : 1)
        .overlay(alignment: .topTrailing) { badge.offset(x: 3, y: -3) }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("\(RuntimeGlyph.label(runtime)), \(status.label)")
    }

    @ViewBuilder private var badge: some View {
        switch status {
        case .needsYou, .notResponding, .unread:
            Circle()
                .fill(status.tint)
                .frame(width: 8, height: 8)
                .overlay { Circle().strokeBorder(Theme.surface, lineWidth: 1.5) }
        case .hibernated:
            Image(systemName: "moon.circle.fill")
                .font(.system(size: 10, weight: .bold))
                .foregroundStyle(Theme.onSurfaceVariant, Theme.surface)
        case .paused:
            Image(systemName: "pause.circle.fill")
                .font(.system(size: 10, weight: .bold))
                .foregroundStyle(Theme.onSurfaceVariant, Theme.surface)
        case .working, .idle, .stopped:
            EmptyView()
        }
    }
}

/// The Senate-themed working verbs the TUI and the Mac show
/// (`Deliberating…`, `审议中…`), from the core. The step counts 15-second
/// periods of the clock, so a view drawn again keeps its verb.
enum WorkingVerb {
    static let period: TimeInterval = 15

    static func step(at date: Date) -> UInt64 {
        UInt64(max(date.timeIntervalSinceReferenceDate, 0) / period)
    }

    static var locale: String {
        let language = Locale.preferredLanguages.first ?? "en"
        return language.hasPrefix("zh") ? "zh" : "en"
    }

    static func text(seed: String, at date: Date = .now) -> String {
        workingVerb(seed: seed, step: step(at: date), locale: locale)
    }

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

// MARK: - A2A seats

/// A seat whose senator is a remote agent reached over the A2A protocol
/// (`runtime == "a2a"`): no terminal runs for it here, so its page is the
/// threads it is in (as on the Mac, `A2ASeat.swift`).
nonisolated enum A2A {
    static let runtime = "a2a"
    static let symbol = "point.3.connected.trianglepath.dotted"

    static func isA2A(runtime: String) -> Bool {
        runtime.lowercased() == Self.runtime
    }

    /// A participant as threads name it (`[senator::x]`, `senator::x`,
    /// `x`): its bare id.
    static func bare(_ participant: String) -> String {
        var s = participant.trimmingCharacters(in: .whitespaces)
        if s.hasPrefix("["), s.hasSuffix("]") { s = String(s.dropFirst().dropLast()) }
        if s.hasPrefix("senator::") { s = String(s.dropFirst("senator::".count)) }
        return s
    }

    /// What a seat answers to in a thread: its senator id, its alias label
    /// and its name.
    static func names(mention: String, displayName: String, label: String?) -> Set<String> {
        var names: Set<String> = [bare(mention), displayName]
        if let label { names.insert(label) }
        return names.filter { !$0.isEmpty }
    }

    static func names(of session: SessionLine) -> Set<String> {
        names(mention: session.mention, displayName: session.displayName, label: session.hosted?.label)
    }

    /// Whether the seat opened the thread, is addressed in it, or owns it.
    static func involves(_ thread: CommitteeThread, names: Set<String>) -> Bool {
        ([thread.opener] + thread.addressees + [thread.owner, thread.waitsOn].compactMap { $0 })
            .contains { names.contains(bare($0)) }
    }

    /// The seat's threads on its committee, the latest activity first.
    static func threads(for session: SessionLine, in threads: [CommitteeThread]) -> [CommitteeThread] {
        let names = names(of: session)
        return threads.filter { $0.committee == session.committee && involves($0, names: names) }
            .sorted { $0.lastSeq > $1.lastSeq }
    }
}

extension SessionLine {
    /// The senator is an A2A agent: no terminal, chat only.
    nonisolated var isA2A: Bool { A2A.isA2A(runtime: runtime) }

    /// It has a terminal to show here: hosted, running, and not an A2A seat.
    nonisolated var terminalAvailable: Bool { hosted?.running == true && !isA2A }
}

/// The filter menu's symbol: filled while it narrows the list.
enum FilterSymbol {
    static func name(active: Bool) -> String {
        active ? "line.3.horizontal.decrease.circle.fill" : "line.3.horizontal.decrease.circle"
    }
}

extension View {
    /// Run this view under what sits at the bottom (a `safeAreaInset` dock,
    /// the home indicator, the keyboard) and read how tall that is, for the
    /// view to keep clear itself: a conversation pads its own foot so its
    /// last row and its scroll to the bottom stop above the composer.
    ///
    /// The measure is taken outside `ignoresSafeArea`: inside it, a view's
    /// geometry reports no insets (the view has given them up); outside,
    /// the frame still respects them and reports all that sits below.
    func underBottomBars(_ inset: Binding<CGFloat>) -> some View {
        ignoresSafeArea(.all, edges: .bottom)
            .onGeometryChange(for: CGFloat.self) { $0.safeAreaInsets.bottom } action: { inset.wrappedValue = $0 }
    }
}
