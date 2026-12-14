import AppKit
import SwiftTerm
import SwiftUI
import SenateCore

/// Resolves a `TerminalCommand` from `AppCoreProtocol.attachTerminal(label:)`
/// into an executable, argument vector, and environment for `LocalProcessTerminalView`.
struct EmbeddedTerminalCommand: Equatable, Sendable {
    let executable: String
    let args: [String]
    let environment: [String]
    let currentDirectory: String?

    nonisolated static func resolve(
        _ command: TerminalCommand,
        baseEnvironment: [String: String] = ProcessInfo.processInfo.environment,
        isExecutable: (String) -> Bool = { FileManager.default.isExecutableFile(atPath: $0) }
    ) -> EmbeddedTerminalCommand? {
        var env = baseEnvironment
        for entry in SwiftTerm.Terminal.getEnvironmentVariables(termName: "xterm-256color") {
            if let eq = entry.firstIndex(of: "=") {
                let key = String(entry[..<eq])
                let val = String(entry[entry.index(after: eq)...])
                // Preserve base PATH/LANG if already set, but enforce terminal capabilities.
                if key == "TERM" || key == "COLORTERM" || env[key] == nil {
                    env[key] = val
                }
            }
        }
        env["TERM"] = "xterm-256color"
        env["COLORTERM"] = "truecolor"
        if let senateHome = parseSenateHome(from: command.shellLine), !senateHome.isEmpty {
            env["SENATE_HOME"] = senateHome
        }
        let envArray = env.keys.sorted().map { "\($0)=\(env[$0] ?? "")" }

        if let first = command.argv.first, first.hasPrefix("/"), isExecutable(first) {
            return EmbeddedTerminalCommand(
                executable: first,
                args: Array(command.argv.dropFirst()),
                environment: envArray,
                currentDirectory: command.cwd
            )
        }
        if !command.shellLine.isEmpty {
            return EmbeddedTerminalCommand(
                executable: "/bin/zsh",
                args: ["-l", "-c", "exec \(command.shellLine)"],
                environment: envArray,
                currentDirectory: command.cwd
            )
        }
        if let first = command.argv.first, !first.isEmpty {
            return EmbeddedTerminalCommand(
                executable: "/usr/bin/env",
                args: command.argv,
                environment: envArray,
                currentDirectory: command.cwd
            )
        }
        return nil
    }

    /// Extracts `SENATE_HOME=<value>` from `TerminalCommand.shellLine` if present.
    nonisolated static func parseSenateHome(from shellLine: String) -> String? {
        let prefix = "SENATE_HOME="
        let trimmed = shellLine.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.hasPrefix(prefix) else { return nil }
        let rest = trimmed.dropFirst(prefix.count)
        guard let first = rest.first else { return nil }
        if first == "'" {
            // POSIX single-quoted string with `'\''` for embedded single quotes.
            var value = ""
            var i = rest.index(after: rest.startIndex)
            while i < rest.endIndex {
                if rest[i] == "'" {
                    let after = rest.index(after: i)
                    if rest[after...].hasPrefix("\\''") {
                        value.append("'")
                        i = rest.index(after, offsetBy: 3)
                        continue
                    }
                    return value
                }
                value.append(rest[i])
                i = rest.index(after: i)
            }
            return value
        }
        return String(rest.prefix { !$0.isWhitespace })
    }
}

/// Owns a session's `LocalProcessTerminalView` and attached `senate attach` child process
/// so toggling between Conversation and Terminal keeps the session alive, while switching
/// away from the session or closing the view terminates cleanly.
@Observable
@MainActor
final class EmbeddedTerminalController: NSObject, LocalProcessTerminalViewDelegate {
    enum State: Equatable {
        case idle
        case running
        case exited(Int32?)
        case failed(String)
    }

    private(set) var state: State = .idle
    private(set) var viewGeneration = 0
    /// Files and pictures dropped on the terminal, and screenshots pasted:
    /// a session on this Mac gets a dropped file's own path, one elsewhere
    /// the path it was uploaded to.
    let drops: TerminalDrops = {
        let drops = TerminalDrops()
        drops.uploadsFiles = false
        return drops
    }()
    @ObservationIgnored private var terminalView: LocalProcessTerminalView?
    @ObservationIgnored private var activeLabel: String?
    @ObservationIgnored private var paneActive = false
    @ObservationIgnored private var fontScale: Double = AppModel.defaultTextZoom
    @ObservationIgnored nonisolated(unsafe) private var focusObservers: [NSObjectProtocol] = []

    deinit {
        for observer in focusObservers {
            NotificationCenter.default.removeObserver(observer)
        }
    }

    private func installFocusObservers() {
        guard focusObservers.isEmpty else { return }
        let names: [NSNotification.Name] = [
            NSApplication.didBecomeActiveNotification,
            NSApplication.didResignActiveNotification,
            NSWindow.didBecomeKeyNotification,
            NSWindow.didResignKeyNotification,
        ]
        focusObservers = names.map { name in
            NotificationCenter.default.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
                Task { @MainActor [weak self] in
                    self?.syncTerminalFocus()
                }
            }
        }
    }

    private func removeFocusObservers() {
        for observer in focusObservers {
            NotificationCenter.default.removeObserver(observer)
        }
        focusObservers.removeAll()
    }

    private func syncTerminalFocus() {
        guard let view = terminalView, state == .running else { return }
        let focused = paneActive && NSApp.isActive && (view.window?.isKeyWindow ?? false)
        view.getTerminal().setTerminalFocus(focused)
    }

    func makeOrReuseTerminalView() -> LocalProcessTerminalView {
        if let terminalView { return terminalView }
        let view = DropLocalTerminalView(frame: .zero)
        view.drops = drops
        drops.view = view
        drops.accepting = { [weak self] in self?.state == .running }
        // SwiftTerm supplies its own AppKit scroller, outside SwiftUI's environment.
        view.subviews.compactMap { $0 as? NSScroller }.first?.isHidden = true
        view.font = Self.font(for: fontScale)
        view.nativeBackgroundColor = NSColor(srgbRed: 0.09, green: 0.09, blue: 0.10, alpha: 1)
        view.nativeForegroundColor = NSColor(srgbRed: 0.93, green: 0.93, blue: 0.94, alpha: 1)
        view.caretColor = NSColor(srgbRed: 0.65, green: 0.72, blue: 1.0, alpha: 1)
        view.optionAsMetaKey = true
        view.allowMouseReporting = true
        view.processDelegate = self
        terminalView = view
        installFocusObservers()
        return view
    }

    /// `uploadsFiles`: the session runs on another machine, so dropped
    /// files go to its drops there rather than typed as this Mac's paths.
    func ensureStarted(core: (any AppCoreProtocol)?, label: String, sessionId: String? = nil,
                       uploadsFiles: Bool = false) {
        if let sessionId {
            drops.sessionId = sessionId
            drops.core = { core }
            drops.uploadsFiles = uploadsFiles
        }
        if activeLabel == label, state == .running {
            return
        }
        if activeLabel != nil, activeLabel != label {
            terminate()
        }
        guard let core else {
            state = .failed(LFallback("session.terminal_unavailable", "Daemon connection unavailable."))
            return
        }
        do {
            let command = try core.attachTerminal(label: label)
            guard let resolved = EmbeddedTerminalCommand.resolve(command) else {
                state = .failed(LFallback("session.terminal_unavailable", "No terminal command available."))
                return
            }
            let view = makeOrReuseTerminalView()
            activeLabel = label
            state = .running
            view.startProcess(
                executable: resolved.executable,
                args: resolved.args,
                environment: resolved.environment,
                execName: nil,
                currentDirectory: resolved.currentDirectory
            )
        } catch {
            activeLabel = nil
            state = .failed(describe(error))
        }
    }

    func setFontScale(_ scale: Double) {
        let clamped = AppModel.clampTextZoom(scale)
        guard abs(clamped - fontScale) > 0.001 else { return }
        fontScale = clamped
        terminalView?.font = Self.font(for: clamped)
    }

    private static func font(for scale: Double) -> NSFont {
        let size = (13.0 * scale * 2.0).rounded() / 2.0
        return NSFont.monospacedSystemFont(ofSize: size, weight: .regular)
    }

    func reconnect(core: (any AppCoreProtocol)?, label: String, sessionId: String? = nil,
                   uploadsFiles: Bool = false) {
        terminate()
        ensureStarted(core: core, label: label, sessionId: sessionId, uploadsFiles: uploadsFiles)
        setFocused(true)
    }

    func setFocused(_ focused: Bool) {
        paneActive = focused
        guard let view = terminalView else { return }
        if let window = view.window {
            if focused {
                if window.firstResponder !== view {
                    window.makeFirstResponder(view)
                }
            } else if window.firstResponder === view {
                window.makeFirstResponder(nil)
            }
        }
        syncTerminalFocus()
    }

    func terminate() {
        let wasRunning = state == .running
        paneActive = false
        activeLabel = nil
        removeFocusObservers()
        drops.cancel()
        let view = terminalView
        view?.processDelegate = nil
        terminalView = nil
        if wasRunning {
            view?.terminate()
        }
        viewGeneration &+= 1
        state = .idle
    }

    // MARK: - LocalProcessTerminalViewDelegate

    func sizeChanged(source: LocalProcessTerminalView, newCols: Int, newRows: Int) {}

    func setTerminalTitle(source: LocalProcessTerminalView, title: String) {}

    func hostCurrentDirectoryUpdate(source: TerminalView, directory: String?) {}

    func processTerminated(source: TerminalView, exitCode: Int32?) {
        guard activeLabel != nil else { return }
        activeLabel = nil
        state = .exited(exitCode)
    }
}

/// Embedded terminal pane shown inside `SessionPage` for hosted sessions.
struct EmbeddedTerminalView: View {
    let controller: EmbeddedTerminalController
    let isActive: Bool
    let onShowConversation: () -> Void
    let onReconnect: () -> Void

    private static let terminalBackground = Color(nsColor: NSColor(srgbRed: 0.09, green: 0.09, blue: 0.10, alpha: 1))

    var body: some View {
        ZStack {
            Self.terminalBackground
            EmbeddedTerminalRepresentable(controller: controller, isActive: isActive)
                .id(controller.viewGeneration)
                .padding(.horizontal, Theme.Space.xs)
                .padding(.vertical, Theme.Space.xs)
            TerminalUploadCapsule(drops: controller.drops)
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topTrailing)
                .animation(.snappy, value: controller.drops.upload)

            if case let .exited(code) = controller.state {
                statusOverlay(
                    title: LFallback("session.terminal_detached", "Terminal session ended"),
                    detail: code.map { $0 == 0 ? nil : L("session.exit_code", Int64($0)) } ?? nil
                )
            } else if case let .failed(message) = controller.state {
                statusOverlay(
                    title: LFallback("session.terminal_detached", "Terminal session ended"),
                    detail: message
                )
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private func statusOverlay(title: String, detail: String?) -> some View {
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            VStack(alignment: .leading, spacing: Theme.Space.xs) {
                Text(verbatim: title)
                    .font(Theme.Fonts.heading)
                    .foregroundStyle(Theme.onSurface)
                if let detail {
                    Text(verbatim: detail)
                        .font(Theme.Fonts.text)
                        .foregroundStyle(Theme.onSurfaceVariant)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            HStack(spacing: Theme.Space.s) {
                Button(LFallback("session.terminal_reattach", "Reconnect"), action: onReconnect)
                    .buttonStyle(.borderedProminent)
                    .tint(Theme.primaryFill)
                Button(LFallback("session.terminal_show_conversation", "Show Chat"), action: onShowConversation)
                    .buttonStyle(.bordered)
            }
        }
        .padding(Theme.Space.l)
        .frame(maxWidth: 360, alignment: .leading)
        .background(Theme.bright, in: RoundedRectangle(cornerRadius: Theme.Radius.card))
        .overlay {
            RoundedRectangle(cornerRadius: Theme.Radius.card)
                .strokeBorder(Theme.outline, lineWidth: 0.75)
        }
        .shadow(color: .black.opacity(0.18), radius: 16, y: 4)
        .environment(\.colorScheme, .dark)
    }
}

private struct EmbeddedTerminalRepresentable: NSViewRepresentable {
    let controller: EmbeddedTerminalController
    let isActive: Bool

    final class Coordinator {
        var wasActive = false
    }

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeNSView(context: Context) -> LocalProcessTerminalView {
        controller.makeOrReuseTerminalView()
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: LocalProcessTerminalView, context: Context) -> CGSize? {
        proposal.replacingUnspecifiedDimensions()
    }

    func updateNSView(_ nsView: LocalProcessTerminalView, context: Context) {
        if isActive != context.coordinator.wasActive {
            context.coordinator.wasActive = isActive
            Task { @MainActor in
                controller.setFocused(isActive)
            }
        }
    }

    static func dismantleNSView(_ nsView: LocalProcessTerminalView, coordinator: Coordinator) {
        if coordinator.wasActive {
            coordinator.wasActive = false
            Task { @MainActor in
                // Release the host write lock when the terminal pane is hidden
                // (e.g. switching back to Chat mode) while keeping the PTY alive.
                nsView.getTerminal().setTerminalFocus(false)
            }
        }
    }
}
