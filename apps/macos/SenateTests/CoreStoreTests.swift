import AppKit
import Foundation
import ImageIO
import Testing
@testable import Senate
import SenateCore

/// The store against a fake core: what it shows, what it asks the core to
/// do, and what it keeps of its own.
@MainActor
@Suite struct CoreStoreTests {
    let core = FakeCore()
    let defaults: UserDefaults

    init() {
        let suite = "senate-tests-\(UUID().uuidString)"
        defaults = UserDefaults(suiteName: suite)!
        defaults.removePersistentDomain(forName: suite)
    }

    func store() -> CoreStore {
        let core = self.core
        return CoreStore(makeCore: { core }, defaults: defaults, notifications: false)
    }

    @Test func aDismissedCoreWarningStaysHiddenUntilTheMessageChanges() {
        let store = store()
        var state = online()
        state.lastError = "Inbox connection interrupted"
        store.handle(.state(state))
        #expect(store.activeCoreError == state.lastError)

        store.dismissCoreError()
        #expect(store.activeCoreError == nil)
        #expect(store.state.lastError == state.lastError)
        store.handle(.state(state))
        #expect(store.activeCoreError == nil)

        state.lastError = "Activity stream unavailable"
        store.handle(.state(state))
        #expect(store.activeCoreError == state.lastError)
        store.dismissCoreError()
        state.lastError = nil
        store.handle(.state(state))
        #expect(store.dismissedCoreError == nil)

        state.lastError = "Activity stream unavailable"
        store.handle(.state(state))
        #expect(store.activeCoreError == state.lastError)
    }

    @Test func actionErrorsAndExplicitToastsShareOneLifecycle() throws {
        let store = store()
        #expect(store.toast == nil)

        store.showToast("Inbox loaded", kind: .info)
        #expect(store.toast?.kind == .info)
        #expect(store.toast?.message == "Inbox loaded")
        #expect(store.actionError == nil)
        store.actionError = nil
        #expect(store.toast?.kind == .info)

        store.actionError = "Could not send"
        let error = try #require(store.toast)
        #expect(error.kind == .error)
        #expect(error.message == store.actionError)
        store.actionError = "Could not send"
        #expect(store.toast?.id != error.id)

        var state = online()
        state.lastError = "Activity stream unavailable"
        store.handle(.state(state))
        #expect(store.actionError == "Could not send")
        store.dismissToast()
        #expect(store.toast == nil)
        #expect(store.actionError == nil)
        #expect(store.activeCoreError == state.lastError)

        store.showToast("Could not retry")
        #expect(store.actionError == "Could not retry")
        store.actionError = nil
        #expect(store.toast == nil)
    }

    /// Wait (briefly) for the store to have heard what the core pushed.
    func until(_ store: CoreStore, _ ok: @escaping (CoreStore) -> Bool) async throws {
        for _ in 0..<200 where !ok(store) {
            try await Task.sleep(for: .milliseconds(5))
        }
        #expect(ok(store))
    }

    /// A store online with `refund-v2::lead` (a directly addressable
    /// senator) and `payments::ledger`.
    func storeWithSessions() -> (CoreStore, SessionLine, SessionLine) {
        let store = store()
        var state = online()
        var lead = sessionLine("refund-v2::lead")
        lead.mention = "[senator::lead-agent]"
        let ledger = sessionLine("ledger", committee: "payments")
        state.groups = groups([lead, ledger, sessionLine("scratch", committee: nil)])
        store.handle(.state(state))
        return (store, lead, ledger)
    }

    /// A post that returns this receipt; a read that waits for `replies`.
    func receipt(_ root: UInt64, committee: String = "office") -> (InputTask, String) async throws -> SecretaryReceipt {
        { _, _ in SecretaryReceipt(committee: committee, root: root, seq: root, recipients: []) }
    }

    func reads(_ replies: AsyncStream<SecretaryActivity>) -> (SecretaryReceipt) async throws -> SecretaryActivity {
        { _ in
            var iterator = replies.makeAsyncIterator()
            return try #require(await iterator.next())
        }
    }

    func reply(_ text: String) -> SecretaryActivity {
        SecretaryActivity(progress: nil, steps: [], reason: nil, reply: text)
    }

    @Test func newTaskRecipientsFollowThePageWhileTasksKeepTheirContext() throws {
        let (store, lead, ledger) = storeWithSessions()
        #expect(store.taskRecipients == [.secretary(committee: nil)])
        store.select(.committee("refund-v2"))
        #expect(store.taskRecipients == [.secretary(committee: "refund-v2"), .secretary(committee: nil)])
        store.openThread(committee: "refund-v2", root: 140)
        #expect(store.secretaryContext?.detail == "refund-v2 #140")
        store.summonSecretary()
        #expect(store.inputTarget == .newTask(.secretary(committee: "refund-v2")))
        let task = store.input.addTask(store.secretaryRecipient, context: store.secretaryContext?.detail, origin: store.place)

        store.select(.session(lead.sessionId))
        #expect(store.senatorRecipient == .senator(committee: "refund-v2", alias: "lead", senator: "senator::lead-agent"))
        #expect(store.taskRecipients.contains(.senator(committee: "refund-v2", alias: "lead", senator: "senator::lead-agent")))
        store.select(.session(ledger.sessionId))
        #expect(store.senatorRecipient == .senator(committee: "payments", alias: "ledger", senator: "senator::ledger"))
        #expect(store.input.task(task)?.context == "refund-v2 #140")
        #expect(store.input.task(task)?.origin == .thread("refund-v2:140"))
    }

    /// Leave a draft for lead, ask the Secretary something, come back:
    /// lead's text and cursor are as they were, and so is the Secretary's.
    @Test func draftsAreKeptPerTargetAcrossAskingTheSecretary() throws {
        let (store, lead, _) = storeWithSessions()
        store.select(.session(lead.sessionId))
        #expect(store.inputPresence == .persistent)
        #expect(store.inputTarget == .session(lead.sessionId))
        let focus = store.input.focusRequests
        #expect(focus == 0, "a conversation page does not take the keyboard on entry")
        store.setDraft(ComposerDraft(text: "Ship the hotfix", selection: NSRange(location: 4, length: 3)),
                       for: .session(lead.sessionId))

        store.summonSecretary()
        let secretary = InputTarget.newTask(.secretary(committee: "refund-v2"))
        #expect(store.inputTarget == secretary)
        #expect(store.inputPresence == .persistent)
        #expect(store.input.focusRequests == focus + 1)
        #expect(store.draft(for: secretary).isEmpty)
        store.setDraftText("What blocks lead?", for: secretary)
        #expect(store.inputPlaceholder(secretary).contains("refund-v2"))

        #expect(store.input.escape() == .temporary)
        #expect(store.inputTarget == .session(lead.sessionId))
        let back = store.draft(for: .session(lead.sessionId))
        #expect(back.text == "Ship the hotfix")
        #expect(back.selection == NSRange(location: 4, length: 3))

        // Again: the Secretary's draft is where it was left.
        store.summonSecretary()
        store.summonSecretary()
        #expect(store.draft(for: secretary).text == "What blocks lead?")
        #expect(store.input.escape() == .temporary)

        // Another Senate's drafts are its own.
        var state = store.state
        state.senates = [senate(roster: [])]
        store.handle(.state(state))
        #expect(store.draft(for: .session(lead.sessionId)).isEmpty)
    }

    /// Clicking a capsule previews its reply and marks it read; the editor
    /// stays on lead. Continue thread is what moves it.
    @Test func previewingATaskNeverChangesTheEditorsTarget() async throws {
        let (store, lead, _) = storeWithSessions()
        store.select(.committee("payments"))
        let id = store.input.addTask(.secretary(committee: "payments"), context: "payments", origin: store.place)
        let key = store.draftKey(.task(id))
        let replies = AsyncStream<SecretaryActivity>.makeStream()
        defer { replies.continuation.finish() }
        let send = try #require(store.input.send(id, prompt: "Which refunds wait?", from: key, submitted: "Which refunds wait?",
                                                 post: receipt(184, committee: "payments"), readActivity: reads(replies.stream)))
        store.select(.session(lead.sessionId))
        replies.continuation.yield(reply("Two: #184 and #191."))
        await send.value
        #expect(store.input.task(id)?.unread == true)
        #expect(store.input.stripTasks.map(\.id) == [id])

        store.input.togglePreview(id)
        #expect(store.input.preview == .reply(id))
        #expect(store.input.task(id)?.unread == false)
        #expect(store.inputTarget == .session(lead.sessionId))
        #expect(store.input.stripTasks.map(\.id) == [id], "previewed, it stays until closed")
        #expect(store.input.escape() == .preview)
        #expect(store.inputTarget == .session(lead.sessionId))
        #expect(store.input.stripTasks.isEmpty, "read and closed, it leaves the row")

        store.input.togglePreview(id)
        store.continueTask(id)
        #expect(store.input.preview == nil)
        #expect(store.inputTarget == .task(id))
        #expect(store.inputTitle(.task(id)).hasSuffix(" · #184"))
        #expect(store.inputCaption(.task(id))?.contains("payments / #184") == true)
        #expect(store.input.escape() == .temporary)
        #expect(store.inputTarget == .session(lead.sessionId))
    }

    /// A browse page has no editor, but a task under way still shows its
    /// capsule at the bottom edge; hidden, it comes back with its reply.
    @Test func aCollapsedBrowsePageKeepsTheTaskStrip() async throws {
        let (store, lead, _) = storeWithSessions()
        store.select(.section(.inbox))
        #expect(store.inputPresence == .collapsed)
        #expect(store.inputTarget == nil)
        #expect(store.input.stripTasks.isEmpty)

        let id = store.input.addTask(.secretary(committee: nil), context: nil, origin: store.place)
        let replies = AsyncStream<SecretaryActivity>.makeStream()
        defer { replies.continuation.finish() }
        let send = try #require(store.input.send(id, prompt: "Summarize", from: store.draftKey(.task(id)), submitted: "Summarize",
                                                 post: receipt(40), readActivity: reads(replies.stream)))
        try await until(store) { $0.input.task(id)?.status == .waiting }
        #expect(store.inputPresence == .collapsed)
        #expect(store.inputTarget == nil)
        #expect(store.input.stripTasks.map(\.id) == [id])

        store.input.hide(id)
        #expect(store.input.stripTasks.isEmpty)
        #expect(store.input.task(id)?.status == .waiting, "hidden, still followed")
        replies.continuation.yield(reply("Done."))
        await send.value
        #expect(store.input.stripTasks.map(\.id) == [id])
        #expect(store.input.task(id)?.unread == true)

        // A session showing its terminal alone is a browse page too.
        store.select(.session(lead.sessionId))
        store.input.terminalSession = lead.sessionId
        #expect(store.inputPresence == .collapsed)
        store.summonSecretary()
        #expect(store.inputPresence == .summoned)
        #expect(store.input.escape() == .temporary)
        #expect(store.inputPresence == .collapsed)
    }

    /// ⌘J on a browse page summons the Secretary in place; Esc unwinds the
    /// innermost thing first: the preview, then the summoned editor.
    @Test func summonAndEscapeUnwindInnermostFirst() async throws {
        let (store, _, _) = storeWithSessions()
        store.select(.committee("payments"))
        store.quickJumpShown = true
        store.summonSecretary()
        #expect(!store.quickJumpShown)
        #expect(store.inputPresence == .summoned)
        let secretary = InputTarget.newTask(.secretary(committee: "payments"))
        #expect(store.inputTarget == secretary)
        store.setDraftText("Status?", for: secretary)

        let id = store.input.addTask(.secretary(committee: "payments"), context: "payments", origin: store.place)
        store.input.togglePreview(id)
        #expect(store.input.escape() == .preview)
        #expect(store.inputPresence == .summoned)
        #expect(store.input.escape() == .temporary)
        #expect(store.inputPresence == .collapsed)
        #expect(store.inputTarget == nil)
        #expect(store.input.escape() == .none)

        // Quick Jump's Ask Secretary brings the question to the editor,
        // after what was already written; it is not sent.
        store.summonSecretary(text: "And #191?")
        #expect(store.draft(for: secretary).text == "Status?\nAnd #191?")
        #expect(store.input.tasks.count == 1)

        // Another page: the editor is that page's again; the draft waits.
        store.select(.section(.inbox))
        #expect(store.inputPresence == .collapsed)
        store.select(.committee("payments"))
        store.summonSecretary()
        #expect(store.draft(for: secretary).text == "Status?\nAnd #191?")
    }

    /// `@sec` at the start, Tab: the Secretary, without the mention.
    @Test func atSecCompletesToTheSecretary() throws {
        let (store, lead, _) = storeWithSessions()
        store.select(.session(lead.sessionId))
        store.setDraft(ComposerDraft(text: "@sec  where is lead?", selection: NSRange(location: 4, length: 0)),
                       for: .session(lead.sessionId))
        #expect(store.mentionCompletion?.candidates.first?.role == .secretary)
        #expect(store.acceptMention())
        #expect(store.inputTarget == .newTask(.secretary(committee: "refund-v2")))
        #expect(store.draft(for: .newTask(.secretary(committee: "refund-v2"))).text == "where is lead?")
        #expect(store.draft(for: .session(lead.sessionId)).isEmpty)
        #expect(!store.acceptMention(), "no @ word left")
    }

    /// A store whose roster makes `ledger` the chair of payments, with a
    /// live chair `warden` of ops (no session here) and an active codex
    /// member.
    func storeWithRoster() -> (CoreStore, SessionLine, SessionLine) {
        let (store, lead, ledger) = storeWithSessions()
        var state = store.state
        var ops = committee("ops", chair: "senator::warden", live: true, members: [("senator::codex-7", true)])
        ops.chairDisplayName = "warden"
        ops.members[0].runtime = "codex"
        ops.members[0].displayName = "builder"
        state.senates = [senate(roster: [committee("payments", chair: "senator::ledger", live: true), ops])]
        store.handle(.state(state))
        return (store, lead, ledger)
    }

    /// Each target's icon: ✦ the Secretary, a crown a chair, a terminal a
    /// senator, three people a conference.
    @Test func targetRolesTellTheSecretaryChairsSenatorsAndRoomsApart() {
        let (store, lead, ledger) = storeWithRoster()
        #expect(store.inputRole(.secretaryIntro) == .secretary)
        #expect(store.inputRole(.newTask(.secretary(committee: "payments"))) == .secretary)
        #expect(store.inputRole(.session(ledger.sessionId)) == .chair)
        #expect(store.inputRole(.newTask(.senator(committee: "payments", alias: "ledger", senator: "senator::ledger"))) == .chair)
        #expect(store.inputRole(.session(lead.sessionId)) == .senator)
        #expect(store.inputRole(.newTask(.senator(committee: "refund-v2", alias: "lead", senator: "senator::lead-agent"))) == .senator)
        #expect(store.inputRole(.conference("conf-1")) == .conference)
        #expect(store.inputRole(.thread(committee: "payments", root: 184)) == .thread)
        #expect(InputRole.secretary.symbol == "sparkles")
        #expect(InputRole.chair.symbol == "crown")
        #expect(InputRole.senator.symbol == "terminal")
        #expect(InputRole.conference.symbol == "person.3")
        #expect(CoreStore.senatorName("[senator::lead]") == "lead")
        #expect(CoreStore.senatorName("home/senator::lead") == "lead")
        #expect(CoreStore.senatorName("lead") == "lead")
    }

    /// `@` opens on a word of its own; the list matches names, committees,
    /// runtimes and the Secretary's aliases, the Secretary first.
    @Test func atQueriesFindTheSecretaryChairsAndSenators() throws {
        #expect(CoreStore.mentionToken(in: "@", selection: nil) == MentionToken(range: NSRange(location: 0, length: 1), query: ""))
        #expect(CoreStore.mentionToken(in: "ask @le", selection: nil) == MentionToken(range: NSRange(location: 4, length: 3), query: "le"))
        #expect(CoreStore.mentionToken(in: "@lead now", selection: NSRange(location: 3, length: 0))
                == MentionToken(range: NSRange(location: 0, length: 5), query: "le"))
        #expect(CoreStore.mentionToken(in: "mail a@b", selection: nil) == nil, "not after whitespace")
        #expect(CoreStore.mentionToken(in: "@lead ", selection: nil) == nil, "the word is over")
        #expect(CoreStore.mentionToken(in: "@lead", selection: NSRange(location: 1, length: 3)) == nil, "a selection")
        #expect(CoreStore.mentionToken(in: "我 @秘", selection: nil)?.query == "秘")
        #expect(CoreStore.mentionToken(in: "请@架构", selection: nil)
                == MentionToken(range: NSRange(location: 1, length: 3), query: "架构"), "Chinese is typed with no space")
        #expect(CoreStore.mentionToken(in: "@a@b", selection: nil) == nil, "an address")

        let (store, lead, ledger) = storeWithRoster()
        store.select(.session(lead.sessionId))
        let candidates = store.mentionCandidates
        #expect(candidates.first?.role == .secretary)
        #expect(candidates.first?.target == .newTask(.secretary(committee: "refund-v2")))
        let lead1 = try #require(candidates.first { $0.name == "lead" })
        #expect(lead1.target == .session(lead.sessionId), "the page's own senator is the page")
        #expect(candidates.dropFirst().first?.committee == "refund-v2", "the page's committee first")
        #expect(candidates.filter { $0.name == "ledger" }.count == 1, "a session and the roster: one row")
        #expect(candidates.first { $0.name == "ledger" }?.role == .chair)
        #expect(candidates.first { $0.name == "warden" }?.role == .chair)
        #expect(candidates.first { $0.name == "warden" }?.target
                == .newTask(.senator(committee: "ops", alias: "warden", senator: "senator::warden")))

        func names(_ query: String) -> [String] { CoreStore.filterMentions(candidates, query: query).map(\.name) }
        #expect(names("").first == L("sidebar.secretary"))
        #expect(names("sec") == [L("sidebar.secretary")])
        #expect(names("秘书") == [L("sidebar.secretary")])
        #expect(names("lea") == ["lead"])
        #expect(names("pay") == ["ledger"], "by committee")
        #expect(names("cod") == ["builder"], "by runtime")
        #expect(names("zzz").isEmpty)
        let architect = MentionCandidate(
            target: .newTask(.senator(committee: "senate", alias: "架构师", senator: "senator::claude-1")),
            name: "架构师", committee: "senate", role: .senator, keywords: ["senate", "claude"])
        #expect(CoreStore.filterMentions([architect], query: "架构").map(\.name) == ["架构师"])
        #expect(CoreStore.filterMentions([architect], query: "构师").map(\.name) == ["架构师"])
        #expect(CoreStore.senatorName("[senator::架构师]") == "架构师")

        // No match, no list.
        store.setDraftText("@zzz", for: .session(lead.sessionId))
        #expect(store.mentionCompletion == nil)
        _ = ledger
    }

    /// ↑/↓ pick a row (round); Tab or Return on it: the editor addresses
    /// them, `@query` leaves the text and the rest goes with it.
    @Test func acceptingAMentionSwitchesTheTargetAndStripsTheWord() throws {
        let (store, lead, _) = storeWithRoster()
        store.select(.session(lead.sessionId))
        let own = InputTarget.session(lead.sessionId)
        store.setDraft(ComposerDraft(text: "Ship @led now", selection: NSRange(location: 9, length: 0)), for: own)
        let completion = try #require(store.mentionCompletion)
        #expect(completion.token.range == NSRange(location: 5, length: 4))
        #expect(completion.candidates.map(\.name) == ["ledger"])
        #expect(store.acceptMention())
        let ledger = InputTarget.newTask(.senator(committee: "payments", alias: "ledger", senator: "senator::ledger"))
        #expect(store.inputTarget == ledger)
        #expect(store.draft(for: ledger).text == "Ship now")
        #expect(store.draft(for: ledger).selection == NSRange(location: 5, length: 0))
        #expect(store.draft(for: own).isEmpty)
        #expect(store.input.escape() == .temporary, "Esc goes back to lead, as from the menu")
        #expect(store.inputTarget == own)

        store.setDraftText("@", for: own)
        let count = try #require(store.mentionCompletion).candidates.count
        #expect(count > 2)
        #expect(store.moveMention(1))
        #expect(store.mentionCompletion?.selected == 1)
        #expect(store.moveMention(-1))
        #expect(store.moveMention(-1))
        #expect(store.mentionCompletion?.selected == count - 1, "round")
        store.setDraftText("@s", for: own)
        #expect(store.mentionCompletion?.selected == 0, "a new query starts at the top")
        // Choosing the page's own senator keeps the target, strips the word.
        store.setDraft(ComposerDraft(text: "hi @lea", selection: nil), for: own)
        #expect(store.acceptMention())
        #expect(store.inputTarget == own)
        #expect(store.draft(for: own).text == "hi ")
        #expect(!store.moveMention(1), "no list")
    }

    /// Esc closes the `@` list first, keeping the text; then the preview,
    /// then the summoned target. A new `@` opens it again.
    @Test func escapeClosesTheMentionListBeforeThePreviewAndTarget() throws {
        let (store, _, _) = storeWithRoster()
        store.select(.committee("payments"))
        store.summonSecretary()
        let secretary = InputTarget.newTask(.secretary(committee: "payments"))
        let id = store.input.addTask(.secretary(committee: "payments"), context: "payments", origin: store.place)
        store.input.togglePreview(id)
        store.setDraftText("@le", for: secretary)
        #expect(store.mentionCompletion != nil)

        #expect(store.escapeInput() == .mention)
        #expect(store.mentionCompletion == nil)
        #expect(store.draft(for: secretary).text == "@le")
        #expect(store.input.preview == .reply(id))
        store.setDraftText("@led", for: secretary)
        #expect(store.mentionCompletion == nil, "still that @")
        #expect(!store.acceptMention())

        #expect(store.escapeInput() == .preview)
        #expect(store.escapeInput() == .temporary)
        #expect(store.inputTarget == nil)

        store.summonSecretary()
        store.setDraftText("", for: secretary)
        store.setDraftText("@", for: secretary)
        #expect(store.mentionCompletion != nil, "a new @")
    }

    /// New Task starts another request to the same recipient; the tasks
    /// under way keep going.
    @Test func newTaskStartsAParallelTaskWithoutLosingOthers() async throws {
        let (store, lead, _) = storeWithSessions()
        store.input.transport = TaskTransport(post: receipt(184, committee: "payments"), read: { _ in
            SecretaryActivity(progress: "Looking", steps: [], reason: nil, reply: nil)
        })
        defer { store.input.reset() }
        store.select(.committee("payments"))
        store.summonSecretary()
        let secretary = InputTarget.newTask(.secretary(committee: "payments"))
        store.setDraftText("Which refunds wait?", for: secretary)
        store.sendInput()
        let first = try #require(store.input.tasks.first?.id)
        try await until(store) { $0.inputTarget == .task(first) }

        store.startNewTask()
        #expect(store.inputTarget == secretary)
        #expect(store.draft(for: secretary).isEmpty)
        #expect(store.input.tasks.count == 1)
        #expect(store.input.task(first)?.status.working == true, "still followed")
        store.setDraftText("And the ledger?", for: secretary)
        store.sendInput()
        #expect(store.input.tasks.count == 2)
        let second = try #require(store.input.tasks.last?.id)
        try await until(store) { $0.inputTarget == .task(second) }
        #expect(store.input.stripTasks.map(\.id) == [first, second])

        // On a senator's page: a new task to that senator.
        store.select(.session(lead.sessionId))
        store.startNewTask()
        #expect(store.inputTarget == .newTask(.senator(committee: "refund-v2", alias: "lead", senator: "senator::lead-agent")))
        #expect(store.input.escape() == .temporary)
        #expect(store.inputTarget == .session(lead.sessionId))
    }

    /// Sending clears only what was sent; a new request's editor then
    /// follows up in its thread. A failed post keeps the draft.
    @Test func sendingClearsOnlyTheSubmittedDraft() async throws {
        let (store, _, _) = storeWithSessions()
        store.select(.committee("payments"))
        store.summonSecretary()
        let target = InputTarget.newTask(.secretary(committee: "payments"))
        let key = store.draftKey(target)
        store.setDraftText("First", for: target)
        let gate = AsyncStream<Void>.makeStream()
        let id = store.input.addTask(.secretary(committee: "payments"), context: "payments", origin: store.place)
        let send = try #require(store.input.send(id, prompt: "First", from: key, submitted: "First", post: { _, _ in
            var iterator = gate.stream.makeAsyncIterator()
            _ = await iterator.next()
            return SecretaryReceipt(committee: "office", root: 60, seq: 60, recipients: [])
        }, readActivity: { _ in SecretaryActivity(progress: nil, steps: [], reason: nil, reply: "Ok") }))
        #expect(store.inputBusy(target), "Return again does not post it twice")
        store.setDraftText("First, and more", for: target)
        gate.continuation.yield()
        await send.value
        #expect(store.draft(for: target).text == "First, and more", "written while sending: kept")
        #expect(store.inputTarget == .task(id))
        #expect(store.input.task(id)?.root == 60)

        let followUp = store.draftKey(.task(id))
        store.setDraftText("Thanks", for: .task(id))
        let sent = try #require(store.input.send(id, prompt: "Thanks", from: followUp, submitted: "Thanks",
                                                 post: receipt(60), readActivity: { _ in self.reply("Sure") }))
        await sent.value
        #expect(store.draft(for: .task(id)).isEmpty)

        store.setDraftText("Again", for: .task(id))
        let failed = try #require(store.input.send(id, prompt: "Again", from: followUp, submitted: "Again", post: { _, _ in
            throw CoreError.Failed(message: "Post failed")
        }, readActivity: { _ in
            Issue.record("A failed post should never be polled")
            throw CoreError.NotStarted
        }))
        await failed.value
        #expect(store.draft(for: .task(id)).text == "Again")
        #expect(store.input.task(id)?.status == .error("Post failed"))
        #expect(store.input.task(id)?.root == 60, "the accepted root is kept")
        #expect(store.input.stripTasks.map(\.id) == [id])
    }

    @Test func tasksRunInParallelWithSeparateReplies() async throws {
        let store = store()
        let input = store.input
        let first = input.addTask(.secretary(committee: "refund-v2"), context: nil, origin: .section(.inbox))
        let second = input.addTask(.senator(committee: "payments", alias: "ledger", senator: "senator::ledger"),
                                   context: nil, origin: .section(.inbox))
        let firstReply = AsyncStream<SecretaryActivity>.makeStream()
        let secondReply = AsyncStream<SecretaryActivity>.makeStream()
        defer {
            firstReply.continuation.finish()
            secondReply.continuation.finish()
        }
        let one = try #require(input.send(first, prompt: "One", from: store.draftKey(.task(first)), submitted: "One",
                                          post: receipt(40), readActivity: reads(firstReply.stream)))
        let two = try #require(input.send(second, prompt: "Two", from: store.draftKey(.task(second)), submitted: "Two",
                                          post: receipt(41, committee: "payments"), readActivity: reads(secondReply.stream)))
        try await until(store) { $0.input.workingCount == 2 && $0.input.tasks.allSatisfy { $0.status == .waiting } }
        #expect(input.stripTasks.map(\.id) == [first, second])
        #expect(input.send(first, prompt: "Again", from: store.draftKey(.task(first)), submitted: "Again",
                           post: receipt(40), readActivity: reads(firstReply.stream)) == nil, "one follow-up in flight")

        secondReply.continuation.yield(reply("Second answer"))
        await two.value
        #expect(input.task(second)?.activity?.reply == "Second answer")
        #expect(input.task(second)?.committee == "payments")
        #expect(input.stripTasks.map(\.id) == [first, second], "created order, fixed")
        firstReply.continuation.yield(reply("First answer"))
        await one.value
        #expect(input.unreadCount == 2)
        #expect(input.workingCount == 0)
        #expect(input.task(first)?.activity?.reply == "First answer")
    }

    @Test func anAdjournedConferenceOrOfflineStateSaysWhySendingWaits() throws {
        let store = store()
        var state = online()
        state.conferences = [ConferenceSummaryView(
            id: "conf-1", topic: "Ship", convener: "[senator::alice]", state: "adjourned", stateLabel: "adjourned",
            seats: [], linkedThreadsCount: 0, round: 0, agentHopsRemaining: 0, createdAt: .now, adjournedAt: nil,
            report: nil)]
        store.handle(.state(state))
        store.select(.conference("conf-1"))
        #expect(store.inputTarget == .conference("conf-1"))
        #expect(store.inputBlockReason(.conference("conf-1")) != nil)
        store.chooseInputTarget(.newTask(store.secretaryRecipient))
        #expect(store.inputBlockReason(store.inputTarget!) == nil, "the Secretary can still be asked")
        state.online = false
        store.handle(.state(state))
        #expect(store.inputBlockReason(.newTask(.secretary(committee: nil))) != nil)
    }

    @Test func livePeekOnlyRevealsNewVisibleRows() {
        let before = groups([sessionLine("lead")])
        let after = groups([
            sessionLine("lead", status: .working),
            sessionLine("scribe"),
            sessionLine("ledger", committee: "payments"),
            sessionLine("secretary", committee: "office")
        ])
        let visible = after.filter { $0.committee != "office" }
        let arrivals = SidebarArrivals(previous: before, visible: visible)
        #expect(arrivals.committees == ["payments"])
        #expect(arrivals.sessions == ["refund-v2": ["s-scribe"], "payments": ["s-ledger"]])
        #expect(SidebarArrivals(previous: after, visible: visible).isEmpty)
    }

    @Test func deskDecisionKeepsTheActionIdOnRetry() async throws {
        let store = store()
        let item = DocketEntry(committee: "refund-v2", seq: 60, kindLabel: "Request",
                               by: "tester", body: "Preview", awaiting: "addressed", why: "",
                               agents: [], since: Date())
        store.place = .desk(item)
        let detail = try await store.deskItem(item)
        #expect(detail.item.body == "Full request")
        let id = try store.newDeskActionId()
        core.failNext = .Failed(message: "The destination is temporarily unavailable.")
        await #expect(throws: CoreError.self) {
            _ = try await store.decideDeskItem(item, itemId: detail.eventId, id: id, choice: .forward)
        }
        let receipt = try await store.decideDeskItem(item, itemId: detail.eventId, id: id, choice: .forward)
        #expect(receipt.delivered && receipt.seq == 75)
        #expect(core.calls.filter { $0 == "desk-decide refund-v2 60 desk-test-action forward" }.count == 2)
        #expect(store.place == .desk(item))
    }

    @Test func statesArriveInTheOrderTheCoreSentThem() async throws {
        let store = store()
        #expect(core.calls == ["start"])
        for n in 1...20 {
            core.push(online((0..<n).map { thread(UInt64($0), "t\($0)") }))
        }
        try await until(store) { $0.state.inbox.count == 20 }
        #expect(store.state.online)
    }

    @Test func theInboxNarrowsToAnAgentButKeepsWhatWasPutToYou() async throws {
        let store = store()
        core.push(online([
            thread(1, "for claude", for: ["claude"]),
            thread(2, "for codex", for: ["codex"]),
            thread(3, "put to alice", for: ["codex"], escalated: true),
        ], agents: [agent("claude"), agent("codex")]))
        try await until(store) { $0.state.inbox.count == 3 }
        #expect(store.inboxAgents.map(\.path) == ["claude", "codex"])
        store.agentFilter = "claude"
        #expect(store.inbox.map(\.root) == [1, 3])
        store.agentFilter = nil
        store.search = "codex"
        #expect(store.inbox.map(\.root) == [2])
        store.search = "#3"
        #expect(store.inbox.isEmpty)
        store.search = "3"
        #expect(store.inbox.map(\.root) == [3])
    }

    @Test func aFilterForAnAgentThatLeftIsDropped() async throws {
        let store = store()
        core.push(online([thread(1, "x")], agents: [agent("claude"), agent("codex")]))
        try await until(store) { $0.state.inbox.count == 1 }
        store.agentFilter = "codex"
        core.push(online([thread(1, "x")], agents: [agent("claude")]))
        try await until(store) { $0.agentFilter == nil }
    }

    @Test func anEmptyReplyNeverReachesTheCore() async throws {
        let store = store()
        let t = thread(7, "which env?")
        core.push(online([t]))
        try await until(store) { !$0.state.inbox.isEmpty }
        store.setDraftText("  \n", for: .thread(committee: t.committee, root: t.root))
        await store.sendReply(t)
        #expect(store.actionError != nil)
        #expect(!core.calls.contains { $0.hasPrefix("reply") })
    }

    @Test func aReplyIsSentAsWrittenAndItsDraftCleared() async throws {
        let store = store()
        let t = thread(7, "which env?")
        core.push(online([t]))
        try await until(store) { !$0.state.inbox.isEmpty }
        store.setDraftText("staging", for: .thread(committee: t.committee, root: t.root))
        await store.sendReply(t)
        #expect(core.calls.contains("reply refund-v2 7 staging"))
        #expect(store.draft(for: .thread(committee: t.committee, root: t.root)).text.isEmpty)
        #expect(store.actionError == nil)
    }

    @Test func aRowIsBusyWhileItsActionIsInFlight() async throws {
        let store = store()
        let t = thread(7, "which env?")
        core.push(online([t]))
        try await until(store) { !$0.state.inbox.isEmpty }
        core.holdActions = true
        store.setDraftText("staging", for: .thread(committee: t.committee, root: t.root))
        let sending = Task { await store.sendReply(t) }
        try await until(store) { $0.isBusy(t.key) }
        core.release()
        await sending.value
        #expect(!store.isBusy(t.key))
    }

    @Test func theCoresRefusalIsShownAndTheDraftKept() async throws {
        let store = store()
        let t = thread(7, "which env?")
        core.push(online([t]))
        try await until(store) { !$0.state.inbox.isEmpty }
        store.setDraftText("staging", for: .thread(committee: t.committee, root: t.root))
        core.failNext = .Failed(message: "thread 7 is archived")
        await store.sendReply(t)
        #expect(store.actionError == "thread 7 is archived")
        #expect(store.draft(for: .thread(committee: t.committee, root: t.root)).text == "staging")
    }

    @Test func draftsOutliveTheStore() async throws {
        let first = store()
        first.setDraftText("half a thought", for: .thread(committee: "refund-v2", root: 7))
        let second = store()
        #expect(second.draft(for: .thread(committee: "refund-v2", root: 7)).text == "half a thought")
    }

    @Test func aCoreThatCannotStartCanBeTriedAgain() async throws {
        var attempts = 0
        let core = self.core
        let store = CoreStore(
            makeCore: {
                attempts += 1
                if attempts == 1 { throw CoreError.Setup(message: "no home") }
                return core
            },
            defaults: defaults,
            notifications: false
        )
        #expect(store.setupError == "no home")
        store.connect()
        #expect(store.setupError == nil)
        #expect(core.calls == ["start"])
    }

    @Test func senateIsInTheDockUnlessTurnedOff() async throws {
        // Nothing stored (a new install, or one upgrading): in the Dock.
        #expect(Dock.showsInDock(defaults))
        #expect(Dock.policy(showInDock: true) == .regular)
        #expect(Dock.policy(showInDock: false) == .accessory)
        let store = store()
        #expect(store.showInDock)
        // Turned off, it is remembered, as a launch argument would say it.
        store.showInDock = false
        #expect(!Dock.showsInDock(defaults))
        defaults.set("NO", forKey: Dock.key)
        #expect(!Dock.showsInDock(defaults))
        defaults.set("YES", forKey: Dock.key)
        #expect(Dock.showsInDock(defaults))
    }

    @Test func theSidebarHeadsWithUnifiedInboxOnly() async throws {
        let store = store()
        #expect(store.sections == [.inbox])
    }

    @Test func conferencesOpenPostStartAndAdjournWithDeepLinks() async throws {
        let store = store()
        let confId = "conf-01testconference00000000"
        let summary = ConferenceSummaryView(
            id: confId, topic: "Release sync", convener: "[senator::alice]",
            state: "convening", stateLabel: "Convening",
            seats: [
                ConferenceSeatView(target: "senate::chair", committee: "senate", status: "seated",
                                   statusLabel: "Seated", participant: "[senator::bob]",
                                   delegatedBy: nil, ephemeral: false),
                ConferenceSeatView(target: "audit::chair", committee: "audit", status: "absent",
                                   statusLabel: "Absent", participant: nil,
                                   delegatedBy: nil, ephemeral: false),
            ],
            linkedThreadsCount: 0, round: 0, agentHopsRemaining: 1,
            createdAt: Date(), adjournedAt: nil, report: nil
        )
        core.conferences[confId] = ConferenceDetailView(summary: summary, events: [])
        var s = online()
        s.conferences = [summary]
        core.push(s)
        try await until(store) { $0.state.conferences.count == 1 }
        #expect(store.count(.conferences) == 1)

        // Deep link `senate://conference/<id>` routes to `.conference(id)`.
        let parsed = parseAppLink(url: "senate://conference/\(confId)")
        #expect(parsed?.route == .conference(id: confId))

        await store.loadConference(confId)
        #expect(store.conference?.summary.state == nil) // requires place == .conference(confId)
        store.select(.conference(confId))
        try await until(store) { $0.conference?.summary.id == confId }

        await store.startConference(confId)
        #expect(store.conference?.summary.state == "in_session")

        store.setDraftText("Ready to ship", for: .conference(confId))
        await store.sendConferenceMessage(confId)
        #expect(store.draft(for: .conference(confId)).isEmpty)
        #expect(store.conference?.events.last?.body == "Ready to ship")

        await store.adjournConference(confId, summary: "Shipped v2", decisions: ["Freeze API"])
        #expect(store.conference?.summary.state == "adjourned")
        #expect(store.conference?.summary.report?.summary == "Shipped v2")
    }

    @Test func commissionsCountExcludesInProgressAndOpensAuthoritativeThread() async throws {
        let store = store()
        var s = online()
        s.commissions = [
            CommissionThread(
                committee: "refund-v2", root: 12, updated: 14, title: "Blocked task",
                bucket: "blocked", bucketLabel: "Blocked", state: "suspended", stateLabel: "Suspended",
                owner: "[senator::copilot]", summaryLine: "Needs rate limit decision",
                unread: false, since: Date(), originLabel: "from ledger #4",
                phase: nil, artifacts: [], nextOwner: nil, awaitingAcceptance: false, linkedDownstream: nil
            ),
            CommissionThread(
                committee: "refund-v2", root: 15, updated: 18, title: "Completed task",
                bucket: "completed_unread", bucketLabel: "Completed", state: "active", stateLabel: "Active",
                owner: nil, summaryLine: "Shipped", unread: true, since: Date(), originLabel: nil,
                phase: nil, artifacts: [], nextOwner: nil, awaitingAcceptance: false, linkedDownstream: nil
            ),
            CommissionThread(
                committee: "ledger", root: 19, updated: 19, title: "Working task",
                bucket: "in_progress", bucketLabel: "In progress", state: "processing", stateLabel: "Processing",
                owner: nil, summaryLine: nil, unread: false, since: Date(), originLabel: nil,
                phase: "build", artifacts: [ArtifactItem(label: "commit", value: "abc1234")],
                nextOwner: nil, awaitingAcceptance: false, linkedDownstream: nil
            ),
        ]
        core.push(s)
        try await until(store) { $0.state.commissions.count == 3 }
        #expect(store.count(.commissions) == 2)
        store.openThread(committee: "refund-v2", root: 12)
        #expect(store.place == .thread("refund-v2:12"))
        await store.accept(committee: "refund-v2", root: 15)
        #expect(core.calls.contains("accept refund-v2 15"))
    }

    @Test func openingAThreadFromANotificationSelectsIt() async throws {
        let store = store()
        store.place = .section(.senates)
        await store.perform(.openThread(committee: "refund-v2", root: 7))
        #expect(store.place == .thread("refund-v2:7"))
        #expect(store.selectedThread == "refund-v2:7")
    }

    @Test func thePlaceIsAPageAThreadASessionOrACommittee() async throws {
        let store = store()
        core.push(online([thread(7, "which env?")]))
        try await until(store) { $0.state.inbox.count == 1 }
        #expect(store.place == .section(.inbox))
        store.place = .thread("refund-v2:7")
        #expect(store.selectedThread == "refund-v2:7")
        #expect(store.selectedRow?.title == "which env?")
        store.place = .committee("payments")
        #expect(store.selectedThread == nil)
        store.place = .section(.inbox)
        #expect(store.place == .section(.inbox))
    }

    @Test func aThreadNotInTheInboxOpensFromWhatIsRead() async throws {
        let store = store()
        core.threadView = ThreadView(
            committee: "refund-v2", root: 140, title: "Reviewed; fine by me.", state: nil, stateLabel: nil,
            kindLabel: "note", phase: nil, artifacts: [], nextOwner: nil, awaitingAcceptance: false, events: [])
        core.push(online())
        try await until(store) { $0.state.online }
        store.openThread(committee: "refund-v2", root: 140)
        try await until(store) { $0.selectedRow != nil }
        #expect(core.calls.contains("thread refund-v2 140"))
        #expect(store.selectedRow?.title == "Reviewed; fine by me.")
        #expect(store.selectedRow?.forPerson == false)
    }

    // MARK: The menu bar

    @Test func theMenuListsWhatWaitsWithPermissionsFirst() async throws {
        let store = store()
        var state = online([thread(7, "which env?"), thread(8, "ship it?")])
        state.sessions = [prompting("lead", waited: 60), prompting("tester", tool: "rm -rf target", waited: 300)]
        state.approvals = [approval("a1", "run: make release", command: "make release")]
        core.push(state)
        try await until(store) { $0.state.inbox.count == 2 }
        #expect(store.waitingCount == 5)
        let menu = store.waitingMenu()
        #expect(menu.total == 5)
        #expect(!menu.truncated)
        // What holds an agent first, the longest wait first; then the threads.
        #expect(menu.rows.map(\.item.id) == [
            "prompt:refund-v2::tester", "prompt:refund-v2::lead", "approval:a1",
            "thread:refund-v2:7", "thread:refund-v2:8",
        ])
        #expect(menu.rows[0].subtitle == "rm -rf target · refund-v2 · 5m")
        #expect(menu.rows[2].title == "run: make release")
        #expect(menu.rows[2].subtitle.hasPrefix("make release · "))
        #expect(menu.rows[3].title == "which env?")
        #expect(menu.rows[3].subtitle.hasPrefix("refund-v2 · "))
        if !appLanguage().hasPrefix("zh") {
            #expect(menu.header == "5 waiting on you")
        }
    }

    @Test func requestsEscalationsAndDocketItemsWaitOnYouByCommitteeButAgentsWorkIsApart() async throws {
        let store = store()
        var state = online([
            thread(1, "agents at work", committee: "infra", forPerson: false),
            thread(2, "approve the window?", committee: "payments"),
            thread(3, "publish the docs?", committee: "docs", escalated: true),
        ])
        state.docket = docket([docketEntry(40, "who signs off?\nabove 10k", committee: "payments")])
        core.push(state)
        try await until(store) { $0.state.inbox.count == 3 }
        #expect(store.agentThreads.map(\.root) == [1])
        // The agents' own work is not counted and not in the menu.
        #expect(store.waitingCount == 3)
        #expect(Set(store.waitingMenu().rows.map(\.item.id)) == [
            "thread:payments:2", "docket:payments:40", "thread:docs:3",
        ])
        // (Each committee oldest first; these were made in the same instant.)
        #expect(Set(store.waitingByCommittee.map(\.committee)) == ["payments", "docs"])
        let payments = try #require(store.waitingByCommittee.first { $0.committee == "payments" })
        let item = try #require(payments.items.first { $0.id == "docket:payments:40" })
        #expect(item.title == "who signs off?")
        #expect(item.asker == "[senator::auditor]")
        // An item for the Speaker opens on the desk, where it is forwarded
        // or refused; from the menu too. The `.item` itself is not kept.
        guard case let .docket(entry) = item.kind else {
            Issue.record("docket:payments:40 is not a docket item: \(item.kind)")
            return
        }
        store.place = .item(item.id)
        #expect(store.place == .desk(entry))
        #expect(!store.path.contains(.item(item.id)))
        // Escalated to alice: the Speaker's desk, not the inbox.
        #expect(store.deskThreads.map(\.root) == [3])
        #expect(store.inboxThreads.map(\.root) == [2])
        #expect(store.approvalsCount == 2)
    }

    @Test func inactiveAgentsAreHiddenUntilAskedFor() async throws {
        let store = store()
        core.push(online([thread(1, "x")], agents: [
            agent("claude"), agent("claude-0a1b2c3d", active: false),
            agent("codex-01a1e8ff", pending: 1, active: false),
        ]))
        try await until(store) { $0.state.inbox.count == 1 }
        // An inactive agent with something waiting stays in the filter.
        #expect(store.inboxAgents.map(\.path) == ["claude", "codex-01a1e8ff"])
        store.showInactive = true
        #expect(store.inboxAgents.count == 3)
        // The choice is remembered.
        #expect(defaults.bool(forKey: "showInactive"))
    }

    @Test func committeesComeFromTheRosterAndHideWhenNothingIsActive() async throws {
        let store = store()
        var state = online([thread(2, "approve?", committee: "payments")])
        state.senates = [senate(roster: [
            committee("docs", chair: "scribe", members: [("scribe", false)]),
            committee("payments", chair: "ledger", members: [("ledger", false)]),
            committee("infra", members: [("oncall", true)]),
        ])]
        core.push(state)
        try await until(store) { $0.state.inbox.count == 1 }
        // docs: no one active, nothing waiting; payments: something waits.
        #expect(store.roster.filter(store.isActive).map(\.committee) == ["payments", "infra"])
    }

    // MARK: Sessions

    @Test func theSidebarListsActiveSessionsByCommitteeAndMovesBetweenThem() async throws {
        let store = store()
        var state = online()
        state.groups = groups([
            sessionLine("lead", status: .needsYou),
            sessionLine("codex", status: .working),
            sessionLine("reviewer", status: .stopped, active: false),
            sessionLine("ledger", committee: "payments"),
            sessionLine("scratch", committee: nil),
        ])
        core.push(state)
        try await until(store) { !$0.state.groups.isEmpty }
        #expect(store.shownGroups.map(\.title) == ["payments", "refund-v2"])
        #expect(store.shownSessions.map(\.displayName) == ["ledger", "lead", "codex"])
        store.showInactive = true
        #expect(store.shownSessions.count == 4)
        store.showInactive = false
        // The search narrows sessions too.
        store.search = "led"
        #expect(store.shownSessions.map(\.displayName) == ["ledger"])
        store.search = ""
        // ⌘⌥↓ from elsewhere: the first; then the next; ⌘⌥↑ back.
        store.moveSession(1)
        #expect(store.place == .session("s-ledger"))
        store.moveSession(1)
        #expect(store.place == .session("s-lead"))
        store.moveSession(-1)
        #expect(store.place == .session("s-ledger"))
        // Folded committees are remembered.
        store.folded.insert("payments")
        #expect(defaults.stringArray(forKey: "foldedCommittees") == ["payments"])
    }

    @Test func aSessionPageReadsItsTailFollowsItAndLetsGo() async throws {
        let store = store()
        var state = online()
        state.groups = groups([sessionLine("lead"), sessionLine("codex")])
        core.timelines["s-lead"] = TimelinePage(
            sessionId: "s-lead", available: true, unavailable: nil,
            items: [entry(1, "plan", user: true), entry(2, "done")], hasOlder: true,
            firstSeq: 1, lastSeq: 2, working: true)
        core.push(state)
        try await until(store) { !$0.state.groups.isEmpty }
        store.place = .session("s-lead")
        try await until(store) { $0.timeline?.loading == false }
        #expect(store.timeline?.items.map(\.seq) == [1, 2])
        #expect(core.calls.contains("timeline s-lead tail"))
        #expect(core.calls.contains("watch s-lead 2"))
        // A watch update replaces an item in place and appends the new.
        core.timelineListener?.onDelta(delta: TimelineDelta(
            items: [entry(2, "done, really"), entry(3, "next")], working: false, reset: false))
        try await until(store) { $0.timeline?.items.count == 3 }
        if case let .assistant(text) = store.timeline?.items[1].body { #expect(text == "done, really") }
        #expect(store.timeline?.working == false)
        // Older pages go before.
        core.timelines["s-lead"] = TimelinePage(
            sessionId: "s-lead", available: true, unavailable: nil, items: [entry(0, "older")],
            hasOlder: false, firstSeq: 0, lastSeq: 0, working: false)
        await store.loadOlder()
        #expect(store.timeline?.items.map(\.seq) == [0, 1, 2, 3])
        #expect(store.timeline?.hasOlder == false)
        // Leaving the session lets go of its watch.
        store.place = .session("s-codex")
        #expect(core.calls.contains("unwatch s-lead"))
        #expect(store.timeline?.sessionId == "s-codex")
    }

    @Test func theSecretaryPageReadsItsTimelineFollowsItAndParksAcrossNavigation() async throws {
        let store = store()
        let sid = "01a216b1-b0ed-7db1-903e-c2bb26c6da70"
        let senator = "codex-\(sid)"
        let secretaryLine = SessionLine(
            sessionId: sid, displayName: "secretary", mention: "[senator::\(senator)]",
            committee: "office", chair: true, runtime: "codex", model: "gpt-5.4",
            dir: "/work", branch: nil, title: nil, status: .idle, statusLabel: "idle",
            working: false, unread: 0, lastActivity: .now, active: true, hosted: nil, readable: true)
        core.secretary = SecretaryView(
            committee: "office", alias: "secretary", senator: senator, state: .running, action: nil)
        core.timelines[sid] = TimelinePage(
            sessionId: sid, available: true, unavailable: nil,
            items: [
                entry(1, "check release status", user: true),
                TimelineEntry(
                    seq: 2, at: nil, truncated: false,
                    body: .senate(message: SenateLine(
                        committee: "office", seq: 17, thread: 17,
                        from: "[senator::senate]", kind: "note", kindLabel: "note",
                        text: "v0.14.1 published"))),
                entry(3, "Everything is verified."),
            ],
            hasOlder: true, firstSeq: 1, lastSeq: 3, working: false)

        // Open Secretary before the first state push and before defaultSecretary() finishes:
        // once both arrive, syncTimeline() must read and follow the running Codex secretary.
        store.select(.secretary)
        #expect(store.timeline == nil)
        var state = online()
        state.groups = groups([secretaryLine])
        core.push(state)
        try await until(store) { $0.secretary?.state == .running && $0.timeline?.loading == false }
        #expect(store.selectedSession?.sessionId == sid)
        #expect(store.timeline?.sessionId == sid)
        #expect(store.timeline?.committee == "office")
        #expect(store.timeline?.items.map(\.seq) == [1, 2, 3])
        #expect(core.calls.contains("timeline \(sid) tail"))
        #expect(core.calls.contains("watch \(sid) 3"))

        // Live deltas update the secretary conversation in place.
        core.timelineListener?.onDelta(delta: TimelineDelta(
            items: [entry(4, "follow-up reply")], working: false, reset: false))
        try await until(store) { $0.timeline?.items.count == 4 }

        // Navigating to a pushed page parks the secretary timeline; Back restores and follows it.
        store.place = .committee("office")
        #expect(store.timeline == nil)
        #expect(core.calls.contains("unwatch \(sid)"))
        #expect(store.parked[sid]?.items.map(\.seq) == [1, 2, 3, 4])
        #expect(store.back())
        #expect(store.place == .secretary)
        #expect(store.timeline?.sessionId == sid)
        #expect(store.timeline?.items.map(\.seq) == [1, 2, 3, 4])
        #expect(core.calls.contains("watch \(sid) 4"))

        // If the secretary stops, its timeline is released cleanly.
        core.secretary = SecretaryView(
            committee: "office", alias: "secretary", senator: senator, state: .stopped, action: nil)
        await store.refreshSecretary()
        #expect(store.timeline == nil)
        #expect(store.selectedSession == nil)
    }

    @Test func theComposerSaysANoteToTheSessionAndClearsItsDraft() async throws {
        let store = store()
        let lead = sessionLine("lead")
        core.push(online())
        try await until(store) { $0.state.online }
        await store.say(to: lead)
        #expect(store.actionError != nil, "nothing to say")
        store.setDraftText("Ship it.", for: .session(lead.sessionId))
        await store.say(to: lead)
        #expect(core.calls.contains("say s-lead Ship it."))
        #expect(store.draft(for: .session(lead.sessionId)).isEmpty)
    }

    @Test func anOlderDaemonsChairsStandInForTheRoster() async throws {
        let store = store()
        var state = online()
        state.senates = [senate(roster: [], chairs: [
            ChairLine(committee: "refund-v2", chair: "[senator::claude]"),
            ChairLine(committee: "infra", chair: nil),
        ])]
        core.push(state)
        try await until(store) { !$0.state.senates.isEmpty }
        #expect(store.roster.map(\.committee) == ["refund-v2", "infra"])
        #expect(store.roster[0].chairId == "claude")
        #expect(store.roster[1].chairId == nil)
    }

    @Test func theMenuShowsTheFirstEightAndSaysHowManyThereAre() async throws {
        let store = store()
        core.push(online((1...12).map { thread(UInt64($0), "t\($0)") }))
        try await until(store) { $0.state.inbox.count == 12 }
        let menu = store.waitingMenu()
        #expect(menu.rows.count == WaitingMenu.limit)
        #expect(menu.total == 12)
        #expect(menu.truncated)
    }

    @Test func theMenuIsOneLineWhenNothingWaitsOrTheDaemonIsDown() async throws {
        let store = store()
        // Before the daemon answers: offline, and nothing listed.
        #expect(store.waitingMenu().rows.isEmpty)
        #expect(store.waitingMenu().header == L("menu.offline_short"))
        core.push(online())
        try await until(store) { $0.state.online }
        #expect(store.waitingMenu().rows.isEmpty)
        #expect(store.waitingMenu().header == L("menu.clear"))
        #expect(store.waitingCount == 0)
    }

    @Test func aLongTitleOrCommandIsCutToOneShortLine() async throws {
        let store = store()
        var state = online([thread(7, String(repeating: "long ", count: 40))])
        state.approvals = [approval("a1", "run", command: "echo one\necho two")]
        core.push(state)
        try await until(store) { $0.state.inbox.count == 1 }
        let menu = store.waitingMenu()
        #expect(menu.rows[0].subtitle.hasPrefix("echo one · "))
        #expect(menu.rows[1].title.count == 64)
        #expect(menu.rows[1].title.hasSuffix("…"))
    }

    @Test func openingAMenuItemGoesToWhatItNames() async throws {
        let store = store()
        var state = online([thread(7, "which env?")])
        state.approvals = [approval("a1", "run: make release")]
        core.push(state)
        try await until(store) { $0.state.inbox.count == 1 }
        let menu = store.waitingMenu()
        store.open(menu.rows[1].item)
        #expect(store.place == .thread("refund-v2:7"))
        store.open(menu.rows[0].item)
        #expect(store.place == .section(.approvals))
        // "Show All" is home itself, whatever thread was open.
        store.showHome()
        #expect(store.place == .section(.inbox))
    }

    @Test func notificationActionsReachTheCore() async throws {
        let store = store()
        await store.perform(.reply(committee: "refund-v2", root: 7, body: "yes"))
        await store.perform(.take(committee: "refund-v2", root: 8))
        await store.perform(.approve(id: "019a:3", allow: false))
        #expect(core.calls.contains("reply refund-v2 7 yes"))
        #expect(core.calls.contains("take refund-v2 8"))
        #expect(core.calls.contains("approve 019a:3 deny"))
    }

    @Test func aPromptBannerAttachesToItsOwnSessionNotItsAliasesNextHolder() async throws {
        let store = store()
        // A prompt waits in `reviewer`; its banner carries the session's id.
        let original = prompting("reviewer")
        var state = online()
        state.sessions = [original]
        core.push(state)
        try await until(store) { $0.state.sessions.count == 1 }
        let tap = Notifier.action(
            category: "HOSTED_PROMPT", action: "ATTACH",
            info: ["session": original.sessionId], text: nil)
        #expect(tap == .attach(sessionId: "s-reviewer"))

        // While it waits, the tap opens its built-in terminal inside Senate.
        await store.perform(tap!)
        #expect(store.place == .session(original.sessionId))
        #expect(core.calls.filter { $0.hasPrefix("attach") }.isEmpty)

        // `senate session replace`: the alias passes to a new session,
        // with a prompt of its own waiting.
        var replacement = prompting("reviewer")
        replacement.sessionId = "s-reviewer-2"
        state.sessions = [replacement]
        core.push(state)
        try await until(store) { $0.state.sessions.first?.sessionId == "s-reviewer-2" }

        // The old banner does not open the replacement: Approvals, and why.
        await store.perform(tap!)
        #expect(store.place == .section(.approvals))
        #expect(store.actionError == L("error.prompt_gone"))
    }

    @Test func aPromptThatWasAnsweredNoLongerAttaches() async throws {
        let store = store()
        var session = prompting("reviewer")
        var state = online()
        session.promptTool = nil
        session.promptSince = nil
        state.sessions = [session]
        core.push(state)
        try await until(store) { $0.state.sessions.count == 1 }
        await store.perform(.attach(sessionId: session.sessionId))
        #expect(!core.calls.contains { $0.hasPrefix("attach") })
        #expect(store.place == .section(.approvals))
    }

    @Test func answeringAHostedPromptAsksTheDaemonForThatSession() async throws {
        let store = store()
        let lead = HostedSession(
            displayName: "lead", active: true, label: "refund-v2::lead", sessionId: "s-1", mention: "senator::claude",
            committee: "refund-v2", runtime: "claude", model: nil, dir: "/work",
            running: true, startedAt: nil, attached: false, typedSecsAgo: nil,
            promptTool: "cargo publish", promptSince: .now, promptAnswerable: true, paused: false, hostWarning: nil)
        await store.decide(lead, .allow)
        await store.decide(lead, .allowForSession)
        await store.decide(lead, .deny)
        #expect(core.calls.contains("approve-session refund-v2::lead allow"))
        #expect(core.calls.contains("approve-session refund-v2::lead allowForSession"))
        #expect(core.calls.contains("approve-session refund-v2::lead deny"))
        // The daemon's refusal (nothing waits, or not from here) is shown.
        core.failNext = .Failed(message: "senator::claude has no permission prompt waiting.")
        await store.decide(lead, .allow)
        #expect(store.actionError?.contains("no permission prompt waiting") == true)
        #expect(!store.isBusy("session:refund-v2::lead"))
    }

    @Test func readingTheOpenThreadKeepsOnlyTheSelectedOne() async throws {
        let store = store()
        let a = thread(1, "a"), b = thread(2, "b")
        core.push(online([a, b]))
        try await until(store) { $0.state.inbox.count == 2 }
        store.place = .thread(b.key)
        await store.loadThread(a)
        #expect(store.threadView(for: a) == nil, "a read for a thread no longer selected is dropped")
        await store.loadThread(b)
        #expect(store.threadView(for: b)?.root == 2)
    }
}

@Suite struct NotificationTests {
    @Test func aReplyWithTextRepliesAndWithoutOpensTheThread() {
        let info: [AnyHashable: Any] = ["committee": "refund-v2", "root": NSNumber(value: 7)]
        #expect(Notifier.action(category: "THREAD", action: "REPLY", info: info, text: "ok")
            == .reply(committee: "refund-v2", root: 7, body: "ok"))
        #expect(Notifier.action(category: "THREAD", action: "REPLY", info: info, text: "  ")
            == .openThread(committee: "refund-v2", root: 7))
        #expect(Notifier.action(category: "THREAD", action: "TAKE", info: info, text: nil)
            == .take(committee: "refund-v2", root: 7))
        #expect(Notifier.action(category: "THREAD", action: "com.apple.UNNotificationDefaultActionIdentifier", info: info, text: nil)
            == .openThread(committee: "refund-v2", root: 7))
        #expect(Notifier.action(category: "THREAD", action: "com.apple.UNNotificationDismissActionIdentifier", info: info, text: nil)
            == nil)
    }

    @Test func approvalsAndPromptsMapToTheirActions() {
        let approval: [AnyHashable: Any] = ["approval": "019a:3"]
        #expect(Notifier.action(category: "CODEX_APPROVAL", action: "ALLOW", info: approval, text: nil)
            == .approve(id: "019a:3", allow: true))
        #expect(Notifier.action(category: "CODEX_APPROVAL", action: "DENY", info: approval, text: nil)
            == .approve(id: "019a:3", allow: false))
        #expect(Notifier.action(category: "CODEX_APPROVAL", action: "x", info: approval, text: nil)
            == .openApprovals)
        let prompt: [AnyHashable: Any] = ["session": "s-lead"]
        #expect(Notifier.action(category: "HOSTED_PROMPT", action: "ATTACH", info: prompt, text: nil)
            == .attach(sessionId: "s-lead"))
        #expect(Notifier.action(category: "HOSTED_PROMPT", action: "x", info: prompt, text: nil)
            == .openSession(sessionId: "s-lead"))
        #expect(Notifier.action(category: "OTHER", action: "x", info: [:], text: nil) == nil)
    }
}

@Suite struct FormattingTests {
    @Test func agesAreShort() {
        let now = Date.now
        #expect(Ago.text(now.addingTimeInterval(-42), now: now) == "42s")
        #expect(Ago.text(now.addingTimeInterval(-180), now: now) == "3m")
        #expect(Ago.text(now.addingTimeInterval(-5 * 3600), now: now) == "5h")
        #expect(Ago.text(now.addingTimeInterval(-2 * 86400), now: now) == "2d")
        #expect(Ago.text(now.addingTimeInterval(60), now: now) == "0s")
    }

    @Test func everyLabelIsInBothLanguages() throws {
        // The source catalog, next to this file's directory.
        let url = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent().deletingLastPathComponent()
            .appendingPathComponent("Senate/Localizable.xcstrings")
        let catalog = try JSONSerialization.jsonObject(with: Data(contentsOf: url)) as! [String: Any]
        let strings = catalog["strings"] as! [String: [String: Any]]
        #expect(strings.count > 100)
        for (key, entry) in strings {
            let localizations = entry["localizations"] as? [String: Any] ?? [:]
            #expect(localizations["en"] != nil, "\(key) has no English")
            #expect(localizations["zh-Hans"] != nil, "\(key) has no Chinese")
        }
    }

    @Test func countsUseRealPlurals() {
        if appLanguage().hasPrefix("zh") {
            #expect(L("senates.sessions", Int64(3)) == "3 个会话")
        } else {
            #expect(L("senates.sessions", Int64(1)) == "1 session")
            #expect(L("senates.sessions", Int64(3)) == "3 sessions")
        }
    }
}

@Suite struct ConversationRowsTests {
    private func think(_ seq: UInt64, _ text: String) -> TimelineEntry {
        TimelineEntry(seq: seq, at: nil, truncated: false, body: .reasoning(text: text))
    }

    private func tool(_ seq: UInt64, _ title: String) -> TimelineEntry {
        TimelineEntry(seq: seq, at: nil, truncated: false, body: .tool(call: ToolCall(
            callId: "c\(seq)", name: "Bash", kind: "shell", status: "completed", statusLabel: "done",
            title: title, cwd: nil, output: nil, exitCode: nil, diff: nil, mcp: nil)))
    }

    @Test func reasoningGoesIntoTheCallOrReplyItLedTo() {
        let rows = ConversationRows.rows([
            entry(1, "go", user: true),
            think(2, "read the policy first"),
            tool(3, "cat policy.rs"),
            think(4, "now test"),
            think(5, "  "),                       // empty: dropped
            tool(6, "cargo test"),
            think(7, "it passes; say so"),
            entry(8, "Done."),
        ])
        #expect(rows.map(\.id) == [1, 3, 8], "no row of reasoning's own; the two calls one group")
        guard case let .tools(members) = rows[1].kind else { Issue.record("a group"); return }
        #expect(members.map(\.id) == [3, 6])
        #expect(rows[1].thinking == ["read the policy first"], "what led into the run rides on the group")
        #expect(members[0].thinking.isEmpty)
        #expect(members[1].thinking == ["now test"])
        #expect(rows[2].thinking == ["it passes; say so"])
    }

    @Test func aTodoOrSenateMessageBetweenKeepsItAPersonsMessageEndsIt() {
        let todo = TimelineEntry(seq: 3, at: nil, truncated: false, body: .todo(items: []))
        let rows = ConversationRows.rows([
            think(1, "plan"),
            entry(2, "ok?", user: true),       // ends it: "plan" is not shown
            think(4, "first step"),
            todo,                              // does not end it
            tool(5, "ls"),
            think(6, "still thinking"),        // trailing: not shown yet
        ])
        #expect(rows.map(\.id) == [2, 3, 5])
        #expect(rows[0].thinking.isEmpty)
        #expect(rows[2].thinking == ["first step"])
    }

    @Test func aRunOfCallsIsOneGroupFromTwoCallsUp() {
        let todo = TimelineEntry(seq: 5, at: nil, truncated: false, body: .todo(items: []))
        let rows = ConversationRows.rows([
            entry(1, "go", user: true),
            tool(2, "ls"),                      // alone: not wrapped
            entry(3, "Listed.", user: false),
            tool(4, "cat a"),
            todo,                               // ends the run: 4 alone
            tool(6, "cat b"),
            think(7, "and c"),
            tool(8, "cat c"),
            tool(9, "cat d"),                   // 6, 8, 9: one group
            entry(10, "next", user: true),
        ])
        #expect(rows.map(\.id) == [1, 2, 3, 4, 5, 6, 10])
        if case .tool = rows[1].kind {} else { Issue.record("a single call is not wrapped") }
        if case .tool = rows[3].kind {} else { Issue.record("a to-do ends a run") }
        guard case let .tools(members) = rows[5].kind else { Issue.record("a group"); return }
        #expect(members.map(\.id) == [6, 8, 9])
        #expect(ConversationRows.rowId(for: 7, in: rows) == 8, "reasoning: the call it led to, in its group")
        #expect(ConversationRows.rowId(for: 9, in: rows) == 9)
        #expect(ConversationRows.rowId(for: 10, in: rows) == 10)
    }

    @Test func aGroupKeepsItsIdentityAsItsRunGrows() {
        let two = ConversationRows.rows([think(1, "x"), tool(2, "a"), tool(3, "b")])
        let three = ConversationRows.rows([think(1, "x"), tool(2, "a"), tool(3, "b"), tool(4, "c")])
        #expect(two.map(\.id) == [2] && three.map(\.id) == [2])
        #expect(three[0].thinking == ["x"])
    }

    @Test func aRowKeepsItsIdentityWhenItsCallCompletes() {
        let running = ConversationRows.rows([think(1, "x"), tool(2, "make")])
        let done = ConversationRows.rows([think(1, "x"), tool(2, "make")])
        #expect(running.map(\.id) == done.map(\.id))
    }
}


/// History: read a page at a time, narrowed, searched, forgotten, and a
/// match opened where it was said.
@MainActor
@Suite struct HistoryTests {
    let core = FakeCore()

    func store() -> CoreStore {
        let suite = "senate-tests-\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suite)!
        let core = self.core
        return CoreStore(makeCore: { core }, defaults: defaults, notifications: false)
    }

    @Test func pagesNarrowsAndForgets() async throws {
        let store = store()
        let h = store.history
        await h.reload()
        #expect(h.rows.count == 12)
        #expect(h.next == nil)
        h.runtime = "codex"
        #expect(h.shown.count == 6 && h.shown.allSatisfy { $0.runtime == "codex" })
        h.runtime = nil
        h.committee = "c1"
        for _ in 0..<100 where h.rows.count == 12 || h.loading { try await Task.sleep(for: .milliseconds(5)) }
        #expect(h.rows.allSatisfy { $0.committee == "c1" } && h.rows.count == 4)
        let row = try #require(h.rows.first)
        #expect(await h.forget(row))
        #expect(!h.rows.contains { $0.sessionId == row.sessionId })
        #expect(core.calls.contains("forget \(row.sessionId)"))
        // By day, newest first.
        let days = HistoryView.days(h.rows)
        #expect(days.flatMap(\.rows).map(\.sessionId) == h.rows.map(\.sessionId))
    }

    @Test func oneFilterClearsAndTheOpenRowIsTheInspectors() async throws {
        let store = store()
        let h = store.history
        await h.reload()
        h.runtime = "codex"
        h.committee = "c1"
        #expect(HistoryView.filterHelp(committee: "c1", runtime: "codex") == "c1 · codex")
        h.clearFilters()
        #expect(h.committee == nil && h.runtime == nil)
        for _ in 0..<100 where h.rows.count < 12 || h.loading { try await Task.sleep(for: .milliseconds(5)) }
        #expect(h.selected == nil)
        let row = try #require(h.rows.first)
        store.place = .past(row.sessionId)
        #expect(h.selected?.sessionId == row.sessionId)
        #expect(PastSessionPage.subtitle(row).hasPrefix(L("history.ended")))
    }

    @Test func searchAsksAgainWhileTheDaemonIndexes() async throws {
        let store = store()
        core.indexingFor = 1
        store.history.query = "ledger"
        for _ in 0..<400 where store.history.hits.isEmpty { try await Task.sleep(for: .milliseconds(10)) }
        #expect(store.history.hits.first?.sessionId == "past-3")
        #expect(store.history.indexing == nil)
        #expect(core.calls.filter { $0 == "search ledger" }.count == 2)
    }

    @Test func anEndedMatchOpensInHistory() async throws {
        let store = store()
        await store.history.reload()
        let hit = SearchHit(sessionId: "past-3", seq: 2, kind: .reply, snippet: "x", at: nil, live: false)
        store.open(hit, query: "x")
        #expect(store.place == .past("past-3"))
        #expect(store.reveal == Reveal(sessionId: "past-3", seq: 2, query: "x"))
    }
}

extension CoreStoreTests {
    /// "Show archived" lists the archived committees, remembers itself,
    /// and Unarchive asks the core and takes the committee off the list.
    @Test func showArchivedListsAndUnarchives() async throws {
        core.archived = ["api-test", "old-docs"]
        let store = store()
        #expect(store.archived.isEmpty, "off by default: nothing read")
        store.showArchived = true
        await store.loadArchived()
        #expect(store.archived == ["api-test", "old-docs"])
        #expect(defaults.bool(forKey: "showArchived"))

        #expect(await store.unarchive("api-test"))
        #expect(core.calls.contains("unarchive:api-test"))
        #expect(store.archived == ["old-docs"])

        store.showArchived = false
        #expect(store.archived.isEmpty)
    }

    /// A refusal (not the Speaker in person) is shown as the daemon said,
    /// and the committee stays archived.
    @Test func aRefusedUnarchiveShowsItsMessage() async throws {
        core.archived = ["api-test"]
        let store = store()
        store.showArchived = true
        await store.loadArchived()
        core.failNext = .Failed(message: "Only the Speaker in person can unarchive a committee.")
        #expect(await store.unarchive("api-test") == false)
        #expect(store.actionError?.contains("Only the Speaker in person") == true)
        #expect(store.archived == ["api-test"])
    }
}

extension CoreStoreTests {
    /// ⌘↩ sends only something to send, once, online, and never while an
    /// input method is composing.
    @Test func theComposerSendsOnlyWhenItShould() {
        #expect(MessageComposer.canSend("hello", busy: false, online: true, composing: false))
        #expect(!MessageComposer.canSend("", busy: false, online: true, composing: false))
        #expect(!MessageComposer.canSend("  \n\t ", busy: false, online: true, composing: false))
        #expect(!MessageComposer.canSend("hello", busy: true, online: true, composing: false))
        #expect(!MessageComposer.canSend("hello", busy: false, online: false, composing: false))
        #expect(!MessageComposer.canSend("你好", busy: false, online: true, composing: true))
    }
}

extension CoreStoreTests {
    /// "Copy Senator Alias" shows only for an alias on a committee; "Copy
    /// Senator ID" copies the primary name the CLI takes.
    @Test func copyItemsTellAnAliasFromAName() {
        #expect(Mentions.isAlias("senate::app"))
        #expect(!Mentions.isAlias("claude-f6d10eaa"))
        #expect(!Mentions.isAlias(nil))
        #expect(!Mentions.isAlias("::app"))
        #expect(Mentions.id("[senator::claude-f6d10eaa-48f6]") == "claude-f6d10eaa-48f6")
    }
}

extension CoreStoreTests {
    /// The window's navigation: a page opened from another is pushed, Back
    /// pops it (past what no longer exists), the sidebar starts again.
    @Test func pagesArePushedAndBackPopsThem() async throws {
        let store = store()
        store.select(.section(.inbox))
        #expect(store.path.isEmpty && !store.canGoBack)

        store.place = .committee("refund-v2")
        store.openThread(committee: "refund-v2", root: 118)
        #expect(store.path == [.committee("refund-v2"), .thread("refund-v2:118")])
        #expect(store.place == .thread("refund-v2:118"))

        #expect(store.back())
        #expect(store.place == .committee("refund-v2"))
        #expect(store.path == [.committee("refund-v2")])

        // A new page after going back replaces what was ahead.
        store.place = .section(.approvals)
        #expect(store.path == [.committee("refund-v2"), .section(.approvals)])

        // A session no longer on this machine is passed over.
        store.place = .session("gone")
        store.place = .committee("docs")
        #expect(store.back())
        #expect(store.place == .section(.approvals), "past the session that is gone")

        // The system's Back sets the path: the page shown follows.
        store.path = [.committee("refund-v2")]
        #expect(store.place == .committee("refund-v2"))

        // The sidebar: a new root, nothing to go back to.
        store.select(.section(.history))
        #expect(store.path.isEmpty && store.root == .section(.history) && store.place == .section(.history))
        #expect(!store.back())
    }
}

extension CoreStoreTests {
    /// A note sent from a session's composer shows at once, until the
    /// session's own card for it (same committee and seq) arrives; a
    /// failed send leaves no row and keeps the draft.
    @Test func aSentNoteShowsUntilTheSessionCarriesIt() async throws {
        let store = store()
        let session = sessionLine("claude")

        store.setDraftText("Ship it.", for: .session("s-claude"))
        await store.say(to: session)
        #expect(store.draft(for: .session("s-claude")).isEmpty)
        #expect(store.unconfirmed("s-claude", in: []).map(\.seq) == [300])

        // The session's conversation carries it: no longer pending.
        let card = TimelineEntry(seq: 9, at: nil, truncated: false, body: .senate(message: SenateLine(
            committee: "refund-v2", seq: 300, thread: 300, from: "[senator::alice]", kind: "note",
            kindLabel: "note", text: "Ship it.")))
        #expect(store.unconfirmed("s-claude", in: [card]).isEmpty)
        try await until(store) { $0.sentNotes["s-claude"] == nil }

        // Not delivered: still shown, and after a while as queued.
        store.setDraftText("Later.", for: .session("s-claude"))
        core.nextSent = SentNote(committee: "refund-v2", seq: 301)
        await store.say(to: session)
        let left = store.unconfirmed("s-claude", in: [card])
        #expect(left.map(\.seq) == [301])
        #expect(left[0].queued(now: Date().addingTimeInterval(60)))
        #expect(!left[0].queued(now: Date()))

        // Refused: no row, the draft stays.
        store.setDraftText("No.", for: .session("s-claude"))
        core.failNext = .Failed(message: "The session is not hosted here.")
        await store.say(to: session)
        #expect(store.draft(for: .session("s-claude")).text == "No.")
        #expect(store.unconfirmed("s-claude", in: [card]).map(\.seq) == [301])
    }
}

extension CoreStoreTests {
    /// The note names each staged file on a line of its own, quoted the
    /// shell's way when it has spaces; image paths are read back from it.
    @Test func aNoteCarriesItsFilesPaths() {
        let body = Attachment.noteBody("Look at these.", paths: ["/h/drops/a.png", "/h/drops/my shot.png", "/h/drops/it's.txt"])
        #expect(body == "Look at these.\n\n/h/drops/a.png\n'/h/drops/my shot.png'\n'/h/drops/it'\\''s.txt'")
        #expect(Attachment.noteBody("", paths: ["/h/drops/a.png"]) == "/h/drops/a.png")
        #expect(Attachment.imagePaths(in: body) == ["/h/drops/a.png", "/h/drops/my shot.png"])
        #expect(MessageComposer.canSend("", busy: false, online: true, composing: false, attachments: 1))
    }

    /// Sending with attachments stages each, in order, then says the note
    /// with their paths; a refusal keeps the text and the attachments.
    @Test func attachmentsAreStagedThenNamedInTheNote() async throws {
        let store = store()
        let session = sessionLine("claude")
        let a = Attachment(name: "shot.png", data: Data([1, 2, 3]), thumbnail: nil)
        let b = Attachment(name: "log.txt", data: Data([4]), thumbnail: nil)

        // Refused while staging: nothing said, everything kept.
        store.setDraftText("See attached.", for: .session("s-claude"))
        var staged = store.draft(for: .session("s-claude"))
        staged.attachments = [a, b]
        store.setDraft(staged, for: .session("s-claude"))
        core.failNext = .Failed(message: "attachments are limited to 20 MiB")
        await store.say(to: session)
        #expect(store.actionError?.contains("20 MiB") == true)
        #expect(store.draft(for: .session("s-claude")).text == "See attached.")
        #expect(store.draft(for: .session("s-claude")).attachments.count == 2)
        #expect(!core.calls.contains { $0.hasPrefix("say ") })

        await store.say(to: session)
        let calls = core.calls.filter { $0.hasPrefix("drop ") || $0.hasPrefix("say ") }
        #expect(calls.suffix(3) == [
            "drop s-claude shot.png 3", "drop s-claude log.txt 1",
            "say s-claude See attached.\n\n/tmp/senate-fake/drops/fixture/shot.png\n/tmp/senate-fake/drops/fixture/log.txt",
        ])
        #expect(store.draft(for: .session("s-claude")).isEmpty)
    }
}

extension CoreStoreTests {
    /// A tiny PNG of the given size.
    private func png(_ w: Int, _ h: Int) -> Data {
        let image = NSImage(size: NSSize(width: w, height: h))
        image.lockFocus()
        NSColor.systemOrange.setFill()
        NSRect(x: 0, y: 0, width: w, height: h).fill()
        image.unlockFocus()
        let rep = NSBitmapImageRep(data: image.tiffRepresentation!)!
        return rep.representation(using: .png, properties: [:])!
    }

    /// Thumbnails read only a session's drop, in the daemon's exact layout
    /// `<home>/hosts/<host>/drops/<drop>/<file>`; one level off is refused.
    @Test func thumbnailsReadOnlyASessionsDrops() throws {
        let home = FileManager.default.temporaryDirectory.appendingPathComponent("senate-thumbs-\(UUID().uuidString)")
        let drop = home.appendingPathComponent("hosts/01HOST/drops/01DROP")
        try FileManager.default.createDirectory(at: drop, withIntermediateDirectories: true)
        let file = drop.appendingPathComponent("Screenshot 2026-11-24.png")
        try png(800, 500).write(to: file)
        #expect(Thumbnails.drop(file.path, home: home.path) != nil)
        #expect(Thumbnails.url(for: file.path, home: home.path)?.hasPrefix("senate-app://thumb/") == true)

        // One level shallower (drops/<file>) and one deeper: refused.
        let shallow = home.appendingPathComponent("hosts/01HOST/drops/flat.png")
        try png(10, 10).write(to: shallow)
        #expect(Thumbnails.drop(shallow.path, home: home.path) == nil)
        let deep = drop.appendingPathComponent("more")
        try FileManager.default.createDirectory(at: deep, withIntermediateDirectories: true)
        try png(10, 10).write(to: deep.appendingPathComponent("x.png"))
        #expect(Thumbnails.drop(deep.appendingPathComponent("x.png").path, home: home.path) == nil)
        // Outside the Senate home, or a symlink out of it: refused.
        let outside = home.appendingPathComponent("elsewhere.png")
        try png(10, 10).write(to: outside)
        let link = drop.appendingPathComponent("link.png")
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: outside)
        #expect(Thumbnails.drop(link.path, home: home.path) == nil)
        #expect(Thumbnails.drop(outside.path, home: home.path) == nil)
        // A directory where the file would be: refused.
        let dir = drop.appendingPathComponent("folder.png")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        #expect(Thumbnails.drop(dir.path, home: home.path) == nil)
    }

    /// Only small pictures are kept, and only so many.
    @Test func thumbnailsAreSmallAndBounded() throws {
        let big = png(3000, 1000)
        let source = try #require(CGImageSourceCreateWithData(big as CFData, nil))
        let small = try #require(Thumbnails.small(source))
        let props = CGImageSourceCopyPropertiesAtIndex(CGImageSourceCreateWithData(small as CFData, nil)!, 0, nil)
            as? [CFString: Any]
        #expect((props?[kCGImagePropertyPixelWidth] as? Int).map { $0 <= Thumbnails.maxPixels } == true)
        let tiny = png(4, 4)
        for i in 0..<(Thumbnails.capacity + 20) {
            Thumbnails.remember(path: "/bounded/\(i).png", data: tiny)
        }
        #expect(Thumbnails.count <= Thumbnails.capacity)
        #expect(Thumbnails.url(for: "/bounded/0.png", home: nil) == nil, "the oldest went")
        #expect(Thumbnails.url(for: "/bounded/\(Thumbnails.capacity + 19).png", home: nil) != nil)
    }
}

extension CoreStoreTests {
    private func committeeThread(_ committee: String, _ root: UInt64, last: UInt64, state: String = "processing",
                        other: String? = nil, waits: String? = nil) -> CommitteeThread {
        CommitteeThread(committee: committee, root: root, title: "Thread \(root)", kind: "question",
                        opener: "senator::codex", addressees: ["senator::lead"], owner: nil, state: state,
                        waitsOn: waits, escalatedTo: nil, takeover: nil, lastSeq: last, lastAt: Date(),
                        lastAuthor: nil, messageCount: nil, otherCommittee: other)
    }

    /// The sidebar's threads: newest first, each committee its own (its
    /// side of a crossing), archived ones only with Show inactive, news since the
    /// thread was last opened, kept live from activity.
    @Test func committeeThreadsAreListedAndFollowed() async throws {
        let store = store()
        core.committeeThreadRows = [
            committeeThread("refund-v2", 10, last: 12),
            committeeThread("refund-v2", 20, last: 25, other: "payments"),
            committeeThread("payments", 77, last: 26, other: "refund-v2"),
            committeeThread("refund-v2", 30, last: 31, state: "archived"),
        ]
        await store.threads.start(committees: ["refund-v2", "payments"], archived: false)
        #expect(store.threads.threads("refund-v2").map(\.root) == [20, 10])
        #expect(store.threads.threads("payments").map(\.root) == [77], "each committee lists its side of a crossing")
        #expect(store.threads.threads("refund-v2").allSatisfy { !store.threads.unread($0) }, "what was there is not news")
        #expect(core.calls.contains("watch-activity"))
        let refundRevision = try #require(store.threads.revisions["refund-v2"])
        let paymentsRevision = try #require(store.threads.revisions["payments"])

        // Something is said in thread 10: read again, and it is news.
        core.committeeThreadRows[0] = committeeThread("refund-v2", 10, last: 40)
        core.pushActivity(ActivityBatch(events: [ActivityEntry(
            committee: "refund-v2", seq: 40, at: Date(), kind: "answer", from: "senator::lead",
            to: ["senator::codex"], onBehalfOf: nil, thread: 10, line: "done", state: nil)], cursors: [:], reset: false))
        try await until(store) { $0.threads.threads("refund-v2").first?.root == 10 }
        #expect(store.threads.revisions["refund-v2"] == refundRevision + 1)
        #expect(store.threads.revisions["payments"] == paymentsRevision)
        let ten = try #require(store.threads.threads("refund-v2").first)
        #expect(store.threads.unread(ten))

        // Opened: seen.
        store.openThread(committee: "refund-v2", root: 10)
        #expect(!store.threads.unread(ten))

        // Show inactive: archived ones too.
        await store.threads.start(committees: ["refund-v2"], archived: true)
        #expect(store.threads.threads("refund-v2").map(\.root) == [10, 30, 20])
        store.threads.stop()
    }
}

extension CoreStoreTests {
    /// An item awaiting an answer is answered as the Speaker, or closed;
    /// what can be done comes from the daemon, and an item nobody here
    /// can act on says whom it waits on.
    @Test func aDeskItemIsAnsweredOrClosedAsTheSpeaker() async throws {
        let store = store()
        let question = DocketEntry(committee: "commons-demo", seq: 63, kindLabel: "Question", by: "tester",
                                   body: "Which env?", awaiting: "addressed", why: "", agents: [], since: Date())
        let detail = try await store.deskItem(question)
        #expect(detail.actions == [.answer, .close])
        let answered = try await store.decideDeskItem(question, itemId: detail.eventId, id: "a1",
                                                      choice: .answer(body: "staging"))
        #expect(answered.kind == .answered && answered.seq == 77)
        let closed = try await store.decideDeskItem(question, itemId: detail.eventId, id: "c1",
                                                    choice: .close(reason: "stale"))
        #expect(closed.kind == .closed && closed.seq == 78)
        #expect(core.calls.contains("desk-decide commons-demo 63 a1 answer"))
        #expect(core.calls.contains("desk-decide commons-demo 63 c1 close"))

        let away = DocketEntry(committee: "refund-v2", seq: 62, kindLabel: "Request", by: "tester",
                               body: "x", awaiting: "away", why: "", agents: [], since: Date())
        let held = try await store.deskItem(away)
        #expect(held.actions.isEmpty && held.waitsOn != nil)
    }
}

extension CoreStoreTests {
    /// The heatmap has every day of the year, Monday first, days without
    /// activity at zero; its colour has four steps; numbers read as time.
    @Test func statsHeatmapAndNumbers() {
        let today = DateComponents(calendar: Calendar(identifier: .gregorian), year: 2026, month: 11, day: 24).date!
        let day = { (d: String, secs: UInt64) in
            StatsDay(date: d, sessions: 1, sessionsStarted: 1, activeSecs: secs, prompts: 1, agentTurns: 1,
                     toolCalls: 1, commands: 0, edits: 0, mcpCalls: 0, messages: 0, threadsOpened: 0,
                     threadsClosed: 0, threadsTaken: 0, threadsAnswered: 0, approvalsDecided: 0)
        }
        let cells = Heatmap.cells([day("2026-11-24", 3600), day("2026-11-20", 600)], through: today)
        #expect(cells.count == 365)
        #expect(cells.last?.id == "2026-11-24" && cells.last?.secs == 3600)
        #expect(cells.first(where: { $0.id == "2026-11-20" })?.secs == 600)
        #expect(cells.filter { $0.secs > 0 }.count == 2)
        // 24 November 2026 is a Tuesday: the second row.
        #expect(cells.last?.weekday == 1)
        #expect(Heatmap.level(3600, 3600) == 1 && Heatmap.level(600, 3600) == 0.3 && Heatmap.level(0, 0) == 0)
        #expect(StatsRange.day(today, minus: 6) == "2026-11-18")
        #expect(Headline.duration(2340) == "39m" && Headline.duration(7260) == "2h 1m")
    }
}

extension CoreStoreTests {
    /// A desk item's page is titled by what it is.
    @Test func aDeskItemIsTitledByWhatItIs() async throws {
        let store = store()
        let question = DocketEntry(committee: "refund-v2", seq: 63, kindLabel: "question", by: "tester",
                                   body: "Which quarter?", awaiting: "addressed", why: "", agents: [], since: Date())
        #expect(DeskEntryDetail.title(question) == "Question to the Speaker · refund-v2 #63")
        let request = DocketEntry(committee: "refund-v2", seq: 60, kindLabel: "request", by: "tester",
                                  body: "Pass it on", awaiting: "addressed", why: "", agents: [], since: Date())
        let detail = try await store.deskItem(request)
        #expect(DeskEntryDetail.title(request, detail) == "Request for ledger in payments · refund-v2 #60")
    }
}

extension CoreStoreTests {
    /// The sidebar catches up with the store's committees a step at a time:
    /// at most one committee gains rows a step (new sessions, a new
    /// committee, opening), everything else at once; it gets there.
    @Test func theSidebarAddsRowsUnderOneCommitteeAtATime() {
        let empty = groups([]) + ["docs", "infra", "payments"].map {
            SessionGroup(committee: $0, title: $0, waiting: 0, status: nil, active: true, sessions: [])
        }
        let full = groups([sessionLine("scribe", committee: "docs"), sessionLine("deploy", committee: "infra"),
                           sessionLine("ledger", committee: "payments"), sessionLine("loose", committee: nil)])
        let all = Set(full.map(\.id))

        // The committees arrive empty: all at once, open.
        var (shown, opened) = SidebarStaging.step(shown: [], opened: [], target: empty, wantOpen: Set(empty.map(\.id)))
        #expect(shown.count == 3 && opened.count == 3)

        // Then their sessions: one committee gains its rows a step.
        var steps = 0
        while shown != full || opened != all, steps < 10 {
            let before = shown
            (shown, opened) = SidebarStaging.step(shown: shown, opened: opened, target: full, wantOpen: all)
            let gained = shown.filter { g in
                let had = before.first { $0.id == g.id }.map { Set($0.sessions.map(\.sessionId)) } ?? []
                return !Set(g.sessions.map(\.sessionId)).isSubset(of: had)
            }
            #expect(gained.count <= 1, "step \(steps): \(gained.map(\.id))")
            steps += 1
        }
        #expect(shown == full && opened == all)
        #expect(steps == 4, "three committees gain sessions, one is new")

        // Closing is at once; opening everything again, one a step.
        (shown, opened) = SidebarStaging.step(shown: shown, opened: opened, target: full, wantOpen: [])
        #expect(opened.isEmpty)
        (shown, opened) = SidebarStaging.step(shown: shown, opened: opened, target: full, wantOpen: all)
        #expect(opened.count == 1)
    }
}

extension CoreStoreTests {
    @Test func secretaryCommitteeIsHiddenAndShortNamesStripPrefix() async throws {
        let store = store()
        var state = online()
        state.groups = groups([
            sessionLine("office::secretary", committee: "office"),
            sessionLine("commons::main", committee: "commons"),
            sessionLine("scratch", committee: nil),
        ])
        core.push(state)
        try await until(store) { $0.state.groups.count == 3 }

        #expect(store.secretaryCommittee == "office")
        #expect(store.sidebarGroups.map(\.committee) == ["commons"])
        #expect(store.sidebarSessions.map { $0.shortDisplayName(in: $0.committee) } == ["main"])

        // ⌘⌥↓ moves only across visible sidebar sessions, skipping the hidden secretary committee.
        store.moveSidebarSession(1)
        #expect(store.place == .session("s-commons::main"))

        // ⌘3 focuses and unfolds the active/first visible committee.
        store.folded = ["commons"]
        store.place = .section(.inbox)
        store.focusCommittees()
        #expect(store.place == .committee("commons"))
        #expect(!store.folded.contains("commons"))
        #expect(store.committeeFocusRequests == 1)
    }

    @Test func activeConferencesAppearInSidebarAndRespectInactiveAndSearch() async throws {
        let store = store()
        let activeConf = ConferenceSummaryView(
            id: "conf-active", topic: "Release readiness", convener: "[senator::alice]",
            state: "in_session", stateLabel: "In Session", seats: [],
            linkedThreadsCount: 0, round: 1, agentHopsRemaining: 1,
            createdAt: Date(), adjournedAt: nil, report: nil
        )
        let adjournedConf = ConferenceSummaryView(
            id: "conf-old", topic: "Old sync", convener: "[senator::alice]",
            state: "adjourned", stateLabel: "Adjourned", seats: [],
            linkedThreadsCount: 0, round: 2, agentHopsRemaining: 0,
            createdAt: Date(), adjournedAt: Date(), report: nil
        )
        var state = online()
        state.conferences = [activeConf, adjournedConf]
        core.push(state)
        try await until(store) { $0.state.conferences.count == 2 }

        #expect(store.sidebarConferences.map(\.id) == ["conf-active"])
        store.showInactive = true
        #expect(store.sidebarConferences.map(\.id) == ["conf-active", "conf-old"])
        store.search = "Release"
        #expect(store.sidebarConferences.map(\.id) == ["conf-active"])
    }

    @Test func conferenceDelegatesUseReadableSenatorIdentityAndLeaveCommitteesWhileActive() async throws {
        let store = store()
        var delegate = sessionLine("codex-delegate-id", committee: "senate", status: .working)
        delegate.displayName = "wrong-name-for-matching"
        var unreadable = sessionLine("agy-delegate-id", committee: "commons", status: .needsYou)
        unreadable.readable = false
        let regular = sessionLine("main", committee: "commons")
        let seats = [
            ConferenceSeatView(target: "senate::chair", committee: "senate", status: "delegate",
                               statusLabel: "Ephemeral Delegate", participant: delegate.mention,
                               delegatedBy: "[senator::chair]", ephemeral: true, signoffStatus: "approve"),
            ConferenceSeatView(target: "commons::chair", committee: "commons", status: "delegate",
                               statusLabel: "Ephemeral Delegate", participant: unreadable.mention,
                               delegatedBy: "[senator::chair]", ephemeral: true, signoffStatus: "concern"),
            ConferenceSeatView(target: "ops::chair", committee: "ops", status: "pending",
                               statusLabel: "Pending", participant: nil, delegatedBy: nil, ephemeral: false),
            ConferenceSeatView(target: "review::chair", committee: "review", status: "delegate",
                               statusLabel: "Delegate", participant: regular.mention,
                               delegatedBy: "[senator::chair]", ephemeral: false),
        ]
        var state = online()
        state.groups = groups([delegate, unreadable, regular])
        state.conferences = [ConferenceSummaryView(
            id: "conf-active", topic: "Release readiness", convener: "[senator::alice]",
            state: "convening", stateLabel: "Convening", seats: seats, linkedThreadsCount: 0,
            round: 0, agentHopsRemaining: 1, createdAt: Date(), adjournedAt: nil, report: nil
        )]
        core.push(state)
        try await until(store) { $0.state.conferences.first?.state == "convening" }

        #expect(store.sidebarConferences.first?.seatedCount == 3)
        #expect(store.conferenceDelegateSession(for: seats[0])?.sessionId == delegate.sessionId)
        #expect(store.conferenceDelegateSession(for: seats[1]) == nil)
        #expect(store.conferenceDelegateSession(for: seats[2]) == nil)
        #expect(store.conferenceDelegateSession(for: seats[3])?.sessionId == regular.sessionId)
        #expect(store.sidebarSessions.map(\.sessionId) == [regular.sessionId])
        #expect(store.sidebarGroups.first { $0.committee == "commons" }?.status == .idle)
        #expect(store.session(delegate.sessionId) == delegate)

        store.search = "wrong-name"
        #expect(store.sidebarConferences.isEmpty)
        #expect(store.sidebarSessions.isEmpty)
        store.search = ""
        store.select(.conference("conf-active"))
        store.place = .session(delegate.sessionId)
        #expect(store.selectedSession == delegate)
        #expect(store.back())
        #expect(store.place == .conference("conf-active"))

        state.conferences[0].state = "adjourned"
        core.push(state)
        try await until(store) { $0.state.conferences.first?.state == "adjourned" }

        #expect(store.sidebarConferences.isEmpty)
        #expect(store.sidebarSessions.map(\.sessionId).contains(delegate.sessionId))
        store.showInactive = true
        #expect(store.sidebarConferences.map(\.id) == ["conf-active"])
    }

    @Test func inboxCommitteeFilterCombinesWithTabsAndSearchIncludingGates() async throws {
        let store = store()
        var state = online([thread(10, "Git rollout", committee: "payments")])
        state.sessions = [prompting("lead", tool: "git commit")]
        state.approvals = [approval("a1", "git status"), approval("unscoped", "git diff")]
        state.approvals[1].thread = "unregistered"
        state.codex = [CodexThreadInfo(
            thread: state.approvals[0].thread, agent: "codex", committee: "payments",
            state: "live", stateLabel: "Live", cwd: "/work", branch: nil, lastSeen: .now, approvals: 1
        )]
        core.push(state)
        try await until(store) { $0.state.inboxFeed.counts.all == 4 }

        func ids(_ filter: InboxFilter, _ committee: String?) -> [String] {
            store.inboxFeed.items(matching: filter, committee: committee, codex: store.state.codex).map(\.id)
        }

        #expect(store.state.inboxFeed.committees(codex: store.state.codex) == ["payments", "refund-v2"])
        #expect(ids(.all, "payments") == ["approval:a1", "thread:payments:10"])
        #expect(ids(.needsMe, "refund-v2") == ["prompt:s-lead"])
        #expect(ids(.gates, "payments") == ["approval:a1"])
        #expect(ids(.gates, nil).contains("approval:unscoped"))
        #expect(ids(.sent, "payments").isEmpty)

        store.search = "  git status  "
        #expect(ids(.all, "payments") == ["approval:a1"])
        #expect(ids(.gates, "refund-v2").isEmpty)
        #expect(store.state.inboxFeed.committees(codex: store.state.codex) == ["payments", "refund-v2"])
    }

    @Test func mergedInboxDeduplicatesWaitingAndCommissionsAndSupportsQuickActions() async throws {
        let store = store()
        var state = online([
            thread(10, "Approve rollout?", committee: "payments"),
            thread(11, "Escalate to Speaker", committee: "payments", escalated: true),
            thread(12, "Agent working", committee: "payments", forPerson: false),
        ])
        state.sessions = [prompting("lead", waited: 30)]
        state.approvals = [approval("a1", "run: git status", command: "git status")]
        var forwarded = docketEntry(41, "Forward rollout", committee: "payments")
        forwarded.rootSeq = 10
        state.docket = docket([docketEntry(40, "Who signs?", committee: "payments"), forwarded])
        state.commissions = [
            CommissionThread(
                committee: "payments", root: 10, updated: 10, title: "Approve rollout?",
                bucket: "pending_acceptance", bucketLabel: "Pending acceptance",
                state: "active", stateLabel: "Active", owner: nil, summaryLine: "Ready",
                unread: true, since: Date(), originLabel: nil, phase: nil, artifacts: [],
                nextOwner: nil, awaitingAcceptance: true, linkedDownstream: nil
            ),
            CommissionThread(
                committee: "refund-v2", root: 25, updated: 28, title: "Completed report",
                bucket: "completed_unread", bucketLabel: "Completed",
                state: "active", stateLabel: "Active", owner: nil, summaryLine: "All green",
                unread: true, since: Date(), originLabel: nil, phase: nil, artifacts: [],
                nextOwner: nil, awaitingAcceptance: false, linkedDownstream: nil
            ),
        ]
        core.push(state)
        try await until(store) { $0.state.commissions.count == 2 }

        let feed = store.inboxFeed
        #expect(feed.counts == InboxCounts(all: 7, needsMe: 6, sent: 2, gates: 2))
        #expect(store.count(.inbox) == 6)
        #expect(Set(feed.items.map(\.id)).count == feed.items.count)

        let sent = filterInboxItems(feed: feed, filter: .sent)
        #expect(Set(sent.map(\.id)) == ["thread:payments:10", "thread:refund-v2:25"])
        let merged = try #require(sent.first { $0.id == "thread:payments:10" })
        guard case let .thread(thread) = merged.payload else {
            Issue.record("Expected a unified thread")
            return
        }
        #expect(thread.needsMe && thread.initiatedByMe && thread.awaitingAcceptance)
        #expect(thread.needsAuthorization && thread.rootSeq == 10 && thread.docket?.seq == 41)
        #expect(filterInboxItems(feed: feed, filter: .needsMe).contains(merged))
        #expect(filterInboxItems(feed: feed, filter: .gates).map(\.id) == ["prompt:s-lead", "approval:a1"])

        // Quick Done / Archive actions call core markRead and close.
        let doneOk = await store.markRead(committee: "refund-v2", root: 25, seen: 28)
        #expect(doneOk)
        #expect(core.calls.contains("read refund-v2 25 28"))

        let closeOk = await store.close(committee: "payments", root: 10)
        #expect(closeOk)
        #expect(core.calls.contains("close payments 10"))
    }
}
