import SwiftUI
import SenateCore

/// A committee member, with a session link when the session is on this Mac.
struct MemberRow: View {
    let member: RosterMember
    let session: SessionLine?
    let chair: Bool
    let secretarySessionID: String?
    var selected = false
    /// Compact inspector typography (`11.5pt` name, `10.5pt` metadata) when
    /// rendered inside the narrow Inspector panel.
    var compact = false
    let openSession: (String) -> Void
    @State private var hovered = false
    @Environment(\.controlActiveState) private var controlActiveState
    @Environment(\.colorSchemeContrast) private var contrast

    private var mention: String { "[senator::\(member.senatorId)]" }
    private var presence: String { L(member.active ? "a11y.online" : "roster.inactive") }

    private var metadata: String {
        [session?.statusLabel ?? member.statusTitle ?? member.sessionState, session?.branch]
            .compactMap { $0 }
            .filter { !$0.isEmpty }
            .joined(separator: " · ")
    }

    var body: some View {
        Group {
            if let session {
                Button {
                    openSession(session.sessionId)
                } label: {
                    row
                }
                .buttonStyle(.plain)
                .onHover { hovered = $0 }
            } else {
                row
            }
        }
        .help(metadata.isEmpty ? mention : "\(mention) · \(metadata)")
        .accessibilityCustomContent(Text(verbatim: L("a11y.ids")), Text(verbatim: member.senatorId))
        .contextMenu {
            if let session {
                Button(L("approvals.open_session")) { openSession(session.sessionId) }
                if let alias = session.hosted?.label, Mentions.isAlias(alias) {
                    Button(L("copy.senator_alias")) { Mentions.copyText(alias) }
                }
            }
            Button(L("mention.copy", mention)) { Mentions.copyText(mention) }
        }
    }

    private var row: some View {
        let detail = metadata
        let active = controlActiveState != .inactive
        let emphasized = selected && active
        let nameFont: Font = compact ? Theme.Fonts.Inspector.row : Theme.Fonts.row
        let metaFont: Font = compact ? Theme.Fonts.Inspector.meta : Theme.Fonts.meta
        let selectedFg = Theme.onSelection(active: true)
        let selectedSecondary = selectedFg.opacity(contrast == .increased ? 1.0 : 0.92)
        return HStack(spacing: compact ? 6 : 7) {
            if let session {
                SessionMark(runtime: session.runtime, status: session.status)
                    .environment(\.backgroundProminence, emphasized ? .increased : .standard)
            } else {
                StatusDot(online: member.active, size: 7)
                    .frame(width: 20, height: 20)
                    .accessibilityHidden(true)
            }
            HStack(spacing: Theme.Space.xs) {
                Text(verbatim: member.displayName)
                    .font(nameFont.weight(member.active ? .medium : .regular))
                    .foregroundStyle(emphasized ? selectedFg : (member.active ? Theme.onSurface : Theme.onSurfaceVariant))
                    .lineLimit(1)
                if chair {
                    Image(systemName: "crown")
                        .foregroundStyle(emphasized ? selectedFg : Theme.attention)
                        .accessibilityLabel(L("committees.chair"))
                        .help(L("committees.chair"))
                }
                if let session, session.sessionId == secretarySessionID {
                    Image(systemName: "sparkles")
                        .foregroundStyle(emphasized ? selectedFg : Theme.primary)
                        .accessibilityLabel(L("inspector.role_secretary"))
                        .help(L("inspector.role_secretary"))
                }
                if session?.status == .needsYou {
                    Image(systemName: "hand.raised.fill")
                        .foregroundStyle(emphasized ? selectedFg : Theme.attention)
                        .accessibilityHidden(true)
                }
            }
            .font(.system(size: 10, weight: .medium))
            if !detail.isEmpty {
                Text(verbatim: "· \(detail)")
                    .font(metaFont)
                    .foregroundStyle(emphasized ? selectedSecondary : Theme.onSurfaceVariant)
                    .lineLimit(1)
                    .layoutPriority(-1)
            }
            Spacer(minLength: 0)
            Group {
                if let session {
                    Ago(date: session.lastActivity)
                } else {
                    Text(verbatim: presence)
                }
            }
            .font(metaFont)
            .foregroundStyle(emphasized ? selectedSecondary : Theme.onSurfaceVariant)
            .lineLimit(1)
            .layoutPriority(1)
        }
        .padding(.horizontal, Theme.Space.xs)
        .padding(.vertical, 4)
        .background(
            selected ? Theme.selection(active: active) : hovered ? Theme.containerHigh : .clear,
            in: RoundedRectangle(cornerRadius: 6)
        )
        .contentShape(Rectangle())
        .accessibilityElement(children: .combine)
    }
}
