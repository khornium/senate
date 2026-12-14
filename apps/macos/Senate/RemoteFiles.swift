import AppKit
import Quartz
import SenateCore
import SwiftUI
import UniformTypeIdentifiers

// Files of a session that live on the machine that runs it (a paired Mac,
// a compute node): pictures of its drops read for the conversation's
// cards, and a `file:` link's file fetched to look at, save or drag out.

/// Pictures of a session's drops that this Mac cannot read from its own
/// disk, read from the session's machine (`sessionReadFileBytes`) once
/// each, a few at a time, and kept in `Thumbnails`. Rows that named one
/// are told (`version(of:)`) so the page draws them again.
@MainActor
final class RemoteThumbnails {
    /// Larger than this is not read for a picture.
    static let maxBytes: UInt64 = 20 * 1024 * 1024
    static let concurrency = 3
    /// Paths that failed are not asked again (until this many).
    static let failedCapacity = 500

    var core: () -> (any AppCoreProtocol)? = { nil }
    /// Called when pictures arrived, at most once a turn.
    var hydrated: () -> Void = {}

    private struct Want: Hashable {
        let session: String
        let path: String
    }

    private var queue: [Want] = []
    private var inFlight: Set<Want> = []
    private var failed: [Want] = []
    private var waiting: [Want: Set<UInt64>] = [:]
    private var versions: [UInt64: Int] = [:]
    private var notifying = false

    /// How many times a row's pictures arrived: part of its value, so a
    /// change draws it again.
    func version(of row: UInt64) -> Int { versions[row] ?? 0 }

    /// Whether `path` should be asked of the session's machine: a drop's
    /// path, not kept, not already asked, not refused before.
    func wants(_ path: String, session: String) -> Bool {
        let want = Want(session: session, path: path)
        return Thumbnails.looksLikeDrop(path) && !Thumbnails.has(path) && !failed.contains(want)
    }

    /// Read the picture at `path` of `session`, for `row`.
    func request(_ path: String, session: String, row: UInt64?) {
        guard wants(path, session: session) else { return }
        let want = Want(session: session, path: path)
        if let row { waiting[want, default: []].insert(row) }
        guard !inFlight.contains(want), !queue.contains(want) else { return }
        queue.append(want)
        pump()
    }

    private func pump() {
        while inFlight.count < Self.concurrency, !queue.isEmpty {
            let want = queue.removeFirst()
            guard let core = core() else {
                queue.removeAll()
                return
            }
            inFlight.insert(want)
            Task { [weak self] in
                let data = try? await core.sessionReadFileBytes(
                    sessionId: want.session, remotePath: want.path, maxBytes: Self.maxBytes)
                self?.finish(want, data: data)
            }
        }
    }

    private func finish(_ want: Want, data: Data?) {
        inFlight.remove(want)
        let rows = waiting.removeValue(forKey: want) ?? []
        if let data { Thumbnails.remember(path: want.path, data: data) }
        if Thumbnails.has(want.path) {
            for row in rows { versions[row, default: 0] += 1 }
            if !rows.isEmpty, !notifying {
                notifying = true
                Task { @MainActor [weak self] in
                    self?.notifying = false
                    self?.hydrated()
                }
            }
        } else {
            // Not an image, too large, or refused: not asked again.
            failed.append(want)
            if failed.count > Self.failedCapacity { failed.removeFirst(failed.count - Self.failedCapacity) }
        }
        pump()
    }
}

// MARK: - A remote file:// link

/// A `file:` link's file on the session's machine, fetched here into a
/// private cache (`senate-remote-files/<session>/<fetch>/<name>`) to look at
/// with Quick Look, save elsewhere, drag to Finder, or copy its path. It is
/// never opened in an app nor run, whatever it is.
@Observable
@MainActor
final class RemoteFilePreview: NSObject {
    enum Phase: Equatable {
        case fetching(DropProgress)
        case ready(local: URL, size: UInt64)
    }

    struct Item: Equatable {
        let sessionId: String
        let remotePath: String
        let machine: String
        var phase: Phase
        var name: String { (remotePath as NSString).lastPathComponent }
    }

    static let shared = RemoteFilePreview()

    private(set) var item: Item?
    @ObservationIgnored private var fetch: Task<Void, Never>?
    @ObservationIgnored private var panel: RemoteFilePanel?
    @ObservationIgnored private var fetchDirectory: URL?
    @ObservationIgnored private weak var store: CoreStore?
    private static var pruned = false

    /// `<tmp>/senate-remote-files`: every fetched file, this app's alone.
    nonisolated static var cacheRoot: URL {
        FileManager.default.temporaryDirectory.appendingPathComponent("senate-remote-files", isDirectory: true)
    }

    /// A session's own folder in the cache, by a name safe for a path.
    nonisolated static func cacheDirectory(session: String) -> URL {
        let allowed = CharacterSet.alphanumerics.union(CharacterSet(charactersIn: "-_."))
        var safe = String(String.UnicodeScalarView(session.unicodeScalars.map { allowed.contains($0) ? $0 : "_" }))
        if safe.isEmpty || safe.allSatisfy({ $0 == "." }) { safe = "session" }
        return cacheRoot.appendingPathComponent(String(safe.prefix(128)), isDirectory: true)
    }

    /// Fetch `remotePath` from the machine that runs `sessionId` and show
    /// it; when it cannot be fetched (a folder, outside what the session
    /// may read), its path is copied instead, as before.
    func open(remotePath: String, sessionId: String, machine: String, store: CoreStore) {
        guard let core = store.core else {
            copyPathOnMachine(remotePath, machine: machine, store: store)
            return
        }
        fetch?.cancel()
        self.store = store
        discardFetched()
        let name = (remotePath as NSString).lastPathComponent
        item = Item(sessionId: sessionId, remotePath: remotePath, machine: machine,
                    phase: .fetching(DropProgress(name: name, index: 1, count: 1)))
        showPanel()
        let directory: URL
        do {
            directory = try Self.makeFetchDirectory(session: sessionId)
        } catch {
            fallBack(store: store)
            return
        }
        fetchDirectory = directory
        let listener = TransferProgress { [weak self] sent, total in
            Task { @MainActor in
                guard let self, var item = self.item, item.remotePath == remotePath,
                      case var .fetching(progress) = item.phase else { return }
                progress.advance(sent: sent, total: total)
                item.phase = .fetching(progress)
                self.item = item
            }
        }
        fetch = Task { [weak self] in
            do {
                let fetched = try await core.sessionFetchFile(
                    sessionId: sessionId, remotePath: remotePath, destinationDir: directory.path, listener: listener)
                try Task.checkCancellation()
                let local = URL(fileURLWithPath: fetched.localPath)
                Self.secure(local)
                guard let self, self.item?.remotePath == remotePath else { return }
                self.item?.phase = .ready(local: local, size: fetched.size)
                self.panel?.makeKeyAndOrderFront(nil)
            } catch {
                guard !Task.isCancelled, let self, self.item?.remotePath == remotePath else { return }
                Log.app.info("remote file fetch failed: \(describe(error), privacy: .public)")
                self.fallBack(store: store)
            }
        }
    }

    /// A folder for one fetch, made private; the cache is emptied the
    /// first time in each run of the app.
    static func makeFetchDirectory(session: String) throws -> URL {
        let fm = FileManager.default
        if !pruned {
            pruned = true
            try? fm.removeItem(at: cacheRoot)
        }
        let directory = cacheDirectory(session: session).appendingPathComponent(UUID().uuidString, isDirectory: true)
        try fm.createDirectory(at: directory, withIntermediateDirectories: true,
                               attributes: [.posixPermissions: 0o700])
        try? fm.setAttributes([.posixPermissions: 0o700], ofItemAtPath: cacheRoot.path)
        return directory
    }

    /// A fetched file is data to look at: not executable, and quarantined
    /// as a download is, should it be opened from Finder.
    nonisolated static func secure(_ file: URL) {
        try? FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: file.path)
        var url = file
        var values = URLResourceValues()
        values.quarantineProperties = [
            kLSQuarantineAgentNameKey as String: "Senate",
            kLSQuarantineTypeKey as String: kLSQuarantineTypeOtherDownload as String,
        ]
        try? url.setResourceValues(values)
    }

    private func fallBack(store: CoreStore) {
        guard let item else { return }
        close()
        copyPathOnMachine(item.remotePath, machine: item.machine, store: store)
    }

    private func discardFetched() {
        if let fetchDirectory { try? FileManager.default.removeItem(at: fetchDirectory) }
        fetchDirectory = nil
    }

    // MARK: Actions

    var localURL: URL? {
        if case let .ready(local, _) = item?.phase { return local }
        return nil
    }

    func quickLook() {
        guard localURL != nil, let panel else { return }
        panel.makeKeyAndOrderFront(nil)
        guard let ql = QLPreviewPanel.shared() else { return }
        if ql.isVisible {
            ql.reloadData()
        } else {
            ql.makeKeyAndOrderFront(nil)
        }
    }

    func saveAs() {
        guard let local = localURL, let item else { return }
        let save = NSSavePanel()
        save.nameFieldStringValue = item.name
        save.canCreateDirectories = true
        let done: (NSApplication.ModalResponse) -> Void = { response in
            guard response == .OK, let target = save.url else { return }
            do {
                let fm = FileManager.default
                if fm.fileExists(atPath: target.path) { try fm.removeItem(at: target) }
                try fm.copyItem(at: local, to: target)
            } catch {
                self.store?.actionError = describe(error)
            }
        }
        if let panel { save.beginSheetModal(for: panel, completionHandler: done) } else { done(save.runModal()) }
    }

    func revealInFinder() {
        guard let local = localURL else { return }
        NSWorkspace.shared.activateFileViewerSelecting([local])
    }

    func copyRemotePath() {
        guard let item else { return }
        copyPathOnMachine(item.remotePath, machine: item.machine, store: store)
    }

    func close() {
        fetch?.cancel()
        fetch = nil
        if let ql = QLPreviewPanel.sharedPreviewPanelExists() ? QLPreviewPanel.shared() : nil, ql.isVisible {
            ql.orderOut(nil)
        }
        panel?.orderOut(nil)
        item = nil
    }

    private func showPanel() {
        let panel = self.panel ?? RemoteFilePanel(preview: self)
        self.panel = panel
        if !panel.isVisible {
            if let parent = NSApp.keyWindow ?? NSApp.mainWindow {
                let frame = parent.frame
                panel.setFrameTopLeftPoint(NSPoint(x: frame.midX - panel.frame.width / 2, y: frame.maxY - 80))
            } else {
                panel.center()
            }
        }
        panel.makeKeyAndOrderFront(nil)
    }
}

extension RemoteFilePreview: QLPreviewPanelDataSource, QLPreviewPanelDelegate {
    nonisolated func numberOfPreviewItems(in _: QLPreviewPanel!) -> Int {
        MainActor.assumeIsolated { localURL == nil ? 0 : 1 }
    }

    nonisolated func previewPanel(_: QLPreviewPanel!, previewItemAt _: Int) -> (any QLPreviewItem)! {
        MainActor.assumeIsolated { localURL as NSURL? }
    }
}

/// The small floating panel a remote file shows in: its icon (drag it to
/// Finder), name, machine and size, and what can be done with it. It takes
/// Quick Look's panel while it is key.
final class RemoteFilePanel: NSPanel {
    private let preview: RemoteFilePreview

    init(preview: RemoteFilePreview) {
        self.preview = preview
        super.init(contentRect: NSRect(x: 0, y: 0, width: 380, height: 150),
                   styleMask: [.titled, .closable, .fullSizeContentView, .utilityWindow],
                   backing: .buffered, defer: true)
        titleVisibility = .hidden
        titlebarAppearsTransparent = true
        isFloatingPanel = true
        hidesOnDeactivate = true
        isReleasedWhenClosed = false
        isMovableByWindowBackground = true
        contentView = NSHostingView(rootView: RemoteFileCard(preview: preview))
    }

    override func close() {
        super.close()
        preview.close()
    }

    override func keyDown(with event: NSEvent) {
        if event.charactersIgnoringModifiers == " ", preview.localURL != nil {
            preview.quickLook()
        } else if event.keyCode == 53 {
            close()
        } else {
            super.keyDown(with: event)
        }
    }

    nonisolated override func acceptsPreviewPanelControl(_: QLPreviewPanel!) -> Bool { true }

    nonisolated override func beginPreviewPanelControl(_ panel: QLPreviewPanel!) {
        MainActor.assumeIsolated {
            panel.dataSource = preview
            panel.delegate = preview
        }
    }

    nonisolated override func endPreviewPanelControl(_ panel: QLPreviewPanel!) {
        MainActor.assumeIsolated {
            panel.dataSource = nil
            panel.delegate = nil
        }
    }
}

private struct RemoteFileCard: View {
    let preview: RemoteFilePreview

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Space.m) {
            if let item = preview.item {
                HStack(alignment: .center, spacing: Theme.Space.m) {
                    icon(item)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(verbatim: item.name)
                            .font(Theme.Fonts.heading)
                            .lineLimit(1)
                            .truncationMode(.middle)
                        Text(verbatim: detail(item))
                            .font(Theme.Fonts.meta)
                            .foregroundStyle(Theme.onSurfaceVariant)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                    Spacer(minLength: 0)
                }
                .help(item.remotePath)
                HStack(spacing: Theme.Space.s) {
                    Button { preview.quickLook() } label: {
                        Label(LFallback("drop.quick_look", "Quick Look"), systemImage: "eye")
                    }
                    .keyboardShortcut(.defaultAction)
                    Button { preview.saveAs() } label: {
                        Label(LFallback("drop.save_as", "Save As…"), systemImage: "square.and.arrow.down")
                    }
                    Button { preview.revealInFinder() } label: {
                        Label(LFallback("drop.show_in_finder", "Show in Finder"), systemImage: "folder")
                    }
                    Spacer(minLength: 0)
                    Button { preview.copyRemotePath() } label: {
                        Image(systemName: "doc.on.doc")
                    }
                    .help(LFallback("drop.copy_remote_path", "Copy Path on %@", item.machine))
                    .accessibilityLabel(LFallback("drop.copy_remote_path", "Copy Path on %@", item.machine))
                }
                .controlSize(.small)
                .disabled(preview.localURL == nil)
            }
        }
        .padding(.horizontal, Theme.Space.l)
        .padding(.top, 28)
        .padding(.bottom, Theme.Space.m)
        .frame(width: 380)
    }

    @ViewBuilder private func icon(_ item: RemoteFilePreview.Item) -> some View {
        switch item.phase {
        case let .fetching(progress):
            Group {
                if let fraction = progress.fraction {
                    ProgressView(value: fraction).progressViewStyle(.circular)
                } else {
                    ProgressView()
                }
            }
            .frame(width: 48, height: 48)
        case let .ready(local, _):
            Image(nsImage: NSWorkspace.shared.icon(forFile: local.path))
                .resizable()
                .frame(width: 48, height: 48)
                .onDrag { NSItemProvider(contentsOf: local) ?? NSItemProvider() }
                .help(LFallback("drop.drag_to_finder", "Drag to Finder to keep a copy"))
                .accessibilityLabel(item.name)
        }
    }

    private func detail(_ item: RemoteFilePreview.Item) -> String {
        switch item.phase {
        case let .fetching(progress):
            let percent = progress.fraction.map { " · \(Int(($0 * 100).rounded(.down)))%" } ?? ""
            return LFallback("drop.fetching_from", "Fetching from %@…", item.machine) + percent
        case let .ready(_, size):
            return "\(item.machine) · \(ByteCountFormatter.string(fromByteCount: Int64(size), countStyle: .file))"
        }
    }
}
