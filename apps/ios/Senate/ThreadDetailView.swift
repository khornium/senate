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
    @State private var box = PageBox()
    @State private var bottomInset: CGFloat = 0

    /// When the thread last changed, as the Inbox knows it: read again then.
    private var revision: UInt64? {
        store.state?.inboxFeed.items.lazy.compactMap { item -> UInt64? in
            guard case let .thread(thread) = item.payload, thread.committee == ref.committee,
                  thread.rootSeq == ref.root else { return nil }
            return thread.updated
        }.first
    }

    var body: some View {
        let page = box.page
        ConversationView(content: view.map { .thread($0) }, person: store.state?.person,
                         page: page, bottomInset: bottomInset + 12)
            .underBottomBars($bottomInset)
            .overlay(alignment: .trailing) {
                if page.turns.markers.count >= 2 {
                    TurnScrubber(markers: page.turns.markers, activeID: page.turns.activeID) { page.jumpToTurn($0) }
                        .frame(width: 44)
                        .padding(.vertical, 12)
                        .padding(.bottom, bottomInset + 12)
                        .ignoresSafeArea(.all, edges: .bottom)
                }
            }
            .overlay(alignment: .top) {
                if page.find.visible {
                    FindBar(find: page.find, search: { page.search($0, forward: $1, again: $2) }, close: page.closeFind)
                        .padding(.top, 8)
                        .padding(.horizontal, 12)
                        .transition(.move(edge: .top).combined(with: .opacity))
                }
            }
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
            .safeAreaInset(edge: .bottom, spacing: 0) {
                ComposerDock {
                    actionPills
                } card: {
                    ComposerCard(text: $reply, placeholder: String(localized: "Reply"),
                                 enabled: store.canControl && view?.state != "archived",
                                 caption: view?.state == "archived" ? String(localized: "Closed") : nil,
                                 mentions: ComposerMentions.candidates(
                                     groups: store.state?.groups ?? [], committee: ref.committee,
                                     roster: store.state?.senates.first?.roster.first { $0.committee == ref.committee })) {
                        let body = reply
                        let ok = await store.control("reply") { core in
                            try await core.reply(committee: ref.committee, thread: ref.root, body: body)
                        }
                        if ok {
                            if reply == body { reply = "" }
                            await load()
                        }
                    }
                }
            }
            .background {
                Button("") { page.showFind() }
                    .keyboardShortcut("f", modifiers: .command)
                    .opacity(0)
                    .accessibilityHidden(true)
            }
            .animation(.snappy(duration: 0.2), value: page.find.visible)
            .navigationTitle(view?.title ?? "")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .principal) {
                    VStack(spacing: 1) {
                        Text(view.map { Mentions.shared.plain($0.title, committee: $0.committee) } ?? "#\(ref.root)")
                            .font(.headline)
                            .lineLimit(1)
                        HStack(spacing: 4) {
                            Text(ref.committee).font(.caption2.monospaced()).foregroundStyle(Theme.onSurfaceVariant)
                            if let state = view?.stateLabel {
                                Chip(state)
                            }
                            if let phase = view?.phase {
                                Chip(phase, tone: .accent)
                            }
                            if view?.awaitingAcceptance == true {
                                Chip(String(localized: "to accept"), tone: .attention)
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
                    Menu {
                        Button(String(localized: "Find in Conversation…"), systemImage: "magnifyingglass") { box.page.showFind() }
                        Button(String(localized: "Refresh"), systemImage: "arrow.clockwise") {
                            Task { await load() }
                        }
                        Button(String(localized: "Copy thread ref"), systemImage: "doc.on.doc") {
                            UIPasteboard.general.string = "\(ref.committee)#\(ref.root)"
                        }
                    } label: {
                        Image(systemName: "ellipsis")
                    }
                    .accessibilityLabel(String(localized: "More"))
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

    /// Take, Accept and Close: glass capsules just above the reply card.
    @ViewBuilder private var actionPills: some View {
        let archived = view?.state == "archived"
        if view != nil, !archived {
            HStack(spacing: 8) {
                Button {
                    Task {
                        await store.control("take") { try await $0.take(committee: ref.committee, thread: ref.root) }
                        await load()
                    }
                } label: {
                    Label(String(localized: "Take"), systemImage: "hand.raised")
                }
                .buttonStyle(.pill(.glass))
                if view?.awaitingAcceptance == true {
                    Button {
                        Task {
                            await store.control("accept") { try await $0.accept(committee: ref.committee, thread: ref.root) }
                            await load()
                        }
                    } label: {
                        Label(String(localized: "Accept"), systemImage: "checkmark.seal")
                    }
                    .buttonStyle(.pill(.success))
                }
                Spacer(minLength: 0)
                Button(role: .destructive) { closing = true } label: {
                    Label(String(localized: "Close"), systemImage: "archivebox")
                }
                .buttonStyle(.pill(.glass))
            }
            .disabled(!store.canControl)
        }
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
            if let badge = event.executionAuthBadge { Chip(badge, tone: .agent) }
            if let status = event.status {
                StatusBlock(status: status, committee: committee)
            } else {
                Text(Mentions.shared.markdown(event.body, committee: committee))
                    .font(.body)
                    .textSelection(.enabled)
            }
        }
        .padding(.vertical, 4)
        .listRowBackground(event.mine ? Theme.primaryContainer.opacity(0.35) : nil)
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
                    .foregroundStyle(step.done ? Theme.success : Theme.onSurfaceVariant)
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

