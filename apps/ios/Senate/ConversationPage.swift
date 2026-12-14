import SenateCore
import SwiftUI
import UIKit
import WebKit

/// What the conversation page shows on iOS: a session's timeline, a
/// thread's events, or a conference's.
enum ConversationContent {
    case session(SessionTimeline)
    case thread(ThreadView)
    case conference(ConferenceDetailView)

    /// Which conversation it is: the page starts again when it changes.
    var key: String {
        switch self {
        case let .session(t): "s/\(t.sessionId)"
        case let .thread(view): "t/\(view.committee)/\(view.root)"
        case let .conference(detail): "c/\(detail.summary.id)"
        }
    }
}

/// A session's timeline, kept current: the shared `SessionTimeline` read
/// as a tail (filled when it folds into too few rows), then what the Mac
/// streams as it grows; read again after a reset or an end.
@Observable
final class TimelineFollower {
    private(set) var timeline: SessionTimeline?
    @ObservationIgnored private var core: (any AppCoreProtocol)?

    /// Read and follow `sessionId` until the task is cancelled.
    func follow(_ sessionId: String, committee: String?, core: any AppCoreProtocol, person: @escaping () -> String?) async {
        let t = SessionTimeline(sessionId: sessionId)
        t.committee = committee
        timeline = t
        self.core = core
        while !Task.isCancelled {
            do {
                guard let available = try await t.readTail({ before in
                    try await core.timeline(sessionId: sessionId, before: before, limit: SessionTimeline.page)
                }, current: { timeline === t }) else { return }
                guard available else { return }
                let (stream, continuation) = AsyncStream<TimelineEvent>.makeStream()
                try core.watchTimeline(sessionId: sessionId, after: t.lastSeq ?? 0, listener: TimelineEvents(continuation))
                defer { core.stopTimeline(sessionId: sessionId) }
                events: for await event in stream {
                    guard timeline === t else { return }
                    switch event {
                    case let .delta(delta):
                        if delta.reset { break events }
                        t.merge(delta, person: person())
                    case .end:
                        break events
                    }
                }
            } catch {
                t.loading = false
                t.error = (error as? CoreError).map { "\($0)" } ?? error.localizedDescription
            }
            // Ended or reset: read again in a moment.
            try? await Task.sleep(for: .seconds(1))
        }
    }

    func stop() {
        if let t = timeline { core?.stopTimeline(sessionId: t.sessionId) }
    }

    /// The pages before the first item read ("Show earlier").
    func loadOlder() async {
        guard let core, let t = timeline else { return }
        let sessionId = t.sessionId
        try? await t.loadOlder({ before in
            try await core.timeline(sessionId: sessionId, before: before, limit: SessionTimeline.page)
        }, current: { timeline === t })
    }
}

/// The conversation on the shared web page (apps/shared/web), as on the
/// Mac: the same engine (`ConversationEngine.swift`), one web view per
/// page here. A reply pill or a Senate card opens its thread
/// (`openThread`).
struct ConversationView: UIViewRepresentable {
    let content: ConversationContent?
    let person: String?
    var openThread: (String, UInt64) -> Void = { _, _ in }
    var loadOlder: () -> Void = {}
    /// The core a session's dropped images are read through, for their
    /// pictures.
    var core: (any AppCoreProtocol)?
    /// Opens a `file:` link's path on the session's machine (Quick Look);
    /// without it the path is copied.
    var openFile: ((String) -> Void)?
    /// What the page shows, read here so a change updates the view.
    private let rows: [ConversationRow]
    private let state: [String: Bool]

    init(content: ConversationContent?, person: String?,
         openThread: @escaping (String, UInt64) -> Void = { _, _ in }, loadOlder: @escaping () -> Void = {},
         core: (any AppCoreProtocol)? = nil, openFile: ((String) -> Void)? = nil) {
        self.content = content
        self.person = person
        self.openThread = openThread
        self.loadOlder = loadOlder
        self.core = core
        self.openFile = openFile
        if case let .session(t) = content {
            rows = t.loading ? [] : t.rows
            state = ["hasOlder": t.hasOlder, "loadingOlder": t.loadingOlder, "working": t.working]
        } else {
            rows = []
            state = [:]
        }
    }

    func makeCoordinator() -> ConversationPage { ConversationPage() }

    func makeUIView(context: Context) -> WKWebView {
        update(context.coordinator)
        return context.coordinator.web
    }

    func updateUIView(_: WKWebView, context: Context) {
        update(context.coordinator)
    }

    static func dismantleUIView(_: WKWebView, coordinator: ConversationPage) {
        coordinator.show(nil)
    }

    private func update(_ page: ConversationPage) {
        page.person = person
        page.openThread = openThread
        page.loadOlder = loadOlder
        page.core = core
        page.openFile = openFile
        page.show(content)
    }
}

/// A session's row with the pictures known of the images it names: a
/// picture read since is a change to send.
struct PicturedRow: Equatable {
    let row: PilledRow
    let pictures: [String]
}

/// One page in one web view: what it shows, sent through the shared
/// engine (rows, diffs, Markdown blocks, theme), and the page's actions,
/// each checked (`ConversationRates`, the rows and cards shown now).
final class ConversationPage: NSObject, WKNavigationDelegate, ConversationMessageTarget {
    let web: WKWebView
    var person: String?
    var openThread: (String, UInt64) -> Void = { _, _ in }
    var loadOlder: () -> Void = {}
    var core: (any AppCoreProtocol)?
    var openFile: ((String) -> Void)?

    private let bridge = ConversationWeb.bridge
    private var content: ConversationContent?
    private var source: String?
    private var ready = false
    private var diff = ConversationDiff()
    private var rates = ConversationRates()
    private let renderer = ConversationRenderer()
    /// What the page may name back: message keys, Senate cards' threads.
    private var keys: Set<String> = []
    private var cards: Set<String> = []
    /// A thread shows its latest events, a page more at a time.
    private var shownEvents = 300
    private static let eventPage = 300
    private var crashes: [ContinuousClock.Instant] = []

    override init() {
        BundleScheme.thumbnail = { IOSThumbnails.data(token: $0) }
        let config = ConversationWeb.configuration()
        config.dataDetectorTypes = []
        web = WKWebView(frame: .zero, configuration: config)
        super.init()
        ConversationWeb.install(self, platform: "ios", in: config.userContentController)
        web.navigationDelegate = self
        web.isOpaque = false
        web.backgroundColor = .clear
        web.scrollView.backgroundColor = .clear
        web.scrollView.keyboardDismissMode = .interactive
        web.allowsLinkPreview = false
        ConversationWeb.load(web)
    }

    // MARK: What to show

    /// Show `content`: the page starts again when the conversation changes.
    func show(_ content: ConversationContent?) {
        let source = content?.key
        if source != self.source {
            self.source = source
            diff.clear()
            if !keys.isEmpty { ConversationMarkdown.store.forget(keys: Array(keys)) }
            keys = []
            cards = []
            shownEvents = Self.eventPage
        }
        self.content = content
        push()
    }

    private typealias Row = ConversationDiff.Row

    private func encoder(committee: String?, session: String? = nil) -> ConversationEncoder {
        ConversationEncoder(
            committee: committee, person: person,
            markdown: { [unowned self] key, text in
                keys.insert(key)
                return ConversationMarkdown.encode(key: key, ConversationMarkdown.store.update(key: key, text: text))
            },
            card: { [unowned self] in cards.insert("\($0)#\($1)") },
            images: { [unowned self] in extractImages(from: $0, session: session) },
            thumbnails: { [unowned self] in thumbnails($0, session: session) }
        )
    }

    // MARK: Dropped images' pictures

    /// The small pictures of the dropped images a note names, as the page's
    /// URLs; those not pictured yet are read from the session's machine.
    private func thumbnails(_ text: String, session: String?) -> [String] {
        Self.dropImages(in: text).compactMap { path in
            if let url = IOSThumbnails.url(for: path) { return url }
            fetchThumbnail(path, session: session)
            return nil
        }
    }

    /// A user bubble: the pictures of the dropped images it names, and its
    /// text without their paths.
    private func extractImages(from text: String, session: String?) -> (text: String, images: [String]) {
        var urls: [String] = []
        var stripped: Set<String> = []
        for path in Self.dropImages(in: text) {
            if let url = IOSThumbnails.url(for: path) {
                urls.append(url)
                stripped.insert(path)
            } else {
                fetchThumbnail(path, session: session)
            }
        }
        return (Attachment.stripImagePaths(in: text, stripped: stripped), urls)
    }

    /// The images in a session's drops a note names, each on a line of its
    /// own.
    static func dropImages(in text: String) -> [String] {
        guard text.contains("/drops/") else { return [] }
        return Attachment.imagePaths(in: text).filter(IOSThumbnails.isDropImage)
    }

    /// The pictures known now of the images `row` names: when one arrives,
    /// the row is a change the page hears.
    private static func knownThumbnails(_ row: ConversationRow) -> [String] {
        let text: String
        switch row.kind {
        case let .user(t): text = t
        case let .senate(m): text = m.text
        default: return []
        }
        return dropImages(in: text).compactMap(IOSThumbnails.url(for:))
    }

    /// Read a dropped image from the session's machine (once a path, at
    /// most 20 MiB), make it small, and show the rows again.
    private func fetchThumbnail(_ path: String, session: String?) {
        guard let core, let session, IOSThumbnails.claim(path) else { return }
        Task { [weak self] in
            let data = try? await core.sessionReadFileBytes(sessionId: session, remotePath: path,
                                                            maxBytes: UInt64(IOSThumbnails.maxSourceBytes))
            let ok = await Task.detached(priority: .utility) {
                data.map { IOSThumbnails.remember(path: path, data: $0) } ?? false
            }.value
            IOSThumbnails.finish(path, ok: ok)
            if ok { self?.push() }
        }
    }

    /// The rows to show, the state line, and the keys a reset renders first.
    private func rows() -> (rows: [Row], state: [String: Bool], first: [String])? {
        switch content {
        case nil:
            return nil
        case let .session(t):
            let rows = t.loading ? [] : t.rows
            let session = t.sessionId
            let encoder = encoder(committee: t.committee, session: session)
            let out = rows.map { row in
                let pill = Self.pill(row)
                let value = PicturedRow(row: PilledRow(row: row, pill: pill), pictures: Self.knownThumbnails(row))
                return Row(id: row.id, value: value) {
                    encoder.encode(row, session: session, pill: pill)
                }
            }
            let first = rows.suffix(12).compactMap { row -> String? in
                if case .assistant = row.kind { return "s/\(session)/\(row.id)" }
                return nil
            }
            return (out, ["hasOlder": t.hasOlder, "loadingOlder": t.loadingOlder, "working": t.working], first)
        case let .thread(view):
            return events(view.events, committee: view.committee, root: view.root)
        case let .conference(detail):
            return events(detail.events, committee: detail.summary.id, root: 0)
        }
    }

    private func events(_ all: [ThreadEvent], committee: String, root: UInt64)
        -> (rows: [Row], state: [String: Bool], first: [String]) {
        let encoder = encoder(committee: committee)
        let events = all.suffix(shownEvents)
        let rows = events.map { event in
            Row(id: event.seq, value: event) { encoder.encode(event, committee: committee, root: root) }
        }
        let first = events.suffix(3).map { "t/\(committee)/\(root)/\($0.seq)" }
        return (rows, ["hasOlder": all.count > shownEvents, "loadingOlder": false], first)
    }

    /// The reply pill under a Senate message that belongs to a thread: its
    /// count is not known here, so it says "View thread" and opens it.
    private static func pill(_ row: ConversationRow) -> ThreadPill? {
        guard case let .senate(m) = row.kind, let committee = m.committee, let root = m.thread else { return nil }
        return ThreadPill(committee: committee, root: root, summary: nil, unread: false)
    }

    /// Send the page what changed since it last heard (`ConversationDiff`).
    private func push() {
        guard ready, let (rows, state, first) = rows() else { return }
        let (sent, rowsChanged) = diff.op(rows) { ConversationMarkdown.firstScreen(first, known: keys) }
        if !rowsChanged && state == diff.sentState { return }
        var op = sent
        op["state"] = state
        diff.commit(rows, state: state)
        call("window.senate.apply(op)", ["op": op])
    }

    private func call(_ js: String, _ args: [String: Any]) {
        guard ready else { return }
        web.callAsyncJavaScript(js, arguments: args, in: nil, in: bridge) { _ in }
    }

    private func sendTheme() {
        call("window.senate.theme(vars)", ["vars": ConversationTheme.vars()])
        call("window.senate.labels(l)", ["l": [
            "thinking": String(localized: "Thinking"), "copy": String(localized: "Copy"),
            "commands": String(localized: "%lld commands"), "earlier": String(localized: "Show earlier"),
            "working": String(localized: "working"),
        ]])
    }

    // MARK: From the page

    func handle(_ body: [String: Any]?, mainFrame: Bool) {
        guard mainFrame, let body, let action = body["action"] as? String, rates.allowed(action) else { return }
        switch action {
        case "ready":
            ready = true
            diff.clear()
            sendTheme()
            push()
        case "older":
            switch content {
            case let .session(t):
                guard t.hasOlder else { return }
                loadOlder()
            case let .thread(view):
                guard view.events.count > shownEvents else { return }
                shownEvents += Self.eventPage
                push()
            case let .conference(detail):
                guard detail.events.count > shownEvents else { return }
                shownEvents += Self.eventPage
                push()
            case nil:
                return
            }
        case "render":
            guard let key = body["key"] as? String, keys.contains(key),
                  let ids = body["ids"] as? [String], !ids.isEmpty, ids.count <= 4000,
                  ids.allSatisfy(ConversationMarkdown.isBlockId), let full = body["full"] as? Bool else { return }
            renderer.render(key: key, ids: ids, full: full, wanted: { [weak self] in self?.keys.contains($0) == true }) { [weak self] key, r in
                self?.call("window.senate.blocks(key, r)", ["key": key, "r": r])
            }
        case "expand":
            // The page keeps what is open; the id must be a row shown now.
            guard let id = (body["id"] as? NSNumber)?.uint64Value, diff.shows(id) else { return }
        case "link":
            guard let href = body["href"] as? String, href.utf8.count < 4096, let url = URL(string: href),
                  let scheme = url.scheme?.lowercased() else { return }
            if scheme == "file" {
                // A path on the session's machine, never this device's:
                // fetched and shown in Quick Look, else its path copied.
                guard let path = RemoteFileLink.path(href) else { return }
                if case .session = content, let openFile {
                    openFile(path)
                } else {
                    UIPasteboard.general.string = path
                }
            } else if ["http", "https", "mailto"].contains(scheme) {
                UIApplication.shared.open(url)
            }
        case "copy":
            guard let text = body["text"] as? String, text.utf8.count < 4_000_000 else { return }
            UIPasteboard.general.string = text
        case "thread", "openThreadFocus":
            // A Senate card or its reply pill: the thread, over the page.
            guard let committee = body["committee"] as? String,
                  let thread = (body["thread"] as? NSNumber)?.uint64Value,
                  cards.contains("\(committee)#\(thread)") else { return }
            openThread(committee, thread)
        default:
            return
        }
    }

    // MARK: Navigation: the page only

    func webView(_: WKWebView, decidePolicyFor action: WKNavigationAction) async -> WKNavigationActionPolicy {
        ConversationWeb.allows(action) ? .allow : .cancel
    }

    func webView(_: WKWebView, decidePolicyFor response: WKNavigationResponse) async -> WKNavigationResponsePolicy {
        ConversationWeb.allows(response) ? .allow : .cancel
    }

    func webViewWebContentProcessDidTerminate(_: WKWebView) {
        ready = false
        let now = ContinuousClock.now
        crashes = crashes.filter { now - $0 < .seconds(60) } + [now]
        // Again and again: stop, rather than loop.
        guard crashes.count <= 3 else { return }
        ConversationWeb.load(web)
    }
}
