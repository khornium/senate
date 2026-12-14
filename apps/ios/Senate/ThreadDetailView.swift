import SenateCore
import SwiftUI

/// One thread, root first, read as the person (which marks it seen), on
/// the shared conversation page (Markdown with code blocks, highlighting,
/// tables, status blocks and copy buttons, as on the Mac), with a compact
/// header + info popover, its actions (Take, Accept, Close with an
/// optional decision) and a reply box.
struct ThreadDetailView: View {
    @Environment(CoreStore.self) private var store
    let ref: Router.ThreadRef

    @State private var view: ThreadView?
    @State private var problem: String?
    @State private var reply = ""
    @State private var showInfo = false
    @State private var closing = false
    @State private var decision = ""

    /// When the thread last changed, as the Inbox knows it: read again then.
    private var revision: UInt64? {
        store.state?.inboxFeed.items.lazy.compactMap { item -> UInt64? in
            guard case let .thread(thread) = item.payload, thread.committee == ref.committee,
                  thread.rootSeq == ref.root else { return nil }
            return thread.updated
        }.first
    }

    var body: some View {
        ConversationView(content: view.map { .thread($0) }, person: store.state?.person)
            .ignoresSafeArea(edges: .bottom)
            .overlay {
                if view == nil {
                    if let problem {
                        ContentUnavailableView(String(localized: "Cannot read this thread"), systemImage: "exclamationmark.bubble",
                                               description: Text(problem))
                    } else {
                        ProgressView()
                    }
                }
            }
            .safeAreaInset(edge: .bottom) {
                VStack(spacing: 0) {
                    actionBar
                    Composer(text: $reply, placeholder: String(localized: "Reply"), canSend: store.canControl) {
                        let body = reply
                        let ok = await store.control("reply") { core in
                            try await core.reply(committee: ref.committee, thread: ref.root, body: body)
                        }
                        if ok {
                            reply = ""
                            await load()
                        }
                    }
                }
                .background(.bar)
            }
            .navigationTitle(view?.title ?? "")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .principal) {
                    VStack(spacing: 1) {
                        Text(view.map { Mentions.shared.plain($0.title, committee: $0.committee) } ?? "#\(ref.root)")
                            .font(.headline)
                            .lineLimit(1)
                        HStack(spacing: 4) {
                            Text(ref.committee).font(.caption2.monospaced()).foregroundStyle(.secondary)
                            if let state = view?.stateLabel {
                                Tag(state, tint: .gray)
                            }
                            if let phase = view?.phase {
                                Tag(phase, tint: .blue)
                            }
                            if view?.awaitingAcceptance == true {
                                Tag(String(localized: "to accept"), tint: .orange)
                            }
                        }
                    }
                }
                ToolbarItemGroup(placement: .primaryAction) {
                    if let view {
                        Button(String(localized: "Info"), systemImage: "info.circle") { showInfo = true }
                            .popover(isPresented: $showInfo) {
                                ThreadInfoPopover(view: view)
                                    .presentationCompactAdaptation(.popover)
                            }
                    }
                    Button(String(localized: "Refresh"), systemImage: "arrow.clockwise") {
                        Task { await load() }
                    }
                }
            }
            .alert(String(localized: "Close this thread?"), isPresented: $closing) {
                TextField(String(localized: "Decision (optional)"), text: $decision)
                Button(String(localized: "Close"), role: .destructive) { Task { await close() } }
                Button(String(localized: "Cancel"), role: .cancel) { decision = "" }
            } message: {
                Text("A decision, when written, is recorded in the thread in your name before it closes.")
            }
            .task(id: ref) { await load() }
            .onChange(of: revision) { Task { await load() } }
    }

    /// Take, Accept and Close, over the reply box.
    private var actionBar: some View {
        let archived = view?.state == "archived"
        return HStack(spacing: 8) {
            Button(String(localized: "Take"), systemImage: "hand.raised") {
                Task {
                    await store.control("take") { try await $0.take(committee: ref.committee, thread: ref.root) }
                    await load()
                }
            }
            if view?.awaitingAcceptance == true {
                Button(String(localized: "Accept"), systemImage: "checkmark.seal") {
                    Task {
                        await store.control("accept") { try await $0.accept(committee: ref.committee, thread: ref.root) }
                        await load()
                    }
                }
                .tint(Theme.success)
            }
            Spacer(minLength: 0)
            Button(String(localized: "Close"), systemImage: "archivebox", role: .destructive) { closing = true }
        }
        .buttonStyle(.bordered)
        .controlSize(.small)
        .disabled(!store.canControl || view == nil || archived)
        .padding(.horizontal)
        .padding(.top, 8)
    }

    /// Close the thread, recording the decision written first (the
    /// person's own, `closeThreadWithDecision`); with none, only close.
    private func close() async {
        let summary = decision.trimmingCharacters(in: .whitespacesAndNewlines)
        let ok = await store.control("close") { core in
            if !summary.isEmpty, let app = core as? AppCore {
                try await closeThreadWithDecision(core: app, committee: ref.committee, thread: ref.root, decision: summary)
            } else {
                try await core.close(committee: ref.committee, thread: ref.root)
            }
        }
        if ok { decision = "" }
        await load()
    }

    private func load() async {
        guard let core = store.core else { return }
        do {
            view = try await core.thread(committee: ref.committee, thread: ref.root)
            problem = nil
        } catch {
            problem = store.describe(error)
        }
    }
}

/// A thread over the page that opened it (a reply pill, a Senate card):
/// a sheet on iPhone (half height first), a sheet on iPad.
struct ThreadSheet: View {
    @Environment(\.dismiss) private var dismiss
    let ref: Router.ThreadRef

    var body: some View {
        NavigationStack {
            ThreadDetailView(ref: ref)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button(String(localized: "Done")) { dismiss() }
                    }
                }
        }
        .presentationDetents([.medium, .large])
        .presentationDragIndicator(.visible)
    }
}

extension Router.ThreadRef: Identifiable {
    var id: String { "\(committee):\(root)" }
}

private struct ThreadInfoPopover: View {
    let view: ThreadView

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(Mentions.shared.plain(view.title, committee: view.committee)).font(.headline)
            Divider()
            LabeledContent(String(localized: "Thread"), value: "#\(view.root)")
                .font(.caption.monospaced())
            LabeledContent(String(localized: "Committee"), value: view.committee)
                .font(.caption.monospaced())
            LabeledContent(String(localized: "Kind"), value: view.kindLabel)
                .font(.caption)
            if let state = view.stateLabel {
                LabeledContent(String(localized: "State"), value: state)
                    .font(.caption)
            }
            if let phase = view.phase {
                LabeledContent(String(localized: "Phase"), value: phase)
                    .font(.caption)
            }
            if let next = view.nextOwner {
                LabeledContent(String(localized: "Next"), value: Mentions.shared.plain(next, committee: view.committee))
                    .font(.caption)
            }
            if !view.artifacts.isEmpty {
                Divider()
                ForEach(view.artifacts, id: \.self) { artifact in
                    LabeledContent(artifact.label, value: artifact.value)
                        .font(.caption.monospaced())
                }
            }
            Divider()
            Button(String(localized: "Copy thread ref"), systemImage: "doc.on.doc") {
                UIPasteboard.general.string = "\(view.committee)#\(view.root)"
            }
            .font(.subheadline)
        }
        .padding()
        .frame(minWidth: 250, maxWidth: 340)
    }
}

/// An event in a thread, natively (the desk's item): who, what kind,
/// when, its Markdown body.
struct EventRow: View {
    let event: ThreadEvent
    let committee: String

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                Text(Mentions.shared.plain(event.by, committee: committee)).font(.subheadline.weight(.semibold))
                Text(event.kindLabel).font(.caption).foregroundStyle(.secondary)
                Spacer()
                Text(event.at, style: .relative).font(.caption2).foregroundStyle(.secondary)
            }
            if let via = event.via {
                Text(Mentions.shared.plain(via, committee: committee)).font(.caption).foregroundStyle(.secondary)
            }
            if let badge = event.executionAuthBadge { Tag(badge, tint: .purple) }
            if let status = event.status {
                StatusBlock(status: status, committee: committee)
            } else {
                Text(Mentions.shared.markdown(event.body, committee: committee))
                    .font(.body)
                    .textSelection(.enabled)
            }
        }
        .padding(.vertical, 4)
        .listRowBackground(event.mine ? Color.accentColor.opacity(0.06) : nil)
    }
}

struct StatusBlock: View {
    let status: StatusLine
    let committee: String

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(Mentions.shared.plain(status.line, committee: committee)).font(.subheadline)
            ForEach(Array(status.steps.enumerated()), id: \.offset) { _, step in
                Label(step.label, systemImage: step.done ? "checkmark.circle.fill" : "circle")
                    .font(.caption)
                    .foregroundStyle(step.done ? .green : .secondary)
            }
            ForEach(Array(status.links.enumerated()), id: \.offset) { _, link in
                if let url = URL(string: link.url), ["http", "https"].contains(url.scheme ?? "") {
                    Link(link.label, destination: url).font(.caption)
                }
            }
            if let reason = status.reason {
                Text(Mentions.shared.markdown(reason, committee: committee)).font(.callout)
            }
        }
    }
}

extension Mentions {
    /// Names as the person reads them, and inline Markdown as attributed
    /// text (the desk's event rows); only web links open from here.
    func markdown(_ text: String, committee: String?) -> AttributedString {
        let named = plain(text, committee: committee)
        let options = AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        guard var attributed = try? AttributedString(markdown: named, options: options) else {
            return AttributedString(named)
        }
        for run in attributed.runs {
            if let url = run.link, !["http", "https", "mailto"].contains(url.scheme ?? "") {
                attributed[run.range].link = nil
            }
        }
        return attributed
    }
}

/// A text box and a clean send button without shortcut hints, kept above the keyboard.
/// `leading` sits before the text box (a session's attachment menu);
/// `hasAttachments` lets a note go with no text.
struct Composer<Leading: View>: View {
    @Binding var text: String
    let placeholder: String
    let canSend: Bool
    var hasAttachments = false
    let leading: Leading
    let send: () async -> Void
    @State private var sending = false
    @FocusState private var focused: Bool

    init(text: Binding<String>, placeholder: String, canSend: Bool, hasAttachments: Bool = false,
         @ViewBuilder leading: () -> Leading, send: @escaping () async -> Void) {
        _text = text
        self.placeholder = placeholder
        self.canSend = canSend
        self.hasAttachments = hasAttachments
        self.leading = leading()
        self.send = send
    }

    var body: some View {
        HStack(alignment: .bottom, spacing: 8) {
            leading
            TextField(placeholder, text: $text, axis: .vertical)
                .lineLimit(1...6)
                .focused($focused)
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(.background.secondary, in: .rect(cornerRadius: 18))
                .disabled(!canSend)
            Button {
                Task {
                    sending = true
                    await send()
                    sending = false
                }
            } label: {
                if sending {
                    ProgressView()
                } else {
                    Image(systemName: "arrow.up.circle.fill").font(.title2)
                }
            }
            .disabled(!canSend || sending || (!hasAttachments && text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty))
            .accessibilityLabel(String(localized: "Send"))
        }
        .padding(.horizontal)
        .padding(.vertical, 8)
        .background(.bar)
        .overlay(alignment: .top) {
            if !canSend {
                Text("This device may only read here.").font(.caption2).foregroundStyle(.secondary).offset(y: -16)
            }
        }
    }
}

extension Composer where Leading == EmptyView {
    init(text: Binding<String>, placeholder: String, canSend: Bool, send: @escaping () async -> Void) {
        self.init(text: text, placeholder: placeholder, canSend: canSend, leading: { EmptyView() }, send: send)
    }
}
