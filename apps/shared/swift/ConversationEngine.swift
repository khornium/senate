import SenateCore
import SwiftUI
import WebKit
#if os(macOS)
import AppKit
#else
import UIKit
#endif

// The conversation page's engine, shared by the Mac and iOS apps: the one
// web page (apps/shared/web) in a `WKWebView`, fed rows the app encodes
// here, Markdown parsed and rendered in the core, and a fixed set of
// checked actions back. Each app keeps a thin host around it (an
// `NSViewRepresentable` on the Mac, a `UIViewRepresentable` on iOS) and
// says what to show; what the page is sent, and how, is the same on both.
//
// Safety (both apps):
// - The page, its stylesheets and the one script come only from the app
//   bundle, through the `senate-app:` scheme ([`BundleScheme`]), which
//   serves known files and the Content-Security-Policy as a response
//   header: nothing else loads and the page's own world runs no script.
// - The script runs in a content world of its own ("senate"); the message
//   handler exists only there. Data goes in as call arguments, never as
//   script.
// - A content rule list blocks every http(s), ws(s), file, ftp, data and
//   blob load ([`ConversationWeb.noNetwork`]); if it does not compile, the
//   page is not loaded.
// - The page sends back a fixed set of actions, each checked (shape, the
//   rows shown now, a rate: [`ConversationRates`]) before anything happens.

// MARK: - Thread pills

/// What a thread's reply pill says: how many replies, how it stands, when
/// it last moved.
struct ThreadSummary: Equatable {
    var replies: Int
    var state: String
    var lastSeq: UInt64
    var lastAt: Date?

    init(replies: Int, state: String, lastSeq: UInt64, lastAt: Date?) {
        self.replies = replies
        self.state = state
        self.lastSeq = lastSeq
        self.lastAt = lastAt
    }

    /// As its committee lists it: every message but the root is a reply.
    init(_ t: CommitteeThread) {
        self.init(replies: Int(max(t.messageCount ?? 1, 1) - 1), state: t.state, lastSeq: t.lastSeq, lastAt: t.lastAt)
    }

    /// As read whole: its messages (not its status updates) after the root.
    init(_ view: ThreadView) {
        let messages = view.events.filter { $0.status == nil && $0.seq != view.root }
        self.init(
            replies: messages.count, state: view.state ?? "active",
            lastSeq: view.events.last?.seq ?? view.root, lastAt: view.events.last?.at
        )
    }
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

// MARK: - Markdown, parsed and rendered in the core

enum ConversationMarkdown {
    /// Messages' Markdown, parsed and rendered in the core (senate-markdown).
    nonisolated static let store: MarkdownStore = {
        let store = MarkdownStore()
        Task.detached(priority: .utility) { store.warm() }
        return store
    }()

    /// A message's blocks as the page reads them.
    static func encode(key: String, _ u: MdUpdate) -> [String: Any] {
        ["key": key,
         "blocks": u.blocks.map { b -> [String: Any] in
             var o: [String: Any] = ["id": b.id, "kind": b.kind, "len": b.sourceLen, "lines": b.lines]
             if let l = b.language { o["lang"] = l }
             return o
         },
         "replaced": u.replaced, "appended": u.appended, "inserted": u.inserted, "removed": u.removed,
         "micros": u.micros]
    }

    /// Rendered blocks as the page reads them.
    static func result(_ r: MdRender, full: Bool) -> [String: Any] {
        let blocks = r.blocks.map { b -> [String: Any] in
            var o: [String: Any] = ["id": b.id]
            if let h = b.html { o["html"] = h }
            if !b.code.isEmpty {
                o["code"] = b.code.map { ["index": $0.index, "from": $0.fromLine, "lines": $0.lines] }
            }
            return o
        }
        return ["blocks": blocks, "full": full, "highlighted": r.highlightedLines,
                "codeLines": r.codeLines, "micros": r.micros]
    }

    /// What a reset shows first (it opens at the foot): these messages'
    /// blocks rendered, in the same call, so the first screen takes one
    /// trip rather than two. Only keys the page was sent.
    static func firstScreen(_ candidates: [String], known: Set<String>) -> [[String: Any]] {
        candidates.suffix(3).compactMap { key in
            guard known.contains(key) else { return nil }
            let blocks = store.blocks(key: key)
            return ["key": key, "r": result(store.render(key: key, ids: blocks, full: true), full: true)]
        }
    }

    /// A block id the page may name: `<n>:<n>`.
    nonisolated static func isBlockId(_ id: String) -> Bool {
        guard id.utf8.count < 24, let colon = id.firstIndex(of: ":") else { return false }
        return !id[..<colon].isEmpty && id[..<colon].allSatisfy(\.isASCII) && id[..<colon].allSatisfy(\.isNumber)
            && !id[id.index(after: colon)...].isEmpty && id[id.index(after: colon)...].allSatisfy { $0.isASCII && $0.isNumber }
    }
}

/// Renders blocks off the main thread, one request at a time, in order.
final class ConversationRenderer {
    private struct Request {
        let key: String
        let ids: [String]
        let full: Bool
        let wanted: (String) -> Bool
        let deliver: (String, [String: Any]) -> Void
    }

    private var renders: [Request] = []
    private var rendering = false
    private static let worker = Worker()

    actor Worker {
        func render(key: String, ids: [String], full: Bool) -> MdRender {
            ConversationMarkdown.store.render(key: key, ids: ids, full: full)
        }
    }

    /// Render `ids` of `key`; `deliver` gets the page's result, unless
    /// `wanted` says by then that the key is no longer shown.
    func render(key: String, ids: [String], full: Bool, wanted: @escaping (String) -> Bool,
                deliver: @escaping (String, [String: Any]) -> Void) {
        renders.append(Request(key: key, ids: ids, full: full, wanted: wanted, deliver: deliver))
        guard !rendering else { return }
        rendering = true
        Task { @MainActor in
            while !renders.isEmpty {
                let request = renders.removeFirst()
                let r = await Self.worker.render(key: request.key, ids: request.ids, full: request.full)
                // A source shown since: its blocks are no longer wanted.
                guard request.wanted(request.key) else { continue }
                request.deliver(request.key, ConversationMarkdown.result(r, full: request.full))
            }
            rendering = false
        }
    }
}

// MARK: - From the page: a fixed set of actions, at a rate

struct ConversationRates {
    /// At most so many of each action in a second.
    static let limits: [String: Int] = [
        "ready": 4, "older": 4, "render": 400, "expand": 30, "link": 4, "copy": 10, "thread": 4, "openThreadFocus": 4,
        "found": 60,
        "activeTurn": 240,
    ]
    private var counted: [String: (start: ContinuousClock.Instant, count: Int)] = [:]

    /// Whether `action` is one the page may send, and not too often.
    mutating func allowed(_ action: String) -> Bool {
        guard let rate = Self.limits[action] else { return false }
        let now = ContinuousClock.now
        var c = counted[action] ?? (now, 0)
        if now - c.start > .seconds(1) { c = (now, 0) }
        c.count += 1
        counted[action] = c
        return c.count <= rate
    }
}

// MARK: - To the page: what changed

/// What the page shows now (rows by id, in order, and the state line), and
/// what to send it next: everything at first; rows read above (prepend);
/// changed rows and rows after (upsert); else everything again.
struct ConversationDiff {
    /// One row: its id, what it is now (to tell a change), and its data.
    struct Row {
        let id: UInt64
        let value: any Equatable
        let encode: () -> [String: Any]
    }

    private(set) var sent: [UInt64: any Equatable] = [:]
    private(set) var order: [UInt64] = []
    private(set) var sentState: [String: Bool] = [:]

    /// The page starts again (a new source, a page loaded again).
    mutating func clear() {
        sent = [:]
        order = []
    }

    /// Whether the page shows the row `id` now.
    func shows(_ id: UInt64) -> Bool { sent[id] != nil }

    /// The operation that brings the page to `rows`, and whether any row
    /// changed; `firstScreen` fills a reset's first blocks.
    func op(_ rows: [Row], firstScreen: () -> [[String: Any]]) -> (op: [String: Any], rowsChanged: Bool) {
        let ids = rows.map(\.id)
        let changed = { (r: Row) in self.sent[r.id].map { !Self.same($0, r.value) } ?? false }
        var op: [String: Any]
        var rowsChanged = true
        if order.isEmpty || ids.isEmpty {
            op = ["type": "reset", "rows": rows.map { $0.encode() }]
            op["first"] = firstScreen()
        } else if let (gone, at) = Self.prepended(order, ids) {
            // Older rows above; the page's first row or two may have joined
            // a new one among them (a run of commands that now starts in
            // the older page): those go, the rest stay where they are.
            let kept = order.count - gone
            let added = rows.suffix(ids.count - at - kept)
            op = ["type": "prepend", "rows": rows[..<at].map { $0.encode() },
                  "remove": order.prefix(gone).map { String($0) },
                  "changed": (rows[at...].filter(changed) + added).map { $0.encode() }]
        } else if ids.count >= order.count, Array(ids.prefix(order.count)) == order {
            let all = rows.filter(changed) + rows.suffix(ids.count - order.count)
            rowsChanged = !all.isEmpty
            op = ["type": "upsert", "rows": all.map { $0.encode() }]
        } else {
            op = ["type": "reset", "rows": rows.map { $0.encode() }]
            op["first"] = firstScreen()
        }
        return (op, rowsChanged)
    }

    /// The page was sent `rows` and `state`.
    mutating func commit(_ rows: [Row], state: [String: Bool]) {
        sent = Dictionary(uniqueKeysWithValues: rows.map { ($0.id, $0.value) })
        order = rows.map(\.id)
        sentState = state
    }

    /// Whether `ids` is `order` with rows read above it: the page's rows
    /// from the `gone`-th on (none or the first one or two absorbed into a
    /// row above) follow, in order, at `at`.
    static func prepended(_ order: [UInt64], _ ids: [UInt64]) -> (gone: Int, at: Int)? {
        for gone in 0..<min(3, order.count) {
            let kept = order[gone...]
            guard let first = kept.first, let at = ids.firstIndex(of: first), at > 0,
                  ids[at...].prefix(kept.count).elementsEqual(kept) else { continue }
            // What went is no longer a row of its own.
            guard order.prefix(gone).allSatisfy({ !ids.contains($0) }) else { return nil }
            return (gone, at)
        }
        return nil
    }

    static func same(_ a: any Equatable, _ b: any Equatable) -> Bool {
        func equal<T: Equatable>(_ a: T, _ b: any Equatable) -> Bool { (b as? T) == a }
        return equal(a, b)
    }
}

// MARK: - Rows as the page reads them

/// Encodes a session's rows and a thread's (or conference's) events as the
/// page reads them: text and numbers only, Markdown as the core's blocks.
struct ConversationEncoder {
    /// The committee a session's mentions are named for.
    var committee: String?
    /// The person, whose own Senate messages read as their bubbles.
    var person: String?
    /// A message's Markdown under its key, as `ConversationMarkdown.encode`.
    var markdown: (_ key: String, _ text: String) -> [String: Any]
    /// A Senate card the page may name back (`committee#thread`).
    var card: (_ committee: String, _ thread: UInt64) -> Void
    /// What a user bubble shows: its text, images it names taken out.
    var images: (String) -> (text: String, images: [String]) = { ($0, []) }
    /// Small pictures of the images a Senate message names.
    var thumbnails: (String) -> [String] = { _ in [] }

    private func names(_ text: String) -> String { Mentions.shared.plain(text, committee: committee) }

    func encode(_ row: ConversationRow, session: String, pill: ThreadPill? = nil) -> [String: Any] {
        var out: [String: Any] = ["id": row.id, "thinking": row.thinking]
        if let pill { out["pill"] = pill.encoded }
        switch row.kind {
        case let .user(text):
            let extracted = images(text)
            out["id"] = String(row.id)
            out["kind"] = "user"
            out["text"] = extracted.text
            if !extracted.images.isEmpty { out["images"] = extracted.images }
        case let .assistant(text):
            out["kind"] = "assistant"
            out["md"] = markdown("s/\(session)/\(row.id)", names(text))
        case let .tools(members):
            out["kind"] = "group"
            out["members"] = members.map { encode($0, session: session) }
        case let .tool(call):
            out["kind"] = "tool"
            var tool: [String: Any] = ["callId": call.callId, "name": call.name, "kind": call.kind,
                                       "status": call.status, "title": call.title]
            if let o = call.output { tool["output"] = o }
            if let d = call.diff { tool["diff"] = d }
            if let e = call.exitCode { tool["exit"] = e }
            if let m = call.mcp { tool["mcp"] = m }
            out["tool"] = tool
        case let .todo(items):
            out["kind"] = "todo"
            out["todo"] = items.map { ["text": $0.text, "status": $0.status] }
        case let .notice(level, text): out["kind"] = "notice"; out["text"] = text; out["level"] = level
        case let .senate(m) where m.isFromPerson(person):
            // What the person sent through Senate: their own bubble.
            if let c = m.committee, let th = m.thread { card(c, th) }
            let extracted = images(names(m.text))
            out["id"] = String(row.id)
            out["kind"] = "user"
            out["text"] = extracted.text
            if !extracted.images.isEmpty { out["images"] = extracted.images }
        case let .senate(m):
            out["kind"] = "senate"
            // Its body as Markdown, as every other message: the same
            // blocks, rendered lazily, links only through the page's handler.
            var s: [String: Any] = [:]
            out["md"] = markdown("s/\(session)/\(row.id)", names(m.text))
            if let f = m.from { s["from"] = names(f) }
            if let k = m.kindLabel { s["kindLabel"] = k }
            if let c = m.committee { s["committee"] = c }
            let images = thumbnails(m.text)
            if !images.isEmpty { s["images"] = images }
            if let th = m.thread {
                s["thread"] = th
                if let c = m.committee { card(c, th) }
            }
            out["senate"] = s
        }
        return out
    }

    func encode(_ event: ThreadEvent, committee: String, root: UInt64) -> [String: Any] {
        // A task status: one activity line, its checklist and links; why
        // (an escalation's reason) in full under it, as Markdown like any
        // message body: the same renderer, raw HTML as text, links only
        // through the page's handler.
        if let s = event.status {
            var statusDict: [String: Any] = [
                "state": s.state, "line": Mentions.shared.plain(s.line, committee: committee),
                "steps": s.steps.map { ["label": $0.label, "done": $0.done] },
                "links": s.links.map { ["label": $0.label, "url": $0.url] },
                "artifacts": s.artifacts.map { ["label": $0.label, "value": $0.value] },
                "awaitingAcceptance": s.awaitingAcceptance,
            ]
            if let phase = s.phase { statusDict["phase"] = phase }
            if let nextOwner = s.nextOwner {
                statusDict["nextOwner"] = Mentions.shared.plain(nextOwner, committee: committee)
            }
            var row: [String: Any] = [
                "id": event.seq, "kind": "status",
                "by": Mentions.shared.plain(event.by, committee: committee),
                "when": event.at.formatted(.relative(presentation: .named)),
                "status": statusDict,
            ]
            if let reason = s.reason {
                row["md"] = markdown("t/\(committee)/\(root)/\(event.seq)", Mentions.shared.plain(reason, committee: committee))
            }
            return row
        }
        var row: [String: Any] = [
            "id": String(event.seq), "kind": "event", "mine": event.mine,
            "by": Mentions.shared.plain(event.by, committee: committee),
            "kindLabel": event.kindLabel,
            "when": event.at.formatted(.relative(presentation: .named)),
            "md": markdown("t/\(committee)/\(root)/\(event.seq)", Mentions.shared.plain(event.body, committee: committee)),
        ]
        // Words the Speaker's office carried: how they came, and who acted.
        if let via = event.via { row["via"] = Mentions.shared.plain(via, committee: committee) }
        if let badge = event.executionAuthBadge {
            row["executionAuthBadge"] = Mentions.shared.plain(badge, committee: committee)
        }
        if let mode = event.executionAuthMode {
            row["executionAuthMode"] = mode
        }
        return row
    }
}

// MARK: - The page's colours and face

enum ConversationTheme {
    /// The page's colour variables, from the app's design tokens.
    static let colors: [(String, Color)] = [
        ("fg", Theme.onSurface), ("dim", Theme.onSurfaceVariant), ("accent", Theme.primary),
        ("agent", Theme.agent), ("surface", Theme.surface), ("container", Theme.container),
        ("high", Theme.containerHigh), ("outline", Theme.outline), ("success", Theme.success),
        ("danger", Theme.danger), ("success-bg", Theme.successContainer),
        ("danger-bg", Theme.dangerContainer), ("committee", Theme.committee),
        ("attention", Theme.attention), ("attention-bg", Theme.attentionContainer),
        ("tok-keyword", Theme.Token.keyword), ("tok-string", Theme.Token.string),
        ("tok-number", Theme.Token.number), ("tok-comment", Theme.Token.comment),
        ("tok-type", Theme.Token.type), ("tok-name", Theme.Token.name),
        ("tok-operator", Theme.Token.operator_),
    ]

    /// Every colour resolved for Light (`light-*`) and Dark (`dark-*`), and
    /// the content's face (`content-font`).
    static func vars() -> [String: String] {
        var vars: [String: String] = [:]
        func css(_ r: CGFloat, _ g: CGFloat, _ b: CGFloat, _ a: CGFloat) -> String {
            let r = Int((r * 255).rounded()), g = Int((g * 255).rounded()), b = Int((b * 255).rounded())
            return a >= 0.999 ? "rgb(\(r) \(g) \(b))" : String(format: "rgb(%d %d %d / %.3f)", r, g, b, a)
        }
        #if os(macOS)
        let appearances: [(String, NSAppearance.Name)] = [
            ("light", .aqua),
            ("dark", .darkAqua),
            ("light-hc", .accessibilityHighContrastAqua),
            ("dark-hc", .accessibilityHighContrastDarkAqua),
        ]
        for (prefix, name) in appearances {
            NSAppearance(named: name)?.performAsCurrentDrawingAppearance {
                for (key, color) in colors {
                    let c = NSColor(color).usingColorSpace(.sRGB) ?? .gray
                    vars["\(prefix)-\(key)"] = css(c.redComponent, c.greenComponent, c.blueComponent, c.alphaComponent)
                }
            }
        }
        #else
        let variants: [(String, UIUserInterfaceStyle, UIAccessibilityContrast)] = [
            ("light", .light, .normal),
            ("dark", .dark, .normal),
            ("light-hc", .light, .high),
            ("dark-hc", .dark, .high),
        ]
        for (prefix, style, contrast) in variants {
            let traits = UITraitCollection(traitsFrom: [
                UITraitCollection(userInterfaceStyle: style),
                UITraitCollection(accessibilityContrast: contrast),
            ])
            for (key, color) in colors {
                var r: CGFloat = 0, g: CGFloat = 0, b: CGFloat = 0, a: CGFloat = 0
                UIColor(color).resolvedColor(with: traits).getRed(&r, green: &g, blue: &b, alpha: &a)
                vars["\(prefix)-\(key)"] = css(r, g, b, a)
            }
        }
        #endif
        vars["content-font"] = Theme.contentFont
        return vars
    }
}

// MARK: - The web view's plumbing

enum ConversationWeb {
    /// The content world the bridge script and its handler live in.
    static let bridge = WKContentWorld.world(name: "senate")

    /// A configuration for the page: nothing kept, the app's scheme, no
    /// windows or fullscreen.
    static func configuration() -> WKWebViewConfiguration {
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        config.setURLSchemeHandler(BundleScheme(), forURLScheme: BundleScheme.scheme)
        config.preferences.javaScriptCanOpenWindowsAutomatically = false
        config.preferences.isElementFullscreenEnabled = false
        config.defaultWebpagePreferences.allowsContentJavaScript = true
        return config
    }

    /// The bridge script (with `platform` as a class on the root, for the
    /// page's platform styles) and its handler for `target`, both in the
    /// bridge's world.
    static func install(_ target: any ConversationMessageTarget, platform: String,
                        in controller: WKUserContentController) {
        controller.add(ConversationMessageHandler(target), contentWorld: bridge, name: "senate")
        if let url = Bundle.main.url(forResource: "conversation", withExtension: "js"),
           let source = try? String(contentsOf: url, encoding: .utf8) {
            controller.addUserScript(
                WKUserScript(source: source + "\ndocument.documentElement.classList.add('\(platform)');",
                             injectionTime: .atDocumentEnd, forMainFrameOnly: true, in: bridge)
            )
        }
    }

    private static var compiled: WKContentRuleList?

    /// The rule list that blocks every network load, compiled once.
    static func noNetwork(_ done: @escaping @MainActor (WKContentRuleList?) -> Void,
                          failed: @escaping @MainActor (String) -> Void = { _ in }) {
        if let compiled { return done(compiled) }
        // The rule language has no alternation: one rule per scheme.
        let schemes = ["^https?:", "^wss?:", "^file:", "^ftp:", "^data:", "^blob:"]
        let rules = "[" + schemes.map { #"{"trigger":{"url-filter":""# + $0 + #""},"action":{"type":"block"}}"# }
            .joined(separator: ",") + "]"
        WKContentRuleListStore.default().compileContentRuleList(forIdentifier: "senate-no-network",
                                                                encodedContentRuleList: rules) { list, error in
            let message = error?.localizedDescription
            MainActor.assumeIsolated {
                if let message { failed("rule list: \(message)") }
                compiled = list
                done(list)
            }
        }
    }

    /// Load the page into `web` once the rule list is in place.
    static func load(_ web: WKWebView, failed: @escaping @MainActor (String) -> Void = { _ in }) {
        noNetwork({ [weak web] list in
            guard let web else { return }
            guard let list else {
                failed("the no-network rule list did not compile; the page is not loaded")
                return
            }
            let rules = web.configuration.userContentController
            rules.removeAllContentRuleLists()
            rules.add(list)
            web.load(URLRequest(url: BundleScheme.page))
        }, failed: failed)
    }

    /// Navigation: the page only, in the main frame, never a download.
    static func allows(_ action: WKNavigationAction) -> Bool {
        action.request.url == BundleScheme.page && action.targetFrame?.isMainFrame == true && !action.shouldPerformDownload
    }

    static func allows(_ response: WKNavigationResponse) -> Bool {
        response.response.url == BundleScheme.page && response.isForMainFrame && response.canShowMIMEType
    }
}

/// What the page's message handler hands its actions to.
protocol ConversationMessageTarget: AnyObject {
    func handle(_ body: [String: Any]?, mainFrame: Bool)
}

/// The page's message handler, holding its target weakly (the user content
/// controller would otherwise keep it alive).
final class ConversationMessageHandler: NSObject, WKScriptMessageHandler {
    weak var target: (any ConversationMessageTarget)?
    init(_ target: any ConversationMessageTarget) { self.target = target }
    func userContentController(_ c: WKUserContentController, didReceive message: WKScriptMessage) {
        let body = message.body as? [String: Any]
        let main = message.frameInfo.isMainFrame
        MainActor.assumeIsolated { target?.handle(body, mainFrame: main) }
    }
}

/// `senate-app://bundle/<name>`: the page's files from the app bundle,
/// and nothing else; the page comes with its Content-Security-Policy.
/// `senate-app://thumb/<token>`: a thumbnail the app registered, when the
/// app serves them (`thumbnail`).
final class BundleScheme: NSObject, WKURLSchemeHandler {
    static let scheme = "senate-app"
    static let page = URL(string: "senate-app://bundle/conversation.html")!
    /// The PNG of a registered thumbnail, by token (the Mac's drops).
    static var thumbnail: ((String) -> Data?)?
    private static let files: [String: String] = [
        "conversation.html": "text/html", "conversation.css": "text/css", "style-senate.css": "text/css",
    ]
    /// The page's world runs no script; styles only from here; nothing
    /// else at all. The one HTML sink goes through the "senate" policy.
    static let policy = [
        "default-src 'none'", "script-src 'none'", "style-src senate-app:",
        // Pictures only from the app itself: thumbnails it serves by token.
        "img-src senate-app:",
        "font-src 'none'", "connect-src 'none'", "media-src 'none'", "object-src 'none'",
        "frame-src 'none'", "child-src 'none'", "worker-src 'none'", "manifest-src 'none'",
        "base-uri 'none'", "form-action 'none'", "frame-ancestors 'none'",
        "require-trusted-types-for 'script'", "trusted-types senate",
    ].joined(separator: "; ")

    func webView(_ webView: WKWebView, start task: any WKURLSchemeTask) {
        if let url = task.request.url, url.host == "thumb", url.pathComponents.count == 2,
           let png = Self.thumbnail?(url.lastPathComponent) {
            let headers = ["Content-Type": "image/png", "X-Content-Type-Options": "nosniff"]
            task.didReceive(HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil, headerFields: headers)!)
            task.didReceive(png)
            task.didFinish()
            return
        }
        guard let url = task.request.url, url.host == "bundle", url.pathComponents.count == 2,
              let type = Self.files[url.lastPathComponent],
              let file = Bundle.main.url(forResource: url.deletingPathExtension().lastPathComponent,
                                         withExtension: url.pathExtension),
              let data = try? Data(contentsOf: file)
        else {
            task.didFailWithError(URLError(.fileDoesNotExist))
            return
        }
        var headers = ["Content-Type": "\(type); charset=utf-8", "X-Content-Type-Options": "nosniff"]
        if type == "text/html" { headers["Content-Security-Policy"] = Self.policy }
        task.didReceive(HTTPURLResponse(url: url, statusCode: 200, httpVersion: nil, headerFields: headers)!)
        task.didReceive(data)
        task.didFinish()
    }

    func webView(_ webView: WKWebView, stop task: any WKURLSchemeTask) {}
}

/// A value the compiler cannot see is only handed over, not shared.
nonisolated struct UncheckedSendable<T>: @unchecked Sendable {
    let value: T
    init(_ value: T) { self.value = value }
}
