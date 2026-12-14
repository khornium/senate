import AppKit
import SenateCore
import SwiftUI
import UniformTypeIdentifiers

// MARK: - The model

/// Which half of the window's content a split pane takes.
enum SplitSide: String, Equatable {
    case leading, trailing
}

/// A second senator beside the window's main pane, as Xcode's editors sit
/// side by side: a session's page of its own, over a store of its own
/// (its stack, its conversation page, its timeline watch, its composer)
/// on the window's one app model. Two panes on the same session share the
/// core's one watch (`TimelineWatches`); their terminals hand the keyboard
/// over as the focus moves.
@Observable
final class SplitPane {
    /// The pane's own store, whose split host is the window's.
    let store: CoreStore
    /// The half it takes; the main pane has the other.
    var side: SplitSide
    /// Its own Chat | Terminal, apart from the main pane's.
    var mode: SessionViewMode = .chat

    init(store: CoreStore, side: SplitSide) {
        self.store = store
        self.side = side
    }

    /// The session it shows.
    var sessionId: String? {
        if case let .session(id) = store.place { id } else { nil }
    }
}

extension CoreStore {
    /// The pane the window's focus is in: the split pane's store while it
    /// has it, else this one. The Session menu and the inspector act on it.
    var activePane: CoreStore {
        if splitFocused, let split { split.store } else { self }
    }

    /// Show `sessionId` in a split pane on `side` of the main one; with
    /// one open already, that pane shows it instead. The split pane takes
    /// the focus.
    func openSplit(_ sessionId: String, side: SplitSide = .trailing) {
        if let split {
            split.store.select(.session(sessionId))
        } else {
            let pane = CoreStore(app: app, place: .session(sessionId))
            pane.splitHost = self
            split = SplitPane(store: pane, side: side)
        }
        splitFocused = true
    }

    /// A senator dropped on the `side` half of the content: unsplit, a
    /// split pane opens there; split, the pane on that half shows it.
    func dropSession(_ sessionId: String, on side: SplitSide) {
        guard let split else {
            openSplit(sessionId, side: side)
            return
        }
        if side == split.side {
            split.store.select(.session(sessionId))
            splitFocused = true
        } else {
            select(.session(sessionId))
            splitFocused = false
        }
    }

    /// Close the split pane: its store stops following its session, lets
    /// go of its web view and leaves the app; the main pane fills the
    /// window again.
    func closeSplit() {
        guard let split else { return }
        self.split = nil
        splitFocused = false
        split.store.close()
    }
}

// MARK: - Dragging a senator

extension UTType {
    /// A session dragged from the sidebar onto the window's content.
    /// Declared in the app's Info.plist (project.yml).
    nonisolated static let senateSession = UTType(exportedAs: "ai.elata.senate.macos.session")
}

/// What a sidebar row carries when dragged: the session, and its name for
/// the drop zone's caption. Only Senate reads it (a type of its own), so a
/// text field or the conversation page never takes it.
nonisolated struct SessionDragPayload: Codable, Transferable, Equatable {
    let sessionId: String
    let name: String

    static var transferRepresentation: some TransferRepresentation {
        CodableRepresentation(contentType: .senateSession)
    }
}

// MARK: - Layout

/// Where the main pane, the split pane and the divider between them go:
/// the main pane full size while unsplit; split, the two share the width
/// either side of a hairline, each at least a quarter of it.
struct SplitPaneLayout: Layout {
    /// The split pane's half; nil unsplit.
    var side: SplitSide?
    /// The leading pane's share of the width.
    var fraction: Double

    static let fractionKey = "splitPaneFraction"
    static let minFraction = 0.25
    static let maxFraction = 0.75
    /// Minimum usable width for each pane when split.
    static let minPaneWidth: CGFloat = 280
    /// Minimum total content width required to open a split pane.
    static let minSplitWidth: CGFloat = minPaneWidth * 2
    /// The hairline between the panes.
    static let divider: CGFloat = 1
    /// The divider's grab area, centred on it.
    static let handleWidth: CGFloat = 8

    struct Frames: Equatable {
        var main: CGRect
        var pane: CGRect?
        /// The divider's centre line.
        var dividerX: CGFloat?
    }

    static func clamp(_ fraction: Double) -> Double {
        min(max(fraction, minFraction), maxFraction)
    }

    /// Clamps `fraction` to both `[minFraction, maxFraction]` and `minPaneWidth`
    /// on each side; below `2 * minPaneWidth` it pins to `0.5` so neither pane
    /// collapses to an unusable sliver.
    static func clamp(_ fraction: Double, in width: CGFloat) -> Double {
        let base = clamp(fraction)
        let shared = max(width - divider, 0)
        guard shared > 0 else { return 0.5 }
        let floor = Double(minPaneWidth / shared)
        if floor >= 0.5 { return 0.5 }
        let low = max(minFraction, floor)
        let high = min(maxFraction, 1 - floor)
        return min(max(base, low), high)
    }

    static func frames(size: CGSize, side: SplitSide?, fraction: Double) -> Frames {
        guard let side else { return Frames(main: CGRect(origin: .zero, size: size)) }
        let shared = max(size.width - divider, 0)
        let leadingWidth = (shared * clamp(fraction, in: size.width)).rounded()
        let leading = CGRect(x: 0, y: 0, width: leadingWidth, height: size.height)
        let trailing = CGRect(x: leadingWidth + divider, y: 0, width: shared - leadingWidth, height: size.height)
        return Frames(
            main: side == .leading ? trailing : leading,
            pane: side == .leading ? leading : trailing,
            dividerX: leadingWidth + divider / 2
        )
    }

    /// The half a point over the content is on: either side of the
    /// divider while split, of the middle while not.
    static func side(at x: CGFloat, size: CGSize, split: SplitSide?, fraction: Double) -> SplitSide {
        let middle = frames(size: size, side: split, fraction: fraction).dividerX ?? size.width / 2
        return x < middle ? .leading : .trailing
    }

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        proposal.replacingUnspecifiedDimensions()
    }

    /// Its subviews in order: the main pane, then (split) the split pane
    /// and the divider.
    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        let frames = Self.frames(size: bounds.size, side: side, fraction: fraction)
        func place(_ index: Int, _ rect: CGRect) {
            guard subviews.indices.contains(index) else { return }
            subviews[index].place(
                at: CGPoint(x: bounds.minX + rect.minX, y: bounds.minY + rect.minY),
                proposal: ProposedViewSize(rect.size)
            )
        }
        place(0, frames.main)
        if let pane = frames.pane { place(1, pane) }
        if let x = frames.dividerX {
            place(2, CGRect(x: x - Self.handleWidth / 2, y: 0, width: Self.handleWidth, height: bounds.height))
        }
    }
}

// MARK: - The window's content, split

extension EnvironmentValues {
    /// Whether the pane a view is in has the window's focus: always while
    /// the window is unsplit. Only the focused pane's terminal takes the
    /// keyboard, and only its page answers ⌘F.
    @Entry var paneFocused = true
}

/// The window's content: its main pane, and beside it a split pane while
/// one is open. A senator dragged from the sidebar shows where it would
/// open; a click in either pane gives it the focus.
struct SplitDetail<Main: View>: View {
    @Bindable var store: CoreStore
    @ViewBuilder var main: Main

    /// The leading pane's share, remembered; while the divider is dragged,
    /// the share it is at, written when it is let go.
    @AppStorage(SplitPaneLayout.fractionKey) private var fraction = 0.5
    @State private var dragFraction: Double?
    @State private var drop = SplitDropState()
    @State private var size: CGSize = .zero
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    var body: some View {
        let split = store.split
        let fraction = dragFraction ?? fraction
        let blurRadius: CGFloat = reduceTransparency ? 0 : 14
        let blurAnimation: Animation? = (reduceMotion || reduceTransparency) ? nil : .easeOut(duration: 0.2)
        // One tree split or not: the main pane (its stack, its terminal)
        // is never made again when a pane opens or closes.
        SplitPaneLayout(side: split?.side, fraction: fraction) {
            // Each pane's focused thread over that pane alone.
            main
                .blur(radius: store.focusedThread != nil ? blurRadius : 0)
                .animation(blurAnimation, value: store.focusedThread != nil)
                .overlay { ThreadFocusLayer(store: store, inToolbar: true) }
                .environment(\.paneFocused, split == nil || !store.splitFocused)
                .background {
                    PaneClickReader { if store.split != nil { store.splitFocused = false } }
                }
            if let split {
                SplitPaneView(pane: split)
                    .blur(radius: split.store.focusedThread != nil ? blurRadius : 0)
                    .animation(blurAnimation, value: split.store.focusedThread != nil)
                    .overlay { ThreadFocusLayer(store: split.store, inToolbar: false) }
                    .environment(\.paneFocused, store.splitFocused)
                    .background { PaneClickReader { store.splitFocused = true } }
                    .id(ObjectIdentifier(split))
                ZStack {
                    Rectangle().fill(Theme.outline).frame(width: SplitPaneLayout.divider)
                    SplitHandle(width: size.width, fraction: fraction) { next, done in
                        if done {
                            self.fraction = next
                            dragFraction = nil
                        } else {
                            dragFraction = next
                        }
                    }
                }
            }
        }
        .onGeometryChange(for: CGSize.self) { $0.size } action: { next in
            size = next
            store.detailWidth = next.width
        }
        .overlay {
            if let side = drop.side {
                SplitDropZone(
                    frame: dropFrame(side, split: split, fraction: fraction),
                    caption: caption(side, split: split)
                )
            }
        }
        .onDrop(of: [.senateSession], delegate: SplitDropDelegate(
            store: store,
            drop: drop,
            canSplit: { store.split != nil || size.width == 0 || size.width >= SplitPaneLayout.minSplitWidth },
            sideAt: { x in SplitPaneLayout.side(at: x, size: size, split: store.split?.side, fraction: fraction) }
        ))
        .animation(reduceMotion ? nil : .snappy(duration: 0.2), value: drop.side)
    }

    /// The half the drop would fill: a new pane's half, or the pane
    /// already there.
    private func dropFrame(_ side: SplitSide, split: SplitPane?, fraction: Double) -> CGRect {
        if let split {
            let frames = SplitPaneLayout.frames(size: size, side: split.side, fraction: fraction)
            return (side == split.side ? frames.pane : frames.main) ?? frames.main
        }
        let half = (size.width / 2).rounded()
        return side == .leading
            ? CGRect(x: 0, y: 0, width: half, height: size.height)
            : CGRect(x: half, y: 0, width: size.width - half, height: size.height)
    }

    private func caption(_ side: SplitSide, split: SplitPane?) -> String {
        let name = drop.name ?? ""
        let text = if split != nil {
            L("split.drop_replace", name)
        } else {
            side == .leading ? L("split.drop_leading", name) : L("split.drop_trailing", name)
        }
        // Before the name is read from the drag: the verb alone.
        return text.trimmingCharacters(in: CharacterSet(charactersIn: " ·"))
    }
}

/// The drop under way: the half it is over and the senator's name, once
/// read from the drag.
@Observable
final class SplitDropState {
    var side: SplitSide?
    var name: String?
}

/// A senator dragged over the window's content: which half it is over, and
/// on the drop, that half shows it.
struct SplitDropDelegate: DropDelegate {
    let store: CoreStore
    let drop: SplitDropState
    let canSplit: () -> Bool
    let sideAt: (CGFloat) -> SplitSide

    func validateDrop(info: DropInfo) -> Bool {
        canSplit() && info.hasItemsConforming(to: [.senateSession])
    }

    func dropEntered(info: DropInfo) {
        drop.side = sideAt(info.location.x)
        drop.name = nil
        guard let provider = info.itemProviders(for: [.senateSession]).first else { return }
        let drop = drop
        _ = provider.loadTransferable(type: SessionDragPayload.self) { result in
            guard case let .success(payload) = result else { return }
            Task { @MainActor in
                if drop.side != nil { drop.name = payload.name }
            }
        }
    }

    func dropUpdated(info: DropInfo) -> DropProposal? {
        drop.side = sideAt(info.location.x)
        return DropProposal(operation: .copy)
    }

    func dropExited(info: DropInfo) {
        drop.side = nil
        drop.name = nil
    }

    func performDrop(info: DropInfo) -> Bool {
        let side = sideAt(info.location.x)
        drop.side = nil
        drop.name = nil
        guard let provider = info.itemProviders(for: [.senateSession]).first else { return false }
        let store = store
        _ = provider.loadTransferable(type: SessionDragPayload.self) { result in
            guard case let .success(payload) = result else { return }
            Task { @MainActor in store.dropSession(payload.sessionId, on: side) }
        }
        return true
    }
}

/// Where a dragged senator would open: the half tinted, framed in the
/// accent, with a caption on material.
private struct SplitDropZone: View {
    let frame: CGRect
    let caption: String
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    var body: some View {
        ZStack {
            RoundedRectangle(cornerRadius: Theme.Radius.card)
                .fill(Color.accentColor.opacity(reduceTransparency ? 0.16 : 0.10))
            RoundedRectangle(cornerRadius: Theme.Radius.card)
                .strokeBorder(Color.accentColor.opacity(0.55), lineWidth: 2)
            Text(verbatim: caption)
                .font(.callout.weight(.medium))
                .lineLimit(1)
                .padding(.horizontal, Theme.Space.m)
                .padding(.vertical, Theme.Space.s)
                .background {
                    if reduceTransparency {
                        Capsule().fill(Theme.bright)
                            .overlay { Capsule().strokeBorder(Theme.outline, lineWidth: 0.5) }
                    } else {
                        Capsule().fill(.regularMaterial)
                    }
                }
        }
        .padding(Theme.Space.s)
        .frame(width: frame.width, height: frame.height)
        .position(x: frame.midX, y: frame.midY)
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}

/// The handle on the divider between the panes: drag it to share the
/// width.
struct SplitHandle: View {
    let width: CGFloat
    let fraction: Double
    let changed: (Double, Bool) -> Void
    @State private var start: Double?
    @State private var hovered = false

    var body: some View {
        Capsule()
            .fill(hovered || start != nil ? Theme.onSurfaceVariant.opacity(0.5) : Color.clear)
            .frame(width: 3, height: 36)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .contentShape(Rectangle())
            .onHover { hovered = $0 }
            .pointerStyle(.columnResize)
            .gesture(
                DragGesture(minimumDistance: 1, coordinateSpace: .global)
                    .onChanged { drag in
                        let from = start ?? fraction
                        if start == nil { start = from }
                        changed(SplitPaneLayout.clamp(from + drag.translation.width / max(width, 1), in: width), false)
                    }
                    .onEnded { drag in
                        let from = start ?? fraction
                        start = nil
                        changed(SplitPaneLayout.clamp(from + drag.translation.width / max(width, 1), in: width), true)
                    }
            )
            .accessibilityElement()
            .accessibilityLabel(L("session.split_handle"))
            .accessibilityValue(Text(verbatim: "\(Int((fraction * 100).rounded()))%"))
            .accessibilityAdjustableAction { direction in
                switch direction {
                case .increment: changed(SplitPaneLayout.clamp(fraction + 0.05, in: width), true)
                case .decrement: changed(SplitPaneLayout.clamp(fraction - 0.05, in: width), true)
                @unknown default: break
                }
            }
    }
}

/// Tells of a click anywhere in the view it is behind, whatever takes the
/// click (a terminal's or web page's own view among them): how a pane
/// takes the focus.
private struct PaneClickReader: NSViewRepresentable {
    let clicked: () -> Void

    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        context.coordinator.view = view
        context.coordinator.monitor = NSEvent.addLocalMonitorForEvents(matching: [.leftMouseDown, .rightMouseDown]) {
            [weak coordinator = context.coordinator] event in
            MainActor.assumeIsolated { coordinator?.handle(event) }
            return event
        }
        return view
    }

    func updateNSView(_ nsView: NSView, context: Context) {
        context.coordinator.clicked = clicked
    }

    static func dismantleNSView(_ nsView: NSView, coordinator: Coordinator) {
        if let monitor = coordinator.monitor { NSEvent.removeMonitor(monitor) }
        coordinator.monitor = nil
    }

    func makeCoordinator() -> Coordinator { Coordinator(clicked: clicked) }

    final class Coordinator {
        var clicked: () -> Void
        weak var view: NSView?
        var monitor: Any?

        init(clicked: @escaping () -> Void) { self.clicked = clicked }

        func handle(_ event: NSEvent) {
            guard let view, let window = view.window, event.window === window else { return }
            if view.bounds.contains(view.convert(event.locationInWindow, from: nil)) { clicked() }
        }
    }
}

// MARK: - The split pane

/// The split pane: its session's page, a compact header in place of the
/// window's toolbar; a session gone leaves a note and the way to close.
private struct SplitPaneView: View {
    let pane: SplitPane

    var body: some View {
        let store = pane.store
        Group {
            if let id = pane.sessionId, let session = store.session(id) {
                SessionPage(store: store, session: session, pane: pane)
            } else {
                VStack(spacing: Theme.Space.m) {
                    Text(L("session.gone"))
                        .font(Theme.Fonts.text)
                        .foregroundStyle(Theme.onSurfaceVariant)
                    Button(L("split.close")) { store.splitHost?.closeSplit() }
                        .buttonStyle(.bordered)
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Theme.surface.ignoresSafeArea())
        .overlay(alignment: .top) {
            if let toast = store.toast {
                AppToastView(toast: toast) {
                    if store.toast?.id == toast.id { store.dismissToast() }
                }
                .id(toast.id)
                .frame(maxWidth: 420)
                .padding(.horizontal, Theme.Space.m)
                .padding(.top, Theme.Space.s)
            }
        }
    }
}

/// A split pane's header: the senator's mark, name, committee and state,
/// its own Chat | Terminal, and close. Quiet while the other pane has the
/// focus.
struct SplitPaneHeader: View {
    let store: CoreStore
    let session: SessionLine
    let pane: SplitPane
    @Binding var mode: SessionViewMode
    @Environment(\.paneFocused) private var focused

    var body: some View {
        let s = session
        let liveWork = store.timeline?.sessionId == s.sessionId && store.timeline?.working == true
        let status = liveWork && (s.status == .idle || s.status == .unread) ? SessionStatus.working : s.status
        HStack(spacing: Theme.Space.s) {
            SessionMark(runtime: s.runtime, status: status, size: 20)
            VStack(alignment: .leading, spacing: 0) {
                Text(verbatim: SessionPage.shortName(for: s))
                    .font(.subheadline.weight(.semibold))
                    .lineLimit(1)
                HStack(spacing: 4) {
                    if let committee = s.committee {
                        Button {
                            // A split pane opens other pages in the main one.
                            store.place = .committee(committee)
                        } label: {
                            Text(verbatim: committee).lineLimit(1)
                        }
                        .buttonStyle(.plain)
                        .help(L("committees.open", committee))
                        Text(verbatim: "·")
                    }
                    Text(verbatim: status == s.status ? s.statusLabel : status.label)
                        .lineLimit(1)
                    if let machine = store.app.machineBadge(for: s) {
                        MachinePill(info: machine, compact: true)
                            .padding(.leading, 2)
                    }
                }
                .font(.caption)
                .foregroundStyle(Theme.onSurfaceVariant)
            }
            .opacity(focused ? 1 : 0.65)
            Spacer(minLength: Theme.Space.s)
            if let h = s.hosted, !s.isA2A {
                SessionModePicker(mode: $mode, enabled: store.state.online && h.running)
                    .controlSize(.small)
            }
            Button {
                store.splitHost?.closeSplit()
            } label: {
                Image(systemName: "xmark")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .frame(width: 22, height: 22)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.borderless)
            .help(L("split.close"))
            .accessibilityLabel(L("split.close"))
        }
        .padding(.horizontal, Theme.Space.m)
        .padding(.vertical, 6)
        .background(.bar)
        .overlay(alignment: .bottom) {
            Rectangle().fill(Theme.outline).frame(height: 0.5)
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("split-pane-header")
    }
}
