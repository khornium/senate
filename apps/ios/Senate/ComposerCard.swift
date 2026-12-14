import SenateCore
import SwiftUI
import UIKit

// The floating composer, after the Mac's input bar
// (apps/macos/Senate/UnifiedInputBar.swift): one Liquid Glass card, two
// rows — the editor across the top (attachments above it), the controls
// below (`+`, `@`, Say | Ask, a caption, Send) — centred at the composer's
// width over the conversation, which scrolls on behind it. What concerns
// the page stands just above it (a permission prompt, the working verb, a
// thread's actions); an `@` word opens a completion list over its corner.

// MARK: - Mentions

/// Someone `@` can name: a senator on the committee (the chair first), the
/// committee's chair, the Speaker, the whole committee, a live senator
/// elsewhere.
struct MentionCandidate: Identifiable, Equatable {
    enum Role: Equatable {
        case chair, senator, speaker, committee, elsewhere

        var symbol: String {
            switch self {
            case .chair: "crown"
            case .senator: "person"
            case .speaker: "building.columns"
            case .committee: "person.3"
            case .elsewhere: "person.crop.circle.badge.questionmark"
            }
        }

        var tint: Color {
            switch self {
            case .chair: Theme.speaker
            case .speaker: Theme.speaker
            case .committee: Theme.committee
            case .senator, .elsewhere: Theme.agent
            }
        }
    }

    /// What goes into the text (`[senator::id]`, `[chair]`, `[speaker]`,
    /// `[committee]`): the core's own mention grammar.
    let insert: String
    let name: String
    let detail: String?
    let role: Role
    /// Matched by prefix as well as the name: committee, runtime, id.
    let keywords: [String]

    var id: String { insert }
}

/// The `@` word the cursor is in, and what picking a name does to the text.
enum ComposerMentions {
    /// `@query` in the text: from an `@` at the start, after whitespace, or
    /// right after a non-ASCII character (`请@架构师`) to the end of that
    /// word, in UTF-16 offsets. Never inside an address (`a@b`).
    struct Token: Equatable {
        let range: NSRange
        let query: String
    }

    static func token(in text: String, cursor: Int?) -> Token? {
        let string = text as NSString
        let cursor = min(max(cursor ?? string.length, 0), string.length)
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
        return Token(range: NSRange(location: start, length: end - start), query: query)
    }

    /// The candidates `query` matches, best first: a name that starts with
    /// it, a name that has it, then a keyword that starts with it.
    static func filter(_ candidates: [MentionCandidate], query: String, limit: Int = 6) -> [MentionCandidate] {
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

    /// The text with `token` replaced by the candidate's mention and a
    /// space, and where the cursor goes (UTF-16).
    static func accept(_ candidate: MentionCandidate, token: Token, in text: String) -> (text: String, cursor: Int) {
        let string = text as NSString
        var insert = candidate.insert
        let after = token.range.location + token.range.length
        let nextIsSpace = after < string.length
            && (UnicodeScalar(string.character(at: after)).map { CharacterSet.whitespacesAndNewlines.contains($0) } ?? false)
        if !nextIsSpace { insert += " " }
        let replaced = string.replacingCharacters(in: token.range, with: insert)
        return (replaced, token.range.location + (insert as NSString).length + (nextIsSpace ? 1 : 0))
    }

    /// Who can be named from a page on `committee`: its senators (the
    /// chair first), `[chair]`, `[speaker]`, `[committee]`, then live
    /// senators on other committees.
    static func candidates(groups: [SessionGroup], committee: String?, roster: RosterCommittee?) -> [MentionCandidate] {
        var out: [MentionCandidate] = []
        var seen = Set<String>()
        func add(_ c: MentionCandidate) {
            if seen.insert(c.insert).inserted { out.append(c) }
        }
        let here = groups.first { $0.committee != nil && $0.committee == committee }?.sessions ?? []
        let members = here.filter(\.active).sorted { a, b in
            if a.chair != b.chair { return a.chair }
            return a.shortName.localizedStandardCompare(b.shortName) == .orderedAscending
        }
        for line in members {
            add(MentionCandidate(insert: line.mention, name: line.shortName, detail: line.committee,
                                 role: line.chair ? .chair : .senator,
                                 keywords: [line.runtime, line.committee ?? "", A2A.bare(line.mention)]))
        }
        if let committee {
            let chair = roster?.chairDisplayName.map { String(localized: "chair · \($0)") } ?? String(localized: "chair")
            add(MentionCandidate(insert: "[chair]", name: "chair", detail: chair == "chair" ? committee : chair,
                                 role: .chair, keywords: ["chair", committee]))
        }
        add(MentionCandidate(insert: "[speaker]", name: "speaker", detail: String(localized: "the Speaker"),
                             role: .speaker, keywords: ["speaker"]))
        if let committee {
            add(MentionCandidate(insert: "[committee]", name: "committee", detail: committee,
                                 role: .committee, keywords: ["committee", "all", committee]))
        }
        let others = groups.filter { $0.committee != committee }.flatMap(\.sessions)
            .filter(\.active)
            .sorted { $0.lastActivity > $1.lastActivity }
        for line in others {
            add(MentionCandidate(insert: line.mention, name: line.shortName, detail: line.committee,
                                 role: .elsewhere, keywords: [line.runtime, line.committee ?? "", A2A.bare(line.mention)]))
        }
        return out
    }
}

// MARK: - The dock

/// The page's bottom inset: what stands above the card (`accessory`) and
/// the card, centred at the composer's width with 12 at the sides on a
/// narrow pane (20 on a wide one), 8 above the bottom edge. No bar behind
/// it: the conversation shows through.
struct ComposerDock<Accessory: View, Card: View>: View {
    @ViewBuilder var accessory: Accessory
    @ViewBuilder var card: Card
    @State private var width: CGFloat = 0

    /// Narrower than this, 12 at the sides; else 20.
    static var narrowWidth: CGFloat { 520 }

    static func margin(width: CGFloat) -> CGFloat {
        width > 0 && width < narrowWidth ? 12 : 20
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            accessory
            card
        }
        .frame(maxWidth: Theme.composerWidth, alignment: .leading)
        .padding(.horizontal, Self.margin(width: width))
        .padding(.top, 6)
        .padding(.bottom, 8)
        .frame(maxWidth: .infinity)
        .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { width = $0 }
    }
}

extension ComposerDock where Accessory == EmptyView {
    init(@ViewBuilder card: () -> Card) {
        self.init(accessory: { EmptyView() }, card: card)
    }
}

// MARK: - The card

/// Say or Ask: a note dropped into the session, or a question it answers
/// in a thread.
enum ComposerMode: String, CaseIterable, Identifiable {
    case say, ask

    var id: String { rawValue }

    var title: String {
        switch self {
        case .say: String(localized: "Say")
        case .ask: String(localized: "Ask")
        }
    }

    var symbol: String {
        switch self {
        case .say: "bubble.left"
        case .ask: "questionmark.bubble"
        }
    }
}

/// What the `+` menu offers: photos, files or a folder, the image on the
/// clipboard.
struct ComposerAttach {
    let photos: () -> Void
    let files: () -> Void
    let paste: () -> Void
}

/// One glass card, two rows (see the file's head).
struct ComposerCard: View {
    @Binding var text: String
    let placeholder: String
    /// The device may write here (its grant) and the page takes a note.
    var enabled = true
    /// Why it cannot send, or what it is doing: one quiet line by Send.
    var caption: String? = nil
    var mode: Binding<ComposerMode>? = nil
    var attachments: Binding<[Attachment]>? = nil
    var upload: UploadMeter? = nil
    var attach: ComposerAttach? = nil
    var mentions: [MentionCandidate] = []
    /// Send what is written; true when it went (the text is then cleared
    /// by the caller).
    let send: () async -> Void

    @State private var sending = false
    @State private var selection: TextSelection?
    @State private var dismissedMention: Int?
    @State private var picked = 0
    @FocusState private var focused: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    static let cornerRadius: CGFloat = 22

    private var files: [Attachment] { attachments?.wrappedValue ?? [] }
    private var uploading: Bool { upload?.running ?? false }

    private var ready: Bool {
        enabled && !sending && !uploading
            && (!text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !files.isEmpty)
    }

    /// The cursor, in UTF-16 (the end when the field has no selection).
    private var cursor: Int? {
        guard let selection, case let .selection(range) = selection.indices, range.isEmpty,
              range.lowerBound <= text.endIndex else { return nil }
        return range.lowerBound.utf16Offset(in: text)
    }

    private var completion: (token: ComposerMentions.Token, candidates: [MentionCandidate])? {
        guard focused, !mentions.isEmpty, let token = ComposerMentions.token(in: text, cursor: cursor),
              dismissedMention != token.range.location else { return nil }
        let candidates = ComposerMentions.filter(mentions, query: token.query)
        return candidates.isEmpty ? nil : (token, candidates)
    }

    var body: some View {
        let completion = completion
        VStack(alignment: .leading, spacing: 8) {
            if let attachments, !attachments.wrappedValue.isEmpty {
                AttachmentStrip(attachments: attachments, disabled: uploading)
            }
            if let upload, upload.running {
                UploadProgressView(meter: upload)
            }
            TextField(placeholder, text: $text, selection: $selection, axis: .vertical)
                .lineLimit(1...6)
                .font(Theme.Fonts.reading)
                .padding(.horizontal, 2)
                .focused($focused)
                .disabled(!enabled)
                .submitLabel(.return)
                .accessibilityIdentifier("composer-text")
            controls
        }
        .padding(.horizontal, 14)
        .padding(.top, 12)
        .padding(.bottom, 8)
        .frame(maxWidth: Theme.composerWidth)
        .floatingGlass(in: RoundedRectangle(cornerRadius: Self.cornerRadius, style: .continuous))
        // A zero-height anchor on the card's top edge; the list stands on
        // it, 8 above, over the page.
        .overlay(alignment: .topLeading) {
            Color.clear
                .frame(height: 0)
                .overlay(alignment: .bottomLeading) {
                    if let completion {
                        MentionPopup(candidates: completion.candidates, selected: min(picked, completion.candidates.count - 1)) {
                            accept($0, token: completion.token)
                        }
                        .padding(.leading, 6)
                        .padding(.bottom, 8)
                        .transition(.opacity)
                    }
                }
        }
        .animation(reduceMotion ? nil : .snappy(duration: 0.16), value: completion?.candidates.map(\.id))
        .onChange(of: text) { picked = 0 }
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("composer-card")
    }

    private var controls: some View {
        HStack(spacing: 4) {
            if let attach, attachments != nil {
                Menu {
                    Button(String(localized: "Photos…"), systemImage: "photo.on.rectangle", action: attach.photos)
                    Button(String(localized: "Files or Folder…"), systemImage: "folder", action: attach.files)
                    Button(String(localized: "Paste Image"), systemImage: "doc.on.clipboard", action: attach.paste)
                        .disabled(!UIPasteboard.general.hasImages)
                } label: {
                    roundIcon("plus")
                }
                .disabled(!enabled || uploading)
                .accessibilityLabel(String(localized: "Attach"))
            }
            if !mentions.isEmpty {
                Button { insertAt() } label: { roundIcon("at") }
                    .buttonStyle(.plain)
                    .disabled(!enabled)
                    .accessibilityLabel(String(localized: "Mention"))
            }
            if let mode {
                ModePill(mode: mode)
                    .disabled(!enabled)
            }
            Spacer(minLength: 8)
            if let caption = enabled ? caption : (caption ?? String(localized: "This device may only read here.")) {
                Text(verbatim: caption)
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            sendButton
        }
    }

    private func roundIcon(_ symbol: String) -> some View {
        Image(systemName: symbol)
            .font(.system(size: 14, weight: .medium))
            .foregroundStyle(Theme.onSurfaceVariant)
            .frame(width: 28, height: 28)
            .background(Theme.containerHigh.opacity(0.6), in: Circle())
            .frame(width: 36, height: 36)
            .contentShape(Rectangle())
    }

    private var sendButton: some View {
        Button {
            guard ready else { return }
            Task {
                sending = true
                await send()
                sending = false
            }
        } label: {
            Group {
                if sending || uploading {
                    ProgressView().controlSize(.small)
                } else {
                    Image(systemName: "arrow.up")
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(ready ? Theme.onPrimary : Theme.onSurfaceVariant)
                }
            }
            .frame(width: 32, height: 32)
            .background(ready ? Theme.primary : Theme.containerHigh, in: Circle())
            .contentShape(Circle())
        }
        .buttonStyle(.plain)
        .disabled(!ready)
        .keyboardShortcut(.return, modifiers: .command)
        .accessibilityLabel(String(localized: "Send"))
        .accessibilityIdentifier("composer-send")
    }

    /// `@` at the cursor (a space before it when the word goes on), and
    /// the keyboard: the list opens on it.
    private func insertAt() {
        let string = text as NSString
        let at = min(cursor ?? string.length, string.length)
        let needsSpace = at > 0
            && !(UnicodeScalar(string.character(at: at - 1)).map { CharacterSet.whitespacesAndNewlines.contains($0) } ?? true)
        let insert = needsSpace ? " @" : "@"
        text = string.replacingCharacters(in: NSRange(location: at, length: 0), with: insert)
        let offset = at + (insert as NSString).length
        selection = TextSelection(insertionPoint: String.Index(utf16Offset: offset, in: text))
        dismissedMention = nil
        focused = true
    }

    private func accept(_ candidate: MentionCandidate, token: ComposerMentions.Token) {
        let (next, offset) = ComposerMentions.accept(candidate, token: token, in: text)
        text = next
        selection = TextSelection(insertionPoint: String.Index(utf16Offset: min(offset, (next as NSString).length), in: next))
        dismissedMention = nil
    }
}

/// The `@` completion list: a glass column of names over the card's corner.
struct MentionPopup: View {
    let candidates: [MentionCandidate]
    let selected: Int
    let pick: (MentionCandidate) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            ForEach(Array(candidates.enumerated()), id: \.element.id) { index, candidate in
                Button { pick(candidate) } label: {
                    HStack(spacing: 8) {
                        Image(systemName: candidate.role.symbol)
                            .foregroundStyle(candidate.role.tint)
                            .frame(width: 20)
                        Text(verbatim: candidate.name)
                            .foregroundStyle(Theme.onSurface)
                            .lineLimit(1)
                        if let detail = candidate.detail {
                            Text(verbatim: detail)
                                .foregroundStyle(Theme.onSurfaceVariant)
                                .lineLimit(1)
                        }
                        Spacer(minLength: 0)
                    }
                    .font(.callout)
                    .padding(.horizontal, 10)
                    .frame(minHeight: 36)
                    .background(index == selected ? Theme.primary.opacity(0.14) : .clear,
                                in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel(candidate.detail.map { "\(candidate.name), \($0)" } ?? candidate.name)
            }
        }
        .padding(6)
        .frame(width: 280, alignment: .leading)
        .floatingGlass(in: RoundedRectangle(cornerRadius: 16, style: .continuous))
        .accessibilityElement(children: .contain)
        .accessibilityLabel(String(localized: "Mention"))
        .accessibilityIdentifier("mention-completion")
    }
}

/// Say | Ask as one capsule: a menu that names the mode, tinted while
/// asking.
struct ModePill: View {
    @Binding var mode: ComposerMode

    var body: some View {
        Menu {
            Picker(String(localized: "Mode"), selection: $mode) {
                ForEach(ComposerMode.allCases) { m in
                    Label(m.title, systemImage: m.symbol).tag(m)
                }
            }
        } label: {
            HStack(spacing: 4) {
                Image(systemName: mode.symbol)
                Text(mode.title)
                Image(systemName: "chevron.up.chevron.down")
                    .font(.system(size: 8, weight: .bold))
                    .opacity(0.7)
            }
            .font(.footnote.weight(.medium))
            .foregroundStyle(mode == .ask ? Theme.onPrimaryContainer : Theme.onSurfaceVariant)
            .padding(.horizontal, 10)
            .frame(height: 28)
            .background(mode == .ask ? Theme.primaryContainer : Theme.containerHigh.opacity(0.6), in: Capsule())
            .frame(minHeight: 36)
            .contentShape(Rectangle())
        }
        .accessibilityLabel(String(localized: "Mode: \(mode.title)"))
        .accessibilityIdentifier("composer-mode")
    }
}

/// While a session works: its ring and the working verb, quiet, above the
/// card.
struct WorkingLine: View {
    let seed: String

    var body: some View {
        HStack(spacing: 7) {
            WorkingRing(size: 11, tint: Theme.success)
            WorkingVerbText(seed: seed)
                .font(Theme.Fonts.meta)
                .foregroundStyle(Theme.onSurfaceVariant)
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 5)
        .floatingGlass(in: Capsule())
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("session-working")
    }
}
