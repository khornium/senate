import SenateCore
import SwiftUI

/// Committees tab: groups active sessions under each committee with short names
/// (`main`, not `commons::main`), hides the Secretary's `office` committee,
/// and lists active Conferences alongside Committees.
struct CommitteesView: View {
    @Environment(CoreStore.self) private var store
    @State private var spawning = false
    @State private var newCommittee = false
    @State private var showArchived = false
    @State private var archived: [String]?
    var showsProfileButton = true

    var body: some View {
        Group {
            if let state = store.state, state.online {
                let groups = state.visibleGroups(excluding: store.secretaryCommittee, showInactive: store.showInactive)
                let conferences = store.showInactive ? state.conferences : state.activeConferences
                List {
                    if groups.isEmpty && conferences.isEmpty {
                        ContentUnavailableView(
                            String(localized: "No active committees"),
                            systemImage: "person.3",
                            description: Text(String(localized: "Start a session or enable inactive items in Settings."))
                        )
                        .listRowBackground(Color.clear)
                    }

                    ForEach(groups, id: \.title) { group in
                        Section {
                            if let committee = group.committee {
                                NavigationLink(value: Router.CommitteeRef(name: committee)) {
                                    CommitteeHeaderRow(
                                        committee: committee,
                                        waiting: group.waiting,
                                        isPrivate: group.isPrivate || store.isPrivate(committee),
                                        roster: state.senates.first?.roster.first { $0.committee == committee }
                                    )
                                }
                            }
                            ForEach(group.sessions, id: \.sessionId) { line in
                                NavigationLink(value: line.sessionId) {
                                    SessionRow(line: line, shortName: group.committee != nil)
                                }
                                .contextMenu { SessionContextMenu(line: line) }
                            }
                        } header: {
                            if group.committee == nil {
                                Text(group.title)
                            }
                        }
                    }

                    if !conferences.isEmpty {
                        Section(String(localized: "Conferences")) {
                            ForEach(conferences, id: \.id) { conf in
                                NavigationLink(value: Router.ConferenceRef(id: conf.id)) {
                                    ConferenceRow(conference: conf)
                                }
                            }
                        }
                    }

                    Section(isExpanded: $showArchived) {
                        if let archived {
                            if archived.isEmpty {
                                Text("No archived committees.").foregroundStyle(Theme.onSurfaceVariant)
                            }
                            ForEach(archived, id: \.self) { committee in
                                HStack {
                                    Label(committee, systemImage: "archivebox")
                                        .foregroundStyle(Theme.onSurfaceVariant)
                                    Spacer()
                                    Button(String(localized: "Unarchive")) {
                                        Task { await unarchive(committee) }
                                    }
                                    .buttonStyle(.pill)
                                    .disabled(!store.canControl || store.busy.contains("unarchive:\(committee)"))
                                }
                            }
                        } else {
                            ProgressView()
                        }
                    } header: {
                        Text(String(localized: "Archived"))
                    }
                    .task(id: showArchived) { if showArchived { await loadArchived() } }
                }
                .refreshable {
                    store.refresh()
                    if showArchived { await loadArchived() }
                }
            } else {
                OfflineNotice()
            }
        }
        .navigationTitle(String(localized: "Committees"))
        .toolbar {
            if showsProfileButton {
                ToolbarItem(placement: .topBarLeading) { ProfileAvatarButton() }
            }
            ToolbarItem(placement: .primaryAction) {
                Menu {
                    Button(String(localized: "New Session…"), systemImage: "plus.bubble") { spawning = true }
                    Button(String(localized: "New Committee…"), systemImage: "person.3") { newCommittee = true }
                } label: {
                    Image(systemName: "plus")
                }
                .disabled(!store.canControl || !store.online)
                .accessibilityLabel(String(localized: "New"))
            }
        }
        .sheet(isPresented: $spawning) { NavigationStack { SpawnView() } }
        .sheet(isPresented: $newCommittee) { NavigationStack { OpenCommitteeView() } }
    }

    private func loadArchived() async {
        archived = (try? await store.read { try await $0.archivedCommittees() }) ?? []
    }

    private func unarchive(_ committee: String) async {
        let ok = await store.control("unarchive:\(committee)") { core in
            try await core.unarchiveCommittee(committee: committee)
        }
        if ok { await loadArchived() }
    }
}

/// A new committee: its name and whether it is private.
struct OpenCommitteeView: View {
    @Environment(CoreStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    var opened: (String) -> Void = { _ in }
    @State private var name = ""
    @State private var isPrivate = false
    @State private var working = false

    private var trimmed: String { name.trimmingCharacters(in: .whitespacesAndNewlines) }

    var body: some View {
        Form {
            Section {
                TextField(String(localized: "Name"), text: $name)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .font(.body.monospaced())
            } footer: {
                Text("Lowercase letters, digits and dashes, as in `senate open`.")
            }
            Section {
                Toggle(isOn: $isPrivate) {
                    Label(String(localized: "Private"), systemImage: "lock.fill")
                }
            } footer: {
                Text("A private committee is seen only by its members.")
            }
        }
        .navigationTitle(String(localized: "New Committee"))
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .cancellationAction) {
                Button(String(localized: "Cancel")) { dismiss() }
            }
            ToolbarItem(placement: .confirmationAction) {
                if working {
                    ProgressView()
                } else {
                    Button(String(localized: "Open")) {
                        working = true
                        let committee = trimmed
                        let hidden = isPrivate
                        Task {
                            let ok = await store.control("open-committee") { core in
                                try await core.openCommittee(committee: committee, private: hidden)
                            }
                            working = false
                            if ok {
                                opened(committee)
                                dismiss()
                            }
                        }
                    }
                    .disabled(trimmed.isEmpty)
                }
            }
        }
    }
}

/// A session's own actions, in a list's context menu: pause, resume, stop
/// or restore; copy its mention.
struct SessionContextMenu: View {
    @Environment(CoreStore.self) private var store
    let line: SessionLine

    var body: some View {
        if let hosted = line.hosted {
            if hosted.paused || hosted.hibernated {
                Button(String(localized: "Resume"), systemImage: "play") {
                    Task { await store.control(line.sessionId) { try await $0.resumeSession(label: hosted.label) } }
                }
            } else if hosted.running {
                Button(String(localized: "Pause"), systemImage: "pause") {
                    Task { await store.control(line.sessionId) { try await $0.pauseSession(label: hosted.label) } }
                }
            }
            if hosted.running || hosted.paused || hosted.hibernated {
                Button(String(localized: "Stop"), systemImage: "stop", role: .destructive) {
                    Task { await store.control(line.sessionId) { try await $0.stopSession(label: hosted.label) } }
                }
            } else {
                Button(String(localized: "Restore"), systemImage: "arrow.clockwise") {
                    Task { await store.control(line.sessionId) { try await $0.restoreSession(label: hosted.label) } }
                }
            }
        }
        Button(String(localized: "Copy Mention"), systemImage: "at") { UIPasteboard.general.string = line.mention }
    }
}

private struct CommitteeHeaderRow: View {
    let committee: String
    let waiting: UInt32
    let isPrivate: Bool
    let roster: RosterCommittee?

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: roster?.chairLive == true || (roster?.activeMembers ?? 0) > 0 ? "door.left.hand.open" : "door.left.hand.closed")
                .foregroundStyle(Theme.committee)
                .frame(width: 22)
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Text(committee).font(.headline)
                    if isPrivate {
                        Image(systemName: "lock.fill")
                            .font(.caption2.weight(.semibold))
                            .foregroundStyle(.secondary)
                            .accessibilityLabel(String(localized: "Private"))
                    }
                    if waiting > 0 { Chip(String(localized: "\(waiting) waiting"), tone: .attention) }
                }
                if let roster {
                    HStack(spacing: 6) {
                        if let chairName = roster.chairDisplayName {
                            Image(systemName: "crown.fill")
                                .font(.caption2)
                                .foregroundStyle(roster.chairLive ? Theme.speaker : Theme.onSurfaceVariant)
                            Text(chairName)
                        }
                        if roster.activeMembers > 0 {
                            Text("·")
                            Text(String(localized: "\(roster.activeMembers) active"))
                        }
                    }
                    .font(.caption)
                    .foregroundStyle(.secondary)
                }
            }
        }
    }
}

private struct ConferenceRow: View {
    let conference: ConferenceSummaryView

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: "bubble.left.and.bubble.right")
                .foregroundStyle(conference.state == "adjourned" ? Theme.onSurfaceVariant : Theme.committee)
                .frame(width: 22)
            VStack(alignment: .leading, spacing: 3) {
                Text(conference.topic).font(.headline).lineLimit(2)
                HStack(spacing: 6) {
                    Tag(conference.stateLabel, tint: conference.state == "adjourned" ? .gray : .blue)
                    Text(String(localized: "\(conference.seats.count) seats")).font(.caption).foregroundStyle(.secondary)
                    Spacer()
                    Text(conference.createdAt, style: .relative).font(.caption2).foregroundStyle(.secondary)
                }
            }
        }
    }
}

/// Committee detail: its brief (what it decided, where its work stands,
/// what is still open) with the person's gavel (Record decision), sessions
/// on this committee, committee threads with quick Archive/Close on stale
/// threads, and members.
struct CommitteeDetailView: View {
    @Environment(CoreStore.self) private var store
    let committee: String

    @State private var threads: [CommitteeThread]?
    @State private var includeArchived = false
    @State private var loadingError: String?
    @State private var spawning = false
    @State private var showInfo = false
    @State private var brief: CommitteeBrief?
    @State private var recording = false
    @State private var decisionDraft = ""
    @State private var showPrivateMembers = false
    @State private var showGovernance = false

    private var isPrivate: Bool { store.isPrivate(committee) }

    private var group: SessionGroup? {
        store.state?.groups.first { $0.committee == committee }
    }

    private var roster: RosterCommittee? {
        store.state?.senates.first?.roster.first { $0.committee == committee }
    }

    private var shownSessions: [SessionLine] {
        let all = group?.sessions ?? []
        return store.showInactive ? all : all.filter(\.active)
    }

    var body: some View {
        List {
            if let brief {
                BriefSection(brief: brief, committee: committee) { note in
                    Task { await confirm(note) }
                }
            }

            if !shownSessions.isEmpty {
                Section(String(localized: "Sessions")) {
                    ForEach(shownSessions, id: \.sessionId) { line in
                        NavigationLink(value: line.sessionId) {
                            SessionRow(line: line, shortName: true)
                        }
                        .contextMenu { SessionContextMenu(line: line) }
                    }
                }
            }

            Section {
                if let threads {
                    if threads.isEmpty {
                        Text("No threads in this committee.").foregroundStyle(.secondary)
                    } else {
                        ForEach(threads, id: \.root) { thread in
                            NavigationLink(value: Router.ThreadRef(committee: committee, root: thread.root)) {
                                CommitteeThreadRow(thread: thread, committee: committee)
                            }
                            .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                                if thread.state != "archived" {
                                    Button(String(localized: "Close"), systemImage: "archivebox", role: .destructive) {
                                        Task { await closeThread(thread) }
                                    }
                                    .disabled(!store.canControl)
                                }
                            }
                            .contextMenu {
                                if thread.state != "archived" {
                                    Button(String(localized: "Close"), systemImage: "archivebox", role: .destructive) {
                                        Task { await closeThread(thread) }
                                    }
                                    .disabled(!store.canControl)
                                }
                            }
                        }
                    }
                } else if let loadingError {
                    Text(loadingError).foregroundStyle(.red)
                } else {
                    ProgressView()
                }
            } header: {
                HStack {
                    Text(String(localized: "Threads"))
                    Spacer()
                    Toggle(String(localized: "Archived"), isOn: $includeArchived)
                        .labelsHidden()
                        .controlSize(.mini)
                    Text(String(localized: "Archived"))
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
            }

            if let roster, !roster.members.isEmpty {
                let members = store.showInactive ? roster.members : roster.members.filter(\.active)
                if !members.isEmpty {
                    Section(String(localized: "Members")) {
                        ForEach(members, id: \.senatorId) { member in
                            HStack(spacing: 8) {
                                Circle().fill(member.active ? Theme.success : Theme.onSurfaceVariant.opacity(0.5))
                                    .frame(width: 8, height: 8)
                                Text(member.displayName)
                                if member.senatorId == roster.chairId {
                                    Image(systemName: "crown.fill").font(.caption2).foregroundStyle(Theme.speaker)
                                        .accessibilityLabel(String(localized: "Chair"))
                                }
                                Spacer()
                                if let runtime = member.runtime {
                                    Text(runtime).font(.caption.monospaced()).foregroundStyle(.secondary)
                                }
                            }
                        }
                    }
                }
            }
        }
        .navigationTitle(committee)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .principal) {
                VStack(spacing: 1) {
                    HStack(spacing: 4) {
                        Text(committee).font(.headline).lineLimit(1)
                        if isPrivate {
                            Image(systemName: "lock.fill")
                                .font(.caption2.weight(.semibold))
                                .foregroundStyle(.secondary)
                        }
                    }
                    if let roster {
                        HStack(spacing: 4) {
                            if let chair = roster.chairDisplayName {
                                Text(chair).font(.caption2).foregroundStyle(.secondary)
                            }
                            if roster.activeMembers > 0 {
                                Text("·").font(.caption2).foregroundStyle(.secondary)
                                Text(String(localized: "\(roster.activeMembers) active")).font(.caption2).foregroundStyle(.secondary)
                            }
                        }
                    }
                }
            }
            ToolbarItemGroup(placement: .primaryAction) {
                if roster != nil {
                    Button(String(localized: "Info"), systemImage: "info.circle") { showInfo = true }
                        .popover(isPresented: $showInfo) {
                            CommitteeInfoPopover(committee: committee, roster: roster)
                                .presentationCompactAdaptation(.popover)
                        }
                }
                Menu {
                    Button(String(localized: "New session"), systemImage: "plus") { spawning = true }
                        .disabled(!store.canControl || !store.online)
                    Button(String(localized: "Record decision"), systemImage: "checkmark.seal") { recording = true }
                        .disabled(!store.canControl || !store.online || !(store.core is AppCore))
                    Button(String(localized: "Agendas & Orders"), systemImage: "building.columns") {
                        showGovernance = true
                    }
                    .disabled(!store.online)
                    Divider()
                    if isPrivate {
                        Button(String(localized: "Private Members"), systemImage: "person.2") {
                            showPrivateMembers = true
                        }
                        .disabled(!store.online)
                        Button(String(localized: "Make Public"), systemImage: "lock.open") {
                            Task { await store.makeCommitteePublic(committee) }
                        }
                        .disabled(!store.canSpeak || !store.online || store.busy.contains("privacy:\(committee)"))
                    } else {
                        Button(String(localized: "Make Private"), systemImage: "lock.fill") {
                            Task { await store.makeCommitteePrivate(committee) }
                        }
                        .disabled(!store.canControl || !store.online || store.busy.contains("privacy:\(committee)"))
                    }
                } label: {
                    Image(systemName: "plus")
                }
            }
        }
        .sheet(isPresented: $spawning) {
            NavigationStack { SpawnView(initialCommittee: committee) }
        }
        .sheet(isPresented: $showGovernance) {
            NavigationStack { GovernanceScreen(committee: committee) }
        }
        .sheet(isPresented: $showPrivateMembers) {
            NavigationStack {
                IOSPrivateMembersSheet(committee: committee)
            }
            .presentationDetents([.medium, .large])
        }
        .alert(String(localized: "Record decision"), isPresented: $recording) {
            TextField(String(localized: "Decision"), text: $decisionDraft)
            Button(String(localized: "Record")) { Task { await recordDecision() } }
                .disabled(decisionDraft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            Button(String(localized: "Cancel"), role: .cancel) { decisionDraft = "" }
        } message: {
            Text("Recorded in \(committee)'s log in your name, as the person's decision.")
        }
        .task(id: "\(committee):\(includeArchived)") { await loadThreads() }
        .task(id: committee) { await loadBrief() }
        .refreshable {
            await loadThreads()
            await loadBrief()
        }
    }

    /// The committee's brief, read from its log (`committeeBrief`).
    private func loadBrief() async {
        guard let core = store.core as? AppCore else { return }
        brief = try? await committeeBrief(core: core, committee: committee)
    }

    /// An agent's note of a decision, confirmed by the person as theirs
    /// (`recordDecision` with its text, on its thread), then the brief again.
    private func confirm(_ note: BriefLine) async {
        let committee = committee
        let ok = await store.control("decision:\(committee):\(note.seq)") { core in
            guard let app = core as? AppCore else { return }
            try await SenateCore.recordDecision(core: app, committee: committee, thread: nil, summary: note.text)
        }
        if ok { await loadBrief() }
    }

    /// The person's decision on the committee (`recordDecision`), then its
    /// brief again.
    private func recordDecision() async {
        let summary = decisionDraft.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !summary.isEmpty else { return }
        let committee = committee
        let ok = await store.control("decision:\(committee)") { core in
            guard let app = core as? AppCore else { return }
            try await SenateCore.recordDecision(core: app, committee: committee, thread: nil, summary: summary)
        }
        if ok {
            decisionDraft = ""
            await loadBrief()
        }
    }

    private func loadThreads() async {
        guard let core = store.core else { return }
        do {
            let page = try await core.committeeThreads(
                committee: committee,
                includeArchived: includeArchived,
                limit: 50,
                cursor: nil
            )
            threads = page.rows.sorted { $0.lastSeq > $1.lastSeq }
            loadingError = nil
        } catch {
            loadingError = store.describe(error)
        }
    }

    private func closeThread(_ thread: CommitteeThread) async {
        let ok = await store.control("close:\(committee):\(thread.root)") { core in
            try await core.close(committee: committee, thread: thread.root)
        }
        if ok { await loadThreads() }
    }
}

/// A committee's brief: its top line, the latest decisions, where each
/// seat's work stands (its checkpoints, stale when a question came after
/// them unanswered), and what is still open.
private struct BriefSection: View {
    @Environment(CoreStore.self) private var store
    let brief: CommitteeBrief
    let committee: String
    let confirm: (BriefLine) -> Void

    var body: some View {
        if brief.top != nil || !brief.decisions.isEmpty || !brief.decisionNotes.isEmpty
            || !brief.checkpoints.isEmpty || !brief.openQuestions.isEmpty {
            Section(String(localized: "Brief")) {
                if let top = brief.top, !top.isEmpty {
                    Text(Mentions.shared.markdown(top, committee: committee))
                        .font(.subheadline)
                        .lineLimit(6)
                }
                ForEach(brief.decisions.prefix(3), id: \.seq) { line in
                    BriefLineRow(line: line, committee: committee, symbol: "checkmark.seal.fill", tint: Theme.success)
                }
                ForEach(brief.decisionNotes.prefix(4), id: \.seq) { line in
                    HStack(alignment: .center, spacing: 8) {
                        BriefLineRow(line: line, committee: committee, symbol: "questionmark.circle", tint: Theme.attention,
                                     note: String(localized: "Noted by an agent · unconfirmed"))
                        Button(String(localized: "Record")) { confirm(line) }
                            .buttonStyle(.pill(.tonal))
                            .disabled(!store.canControl || store.busy.contains("decision:\(committee):\(line.seq)")
                                      || !(store.core is AppCore))
                            .accessibilityHint(String(localized: "Records this as your decision"))
                    }
                }
                ForEach(brief.checkpoints, id: \.seq) { checkpoint in
                    HStack(alignment: .firstTextBaseline, spacing: 8) {
                        Image(systemName: "flag").foregroundStyle(checkpoint.stale ? Theme.attention : Theme.onSurfaceVariant)
                            .frame(width: 18)
                        VStack(alignment: .leading, spacing: 2) {
                            Text(Mentions.shared.plain(checkpoint.summary, committee: committee))
                                .font(.subheadline)
                                .lineLimit(3)
                            HStack(spacing: 6) {
                                Text(Mentions.shared.plain(checkpoint.agent, committee: committee))
                                if let branch = checkpoint.branch { Text(branch).monospaced() }
                                if checkpoint.stale { Chip(String(localized: "stale"), tone: .attention) }
                                Spacer(minLength: 0)
                                Text(checkpoint.at, style: .relative)
                            }
                            .font(.caption2)
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .lineLimit(1)
                        }
                    }
                }
                ForEach(brief.openQuestions.prefix(3), id: \.seq) { line in
                    BriefLineRow(line: line, committee: committee, symbol: "questionmark.bubble", tint: Theme.attention)
                }
            }
        }
    }
}

private struct BriefLineRow: View {
    let line: BriefLine
    let committee: String
    let symbol: String
    let tint: Color
    var note: String? = nil

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: symbol).foregroundStyle(tint).frame(width: 18)
            VStack(alignment: .leading, spacing: 2) {
                Text(Mentions.shared.plain(line.text, committee: committee))
                    .font(.subheadline)
                    .lineLimit(3)
                HStack(spacing: 6) {
                    Text(Mentions.shared.plain(line.by, committee: committee))
                    if let note { Text("· \(note)") }
                    Spacer(minLength: 0)
                    Text(line.at, style: .relative)
                }
                .font(.caption2)
                .foregroundStyle(.secondary)
                .lineLimit(1)
            }
        }
    }
}

private struct CommitteeInfoPopover: View {
    let committee: String
    let roster: RosterCommittee?

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(committee).font(.headline)
            if let roster {
                if let chair = roster.chairDisplayName {
                    LabeledContent(String(localized: "Chair"), value: chair)
                }
                LabeledContent(String(localized: "Active members"), value: "\(roster.activeMembers)")
                LabeledContent(String(localized: "Pending"), value: "\(roster.pending)")
            }
        }
        .font(.subheadline)
        .padding()
        .frame(minWidth: 220)
    }
}

private struct CommitteeThreadRow: View {
    let thread: CommitteeThread
    let committee: String

    private var stateTint: Color {
        switch thread.state {
        case "archived": .gray
        case "suspended": .orange
        case "processing": .blue
        default: .green
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Text(Mentions.shared.plain(thread.title, committee: committee))
                    .font(.headline)
                    .foregroundStyle(thread.state == "archived" ? .secondary : .primary)
                    .lineLimit(2)
            }
            HStack(spacing: 6) {
                Text("#\(thread.root)").font(.caption2.monospaced())
                Text("·")
                Text(Mentions.shared.plain(thread.opener, committee: committee)).lineLimit(1)
                if let lastAt = thread.lastAt {
                    Spacer()
                    Text(lastAt, style: .relative)
                }
            }
            .font(.caption)
            .foregroundStyle(.secondary)
            HStack(spacing: 6) {
                Tag(thread.state, tint: stateTint)
                if let escalated = thread.escalatedTo {
                    Tag(Mentions.shared.plain(escalated, committee: committee), tint: .orange)
                } else if let waits = thread.waitsOn {
                    Tag(Mentions.shared.plain(waits, committee: committee), tint: .purple)
                }
            }
        }
        .padding(.vertical, 2)
    }
}

/// Conference detail on the shared conversation page (Markdown as on the
/// Mac), with a compact header + info popover, the convener's controls
/// (Start while convening, Adjourn while active) and a bottom composer.
struct ConferenceDetail: View {
    @Environment(CoreStore.self) private var store
    let id: String
    @State private var detail: ConferenceDetailView?
    @State private var problem: String?
    @State private var text = ""
    @State private var showInfo = false
    @State private var adjourning = false
    @State private var box = PageBox()
    @State private var bottomInset: CGFloat = 0

    private var state: String? { detail?.summary.state }

    var body: some View {
        ConversationView(content: detail.map { .conference($0) }, person: store.state?.person,
                         page: box.page, bottomInset: bottomInset + 12)
            .underBottomBars($bottomInset)
            .overlay {
                if detail == nil {
                    if let problem {
                        ContentUnavailableView(String(localized: "Cannot read this conference"),
                                               systemImage: "exclamationmark.bubble", description: Text(problem))
                    } else {
                        ProgressView()
                    }
                }
            }
            .safeAreaInset(edge: .bottom, spacing: 0) {
                if state == "adjourned" {
                    ComposerDock {
                        VStack(alignment: .leading, spacing: 4) {
                            Label(String(localized: "This conference is adjourned."), systemImage: "checkmark.seal")
                                .font(Theme.Fonts.label)
                                .foregroundStyle(Theme.onSurfaceVariant)
                            if let report = detail?.summary.report {
                                Text(Mentions.shared.plain(report.summary, committee: nil))
                                    .font(.footnote)
                                    .lineLimit(3)
                            }
                        }
                        .padding(14)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .floatingGlass(in: RoundedRectangle(cornerRadius: ComposerCard.cornerRadius, style: .continuous))
                    }
                } else if detail != nil {
                    ComposerDock {
                        controls
                    } card: {
                        ComposerCard(text: $text, placeholder: String(localized: "Post"), enabled: store.canControl) {
                            let body = text
                            var posted: ConferenceDetailView?
                            let ok = await store.control("conference") { core in
                                posted = try await core.postConferenceMessage(id: id, body: body)
                            }
                            if ok {
                                if text == body { text = "" }
                                detail = posted ?? detail
                            }
                        }
                    }
                }
            }
            .navigationTitle(detail?.summary.topic ?? "")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .principal) {
                    VStack(spacing: 1) {
                        Text(detail?.summary.topic ?? id)
                            .font(.headline)
                            .lineLimit(1)
                        if let summary = detail?.summary {
                            HStack(spacing: 4) {
                                Tag(summary.stateLabel, tint: summary.state == "adjourned" ? .gray : .blue)
                                Text(String(localized: "\(summary.seats.count) seats"))
                                    .font(.caption2)
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
                }
                ToolbarItemGroup(placement: .primaryAction) {
                    Button(String(localized: "Info"), systemImage: "info.circle") { showInfo = true }
                        .disabled(detail == nil)
                        .popover(isPresented: $showInfo) {
                            if let summary = detail?.summary {
                                ConferenceInfoPopover(summary: summary)
                                    .presentationCompactAdaptation(.popover)
                            }
                        }
                    Button(String(localized: "Refresh"), systemImage: "arrow.clockwise") {
                        Task { await load() }
                    }
                }
            }
            .sheet(isPresented: $adjourning) {
                AdjournSheet { summary, decisions in
                    let ok = await store.control("conference-adjourn") { core in
                        _ = try await core.adjournConference(id: id, summary: summary, decisions: decisions)
                    }
                    if ok { await load() }
                    return ok
                }
            }
            .task(id: id) { await load() }
    }

    /// Start (while convening) and Adjourn (while convening or in session):
    /// glass capsules just above the card.
    @ViewBuilder private var controls: some View {
        if state == "convening" || state == "in_session" {
            HStack(spacing: 8) {
                if state == "convening" {
                    Button {
                        Task {
                            let ok = await store.control("conference-start") { core in
                                _ = try await core.startConference(id: id)
                            }
                            if ok { await load() }
                        }
                    } label: {
                        Label(String(localized: "Start"), systemImage: "play.fill")
                    }
                    .buttonStyle(.pill(.filled))
                }
                Spacer(minLength: 0)
                Button { adjourning = true } label: {
                    Label(String(localized: "Adjourn"), systemImage: "stop.circle")
                }
                .buttonStyle(.pill(.glass))
            }
            .disabled(!store.canControl || store.busy.contains { $0.hasPrefix("conference-") })
        }
    }

    private func load() async {
        guard let core = store.core else { return }
        do {
            detail = try await core.conferenceDetail(id: id)
            problem = nil
        } catch {
            problem = store.describe(error)
        }
    }
}

/// Adjourning a conference: its summary and the decisions it reached, one
/// per line.
private struct AdjournSheet: View {
    @Environment(\.dismiss) private var dismiss
    let adjourn: (String, [String]) async -> Bool
    @State private var summary = ""
    @State private var decisions = ""
    @State private var working = false

    var body: some View {
        NavigationStack {
            Form {
                Section(String(localized: "Summary")) {
                    TextField(String(localized: "What the conference concluded"), text: $summary, axis: .vertical)
                        .lineLimit(3...8)
                }
                Section {
                    TextField(String(localized: "One decision per line"), text: $decisions, axis: .vertical)
                        .lineLimit(2...8)
                } header: {
                    Text(String(localized: "Decisions"))
                }
            }
            .navigationTitle(String(localized: "Adjourn"))
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(String(localized: "Cancel")) { dismiss() }
                }
                ToolbarItem(placement: .confirmationAction) {
                    if working {
                        ProgressView()
                    } else {
                        Button(String(localized: "Adjourn")) {
                            let lines = decisions.split(whereSeparator: \.isNewline)
                                .map { $0.trimmingCharacters(in: .whitespaces) }
                                .filter { !$0.isEmpty }
                            let text = summary.trimmingCharacters(in: .whitespacesAndNewlines)
                            working = true
                            Task {
                                let ok = await adjourn(text, lines)
                                working = false
                                if ok { dismiss() }
                            }
                        }
                        .disabled(summary.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                }
            }
        }
        .presentationDetents([.medium, .large])
    }
}

private struct ConferenceInfoPopover: View {
    let summary: ConferenceSummaryView

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(summary.topic).font(.headline)
            LabeledContent(String(localized: "ID"), value: summary.id)
                .font(.caption.monospaced())
            LabeledContent(String(localized: "Convener"), value: Mentions.shared.plain(summary.convener, committee: nil))
            LabeledContent(String(localized: "Round"), value: "\(summary.round)")
            if let report = summary.report {
                Divider()
                Text(String(localized: "Report")).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                Text(Mentions.shared.plain(report.summary, committee: nil)).font(.caption)
            }
            if !summary.seats.isEmpty {
                Divider()
                Text(String(localized: "Seats")).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
                ForEach(summary.seats, id: \.target) { seat in
                    HStack {
                        Text(seat.target).font(.caption.weight(.medium))
                        Spacer()
                        Tag(seat.statusLabel, tint: seat.status == "seated" ? .green : .orange)
                    }
                }
            }
        }
        .font(.subheadline)
        .padding()
        .frame(minWidth: 260)
    }
}

private struct IOSPrivateMembersSheet: View {
    @Environment(CoreStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    let committee: String

    private var info: PrivateCommitteeInfo? { store.privateInfo(committee) }
    private var members: [String] { info?.members.sorted() ?? [] }
    private var owner: String? { info?.owner }
    private var candidates: [String] {
        let current = Set(members)
        return (store.state?.people ?? []).filter { !current.contains($0) }.sorted()
    }

    var body: some View {
        List {
            Section(String(localized: "Allowed Members")) {
                ForEach(members, id: \.self) { member in
                    HStack {
                        Text(member)
                        if member == owner {
                            Spacer()
                            Text(String(localized: "Owner"))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                    }
                    .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                        if member != owner && store.canControl {
                            Button(String(localized: "Remove"), role: .destructive) {
                                Task { await store.removePrivateMember(committee, member: member) }
                            }
                        }
                    }
                }
            }

            if !candidates.isEmpty && store.canSpeak {
                Section(String(localized: "Add Member")) {
                    ForEach(candidates, id: \.self) { person in
                        Button {
                            Task { await store.addPrivateMember(committee, member: person) }
                        } label: {
                            Label(person, systemImage: "person.badge.plus")
                        }
                        .disabled(store.busy.contains("privacy-member:\(committee):\(person)"))
                    }
                }
            }
        }
        .navigationTitle(committee)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .cancellationAction) {
                Button(String(localized: "Done")) { dismiss() }
            }
        }
    }
}
