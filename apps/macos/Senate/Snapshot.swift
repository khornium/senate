#if DEBUG
import AppKit
import ScreenCaptureKit
import SwiftUI
import SenateCore

/// Development only: with `SENATE_APP_SNAPSHOT=<dir>`, open the window, show
/// the inbox, a thread, approvals, a committee, sessions and your profile,
/// then Settings and the status item's menu; write each as
/// `<dir>/<name>.png`, and quit.
/// The app draws its own windows, so no screen-recording permission is
/// needed. `SENATE_APP_SNAPSHOT_PREFIX` names the files (`zh-inbox.png`);
/// `SENATE_APP_SNAPSHOT_APPEARANCE` (`light` or `dark`) draws the app in that
/// appearance whatever the system's is.
enum Snapshot {
    static let env = "SENATE_APP_SNAPSHOT"
    /// Posted to scroll the open session's conversation to its top.
    static let scrollToTop = Notification.Name("SenateSnapshotScrollToTop")
    /// Posted with an item's seq to scroll the open conversation to it
    /// (its top; `userInfo["anchor"] == "bottom"`: its foot).
    static let scrollToItem = Notification.Name("SenateSnapshotScrollToItem")
    /// Posted to open and close the account popover at the sidebar's foot.
    static let openAccount = Notification.Name("SenateSnapshotOpenAccount")
    static let closeAccount = Notification.Name("SenateSnapshotCloseAccount")
    /// Posted to open every tool call's output in the open conversation.
    static let expandTools = Notification.Name("SenateSnapshotExpandTools")

    nonisolated static let deskPresentation = Notification.Name("SenateSnapshotDeskPresentation")
    enum DeskPresentation { case delivered, failed, refusing, dismissRefusal }

    /// The window's size in every snapshot.
    static let size = NSSize(width: 1120, height: 740)

    /// The appearance asked for, if any.
    static var appearance: NSAppearance? {
        switch ProcessInfo.processInfo.environment["SENATE_APP_SNAPSHOT_APPEARANCE"] {
        case "dark": NSAppearance(named: .darkAqua)
        case "light": NSAppearance(named: .aqua)
        default: nil
        }
    }

    static var directory: URL? {
        ProcessInfo.processInfo.environment[env].flatMap { $0.isEmpty ? nil : URL(fileURLWithPath: $0) }
    }

    static func run(_ store: CoreStore, into dir: URL) {
        setvbuf(stdout, nil, _IOLBF, 0)
        let prefix = ProcessInfo.processInfo.environment["SENATE_APP_SNAPSHOT_PREFIX"] ?? ""
        if let appearance { NSApplication.shared.appearance = appearance }
        Task {
            try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            for _ in 0..<50 where !store.state.online {
                try? await Task.sleep(for: .milliseconds(200))
            }
            try? await Task.sleep(for: .seconds(1))
            // One size for every run, whatever frame the window last had.
            if let window = NSApplication.shared.windows.first(where: { isMain($0) }) {
                window.setContentSize(size)
                window.center()
            }
            func shot(_ name: String) async {
                try? await Task.sleep(for: .seconds(1.5))
                await capture(dir.appendingPathComponent("\(prefix)\(name).png")) { isMain($0) }
            }
            // SPIKE: SENATE_APP_SNAPSHOT_MD=1, only the Markdown samples (for
            // the styles' contact sheet), then quit.
            if ProcessInfo.processInfo.environment["SENATE_APP_SNAPSHOT_MD"] == "1" {
                for _ in 0..<50 where !store.shownSessions.contains(where: { $0.sessionId == "scratch-1" }) {
                    try? await Task.sleep(for: .milliseconds(200))
                }
                store.place = .session("scratch-1")
                try? await Task.sleep(for: .seconds(2.5))
                for (name, item, anchor) in [("md-specimen", 4, "top"), ("md-specimen-code", 4, "middle"),
                                             ("md-specimen-end", 4, "bottom"), ("md-2148", 6, "top"),
                                             ("md-2148-end", 6, "bottom")] {
                    NotificationCenter.default.post(name: scrollToItem, object: UInt64(item), userInfo: ["anchor": anchor])
                    await shot(name)
                }
                NSApplication.shared.terminate(nil)
                return
            }
            // SENATE_APP_SNAPSHOT_SCENES=1: only the Scenes place and a scene (Scenes/SceneSnapshot.swift), then quit.
            if ProcessInfo.processInfo.environment[SceneSnapshot.env] == "1" {
                await SceneSnapshot.run(store, shot: shot)
                NSApplication.shared.terminate(nil)
                return
            }
            // SENATE_APP_SNAPSHOT_SPLIT=1: only two senators side by side
            // (a split pane on either half), then quit.
            if ProcessInfo.processInfo.environment["SENATE_APP_SNAPSHOT_SPLIT"] == "1" {
                let sessions = store.shownSessions
                if sessions.count >= 2 {
                    store.select(.session(sessions[0].sessionId))
                    store.dropSession(sessions[1].sessionId, on: .trailing)
                    try? await Task.sleep(for: .seconds(1.5))
                    await shot("split")
                    store.splitFocused = false
                    await shot("split-main-focused")
                    store.closeSplit()
                    store.dropSession(sessions[1].sessionId, on: .leading)
                    try? await Task.sleep(for: .seconds(1.5))
                    await shot("split-leading")
                    store.closeSplit()
                    await shot("split-closed")
                }
                NSApplication.shared.terminate(nil)
                return
            }
            // Inbox, a thread, Approvals, a committee, sessions, Senates.
            store.place = .section(.inbox)
            store.folded = []
            await shot("inbox")
            // ⌘J on a browse page: the Secretary, summoned in place.
            store.summonSecretary(text: "Summarize what waits on me")
            await shot("inbox-secretary")
            // `@` in it: the completion list above the bar.
            if let target = store.inputTarget {
                let draft = store.draft(for: target)
                store.setDraftText("@", for: target)
                await shot("inbox-mention")
                store.setDraft(draft, for: target)
            }
            store.input.escape()
            // The pinned Secretary row's page (the fake's FAKE_SECRETARY).
            store.place = .secretary
            await shot("secretary")
                        // History: the list, a search, and a match opened in its session.
            store.place = .section(.history)
            await shot("history")
            store.history.query = "ledger migration"
            try? await Task.sleep(for: .seconds(1.5))
            await shot("history-search")
            if let hit = store.history.hits.first(where: { !$0.live }) {
                store.open(hit, query: store.history.query)
                try? await Task.sleep(for: .seconds(6))
                await shot("history-match")
            }
            store.history.query = ""
            if let row = store.history.rows.first(where: { $0.readable && $0.restorable }) {
                store.place = .past(row.sessionId)
                await shot("history-session")
            }
                        // Every session state in the sidebar at once, stopped included.
            store.showInactive = true
            await shot("sidebar-states")
            store.showInactive = false
            // The archived committees, dimmed, with Unarchive.
            // (The committees folded, so the section is in view.)
            let wasFolded = store.folded
            store.folded = Set(store.state.groups.map(\.id))
            store.showArchived = true
            await store.loadArchived()
            await shot("sidebar-archived")
            store.showArchived = false
            store.folded = wasFolded
            if let thread = store.inboxThreads.first {
                store.place = .thread(thread.key)
                await shot("thread")
            }
            store.place = .section(.approvals)
            await shot("approvals")
            if let item = store.docketEntries.first(where: { $0.seq == 60 }) {
                func present(_ scene: DeskPresentation) {
                    NotificationCenter.default.post(name: deskPresentation, object: scene)
                }
                store.place = .desk(item)
                await shot("desk-forward")
                present(.delivered)
                await shot("desk-delivered")
                present(.refusing)
                await shot("desk-refusal")
                present(.dismissRefusal)
                if let failing = store.docketEntries.first(where: { $0.seq == 61 }) {
                    store.place = .desk(failing)
                    try? await Task.sleep(for: .seconds(1))
                    present(.failed)
                    await shot("desk-failed")
                }
                if let blocked = store.docketEntries.first(where: { $0.seq == 62 }) {
                    store.place = .desk(blocked)
                    await shot("desk-read-only")
                }
                // A question to the Speaker: answered here, as the Speaker.
                if let question = store.docketEntries.first(where: { $0.seq == 63 }) {
                    store.place = .desk(question)
                    try? await Task.sleep(for: .seconds(1))
                    await shot("desk-answer")
                }
                store.back()
            }
            if let busiest = store.roster.max(by: { $0.activeMembers < $1.activeMembers }) {
                store.place = .committee(busiest.committee)
                await shot("committee")
            }
            // A session at a prompt (its conversation, the prompt card), then
            // one with nothing to read; each as the sidebar lists it.
            let sessions = store.shownSessions
            if let prompt = sessions.first(where: { $0.status == .needsYou }) {
                store.place = .session(prompt.sessionId)
                try? await Task.sleep(for: .seconds(1.5))
                await shot("session")
                // The bottom editor's task capsules: one at work, one
                // replied; then the reply's preview above its capsule.
                let working = store.input.addTask(.secretary(committee: "refund-v2"), context: "refund-v2 · lead",
                                                  origin: store.place)
                let replied = store.input.addTask(.senator(committee: "payments", alias: "ledger", senator: "senator::ledger"),
                                                  context: nil, origin: store.place)
                store.input.send(working, prompt: "What blocks the release?", from: store.draftKey(.task(working)),
                                 submitted: "") { _, _ in
                    SecretaryReceipt(committee: "office", root: 191, seq: 191, recipients: [])
                } readActivity: { _ in
                    SecretaryActivity(progress: "Reading refund-v2…", steps: [], reason: nil, reply: nil)
                }
                store.input.send(replied, prompt: "Which refunds wait?", from: store.draftKey(.task(replied)),
                                 submitted: "") { _, _ in
                    SecretaryReceipt(committee: "payments", root: 184, seq: 184, recipients: [])
                } readActivity: { _ in
                    SecretaryActivity(progress: nil, steps: [], reason: nil,
                                      reply: "Two refunds wait on you: #184 (approval) and #191 (missing receipt).")
                }
                await shot("session-tasks")
                store.input.togglePreview(replied)
                await shot("session-preview")
                store.input.reset()
                // A note sent from the composer, shown at once at the foot
                // until the session's own card for it arrives.
                if ProcessInfo.processInfo.environment["SENATE_APP_SNAPSHOT_SAY"] == "1" {
                    let target = InputTarget.session(prompt.sessionId)
                    store.setDraftText("Publish once the `cargo publish` prompt is answered.", for: target)
                    if let icon = NSApp.applicationIconImage, let picture = Attachment.picture(icon) {
                        var draft = store.draft(for: target)
                        draft.attachments = [picture]
                        store.setDraft(draft, for: target)
                        try? await Task.sleep(for: .milliseconds(400))
                        await shot("session-attach")
                    }
                    await store.say(to: prompt)
                    try? await Task.sleep(for: .seconds(1))
                    await shot("session-sent")
                }
            }
            // Scrolled to the top, the page before is read: what is on screen
            // stays where it is (compare the two pictures).
            if sessions.contains(where: { $0.status == .needsYou }) {
                NotificationCenter.default.post(name: scrollToTop, object: nil)
                try? await Task.sleep(for: .milliseconds(300))
                await capture(dir.appendingPathComponent("\(prefix)session-top.png")) { isMain($0) }
                await shot("session-older")
                // Every call open, the 64 KiB log and the 600-line diff with
                // them: how long the main thread is held.
                let start = ContinuousClock.now
                NotificationCenter.default.post(name: expandTools, object: nil)
                await Task.yield()
                print("snapshot: opening every tool call held the main thread \(ContinuousClock.now - start)")
                await shot("session-expanded")
                // The MCP calls: their mark and server.tool.
                if let mcp = store.timeline?.items.first(where: {
                    if case let .tool(call) = $0.body { return call.mcp != nil }
                    return false
                }) {
                    NotificationCenter.default.post(name: scrollToItem, object: mcp.seq)
                    try? await Task.sleep(for: .milliseconds(300))
                    await shot("session-mcp")
                    // Back navigation: a thread opened from the session is
                    // pushed; Back shows the session where it was, in the
                    // same web page (no reload).
                    if let thread = store.inboxThreads.first {
                        // A mark on the page: still there after Back means no reload.
                        let measure = "const s = document.scrollingElement; return [window.__mark, s.scrollTop, s.scrollHeight, document.querySelectorAll('.output').length].join(' ')"
                        _ = await store.page.evaluate("window.__mark = 'same-page'; return true")
                        let before = await store.page.evaluate(measure) as? String
                        store.openThread(committee: thread.committee, root: thread.root)
                        try? await Task.sleep(for: .seconds(1.5))
                        await shot("nav-pushed")
                        store.back()
                        try? await Task.sleep(for: .seconds(1.5))
                        await shot("nav-back")
                        let after = await store.page.evaluate(measure) as? String
                        print("snapshot: back (page mark, scroll, height, open outputs): \(before ?? "nil") → \(after ?? "nil")")
                    }
                }
            }
            if let working = sessions.first(where: { $0.status == .working && $0.readable }) {
                store.place = .session(working.sessionId)
                await shot("session-working")
            }
            // The Markdown specimen, at the top of the reply that holds it.
            if let scratch = store.shownSessions.first(where: { $0.sessionId == "scratch-1" }) {
                store.place = .session(scratch.sessionId)
                try? await Task.sleep(for: .seconds(1.5))
                NotificationCenter.default.post(name: scrollToItem, object: UInt64(4))
                await shot("markdown")
                NotificationCenter.default.post(name: scrollToItem, object: UInt64(4), userInfo: ["anchor": "bottom"])
                await shot("markdown-end")
            }
            // SPIKE: the streamed reply (FAKE_STREAM=1), early and later.
            if store.shownSessions.contains(where: { $0.sessionId == "stream-1" }) {
                store.place = .session("stream-1")
                try? await Task.sleep(for: .seconds(1))
                await shot("stream-a")
                try? await Task.sleep(for: .seconds(9))
                await shot("stream-b")
                try? await Task.sleep(for: .seconds(14))
                await shot("stream-c")
            }
            if let unreadable = sessions.first(where: { !$0.readable }) {
                store.place = .session(unreadable.sessionId)
                await shot("session-unreadable")
            }
            store.place = .section(.senates)
            await shot("profile")
            // Links: one for what is not here, and one for another Senate,
            // through the router as the system would deliver them.
            store.links.open("senate://open/v1/committee/gone", provenance: .system)
            await store.links.flush()
            await shot("link-unavailable")
            store.place = .confirmSenate(
                LinkRouter.SenateSwitch(key: "team/local", title: "Senate team/local"),
                "senate://open/v1/committee/payments?senate=%2Fteam%2Flocal")
            await shot("link-other-senate")
            // The account popover, opened from the foot.
            NotificationCenter.default.post(name: openAccount, object: nil)
            try? await Task.sleep(for: .milliseconds(800))
            await capture(dir.appendingPathComponent("\(prefix)account.png")) { isMain($0) }
            NotificationCenter.default.post(name: closeAccount, object: nil)
            // Settings, in its own window, opened as a person would: ⌘,.
            if let comma = NSEvent.keyEvent(
                with: .keyDown, location: .zero, modifierFlags: .command,
                timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: NSApplication.shared.windows.first(where: { isMain($0) })?.windowNumber ?? 0,
                context: nil, characters: ",", charactersIgnoringModifiers: ",", isARepeat: false, keyCode: 43
            ) {
                NSApplication.shared.postEvent(comma, atStart: false)
            }
            try? await Task.sleep(for: .seconds(1.5))
            await capture(dir.appendingPathComponent("\(prefix)settings.png")) { window in
                !isMain(window) && window.frame.width > 300
            }
            // Each of its other panes, then back to the first.
            for tab in SettingsTab.allCases.dropFirst() + [.general] {
                UserDefaults.standard.set(tab.rawValue, forKey: SettingsTab.defaultsKey)
                try? await Task.sleep(for: .milliseconds(800))
                guard tab != .general else { break }
                await capture(dir.appendingPathComponent("\(prefix)settings-\(tab.rawValue).png")) { window in
                    !isMain(window) && window.frame.width > 300
                }
            }
            await menu(store, dir, prefix)
            NSApplication.shared.terminate(nil)
        }
    }

    private static func isMain(_ window: NSWindow) -> Bool {
        window.identifier?.rawValue.contains(CoreStore.windowID) == true
    }

    /// The status item's menu. The status item itself is not a window of
    /// this process that can be captured or clicked from here, so the same
    /// `MenuContent` is opened from a menu button in a small window of the
    /// app's own: the same view, drawn by the same system menu.
    ///
    /// A menu is tracked in a run loop of its own and `performClick` returns
    /// only when it closes, so what captures it and closes it is started
    /// first.
    private static func menu(_ store: CoreStore, _ dir: URL, _ prefix: String) async {
        // The menu opens over this window, which is what its glass shows
        // through to in the picture.
        let host = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 560, height: 520),
            styleMask: [.borderless], backing: .buffered, defer: false
        )
        host.isReleasedWhenClosed = false
        host.contentView = NSHostingView(rootView:
            Menu {
                MenuContent(app: store.app)
            } label: {
                MenuBarLabel(app: store.app)
            }
            .menuStyle(.button)
            .menuIndicator(.hidden)
            .fixedSize()
            .padding(.top, 16)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
            .background(Theme.sidebar)
        )
        // High on the screen, so the menu opens downwards in full.
        if let screen = NSScreen.main {
            host.setFrameTopLeftPoint(NSPoint(x: screen.visibleFrame.midX - 280, y: screen.visibleFrame.maxY - 40))
        }
        host.makeKeyAndOrderFront(nil)
        try? await Task.sleep(for: .seconds(1))
        let known = Set(NSApplication.shared.windows.compactMap { CGWindowID(exactly: $0.windowNumber) })
        // If the menu cannot be closed from here, do not hang the run.
        DispatchQueue.global().asyncAfter(deadline: .now() + 15) {
            print("snapshot: the menu did not close")
            exit(1)
        }
        Task {
            try? await Task.sleep(for: .seconds(1))
            await captureMenuWindow(
                dir.appendingPathComponent("\(prefix)menu.png"), known: known,
                over: CGWindowID(exactly: host.windowNumber)
            )
            if let escape = NSEvent.keyEvent(
                with: .keyDown, location: .zero, modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: 0, context: nil,
                characters: "\u{1b}", charactersIgnoringModifiers: "\u{1b}", isARepeat: false, keyCode: 53
            ) {
                NSApplication.shared.postEvent(escape, atStart: true)
            }
        }
        // A click on the button, sent to the app's own window.
        let centre = NSPoint(x: host.contentLayoutRect.midX, y: host.contentLayoutRect.maxY - 28)
        for type in [NSEvent.EventType.leftMouseDown, .leftMouseUp] {
            if let click = NSEvent.mouseEvent(
                with: type, location: centre, modifierFlags: [],
                timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: host.windowNumber,
                context: nil, eventNumber: 0, clickCount: 1, pressure: 1
            ) {
                host.sendEvent(click)
            }
        }
        // Where the click returns at once, the menu is open now.
        try? await Task.sleep(for: .seconds(2.5))
        host.close()
    }

    /// The one window of this process that appeared with the click: the
    /// menu, drawn over the window it opened from.
    private static func captureMenuWindow(_ url: URL, known: Set<CGWindowID>, over host: CGWindowID?) async {
        do {
            let content = try await SCShareableContent.currentProcess
            let pid = ProcessInfo.processInfo.processIdentifier
            let mine = content.windows.filter { $0.owningApplication?.processID == pid && $0.isOnScreen }
            let new = mine.filter {
                !known.contains($0.windowID) && $0.frame.width > 80 && $0.frame.height > 40
            }
            guard let menu = new.max(by: { $0.frame.height < $1.frame.height }) else {
                print("snapshot: the menu's window was not offered for \(url.lastPathComponent)")
                return
            }
            guard let backdrop = mine.first(where: { $0.windowID == host }),
                  let display = content.displays.first(where: { $0.frame.intersects(menu.frame) })
            else {
                try await write(SCContentFilter(desktopIndependentWindow: menu), to: url)
                return
            }
            // The menu and the status item's label above it, nothing else.
            let filter = SCContentFilter(display: display, including: [backdrop, menu])
            let area = menu.frame.insetBy(dx: -8, dy: -8).union(
                CGRect(x: menu.frame.minX - 8, y: backdrop.frame.minY, width: menu.frame.width + 16, height: 1)
            ).intersection(backdrop.frame)
            try await write(filter, to: url, area: area.offsetBy(dx: -display.frame.minX, dy: -display.frame.minY))
        } catch {
            print("snapshot: \(url.lastPathComponent): \(error.localizedDescription)")
        }
    }

    /// ScreenCaptureKit's view of this process's own windows needs no
    /// screen-recording permission, and draws what the screen shows (Liquid
    /// Glass included), which `cacheDisplay` does not.
    private static func capture(_ url: URL, _ which: @MainActor (NSWindow) -> Bool) async {
        do {
            // Exactly one of the app's own windows, by its window number:
            // never anything else on the screen.
            guard let mine = NSApplication.shared.windows.first(where: { $0.isVisible && which($0) }),
                  let id = CGWindowID(exactly: mine.windowNumber)
            else {
                print("snapshot: no window for \(url.lastPathComponent)")
                return
            }
            let content = try await SCShareableContent.currentProcess
            guard let window = content.windows.first(where: {
                $0.windowID == id
                    && $0.owningApplication?.processID == ProcessInfo.processInfo.processIdentifier
            }) else {
                print("snapshot: window \(id) not offered for \(url.lastPathComponent)")
                return
            }
            try await write(SCContentFilter(desktopIndependentWindow: window), to: url)
        } catch {
            print("snapshot: \(url.lastPathComponent): \(error.localizedDescription)")
        }
    }

    /// Write what `filter` shows (the part `area` of it, when given, in the
    /// filter's own coordinates) as a PNG.
    private static func write(_ filter: SCContentFilter, to url: URL, area: CGRect? = nil) async throws {
        let config = SCStreamConfiguration()
        let scale = CGFloat(filter.pointPixelScale)
        let rect = area ?? CGRect(origin: .zero, size: filter.contentRect.size)
        if let area { config.sourceRect = area }
        config.width = Int(rect.width * scale)
        config.height = Int(rect.height * scale)
        config.showsCursor = false
        config.ignoreShadowsSingleWindow = true
        let image = try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: config)
        let rep = NSBitmapImageRep(cgImage: image)
        try rep.representation(using: .png, properties: [:])?.write(to: url)
        print("snapshot: wrote \(url.path)")
    }
}
#endif
