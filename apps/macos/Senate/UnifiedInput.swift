import AppKit
import SenateCore
import SwiftUI

// The window's one editor, as three independent values (plus one preview):
//
// - Page presence (`CoreStore.inputPresence`): from the page alone.
//   Conversation pages keep the bar; browse pages and a terminal-only
//   session collapse it to nothing until ⌘J (or the View menu) summons it.
// - The editor (`InputBar.override`, `InputBar.drafts`): whom it addresses
//   and what is written to each, by `DraftKey`.
// - The tasks (`InputBar.tasks`): each tracked request's thread, progress,
//   unread reply and error, whether or not the bar shows.
// - At most one expanded preview (`InputBar.preview`) above the tasks.
// - The Secretary's app control (`SecretaryActions.swift`): one pending
//   confirmation (`InputBar.proposal`) and one short receipt
//   (`InputBar.receipt`), in the same slot as the preview.
// - The `@` completion (`CoreStore.mentionCompletion`): from the draft's
//   text and cursor; its pick and Esc dismissal in `InputBar`.

/// Whom a tracked task (a request whose thread is followed) is addressed to.
enum TaskRecipient: Hashable {
    case secretary(committee: String?)
    case senator(committee: String, alias: String, senator: String)

    /// With the committee it concerns: `Secretary · payments`, `lead · payments`.
    var title: String {
        switch self {
        case let .secretary(committee):
            committee.map { L("secretary.overlay.context", $0) } ?? L("sidebar.secretary")
        case let .senator(committee, alias, _):
            "\(alias) · \(committee)"
        }
    }

    /// The name alone, for a capsule or the target menu's label.
    var name: String {
        switch self {
        case .secretary: L("sidebar.secretary")
        case let .senator(_, alias, _): alias
        }
    }

    var committee: String? {
        switch self {
        case let .secretary(committee): committee
        case let .senator(committee, _, _): committee
        }
    }

    var isSecretary: Bool {
        if case .secretary = self { return true }
        return false
    }
}

/// What the page is about, frozen into a Secretary request when it is made.
struct SecretaryContext {
    let committee: String
    let detail: String
}

/// Where the one editor sends.
enum InputTarget: Hashable {
    /// A senator's session: a note, with attachments (`say(to:)`).
    case session(String)
    /// The Secretary before it runs here: the first message starts it.
    case secretaryIntro
    /// A reply in a thread, as the person.
    case thread(committee: String, root: UInt64)
    /// Speaking in a conference room.
    case conference(String)
    /// A new tracked request, to the Secretary or a senator.
    case newTask(TaskRecipient)
    /// A follow-up in a tracked task's own thread.
    case task(UUID)

    /// A target that is the Secretary, however it is reached.
    var isSecretaryRequest: Bool {
        switch self {
        case .secretaryIntro: true
        case let .newTask(recipient): recipient.isSecretary
        default: false
        }
    }
}

/// Where a draft lives: the Senate, the page it belongs to, the real target
/// and the thread it continues. A page's own target (a session, a thread, a
/// conference) belongs to that page; a new request to the page it is written
/// on, so ⌘J on Inbox and ⌘J on a committee keep separate drafts; a task's
/// follow-up to the page the task started from, so it reads the same from
/// anywhere.
struct DraftKey: Hashable {
    let senate: String
    let source: CoreStore.Place
    let target: InputTarget
    /// The thread the text continues, when it is a thread reply. A task's
    /// follow-up is keyed by the task itself: its root may not be known yet.
    let root: UInt64?
}

/// What is written to one target: the text, where the cursor was, and the
/// files to send with it (for targets that take them).
struct ComposerDraft: Equatable {
    var text = ""
    var selection: NSRange?
    var attachments: [Attachment] = []

    var isEmpty: Bool { text.isEmpty && attachments.isEmpty }
}

/// Whether the page shows the editor.
enum InputPresence: Equatable {
    /// Nothing at the bottom but the task capsules, if any.
    case collapsed
    /// A conversation page: always there, not focused on entry.
    case persistent
    /// Called up in place on a page that has none, or for another target
    /// than the page's: Esc goes back.
    case summoned
}

/// The one expanded preview above the task capsules.
enum InputPreview: Equatable {
    /// A task's reply, read-only, above its capsule.
    case reply(UUID)
}

/// What the slot above the task capsules shows: a reply the person opened,
/// else a change waiting for their confirmation, else a short receipt.
enum InputSlot: Equatable {
    case reply(UUID)
    case proposal(SecretaryProposal)
    case receipt(ActionReceipt)
}

/// What one Esc undid, innermost first.
enum InputEscape: Equatable {
    case preview
    /// A pending confirmation, cancelled: nothing was done.
    case proposal
    /// The temporary target: the previous one is back, and so should the
    /// keyboard be where it was.
    case temporary
    /// The `@` completion list, closed; the text is as it was.
    case mention
    case none
}

/// What a target is, as its icon says in the target menu and the `@` list.
enum InputRole: Equatable {
    case secretary, chair, senator, conference, thread

    var symbol: String {
        switch self {
        case .secretary: "sparkles"
        case .chair: "crown"
        case .senator: "terminal"
        case .conference: "person.3"
        case .thread: "number"
        }
    }

    var tint: Color {
        switch self {
        case .secretary: Theme.primary
        case .chair: Theme.attention
        default: .secondary
        }
    }
}

/// Someone the editor can address: a row of the target menu and of the `@`
/// list.
struct MentionCandidate: Identifiable, Equatable {
    let target: InputTarget
    let name: String
    let committee: String?
    let role: InputRole
    /// Matched by prefix as well as the name: the committee, the runtime,
    /// the Secretary's aliases.
    let keywords: [String]

    var id: InputTarget { target }
}

/// `@query` in the editor: from an `@` at the start or after whitespace to
/// the end of that word, in UTF-16 (`NSRange`, as the text view counts).
struct MentionToken: Equatable {
    let range: NSRange
    /// What was typed between the `@` and the cursor.
    let query: String
}

/// The `@` list as shown: the token it completes, its rows, the one picked.
struct MentionCompletion: Equatable {
    let token: MentionToken
    let candidates: [MentionCandidate]
    let selected: Int
}

/// Where an `@` completion sits: the draft and the `@`'s offset.
struct MentionAnchor: Equatable {
    let key: DraftKey
    let location: Int
}

struct InputTask: Identifiable {
    enum Status: Equatable {
        case idle, sending, waiting, replied, error(String)

        var working: Bool { self == .sending || self == .waiting }
        var failed: Bool {
            if case .error = self { return true }
            return false
        }
    }

    let id = UUID()
    let recipient: TaskRecipient
    /// The page it concerned when it was made; Secretary requests carry it.
    let context: String?
    /// The page it was started from.
    let origin: CoreStore.Place
    /// The source frozen when it was submitted (Secretary requests): what
    /// it is about, whatever page is shown when it runs.
    var request: SecretaryRequestContext?
    var receipt: SecretaryReceipt?
    var root: UInt64? { receipt?.root }
    var committee: String? { receipt?.committee }
    var prompt: String?
    var activity: SecretaryActivity?
    var status: Status = .idle
    var unread = false
    /// Taken off the capsule row by the person; still followed. A new reply
    /// or error brings it back.
    var hidden = false

    /// Waiting on the person (an escalation, no reply yet).
    var needsDecision: Bool { activity?.reason != nil && activity?.reply == nil }
}

/// How a task's message is posted and its thread read back: the core's
/// Secretary / senator request paths; the tests' own.
struct TaskTransport {
    var post: (InputTask, String) async throws -> SecretaryReceipt
    var read: (SecretaryReceipt) async throws -> SecretaryActivity
}

/// The window's editor and the tasks it started. Owned by CoreStore, so
/// navigating or collapsing leaves every task running.
@Observable
final class InputBar {
    static let livePeekKey = "secretaryLivePeek"
    /// Thread replies' drafts outlive the app.
    static let persistedKey = "threadDrafts"

    struct Temporary: Equatable {
        /// The target before it, for Esc.
        let restore: InputTarget?
    }

    private(set) var drafts: [DraftKey: ComposerDraft] = [:]
    /// A target chosen over the page's own (⌘J, the target menu, Continue
    /// thread); nil is the page's.
    private(set) var override: InputTarget?
    private(set) var temporary: Temporary?
    private(set) var preview: InputPreview?
    /// A change the Secretary proposed, waiting for the person: one at a
    /// time, until confirmed or cancelled. A routine receipt never takes
    /// its place.
    private(set) var proposal: SecretaryProposal?
    /// The last app-control result, one line; it fades.
    private(set) var receipt: ActionReceipt?
    /// Proposals confirmed or cancelled: a second confirmation of one does
    /// nothing.
    @ObservationIgnored private var spent: Set<UUID> = []
    /// Bumped to move the keyboard into the editor.
    private(set) var focusRequests = 0
    /// The session whose page shows its terminal alone: a browse page for
    /// the bar.
    var terminalSession: String?
    private(set) var tasks: [InputTask] = []
    /// Drafts being posted: Return again does not post them twice.
    private(set) var posting: Set<DraftKey> = []
    private var lastSecretaryActivity: ContinuousClock.Instant?
    @ObservationIgnored private var requests: [UUID: Task<Void, Never>] = [:]
    @ObservationIgnored private let defaults: UserDefaults?
    /// Set by tests: posts instead of the core.
    @ObservationIgnored var transport: TaskTransport?
    /// The `@` row picked with ↑/↓, for the query it was picked in.
    private(set) var mentionPick: (anchor: MentionAnchor, query: String, index: Int)?
    /// An `@` list closed with Esc: it stays closed while that `@` stands.
    private(set) var mentionDismissed: MentionAnchor?

    init(defaults: UserDefaults? = nil) {
        self.defaults = defaults
        for (key, text) in defaults?.dictionary(forKey: Self.persistedKey) as? [String: String] ?? [:] {
            guard let bar = key.firstIndex(of: "|"), let colon = key.lastIndex(of: ":"), bar < colon,
                  let root = UInt64(key[key.index(after: colon)...]) else { continue }
            let committee = String(key[key.index(after: bar)..<colon])
            let draftKey = DraftKey(senate: String(key[..<bar]), source: .thread("\(committee):\(root)"),
                                    target: .thread(committee: committee, root: root), root: root)
            drafts[draftKey] = ComposerDraft(text: text)
        }
    }

    // MARK: Drafts

    func draft(_ key: DraftKey) -> ComposerDraft { drafts[key] ?? ComposerDraft() }

    func setDraft(_ draft: ComposerDraft, for key: DraftKey) {
        let old = drafts[key]
        guard old != draft else { return }
        drafts[key] = draft.isEmpty ? nil : draft
        if case .thread = key.target, old?.text != draft.text { persist() }
        // The `@` that was dismissed is gone: a new one opens the list again.
        if let dismissed = mentionDismissed, dismissed.key == key {
            let text = draft.text as NSString
            if dismissed.location >= text.length || text.character(at: dismissed.location) != 0x40 {
                mentionDismissed = nil
            }
        }
    }

    func pickMention(_ anchor: MentionAnchor, query: String, index: Int) {
        mentionPick = (anchor, query, index)
    }

    func dismissMention(_ anchor: MentionAnchor) {
        mentionDismissed = anchor
        mentionPick = nil
    }

    func clearMention() {
        mentionPick = nil
        mentionDismissed = nil
    }

    /// After a send: clear what was sent and keep what was written since.
    func clearSent(_ key: DraftKey, text: String, attachments: [Attachment] = []) {
        guard var draft = drafts[key] else { return }
        if draft.text == text {
            draft.text = ""
            draft.selection = nil
        }
        let sent = Set(attachments.map(\.id))
        draft.attachments.removeAll { sent.contains($0.id) }
        setDraft(draft, for: key)
    }

    private func persist() {
        guard let defaults else { return }
        var out: [String: String] = [:]
        for (key, draft) in drafts {
            if case let .thread(committee, root) = key.target, !draft.text.isEmpty {
                out["\(key.senate)|\(committee):\(root)"] = draft.text
            }
        }
        defaults.set(out, forKey: Self.persistedKey)
    }

    // MARK: The editor's target

    /// Address `target` for now (nil: the page's own again). The first
    /// change remembers what was there, for Esc.
    func choose(_ target: InputTarget?) {
        guard let target else {
            override = nil
            temporary = nil
            return
        }
        guard target != override else { return }
        if temporary == nil { temporary = Temporary(restore: override) }
        override = target
    }

    func requestFocus() { focusRequests += 1 }

    /// Another page: its own target and presence; drafts and tasks stay,
    /// and so does a pending confirmation (it carries its own source).
    func pageChanged() {
        override = nil
        temporary = nil
        preview = nil
        receipt = nil
        clearMention()
    }

    /// The slot above the capsules: an opened reply, else the pending
    /// confirmation, else the receipt.
    var slot: InputSlot? {
        if case let .reply(id) = preview { return .reply(id) }
        if let proposal { return .proposal(proposal) }
        return receipt.map(InputSlot.receipt)
    }

    /// Esc, innermost first: the preview, a pending confirmation (cancelled),
    /// then the temporary target. A receipt fades on its own; what it did
    /// is undone with its Undo / Back, not Esc.
    @discardableResult
    func escape() -> InputEscape {
        if preview != nil {
            preview = nil
            return .preview
        }
        if let proposal, !proposal.confirmed {
            cancel(proposal.id)
            return .proposal
        }
        if let temporary {
            override = temporary.restore
            self.temporary = nil
            return .temporary
        }
        return .none
    }

    // MARK: Tasks

    func task(_ id: UUID) -> InputTask? { tasks.first { $0.id == id } }

    var workingCount: Int { tasks.count { $0.status.working } }
    var unreadCount: Int { tasks.count { $0.unread } }
    var hasAttention: Bool { workingCount > 0 || unreadCount > 0 }

    /// The capsules above the editor, in the order the tasks were made:
    /// what is under way, unread, failed or waiting on the person, and
    /// what is previewed or being continued. Hidden ones stay out.
    var stripTasks: [InputTask] {
        tasks.filter { task in
            !task.hidden && (task.status.working || task.unread || task.status.failed || task.needsDecision
                             || preview == .reply(task.id) || override == .task(task.id))
        }
    }

    /// Tasks off the row (hidden, or done and read): the task menu's.
    var shelvedTasks: [InputTask] {
        let shown = Set(stripTasks.map(\.id))
        return tasks.filter { !shown.contains($0.id) }
    }

    var recentlyActive: Bool {
        tasks.contains { $0.recipient.isSecretary && $0.status.working }
            || lastSecretaryActivity.map { $0.duration(to: .now) <= .seconds(15) } == true
    }

    @discardableResult
    func addTask(_ recipient: TaskRecipient, context: String?, origin: CoreStore.Place,
                 request: SecretaryRequestContext? = nil) -> UUID {
        let task = InputTask(recipient: recipient, context: context, origin: origin, request: request)
        tasks.append(task)
        return task.id
    }

    /// Open a task's reply above its capsule (again: close it). Shown is
    /// read: the reply is marked read only here or when it arrives while
    /// shown.
    func togglePreview(_ id: UUID) {
        if preview == .reply(id) {
            preview = nil
            return
        }
        guard let index = tasks.firstIndex(where: { $0.id == id }) else { return }
        preview = .reply(id)
        tasks[index].hidden = false
        tasks[index].unread = false
    }

    func closePreview() { preview = nil }

    /// Off the row, still followed.
    func hide(_ id: UUID) {
        updateTask(id) { $0.hidden = true }
        if preview == .reply(id) { preview = nil }
    }

    func reset() {
        for request in requests.values { request.cancel() }
        requests.removeAll()
        tasks.removeAll()
        posting.removeAll()
        override = nil
        temporary = nil
        preview = nil
        proposal = nil
        receipt = nil
        lastSecretaryActivity = nil
        clearMention()
    }

    // MARK: Receipts and confirmations

    /// Show a receipt. It never displaces a pending confirmation: it waits
    /// behind it, and shows once that is handled.
    func show(_ receipt: ActionReceipt) {
        self.receipt = receipt
    }

    /// Fade the receipt, if it is still this one.
    func dismissReceipt(_ id: UUID) {
        if receipt?.id == id { receipt = nil }
    }

    /// Put a change to the person. A newer proposal replaces an older one
    /// that was not confirmed: the older is spent, never run.
    func propose(_ proposal: SecretaryProposal) {
        if let old = self.proposal, !old.confirmed { spent.insert(old.id) }
        self.proposal = proposal
        preview = nil
    }

    /// Confirm: the proposal is spent at once (its button disabled) and
    /// returned for running, once. Nil when it is not the pending one or
    /// was already confirmed or cancelled.
    func consume(_ id: UUID) -> SecretaryProposal? {
        guard var proposal, proposal.id == id, !proposal.confirmed, !spent.contains(id) else { return nil }
        spent.insert(id)
        proposal.confirmed = true
        self.proposal = proposal
        return proposal
    }

    /// Cancel (or Esc): the proposal goes; nothing was done.
    func cancel(_ id: UUID) {
        guard let proposal, proposal.id == id, !proposal.confirmed else { return }
        spent.insert(id)
        self.proposal = nil
    }

    /// A confirmed proposal has run (or was found stale): its result
    /// replaces it.
    func finish(_ id: UUID, with receipt: ActionReceipt?) {
        if proposal?.id == id { proposal = nil }
        if let receipt { self.receipt = receipt }
    }

    /// Post `prompt` in a task's thread (its first message starts one),
    /// then follow the thread until a reply. `key` is the draft it came
    /// from: cleared once posted, kept when posting fails. A new request's
    /// editor then continues the task's thread.
    @discardableResult
    func send(
        _ id: UUID,
        prompt: String,
        from key: DraftKey,
        submitted: String,
        attachments: [Attachment] = [],
        post: @escaping (InputTask, String) async throws -> SecretaryReceipt,
        readActivity: @escaping (SecretaryReceipt) async throws -> SecretaryActivity
    ) -> Task<Void, Never>? {
        guard let task = tasks.first(where: { $0.id == id }), !task.status.working,
              !posting.contains(key), !prompt.isEmpty else { return nil }
        updateTask(id) {
            $0.prompt = prompt
            $0.activity = nil
            $0.status = .sending
            $0.unread = false
            $0.hidden = false
        }
        posting.insert(key)
        recordActivity(task.recipient)
        let request = Task { [weak self] in
            defer { self?.requests[id] = nil }
            do {
                try Task.checkCancellation()
                let receipt: SecretaryReceipt
                do {
                    receipt = try await post(task, prompt)
                } catch {
                    self?.posting.remove(key)
                    throw error
                }
                try Task.checkCancellation()
                self?.posted(id, receipt: receipt, from: key, submitted: submitted, attachments: attachments)
                let deadline = ContinuousClock.now.advanced(by: .seconds(900))
                while !Task.isCancelled, self != nil, ContinuousClock.now < deadline {
                    let next = try await readActivity(receipt)
                    try Task.checkCancellation()
                    self?.receive(next, id: id)
                    if next.reply != nil { return }
                    try await Task.sleep(for: .seconds(1))
                }
                try Task.checkCancellation()
                self?.fail(id, L("secretary.overlay.timeout"))
            } catch {
                guard !Task.isCancelled else { return }
                self?.fail(id, describe(error))
            }
        }
        requests[id] = request
        return request
    }

    private func posted(_ id: UUID, receipt: SecretaryReceipt, from key: DraftKey, submitted: String,
                        attachments: [Attachment]) {
        posting.remove(key)
        updateTask(id) {
            $0.receipt = receipt
            $0.status = .waiting
        }
        clearSent(key, text: submitted, attachments: attachments)
        // A new request's editor now follows up in its thread.
        if case .newTask = key.target, override == key.target { override = .task(id) }
    }

    private func fail(_ id: UUID, _ message: String) {
        updateTask(id) {
            $0.status = .error(message)
            $0.hidden = false
        }
        if let task = task(id) { recordActivity(task.recipient) }
    }

    private func receive(_ activity: SecretaryActivity, id: UUID) {
        guard let index = tasks.firstIndex(where: { $0.id == id }),
              tasks[index].activity != activity else { return }
        var task = tasks[index]
        task.activity = activity
        if activity.reply != nil {
            task.status = .replied
            task.unread = preview != .reply(id)
            task.hidden = false
        } else if activity.reason != nil {
            task.hidden = false
        }
        tasks[index] = task
        recordActivity(task.recipient)
    }

    private func updateTask(_ id: UUID, _ update: (inout InputTask) -> Void) {
        guard let index = tasks.firstIndex(where: { $0.id == id }) else { return }
        update(&tasks[index])
    }

    private func recordActivity(_ recipient: TaskRecipient) {
        if recipient.isSecretary { lastSecretaryActivity = .now }
    }
}

extension CoreStore {
    /// The Senate the drafts belong to.
    var senateScope: String {
        let senate = state.senates.first(where: \.primary) ?? state.senates.first
        return senate.map(\.key).flatMap { $0.isEmpty ? nil : $0 } ?? "local"
    }

    // MARK: Recipients for new tasks

    var secretaryContext: SecretaryContext? {
        switch place {
        case let .session(id):
            guard let session = session(id), let committee = session.committee, !committee.isEmpty else { return nil }
            return SecretaryContext(committee: committee, detail: "\(committee) · \(session.shortDisplayName)")
        case let .thread(key):
            guard let (committee, root) = Self.threadKey(key) else { return nil }
            return SecretaryContext(committee: committee, detail: "\(committee) #\(root)")
        case let .committee(name), let .threads(name):
            return name.isEmpty ? nil : SecretaryContext(committee: name, detail: name)
        case let .desk(item):
            return SecretaryContext(committee: item.committee, detail: "\(item.committee) #\(item.seq)")
        default:
            return nil
        }
    }

    /// The senator of the session shown, when it can be addressed directly.
    var senatorRecipient: TaskRecipient? {
        guard case let .session(id) = place else { return nil }
        return senatorRecipient(session: id)
    }

    /// A session's senator, when it can be addressed directly (not the
    /// Secretary's own session).
    func senatorRecipient(session id: String) -> TaskRecipient? {
        guard secretarySession?.sessionId != id, let session = session(id) else { return nil }
        return Self.senatorRecipient(session)
    }

    static func senatorRecipient(_ session: SessionLine) -> TaskRecipient? {
        guard let committee = session.committee, !committee.isEmpty,
              session.mention.hasPrefix("[senator::"), session.mention.hasSuffix("]") else { return nil }
        return .senator(committee: committee, alias: session.shortDisplayName,
                        senator: String(session.mention.dropFirst().dropLast()))
    }

    /// The Secretary, about the page shown.
    var secretaryRecipient: TaskRecipient {
        .secretary(committee: secretaryContext?.committee)
    }

    /// The target menu's New task…: the Secretary about this page, the
    /// page's senator, the Secretary about nothing in particular.
    var taskRecipients: [TaskRecipient] {
        var recipients = [secretaryRecipient]
        if let senator = senatorRecipient { recipients.append(senator) }
        if secretaryContext != nil { recipients.append(.secretary(committee: nil)) }
        return recipients
    }

    nonisolated static func threadKey(_ key: String) -> (String, UInt64)? {
        guard let colon = key.lastIndex(of: ":"), colon != key.startIndex,
              let root = UInt64(key[key.index(after: colon)...]) else { return nil }
        return (String(key[..<colon]), root)
    }

    // MARK: Presence and target

    /// The page's own target: whom its editor addresses until something
    /// else is chosen. Nil on browse pages.
    var pageTarget: InputTarget? {
        switch place {
        case let .session(id):
            guard session(id)?.committee != nil else { return nil }
            return .session(id)
        case .secretary:
            if secretary?.state == .running, let line = secretarySession, !secretaryStarting {
                return .session(line.sessionId)
            }
            return .secretaryIntro
        case let .thread(key):
            guard let (committee, root) = Self.threadKey(key) else { return nil }
            return .thread(committee: committee, root: root)
        case let .conference(id):
            return .conference(id)
        default:
            return nil
        }
    }

    var inputPresence: InputPresence {
        if let target = pageTarget, input.terminalSession.map({ target != .session($0) }) ?? true {
            return .persistent
        }
        return input.temporary != nil ? .summoned : .collapsed
    }

    /// Whom the editor addresses; nil while it is collapsed.
    var inputTarget: InputTarget? {
        inputPresence == .collapsed ? nil : input.override ?? pageTarget
    }

    func draftKey(_ target: InputTarget) -> DraftKey {
        let senate = senateScope
        switch target {
        case let .session(id):
            return DraftKey(senate: senate, source: .session(id), target: target, root: nil)
        case .secretaryIntro:
            return DraftKey(senate: senate, source: .secretary, target: target, root: nil)
        case let .thread(committee, root):
            return DraftKey(senate: senate, source: .thread("\(committee):\(root)"), target: target, root: root)
        case let .conference(id):
            return DraftKey(senate: senate, source: .conference(id), target: target, root: nil)
        case .newTask:
            return DraftKey(senate: senate, source: place, target: target, root: nil)
        case let .task(id):
            return DraftKey(senate: senate, source: input.task(id)?.origin ?? place, target: target, root: nil)
        }
    }

    func draft(for target: InputTarget) -> ComposerDraft { input.draft(draftKey(target)) }

    func setDraft(_ draft: ComposerDraft, for target: InputTarget) {
        input.setDraft(draft, for: draftKey(target))
    }

    /// Set a target's text, keeping its attachments.
    func setDraftText(_ text: String, for target: InputTarget) {
        var draft = draft(for: target)
        draft.text = text
        setDraft(draft, for: target)
    }

    /// Why the editor cannot send to `target` now (a sentence for its
    /// tooltip), or nil. Writing stays possible.
    func inputBlockReason(_ target: InputTarget) -> String? {
        if !state.online { return LFallback("input.offline", "Offline: your draft is kept until Senate is back.") }
        switch target {
        case let .conference(id):
            let state = conference.flatMap { $0.summary.id == id ? $0.summary.state : nil }
                ?? self.state.conferences.first { $0.id == id }?.state
            if state == "adjourned" { return LFallback("input.adjourned", "Conference adjourned") }
            if state != nil, state != "in_session" {
                return LFallback("input.conference_closed", "The conference is not in session.")
            }
        case .secretaryIntro:
            if secretary?.state == .stopped { return L("secretary.stopped") }
            if secretary?.state == .elsewhere { return L("secretary.elsewhere") }
        case let .session(id):
            if session(id) == nil { return L("session.gone") }
        default:
            break
        }
        return nil
    }

    func inputBusy(_ target: InputTarget) -> Bool {
        if input.posting.contains(draftKey(target)) { return true }
        switch target {
        case let .session(id): return isBusy("say:\(id)")
        case .secretaryIntro: return secretaryStarting || secretarySession.map { isBusy("say:\($0.sessionId)") } ?? false
        case let .thread(committee, root): return isBusy("\(committee):\(root)")
        case let .conference(id): return isBusy("conf:\(id)")
        case .newTask: return attachmentSession(target).map { isBusy("say:\($0)") } ?? false
        case let .task(id):
            return input.task(id)?.status.working ?? false
                || attachmentSession(target).map { isBusy("say:\($0)") } ?? false
        }
    }

    // MARK: Labels

    /// The target menu's label: `lead`, `Secretary`, `#184`, `lead · #191`.
    func inputTitle(_ target: InputTarget) -> String {
        switch target {
        case let .session(id):
            if let line = secretarySession, line.sessionId == id { return L("sidebar.secretary") }
            return session(id)?.shortDisplayName ?? id
        case .secretaryIntro:
            return L("sidebar.secretary")
        case let .thread(_, root):
            return "#\(root)"
        case let .conference(id):
            return state.conferences.first { $0.id == id }?.topic ?? L("tab.conferences")
        case let .newTask(recipient):
            return recipient.name
        case let .task(id):
            guard let task = input.task(id) else { return L("sidebar.secretary") }
            return task.root.map { "\(task.recipient.name) · #\($0)" } ?? task.recipient.name
        }
    }

    /// The menu's full line for a target: with its committee and thread.
    func inputDetail(_ target: InputTarget) -> String {
        switch target {
        case let .session(id):
            guard let line = session(id) else { return inputTitle(target) }
            return line.committee.map { "\(line.shortDisplayName) · \($0)" } ?? line.shortDisplayName
        case let .thread(committee, root):
            return "\(committee) · #\(root)"
        case let .newTask(recipient):
            return recipient.title
        case let .task(id):
            guard let task = input.task(id) else { return inputTitle(target) }
            let committee = task.committee ?? task.recipient.committee
            return [task.recipient.name, committee, task.root.map { "#\($0)" }].compactMap { $0 }.joined(separator: " · ")
        default:
            return inputTitle(target)
        }
    }

    func inputShowsSparkle(_ target: InputTarget) -> Bool {
        switch target {
        case .secretaryIntro: return true
        case let .newTask(recipient): return recipient.isSecretary
        case let .task(id): return input.task(id)?.recipient.isSecretary ?? false
        case let .session(id): return secretarySession?.sessionId == id
        default: return false
        }
    }

    func inputPlaceholder(_ target: InputTarget) -> String {
        if let reason = inputBlockReason(target), state.online { return reason }
        switch target {
        case let .session(id):
            if secretarySession?.sessionId == id { return L("secretary.placeholder") }
            if let s = session(id), s.isA2A {
                // What is said to an A2A seat starts a thread with it.
                return L("a2a.new_thread_placeholder", s.shortDisplayName)
            }
            return L("session.say_placeholder", session(id)?.shortDisplayName ?? id)
        case .secretaryIntro:
            return L("secretary.placeholder")
        case .thread:
            return L("inbox.reply_placeholder")
        case .conference:
            return L("conference.reply_placeholder")
        case let .newTask(recipient):
            switch recipient {
            case let .secretary(committee?):
                return LFallback("input.ask_secretary_about", "Ask Secretary about %@…", committee)
            case .secretary:
                return LFallback("input.ask_secretary", "Ask Secretary…")
            case let .senator(_, alias, _):
                return L("session.say_placeholder", alias)
            }
        case let .task(id):
            let root = input.task(id)?.root.map { "#\($0)" } ?? ""
            return LFallback("input.follow_up", "Follow up %@…", root)
        }
    }

    /// The editor's VoiceOver name (the UI tests find a session's by it).
    func inputLabel(_ target: InputTarget) -> String {
        switch target {
        case .session: L("session.say")
        case .thread, .conference: L("inbox.reply")
        case .secretaryIntro: L("secretary.ask")
        case let .newTask(recipient): recipient.isSecretary ? L("secretary.ask") : L("session.say")
        case .task: L("inbox.reply")
        }
    }

    /// A line above the text, only when it says what is not otherwise seen:
    /// where a continued task came from, or that a first message starts
    /// the Secretary.
    func inputCaption(_ target: InputTarget) -> String? {
        if let session = attachmentSession(target), let progress = drops[session] { return progress.caption }
        switch target {
        case .secretaryIntro:
            return secretarySession == nil ? L("secretary.footnote", state.person ?? "?") : nil
        case let .task(id):
            guard let task = input.task(id), task.origin != place else { return nil }
            let from = [task.context ?? task.recipient.committee, task.root.map { "#\($0)" }]
                .compactMap { $0 }.joined(separator: " / ")
            return from.isEmpty ? nil : LFallback("input.from", "From %@", from)
        default:
            return nil
        }
    }

    /// Whether `target` takes files: a session's own composer (running,
    /// paused or stopped), and a request or a task's follow-up to a senator
    /// (or the Secretary) whose session is known, where they are staged.
    func inputTakesAttachments(_ target: InputTarget) -> Bool {
        if case .session = target { return true }
        return attachmentSession(target) != nil
    }

    /// The session a target's files are staged in: the session itself, or
    /// the one a request's recipient runs in (`sessionId(for:)`).
    func attachmentSession(_ target: InputTarget) -> String? {
        switch target {
        case let .session(id): id
        case let .newTask(recipient): sessionId(for: recipient)
        case let .task(id): input.task(id).flatMap { sessionId(for: $0.recipient) }
        case .secretaryIntro, .thread, .conference: nil
        }
    }

    /// The session a task's recipient runs in, when there is one listed: a
    /// senator's by its mention on its committee, the Secretary's own.
    func sessionId(for recipient: TaskRecipient) -> String? {
        switch recipient {
        case .secretary:
            return secretarySession?.sessionId
        case let .senator(committee, _, senator):
            let mention = "[\(senator)]"
            return state.groups.lazy.flatMap(\.sessions)
                .first { $0.mention == mention && $0.committee == committee }?.sessionId
        }
    }

    // MARK: Actions

    /// ⌘J (and the View menu): the Secretary, about this page, in the
    /// editor, focused. Again on the same target keeps what is written. On
    /// the Secretary's own page, its editor.
    func summonSecretary(text: String? = nil) {
        quickJumpShown = false
        let target: InputTarget
        if place == .secretary, let own = pageTarget {
            input.choose(nil)
            target = own
        } else {
            target = .newTask(secretaryRecipient)
            input.choose(target)
        }
        if let text, !text.isEmpty {
            let current = draft(for: target).text
            setDraftText(current.isEmpty ? text : current + "\n" + text, for: target)
        }
        input.requestFocus()
    }

    /// The target menu: a target, or the page's own (nil).
    func chooseInputTarget(_ target: InputTarget?) {
        if target == nil || (target == pageTarget && inputPresence == .persistent) {
            input.choose(nil)
        } else {
            input.choose(target)
        }
        input.requestFocus()
    }

    /// Continue thread: the editor follows up in the task's thread; the
    /// preview closes.
    func continueTask(_ id: UUID) {
        input.closePreview()
        input.choose(.task(id))
        input.requestFocus()
    }

    /// ⌥⌘1…9: the preview of the n-th capsule (or menu item past them).
    func previewTask(at index: Int) {
        let tasks = input.stripTasks + input.shelvedTasks
        guard tasks.indices.contains(index) else { return }
        input.togglePreview(tasks[index].id)
    }

    /// Open a task's thread.
    func openTaskThread(_ id: UUID) {
        guard let task = input.task(id), let committee = task.committee, let root = task.root else { return }
        input.closePreview()
        openThread(committee: committee, root: root)
    }

    // MARK: Roles

    /// What a target is: the Secretary, a committee's chair, a senator, a
    /// conference room or a thread.
    func inputRole(_ target: InputTarget) -> InputRole {
        switch target {
        case .secretaryIntro:
            return .secretary
        case let .session(id):
            if secretarySession?.sessionId == id { return .secretary }
            guard let line = session(id) else { return .senator }
            if line.chair { return .chair }
            guard let recipient = Self.senatorRecipient(line) else { return .senator }
            return inputRole(recipient)
        case .thread:
            return .thread
        case .conference:
            return .conference
        case let .newTask(recipient):
            return inputRole(recipient)
        case let .task(id):
            return input.task(id).map { inputRole($0.recipient) } ?? .secretary
        }
    }

    func inputRole(_ recipient: TaskRecipient) -> InputRole {
        switch recipient {
        case .secretary:
            return .secretary
        case let .senator(committee, _, senator):
            return isChair(senator, of: committee) ? .chair : .senator
        }
    }

    /// Whether `senator` (`senator::name`, bracketed or not) chairs
    /// `committee`, by the roster or a session here that says so.
    func isChair(_ senator: String, of committee: String) -> Bool {
        let name = Self.senatorName(senator)
        if roster.contains(where: { $0.committee == committee && $0.chairId.map(Self.senatorName) == name }) {
            return true
        }
        return state.groups.flatMap(\.sessions).contains {
            $0.chair && $0.committee == committee && Self.senatorName($0.mention) == name
        }
    }

    /// A senator id's name: `[senator::lead]`, `senator::lead`, `lead` and
    /// `other-senate/senator::lead` are all `lead`.
    nonisolated static func senatorName(_ id: String) -> String {
        var id = Substring(id)
        if id.hasPrefix("["), id.hasSuffix("]") { id = id.dropFirst().dropLast() }
        if let range = id.range(of: "senator::", options: .backwards) { id = id[range.upperBound...] }
        return String(id)
    }

    // MARK: Whom the editor can address

    /// The Secretary first, then the live chairs and senators: the page's
    /// committee first, chairs before members. A session shown on its own
    /// page is that page's target; anyone else is a new task to them.
    var mentionCandidates: [MentionCandidate] {
        let secretaryTarget = place == .secretary ? pageTarget ?? .newTask(secretaryRecipient)
            : .newTask(secretaryRecipient)
        let secretaryName = L("sidebar.secretary")
        var out = [MentionCandidate(
            target: secretaryTarget, name: secretaryName, committee: secretaryRecipient.committee, role: .secretary,
            keywords: ["secretary", "sec", "秘书", secretaryName])]

        var people: [MentionCandidate] = []
        var seen: Set<String> = []
        for line in state.groups.flatMap(\.sessions) where line.active && line.sessionId != secretarySession?.sessionId {
            guard case let .senator(committee, alias, senator)? = Self.senatorRecipient(line) else { continue }
            guard seen.insert("\(committee)/\(Self.senatorName(senator))").inserted else { continue }
            let target: InputTarget = pageTarget == .session(line.sessionId) ? .session(line.sessionId)
                : .newTask(.senator(committee: committee, alias: alias, senator: senator))
            let chair = line.chair || isChair(senator, of: committee)
            people.append(MentionCandidate(target: target, name: alias, committee: committee,
                                           role: chair ? .chair : .senator, keywords: [committee, line.runtime]))
        }
        // Live chairs and members elsewhere, by the roster.
        for entry in roster {
            var seats: [(id: String, name: String, runtime: String?, chair: Bool)] = []
            if entry.chairLive, let chair = entry.chairId {
                let name = entry.chairDisplayName ?? Self.senatorName(chair)
                seats.append((chair, name, entry.members.first { Self.senatorName($0.senatorId) == Self.senatorName(chair) }?.runtime, true))
            }
            for member in entry.members where member.active {
                seats.append((member.senatorId, member.displayName, member.runtime, false))
            }
            for seat in seats {
                let name = Self.senatorName(seat.id)
                guard !name.isEmpty, seen.insert("\(entry.committee)/\(name)").inserted else { continue }
                let senator = Self.senatorName(seat.id) == seat.id ? "senator::\(seat.id)" : seat.id
                people.append(MentionCandidate(
                    target: .newTask(.senator(committee: entry.committee, alias: seat.name, senator: senator)),
                    name: seat.name, committee: entry.committee, role: seat.chair ? .chair : .senator,
                    keywords: [entry.committee, seat.runtime ?? ""]))
            }
        }
        let here = secretaryContext?.committee
        people.sort { a, b in
            if (a.committee == here) != (b.committee == here) { return a.committee == here }
            if a.committee != b.committee { return (a.committee ?? "") < (b.committee ?? "") }
            if (a.role == .chair) != (b.role == .chair) { return a.role == .chair }
            return a.name.localizedStandardCompare(b.name) == .orderedAscending
        }
        out += people
        return out
    }

    /// The `@` word the cursor is in: `@` at the start of the text, after
    /// whitespace, or right after a non-ASCII character (`请@架构师`, as
    /// Chinese is typed with no space), the cursor after it and inside the
    /// same word. Never inside an address (`a@b`). A selection (not a caret)
    /// has none.
    nonisolated static func mentionToken(in text: String, selection: NSRange?) -> MentionToken? {
        if let selection, selection.length > 0 { return nil }
        let string = text as NSString
        let cursor = min(selection?.location ?? string.length, string.length)
        func space(_ index: Int) -> Bool {
            UnicodeScalar(string.character(at: index)).map { CharacterSet.whitespacesAndNewlines.contains($0) } ?? false
        }
        var word = cursor
        while word > 0, !space(word - 1) { word -= 1 }
        guard let start = (word..<cursor).last(where: { string.character(at: $0) == 0x40 }) else { return nil }
        guard start == word || string.character(at: start - 1) >= 0x80 else { return nil }
        var end = cursor
        while end < string.length, !space(end) { end += 1 }
        let query = string.substring(with: NSRange(location: start + 1, length: cursor - start - 1))
        return MentionToken(range: NSRange(location: start, length: end - start), query: query)
    }

    /// The candidates `query` matches, best first: a name that starts
    /// with it, a name that has it, then a committee, runtime or alias that
    /// starts with it. At most `limit`.
    nonisolated static func filterMentions(_ candidates: [MentionCandidate], query: String,
                                           limit: Int = 8) -> [MentionCandidate] {
        let query = query.lowercased()
        guard !query.isEmpty else { return Array(candidates.prefix(limit)) }
        let ranked = candidates.enumerated().compactMap { index, candidate -> (Int, Int, MentionCandidate)? in
            let name = candidate.name.lowercased()
            let rank: Int
            if name.hasPrefix(query) { rank = 0 }
            else if name.contains(query) { rank = 1 }
            else if candidate.keywords.contains(where: { !$0.isEmpty && $0.lowercased().hasPrefix(query) }) { rank = 2 }
            else { return nil }
            return (rank, index, candidate)
        }
        return ranked.sorted { ($0.0, $0.1) < ($1.0, $1.1) }.prefix(limit).map(\.2)
    }

    /// The `@` list for the editor's draft now, unless closed with Esc.
    var mentionCompletion: MentionCompletion? {
        guard let target = inputTarget else { return nil }
        let draft = draft(for: target)
        guard let token = Self.mentionToken(in: draft.text, selection: draft.selection) else { return nil }
        let anchor = MentionAnchor(key: draftKey(target), location: token.range.location)
        guard input.mentionDismissed != anchor else { return nil }
        let candidates = Self.filterMentions(mentionCandidates, query: token.query)
        guard !candidates.isEmpty else { return nil }
        var selected = 0
        if let pick = input.mentionPick, pick.anchor == anchor, pick.query == token.query {
            selected = min(pick.index, candidates.count - 1)
        }
        return MentionCompletion(token: token, candidates: candidates, selected: selected)
    }

    /// ↑ / ↓ while the `@` list shows: the pick moves (round), the cursor
    /// does not. False with no list.
    @discardableResult
    func moveMention(_ delta: Int) -> Bool {
        guard let target = inputTarget, let completion = mentionCompletion else { return false }
        let count = completion.candidates.count
        let index = ((completion.selected + delta) % count + count) % count
        input.pickMention(MentionAnchor(key: draftKey(target), location: completion.token.range.location),
                          query: completion.token.query, index: index)
        return true
    }

    /// Tab, Return or a click in the `@` list: the editor addresses the
    /// candidate (the picked one when nil), the `@query` word leaves the
    /// text, and the rest of the text goes with it. False with no list.
    @discardableResult
    func acceptMention(_ candidate: MentionCandidate? = nil) -> Bool {
        guard let target = inputTarget, let completion = mentionCompletion else { return false }
        let choice = candidate ?? completion.candidates[completion.selected]
        let token = completion.token.range
        let text = draft(for: target).text as NSString
        var rest = text.replacingCharacters(in: token, with: "") as NSString
        var cursor = token.location
        if cursor == 0 {
            let trimmed = String((rest as String).drop { $0.isWhitespace })
            rest = trimmed as NSString
        } else if cursor < rest.length,
                  let next = UnicodeScalar(rest.character(at: cursor)), CharacterSet.whitespaces.contains(next),
                  let before = UnicodeScalar(rest.character(at: cursor - 1)), CharacterSet.whitespaces.contains(before) {
            // `a @lead b` is `a b`, not `a  b`.
            rest = rest.replacingCharacters(in: NSRange(location: cursor, length: 1), with: "") as NSString
        }
        input.clearMention()
        if choice.target == target {
            var draft = draft(for: target)
            draft.text = rest as String
            draft.selection = NSRange(location: cursor, length: 0)
            setDraft(draft, for: target)
            input.requestFocus()
            return true
        }
        var left = draft(for: target)
        left.text = ""
        left.selection = nil
        setDraft(left, for: target)
        chooseInputTarget(choice.target)
        let destination = inputTarget ?? choice.target
        var moved = draft(for: destination)
        if rest.length > 0 {
            if moved.text.isEmpty {
                moved.text = rest as String
            } else {
                cursor += (moved.text as NSString).length + 1
                moved.text += "\n" + (rest as String)
            }
            moved.selection = NSRange(location: cursor, length: 0)
            setDraft(moved, for: destination)
        }
        return true
    }

    /// Esc in the editor, innermost first: the `@` list, then what
    /// `InputBar.escape` unwinds.
    @discardableResult
    func escapeInput() -> InputEscape {
        if let target = inputTarget, let completion = mentionCompletion {
            input.dismissMention(MentionAnchor(key: draftKey(target), location: completion.token.range.location))
            return .mention
        }
        return input.escape()
    }

    /// The bar's New Task: a fresh request beside the tasks under way, to
    /// whom the editor addresses (a task's recipient, a session's senator),
    /// else the Secretary about this page.
    func startNewTask() {
        let recipient: TaskRecipient
        switch inputTarget {
        case let .newTask(current)?:
            recipient = current
        case let .task(id)?:
            recipient = input.task(id)?.recipient ?? secretaryRecipient
        case let .session(id)?:
            recipient = senatorRecipient(session: id) ?? secretaryRecipient
        default:
            recipient = secretaryRecipient
        }
        quickJumpShown = false
        input.closePreview()
        input.choose(.newTask(recipient))
        input.requestFocus()
    }

    /// Return in the editor, or its send button. Addressed to the
    /// Secretary, what is plainly app control (open, filter, the
    /// inspector, a change to confirm) is done here first: the Secretary is
    /// not asked, nor started. Return never confirms a proposal.
    func sendInput() {
        guard let target = inputTarget, !inputBusy(target) else { return }
        if runAppControl(target) { return }
        guard inputBlockReason(target) == nil else { return }
        switch target {
        case let .session(id):
            guard let line = session(id) else { return }
            Task { await say(to: line) }
        case .secretaryIntro:
            Task { await askSecretary() }
        case let .thread(committee, root):
            Task { await sendReply(committee: committee, root: root) }
        case let .conference(id):
            Task { await sendConferenceMessage(id) }
        case .newTask, .task:
            sendTask(target)
        }
    }

    /// A new request (a task made for it) or a task's follow-up. A new
    /// Secretary request freezes the page it is asked from; a follow-up
    /// keeps its task's.
    func sendTask(_ target: InputTarget) {
        guard state.online, let transport = input.transport ?? coreTransport else { return }
        let key = draftKey(target)
        let draft = input.draft(key)
        let submitted = draft.text
        let prompt = submitted.trimmingCharacters(in: .whitespacesAndNewlines)
        let files = inputTakesAttachments(target) ? draft.attachments : []
        guard !prompt.isEmpty || !files.isEmpty else {
            actionError = L("error.empty_reply")
            return
        }
        // The task, made once its files (if any) are staged: a refusal
        // then leaves no task behind, and the draft as it was.
        let start: () -> UUID?
        switch target {
        case let .newTask(recipient):
            let context: String? = switch recipient {
            case let .secretary(committee?):
                secretaryContext.flatMap { $0.committee == committee ? $0.detail : nil } ?? committee
            case .secretary: nil
            case .senator: secretaryContext?.detail
            }
            let origin = place
            let request = recipient.isSecretary ? freezeRequestContext() : nil
            start = { [weak self] in self?.input.addTask(recipient, context: context, origin: origin, request: request) }
        case let .task(task):
            start = { task }
        default:
            return
        }
        guard !files.isEmpty else {
            guard let id = start() else { return }
            input.send(id, prompt: prompt, from: key, submitted: submitted, post: transport.post,
                       readActivity: transport.read)
            return
        }
        guard let session = attachmentSession(target), !isBusy("say:\(session)") else { return }
        Task { @MainActor in
            var paths: [String] = []
            guard await run("say:\(session)", { core in
                paths = try await self.stage(files, sessionId: session, core: core)
            }), let id = start() else { return }
            input.send(id, prompt: Attachment.noteBody(prompt, paths: paths), from: key, submitted: submitted,
                       attachments: files, post: transport.post, readActivity: transport.read)
        }
    }

    /// The prompt as a task's recipient gets it: a Secretary request with
    /// the source frozen when it was made.
    static func taskBody(_ task: InputTask, prompt: String) -> String {
        guard task.recipient.isSecretary else { return prompt }
        if let request = task.request { return request.body(prompt) }
        return task.context.map { "\(prompt)\n\n[ctx: \($0)]" } ?? prompt
    }

    /// The core's request paths.
    private var coreTransport: TaskTransport? {
        guard let core = core as? AppCore else { return nil }
        return TaskTransport(post: { task, prompt in
            let body = CoreStore.taskBody(task, prompt: prompt)
            switch task.recipient {
            case .secretary:
                return try await sendSecretaryPrompt(core: core, body: body, thread: task.root)
            case let .senator(committee, _, senator):
                return try await sendSenatorOverlayPrompt(core: core, committee: committee, senator: senator,
                                                          body: body, thread: task.root)
            }
        }, read: { receipt in
            try await secretaryActivity(core: core, receipt: receipt)
        })
    }
}
