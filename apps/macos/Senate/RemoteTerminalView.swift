import AppKit
import SenateCore
import SwiftTerm
import SwiftUI

/// A hosted session's terminal on a paired Mac, drawn here by SwiftTerm
/// from the core's `TerminalStream` (the session page's terminal while the
/// app shows that Mac; `EmbeddedTerminalView` runs `senate attach` for
/// this Mac's own sessions). With the attach and Speaker grants Touch ID
/// here confirms the attach; otherwise that Mac asks its person first.
/// With the watch grant alone it is shown, read-only.
@Observable
final class RemoteTerminalController: NSObject, TerminalViewDelegate {
    /// What the pane says over the terminal (connecting, ended, refused).
    private(set) var status: String?
    /// Attached: keys reach the session.
    private(set) var interactive = false
    /// Ended or failed: the pane offers to connect again.
    private(set) var ended = false
    @ObservationIgnored private var view: TerminalView?
    @ObservationIgnored private var stream: TerminalStream?
    @ObservationIgnored private var events: Task<Void, Never>?
    @ObservationIgnored private var size: (rows: UInt16, cols: UInt16) = (24, 80)
    @ObservationIgnored private(set) var sessionId: String?
    /// Files and pictures dropped or pasted on the terminal while attached,
    /// sent to the session's drops on that Mac.
    let drops = TerminalDrops()

    func makeOrReuseView() -> TerminalView {
        if let view { return view }
        let view = DropTerminalView(frame: .zero)
        view.font = NSFont.monospacedSystemFont(ofSize: 13, weight: .regular)
        view.drops = drops
        drops.view = view
        drops.accepting = { [weak self] in self?.interactive == true }
        view.subviews.compactMap { $0 as? NSScroller }.first?.isHidden = true
        view.nativeBackgroundColor = NSColor(srgbRed: 0.09, green: 0.09, blue: 0.10, alpha: 1)
        view.nativeForegroundColor = NSColor(srgbRed: 0.93, green: 0.93, blue: 0.94, alpha: 1)
        view.caretColor = NSColor(srgbRed: 0.65, green: 0.72, blue: 1.0, alpha: 1)
        view.optionAsMetaKey = true
        view.terminalDelegate = self
        self.view = view
        return view
    }

    /// Open `sessionId`'s terminal on the app's paired Mac: attached when
    /// the grant allows it (after Touch ID when it holds the Speaker's),
    /// else watched.
    func open(app: AppModel, sessionId: String) async {
        close()
        self.sessionId = sessionId
        ended = false
        drops.sessionId = sessionId
        drops.core = { [weak app] in app?.core }
        guard let core = app.core, let machine = app.remote else {
            fail(L("remote.terminal.unavailable"))
            return
        }
        let attach = machine.scopes.attach
        guard attach || machine.scopes.watch else {
            fail(L("remote.terminal.no_grant", machine.name))
            return
        }
        var verified = false
        if attach {
            do {
                verified = try await app.verifyUser(L("remote.verify.attach", machine.name))
            } catch {
                fail(describe(error))
                return
            }
            // Another session opened meanwhile.
            guard self.sessionId == sessionId else { return }
        }
        let (stream, continuation) = AsyncStream.makeStream(of: RemoteTerminalEvent.self)
        let listener = RemoteTerminalEvents(continuation)
        do {
            if attach {
                status = verified ? L("remote.terminal.connecting") : L("remote.terminal.allow_on_mac", machine.name)
                self.stream = try core.openAttach(
                    sessionId: sessionId, rows: size.rows, cols: size.cols,
                    listener: listener, userVerified: verified
                )
            } else {
                status = L("remote.terminal.connecting")
                self.stream = try core.openWatch(sessionId: sessionId, listener: listener)
            }
        } catch {
            fail(describe(error))
            return
        }
        interactive = attach
        makeOrReuseView().getTerminal().resetToInitialState()
        events = Task { [weak self] in
            for await event in stream {
                self?.receive(event)
            }
        }
    }

    func close() {
        drops.cancel()
        events?.cancel()
        events = nil
        stream?.close()
        stream = nil
        interactive = false
    }

    /// Give the terminal the keyboard while it shows.
    func setFocused(_ focused: Bool) {
        guard let view, let window = view.window else { return }
        if focused, window.firstResponder !== view {
            window.makeFirstResponder(view)
        } else if !focused, window.firstResponder === view {
            window.makeFirstResponder(nil)
        }
    }

    private func fail(_ message: String) {
        status = message
        ended = true
        interactive = false
    }

    private func receive(_ event: RemoteTerminalEvent) {
        guard let view else { return }
        switch event {
        case let .size(rows, cols):
            // A watch shows the session at its own size.
            status = nil
            view.resize(cols: Int(cols), rows: Int(rows))
        case let .screen(bytes):
            status = nil
            view.getTerminal().resetToInitialState()
            view.feed(byteArray: bytes[...])
        case let .output(bytes):
            status = nil
            view.feed(byteArray: bytes[...])
        case let .end(error):
            fail(error ?? L("remote.terminal.closed"))
        }
    }

    // MARK: TerminalViewDelegate

    func sizeChanged(source _: TerminalView, newCols: Int, newRows: Int) {
        guard newCols > 0, newRows > 0 else { return }
        size = (UInt16(clamping: newRows), UInt16(clamping: newCols))
        if interactive { _ = stream?.resize(rows: size.rows, cols: size.cols) }
    }

    func send(source _: TerminalView, data: ArraySlice<UInt8>) {
        guard interactive else { return }
        _ = stream?.sendKeys(bytes: Data(data))
    }

    func setTerminalTitle(source _: TerminalView, title _: String) {}
    func hostCurrentDirectoryUpdate(source _: TerminalView, directory _: String?) {}
    func scrolled(source _: TerminalView, position _: Double) {}
    func requestOpenLink(source _: TerminalView, link: String, params _: [String: String]) {
        guard let url = URL(string: link), ["http", "https"].contains(url.scheme ?? "") else { return }
        NSWorkspace.shared.open(url)
    }
    func bell(source _: TerminalView) { NSSound.beep() }
    func clipboardCopy(source _: TerminalView, content: Data) {
        guard let text = String(data: content, encoding: .utf8) else { return }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
    }
    func clipboardRead(source _: TerminalView) -> Data? { nil }
    func iTermContent(source _: TerminalView, content _: ArraySlice<UInt8>) {}
    func rangeChanged(source _: TerminalView, startY _: Int, endY _: Int) {}
}

nonisolated enum RemoteTerminalEvent: Sendable {
    case size(UInt16, UInt16)
    case screen([UInt8])
    case output([UInt8])
    case end(String?)
}

nonisolated final class RemoteTerminalEvents: TerminalListener {
    private let continuation: AsyncStream<RemoteTerminalEvent>.Continuation

    init(_ continuation: AsyncStream<RemoteTerminalEvent>.Continuation) {
        self.continuation = continuation
    }

    func onSize(rows: UInt16, cols: UInt16) { continuation.yield(.size(rows, cols)) }
    func onScreen(bytes: Data) { continuation.yield(.screen([UInt8](bytes))) }
    func onOutput(bytes: Data) { continuation.yield(.output([UInt8](bytes))) }
    func onEnd(error: String?) {
        continuation.yield(.end(error))
        continuation.finish()
    }
}

/// The session page's terminal while the app shows a paired Mac.
struct RemoteTerminalPane: View {
    let store: CoreStore
    let sessionId: String
    let isActive: Bool
    @State private var controller = RemoteTerminalController()

    private static let background = Color(nsColor: NSColor(srgbRed: 0.09, green: 0.09, blue: 0.10, alpha: 1))

    var body: some View {
        ZStack(alignment: .topTrailing) {
            Self.background
            RemoteTerminalRepresentable(controller: controller)
                .padding(Theme.Space.xs)
            if let status = controller.status {
                VStack(spacing: Theme.Space.s) {
                    Text(verbatim: status)
                        .font(Theme.Fonts.text)
                        .foregroundStyle(Theme.onSurface)
                        .multilineTextAlignment(.center)
                        .fixedSize(horizontal: false, vertical: true)
                    if controller.ended {
                        Button(LFallback("session.terminal_reattach", "Reconnect")) {
                            Task { await controller.open(app: store.app, sessionId: sessionId) }
                        }
                        .buttonStyle(.pill(.filled))
                    }
                }
                .padding(Theme.Space.l)
                .frame(maxWidth: 360)
                .background(Theme.bright, in: RoundedRectangle(cornerRadius: Theme.Radius.card))
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
            if !controller.interactive, controller.status == nil {
                Text(verbatim: L("remote.terminal.watching"))
                    .font(Theme.Fonts.meta)
                    .foregroundStyle(Theme.onSurfaceVariant)
                    .padding(Theme.Space.s)
            }
            TerminalUploadCapsule(drops: controller.drops)
                .animation(.snappy, value: controller.drops.upload)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .task(id: sessionId) {
            await controller.open(app: store.app, sessionId: sessionId)
        }
        .onChange(of: isActive, initial: true) { _, active in
            Task { @MainActor in controller.setFocused(active) }
        }
        .onDisappear { controller.close() }
    }
}

private struct RemoteTerminalRepresentable: NSViewRepresentable {
    let controller: RemoteTerminalController

    func makeNSView(context _: Context) -> TerminalView {
        controller.makeOrReuseView()
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView _: TerminalView, context _: Context) -> CGSize? {
        proposal.replacingUnspecifiedDimensions()
    }

    func updateNSView(_: TerminalView, context _: Context) {}
}
