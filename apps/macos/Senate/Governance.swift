import Foundation
import SenateCore

// Governance in the app: open proposals in Needs You, the proposal reader
// (`ProposalPage`) and a committee's agendas and standing orders
// (`GovernanceSheet`). What the person decides here is theirs alone: the
// local daemon confirms in person, and a paired Mac only serves it after
// this Mac verified its user.

extension CoreStore {
    /// Open proposals awaiting a vote, longest open first.
    var openProposals: [ProposalSummaryView] { state.openProposals }

    /// Open the proposal reader.
    func openProposal(committee: String, root: UInt64) {
        place = .proposal(committee: committee, root: root)
    }

    func proposalDetail(committee: String, root: UInt64) async throws -> ProposalDetailView {
        guard let core else { throw CoreError.NotStarted }
        return try await core.proposalDetail(committee: committee, rootSeq: root)
    }

    /// Approve or reject the revision read. `CoreError.Stale` when it
    /// changed meanwhile.
    func resolveProposal(_ detail: ProposalDetailView, approve: Bool, reason: String?) async throws -> ProposalDetailView {
        guard let core else { throw CoreError.NotStarted }
        let verified = try await app.verifyUser(Self.verifyReason(detail, approve: approve))
        let why = reason?.trimmingCharacters(in: .whitespacesAndNewlines)
        return try await core.resolveProposal(
            committee: detail.committee, rootSeq: detail.rootSeq, expectedRevision: detail.revision,
            approve: approve, reason: (why?.isEmpty ?? true) ? nil : why, userVerified: verified
        )
    }

    /// What Touch ID says it confirms: approving an action names the action
    /// and the seat it is handed to.
    nonisolated static func verifyReason(_ detail: ProposalDetailView, approve: Bool) -> String {
        guard approve, let action = detail.actionSpec else { return L("remote.verify.proposal") }
        return L("remote.verify.action", action.action, action.seat)
    }

    func committeeGovernance(_ committee: String) async throws -> CommitteeGovernanceView {
        guard let core else { throw CoreError.NotStarted }
        return try await core.committeeGovernance(committee: committee)
    }

    func saveAgenda(committee: String, name: String, title: String, active: Bool, body: String) async throws {
        guard let core else { throw CoreError.NotStarted }
        let verified = try await app.verifyUser(L("remote.verify.governance"))
        try await core.saveAgenda(committee: committee, name: name, title: title, active: active, body: body,
                                  userVerified: verified)
    }

    func runOrderNow(committee: String, name: String, matters: [String] = []) async throws -> UInt64 {
        guard let core else { throw CoreError.NotStarted }
        return try await core.runOrderNow(committee: committee, name: name, matters: matters)
    }

    func setOrderState(committee: String, name: String, action: OrderLifecycleAction) async throws {
        guard let core else { throw CoreError.NotStarted }
        let verified = try await app.verifyUser(L("remote.verify.governance"))
        try await core.setOrderState(committee: committee, name: name, action: action, userVerified: verified)
    }

    func orderPendingMatters(committee: String, name: String) async throws -> [PendingMatterItemView] {
        guard let core else { throw CoreError.NotStarted }
        return try await core.orderPendingMatters(committee: committee, name: name)
    }

    func dismissOrderMatter(committee: String, name: String, matter: String) async throws {
        guard let core else { throw CoreError.NotStarted }
        try await core.dismissOrderMatter(committee: committee, name: name, matter: matter)
    }

    func issueOrderIntakeToken(committee: String, name: String, label: String?) async throws -> String {
        guard let core else { throw CoreError.NotStarted }
        let verified = try await app.verifyUser(L("remote.verify.governance"))
        return try await core.issueOrderIntakeToken(committee: committee, name: name, label: label,
                                                   userVerified: verified)
    }
}

/// The proposal reader's state: the revision shown, and what Approve and
/// Reject did with it.
@MainActor @Observable
final class ProposalReader {
    let committee: String
    let root: UInt64
    private(set) var detail: ProposalDetailView?
    private(set) var loading = false
    /// Why it could not be read.
    private(set) var error: String?
    /// Why the vote did not go through.
    private(set) var actionError: String?
    /// A newer revision arrived (or it was resolved) while it was read:
    /// the reader shows the new one with this said above it.
    private(set) var staleNotice: String?
    private(set) var busy = false
    @ObservationIgnored private weak var store: CoreStore?

    init(store: CoreStore, committee: String, root: UInt64) {
        self.store = store
        self.committee = committee
        self.root = root
    }

    var canVote: Bool {
        guard let detail, let store else { return false }
        return detail.state == .open && !detail.legacy && !busy && store.state.online
    }

    func load() async {
        guard let store else { return }
        loading = true
        defer { loading = false }
        do {
            detail = try await store.proposalDetail(committee: committee, root: root)
            error = nil
        } catch {
            self.error = describe(error)
        }
    }

    func approve() async { await resolve(approve: true, reason: nil) }

    func reject(reason: String) async { await resolve(approve: false, reason: reason) }

    private func resolve(approve: Bool, reason: String?) async {
        guard let store, let detail, canVote else { return }
        busy = true
        defer { busy = false }
        do {
            self.detail = try await store.resolveProposal(detail, approve: approve, reason: reason)
            actionError = nil
            staleNotice = nil
        } catch let CoreError.Stale(message) {
            staleNotice = message
            actionError = nil
            await load()
        } catch {
            actionError = describe(error)
        }
    }
}

/// A committee's agendas and standing orders, as the Governance sheet
/// shows and changes them.
@MainActor @Observable
final class GovernanceModel {
    let committee: String
    private(set) var view: CommitteeGovernanceView?
    private(set) var loading = false
    var error: String?
    /// Pending matters read for an order, by its name.
    private(set) var matters: [String: [PendingMatterItemView]] = [:]
    /// The token just issued, by order: shown once, to copy.
    private(set) var issuedToken: [String: String] = [:]
    /// The run Run Now started, by order.
    private(set) var started: [String: UInt64] = [:]
    /// What is in flight: `agenda:<name>`, `order:<name>`, `matter:<order>:<key>`.
    private(set) var busy: Set<String> = []
    @ObservationIgnored private weak var store: CoreStore?

    init(store: CoreStore, committee: String) {
        self.store = store
        self.committee = committee
    }

    /// The Senate-wide agendas are shown beside another committee's, not
    /// edited there.
    var isOffice: Bool { committee == "office" }

    func load() async {
        guard let store else { return }
        loading = true
        defer { loading = false }
        do {
            view = try await store.committeeGovernance(committee)
            error = nil
        } catch {
            self.error = describe(error)
        }
    }

    @discardableResult
    func saveAgenda(name: String, title: String, active: Bool, body: String) async -> Bool {
        await act("agenda:\(name)") { store in
            try await store.saveAgenda(committee: self.committee, name: name, title: title, active: active, body: body)
        }
    }

    @discardableResult
    func runNow(_ order: String, matters: [String] = []) async -> Bool {
        await act("order:\(order)") { store in
            let run = try await store.runOrderNow(committee: self.committee, name: order, matters: matters)
            self.started[order] = run
        }
    }

    @discardableResult
    func setState(_ order: String, _ action: OrderLifecycleAction) async -> Bool {
        await act("order:\(order)") { store in
            try await store.setOrderState(committee: self.committee, name: order, action: action)
        }
    }

    func loadMatters(_ order: String) async {
        guard let store else { return }
        do {
            matters[order] = try await store.orderPendingMatters(committee: committee, name: order)
        } catch {
            self.error = describe(error)
        }
    }

    @discardableResult
    func dismiss(_ order: String, matter: String) async -> Bool {
        let ok = await act("matter:\(order):\(matter)", reload: false) { store in
            try await store.dismissOrderMatter(committee: self.committee, name: order, matter: matter)
        }
        if ok {
            matters[order]?.removeAll { $0.matter == matter }
            await load()
        }
        return ok
    }

    @discardableResult
    func issueToken(_ order: String, label: String?) async -> Bool {
        await act("token:\(order)", reload: false) { store in
            let token = try await store.issueOrderIntakeToken(committee: self.committee, name: order, label: label)
            self.issuedToken[order] = token
        }
    }

    func forgetToken(_ order: String) { issuedToken[order] = nil }

    func isBusy(_ key: String) -> Bool { busy.contains(key) }

    private func act(_ key: String, reload: Bool = true, _ op: (CoreStore) async throws -> Void) async -> Bool {
        guard let store else { return false }
        busy.insert(key)
        defer { busy.remove(key) }
        do {
            try await op(store)
            error = nil
        } catch {
            self.error = describe(error)
            return false
        }
        if reload { await load() }
        return true
    }
}

// MARK: Words

extension ProposalEffectKind {
    var title: String {
        switch self {
        case .decision: L("proposal.effect.decision")
        case .agenda: L("proposal.effect.agenda")
        case .standingOrder: L("proposal.effect.standing_order")
        case .action: L("proposal.effect.action")
        }
    }

    var symbol: String {
        switch self {
        case .decision: "checkmark.seal"
        case .agenda: "list.bullet.clipboard"
        case .standingOrder: "clock.arrow.2.circlepath"
        case .action: "bolt.shield"
        }
    }
}

extension ProposalStateView {
    var title: String {
        switch self {
        case .open: L("proposal.state.open")
        case .approved: L("proposal.state.approved")
        case .rejected: L("proposal.state.rejected")
        }
    }
}

extension OrderStateView {
    var title: String {
        switch self {
        case .active: L("order.state.active")
        case .paused: L("order.state.paused")
        case .revoked: L("order.state.revoked")
        }
    }
}

extension OrderOutcomeView {
    var title: String {
        switch self {
        case .clear: L("order.outcome.clear")
        case .finding: L("order.outcome.finding")
        case .failed: L("order.outcome.failed")
        }
    }
}

extension OrderSpecView {
    /// `0 3 * * * · Europe/Berlin · silent when green`, or that it runs on
    /// intake and by hand only.
    var scheduleLine: String {
        guard let cron else { return L("order.schedule.none") }
        var parts = [cron, tz ?? "UTC"]
        if silentWhenGreen { parts.append(L("order.silent_when_green")) }
        return parts.joined(separator: " · ")
    }

    /// `Backlog on schedule · 5 per run · at most 50 pending`, or none.
    var intakeLine: String {
        guard hasIntake else { return L("order.intake.none") }
        let dispatch = intakeDispatch == .onSchedule ? L("order.intake.backlog") : L("order.intake.immediate")
        return [dispatch, L("order.intake.batch", Int64(batchLimit)), L("order.intake.max", Int64(maxPending))]
            .joined(separator: " · ")
    }
}

extension ActionSpecView {
    /// Whether it expired by `now`: the server then refuses to approve or
    /// dispatch it.
    func expired(at now: Date = .now) -> Bool {
        expiresAt.map { now >= $0 } ?? false
    }

    /// The structured fields beside the canonical text: the seat, and the
    /// commit and expiry when it has them.
    func contractRows(now: Date = .now) -> [(label: String, value: String)] {
        var rows = [(label: L("action.seat"), value: seat)]
        if let commitSha { rows.append((L("action.commit"), commitSha)) }
        if let expiresAt {
            var value = expiresAt.formatted(date: .abbreviated, time: .standard)
            if expired(at: now) { value += " · " + L("action.expired") }
            rows.append((L("action.expires"), value))
        }
        return rows
    }
}

extension ProposalSummaryView {
    /// `Rev 2 · 9xk3qa`.
    var revisionBadge: String { L("proposal.revision", Int64(revisionCount), revisionShort) }
}

extension ProposalDetailView {
    var revisionBadge: String { L("proposal.revision", Int64(revisionCount), revisionShort) }
}
