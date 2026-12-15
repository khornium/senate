//! Host directory lookups for terminal prompt signals.
use super::directory;
use crate::paths::Paths;
use senate_core::EventId;
pub use senate_host::terminal::prompt::QUIET;
pub(crate) use senate_host::terminal::prompt::*;

/// What the host's marker says, if it has one.
pub(crate) fn read(paths: &Paths, id: &EventId) -> Option<ScreenPrompt> {
    let data = std::fs::read(directory(paths, id).join(MARKER)).ok()?;
    serde_json::from_slice(&data).ok()
}

/// What the host's API-drop marker says, if one is currently shown.
pub(crate) fn read_api_drop(paths: &Paths, id: &EventId) -> Option<ApiDrop> {
    let data = std::fs::read(directory(paths, id).join(API_DROP_MARKER)).ok()?;
    serde_json::from_slice(&data).ok()
}
