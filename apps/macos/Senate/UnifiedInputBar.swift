import AppKit
import PhotosUI
import SenateCore
import SwiftUI
import UniformTypeIdentifiers

/// The shown page's bottom inset, bottom-up: the input bar 12 above
/// the edge, the task capsules 8 above it, and the one slot above them: an
/// opened reply, a change waiting for confirmation, or a short receipt.
/// Collapsed with nothing to show it takes no height; collapsed with
/// tasks, only the capsules stand at the edge.
struct UnifiedBottomBar: View {
    @Bindable var store: CoreStore
    @State private var width: CGFloat = 0
    @State private var capsuleX: [UUID: CGFloat] = [:]
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    nonisolated static let space = "unified-bottom-bar"
    static let maxWidth = Theme.composerWidth
    /// Narrower Content: 12 at the sides, two capsules.
    static let narrowWidth: CGFloat = 520
    static let previewWidth: CGFloat = 360
    /// The input card's corner; what stands just above it (a session's
    /// permission prompt) curves the same.
    static let cardRadius: CGFloat = 22

    /// The side margin at a content width: 12 when narrow, else 20.
    static func margin(width: CGFloat) -> CGFloat {
        width > 0 && width < narrowWidth ? 12 : 20
    }

    var body: some View {
        let input = store.input
        let narrow = width > 0 && width < Self.narrowWidth
        let margin = Self.margin(width: width)
        let target = store.inputTarget
        let strip = input.stripTasks
        let hidden = input.tasks.filter(\.hidden)
        let showsStrip = !strip.isEmpty || (target != nil && !hidden.isEmpty)
        let inner = min(max(width - 2 * margin, 0), Self.maxWidth)
        let slot = input.slot
        VStack(alignment: .leading, spacing: 8) {
            switch slot {
            case let .reply(id)?:
                if let task = input.task(id) {
                    ReplyPreview(store: store, task: task)
                        .padding(.leading, min(capsuleX[id] ?? 0, max(inner - Self.previewWidth, 0)))
                        .transition(.opacity)
                }
            case let .proposal(proposal)?:
                ProposalPreview(store: store, proposal: proposal)
                    .transition(.opacity)
            case let .receipt(receipt)?:
                ReceiptBar(store: store, receipt: receipt)
                    .transition(.opacity)
            case nil:
                EmptyView()
            }
            if showsStrip {
                TaskStrip(store: store, tasks: strip, hidden: hidden, limit: narrow ? 2 : 3, capsuleX: $capsuleX)
            }
            if let target {
                InputBarView(store: store, target: target, narrow: narrow)
                    .transition(.opacity)
            }
        }
        .coordinateSpace(.named(Self.space))
        .frame(maxWidth: Self.maxWidth, alignment: .leading)
        .padding(.horizontal, margin)
        .padding(.bottom, target != nil || showsStrip || slot != nil ? 12 : 0)
        .frame(maxWidth: .infinity)
        .opacity(store.quickJumpShown ? 0 : 1)
        .allowsHitTesting(!store.quickJumpShown)
        .accessibilityHidden(store.quickJumpShown)
        .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { width = $0 }
        .animation(reduceMotion ? nil : .snappy(duration: 0.18), value: target)
        .animation(reduceMotion ? nil : .snappy(duration: 0.18), value: slot)
        .animation(reduceMotion ? nil : .easeOut(duration: 0.14), value: store.quickJumpShown)
    }
}

// MARK: - The input bar

/// One glass card, two rows: the editor across the top (attachments above
/// it); below, `+` (attach files/photos when supported, plus New Task), the
/// target menu, then where a continued task came from (or why it cannot send)
/// and Send. An `@` word opens the completion list above the card.
private struct InputBarView: View {
    @Bindable var store: CoreStore
    let target: InputTarget
    let narrow: Bool
    @State private var editorHeight: CGFloat = Self.minEditor
    @State private var isComposing = false
    @State private var photosPickerShown = false
    @State private var pickedPhotos: [PhotosPickerItem] = []
    @State private var isDropTargeted = false

    static let fontSize: CGFloat = 14
    static let verticalInset: CGFloat = 3
    static let minEditor = ComposerTextView.height(lines: 1, fontSize: fontSize, verticalInset: verticalInset)
    static let maxEditor = ComposerTextView.height(lines: 6, fontSize: fontSize, verticalInset: verticalInset)
    static let cornerRadius = UnifiedBottomBar.cardRadius

    private var key: DraftKey { store.draftKey(target) }

    private var attachments: Binding<[Attachment]> {
        Binding(get: { store.draft(for: target).attachments }, set: { files in
            var draft = store.draft(for: target)
            draft.attachments = files
            store.setDraft(draft, for: target)
        })
    }

    private var intake: AttachmentIntake {
        AttachmentIntake(attachments: attachments, refused: { store.actionError = $0 })
    }

    var body: some View {
        let draft = store.draft(for: target)
        let busy = store.inputBusy(target)
        let blocked = store.inputBlockReason(target)
        let takesFiles = store.inputTakesAttachments(target)
        let ready = blocked == nil && MessageComposer.canSend(
            draft.text, busy: busy, online: store.state.online, composing: isComposing,
            attachments: takesFiles ? draft.attachments.count : 0)
        let completion = isComposing ? nil : store.mentionCompletion
        VStack(alignment: .leading, spacing: 8) {
            if takesFiles, !draft.attachments.isEmpty {
                AttachmentChips(attachments: attachments)
            }
            editor(draft)
            HStack(spacing: 4) {
                Menu {
                    if takesFiles {
                        Button(action: chooseFiles) {
                            Label(LFallback("input.attach_files", "Attach Files…"), systemImage: "paperclip")
                        }
                        Button { photosPickerShown = true } label: {
                            Label(LFallback("input.attach_photos", "Photos…"), systemImage: "photo.on.rectangle.angled")
                        }
                        Divider()
                    }
                    Button { store.startNewTask() } label: {
                        Label(LFallback("input.new_task_button", "New Task"), systemImage: "plus.bubble")
                    }
                } label: {
                    Image(systemName: "plus")
                        .font(.system(size: 13, weight: .medium))
                        .frame(width: 28, height: 28)
                        .contentShape(Rectangle())
                }
                .menuStyle(.borderlessButton)
                .menuIndicator(.hidden)
                .fixedSize()
                .help(LFallback("input.add", "Add"))
                .accessibilityLabel(LFallback("input.add", "Add"))
                .accessibilityIdentifier("input-add-menu")
                TargetMenu(store: store, target: target, narrow: narrow)
                Spacer(minLength: 8)
                if let status = blocked ?? store.inputCaption(target) {
                    Text(verbatim: status)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .help(status)
                }
                sendButton(ready: ready, busy: busy, blocked: blocked)
            }
        }
        .padding(.horizontal, 14)
        .padding(.top, 12)
        .padding(.bottom, 8)
        .frame(maxWidth: Theme.composerWidth)
        .glassEffect(.regular, in: RoundedRectangle(cornerRadius: Self.cornerRadius, style: .continuous))
        .overlay {
            if isDropTargeted && takesFiles {
                RoundedRectangle(cornerRadius: Self.cornerRadius, style: .continuous)
                    .strokeBorder(Color.accentColor, lineWidth: 1.5)
                    .allowsHitTesting(false)
            }
        }
        // A zero-height anchor on the card's top edge; the list stands on
        // it, 8 above, over the page (not laid out with it).
        .overlay(alignment: .topLeading) {
            Color.clear
                .frame(height: 0)
                .overlay(alignment: .bottomLeading) {
                    if let completion {
                        MentionPopup(store: store, completion: completion)
                            .padding(.leading, 8)
                            .padding(.bottom, 8)
                            .fixedSize()
                            .transition(.opacity)
                    }
                }
        }
        .onDrop(of: takesFiles ? [.fileURL, .image] : [], isTargeted: $isDropTargeted) { intake.take($0) }
        .photosPicker(
            isPresented: $photosPickerShown,
            selection: $pickedPhotos,
            maxSelectionCount: 10,
            matching: .images
        )
        .onChange(of: pickedPhotos) { _, items in
            guard !items.isEmpty else { return }
            pickedPhotos = []
            let targetIntake = intake
            Task {
                for (index, item) in items.enumerated() {
                    guard let data = try? await item.loadTransferable(type: Data.self) else { continue }
                    targetIntake.takePhoto(
                        data,
                        contentType: item.supportedContentTypes.first,
                        index: items.count > 1 ? index + 1 : nil
                    )
                }
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("unified-input-bar")
    }

    private func editor(_ draft: ComposerDraft) -> some View {
        ComposerTextView(
            text: Binding(get: { store.draft(for: target).text }, set: { store.setDraftText($0, for: target) }),
            height: $editorHeight,
            isComposing: $isComposing,
            label: store.inputLabel(target),
            accessibilityHelp: store.inputDetail(target),
            acceptsAttachments: store.inputTakesAttachments(target),
            // Summoned, it takes the keyboard as it appears; on a
            // conversation page reading keeps it.
            autofocus: store.inputPresence == .summoned,
            maximumHeight: Self.maxEditor,
            onEscape: { store.escapeInput() == .temporary },
            onNew: nil,
            onEmptyTab: nil,
            onSend: { store.sendInput() },
            onPasteFiles: { intake.takeFiles($0) },
            onPasteImages: { intake.takeImages($0) },
            onDragHover: { isDropTargeted = $0 },
            fontSize: Self.fontSize,
            minimumHeight: Self.minEditor,
            verticalInset: Self.verticalInset,
            identity: AnyHashable(key),
            selection: Binding(get: { store.draft(for: target).selection }, set: { range in
                var draft = store.draft(for: target)
                draft.selection = range
                store.setDraft(draft, for: target)
            }),
            focusToken: store.input.focusRequests,
            onTab: { store.acceptMention() },
            onMove: { store.moveMention($0) },
            onAccept: { store.acceptMention() }
        )
        .frame(height: editorHeight)
        .overlay(alignment: .topLeading) {
            if draft.text.isEmpty && !isComposing {
                Text(verbatim: store.inputPlaceholder(target))
                    .font(.system(size: Self.fontSize))
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .lineLimit(1)
                    .padding(.leading, 5)
                    .padding(.top, Self.verticalInset)
                    .allowsHitTesting(false)
                    .accessibilityHidden(true)
            }
        }
    }

    private func sendButton(ready: Bool, busy: Bool, blocked: String?) -> some View {
        Button { store.sendInput() } label: {
            Group {
                if busy {
                    ProgressView().controlSize(.small)
                } else {
                    Image(systemName: "arrow.up")
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(ready ? Theme.onPrimary : Theme.onSurfaceVariant)
                }
            }
            .frame(width: 32, height: 32)
            .background(ready ? Theme.primary : Theme.containerHigh, in: Circle())
            .contentShape(Circle())
        }
        .buttonStyle(.plain)
        .disabled(!ready)
        .help(blocked ?? LFallback("inbox.send_return_help", "Send (Return; Shift+Return for newline)"))
        .accessibilityLabel(LFallback("input.send_to", "Send to %@", store.inputDetail(target)))
    }

    private func chooseFiles() {
        let panel = NSOpenPanel()
        panel.allowsMultipleSelection = true
        // Files and folders; a package (`.xcresult`, `.app`) goes whole.
        panel.canChooseFiles = true
        panel.canChooseDirectories = true
        panel.treatsFilePackagesAsDirectories = false
        if panel.runModal() == .OK { intake.takeFiles(panel.urls) }
    }
}

/// A role's icon in its color: ✦ the Secretary (accent), a crown a chair
/// (amber), a terminal a senator, three people a conference.
struct RoleIcon: View {
    let role: InputRole

    var body: some View {
        Image(systemName: role.symbol)
            .foregroundStyle(role.tint)
            .accessibilityHidden(true)
    }
}

/// `✦ Secretary ⌄` / `♛ lead ⌄`: one flat menu, by section: the page's own
/// target, the Secretary, the page's committee (chair first), everyone else
/// live, then tasks to continue. Each row has its role's icon.
private struct TargetMenu: View {
    let store: CoreStore
    let target: InputTarget
    let narrow: Bool

    static let othersShown = 12

    var body: some View {
        let candidates = store.mentionCandidates
        let listed = Set(candidates.map(\.target))
        let here = store.secretaryContext?.committee
        let people = candidates.dropFirst()
        let committee = people.filter { here != nil && $0.committee == here }
        let others = people.filter { here == nil || $0.committee != here }
        let recent = store.input.tasks.suffix(5).reversed().filter { target != .task($0.id) }
        var extras: [InputTarget] = []
        if let own = store.pageTarget, store.inputPresence == .persistent { extras.append(own) }
        if !extras.contains(target) { extras.append(target) }
        let unlisted = extras.filter { !listed.contains($0) }
        let role = store.inputRole(target)
        return Menu {
            ForEach(unlisted, id: \.self) { choice in
                item(choice, title: store.inputDetail(choice), role: store.inputRole(choice))
            }
            if let secretary = candidates.first {
                Section(L("sidebar.secretary")) {
                    item(secretary.target, title: store.inputDetail(secretary.target), role: .secretary)
                }
            }
            if let here, !committee.isEmpty {
                Section(here) {
                    ForEach(committee) { item($0.target, title: $0.name, role: $0.role) }
                }
            }
            if !others.isEmpty {
                Section(LFallback("input.others_section", "Others")) {
                    ForEach(others.prefix(Self.othersShown)) { candidate in
                        item(candidate.target, title: candidate.committee.map { "\(candidate.name) · \($0)" } ?? candidate.name,
                             role: candidate.role)
                    }
                }
            }
            if !recent.isEmpty {
                Section(LFallback("input.continue_section", "Continue")) {
                    ForEach(Array(recent)) { task in
                        Button {
                            store.continueTask(task.id)
                        } label: {
                            Label(store.inputDetail(.task(task.id)), systemImage: store.inputRole(task.recipient).symbol)
                        }
                    }
                }
            }
        } label: {
            // One text, so the menu keeps its order: `✦ Secretary ⌄`.
            Text("\(Text(Image(systemName: role.symbol)).foregroundStyle(role.tint)) \(Text(verbatim: Self.clip(store.inputTitle(target), narrow: narrow))) \(Text(Image(systemName: "chevron.down")).font(.system(size: 9, weight: .semibold)).foregroundStyle(.secondary))")
                .font(.callout.weight(.medium))
                .lineLimit(1)
        }
        .menuStyle(.borderlessButton)
        .menuIndicator(.hidden)
        .fixedSize()
        .frame(minWidth: 56, minHeight: 28, maxHeight: 28, alignment: .leading)
        .padding(.horizontal, 4)
        .help(store.inputDetail(target))
        .accessibilityLabel(LFallback("input.recipient", "Recipient"))
        .accessibilityValue(store.inputDetail(target))
        .accessibilityIdentifier("input-target-menu")
    }

    /// Usually 56–144 wide, 112 at most when narrow.
    static func clip(_ title: String, narrow: Bool) -> String {
        let limit = narrow ? 12 : 18
        return title.count > limit ? title.prefix(limit - 1) + "…" : title
    }

    /// The current target checked.
    private func item(_ choice: InputTarget, title: String, role: InputRole) -> some View {
        Toggle(isOn: Binding(get: { choice == target }, set: { _ in
            store.chooseInputTarget(choice == store.pageTarget ? nil : choice)
        })) {
            Label(title, systemImage: role.symbol)
        }
    }
}

/// The `@` list, above the card: role icon, name, committee; the picked row
/// tinted. ↑/↓ pick, Tab or Return (or a click) choose, Esc closes.
private struct MentionPopup: View {
    let store: CoreStore
    let completion: MentionCompletion

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            ForEach(Array(completion.candidates.enumerated()), id: \.element.id) { index, candidate in
                let picked = index == completion.selected
                Button { store.acceptMention(candidate) } label: {
                    HStack(spacing: 8) {
                        RoleIcon(role: candidate.role)
                            .frame(width: 18)
                        Text(verbatim: candidate.name)
                            .foregroundStyle(Theme.onSurface)
                            .lineLimit(1)
                        if let committee = candidate.committee {
                            Text(verbatim: committee)
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                        }
                        Spacer(minLength: 0)
                    }
                    .font(.callout)
                    .padding(.horizontal, 8)
                    .frame(height: 28)
                    .background(picked ? Theme.primary.opacity(0.16) : .clear,
                                in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(candidate.committee.map { "\(candidate.name), \($0)" } ?? candidate.name)
                .accessibilityAddTraits(picked ? .isSelected : [])
            }
        }
        .padding(6)
        .frame(width: 280, alignment: .leading)
        .glassEffect(.regular, in: .rect(cornerRadius: 14, style: .continuous))
        .accessibilityElement(children: .contain)
        .accessibilityLabel(LFallback("input.mention_list", "Mention"))
        .accessibilityIdentifier("mention-completion")
    }
}

// MARK: - Task capsules

/// The tasks under way, in the order they were made, aligned with the
/// bar's leading edge: as many as fit (3 wide, 2 narrow), the rest and the
/// hidden ones in `+N`.
private struct TaskStrip: View {
    let store: CoreStore
    let tasks: [InputTask]
    let hidden: [InputTask]
    let limit: Int
    @Binding var capsuleX: [UUID: CGFloat]

    var body: some View {
        let shown = Array(tasks.prefix(limit))
        let overflow = Array(tasks.dropFirst(limit))
        GlassEffectContainer(spacing: 4) {
            HStack(spacing: 6) {
                ForEach(shown) { task in
                    TaskCapsule(store: store, task: task, title: Self.title(task, among: tasks))
                        .onGeometryChange(for: CGFloat.self) {
                            $0.frame(in: .named(UnifiedBottomBar.space)).minX
                        } action: { capsuleX[task.id] = $0 }
                }
                if !overflow.isEmpty || !hidden.isEmpty {
                    Menu {
                        ForEach(overflow) { task in
                            Button(Self.title(task, among: tasks)) { store.input.togglePreview(task.id) }
                        }
                        if !hidden.isEmpty {
                            Section(LFallback("input.hidden_tasks", "Hidden")) {
                                ForEach(hidden) { task in
                                    Button(Self.title(task, among: tasks)) { store.input.togglePreview(task.id) }
                                }
                            }
                        }
                    } label: {
                        if overflow.isEmpty {
                            Image(systemName: "ellipsis")
                        } else {
                            Text(verbatim: "+\(overflow.count)")
                        }
                    }
                    .menuStyle(.button)
                    .buttonStyle(.plain)
                    .menuIndicator(.hidden)
                    .fixedSize()
                    .font(.caption.weight(.medium))
                    .padding(.horizontal, 10)
                    .frame(height: 26)
                    .glassEffect(.regular.interactive(), in: .capsule)
                    .frame(height: 32)
                    .accessibilityLabel(LFallback("input.more_tasks", "More tasks"))
                }
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(LFallback("input.tasks", "Tasks"))
    }

    /// Its recipient; with the committee when two share a name, with the
    /// thread when one recipient has two.
    static func title(_ task: InputTask, among tasks: [InputTask]) -> String {
        let full = fullTitle(task, among: tasks)
        return full.count > 24 ? full.prefix(23) + "…" : full
    }

    private static func fullTitle(_ task: InputTask, among tasks: [InputTask]) -> String {
        let same = tasks.filter { $0.id != task.id && $0.recipient.name == task.recipient.name }
        guard !same.isEmpty else { return task.recipient.name }
        if same.allSatisfy({ $0.recipient == task.recipient }) {
            return task.root.map { "\(task.recipient.name) · #\($0)" } ?? task.recipient.name
        }
        let committee = task.committee ?? task.recipient.committee
        return committee.map { "\(task.recipient.name) · \($0)" } ?? task.recipient.name
    }
}

private struct TaskCapsule: View {
    let store: CoreStore
    let task: InputTask
    let title: String
    @State private var hovering = false
    @FocusState private var focused: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        let selected = store.input.preview == .reply(task.id)
        HStack(spacing: 2) {
            // The status in a fixed place; hovered or focused, Hide there.
            ZStack {
                if hovering || focused {
                    Button { store.input.hide(task.id) } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: 9, weight: .semibold))
                            .frame(width: 24, height: 24)
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .help(LFallback("input.hide", "Hide (keeps following it)"))
                    .accessibilityLabel(LFallback("input.hide", "Hide (keeps following it)"))
                } else {
                    TaskStatusGlyph(task: task)
                }
            }
            .frame(width: 24, height: 24)
            Button { store.input.togglePreview(task.id) } label: {
                HStack(spacing: 4) {
                    if task.recipient.isSecretary {
                        // Breathes while the Secretary works on it.
                        Image(systemName: "sparkle")
                            .symbolEffect(.breathe, options: .repeat(.continuous),
                                          isActive: task.status.working && !reduceMotion)
                            .accessibilityHidden(true)
                    }
                    Text(verbatim: title).lineLimit(1)
                }
                .frame(height: 26)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .focused($focused)
            // Hide from the keyboard too, where the hover ✕ is out of reach.
            .onKeyPress(.delete) {
                store.input.hide(task.id)
                return .handled
            }
            .help(TaskStatusGlyph.describe(task))
            .accessibilityLabel(title)
            .accessibilityValue(TaskStatusGlyph.describe(task))
            .accessibilityAddTraits(selected ? .isSelected : [])
            .accessibilityAction(named: LFallback("input.hide", "Hide (keeps following it)")) {
                store.input.hide(task.id)
            }
        }
        .font(.caption.weight(.medium))
        .padding(.leading, 4)
        .padding(.trailing, 10)
        .frame(height: 26)
        .glassEffect(selected ? .regular.tint(Theme.primary.opacity(0.2)).interactive() : .regular.interactive(),
                     in: .capsule)
        // Visible 26, hit 32.
        .padding(.vertical, 3)
        .contentShape(Rectangle())
        .onTapGesture { store.input.togglePreview(task.id) }
        .onHover { hovering = $0 }
    }
}

/// Working: a slow ring (still, with Reduce Motion). Unread: a dot. Error:
/// `exclamationmark.circle`. Waiting on the person: a hand.
private struct TaskStatusGlyph: View {
    let task: InputTask
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        Group {
            if task.unread && !task.status.failed && !task.needsDecision && !task.status.working {
                Circle().fill(Theme.primary).frame(width: 7, height: 7)
            } else {
                // One image, so a change of state morphs in place.
                Image(systemName: symbol)
                    .foregroundStyle(tint)
                    .contentTransition(.symbolEffect(.replace))
                    .symbolEffect(.rotate, options: .repeat(.continuous).speed(0.3),
                                  isActive: task.status.working)
                    .symbolEffect(.wiggle, options: .nonRepeating, isActive: task.needsDecision)
                    .symbolEffectsRemoved(reduceMotion)
            }
        }
        .font(.system(size: 11, weight: .medium))
        .animation(reduceMotion ? nil : .default, value: symbol)
        .accessibilityHidden(true)
    }

    private var symbol: String {
        if task.status.failed { return "exclamationmark.circle" }
        if task.needsDecision { return "hand.raised" }
        if task.status.working { return "circle.dotted" }
        return "checkmark"
    }

    private var tint: Color {
        if task.status.failed { return Theme.danger }
        if task.needsDecision { return Theme.attention }
        if task.status.working { return .primary }
        return .secondary
    }

    static func describe(_ task: InputTask) -> String {
        if case let .error(message) = task.status { return message }
        if task.needsDecision { return L("secretary.overlay.needs_input") }
        if task.status.working { return WorkingVerb.text(seed: task.id.uuidString) }
        if task.unread { return L("secretary.overlay.reply_ready") }
        return L("status.idle")
    }
}

// MARK: - Reply preview

/// One task's reply, read-only, 8 above its capsule: who, where, which
/// thread; up to three lines; Open thread and Continue thread.
private struct ReplyPreview: View {
    let store: CoreStore
    let task: InputTask

    var body: some View {
        let header = [task.recipient.name, task.committee ?? task.recipient.committee, task.root.map { "#\($0)" }]
            .compactMap { $0 }.joined(separator: " · ")
        VStack(alignment: .leading, spacing: 6) {
            Text(verbatim: header)
                .font(.caption.weight(.medium))
                .foregroundStyle(.secondary)
                .lineLimit(1)
            Group {
                if let text {
                    Text(verbatim: text)
                        .textSelection(.enabled)
                } else {
                    // Sent, and nothing heard yet: the TUI's working verb.
                    WorkingVerbText(seed: task.id.uuidString)
                        .foregroundStyle(.secondary)
                }
            }
            .font(.callout)
            .foregroundStyle(task.status.failed ? Theme.danger : Theme.onSurface)
            .lineLimit(3)
            .fixedSize(horizontal: false, vertical: true)
            HStack(spacing: 12) {
                Button(LFallback("input.open_thread", "Open Thread")) { store.openTaskThread(task.id) }
                    .disabled(task.root == nil)
                Button(LFallback("input.continue_thread", "Continue Thread")) { store.continueTask(task.id) }
            }
            .buttonStyle(.borderless)
            .controlSize(.small)
        }
        .padding(12)
        .frame(maxWidth: UnifiedBottomBar.previewWidth, alignment: .leading)
        .glassEffect(.regular, in: .rect(cornerRadius: 16, style: .continuous))
        .onExitCommand { store.input.closePreview() }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(header)
        .accessibilityIdentifier("task-reply-preview")
    }

    /// What it says; nil while it works with nothing to show yet.
    private var text: String? {
        if let reply = task.activity?.reply { return reply }
        if case let .error(message) = task.status { return message }
        if let reason = task.activity?.reason {
            return reason.isEmpty ? L("secretary.overlay.needs_input") : reason
        }
        if let progress = task.activity?.progress { return progress }
        switch task.status {
        case .sending: return L("secretary.overlay.sending")
        case .waiting: return nil
        default: return task.prompt ?? ""
        }
    }
}

// MARK: - App control: receipts and confirmations

/// One line, 28–32 high: what app control did, with Undo / Back while the
/// view is still as it left it. It fades after about 4 seconds, held while
/// hovered or focused; a question (which one?) stays until answered.
private struct ReceiptBar: View {
    let store: CoreStore
    let receipt: ActionReceipt
    @State private var hovering = false
    @FocusState private var focused: Bool

    static let lifetime = Duration.seconds(4)

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: symbol)
                .foregroundStyle(tint)
                .accessibilityHidden(true)
            Text(verbatim: receipt.text)
                .lineLimit(1)
                .truncationMode(.middle)
            if let undo = receipt.undo, store.canUndo(receipt) {
                Button(undo.label) { store.undo(receipt) }
                    .focused($focused)
            }
            ForEach(Array(receipt.choices.enumerated()), id: \.offset) { _, choice in
                Button(choice.title) { store.choose(choice, from: receipt) }
                    .focused($focused)
            }
            if !receipt.fades {
                Button {
                    store.input.dismissReceipt(receipt.id)
                } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 9, weight: .semibold))
                        .frame(width: 24, height: 24)
                        .contentShape(Rectangle())
                }
                .help(L("a11y.dismiss"))
                .accessibilityLabel(L("a11y.dismiss"))
            }
        }
        .buttonStyle(.borderless)
        .font(.callout)
        .padding(.horizontal, 12)
        .frame(minHeight: 28, maxHeight: 32)
        .glassEffect(.regular, in: .capsule)
        .onHover { hovering = $0 }
        .onExitCommand { store.input.dismissReceipt(receipt.id) }
        .task(id: receipt.id) {
            AccessibilityNotification.Announcement(receipt.text).post()
            guard receipt.fades else { return }
            var left = Self.lifetime
            let tick = Duration.milliseconds(250)
            while left > .zero {
                try? await Task.sleep(for: tick)
                if Task.isCancelled { return }
                if !hovering && !focused { left -= tick }
            }
            store.input.dismissReceipt(receipt.id)
        }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("action-receipt")
    }

    private var symbol: String {
        switch receipt.tone {
        case .success: "checkmark"
        case .info: "questionmark.circle"
        case .failure: "exclamationmark.circle"
        }
    }

    private var tint: Color {
        switch receipt.tone {
        case .success: Theme.primary
        case .info: .secondary
        case .failure: Theme.danger
        }
    }
}

/// A change waiting for the person: the verb, its real objects and count,
/// where it was asked from, what follows, and Cancel / the exact action.
/// Only a click (or a focused press) on the action runs it; Return in the
/// editor never does. Confirmed, it is spent at once.
private struct ProposalPreview: View {
    let store: CoreStore
    let proposal: SecretaryProposal
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    /// Counts the changes put here: the hand wiggles once for each.
    @State private var arrivals = 0

    static let shownTargets = 3

    var body: some View {
        let source = proposal.source.detail ?? proposal.source.place.receiptTitle
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 4) {
                Image(systemName: "hand.raised")
                    .foregroundStyle(Theme.attention)
                    .symbolEffect(.wiggle, value: arrivals)
                    .symbolEffectsRemoved(reduceMotion)
                    .accessibilityHidden(true)
                Text(verbatim: LFallback("app.proposal.from", "From %@", source))
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            .font(.caption.weight(.medium))
            .foregroundStyle(.secondary)
            if let note = proposal.note {
                Text(verbatim: note).font(.caption).foregroundStyle(Theme.attention)
            }
            Text(verbatim: "\(proposal.verb)?")
                .font(.callout.weight(.semibold))
            VStack(alignment: .leading, spacing: 2) {
                ForEach(Array(proposal.targets.prefix(Self.shownTargets).enumerated()), id: \.offset) { _, line in
                    Text(verbatim: line).lineLimit(1).truncationMode(.middle)
                }
                if proposal.targets.count > Self.shownTargets {
                    Text(verbatim: LFallback("app.proposal.more", "+%lld more", proposal.targets.count - Self.shownTargets))
                        .foregroundStyle(.secondary)
                }
            }
            .font(.callout)
            .textSelection(.enabled)
            Text(verbatim: proposal.impact)
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            HStack(spacing: 8) {
                Spacer(minLength: 0)
                Button(LFallback("link.cancel", "Cancel"), role: .cancel) { store.cancelProposal(proposal.id) }
                    .disabled(proposal.confirmed)
                if destructive {
                    Button(role: .destructive) {
                        Task { await store.confirmProposal(proposal.id) }
                    } label: {
                        confirmLabel
                    }
                    .buttonStyle(.bordered)
                    .disabled(proposal.confirmed)
                    .accessibilityLabel("\(proposal.verb): \(proposal.target)")
                    .accessibilityIdentifier("proposal-confirm")
                } else {
                    Button {
                        Task { await store.confirmProposal(proposal.id) }
                    } label: {
                        confirmLabel
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(Theme.primaryFill)
                    .disabled(proposal.confirmed)
                    .accessibilityLabel("\(proposal.verb): \(proposal.target)")
                    .accessibilityIdentifier("proposal-confirm")
                }
            }
            .controlSize(.small)
        }
        .padding(12)
        .frame(maxWidth: 480, alignment: .leading)
        .glassEffect(.regular, in: .rect(cornerRadius: 16, style: .continuous))
        .onExitCommand { store.cancelProposal(proposal.id) }
        .task(id: proposal.id) {
            arrivals += 1
            AccessibilityNotification.Announcement("\(proposal.verb)? \(proposal.target)").post()
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(LFallback("app.proposal.title", "Confirm"))
        .accessibilityIdentifier("action-proposal")
    }

    @ViewBuilder private var confirmLabel: some View {
        if proposal.confirmed {
            ProgressView().controlSize(.small)
        } else {
            Text(verbatim: proposal.verb)
        }
    }

    private var destructive: Bool {
        switch proposal.change {
        case let .approval(_, decision), let .prompt(_, decision): decision == .deny
        case let .session(_, verb): verb == .stop || verb == .forceStop
        case .archive: true
        }
    }
}

extension CoreStore.Place {
    /// A page's name where no context line was frozen (Inbox, History).
    var receiptTitle: String {
        switch self {
        case .section(.inbox): L("tab.inbox")
        case .section(.history): L("tab.history")
        case .secretary: L("sidebar.secretary")
        case let .committee(name), let .threads(name): name
        default: L("sidebar.secretary")
        }
    }
}
