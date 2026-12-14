import Foundation
import ImageIO
import PhotosUI
import SenateCore
import SwiftUI
import UIKit
import UniformTypeIdentifiers

// MARK: - What is sent

/// A photo, file or folder to send to a session: chosen in Photos or Files,
/// pasted, or dropped on the composer or the terminal (iPad Split View and
/// Slide Over). On send it is staged in the session's drops on whichever
/// Mac runs it (`sessionDrop` for bytes, `sessionDropPath` streamed from
/// disk for a file or a folder), and the note names the path there.
nonisolated struct Attachment: Identifiable, Equatable, Sendable {
    enum Content: Sendable {
        /// Bytes in memory: a photo, a pasted picture.
        case bytes(Data)
        /// A file or folder on this device. `scoped`: a security-scoped URL
        /// (the Files picker), opened only while it is read; `staged`: a copy
        /// the app made (a drop), removed once sent.
        case file(URL, scoped: Bool, staged: Bool)
    }

    let id: UUID
    let name: String
    let content: Content
    let isFolder: Bool
    /// A small PNG of it when it is an image (the chip, then the
    /// conversation's picture once sent).
    let thumbnail: Data?

    init(name: String, content: Content, isFolder: Bool = false, thumbnail: Data? = nil) {
        id = UUID()
        self.name = name
        self.content = content
        self.isFolder = isFolder
        self.thumbnail = thumbnail
    }

    static func == (a: Attachment, b: Attachment) -> Bool { a.id == b.id }

    /// The most the Mac takes in one drop (100 MiB).
    static let limit = 100 * 1024 * 1024

    /// A photo from the Photos picker, or an image dropped as bytes, named
    /// by when and what it is.
    static func photo(_ data: Data, contentType: UTType? = nil, index: Int? = nil,
                      suggested: String? = nil, at date: Date = Date()) throws -> Attachment {
        guard data.count <= limit else { throw CocoaError(.fileReadTooLarge) }
        let detected = CGImageSourceCreateWithData(data as CFData, nil)
            .flatMap { CGImageSourceGetType($0) as String? }
            .flatMap { UTType($0) }
        let ext = (detected ?? contentType)?.preferredFilenameExtension ?? "png"
        let name: String
        if let suggested = Self.safeName(suggested) {
            name = (suggested as NSString).pathExtension.isEmpty ? "\(suggested).\(ext)" : suggested
        } else {
            let suffix = index.map { "-\($0)" } ?? ""
            name = "photo-\(stamp(date))\(suffix).\(ext)"
        }
        return Attachment(name: name, content: .bytes(data), thumbnail: IOSThumbnails.small(data: data))
    }

    /// A picture pasted as such (a screenshot on the clipboard): a PNG.
    static func picture(_ image: UIImage, at date: Date = Date()) -> Attachment? {
        guard let png = image.pngData(), png.count <= limit else { return nil }
        return Attachment(name: "paste-\(stamp(date)).png", content: .bytes(png), thumbnail: IOSThumbnails.small(data: png))
    }

    /// A file or folder on this device, by its URL (the Files picker's,
    /// security-scoped, or a copy the app staged).
    static func file(_ url: URL, scoped: Bool, staged: Bool = false) -> Attachment {
        let access = scoped && url.startAccessingSecurityScopedResource()
        defer { if access { url.stopAccessingSecurityScopedResource() } }
        let values = try? url.resourceValues(forKeys: [.isDirectoryKey, .fileSizeKey])
        let folder = values?.isDirectory ?? false
        var thumbnail: Data?
        if !folder, (values?.fileSize ?? .max) <= IOSThumbnails.maxSourceBytes,
           UTType(filenameExtension: url.pathExtension)?.conforms(to: .image) == true,
           let source = CGImageSourceCreateWithURL(url as CFURL, nil) {
            thumbnail = IOSThumbnails.small(source)
        }
        return Attachment(name: url.lastPathComponent, content: .file(url, scoped: scoped, staged: staged),
                          isFolder: folder, thumbnail: thumbnail)
    }

    /// The copy this app staged for it (a drop), if any: removed once it is
    /// sent or taken away.
    func discard() {
        if case let .file(url, _, true) = content {
            try? FileManager.default.removeItem(at: url.deletingLastPathComponent())
        }
    }

    private static func stamp(_ date: Date) -> String {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "yyyyMMdd-HHmmss"
        return f.string(from: date)
    }

    /// A name offered with a drop, as one plain path component.
    private static func safeName(_ name: String?) -> String? {
        guard let name = name?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty,
              !name.contains("/"), name != ".", name != ".." else { return nil }
        return name
    }

    // MARK: The note, and what it names

    /// A path as a shell reads it: quoted when it has spaces or quotes
    /// (the terminal relay's form).
    static func quoted(_ path: String) -> String {
        path.contains(where: { $0.isWhitespace || $0 == "'" || $0 == "\"" })
            ? "'" + path.replacingOccurrences(of: "'", with: "'\\''") + "'"
            : path
    }

    /// The note as sent: what was written, then each staged file's path on
    /// a line of its own, shell-quoted, so the agent can open it.
    static func noteBody(_ text: String, paths: [String]) -> String {
        let written = text.trimmingCharacters(in: .whitespacesAndNewlines)
        let named = paths.map(quoted).joined(separator: "\n")
        return [written, named].filter { !$0.isEmpty }.joined(separator: "\n\n")
    }

    /// What is typed into a terminal for staged files: their paths, quoted,
    /// as one bracketed paste, then a space.
    static func terminalPaste(_ paths: [String]) -> String {
        "\u{1b}[200~" + paths.map(quoted).joined(separator: " ") + "\u{1b}[201~ "
    }

    /// The image paths a note names (one a line, bare or quoted as above).
    static func imagePaths(in text: String) -> [String] {
        text.split(whereSeparator: \.isNewline).compactMap { unwrapImagePath(String($0)) }
    }

    /// The text without the lines naming the images in `stripped` (a user
    /// bubble shows the pictures rather than the raw paths).
    static func stripImagePaths(in text: String, stripped: Set<String>) -> String {
        guard !stripped.isEmpty else { return text }
        let kept = text.components(separatedBy: .newlines).filter { line in
            guard let path = unwrapImagePath(line) else { return true }
            return !stripped.contains(path)
        }
        return kept.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
    }

    static let imageExtensions: Set<String> = ["png", "jpg", "jpeg", "gif", "heic", "webp", "tiff", "tif"]

    private static func unwrapImagePath(_ line: String) -> String? {
        var s = line.trimmingCharacters(in: .whitespaces)
        if s.count >= 2, s.hasPrefix("'"), s.hasSuffix("'") {
            s = String(s.dropFirst().dropLast()).replacingOccurrences(of: "'\\''", with: "'")
        }
        guard s.hasPrefix("/"), imageExtensions.contains((s as NSString).pathExtension.lowercased()) else { return nil }
        return s
    }
}

// MARK: - Dropped and picked

extension Attachment {
    /// A folder of its own under the app's temporary directory for one
    /// staged copy.
    nonisolated static func stagingDirectory() throws -> URL {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("senate-drops", isDirectory: true)
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    /// What was dropped (iPad Split View, Slide Over, another app): images
    /// as their bytes, files and folders as copies the app stages (a drop's
    /// file goes when its handler returns). What cannot be read is skipped.
    nonisolated static func load(_ providers: [NSItemProvider]) async -> [Attachment] {
        var out: [Attachment] = []
        for (i, provider) in providers.enumerated() {
            if let attachment = await load(provider, index: providers.count > 1 ? i + 1 : nil) {
                out.append(attachment)
            }
        }
        return out
    }

    private nonisolated static func load(_ provider: NSItemProvider, index: Int?) async -> Attachment? {
        let types = provider.registeredContentTypes
        let folder = types.contains { $0.conforms(to: .folder) || $0.conforms(to: .directory) }
        // A picture as such (Photos, Safari, a screenshot): its bytes.
        if !folder, let image = types.first(where: { $0.conforms(to: .image) }),
           let data = await data(provider, image) {
            return try? photo(data, contentType: image, index: index, suggested: provider.suggestedName)
        }
        // A file or folder (Files): a copy of its own.
        let type = folder ? UTType.folder : (types.first ?? .item)
        guard let url = await copy(provider, type) else { return nil }
        return file(url, scoped: false, staged: true)
    }

    private nonisolated static func data(_ provider: NSItemProvider, _ type: UTType) async -> Data? {
        await withCheckedContinuation { done in
            _ = provider.loadDataRepresentation(for: type) { data, _ in done.resume(returning: data) }
        }
    }

    /// The provider's file or folder, copied into a staging folder before
    /// its handler returns.
    private nonisolated static func copy(_ provider: NSItemProvider, _ type: UTType) async -> URL? {
        await withCheckedContinuation { done in
            _ = provider.loadFileRepresentation(for: type, openInPlace: true) { url, inPlace, _ in
                guard let url else { return done.resume(returning: nil) }
                let access = inPlace && url.startAccessingSecurityScopedResource()
                defer { if access { url.stopAccessingSecurityScopedResource() } }
                do {
                    let dest = try stagingDirectory().appendingPathComponent(url.lastPathComponent)
                    try FileManager.default.copyItem(at: url, to: dest)
                    done.resume(returning: dest)
                } catch {
                    done.resume(returning: nil)
                }
            }
        }
    }

    /// Photos chosen in the picker, in order.
    static func load(_ items: [PhotosPickerItem]) async -> [Attachment] {
        var out: [Attachment] = []
        for (i, item) in items.enumerated() {
            guard let data = try? await item.loadTransferable(type: Data.self) else { continue }
            if let photo = try? photo(data, contentType: item.supportedContentTypes.first,
                                      index: items.count > 1 ? i + 1 : nil) {
                out.append(photo)
            }
        }
        return out
    }

    /// The image on the clipboard, as a PNG.
    static func pasted() -> Attachment? {
        UIPasteboard.general.image.flatMap { picture($0) }
    }
}

// MARK: - Sending

/// A transfer's progress, heard on the core's threads.
nonisolated final class TransferProgress: TransferListener, @unchecked Sendable {
    private let report: @Sendable (UInt64, UInt64) -> Void

    init(_ report: @escaping @Sendable (UInt64, UInt64) -> Void) {
        self.report = report
    }

    func onProgress(transferredBytes: UInt64, totalBytes: UInt64) {
        report(transferredBytes, totalBytes)
    }
}

/// One upload's progress, shown while it runs (a bar over the composer, a
/// pill over the terminal).
@Observable
final class UploadMeter {
    /// Running: how far, 0 to 1 (nil before the first byte is heard).
    private(set) var running = false
    private(set) var fraction: Double?
    private(set) var label = ""

    func start(_ files: [Attachment]) {
        running = true
        fraction = nil
        label = files.count == 1
            ? String(localized: "Uploading \(files[0].name)…")
            : String(localized: "Uploading \(files.count) items…")
    }

    func update(_ fraction: Double) {
        guard running else { return }
        self.fraction = max(self.fraction ?? 0, min(1, fraction))
    }

    func finish() {
        running = false
        fraction = nil
    }
}

enum AttachmentUpload {
    /// Stage `files` for the session one after another and return the path
    /// of each there. A file or folder is streamed from disk
    /// (`sessionDropPath`, a folder packed and unpacked as a folder), its
    /// security scope held meanwhile; bytes go whole (`sessionDrop`, or
    /// `sessionDropTerminalBytes` from the terminal, which the attach grant
    /// allows). Images' small pictures are remembered under their new path,
    /// so the conversation shows them at once. `progress` hears the whole
    /// upload's fraction.
    static func send(_ files: [Attachment], sessionId: String, core: any AppCoreProtocol, terminal: Bool,
                     progress: @escaping @Sendable (Double) -> Void = { _ in }) async throws -> [String] {
        var paths: [String] = []
        let count = Double(max(files.count, 1))
        for (i, file) in files.enumerated() {
            let done = Double(i)
            let listener = TransferProgress { sent, total in
                let part = total > 0 ? Double(sent) / Double(total) : 0
                progress((done + part) / count)
            }
            let path: String
            switch file.content {
            case let .bytes(data):
                path = terminal
                    ? try await core.sessionDropTerminalBytes(sessionId: sessionId, name: file.name, bytes: data, listener: listener)
                    : try await core.sessionDrop(sessionId: sessionId, name: file.name, bytes: data)
            case let .file(url, scoped, _):
                let access = scoped && url.startAccessingSecurityScopedResource()
                defer { if access { url.stopAccessingSecurityScopedResource() } }
                path = try await core.sessionDropPath(sessionId: sessionId, localPath: url.path,
                                                      fromTerminal: terminal, listener: listener)
            }
            if let png = file.thumbnail { IOSThumbnails.remember(path: path, png: png) }
            paths.append(path)
            progress((done + 1) / count)
        }
        return paths
    }
}

extension CoreStore {
    /// Say or ask a session `text` with `files`: each staged in its drops
    /// first, the note naming them (`Attachment.noteBody`). Files alone are
    /// a note too; a paused session takes them as well.
    func sendSessionNote(sessionId: String, text: String, asking: Bool, files: [Attachment],
                         progress: @escaping @Sendable (Double) -> Void = { _ in }) async -> Bool {
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !files.isEmpty else {
            banner = String(localized: "Write a message first.")
            return false
        }
        var sent: SentNote?
        var body = text
        let ok = await control("say:\(sessionId)") { core in
            let paths = try await AttachmentUpload.send(files, sessionId: sessionId, core: core, terminal: false, progress: progress)
            body = Attachment.noteBody(text, paths: paths)
            sent = asking ? try await core.askSession(sessionId: sessionId, body: body)
                : try await core.say(sessionId: sessionId, body: body)
        }
        if ok, let sent { noteSent(sent, text: body, to: sessionId) }
        return ok
    }

    /// Stage `files` for the session's terminal and return their paths, or
    /// nil (the failure in the banner). The attach grant is enough.
    func dropInTerminal(sessionId: String, files: [Attachment],
                        progress: @escaping @Sendable (Double) -> Void = { _ in }) async -> [String]? {
        guard canAttach || canControl else {
            banner = String(localized: "This device may not attach to sessions on this Mac.")
            return nil
        }
        var paths: [String]?
        await perform("drop:\(sessionId)") { core in
            paths = try await AttachmentUpload.send(files, sessionId: sessionId, core: core, terminal: true, progress: progress)
        }
        return paths
    }
}

// MARK: - Small pictures

/// Small pictures of images sent to sessions, for the conversation: served
/// to the page as `senate-app://thumb/<token>`, a token it cannot guess.
/// An image this device sent is remembered from its bytes; one dropped from
/// any other Mac or device is read from the session's machine
/// (`sessionReadFileBytes`, at most 20 MiB) once, and made small here. Only
/// small PNGs (640 px at most) are kept, at most `capacity`, the least
/// recently used going first.
nonisolated enum IOSThumbnails {
    static let capacity = 150
    /// 320 points on the longer side, at 2x.
    static let maxPixels = 640
    /// Larger than this is not an image worth reading.
    static let maxSourcePixels = 400_000_000
    /// What is read from a session's machine for one picture.
    static let maxSourceBytes = 20 * 1024 * 1024

    private struct Entry {
        let token: String
        let png: Data
    }
    nonisolated(unsafe) private static var byPath: [String: Entry] = [:]
    nonisolated(unsafe) private static var byToken: [String: String] = [:]
    nonisolated(unsafe) private static var order: [String] = []
    /// Being read now, and what could not be (not read again).
    nonisolated(unsafe) private static var reading: Set<String> = []
    nonisolated(unsafe) private static var unreadable: Set<String> = []
    private static let lock = NSLock()

    /// A small picture for `path` made from the image's bytes; false when
    /// they are not an image.
    @discardableResult
    static func remember(path: String, data: Data) -> Bool {
        guard let png = small(data: data) else { return false }
        remember(path: path, png: png)
        return true
    }

    /// A small picture already made (the composer's chip) for `path`.
    static func remember(path: String, png: Data) {
        lock.withLock {
            unreadable.remove(path)
            if touch(path) != nil { return }
            let entry = Entry(token: UUID().uuidString.lowercased(), png: png)
            byPath[path] = entry
            byToken[entry.token] = path
            order.append(path)
            while order.count > capacity {
                let old = order.removeFirst()
                if let gone = byPath.removeValue(forKey: old) { byToken[gone.token] = nil }
            }
        }
    }

    /// The page's URL for the small picture of `path`, when there is one.
    static func url(for path: String) -> String? {
        lock.withLock { touch(path) }.map { "senate-app://thumb/\($0.token)" }
    }

    /// The scheme handler's read: what a token serves.
    static func data(token: String) -> Data? {
        lock.withLock { byToken[token].flatMap { touch($0) }?.png }
    }

    /// Whether `path` is an image in a session's drops on its machine
    /// (`<home>/drops/<session>/…`, or a host's `hosts/<host>/drops/…`):
    /// what is worth reading for a picture.
    static func isDropImage(_ path: String) -> Bool {
        let parts = path.split(separator: "/", omittingEmptySubsequences: true)
        guard path.hasPrefix("/"), !parts.contains(".."),
              let i = parts.firstIndex(of: "drops"), i > 0, i < parts.count - 1
        else { return false }
        return Attachment.imageExtensions.contains((path as NSString).pathExtension.lowercased())
    }

    /// Take `path` to read now: not pictured yet, not being read, not
    /// found unreadable before. The reader calls `finish` after.
    static func claim(_ path: String) -> Bool {
        lock.withLock {
            guard byPath[path] == nil, !reading.contains(path), !unreadable.contains(path) else { return false }
            reading.insert(path)
            return true
        }
    }

    /// The read of `path` is over (its picture remembered when it worked).
    static func finish(_ path: String, ok: Bool) {
        lock.withLock {
            reading.remove(path)
            if !ok { unreadable.insert(path) }
        }
    }

    /// A small PNG of the image, read with ImageIO (never decoded whole);
    /// nil for what is not an image or is absurdly large.
    static func small(_ source: CGImageSource) -> Data? {
        guard let props = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
              let w = props[kCGImagePropertyPixelWidth] as? Int, let h = props[kCGImagePropertyPixelHeight] as? Int,
              w > 0, h > 0, w * h <= maxSourcePixels
        else { return nil }
        let options: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: maxPixels,
            kCGImageSourceShouldCacheImmediately: true,
        ]
        guard let image = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary) else { return nil }
        let out = NSMutableData()
        guard let dest = CGImageDestinationCreateWithData(out, UTType.png.identifier as CFString, 1, nil) else { return nil }
        CGImageDestinationAddImage(dest, image, nil)
        return CGImageDestinationFinalize(dest) ? out as Data : nil
    }

    static func small(data: Data) -> Data? {
        CGImageSourceCreateWithData(data as CFData, nil).flatMap(small)
    }

    /// Mark `path` as just used (under the lock).
    private static func touch(_ path: String) -> Entry? {
        guard let entry = byPath[path] else { return nil }
        if let i = order.firstIndex(of: path) { order.remove(at: i); order.append(path) }
        return entry
    }

    #if DEBUG
    static var count: Int { lock.withLock { byPath.count } }
    static func reset() {
        lock.withLock {
            byPath = [:]; byToken = [:]; order = []; reading = []; unreadable = []
        }
    }
    #endif
}

// MARK: - Views

/// The `+` beside a composer (or the terminal's paperclip): Photos, Files
/// or a folder, the image on the clipboard.
struct AttachmentMenu: View {
    var symbol = "plus.circle.fill"
    var disabled = false
    let photos: () -> Void
    let files: () -> Void
    let paste: () -> Void

    var body: some View {
        Menu {
            Button(String(localized: "Photos…"), systemImage: "photo.on.rectangle", action: photos)
            Button(String(localized: "Files or Folder…"), systemImage: "folder", action: files)
            Button(String(localized: "Paste Image"), systemImage: "doc.on.clipboard", action: paste)
                .disabled(!UIPasteboard.general.hasImages)
        } label: {
            Image(systemName: symbol)
                .font(.system(size: 15, weight: .medium))
                .frame(width: 32, height: 32)
                .contentShape(Rectangle())
        }
        .disabled(disabled)
        .accessibilityLabel(String(localized: "Attach"))
    }
}

/// The Photos picker (up to 10 images) and the Files picker (files and
/// folders, several at once) for one composer or terminal; what is chosen
/// goes to `add`.
struct AttachmentPickers: ViewModifier {
    @Binding var photos: Bool
    @Binding var files: Bool
    let add: ([Attachment]) -> Void
    @State private var items: [PhotosPickerItem] = []

    func body(content: Content) -> some View {
        content
            .photosPicker(isPresented: $photos, selection: $items, maxSelectionCount: 10,
                          selectionBehavior: .ordered, matching: .images)
            .onChange(of: items) {
                let picked = items
                guard !picked.isEmpty else { return }
                items = []
                Task { add(await Attachment.load(picked)) }
            }
            .fileImporter(isPresented: $files, allowedContentTypes: [.item, .folder], allowsMultipleSelection: true) { result in
                guard case let .success(urls) = result else { return }
                add(urls.map { Attachment.file($0, scoped: true) })
            }
    }
}

/// Photos, files and folders dropped on a view (iPad Split View and Slide
/// Over): an accent border while something is over it.
struct AttachmentDrop: ViewModifier {
    var enabled = true
    let add: ([Attachment]) -> Void
    @State private var targeted = false

    func body(content: Content) -> some View {
        content
            .overlay {
                if targeted {
                    RoundedRectangle(cornerRadius: 14)
                        .strokeBorder(Color.accentColor, lineWidth: 3)
                        .background(Color.accentColor.opacity(0.08), in: .rect(cornerRadius: 14))
                        .allowsHitTesting(false)
                }
            }
            .onDrop(of: [.fileURL, .image, .item], isTargeted: enabled ? $targeted : .constant(false)) { providers in
                guard enabled, !providers.isEmpty else { return false }
                Task { add(await Attachment.load(providers)) }
                return true
            }
    }
}

extension View {
    func attachmentPickers(photos: Binding<Bool>, files: Binding<Bool>, add: @escaping ([Attachment]) -> Void) -> some View {
        modifier(AttachmentPickers(photos: photos, files: files, add: add))
    }

    func attachmentDrop(enabled: Bool = true, add: @escaping ([Attachment]) -> Void) -> some View {
        modifier(AttachmentDrop(enabled: enabled, add: add))
    }
}

/// What is about to be sent, above the composer: a chip each, removable.
struct AttachmentStrip: View {
    @Binding var attachments: [Attachment]
    var disabled = false

    var body: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(attachments) { file in
                    chip(file)
                }
            }
            .padding(.vertical, 2)
        }
    }

    /// Its size, when it is bytes or a file (a folder's is not read).
    private func size(_ file: Attachment) -> String? {
        let bytes: Int64?
        switch file.content {
        case let .bytes(data): bytes = Int64(data.count)
        case let .file(url, _, _):
            bytes = file.isFolder ? nil : (try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize).map(Int64.init)
        }
        return bytes.map { ByteCountFormatter.string(fromByteCount: $0, countStyle: .file) }
    }

    private func chip(_ file: Attachment) -> some View {
        HStack(spacing: 6) {
            if let png = file.thumbnail, let image = UIImage(data: png) {
                Image(uiImage: image).resizable().scaledToFill()
                    .frame(width: 28, height: 28)
                    .clipShape(.rect(cornerRadius: 5))
            } else {
                Image(systemName: file.isFolder ? "folder.fill" : "doc.fill")
                    .foregroundStyle(.secondary)
                    .frame(width: 28, height: 28)
            }
            VStack(alignment: .leading, spacing: 0) {
                Text(file.name).font(.caption).lineLimit(1).truncationMode(.middle).frame(maxWidth: 140, alignment: .leading)
                if let size = size(file) {
                    Text(size).font(.caption2).foregroundStyle(Theme.onSurfaceVariant)
                }
            }
            Button {
                file.discard()
                attachments.removeAll { $0.id == file.id }
            } label: {
                Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary)
            }
            .buttonStyle(.plain)
            .disabled(disabled)
            .accessibilityLabel(String(localized: "Remove \(file.name)"))
        }
        .padding(.leading, 4)
        .padding(.trailing, 8)
        .padding(.vertical, 4)
        .background(Theme.containerHigh, in: Capsule())
    }
}

/// An upload's progress: its label and a bar (a pill over the terminal).
struct UploadProgressView: View {
    let meter: UploadMeter

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(meter.label).font(.caption).lineLimit(1).truncationMode(.middle)
            if let fraction = meter.fraction {
                ProgressView(value: fraction)
            } else {
                ProgressView().progressViewStyle(.linear)
            }
        }
        .accessibilityElement(children: .combine)
    }
}
