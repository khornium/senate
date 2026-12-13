import SwiftUI
import SenateCore

/// Live multi-party conference room: compact toolbar with topic & seat/state
/// chips, full-height room transcript rendered via `ConversationPage`
/// (`senate-markdown`), composer, and convener controls (Start Without Absent /
/// Adjourn). The seats above the transcript link to local delegate chats.
struct ConferenceRoomView: View {
    @Bindable var store: CoreStore
    let id: String

    var body: some View {
        ConferenceRoomContent(store: store, id: id)
            .id(id)
    }
}

private struct ConferenceRoomContent: View {
    @Bindable var store: CoreStore
    let id: String

    @State private var showAdjournSheet = false
    @State private var adjournSummary = ""
    @State private var adjournDecisions = ""

    private var summary: ConferenceSummaryView? {
        if let detail = store.conference, detail.summary.id == id {
            return detail.summary
        }
        return store.state.conferences.first { $0.id == id }
    }

    var body: some View {
        VStack(spacing: 0) {
            if let summary, !summary.seats.isEmpty {
                ConferenceSeatsStrip(store: store, seats: summary.seats)
            }
            if let detail = store.conference, detail.summary.id == id {
                ConversationPane(store: store, source: .conference(id))
                if let report = detail.summary.report {
                    ReportBanner(report: report)
                }
            } else if let error = store.conferenceError {
                VStack(alignment: .leading, spacing: Theme.Space.xs) {
                    Text(verbatim: L("conference.failed"))
                        .font(Theme.Fonts.heading)
                        .foregroundStyle(Theme.onSurface)
                    Text(verbatim: error)
                        .font(Theme.Fonts.text)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .textSelection(.enabled)
                }
                .frame(maxWidth: Theme.readingWidth, alignment: .leading)
                .padding(Theme.Space.xl)
                Spacer()
            } else {
                ProgressView()
                    .controlSize(.small)
                    .frame(maxWidth: .infinity)
                    .padding(.top, Theme.Space.xl)
                Spacer()
            }
            // The window's bottom editor speaks here; adjourned, it says so
            // and can still be switched to the Secretary.
        }
        .task(id: id) { await store.loadConference(id) }
        .onChange(of: store.conferenceAdjournRequests) {
            if let summary, summary.state != "adjourned", !store.isBusy("conf:\(id)") {
                adjournSummary = ""
                adjournDecisions = ""
                showAdjournSheet = true
            }
        }
        .toolbar { toolbar }
        .sheet(isPresented: $showAdjournSheet) {
            AdjournSheet(
                summary: $adjournSummary,
                decisions: $adjournDecisions,
                onCancel: { showAdjournSheet = false },
                onConfirm: {
                    let s = adjournSummary.trimmingCharacters(in: .whitespacesAndNewlines)
                    let d = adjournDecisions
                        .split(separator: "\n")
                        .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
                        .filter { !$0.isEmpty }
                    showAdjournSheet = false
                    Task { await store.adjournConference(id, summary: s, decisions: d) }
                }
            )
        }
    }

    @ToolbarContentBuilder private var toolbar: some ToolbarContent {
        let busy = store.isBusy("conf:\(id)")
        ToolbarItem(placement: .navigation) {
            HStack(spacing: Theme.Space.s) {
                Text(verbatim: summary?.topic ?? id)
                    .font(.headline)
                    .foregroundStyle(Theme.onSurface)
                    .lineLimit(1)
                    .truncationMode(.tail)
                    .layoutPriority(0)
                if let summary {
                    HStack(spacing: Theme.Space.xs) {
                        Chip(text: summary.stateLabel, tone: stateTone(summary.state))
                        Chip(
                            text: LFallback(
                                "conference.seats_count",
                                "%lld/%lld seated",
                                Int64(summary.seatedCount),
                                Int64(summary.seats.count)
                            )
                        )
                        if summary.round > 0 {
                            Chip(text: "R\(summary.round)")
                        }
                    }
                    .fixedSize()
                    .layoutPriority(1)
                }
            }
            .opacity(store.split != nil && store.splitFocused ? 0.65 : 1)
            .padding(.horizontal, Theme.Space.xs)
        }
        .sharedBackgroundVisibility(.hidden)
        ToolbarSpacer(.flexible)
        ToolbarItemGroup(placement: .primaryAction) {
            if summary?.state == "convening" {
                Button {
                    Task { await store.startConference(id) }
                } label: {
                    Text(verbatim: L("conference.start_without_absent"))
                }
                .disabled(busy)
            }
            if let summary, summary.state != "adjourned" {
                Button {
                    adjournSummary = ""
                    adjournDecisions = ""
                    showAdjournSheet = true
                } label: {
                    Text(verbatim: L("conference.adjourn"))
                }
                .disabled(busy)
            }
        }
    }

    private func stateTone(_ state: String) -> Chip.Tone {
        switch state {
        case "in_session": .accent
        case "convening": .attention
        default: .neutral
        }
    }
}

private struct ConferenceSeatsStrip: View {
    let store: CoreStore
    let seats: [ConferenceSeatView]

    var body: some View {
        ScrollView(.horizontal) {
            HStack(spacing: Theme.Space.s) {
                Text(verbatim: L("conference.seats_signoffs"))
                    .font(Theme.Fonts.meta.weight(.semibold))
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .accessibilityAddTraits(.isHeader)
                ForEach(seats, id: \.target) { seat in
                    if let session = store.conferenceDelegateSession(for: seat) {
                        Button { store.place = .session(session.sessionId) } label: {
                            ConferenceSeatLabel(seat: seat)
                        }
                        .buttonStyle(.plain)
                        .foregroundStyle(Theme.primary)
                    } else {
                        ConferenceSeatLabel(seat: seat)
                    }
                }
            }
            .padding(.horizontal, Theme.Space.m)
            .padding(.vertical, Theme.Space.s)
        }
        .scrollIndicators(.never)
        .background(Theme.surface)
        Divider()
    }
}

private struct ConferenceSeatLabel: View {
    let seat: ConferenceSeatView

    var body: some View {
        HStack(spacing: Theme.Space.xs) {
            Image(systemName: "arrow.turn.down.right")
                .accessibilityHidden(true)
            Text(verbatim: seat.committeeLabel)
                .lineLimit(1)
            ConferenceSignoffBadge(status: seat.signoffStatus, pendingSymbol: "circle.dotted")
        }
        .font(Theme.Fonts.meta)
        .padding(.horizontal, Theme.Space.s)
        .padding(.vertical, Theme.Space.xs)
        .background(Theme.container, in: Capsule())
        .accessibilityElement(children: .combine)
    }
}

struct ConferenceSignoffBadge: View {
    let status: String?
    var pendingSymbol = "ellipsis"

    var body: some View {
        let (symbol, tint, label): (String, Color, String) = switch status {
        case "approve": ("checkmark", Theme.success, L("conference.signoff_approved"))
        case "concern": ("exclamationmark.triangle", Theme.attention, L("conference.signoff_concern"))
        case "overdue": ("exclamationmark.triangle", Theme.attention, L("conference.signoff_overdue"))
        case "abstain": ("minus.circle", Theme.onSurfaceVariant, L("conference.signoff_abstained"))
        default: (pendingSymbol, Theme.onSurfaceVariant, L("conference.signoff_pending"))
        }
        Image(systemName: symbol)
            .font(Theme.Fonts.meta.weight(.semibold))
            .foregroundStyle(tint)
            .accessibilityLabel(label)
    }
}

private struct ReportBanner: View {
    let report: ConferenceReportView

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(verbatim: L("conference.report_heading"))
                .font(Theme.Fonts.label)
                .foregroundStyle(Theme.primary)
            Text(verbatim: report.summary)
                .font(Theme.Fonts.text)
                .foregroundStyle(Theme.onSurface)
                .textSelection(.enabled)
            ForEach(report.decisions, id: \.self) { decision in
                Text(verbatim: "• \(decision)")
                    .font(Theme.Fonts.row)
                    .foregroundStyle(Theme.onSurfaceVariant)
            }
        }
        .frame(maxWidth: Theme.readingWidth, alignment: .leading)
        .padding(Theme.Space.m)
        .background(Theme.container, in: RoundedRectangle(cornerRadius: Theme.Radius.card))
        .padding(.horizontal, Theme.Space.xl)
        .padding(.bottom, Theme.Space.s)
    }
}

private struct AdjournSheet: View {
    @Binding var summary: String
    @Binding var decisions: String
    let onCancel: () -> Void
    let onConfirm: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            Text(verbatim: L("conference.adjourn_title"))
                .font(Theme.Fonts.heading)
            TextField(L("conference.adjourn_summary_placeholder"), text: $summary, axis: .vertical)
                .lineLimit(3...6)
            TextField(L("conference.adjourn_decisions_placeholder"), text: $decisions, axis: .vertical)
                .lineLimit(2...5)
            HStack {
                Spacer()
                Button(L("conference.cancel"), role: .cancel, action: onCancel)
                    .keyboardShortcut(.cancelAction)
                Button(L("conference.adjourn_submit"), action: onConfirm)
                    .disabled(summary.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    .keyboardShortcut(.defaultAction)
            }
        }
        .padding(Theme.Space.xl)
        .frame(width: 440)
    }
}
