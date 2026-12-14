import Foundation
import SenateCore
import SwiftUI
import Testing
import UIKit
import WebKit
@testable import Senate

/// A window in the test host's scene, for views that must lay out for real.
@MainActor
private func hostWindow() throws -> UIWindow {
    let scene = try #require(UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first)
    let window = UIWindow(windowScene: scene)
    window.frame = scene.screen.bounds
    window.isHidden = false
    return window
}

@MainActor
private func waitUntil(_ seconds: Double = 10, _ done: () async -> Bool) async -> Bool {
    let end = Date().addingTimeInterval(seconds)
    while Date() < end {
        if await done() { return true }
        try? await Task.sleep(for: .milliseconds(50))
    }
    return await done()
}

private func makeThread(events count: Int) -> ThreadView {
    ThreadView(
        committee: "commons", root: 1, title: "Long thread", state: "processing", stateLabel: "in progress",
        kindLabel: "Request", phase: nil, artifacts: [], nextOwner: nil, awaitingAcceptance: false,
        events: (1...count).map { i in
            ThreadEvent(seq: UInt64(i), kind: "note", kindLabel: "note", by: "[senator::main]", via: nil, to: [],
                        body: "Event \(i): " + String(repeating: "words that wrap a little ", count: 4),
                        at: .now, mine: false, status: nil, executionAuthBadge: nil, executionAuthMode: nil)
        }
    )
}

/// The composer floats over the conversation: the page pads its own foot,
/// so its last row and its scroll to the bottom stop above it.
@MainActor
@Suite(.serialized)
struct BottomClearanceTests {
    @Test func theLastRowEndsAboveTheComposerWithNothingDoubled() async throws {
        let window = try hostWindow()
        let page = ConversationPage()
        let host = UIViewController()
        window.rootViewController = host
        page.web.frame = host.view.bounds
        page.web.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        host.view.addSubview(page.web)
        defer { window.isHidden = true }

        page.show(.thread(makeThread(events: 40)))
        let rendered = await waitUntil(15) {
            guard page.isReady else { return false }
            page.show(.thread(makeThread(events: 40)))
            let n = await page.evaluate("return document.querySelectorAll('#rows > *').length") as? Int ?? 0
            return n >= 40
        }
        #expect(rendered, "the page shows the thread's rows")

        let inset: CGFloat = 150
        page.setBottomInset(inset)
        // The scroll view adds nothing: the page's padding is the only room.
        #expect(page.web.scrollView.contentInset == .zero)
        #expect(page.web.scrollView.verticalScrollIndicatorInsets.bottom == inset, "the scroll bar ends above the composer")

        let measure = """
        const s = document.scrollingElement;
        s.scrollTop = s.scrollHeight;
        const rows = document.querySelectorAll('#rows > *');
        const last = rows[rows.length - 1].getBoundingClientRect();
        return [last.bottom, window.innerHeight, s.scrollTop + window.innerHeight, s.scrollHeight];
        """
        var numbers: [Double] = []
        let settled = await waitUntil(5) {
            numbers = (await page.evaluate(measure) as? [Any])?.compactMap { ($0 as? NSNumber)?.doubleValue } ?? []
            guard numbers.count == 4 else { return false }
            return numbers[0] <= numbers[1] - Double(inset) + 1
        }
        try #require(numbers.count == 4)
        let (lastBottom, height, seen, total) = (numbers[0], numbers[1], numbers[2], numbers[3])
        #expect(settled, "the last row (\(lastBottom)) ends above the composer (\(height - inset))")
        #expect(lastBottom >= height - Double(inset) - 48, "the gap is the inset, not twice it")
        #expect(abs(total - seen) <= 1, "scrolled to the very foot")

        // A reader at the foot stays there when the composer grows (the
        // keyboard comes up), and the last row moves up with it.
        page.setBottomInset(inset + 300)
        let followed = await waitUntil(5) {
            let n = (await page.evaluate(measure.replacingOccurrences(of: "s.scrollTop = s.scrollHeight;\n", with: ""))
                as? [Any])?.compactMap { ($0 as? NSNumber)?.doubleValue } ?? []
            return n.count == 4 && n[0] <= n[1] - Double(inset + 300) + 1 && abs(n[3] - n[2]) <= 1
        }
        #expect(followed, "the foot follows the keyboard")
    }

    @Test func aScreenReadsTheDockAndHomeIndicatorBelowIt() async throws {
        final class Box { var inset: CGFloat = -1 }
        let box = Box()
        struct Probe: View {
            let box: Box
            @State private var inset: CGFloat = 0
            var body: some View {
                Color.clear
                    .underBottomBars($inset)
                    .onChange(of: inset, initial: true) { _, v in box.inset = v }
                    .safeAreaInset(edge: .bottom, spacing: 0) { Color.red.frame(height: 100) }
            }
        }
        let window = try hostWindow()
        defer { window.isHidden = true }
        window.rootViewController = UIHostingController(rootView: Probe(box: box))
        window.layoutIfNeeded()
        let home = window.safeAreaInsets.bottom
        let measured = await waitUntil(5) { abs(box.inset - (100 + home)) < 0.5 }
        #expect(measured, "the measure is the dock (100) and the home indicator (\(home)); read \(box.inset)")
    }
}

/// Quick Jump's fuzzy match, as on the Mac.
@MainActor
struct QuickJumpTests {
    @Test func lettersInOrderMatchAndWordStartsCountMore() {
        #expect(QuickJump.score("snm", "senate main") != nil)
        #expect(QuickJump.score("mns", "senate main") == nil, "out of order")
        #expect(QuickJump.score("xyz", "senate") == nil)
        #expect(QuickJump.score("", "anything") == 0)
        #expect(QuickJump.score("ÉT", "eta") != nil, "case and accents ignored")
        let start = QuickJump.score("sen", "senate")!
        let middle = QuickJump.score("sen", "absent")!
        #expect(start > middle, "a match at the start beats one inside")
        let short = QuickJump.score("main", "main")!
        let long = QuickJump.score("main", "main-branch-of-things")!
        #expect(short > long, "the shorter text matched as well is closer")
    }

    @Test func itemsListPlacesThenWhatWaitsAndFilterRanks() {
        var waiting = makeSessionLine(id: "w", displayName: "commons::reviewer", mention: "[senator::reviewer]")
        waiting.status = .needsYou
        let idle = makeSessionLine(id: "i", displayName: "commons::main")
        let group = SessionGroup(committee: "commons", title: "commons", waiting: 1, status: .needsYou,
                                 active: true, isPrivate: false, sessions: [idle, waiting])
        let state = makeAppState(groups: [group], conferences: [makeConference(id: "c1", state: "open")])
        let items = QuickJump.items(state: state, secretaryId: nil, secretaryCommittee: "secretary", showInactive: false)
        #expect(items.prefix(3).map(\.id) == ["inbox", "secretary", "history"])
        let sessions = items.filter { if case .session = $0.target { true } else { false } }
        #expect(sessions.map(\.id) == ["session:w", "session:i"], "what needs you first")
        #expect(items.contains { $0.id == "committee:commons" })
        #expect(items.contains { $0.id == "conference:c1" })

        let found = QuickJump.filter(items, query: "commons::main")
        #expect(found.first?.id == "session:i", "a committee-qualified name finds its session")
        #expect(QuickJump.filter(items, query: "hist").first?.id == "history")
        #expect(QuickJump.filter(items, query: "zzzz").isEmpty)
        #expect(QuickJump.filter(items, query: "").count == items.count)
    }
}

/// History: rows by day, newest first; the runtime filter.
struct HistoryGroupingTests {
    private func row(_ id: String, _ at: Date, runtime: String = "claude") -> HistoryRow {
        HistoryRow(sessionId: id, name: id, label: id, committee: "commons", runtime: runtime, model: nil,
                   dir: "/tmp", branch: nil, title: nil, startedAt: at, lastActivity: at, readable: true,
                   restorable: true, itemCount: nil)
    }

    @Test func rowsGroupByDayNewestFirst() {
        var cal = Calendar(identifier: .gregorian)
        cal.timeZone = TimeZone(identifier: "UTC")!
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        let rows = [row("a", now - 86_400 * 2), row("b", now - 60), row("c", now - 3_600), row("d", now - 86_400 * 2 - 60)]
        let days = HistoryModel.days(rows, calendar: cal)
        #expect(days.count == 2)
        #expect(days[0].rows.map(\.sessionId) == ["b", "c"])
        #expect(days[1].rows.map(\.sessionId) == ["a", "d"])
        #expect(days[0].day > days[1].day)
        #expect(HistoryModel.title(for: days[0].day, now: now, calendar: cal) == String(localized: "Today"))
        let yesterday = cal.date(byAdding: .day, value: -1, to: now)!
        #expect(HistoryModel.title(for: yesterday, now: now, calendar: cal) == String(localized: "Yesterday"))
    }

    @Test func theRuntimeFilterKeepsOnlyThatRuntime() {
        let rows = [row("a", .now, runtime: "claude"), row("b", .now, runtime: "Codex"), row("c", .now, runtime: "codex")]
        #expect(HistoryModel.filter(rows, runtime: nil).count == 3)
        #expect(HistoryModel.filter(rows, runtime: "codex").map(\.sessionId) == ["b", "c"])
    }
}

/// The Inbox's filter menu: a committee, a kind of item.
@MainActor
struct InboxFilterMenuTests {
    @Test func committeeAndKindNarrowTheSections() {
        let approval = ApprovalRequest(id: "ap-1", thread: "t1", kind: "command", summary: "Run test",
                                       command: "cargo test", cwd: "/tmp", reason: nil, files: [], receivedAt: .now)
        let commons = makeInboxThread(committee: "commons", root: 10, title: "Q commons")
        let senate = makeInboxThread(committee: "senate", root: 20, title: "Q senate")
        let state = makeAppState(inbox: [commons, senate], approvals: [approval])
        let feed = state.inboxFeed
        #expect(feed.committees.contains("commons") && feed.committees.contains("senate"))

        let all = InboxSections.build(feed: feed, filter: .all)
        let onlyCommons = InboxSections.build(feed: feed, filter: .all, committee: "commons")
        #expect(onlyCommons.threads.allSatisfy { $0.committee == "commons" })
        #expect(onlyCommons.threads.contains { $0.rootSeq == 10 })
        #expect(onlyCommons.gates.isEmpty, "a Codex approval is on no committee")
        #expect(onlyCommons.threads.count < all.threads.count)

        let gates = InboxSections.build(feed: feed, filter: .all, kind: .gates)
        #expect(gates.gates.count == 1 && gates.threads.isEmpty && gates.proposals.isEmpty)
        let threads = InboxSections.build(feed: feed, filter: .all, kind: .threads)
        #expect(threads.gates.isEmpty && !threads.threads.isEmpty)
        let threadsHaveNoDesk = threads.threads.allSatisfy { $0.docket == nil }
        #expect(threadsHaveNoDesk)
        let proposals = InboxSections.build(feed: feed, filter: .all, kind: .proposals)
        #expect(proposals.gates.isEmpty && proposals.threads.isEmpty)
    }
}

/// An A2A seat's page lists the threads it is in.
struct A2AMatchingTests {
    private func thread(_ root: UInt64, committee: String = "commons", opener: String, to: [String] = [],
                        owner: String? = nil) -> CommitteeThread {
        CommitteeThread(committee: committee, root: root, title: "t\(root)", kind: "request", opener: opener,
                        addressees: to, owner: owner, state: "open", waitsOn: nil, escalatedTo: nil, takeover: nil,
                        lastSeq: root, lastAt: nil, lastAuthor: nil, messageCount: nil, otherCommittee: nil)
    }

    @Test func aSeatsThreadsAreThoseItOpensIsAskedInOrOwns() {
        var seat = makeSessionLine(id: "a2a-1", displayName: "remote", committee: "commons", mention: "[senator::remote-1]")
        seat.runtime = "A2A"
        #expect(seat.isA2A && !seat.terminalAvailable)
        #expect(A2A.bare("[senator::remote-1]") == "remote-1")
        let threads = [
            thread(1, opener: "[senator::remote-1]"),
            thread(2, opener: "[senator::main]", to: ["senator::remote-1"]),
            thread(3, opener: "[senator::main]", owner: "remote"),
            thread(4, opener: "[senator::main]", to: ["[senator::other]"]),
            thread(5, committee: "senate", opener: "[senator::remote-1]"),
        ]
        #expect(A2A.threads(for: seat, in: threads).map(\.root) == [3, 2, 1])
    }
}

/// What the composer sent shows at once, until the transcript carries it.
@MainActor
struct PendingNoteTests {
    @Test func aSentNoteIsShownUntilItsCardArrives() {
        let now = Date()
        let notes = [SentLocal(committee: "commons", seq: 7, text: "hello", at: now),
                     SentLocal(committee: "commons", seq: 8, text: "again", at: now - 30)]
        #expect(!notes[0].queued(now: now) && notes[1].queued(now: now), "a note not taken in 20s is queued")
        let carried = TimelineEntry(seq: 100, at: nil, truncated: false, body: .senate(message: SenateLine(
            committee: "commons", seq: 7, thread: nil, from: "[senator::wendell]", kind: "note", kindLabel: "note",
            text: "hello")))
        let other = TimelineEntry(seq: 101, at: nil, truncated: false, body: .user(text: "hello"))
        #expect(SentLocal.unconfirmed(notes, in: [other]).map(\.seq) == [7, 8], "a plain user turn is not the note")
        #expect(SentLocal.unconfirmed(notes, in: [carried, other]).map(\.seq) == [8])
    }

    @Test func theStoreForgetsANoteOnceCarried() async {
        let (store, _) = SpeakerGateTests().store(speaker: true) { _ in }
        store.noteSent(SentNote(committee: "commons", seq: 3), text: "hi", to: "s-1")
        #expect(store.unconfirmed("s-1", in: []).count == 1)
        let carried = TimelineEntry(seq: 9, at: nil, truncated: false, body: .senate(message: SenateLine(
            committee: "commons", seq: 3, thread: nil, from: nil, kind: nil, kindLabel: nil, text: "hi")))
        #expect(store.unconfirmed("s-1", in: [carried]).isEmpty)
        await Task.yield()
        try? await Task.sleep(for: .milliseconds(20))
        #expect(store.sentNotes["s-1"] == nil, "forgotten once the transcript has it")
    }
}

/// The composer's `@` completion.
struct ComposerMentionTests {
    @Test func theTokenAtTheCursorIsFoundAndReplaced() throws {
        let text = "ask @rev about it"
        let token = try #require(ComposerMentions.token(in: text, cursor: 8))
        #expect((text as NSString).substring(with: token.range) == "@rev")
        #expect(token.query == "rev")
        let candidate = MentionCandidate(insert: "[senator::reviewer]", name: "reviewer", detail: "commons",
                                         role: .senator, keywords: ["reviewer"])
        let (out, _) = ComposerMentions.accept(candidate, token: token, in: text)
        #expect(out.hasPrefix("ask [senator::reviewer] "))
        #expect(ComposerMentions.token(in: "email a@b", cursor: 9) == nil, "an @ inside a word is not a mention")
    }
}
