import AppKit
import Foundation
import ImageIO
import UniformTypeIdentifiers

/// A file, folder or picture to send with a note to a session: dropped on
/// its composer, chosen or pasted into it. It is staged in the session's
/// drops on send, and the note carries the path the agent can read there.
///
/// A file or folder on disk is kept by its URL and streamed from disk when
/// sent (`sessionDropPath`), never read whole into memory here; a picture
/// pasted or picked from Photos has only its bytes (`sessionDrop`). A file
/// the system lends the app for a drag only (`isEphemeralSystemDrop`, such
/// as the screenshot thumbnail's) is read into memory at once and sent as
/// bytes under its own name.
struct Attachment: Identifiable, Equatable {
    enum Content: Equatable {
        /// Bytes in memory: a pasted screenshot, a photo.
        case bytes(Data)
        /// A file or folder (a package such as `.xcresult` too) on this Mac.
        case file(URL)
    }

    let id = UUID()
    let name: String
    let content: Content
    /// A small picture of it, when it is an image.
    let thumbnail: NSImage?
    /// A folder or package: sent as a folder, unpacked there.
    let isFolder: Bool
    /// Its size in bytes (a folder's: its files' together).
    let size: Int

    init(name: String, data: Data, thumbnail: NSImage?) {
        self.name = name
        content = .bytes(data)
        self.thumbnail = thumbnail
        isFolder = false
        size = data.count
    }

    init(name: String, fileURL: URL, thumbnail: NSImage?, isFolder: Bool, size: Int) {
        self.name = name
        content = .file(fileURL)
        self.thumbnail = thumbnail
        self.isFolder = isFolder
        self.size = size
    }

    static func == (a: Attachment, b: Attachment) -> Bool { a.id == b.id }

    /// Its bytes, when it is held in memory.
    var data: Data? {
        if case let .bytes(data) = content { return data }
        return nil
    }

    /// The file or folder on disk it stands for.
    var fileURL: URL? {
        if case let .file(url) = content { return url }
        return nil
    }

    /// The daemon takes up to 100 MiB a drop.
    nonisolated static let limit = 100 * 1024 * 1024
    /// A folder goes with at most this many entries.
    nonisolated static let folderEntryLimit = 4_096

    /// Why a file could not be taken.
    enum Refusal: LocalizedError, Equatable {
        case tooLarge(String)
        case tooManyFiles(String)
        case unreadable(String)

        var errorDescription: String? {
            switch self {
            case let .tooLarge(name):
                LFallback("drop.too_large", "“%@” is larger than 100 MiB.", name)
            case let .tooManyFiles(name):
                LFallback("drop.too_many_files", "“%@” has more than 4,096 files.", name)
            case let .unreadable(name):
                LFallback("drop.unreadable", "“%@” could not be read.", name)
            }
        }
    }

    /// A file or folder dropped, chosen or pasted by its URL: kept by its
    /// URL (nothing is read but a small picture of an image), its size
    /// checked now. A link is taken for what it points to.
    ///
    /// A system drag's temporary file (`isEphemeralSystemDrop`) is read
    /// now instead and kept as bytes under its own name: only this app may
    /// read it, and not for long (see there). `read` is its bytes when they
    /// were already read, as soon as the drop came.
    static func file(_ url: URL, read: Data? = nil) throws -> Attachment {
        let original = url
        let url = url.standardizedFileURL.resolvingSymlinksInPath()
        let name = url.lastPathComponent
        if let data = try read ?? ephemeralBytes(original) {
            let isImage = UTType(filenameExtension: url.pathExtension)?.conforms(to: .image) ?? false
            return Attachment(name: name, data: data, thumbnail: isImage ? Thumbnails.image(data) : nil)
        }
        let keys: Set<URLResourceKey> = [.isDirectoryKey, .isRegularFileKey, .fileSizeKey, .contentTypeKey]
        guard let values = try? url.resourceValues(forKeys: keys) else { throw Refusal.unreadable(name) }
        if values.isDirectory == true {
            let size = try folderSize(url)
            return Attachment(name: name, fileURL: url, thumbnail: nil, isFolder: true, size: size)
        }
        guard values.isRegularFile == true else { throw Refusal.unreadable(name) }
        let size = values.fileSize ?? 0
        guard size <= limit else { throw Refusal.tooLarge(name) }
        let isImage = values.contentType?.conforms(to: .image) ?? false
        return Attachment(name: name, fileURL: url, thumbnail: isImage ? Thumbnails.image(at: url) : nil,
                          isFolder: false, size: size)
    }

    /// Whether `url` is a file the system lends for one drag: a component
    /// of its path (as given, or with links followed) is `TemporaryItems`
    /// or starts with `NSIRD_`, case ignored. The screenshot thumbnail
    /// (⇧⌘4, ⇧⌘5) drags
    /// `/var/folders/…/T/TemporaryItems/NSIRD_screencaptureui_XXXXXX/Screenshot ….png`:
    /// only the process the drag was dropped on may read it (its
    /// `com.apple.macl`), so neither the daemon nor an agent in a terminal
    /// can open that path, and `screencaptureui` removes it seconds later.
    /// Such a file is read by the app at once and sent as bytes.
    ///
    /// Any other file, in `/tmp` or anywhere else, is not: it is still
    /// typed or streamed by its path.
    nonisolated static func isEphemeralSystemDrop(_ url: URL) -> Bool {
        guard url.isFileURL else { return false }
        func lent(_ path: String) -> Bool {
            (path as NSString).pathComponents.contains { part in
                let part = part.lowercased()
                return part == "temporaryitems" || part.hasPrefix("nsird_")
            }
        }
        return lent(url.path) || lent(url.standardizedFileURL.resolvingSymlinksInPath().path)
    }

    /// A system drag's temporary file (`isEphemeralSystemDrop`), read
    /// whole into memory now, not mapped: it stays whole when the file
    /// goes. Nil for anything else (a folder too). Refused past 100 MiB,
    /// or when it cannot be read.
    nonisolated static func ephemeralBytes(_ url: URL, limit: Int = limit) throws -> Data? {
        guard isEphemeralSystemDrop(url) else { return nil }
        let name = url.lastPathComponent
        let scoped = url.startAccessingSecurityScopedResource()
        defer { if scoped { url.stopAccessingSecurityScopedResource() } }
        let values = try? url.resourceValues(forKeys: [.isDirectoryKey, .isRegularFileKey, .fileSizeKey])
        if values?.isDirectory == true { return nil }
        if let values {
            guard values.isRegularFile == true else { throw Refusal.unreadable(name) }
            guard (values.fileSize ?? 0) <= limit else { throw Refusal.tooLarge(name) }
        }
        let data: Data
        do { data = try Data(contentsOf: url) } catch { throw Refusal.unreadable(name) }
        guard data.count <= limit else { throw Refusal.tooLarge(name) }
        return data
    }

    /// A folder's files' size together, refused past 100 MiB or 4,096
    /// entries (counted as the daemon does: every file and folder in it;
    /// links are left out).
    nonisolated static func folderSize(_ url: URL, limit: Int = limit, entryLimit: Int = folderEntryLimit) throws -> Int {
        let name = url.lastPathComponent
        let keys: [URLResourceKey] = [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey]
        guard let walk = FileManager.default.enumerator(at: url, includingPropertiesForKeys: keys, options: [],
                                                        errorHandler: { _, _ in true })
        else { throw Refusal.unreadable(name) }
        var total = 0
        var entries = 0
        for case let item as URL in walk {
            let values = try? item.resourceValues(forKeys: Set(keys))
            if values?.isSymbolicLink == true { continue }
            entries += 1
            guard entries <= entryLimit else { throw Refusal.tooManyFiles(name) }
            if values?.isRegularFile == true {
                total += values?.fileSize ?? 0
                guard total <= limit else { throw Refusal.tooLarge(name) }
            }
        }
        return total
    }

    /// A picture pasted as such (a screenshot on the clipboard): a PNG.
    static func picture(_ image: NSImage, at date: Date = Date()) -> Attachment? {
        guard let png = pngData(image), png.count <= limit else { return nil }
        return Attachment(name: pastedName(at: date), data: png, thumbnail: Thumbnails.image(png))
    }

    /// An image as PNG bytes.
    nonisolated static func pngData(_ image: NSImage) -> Data? {
        guard let tiff = image.tiffRepresentation, let rep = NSBitmapImageRep(data: tiff) else { return nil }
        return rep.representation(using: .png, properties: [:])
    }

    /// `paste-20261214-093000.png`: a pasted picture's name.
    nonisolated static func pastedName(at date: Date = Date()) -> String {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "yyyyMMdd-HHmmss"
        return "paste-\(f.string(from: date)).png"
    }

    /// A photo chosen from the system Photos picker.
    static func photo(_ data: Data, contentType: UTType? = nil, index: Int? = nil, at date: Date = Date()) throws -> Attachment {
        guard data.count <= limit else { throw CocoaError(.fileReadTooLarge) }
        let detected = CGImageSourceCreateWithData(data as CFData, nil)
            .flatMap { CGImageSourceGetType($0) as String? }
            .flatMap { UTType($0) }
        let ext = (detected ?? contentType)?.preferredFilenameExtension ?? "png"
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "yyyyMMdd-HHmmss"
        let suffix = index.map { "-\($0)" } ?? ""
        return Attachment(name: "photo-\(f.string(from: date))\(suffix).\(ext)", data: data, thumbnail: Thumbnails.image(data))
    }

    /// A path as a shell word: as it is when it has nothing the shell reads
    /// specially, else in single quotes (`'` written `'\''`).
    nonisolated static func shellQuoted(_ path: String) -> String {
        let plain = CharacterSet(charactersIn:
            "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789@%+=:,./_-")
        if !path.isEmpty, path.unicodeScalars.allSatisfy({ plain.contains($0) }) { return path }
        return "'" + path.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    /// What a terminal gets for files dropped or pasted on it: their paths
    /// as shell words, a space between, as a bracketed paste when the
    /// program asked for one, then a space to type on after.
    nonisolated static func terminalInsertion(_ paths: [String], bracketed: Bool) -> String {
        let words = paths.map(shellQuoted).joined(separator: " ")
        guard !words.isEmpty else { return "" }
        return bracketed ? "\u{1b}[200~\(words)\u{1b}[201~ " : words + " "
    }

    /// The note as sent: what was written, then each staged file's path on
    /// a line of its own, shell-quoted when it has spaces or quotes (the
    /// terminal relay's form), so the agent can open it.
    nonisolated static func noteBody(_ text: String, paths: [String]) -> String {
        let quoted = paths.map { path in
            path.contains(where: { $0.isWhitespace || $0 == "'" || $0 == "\"" })
                ? "'" + path.replacingOccurrences(of: "'", with: "'\\''") + "'"
                : path
        }
        let written = text.trimmingCharacters(in: .whitespacesAndNewlines)
        return ([written].filter { !$0.isEmpty } + [quoted.joined(separator: "\n")].filter { !$0.isEmpty })
            .joined(separator: "\n\n")
    }

    /// The image paths a note names (one a line, bare or quoted as above).
    nonisolated static func imagePaths(in text: String) -> [String] {
        text.split(whereSeparator: \.isNewline).compactMap { unwrapImagePath(String($0)) }
    }

    /// Removes standalone image-path lines whose unwrapped path is in `stripped`
    /// (so user bubbles show the rendered image without raw drop paths).
    nonisolated static func stripImagePaths(in text: String, stripped: Set<String>) -> String {
        guard !stripped.isEmpty else { return text }
        let kept = text.components(separatedBy: .newlines).filter { line in
            guard let path = unwrapImagePath(line) else { return true }
            return !stripped.contains(path)
        }
        return kept.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private nonisolated static func unwrapImagePath(_ line: String) -> String? {
        let images: Set<String> = ["png", "jpg", "jpeg", "gif", "heic", "webp", "tiff", "tif"]
        var s = line.trimmingCharacters(in: .whitespaces)
        if s.count >= 2, s.hasPrefix("'"), s.hasSuffix("'") {
            s = String(s.dropFirst().dropLast()).replacingOccurrences(of: "'\\''", with: "'")
        }
        guard s.hasPrefix("/"), images.contains((s as NSString).pathExtension.lowercased()) else { return nil }
        return s
    }
}

/// Small pictures of images sent to sessions, for the conversation's
/// cards: served to the page as `senate-app://thumb/<token>`, a token it
/// cannot guess, for images the app sent itself, that sit in a session's
/// drops under the Senate home (`drops/<session>/<drop>/<file>`, or the
/// older `hosts/<host>/drops/<drop>/<file>`), or that were read from the
/// machine that runs the session (`remember`). Nothing else is read. Only small PNGs are kept, at most `capacity`, the
/// least recently used going first; a dropped image is made again from its
/// file when asked for.
nonisolated enum Thumbnails {
    static let capacity = 200
    /// 320 points on the longer side, at 2x.
    static let maxPixels = 640
    /// Larger than this is not an image worth reading.
    static let maxSourcePixels = 400_000_000

    private struct Entry {
        let token: String
        let png: Data
    }
    nonisolated(unsafe) private static var byPath: [String: Entry] = [:]
    nonisolated(unsafe) private static var byToken: [String: String] = [:]
    nonisolated(unsafe) private static var order: [String] = []
    private static let lock = NSLock()

    /// A file the app staged: its small picture, made now from its bytes
    /// (the bytes themselves are not kept).
    static func remember(path: String, data: Data) {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil), let png = small(source) else { return }
        store(path: path, png: png)
    }

    /// A file the app staged from disk: its small picture, read from the
    /// file now.
    static func remember(path: String, file: URL) {
        guard let source = CGImageSourceCreateWithURL(file as CFURL, nil), let png = small(source) else { return }
        store(path: path, png: png)
    }

    /// Whether a small picture of `path` is kept now.
    static func has(_ path: String) -> Bool { lock.withLock { byPath[path] != nil } }

    /// Whether `path` reads as a session's drop on whichever machine wrote
    /// it: `…/drops/<session>/<drop>/<file>` or `…/drops/<drop>/<file>`.
    /// Only those are asked of another machine for their pictures.
    static func looksLikeDrop(_ path: String) -> Bool {
        let parts = (path as NSString).pathComponents
        guard path.hasPrefix("/"), !parts.contains(".."), let at = parts.lastIndex(of: "drops") else { return false }
        return [3, 4].contains(parts.count - at)
    }

    /// The page's URL for a small picture of the image at `path`, when it
    /// is one the app sent or one in a session's drops.
    static func url(for path: String, home: String?) -> String? {
        if let entry = lock.withLock({ touch(path) }) { return "senate-app://thumb/\(entry.token)" }
        guard let file = drop(path, home: home), let source = CGImageSourceCreateWithURL(file as CFURL, nil),
              let png = small(source)
        else { return nil }
        return "senate-app://thumb/\(store(path: path, png: png).token)"
    }

    /// The scheme handler's read: what a token serves.
    static func data(token: String) -> Data? {
        lock.withLock { byToken[token].flatMap { touch($0) }?.png }
    }

    /// The file at `path` when it is a session's drop under `home`:
    /// `<home>/drops/<session>/<drop>/<file>` or
    /// `<home>/hosts/<host>/drops/<drop>/<file>`, exactly, symlinks
    /// followed, a regular file of at most `Attachment.limit`.
    static func drop(_ path: String, home: String?) -> URL? {
        guard let home else { return nil }
        let root = URL(fileURLWithPath: home)
        let sessions = root.appendingPathComponent("drops").resolvingSymlinksInPath().pathComponents
        let hosts = root.appendingPathComponent("hosts").resolvingSymlinksInPath().pathComponents
        let real = URL(fileURLWithPath: path).resolvingSymlinksInPath()
        let parts = real.pathComponents
        let inSessions = parts.count == sessions.count + 3 && Array(parts.prefix(sessions.count)) == sessions
        let inHosts = parts.count == hosts.count + 4 && Array(parts.prefix(hosts.count)) == hosts
            && parts[hosts.count + 1] == "drops"
        guard inSessions || inHosts,
              let values = try? real.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey]),
              values.isRegularFile == true, (values.fileSize ?? .max) <= Attachment.limit
        else { return nil }
        return real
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

    /// The composer's chip: a small picture of what is about to be sent.
    static func image(_ data: Data) -> NSImage? {
        guard let source = CGImageSourceCreateWithData(data as CFData, nil), let png = small(source) else { return nil }
        return NSImage(data: png)
    }

    /// The composer's chip for an image file: read from disk with ImageIO,
    /// never whole.
    static func image(at url: URL) -> NSImage? {
        guard let source = CGImageSourceCreateWithURL(url as CFURL, nil), let png = small(source) else { return nil }
        return NSImage(data: png)
    }

    @discardableResult
    private static func store(path: String, png: Data) -> Entry {
        lock.withLock {
            if let entry = touch(path) { return entry }
            let entry = Entry(token: UUID().uuidString.lowercased(), png: png)
            byPath[path] = entry
            byToken[entry.token] = path
            order.append(path)
            while order.count > capacity {
                let old = order.removeFirst()
                if let gone = byPath.removeValue(forKey: old) { byToken[gone.token] = nil }
            }
            return entry
        }
    }

    /// Mark `path` as just used (under the lock).
    private static func touch(_ path: String) -> Entry? {
        guard let entry = byPath[path] else { return nil }
        if let i = order.firstIndex(of: path) { order.remove(at: i); order.append(path) }
        return entry
    }

    #if DEBUG
    static var count: Int { lock.withLock { byPath.count } }
    #endif
}
