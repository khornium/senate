import AppKit
import Foundation
import Testing
import WebKit
@testable import Senate
import SenateCore

/// The conversation page in a real web view: what it renders, what it
/// lets out, what the page's own world can reach.
@MainActor
@Suite(.serialized)
struct ConversationPageTests {
    /// A page showing `messages`, every block rendered.
    private func page(_ messages: [String]) async throws -> ConversationPage {
        let page = ConversationPage(store: nil)
        for _ in 0..<500 where !page.isReady { try await Task.sleep(for: .milliseconds(20)) }
        try #require(page.isReady, "the page did not load")
        page.show(.fixture(messages))
        for _ in 0..<500 {
            if await page.evaluate("return document.querySelectorAll('.row').length") as? Int == messages.count { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        _ = await page.evaluate("await window.senate.renderAll(); return true")
        return page
    }

    /// Put `page` in an on-screen window and keep it rendering. WebKit
    /// stops animation frames and observers for a detached document, and
    /// also for an occluded window: a locked screen, a screen saver or a
    /// display that is off (CI, a remote run) occludes every window. Turn
    /// off occlusion detection for this web view, as WebKit's own tests do,
    /// so the page counts as visible whatever covers it. Test-only SPI.
    private func onScreen(_ page: ConversationPage) throws -> NSWindow {
        let setter = NSSelectorFromString("_setWindowOcclusionDetectionEnabled:")
        try #require(page.web.responds(to: setter), "WKWebView lost _setWindowOcclusionDetectionEnabled:")
        typealias SetBool = @convention(c) (AnyObject, Selector, Bool) -> Void
        unsafeBitCast(page.web.method(for: setter), to: SetBool.self)(page.web, setter, false)
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 600, height: 400),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = page.web
        window.orderFrontRegardless()
        return window
    }

    static let hostile = [
        "<script>window.hacked = 1</script>",
        "<img src=x onerror=\"window.hacked = 1\">",
        "<svg/onload=\"window.hacked = 1\">",
        "<iframe src=\"https://example.com\"></iframe>",
        "<a href=\"javascript:window.hacked = 1\">x</a> [y](javascript:window.hacked=1) [z](JaVaScRiPt:1)",
        "[d](data:text/html;base64,PHNjcmlwdD5hbGVydCgxKTwvc2NyaXB0Pg==) [f](file:///etc/passwd)",
        "[h](file://example.com/etc/passwd) [n](file:///etc/pass%0Awd) [b](file:///C:%5Cwindows)",
        "![image](https://example.com/a.png)",
        "<div style=\"background:url(https://example.com)\">x</div><style>body{display:none}</style>",
        "<form action=https://example.com><input name=a></form><object data=x></object>",
        "<base href=\"https://example.com/\"><meta http-equiv=refresh content=\"0;url=https://example.com\">",
        "| a | b |\n|---|---|\n| <img src=x onerror=1> | [x](javascript:1) |",
        "- [ ] <b onclick=\"window.hacked = 1\">task</b>\n- [x] done",
        "```html\n<script>window.hacked = 1</script>\n```",
        "> <script>window.hacked = 1</script>",
        "<details open ontoggle=\"window.hacked = 1\">x</details>",
    ]

    @Test func workingDoesNotInsertATranscriptFooter() async throws {
        let core = FakeCore()
        let store = CoreStore(makeCore: { core }, notifications: false)
        let timeline = SessionTimeline(sessionId: "secretary-layout-test")
        timeline.loading = false
        store.timeline = timeline
        let sessionPage = ConversationPage(store: store)
        for _ in 0..<500 where !sessionPage.isReady { try await Task.sleep(for: .milliseconds(20)) }
        try #require(sessionPage.isReady)
        sessionPage.show(.session(timeline.sessionId))
        let idleHeight = await sessionPage.evaluate("return document.getElementById('working').offsetHeight")
        #expect(idleHeight as? Int == 0)
        timeline.working = true
        sessionPage.pushFixture()
        let height = await sessionPage.evaluate("return document.getElementById('working').offsetHeight")
        #expect(height as? Int == 0)
    }

    @Test func turnMarkersFollowTheLoadedTimelineAndJumpToItsRows() async throws {
        let store = CoreStore(makeCore: { FakeCore() }, notifications: false)
        let timeline = SessionTimeline(sessionId: "turn-scrubber-test")
        store.timeline = timeline
        let first = 9_007_199_254_740_993 as UInt64
        let text = String(repeating: "A line of the prompt.\n", count: 80)
        timeline.replace(with: TimelinePage(sessionId: timeline.sessionId, available: true, unavailable: nil,
                                           items: [entry(first, text, user: true)], hasOlder: false,
                                           firstSeq: first, lastSeq: first, working: false))
        let page = ConversationPage(store: store)
        // The active turn is reported from an animation frame.
        let window = try onScreen(page)
        defer { window.orderOut(nil) }
        let source = ConversationSource.session(timeline.sessionId)
        page.show(source)
        for _ in 0..<500 where !page.isReady { try await Task.sleep(for: .milliseconds(20)) }
        try #require(page.isReady)
        #expect(page.turns.markers.map(\.id) == [first])
        let initialRail = await page.evaluate("return document.documentElement.classList.contains('has-turn-scrubber')")
        #expect(initialRail as? Bool == false)

        timeline.merge(TimelineDelta(items: [entry(first + 1, text, user: true)], working: false, reset: false))
        for _ in 0..<100 where page.turns.markers.count != 2 {
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(page.turns.markers.map(\.id) == [first, first + 1])
        let scrollbar = await page.evaluate("return getComputedStyle(document.documentElement).scrollbarWidth")
        #expect(scrollbar as? String == "none")
        let hasRail = await page.evaluate("return document.documentElement.classList.contains('has-turn-scrubber')")
        #expect(hasRail as? Bool == true)
        for _ in 0..<100 where page.turns.activeID != first + 1 {
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(page.turns.activeID == first + 1)
        let before = try #require(await page.evaluate("return document.scrollingElement.scrollTop") as? Double)
        page.jumpToTurn(first, source: source, animated: false)
        let after = try #require(await page.evaluate("return document.scrollingElement.scrollTop") as? Double)
        #expect(after < before)
        let box = await page.evaluate(
            "return document.querySelector('[data-id=\"' + id + '\"]').getBoundingClientRect().top",
            ["id": String(first)]
        )
        #expect(abs((box as? Double ?? .infinity) - 8) < 1)
        for _ in 0..<100 where page.turns.activeID != first {
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(page.turns.activeID == first)
        _ = await page.evaluate("document.scrollingElement.scrollTop = document.scrollingElement.scrollHeight")
        for _ in 0..<100 where page.turns.activeID != first + 1 {
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(page.turns.activeID == first + 1)

        page.show(.fixture(["Switched conversations"]))
        #expect(page.turns.markers.isEmpty)
        #expect(page.turns.activeID == nil)
    }

    @Test func hostileMarkdownRendersOnlyTheFixedSet() async throws {
        let page = try await page(Self.hostile)
        let report = await page.evaluate("""
            const allowed = new Set(["DIV","SPAN","BUTTON","P","H1","H2","H3","H4","H5","H6","UL","OL","LI","PRE","CODE",
              "BLOCKQUOTE","TABLE","THEAD","TBODY","TR","TH","TD","HR","BR","STRONG","EM","DEL","A","MAIN"]);
            const copyIconTags = new Set(["svg", "path", "rect"]);
            const bad = [];
            for (const e of document.querySelectorAll("#rows *")) {
              if (e.closest(".code-head button.copy") && copyIconTags.has(e.tagName.toLowerCase())) continue;
              if (!allowed.has(e.tagName)) bad.push("tag " + e.tagName);
              for (const a of e.attributes) {
                if (a.name.startsWith("on")) bad.push("attribute " + a.name);
                if (a.name === "style" && !e.classList.contains("ph")) bad.push("style on " + e.tagName);
                if (a.name === "src") bad.push("src on " + e.tagName);
              }
              if (e.tagName === "A") {
                const h = (e.getAttribute("href") || "").toLowerCase();
                // A local `file:///` link is kept for the host to check and
                // open; one naming a host is not.
                if (!/^(https?:|mailto:|file:[/][/][/])/.test(h)) bad.push("href " + h);
              }
            }
            return bad.join("; ")
            """) as? String
        #expect(report == "", "\(report ?? "no answer")")
        let hacked = try await page.web.callAsyncJavaScript("return typeof window.hacked", arguments: [:], contentWorld: .page)
        #expect(hacked as? String == "undefined")
    }

    @Test func thePagesOwnWorldReachesNothing() async throws {
        let page = try await page(["Hello"])
        let seen = try await page.web.callAsyncJavaScript(
            "return [typeof (window.webkit && window.webkit.messageHandlers && window.webkit.messageHandlers.senate), typeof window.senate].join('/')",
            arguments: [:], contentWorld: .page
        )
        #expect(seen as? String == "undefined/undefined")
    }

    @Test func nothingLoadsFromTheNetwork() async throws {
        let page = try await page(["Hello"])
        let fetch = await page.evaluate("try { await fetch('https://example.com/'); return 'loaded' } catch { return 'blocked' }")
        #expect(fetch as? String == "blocked")
        let image = await page.evaluate("""
            return await new Promise((r) => { const i = new Image(); i.onload = () => r('loaded'); i.onerror = () => r('blocked');
              i.src = 'https://example.com/a.png'; setTimeout(() => r('blocked'), 3000); })
            """)
        #expect(image as? String == "blocked")
        let socket = await page.evaluate("""
            return await new Promise((r) => { try { const s = new WebSocket('wss://example.com/'); s.onopen = () => r('open');
              s.onerror = () => r('blocked'); setTimeout(() => r('blocked'), 3000) } catch { r('blocked') } })
            """)
        #expect(socket as? String == "blocked")
        let file = await page.evaluate("try { await fetch('file:///etc/hosts'); return 'loaded' } catch { return 'blocked' }")
        #expect(file as? String == "blocked")
    }

    @Test func navigationAndWindowsAreRefused() async throws {
        let page = try await page(["Hello"])
        let opened = await page.evaluate("return window.open('https://example.com/') === null")
        #expect(opened as? Bool == true)
        _ = await page.evaluate("location.href = 'https://example.com/'; return true")
        try await Task.sleep(for: .milliseconds(500))
        #expect(page.web.url?.absoluteString == "senate-app://bundle/conversation.html")
        let rows = await page.evaluate("return document.querySelectorAll('.row').length") as? Int
        #expect(rows == 1)
    }

    @Test func copyIsPlainTextWithListMarkers() async throws {
        let page = try await page([
            "A paragraph with **strong** text.\n\n1. one\n2. two\n   - nested\n\n- [x] done\n- [ ] open\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n```rust\nlet a = 1;\n```",
        ])
        let text = await page.evaluate("return window.senate.plainText()") as? String
        #expect(text == """
            A paragraph with strong text.

            1. one
            2. two
              - nested

            - [x] done
            - [ ] open

            a\tb
            1\t2

            let a = 1;
            """)
    }

    @Test func trustedTypesGuardTheOneSinkWhereWebKitHasThem() async throws {
        let page = try await page(["**bold**"])
        let bold = await page.evaluate("return document.querySelector('#rows strong')?.textContent") as? String
        #expect(bold == "bold")
        let has = try await page.web.callAsyncJavaScript("return typeof window.trustedTypes", arguments: [:], contentWorld: .page)
        if has as? String == "object" {
            // The page requires them: a raw string into a sink is refused.
            let raw = try await page.web.callAsyncJavaScript(
                "try { document.createElement('div').innerHTML = '<b>x</b>'; return 'allowed' } catch { return 'refused' }",
                arguments: [:], contentWorld: .page
            )
            #expect(raw as? String == "refused")
        }
    }
}

extension ConversationPageTests {
    @Test func framesAndObserversRunInTheBridgeWorld() async throws {
        let page = try await page(["Hello"])
        let window = try onScreen(page)
        defer { window.orderOut(nil) }
        try await Task.sleep(for: .milliseconds(300))
        let raf = await page.evaluate("return await Promise.race([new Promise(r => requestAnimationFrame(() => r('frame'))), new Promise(r => setTimeout(() => r('none'), 2000))])")
        #expect(raf as? String == "frame")
        let io = await page.evaluate("""
            return await Promise.race([new Promise(r => { const o = new IntersectionObserver(() => r('observed'));
              o.observe(document.querySelector('.row')) }), new Promise(r => setTimeout(() => r('none'), 2000))])
            """)
        #expect(io as? String == "observed")
    }
}

extension ConversationPageTests {
    @Test func findAndSelectAllReachEveryBlock() async throws {
        let long = (1...40).map { "Paragraph \($0) of a long reply, with the word needle once." }.joined(separator: "\n\n")
        let page = try await page([long, "No match here.", "Another needle, and a NEEDLE."])
        // `main` uses `overflow-x: clip` to contain selection highlights; give
        // the detached web view a viewport width so WebKit lays out selectable text.
        page.web.frame = NSRect(x: 0, y: 0, width: 600, height: 400)
        page.web.layoutSubtreeIfNeeded()
        _ = await page.evaluate("await window.senate.find('needle', true, false); return true")
        let found = await page.evaluate("return CSS.highlights.get('find').size") as? Int
        #expect(found == 42)
        _ = await page.evaluate("await window.senate.find('needle', true, true); return true")
        let now = await page.evaluate("return CSS.highlights.get('find-now').size") as? Int
        #expect(now == 1)
        _ = await page.evaluate("await window.senate.find(null, true, false); return true")
        let cleared = await page.evaluate("return CSS.highlights.has('find')") as? Bool
        #expect(cleared == false)
        _ = await page.evaluate("await window.senate.selectAll(); return true")
        let selected = await page.evaluate("return window.getSelection().toString()") as? String ?? ""
        #expect(selected.contains("Paragraph 40 of a long reply"))
        #expect(selected.contains("Another needle"))
    }
}

extension ConversationPageTests {
    /// Commands back to back are one closed row; find and select-all still
    /// reach what is inside, and find opens the group at a match.
    @Test func aGroupOfCommandsIsClosedButFoundAndCopied() async throws {
        let page = ConversationPage(store: nil)
        for _ in 0..<500 where !page.isReady { try await Task.sleep(for: .milliseconds(20)) }
        let call = { (seq: UInt64, title: String, status: String) in
            TimelineEntry(seq: seq, at: nil, truncated: false, body: .tool(call: ToolCall(
                callId: "c\(seq)", name: "Bash", kind: "shell", status: status, statusLabel: status,
                title: title, cwd: nil, output: "output of \(title)", exitCode: status == "failed" ? 1 : 0, diff: nil, mcp: nil)))
        }
        let rows = ConversationRows.rows([
            call(1, "cargo build", "completed"), call(2, "cargo test needle", "failed"), call(3, "git status", "running"),
        ])
        ConversationPage.fixtureRows["group"] = rows
        page.show(.fixtureRows("group"))
        for _ in 0..<100 {
            if await page.evaluate("return document.querySelectorAll('.k-group').length") as? Int == 1 { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        let head = await page.evaluate("return document.querySelector('.group-head').textContent") as? String ?? ""
        #expect(head.contains("3"), "the count: \(head)")
        #expect(head.contains("git status"), "the running one: \(head)")
        #expect(head.contains("✕ 1"), "a failure: \(head)")
        let closed = await page.evaluate("return document.querySelector('.group-members').hidden") as? Bool
        #expect(closed == true)
        _ = await page.evaluate("await window.senate.find('needle', true, false); return true")
        let opened = await page.evaluate("return document.querySelector('.group-members').hidden") as? Bool
        #expect(opened == false, "find opened the group at its match")
        _ = await page.evaluate("await window.senate.find(null, true, false); return true")
        let text = await page.evaluate("return window.senate.plainText()") as? String ?? ""
        #expect(text.contains("cargo build") && text.contains("git status"))
    }
}

extension ConversationPageTests {
    /// Rows read from an older page land above, oldest first.
    @Test func olderRowsArriveInOrder() async throws {
        let page = try await page(["latest"])
        _ = await page.evaluate("""
            window.senate.apply({ type: "reset", rows: [{ id: 10, kind: "user", text: "c" }], state: {} });
            window.senate.apply({ type: "prepend", rows: [{ id: 1, kind: "user", text: "a" }, { id: 2, kind: "user", text: "b" }], state: {} });
            return true
            """)
        let order = await page.evaluate("return Array.from(document.querySelectorAll('.row')).map(r => r.textContent).join('')") as? String
        #expect(order == "abc")
    }
}

extension ConversationPageTests {
    /// A search's match on a command inside a closed group: the group opens,
    /// the command opens, and the match in its output is the current one.
    @Test func aMatchInsideAGroupIsRevealed() async throws {
        let page = ConversationPage(store: nil)
        for _ in 0..<500 where !page.isReady { try await Task.sleep(for: .milliseconds(20)) }
        let call = { (seq: UInt64, title: String) in
            TimelineEntry(seq: seq, at: nil, truncated: false, body: .tool(call: ToolCall(
                callId: "c\(seq)", name: "Bash", kind: "shell", status: "completed", statusLabel: "completed",
                title: title, cwd: nil, output: "output of \(title)", exitCode: 0, diff: nil, mcp: nil)))
        }
        let rows = ConversationRows.rows([call(1, "cargo build"), call(2, "cargo test needle"), call(3, "git status")])
        #expect(ConversationRows.rowId(for: 2, in: rows) == 2)
        ConversationPage.fixtureRows["reveal-group"] = rows
        page.show(.fixtureRows("reveal-group"))
        for _ in 0..<100 {
            if await page.evaluate("return document.querySelectorAll('.k-group').length") as? Int == 1 { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        await page.reveal(row: 2, query: "needle")
        let groupOpen = await page.evaluate("return !document.querySelector('.group-members').hidden") as? Bool
        #expect(groupOpen == true, "the group opened")
        let output = await page.evaluate("""
            return document.querySelector('[data-id="m2"]').textContent.includes('output of cargo test needle')
            """) as? Bool
        #expect(output == true, "the command opened, its output shown")
        let current = await page.evaluate("""
            const h = CSS.highlights.get('find-now');
            if (!h) return '';
            const [range] = [...h];
            return range.startContainer.parentElement.closest('[data-id]').dataset.id
            """) as? String
        #expect(current == "m2", "the match in that command is the current one")
    }
}

extension ConversationPageTests {
    /// A long session: messages with code and tables, and runs of commands.
    static func longSession(_ seqs: ClosedRange<UInt64>) -> [TimelineEntry] {
        seqs.map { seq in
            switch seq % 5 {
            case 0, 1:
                return TimelineEntry(seq: seq, at: nil, truncated: false, body: .tool(call: ToolCall(
                    callId: "c\(seq)", name: "Bash", kind: "shell", status: "completed", statusLabel: "completed",
                    title: "cargo test step \(seq)", cwd: nil, output: "ok \(seq)", exitCode: 0, diff: nil, mcp: nil)))
            case 2:
                return TimelineEntry(seq: seq, at: nil, truncated: false, body: .user(text: "Message \(seq): go on."))
            default:
                let text = """
                    ## Reply \(seq)

                    Some prose for \(seq), long enough to wrap over a line or two in the reading column.

                    ```swift
                    let value\(seq) = \(seq)
                    print(value\(seq))
                    ```

                    | a | b |
                    |---|---|
                    | \(seq) | \(seq * 2) |
                    """
                return TimelineEntry(seq: seq, at: nil, truncated: false, body: .assistant(text: text))
            }
        }
    }

    /// Older rows arrive while the reader is scrolled near the top, and
    /// went on scrolling while they loaded: the row they are looking at
    /// stays where it is on screen, even when the older page's last
    /// commands join the first group shown (its row is new).
    @Test func olderRowsKeepTheRowInViewWhereItIs() async throws {
        let page = ConversationPage(store: nil)
        for _ in 0..<500 where !page.isReady { try await Task.sleep(for: .milliseconds(20)) }
        // The view starts with a command (51); the older page ends with one
        // (50): together they are a group, a row the page has not seen.
        let current = ConversationRows.rows(Self.longSession(51...120))
        ConversationPage.fixtureRows["older"] = current
        page.show(.fixtureRows("older"))
        for _ in 0..<200 {
            if await page.evaluate("return document.querySelectorAll('.row').length") as? Int == current.count { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        _ = await page.evaluate("await window.senate.renderAll(); return true")
        // Near the top, then a little further while the older page loads.
        _ = await page.evaluate("document.scrollingElement.scrollTop = 600; return true")
        try await Task.sleep(for: .milliseconds(50))
        _ = await page.evaluate("document.scrollingElement.scrollTop = 420; return true")
        try await Task.sleep(for: .milliseconds(50))
        let probe = """
            const rows = Array.from(document.querySelectorAll('#rows > .row'));
            const r = rows.find(r => r.getBoundingClientRect().top >= 0);
            return r.dataset.id + '@' + Math.round(r.getBoundingClientRect().top)
            """
        let before = await page.evaluate(probe) as? String ?? ""
        let id = before.split(separator: "@").first.map(String.init) ?? ""

        ConversationPage.fixtureRows["older"] = ConversationRows.rows(Self.longSession(1...120))
        page.pushFixture()
        try await Task.sleep(for: .milliseconds(100))
        let after = await page.evaluate("""
            const r = document.querySelector('#rows > [data-id="\(id)"]');
            return r ? '\(id)@' + Math.round(r.getBoundingClientRect().top) : 'gone'
            """) as? String
        let top = { (s: String?) in s.flatMap { Int($0.split(separator: "@").last ?? "") } }
        #expect(after?.hasPrefix(id + "@") == true, "still on the page: \(after ?? "nil")")
        if let was = top(before), let now = top(after) {
            #expect(abs(now - was) <= 1, "the row in view stays put: \(before) → \(after ?? "nil")")
        }
        let count = await page.evaluate("return document.querySelectorAll('#rows > .row').length") as? Int
        #expect(count == ConversationRows.rows(Self.longSession(1...120)).count)
    }
}

extension ConversationPageTests {
    /// What counts as rows read above: the page's rows following on, with
    /// none, one or two of its first rows absorbed into a new row above.
    @Test func prependedRowsAreToldApartFromAReset() {
        #expect(ConversationPage.prepended([10, 11, 12], [1, 2, 10, 11, 12]) ?? (-1, -1) == (0, 2))
        #expect(ConversationPage.prepended([10, 11, 12], [1, 2, 10, 11, 12, 13]) ?? (-1, -1) == (0, 2))
        // The first row (a command) joined a group that starts above it.
        #expect(ConversationPage.prepended([51, 52, 53], [1, 50, 52, 53]) ?? (-1, -1) == (1, 2))
        // Nothing read above, or rows in another order: not a prepend.
        #expect(ConversationPage.prepended([10, 11], [10, 11, 12]) == nil)
        #expect(ConversationPage.prepended([10, 11, 12], [1, 11, 10, 12]) == nil)
        #expect(ConversationPage.prepended([10, 11, 12], [1, 12]) ?? (-1, -1) == (2, 1), "two absorbed")
        #expect(ConversationPage.prepended([10, 11, 12, 13], [1, 13]) == nil, "more than two: start again")
    }
}

extension ConversationPageTests {
    /// A task status is one activity line (never a bare "status"), with
    /// its checklist ticked as done and its links.
    @Test func aStatusIsAnActivityLine() async throws {
        let page = try await page(["latest"])
        _ = await page.evaluate("""
            window.senate.apply({ type: "reset", state: {}, rows: [
              { id: 2, kind: "status", by: "announceseats", when: "2 days ago", status: {
                state: "processing", line: "working on it — Cover the uplink reconnect cycle",
                steps: [{ label: "Reproduce", done: true }, { label: "Fix", done: false }],
                links: [{ label: "PR", url: "https://example.test/pr/1" }] } } ] });
            return true
            """)
        let head = await page.evaluate("return document.querySelector('.k-status .status-head').textContent") as? String ?? ""
        let what = await page.evaluate("return document.querySelector('.k-status .status-body .what').textContent") as? String ?? ""
        #expect(head.contains("announceseats") && what.contains("working on it — Cover the uplink reconnect cycle"))
        let done = await page.evaluate("return document.querySelectorAll('.k-status .status-steps li.done').length") as? Int
        #expect(done == 1)
        let link = await page.evaluate("return document.querySelector('.k-status .status-links a').getAttribute('href')") as? String
        #expect(link == "https://example.test/pr/1")
    }
}

extension ConversationPageTests {
    /// The page never scrolls sideways: long unbroken tokens wrap, wide
    /// tables and code scroll inside their own box, a long command title
    /// is cut, at every width down to the window's narrowest.
    @Test func thePageNeverScrollsSideways() async throws {
        let token = String(repeating: "x", count: 400)
        let table = "| " + (1...30).map { "column\($0)" }.joined(separator: " | ") + " |\n|"
            + String(repeating: "---|", count: 30) + "\n| " + (1...30).map { "v\($0)" }.joined(separator: " | ") + " |"
        let code = "```\n" + String(repeating: "let wide = 1; ", count: 60) + "\n```"
        let page = try await page(["A token: \(token)", table, code, "`\(token)`"])
        let call = { (seq: UInt64, title: String) in
            TimelineEntry(seq: seq, at: nil, truncated: false, body: .tool(call: ToolCall(
                callId: "c\(seq)", name: "Bash", kind: "shell", status: "completed", statusLabel: "completed",
                title: title, cwd: nil, output: token, exitCode: 0, diff: nil, mcp: nil)))
        }
        let rows = ConversationRows.rows([
            call(1, "cargo test " + token), call(2, "git status " + token),
            TimelineEntry(seq: 3, at: nil, truncated: false, body: .user(text: token)),
            call(4, "ls " + token),
        ])
        ConversationPage.fixtureRows["wide"] = rows
        for width in [360.0, 480.0, 700.0, 1000.0] {
            page.web.setFrameSize(NSSize(width: width, height: 600))
            try await Task.sleep(for: .milliseconds(80))
            let sizes = await page.evaluate("""
                const s = document.scrollingElement;
                return s.scrollWidth + '/' + s.clientWidth
                """) as? String ?? ""
            let parts = sizes.split(separator: "/").compactMap { Int($0) }
            #expect(parts.count == 2 && parts[0] <= parts[1], "messages at \(width): \(sizes)")
        }
        let guarded = await page.evaluate("""
            const s = getComputedStyle(document.documentElement);
            return s.overscrollBehaviorX + '/' + s.overflowX
            """) as? String
        #expect(guarded == "none/hidden", "no sideways bounce: \(guarded ?? "nil")")
        page.show(.fixtureRows("wide"))
        for _ in 0..<100 {
            if await page.evaluate("return document.querySelectorAll('.k-group').length") as? Int == 1 { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        _ = await page.evaluate("""
            document.querySelectorAll('.k-group .tool-head, .k-tool .tool-head').forEach(h => h.click());
            return true
            """)
        for width in [360.0, 700.0] {
            page.web.setFrameSize(NSSize(width: width, height: 600))
            try await Task.sleep(for: .milliseconds(80))
            let sizes = await page.evaluate("""
                const s = document.scrollingElement;
                return s.scrollWidth + '/' + s.clientWidth
                """) as? String ?? ""
            let parts = sizes.split(separator: "/").compactMap { Int($0) }
            #expect(parts.count == 2 && parts[0] <= parts[1], "commands at \(width): \(sizes)")
        }
    }
}

extension ConversationPageTests {
    /// A Senate card's body is Markdown, as every other message: inline
    /// code, a fenced block and a list, not literal backticks.
    @Test func aSenateCardsBodyIsMarkdown() async throws {
        let page = ConversationPage(store: nil)
        for _ in 0..<500 where !page.isReady { try await Task.sleep(for: .milliseconds(20)) }
        let text = "Ping `ibot` about it:\n\n- first\n- second\n\n```sh\ncargo test -p ibot\n```"
        let rows = ConversationRows.rows([
            TimelineEntry(seq: 1, at: nil, truncated: false, body: .senate(message: SenateLine(
                committee: "senate", seq: 140, thread: 140, from: "wendell", kind: "note",
                kindLabel: "note", text: text))),
        ])
        ConversationPage.fixtureRows["card"] = rows
        page.show(.fixtureRows("card"))
        for _ in 0..<200 {
            if await page.evaluate("return document.querySelectorAll('.senate').length") as? Int == 1 { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        _ = await page.evaluate("await window.senate.renderAll(); return true")
        let shape = await page.evaluate("""
            const b = document.querySelector('.senate .senate-body');
            return [b.querySelectorAll(':not(pre) > code').length, b.querySelectorAll('li').length,
                    b.querySelectorAll('pre').length, b.textContent.includes('`')].join(',')
            """) as? String
        #expect(shape == "1,2,1,false", "inline code, two items, a block, no backticks: \(shape ?? "nil")")
    }
}

extension ConversationPageTests {
    /// An MCP call reads as its mark and `server.tool`, its raw name in
    /// the tooltip; a run of them carries the mark too.
    @Test func anMcpCallReadsAsServerDotTool() async throws {
        let page = ConversationPage(store: nil)
        for _ in 0..<500 where !page.isReady { try await Task.sleep(for: .milliseconds(20)) }
        let call = { (seq: UInt64, name: String, title: String) in
            TimelineEntry(seq: seq, at: nil, truncated: false, body: .tool(call: ToolCall(
                callId: "c\(seq)", name: name, kind: "other", status: "completed", statusLabel: "completed",
                title: title, cwd: nil, output: nil, exitCode: nil, diff: nil, mcp: "senate.answer")))
        }
        let rows = ConversationRows.rows([
            call(1, "mcp__senate__answer", "senate.answer"),
            TimelineEntry(seq: 2, at: nil, truncated: false, body: .user(text: "and then")),
            call(3, "mcp__senate__answer", "thread 2419"), call(4, "mcp__senate__answer", "senate.answer"),
        ])
        ConversationPage.fixtureRows["mcp"] = rows
        page.show(.fixtureRows("mcp"))
        for _ in 0..<200 {
            if await page.evaluate("return document.querySelectorAll('.row').length") as? Int == 3 { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        let single = await page.evaluate("""
            const h = document.querySelector('.k-tool .tool-head');
            return [!!h.querySelector('svg.mcp-mark'), h.querySelector('.title').textContent,
                    h.querySelector('.title').title].join('|')
            """) as? String
        #expect(single == "true|senate.answer|mcp__senate__answer")
        let group = await page.evaluate("""
            const h = document.querySelector('.group-head');
            return [!!h.querySelector('svg.mcp-mark'), h.querySelector('.title').textContent].join('|')
            """) as? String
        #expect(group == "true|senate.answer", "\(group ?? "nil")")
    }
}

extension ConversationPageTests {
    /// A card naming an image the app sent shows a small picture of it,
    /// loaded from the app's own scheme (the page's policy allows nothing
    /// else).
    @Test func aCardShowsTheImageItSent() async throws {
        let size = NSSize(width: 64, height: 40)
        let image = NSImage(size: size)
        image.lockFocus()
        NSColor.systemTeal.setFill()
        NSRect(origin: .zero, size: size).fill()
        image.unlockFocus()
        let png = try #require(Attachment.picture(image)?.data)
        Thumbnails.remember(path: "/tmp/senate-fake/drops/fixture/shot.png", data: png)

        let page = ConversationPage(store: nil)
        for _ in 0..<500 where !page.isReady { try await Task.sleep(for: .milliseconds(20)) }
        let rows = ConversationRows.rows([
            TimelineEntry(seq: 1, at: nil, truncated: false, body: .senate(message: SenateLine(
                committee: "senate", seq: 300, thread: 300, from: "alice", kind: "note", kindLabel: "note",
                text: "Here.\n\n/tmp/senate-fake/drops/fixture/shot.png"))),
        ])
        ConversationPage.fixtureRows["card-image"] = rows
        page.show(.fixtureRows("card-image"))
        var loaded = 0
        for _ in 0..<200 {
            loaded = await page.evaluate("""
                const i = document.querySelector('.senate-images img');
                return i && i.complete ? i.naturalWidth : 0
                """) as? Int ?? 0
            if loaded > 0 { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        #expect(loaded > 0, "the thumbnail loaded")
        let src = await page.evaluate("return document.querySelector('.senate-images img').getAttribute('src')") as? String
        #expect(src?.hasPrefix("senate-app://thumb/") == true)
    }
}

extension ConversationPageTests {
    /// `senate#145`–`#146` as the core projects them: a request the desk
    /// forwarded (its asker as the byline, how it came under it) and the
    /// chair's escalation (a compact line, its reason in full as Markdown,
    /// hostile markup in it as text).
    @Test func aForwardedRequestAndAnEscalationShowProvenanceAndTheWholeReason() async throws {
        let page = ConversationPage(store: nil)
        for _ in 0..<500 where !page.isReady { try await Task.sleep(for: .milliseconds(20)) }
        let reason = "Current state:\n- `main` is at `7af3c689`\n- **clean** tree\n\n1. Version?\n2. Scope?\n\n"
            + "See [docs](https://example.test/r) and [x](javascript:window.hacked=1).\n\n"
            + "<script>window.hacked = 1</script>"
        let root = ThreadEvent(seq: 145, kind: "request", kindLabel: "request",
                               by: "[/senate/dark-conclave::commons::senator::agy-442d]",
                               via: "forwarded from commons #109 by the Speaker's desk ([senator::wendell])",
                               to: ["[senator::agy-68aa]"], body: "Please merge and release.", at: Date(), mine: false, status: nil,
                               executionAuthBadge: nil, executionAuthMode: nil)
        let esc = ThreadEvent(seq: 146, kind: "status", kindLabel: "status", by: "[senator::agy-68aa]", via: nil,
                              to: [], body: "", at: Date(), mine: false,
                              status: StatusLine(state: "suspended", line: "waiting on wendell", reason: reason, steps: [], links: [], phase: nil, artifacts: [], nextOwner: nil, awaitingAcceptance: false),
                              executionAuthBadge: nil, executionAuthMode: nil)
        ConversationPage.fixtureThreads["forwarded"] = ThreadView(
            committee: "senate", root: 145, title: "Please merge and release.", state: "suspended",
            stateLabel: "suspended", kindLabel: "request", phase: nil, artifacts: [], nextOwner: nil, awaitingAcceptance: false, events: [root, esc])
        page.show(.fixtureThread("forwarded"))
        for _ in 0..<200 {
            if await page.evaluate("return document.querySelectorAll('.row').length") as? Int == 2 { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        _ = await page.evaluate("await window.senate.renderAll(); return true")
        let via = await page.evaluate("return document.querySelector('.k-event .event-head .via').textContent") as? String ?? ""
        #expect(via.contains("forwarded from commons #109"), "\(via)")
        let what = await page.evaluate("return document.querySelector('.k-status .status-body .what').textContent") as? String ?? ""
        #expect(what == "waiting on wendell", "the chip stays one line: \(what)")
        let report = await page.evaluate("""
            const r = document.querySelector('.k-status .status-reason');
            if (!r) return "no reason";
            return [r.querySelectorAll('ul li').length, r.querySelectorAll('ol li').length,
                    r.querySelectorAll('strong').length, r.querySelectorAll('code').length,
                    r.querySelectorAll('script').length,
                    [...r.querySelectorAll('a')].map(a => a.getAttribute('href')).join(','),
                    r.textContent.includes('<script>')].join('|')
            """) as? String
        #expect(report == "2|2|1|2|0|https://example.test/r|true", "\(report ?? "no answer")")
        let hacked = try await page.web.callAsyncJavaScript("return typeof window.hacked", arguments: [:], contentWorld: .page)
        #expect(hacked as? String == "undefined")
    }

    @Test func executionAuthBadgesRenderSafelyInEventHead() async throws {
        let page = ConversationPage(store: nil)
        for _ in 0..<500 where !page.isReady { try await Task.sleep(for: .milliseconds(20)) }
        let direct = ThreadEvent(seq: 200, kind: "request", kindLabel: "request",
                                 by: "[senator::wendell]", via: "forwarded",
                                 to: ["[senator::workflow-rfc]"], body: "Execute", at: Date(), mine: false, status: nil,
                                 executionAuthBadge: "authorized by [senator::wendell] (confirmed)", executionAuthMode: "direct")
        let proxy = ThreadEvent(seq: 201, kind: "request", kindLabel: "request",
                                by: "[senator::wendell]", via: "forwarded",
                                to: ["[senator::workflow-rfc]"], body: "Execute <script>window.authHack=1</script>", at: Date(), mine: false, status: nil,
                                executionAuthBadge: "authorized by [senator::wendell] via proxy <script>window.authHack=1</script>", executionAuthMode: "secretary_proxy")
        ConversationPage.fixtureThreads["auth-badges"] = ThreadView(
            committee: "senate", root: 200, title: "Auth", state: "processing",
            stateLabel: "working on it", kindLabel: "request", phase: "canary",
            artifacts: [ArtifactItem(label: "tag", value: "v0.4.3-rc1")],
            nextOwner: "[senator::wendell]", awaitingAcceptance: true, events: [direct, proxy])
        page.show(.fixtureThread("auth-badges"))
        for _ in 0..<200 {
            if await page.evaluate("return document.querySelectorAll('.row').length") as? Int == 2 { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        _ = await page.evaluate("await window.senate.renderAll(); return true")
        let summary = await page.evaluate("""
            const d = document.querySelector('.k-event .event-head .auth-badge.direct');
            const p = document.querySelector('.k-event .event-head .auth-badge.proxy');
            return [d?.textContent || '', p?.textContent || '', document.querySelectorAll('script').length].join('|');
            """) as? String ?? ""
        #expect(summary.contains("authorized by"), "\(summary)")
        #expect(summary.contains("wendell"), "\(summary)")
        #expect(summary.contains("(confirmed)"), "\(summary)")
        #expect(summary.contains("via proxy <script>window.authHack=1</script>"), "\(summary)")
        #expect(summary.hasSuffix("|0"), "\(summary)")
    }

    @Test func statusDeliveryMetadataAndArtifactsRenderSafely() async throws {
        let page = ConversationPage(store: nil)
        for _ in 0..<500 where !page.isReady { try await Task.sleep(for: .milliseconds(20)) }
        let status = StatusLine(
            state: "active",
            line: "active — Ship release",
            reason: nil,
            steps: [],
            links: [],
            phase: "staging-verified",
            artifacts: [ArtifactItem(label: "tag", value: "v0.4.3 <script>x=1</script>")],
            nextOwner: "[senator::alice]",
            awaitingAcceptance: true
        )
        let ev = ThreadEvent(
            seq: 301, kind: "status", kindLabel: "status", by: "[senator::copilot]", via: nil,
            to: [], body: "", at: Date(), mine: false, status: status,
            executionAuthBadge: nil, executionAuthMode: nil
        )
        ConversationPage.fixtureThreads["w3-status"] = ThreadView(
            committee: "refund-v2", root: 300, title: "Ship release", state: "active",
            stateLabel: "active", kindLabel: "request", phase: "staging-verified",
            artifacts: status.artifacts, nextOwner: "[senator::alice]", awaitingAcceptance: true,
            events: [ev]
        )
        page.show(.fixtureThread("w3-status"))
        for _ in 0..<200 {
            if await page.evaluate("return document.querySelectorAll('.row').length") as? Int == 1 { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        let meta = await page.evaluate("""
            const acc = document.querySelector('.k-status .status-pill.acceptance')?.textContent || '';
            const ph = document.querySelector('.k-status .status-pill.phase')?.textContent || '';
            const own = document.querySelector('.k-status .status-owner')?.textContent || '';
            const art = document.querySelector('.k-status .status-artifact')?.textContent || '';
            return [acc, ph, own, art, document.querySelectorAll('script').length].join('|');
            """) as? String ?? ""
        #expect(meta == "pending acceptance|staging-verified|next: alice|tag: v0.4.3 <script>x=1</script>|0", "\(meta)")
    }

    @Test func themeSendsHighContrastVariablesAndKeyboardControlsAreFocusable() async throws {
        let page = ConversationPage(store: nil)
        for _ in 0..<500 where !page.isReady { try await Task.sleep(for: .milliseconds(20)) }
        try #require(page.isReady)
        ConversationPage.fixtureRows["a11y"] = ConversationRows.rows([
            TimelineEntry(seq: 1, at: nil, truncated: false, body: .reasoning(text: "weighing options")),
            entry(2, "Ready."),
            TimelineEntry(seq: 3, at: nil, truncated: false, body: .tool(call: ToolCall(
                callId: "c1", name: "Bash", kind: "shell", status: "completed", statusLabel: "completed",
                title: "echo hi", cwd: nil, output: "hi", exitCode: 0, diff: nil, mcp: nil
            ))),
            TimelineEntry(seq: 4, at: nil, truncated: false, body: .senate(message: SenateLine(
                committee: "senate", seq: 42, thread: 42, from: "alice",
                kind: "note", kindLabel: "Note", text: "Check this"
            ))),
        ])
        defer { ConversationPage.fixtureRows["a11y"] = nil }
        page.show(.fixtureRows("a11y"))
        for _ in 0..<200 {
            if await page.evaluate("return document.querySelectorAll('.row').length") as? Int == 3 { break }
            try await Task.sleep(for: .milliseconds(20))
        }
        let hcVars = await page.evaluate("""
            const s = getComputedStyle(document.documentElement);
            return [
              s.getPropertyValue('--light-hc-accent').trim(),
              s.getPropertyValue('--dark-hc-accent').trim(),
              s.getPropertyValue('--light-hc-fg').trim(),
              s.getPropertyValue('--dark-hc-fg').trim()
            ].every(Boolean);
            """) as? Bool
        #expect(hcVars == true)

        let a11yReport = await page.evaluate("""
            const think = document.querySelector('.thinking-toggle');
            const tool = document.querySelector('.tool-head');
            const card = document.querySelector('.senate[data-thread]');
            // Trigger keyboard Enter on tool-head to verify activation.
            tool.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
            const expanded = document.querySelector('.tool-head')?.getAttribute('aria-expanded');
            const outScroll = getComputedStyle(document.querySelector('.output')).scrollbarWidth;
            return [
              think?.tagName,
              tool?.tabIndex,
              card?.tabIndex,
              expanded,
              outScroll
            ].join('|');
            """) as? String ?? ""
        #expect(a11yReport == "BUTTON|0|0|true|auto", "\(a11yReport)")
    }

    @Test func textZoomScalesConversationWebView() async throws {
        let suite = "senate-zoom-\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let app = AppModel(makeCore: { FakeCore() }, defaults: defaults, notifications: false)
        let store = CoreStore(app: app, place: .section(.inbox))
        let page = ConversationPage(store: store)
        #expect(abs(page.web.pageZoom - 1.0) < 0.001)
        app.zoomIn()
        for _ in 0..<100 where abs(page.web.pageZoom - 1.1) > 0.001 {
            try await Task.sleep(for: .milliseconds(10))
        }
        #expect(abs(page.web.pageZoom - 1.1) < 0.001)
        app.resetZoom()
        for _ in 0..<100 where abs(page.web.pageZoom - 1.0) > 0.001 {
            try await Task.sleep(for: .milliseconds(10))
        }
        #expect(abs(page.web.pageZoom - 1.0) < 0.001)
    }
}
