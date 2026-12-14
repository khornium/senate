import SenateCore
import SwiftUI

// What reads a conversation besides scrolling: Find (⌘F) on the page, the
// turn scrubber along its trailing edge, and an A2A seat's threads in
// place of a transcript (after the Mac's TurnScrubber.swift and
// A2ASeat.swift).

// MARK: - Find

/// A glass capsule over the page: the words, how many matches and which
/// one, previous / next, close.
struct FindBar: View {
    let find: PageFind
    let search: (String, Bool, Bool) -> Void
    let close: () -> Void
    @State private var query = ""
    @FocusState private var focused: Bool

    var body: some View {
        HStack(spacing: 6) {
            Image(systemName: "magnifyingglass")
                .foregroundStyle(Theme.onSurfaceVariant)
            TextField(String(localized: "Find in conversation"), text: $query)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .submitLabel(.search)
                .focused($focused)
                .onSubmit { search(query, true, true) }
                .frame(minWidth: 120)
                .accessibilityIdentifier("find-field")
            if !query.isEmpty {
                Text(find.count == 0 ? String(localized: "No matches") : "\(find.index)/\(find.count)")
                    .font(Theme.Fonts.meta.monospacedDigit())
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .lineLimit(1)
                    .fixedSize()
            }
            Button { search(query, false, true) } label: { Image(systemName: "chevron.up") }
                .disabled(find.count == 0)
                .accessibilityLabel(String(localized: "Previous match"))
            Button { search(query, true, true) } label: { Image(systemName: "chevron.down") }
                .disabled(find.count == 0)
                .keyboardShortcut("g", modifiers: .command)
                .accessibilityLabel(String(localized: "Next match"))
            Button(action: close) { Image(systemName: "xmark.circle.fill").foregroundStyle(Theme.onSurfaceVariant) }
                .keyboardShortcut(.escape, modifiers: [])
                .accessibilityLabel(String(localized: "Close"))
        }
        .buttonStyle(.plain)
        .font(.body)
        .padding(.horizontal, 14)
        .frame(height: 44)
        .frame(maxWidth: 460)
        .floatingGlass(in: Capsule())
        .onChange(of: query) { search(query, true, false) }
        .onChange(of: find.focus, initial: true) { focused = true }
        .accessibilityIdentifier("find-bar")
    }
}

// MARK: - Turn scrubber

/// Geometry of the turn rail: ticks along the trailing edge, evenly
/// spread, first and last kept (the Mac's `TurnScrubberLayout`).
nonisolated enum TurnRail {
    static let pitch: CGFloat = 12
    static let densePitch: CGFloat = 7
    static let maxSlots = 60

    /// Ticks drawn for `count` turns in a rail `height` tall; 0 hides it.
    static func slotCount(count: Int, height: CGFloat) -> Int {
        let slots = min(count, maxSlots, Int((max(0, height) / densePitch).rounded(.down)))
        return slots >= 2 ? slots : 0
    }

    /// Which turns the ticks stand for.
    static func sampledIndices(count: Int, height: CGFloat) -> [Int] {
        let slots = slotCount(count: count, height: height)
        guard slots >= 2 else { return [] }
        return (0..<slots).map { slot in
            Int((Double(slot) * Double(count - 1) / Double(slots - 1)).rounded())
        }
    }

    /// The tick nearest to turn `index` of `count`.
    static func slot(of index: Int, count: Int, slots: Int) -> Int {
        guard count > 1, slots > 1 else { return 0 }
        let clamped = min(max(index, 0), count - 1)
        return Int((Double(clamped) * Double(slots - 1) / Double(count - 1)).rounded())
    }

    /// The slot under `y` in a rail `height` tall.
    static func index(at y: CGFloat, height: CGFloat, count: Int) -> Int? {
        guard height > 0, count > 0 else { return nil }
        let fraction = min(max(y / height, 0), 1)
        return min(Int(fraction * CGFloat(count)), count - 1)
    }
}

/// The turns of a conversation as ticks on its trailing edge: the one being
/// read in the accent; drag along them to see each prompt, let go to jump.
struct TurnScrubber: View {
    let markers: [TurnMarker]
    let activeID: UInt64?
    let jump: (UInt64) -> Void
    @GestureState private var dragY: CGFloat?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        GeometryReader { geometry in
            let height = geometry.size.height
            let sampled = TurnRail.sampledIndices(count: markers.count, height: height)
            if sampled.count >= 2 {
                let spacing = min(TurnRail.pitch, height / CGFloat(sampled.count))
                let railHeight = spacing * CGFloat(sampled.count)
                let top = (height - railHeight) / 2
                let pointer = dragY.flatMap { TurnRail.index(at: $0 - top, height: railHeight, count: sampled.count) }
                let activeIndex = markers.firstIndex { $0.id == activeID }
                let activeSlot = activeIndex.map { TurnRail.slot(of: $0, count: markers.count, slots: sampled.count) }
                ZStack(alignment: .topTrailing) {
                    VStack(spacing: 0) {
                        ForEach(0..<sampled.count, id: \.self) { slot in
                            let distance = pointer.map { abs($0 - slot) }
                            let active = slot == activeSlot
                            Capsule()
                                .fill(distance == 0 ? Theme.onSurface : active ? Theme.primary
                                      : Theme.onSurfaceVariant.opacity(distance.map { $0 <= 2 } ?? false ? 0.8 : 0.45))
                                .frame(width: width(distance: distance, active: active),
                                       height: active || distance == 0 ? 3 : 2)
                                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .trailing)
                                .frame(height: spacing)
                        }
                    }
                    .padding(.trailing, 10)
                    .frame(width: 44, height: railHeight)
                    .offset(y: top)
                    .animation(reduceMotion ? nil : .easeOut(duration: 0.12), value: pointer)

                    if let pointer {
                        preview(markers[sampled[pointer]])
                            .frame(width: min(280, max(geometry.size.width, 280)))
                            .offset(x: -52, y: min(max(top + CGFloat(pointer) * spacing - 24, 0), max(height - 72, 0)))
                            .allowsHitTesting(false)
                            .transition(.opacity)
                    }
                }
                .frame(width: geometry.size.width, height: height, alignment: .topTrailing)
                .contentShape(Rectangle())
                .gesture(
                    DragGesture(minimumDistance: 0)
                        .updating($dragY) { value, state, _ in state = value.location.y }
                        .onEnded { value in
                            guard let slot = TurnRail.index(at: value.location.y - top, height: railHeight,
                                                            count: sampled.count) else { return }
                            jump(markers[sampled[slot]].id)
                        }
                )
                .accessibilityRepresentation {
                    ForEach(Array(markers.enumerated()), id: \.element.id) { index, marker in
                        Button { jump(marker.id) } label: { Text(verbatim: marker.prompt) }
                            .accessibilityValue(String(localized: "Turn \(index + 1) of \(markers.count)"))
                            .accessibilityAddTraits(marker.id == activeID ? .isSelected : [])
                    }
                }
            }
        }
        .accessibilityIdentifier("turn-scrubber")
    }

    private func width(distance: Int?, active: Bool) -> CGFloat {
        let wave: [CGFloat] = [24, 18, 14, 11, 9]
        var w = distance.map { wave[min($0, wave.count - 1)] } ?? 9
        if active { w = max(w, 13) }
        return w
    }

    private func preview(_ marker: TurnMarker) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(verbatim: marker.prompt)
                    .font(.subheadline.weight(.semibold))
                    .lineLimit(2)
                Spacer(minLength: 0)
                if let timestamp = marker.timestamp {
                    Text(timestamp, format: .dateTime.hour().minute())
                        .font(.caption2.monospacedDigit())
                        .foregroundStyle(Theme.onSurfaceVariant)
                }
            }
            if let reply = marker.replyPreview {
                Text(verbatim: TurnMarker.plainMarkdown(reply))
                    .font(.caption)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .lineLimit(2)
            }
        }
        .padding(12)
        .frame(maxWidth: 280, alignment: .leading)
        .floatingGlass(in: RoundedRectangle(cornerRadius: 14, style: .continuous))
    }
}

// MARK: - A2A seats

/// An A2A seat's page: the threads it is in on its committee, each with how
/// it stands; one opens over the page. The composer below writes to it.
struct A2AThreadTimeline: View {
    @Environment(CoreStore.self) private var store
    let session: SessionLine
    let open: (Router.ThreadRef) -> Void
    @State private var threads: [CommitteeThread]?
    @State private var problem: String?

    var body: some View {
        let rows = threads.map { A2A.threads(for: session, in: $0) } ?? []
        let open = rows.filter { $0.state != "archived" }.count
        List {
            Section {
                if threads == nil, problem == nil {
                    ProgressView().frame(maxWidth: .infinity)
                } else if let problem {
                    Text(problem).foregroundStyle(Theme.danger)
                } else if rows.isEmpty {
                    VStack(alignment: .leading, spacing: 4) {
                        Text("No threads with this agent yet.")
                            .font(Theme.Fonts.label)
                        Text("An A2A agent has no terminal here: it answers in its committee's threads. Write below to start one.")
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(Theme.onSurfaceVariant)
                    }
                    .padding(.vertical, 4)
                } else {
                    ForEach(rows, id: \.root) { thread in
                        Button { self.open(Router.ThreadRef(committee: thread.committee, root: thread.root)) } label: {
                            A2AThreadRow(thread: thread)
                        }
                        .buttonStyle(.plain)
                    }
                }
            } header: {
                HStack(spacing: 6) {
                    Image(systemName: A2A.symbol).foregroundStyle(Theme.primary)
                    Text("Threads")
                    if !rows.isEmpty {
                        Text(String(localized: "\(open) open")).foregroundStyle(Theme.onSurfaceVariant)
                    }
                }
            }
        }
        .refreshable { await load() }
        .task(id: session.committee) { await load() }
        .accessibilityIdentifier("a2a-thread-timeline")
    }

    private func load() async {
        guard let committee = session.committee, let core = store.core else {
            threads = []
            return
        }
        do {
            let page = try await core.committeeThreads(committee: committee, includeArchived: true, limit: 200, cursor: nil)
            threads = page.rows
            problem = nil
        } catch {
            problem = store.describe(error)
        }
    }
}

private struct A2AThreadRow: View {
    let thread: CommitteeThread

    var body: some View {
        HStack(alignment: .center, spacing: 10) {
            ThreadStateMark(state: thread.state, waiting: thread.waitsOn != nil)
            VStack(alignment: .leading, spacing: 2) {
                Text(verbatim: Mentions.shared.plain(thread.title, committee: thread.committee))
                    .font(Theme.Fonts.row)
                    .foregroundStyle(thread.state == "archived" ? Theme.onSurfaceVariant : Theme.onSurface)
                    .lineLimit(2)
                HStack(spacing: 4) {
                    Text(verbatim: "#\(thread.root) · " + Mentions.shared.plain(thread.opener, committee: thread.committee))
                        .lineLimit(1)
                    if let at = thread.lastAt {
                        Text(verbatim: "·")
                        Text(at, style: .relative)
                    }
                }
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.onSurfaceVariant)
            }
            Spacer(minLength: 6)
            if let count = thread.messageCount, count > 1 {
                Chip(String(localized: "\(count - 1) replies"), tone: .accent)
            }
            Image(systemName: "chevron.right")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.tertiary)
        }
        .padding(.vertical, 2)
        .contentShape(Rectangle())
    }
}

/// How a thread stands, as one small mark: open, waiting, in progress,
/// suspended, archived.
struct ThreadStateMark: View {
    let state: String
    var waiting = false

    var body: some View {
        Image(systemName: symbol)
            .font(.system(size: 13, weight: .semibold))
            .foregroundStyle(tint)
            .frame(width: 20)
            .accessibilityLabel(state)
    }

    private var symbol: String {
        if waiting { return "hourglass" }
        switch state {
        case "archived": return "archivebox"
        case "processing": return "arrow.triangle.2.circlepath"
        case "suspended": return "pause.circle"
        default: return "circle.dotted"
        }
    }

    private var tint: Color {
        if waiting { return Theme.attention }
        switch state {
        case "archived": return Theme.onSurfaceVariant
        case "processing": return Theme.primary
        case "suspended": return Theme.attention
        default: return Theme.success
        }
    }
}
