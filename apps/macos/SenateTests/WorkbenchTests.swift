import Foundation
import SwiftUI
import Testing
@testable import Senate

@Suite struct QuickJumpTests {
    @Test func aFuzzyMatchTakesItsLettersInOrder() {
        #expect(QuickJump.score("rfd", "refund-v2") != nil)
        #expect(QuickJump.score("dfr", "refund-v2") == nil, "out of order")
        #expect(QuickJump.score("REF", "refund-v2") != nil, "any case")
        #expect(QuickJump.score("cafe", "Café") != nil, "any accent")
        #expect(QuickJump.score("", "anything") == 0)
        #expect(QuickJump.score("longer than it", "short") == nil)
    }

    @Test func aRunAWordStartAndTheStartCountMore() throws {
        let run = try #require(QuickJump.score("led", "ledger"))
        let scattered = try #require(QuickJump.score("led", "lead editor"))
        #expect(run > scattered)
        let wordStart = try #require(QuickJump.score("m", "senate::main"))
        let inside = try #require(QuickJump.score("m", "senate::ama"))
        #expect(wordStart > inside)
    }

    @Test func theBestMatchComesFirstAndTiesKeepTheirOrder() {
        let items = ["scribe", "ledger", "lead", "codex"].map { name in
            QuickJumpItem(id: name, kind: .session, title: name, subtitle: "refund-v2", symbol: "x",
                          place: .session(name))
        }
        #expect(QuickJump.filter(items, query: "le").map(\.id) == ["lead", "ledger"])
        #expect(QuickJump.filter(items, query: "").map(\.id) == ["scribe", "ledger", "lead", "codex"])
        // The subtitle matches too, below any title.
        #expect(QuickJump.filter(items, query: "refund").count == 4)
        #expect(QuickJump.filter(items, query: "zzz").isEmpty)
    }

    @Test func qualifiedCommitteeAndSessionQueriesMatchTogether() {
        let items = [
            QuickJumpItem(id: "s-senate", kind: .session, title: "main", subtitle: "senate › agy › idle",
                          symbol: "x", place: .session("s-senate"), committee: "senate"),
            QuickJumpItem(id: "s-webway", kind: .session, title: "main", subtitle: "webway › claude › idle",
                          symbol: "x", place: .session("s-webway"), committee: "webway"),
            QuickJumpItem(id: "s-fable", kind: .session, title: "fable-architect", subtitle: "webway › claude › idle",
                          symbol: "x", place: .session("s-fable"), committee: "webway"),
        ]
        #expect(QuickJump.filter(items, query: "senatemain").first?.id == "s-senate")
        #expect(QuickJump.filter(items, query: "senate::main").first?.id == "s-senate")
        #expect(QuickJump.filter(items, query: "senate main").first?.id == "s-senate")
        #expect(QuickJump.filter(items, query: "webwaymain").first?.id == "s-webway")
        #expect(QuickJump.filter(items, query: "webwayfable").first?.id == "s-fable")
    }
}

@Suite struct SessionViewModeTests {
    @Test func twoModesEachFullBleed() {
        #expect(SessionViewMode.allCases == [.chat, .terminal])
        #expect(SessionViewMode.allCases.map(\.rawValue) == ["chat", "terminal"])
        #expect(!SessionViewMode.chat.showsTerminal)
        #expect(SessionViewMode.terminal.showsTerminal)
        #expect(SessionViewMode(rawValue: "terminal") == .terminal)
        #expect(SessionViewMode(rawValue: "nonsense") == nil)
    }

    /// The same session's Chat | Terminal side by side is gone: what an
    /// earlier version remembered as `split` opens as Chat.
    @Test func aRememberedSplitReadsAsChat() throws {
        #expect(SessionViewMode(rawValue: "split") == .chat)
        let suite = "senate-tests-\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        #expect(SessionViewMode.stored(in: defaults) == .chat, "nothing remembered")
        defaults.set("split", forKey: SessionViewMode.key)
        #expect(SessionViewMode.stored(in: defaults) == .chat)
        defaults.set("terminal", forKey: SessionViewMode.key)
        #expect(SessionViewMode.stored(in: defaults) == .terminal)
        defaults.set("unknown", forKey: SessionViewMode.key)
        #expect(SessionViewMode.stored(in: defaults) == .chat)
    }

    @Test func chatAndTerminalAreControlCommandOneAndTwo() {
        #expect(SessionViewMode.chat.shortcut.key == "1")
        #expect(SessionViewMode.terminal.shortcut.key == "2")
    }

    @Test func theSessionKeysAreDistinct() {
        let keys = SessionViewMode.allCases.map(\.shortcut)
            + [SessionShortcut.stop, SessionShortcut.resume, SessionShortcut.copyAlias]
        let names = keys.map { "\($0.modifiers.rawValue)-\($0.key.character)" }
        #expect(Set(names).count == names.count)
        #expect(SessionViewMode.allCases.allSatisfy { $0.shortcut.modifiers == [.control, .command] })
    }
}

@Suite struct SplitPaneLayoutTests {
    private let size = CGSize(width: 1001, height: 600)

    @Test func unsplitTheMainPaneFillsTheContent() {
        let frames = SplitPaneLayout.frames(size: size, side: nil, fraction: 0.3)
        #expect(frames.main == CGRect(origin: .zero, size: size))
        #expect(frames.pane == nil)
        #expect(frames.dividerX == nil)
    }

    @Test func splitThePanesShareTheWidthEitherSideOfTheDivider() throws {
        let d = SplitPaneLayout.divider
        let trailing = SplitPaneLayout.frames(size: size, side: .trailing, fraction: 0.5)
        let pane = try #require(trailing.pane)
        #expect(trailing.main.minX == 0)
        #expect(pane.minX == trailing.main.maxX + d)
        #expect(pane.maxX == size.width)
        #expect(trailing.main.height == size.height && pane.height == size.height)
        #expect(abs(trailing.main.width - pane.width) <= 1)
        #expect(trailing.dividerX == trailing.main.maxX + d / 2)

        // On the leading half, the main pane moves to the trailing one; the
        // fraction is still the leading pane's share.
        let leading = SplitPaneLayout.frames(size: size, side: .leading, fraction: 0.3)
        let left = try #require(leading.pane)
        #expect(left.minX == 0)
        #expect(leading.main.maxX == size.width)
        #expect(abs(left.width - (size.width - d) * 0.3) <= 1)
    }

    @Test func splitKeepsBothPanesUsable() throws {
        // Wide window (>= 4 * minPaneWidth): fraction floor (0.25...0.75) governs.
        let wideSize = CGSize(width: 1201, height: 600)
        let wideShared = wideSize.width - SplitPaneLayout.divider
        let wideNarrow = SplitPaneLayout.frames(size: wideSize, side: .trailing, fraction: 0.01)
        let wideWide = SplitPaneLayout.frames(size: wideSize, side: .trailing, fraction: 0.99)
        #expect(abs(wideNarrow.main.width - wideShared * SplitPaneLayout.minFraction) <= 1)
        #expect(abs(wideWide.main.width - wideShared * SplitPaneLayout.maxFraction) <= 1)
        #expect(SplitPaneLayout.clamp(2) == SplitPaneLayout.maxFraction)
        #expect(SplitPaneLayout.clamp(-1) == SplitPaneLayout.minFraction)

        // Moderate window: 280 pt minimum pane floor prevents crushing either side.
        let narrow = SplitPaneLayout.frames(size: size, side: .trailing, fraction: 0.01)
        let wide = SplitPaneLayout.frames(size: size, side: .trailing, fraction: 0.99)
        #expect(abs(narrow.main.width - SplitPaneLayout.minPaneWidth) <= 1)
        #expect(abs((wide.pane?.width ?? 0) - SplitPaneLayout.minPaneWidth) <= 1)

        // Below 2 * minPaneWidth (560 pt): splits evenly rather than crushing to 110 pt.
        let compact = SplitPaneLayout.frames(size: CGSize(width: 441, height: 600), side: .trailing, fraction: 0.01)
        #expect(abs(compact.main.width - 220) <= 1)
        #expect(abs((compact.pane?.width ?? 0) - 220) <= 1)
    }

    @Test func aDropGoesToTheHalfItIsOver() {
        // Unsplit: either side of the middle.
        #expect(SplitPaneLayout.side(at: 100, size: size, split: nil, fraction: 0.7) == .leading)
        #expect(SplitPaneLayout.side(at: 900, size: size, split: nil, fraction: 0.7) == .trailing)
        // Split: either side of the divider, wherever it is.
        #expect(SplitPaneLayout.side(at: 600, size: size, split: .trailing, fraction: 0.7) == .leading)
        #expect(SplitPaneLayout.side(at: 600, size: size, split: .trailing, fraction: 0.3) == .trailing)
    }
}

@MainActor
@Suite struct AppPresentationAndZoomTests {
    @Test func dockAndMenuBarCannotBothBeDisabled() throws {
        let suite = "senate-dock-menubar-\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let app = AppModel(makeCore: { FakeCore() }, defaults: defaults, notifications: false)
        #expect(app.showInDock && app.showInMenuBar)

        app.showInMenuBar = false
        #expect(!app.showInMenuBar)
        // Turning off Dock while Menu Bar is off automatically re-enables Menu Bar.
        app.showInDock = false
        #expect(!app.showInDock && app.showInMenuBar)
        // Attempting to turn off Menu Bar while Dock is off is rejected.
        app.showInMenuBar = false
        #expect(app.showInMenuBar)
    }

    @Test func textZoomClampsAndPersists() throws {
        let suite = "senate-text-zoom-\(UUID().uuidString)"
        let defaults = try #require(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let app = AppModel(makeCore: { FakeCore() }, defaults: defaults, notifications: false)
        #expect(app.isDefaultZoom)
        for _ in 0..<20 { app.zoomIn() }
        #expect(abs(app.textZoom - AppModel.maxTextZoom) < 0.001)
        #expect(!app.canZoomIn)
        for _ in 0..<30 { app.zoomOut() }
        #expect(abs(app.textZoom - AppModel.minTextZoom) < 0.001)
        #expect(!app.canZoomOut)

        let reloaded = AppModel(makeCore: { FakeCore() }, defaults: defaults, notifications: false)
        #expect(abs(reloaded.textZoom - AppModel.minTextZoom) < 0.001)
        reloaded.resetZoom()
        #expect(reloaded.isDefaultZoom)
    }
}
