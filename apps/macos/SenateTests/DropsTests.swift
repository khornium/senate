import AppKit
import Foundation
import ImageIO
import SwiftTerm
import Testing
@testable import Senate
import SenateCore

/// Files and folders sent to a session's drops: what the editor keeps of
/// them, how they are staged, what a terminal types for them, and the
/// pictures and files read back from the machine that runs the session.
@MainActor
@Suite struct DropsTests {
    let core = FakeCore()

    private func folder() throws -> URL {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("senate-drops-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    private func png(_ w: Int, _ h: Int) -> Data {
        let image = NSImage(size: NSSize(width: w, height: h))
        image.lockFocus()
        NSColor.systemPink.setFill()
        NSRect(x: 0, y: 0, width: w, height: h).fill()
        image.unlockFocus()
        return Attachment.pngData(image)!
    }

    // MARK: Attachments

    /// A file from disk is kept by its URL, not read into memory; an image
    /// gets a small picture, read with ImageIO.
    @Test func aFileIsKeptByItsURL() throws {
        let dir = try folder()
        let text = dir.appendingPathComponent("notes.txt")
        try Data(repeating: 65, count: 1234).write(to: text)
        let a = try Attachment.file(text)
        #expect(a.data == nil)
        #expect(a.fileURL?.lastPathComponent == "notes.txt")
        #expect(a.size == 1234 && !a.isFolder && a.thumbnail == nil)

        let image = dir.appendingPathComponent("shot.png")
        try png(900, 300).write(to: image)
        let picture = try Attachment.file(image)
        #expect(picture.data == nil)
        #expect(picture.thumbnail != nil)
    }

    /// A folder (or package) is one attachment: its files' size together,
    /// refused past the size or entry limits.
    @Test func aFolderIsOneAttachmentWithinLimits() throws {
        let dir = try folder()
        let bundle = dir.appendingPathComponent("Run.xcresult")
        try FileManager.default.createDirectory(at: bundle.appendingPathComponent("Data"), withIntermediateDirectories: true)
        try Data(count: 100).write(to: bundle.appendingPathComponent("Info.plist"))
        try Data(count: 50).write(to: bundle.appendingPathComponent("Data/blob"))
        let a = try Attachment.file(bundle)
        #expect(a.isFolder && a.size == 150 && a.data == nil && a.thumbnail == nil)
        #expect(a.name == "Run.xcresult")

        #expect(throws: Attachment.Refusal.tooLarge("Run.xcresult")) {
            try Attachment.folderSize(bundle, limit: 120)
        }
        // Three entries: the folder Data, its blob, Info.plist.
        #expect(try Attachment.folderSize(bundle, entryLimit: 3) == 150)
        #expect(throws: Attachment.Refusal.tooManyFiles("Run.xcresult")) {
            try Attachment.folderSize(bundle, entryLimit: 2)
        }
    }

    /// Paths typed into a terminal: shell words, one paste, a space after.
    @Test func pathsAreTypedAsShellWords() {
        #expect(Attachment.shellQuoted("/h/drops/s/d/a.png") == "/h/drops/s/d/a.png")
        #expect(Attachment.shellQuoted("/h/my shot.png") == "'/h/my shot.png'")
        #expect(Attachment.shellQuoted("/h/it's;rm") == "'/h/it'\\''s;rm'")
        #expect(Attachment.shellQuoted("/h/$(x)") == "'/h/$(x)'")
        #expect(Attachment.terminalInsertion(["/a/b", "/c d"], bracketed: true) == "\u{1b}[200~/a/b '/c d'\u{1b}[201~ ")
        #expect(Attachment.terminalInsertion(["/a/b"], bracketed: false) == "/a/b ")
        #expect(Attachment.terminalInsertion([], bracketed: true) == "")
    }

    // MARK: Thumbnails

    /// The daemon's session layout `<home>/drops/<session>/<drop>/<file>`
    /// is read as the older host layout is; one level off is not.
    @Test func thumbnailsReadTheSessionDropsLayout() throws {
        let home = try folder()
        let drop = home.appendingPathComponent("drops/s-claude/01DROP")
        try FileManager.default.createDirectory(at: drop, withIntermediateDirectories: true)
        let file = drop.appendingPathComponent("shot.png")
        try png(40, 40).write(to: file)
        #expect(Thumbnails.drop(file.path, home: home.path) != nil)
        let shallow = home.appendingPathComponent("drops/s-claude/flat.png")
        try png(4, 4).write(to: shallow)
        #expect(Thumbnails.drop(shallow.path, home: home.path) == nil)
        let deep = drop.appendingPathComponent("folder")
        try FileManager.default.createDirectory(at: deep, withIntermediateDirectories: true)
        try png(4, 4).write(to: deep.appendingPathComponent("x.png"))
        #expect(Thumbnails.drop(deep.appendingPathComponent("x.png").path, home: home.path) == nil)

        #expect(Thumbnails.looksLikeDrop("/Users/a/.senate/drops/s-1/01D/shot.png"))
        #expect(Thumbnails.looksLikeDrop("/Users/a/.senate/hosts/h/drops/01D/shot.png"))
        #expect(!Thumbnails.looksLikeDrop("/Users/a/project/shot.png"))
        #expect(!Thumbnails.looksLikeDrop("/Users/a/.senate/drops/s-1/01D/sub/dir/shot.png"))
        #expect(!Thumbnails.looksLikeDrop("/x/drops/../../etc/a.png"))
        #expect(!Thumbnails.looksLikeDrop("drops/s/d/a.png"))
    }

    /// A drop's picture this Mac cannot read is read from the session's
    /// machine once; its rows are told; a refusal is not asked again.
    @Test func remotePicturesAreReadOnceAndTheirRowsTold() async throws {
        let path = "/Users/far/.senate/drops/s-remote/01D/\(UUID().uuidString).png"
        let missing = "/Users/far/.senate/drops/s-remote/01D/\(UUID().uuidString).png"
        core.remoteFiles = [path: png(30, 20)]
        let thumbs = RemoteThumbnails()
        thumbs.core = { [core] in core }
        var told = 0
        thumbs.hydrated = { told += 1 }

        #expect(thumbs.wants(path, session: "s-remote"))
        #expect(!thumbs.wants("/Users/far/project/a.png", session: "s-remote"), "not a drop")
        thumbs.request(path, session: "s-remote", row: 7)
        thumbs.request(path, session: "s-remote", row: 8)
        thumbs.request(missing, session: "s-remote", row: 9)
        for _ in 0..<200 where told == 0 || thumbs.version(of: 8) == 0 { try await Task.sleep(for: .milliseconds(5)) }
        #expect(Thumbnails.has(path))
        #expect(thumbs.version(of: 7) == 1 && thumbs.version(of: 8) == 1)
        #expect(thumbs.version(of: 9) == 0)
        #expect(told >= 1)
        let reads = core.calls.filter { $0.hasPrefix("read ") }
        #expect(reads.filter { $0.contains(path) }.count == 1, "asked once")
        #expect(reads.contains("read s-remote \(path) \(20 * 1024 * 1024)"))

        // Kept now, and the refused one is not asked again.
        for _ in 0..<200 where thumbs.wants(missing, session: "s-remote") { try await Task.sleep(for: .milliseconds(5)) }
        #expect(!thumbs.wants(path, session: "s-remote"))
        #expect(!thumbs.wants(missing, session: "s-remote"))
        thumbs.request(missing, session: "s-remote", row: 9)
        try await Task.sleep(for: .milliseconds(20))
        #expect(core.calls.filter { $0.hasPrefix("read ") && $0.contains(missing) }.count == 1)
    }

    // MARK: The terminal

    private func pasteboard() -> NSPasteboard {
        let pb = NSPasteboard(name: NSPasteboard.Name("senate-tests-\(UUID().uuidString)"))
        pb.clearContents()
        return pb
    }

    /// A drop's files are ours, a picture alone is ours; text (with or
    /// without a picture) is the terminal's own.
    @Test func whatADropHoldsForTheSession() throws {
        let files = pasteboard()
        let a = URL(fileURLWithPath: "/tmp/a.txt"), b = URL(fileURLWithPath: "/tmp/b dir")
        files.writeObjects([a as NSURL, b as NSURL])
        #expect(TerminalDrops.dropped(on: files) == [.file(a), .file(b)])

        let picture = pasteboard()
        picture.writeObjects([NSImage(data: png(8, 8))!])
        let items = TerminalDrops.dropped(on: picture, at: Date(timeIntervalSince1970: 0))
        guard case let .bytes(name, data)? = items.first, items.count == 1 else {
            Issue.record("a picture: \(items)")
            return
        }
        #expect(name.hasPrefix("paste-") && name.hasSuffix(".png"))
        #expect(CGImageSourceCreateWithData(data as CFData, nil) != nil)

        let text = pasteboard()
        text.setString("echo hi", forType: .string)
        #expect(TerminalDrops.dropped(on: text).isEmpty)
        let both = pasteboard()
        both.declareTypes([.string, .tiff], owner: nil)
        both.setString("caption", forType: .string)
        both.setData(NSImage(data: png(8, 8))!.tiffRepresentation, forType: .tiff)
        #expect(TerminalDrops.dropped(on: both).isEmpty)
    }

    /// A terminal, its drops and what it typed, for `session`.
    private func terminal(uploadsFiles: Bool) -> (DropTerminalView, TerminalDrops, Typed) {
        let typed = Typed()
        let view = DropTerminalView(frame: NSRect(x: 0, y: 0, width: 400, height: 200))
        view.terminalDelegate = typed
        // The program asked for bracketed paste.
        view.feed(text: "\u{1b}[?2004h")
        let drops = TerminalDrops()
        drops.sessionId = "s-claude"
        drops.core = { [core] in core }
        drops.uploadsFiles = uploadsFiles
        drops.view = view
        view.drops = drops
        return (view, drops, typed)
    }

    /// ⌘V never uploads or rewrites: files (Finder ⌘C), a copied path, and
    /// text all go to the terminal's own paste. Only a screenshot alone in
    /// memory (no file, no text) is staged, as PNG, and its path typed.
    @Test func aPasteUploadsOnlyAScreenshotInMemory() async throws {
        let dir = try folder()
        let file = dir.appendingPathComponent("notes.txt")
        try Data("hello".utf8).write(to: file)
        for uploadsFiles in [false, true] {
            let (_, drops, typed) = terminal(uploadsFiles: uploadsFiles)
            let start = core.calls.count
            var calls: [String] { Array(core.calls.dropFirst(start)) }

            // Finder's ⌘C: the file's URL, its name as text, its icon.
            let finder = pasteboard()
            finder.writeObjects([file as NSURL, NSImage(data: png(8, 8))!])
            finder.setString(file.lastPathComponent, forType: .string)
            #expect(TerminalDrops.pasted(on: finder) == nil)
            #expect(!drops.takePaste(finder))
            // A file URL alone, a picture with it: still not ours.
            let urlOnly = pasteboard()
            urlOnly.writeObjects([file as NSURL])
            #expect(!drops.takePaste(urlOnly))
            let urlAndPicture = pasteboard()
            urlAndPicture.writeObjects([file as NSURL, NSImage(data: png(8, 8))!])
            #expect(TerminalDrops.pasted(on: urlAndPicture) == nil)
            #expect(!drops.takePaste(urlAndPicture))
            // ⌥⌘C's path, and plain text.
            let path = pasteboard()
            path.setString(file.path, forType: .string)
            #expect(!drops.takePaste(path))
            let text = pasteboard()
            text.setString("echo hi", forType: .string)
            #expect(!drops.takePaste(text))
            #expect(calls.filter { $0.hasPrefix("drop") }.isEmpty)
            #expect(typed.text.isEmpty && !drops.busy)

            // ⌃⇧⌘4 to the clipboard: a picture alone.
            let shot = pasteboard()
            shot.writeObjects([NSImage(data: png(8, 8))!])
            guard case let .bytes(name, data)? = TerminalDrops.pasted(on: shot) else {
                Issue.record("a screenshot")
                return
            }
            #expect(name.hasPrefix("paste-") && name.hasSuffix(".png"))
            #expect(CGImageSourceCreateWithData(data as CFData, nil) != nil)
            #expect(drops.takePaste(shot))
            for _ in 0..<200 where drops.busy { try await Task.sleep(for: .milliseconds(5)) }
            let staged = calls.filter { $0.hasPrefix("dropTerminal s-claude paste-") }
            #expect(staged.count == 1)
            #expect(calls.filter { $0.hasPrefix("dropPath ") }.isEmpty)
            #expect(typed.text.hasPrefix("\u{1b}[200~/tmp/senate-fake/drops/s-claude/") && typed.text.hasSuffix(".png\u{1b}[201~ "))
        }
    }

    /// A drop on a terminal of a session on this Mac types the files' own
    /// paths, quoted: nothing is copied or uploaded. A missing file is not
    /// typed. A picture with no file is still staged.
    @Test func aDropOnThisMacsSessionTypesTheOwnPaths() async throws {
        let dir = try folder()
        let file = dir.appendingPathComponent("my log.txt")
        try Data("hello".utf8).write(to: file)
        let sub = dir.appendingPathComponent("Results")
        try FileManager.default.createDirectory(at: sub, withIntermediateDirectories: true)
        let (_, drops, typed) = terminal(uploadsFiles: false)

        let files = pasteboard()
        files.writeObjects([file as NSURL, sub as NSURL])
        #expect(drops.takeDrop(files))
        #expect(!drops.busy)
        #expect(typed.text == "\u{1b}[200~\(Attachment.shellQuoted(file.path)) \(Attachment.shellQuoted(sub.path))\u{1b}[201~ ")
        #expect(core.calls.filter { $0.hasPrefix("drop") }.isEmpty, "nothing uploaded")

        typed.text = ""
        let gone = pasteboard()
        gone.writeObjects([dir.appendingPathComponent("no such file") as NSURL])
        #expect(!drops.takeDrop(gone))
        #expect(typed.text.isEmpty)

        let shot = pasteboard()
        shot.writeObjects([NSImage(data: png(6, 6))!])
        #expect(drops.takeDrop(shot))
        for _ in 0..<200 where drops.busy { try await Task.sleep(for: .milliseconds(5)) }
        #expect(core.calls.filter { $0.hasPrefix("dropTerminal s-claude paste-") }.count == 1)
        #expect(core.calls.filter { $0.hasPrefix("dropPath ") }.isEmpty)
    }

    /// A drop on a terminal of a session on another machine: the files go
    /// to the session's drops as from its terminal, then their paths there
    /// are typed in as one bracketed paste; a picture goes as terminal bytes.
    @Test func terminalDropsUploadThenTypeTheRemotePaths() async throws {
        let dir = try folder()
        let file = dir.appendingPathComponent("my log.txt")
        try Data("hello".utf8).write(to: file)
        let sub = dir.appendingPathComponent("Results")
        try FileManager.default.createDirectory(at: sub, withIntermediateDirectories: true)
        try Data("x".utf8).write(to: sub.appendingPathComponent("a"))

        let (_, drops, typed) = terminal(uploadsFiles: true)
        let dropped = pasteboard()
        dropped.writeObjects([file as NSURL, sub as NSURL])
        #expect(drops.takeDrop(dropped))
        #expect(drops.busy)
        for _ in 0..<200 where drops.busy { try await Task.sleep(for: .milliseconds(5)) }
        #expect(core.calls.filter { $0.hasPrefix("dropPath ") } == [
            "dropPath s-claude my log.txt terminal=true", "dropPath s-claude Results terminal=true",
        ])
        #expect(typed.text == "\u{1b}[200~'/tmp/senate-fake/drops/s-claude/d1/my log.txt' /tmp/senate-fake/drops/s-claude/d1/Results\u{1b}[201~ ")
        #expect(drops.upload == nil)

        typed.text = ""
        let shot = png(6, 6)
        drops.send([.bytes(name: "paste-1.png", data: shot)])
        for _ in 0..<200 where drops.busy { try await Task.sleep(for: .milliseconds(5)) }
        #expect(core.calls.contains("dropTerminal s-claude paste-1.png \(shot.count)"))
        #expect(typed.text == "\u{1b}[200~/tmp/senate-fake/drops/s-claude/d2/paste-1.png\u{1b}[201~ ")

        // Refused: nothing typed, the capsule says why.
        typed.text = ""
        core.failNext = .Failed(message: "the session is gone")
        drops.send([.file(file)])
        for _ in 0..<200 where drops.busy { try await Task.sleep(for: .milliseconds(5)) }
        #expect(typed.text.isEmpty)
        #expect(drops.upload?.failed?.contains("the session is gone") == true)

        // A watched terminal (keys refused) takes nothing: text pastes.
        drops.accepting = { false }
        let files = pasteboard()
        files.writeObjects([file as NSURL])
        #expect(!drops.takeDrop(files))
        #expect(!drops.takePaste(files))
        #expect(!drops.accepts(files))
    }

    // MARK: A system drag's temporary file

    /// The screenshot thumbnail's file (⇧⌘4, ⇧⌘5), as `screencaptureui`
    /// drags it: in `TemporaryItems/NSIRD_screencaptureui_…`, which only
    /// the app it was dropped on may read, and which goes seconds later.
    private func screenshotDrop() throws -> (file: URL, dir: URL, png: Data) {
        let dir = try folder()
            .appendingPathComponent("TemporaryItems/NSIRD_screencaptureui_\(UUID().uuidString.prefix(6))")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let file = dir.appendingPathComponent("Screenshot 2026-12-15 at 1.33.38 PM.png")
        let data = png(30, 20)
        try data.write(to: file)
        return (file, dir, data)
    }

    /// `TemporaryItems` and `NSIRD_…` mark a system drag's temporary file,
    /// case ignored, links followed or not; anything else is a file.
    @Test func aSystemDragsTemporaryFileIsKnown() throws {
        let paths = [
            "/var/folders/bs/x1y2z3/T/TemporaryItems/NSIRD_screencaptureui_UbYO2C/Screenshot 2026-12-15 at 1.33.38 PM.png",
            "/private/var/folders/bs/x1y2z3/T/TemporaryItems/shot.png",
            "/var/folders/bs/x1y2z3/T/temporaryitems/nsird_screencaptureui_abc/a.png",
            "/var/folders/bs/x1y2z3/T/NSIRD_Preview_abc/a.png",
        ]
        for path in paths {
            #expect(Attachment.isEphemeralSystemDrop(URL(fileURLWithPath: path)), "\(path)")
        }
        for path in ["/Users/wendell/Desktop/Screenshot.png", "/tmp/notes.txt", "/Users/a/TemporaryItemsX/a.png",
                     "/Users/a/MY_NSIRD/a.png"] {
            #expect(!Attachment.isEphemeralSystemDrop(URL(fileURLWithPath: path)), "\(path)")
        }
        #expect(!Attachment.isEphemeralSystemDrop(URL(string: "https://x/TemporaryItems/a.png")!))

        // Through a link: the link's own path says nothing, its target does.
        let (file, _, _) = try screenshotDrop()
        let link = try folder().appendingPathComponent("shot.png")
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: file)
        #expect(Attachment.isEphemeralSystemDrop(link))
        #expect(!Attachment.isEphemeralSystemDrop(try folder().appendingPathComponent("plain.png")))
    }

    /// The composer reads a system drag's temporary file at once: bytes,
    /// under its own name, with a small picture, still sent whole after
    /// `screencaptureui` has removed its folder. An ordinary file is kept
    /// by its URL still.
    @Test func aScreenshotThumbnailDropIsReadIntoTheComposer() async throws {
        let (file, dir, data) = try screenshotDrop()
        let a = try Attachment.file(file)
        #expect(a.name == "Screenshot 2026-12-15 at 1.33.38 PM.png")
        #expect(a.data == data && a.fileURL == nil && a.size == data.count && !a.isFolder)
        #expect(a.thumbnail != nil)
        try FileManager.default.removeItem(at: dir)
        #expect(!FileManager.default.fileExists(atPath: file.path))

        let store = CoreStore(makeCore: { [core] in core }, defaults: UserDefaults(suiteName: "senate-tests-\(UUID())")!,
                              notifications: false)
        let paths = try await store.stage([a], sessionId: "s-claude", core: core)
        #expect(paths == ["/tmp/senate-fake/drops/fixture/Screenshot 2026-12-15 at 1.33.38 PM.png"])
        #expect(core.calls.contains("drop s-claude Screenshot 2026-12-15 at 1.33.38 PM.png \(data.count)"))
        #expect(core.calls.filter { $0.hasPrefix("dropPath ") }.isEmpty)

        // Read as the drop came (the provider's callback): taken from those
        // bytes, though the file is gone.
        let early = try Attachment.file(file, read: data)
        #expect(early.data == data && early.name == "Screenshot 2026-12-15 at 1.33.38 PM.png")
        // Gone before it was read: refused, not kept by a path no one can open.
        #expect(throws: Attachment.Refusal.unreadable("Screenshot 2026-12-15 at 1.33.38 PM.png")) {
            try Attachment.file(file)
        }
        #expect(throws: Attachment.Refusal.tooLarge("big.png")) {
            let (_, again, _) = try screenshotDrop()
            let big = again.appendingPathComponent("big.png")
            try Data(count: 64).write(to: big)
            _ = try Attachment.ephemeralBytes(big, limit: 63)
        }
        #expect(try Attachment.ephemeralBytes(try folder().appendingPathComponent("plain.png")) == nil)
    }

    /// A screenshot thumbnail dropped on a terminal of a session on this
    /// Mac: its path is never typed (the agent may not open it); it is read
    /// as it is dropped, staged as terminal bytes under its own name, even
    /// though its folder is gone at once, and the staged path is typed.
    @Test func aScreenshotThumbnailDropOnThisMacIsStaged() async throws {
        let (file, dir, data) = try screenshotDrop()
        let (_, drops, typed) = terminal(uploadsFiles: false)
        let start = core.calls.count
        var calls: [String] { Array(core.calls.dropFirst(start)) }

        let shot = pasteboard()
        shot.writeObjects([file as NSURL])
        #expect(TerminalDrops.dropped(on: shot) == [.bytes(name: file.lastPathComponent, data: data)])
        #expect(drops.takeDrop(shot))
        try FileManager.default.removeItem(at: dir)
        for _ in 0..<200 where drops.busy { try await Task.sleep(for: .milliseconds(5)) }
        #expect(calls == ["dropTerminal s-claude Screenshot 2026-12-15 at 1.33.38 PM.png \(data.count)"])
        #expect(typed.text == "\u{1b}[200~'/tmp/senate-fake/drops/s-claude/d2/Screenshot 2026-12-15 at 1.33.38 PM.png'\u{1b}[201~ ")
        #expect(!typed.text.contains("NSIRD_") && !typed.text.contains("TemporaryItems"))
        #expect(Thumbnails.has("/tmp/senate-fake/drops/s-claude/d2/Screenshot 2026-12-15 at 1.33.38 PM.png"))
    }

    /// An ordinary file and a screenshot thumbnail dropped together on this
    /// Mac's session: the file's own path (not uploaded), the screenshot
    /// staged, typed in the drop's order. For another machine's session
    /// both are uploaded, in order.
    @Test func aMixedDropKeepsItsOrder() async throws {
        let (shotFile, _, data) = try screenshotDrop()
        let dir = try folder()
        let file = dir.appendingPathComponent("my log.txt")
        try Data("hello".utf8).write(to: file)
        let staged = "'/tmp/senate-fake/drops/s-claude/d2/Screenshot 2026-12-15 at 1.33.38 PM.png'"

        let (_, local, localTyped) = terminal(uploadsFiles: false)
        var start = core.calls.count
        let both = pasteboard()
        both.writeObjects([shotFile as NSURL, file as NSURL])
        #expect(local.takeDrop(both))
        for _ in 0..<200 where local.busy { try await Task.sleep(for: .milliseconds(5)) }
        #expect(Array(core.calls.dropFirst(start)) == ["dropTerminal s-claude Screenshot 2026-12-15 at 1.33.38 PM.png \(data.count)"])
        #expect(localTyped.text == "\u{1b}[200~\(staged) \(Attachment.shellQuoted(file.path))\u{1b}[201~ ")
        #expect(local.upload == nil)

        localTyped.text = ""
        start = core.calls.count
        let reversed = pasteboard()
        reversed.writeObjects([file as NSURL, shotFile as NSURL])
        #expect(local.takeDrop(reversed))
        for _ in 0..<200 where local.busy { try await Task.sleep(for: .milliseconds(5)) }
        #expect(localTyped.text == "\u{1b}[200~\(Attachment.shellQuoted(file.path)) \(staged)\u{1b}[201~ ")
        #expect(core.calls.dropFirst(start).filter { $0.hasPrefix("dropPath ") }.isEmpty)

        let (_, remote, remoteTyped) = terminal(uploadsFiles: true)
        start = core.calls.count
        let again = pasteboard()
        again.writeObjects([file as NSURL, shotFile as NSURL])
        #expect(remote.takeDrop(again))
        for _ in 0..<200 where remote.busy { try await Task.sleep(for: .milliseconds(5)) }
        #expect(Array(core.calls.dropFirst(start)) == [
            "dropPath s-claude my log.txt terminal=true",
            "dropTerminal s-claude Screenshot 2026-12-15 at 1.33.38 PM.png \(data.count)",
        ])
        #expect(remoteTyped.text == "\u{1b}[200~'/tmp/senate-fake/drops/s-claude/d1/my log.txt' \(staged)\u{1b}[201~ ")
    }

    /// On this Mac an ordinary file is still typed as its own path, nothing
    /// sent; a screenshot thumbnail that could not be read is refused, its
    /// path not typed.
    @Test func anOrdinaryDropOnThisMacIsTypedAndAnUnreadableThumbnailRefused() async throws {
        let dir = try folder()
        let file = dir.appendingPathComponent("notes.txt")
        try Data("hello".utf8).write(to: file)
        let (_, drops, typed) = terminal(uploadsFiles: false)
        let start = core.calls.count
        var calls: [String] { Array(core.calls.dropFirst(start)) }

        let plain = pasteboard()
        plain.writeObjects([file as NSURL])
        #expect(drops.takeDrop(plain))
        #expect(!drops.busy)
        #expect(typed.text == "\u{1b}[200~\(file.path)\u{1b}[201~ ")
        #expect(calls.isEmpty, "nothing sent")

        typed.text = ""
        let (shotFile, shotDir, _) = try screenshotDrop()
        try FileManager.default.removeItem(at: shotDir)
        let gone = pasteboard()
        gone.writeObjects([shotFile as NSURL])
        #expect(TerminalDrops.dropped(on: gone) == [.file(shotFile)])
        #expect(drops.takeDrop(gone))
        for _ in 0..<200 where drops.busy { try await Task.sleep(for: .milliseconds(5)) }
        #expect(typed.text.isEmpty)
        #expect(calls.isEmpty)
        #expect(drops.upload?.failed?.contains("Screenshot 2026-12-15 at 1.33.38 PM.png") == true)
    }

    // MARK: A remote file:// link

    /// A link's file is fetched into the session's private cache, made
    /// unexecutable, and offered; a session's cache folder name is safe.
    @Test func aRemoteFileIsFetchedIntoAPrivateCache() async throws {
        #expect(RemoteFilePreview.cacheDirectory(session: "../../etc").lastPathComponent == ".._.._etc")
        #expect(RemoteFilePreview.cacheDirectory(session: "..").lastPathComponent == "session")
        #expect(RemoteFilePreview.cacheDirectory(session: "s-1").deletingLastPathComponent() == RemoteFilePreview.cacheRoot)

        let store = CoreStore(makeCore: { [core] in core }, defaults: UserDefaults(suiteName: "senate-tests-\(UUID())")!,
                              notifications: false)
        core.remoteFiles = ["/far/work/report.sh": Data("#!/bin/sh\necho hi\n".utf8)]
        let preview = RemoteFilePreview()
        preview.open(remotePath: "/far/work/report.sh", sessionId: "s-claude", machine: "macbook", store: store)
        #expect(preview.item?.name == "report.sh")
        for _ in 0..<200 where preview.localURL == nil { try await Task.sleep(for: .milliseconds(5)) }
        let local = try #require(preview.localURL)
        defer { preview.close() }
        #expect(local.path.hasPrefix(RemoteFilePreview.cacheDirectory(session: "s-claude").path))
        #expect(try String(contentsOf: local, encoding: .utf8).contains("echo hi"))
        let mode = try FileManager.default.attributesOfItem(atPath: local.path)[.posixPermissions] as? Int
        #expect(mode == 0o600, "never executable")
        #expect(core.calls.contains("fetch s-claude /far/work/report.sh"))
    }
}

/// What a terminal sent its program.
private final class Typed: TerminalViewDelegate {
    var text = ""
    func send(source _: TerminalView, data: ArraySlice<UInt8>) { text += String(decoding: data, as: UTF8.self) }
    func sizeChanged(source _: TerminalView, newCols _: Int, newRows _: Int) {}
    func setTerminalTitle(source _: TerminalView, title _: String) {}
    func hostCurrentDirectoryUpdate(source _: TerminalView, directory _: String?) {}
    func scrolled(source _: TerminalView, position _: Double) {}
    func requestOpenLink(source _: TerminalView, link _: String, params _: [String: String]) {}
    func bell(source _: TerminalView) {}
    func clipboardCopy(source _: TerminalView, content _: Data) {}
    func clipboardRead(source _: TerminalView) -> Data? { nil }
    func iTermContent(source _: TerminalView, content _: ArraySlice<UInt8>) {}
    func rangeChanged(source _: TerminalView, startY _: Int, endY _: Int) {}
}

extension CoreStoreTests {
    /// A file or folder from disk is streamed from it (`sessionDropPath`),
    /// a pasted picture sent as bytes; the note names both, the editor's
    /// caption shows the upload meanwhile, and a paused session takes them.
    @Test func filesFromDiskAreStreamedAndBytesSent() async throws {
        let store = store()
        var hosted = prompting("claude")
        hosted.paused = true
        let session = sessionLine("claude", hosted: hosted)
        var state = online()
        state.groups = groups([session])
        store.handle(.state(state))
        #expect(store.inputTakesAttachments(.session("s-claude")))

        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("senate-say-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir.appendingPathComponent("logs"), withIntermediateDirectories: true)
        try Data("x".utf8).write(to: dir.appendingPathComponent("logs/a.log"))
        let folder = try Attachment.file(dir.appendingPathComponent("logs"))
        let shot = Attachment(name: "paste.png", data: Data([1, 2]), thumbnail: nil)

        var draft = store.draft(for: .session("s-claude"))
        draft.text = "Both."
        draft.attachments = [folder, shot]
        store.setDraft(draft, for: .session("s-claude"))
        await store.say(to: session)
        let calls = core.calls.filter { $0.hasPrefix("drop") || $0.hasPrefix("say ") }
        #expect(calls == [
            "dropPath s-claude logs terminal=false", "drop s-claude paste.png 2",
            "say s-claude Both.\n\n/tmp/senate-fake/drops/s-claude/d1/logs\n/tmp/senate-fake/drops/fixture/paste.png",
        ])
        #expect(store.draft(for: .session("s-claude")).isEmpty)
        #expect(store.drops["s-claude"] == nil, "the caption clears once sent")
    }

    /// Upload progress reads as the editor's caption.
    @Test func dropProgressReadsAsACaption() {
        var p = DropProgress(name: "logs", index: 2, count: 3)
        #expect(p.fraction == nil)
        p.advance(sent: 42, total: 100)
        #expect(p.caption.contains("logs") && p.caption.contains("(2 of 3)") && p.caption.hasSuffix("42%"))
        p.advance(sent: 10, total: 100)
        #expect(p.sent == 42, "an older report does not go back")
        #expect(!DropProgress(name: "a", index: 1, count: 1).caption.contains("of"))
    }

    /// A request to a senator whose session is listed takes files: they are
    /// staged in that session, and the request names them. A thread reply,
    /// or a senator with no session here, takes none.
    @Test func aRequestToASenatorCarriesFiles() async throws {
        let (store, lead, _) = storeWithSessions()
        var posted: [String] = []
        store.input.transport = TaskTransport(post: { _, prompt in
            posted.append(prompt)
            return SecretaryReceipt(committee: "refund-v2", root: 500, seq: 500, recipients: [])
        }, read: { _ in SecretaryActivity(progress: nil, steps: [], reason: nil, reply: "Got it") })
        defer { store.input.reset() }
        let target = InputTarget.newTask(.senator(committee: "refund-v2", alias: "lead", senator: "senator::lead-agent"))
        #expect(store.attachmentSession(target) == lead.sessionId)
        #expect(store.inputTakesAttachments(target))
        #expect(!store.inputTakesAttachments(.thread(committee: "refund-v2", root: 1)))
        #expect(!store.inputTakesAttachments(.newTask(.senator(committee: "refund-v2", alias: "x", senator: "senator::gone"))))

        store.select(.session(lead.sessionId))
        store.chooseInputTarget(target)
        var draft = store.draft(for: target)
        draft.text = "Look at this."
        draft.attachments = [Attachment(name: "trace.json", data: Data([7, 7, 7]), thumbnail: nil)]
        store.setDraft(draft, for: target)
        store.sendInput()
        try await until(store) { _ in !posted.isEmpty }
        #expect(core.calls.contains("drop \(lead.sessionId) trace.json 3"))
        #expect(posted == ["Look at this.\n\n/tmp/senate-fake/drops/fixture/trace.json"])
        try await until(store) { $0.draft(for: target).attachments.isEmpty }
        #expect(store.input.tasks.count == 1)

        // Refused while staging: no task is made, the files are kept.
        draft = store.draft(for: target)
        draft.text = "Again."
        draft.attachments = [Attachment(name: "b.bin", data: Data([1]), thumbnail: nil)]
        store.setDraft(draft, for: target)
        core.failNext = .Failed(message: "no space")
        store.sendTask(target)
        try await until(store) { $0.actionError?.contains("no space") == true }
        #expect(store.input.tasks.count == 1)
        #expect(store.draft(for: target).attachments.count == 1)
    }
}
