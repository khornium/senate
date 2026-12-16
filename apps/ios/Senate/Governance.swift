import SenateCore
import SwiftUI
import UIKit

// Governance on the phone and tablet: open proposals in the Inbox, the
// proposal reader with 1-tap Approve and Reject (behind Face ID, as every
// Speaker-level act from this device), and a committee's agendas and
// standing orders.

/// The proposal reader's state: the revision shown, and what Approve and
/// Reject did with it.
@Observable
final class ProposalReader {
    let committee: String
    let root: UInt64
    private(set) var detail: ProposalDetailView?
    private(set) var error: String?
    private(set) var actionError: String?
    /// A newer revision arrived (or it was resolved) while it was read.
    private(set) var staleNotice: String?
    private(set) var busy = false
    @ObservationIgnored private let store: CoreStore

    init(store: CoreStore, committee: String, root: UInt64) {
        self.store = store
        self.committee = committee
        self.root = root
    }

    var canVote: Bool {
        guard let detail else { return false }
        return detail.state == .open && !detail.legacy && !busy && store.online && store.canSpeak
    }

    func load() async {
        do {
            detail = try await store.read { try await $0.proposalDetail(committee: committee, rootSeq: root) }
            error = nil
        } catch {
            self.error = store.describe(error)
        }
    }

    func approve() async { await resolve(approve: true, reason: nil) }

    /// What Face ID says it confirms: approving an action names the action
    /// and the seat it is handed to.
    static func verifyReason(_ detail: ProposalDetailView, approve: Bool) -> String {
        let root = detail.rootSeq
        guard approve else { return String(localized: "Reject proposal #\(root)") }
        guard let action = detail.actionSpec else { return String(localized: "Approve proposal #\(root)") }
        return String(localized: "Approve action \(action.action) for \(action.seat) (#\(root))")
    }

    func reject(reason: String) async { await resolve(approve: false, reason: reason) }

    private func resolve(approve: Bool, reason: String?) async {
        guard let detail, canVote else { return }
        let why = reason?.trimmingCharacters(in: .whitespacesAndNewlines)
        busy = true
        defer { busy = false }
        do {
            self.detail = try await store.speakerCall(
                "proposal:\(committee):\(root)",
                reason: Self.verifyReason(detail, approve: approve)
            ) { core in
                try await core.resolveProposal(
                    committee: detail.committee, rootSeq: detail.rootSeq, expectedRevision: detail.revision,
                    approve: approve, reason: (why?.isEmpty ?? true) ? nil : why, userVerified: true)
            }
            actionError = nil
            staleNotice = nil
        } catch let CoreError.Stale(message) {
            staleNotice = message
            actionError = nil
            await load()
        } catch {
            actionError = store.describe(error)
        }
    }
}

/// A committee's agendas and standing orders, as the governance screen
/// shows and changes them.
@Observable
final class GovernanceModel {
    let committee: String
    private(set) var view: CommitteeGovernanceView?
    var error: String?
    private(set) var matters: [String: [PendingMatterItemView]] = [:]
    /// The token just issued, by order: shown once, to copy.
    private(set) var issuedToken: [String: String] = [:]
    private(set) var started: [String: UInt64] = [:]
    private(set) var busy: Set<String> = []
    @ObservationIgnored private let store: CoreStore

    init(store: CoreStore, committee: String) {
        self.store = store
        self.committee = committee
    }

    func load() async {
        do {
            view = try await store.read { try await $0.committeeGovernance(committee: committee) }
            error = nil
        } catch {
            self.error = store.describe(error)
        }
    }

    @discardableResult
    func saveAgenda(name: String, title: String, active: Bool, body: String) async -> Bool {
        let committee = committee
        return await act("agenda:\(name)") {
            try await self.store.speakerCall("agenda:\(name)", reason: String(localized: "Change the agendas of \(committee)")) {
                try await $0.saveAgenda(committee: committee, name: name, title: title, active: active, body: body,
                                        userVerified: true)
            }
        }
    }

    @discardableResult
    func runNow(_ order: String, matters: [String] = []) async -> Bool {
        let committee = committee
        return await act("order:\(order)") {
            let run = try await self.store.controlCall("order:\(order)") {
                try await $0.runOrderNow(committee: committee, name: order, matters: matters)
            }
            self.started[order] = run
        }
    }

    @discardableResult
    func setState(_ order: String, _ action: OrderLifecycleAction) async -> Bool {
        let committee = committee
        return await act("order:\(order)") {
            try await self.store.speakerCall("order:\(order)", reason: String(localized: "Change standing order \(order)")) {
                try await $0.setOrderState(committee: committee, name: order, action: action, userVerified: true)
            }
        }
    }

    func loadMatters(_ order: String) async {
        let committee = committee
        do {
            matters[order] = try await store.read { try await $0.orderPendingMatters(committee: committee, name: order) }
        } catch {
            self.error = store.describe(error)
        }
    }

    @discardableResult
    func dismiss(_ order: String, matter: String) async -> Bool {
        let committee = committee
        let ok = await act("matter:\(order):\(matter)", reload: false) {
            try await self.store.controlCall("matter:\(order):\(matter)") {
                try await $0.dismissOrderMatter(committee: committee, name: order, matter: matter)
            }
        }
        if ok {
            matters[order]?.removeAll { $0.matter == matter }
            await load()
        }
        return ok
    }

    @discardableResult
    func issueToken(_ order: String) async -> Bool {
        let committee = committee
        return await act("token:\(order)", reload: false) {
            let token = try await self.store.speakerCall(
                "token:\(order)", reason: String(localized: "Issue an intake token for \(order)")
            ) {
                try await $0.issueOrderIntakeToken(committee: committee, name: order, label: nil, userVerified: true)
            }
            self.issuedToken[order] = token
        }
    }

    func forgetToken(_ order: String) { issuedToken[order] = nil }

    func isBusy(_ key: String) -> Bool { busy.contains(key) }

    private func act(_ key: String, reload: Bool = true, _ op: () async throws -> Void) async -> Bool {
        busy.insert(key)
        defer { busy.remove(key) }
        do {
            try await op()
            error = nil
        } catch {
            self.error = store.describe(error)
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
        case .decision: String(localized: "Decision")
        case .agenda: String(localized: "Agenda")
        case .standingOrder: String(localized: "Standing Order")
        case .action: String(localized: "Action")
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

extension ActionSpecView {
    /// Whether it expired by `now`: the server then refuses to approve or
    /// dispatch it.
    func expired(at now: Date = .now) -> Bool {
        expiresAt.map { now >= $0 } ?? false
    }

    /// The structured fields beside the canonical text: the seat, and the
    /// commit and expiry when it has them.
    func contractRows(now: Date = .now) -> [(label: String, value: String)] {
        var rows = [(label: String(localized: "Seat"), value: seat)]
        if let commitSha { rows.append((String(localized: "Commit"), commitSha)) }
        if let expiresAt {
            var value = expiresAt.formatted(date: .abbreviated, time: .standard)
            if expired(at: now) { value += " · " + String(localized: "expired") }
            rows.append((String(localized: "Expires"), value))
        }
        return rows
    }
}

extension ProposalStateView {
    var title: String {
        switch self {
        case .open: String(localized: "Open")
        case .approved: String(localized: "Approved")
        case .rejected: String(localized: "Rejected")
        }
    }
}

extension OrderStateView {
    var title: String {
        switch self {
        case .active: String(localized: "Active")
        case .paused: String(localized: "Paused")
        case .revoked: String(localized: "Revoked")
        }
    }

    var tint: Color {
        switch self {
        case .active: Theme.success
        case .paused: Theme.attention
        case .revoked: Theme.danger
        }
    }
}

extension OrderOutcomeView {
    var title: String {
        switch self {
        case .clear: String(localized: "clear")
        case .finding: String(localized: "finding")
        case .failed: String(localized: "failed")
        }
    }
}

extension OrderSpecView {
    var scheduleLine: String {
        guard let cron else { return String(localized: "On intake or by hand only") }
        var parts = [cron, tz ?? "UTC"]
        if silentWhenGreen { parts.append(String(localized: "silent when green")) }
        return parts.joined(separator: " · ")
    }

    var intakeLine: String {
        guard hasIntake else { return String(localized: "No intake") }
        let dispatch = intakeDispatch == .onSchedule
            ? String(localized: "Backlog on schedule") : String(localized: "Immediate")
        return [dispatch, String(localized: "\(batchLimit) per run"), String(localized: "at most \(maxPending) pending")]
            .joined(separator: " · ")
    }
}

extension ProposalSummaryView {
    var revisionBadge: String { String(localized: "Rev \(revisionCount) · \(revisionShort)") }
}

extension ProposalDetailView {
    var revisionBadge: String { String(localized: "Rev \(revisionCount) · \(revisionShort)") }

    /// Decision proposals derive `title` from the first line of `resolution`
    /// when no separate heading was supplied. Trim that leading duplicate line
    /// when rendering the Resolution callout below the header while keeping
    /// single-line resolutions intact.
    nonisolated var displayResolution: String {
        let heading = title.trimmingCharacters(in: .whitespacesAndNewlines)
        let body = resolution.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !heading.isEmpty, body.hasPrefix(heading) else { return resolution }
        let rest = body.dropFirst(heading.count)
        guard rest.first == "\n" || rest.first == "\r" else { return resolution }
        let trimmed = rest.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? resolution : trimmed
    }
}

// MARK: Views

/// An open proposal in the Inbox.
struct ProposalInboxRow: View {
    let proposal: ProposalSummaryView

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Image(systemName: proposal.effectKind.symbol)
                .foregroundStyle(Theme.attention)
                .frame(width: 18)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 4) {
                Text(proposal.title)
                    .font(.headline)
                    .lineLimit(2)
                Text([proposal.committee, "#\(proposal.rootSeq)", proposal.effectKind.title, proposal.revisionBadge]
                    .joined(separator: " · "))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                Text(String(localized: "Awaiting your vote · by \(proposal.authorDisplay)"))
                    .font(.caption)
                    .foregroundStyle(Theme.attention)
                    .lineLimit(1)
            }
        }
        .accessibilityElement(children: .combine)
    }
}

/// One proposal, read whole on an editorial document surface (matching the
/// Mac's `ProposalPage`): header, resolution callout, any action or standing
/// order execution contract, and the Markdown rationale; Approve and Reject
/// (with a reason) behind Face ID, naming the revision shown.
struct ProposalReaderView: View {
    @Environment(CoreStore.self) private var store
    let ref: Router.ProposalRef
    @State private var reader: ProposalReader?
    @State private var rejecting = false
    @State private var reason = ""
    @State private var bottomInset: CGFloat = 0

    private static let speakerPairCommand = "senate setup remote pair --ios --app-speaker --qr"

    var body: some View {
        Group {
            if let reader, let detail = reader.detail {
                content(reader, detail)
            } else if let error = reader?.error {
                ContentUnavailableView(String(localized: "The proposal could not be read"),
                                       systemImage: "exclamationmark.triangle", description: Text(error))
            } else {
                ProgressView()
            }
        }
        .background(Theme.surface)
        .navigationTitle("#\(ref.root)")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .principal) {
                if let detail = reader?.detail {
                    HStack(spacing: 6) {
                        Text(detail.committee)
                            .font(.caption.monospaced())
                            .foregroundStyle(Theme.onSurfaceVariant)
                        Text("#\(detail.rootSeq)")
                            .font(.subheadline.weight(.semibold).monospacedDigit())
                        Chip(detail.effectKind.title, tone: .accent)
                    }
                } else {
                    Text(String(localized: "Proposal #\(ref.root)")).font(.headline)
                }
            }
        }
        .task(id: ref) {
            let reader = ProposalReader(store: store, committee: ref.committee, root: ref.root)
            self.reader = reader
            await reader.load()
        }
        .sheet(isPresented: $rejecting) {
            NavigationStack {
                Form {
                    Section {
                        TextField(String(localized: "Reason (optional)"), text: $reason, axis: .vertical)
                            .lineLimit(3...8)
                    } footer: {
                        Text(String(localized: "Say why, if you like: a standing order's next runs learn from it."))
                    }
                }
                .navigationTitle(String(localized: "Reject Proposal"))
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button(String(localized: "Cancel")) { rejecting = false }
                    }
                    ToolbarItem(placement: .confirmationAction) {
                        Button(String(localized: "Reject"), role: .destructive) {
                            rejecting = false
                            let why = reason
                            Task { await reader?.reject(reason: why) }
                        }
                    }
                }
            }
            .presentationDetents([.medium])
        }
    }

    @ViewBuilder
    private func content(_ reader: ProposalReader, _ detail: ProposalDetailView) -> some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Theme.Space.l) {
                if let notice = reader.staleNotice {
                    ProposalNoticeCard(text: notice, symbol: "arrow.triangle.2.circlepath",
                                       tint: Theme.attention, fill: Theme.attentionContainer)
                }
                if let error = reader.actionError {
                    ProposalNoticeCard(text: error, symbol: "exclamationmark.triangle.fill",
                                       tint: Theme.danger, fill: Theme.dangerContainer)
                }

                // Header
                VStack(alignment: .leading, spacing: Theme.Space.s) {
                    HStack(spacing: 6) {
                        Chip(detail.revisionBadge)
                        Chip(detail.effectKind.title, tone: .accent)
                        if detail.state != .open {
                            Chip(detail.state.title, tone: detail.state == .approved ? .success : .danger)
                        }
                    }
                    Text(detail.title)
                        .font(Theme.Fonts.title)
                        .foregroundStyle(Theme.onSurface)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                    Text([String(localized: "by \(detail.authorDisplay)"), detail.committee,
                          detail.createdAt.formatted(.relative(presentation: .named))].joined(separator: " · "))
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                }

                if let action = detail.actionSpec {
                    ActionContractSection(spec: action)
                }

                // Resolution callout (accent left rule + Markdown code formatting)
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 6) {
                        Image(systemName: detail.effectKind.symbol)
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(Theme.primary)
                        Text(String(localized: "Resolution"))
                            .font(Theme.Fonts.label)
                            .foregroundStyle(Theme.primary)
                        Spacer(minLength: 0)
                        Button {
                            UIPasteboard.general.string = detail.resolution
                        } label: {
                            Image(systemName: "doc.on.doc")
                                .font(.caption)
                                .foregroundStyle(Theme.onSurfaceVariant)
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel(String(localized: "Copy"))
                    }
                    MarkdownMentionText(detail.displayResolution)
                        .font(Theme.Fonts.reading)
                        .environment(\.mentionCommittee, detail.committee)
                        .textSelection(.enabled)
                }
                .padding(Theme.Space.l)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(Theme.primaryContainer.opacity(0.32),
                            in: RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous))
                .overlay(alignment: .leading) {
                    RoundedRectangle(cornerRadius: 2, style: .continuous)
                        .fill(Theme.primary)
                        .frame(width: 3.5)
                        .padding(.vertical, 10)
                }

                if let spec = detail.orderSpec {
                    OrderContractSection(spec: spec)
                }

                if let agenda = detail.agendaSpec {
                    VStack(alignment: .leading, spacing: Theme.Space.s) {
                        HStack(spacing: Theme.Space.s) {
                            Image(systemName: "list.bullet.clipboard").foregroundStyle(Theme.primary)
                            Text(agenda.title).font(Theme.Fonts.heading)
                            Spacer(minLength: 0)
                            Chip(agenda.active ? String(localized: "Active") : String(localized: "Closed"),
                                 tone: agenda.active ? .success : .neutral)
                        }
                        if !agenda.body.isEmpty {
                            MarkdownMentionText(agenda.body)
                                .font(Theme.Fonts.reading)
                                .environment(\.mentionCommittee, detail.committee)
                        }
                    }
                    .card()
                }

                if detail.originOrder != nil || !detail.matters.isEmpty {
                    let parts = [
                        detail.originOrder.map { String(localized: "Opened by order \($0)") },
                        detail.matters.isEmpty ? nil : String(localized: "Answers \(detail.matters.joined(separator: ", "))"),
                    ].compactMap { $0 }
                    Text(parts.joined(separator: " · "))
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                }

                if !detail.bodyMarkdown.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                    Divider()
                    VStack(alignment: .leading, spacing: Theme.Space.s) {
                        Text(String(localized: "Proposal"))
                            .font(Theme.Fonts.label)
                            .foregroundStyle(Theme.onSurfaceVariant)
                        MarkdownMentionText(detail.bodyMarkdown)
                            .font(Theme.Fonts.reading)
                            .environment(\.mentionCommittee, detail.committee)
                            .textSelection(.enabled)
                        if detail.bodyTruncated {
                            Text(String(localized: "The rest of the body is not shown (over 128 KiB)."))
                                .font(Theme.Fonts.meta)
                                .foregroundStyle(Theme.onSurfaceVariant)
                        }
                    }
                }

                if let vote = detail.vote {
                    ProposalNoticeCard(
                        text: vote.approved
                            ? String(localized: "Approved by \(vote.by).")
                            : (vote.reason.map { String(localized: "Rejected by \(vote.by): \($0)") }
                                ?? String(localized: "Rejected by \(vote.by).")),
                        symbol: vote.approved ? "checkmark.seal.fill" : "xmark.seal.fill",
                        tint: vote.approved ? Theme.success : Theme.danger,
                        fill: vote.approved ? Theme.successContainer : Theme.dangerContainer
                    )
                }

                if let dispatch = detail.dispatchSeq, let action = detail.actionSpec {
                    ProposalNoticeCard(
                        text: String(localized: "Dispatched to \(action.seat) as #\(dispatch)."),
                        symbol: "paperplane.fill",
                        tint: Theme.success,
                        fill: Theme.successContainer
                    )
                }
            }
            .frame(maxWidth: Theme.readingWidth, alignment: .leading)
            .padding(.horizontal, 16)
            .padding(.top, 16)
            .padding(.bottom, bottomInset + 24)
            .frame(maxWidth: .infinity)
        }
        .underBottomBars($bottomInset)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            if detail.state == .open {
                voteDock(reader, detail)
            }
        }
    }

    @ViewBuilder
    private func voteDock(_ reader: ProposalReader, _ detail: ProposalDetailView) -> some View {
        ComposerDock {
            if !store.canSpeak {
                HStack(alignment: .center, spacing: 10) {
                    Image(systemName: "lock.fill")
                        .font(.subheadline)
                        .foregroundStyle(Theme.attention)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(String(localized: "Voting needs this device's Speaker grant."))
                            .font(Theme.Fonts.label)
                            .foregroundStyle(Theme.onSurface)
                        Text(String(localized: "Pair on the Mac with --app-speaker to vote with Face ID."))
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(Theme.onSurfaceVariant)
                    }
                    Spacer(minLength: 0)
                    Button {
                        UIPasteboard.general.string = Self.speakerPairCommand
                    } label: {
                        Label(String(localized: "Copy"), systemImage: "doc.on.doc")
                            .labelStyle(.iconOnly)
                    }
                    .buttonStyle(.pill(.tonal))
                    .accessibilityLabel(String(localized: "Copy pairing command"))
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 11)
                .floatingGlass(in: RoundedRectangle(cornerRadius: 20, style: .continuous))
            } else if detail.legacy {
                HStack(spacing: 8) {
                    Image(systemName: "info.circle")
                        .foregroundStyle(Theme.onSurfaceVariant)
                    Text(String(localized: "This proposal is in the older form: the Speaker asks people to confirm it."))
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(Theme.onSurfaceVariant)
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 11)
                .frame(maxWidth: .infinity, alignment: .leading)
                .floatingGlass(in: RoundedRectangle(cornerRadius: 18, style: .continuous))
            } else {
                HStack(spacing: 10) {
                    Text(detail.revisionBadge)
                        .font(.caption.monospaced())
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .lineLimit(1)
                    Spacer(minLength: 4)
                    Button(role: .destructive) {
                        reason = ""
                        rejecting = true
                    } label: {
                        Label(String(localized: "Reject…"), systemImage: "xmark")
                    }
                    .buttonStyle(.pill(.danger))
                    .disabled(!reader.canVote)

                    Button {
                        Task { await reader.approve() }
                    } label: {
                        HStack(spacing: 6) {
                            if reader.busy {
                                ProgressView().controlSize(.mini)
                            } else {
                                Image(systemName: "faceid")
                            }
                            Text(String(localized: "Approve"))
                        }
                    }
                    .buttonStyle(.pill(.filled))
                    .disabled(!reader.canVote)
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
                .floatingGlass(in: Capsule())
            }
        }
    }
}

private struct ProposalNoticeCard: View {
    let text: String
    let symbol: String
    let tint: Color
    let fill: Color

    var body: some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: symbol).foregroundStyle(tint)
            Text(text)
                .font(Theme.Fonts.row)
                .foregroundStyle(Theme.onSurface)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
        }
        .padding(Theme.Space.m)
        .background(fill, in: RoundedRectangle(cornerRadius: Theme.Radius.code, style: .continuous))
    }
}

/// A small tinted label.
private struct Badge: View {
    let text: String
    let tint: Color

    var body: some View {
        Text(text)
            .font(.caption2.weight(.medium).monospacedDigit())
            .foregroundStyle(tint)
            .padding(.horizontal, 7)
            .padding(.vertical, 2)
            .background(tint.opacity(0.14), in: .capsule)
    }
}

/// A standing order's execution contract and its whole prompt.
struct OrderContractSection: View {
    let spec: OrderSpecView

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            HStack(spacing: Theme.Space.s) {
                Image(systemName: "clock.arrow.2.circlepath").foregroundStyle(Theme.attention)
                Text(String(localized: "Standing Order Execution Contract")).font(Theme.Fonts.heading)
                Spacer(minLength: 0)
            }
            LabeledContent(String(localized: "Order"), value: "\(spec.title) (\(spec.name))")
                .font(Theme.Fonts.row)
            LabeledContent(String(localized: "Scope"), value: spec.scopeLabel)
                .font(Theme.Fonts.row)
            LabeledContent(String(localized: "Schedule"), value: spec.scheduleLine)
                .font(Theme.Fonts.row)
            LabeledContent(String(localized: "Intake"), value: spec.intakeLine)
                .font(Theme.Fonts.row)
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text(String(localized: "Prompt")).font(Theme.Fonts.label)
                    Spacer()
                    Button(String(localized: "Copy"), systemImage: "doc.on.doc") { UIPasteboard.general.string = spec.prompt }
                        .labelStyle(.iconOnly)
                        .buttonStyle(.borderless)
                }
                ScrollView {
                    Text(spec.prompt)
                        .font(.footnote.monospaced())
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(10)
                }
                .frame(maxHeight: 280)
                .background(Theme.containerHigh, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
            }
        }
        .padding(Theme.Space.l)
        .background(Theme.attentionContainer.opacity(0.42),
                    in: RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous)
            .strokeBorder(Theme.attention.opacity(0.32)))
    }
}

/// An action proposal's contract: the one exact action approving it hands
/// one seat, its fields, and what the person really approves: the
/// canonical text every Senate surface shows and the seat receives, byte
/// for byte, hidden characters escaped.
struct ActionContractSection: View {
    let spec: ActionSpecView

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            HStack(spacing: Theme.Space.s) {
                Image(systemName: ProposalEffectKind.action.symbol).foregroundStyle(Theme.attention)
                Text(String(localized: "Action Contract")).font(Theme.Fonts.heading)
                Spacer(minLength: 0)
                Text(verbatim: spec.action).font(Theme.Fonts.code).foregroundStyle(Theme.onSurfaceVariant)
            }
            ForEach(Array(spec.contractRows().enumerated()), id: \.offset) { _, row in
                LabeledContent(row.label, value: row.value)
                    .font(Theme.Fonts.code)
                    .textSelection(.enabled)
            }
            if spec.params.isEmpty {
                LabeledContent(String(localized: "Params"), value: String(localized: "None"))
                    .font(Theme.Fonts.row)
            } else {
                VStack(alignment: .leading, spacing: 4) {
                    Text(String(localized: "Params")).font(Theme.Fonts.label)
                    ForEach(spec.params, id: \.key) { param in
                        Text(verbatim: "\(param.key): \(param.value)")
                            .font(.footnote.monospaced())
                            .textSelection(.enabled)
                    }
                }
            }
            if spec.expired() {
                ProposalNoticeCard(
                    text: String(localized: "This action has expired: the server refuses to approve or dispatch it."),
                    symbol: "clock.badge.exclamationmark",
                    tint: Theme.danger,
                    fill: Theme.dangerContainer
                )
            }
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text(String(localized: "Canonical text (exactly what you approve and the seat receives)"))
                        .font(Theme.Fonts.label)
                    Spacer()
                    Button(String(localized: "Copy Canonical Text"), systemImage: "doc.on.doc") {
                        UIPasteboard.general.string = spec.canonical
                    }
                    .labelStyle(.iconOnly)
                    .buttonStyle(.borderless)
                }
                ScrollView {
                    Text(verbatim: spec.canonical)
                        .font(.footnote.monospaced())
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(10)
                }
                .frame(maxHeight: 280)
                .background(Theme.containerHigh, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .accessibilityIdentifier("action-canonical")
            }
        }
        .padding(Theme.Space.l)
        .background(Theme.attentionContainer.opacity(0.42),
                    in: RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: Theme.Radius.card, style: .continuous)
            .strokeBorder(Theme.attention.opacity(0.32)))
    }
}

/// A committee's agendas (with the Senate-wide ones in force, read-only)
/// and standing orders: create and close agendas; run, pause, resume and
/// revoke orders; inspect and dismiss their backlog; issue an intake token.
struct GovernanceScreen: View {
    @Environment(CoreStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    let committee: String
    @State private var model: GovernanceModel?
    @State private var newAgenda = false
    @State private var draftName = ""
    @State private var draftTitle = ""

    var body: some View {
        Group {
            if let model, let view = model.view {
                list(model, view)
            } else if let error = model?.error {
                ContentUnavailableView(String(localized: "Governance could not be read"),
                                       systemImage: "exclamationmark.triangle", description: Text(error))
            } else {
                ProgressView()
            }
        }
        .navigationTitle(String(localized: "Agendas & Orders"))
        .navigationBarTitleDisplayMode(.inline)
        .navigationDestination(for: Router.ProposalRef.self) { ProposalReaderView(ref: $0) }
        .toolbar {
            ToolbarItem(placement: .cancellationAction) {
                Button(String(localized: "Done")) { dismiss() }
            }
            ToolbarItem(placement: .primaryAction) {
                Button(String(localized: "New Agenda"), systemImage: "plus") {
                    draftName = ""
                    draftTitle = ""
                    newAgenda = true
                }
                .disabled(!store.canSpeak || !store.online)
            }
        }
        .task(id: committee) {
            let model = GovernanceModel(store: store, committee: committee)
            self.model = model
            await model.load()
        }
        .refreshable { await model?.load() }
        .alert(String(localized: "New Agenda"), isPresented: $newAgenda) {
            TextField(String(localized: "Name (key)"), text: $draftName)
                .textInputAutocapitalization(.never)
            TextField(String(localized: "Title"), text: $draftTitle)
            Button(String(localized: "Save")) {
                let name = draftName.trimmingCharacters(in: .whitespaces)
                let title = draftTitle
                Task { await model?.saveAgenda(name: name, title: title, active: true, body: "") }
            }
            .disabled(draftName.trimmingCharacters(in: .whitespaces).isEmpty
                      || draftTitle.trimmingCharacters(in: .whitespaces).isEmpty)
            Button(String(localized: "Cancel"), role: .cancel) {}
        }
    }

    @ViewBuilder
    private func list(_ model: GovernanceModel, _ view: CommitteeGovernanceView) -> some View {
        List {
            if let error = model.error {
                Section { Text(error).foregroundStyle(Theme.danger) }
            }
            if !view.officeAgendas.isEmpty {
                Section(String(localized: "Senate-Wide Agendas")) {
                    ForEach(view.officeAgendas, id: \.name) { AgendaRowIOS(agenda: $0) }
                }
            }
            Section(String(localized: "Agendas of \(view.committee)")) {
                if view.agendas.isEmpty {
                    Text(String(localized: "No agendas yet.")).foregroundStyle(.secondary)
                }
                ForEach(view.agendas, id: \.name) { agenda in
                    AgendaRowIOS(agenda: agenda)
                        .swipeActions {
                            Button(agenda.active ? String(localized: "Close") : String(localized: "Reopen")) {
                                Task {
                                    await model.saveAgenda(name: agenda.name, title: agenda.title,
                                                           active: !agenda.active, body: agenda.body)
                                }
                            }
                            .tint(agenda.active ? .orange : .green)
                            .disabled(!store.canSpeak || model.isBusy("agenda:\(agenda.name)"))
                        }
                }
            }
            Section(String(localized: "Standing Orders")) {
                if view.orders.isEmpty {
                    Text(String(localized: "No standing orders on this committee.")).foregroundStyle(.secondary)
                }
                ForEach(view.orders, id: \.spec.name) { order in
                    NavigationLink {
                        OrderScreen(model: model, name: order.spec.name)
                    } label: {
                        OrderRowIOS(order: order)
                    }
                }
            }
            if !view.proposals.isEmpty {
                Section(String(localized: "Proposals")) {
                    ForEach(view.proposals, id: \.rootSeq) { p in
                        NavigationLink(value: Router.ProposalRef(committee: p.committee, root: p.rootSeq)) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(p.title).lineLimit(1)
                                Text(["#\(p.rootSeq)", p.effectKind.title, p.state.title].joined(separator: " · "))
                                    .font(.caption).foregroundStyle(.secondary)
                            }
                        }
                    }
                }
            }
        }
    }
}

private struct AgendaRowIOS: View {
    let agenda: AgendaView

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 6) {
                Text(agenda.title).font(.body.weight(.medium))
                Badge(text: agenda.active ? String(localized: "Active") : String(localized: "Closed"),
                      tint: agenda.active ? Theme.success : .secondary)
                if agenda.readOnly {
                    Image(systemName: "lock").font(.caption).foregroundStyle(.secondary)
                        .accessibilityLabel(String(localized: "Senate-wide, read-only"))
                }
            }
            Text(agenda.name).font(.caption.monospaced()).foregroundStyle(.secondary)
            if !agenda.body.isEmpty {
                Text(agenda.body).font(.caption).foregroundStyle(.secondary).lineLimit(2)
            }
        }
    }
}

private struct OrderRowIOS: View {
    let order: StandingOrderView

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 6) {
                Text(order.spec.title).font(.body.weight(.medium)).lineLimit(1)
                Badge(text: order.spec.state.title, tint: order.spec.state.tint)
            }
            Text([order.lastOutcome.map { String(localized: "last: \($0.title)") },
                  order.spec.hasIntake ? String(localized: "\(order.pending) pending") : nil,
                  order.nextTick.map { String(localized: "next \($0.formatted(date: .omitted, time: .shortened))") }]
                .compactMap { $0 }.joined(separator: " · "))
                .font(.caption)
                .foregroundStyle(.secondary)
        }
    }
}

/// One standing order: its contract, backlog (swipe to dismiss), actions.
private struct OrderScreen: View {
    @Environment(CoreStore.self) private var store
    let model: GovernanceModel
    let name: String
    @State private var confirmRevoke = false

    var body: some View {
        let order = model.view?.orders.first { $0.spec.name == name }
        List {
            if let order {
                Section {
                    LabeledContent(String(localized: "State"), value: order.spec.state.title)
                    if let outcome = order.lastOutcome {
                        LabeledContent(String(localized: "Last outcome"), value: outcome.title)
                    }
                    if let next = order.nextTick {
                        LabeledContent(String(localized: "Next tick"),
                                       value: next.formatted(date: .abbreviated, time: .shortened))
                    }
                    LabeledContent(String(localized: "Revision"), value: "\(order.revision) · \(order.approvedBy)")
                    if let run = model.started[name] {
                        Text(String(localized: "Run #\(run) started.")).foregroundStyle(Theme.success)
                    }
                }
                if order.spec.state != .revoked {
                    Section {
                        Button(String(localized: "Run Now"), systemImage: "play.fill") {
                            Task { await model.runNow(name) }
                        }
                        .disabled(!store.canControl || order.spec.state != .active || model.isBusy("order:\(name)"))
                        if order.spec.state == .active {
                            Button(String(localized: "Pause"), systemImage: "pause.fill") {
                                Task { await model.setState(name, .pause) }
                            }
                            .disabled(!store.canSpeak || model.isBusy("order:\(name)"))
                        } else {
                            Button(String(localized: "Resume"), systemImage: "playpause.fill") {
                                Task { await model.setState(name, .resume) }
                            }
                            .disabled(!store.canSpeak || model.isBusy("order:\(name)"))
                        }
                        Button(String(localized: "Revoke…"), systemImage: "xmark.octagon", role: .destructive) {
                            confirmRevoke = true
                        }
                        .disabled(!store.canSpeak || model.isBusy("order:\(name)"))
                    }
                }
                if order.spec.hasIntake {
                    Section {
                        let matters = model.matters[name] ?? []
                        if matters.isEmpty {
                            Text(order.pending == 0 ? String(localized: "Nothing pending.")
                                 : order.pendingMatters.joined(separator: ", "))
                                .foregroundStyle(.secondary)
                        }
                        ForEach(matters, id: \.matter) { matter in
                            VStack(alignment: .leading, spacing: 2) {
                                Text(matter.matter).font(.callout.monospaced())
                                Text(matter.body).font(.caption).foregroundStyle(.secondary).lineLimit(3)
                            }
                            .swipeActions {
                                Button(String(localized: "Dismiss"), role: .destructive) {
                                    Task { await model.dismiss(name, matter: matter.matter) }
                                }
                                .disabled(matter.inRun || !store.canControl)
                            }
                        }
                    } header: {
                        Text(String(localized: "Pending Matters"))
                    }
                    Section {
                        if let token = model.issuedToken[name] {
                            VStack(alignment: .leading, spacing: 6) {
                                Text(String(localized: "Copy this token now: it is shown only once."))
                                    .font(.caption).foregroundStyle(Theme.attention)
                                Text(token).font(.footnote.monospaced()).textSelection(.enabled)
                                Button(String(localized: "Copy"), systemImage: "doc.on.doc") {
                                    UIPasteboard.general.string = token
                                }
                            }
                        }
                        Button(String(localized: "New Intake Token (so1.*)"), systemImage: "key") {
                            Task { await model.issueToken(name) }
                        }
                        .disabled(!store.canSpeak || order.spec.state == .revoked || model.isBusy("token:\(name)"))
                    }
                }
                if !order.rejections.isEmpty {
                    Section(String(localized: "Recent Rejections")) {
                        ForEach(order.rejections, id: \.proposalSeq) { r in
                            VStack(alignment: .leading, spacing: 2) {
                                Text("#\(r.proposalSeq) \(r.title)")
                                Text(r.reason.map { "\(r.rejectedBy): \($0)" } ?? r.rejectedBy)
                                    .font(.caption).foregroundStyle(.secondary)
                            }
                        }
                    }
                }
                OrderContractSection(spec: order.spec)
                if let error = model.error {
                    Section { Text(error).foregroundStyle(Theme.danger) }
                }
            }
        }
        .navigationTitle(order?.spec.title ?? name)
        .navigationBarTitleDisplayMode(.inline)
        .task(id: name) { if order?.spec.hasIntake == true { await model.loadMatters(name) } }
        .confirmationDialog(String(localized: "Revoke this standing order?"), isPresented: $confirmRevoke,
                            titleVisibility: .visible) {
            Button(String(localized: "Revoke"), role: .destructive) { Task { await model.setState(name, .revoke) } }
        } message: {
            Text(String(localized: "A revoked order never runs again; only a newly approved proposal can enact it."))
        }
    }
}
