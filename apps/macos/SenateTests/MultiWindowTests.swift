import AppKit
import Foundation
import Testing
@testable import Senate
import SenateCore

/// Several windows over one app model: each its own page, stack and
/// conversation; one core, one state, one watch per session; a window
/// closed lets go of what it followed.
@MainActor
@Suite struct MultiWindowTests {
    let core = FakeCore()
    let defaults: UserDefaults

    init() {
        let suite = "senate-tests-\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suite)!
        defaults.removePersistentDomain(forName: suite)
    }

    func app() -> AppModel {
        let core = self.core
        return AppModel(makeCore: { core }, defaults: defaults, notifications: false)
    }

    /// Online, with `lead` and `codex` on `refund-v2`, each with a tail.
    func connected(_ app: AppModel) async throws {
        var state = online([thread(7, "which env?"), thread(8, "ship it?")])
        state.groups = groups([sessionLine("lead"), sessionLine("codex")])
        for name in ["lead", "codex"] {
            core.timelines["s-\(name)"] = TimelinePage(
                sessionId: "s-\(name)", available: true, unavailable: nil,
                items: [entry(1, "\(name) plan", user: true), entry(2, "\(name) done")], hasOlder: false,
                firstSeq: 1, lastSeq: 2, working: false)
        }
        core.push(state)
        try await until { app.state.groups.count == 1 && app.state.inbox.count == 2 }
    }

    func until(_ ok: @escaping () -> Bool) async throws {
        for _ in 0..<200 where !ok() {
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(ok())
    }

    /// An `NSWindow` for a store, as `MainWindowScene` gives it one.
    func window(for store: CoreStore) -> NSWindow {
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 200, height: 120),
            styleMask: [.titled, .closable], backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        store.attach(window: window)
        return window
    }

    @Test func windowsShareOneStateAndNavigateApart() async throws {
        let app = app()
        let one = CoreStore(app: app)
        let two = CoreStore(app: app, place: .committee("refund-v2"))
        try await connected(app)
        #expect(app.windows.count == 2)
        #expect(one.place == .section(.inbox))
        #expect(two.place == .committee("refund-v2"))
        #expect(two.root == .committee("refund-v2"))
        // The same state in each, read once from the one core.
        #expect(one.state.inbox.map(\.key) == two.state.inbox.map(\.key))

        one.place = .thread("refund-v2:7")
        two.place = .thread("refund-v2:8")
        #expect(one.selectedThread == "refund-v2:7")
        #expect(two.selectedThread == "refund-v2:8")
        #expect(one.path == [.thread("refund-v2:7")])
        #expect(two.path == [.thread("refund-v2:8")])
        #expect(two.back())
        #expect(two.place == .committee("refund-v2"))
        #expect(one.place == .thread("refund-v2:7"))

        // Per-window view state.
        one.quickJumpShown = true
        one.search = "env"
        one.inspectorShown = false
        two.inspectorShown = true
        one.sessionViewMode = .terminal
        #expect(!two.quickJumpShown)
        #expect(two.search.isEmpty)
        #expect(!one.inspectorShown && two.inspectorShown)
        #expect(one.sessionViewMode == .terminal && two.sessionViewMode == .chat)
        // App-wide preferences are every window's.
        one.showInactive = true
        #expect(two.showInactive)
    }

    @Test func attachFlipsOnlyTargetWindowWithoutWritingUserDefaults() async throws {
        let app = app()
        let one = CoreStore(app: app)
        let two = CoreStore(app: app)
        let before = UserDefaults.standard.object(forKey: SessionViewMode.key) as? String

        let hosted = HostedSession(
            displayName: "lead",
            active: true,
            label: "refund-v2::lead",
            sessionId: "s-lead",
            mention: "[senator::lead]",
            committee: "refund-v2",
            runtime: "claude",
            model: nil,
            dir: "/work",
            running: true,
            startedAt: nil,
            attached: false,
            typedSecsAgo: nil,
            promptTool: nil,
            promptSince: nil,
            promptAnswerable: false,
            paused: false,
            hostWarning: nil
        )
        one.attach(hosted)

        #expect(one.sessionViewMode == .terminal)
        #expect(two.sessionViewMode == .chat)
        #expect(one.place == .session("s-lead"))
        #expect((UserDefaults.standard.object(forKey: SessionViewMode.key) as? String) == before)
    }

    @Test func windowsFollowDifferentSessionsAtOnce() async throws {
        let app = app()
        let one = CoreStore(app: app)
        let two = CoreStore(app: app)
        try await connected(app)

        one.place = .session("s-lead")
        two.place = .session("s-codex")
        try await until { one.timeline?.loading == false && two.timeline?.loading == false }
        #expect(one.timeline?.sessionId == "s-lead")
        #expect(two.timeline?.sessionId == "s-codex")
        #expect(one.timeline !== two.timeline)
        #expect(core.calls.contains("watch s-lead 2"))
        #expect(core.calls.contains("watch s-codex 2"))
        #expect(app.timelines.followers == ["s-lead": 1, "s-codex": 1])

        // One window moving on leaves the other's watch alone.
        one.place = .section(.inbox)
        #expect(core.calls.contains("unwatch s-lead"))
        #expect(!core.calls.contains("unwatch s-codex"))
        #expect(two.timeline?.sessionId == "s-codex")
        #expect(app.timelines.followers == ["s-codex": 1])
    }

    @Test func windowsOnTheSameSessionShareTheCoresOneWatch() async throws {
        let app = app()
        let one = CoreStore(app: app)
        let two = CoreStore(app: app)
        try await connected(app)

        one.place = .session("s-lead")
        try await until { one.timeline?.loading == false }
        two.place = .session("s-lead")
        try await until { two.timeline?.loading == false && app.timelines.followers["s-lead"] == 2 }
        // Two timelines of their own, one core watch for both.
        #expect(one.timeline !== two.timeline)

        // What the watch says reaches both.
        core.timelineListener?.onDelta(delta: TimelineDelta(items: [entry(3, "next")], working: true, reset: false))
        try await until { one.timeline?.items.count == 3 && two.timeline?.items.count == 3 }

        // The first leaving does not stop the second's.
        one.place = .section(.inbox)
        #expect(!core.calls.contains("unwatch s-lead"))
        #expect(app.timelines.followers == ["s-lead": 1])
        core.timelineListener?.onDelta(delta: TimelineDelta(items: [entry(4, "after")], working: false, reset: false))
        try await until { two.timeline?.items.count == 4 }
        #expect(one.timeline == nil)

        // The last leaving does.
        two.place = .section(.inbox)
        #expect(core.calls.contains("unwatch s-lead"))
        #expect(app.timelines.followers.isEmpty)
    }

    @Test func closingAWindowStopsItsWatchAndLeavesTheApp() async throws {
        let app = app()
        let one = CoreStore(app: app)
        let two = CoreStore(app: app)
        try await connected(app)
        one.place = .session("s-lead")
        try await until { app.timelines.followers["s-lead"] == 1 }
        two.place = .session("s-codex")
        try await until { app.timelines.followers.count == 2 }
        _ = one.page

        one.close()
        #expect(one.closed)
        #expect(one.timeline == nil)
        #expect(core.calls.contains("unwatch s-lead"))
        #expect(!core.calls.contains("unwatch s-codex"))
        #expect(app.windows.map(ObjectIdentifier.init) == [ObjectIdentifier(two)])
        #expect(app.timelines.followers == ["s-codex": 1])

        // A closed window follows nothing again, and hears no more state.
        one.place = .session("s-codex")
        #expect(one.timeline == nil)
        #expect(app.timelines.followers == ["s-codex": 1])
        core.timelineListener?.onDelta(delta: TimelineDelta(items: [entry(3, "next")], working: false, reset: false))
        try await until { two.timeline?.items.count == 3 }
    }

    @Test func closingTheNSWindowClosesItsStore() async throws {
        let app = app()
        let one = CoreStore(app: app)
        let two = CoreStore(app: app)
        try await connected(app)
        let first = window(for: one)
        let second = window(for: two)
        #expect(app.shownWindows.count == 2)
        one.place = .session("s-lead")
        try await until { app.timelines.followers["s-lead"] == 1 }

        first.close()
        #expect(one.closed)
        #expect(core.calls.contains("unwatch s-lead"))
        #expect(app.shownWindows.map(ObjectIdentifier.init) == [ObjectIdentifier(two)])
        #expect(app.front === two)
        second.close()
        #expect(app.windows.isEmpty)
        #expect(app.front == nil)
    }

    @Test func showingFromOutsideFindsTheWindowAlreadyShowingIt() async throws {
        let app = app()
        let one = CoreStore(app: app, place: .thread("refund-v2:7"))
        let two = CoreStore(app: app)
        try await connected(app)
        let first = window(for: one)
        let second = window(for: two)
        defer {
            first.close()
            second.close()
        }
        app.becameKey(two)

        // A notification for the thread `one` shows: `one`, as it is.
        await app.perform(.openThread(committee: "refund-v2", root: 7))
        #expect(one.place == .thread("refund-v2:7"))
        #expect(two.place == .section(.inbox))

        // Anything else: the front window.
        app.becameKey(two)
        await app.perform(.openThread(committee: "refund-v2", root: 8))
        #expect(two.place == .thread("refund-v2:8"))
        #expect(one.place == .thread("refund-v2:7"))
        app.becameKey(one)
        app.show(.section(.history))
        #expect(one.root == .section(.history))
        #expect(two.place == .thread("refund-v2:8"))
    }

    @Test func aWindowTargetIsAPageToRestore() {
        let places: [CoreStore.Place] = [
            .section(.inbox), .section(.history), .thread("refund-v2:7"), .session("s-lead"),
            .committee("payments"), .conference("conf-1"), .secretary, .scenes, .scene("town"),
            .threads("payments"), .past("s-old"),
        ]
        for place in places {
            let target = WindowTarget(place)
            #expect(target?.place == place)
            // Through Codable, as SwiftUI keeps it for restoration.
            let data = try? JSONEncoder().encode(target)
            let back = data.flatMap { try? JSONDecoder().decode(WindowTarget.self, from: $0) }
            #expect(back == target)
        }
        #expect(WindowTarget(.item("x")) == nil)
        #expect(WindowTarget(.unavailable) == nil)
        // Every request is a window of its own.
        #expect(WindowTarget(.committee("payments")) != WindowTarget(.committee("payments")))
    }
}
