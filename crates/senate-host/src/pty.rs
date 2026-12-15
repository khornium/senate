//! A process group and the two independently movable halves of its terminal.
#[cfg(any(windows, test))]
mod conpty;
use anyhow::Context;
#[cfg(unix)]
use pty_process::{OwnedWritePty, Size};
#[cfg(unix)]
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
#[cfg(feature = "test-support")]
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;
use std::{
    ffi::{OsStr, OsString},
    io,
    path::PathBuf,
};
#[cfg(unix)]
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Child,
};

/// Builder for a command launched inside a PTY. Deliberately lacks Debug as it can carry credentials.
#[must_use]
pub struct Launch {
    program: PathBuf,
    args: Vec<OsString>,
    current_dir: Option<PathBuf>,
    env_set: Vec<(OsString, OsString)>,
    env_remove: Vec<OsString>,
    #[cfg(windows)]
    job_name: Option<String>,
}

impl Launch {
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            program: PathBuf::from(program.as_ref()),
            args: Vec::new(),
            current_dir: None,
            env_set: Vec::new(),
            env_remove: Vec::new(),
            #[cfg(windows)]
            job_name: None,
        }
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_os_string());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|s| s.as_ref().to_os_string()));
        self
    }

    pub fn current_dir(mut self, dir: impl AsRef<std::path::Path>) -> Self {
        self.current_dir = Some(dir.as_ref().to_path_buf());
        self
    }

    pub fn env(mut self, key: impl AsRef<OsStr>, val: impl AsRef<OsStr>) -> Self {
        self.env_set
            .push((key.as_ref().to_os_string(), val.as_ref().to_os_string()));
        self
    }

    pub fn env_remove(mut self, key: impl AsRef<OsStr>) -> Self {
        let key = key.as_ref();
        self.env_set.retain(|(existing, _)| {
            #[cfg(windows)]
            {
                !existing.eq_ignore_ascii_case(key)
            }
            #[cfg(not(windows))]
            {
                existing != key
            }
        });
        self.env_remove.push(key.to_os_string());
        self
    }
}

pub struct Session {
    pub child: HostedChild,
    pub reader: PtyReader,
    pub writer: PtyWriter,
}

impl Launch {
    /// Assign the suspended process to this private job before resuming.
    #[cfg(windows)]
    pub fn job(mut self, name: String) -> Self {
        self.job_name = Some(name);
        self
    }

    #[cfg(feature = "test-support")]
    pub fn arguments(&self) -> &[OsString] {
        &self.args
    }

    #[cfg(feature = "test-support")]
    pub fn environment(&self, name: &str) -> Option<&OsStr> {
        self.env_set
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, v)| v.as_os_str())
    }

    /// Under macOS `launchd` (and minimal service managers), `LANG` / `LC_CTYPE`
    /// are unset, leaving hosted TUIs in the `C` locale where macOS `pbcopy`
    /// decodes UTF-8 as MacRoman. Default to UTF-8 when no locale var is set.
    #[allow(unused_mut)]
    pub fn utf8_locale(self) -> Self {
        let mut command = self;
        #[cfg(unix)]
        {
            let has_locale = ["LC_ALL", "LC_CTYPE", "LANG"]
                .iter()
                .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()));
            if !has_locale {
                command = command.env("LANG", "en_US.UTF-8").env("LC_CTYPE", "UTF-8");
            }
        }
        command
    }

    /// Spawn inside a Tokio runtime. Keep the returned child until wait or
    /// stop_group completes. Drop also attempts group cleanup on startup errors.
    pub fn spawn(self, rows: u16, cols: u16) -> anyhow::Result<Session> {
        #[cfg(unix)]
        {
            let (pty, pts) = pty_process::open()?;
            pty.resize(Size::new(rows, cols))?;
            let mut cmd = pty_process::Command::new(self.program)
                .args(self.args)
                .kill_on_drop(true);
            if let Some(dir) = self.current_dir {
                cmd = cmd.current_dir(dir);
            }
            for key in self.env_remove {
                cmd = cmd.env_remove(key);
            }
            for (key, value) in self.env_set {
                cmd = cmd.env(key, value);
            }
            let inner = cmd.spawn(pts).context("start coding TUI on its PTY")?;
            let id = inner.id().context("the coding TUI has no process ID")?;
            let pid = i32::try_from(id)
                .ok()
                .and_then(Pid::from_raw)
                .context("the coding TUI has an invalid process ID")?;
            let (read, write) = pty.into_split();
            Ok(Session {
                child: HostedChild { inner, id, pid },
                reader: PtyReader { inner: read },
                writer: write.into(),
            })
        }
        #[cfg(windows)]
        {
            let (read, write, inner) = conpty::spawn(&self, rows, cols, self.job_name.as_deref())
                .context("start coding TUI on its ConPTY")?;
            let id = inner.id().context("the coding TUI has no process ID")?;
            Ok(Session {
                child: HostedChild { inner, id },
                reader: PtyReader { inner: read },
                writer: write.into(),
            })
        }
    }
}

pub struct PtyWriter {
    kind: PtyWriterKind,
}

enum PtyWriterKind {
    #[cfg(unix)]
    Unix(OwnedWritePty),
    #[cfg(windows)]
    Windows(conpty::WriteHalf),
    #[cfg(feature = "test-support")]
    Test(Arc<Mutex<Vec<u8>>>),
}

#[cfg(unix)]
impl From<OwnedWritePty> for PtyWriter {
    fn from(inner: OwnedWritePty) -> Self {
        Self {
            kind: PtyWriterKind::Unix(inner),
        }
    }
}

#[cfg(windows)]
impl From<conpty::WriteHalf> for PtyWriter {
    fn from(inner: conpty::WriteHalf) -> Self {
        Self {
            kind: PtyWriterKind::Windows(inner),
        }
    }
}

impl PtyWriter {
    #[cfg(feature = "test-support")]
    pub fn test_sink() -> (Self, Arc<Mutex<Vec<u8>>>) {
        let buf = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                kind: PtyWriterKind::Test(Arc::clone(&buf)),
            },
            buf,
        )
    }

    pub async fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        match &mut self.kind {
            #[cfg(unix)]
            PtyWriterKind::Unix(inner) => inner.write_all(bytes).await,
            #[cfg(windows)]
            PtyWriterKind::Windows(inner) => inner.write_all(bytes).await,
            #[cfg(feature = "test-support")]
            PtyWriterKind::Test(buf) => {
                buf.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(bytes);
                Ok(())
            }
        }
    }

    pub fn resize(&self, rows: u16, cols: u16) -> anyhow::Result<()> {
        match &self.kind {
            #[cfg(unix)]
            PtyWriterKind::Unix(inner) => {
                inner.resize(Size::new(rows, cols))?;
                Ok(())
            }
            #[cfg(windows)]
            PtyWriterKind::Windows(inner) => {
                inner.resize(rows, cols)?;
                Ok(())
            }
            #[cfg(feature = "test-support")]
            PtyWriterKind::Test(_) => Ok(()),
        }
    }
}

pub struct HostedChild {
    id: u32,
    #[cfg(unix)]
    inner: Child,
    #[cfg(unix)]
    pid: Pid,
    #[cfg(windows)]
    inner: conpty::Child,
}

// An error after spawn (e.g. failure to publish a listener) can drop the
// child before the supervisor gets to stop_group. The still-unreaped leader
// reserves this PID. Tokio owns the final kill-on-drop and reap.
#[cfg(unix)]
impl Drop for HostedChild {
    fn drop(&mut self) {
        if self.inner.id().is_some() {
            let _ = kill_process_group(self.pid, Signal::KILL);
        }
    }
}

impl HostedChild {
    /// Original PID. Use identity() for ownership checks.
    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn identity(&self) -> io::Result<crate::process::BoundProcess> {
        if self.inner.id().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "process already reaped",
            ));
        }
        crate::process::BoundProcess::capture(crate::process::inspect(self.id)?.identity)
    }

    pub fn try_wait(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        self.inner.try_wait()
    }

    pub async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        self.inner.wait().await
    }

    pub async fn stop_group(&mut self) -> anyhow::Result<()> {
        #[cfg(unix)]
        {
            // Never signal a group by a recycled PID after wait().
            if self.inner.id().is_none() {
                return Ok(());
            }
            stop_group(&mut self.inner, self.pid).await
        }
        #[cfg(windows)]
        {
            self.inner
                .terminate_group()
                .await
                .context("stop the coding TUI job")
        }
    }
}

pub struct PtyReader {
    #[cfg(unix)]
    inner: pty_process::OwnedReadPty,
    #[cfg(windows)]
    inner: conpty::ReadHalf,
}

impl PtyReader {
    pub async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf).await
    }
}

#[cfg(unix)]
async fn stop_group(child: &mut Child, pid: Pid) -> anyhow::Result<()> {
    fn send(pid: Pid, signal: Signal) -> rustix::io::Result<()> {
        match kill_process_group(pid, signal) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(error) => Err(error),
        }
    }
    // pty-process creates the TUI's own session and process group.
    // Keep the leader unreaped until both signals have gone to that group.
    let signals = async {
        send(pid, Signal::TERM)?;
        tokio::time::sleep(Duration::from_millis(350)).await;
        send(pid, Signal::KILL)
    }
    .await;
    if let Err(error) = signals {
        // macOS can return EPERM for a group containing only the unreaped
        // leader. Reap it and confirm the group is gone before accepting it.
        if error != rustix::io::Errno::PERM
            || child.try_wait()?.is_none()
            || test_kill_process_group(pid) != Err(rustix::io::Errno::SRCH)
        {
            return Err(error).context("signal the coding TUI group");
        }
    }
    child.wait().await.context("stop the coding TUI group")?;
    Ok(())
}
