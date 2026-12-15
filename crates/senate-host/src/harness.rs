//! Native launch arguments. Explicit executables, directories and session
//! identities come from the caller. No global configuration is installed.
use crate::{pty::Launch, terminal::emulation::Scheme};
use std::path::Path;

pub mod agy;
pub mod claude;
pub mod codex;

/// Caller-selected stdio server. The executable is a path, not a shell command.
pub struct StdioServer<'a> {
    pub name: &'a str,
    pub command: &'a str,
    pub args: &'a [&'a str],
    pub env: &'a [(&'a str, &'a str)],
}

/// Common terminal and environment defaults for a new agent, including
/// when a caller launches its own ACP client inside the terminal.
pub fn command(program: &Path, cwd: &Path, scheme: Scheme) -> Launch {
    Launch::new(program)
        .current_dir(cwd)
        .env("TERM", "xterm-256color")
        // The daemon's own environment has no terminal in it (launchd gives
        // it none), and no viewer exists yet to ask. The PTY relays bytes
        // unchanged, so advertise 24-bit colour: without it the TUIs fall
        // back to the 256-colour palette and their themes look wrong.
        .env("COLORTERM", "truecolor")
        // Advertise dark/light background via COLORFGBG too: syntax highlighters
        // inside hosted TUIs (such as agy) often read it once at startup and
        // fall back to a light palette on a dark terminal when it is absent.
        .env("COLORFGBG", scheme.colorfgbg())
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CLAUDE_CODE_MESSAGING_SOCKET")
        .env_remove("CLAUDE_CODE_MESSAGING_TOKEN")
        .env_remove("CLAUDE_PID")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .utf8_locale()
}

/// Write in a private, per-launch directory owned and removed by the caller.
/// Refuse to follow or replace an existing settings file.
fn settings(path: &Path, value: serde_json::Value) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let bytes = serde_json::to_vec(&value)?;
    let mut file = options.write(true).create_new(true).open(path)?;
    file.write_all(&bytes)
}
