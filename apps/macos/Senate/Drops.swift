import AppKit
import SenateCore
import SwiftTerm
import SwiftUI
import UniformTypeIdentifiers

// Files and folders sent to a session's drops, on whichever machine runs
// it: from the editor (`CoreStore.stage`) and from its terminal
// (`TerminalDrops`, dropped on it, or a screenshot pasted), with their
// progress.

/// The core's progress for one transfer, told on its threads: handed on
/// as it comes.
nonisolated final class TransferProgress: TransferListener {
    private let report: @Sendable (UInt64, UInt64) -> Void

    init(_ report: @escaping @Sendable (UInt64, UInt64) -> Void) {
        self.report = report
    }

    func onProgress(transferredBytes: UInt64, totalBytes: UInt64) {
        report(transferredBytes, totalBytes)
    }
}

/// Where a run of uploads is: the file going now (`index` of `count`) and
/// its bytes sent.
struct DropProgress: Equatable {
    var name: String
    var index: Int
    var count: Int
    var sent: UInt64 = 0
    var total: UInt64 = 0

    /// 0…1, nil until the core says how much there is.
    var fraction: Double? {
        total > 0 ? min(1, Double(sent) / Double(total)) : nil
    }

    /// `Uploading “shot.png” · 42%`, `Uploading “logs” (2 of 3) · 42%`.
    var caption: String {
        let which = count > 1 ? " (\(index) of \(count))" : ""
        let percent = fraction.map { " · \(Int(($0 * 100).rounded(.down)))%" } ?? ""
        return LFallback("drop.uploading", "Uploading “%@”", name) + which + percent
    }

    /// A later report of the same file (the core's arrive in order, the
    /// main actor may see them out of it).
    mutating func advance(sent: UInt64, total: UInt64) {
        guard sent >= self.sent || total != self.total else { return }
        self.sent = sent
        self.total = total
    }
}

extension CoreStore {
    /// Stage `files` in `sessionId`'s drops, one after another, and say
    /// where they went: a file or folder on disk streamed from it
    /// (`sessionDropPath`), bytes in memory sent as they are
    /// (`sessionDrop`). The editor's caption shows the progress meanwhile.
    func stage(_ files: [Attachment], sessionId: String, core: any AppCoreProtocol) async throws -> [String] {
        defer { drops[sessionId] = nil }
        var paths: [String] = []
        for (i, file) in files.enumerated() {
            let index = i + 1
            drops[sessionId] = DropProgress(name: file.name, index: index, count: files.count,
                                            total: UInt64(max(0, file.size)))
            let path: String
            switch file.content {
            case let .file(url):
                let listener = TransferProgress { [weak self] sent, total in
                    Task { @MainActor in
                        guard self?.drops[sessionId]?.index == index else { return }
                        self?.drops[sessionId]?.advance(sent: sent, total: total)
                    }
                }
                path = try await core.sessionDropPath(sessionId: sessionId, localPath: url.path,
                                                      fromTerminal: false, listener: listener)
                if file.thumbnail != nil { Thumbnails.remember(path: path, file: url) }
            case let .bytes(data):
                path = try await core.sessionDrop(sessionId: sessionId, name: file.name, bytes: data)
                if file.thumbnail != nil { Thumbnails.remember(path: path, data: data) }
            }
            paths.append(path)
        }
        return paths
    }
}

// MARK: - The terminal

/// What a session's terminal does with a drop or a paste.
///
/// ⌘V never uploads a file or rewrites a path: text, a copied path and
/// Finder's ⌘C of a file all paste as the terminal's own paste. Only a
/// picture that is in memory alone (a screenshot to the clipboard, with no
/// file and no text) has no path to paste, so it is staged in the
/// session's drops and its path typed.
///
/// A drop of files and folders types their own paths when the session runs
/// on this Mac (`uploadsFiles` false: it reads them where they are), and
/// uploads them to the session's drops first when it runs elsewhere. A
/// dropped picture with no file is always staged, and so is a file the
/// system lends the app for the drag only (the screenshot thumbnail's,
/// `Attachment.isEphemeralSystemDrop`): it is read as it is dropped, since
/// no other process may open it and it is soon removed.
@Observable
@MainActor
final class TerminalDrops {
    /// What the pane's capsule shows: the upload under way, or why the
    /// last one failed (for a moment).
    struct Upload: Equatable {
        var progress: DropProgress
        var failed: String?
    }

    private(set) var upload: Upload?
    /// The session the terminal shows.
    @ObservationIgnored var sessionId: String?
    @ObservationIgnored var core: () -> (any AppCoreProtocol)? = { nil }
    /// Keys reach the session now (a watched terminal takes none).
    @ObservationIgnored var accepting: () -> Bool = { true }
    /// The session runs on another machine, which cannot read this Mac's
    /// files: dropped files are uploaded, not typed as they are.
    @ObservationIgnored var uploadsFiles = true
    /// The terminal the paths are typed into.
    @ObservationIgnored weak var view: TerminalView?
    @ObservationIgnored private var running: Task<Void, Never>?
    @ObservationIgnored private var clearing: Task<Void, Never>?

    /// What a terminal is registered to take dragged on it.
    static let draggedTypes: [NSPasteboard.PasteboardType] = [.fileURL, .tiff, .png]

    /// One thing to send.
    enum Item: Equatable {
        /// A file or folder on this Mac, by its URL.
        case file(URL)
        /// Bytes in memory, under a file name: a picture pasted or dropped
        /// with no file, or a system drag's temporary file, read.
        case bytes(name: String, data: Data)
    }

    /// What a drop holds for the session: files by their URL; else a
    /// picture alone (no text with it); else nothing of ours.
    ///
    /// A system drag's temporary file (`Attachment.isEphemeralSystemDrop`)
    /// is read now, while the drop is being performed, and comes as its
    /// bytes under its own name; one that cannot be read (or is too large)
    /// stays a URL, for `send` to say why.
    nonisolated static func dropped(on pasteboard: NSPasteboard, at date: Date = Date()) -> [Item] {
        if let urls = pasteboard.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL],
           !urls.isEmpty {
            return urls.map { url in
                guard let data = try? Attachment.ephemeralBytes(url) else { return .file(url) }
                return .bytes(name: url.lastPathComponent, data: data)
            }
        }
        return picture(on: pasteboard, at: date).map { [$0] } ?? []
    }

    /// What ⌘V holds for the session: only a picture in memory alone (no
    /// file and no text with it, as a screenshot to the clipboard is).
    /// Files, paths and text are never ours: the terminal pastes them.
    nonisolated static func pasted(on pasteboard: NSPasteboard, at date: Date = Date()) -> Item? {
        guard !pasteboard.canReadObject(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true])
        else { return nil }
        return picture(on: pasteboard, at: date)
    }

    private nonisolated static func picture(on pasteboard: NSPasteboard, at date: Date) -> Item? {
        guard pasteboard.string(forType: .string) == nil,
              let images = pasteboard.readObjects(forClasses: [NSImage.self], options: nil) as? [NSImage],
              let image = images.first, let png = Attachment.pngData(image)
        else { return nil }
        return .bytes(name: Attachment.pastedName(at: date), data: png)
    }

    var busy: Bool { running != nil }

    /// Whether a drag over the terminal is one it takes now.
    func accepts(_ pasteboard: NSPasteboard) -> Bool {
        guard sessionId != nil, accepting(), !busy else { return false }
        return pasteboard.canReadObject(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true])
            || pasteboard.canReadObject(forClasses: [NSImage.self], options: nil)
    }

    /// ⌘V: true when it was a screenshot, staged; false (anything else)
    /// to leave it to the terminal's own paste, nothing uploaded.
    @discardableResult
    func takePaste(_ pasteboard: NSPasteboard) -> Bool {
        guard sessionId != nil, accepting(), let picture = Self.pasted(on: pasteboard) else { return false }
        return take([picture])
    }

    /// A drop: files typed as their own paths on this Mac, uploaded and
    /// typed as their staged paths for another machine; a picture, and a
    /// system drag's temporary file, staged.
    ///
    /// On this Mac, a drop of files only types their paths at once, nothing
    /// copied; one with bytes in it (or a temporary file that could not be
    /// read) goes through `send`, which stages those and keeps the other
    /// files' own paths, all typed in the drop's order.
    @discardableResult
    func takeDrop(_ pasteboard: NSPasteboard) -> Bool {
        guard sessionId != nil, accepting() else { return false }
        var items = Self.dropped(on: pasteboard)
        guard !items.isEmpty else { return false }
        if !uploadsFiles {
            items = items.filter { item in
                guard case let .file(url) = item, !Attachment.isEphemeralSystemDrop(url) else { return true }
                return FileManager.default.fileExists(atPath: url.path)
            }
            guard !items.isEmpty else { return false }
            let paths = items.compactMap { item -> String? in
                guard case let .file(url) = item, !Attachment.isEphemeralSystemDrop(url) else { return nil }
                return url.path
            }
            if paths.count == items.count {
                type(paths)
                return true
            }
        }
        return take(items)
    }

    private func take(_ items: [Item]) -> Bool {
        if busy {
            NSSound.beep()
            return true
        }
        send(items)
        return true
    }

    /// What `send` does with one item.
    private enum Step {
        /// A file this Mac's session reads where it is: its path, typed.
        case local(String)
        /// A file or folder streamed from disk to the session's drops.
        case upload(URL)
        /// Bytes sent to the session's drops.
        case bytes(name: String, data: Data)
    }

    /// Send each item, in order, then type their paths in; nothing is
    /// typed when one fails. For a session on this Mac (`uploadsFiles`
    /// false) a file is not sent: its own path is typed in its place. A
    /// system drag's temporary file is always sent, as bytes.
    func send(_ items: [Item]) {
        guard let sessionId, let core = core(), running == nil else { return }
        clearing?.cancel()
        // Checked here first: a folder too large is refused before a byte.
        var checked: [(name: String, size: Int, step: Step)] = []
        for item in items {
            switch item {
            case let .file(url) where !uploadsFiles && !Attachment.isEphemeralSystemDrop(url):
                checked.append((url.lastPathComponent, 0, .local(url.path)))
            case let .file(url):
                do {
                    let a = try Attachment.file(url)
                    switch a.content {
                    case let .file(file): checked.append((a.name, a.size, .upload(file)))
                    case let .bytes(data): checked.append((a.name, a.size, .bytes(name: a.name, data: data)))
                    }
                } catch {
                    fail(describe(error), name: url.lastPathComponent)
                    return
                }
            case let .bytes(name, data):
                checked.append((name, data.count, .bytes(name: name, data: data)))
            }
        }
        let uploads = checked.filter { if case .local = $0.step { false } else { true } }.count
        running = Task { [weak self] in
            var paths: [String] = []
            do {
                var index = 0
                for entry in checked {
                    if case let .local(path) = entry.step {
                        paths.append(path)
                        continue
                    }
                    index += 1
                    self?.upload = Upload(progress: DropProgress(name: entry.name, index: index, count: uploads,
                                                                 total: UInt64(max(0, entry.size))))
                    guard let listener = self?.progress(of: index) else { return }
                    switch entry.step {
                    case .local:
                        break // typed as it is, above
                    case let .upload(url):
                        paths.append(try await core.sessionDropPath(sessionId: sessionId, localPath: url.path,
                                                                    fromTerminal: true, listener: listener))
                    case let .bytes(name, data):
                        let path = try await core.sessionDropTerminalBytes(sessionId: sessionId, name: name,
                                                                           bytes: data, listener: listener)
                        Thumbnails.remember(path: path, data: data)
                        paths.append(path)
                    }
                    // Let go (`cancel`): nothing more is sent or typed.
                    try Task.checkCancellation()
                }
                self?.running = nil
                self?.upload = nil
                self?.type(paths)
            } catch {
                guard !Task.isCancelled else { return }
                self?.running = nil
                self?.fail(describe(error), name: self?.upload?.progress.name ?? "")
            }
        }
    }

    /// The listener for the `index`th upload of the run.
    private func progress(of index: Int) -> TransferProgress {
        TransferProgress { [weak self] sent, total in
            Task { @MainActor in
                guard self?.upload?.progress.index == index else { return }
                self?.upload?.progress.advance(sent: sent, total: total)
            }
        }
    }

    /// The paths, typed in as the terminal's own paste would.
    private func type(_ paths: [String]) {
        guard let view, accepting(), !paths.isEmpty else { return }
        let text = Attachment.terminalInsertion(paths, bracketed: view.getTerminal().bracketedPasteMode)
        view.send(txt: text)
    }

    private func fail(_ message: String, name: String) {
        upload = Upload(progress: DropProgress(name: name, index: 1, count: 1), failed: message)
        clearing?.cancel()
        clearing = Task { [weak self] in
            try? await Task.sleep(for: .seconds(5))
            guard !Task.isCancelled else { return }
            self?.upload = nil
        }
    }

    /// The terminal goes away: what is under way is let go.
    func cancel() {
        running?.cancel()
        running = nil
        clearing?.cancel()
        upload = nil
    }
}

/// `LocalProcessTerminalView` (`senate attach` run on this Mac, for a
/// session here or on another machine) that takes drops and screenshot
/// pastes through `TerminalDrops`.
final class DropLocalTerminalView: LocalProcessTerminalView {
    var drops: TerminalDrops?

    override init(frame: CGRect) {
        super.init(frame: frame)
        registerForDraggedTypes(TerminalDrops.draggedTypes)
    }

    required init?(coder: NSCoder) {
        super.init(coder: coder)
        registerForDraggedTypes(TerminalDrops.draggedTypes)
    }

    override func paste(_ sender: Any) {
        if drops?.takePaste(NSPasteboard.general) != true { super.paste(sender) }
    }

    override func draggingEntered(_ sender: any NSDraggingInfo) -> NSDragOperation {
        drops?.accepts(sender.draggingPasteboard) == true ? .copy : []
    }

    override func draggingUpdated(_ sender: any NSDraggingInfo) -> NSDragOperation {
        drops?.accepts(sender.draggingPasteboard) == true ? .copy : []
    }

    override func performDragOperation(_ sender: any NSDraggingInfo) -> Bool {
        drops?.takeDrop(sender.draggingPasteboard) ?? false
    }
}

/// `TerminalView` (a paired Mac's sessions) that sends files and pictures
/// dropped on it, and screenshots pasted, to the session's drops, while
/// attached.
final class DropTerminalView: TerminalView {
    var drops: TerminalDrops?

    override init(frame: CGRect) {
        super.init(frame: frame)
        registerForDraggedTypes(TerminalDrops.draggedTypes)
    }

    required init?(coder: NSCoder) {
        super.init(coder: coder)
        registerForDraggedTypes(TerminalDrops.draggedTypes)
    }

    override func paste(_ sender: Any) {
        if drops?.takePaste(NSPasteboard.general) != true { super.paste(sender) }
    }

    override func draggingEntered(_ sender: any NSDraggingInfo) -> NSDragOperation {
        drops?.accepts(sender.draggingPasteboard) == true ? .copy : []
    }

    override func draggingUpdated(_ sender: any NSDraggingInfo) -> NSDragOperation {
        drops?.accepts(sender.draggingPasteboard) == true ? .copy : []
    }

    override func performDragOperation(_ sender: any NSDraggingInfo) -> Bool {
        drops?.takeDrop(sender.draggingPasteboard) ?? false
    }
}

/// The terminal pane's upload capsule, top trailing: what is going and how
/// far, or why it failed. It takes no clicks.
struct TerminalUploadCapsule: View {
    let drops: TerminalDrops
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    var body: some View {
        if let upload = drops.upload {
            let capsule = Capsule(style: .continuous)
            let content = HStack(spacing: Theme.Space.s) {
                if upload.failed != nil {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(Theme.attention)
                } else if let fraction = upload.progress.fraction {
                    ProgressView(value: fraction)
                        .progressViewStyle(.circular)
                        .controlSize(.small)
                } else {
                    ProgressView().controlSize(.small)
                }
                Text(verbatim: upload.failed ?? upload.progress.caption)
                    .font(Theme.Fonts.meta)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            .padding(.horizontal, Theme.Space.m)
            .padding(.vertical, 6)
            .frame(maxWidth: 360)
            .environment(\.colorScheme, .dark)
            Group {
                if reduceTransparency {
                    content.background(Theme.bright, in: capsule)
                } else {
                    content.glassEffect(.regular, in: capsule)
                }
            }
            .padding(Theme.Space.s)
            .allowsHitTesting(false)
            .transition(.opacity.combined(with: .move(edge: .top)))
            .accessibilityElement(children: .combine)
            .accessibilityAddTraits(.updatesFrequently)
        }
    }
}
