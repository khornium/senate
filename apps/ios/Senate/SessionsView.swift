import SenateCore
import SwiftUI

struct SessionRow: View {
    @Environment(CoreStore.self) private var store
    let line: SessionLine
    var shortName = false

    var body: some View {
        HStack(spacing: 10) {
            StatusDot(status: line.status)
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 4) {
                    Text(shortName ? line.shortName : line.displayName).font(.headline)
                    if line.chair { Image(systemName: "star.fill").font(.caption2).foregroundStyle(.yellow) }
                    if line.unread > 0 { Tag("\(line.unread)", tint: .blue) }
                    if let machine = store.machineBadge(for: line) { MachineBadge(machine: machine) }
                }
                Text(line.title ?? line.statusLabel).font(.subheadline).foregroundStyle(.secondary).lineLimit(1)
                HStack(spacing: 4) {
                    Text(line.runtime)
                    if let model = line.model { Text("· \(model)") }
                    if let branch = line.branch { Text("· \(branch)") }
                }
                .font(.caption2.monospaced())
                .foregroundStyle(.secondary)
                .lineLimit(1)
            }
            Spacer()
            Text(line.lastActivity, style: .relative).font(.caption2).foregroundStyle(.secondary)
        }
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
        .foregroundStyle(machine.online ? AnyShapeStyle(.secondary) : AnyShapeStyle(.orange))
        .padding(.horizontal, 6)
        .padding(.vertical, 2)
        .background(.quaternary, in: Capsule())
        .fixedSize()
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(machine.online
            ? String(localized: "On \(machine.name)")
            : String(localized: "On \(machine.name) (offline)"))
    }
}

struct StatusDot: View {
    let status: SessionStatus

    var body: some View {
        Circle()
            .fill(color)
            .frame(width: 10, height: 10)
            .accessibilityLabel(String(describing: status))
    }

    private var color: Color {
        switch status {
        case .needsYou: .orange
        case .notResponding: .red
        case .working: .green
        case .unread: .blue
        case .idle: .gray
        case .paused: .yellow
        case .stopped: .secondary
        }
    }
}

/// A session's conversation, compact header, info popover, and composer.
struct SessionDetailView: View {
    let sessionId: String

    var body: some View {
        SessionDetailBody(sessionId: sessionId)
    }
}

/// Shared session conversation body used by both `SessionDetailView` and `SecretaryView`.
struct SessionDetailBody: View {
    @Environment(CoreStore.self) private var store
    @Environment(Router.self) private var router
    let sessionId: String
    var titleOverride: String? = nil
    var showsProfileButton = false

    @State private var follower = TimelineFollower()
    /// A thread opened from a reply pill or a Senate card, over the page.
    @State private var focusedThread: Router.ThreadRef?
    @State private var text = ""
    @State private var asking = false
    @State private var terminal: TerminalMode?
    @State private var mentions = false
    @State private var showInfo = false
    /// Photos, files and folders to send with the next note.
    @State private var attachments: [Attachment] = []
    @State private var pickingPhotos = false
    @State private var pickingFiles = false
    @State private var upload = UploadMeter()
    @State private var opener = RemoteFileOpener()

    private var line: SessionLine? {
        store.state?.groups.lazy.flatMap(\.sessions).first { $0.sessionId == sessionId }
    }

    private var shownTitle: String {
        titleOverride ?? line?.shortName ?? ""
    }

    var body: some View {
        ConversationView(
            content: follower.timeline.map { .session($0) },
            person: store.state?.person,
            openThread: { committee, root in focusedThread = Router.ThreadRef(committee: committee, root: root) },
            loadOlder: { Task { await follower.loadOlder() } },
            core: store.core,
            openFile: { [store, opener, sessionId] path in opener.open(path, sessionId: sessionId, store: store) }
        )
            .ignoresSafeArea(edges: .bottom)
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
            .safeAreaInset(edge: .top) {
                if let hosted = line?.hosted, hosted.promptAnswerable {
                    PromptRow(session: hosted)
                        .padding()
                        .background(.orange.opacity(0.12))
                }
            }
            .safeAreaInset(edge: .bottom) {
                VStack(spacing: 0) {
                    Picker(String(localized: "Kind"), selection: $asking) {
                        Text("Say").tag(false)
                        Text("Ask").tag(true)
                    }
                    .pickerStyle(.segmented)
                    .padding(.horizontal)
                    .padding(.top, 6)
                    if !attachments.isEmpty {
                        AttachmentStrip(attachments: $attachments, disabled: upload.running)
                    }
                    if upload.running {
                        UploadProgressView(meter: upload)
                            .padding(.horizontal)
                            .padding(.top, 4)
                    }
                    Composer(
                        text: $text,
                        placeholder: asking
                            ? String(localized: "Ask \(shownTitle)")
                            : String(localized: "Say to \(shownTitle)"),
                        canSend: store.canControl,
                        hasAttachments: !attachments.isEmpty
                    ) {
                        AttachmentMenu(
                            disabled: !store.canControl || upload.running,
                            photos: { pickingPhotos = true },
                            files: { pickingFiles = true },
                            paste: {
                                if let image = Attachment.pasted() { attachments.append(image) }
                                else { store.banner = String(localized: "There is no image on the clipboard.") }
                            }
                        )
                        .padding(.bottom, 4)
                    } send: {
                        await send()
                    }
                }
                .background(.bar)
                .attachmentDrop(enabled: store.canControl && !upload.running) { attachments += $0 }
            }
            .attachmentPickers(photos: $pickingPhotos, files: $pickingFiles) { attachments += $0 }
            .navigationTitle(shownTitle)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { toolbar }
            .task(id: sessionId) {
                guard let core = store.core else { return }
                await follower.follow(sessionId, committee: line?.committee, core: core) { [store] in store.state?.person }
            }
            .onDisappear { follower.stop() }
            .onAppear {
                if router.session == sessionId, let mode = router.terminal {
                    router.terminal = nil
                    terminal = mode
                }
            }
            .sheet(item: $focusedThread) { ref in
                ThreadSheet(ref: ref)
            }
            .sheet(item: $terminal) { mode in
                TerminalSheet(sessionId: sessionId, title: shownTitle, mode: mode)
            }
            .sheet(isPresented: $mentions) {
                MentionPicker { mention in
                    text += (text.isEmpty || text.hasSuffix(" ") ? "" : " ") + mention + " "
                    mentions = false
                }
            }
    }

    /// Say or ask what is written, with the staged attachments uploaded
    /// first (their progress over the composer).
    private func send() async {
        let body = text
        let question = asking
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

    @ToolbarContentBuilder
    private var toolbar: some ToolbarContent {
        if showsProfileButton {
            ToolbarItem(placement: .topBarLeading) {
                ProfileAvatarButton()
            }
        }
        ToolbarItem(placement: .principal) {
            VStack(spacing: 1) {
                HStack(spacing: 5) {
                    if let line { StatusDot(status: line.status) }
                    Text(shownTitle).font(.headline).lineLimit(1)
                    if line?.chair == true {
                        Image(systemName: "star.fill").font(.caption2).foregroundStyle(.yellow)
                    }
                }
                if let line {
                    HStack(spacing: 4) {
                        if let committee = line.committee, titleOverride == nil {
                            Text(committee).font(.caption2.monospaced()).foregroundStyle(.secondary)
                            Text("·").font(.caption2).foregroundStyle(.secondary)
                        }
                        Text(line.statusLabel).font(.caption2).foregroundStyle(.secondary).lineLimit(1)
                    }
                }
            }
        }
        ToolbarItemGroup(placement: .primaryAction) {
            if let line {
                Button(String(localized: "Info"), systemImage: "info.circle") { showInfo = true }
                    .popover(isPresented: $showInfo) {
                        SessionInfoPopover(line: line)
                            .presentationCompactAdaptation(.popover)
                    }
            }
            Button(String(localized: "Mention"), systemImage: "at") { mentions = true }
            Menu {
                if let hosted = line?.hosted {
                    Section(String(localized: "Terminal")) {
                        Button(String(localized: "Watch"), systemImage: "eye") { terminal = .watch }
                            .disabled(!store.canWatch || !hosted.running)
                        Button(String(localized: "Attach"), systemImage: "keyboard") { terminal = .attach }
                            .disabled(!store.canAttach || !hosted.running)
                    }
                    Section {
                        if hosted.paused {
                            lifecycle(String(localized: "Resume"), "play") { try await $0.resumeSession(label: hosted.label) }
                        } else if hosted.running {
                            lifecycle(String(localized: "Pause"), "pause") { try await $0.pauseSession(label: hosted.label) }
                        }
                        if hosted.running || hosted.paused {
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
            } label: {
                Image(systemName: "ellipsis.circle")
            }
        }
    }

    private func lifecycle(_ title: String, _ symbol: String, role: ButtonRole? = nil,
                           _ op: @escaping (any AppCoreProtocol) async throws -> Void) -> some View {
        Button(title, systemImage: symbol, role: role) {
            Task { await store.control(sessionId, op) }
        }
        .disabled(!store.canControl)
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
            HStack(spacing: 6) {
                StatusDot(status: line.status)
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

/// Who can be mentioned: the senators on the session's committee, the
/// Speaker, the committee.
struct MentionPicker: View {
    @Environment(CoreStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    let pick: (String) -> Void

    var body: some View {
        NavigationStack {
            List {
                ForEach(store.state?.groups ?? [], id: \.title) { group in
                    Section(group.title) {
                        ForEach(group.sessions, id: \.sessionId) { line in
                            Button {
                                pick(line.mention)
                            } label: {
                                LabeledContent(line.shortName, value: line.mention)
                            }
                        }
                    }
                }
            }
            .navigationTitle(String(localized: "Mention"))
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(String(localized: "Cancel")) { dismiss() }
                }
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
