import AppKit
import SenateCore
import SwiftUI
import WebKit

/// What the conversation page shows: a session's timeline or a thread.
enum ConversationSource: Hashable {
    case session(String)
    case thread(committee: String, root: UInt64)
    case conference(String)
    #if DEBUG
    /// Tests: these messages, as an agent's replies.
    case fixture([String])
    /// Tests: the rows set under this name (`fixtureRows`), as a session's.
    case fixtureRows(String)
    /// Tests: the thread set under this name (`fixtureThreads`), as a
    /// thread's events.
    case fixtureThread(String)
    #endif
}

/// The conversation, as one web page in one `WKWebView` kept for the app's
/// life and shown by whichever page needs it (a session, a thread); the
/// header, the prompt card and the composer around it stay native.
///
/// What it draws: rows the app sends (what was typed, the agent's replies,
/// tool calls, to-dos, Senate messages, a thread's events). A message's
/// Markdown is parsed and rendered in the core (`MarkdownStore`,
/// senate-markdown): the page gets its blocks, then diffs naming the blocks
/// that changed, and each block's HTML (a fixed set of tags and classes,
/// text escaped) when it asks, near the viewport or in idle time.
///
/// Safety:
/// - The page, its stylesheets and the one script come only from the app
///   bundle, through the `senate-app:` scheme, which serves five known
///   files and the Content-Security-Policy as a response header: nothing
///   else loads (no network, images, fonts, frames, forms, workers) and
///   the page's own world runs no script at all.
/// - The script runs in a content world of its own ("senate"); the message
///   handler exists only there, so nothing in the page's world can call
///   the app or the bridge's functions. Data goes in as call arguments,
///   never as script.
/// - Where WebKit has Trusted Types, the one HTML sink (the renderer's
///   output) goes through one named policy, and the page requires it.
/// - A content rule list blocks every http(s), ws(s), file, ftp, data and
///   blob load, whatever the page says; if it does not compile, the page
///   is not loaded.
/// - Navigation away from the page, new windows, downloads and drops are
///   refused; the context menu keeps Copy, Look Up, Translate and Speech.
/// - The page sends back a fixed set of actions, each checked (shape, the
///   rows shown now, a rate) before anything happens; links open in the
///   browser only for http, https and mailto.
/// - The website data store is not persistent; if the page's process
///   ends, the page is loaded again and sent everything.
@MainActor
final class ConversationPage: NSObject, ConversationMessageTarget {
    let web: PageWebView
    /// The view showing the web view now.
    weak var host: PageHost?
    /// The hosts on screen, the newest last: a page pushed on the window's
    /// stack takes the web view; popped, it goes back to the one below.
    private var hosts: [WeakHost] = []
    /// Where the reader was in each conversation left (its row at the top
    /// and how far down the window, or the foot), to come back to it.
    private var anchors: [ConversationSource: [String: Any]] = [:]
    /// The conversation just shown, still to be put back where it was.
    private var restoring: ConversationSource?
    private let bridge = ConversationWeb.bridge
    private weak var store: CoreStore?
    private(set) var source: ConversationSource?
    private var ready = false

    /// Messages' Markdown, parsed and rendered in the core.
    nonisolated static var markdown: MarkdownStore { ConversationMarkdown.store }
    private let renderer = ConversationRenderer()

    /// What the page shows now: rows by id, in order, and the state line.
    private var diff = ConversationDiff()
    /// What the page may name back: message keys, Senate cards' threads.
    private var keys: Set<String> = []
    private var cards: Set<String> = []
    /// A thread shows its latest events, a page more at a time.
    private var shownEvents = 300
    private static let eventPage = 300
    /// Message keys by source, the latest few sources kept in the core.
    private var keysBySource: [ConversationSource: Set<String>] = [:]
    private var recentSources: [ConversationSource] = []

    #if DEBUG
    /// Tests: rows to show under a name (`ConversationSource.fixtureRows`).
    static var fixtureRows: [String: [ConversationRow]] = [:]
    /// Tests: threads to show under a name (`ConversationSource.fixtureThread`).
    static var fixtureThreads: [String: ThreadView] = [:]
    #endif

    /// Pictures of a session's drops read from the machine that runs it,
    /// when this Mac cannot read them from its own disk.
    private let remoteThumbs = RemoteThumbnails()
    /// The row being encoded now: the one a picture still to read is for.
    private var encodingRow: UInt64?

    /// The find bar's state, which its view reads.
    let find = PageFind()
    let turns = PageTurns()
    private var turnSourceVersion = 0

    init(store: CoreStore?) {
        self.store = store
        BundleScheme.thumbnail = { Thumbnails.data(token: $0) }
        let config = ConversationWeb.configuration()
        web = PageWebView(frame: .zero, configuration: config)
        super.init()
        ConversationWeb.install(self, platform: "macos", in: config.userContentController)
        web.page = self
        web.navigationDelegate = self
        web.uiDelegate = self
        web.underPageBackgroundColor = .clear
        web.setValue(false, forKey: "drawsBackground")
        web.allowsBackForwardNavigationGestures = false
        web.allowsMagnification = false
        web.allowsLinkPreview = false
        web.pageZoom = store?.app.textZoom ?? AppModel.defaultTextZoom
        remoteThumbs.core = { [weak store] in store?.core }
        remoteThumbs.hydrated = { [weak self] in self?.push() }
        load()
        observe()
        trackZoom()
    }

    private func load() {
        ConversationWeb.load(web) { Log.app.error("conversation page: \($0, privacy: .public)") }
    }

    // MARK: What to show

    /// Show `source`: the page starts again when it changes.
    func show(_ source: ConversationSource) {
        guard source != self.source else { return }
        // Where the reader is in the one left: read before the next is
        // sent (the page runs calls in the order they are made).
        if let old = self.source, ready {
            web.callAsyncJavaScript("return window.senate.anchor()", arguments: [:], in: nil, in: bridge) { [weak self] result in
                if case let .success(value) = result, let a = value as? [String: Any] { self?.anchors[old] = a }
            }
        }
        restoring = anchors[source] != nil ? source : nil
        self.source = source
        turnSourceVersion += 1
        turns.source = source
        turns.markers = []
        turns.activeID = nil
        diff.clear()
        keys = []
        cards = []
        shownEvents = Self.eventPage
        if find.visible { closeFind() }
        remember(source)
        push()
        track()
    }

    #if DEBUG
    /// Tests: send the page what changed in the fixture rows, as a
    /// session's timeline change would.
    func pushFixture() { push() }
    #endif

    /// Keep the core's documents for the last few sources, not more.
    private func remember(_ source: ConversationSource) {
        recentSources.removeAll { $0 == source }
        recentSources.append(source)
        while recentSources.count > 4 {
            let old = recentSources.removeFirst()
            anchors[old] = nil
            if let gone = keysBySource.removeValue(forKey: old) { Self.markdown.forget(keys: Array(gone)) }
        }
    }

    private func trackZoom() {
        guard let app = store?.app else { return }
        withObservationTracking {
            let zoom = app.textZoom
            if abs(web.pageZoom - zoom) > 0.001 {
                web.pageZoom = zoom
            }
        } onChange: { [weak self] in
            Task { @MainActor in
                self?.trackZoom()
            }
        }
    }

    /// Follow what the source reads from: SwiftUI does not tell a view
    /// whose inputs are the same objects that their contents changed.
    private var generation = 0
    private func track() {
        generation += 1
        let mine = generation
        guard let store, let source else { return }
        withObservationTracking {
            switch source {
            case let .session(id):
                if let t = store.timeline, t.sessionId == id {
                    _ = (t.rows, t.turns, t.loading, t.hasOlder, t.loadingOlder, t.available)
                }
                _ = store.sentNotes[id]
                // The reply pills' counts.
                _ = (store.threads.revisions, store.threads.peeked, store.threads.seen)
            case .thread:
                _ = (store.thread, store.threadError, store.focusedThreadView)
            case .conference:
                _ = (store.conference, store.conferenceError)
            #if DEBUG
            case .fixture, .fixtureRows, .fixtureThread:
                break
            #endif
            }
        } onChange: { [weak self] in
            Task { @MainActor in
                guard let self, self.generation == mine else { return }
                self.push()
                self.track()
            }
        }
    }

    /// One row: its id, what it is now (to tell a change), and its data.
    private typealias Row = ConversationDiff.Row

    private func rows() -> (rows: [Row], state: [String: Bool])? {
        guard let source else { return nil }
        switch source {
        case let .session(id):
            guard let store, let t = store.timeline, t.sessionId == id else { return ([], [:]) }
            let rows = t.loading ? [] : t.rows
            // Notes sent from the composer and not delivered yet, at the
            // foot, rendered as pending user bubbles until they land.
            let sent = t.loading ? [] : store.unconfirmed(id, in: t.items)
            let pending = sent.enumerated().map { i, note in
                let queued = note.queued(now: Clock.shared.now)
                return Row(id: UInt64.max - UInt64(sent.count - i), value: "\(note.committee)#\(note.seq)#\(queued)") { [unowned self] in
                    let extracted = extractImages(from: Mentions.shared.plain(note.text, committee: note.committee))
                    var payload: [String: Any] = [
                        "id": String(UInt64.max - UInt64(sent.count - i)),
                        "kind": "user",
                        "thinking": [String](),
                        "text": extracted.text,
                        "pending": queued ? L("session.note_queued") : L("session.note_sending"),
                    ]
                    if !extracted.images.isEmpty { payload["images"] = extracted.images }
                    return payload
                }
            }
            let pills = threadPills(rows)
            return (rows.map { row in
                let pill = pills[row.id]
                let value = HydratedRow(row: PilledRow(row: row, pill: pill), pictures: remoteThumbs.version(of: row.id))
                return Row(id: row.id, value: value) { [unowned self] in
                    encodingRow = row.id
                    defer { encodingRow = nil }
                    return encode(row, session: id, committee: t.committee, pill: pill)
                }
            } + pending,
                    ["hasOlder": t.hasOlder, "loadingOlder": t.loadingOlder])
        case let .thread(committee, root):
            guard let view = store?.readThread(committee: committee, root: root) else { return ([], [:]) }
            let events = view.events.suffix(shownEvents)
            return (events.map { event in Row(id: event.seq, value: event) { [unowned self] in encode(event, committee: committee, root: root) } },
                    ["hasOlder": view.events.count > shownEvents, "loadingOlder": false])
        case let .conference(id):
            guard let detail = store?.conference, detail.summary.id == id else { return ([], [:]) }
            let events = detail.events.suffix(shownEvents)
            return (events.map { event in Row(id: event.seq, value: event) { [unowned self] in encode(event, committee: id, root: 0) } },
                    ["hasOlder": detail.events.count > shownEvents, "loadingOlder": false])
        #if DEBUG
        case let .fixtureRows(name):
            let rows = Self.fixtureRows[name] ?? []
            let pills = threadPills(rows)
            return (rows.map { row in
                let pill = pills[row.id]
                return Row(id: row.id, value: PilledRow(row: row, pill: pill)) { [unowned self] in
                    encode(row, session: "fixture", committee: nil, pill: pill)
                }
            },
                    ["hasOlder": false, "loadingOlder": false])
        case let .fixtureThread(name):
            guard let view = Self.fixtureThreads[name] else { return ([], [:]) }
            return (view.events.map { event in
                Row(id: event.seq, value: event) { [unowned self] in encode(event, committee: view.committee, root: view.root) }
            }, ["hasOlder": false, "loadingOlder": false])
        case let .fixture(texts):
            return (texts.enumerated().map { i, text in
                Row(id: UInt64(i + 1), value: text) { [unowned self] in
                    ["id": i + 1, "kind": "assistant", "thinking": [String](), "md": markdown("f/\(i)", text)]
                }
            }, ["hasOlder": false, "loadingOlder": false])
        #endif
        }
    }

    /// Send the page what changed since it last heard: everything at first;
    /// rows read above (prepend); changed rows and rows after (upsert); else
    /// everything again.
    private func push() {
        guard ready, let (rows, state) = rows() else { return }
        let next = diff.op(rows, firstScreen: firstScreen)
        var op = next.op
        let rowsChanged = next.rowsChanged
        let markers = turnMarkers()
        if !rowsChanged && state == diff.sentState && markers == turns.markers { return }
        if op["type"] as? String == "reset" || !markers.map(\.id).elementsEqual(turns.markers.map(\.id)) {
            op["turns"] = ["version": turnSourceVersion,
                           "ids": markers.count >= 2 ? markers.map { String($0.id) } : []]
            if markers.count < 2 || !markers.contains(where: { $0.id == turns.activeID }) { turns.activeID = nil }
        }
        if turns.markers != markers { turns.markers = markers }
        op["state"] = state
        if op["type"] as? String == "reset" { Perf.mark("reset encoded (\(rows.count) rows)") }
        diff.commit(rows, state: state)
        call("window.senate.apply(op)", ["op": op])
        restore()
    }

    private func turnMarkers() -> [TurnMarker] {
        switch source {
        case let .session(id):
            guard let timeline = store?.timeline, timeline.sessionId == id, !timeline.loading else { return [] }
            if !timeline.turns.isEmpty {
                return timeline.turns.map { turn in
                    TurnMarker(
                        id: turn.seq,
                        prompt: Mentions.shared.plain(turn.prompt, committee: timeline.committee),
                        replyPreview: turn.replyPreview.map { Mentions.shared.plain($0, committee: timeline.committee) },
                        timestamp: turn.at
                    )
                }
            }
            return TurnMarker.timeline(timeline.items, person: store?.state.person) {
                Mentions.shared.plain($0, committee: timeline.committee)
            }
        case let .thread(committee, root):
            guard let view = store?.readThread(committee: committee, root: root) else { return [] }
            return TurnMarker.thread(view.events) { Mentions.shared.plain($0, committee: committee) }
        default:
            return []
        }
    }

    private var jumpTask: Task<Void, Never>?

    func jumpToTurn(_ id: UInt64, source: ConversationSource, animated: Bool) {
        jumpTask?.cancel()
        jumpTask = nil
        guard ready, self.source == source, turns.markers.contains(where: { $0.id == id }) else { return }
        switch source {
        case let .thread(committee, root):
            if let view = store?.readThread(committee: committee, root: root),
               let index = view.events.firstIndex(where: { $0.seq == id })
            {
                let needed = view.events.count - index
                if needed > shownEvents {
                    shownEvents = needed
                    push()
                }
            }
            call("window.senate.scrollToRow(id, 'top', animated)", ["id": String(id), "animated": animated])
        case let .session(sessionId):
            if let t = store?.timeline, t.sessionId == sessionId, let first = t.firstSeq, id < first {
                jumpTask = Task { @MainActor [weak self] in
                    guard let self, let store else { return }
                    await store.ensureLoaded(seq: id)
                    guard !Task.isCancelled, self.ready, self.source == source else { return }
                    self.push()
                    self.call("window.senate.scrollToRow(id, 'top', false)", ["id": String(id)])
                }
                return
            }
            call("window.senate.scrollToRow(id, 'top', animated)", ["id": String(id), "animated": animated])
        default:
            call("window.senate.scrollToRow(id, 'top', animated)", ["id": String(id), "animated": animated])
        }
    }

    /// Back to a conversation left: put it where the reader was, once its
    /// row is on the page.
    private func restore() {
        guard let source, restoring == source, let a = anchors[source], ready else { return }
        web.callAsyncJavaScript("return window.senate.restore(a)", arguments: ["a": a], in: nil, in: bridge) { [weak self] result in
            if case let .success(done) = result, done as? Bool == true, self?.restoring == source {
                self?.restoring = nil
            }
        }
    }

    // MARK: Hosts

    /// A host came on screen: it shows the page.
    func adopt(_ host: PageHost) {
        hosts.removeAll { $0.host == nil || $0.host === host }
        hosts.append(WeakHost(host: host))
        attach(to: host)
    }

    /// A host left the screen: the page goes back to the newest one still
    /// on it, showing what that one shows.
    func release(_ host: PageHost) {
        hosts.removeAll { $0.host == nil || $0.host === host }
        guard self.host === host || self.host == nil else { return }
        self.host = nil
        if let back = hosts.last(where: { $0.host?.window != nil })?.host { attach(to: back) }
    }

    private func attach(to host: PageHost) {
        self.host = host
        web.translatesAutoresizingMaskIntoConstraints = true
        web.autoresizingMask = [.width, .height]
        web.frame = host.bounds
        host.addSubview(web)
        if let source = host.source { show(source) }
    }

    /// Whether `ids` is `order` with rows read above it (`ConversationDiff`).
    static func prepended(_ order: [UInt64], _ ids: [UInt64]) -> (gone: Int, at: Int)? {
        ConversationDiff.prepended(order, ids)
    }

    // MARK: Rows as the page reads them

    private func markdown(_ key: String, _ text: String) -> [String: Any] {
        keys.insert(key)
        if let source { keysBySource[source, default: []].insert(key) }
        return ConversationMarkdown.encode(key: key, Self.markdown.update(key: key, text: text))
    }

    /// How rows read on the page (`ConversationEncoder`), with the drops'
    /// pictures and the cards this page may name back.
    private func encoder(committee: String?) -> ConversationEncoder {
        ConversationEncoder(
            committee: committee, person: store?.state.person,
            markdown: { [unowned self] in markdown($0, $1) },
            card: { [unowned self] in cards.insert("\($0)#\($1)") },
            images: { [unowned self] in extractImages(from: $0) },
            thumbnails: { [unowned self] in thumbnails($0) }
        )
    }

    private func encode(_ row: ConversationRow, session: String, committee: String?, pill: ThreadPill? = nil) -> [String: Any] {
        encoder(committee: committee).encode(row, session: session, pill: pill)
    }

    /// How many of the latest rows may have their threads read whole.
    private static let pillReadRows = 80

    /// The reply pill under each Senate message that belongs to a thread,
    /// by row id; threads no page lists are read whole, a few at a time.
    private func threadPills(_ rows: [ConversationRow]) -> [UInt64: ThreadPill] {
        guard let store else { return [:] }
        var pills: [UInt64: ThreadPill] = [:]
        var unknown: [(committee: String, root: UInt64)] = []
        // Only cards near the foot are read whole for their counts; older
        // ones say "View thread" until their committee's page lists them.
        let recent = Set(rows.suffix(Self.pillReadRows).map(\.id))
        for row in rows {
            guard case let .senate(m) = row.kind, let committee = m.committee, let root = m.thread else { continue }
            let summary = store.threads.summary(committee: committee, root: root)
            if summary == nil, recent.contains(row.id) { unknown.append((committee: committee, root: root)) }
            pills[row.id] = ThreadPill(committee: committee, root: root, summary: summary,
                                       unread: summary.map { store.threads.unread("\(committee):\(root)", lastSeq: $0.lastSeq) } ?? false)
        }
        if !unknown.isEmpty {
            // The newest first: those are the ones in view at the foot.
            let threads = store.threads
            Task { @MainActor in threads.peek(unknown.reversed()) }
        }
        return pills
    }

    /// Small pictures of the images a note names that were sent to a
    /// session (by this app, or in its drops): the page's URLs for them.
    private func thumbnails(_ text: String) -> [String] {
        Attachment.imagePaths(in: text).compactMap { thumbnail($0) }
    }

    /// A picture's URL for the page: kept, or read from this Mac's drops;
    /// else, on a session's page, asked of the machine that runs it (the
    /// row is drawn again when it arrives).
    private func thumbnail(_ path: String) -> String? {
        if let url = Thumbnails.url(for: path, home: store?.senateHome) { return url }
        if case let .session(id) = source {
            remoteThumbs.request(path, session: id, row: encodingRow)
        }
        return nil
    }

    /// Resolves local drop image paths to thumbnail URLs and removes those
    /// raw paths from user bubble text so users see clean pictures instead.
    private func extractImages(from text: String) -> (text: String, images: [String]) {
        var urls: [String] = []
        var stripped: Set<String> = []
        for path in Attachment.imagePaths(in: text) {
            if let url = thumbnail(path) {
                urls.append(url)
                stripped.insert(path)
            }
        }
        return (Attachment.stripImagePaths(in: text, stripped: stripped), urls)
    }

    private func encode(_ event: ThreadEvent, committee: String, root: UInt64) -> [String: Any] {
        encoder(committee: committee).encode(event, committee: committee, root: root)
    }

    /// What a reset shows first (it opens at the foot): the last messages'
    /// blocks rendered, in the same call, so the first screen takes one
    /// trip rather than two.
    private func firstScreen() -> [[String: Any]] {
        guard let source else { return [] }
        let prefix: String
        let ids: [UInt64]
        switch source {
        case let .session(id):
            prefix = "s/\(id)/"
            ids = (store?.timeline?.rows ?? []).suffix(12).compactMap { row in
                if case .assistant = row.kind { return row.id }
                return nil
            }
        case let .thread(committee, root):
            prefix = "t/\(committee)/\(root)/"
            ids = (store?.readThread(committee: committee, root: root)?.events ?? []).suffix(3).map(\.seq)
        case let .conference(id):
            prefix = "t/\(id)/0/"
            ids = (store?.conference?.events ?? []).suffix(3).map(\.seq)
        #if DEBUG
        case .fixture, .fixtureRows, .fixtureThread:
            return []
        #endif
        }
        return ConversationMarkdown.firstScreen(ids.map { prefix + String($0) }, known: keys)
    }

    // MARK: Rendering, off the main thread, one request at a time

    private func render(key: String, ids: [String], full: Bool) {
        renderer.render(key: key, ids: ids, full: full, wanted: { [weak self] in self?.keys.contains($0) == true }) { [weak self] key, r in
            self?.call("window.senate.blocks(key, r)", ["key": key, "r": r])
        }
    }

    // MARK: To the page

    private func call(_ js: String, _ args: [String: Any]) {
        guard ready else { return }
        web.callAsyncJavaScript(js, arguments: args, in: nil, in: bridge) { _ in }
    }

    private func sendTheme() {
        let vars = ConversationTheme.vars()
        call("window.senate.theme(vars)", ["vars": vars])
        call("window.senate.labels(l)", ["l": [
            "thinking": L("session.reasoning"), "copy": L("message.copy_code"), "commands": L("session.commands"),
            "earlier": L("session.earlier"),
        ]])
        let mdDebug = ProcessInfo.processInfo.environment["SENATE_APP_MD_DEBUG"] == "1"
        #if DEBUG
        call("window.senate.enableDebugShortcut(on)", ["on": true])
        #else
        if mdDebug { call("window.senate.enableDebugShortcut(on)", ["on": true]) }
        #endif
        if mdDebug { call("window.senate.debug(true)", [:]) }
    }

    // MARK: Find, select all

    func showFind() {
        find.visible = true
        find.focus += 1
    }

    func search(_ query: String, forward: Bool = true, again: Bool = false) {
        find.query = query
        guard !query.isEmpty else {
            find.count = 0
            find.index = 0
            call("window.senate.find(null, true, false)", [:])
            return
        }
        call("window.senate.find(q, f, a)", ["q": query, "f": forward, "a": again])
    }

    func closeFind() {
        find.visible = false
        find.query = ""
        find.count = 0
        find.index = 0
        call("window.senate.find(null, true, false)", [:])
        web.window?.makeFirstResponder(web)
    }

    /// Show a search's match: the row it is in, its blocks rendered (a
    /// tool call opened), scrolled to the first match in it, highlighted.
    func reveal(row: UInt64, query: String) async {
        for _ in 0..<200 where !ready { try? await Task.sleep(for: .milliseconds(25)) }
        _ = await evaluate("await window.senate.reveal(id, q); return true", ["id": row, "q": query])
    }

    func selectAll() {
        call("window.senate.selectAll()", [:])
    }

    // MARK: From the page: a fixed set of actions, each checked

    private var rates = ConversationRates()

    func handle(_ body: [String: Any]?, mainFrame: Bool) {
        guard mainFrame, let body, let action = body["action"] as? String, rates.allowed(action) else { return }
        switch action {
        case "ready":
            Perf.mark("page ready")
            ready = true
            diff.clear()
            sendTheme()
            push()
        case "older":
            switch source {
            case let .session(id):
                guard let t = store?.timeline, t.sessionId == id, t.hasOlder else { return }
                Task { await store?.loadOlder() }
            case let .thread(committee, root):
                guard let view = store?.readThread(committee: committee, root: root),
                      view.events.count > shownEvents else { return }
                shownEvents += Self.eventPage
                push()
            case let .conference(id):
                guard let detail = store?.conference, detail.summary.id == id,
                      detail.events.count > shownEvents else { return }
                shownEvents += Self.eventPage
                push()
            default:
                return
            }
        case "render":
            guard let key = body["key"] as? String, keys.contains(key),
                  let ids = body["ids"] as? [String], !ids.isEmpty, ids.count <= 4000,
                  ids.allSatisfy(ConversationMarkdown.isBlockId), let full = body["full"] as? Bool else { return }
            render(key: key, ids: ids, full: full)
        case "expand":
            // The page keeps what is open; the id must be a row shown now.
            guard let id = (body["id"] as? NSNumber)?.uint64Value, diff.shows(id) else { return }
        case "link":
            guard let href = body["href"] as? String, href.utf8.count < 4096, let url = URL(string: href),
                  let scheme = url.scheme?.lowercased() else { return }
            if scheme == "file" {
                if let machine = fileLinkMachine {
                    // The path is on another machine (a paired Mac, or the
                    // node or control plane the session runs on), not here:
                    // never open whatever this Mac has at it. On a
                    // session's page, fetch it from there to look at (its
                    // path is copied when it cannot be); else copy it.
                    if case let .session(id) = source, let store, let path = Self.remotePath(url) {
                        RemoteFilePreview.shared.open(remotePath: path, sessionId: id, machine: machine, store: store)
                    } else {
                        copyRemotePath(url, machine: machine)
                    }
                } else {
                    Self.revealLocalFile(url)
                }
            } else if ["http", "https", "mailto"].contains(scheme) {
                NSWorkspace.shared.open(url)
            }
        case "copy":
            guard let text = body["text"] as? String, text.utf8.count < 4_000_000 else { return }
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(text, forType: .string)
        case "thread", "openThreadFocus":
            // Clicking either the thread card or its reply pill opens the
            // iMessage-style Thread Focus overlay over the current content.
            guard let committee = body["committee"] as? String,
                  let thread = (body["thread"] as? NSNumber)?.uint64Value,
                  cards.contains("\(committee)#\(thread)") else { return }
            store?.openThreadFocus(committee: committee, seq: thread)
        case "found":
            guard find.visible, let count = (body["count"] as? NSNumber)?.intValue,
                  let index = (body["index"] as? NSNumber)?.intValue,
                  (0...1_000_000).contains(count), (0...count).contains(index) else { return }
            find.count = count
            find.index = index
        case "activeTurn":
            guard body["version"] as? Int == turnSourceVersion, turns.markers.count >= 2,
                  let key = body["id"] as? String, let id = UInt64(key),
                  turns.markers.contains(where: { $0.id == id }) else { return }
            if turns.activeID != id { turns.activeID = id }
        default:
            return
        }
    }

    /// Suffixes of documents, code and images opened in their default app.
    /// Anything else, a directory or an app, script or installer above all,
    /// is only selected in Finder: a link in an agent's reply never runs.
    /// `.py` is left out: its default app can be Python Launcher, which runs it.
    static let openableFileSuffixes: Set<String> = [
        "md", "markdown", "txt", "rs", "swift", "json", "toml", "yaml", "yml", "log", "csv",
        "pdf", "png", "jpg", "jpeg", "gif", "html", "css", "js", "ts",
    ]

    /// The local file a `file:` link names, without query or fragment (such
    /// as `#L10-L20`), or nil for a remote host or a relative path.
    static func localFile(_ url: URL) -> URL? {
        guard url.isFileURL, url.host.map({ $0.isEmpty || $0.lowercased() == "localhost" }) ?? true,
              var parts = URLComponents(url: url, resolvingAgainstBaseURL: false) else { return nil }
        parts.fragment = nil
        parts.query = nil
        guard let clean = parts.url, clean.path.hasPrefix("/"), clean.path.count > 1 else { return nil }
        return URL(fileURLWithPath: clean.path).standardizedFileURL
    }

    /// The machine a `file:` link of this page names a path on, when that
    /// is not this Mac: the session's own machine (it may run on another
    /// machine of the control plane even when the app talks to this Mac's
    /// daemon), else the paired Mac shown. Nil: open it here.
    private var fileLinkMachine: String? {
        guard let store else { return nil }
        if case let .session(id) = source, let session = store.session(id) {
            return store.app.remoteMachine(of: session)
        }
        return store.app.remoteMachine(of: nil)
    }

    /// A `file:` link's path on another machine: copied, with a note
    /// naming that machine.
    private func copyRemotePath(_ url: URL, machine: String) {
        guard let path = Self.remotePath(url) else { return }
        copyPathOnMachine(path, machine: machine, store: store)
    }

    /// The path a `file:` link names on whichever Mac wrote it, without
    /// query or fragment; nil for a relative one.
    static func remotePath(_ url: URL) -> String? {
        guard url.isFileURL, var parts = URLComponents(url: url, resolvingAgainstBaseURL: false) else { return nil }
        parts.fragment = nil
        parts.query = nil
        let path = parts.url?.path ?? ""
        return path.hasPrefix("/") && path.count > 1 ? path : nil
    }

    private static func revealLocalFile(_ url: URL) {
        // A symlink is judged by what it points to, so `notes.md -> Tool.app` is not opened.
        guard let file = localFile(url)?.resolvingSymlinksInPath() else { return }
        var isDirectory: ObjCBool = false
        guard FileManager.default.fileExists(atPath: file.path, isDirectory: &isDirectory) else {
            // Gone: show the nearest folder that is still there.
            let parent = file.deletingLastPathComponent()
            if FileManager.default.fileExists(atPath: parent.path) {
                NSWorkspace.shared.activateFileViewerSelecting([parent])
            }
            return
        }
        if !isDirectory.boolValue, openableFileSuffixes.contains(file.pathExtension.lowercased()) {
            NSWorkspace.shared.open(file)
        } else {
            NSWorkspace.shared.activateFileViewerSelecting([file])
        }
    }

    // MARK: Tests, measurement and snapshots

    private var observers: [NSObjectProtocol] = []

    private func observe() {
        let center = NotificationCenter.default
        observers.append(center.addObserver(forName: Perf.scrollToRow, object: nil, queue: .main) { [weak self] note in
            let id = note.object as? UInt64
            MainActor.assumeIsolated { if let id { self?.call("window.senate.scrollToRow(id)", ["id": id]) } }
        })
        observers.append(center.addObserver(forName: Perf.openCall, object: nil, queue: .main) { [weak self] note in
            let id = note.object as? String
            MainActor.assumeIsolated { if let id { self?.call("window.senate.openCall(id)", ["id": id]) } }
        })
        #if DEBUG
        observers.append(center.addObserver(forName: Snapshot.scrollToTop, object: nil, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated { self?.call("window.senate.scrollToTop()", [:]) }
        })
        observers.append(center.addObserver(forName: Snapshot.expandTools, object: nil, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated { self?.call("window.senate.expandAll()", [:]) }
        })
        observers.append(center.addObserver(forName: Snapshot.scrollToItem, object: nil, queue: .main) { [weak self] note in
            let id = note.object as? UInt64
            let at = (note.userInfo?["anchor"] as? String) ?? "top"
            MainActor.assumeIsolated {
                if let id { self?.call("window.senate.scrollToRow(id, at)", ["id": id, "at": at]) }
            }
        })
        #endif
        Perf.pageStats = { [weak self] in await self?.pageStats() ?? "" }
        Perf.pageShown = { [weak self] in
            for _ in 0..<5000 {
                if await self?.evaluate("return await window.senate.shown()") as? Bool == true { return }
                try? await Task.sleep(for: .milliseconds(1))
            }
        }
    }

    /// Run `js` in the bridge's world (tests, measurement).
    func evaluate(_ js: String, _ args: [String: Any] = [:]) async -> Any? {
        guard ready else { return nil }
        return try? await web.callAsyncJavaScript(js, arguments: args, in: nil, contentWorld: bridge)
    }

    /// Whether the page has loaded and said it is ready.
    var isReady: Bool { ready }

    private func pageStats() async -> String {
        let stats = await evaluate("return window.senate.stats()") as? [String: Any]
        let n = { (k: String) in (stats?[k] as? NSNumber)?.doubleValue ?? 0 }
        return String(format: "page frames %.0f, over 25 ms %.0f, worst %.1f ms", n("frames"), n("slow"), n("worst"))
    }

    // MARK: Crash recovery

    private var crashes: [ContinuousClock.Instant] = []

    fileprivate func contentProcessEnded() {
        ready = false
        let now = ContinuousClock.now
        crashes = crashes.filter { now - $0 < .seconds(60) } + [now]
        // Again and again: stop, rather than loop.
        guard crashes.count <= 3 else {
            Log.app.error("conversation page: its process ended \(self.crashes.count) times in a minute; not reloading")
            return
        }
        load()
    }
}

// MARK: - Navigation, windows, downloads

extension ConversationPage: WKNavigationDelegate, WKUIDelegate {
    func webView(_ webView: WKWebView, decidePolicyFor action: WKNavigationAction,
                 decisionHandler: @escaping @MainActor (WKNavigationActionPolicy) -> Void) {
        decisionHandler(ConversationWeb.allows(action) ? .allow : .cancel)
    }

    func webView(_ webView: WKWebView, decidePolicyFor response: WKNavigationResponse,
                 decisionHandler: @escaping @MainActor (WKNavigationResponsePolicy) -> Void) {
        decisionHandler(ConversationWeb.allows(response) ? .allow : .cancel)
    }

    func webView(_ webView: WKWebView, navigationAction: WKNavigationAction, didBecome download: WKDownload) {
        download.cancel { _ in }
    }

    func webView(_ webView: WKWebView, navigationResponse: WKNavigationResponse, didBecome download: WKDownload) {
        download.cancel { _ in }
    }

    func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
        contentProcessEnded()
    }

    func webView(_ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
                 for action: WKNavigationAction, windowFeatures: WKWindowFeatures) -> WKWebView? {
        nil
    }

    func webView(_ webView: WKWebView, runJavaScriptAlertPanelWithMessage message: String,
                 initiatedByFrame frame: WKFrameInfo) async {}

    func webView(_ webView: WKWebView, runJavaScriptConfirmPanelWithMessage message: String,
                 initiatedByFrame frame: WKFrameInfo) async -> Bool { false }

    func webView(_ webView: WKWebView, runJavaScriptTextInputPanelWithPrompt prompt: String,
                 defaultText: String?, initiatedByFrame frame: WKFrameInfo) async -> String? { nil }
}

// MARK: - The web view

/// A session's row with how many times its drops' pictures arrived from
/// another machine: a new picture draws the row again.
private struct HydratedRow: Equatable {
    let row: PilledRow
    let pictures: Int
}

/// The page's web view: its context menu trimmed, drops refused, and
/// ⌘F / ⌘G / ⌘A going to the page's own find and select-all (which render
/// every block first, so they reach the whole conversation read).
final class PageWebView: WKWebView {
    weak var page: ConversationPage?

    /// Only these of WebKit's own menu items.
    private static let kept = [
        "WKMenuItemIdentifierCopy", "WKMenuItemIdentifierLookUp", "WKMenuItemIdentifierTranslate",
        "WKMenuItemIdentifierSpeechMenu",
    ]

    override func willOpenMenu(_ menu: NSMenu, with event: NSEvent) {
        super.willOpenMenu(menu, with: event)
        for item in menu.items.reversed() {
            let id = item.identifier?.rawValue ?? ""
            if !item.isSeparatorItem && !Self.kept.contains(id) { menu.removeItem(item) }
        }
        // No separators at the ends or doubled.
        while menu.items.first?.isSeparatorItem == true { menu.removeItem(at: 0) }
        while menu.items.last?.isSeparatorItem == true { menu.removeItem(at: menu.items.count - 1) }
        var last = false
        for item in menu.items.reversed() {
            if item.isSeparatorItem && last { menu.removeItem(item) }
            last = item.isSeparatorItem
        }
    }

    override func draggingEntered(_ sender: any NSDraggingInfo) -> NSDragOperation { [] }
    override func draggingUpdated(_ sender: any NSDraggingInfo) -> NSDragOperation { [] }
    override func performDragOperation(_ sender: any NSDraggingInfo) -> Bool { false }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        let mods = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
        if mods == .command, event.charactersIgnoringModifiers == "f" {
            page?.showFind()
            return true
        }
        return super.performKeyEquivalent(with: event)
    }

    override func selectAll(_ sender: Any?) {
        page?.selectAll()
    }
}

/// Shows the page's one web view where a page wants it. A page left
/// behind (SwiftUI may keep its view a while, and update it) never takes
/// the web view back: only a host that comes into a window claims it.
struct ConversationView: NSViewRepresentable {
    let page: ConversationPage
    let source: ConversationSource

    func makeNSView(context: Context) -> PageHost {
        let host = PageHost()
        host.page = page
        host.source = source
        return host
    }

    func updateNSView(_ host: PageHost, context: Context) {
        host.source = source
        if page.host === host { page.show(source) }
    }

    static func dismantleNSView(_ host: PageHost, coordinator: ()) {
        host.page?.release(host)
    }
}

/// Where the window's one web page is shown: a page on the navigation
/// stack holds one; the newest on screen has the web view.
final class PageHost: NSView {
    weak var page: ConversationPage?
    var source: ConversationSource?

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        guard let page else { return }
        if window != nil, source != nil { page.adopt(self) } else { page.release(self) }
    }
}

struct WeakHost {
    weak var host: PageHost?
}

/// The find bar over the conversation: what it looks for, how many it
/// found, which one is shown.
@Observable
final class PageFind {
    var visible = false
    var query = ""
    var count = 0
    var index = 0
    /// Bumped to put the cursor in the field again.
    var focus = 0
}

@Observable
final class PageTurns {
    var source: ConversationSource?
    var markers: [TurnMarker] = []
    var activeID: UInt64?
}

/// The conversation where a page shows it, with its find bar (⌘F).
struct ConversationPane: View {
    let store: CoreStore
    let source: ConversationSource
    /// The web page to show it in: the store's own, unless another is given
    /// (the focused thread's, over the timeline).
    var page: ConversationPage?
    /// Whether this pane draws its own turn scrubber overlay. Callers that
    /// constrain the pane inside a narrower column (like Thread Focus) can
    /// disable it here and mount `TurnScrubber` on the full-pane container so
    /// the rail stays at the same trailing edge as main content.
    var showScrubber: Bool = true
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    /// Split, only the focused pane's page answers ⌘F and ⌘G.
    @Environment(\.paneFocused) private var paneFocused

    var body: some View {
        let page = page ?? store.page
        ConversationView(page: page, source: source)
            .scrollEdgeEffectStyle(.soft, for: .vertical)
            .overlay {
                if showScrubber, page.turns.source == source, page.turns.markers.count >= 2 {
                    TurnScrubber(markers: page.turns.markers, activeID: page.turns.activeID) { id in
                        page.jumpToTurn(id, source: source, animated: !reduceMotion)
                    }
                    .id(source)
                }
            }
            .overlay(alignment: .topTrailing) {
                if page.find.visible { FindBar(page: page).padding(Theme.Space.s) }
            }
            .background {
                // In Dock mode, Edit > Find… / Find Next / Find Previous own ⌘F / ⌘G / ⇧⌘G.
                // Keep invisible shortcuts only for menu-bar-only mode where there is no menu bar.
                if paneFocused && !store.showInDock {
                    Group {
                        Button("") { page.showFind() }.keyboardShortcut("f")
                        Button("") { page.search(page.find.query, forward: true, again: true) }.keyboardShortcut("g")
                        Button("") { page.search(page.find.query, forward: false, again: true) }
                            .keyboardShortcut("g", modifiers: [.command, .shift])
                    }
                    .opacity(0)
                    .accessibilityHidden(true)
                }
            }
    }
}

/// Look for text in the conversation read so far.
private struct FindBar: View {
    let page: ConversationPage
    @State private var query = ""
    @FocusState private var focused: Bool
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    var body: some View {
        let find = page.find
        let content = HStack(spacing: Theme.Space.xs) {
            Image(systemName: "magnifyingglass").foregroundStyle(Theme.onSurfaceVariant)
            TextField(L("find.placeholder"), text: $query)
                .textFieldStyle(.plain)
                .frame(width: 180)
                .focused($focused)
                .onSubmit { page.search(query, forward: true, again: true) }
                .onChange(of: query) { _, q in page.search(q) }
                .onKeyPress(.escape) { page.closeFind(); return .handled }
            Text(verbatim: find.query.isEmpty ? "" : find.count == 0 ? L("find.none") : L("find.count", Int64(find.index), Int64(find.count)))
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.onSurfaceVariant)
                .monospacedDigit()
            Button { page.search(query, forward: false, again: true) } label: {
                Image(systemName: "chevron.up")
                    .frame(width: 24, height: 24)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.borderless).disabled(find.count == 0)
            .help(L("find.previous"))
            .accessibilityLabel(L("find.previous"))
            Button { page.search(query, forward: true, again: true) } label: {
                Image(systemName: "chevron.down")
                    .frame(width: 24, height: 24)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.borderless).disabled(find.count == 0)
            .help(L("find.next"))
            .accessibilityLabel(L("find.next"))
            Button { page.closeFind() } label: {
                Image(systemName: "xmark.circle.fill")
                    .frame(width: 24, height: 24)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.borderless)
            .foregroundStyle(Theme.onSurfaceVariant)
            .help(L("find.done"))
            .accessibilityLabel(L("find.done"))
        }
        .padding(.horizontal, Theme.Space.s)
        .padding(.vertical, 6)
        Group {
            if reduceTransparency {
                content
                    .background(Theme.bright, in: Capsule())
                    .overlay { Capsule().stroke(Theme.outline) }
            } else {
                content
                    .glassEffect(.regular, in: .capsule)
            }
        }
        .onAppear { query = find.query; focused = true }
        .onChange(of: find.focus) { focused = true }
    }
}
