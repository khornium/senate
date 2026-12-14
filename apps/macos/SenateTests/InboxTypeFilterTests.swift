import Foundation
import Testing
@testable import Senate
import SenateCore

/// The Inbox filter menu's Type (Permissions, Escalations, Threads) and the
/// inspector's `Show all threads` link.
@MainActor
@Suite struct InboxTypeFilterTests {
    let core = FakeCore()
    let defaults: UserDefaults

    init() {
        let suite = "senate-tests-\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suite)!
        defaults.removePersistentDomain(forName: suite)
    }

    /// A permission prompt on `refund-v2`; a thread escalated to the person
    /// that asks for no yes or no (#7), a plain thread put to them (#9), and
    /// an item for the Speaker on `payments` (#40).
    func store() -> CoreStore {
        let store = CoreStore(makeCore: { [core] in core }, defaults: defaults, notifications: false)
        var state = online([
            thread(7, "which env?", escalated: true, toDecide: false),
            thread(9, "a note for you", committee: "payments", escalated: false, toDecide: false),
        ])
        state.sessions = [prompting("tester")]
        state.docket = docket([docketEntry(40, "who signs off?", committee: "payments")])
        state.inboxFeed = projectInboxFeed(state: state, agentFilter: nil, query: nil)
        store.handle(.state(state))
        return store
    }

    private func ids(_ store: CoreStore, _ type: InboxView.ItemType, committee: String? = nil) -> Set<String> {
        let items = store.inboxFeed.items(
            matching: .all, committee: committee, type: type,
            escalated: store.escalatedThreadKeys, codex: store.state.codex
        )
        return Set(items.map { item in
            switch item.payload {
            case .gate: "gate"
            case let .proposal(proposal): "proposal:\(proposal.rootSeq)"
            case let .thread(thread): thread.docket.map { "docket:\($0.seq)" } ?? "thread:\(thread.rootSeq ?? 0)"
            }
        })
    }

    @Test func allTypesKeepsEverything() {
        let store = store()
        #expect(store.inboxItemType == .all)
        #expect(ids(store, .all) == ["gate", "thread:7", "thread:9", "docket:40"])
    }

    @Test func permissionsAreTheGatesAlone() {
        #expect(ids(store(), .permissions) == ["gate"])
    }

    @Test func escalationsAreEscalatedThreadsAndDeskItems() {
        let store = store()
        #expect(store.escalatedThreadKeys == ["refund-v2:7"])
        #expect(ids(store, .escalations) == ["thread:7", "docket:40"])
    }

    @Test func threadsAreTheRest() {
        #expect(ids(store(), .threads) == ["thread:9"])
    }

    @Test func typeNarrowsWithTheCommittee() {
        let store = store()
        #expect(ids(store, .escalations, committee: "payments") == ["docket:40"])
        #expect(ids(store, .permissions, committee: "payments").isEmpty)
    }

    @Test func showAllThreadsOnlyWhenSomeAreNotListed() {
        // Two threads, both listed: nothing more to show.
        #expect(!InspectorThreads.showsAll(total: 2, displayed: 2, hasMore: false))
        #expect(!InspectorThreads.showsAll(total: 0, displayed: 0, hasMore: false))
        // More than the inspector lists.
        #expect(InspectorThreads.showsAll(total: 10, displayed: InspectorThreads.shown, hasMore: false))
        // More than the app has read.
        #expect(InspectorThreads.showsAll(total: 2, displayed: 2, hasMore: true))
    }
}
