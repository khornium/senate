import AppKit
import SwiftUI
import SenateCore

/// One proposal, read whole before a vote: its number and revision, who
/// opened it and where, what approving it does (an action's exact canonical
/// text, the resolution, and a standing order's whole execution contract,
/// every byte of its prompt), its Markdown body; then Approve or Reject
/// with a reason. The vote names the revision shown: a newer one is read
/// again first.
struct ProposalPage: View {
    let store: CoreStore
    @State private var reader: ProposalReader
    @State private var rejecting = false
    @State private var reason = ""

    init(store: CoreStore, committee: String, root: UInt64) {
        self.store = store
        _reader = State(initialValue: ProposalReader(store: store, committee: committee, root: root))
    }

    var body: some View {
        Group {
            if let detail = reader.detail {
                ScrollView {
                    VStack(alignment: .leading, spacing: Theme.Space.l) {
                        if let notice = reader.staleNotice {
                            Notice(text: notice, symbol: "arrow.triangle.2.circlepath", tint: Theme.attention,
                                   fill: Theme.attentionContainer)
                                .accessibilityIdentifier("proposal-stale")
                        }
                        ProposalHeader(detail: detail)
                        if let action = detail.actionSpec {
                            ActionContractCard(spec: action)
                        }
                        ResolutionBox(text: detail.resolution, committee: detail.committee)
                        if let spec = detail.orderSpec {
                            OrderContractCard(spec: spec)
                        }
                        if let agenda = detail.agendaSpec {
                            AgendaSpecCard(agenda: agenda)
                        }
                        if !detail.matters.isEmpty || detail.originOrder != nil {
                            ProvenanceLine(detail: detail)
                        }
                        Divider()
                        MarkdownMentionText(detail.bodyMarkdown)
                            .font(Theme.Fonts.reading)
                            .textSelection(.enabled)
                            .environment(\.mentionCommittee, detail.committee)
                        if detail.bodyTruncated {
                            Text(verbatim: L("proposal.body_truncated"))
                                .font(Theme.Fonts.meta)
                                .foregroundStyle(.secondary)
                        }
                        if let vote = detail.vote {
                            VoteLine(vote: vote)
                        }
                        if let dispatch = detail.dispatchSeq, let action = detail.actionSpec {
                            Notice(text: L("action.dispatched", action.seat, Int64(dispatch)),
                                   symbol: "paperplane.fill", tint: Theme.success, fill: Theme.successContainer)
                                .accessibilityIdentifier("action-dispatched")
                        }
                    }
                    .frame(maxWidth: Theme.readingWidth, alignment: .leading)
                    .padding(.horizontal, PageLayout.margin)
                    .padding(.vertical, Theme.Space.xl)
                    .frame(maxWidth: .infinity)
                }
                .safeAreaInset(edge: .bottom, spacing: 0) {
                    if detail.state == .open { actionBar(detail) }
                }
            } else if let error = reader.error {
                EmptyState(text: L("proposal.failed"), detail: error)
            } else {
                ProgressView().controlSize(.small)
            }
        }
        .task { await reader.load() }
        .sheet(isPresented: $rejecting) { rejectSheet }
    }

    private func actionBar(_ detail: ProposalDetailView) -> some View {
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            if let error = reader.actionError {
                Text(verbatim: error)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.danger)
                    .accessibilityIdentifier("proposal-error")
            }
            if detail.legacy {
                Text(verbatim: L("proposal.legacy"))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(.secondary)
            }
            HStack(spacing: Theme.Space.s) {
                Text(verbatim: detail.revisionBadge)
                    .font(Theme.Fonts.meta.monospaced())
                    .foregroundStyle(.secondary)
                    .help(L("proposal.revision_help", detail.revision))
                Spacer()
                if reader.busy { ProgressView().controlSize(.small) }
                Button(L("proposal.reject")) {
                    reason = ""
                    rejecting = true
                }
                .buttonStyle(.bordered)
                .controlSize(.large)
                .disabled(!reader.canVote)
                .accessibilityIdentifier("proposal-reject")
                Button(L("proposal.approve")) {
                    Task { await reader.approve() }
                }
                .buttonStyle(.borderedProminent)
                .controlSize(.large)
                .keyboardShortcut(.return, modifiers: .command)
                .disabled(!reader.canVote)
                .help(L("proposal.approve_help"))
                .accessibilityIdentifier("proposal-approve")
            }
        }
        .padding(.horizontal, PageLayout.margin)
        .padding(.vertical, Theme.Space.m)
        .frame(maxWidth: Theme.readingWidth + 2 * PageLayout.margin)
        .frame(maxWidth: .infinity)
        .background(.bar)
    }

    private var rejectSheet: some View {
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            Text(verbatim: L("proposal.reject_heading")).font(Theme.Fonts.heading)
            Text(verbatim: L("proposal.reject_hint"))
                .font(Theme.Fonts.meta)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            TextField(L("proposal.reject_reason"), text: $reason, axis: .vertical)
                .lineLimit(3...8)
                .accessibilityIdentifier("proposal-reject-reason")
            HStack(spacing: Theme.Space.s) {
                Spacer()
                Button(L("desk.cancel"), role: .cancel) { rejecting = false }
                    .buttonStyle(.bordered)
                    .keyboardShortcut(.cancelAction)
                Button(L("proposal.confirm_reject"), role: .destructive) {
                    rejecting = false
                    let why = reason
                    Task { await reader.reject(reason: why) }
                }
                .buttonStyle(.bordered)
                .keyboardShortcut(.defaultAction)
                .disabled(!reader.canVote)
                .accessibilityIdentifier("proposal-confirm-reject")
            }
        }
        .padding(Theme.Space.xl)
        .frame(width: 460)
    }
}

/// `#300 · Rev 2 · 9xk3qa`, the title, who opened it where and when, and
/// what approving it does.
private struct ProposalHeader: View {
    let detail: ProposalDetailView

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            HStack(spacing: Theme.Space.s) {
                Text(verbatim: "#\(detail.rootSeq)")
                    .font(Theme.Fonts.label.monospacedDigit())
                    .foregroundStyle(.secondary)
                Pill(text: detail.revisionBadge, tint: Theme.onSurfaceVariant, fill: Theme.containerHigh, mono: true)
                    .help(L("proposal.revision_help", detail.revision))
                Pill(text: detail.effectKind.title, symbol: detail.effectKind.symbol, tint: Theme.primary,
                     fill: Theme.primaryContainer)
                if detail.state != .open {
                    Pill(text: detail.state.title, tint: detail.state == .approved ? Theme.success : Theme.danger,
                         fill: detail.state == .approved ? Theme.successContainer : Theme.dangerContainer)
                }
            }
            Text(verbatim: detail.title)
                .font(Theme.Fonts.title)
                .foregroundStyle(Theme.onSurface)
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
            Text(verbatim: [
                L("proposal.by", detail.authorDisplay),
                detail.committee,
                detail.createdAt.formatted(.relative(presentation: .named)),
            ].joined(separator: " · "))
                .font(Theme.Fonts.meta)
                .foregroundStyle(.secondary)
                .help(detail.author)
        }
    }
}

/// A small rounded label.
struct Pill: View {
    let text: String
    var symbol: String?
    let tint: Color
    let fill: Color
    var mono = false

    var body: some View {
        HStack(spacing: 4) {
            if let symbol { Image(systemName: symbol).imageScale(.small) }
            Text(verbatim: text)
        }
        .font(mono ? Theme.Fonts.chip.monospaced() : Theme.Fonts.chip)
        .foregroundStyle(tint)
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background(fill, in: Capsule())
    }
}

/// A notice over the page: tinted, with its symbol.
struct Notice: View {
    let text: String
    let symbol: String
    let tint: Color
    let fill: Color

    var body: some View {
        HStack(alignment: .top, spacing: Theme.Space.s) {
            Image(systemName: symbol).foregroundStyle(tint)
            Text(verbatim: text)
                .font(Theme.Fonts.row)
                .foregroundStyle(Theme.onSurface)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
        }
        .padding(Theme.Space.m)
        .background(fill, in: RoundedRectangle(cornerRadius: Theme.Radius.code))
    }
}

/// What a decision records if approved.
private struct ResolutionBox: View {
    let text: String
    let committee: String

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.xs) {
            Text(verbatim: L("proposal.resolution"))
                .font(Theme.Fonts.label)
                .foregroundStyle(Theme.primary)
            MarkdownMentionText(text)
                .font(Theme.Fonts.reading)
                .textSelection(.enabled)
                .environment(\.mentionCommittee, committee)
        }
        .padding(Theme.Space.l)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Theme.primaryContainer.opacity(0.45), in: RoundedRectangle(cornerRadius: Theme.Radius.code))
        .overlay(alignment: .leading) {
            Rectangle().fill(Theme.primary).frame(width: 3)
                .clipShape(RoundedRectangle(cornerRadius: 1.5))
        }
        .accessibilityElement(children: .combine)
    }
}

/// A standing order's execution contract: where it runs, when, how intake
/// makes it run, and its whole prompt.
struct OrderContractCard: View {
    let spec: OrderSpecView

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            HStack(spacing: Theme.Space.s) {
                Image(systemName: "clock.arrow.2.circlepath").foregroundStyle(Theme.attention)
                Text(verbatim: L("order.contract")).font(Theme.Fonts.heading)
                Spacer()
                Text(verbatim: spec.name).font(Theme.Fonts.code).foregroundStyle(.secondary)
            }
            Text(verbatim: spec.title).font(Theme.Fonts.text.weight(.medium))
            Grid(alignment: .leading, horizontalSpacing: Theme.Space.l, verticalSpacing: Theme.Space.xs) {
                ContractRow(label: L("order.scope"), value: spec.scopeLabel)
                ContractRow(label: L("order.schedule"), value: spec.scheduleLine)
                ContractRow(label: L("order.intake"), value: spec.intakeLine)
            }
            VStack(alignment: .leading, spacing: Theme.Space.xs) {
                HStack {
                    Text(verbatim: L("order.prompt")).font(Theme.Fonts.label)
                    Spacer()
                    Button {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(spec.prompt, forType: .string)
                    } label: {
                        Label(L("order.copy_prompt"), systemImage: "doc.on.doc")
                    }
                    .buttonStyle(.borderless)
                    .controlSize(.small)
                }
                ScrollView {
                    Text(verbatim: spec.prompt)
                        .font(Theme.Fonts.code)
                        .foregroundStyle(Theme.onSurface)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(Theme.Space.m)
                }
                .frame(minHeight: 80, maxHeight: 320)
                .background(Theme.containerHigh, in: RoundedRectangle(cornerRadius: Theme.Radius.code))
                .accessibilityIdentifier("order-prompt")
            }
        }
        .padding(Theme.Space.l)
        .background(Theme.attentionContainer.opacity(0.5), in: RoundedRectangle(cornerRadius: Theme.Radius.card))
        .overlay(RoundedRectangle(cornerRadius: Theme.Radius.card).strokeBorder(Theme.attention.opacity(0.35)))
    }
}

/// An action proposal's contract: the one exact action approving it hands
/// one seat, its fields, and what the person really approves: the
/// canonical text every Senate surface shows and the seat receives, byte
/// for byte, hidden characters escaped.
struct ActionContractCard: View {
    let spec: ActionSpecView

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            HStack(spacing: Theme.Space.s) {
                Image(systemName: ProposalEffectKind.action.symbol).foregroundStyle(Theme.attention)
                Text(verbatim: L("action.contract")).font(Theme.Fonts.heading)
                Spacer()
                Text(verbatim: spec.action).font(Theme.Fonts.code).foregroundStyle(.secondary)
                    .textSelection(.enabled)
            }
            Grid(alignment: .leading, horizontalSpacing: Theme.Space.l, verticalSpacing: Theme.Space.xs) {
                ForEach(Array(spec.contractRows().enumerated()), id: \.offset) { _, row in
                    ContractRow(label: row.label, value: row.value, mono: true)
                }
                GridRow(alignment: .firstTextBaseline) {
                    Text(verbatim: L("action.params"))
                        .font(Theme.Fonts.meta)
                        .foregroundStyle(.secondary)
                        .gridColumnAlignment(.trailing)
                    VStack(alignment: .leading, spacing: 2) {
                        if spec.params.isEmpty {
                            Text(verbatim: L("action.params_none")).font(Theme.Fonts.row).foregroundStyle(.secondary)
                        }
                        ForEach(spec.params, id: \.key) { param in
                            Text(verbatim: "\(param.key): \(param.value)")
                                .font(Theme.Fonts.code)
                                .textSelection(.enabled)
                        }
                    }
                }
            }
            if spec.expired() {
                Notice(text: L("action.expired_notice"), symbol: "clock.badge.exclamationmark", tint: Theme.danger,
                       fill: Theme.dangerContainer)
            }
            VStack(alignment: .leading, spacing: Theme.Space.xs) {
                HStack {
                    Text(verbatim: L("action.canonical")).font(Theme.Fonts.label)
                    Spacer()
                    Button {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(spec.canonical, forType: .string)
                    } label: {
                        Label(L("action.copy_canonical"), systemImage: "doc.on.doc")
                    }
                    .buttonStyle(.borderless)
                    .controlSize(.small)
                }
                ScrollView {
                    Text(verbatim: spec.canonical)
                        .font(Theme.Fonts.code)
                        .foregroundStyle(Theme.onSurface)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(Theme.Space.m)
                }
                .frame(minHeight: 80, maxHeight: 320)
                .background(Theme.containerHigh, in: RoundedRectangle(cornerRadius: Theme.Radius.code))
                .accessibilityIdentifier("action-canonical")
            }
        }
        .padding(Theme.Space.l)
        .background(Theme.attentionContainer.opacity(0.5), in: RoundedRectangle(cornerRadius: Theme.Radius.card))
        .overlay(RoundedRectangle(cornerRadius: Theme.Radius.card).strokeBorder(Theme.attention.opacity(0.35)))
    }
}

private struct ContractRow: View {
    let label: String
    let value: String
    var mono = false

    var body: some View {
        GridRow {
            Text(verbatim: label)
                .font(Theme.Fonts.meta)
                .foregroundStyle(.secondary)
                .gridColumnAlignment(.trailing)
            Text(verbatim: value)
                .font(mono ? Theme.Fonts.code : Theme.Fonts.row)
                .textSelection(.enabled)
        }
    }
}

/// The agenda a proposal would set.
private struct AgendaSpecCard: View {
    let agenda: AgendaSpecView

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.s) {
            HStack(spacing: Theme.Space.s) {
                Image(systemName: "list.bullet.clipboard").foregroundStyle(Theme.primary)
                Text(verbatim: agenda.title).font(Theme.Fonts.heading)
                Spacer()
                Pill(text: agenda.active ? L("agenda.active") : L("agenda.closed"),
                     tint: agenda.active ? Theme.success : Theme.onSurfaceVariant,
                     fill: agenda.active ? Theme.successContainer : Theme.containerHigh)
                Text(verbatim: agenda.name).font(Theme.Fonts.code).foregroundStyle(.secondary)
            }
            if !agenda.body.isEmpty {
                MarkdownMentionText(agenda.body).font(Theme.Fonts.row)
            }
        }
        .padding(Theme.Space.l)
        .background(Theme.container, in: RoundedRectangle(cornerRadius: Theme.Radius.card))
    }
}

/// The order whose run opened it, and the intake matters it answers.
private struct ProvenanceLine: View {
    let detail: ProposalDetailView

    var body: some View {
        let parts = [
            detail.originOrder.map { order in
                detail.originOrderRev.map { L("proposal.origin_rev", order, Int64($0)) } ?? L("proposal.origin", order)
            },
            detail.matters.isEmpty ? nil : L("proposal.matters", detail.matters.joined(separator: ", ")),
        ].compactMap { $0 }
        Text(verbatim: parts.joined(separator: " · "))
            .font(Theme.Fonts.meta)
            .foregroundStyle(.secondary)
            .textSelection(.enabled)
    }
}

/// How the person resolved it.
private struct VoteLine: View {
    let vote: ProposalVoteView

    var body: some View {
        let text = vote.approved
            ? L("proposal.approved_by", vote.by)
            : vote.reason.map { L("proposal.rejected_by_reason", vote.by, $0) } ?? L("proposal.rejected_by", vote.by)
        Notice(text: text, symbol: vote.approved ? "checkmark.seal.fill" : "xmark.seal.fill",
               tint: vote.approved ? Theme.success : Theme.danger,
               fill: vote.approved ? Theme.successContainer : Theme.dangerContainer)
    }
}

/// An open proposal in Needs You: what it is, where, its revision; the row
/// opens the reader.
struct ProposalRow: View {
    let store: CoreStore
    let proposal: ProposalSummaryView

    var body: some View {
        Button {
            store.openProposal(committee: proposal.committee, root: proposal.rootSeq)
        } label: {
            VStack(alignment: .leading, spacing: 3) {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Image(systemName: proposal.effectKind.symbol)
                        .font(.system(size: 13))
                        .foregroundStyle(Theme.attention)
                        .frame(width: 16)
                    Text(verbatim: proposal.title)
                        .font(Theme.Fonts.text.weight(.semibold))
                        .foregroundStyle(Theme.onSurface)
                        .lineLimit(1)
                    Spacer(minLength: 0)
                    Pill(text: proposal.effectKind.title, tint: Theme.primary, fill: Theme.primaryContainer)
                }
                Text(verbatim: [
                    proposal.committee,
                    "#\(proposal.rootSeq)",
                    L("proposal.awaiting_vote"),
                    proposal.revisionBadge,
                    L("proposal.by", proposal.authorDisplay),
                ].joined(separator: " · "))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .padding(.leading, 22)
            }
            .padding(.horizontal, Theme.Space.m)
            .padding(.vertical, 8)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityElement(children: .ignore)
        .accessibilityAddTraits(.isButton)
        .accessibilityLabel(proposal.title)
        .accessibilityValue([proposal.effectKind.title, proposal.committee, L("proposal.awaiting_vote")]
            .joined(separator: ", "))
        .accessibilityIdentifier("proposal:\(proposal.committee):\(proposal.rootSeq)")
    }
}
