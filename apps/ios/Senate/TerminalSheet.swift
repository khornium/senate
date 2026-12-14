import SenateCore
import SwiftTerm
import SwiftUI
import UIKit

enum TerminalMode: String, Identifiable {
    case watch, attach
    var id: String { rawValue }
}

/// A hosted session's terminal on the Mac, drawn here by SwiftTerm.
/// Watch shows the session's own screen at its size and types nothing.
/// Attach drives it: keys from the keyboard (a hardware one too) and the
/// key bar, its size following this view's (rotation, a Duo folding or
/// unfolding). With the Speaker grant the person confirms an attach here
/// with Face ID or Touch ID; otherwise the Mac asks its person first.
/// Attached, photos, files and folders (the paperclip, or dropped on the
/// terminal in iPad Split View) are staged on the session's machine and
/// their paths pasted at the prompt.
struct TerminalSheet: View {
    @Environment(\.dismiss) private var dismiss
    let sessionId: String
    let title: String
    @State var mode: TerminalMode

    var body: some View {
        NavigationStack {
            TerminalPane(sessionId: sessionId, mode: $mode, header: false)
                .navigationTitle(title)
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button(String(localized: "Done")) { dismiss() }
                    }
                    ToolbarItem(placement: .principal) {
                        TerminalModePicker(mode: $mode)
                    }
                }
        }
    }
}

/// Watch | Attach, segmented.
struct TerminalModePicker: View {
    @Environment(CoreStore.self) private var store
    @Binding var mode: TerminalMode

    var body: some View {
        Picker(String(localized: "Mode"), selection: $mode) {
            Text("Watch").tag(TerminalMode.watch)
            Text("Attach").tag(TerminalMode.attach).disabled(!store.canAttach)
        }
        .pickerStyle(.segmented)
        .frame(maxWidth: 200)
        .accessibilityIdentifier("terminal-mode")
    }
}

/// The terminal itself, dark as on the Mac: the session's screen, its
/// status over it, an upload's progress, the key bar when attached. With
/// `header`, a compact floating Watch | Attach and paperclip of its own
/// (inline in a session page); else the host's toolbar has them.
struct TerminalPane: View {
    @Environment(CoreStore.self) private var store
    let sessionId: String
    @Binding var mode: TerminalMode
    var header = true
    @State private var controller = TerminalController()
    @State private var pickingPhotos = false
    @State private var pickingFiles = false
    @State private var upload = UploadMeter()

    /// The Mac's terminal background (`rgb(0.09, 0.09, 0.10)`).
    static let background = Color(red: 0.09, green: 0.09, blue: 0.10)

    /// Whether files can be put into the terminal now.
    private var canDrop: Bool {
        mode == .attach && (store.canAttach || store.canControl) && !upload.running
    }

    var body: some View {
        VStack(spacing: 0) {
            TerminalRepresentable(controller: controller)
                .background(Self.background)
                .overlay {
                    if let status = controller.status {
                        Text(status)
                            .font(.callout)
                            .padding()
                            .floatingGlass(in: RoundedRectangle(cornerRadius: 14, style: .continuous))
                            .padding()
                    }
                }
                .overlay(alignment: .top) {
                    VStack(spacing: 8) {
                        if header {
                            HStack(spacing: 8) {
                                TerminalModePicker(mode: $mode)
                                if mode == .attach && (store.canAttach || store.canControl) {
                                    attachMenu
                                }
                            }
                            .padding(6)
                            .floatingGlass(in: Capsule())
                        }
                        if upload.running {
                            UploadProgressView(meter: upload)
                                .frame(maxWidth: 280)
                                .padding(.horizontal, 14)
                                .padding(.vertical, 10)
                                .floatingGlass(in: Capsule())
                                .transition(.move(edge: .top).combined(with: .opacity))
                        }
                    }
                    .padding(.top, 10)
                }
                .animation(.default, value: upload.running)
                .attachmentDrop(enabled: canDrop) { put($0) }
            if mode == .attach {
                KeyBar { controller.send($0) }
            }
        }
        .background(Self.background)
        .toolbar {
            if !header, mode == .attach && (store.canAttach || store.canControl) {
                ToolbarItem(placement: .primaryAction) { attachMenu }
            }
        }
        .attachmentPickers(photos: $pickingPhotos, files: $pickingFiles) { put($0) }
        .task(id: "\(sessionId):\(mode.rawValue)") {
            guard let core = store.core else { return }
            // Confirmed here (Face ID / Touch ID), the Mac attaches at once;
            // otherwise it asks its own person.
            let verified = mode == .attach ? await store.verifyAttach() : false
            controller.open(core: core, sessionId: sessionId, mode: mode, userVerified: verified)
        }
        .onDisappear { controller.close() }
        .accessibilityIdentifier("terminal-pane")
    }

    private var attachMenu: some View {
        AttachmentMenu(
            symbol: "paperclip", disabled: upload.running,
            photos: { pickingPhotos = true },
            files: { pickingFiles = true },
            paste: {
                if let image = Attachment.pasted() { put([image]) }
                else { store.banner = String(localized: "There is no image on the clipboard.") }
            }
        )
    }

    /// Stage `files` for the session and paste their paths at its prompt.
    private func put(_ files: [Attachment]) {
        guard !files.isEmpty else { return }
        guard canDrop else {
            files.forEach { $0.discard() }
            return
        }
        let meter = upload
        meter.start(files)
        Task {
            let paths = await store.dropInTerminal(sessionId: sessionId, files: files) { f in
                Task { @MainActor in meter.update(f) }
            }
            meter.finish()
            files.forEach { $0.discard() }
            if let paths, !paths.isEmpty {
                controller.paste(Attachment.terminalPaste(paths))
            }
        }
    }
}

/// Feeds the terminal view from a `TerminalStream` and sends what is
/// typed back.
@Observable
final class TerminalController {
    var status: String?
    @ObservationIgnored weak var view: TerminalView?
    @ObservationIgnored private var stream: TerminalStream?
    @ObservationIgnored private var events: Task<Void, Never>?
    @ObservationIgnored private var mode: TerminalMode = .watch
    @ObservationIgnored private var size: (rows: UInt16, cols: UInt16) = (24, 80)

    func open(core: any AppCoreProtocol, sessionId: String, mode: TerminalMode, userVerified: Bool = false) {
        close()
        self.mode = mode
        let (stream, continuation) = AsyncStream<TerminalEvent>.makeStream()
        let listener = TerminalEvents(continuation)
        do {
            switch mode {
            case .watch:
                status = String(localized: "Connecting…")
                self.stream = try core.openWatch(sessionId: sessionId, listener: listener)
            case .attach:
                status = userVerified
                    ? String(localized: "Connecting…")
                    : String(localized: "Allow the attach on the Mac…")
                self.stream = try core.openAttach(
                    sessionId: sessionId, rows: size.rows, cols: size.cols,
                    listener: listener, userVerified: userVerified
                )
            }
        } catch {
            status = (error as? CoreError).map { "\($0)" } ?? error.localizedDescription
            return
        }
        view?.getTerminal().resetToInitialState()
        events = Task { [weak self] in
            for await event in stream {
                self?.receive(event)
            }
        }
    }

    func close() {
        events?.cancel()
        events = nil
        stream?.close()
        stream = nil
    }

    private func receive(_ event: TerminalEvent) {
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
            status = error ?? String(localized: "The terminal closed.")
        }
    }

    /// Keys typed into the view or on the key bar (attached only).
    func send(_ bytes: [UInt8]) {
        guard mode == .attach else { return }
        _ = stream?.sendKeys(bytes: Data(bytes))
    }

    /// Text pasted at the prompt as typed (attached only).
    func paste(_ text: String) {
        send(Array(text.utf8))
    }

    /// The view's size changed: the attached session follows it.
    func resized(cols: Int, rows: Int) {
        guard cols > 0, rows > 0 else { return }
        size = (UInt16(clamping: rows), UInt16(clamping: cols))
        if mode == .attach { _ = stream?.resize(rows: size.rows, cols: size.cols) }
    }
}

nonisolated enum TerminalEvent: Sendable {
    case size(UInt16, UInt16)
    case screen([UInt8])
    case output([UInt8])
    case end(String?)
}

nonisolated final class TerminalEvents: TerminalListener {
    private let continuation: AsyncStream<TerminalEvent>.Continuation

    init(_ continuation: AsyncStream<TerminalEvent>.Continuation) {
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

/// SwiftTerm's view, with pinch to change the font size.
struct TerminalRepresentable: UIViewRepresentable {
    let controller: TerminalController

    func makeCoordinator() -> Coordinator { Coordinator(controller: controller) }

    func makeUIView(context: Context) -> TerminalView {
        let view = TerminalView(frame: .zero, font: UIFont.monospacedSystemFont(ofSize: Coordinator.defaultSize, weight: .regular))
        view.terminalDelegate = context.coordinator
        view.nativeBackgroundColor = .black
        view.nativeForegroundColor = .white
        view.optionAsMetaKey = true
        // The key bar below the view replaces SwiftTerm's own accessory.
        view.inputAccessoryView = nil
        let pinch = UIPinchGestureRecognizer(target: context.coordinator, action: #selector(Coordinator.pinched(_:)))
        view.addGestureRecognizer(pinch)
        controller.view = view
        return view
    }

    func updateUIView(_: TerminalView, context _: Context) {}

    final class Coordinator: NSObject, TerminalViewDelegate {
        static let defaultSize: CGFloat = 12
        let controller: TerminalController
        private var startSize: CGFloat = defaultSize

        init(controller: TerminalController) {
            self.controller = controller
        }

        @objc func pinched(_ pinch: UIPinchGestureRecognizer) {
            guard let view = pinch.view as? TerminalView else { return }
            if pinch.state == .began { startSize = view.font.pointSize }
            let size = min(28, max(7, startSize * pinch.scale))
            if abs(size - view.font.pointSize) >= 0.5 {
                view.font = UIFont.monospacedSystemFont(ofSize: size, weight: .regular)
            }
        }

        func sizeChanged(source _: TerminalView, newCols: Int, newRows: Int) {
            controller.resized(cols: newCols, rows: newRows)
        }

        func send(source _: TerminalView, data: ArraySlice<UInt8>) {
            controller.send(Array(data))
        }

        func setTerminalTitle(source _: TerminalView, title _: String) {}
        func hostCurrentDirectoryUpdate(source _: TerminalView, directory _: String?) {}
        func scrolled(source _: TerminalView, position _: Double) {}
        func requestOpenLink(source _: TerminalView, link: String, params _: [String: String]) {
            guard let url = URL(string: link), ["http", "https"].contains(url.scheme ?? "") else { return }
            UIApplication.shared.open(url)
        }
        func bell(source _: TerminalView) {
            UIImpactFeedbackGenerator(style: .light).impactOccurred()
        }
        func clipboardCopy(source _: TerminalView, content: Data) {
            UIPasteboard.general.string = String(data: content, encoding: .utf8)
        }
        func clipboardRead(source _: TerminalView) -> Data? { nil }
        func iTermContent(source _: TerminalView, content _: ArraySlice<UInt8>) {}
        func rangeChanged(source _: TerminalView, startY _: Int, endY _: Int) {}
    }
}

/// The keys a phone's keyboard lacks: Esc, Tab, Ctrl (sticky, for the
/// next key), the arrows, Ctrl-C, and Ctrl-] (which detaches on the Mac).
struct KeyBar: View {
    let send: ([UInt8]) -> Void
    @State private var control = false

    var body: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 6) {
                key("esc") { send([0x1B]) }
                key("tab") { send([0x09]) }
                Button { control.toggle() } label: {
                    Text("ctrl").font(.footnote.monospaced())
                        .padding(.horizontal, 10).padding(.vertical, 6)
                        .background(control ? Color.accentColor : Color.secondary.opacity(0.2), in: .rect(cornerRadius: 6))
                        .foregroundStyle(control ? .white : .primary)
                }
                .accessibilityLabel(String(localized: "Control"))
                ForEach([("←", "D"), ("↑", "A"), ("↓", "B"), ("→", "C")], id: \.0) { label, code in
                    key(label) { send([0x1B, 0x5B, Character(code).asciiValue!]) }
                }
                key("^C") { send([0x03]) }
                key("^]") { send([0x1D]) }
                ForEach(["|", "~", "/", "-", "_"], id: \.self) { ch in
                    key(ch) { type(Array(ch.utf8)) }
                }
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 6)
        }
        .background(.bar)
    }

    private func key(_ label: String, _ action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Text(label).font(.footnote.monospaced())
                .padding(.horizontal, 10).padding(.vertical, 6)
                .background(Color.secondary.opacity(0.2), in: .rect(cornerRadius: 6))
        }
        .foregroundStyle(.primary)
    }

    /// A printable key, as Ctrl plus it when Ctrl is held.
    private func type(_ bytes: [UInt8]) {
        if control, let b = bytes.first {
            send([b & 0x1F])
            control = false
        } else {
            send(bytes)
        }
    }
}
