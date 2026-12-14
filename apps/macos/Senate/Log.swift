import Foundation
import os

/// The app's unified-log subsystem. The Rust core logs under the same one
/// (category `core`), so `log stream --predicate 'subsystem == "ai.elata.senate.macos"'`
/// or Console shows both.
enum Log {
    nonisolated static let subsystem = "ai.elata.senate.macos"
    nonisolated static let app = Logger(subsystem: subsystem, category: "app")
}
