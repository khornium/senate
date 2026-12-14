import SenateCore
import SwiftUI

struct DocketRow: View {
    let item: DocketEntry
    var senateTitle: String? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Chip(item.kindLabel, tone: .agent)
                Text(item.committee).font(.caption2.monospaced())
                if let senateTitle, !senateTitle.isEmpty {
                    Text("· \(senateTitle)").font(.caption2).foregroundStyle(.secondary).lineLimit(1)
                }
                Spacer()
                Text(item.since, style: .relative).font(.caption2).foregroundStyle(.secondary)
            }
            Text(Mentions.shared.plain(item.body, committee: item.committee)).lineLimit(3)
            Text(Mentions.shared.plain(item.why, committee: item.committee))
                .font(.caption)
                .foregroundStyle(.secondary)
                .lineLimit(2)
        }
        .padding(.vertical, 2)
    }
}

/// One item on the Speaker's desk: forward, forward and authorize, refuse,
/// answer as the Speaker, or close; each a Speaker-level act behind Face ID.
struct DeskItemDetail: View {
    @Environment(CoreStore.self) private var store
    let ref: Router.DeskRef

    @State private var item: DeskItemView?
    @State private var problem: String?
    @State private var outcome: DeskOutcomeView?
    @State private var note = ""
    @State private var reason = ""
    @State private var answer = ""
    /// One id per decision, kept across retries of it.
    @State private var actionId: String?

    var body: some View {
        Form {
            if let item {
                Section {
                    EventRow(event: item.item, committee: item.thread.committee)
                    if let origin = item.origin { LabeledContent(String(localized: "From"), value: origin) }
                    if let label = item.destinationLabel ?? item.destination {
                        LabeledContent(String(localized: "To"), value: label)
                    }
                    if let blocked = item.blocked { Text(blocked).foregroundStyle(Theme.attention) }
                    if let waits = item.waitsOn { Text(waits).font(.caption).foregroundStyle(.secondary) }
                }
                if let outcome {
                    Section(String(localized: "Done")) {
                        Text(outcome.destinationLabel)
                        if let reason = outcome.reason { Text(reason).foregroundStyle(.secondary) }
                    }
                } else {
                    decisions(item)
                }
                Section(String(localized: "Thread")) {
                    ForEach(item.thread.events, id: \.seq) { EventRow(event: $0, committee: item.thread.committee) }
                }
            } else if let problem {
                Text(problem).foregroundStyle(Theme.danger)
            } else {
                ProgressView()
            }
        }
        .navigationTitle(String(localized: "Desk item"))
        .navigationBarTitleDisplayMode(.inline)
        .task(id: ref) { await load() }
    }

    @ViewBuilder
    private func decisions(_ item: DeskItemView) -> some View {
        let actions = Set(item.actions)
        if !store.canSpeak {
            Section {
                Label(String(localized: "This device has no Speaker grant on this Mac."), systemImage: "lock")
                    .foregroundStyle(.secondary)
            }
        }
        if actions.contains(.forward) || actions.contains(.forwardAndAuthorize) {
            Section(String(localized: "Forward")) {
                if actions.contains(.forward) {
                    decide(String(localized: "Forward"), .forward)
                }
                if actions.contains(.forwardAndAuthorize) {
                    TextField(String(localized: "Authorization note (optional)"), text: $note)
                    decide(String(localized: "Forward and authorize"), .forwardAndAuthorize(note: note.isEmpty ? nil : note))
                }
            }
        }
        if actions.contains(.answer) {
            Section(String(localized: "Answer as the Speaker")) {
                TextField(String(localized: "Answer"), text: $answer, axis: .vertical).lineLimit(2...6)
                decide(String(localized: "Answer"), .answer(body: answer)).disabled(answer.isEmpty)
            }
        }
        if actions.contains(.refuse) {
            Section(String(localized: "Refuse")) {
                TextField(String(localized: "Reason"), text: $reason, axis: .vertical).lineLimit(1...4)
                decide(String(localized: "Refuse"), .refuse(reason: reason)).disabled(reason.isEmpty)
            }
        }
        if actions.contains(.close) {
            Section { decide(String(localized: "Close"), .close(reason: reason.isEmpty ? nil : reason)) }
        }
    }

    private func decide(_ title: String, _ choice: DeskChoice) -> some View {
        SpeakerButton(title, key: "desk", reason: String(localized: "\(title): desk item \(ref.seq) on \(ref.committee)")) { core in
            guard let item else { return }
            let id = actionId ?? core.newDeskActionId()
            actionId = id
            outcome = try await core.deskDecide(committee: ref.committee, seq: ref.seq, itemId: item.eventId, id: id,
                                                decision: choice, userVerified: true)
        }
    }

    private func load() async {
        guard let core = store.core else { return }
        do {
            item = try await core.deskItem(committee: ref.committee, seq: ref.seq)
        } catch {
            problem = store.describe(error)
        }
    }
}

// MARK: - Approving desk requests together

/// The Speaker's desk requests that can be decided now, offered as one
/// batch above the Inbox's lists.
struct DeskBatchRow: View {
    @Environment(CoreStore.self) private var store
    let entries: [DocketEntry]
    @State private var reviewing = false

    var body: some View {
        HStack(spacing: 12) {
            Image(systemName: "checkmark.rectangle.stack")
                .font(.title3)
                .foregroundStyle(Theme.primary)
            VStack(alignment: .leading, spacing: 2) {
                Text(String(localized: "\(entries.count) desk requests to decide"))
                    .font(Theme.Fonts.heading)
                Text(String(localized: "Review them, then approve together with one Face ID."))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
            }
            Spacer(minLength: 4)
            Button(String(localized: "Review")) { reviewing = true }
                .buttonStyle(.pill(.filled))
        }
        .padding(.vertical, 4)
        .sheet(isPresented: $reviewing) {
            NavigationStack { DeskBatchSheet(entries: entries) }
        }
    }
}

/// A batch plan for the desk: the requests (each can be left out), what
/// they ask and where they go, an optional note, then Approve — a Speaker
/// act behind Face ID (`deskApproveBatch`); each request's outcome after.
struct DeskBatchSheet: View {
    @Environment(CoreStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    let entries: [DocketEntry]
    @State private var chosen: Set<String> = []
    @State private var note = ""
    @State private var results: [String: DeskBatchResultView] = [:]
    @State private var working = false

    /// At most this many in one batch (the daemon's limit).
    static let limit = 20

    private func key(_ e: DocketEntry) -> String { "\(e.committee)#\(e.seq)" }

    private var picked: [DocketEntry] { entries.filter { chosen.contains(key($0)) }.prefix(Self.limit).map { $0 } }

    private var targets: [String] {
        Array(Set(picked.compactMap { e in
            [e.targetCommittee, e.targetSenator.map { Mentions.shared.plain($0, committee: e.committee) }]
                .compactMap { $0 }.joined(separator: " › ").nilIfEmpty
        })).sorted()
    }

    var body: some View {
        Form {
            Section {
                LabeledContent(String(localized: "Requests"), value: "\(picked.count)")
                LabeledContent(String(localized: "Committees"),
                               value: Array(Set(picked.map(\.committee))).sorted().joined(separator: ", "))
                if !targets.isEmpty {
                    LabeledContent(String(localized: "Goes to"), value: targets.joined(separator: ", "))
                }
            } header: {
                Text(String(localized: "Batch plan"))
            } footer: {
                if entries.count > Self.limit {
                    Text(String(localized: "At most \(Self.limit) requests go in one batch."))
                }
            }
            Section(String(localized: "Requests")) {
                ForEach(entries, id: \.seq) { entry in
                    let k = key(entry)
                    Toggle(isOn: Binding(get: { chosen.contains(k) },
                                         set: { if $0 { chosen.insert(k) } else { chosen.remove(k) } })) {
                        VStack(alignment: .leading, spacing: 4) {
                            DocketRow(item: entry)
                            if let result = results[k] {
                                if let error = result.error {
                                    Label(error, systemImage: "xmark.octagon").font(.caption).foregroundStyle(Theme.danger)
                                } else if let outcome = result.outcome {
                                    Label(outcome.destinationLabel, systemImage: "checkmark.seal.fill")
                                        .font(.caption).foregroundStyle(Theme.success)
                                }
                            }
                        }
                    }
                    .disabled(working || results[k]?.outcome != nil)
                }
            }
            Section {
                TextField(String(localized: "Authorization note (optional)"), text: $note, axis: .vertical)
                    .lineLimit(1...4)
            }
            if !store.canSpeak {
                Section {
                    Label(String(localized: "This device has no Speaker grant on this Mac."), systemImage: "lock")
                        .foregroundStyle(Theme.onSurfaceVariant)
                }
            }
        }
        .navigationTitle(String(localized: "Approve Desk Requests"))
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .cancellationAction) {
                Button(results.isEmpty ? String(localized: "Cancel") : String(localized: "Done")) { dismiss() }
            }
            ToolbarItem(placement: .confirmationAction) {
                if working {
                    ProgressView()
                } else {
                    Button(String(localized: "Approve \(picked.count)")) { Task { await approve() } }
                        .disabled(picked.isEmpty || !store.canSpeak)
                }
            }
        }
        .onAppear { if chosen.isEmpty { chosen = Set(entries.prefix(Self.limit).map(key)) } }
    }

    private func approve() async {
        let batch = picked
        let text = note.trimmingCharacters(in: .whitespacesAndNewlines)
        working = true
        defer { working = false }
        var read: [DeskBatchResultView] = []
        let ok = await store.speaker("desk-batch", reason: String(localized: "Approve \(batch.count) desk requests")) { core in
            var items: [DeskBatchItemInput] = []
            for entry in batch {
                let item = try await core.deskItem(committee: entry.committee, seq: entry.seq)
                items.append(DeskBatchItemInput(committee: entry.committee, seq: entry.seq, itemId: item.eventId,
                                                id: core.newDeskActionId()))
            }
            read = try await core.deskApproveBatch(items: items, note: text.isEmpty ? nil : text, userVerified: true)
        }
        guard ok else { return }
        for result in read { results["\(result.committee)#\(result.seq)"] = result }
        if read.allSatisfy({ $0.error == nil }) { dismiss() }
    }
}

private extension String {
    var nilIfEmpty: String? { isEmpty ? nil : self }
}
