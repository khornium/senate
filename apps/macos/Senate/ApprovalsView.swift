import SwiftUI
import SenateCore

/// A hosted terminal waiting at a permission prompt.
struct TerminalPromptCard: View {
    let store: CoreStore
    let session: HostedSession
    var gate: SessionGate? = nil

    var body: some View {
        let busy = store.isBusy("session:\(session.label)")
        let actionsDisabled = busy || !store.state.online
        let canAllow = gate?.actions.contains(.allow) ?? session.promptAnswerable
        let canAllowForSession = gate?.actions.contains(.allowForSession) ?? session.promptAnswerable
        let canDeny = gate?.actions.contains(.deny) ?? session.promptAnswerable
        let canAttach = gate?.actions.contains(.openTerminal) ?? true
        let hasDecisions = canAllow || canAllowForSession || canDeny
        let tool = gate?.summary ?? session.promptTool ?? ""
        GateRow(
            symbol: "hand.raised.fill",
            title: tool.isEmpty ? L("waiting.prompt_detail") : tool,
            isCommand: !tool.isEmpty,
            meta: GateMeta.line(committee: session.committee, agent: session.displayName),
            since: session.promptSince,
            context: session.dir.isEmpty ? [] : [L("approvals.in", session.dir)],
            busy: busy
        ) {
            if canAllow {
                RowIconButton(symbol: "checkmark.circle.fill", label: L("prompt.allow"), tint: Theme.primary) {
                    decide(.allow)
                }
                .disabled(actionsDisabled)
            }
            if canDeny {
                RowIconButton(symbol: "xmark.circle", label: L("prompt.deny"), tint: Theme.danger) { decide(.deny) }
                    .disabled(actionsDisabled)
            }
            if canAttach && !hasDecisions {
                RowIconButton(symbol: "terminal", label: L("prompt.attach"), tint: Theme.primary) {
                    store.attach(session)
                }
                .disabled(actionsDisabled)
            }
        } menu: {
            if canAllow {
                Button(L("prompt.allow")) { decide(.allow) }
                    .disabled(actionsDisabled)
            }
            if canAllowForSession {
                Button(L("prompt.always")) { decide(.allowForSession) }
                    .help(L("prompt.always_help"))
                    .disabled(actionsDisabled)
            }
            if canDeny {
                Button(L("prompt.deny"), role: .destructive) { decide(.deny) }
                    .disabled(actionsDisabled)
            }
            Divider()
            if canAttach {
                Button(L("prompt.attach")) { store.attach(session) }
                    .help(L("prompt.attach_help"))
                    .disabled(actionsDisabled)
            }
            Button(L("approvals.open_session")) { store.place = .session(session.sessionId) }
        }
    }

    private func decide(_ decision: ApprovalDecision) {
        Task { await store.decide(session, decision) }
    }
}

/// Menu bar bridge for the active `DeskEntryDetail`'s toolbar actions.
@MainActor
struct DeskCommandBridge {
    var forwardAndAuthorize: (() -> Void)?
    var forwardOnly: (() -> Void)?
    var refuse: (() -> Void)?
}

struct DeskEntryDetail: View {
    let store: CoreStore
    let item: DocketEntry

    private struct Attempt {
        let id: String
        let choice: DeskChoice
    }

    @State private var detail: DeskItemView?
    @State private var loadError: String?
    @State private var actionError: String?
    @State private var attempt: Attempt?
    @State private var outcome: DeskOutcomeView?
    @State private var busy = false
    @State private var refusing = false
    @State private var closing = false
    @State private var reason = ""
    @State private var answer = ""

    var body: some View {
        ReadingColumn {
            if let detail {
                // What it is and how it stands, when there is something to say.
                let said = detail.origin != nil || outcome != nil || actionError != nil || busy
                    || (detail.actions.contains(.forward) && detail.destination != nil)
                    || (detail.actions.isEmpty && (detail.waitsOn ?? detail.blocked) != nil)
                if said {
                VStack(alignment: .leading, spacing: Theme.Space.m) {
                    if let origin = detail.origin {
                        Text(verbatim: L("desk.origin", origin)).font(Theme.Fonts.meta)
                            .foregroundStyle(Theme.onSurfaceVariant)
                    }
                    // Where it would go: only when it can be forwarded there.
                    if outcome == nil, detail.actions.contains(.forward),
                       let destination = detail.destination, let label = detail.destinationLabel {
                        Text(verbatim: L("desk.destination", label)).font(Theme.Fonts.text)
                            .foregroundStyle(Theme.onSurface)
                            .help(destination)
                            .accessibilityLabel(L("desk.destination", destination))
                    }
                    controls(detail)
                }
                .card()
                .environment(\.mentionCommittee, item.committee)
                }
                ForEach(detail.thread.events, id: \.seq) { event in
                    VStack(alignment: .leading, spacing: Theme.Space.s) {
                        HStack {
                            Chip(text: event.kindLabel)
                            MentionText(event.by)
                            Spacer()
                            Text(verbatim: "#\(event.seq)").font(Theme.Fonts.meta)
                        }
                        if let via = event.via {
                            MentionText(via)
                                .font(Theme.Fonts.meta)
                                .foregroundStyle(Theme.onSurfaceVariant)
                        }
                        MarkdownMentionText(event.body)
                            .font(Theme.Fonts.text)
                            .textSelection(.enabled)
                    }
                    .card()
                    .environment(\.mentionCommittee, item.committee)
                }
            } else if let loadError {
                VStack(alignment: .leading, spacing: Theme.Space.s) {
                    Text(verbatim: loadError).foregroundStyle(Theme.onSurface)
                    Button(L("desk.retry")) { Task { await load() } }
                        .buttonStyle(.bordered)
                }.card()
            } else {
                ProgressView().accessibilityLabel(L("desk.loading"))
            }
        }
        .safeAreaInset(edge: .bottom, spacing: 0) {
            // Awaiting an answer: answered here, as the Speaker.
            if let detail, outcome == nil, detail.actions.contains(.answer) {
                MessageComposer(
                    text: $answer,
                    label: L("desk.answer"),
                    placeholder: L("desk.answer_placeholder"),
                    hint: L("desk.answer_hint"),
                    busy: busy,
                    online: store.state.online
                ) {
                    Task { await submit(.answer(body: answer)) }
                }
            }
        }
        .task { await load() }
        .onChange(of: detail?.actions) { syncDeskCommands() }
        .onChange(of: outcome?.seq) { syncDeskCommands() }
        .onChange(of: busy) { syncDeskCommands() }
        .onChange(of: actionError) { syncDeskCommands() }
        .onAppear { syncDeskCommands() }
        .onDisappear { store.deskCommands = nil }
        .toolbar { toolbar }
        .sheet(isPresented: $refusing) { refusalSheet }
        .sheet(isPresented: $closing) { closeSheet }
        #if DEBUG
        .onReceive(NotificationCenter.default.publisher(for: Snapshot.deskPresentation)) { note in
            if let scene = note.object as? Snapshot.DeskPresentation { showSnapshot(scene) }
        }
        #endif
    }

    private var refusalSheet: some View {
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            Text(verbatim: L("desk.refuse_heading")).font(Theme.Fonts.heading)
            TextField(L("desk.reason"), text: $reason, axis: .vertical)
                .accessibilityIdentifier("desk-reason")
            HStack(spacing: Theme.Space.s) {
                Spacer()
                Button(L("desk.cancel"), role: .cancel) { refusing = false }
                    .buttonStyle(.bordered)
                    .keyboardShortcut(.cancelAction)
                Button(L("desk.confirm_refuse"), role: .destructive) {
                    refusing = false
                    Task { await submit(.refuse(reason: reason)) }
                }
                .buttonStyle(.bordered)
                .disabled(busy || !store.state.online || reason.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
        .padding(Theme.Space.xl)
        .frame(width: 420)
    }

    /// Close it with no answer: why, if the person says.
    private var closeSheet: some View {
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            Text(verbatim: L("desk.close_heading")).font(Theme.Fonts.heading)
            TextField(L("desk.close_reason"), text: $reason, axis: .vertical)
                .accessibilityIdentifier("desk-close-reason")
            HStack(spacing: Theme.Space.s) {
                Spacer()
                Button(L("desk.cancel"), role: .cancel) { closing = false }
                    .buttonStyle(.bordered)
                    .keyboardShortcut(.cancelAction)
                Button(L("desk.confirm_close"), role: .destructive) {
                    closing = false
                    let why = reason.trimmingCharacters(in: .whitespacesAndNewlines)
                    Task { await submit(.close(reason: why.isEmpty ? nil : why)) }
                }
                .buttonStyle(.bordered)
                .disabled(busy || !store.state.online)
            }
        }
        .padding(Theme.Space.xl)
        .frame(width: 420)
    }

    #if DEBUG
    private func showSnapshot(_ scene: Snapshot.DeskPresentation) {
        switch scene {
        case .delivered:
            guard let detail, let destination = detail.destination,
                  let label = detail.destinationLabel else { return }
            outcome = DeskOutcomeView(kind: .delivered, delivered: true, destination: destination,
                                      destinationLabel: label, committee: "payments", seq: 75, reason: nil)
        case .failed:
            attempt = Attempt(id: "", choice: .forward)
            actionError = "The destination is temporarily unavailable."
        case .refusing:
            outcome = nil
            refusing = true
        case .dismissRefusal:
            refusing = false
        }
    }
    #endif

    @ViewBuilder private func controls(_ detail: DeskItemView) -> some View {
        if let outcome {
            switch outcome.kind {
            case .delivered, .refused:
                let key = outcome.kind == .delivered ? "desk.delivered" : "desk.refused"
                Text(verbatim: L(key, outcome.destinationLabel, String(outcome.seq)))
                    .help(outcome.destination)
                    .accessibilityLabel(L(key, outcome.destination, String(outcome.seq)))
                    .accessibilityIdentifier("desk-outcome")
            case .answered:
                Text(verbatim: L("desk.answered", outcome.committee, String(outcome.seq)))
                    .accessibilityIdentifier("desk-outcome")
            case .closed:
                Text(verbatim: L("desk.closed", String(outcome.seq)))
                    .accessibilityIdentifier("desk-outcome")
            }
        } else if let actionError {
            Text(verbatim: actionError)
                .foregroundStyle(Theme.attention)
                .textSelection(.enabled)
                .accessibilityIdentifier("desk-action-error")
            if let attempt {
                Button(L("desk.retry")) { Task { await run(attempt) } }
                    .buttonStyle(.bordered)
                    .disabled(busy || !store.state.online)
            }
        } else if detail.actions.isEmpty, let waits = detail.waitsOn ?? detail.blocked {
            // Nothing to do from here: whom or what it waits on.
            Text(verbatim: waits).foregroundStyle(Theme.onSurfaceVariant)
                .accessibilityIdentifier("desk-read-only")
        } else if busy {
            ProgressView().controlSize(.small)
        }
    }

    /// What the item is; what can be done with it now (Forward and Refuse
    /// for a request between committees; answering is the composer below);
    /// Close, the original thread and the committee in its menu.
    @ToolbarContentBuilder private var toolbar: some ToolbarContent {
        ToolbarItem(placement: .navigation) {
            Text(verbatim: DeskEntryDetail.title(item, detail))
                .font(.headline)
                .lineLimit(1)
                .padding(.horizontal, Theme.Space.xs)
                .accessibilityAddTraits(.isHeader)
        }
        .sharedBackgroundVisibility(.hidden)
        ToolbarSpacer(.flexible)
        if let detail, outcome == nil, actionError == nil,
           detail.actions.contains(.forwardAndAuthorize) || detail.actions.contains(.forward) || detail.actions.contains(.refuse) {
            ToolbarItemGroup(placement: .primaryAction) {
                if detail.actions.contains(.forwardAndAuthorize) {
                Button { Task { await submit(.forwardAndAuthorize(note: nil)) } } label: {
                    Label(L("desk.forward_authorize_title"), systemImage: "checkmark.seal.fill")
                }
                .buttonStyle(.borderedProminent)
                .accessibilityIdentifier("desk-forward-authorize")
                .help(L("desk.forward_authorize_title"))
                .disabled(busy || !store.state.online)
                }
                if detail.actions.contains(.forward) {
                Button { Task { await submit(.forward) } } label: {
                    // Send, not Share's arrow: it goes on to its addressee without authorizing execution.
                    Label(L("desk.forward_only_title"), systemImage: "paperplane")
                }
                .buttonStyle(.bordered)
                .accessibilityIdentifier("desk-forward")
                .help(L("desk.forward_only_title"))
                .disabled(busy || !store.state.online)
                }
                if detail.actions.contains(.refuse) {
                Button { refusing = true } label: {
                    // A no-entry sign, unlike Take's raised hand.
                    Label(L("desk.refuse_title"), systemImage: "nosign")
                }
                .help(L("desk.refuse_title"))
                .disabled(busy || !store.state.online)
                }
            }
        }
        ToolbarItem(placement: .primaryAction) {
            Menu {
                if let detail, outcome == nil, detail.actions.contains(.close) {
                    Button(role: .destructive) { reason = ""; closing = true } label: {
                        Label(L("desk.close"), systemImage: "archivebox")
                    }
                    .disabled(busy || !store.state.online)
                    Divider()
                }
                if let detail {
                    Button {
                        store.openThread(committee: detail.thread.committee, root: detail.thread.root)
                    } label: {
                        Label(L("desk.original_thread"), systemImage: "bubble.left.and.bubble.right")
                    }
                }
                Button { store.place = .committee(item.committee) } label: {
                    Label(L("committees.open", item.committee), systemImage: "person.3")
                }
            } label: {
                Label(L("thread.more"), systemImage: "ellipsis")
            }
            .menuIndicator(.hidden)
        }
    }

    /// The page's title by what the item is, as its card's chip says: a
    /// question or note to the Speaker, or a request for the committee it
    /// would be forwarded to.
    static func title(_ item: DocketEntry, _ detail: DeskItemView? = nil) -> String {
        let at = "\(item.committee) #\(item.seq)"
        if let detail,
           detail.actions.contains(.forward) || detail.actions.contains(.forwardAndAuthorize),
           let to = detail.destinationLabel {
            return L("desk.title_request_for", to, at)
        }
        let kind = item.kindLabel.prefix(1).uppercased() + item.kindLabel.dropFirst()
        return L("desk.title_to_speaker", kind, at)
    }

    private func load() async {
        loadError = nil
        do {
            detail = try await store.deskItem(item)
            syncDeskCommands()
        }
        catch { loadError = describe(error) }
    }

    private func syncDeskCommands() {
        guard let detail, outcome == nil, actionError == nil, !busy else {
            store.deskCommands = nil
            return
        }
        let actions = detail.actions
        store.deskCommands = DeskCommandBridge(
            forwardAndAuthorize: actions.contains(.forwardAndAuthorize)
                ? { Task { await submit(.forwardAndAuthorize(note: nil)) } } : nil,
            forwardOnly: actions.contains(.forward)
                ? { Task { await submit(.forward) } } : nil,
            refuse: actions.contains(.refuse)
                ? { refusing = true } : nil
        )
    }

    private func submit(_ choice: DeskChoice) async {
        guard !busy else { return }
        do {
            let value = Attempt(id: try store.newDeskActionId(), choice: choice)
            attempt = value
            await run(value)
        } catch { actionError = describe(error) }
    }

    private func run(_ attempt: Attempt) async {
        guard !busy, let detail else { return }
        busy = true
        defer { busy = false }
        do {
            outcome = try await store.decideDeskItem(item, itemId: detail.eventId, id: attempt.id, choice: attempt.choice)
            actionError = nil
            if case .answer = attempt.choice { answer = "" }
        } catch { actionError = describe(error) }
    }
}

/// A permission prompt waiting in a hosted terminal: since when, what for,
/// and the ways to decide it. A Codex or Claude Code permission prompt is
/// answered from here, as the person (`senate session approve`); a choice
/// only seen on the screen is decided by attaching. Inside a session's own
/// card it is `tinted`, so what waits on you stands out from the rest.
struct PromptBlock: View {
    let store: CoreStore
    let session: HostedSession
    var tinted = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        let busy = store.isBusy("session:\(session.label)")
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            VStack(alignment: .leading, spacing: Theme.Space.s) {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    // A wiggle as a new prompt comes in.
                    Image(systemName: "hand.raised.fill")
                        .foregroundStyle(Theme.attention)
                        .symbolEffect(.wiggle, value: session.promptSince)
                        .symbolEffectsRemoved(reduceMotion)
                        .accessibilityHidden(true)
                    if let since = session.promptSince {
                        TimedMention(date: since) { L("prompt.waiting", $0) }
                            .font(Theme.Fonts.text)
                            .foregroundStyle(Theme.onSurface)
                    }
                }
                if let tool = session.promptTool, !tool.isEmpty {
                    CodeBlock(text: tool, lines: 3)
                }
            }
            .accessibilityElement(children: .combine)
            // In one row while it fits (a narrow pane: two).
            ViewThatFits(in: .horizontal) {
                HStack(spacing: Theme.Space.s) {
                    decisions
                    attach(busy: busy)
                }
                VStack(alignment: .leading, spacing: Theme.Space.s) {
                    HStack(spacing: Theme.Space.s) { decisions }
                    HStack(spacing: Theme.Space.s) { attach(busy: busy) }
                }
            }
            .disabled(busy || !store.state.online)
        }
        // Tinted, it stands over the input card: the card's insets and corner.
        .padding(.horizontal, tinted ? 14 : 0)
        .padding(.vertical, tinted ? 12 : 0)
        .frame(maxWidth: tinted ? .infinity : nil, alignment: .leading)
        .background(
            tinted ? Theme.attentionContainer : .clear,
            in: RoundedRectangle(cornerRadius: UnifiedBottomBar.cardRadius, style: .continuous)
        )
    }

    @ViewBuilder private var decisions: some View {
        if session.promptAnswerable {
            Button(L("prompt.allow")) { decide(.allow) }
                .buttonStyle(.borderedProminent)
                .tint(Theme.primaryFill)
        }
        if session.promptAnswerable {
            Button(L("prompt.always")) { decide(.allowForSession) }
                .buttonStyle(.bordered)
                .help(L("prompt.always_help"))
        }
        if session.promptAnswerable {
            Button(L("prompt.deny"), role: .destructive) { decide(.deny) }
                .buttonStyle(.bordered)
        }
    }

    @ViewBuilder private func attach(busy: Bool) -> some View {
        Button(L("prompt.attach")) { store.attach(session) }
            .buttonStyle(.bordered)
            .help(L("prompt.attach_help"))
        if busy { ProgressView().controlSize(.small) }
    }

    private func decide(_ decision: ApprovalDecision) {
        Task { await store.decide(session, decision) }
    }
}

/// One Codex approval request.
struct ApprovalCard: View {
    let store: CoreStore
    let approval: ApprovalRequest
    var gate: SessionGate? = nil

    var body: some View {
        let busy = store.isBusy("approval:\(approval.id)")
        let actionsDisabled = busy || !store.state.online
        let session = store.session(gate?.session ?? approval.thread)
        let codex = store.state.codex.first { $0.thread == approval.thread }
        let canAllow = gate?.actions.contains(.allow) ?? true
        let canDeny = gate?.actions.contains(.deny) ?? true
        let canAllowForSession = gate?.actions.contains(.allowForSession) ?? true
        let canDenyAndStop = gate?.actions.contains(.denyAndStop) ?? true
        let context = [
            approval.cwd.map { L("approvals.in", $0) },
            approval.reason,
            approval.files.isEmpty ? nil : L("approvals.files", approval.files.joined(separator: ", ")),
        ].compactMap { $0 }
        GateRow(
            symbol: "lock.shield",
            title: approval.command ?? gate?.summary ?? approval.summary,
            isCommand: approval.command != nil,
            meta: GateMeta.line(
                committee: session?.committee ?? codex?.committee,
                agent: session?.displayName ?? codex?.agent ?? "codex"
            ),
            since: approval.receivedAt,
            context: context,
            busy: busy
        ) {
            if canAllow {
                RowIconButton(symbol: "checkmark.circle.fill", label: L("approvals.allow"), tint: Theme.primary) {
                    decide(.allow)
                }
                .disabled(actionsDisabled)
            }
            if canDeny {
                RowIconButton(symbol: "xmark.circle", label: L("approvals.deny"), tint: Theme.danger) { decide(.deny) }
                    .disabled(actionsDisabled)
            }
        } menu: {
            if canAllow {
                Button(L("approvals.allow")) { decide(.allow) }
                    .disabled(actionsDisabled)
            }
            if canAllowForSession {
                Button(L("approvals.allow_session")) { decide(.allowForSession) }
                    .disabled(actionsDisabled)
            }
            if canDeny {
                Button(L("approvals.deny"), role: .destructive) { decide(.deny) }
                    .disabled(actionsDisabled)
            }
            if canDenyAndStop {
                Button(L("approvals.deny_stop"), role: .destructive) { decide(.denyAndStop) }
                    .help(L("approvals.deny_stop_help"))
                    .disabled(actionsDisabled)
            }
            if let session {
                Divider()
                Button(L("approvals.open_session")) { store.place = .session(session.sessionId) }
            }
        }
    }

    private func decide(_ decision: ApprovalDecision) {
        Task { await store.decide(approval, decision) }
    }
}

/// A gate row's second line, in plain secondary text.
enum GateMeta {
    /// `refund-v2 · codex`: the committee, then the agent; either may be missing.
    static func line(committee: String?, agent: String?) -> String {
        [committee, agent].compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: " · ")
    }
}

/// A row of something holding an agent at a permission, in three lines as
/// Mail's are: what it is; where and who, in plain secondary text; its
/// context, with how long it has waited at the end. Allow and Deny are icons
/// shown only while the row is hovered; everything else it can do is in its
/// context menu (right-click), and both are its VoiceOver actions.
struct GateRow<Actions: View, MenuItems: View>: View {
    let symbol: String
    let title: String
    let isCommand: Bool
    /// Where and who: `refund-v2 · codex`.
    let meta: String
    let since: Date?
    let context: [String]
    var busy = false
    @ViewBuilder let actions: Actions
    @ViewBuilder let menu: MenuItems

    var body: some View {
        HoverActionsRow {
            VStack(alignment: .leading, spacing: 3) {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Image(systemName: symbol)
                        .font(.system(size: 13))
                        .foregroundStyle(Theme.attention)
                        .frame(width: 16)
                        .accessibilityHidden(true)
                    Text(verbatim: title)
                        .font((isCommand ? Theme.Fonts.code : Theme.Fonts.text).weight(.semibold))
                        .foregroundStyle(Theme.onSurface)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .help(title)
                    Spacer(minLength: 0)
                }
                Group {
                    if !meta.isEmpty {
                        Text(verbatim: meta)
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                    HStack(alignment: .firstTextBaseline, spacing: 6) {
                        Text(verbatim: context.joined(separator: " · "))
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(.tertiary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .help(context.joined(separator: "\n"))
                            .frame(maxWidth: .infinity, alignment: .leading)
                        if busy { ProgressView().controlSize(.mini) }
                        if let since {
                            Ago(date: since)
                                .font(Theme.Fonts.meta)
                                .foregroundStyle(.secondary)
                                .fixedSize()
                        }
                    }
                }
                .padding(.leading, 22)
            }
            .accessibilityElement(children: .combine)
            .accessibilityActions { actions }
        } actions: {
            actions
        }
        .contextMenu { menu }
    }
}
