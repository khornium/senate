import SenateCore
import SwiftUI

/// The person's activity on this Mac over a year (the Mac's profile
/// stats): streaks, a heatmap of active days, totals, the committees and
/// repositories they worked in most, and their hours of the day.
struct ProfileStatsView: View {
    @Environment(CoreStore.self) private var store
    @Environment(Router.self) private var router
    @Environment(\.dismiss) private var dismiss
    @State private var year: StatsReport?
    @State private var cells: [StatsHeatmap.Cell] = []
    @State private var error: String?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                if let error {
                    ContentUnavailableView(String(localized: "No activity to show"), systemImage: "chart.bar",
                                           description: Text(error))
                } else if let year {
                    if year.indexing {
                        Label(String(localized: "Still reading your history: the numbers will grow."), systemImage: "hourglass")
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(Theme.onSurfaceVariant)
                    }
                    panel(String(localized: "\(Self.activities(year.days)) activities in the last year"),
                          note: String(localized: "Current streak \(year.currentStreak) days · longest \(year.longestStreak)")) {
                        StatsHeatmap(cells: cells)
                    }
                    StatsHeadline(days: year.days)
                    panel(String(localized: "Top committees")) {
                        StatsRanked(ranks: year.topCommittees, tint: Theme.committee) { committee in
                            dismiss()
                            router.go(.committee(committee))
                        }
                    }
                    panel(String(localized: "Top repositories")) {
                        StatsRanked(ranks: year.topRepos, tint: Theme.primary, open: nil)
                    }
                    panel(String(localized: "Hours of the day")) {
                        StatsHours(hours: year.hours)
                    }
                    ForEach(year.notes, id: \.self) { note in
                        Text(note).font(Theme.Fonts.meta).foregroundStyle(Theme.onSurfaceVariant)
                    }
                } else {
                    ProgressView().frame(maxWidth: .infinity, minHeight: 200)
                }
            }
            .padding(16)
            .frame(maxWidth: 732)
            .frame(maxWidth: .infinity)
        }
        .background(Theme.surface)
        .navigationTitle(String(localized: "Activity"))
        .navigationBarTitleDisplayMode(.inline)
        .task { await load() }
    }

    private func panel<Content: View>(_ title: String, note: String? = nil,
                                      @ViewBuilder content: () -> Content) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            VStack(alignment: .leading, spacing: 2) {
                Text(title).font(Theme.Fonts.heading).accessibilityAddTraits(.isHeader)
                if let note { Text(note).font(Theme.Fonts.meta).foregroundStyle(Theme.onSurfaceVariant) }
            }
            content()
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .card()
    }

    /// What the person did: the prompts they gave and the messages they
    /// posted.
    nonisolated static func activities(_ days: [StatsDay]) -> UInt64 {
        days.reduce(0) { $0 + $1.prompts + $1.messages }
    }

    /// The year; while the history is still being read, again every few
    /// seconds.
    private func load() async {
        guard let core = store.core else { return }
        let tz = TimeZone.current.identifier
        while !Task.isCancelled {
            let today = Date()
            do {
                let next = try await core.stats(from: StatsHeatmap.day(today, minus: 364), to: StatsHeatmap.day(today), tz: tz)
                if next != year {
                    cells = StatsHeatmap.cells(next.days, through: today)
                    year = next
                }
                error = nil
            } catch {
                self.error = store.describe(error)
                return
            }
            guard year?.indexing == true else { return }
            try? await Task.sleep(for: .seconds(3))
        }
    }
}

/// Five totals: active time, sessions, prompts, tool calls, messages.
private struct StatsHeadline: View {
    let days: [StatsDay]

    var body: some View {
        let sum = { (k: KeyPath<StatsDay, UInt64>) in days.reduce(0) { $0 + $1[keyPath: k] } }
        let tiles: [(String, String, String)] = [
            ("clock.fill", StatsHeatmap.duration(sum(\.activeSecs)), String(localized: "Active")),
            ("rectangle.stack.fill", "\(sum(\.sessions))", String(localized: "Sessions")),
            ("text.bubble.fill", "\(sum(\.prompts))", String(localized: "Prompts")),
            ("hammer.fill", "\(sum(\.toolCalls))", String(localized: "Tool calls")),
            ("bubble.left.and.bubble.right.fill", "\(sum(\.messages))", String(localized: "Messages")),
        ]
        LazyVGrid(columns: [GridItem(.adaptive(minimum: 100), spacing: 12, alignment: .leading)],
                  alignment: .leading, spacing: 12) {
            ForEach(tiles, id: \.2) { symbol, value, label in
                VStack(alignment: .leading, spacing: 3) {
                    Label { Text(label) } icon: { Image(systemName: symbol).foregroundStyle(Theme.primary) }
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(1)
                    Text(value)
                        .font(.system(size: 22, weight: .semibold, design: .rounded))
                        .monospacedDigit()
                        .lineLimit(1)
                }
                .accessibilityElement(children: .combine)
            }
        }
        .padding(14)
        .card()
    }
}

/// A day a square, a week a column (Monday on top), darker the longer the
/// person was active; the last weeks that fit the width.
struct StatsHeatmap: View {
    struct Cell: Identifiable, Equatable {
        let id: String
        let week: Int
        let weekday: Int
        let secs: UInt64
        var sessions: UInt64 = 0
    }

    let cells: [Cell]
    @State private var picked: Cell?

    var body: some View {
        let weeks = (cells.map(\.week).max() ?? 0) + 1
        let top = cells.map(\.secs).max() ?? 0
        VStack(alignment: .leading, spacing: 6) {
            GeometryReader { geo in
                let gap: CGFloat = 3
                let side = max(8, min(16, (geo.size.width + gap) / CGFloat(weeks) - gap))
                let shown = max(1, min(weeks, Int((geo.size.width + gap) / (side + gap))))
                let first = weeks - shown
                Canvas { context, _ in
                    for cell in cells where cell.week >= first {
                        let rect = CGRect(x: CGFloat(cell.week - first) * (side + gap),
                                          y: CGFloat(cell.weekday) * (side + gap), width: side, height: side)
                        let level = Self.level(cell.secs, top)
                        let color = level == 0 ? Theme.containerHigh : Theme.primary.opacity(level)
                        context.fill(Path(roundedRect: rect, cornerRadius: 2.5), with: .color(color))
                        if cell == picked {
                            context.stroke(Path(roundedRect: rect.insetBy(dx: -1, dy: -1), cornerRadius: 3),
                                           with: .color(Theme.onSurface), lineWidth: 1.5)
                        }
                    }
                }
                .contentShape(Rectangle())
                .gesture(DragGesture(minimumDistance: 0).onChanged { value in
                    let week = Int(value.location.x / (side + gap)) + first
                    let weekday = Int(value.location.y / (side + gap))
                    picked = cells.first { $0.week == week && $0.weekday == weekday }
                })
                .frame(height: 7 * (side + gap))
            }
            .frame(height: 7 * 19)
            .accessibilityElement()
            .accessibilityLabel(String(localized: "Activity heatmap"))
            .accessibilityValue(String(localized: "\(cells.filter { $0.secs > 0 }.count) active days"))
            Text(picked.map(Self.tip) ?? String(localized: "Touch a day to see it."))
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.onSurfaceVariant)
                .monospacedDigit()
        }
    }

    nonisolated static func level(_ secs: UInt64, _ top: UInt64) -> Double {
        guard top > 0, secs > 0 else { return 0 }
        let r = Double(secs) / Double(top)
        return r > 0.75 ? 1 : r > 0.5 ? 0.75 : r > 0.25 ? 0.5 : 0.3
    }

    /// Every day of the year through `through`, idle ones at zero; weeks
    /// counted from the Monday of the first.
    nonisolated static func cells(_ days: [StatsDay], through: Date) -> [Cell] {
        var cal = Calendar(identifier: .gregorian)
        cal.firstWeekday = 2
        let end = cal.startOfDay(for: through)
        guard let first = cal.date(byAdding: .day, value: -364, to: end),
              let start = cal.dateInterval(of: .weekOfYear, for: first)?.start else { return [] }
        var byDay: [String: (secs: UInt64, sessions: UInt64)] = [:]
        for d in days {
            let old = byDay[d.date] ?? (0, 0)
            byDay[d.date] = (old.secs + d.activeSecs, old.sessions + d.sessions)
        }
        var out: [Cell] = []
        var day = first
        while day <= end {
            let key = Self.day(day)
            let offset = cal.dateComponents([.day], from: start, to: day).day ?? 0
            let found = byDay[key]
            out.append(Cell(id: key, week: offset / 7, weekday: offset % 7, secs: found?.secs ?? 0,
                            sessions: found?.sessions ?? 0))
            guard let next = cal.date(byAdding: .day, value: 1, to: day) else { break }
            day = next
        }
        return out
    }

    /// A day as the core's stats name it: `2026-12-15`.
    nonisolated static func day(_ date: Date, minus days: Int = 0) -> String {
        let cal = Calendar.current
        let d = cal.date(byAdding: .day, value: -days, to: date) ?? date
        let c = cal.dateComponents([.year, .month, .day], from: d)
        return String(format: "%04d-%02d-%02d", c.year ?? 0, c.month ?? 0, c.day ?? 0)
    }

    nonisolated static func duration(_ secs: UInt64) -> String {
        let h = secs / 3600, m = (secs % 3600) / 60
        return h > 0 ? "\(h)h \(m)m" : "\(m)m"
    }

    static func tip(_ cell: Cell) -> String {
        "\(cell.id) · \(duration(cell.secs)) · \(String(localized: "\(cell.sessions) sessions"))"
    }
}

/// Names and counts, the bar as long as the count against the first.
private struct StatsRanked: View {
    let ranks: [StatsRank]
    let tint: Color
    let open: ((String) -> Void)?

    var body: some View {
        if ranks.isEmpty {
            Text("Nothing yet.").foregroundStyle(Theme.onSurfaceVariant)
        } else {
            let top = Double(ranks.map(\.count).max() ?? 1)
            VStack(alignment: .leading, spacing: 8) {
                ForEach(ranks.prefix(6), id: \.name) { rank in
                    Button {
                        open?(rank.name)
                    } label: {
                        VStack(alignment: .leading, spacing: 4) {
                            HStack {
                                Text(rank.name).lineLimit(1).truncationMode(.middle)
                                Spacer()
                                Text("\(rank.count)").monospacedDigit().foregroundStyle(Theme.onSurfaceVariant)
                            }
                            .font(.subheadline)
                            GeometryReader { geo in
                                Capsule().fill(tint.opacity(0.85))
                                    .frame(width: max(4, geo.size.width * Double(rank.count) / max(top, 1)))
                            }
                            .frame(height: 4)
                        }
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .disabled(open == nil)
                }
            }
        }
    }
}

/// When in the day the person works: 24 bars.
private struct StatsHours: View {
    let hours: [UInt64]

    var body: some View {
        let top = Double(hours.max() ?? 0)
        VStack(spacing: 4) {
            HStack(alignment: .bottom, spacing: 2) {
                ForEach(Array(hours.prefix(24).enumerated()), id: \.offset) { hour, n in
                    RoundedRectangle(cornerRadius: 2)
                        .fill(n == 0 ? Theme.containerHigh : Theme.primary.opacity(0.35 + 0.65 * Double(n) / max(top, 1)))
                        .frame(height: max(3, 80 * Double(n) / max(top, 1)))
                        .frame(maxWidth: .infinity)
                        .accessibilityLabel("\(hour):00")
                        .accessibilityValue("\(n)")
                }
            }
            .frame(height: 80, alignment: .bottom)
            HStack {
                ForEach(["0", "6", "12", "18", "24"], id: \.self) { label in
                    Text(label)
                    if label != "24" { Spacer() }
                }
            }
            .font(.caption2.monospacedDigit())
            .foregroundStyle(Theme.onSurfaceVariant)
        }
    }
}
