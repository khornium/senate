import SenateCore
import SwiftUI

// MARK: - The model

/// A thread opened over a pane's page, as Messages opens a reply thread
/// over the conversation: its committee and root.
struct FocusedThread: Hashable {
    let committee: String
    let seq: UInt64

    /// `committee:root`, as threads are keyed everywhere else.
    var key: String { "\(committee):\(seq)" }
}

/// The pill under a Timeline message that belongs to a Senate thread:
/// how many replies it has (when known here), how it stands, whether
/// something was said since the person last opened it.
struct ThreadPill: Equatable {
    let committee: String
    let root: UInt64
    /// What its committee's list (or a whole read) says; nil when not
    /// known here yet.
    let summary: ThreadSummary?
    let unread: Bool

    var replies: Int? { summary?.replies }

    /// `4 replies`, `Reply in thread` when none yet, `View thread` when the
    /// count is not known here.
    var label: String {
        guard let replies else { return L("thread_focus.view_thread") }
        return replies > 0 ? L("thread_focus.replies", Int64(replies)) : L("thread_focus.reply_in_thread")
    }

    /// What the page draws it from: text and numbers only.
    var encoded: [String: Any] {
        var out: [String: Any] = [
            "committee": committee, "thread": root, "label": label, "count": replies ?? -1, "unread": unread,
        ]
        if let state = summary?.state { out["state"] = state }
        if let at = summary?.lastAt {
            out["title"] = L("thread_focus.last_activity", at.formatted(date: .abbreviated, time: .shortened))
        }
        return out
    }
}

/// A session's row as the page last heard it, with its reply pill: a new
/// count is a change to send.
struct PilledRow: Equatable {
    let row: ConversationRow
    let pill: ThreadPill?
}

// MARK: - The overlay

/// Where a pane shows its focused thread: over everything in the pane (its
/// page and the window's editor at its foot), nothing while none is
/// focused. Opening and closing it is a quick spring, a fade with reduced
/// motion.
struct ThreadFocusLayer: View {
    @Bindable var store: CoreStore
    var inToolbar: Bool = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        ZStack {
            if let focus = store.focusedThread {
                ThreadFocusOverlay(store: store, focus: focus, inToolbar: inToolbar)
                    .transition(reduceMotion ? .opacity : .opacity.combined(with: .scale(scale: 0.985)))
            }
        }
        .animation(reduceMotion ? .easeOut(duration: 0.16) : .spring(duration: 0.24), value: store.focusedThread)
    }
}

/// The focused thread over a frosted backdrop: the senator's Timeline
/// stays behind it, blurred and where the reader left it. Clicking the
/// backdrop, Esc or × closes it; the thread's own page is a click away.
struct ThreadFocusOverlay: View {
    @Bindable var store: CoreStore
    let focus: FocusedThread
    var inToolbar: Bool = false
    @State private var confirmClose = false
    @Environment(\.paneFocused) private var paneFocused
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    /// The thread's column: as wide as a comfortable reading width, no
    /// wider, so a wide window keeps the Timeline in sight either side.
    static let maxWidth: CGFloat = 860

    var body: some View {
        ZStack {
            // Soft translucent tint over the blurred original content
            // (opaque backdrop under Reduce Transparency so underlying text
            // never bleeds through); clicking outside dismisses.
            Theme.surface.opacity(reduceTransparency ? 0.96 : 0.48)
                .ignoresSafeArea()
                .contentShape(Rectangle())
                .onTapGesture { store.closeThreadFocus() }
                .accessibilityElement()
                .accessibilityLabel(L("thread_focus.close"))
                .accessibilityAddTraits(.isButton)
                .accessibilityAction { store.closeThreadFocus() }
            focusedColumn
                .frame(maxWidth: Self.maxWidth, maxHeight: .infinity)
                .padding(.horizontal, Theme.Space.xl)
                .padding(.vertical, Theme.Space.m)
        }
        .background {
            // Esc, wherever the keyboard is in this pane.
            if paneFocused {
                Button("") { store.closeThreadFocus() }
                    .keyboardShortcut(.cancelAction)
                    .opacity(0)
                    .accessibilityHidden(true)
            }
        }
        // Read again when something new is said in it.
        .onChange(of: reloadKey) { Task { await store.loadFocusedThread() } }
        .toolbar {
            if inToolbar {
                ThreadFocusToolbar(store: store, focus: focus, onArchive: { confirmClose = true })
            }
        }
        .sheet(isPresented: $confirmClose) {
            if let row = store.row(focus.key) {
                CloseThreadSheet(store: store, row: row, view: store.focusedThreadView)
            }
        }
        .environment(\.mentionCommittee, focus.committee)
        .accessibilityElement(children: .contain)
        .accessibilityAddTraits(.isModal)
        .accessibilityIdentifier("thread-focus")
    }

    /// What says the thread moved: its listed last seq, its inbox row.
    private var reloadKey: String {
        let listed = store.threads.summary(committee: focus.committee, root: focus.seq)?.lastSeq ?? 0
        let waiting = store.state.inbox.first { $0.key == focus.key }?.updated ?? 0
        return "\(listed)/\(waiting)"
    }

    private var focusedColumn: some View {
        let headerShape = RoundedRectangle(cornerRadius: 14, style: .continuous)
        return VStack(spacing: Theme.Space.s) {
            if !inToolbar {
                let header = ThreadFocusHeader(store: store, focus: focus, onArchive: { confirmClose = true })
                Group {
                    if reduceTransparency {
                        header
                            .background(Theme.bright, in: headerShape)
                            .overlay { headerShape.strokeBorder(Theme.outline, lineWidth: 0.5).allowsHitTesting(false) }
                    } else {
                        header
                            .glassEffect(.regular, in: headerShape)
                    }
                }
                .shadow(color: .black.opacity(0.10), radius: 12, y: 4)
                .frame(maxWidth: Theme.composerWidth)
                .padding(.horizontal, Theme.Space.s)
            }
            content
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            MessageComposer(
                text: draft,
                label: L("thread_focus.composer_label"),
                placeholder: L("inbox.reply_placeholder"),
                autofocus: true,
                onCancel: { store.closeThreadFocus() },
                busy: store.isBusy(focus.key),
                online: store.state.online
            ) {
                Task { await store.sendFocusedReply() }
            }
        }
    }

    @ViewBuilder private var content: some View {
        if store.readThread(committee: focus.committee, root: focus.seq) != nil {
            ConversationPane(
                store: store,
                source: .thread(committee: focus.committee, root: focus.seq),
                page: store.focusPage
            )
        } else if let error = store.focusedThreadError {
            VStack(alignment: .leading, spacing: Theme.Space.xs) {
                Text(verbatim: L("inbox.thread_failed"))
                    .font(Theme.Fonts.heading)
                    .foregroundStyle(Theme.onSurface)
                Text(verbatim: error)
                    .font(Theme.Fonts.text)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .textSelection(.enabled)
                Spacer()
            }
            .frame(maxWidth: Theme.readingWidth, alignment: .leading)
            .padding(Theme.Space.xl)
        } else {
            ProgressView()
                .controlSize(.small)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    /// The reply's draft: the thread's own, shared with its full page.
    private var draft: Binding<String> {
        let key = store.draftKey(.thread(committee: focus.committee, root: focus.seq))
        return Binding(
            get: { store.input.draft(key).text },
            set: { text in
                var draft = store.input.draft(key)
                draft.text = text
                store.input.setDraft(draft, for: key)
            }
        )
    }
}

/// The focused thread's header placed in the main window's toolbar when
/// the focus overlay belongs to the primary pane.
private struct ThreadFocusToolbar: ToolbarContent {
    let store: CoreStore
    let focus: FocusedThread
    let onArchive: () -> Void

    var body: some ToolbarContent {
        let row = store.row(focus.key)
        let view = store.focusedThreadView
        let listed = store.threads.threads(focus.committee).first { $0.root == focus.seq }
        let summary = store.threads.summary(committee: focus.committee, root: focus.seq)
            ?? view.map(ThreadSummary.init)
        let title = row?.title ?? listed?.title ?? "#\(focus.seq)"
        let state = row?.state ?? listed?.state ?? view?.state ?? "active"
        let stateLabel = row?.stateLabel.nilIfEmpty ?? view?.stateLabel
            ?? listed.map { ThreadStateMark.label($0.state, waiting: $0.waitsOn != nil) }
        let awaiting = view?.awaitingAcceptance ?? (row?.awaitingAcceptance == true)
        let needsYou = row?.forPerson == true || row?.escalated == true
        let busy = store.isBusy(focus.key)

        ToolbarItem(placement: .navigation) {
            HStack(alignment: .center, spacing: Theme.Space.s) {
                Image(systemName: "bubble.left.and.text.bubble.right")
                    .font(.system(size: 14))
                    .foregroundStyle(Theme.primary)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 0) {
                    MentionText(title)
                        .font(.headline)
                        .lineLimit(1)
                        .truncationMode(.tail)
                    HStack(spacing: 4) {
                        Button {
                            store.place = .committee(focus.committee)
                        } label: {
                            Text(verbatim: focus.committee).foregroundStyle(Theme.committee)
                        }
                        .buttonStyle(.plain)
                        .help(L("committees.open", focus.committee))
                        Text(verbatim: "· #\(focus.seq)")
                        if let replies = summary?.replies, replies > 0 {
                            Text(verbatim: "· " + L("thread_focus.replies", Int64(replies)))
                        }
                    }
                    .font(.caption)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .lineLimit(1)
                }
                if let stateLabel, !stateLabel.isEmpty {
                    Chip(text: stateLabel, tone: needsYou ? .attention : state == "archived" ? .neutral : .accent)
                        .fixedSize()
                }
                if awaiting {
                    Chip(text: L("thread.pending_acceptance"), tone: .attention).fixedSize()
                }
            }
            .padding(.horizontal, Theme.Space.xs)
        }
        .sharedBackgroundVisibility(.hidden)
        ToolbarSpacer(.flexible)
        ToolbarItemGroup(placement: .primaryAction) {
            if busy { ProgressView().controlSize(.small) }
            Button(action: onArchive) {
                Label(L("thread_focus.archive"), systemImage: "archivebox")
            }
            .help(L("thread_focus.archive"))
            .disabled(busy || !store.state.online || state == "archived" || row == nil)
            Button {
                store.expandThreadFocus()
            } label: {
                Label(L("thread_focus.open_full"), systemImage: "arrow.up.left.and.arrow.down.right")
            }
            .help(L("thread_focus.open_full"))
            Button {
                store.closeThreadFocus()
            } label: {
                Label(L("thread_focus.close"), systemImage: "xmark")
            }
            .help(L("thread_focus.close"))
            .accessibilityIdentifier("thread-focus-close")
        }
    }
}

/// The focused thread's compact floating header: its title, committee and
/// replies, how it stands; Archive, Open Full Page and ×.
private struct ThreadFocusHeader: View {
    let store: CoreStore
    let focus: FocusedThread
    let onArchive: () -> Void

    var body: some View {
        let row = store.row(focus.key)
        let view = store.focusedThreadView
        let listed = store.threads.threads(focus.committee).first { $0.root == focus.seq }
        let summary = store.threads.summary(committee: focus.committee, root: focus.seq)
            ?? view.map(ThreadSummary.init)
        let title = row?.title ?? listed?.title ?? "#\(focus.seq)"
        let state = row?.state ?? listed?.state ?? view?.state ?? "active"
        let stateLabel = row?.stateLabel.nilIfEmpty ?? view?.stateLabel
            ?? listed.map { ThreadStateMark.label($0.state, waiting: $0.waitsOn != nil) }
        let awaiting = row?.awaitingAcceptance == true || view?.awaitingAcceptance == true
        let needsYou = row?.forPerson == true || row?.escalated == true
        let busy = store.isBusy(focus.key)
        HStack(alignment: .center, spacing: Theme.Space.s) {
            Image(systemName: "bubble.left.and.text.bubble.right")
                .font(.system(size: 15))
                .foregroundStyle(Theme.primary)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 1) {
                MentionText(title)
                    .font(.headline)
                    .lineLimit(1)
                    .truncationMode(.tail)
                HStack(spacing: 4) {
                    Button {
                        store.place = .committee(focus.committee)
                    } label: {
                        Text(verbatim: focus.committee).foregroundStyle(Theme.committee)
                    }
                    .buttonStyle(.plain)
                    .help(L("committees.open", focus.committee))
                    Text(verbatim: "· #\(focus.seq)")
                    if let replies = summary?.replies, replies > 0 {
                        Text(verbatim: "· " + L("thread_focus.replies", Int64(replies)))
                    }
                }
                .font(.caption)
                .foregroundStyle(Theme.onSurfaceVariant)
                .lineLimit(1)
            }
            .layoutPriority(1)
            if let stateLabel, !stateLabel.isEmpty {
                Chip(text: stateLabel, tone: needsYou ? .attention : state == "archived" ? .neutral : .accent)
                    .fixedSize()
            }
            if awaiting {
                Chip(text: L("thread.pending_acceptance"), tone: .attention).fixedSize()
            }
            Spacer(minLength: Theme.Space.s)
            if busy { ProgressView().controlSize(.small) }
            HStack(spacing: 2) {
                headerButton(L("thread_focus.archive"), "archivebox", action: onArchive)
                    .disabled(busy || !store.state.online || state == "archived" || row == nil)
                headerButton(L("thread_focus.open_full"), "arrow.up.left.and.arrow.down.right") {
                    store.expandThreadFocus()
                }
                headerButton(L("thread_focus.close"), "xmark") { store.closeThreadFocus() }
                    .accessibilityIdentifier("thread-focus-close")
            }
        }
        .padding(.horizontal, Theme.Space.m)
        .padding(.vertical, 10)
        .accessibilityElement(children: .contain)
    }

    private func headerButton(_ title: String, _ symbol: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.system(size: 12, weight: .semibold))
                .foregroundStyle(Theme.onSurfaceVariant)
                .frame(width: 26, height: 26)
                .contentShape(Rectangle())
        }
        .buttonStyle(.borderless)
        .help(title)
        .accessibilityLabel(title)
    }
}

private extension String {
    var nilIfEmpty: String? { isEmpty ? nil : self }
}
