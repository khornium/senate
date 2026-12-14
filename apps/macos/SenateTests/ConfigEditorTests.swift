import Foundation
import Testing
@testable import Senate

/// `senate.toml` in Settings: a draft saved only on Save, checked by the
/// core, and the raw text kept apart from the fields.
@MainActor
struct ConfigEditorTests {
    private static let file = """
    # Mine.
    person = "alice"

    [local]
    """

    private func home() throws -> URL {
        let home = FileManager.default.temporaryDirectory
            .appendingPathComponent("senate.tests.config.\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: home, withIntermediateDirectories: true)
        try Data(Self.file.utf8).write(to: home.appendingPathComponent("senate.toml"))
        return home
    }

    private func onDisk(_ home: URL) throws -> String {
        try String(contentsOf: home.appendingPathComponent("senate.toml"), encoding: .utf8)
    }

    @Test func aDraftIsWrittenOnlyOnSave() async throws {
        let home = try home()
        let editor = ConfigEditor()
        await editor.load(home: home.path)
        #expect(editor.draft?.person == "alice")
        #expect(!editor.isDirty)

        editor.draft?.hostedSessionLimit = 2
        #expect(editor.isDirty)
        #expect(try onDisk(home) == Self.file)

        await editor.save()
        #expect(editor.error == nil)
        #expect(!editor.isDirty)
        #expect(editor.restartNeeded)
        let saved = try onDisk(home)
        #expect(saved.hasPrefix("# Mine.\n"))
        #expect(saved.contains("hosted_session_limit = 2"))
    }

    @Test func anInvalidSaveShowsWhyAndKeepsTheFile() async throws {
        let home = try home()
        let editor = ConfigEditor()
        await editor.load(home: home.path)
        editor.draft?.localListen = "0.0.0.0:7979"
        await editor.save()
        #expect(editor.error?.contains("loopback") == true)
        #expect(editor.isDirty)
        #expect(try onDisk(home) == Self.file)
    }

    @Test func textAndFieldsAreNotSavedOverEachOther() async throws {
        let home = try home()
        let editor = ConfigEditor()
        await editor.load(home: home.path)
        editor.raw += "\n[ui]\noverlay_position = \"right\"\n"
        editor.draft?.pauseOnShutdown = true
        await editor.save()
        #expect(editor.error != nil)
        #expect(try onDisk(home) == Self.file)

        await editor.revert()
        editor.raw += "\n[ui]\noverlay_position = \"right\"\n"
        await editor.saveRaw()
        #expect(editor.error == nil)
        #expect(editor.draft?.overlayPosition == "right")
        #expect(!editor.restartNeeded, "[ui] is read when used")
    }

    /// `[chair]`: the chair orchestrates and keeps a 1200-character ledger
    /// unless the file says otherwise; Settings writes only what changed,
    /// and 0 turns the ledger off.
    @Test func theChairSettingsDefaultOnAndRoundTripOff() async throws {
        let home = try home()
        let editor = ConfigEditor()
        await editor.load(home: home.path)
        #expect(editor.draft?.chairOrchestrator == true)
        #expect(editor.draft?.chairLedgerChars == 1200)

        editor.draft?.chairOrchestrator = false
        editor.draft?.chairLedgerChars = 0
        await editor.save()
        #expect(editor.error == nil)
        #expect(editor.restartNeeded)
        var saved = try onDisk(home)
        #expect(saved.hasPrefix("# Mine.\n"))
        #expect(saved.contains("[chair]"))
        #expect(saved.contains("orchestrator = false"))
        #expect(saved.contains("ledger_chars = 0"))
        #expect(editor.draft?.chairOrchestrator == false)
        #expect(editor.draft?.chairLedgerChars == 0)

        editor.draft?.chairOrchestrator = true
        editor.draft?.chairLedgerChars = 2400
        await editor.save()
        #expect(editor.error == nil)
        saved = try onDisk(home)
        #expect(saved.contains("orchestrator = true"))
        #expect(saved.contains("ledger_chars = 2400"))
        #expect(editor.draft?.chairLedgerChars == 2400)
    }

    /// A compute node's file: no `[local]`, no Senate above.
    private static let node = """
    person = "alice"

    [node]
    hub = "studio" # the Mac Studio

    [profiles.fast]
    runtime = "claude"
    note = "Quick fixes."
    """

    @Test func aComputeNodeIsEditedAndRenamed() async throws {
        let home = try home()
        try Data(Self.node.utf8).write(to: home.appendingPathComponent("senate.toml"))
        let editor = ConfigEditor()
        await editor.load(home: home.path)
        #expect(editor.document?.error == nil)
        #expect(editor.draft?.isNode == true)
        #expect(editor.draft?.nodeHub == "studio")
        #expect(editor.draft?.machineName == nil)

        editor.draft?.resumeOnStart = false
        await editor.save()
        #expect(editor.error == nil)

        #expect(await editor.renameMachine(" laptop ") == nil)
        #expect(editor.draft?.machineName == "laptop")
        #expect(editor.restartNeeded)
        var saved = try onDisk(home)
        #expect(saved.contains("hub = \"studio\" # the Mac Studio"))
        #expect(saved.contains("machine_name = \"laptop\""))
        #expect(saved.contains("resume_on_start = false"))

        let why = await editor.renameMachine("Not A Name!")
        #expect(why?.contains("machine_name") == true)
        #expect(editor.draft?.machineName == "laptop")
        #expect(!editor.isDirty)
        #expect(try onDisk(home) == saved)

        #expect(await editor.renameMachine("") == nil)
        saved = try onDisk(home)
        #expect(!saved.contains("machine_name"))
        #expect(editor.draft?.machineName == nil)
    }
}
