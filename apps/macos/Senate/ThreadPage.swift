import AppKit
import SwiftUI
import UniformTypeIdentifiers
import SenateCore

/// One thread waiting on you, opened from the sidebar, the home view, the
/// menu bar or a notification: read it, reply as yourself, take it over, or
/// close it. It is read like a conversation: a centred column, what others
/// said as plain text, what you said in a bubble on your side, and the
/// reply box floating at the foot.
struct ThreadPage: View {
    @Bindable var store: CoreStore
    let row: InboxThread

    var body: some View {
        ThreadPageContent(store: store, row: row)
            .id(row.key)
    }
}

private struct ThreadPageContent: View {
    @Bindable var store: CoreStore
    let row: InboxThread
    @State private var confirmClose = false

    var body: some View {
        // The window's one editor (its bottom bar) replies here.
        VStack(spacing: 0) {
            Conversation(store: store, row: row)
        }
        .environment(\.mentionCommittee, row.committee)
        // Read again when something new is said in it.
        .task(id: "\(row.key)@\(row.updated)") { await store.loadThread(row) }
        .toolbar { toolbar }
        .sheet(isPresented: $confirmClose) {
            CloseThreadSheet(store: store, row: row, view: store.threadView(for: row))
        }
    }

    /// At the content's top right: the thread's state, and what can be done
    /// with the thread as a whole.
    @ToolbarContentBuilder private var toolbar: some ToolbarContent {
        let busy = store.isBusy(row.key)
        let awaiting = store.threadView(for: row)?.awaitingAcceptance ?? row.awaitingAcceptance
        ToolbarItem(placement: .navigation) {
            ThreadTitle(store: store, row: row, awaiting: awaiting, busy: busy)
        }
        // A title, on the window's ground: no glass behind it.
        .sharedBackgroundVisibility(.hidden)
        ToolbarSpacer(.flexible)
        ToolbarItemGroup(placement: .primaryAction) {
            if awaiting {
                Button { Task { await store.accept(row) } } label: {
                    Label(L("commissions.accept_close"), systemImage: "checkmark.circle")
                }
                .buttonStyle(.borderedProminent)
                .help(L("commissions.accept_close"))
                .disabled(busy || !store.state.online)
            }
            if awaiting {
                Button { Task { await store.take(row) } } label: {
                    Label(L("inbox.take"), systemImage: "hand.raised")
                }
                .help(L("inbox.take_help"))
                .disabled(row.takeover != nil || busy || !store.state.online)
            } else {
                Button { Task { await store.take(row) } } label: {
                    Label(L("inbox.take"), systemImage: "hand.raised")
                }
                // The page's one decisive action when not awaiting acceptance: tinted.
                .buttonStyle(.borderedProminent)
                .help(L("inbox.take_help"))
                .disabled(row.takeover != nil || busy || !store.state.online)
            }
            Menu {
                Button(role: .destructive) { confirmClose = true } label: {
                    Label(LFallback("inbox.close_ellipsis", "Close…"), systemImage: "xmark.circle")
                }
                    .disabled(busy || !store.state.online)
                Divider()
                Button(L("mention.copy", "#\(row.root)")) { Mentions.copyText("#\(row.root)") }
            } label: {
                Label(L("thread.more"), systemImage: "ellipsis")
            }
            .menuIndicator(.hidden)
        }
    }
}

/// Closing a thread, confirmed: what closing does, and room to write the
/// decision it settles. The note starts from what the thread says of
/// itself (its title, phase, artifacts) and is recorded as a committee
/// decision on close when non-empty.
struct CloseThreadSheet: View {
    let store: CoreStore
    let row: InboxThread
    let view: ThreadView?
    @State private var note: String
    @Environment(\.dismiss) private var dismiss

    init(store: CoreStore, row: InboxThread, view: ThreadView?) {
        self.store = store
        self.row = row
        self.view = view
        _note = State(initialValue: Self.draft(row: row, view: view))
    }

    /// `Decided: <title>`, then its phase and artifacts, one to a line.
    static func draft(row: InboxThread, view: ThreadView?) -> String {
        let title = Mentions.shared.plain(row.title, committee: row.committee)
        var lines = [L("close.note_decided", title)]
        if let phase = row.phase ?? view?.phase, !phase.isEmpty {
            lines.append("\(L("inspector.phase")): \(phase)")
        }
        let artifacts = row.artifacts.isEmpty ? view?.artifacts ?? [] : row.artifacts
        lines += artifacts.map { "\($0.label): \($0.value)" }
        lines.append("#\(row.root)")
        return lines.joined(separator: "\n")
    }

    var body: some View {
        let busy = store.isBusy(row.key)
        let trimmed = note.trimmingCharacters(in: .whitespacesAndNewlines)
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            VStack(alignment: .leading, spacing: Theme.Space.xs) {
                Text(verbatim: L("inbox.close_title", Mentions.shared.plain(row.title, committee: row.committee)))
                    .font(.headline)
                    .lineLimit(2)
                    .fixedSize(horizontal: false, vertical: true)
                Text(verbatim: L("inbox.close_message", row.committee))
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            VStack(alignment: .leading, spacing: 6) {
                HStack(alignment: .firstTextBaseline) {
                    Text(verbatim: L("close.note_title"))
                        .font(.system(size: 12, weight: .semibold))
                        .foregroundStyle(.secondary)
                    Text(verbatim: L("close.note_optional"))
                        .font(.system(size: 12))
                        .foregroundStyle(.tertiary)
                    Spacer(minLength: Theme.Space.s)
                    CopyButton(text: trimmed, label: L("close.note_copy"))
                        .buttonStyle(.borderless)
                        .disabled(trimmed.isEmpty)
                }
                TextEditor(text: $note)
                    .font(.system(size: 13))
                    .scrollContentBackground(.hidden)
                    .padding(6)
                    .frame(minHeight: 96, maxHeight: 180)
                    .background(Theme.bright, in: RoundedRectangle(cornerRadius: 8))
                    .overlay {
                        RoundedRectangle(cornerRadius: 8)
                            .strokeBorder(Theme.outline, lineWidth: 0.5)
                            .allowsHitTesting(false)
                    }
                    .accessibilityLabel(L("close.note_title"))
                Text(verbatim: L("close.note_footnote"))
                    .font(.system(size: 11))
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack {
                Spacer()
                Button(L("close.cancel"), role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Button(L("inbox.close_confirm"), role: .destructive) {
                    let decision = trimmed.isEmpty ? nil : trimmed
                    dismiss()
                    Task {
                        if let core = store.core as? AppCore, let decision {
                            do {
                                try await closeThreadWithDecision(
                                    core: core,
                                    committee: row.committee,
                                    thread: row.root,
                                    decision: decision
                                )
                                await CommitteeBriefs.shared.load([row.committee], core: core, force: true)
                            } catch {
                                store.actionError = describe(error)
                            }
                        } else {
                            await store.close(row)
                        }
                    }
                }
                .disabled(busy || !store.state.online)
            }
        }
        .padding(20)
        .frame(width: 460)
    }
}

/// A thread's right-click menu in the sidebar: what the thread's own buttons do.
struct ThreadMenu: View {
    let store: CoreStore
    let thread: InboxThread

    var body: some View {
        Button(L("inbox.take")) { Task { await store.take(thread) } }
            .disabled(thread.takeover != nil || store.isBusy(thread.key))
        Button(L("inbox.close"), role: .destructive) { Task { await store.close(thread) } }
            .disabled(store.isBusy(thread.key))
    }
}

/// What the thread is, then every event in it, the latest at the
/// foot: the window's one web page (ConversationPage), shown for this
/// thread. It shows the latest events, a page more at a time.
private struct Conversation: View {
    let store: CoreStore
    let row: InboxThread

    var body: some View {
        VStack(spacing: 0) {
            if store.threadView(for: row) != nil {
                ConversationPane(store: store, source: .thread(committee: row.committee, root: row.root))
            } else if let error = store.threadError {
                VStack(alignment: .leading, spacing: Theme.Space.xs) {
                    Text(verbatim: L("inbox.thread_failed"))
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
        }
    }
}

/// Compact thread toolbar title: title + inline committee pill, state/age pill,
/// and awaiting acceptance chip when relevant.
private struct ThreadTitle: View {
    let store: CoreStore
    let row: InboxThread
    let awaiting: Bool
    let busy: Bool

    var body: some View {
        let t = row
        HStack(alignment: .center, spacing: Theme.Space.s) {
            MentionText(t.title)
                .font(.headline)
                .lineLimit(1)
                .truncationMode(.tail)
                .layoutPriority(0)

            HStack(spacing: Theme.Space.xs) {
                Button {
                    store.place = .committee(t.committee)
                } label: {
                    Chip(text: t.committee)
                }
                .buttonStyle(.plain)
                .help(L("committees.open", t.committee))

                HStack(spacing: 4) {
                    if busy { ProgressView().controlSize(.mini) }
                    Text(verbatim: state(t))
                        .font(Theme.Fonts.chip)
                        .foregroundStyle(t.triage == "needs_human" || t.escalated ? Theme.attention : Theme.onSurface)
                    Text(verbatim: "·")
                        .font(Theme.Fonts.chip)
                        .foregroundStyle(Theme.onSurfaceVariant)
                    Ago(date: t.since)
                        .font(Theme.Fonts.chip)
                        .foregroundStyle(Theme.onSurfaceVariant)
                }
                .padding(.horizontal, Theme.Space.s)
                .padding(.vertical, 3)
                .background(Theme.containerHigh, in: Capsule())
                .help(why(t) ?? "")

                if awaiting {
                    Chip(text: L("thread.pending_acceptance"), tone: .attention)
                }
            }
            .fixedSize()
            .layoutPriority(1)
        }
        .opacity(store.split != nil && store.splitFocused ? 0.65 : 1)
        .padding(.horizontal, Theme.Space.xs)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isHeader)
    }

    private func state(_ t: InboxThread) -> String {
        t.triage == "needs_human" ? (t.triageLabel ?? t.stateLabel) : t.stateLabel
    }

    private func why(_ t: InboxThread) -> String? {
        var parts = [t.reason].compactMap { $0 }
        if let escalated = t.escalatedTo { parts.append(L("thread.escalated_to", escalated)) }
        if let owner = t.owner { parts.append(L("thread.owner", owner)) }
        return parts.isEmpty ? nil : parts.joined(separator: " · ")
    }
}

/// A box to write in at the foot of a conversation, a little wider than
/// the text above it, with Return to send (respecting IME composition) and
/// Shift+Return for a newline.
struct MessageComposer: View {
    enum ReturnAction: Equatable {
        case send
        case insertNewline
        case ignoreForIME
    }

    @Binding var text: String
    let label: String
    let placeholder: String
    /// Under the text, only when it says what the reader cannot otherwise
    /// see (the Secretary's first message starts it); else nil, and what
    /// it would have said is VoiceOver's hint.
    var footnote: String?
    var hint: String?
    /// Files and pictures to send with it (a session's composer only: the
    /// committee log carries no attachments); nil refuses drops.
    var attachments: Binding<[Attachment]>?
    /// A file that could not be taken (too large, unreadable).
    var refused: ((String) -> Void)?
    var autofocus = false
    var maximumEditorHeight: CGFloat = 190
    var onCancel: (() -> Void)?
    var onNew: (() -> Void)?
    var onEmptyTab: (() -> Void)?
    let busy: Bool
    let online: Bool
    let send: () -> Void

    @State private var editorHeight: CGFloat = ComposerTextView.height(lines: 1, fontSize: 14, verticalInset: 2)
    @State private var isComposing = false
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    /// Whether Return (or the button) sends now: something to send, not
    /// already sending, online, and no input method mid-composition.
    nonisolated static func canSend(
        _ text: String, busy: Bool, online: Bool, composing: Bool, attachments: Int = 0
    ) -> Bool {
        (!text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || attachments > 0)
            && !busy && online && !composing
    }

    /// Decides what Return/Enter should do in the composer:
    /// - When an IME is actively composing (`hasMarkedText`), do not intercept
    ///   so the IME commits text cleanly.
    /// - When Shift (or Option/Control) is held, insert a newline.
    /// - Otherwise send.
    nonisolated static func returnAction(
        modifiers: NSEvent.ModifierFlags,
        hasMarkedText: Bool
    ) -> ReturnAction {
        if hasMarkedText { return .ignoreForIME }
        let relevant = modifiers.intersection([.shift, .option, .control, .command])
        if relevant.contains(.shift) || relevant.contains(.option) || relevant.contains(.control) {
            return .insertNewline
        }
        return .send
    }

    /// An input method is composing in the focused text (zh/ja input): Return
    /// is its, not ours.
    private static var composing: Bool {
        (NSApp.keyWindow?.firstResponder as? NSTextView)?.hasMarkedText() ?? false
    }

    private var intake: AttachmentIntake? {
        attachments.map { AttachmentIntake(attachments: $0, refused: refused) }
    }

    private func trySend() {
        guard Self.canSend(text, busy: busy, online: online, composing: Self.composing,
                           attachments: attachments?.wrappedValue.count ?? 0) else { return }
        send()
    }

    var body: some View {
        let ready = Self.canSend(text, busy: busy, online: online, composing: false,
                                 attachments: attachments?.wrappedValue.count ?? 0)
        let shape = RoundedRectangle(cornerRadius: Theme.Radius.composer, style: .continuous)
        let card = VStack(alignment: .leading, spacing: Theme.Space.xs) {
            if let attachments, !attachments.wrappedValue.isEmpty {
                AttachmentChips(attachments: attachments)
            }
            ComposerTextView(
                text: $text,
                height: $editorHeight,
                isComposing: $isComposing,
                label: label,
                accessibilityHelp: hint ?? footnote ?? "",
                acceptsAttachments: attachments != nil,
                autofocus: autofocus,
                maximumHeight: maximumEditorHeight,
                onEscape: onCancel.map { cancel in { cancel(); return false } },
                onNew: onNew,
                onEmptyTab: onEmptyTab,
                onSend: trySend,
                onPasteFiles: { intake?.takeFiles($0) },
                onPasteImages: { intake?.takeImages($0) }
            )
            .frame(height: editorHeight)
            .overlay(alignment: .topLeading) {
                if text.isEmpty && !isComposing {
                    Text(verbatim: placeholder)
                        .font(Theme.Fonts.text)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .padding(.leading, 5)
                        .padding(.top, 2)
                        .allowsHitTesting(false)
                        .accessibilityHidden(true)
                }
            }
            HStack(spacing: Theme.Space.s) {
                if let footnote {
                    Text(verbatim: footnote)
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(1)
                        .padding(.leading, 5)
                }
                Spacer()
                if busy { ProgressView().controlSize(.small) }
                Button(action: trySend) {
                    Image(systemName: "arrow.up")
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(ready ? Theme.onPrimary : Theme.onSurfaceVariant)
                        .frame(width: 30, height: 30)
                        .background(ready ? Theme.primary : Theme.containerHigh, in: Circle())
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .disabled(!ready)
                .help(LFallback("inbox.send_return_help", "Send (Return; Shift+Return for newline)"))
                .accessibilityLabel(L("inbox.send"))
            }
        }
        .padding(.horizontal, Theme.Space.m)
        .padding(.top, 14)
        .padding(.bottom, 10)
        Group {
            if reduceTransparency {
                card
                    .background(Theme.bright, in: shape)
                    .overlay {
                        shape
                            .strokeBorder(Theme.outline, lineWidth: 0.5)
                            .allowsHitTesting(false)
                            .accessibilityHidden(true)
                    }
            } else {
                card
                    .glassEffect(.regular, in: shape)
            }
        }
        .onDrop(of: attachments == nil ? [] : [.fileURL, .image], isTargeted: nil) { providers in
            intake?.take(providers) ?? false
        }
        .frame(maxWidth: Theme.composerWidth)
        .padding(.horizontal, Theme.Space.s)
        .padding(.top, Theme.Space.xs)
        .padding(.bottom, 10)
        .frame(maxWidth: .infinity)
    }
}

/// AppKit `NSTextView` backing `MessageComposer` so Return sends, Shift+Return
/// inserts a newline, and IME marked text (`hasMarkedText()`) commits cleanly.
struct ComposerTextView: NSViewRepresentable {
    @Binding var text: String
    @Binding var height: CGFloat
    @Binding var isComposing: Bool
    let label: String
    let accessibilityHelp: String
    let acceptsAttachments: Bool
    let autofocus: Bool
    let maximumHeight: CGFloat
    /// Esc (no input method composing); true gives the keyboard back to
    /// where it was before the editor took it.
    let onEscape: (() -> Bool)?
    let onNew: (() -> Void)?
    let onEmptyTab: (() -> Void)?
    let onSend: () -> Void
    let onPasteFiles: ([URL]) -> Void
    let onPasteImages: ([NSImage]) -> Void
    var onDragHover: ((Bool) -> Void)? = nil
    var fontSize: CGFloat = 14
    var minimumHeight: CGFloat = 22
    /// Above and below the text, inside `minimumHeight`.
    var verticalInset: CGFloat = 2
    /// Which draft is shown: when it changes, the text is replaced and the
    /// draft's own selection put back.
    var identity: AnyHashable?
    var selection: Binding<NSRange?>?
    /// Bumped to take the keyboard.
    var focusToken = 0
    /// Tab with text; true when handled (an `@` completion accepted).
    var onTab: (() -> Bool)?
    /// ↑ (-1) / ↓ (+1); true when handled (an `@` list is open), and the
    /// cursor stays.
    var onMove: ((Int) -> Bool)?
    /// Return that would send; true when handled (an `@` completion
    /// accepted) and nothing is sent.
    var onAccept: (() -> Bool)?

    /// The height of `lines` lines of text at `fontSize`, with the insets.
    static func height(lines: Int, fontSize: CGFloat, verticalInset: CGFloat) -> CGFloat {
        let font = NSFont.systemFont(ofSize: fontSize)
        return ceil(NSLayoutManager().defaultLineHeight(for: font) * CGFloat(lines) + 2 * verticalInset)
    }

    func makeCoordinator() -> Coordinator { Coordinator(parent: self) }

    func makeNSView(context: Context) -> NSScrollView {
        let scrollView = NSScrollView()
        scrollView.drawsBackground = false
        scrollView.borderType = .noBorder
        scrollView.hasHorizontalScroller = false
        scrollView.hasVerticalScroller = false
        scrollView.autohidesScrollers = true

        let textView = ComposerNSTextView.makeTextKit1()
        textView.delegate = context.coordinator
        textView.drawsBackground = false
        textView.isRichText = false
        textView.importsGraphics = false
        textView.allowsUndo = true
        textView.font = NSFont.systemFont(ofSize: fontSize)
        textView.textColor = NSColor(Theme.onSurface)
        textView.insertionPointColor = NSColor(Theme.primary)
        textView.textContainerInset = NSSize(width: 0, height: verticalInset)
        textView.textContainer?.lineFragmentPadding = 5
        textView.textContainer?.widthTracksTextView = true
        textView.isVerticallyResizable = true
        textView.isHorizontallyResizable = false
        textView.autoresizingMask = [.width]
        textView.minSize = NSSize(width: 0, height: minimumHeight)
        textView.maxSize = NSSize(width: CGFloat.greatestFiniteMagnitude, height: CGFloat.greatestFiniteMagnitude)
        textView.setAccessibilityLabel(label)
        textView.setAccessibilityHelp(accessibilityHelp)
        textView.string = text
        textView.autofocus = autofocus
        textView.onNew = onNew
        textView.onPasteFiles = acceptsAttachments ? onPasteFiles : nil
        textView.onPasteImages = acceptsAttachments ? onPasteImages : nil
        textView.onDragHover = acceptsAttachments ? onDragHover : nil
        textView.onWidthChange = { [weak textView, weak coordinator = context.coordinator] in
            guard let textView, let coordinator else { return }
            coordinator.recomputeHeight(for: textView)
        }
        textView.onMarkedTextChange = { [weak textView, weak coordinator = context.coordinator] in
            guard let textView, let coordinator else { return }
            coordinator.markedTextDidChange(in: textView)
        }
        textView.registerForDraggedTypes([.fileURL, .tiff, .png])

        scrollView.documentView = textView
        context.coordinator.identity = identity
        context.coordinator.focusToken = focusToken
        if let range = selection?.wrappedValue { context.coordinator.restore(range, in: textView) }
        context.coordinator.recomputeHeight(for: textView)
        return scrollView
    }

    func updateNSView(_ scrollView: NSScrollView, context: Context) {
        context.coordinator.parent = self
        guard let textView = scrollView.documentView as? ComposerNSTextView else { return }
        textView.setAccessibilityLabel(label)
        textView.setAccessibilityHelp(accessibilityHelp)
        textView.onPasteFiles = acceptsAttachments ? onPasteFiles : nil
        textView.onPasteImages = acceptsAttachments ? onPasteImages : nil
        textView.onDragHover = acceptsAttachments ? onDragHover : nil
        scrollView.hasVerticalScroller = height >= maximumHeight
        if height < maximumHeight, scrollView.contentView.bounds.origin.y != 0 {
            textView.scroll(.zero)
        }
        textView.onNew = onNew

        let coordinator = context.coordinator
        if coordinator.identity != identity {
            // Another draft: its text and its own cursor. Marked text belongs
            // to the draft being left, and goes with it.
            coordinator.identity = identity
            coordinator.isUpdatingFromSwiftUI = true
            if textView.hasMarkedText() { textView.unmarkText() }
            textView.string = text
            coordinator.restore(selection?.wrappedValue, in: textView)
            coordinator.isUpdatingFromSwiftUI = false
            coordinator.recomputeHeight(for: textView)
        } else if !textView.hasMarkedText(), textView.string != text {
            // Never overwrite while an IME is composing marked text.
            coordinator.isUpdatingFromSwiftUI = true
            textView.string = text
            coordinator.isUpdatingFromSwiftUI = false
            coordinator.recomputeHeight(for: textView)
        } else {
            coordinator.recomputeHeight(for: textView)
        }
        if coordinator.focusToken != focusToken {
            coordinator.focusToken = focusToken
            DispatchQueue.main.async { textView.takeFocus() }
        }
    }

    final class Coordinator: NSObject, NSTextViewDelegate {
        var parent: ComposerTextView
        var isUpdatingFromSwiftUI = false
        var identity: AnyHashable?
        var focusToken = 0

        func restore(_ range: NSRange?, in textView: NSTextView) {
            let length = (textView.string as NSString).length
            let range = range.map { NSRange(location: min($0.location, length),
                                            length: min($0.length, length - min($0.location, length))) }
            textView.setSelectedRange(range ?? NSRange(location: length, length: 0))
        }

        func textViewDidChangeSelection(_ notification: Notification) {
            guard !isUpdatingFromSwiftUI, let selection = parent.selection,
                  let textView = notification.object as? NSTextView, !textView.hasMarkedText() else { return }
            let range = textView.selectedRange()
            if selection.wrappedValue != range {
                DispatchQueue.main.async { selection.wrappedValue = range }
            }
        }

        init(parent: ComposerTextView) {
            self.parent = parent
        }

        func textDidChange(_ notification: Notification) {
            guard !isUpdatingFromSwiftUI, let textView = notification.object as? NSTextView else { return }
            let marked = textView.hasMarkedText()
            if parent.isComposing != marked {
                parent.isComposing = marked
            }
            if !marked, parent.text != textView.string {
                parent.text = textView.string
            }
            recomputeHeight(for: textView)
        }

        func textView(_ textView: NSTextView, doCommandBy commandSelector: Selector) -> Bool {
            let marked = textView.hasMarkedText()
                || ((textView as? ComposerNSTextView)?.hadMarkedTextAtKeyDown ?? false)
            if commandSelector == #selector(NSResponder.cancelOperation(_:)), let escape = parent.onEscape, !marked {
                if escape() { (textView as? ComposerNSTextView)?.returnFocus() }
                return true
            }
            if commandSelector == #selector(NSResponder.insertTab(_:)),
               let cycle = parent.onEmptyTab, textView.string.isEmpty, !marked {
                cycle()
                return true
            }
            if commandSelector == #selector(NSResponder.moveUp(_:)), let move = parent.onMove, !marked, move(-1) {
                return true
            }
            if commandSelector == #selector(NSResponder.moveDown(_:)), let move = parent.onMove, !marked, move(1) {
                return true
            }
            // The bottom bar's: Tab accepts an `@` completion, else moves
            // on in the window's key-view order, as ⇧Tab moves back.
            if commandSelector == #selector(NSResponder.insertTab(_:)), let tab = parent.onTab, !marked {
                if !tab() { textView.window?.selectNextKeyView(textView) }
                return true
            }
            if commandSelector == #selector(NSResponder.insertBacktab(_:)), parent.onTab != nil, !marked {
                textView.window?.selectPreviousKeyView(textView)
                return true
            }
            guard commandSelector == #selector(NSResponder.insertNewline(_:))
                    || commandSelector == #selector(NSResponder.insertNewlineIgnoringFieldEditor(_:))
            else {
                return false
            }
            let flags = NSApp.currentEvent?.modifierFlags ?? []
            switch MessageComposer.returnAction(modifiers: flags, hasMarkedText: marked) {
            case .ignoreForIME:
                return false
            case .insertNewline:
                textView.insertNewlineIgnoringFieldEditor(nil)
                recomputeHeight(for: textView)
                return true
            case .send:
                if let accept = parent.onAccept, accept() { return true }
                parent.onSend()
                return true
            }
        }

        func markedTextDidChange(in textView: NSTextView) {
            guard !isUpdatingFromSwiftUI else { return }
            let marked = textView.hasMarkedText()
            if parent.isComposing != marked {
                DispatchQueue.main.async {
                    self.parent.isComposing = marked
                }
            }
            recomputeHeight(for: textView)
        }

        func recomputeHeight(for textView: NSTextView) {
            if textView.string.isEmpty && !textView.hasMarkedText() {
                let target = parent.minimumHeight
                if let scrollView = textView.enclosingScrollView,
                   scrollView.contentView.bounds.origin.y != 0 {
                    textView.scroll(.zero)
                }
                if abs(parent.height - target) > 0.5 {
                    DispatchQueue.main.async {
                        self.parent.height = target
                    }
                }
                return
            }
            guard let layoutManager = textView.layoutManager,
                  let textContainer = textView.textContainer else { return }
            let hostWidth = textView.enclosingScrollView?.contentSize.width ?? textView.bounds.width
            let availableWidth = max(hostWidth, textView.bounds.width) - textView.textContainerInset.width * 2
            guard availableWidth > 1 else { return }
            if abs(textContainer.containerSize.width - availableWidth) > 0.5 {
                textContainer.containerSize = NSSize(width: availableWidth, height: .greatestFiniteMagnitude)
            }
            layoutManager.ensureLayout(for: textContainer)
            let used = layoutManager.usedRect(for: textContainer).height
            let inset = textView.textContainerInset.height * 2
            let target = min(parent.maximumHeight, max(parent.minimumHeight, ceil(used + inset)))
            if target < parent.maximumHeight,
               let scrollView = textView.enclosingScrollView,
               scrollView.contentView.bounds.origin.y != 0 {
                textView.scroll(.zero)
            }
            if abs(parent.height - target) > 0.5 {
                DispatchQueue.main.async {
                    self.parent.height = target
                }
            }
        }
    }
}

final class ComposerNSTextView: NSTextView {
    /// Builds a TextKit 1 text view upfront so measuring `layoutManager.usedRect`
    /// never forces a mid-lifecycle TextKit 2 -> TextKit 1 fallback while typing.
    static func makeTextKit1() -> ComposerNSTextView {
        let storage = NSTextStorage()
        let layoutManager = NSLayoutManager()
        storage.addLayoutManager(layoutManager)
        let container = NSTextContainer(size: NSSize(width: 0, height: CGFloat.greatestFiniteMagnitude))
        container.widthTracksTextView = true
        layoutManager.addTextContainer(container)
        return ComposerNSTextView(frame: .zero, textContainer: container)
    }

    var hadMarkedTextAtKeyDown = false
    var autofocus = false
    var onNew: (() -> Void)?
    var onPasteFiles: (([URL]) -> Void)?
    /// What had the keyboard before the editor was summoned: Esc gives it
    /// back (a list's selection, the terminal).
    private weak var previousResponder: NSResponder?

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        guard autofocus, window != nil else { return }
        autofocus = false
        DispatchQueue.main.async { [weak self] in self?.takeFocus() }
    }

    /// Take the keyboard, remembering where it was.
    func takeFocus() {
        guard let window else { return }
        var responder = window.firstResponder
        // A search field's editor: give it back to the field.
        if let editor = responder as? NSTextView, editor.isFieldEditor {
            responder = editor.delegate as? NSResponder
        }
        if responder !== self { previousResponder = responder }
        window.makeFirstResponder(self)
    }

    /// Give the keyboard back to where it was (else to nothing).
    func returnFocus() {
        guard let window, window.firstResponder === self else { return }
        let previous = previousResponder
        previousResponder = nil
        if let view = previous as? NSView, view.window === window, view.acceptsFirstResponder {
            window.makeFirstResponder(view)
        } else {
            window.makeFirstResponder(nil)
        }
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        if window?.firstResponder === self, let onNew, !hasMarkedText(),
           event.modifierFlags.intersection(.deviceIndependentFlagsMask) == .command,
           event.charactersIgnoringModifiers == "n" {
            onNew()
            return true
        }
        return super.performKeyEquivalent(with: event)
    }
    var onPasteImages: (([NSImage]) -> Void)?
    var onDragHover: ((Bool) -> Void)?
    var onWidthChange: (() -> Void)?
    var onMarkedTextChange: (() -> Void)?
    private var lastMeasuredWidth: CGFloat = 0

    override func setMarkedText(_ string: Any, selectedRange: NSRange, replacementRange: NSRange) {
        super.setMarkedText(string, selectedRange: selectedRange, replacementRange: replacementRange)
        onMarkedTextChange?()
    }

    override func unmarkText() {
        super.unmarkText()
        onMarkedTextChange?()
    }

    override func setFrameSize(_ newSize: NSSize) {
        super.setFrameSize(newSize)
        if abs(newSize.width - lastMeasuredWidth) > 1 {
            lastMeasuredWidth = newSize.width
            onWidthChange?()
        }
    }

    private func canAcceptDrop(_ sender: any NSDraggingInfo) -> Bool {
        guard onPasteFiles != nil || onPasteImages != nil else { return false }
        let pb = sender.draggingPasteboard
        if onPasteFiles != nil,
           let urls = pb.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL],
           !urls.isEmpty {
            return true
        }
        if onPasteImages != nil, pb.canReadObject(forClasses: [NSImage.self], options: nil) {
            return true
        }
        return false
    }

    override func draggingEntered(_ sender: any NSDraggingInfo) -> NSDragOperation {
        if canAcceptDrop(sender) {
            onDragHover?(true)
            return .copy
        }
        return super.draggingEntered(sender)
    }

    override func draggingUpdated(_ sender: any NSDraggingInfo) -> NSDragOperation {
        if canAcceptDrop(sender) {
            return .copy
        }
        return super.draggingUpdated(sender)
    }

    override func draggingExited(_ sender: (any NSDraggingInfo)?) {
        onDragHover?(false)
        super.draggingExited(sender)
    }

    override func draggingEnded(_ sender: any NSDraggingInfo) {
        onDragHover?(false)
        super.draggingEnded(sender)
    }

    override func performDragOperation(_ sender: any NSDraggingInfo) -> Bool {
        onDragHover?(false)
        let pb = sender.draggingPasteboard
        if let onPasteFiles,
           let urls = pb.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL],
           !urls.isEmpty {
            onPasteFiles(urls)
            return true
        }
        if let onPasteImages,
           let images = pb.readObjects(forClasses: [NSImage.self], options: nil) as? [NSImage],
           !images.isEmpty {
            onPasteImages(images)
            return true
        }
        return super.performDragOperation(sender)
    }

    override func keyDown(with event: NSEvent) {
        hadMarkedTextAtKeyDown = hasMarkedText()
        super.keyDown(with: event)
        hadMarkedTextAtKeyDown = false
    }

    /// ⌘V attaches only a screenshot in memory (no file, no text with it).
    /// Text, a copied path and Finder's ⌘C of a file paste as text: files
    /// and folders are attached by a drop or the + picker.
    override func paste(_ sender: Any?) {
        let pb = NSPasteboard.general
        if let onPasteImages,
           pb.string(forType: .string) == nil,
           !pb.canReadObject(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]),
           let images = pb.readObjects(forClasses: [NSImage.self], options: nil) as? [NSImage],
           !images.isEmpty {
            onPasteImages(images)
            return
        }
        super.paste(sender)
    }
}

/// Files and pictures dropped, pasted or chosen: each as an attachment.
struct AttachmentIntake {
    let attachments: Binding<[Attachment]>
    let refused: ((String) -> Void)?

    func take(_ providers: [NSItemProvider]) -> Bool {
        var took = false
        for provider in providers {
            if provider.hasItemConformingToTypeIdentifier(UTType.fileURL.identifier) {
                took = true
                _ = provider.loadObject(ofClass: URL.self) { url, _ in
                    guard let url else { return }
                    // A system drag's temporary file (the screenshot
                    // thumbnail's) is read here, as soon as it comes: it
                    // may be gone by the time the main actor gets to it.
                    let read = try? Attachment.ephemeralBytes(url)
                    Task { @MainActor in takeFile(url, read: read) }
                }
            } else if provider.canLoadObject(ofClass: NSImage.self) {
                took = true
                _ = provider.loadObject(ofClass: NSImage.self) { image, _ in
                    guard let image = image as? NSImage else { return }
                    Task { @MainActor in takeImages([image]) }
                }
            }
        }
        return took
    }

    func takeFiles(_ urls: [URL]) {
        for url in urls { takeFile(url) }
    }

    /// One file, `read` its bytes when they were read as it was dropped.
    func takeFile(_ url: URL, read: Data? = nil) {
        do {
            attachments.wrappedValue.append(try Attachment.file(url, read: read))
        } catch {
            refused?(describe(error))
        }
    }

    func takeImages(_ images: [NSImage]) {
        for image in images {
            if let a = Attachment.picture(image) { attachments.wrappedValue.append(a) }
        }
    }

    func takePhoto(_ data: Data, contentType: UTType? = nil, index: Int? = nil) {
        do {
            attachments.wrappedValue.append(try Attachment.photo(data, contentType: contentType, index: index))
        } catch {
            refused?(describe(error))
        }
    }
}

/// The composer's attachments: a small picture (or the file's icon) and
/// its name, each removable.
struct AttachmentChips: View {
    @Binding var attachments: [Attachment]

    var body: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: Theme.Space.xs) {
                ForEach(attachments) { a in
                    if let thumbnail = a.thumbnail {
                        ImageAttachmentTile(attachment: a, thumbnail: thumbnail) {
                            attachments.removeAll { $0.id == a.id }
                        }
                    } else {
                        HStack(spacing: 6) {
                            Image(systemName: a.isFolder ? "folder.fill" : "doc")
                                .foregroundStyle(a.isFolder ? Theme.primary : Theme.onSurfaceVariant)
                                .frame(width: 28, height: 28)
                                .clipShape(RoundedRectangle(cornerRadius: 5))
                            VStack(alignment: .leading, spacing: 0) {
                                Text(verbatim: a.name)
                                    .font(Theme.Fonts.meta)
                                    .lineLimit(1)
                                    .truncationMode(.middle)
                                Text(verbatim: ByteCountFormatter.string(fromByteCount: Int64(a.size), countStyle: .file))
                                    .font(.caption2)
                                    .foregroundStyle(Theme.onSurfaceVariant)
                                    .lineLimit(1)
                            }
                            .frame(maxWidth: 160, alignment: .leading)
                            Button { attachments.removeAll { $0.id == a.id } } label: {
                                Image(systemName: "xmark.circle.fill").foregroundStyle(Theme.onSurfaceVariant)
                            }
                            .buttonStyle(.plain)
                            .help(L("composer.remove_attachment", a.name))
                            .accessibilityLabel(L("composer.remove_attachment", a.name))
                        }
                        .padding(.leading, 4)
                        .padding(.trailing, 6)
                        .padding(.vertical, 4)
                        .background(Theme.containerHigh, in: RoundedRectangle(cornerRadius: 8))
                        .accessibilityElement(children: .contain)
                    }
                }
            }
            .padding(.top, 4)
        }
    }
}

/// Taller image-only attachment tile (no filename label) with hover/click preview popover.
private struct ImageAttachmentTile: View {
    let attachment: Attachment
    let thumbnail: NSImage
    let remove: () -> Void

    @State private var previewing = false
    @State private var hovered = false
    @State private var hoverTask: Task<Void, Never>?

    private static let tileHeight: CGFloat = 64

    private var tileWidth: CGFloat {
        let size = thumbnail.size
        guard size.height > 0 else { return Self.tileHeight }
        let ratio = size.width / size.height
        return min(max(Self.tileHeight * ratio, Self.tileHeight), 120)
    }

    private var fullImage: NSImage {
        attachment.data.flatMap(NSImage.init(data:))
            ?? attachment.fileURL.flatMap(NSImage.init(contentsOf:))
            ?? thumbnail
    }

    var body: some View {
        ZStack(alignment: .topTrailing) {
            Button {
                hoverTask?.cancel()
                previewing.toggle()
            } label: {
                Image(nsImage: thumbnail)
                    .resizable()
                    .scaledToFill()
                    .frame(width: tileWidth, height: Self.tileHeight)
                    .clipShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .strokeBorder(Theme.outline.opacity(hovered ? 0.9 : 0.45), lineWidth: 1)
                    )
            }
            .buttonStyle(.plain)
            .accessibilityLabel(attachment.name)

            Button(action: remove) {
                Image(systemName: "xmark.circle.fill")
                    .font(.system(size: 15))
                    .symbolRenderingMode(.palette)
                    .foregroundStyle(.white, Color.black.opacity(0.65))
            }
            .buttonStyle(.plain)
            .padding(4)
            .opacity(hovered ? 1 : 0.85)
            .help(L("composer.remove_attachment", attachment.name))
            .accessibilityLabel(L("composer.remove_attachment", attachment.name))
        }
        .onHover { inside in
            hovered = inside
            hoverTask?.cancel()
            if inside {
                hoverTask = Task { @MainActor in
                    try? await Task.sleep(for: .milliseconds(260))
                    guard !Task.isCancelled, hovered else { return }
                    previewing = true
                }
            } else {
                previewing = false
            }
        }
        .onDisappear { hoverTask?.cancel() }
        .popover(isPresented: $previewing, arrowEdge: .top) {
            Image(nsImage: fullImage)
                .resizable()
                .scaledToFit()
                .frame(maxWidth: 480, maxHeight: 360)
                .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                .padding(8)
        }
        .accessibilityElement(children: .contain)
    }
}
