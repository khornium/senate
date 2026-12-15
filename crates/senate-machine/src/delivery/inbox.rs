//! Confine delivery before opening a runtime inbox.
pub use senate_host::harness::claude::inbox::{
    InboxError, MAX_REPLY, PushOptions, auth_frame, user_frame,
};
use std::path::Path;

/// Write one user message into a session inbox. `token` `None` skips the
/// auth line (for manual experiments only). Returns whatever the socket sent
/// back within `linger`, if anything.
pub async fn push(
    socket: &Path,
    token: Option<&str>,
    text: &str,
    options: &PushOptions,
) -> Result<Option<String>, InboxError> {
    if !crate::testenv::confined(socket) {
        return Err(InboxError::Outside(socket.to_path_buf()));
    }
    senate_host::harness::claude::inbox::push(socket, token, text, options).await
}
