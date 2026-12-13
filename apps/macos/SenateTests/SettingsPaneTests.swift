import Testing
@testable import Senate

/// The Settings window's sidebar: the panes it lists, what an older app
/// saved as the open pane, and its back and forward history.
@Suite struct SettingsPaneTests {
    @Test func savedPanesFromBeforeTheSidebarStillOpen() {
        for raw in ["general", "sessions", "profiles", "governance", "advanced", "notifications"] {
            #expect(SettingsTab(rawValue: raw)?.rawValue == raw)
        }
        #expect(SettingsTab.allCases.first == .general)
        #expect(Set(SettingsTab.allCases.map(\.symbol)).count == SettingsTab.allCases.count)
    }

    @Test func historyGoesBackAndForward() {
        var history = SettingsHistory(start: .general)
        #expect(!history.canGoBack && !history.canGoForward)
        history.visit(.sessions)
        history.visit(.profiles)
        #expect(history.back() == .sessions)
        // Landing on a pane by back or forward is not a new visit.
        history.visit(.sessions)
        #expect(history.back() == .general)
        #expect(history.back() == nil)
        #expect(history.forward() == .sessions)
        #expect(history.forward() == .profiles)
        #expect(history.forward() == nil)
    }

    @Test func aNewVisitDropsWhatLayAhead() {
        var history = SettingsHistory(start: .general)
        history.visit(.sessions)
        history.visit(.profiles)
        _ = history.back()
        _ = history.back()
        history.visit(.advanced)
        #expect(!history.canGoForward)
        #expect(history.entries == [.general, .advanced])
        // Visiting the pane already open changes nothing.
        history.visit(.advanced)
        #expect(history.entries == [.general, .advanced])
    }
}
