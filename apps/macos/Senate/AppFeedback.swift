import SwiftUI

struct AppToast: Identifiable {
    enum Kind {
        case info, warning, error

        var symbol: String {
            switch self {
            case .info: "info.circle"
            case .warning: "exclamationmark.triangle"
            case .error: "exclamationmark.circle"
            }
        }

        var color: Color {
            switch self {
            case .info: Theme.primary
            case .warning: Theme.attention
            case .error: .red
            }
        }
    }

    let kind: Kind
    let message: String
    let id = UUID()
}

struct AppToastView: View {
    let toast: AppToast
    let dismiss: () -> Void
    @State private var remaining: Duration = .seconds(6)
    @State private var deadline: ContinuousClock.Instant?
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency
    @Environment(\.accessibilityVoiceOverEnabled) private var voiceOverEnabled

    /// Error toasts (and all toasts under VoiceOver) stay until dismissed so
    /// time-boxed UI never drops an actionable error before it is read.
    private var autoDismisses: Bool {
        toast.kind != .error && !voiceOverEnabled
    }

    var body: some View {
        let content = HStack(spacing: Theme.Space.s) {
            Image(systemName: toast.kind.symbol)
                .foregroundStyle(toast.kind.color)
                .accessibilityHidden(true)
            Text(verbatim: toast.message)
                .font(Theme.Fonts.text)
                .lineLimit(2)
            if toast.kind == .error {
                CopyButton(text: toast.message, label: L("feedback.copy"), side: 24)
                    .buttonStyle(.borderless)
            }
            action("a11y.dismiss", symbol: "xmark", perform: dismiss)
        }
        .padding(.leading, Theme.Space.m)
        .padding(.trailing, Theme.Space.s)
        .padding(.vertical, Theme.Space.xs)
        Group {
            if reduceTransparency {
                content
                    .background(Theme.bright, in: Capsule())
                    .overlay { Capsule().strokeBorder(Theme.outline, lineWidth: 0.5).allowsHitTesting(false) }
            } else {
                content
                    .glassEffect(.regular, in: .capsule)
            }
        }
        .shadow(color: .black.opacity(0.15), radius: 8, y: 3)
        .contentShape(Capsule())
        .onHover { hovering in
            guard autoDismisses else { return }
            if hovering, let deadline {
                remaining = max(.zero, ContinuousClock.now.duration(to: deadline))
                self.deadline = nil
            } else if !hovering, deadline == nil {
                deadline = .now + remaining
            }
        }
        .onAppear {
            if autoDismisses { deadline = .now + remaining }
        }
        .onChange(of: voiceOverEnabled) { _, enabled in
            if enabled {
                deadline = nil
            } else if autoDismisses && deadline == nil {
                deadline = .now + remaining
            }
        }
        .task(id: toast.id) {
            // Heard at once, wherever VoiceOver is.
            AccessibilityNotification.Announcement(toast.message).post()
        }
        .task(id: deadline) { [deadline] in
            guard autoDismisses, let deadline else { return }
            do { try await ContinuousClock().sleep(until: deadline) } catch { return }
            guard !Task.isCancelled, self.deadline == deadline, autoDismisses else { return }
            dismiss()
        }
    }

    private func action(_ key: String, symbol: String, perform: @escaping () -> Void) -> some View {
        Button(action: perform) {
            Image(systemName: symbol)
                .frame(width: 24, height: 24)
                .contentShape(Rectangle())
        }
        .buttonStyle(.borderless)
        .help(L(key))
        .accessibilityLabel(L(key))
    }
}

/// A copy icon that turns into a checkmark for a moment once copied, and
/// says so to VoiceOver. Font, tint and button style are the caller's.
struct CopyButton: View {
    let text: String
    let label: String
    /// A square hit area this wide; defaults to 24 pt to stay above macOS's 20 pt floor.
    var side: CGFloat? = 24
    @State private var copied = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        Button {
            Mentions.copyText(text)
            withAnimation(reduceMotion ? nil : .default) { copied = true }
            AccessibilityNotification.Announcement(L("feedback.copied")).post()
        } label: {
            Image(systemName: copied ? "checkmark" : "doc.on.doc")
                .contentTransition(.symbolEffect(.replace))
                .frame(width: side, height: side)
                .contentShape(Rectangle())
        }
        .help(label)
        .accessibilityLabel(label)
        .task(id: copied) {
            guard copied else { return }
            try? await Task.sleep(for: .seconds(1.5))
            withAnimation(reduceMotion ? nil : .default) { copied = false }
        }
    }
}

struct CoreWarningToolbarItem: View {
    let store: CoreStore
    let message: String
    @State private var showing = false

    var body: some View {
        Button { showing.toggle() } label: {
            Label(L("feedback.core_warning"), systemImage: "exclamationmark.triangle")
                .foregroundStyle(Theme.attention)
        }
        .help(L("feedback.core_warning"))
        .popover(isPresented: $showing, arrowEdge: .bottom) {
            VStack(alignment: .leading, spacing: Theme.Space.m) {
                Text(verbatim: L("feedback.core_warning"))
                    .font(.headline)
                ViewThatFits(in: .vertical) {
                    warningText.fixedSize(horizontal: false, vertical: true)
                    ScrollView { warningText }
                }
                .frame(maxHeight: 180, alignment: .topLeading)
                HStack {
                    Button(L("feedback.copy")) { Mentions.copyText(message) }
                    Spacer()
                    Button(L("feedback.retry")) {
                        showing = false
                        store.refresh()
                    }
                    Button(L("a11y.dismiss")) {
                        showing = false
                        store.dismissCoreError()
                    }
                }
            }
            .padding(Theme.Space.l)
            .frame(width: 360)
        }
    }

    private var warningText: some View {
        Text(verbatim: message)
            .textSelection(.enabled)
            .frame(maxWidth: .infinity, alignment: .leading)
    }
}
