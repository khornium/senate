//! Windows ConPTY spawning, resize, I/O and Job Object containment for hosted sessions.
//!
//! Spawns the hosted TUI suspended with `PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE`,
//! assigns it into the host's named Job Object before resuming its main thread,
//! and exposes async read/write/resize/wait primitives analogous to `pty_process`
//! on Unix.
#![cfg_attr(windows, allow(unsafe_code))]

use std::ffi::{OsStr, OsString};
#[cfg(any(windows, test))]
use std::io;
#[cfg(test)]
use std::path::PathBuf;

use super::Launch as Command;
/// Appends one argument formatted for Windows `CommandLineToArgvW` parsing.
#[cfg(any(windows, test))]
fn push_windows_arg(cmd: &mut Vec<u16>, arg: &str) {
    let needs_quotes = arg.is_empty() || arg.chars().any(|c| matches!(c, ' ' | '\t' | '"'));
    if !needs_quotes {
        cmd.extend(arg.encode_utf16());
        return;
    }
    cmd.push(u16::from(b'"'));
    let mut backslashes = 0usize;
    for ch in arg.encode_utf16() {
        if ch == u16::from(b'\\') {
            backslashes += 1;
            cmd.push(ch);
        } else if ch == u16::from(b'"') {
            for _ in 0..=backslashes {
                cmd.push(u16::from(b'\\'));
            }
            backslashes = 0;
            cmd.push(ch);
        } else {
            backslashes = 0;
            cmd.push(ch);
        }
    }
    for _ in 0..backslashes {
        cmd.push(u16::from(b'\\'));
    }
    cmd.push(u16::from(b'"'));
}

/// Builds a NUL-terminated UTF-16 Windows command line for `CreateProcessW`.
#[cfg(any(windows, test))]
pub(crate) fn build_command_line(program: &OsStr, args: &[OsString]) -> io::Result<Vec<u16>> {
    let mut out = Vec::new();
    let all = std::iter::once(program).chain(args.iter().map(OsString::as_os_str));
    for (idx, item) in all.enumerate() {
        let text = item
            .to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 argument"))?;
        if text.contains('\0') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "embedded NUL byte in command argument",
            ));
        }
        if idx > 0 {
            out.push(u16::from(b' '));
        }
        push_windows_arg(&mut out, text);
    }
    out.push(0);
    Ok(out)
}

/// Builds a sorted, NUL-terminated UTF-16 environment block for `CreateProcessW`
/// (`CREATE_UNICODE_ENVIRONMENT`), starting from `base` and applying removals
/// and overrides with Windows case-insensitive key matching.
#[cfg(any(windows, test))]
pub(crate) fn build_environment_block<'a>(
    base: impl IntoIterator<Item = (&'a OsStr, &'a OsStr)>,
    env_set: &[(OsString, OsString)],
    env_remove: &[OsString],
) -> io::Result<Vec<u16>> {
    let mut entries: std::collections::BTreeMap<String, (String, String)> =
        std::collections::BTreeMap::new();

    let validate = |key: &OsStr, val: Option<&OsStr>| -> io::Result<(String, String)> {
        let k = key
            .to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 env key"))?;
        if k.is_empty() || k.contains('\0') || (k.contains('=') && !k.starts_with('=')) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid environment variable key",
            ));
        }
        let v = match val {
            Some(v) => {
                let s = v.to_str().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 env value")
                })?;
                if s.contains('\0') {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "embedded NUL in env value",
                    ));
                }
                s.to_owned()
            }
            None => String::new(),
        };
        Ok((k.to_owned(), v))
    };

    for (k, v) in base {
        let (k, v) = validate(k, Some(v))?;
        entries.insert(k.to_ascii_uppercase(), (k, v));
    }
    for key in env_remove {
        let (k, _) = validate(key, None)?;
        entries.remove(&k.to_ascii_uppercase());
    }
    for (key, val) in env_set {
        let (k, v) = validate(key, Some(val))?;
        entries.insert(k.to_ascii_uppercase(), (k, v));
    }

    let mut block = Vec::new();
    for (_, (k, v)) in entries {
        block.extend(k.encode_utf16());
        block.push(u16::from(b'='));
        block.extend(v.encode_utf16());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

#[cfg(windows)]
mod imp {
    use std::ffi::{OsString, c_void};
    use std::fs::File;
    use std::io::{self, Read as _, Write as _};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::os::windows::process::ExitStatusExt;
    use std::process::ExitStatus;
    use std::sync::{Arc, Mutex};

    use tokio::sync::{mpsc, watch};
    use windows_sys::Win32::Foundation::{
        ERROR_INSUFFICIENT_BUFFER, GetLastError, HANDLE, S_OK, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Console::{
        COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
    };
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, ResumeThread,
        STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
        WaitForSingleObject,
    };

    use super::{Command, build_command_line, build_environment_block};
    use crate::win::{JobObject, OwnerOnly};

    const READ_CHUNK: usize = 8 * 1024;
    const OUTPUT_QUEUE: usize = 64;

    struct PseudoConsole(HPCON);

    // SAFETY: Windows HPCON handles are thread-safe kernel pseudo-console
    // identifiers synchronized internally by conhost.exe / the kernel driver.
    unsafe impl Send for PseudoConsole {}
    unsafe impl Sync for PseudoConsole {}

    impl PseudoConsole {
        fn new(rows: u16, cols: u16, input: HANDLE, output: HANDLE) -> io::Result<Self> {
            let mut hpc: HPCON = 0;
            let size = COORD {
                X: cols.clamp(1, i16::MAX as u16) as i16,
                Y: rows.clamp(1, i16::MAX as u16) as i16,
            };
            let hr = unsafe { CreatePseudoConsole(size, input, output, 0, &mut hpc) };
            if hr != S_OK {
                return Err(io::Error::from_raw_os_error(hr));
            }
            Ok(Self(hpc))
        }

        fn resize(&self, rows: u16, cols: u16) -> io::Result<()> {
            let size = COORD {
                X: cols.clamp(1, i16::MAX as u16) as i16,
                Y: rows.clamp(1, i16::MAX as u16) as i16,
            };
            let hr = unsafe { ResizePseudoConsole(self.0, size) };
            if hr != S_OK {
                return Err(io::Error::from_raw_os_error(hr));
            }
            Ok(())
        }

        fn raw(&self) -> HPCON {
            self.0
        }
    }

    impl Drop for PseudoConsole {
        fn drop(&mut self) {
            unsafe { ClosePseudoConsole(self.0) };
        }
    }

    struct ProcThreadAttrList {
        // Store as `usize` elements so the allocation satisfies pointer alignment.
        storage: Vec<usize>,
        initialized: bool,
    }

    impl ProcThreadAttrList {
        fn with_pseudoconsole(conpty: &PseudoConsole) -> io::Result<Self> {
            let mut size = 0usize;
            let ok =
                unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
            if ok != 0 {
                return Err(io::Error::other(
                    "InitializeProcThreadAttributeList unexpectedly succeeded sizing buffer",
                ));
            }
            let err = unsafe { GetLastError() };
            if err != ERROR_INSUFFICIENT_BUFFER || size == 0 {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            let words = size.div_ceil(std::mem::size_of::<usize>());
            let mut list = Self {
                storage: vec![0usize; words],
                initialized: false,
            };
            let ok =
                unsafe { InitializeProcThreadAttributeList(list.as_mut_ptr(), 1, 0, &mut size) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            list.initialized = true;
            // Win32 PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE takes the HPCON handle
            // value directly as `lpValue` (`UpdateProcThreadAttribute(..., hPC, sizeof(HPCON), ...)`).
            let ok = unsafe {
                UpdateProcThreadAttribute(
                    list.as_mut_ptr(),
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                    conpty.raw() as *const c_void,
                    std::mem::size_of::<HPCON>(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(list)
        }

        fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
            self.storage.as_mut_ptr().cast()
        }
    }

    impl Drop for ProcThreadAttrList {
        fn drop(&mut self) {
            if self.initialized {
                unsafe { DeleteProcThreadAttributeList(self.as_mut_ptr()) };
            }
        }
    }

    fn create_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
        let mut read_handle: HANDLE = std::ptr::null_mut();
        let mut write_handle: HANDLE = std::ptr::null_mut();
        let ok = unsafe { CreatePipe(&mut read_handle, &mut write_handle, std::ptr::null(), 0) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `CreatePipe` initialized valid non-inherited OS handles on success.
        let read = unsafe { OwnedHandle::from_raw_handle(read_handle.cast()) };
        let write = unsafe { OwnedHandle::from_raw_handle(write_handle.cast()) };
        Ok((read, write))
    }

    /// Async reader for a ConPTY output pipe backed by one dedicated reader thread.
    pub(crate) struct ReadHalf {
        rx: mpsc::Receiver<io::Result<Vec<u8>>>,
        buffered: Vec<u8>,
        offset: usize,
        eof: bool,
    }

    impl ReadHalf {
        fn new(pipe: OwnedHandle) -> io::Result<Self> {
            let (tx, rx) = mpsc::channel(OUTPUT_QUEUE);
            let mut file = File::from(pipe);
            std::thread::Builder::new()
                .name("senate-conpty-read".into())
                .spawn(move || {
                    let mut buf = [0u8; READ_CHUNK];
                    loop {
                        match file.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                if tx.blocking_send(Ok(buf[..n].to_vec())).is_err() {
                                    break;
                                }
                            }
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => break,
                            Err(e) => {
                                let _ = tx.blocking_send(Err(e));
                                break;
                            }
                        }
                    }
                })?;
            Ok(Self {
                rx,
                buffered: Vec::new(),
                offset: 0,
                eof: false,
            })
        }

        pub(crate) async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() || self.eof {
                return Ok(0);
            }
            if self.offset < self.buffered.len() {
                let n = (self.buffered.len() - self.offset).min(buf.len());
                buf[..n].copy_from_slice(&self.buffered[self.offset..self.offset + n]);
                self.offset += n;
                if self.offset == self.buffered.len() {
                    self.buffered.clear();
                    self.offset = 0;
                }
                return Ok(n);
            }
            match self.rx.recv().await {
                Some(Ok(chunk)) => {
                    let n = chunk.len().min(buf.len());
                    buf[..n].copy_from_slice(&chunk[..n]);
                    if n < chunk.len() {
                        self.buffered = chunk;
                        self.offset = n;
                    }
                    Ok(n)
                }
                Some(Err(e)) => {
                    self.eof = true;
                    Err(e)
                }
                None => {
                    self.eof = true;
                    Ok(0)
                }
            }
        }
    }

    /// Writer and resize handle for the ConPTY, held inside `Tty`.
    pub(crate) struct WriteHalf {
        pipe: Arc<Mutex<File>>,
        conpty: Arc<PseudoConsole>,
    }

    impl WriteHalf {
        pub(crate) async fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
            if bytes.is_empty() {
                return Ok(());
            }
            let pipe = Arc::clone(&self.pipe);
            let data = bytes.to_vec();
            tokio::task::spawn_blocking(move || {
                let mut guard = pipe.lock().unwrap_or_else(|e| e.into_inner());
                guard.write_all(&data)
            })
            .await
            .map_err(|e| io::Error::other(format!("ConPTY write task failed: {e}")))?
        }

        pub(crate) fn resize(&self, rows: u16, cols: u16) -> io::Result<()> {
            self.conpty.resize(rows, cols)
        }
    }

    /// Hosted child process bound to a Windows Job Object.
    pub(crate) struct Child {
        process: Arc<OwnedHandle>,
        job: JobObject,
        pid: u32,
        exit_rx: watch::Receiver<Option<u32>>,
        exit_status: Option<ExitStatus>,
    }

    impl Child {
        fn new(process: OwnedHandle, job: JobObject, pid: u32) -> io::Result<Self> {
            let process = Arc::new(process);
            let (exit_tx, exit_rx) = watch::channel(None);
            let handle = Arc::clone(&process);
            std::thread::Builder::new()
                .name("senate-conpty-wait".into())
                .spawn(move || {
                    let wait =
                        unsafe { WaitForSingleObject(handle.as_raw_handle() as HANDLE, INFINITE) };
                    let mut code: u32 = 1;
                    if wait == WAIT_OBJECT_0 {
                        let _ = unsafe {
                            GetExitCodeProcess(handle.as_raw_handle() as HANDLE, &mut code)
                        };
                    }
                    let _ = exit_tx.send(Some(code));
                })?;
            Ok(Self {
                process,
                job,
                pid,
                exit_rx,
                exit_status: None,
            })
        }

        pub(crate) fn id(&self) -> Option<u32> {
            self.exit_status.is_none().then_some(self.pid)
        }

        pub(crate) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            if let Some(status) = self.exit_status {
                return Ok(Some(status));
            }
            if let Some(code) = *self.exit_rx.borrow() {
                let status = ExitStatus::from_raw(code);
                self.exit_status = Some(status);
                return Ok(Some(status));
            }
            let wait = unsafe { WaitForSingleObject(self.process.as_raw_handle() as HANDLE, 0) };
            if wait == WAIT_OBJECT_0 {
                let mut code: u32 = 1;
                if unsafe { GetExitCodeProcess(self.process.as_raw_handle() as HANDLE, &mut code) }
                    == 0
                {
                    return Err(io::Error::last_os_error());
                }
                let status = ExitStatus::from_raw(code);
                self.exit_status = Some(status);
                return Ok(Some(status));
            }
            Ok(None)
        }

        pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
            if let Some(status) = self.exit_status {
                return Ok(status);
            }
            let _ = self.exit_rx.wait_for(Option::is_some).await;
            let code = self
                .exit_rx
                .borrow()
                .ok_or_else(|| io::Error::other("ConPTY wait monitor ended without exit code"))?;
            let status = ExitStatus::from_raw(code);
            self.exit_status = Some(status);
            Ok(status)
        }

        /// Terminates the entire Job Object tree and waits for the leader to exit.
        pub(crate) async fn terminate_group(&mut self) -> io::Result<()> {
            self.job.terminate(1)?;
            let _ = self.wait().await?;
            Ok(())
        }
    }

    impl Drop for Child {
        fn drop(&mut self) {
            if self.try_wait().ok().flatten().is_none() {
                let _ = self.job.terminate(1);
            }
        }
    }

    /// Spawns `command` inside a fresh Windows ConPTY and binds it (suspended)
    /// into a Job Object (`job_name` when supplied, otherwise an anonymous Job)
    /// before resuming execution.
    pub(crate) fn spawn(
        command: &Command,
        rows: u16,
        cols: u16,
        job_name: Option<&str>,
    ) -> io::Result<(ReadHalf, WriteHalf, Child)> {
        let cwd_w = command
            .current_dir
            .as_ref()
            .map(|dir| {
                let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
                if wide.contains(&0) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "embedded NUL in working directory",
                    ));
                }
                wide.push(0);
                Ok(wide)
            })
            .transpose()?;
        let (pty_in_read, pty_in_write) = create_pipe()?;
        let (pty_out_read, pty_out_write) = create_pipe()?;

        let conpty = PseudoConsole::new(
            rows,
            cols,
            pty_in_read.as_raw_handle() as HANDLE,
            pty_out_write.as_raw_handle() as HANDLE,
        )?;
        let mut attr_list = ProcThreadAttrList::with_pseudoconsole(&conpty)?;

        let job = match job_name {
            Some(name) => JobObject::create_named(name, &OwnerOnly::current()?, true)?,
            None => JobObject::create(true)?,
        };

        let mut cmd_line = build_command_line(command.program.as_os_str(), &command.args)?;
        let base_env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        let env_block = build_environment_block(
            base_env.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str())),
            &command.env_set,
            &command.env_remove,
        )?;
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        // Clear inherited console std handles (zeroed by default()) so child
        // stdio binds exclusively to the ConPTY attribute rather than the caller's console.
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.lpAttributeList = attr_list.as_mut_ptr();

        let mut pi = PROCESS_INFORMATION::default();
        let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT;
        let ok = unsafe {
            CreateProcessW(
                std::ptr::null(),
                cmd_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                flags,
                env_block.as_ptr().cast(),
                cwd_w.as_ref().map_or(std::ptr::null(), Vec::as_ptr),
                &si.StartupInfo,
                &mut pi,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `CreateProcessW` initialized both handles on success.
        let process = unsafe { OwnedHandle::from_raw_handle(pi.hProcess.cast()) };
        let thread = unsafe { OwnedHandle::from_raw_handle(pi.hThread.cast()) };

        // Close parent copies of the ConPTY-side pipe ends so EOF arrives when ConPTY closes.
        drop(pty_in_read);
        drop(pty_out_write);

        // Bind to the Job Object while the main thread is suspended so zero
        // child instructions execute outside the job.
        if let Err(error) = job.assign_process_handle(process.as_raw_handle()) {
            unsafe { TerminateProcess(process.as_raw_handle() as HANDLE, 1) };
            return Err(error);
        }
        // Start both monitors before allowing the child to run. The job
        // kills the suspended process if either thread cannot be started.
        let reader = ReadHalf::new(pty_out_read)?;
        let child = Child::new(process, job, pi.dwProcessId)?;
        let resumed = unsafe { ResumeThread(thread.as_raw_handle() as HANDLE) };
        if resumed == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        drop(thread);
        drop(attr_list);

        let writer = WriteHalf {
            pipe: Arc::new(Mutex::new(File::from(pty_in_write))),
            conpty: Arc::new(conpty),
        };
        Ok((reader, writer, child))
    }
}

#[cfg(windows)]
pub(crate) use imp::{Child, ReadHalf, WriteHalf, spawn};

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_utf16_nul(slice: &[u16]) -> String {
        assert_eq!(slice.last().copied(), Some(0));
        String::from_utf16(&slice[..slice.len() - 1]).unwrap()
    }

    #[test]
    fn windows_command_builder_records_program_args_cwd_and_env() {
        let cmd = Command::new("codex.exe")
            .arg("resume")
            .args(["--remote", "ws://127.0.0.1:1234"])
            .current_dir("D:/work")
            .env("A", "1")
            .env_remove("B");
        assert_eq!(cmd.program, PathBuf::from("codex.exe"));
        assert_eq!(cmd.args.len(), 3);
        assert_eq!(cmd.current_dir, Some(PathBuf::from("D:/work")));
        assert_eq!(cmd.env_set.len(), 1);
        assert_eq!(cmd.env_remove.len(), 1);
    }

    #[test]
    fn windows_command_line_quotes_spaces_quotes_and_trailing_backslashes() {
        let cmd = build_command_line(
            OsStr::new(r"C:\Program Files\Codex\codex.exe"),
            &[
                OsString::from("resume"),
                OsString::from("plain"),
                OsString::from(""),
                OsString::from(r#"say "hi""#),
                OsString::from(r"C:\dir with space\"),
            ],
        )
        .unwrap();
        let text = decode_utf16_nul(&cmd);
        assert_eq!(
            text,
            r#""C:\Program Files\Codex\codex.exe" resume plain "" "say \"hi\"" "C:\dir with space\\""#
        );
    }

    #[test]
    fn windows_command_line_rejects_embedded_nul() {
        let err = build_command_line(OsStr::new("cmd"), &[OsString::from("a\0b")]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn windows_environment_block_applies_case_insensitive_updates_and_removals() {
        let base = vec![
            (OsStr::new("Path"), OsStr::new(r"C:\Windows")),
            (OsStr::new("CLAUDECODE"), OsStr::new("1")),
            (OsStr::new("TERM"), OsStr::new("dumb")),
        ];
        let set = vec![
            (OsString::from("term"), OsString::from("xterm-256color")),
            (OsString::from("SENATE_HOSTED"), OsString::from("yes")),
        ];
        let remove = vec![OsString::from("claudecode")];
        let block = build_environment_block(base, &set, &remove).unwrap();
        assert!(block.ends_with(&[0, 0]));
        let text = String::from_utf16(&block[..block.len() - 2]).unwrap();
        let vars: Vec<&str> = text.split('\0').collect();
        assert_eq!(
            vars,
            vec![
                r"Path=C:\Windows",
                "SENATE_HOSTED=yes",
                "term=xterm-256color"
            ]
        );
    }
}

#[cfg(all(test, windows))]
mod win_tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn conpty_rejects_nul_in_working_directory() {
        let cmd = Command::new("cmd.exe").current_dir("C:\\work\0other");
        assert!(
            matches!(spawn(&cmd, 24, 80, None), Err(e) if e.kind() == io::ErrorKind::InvalidInput)
        );
    }

    #[tokio::test]
    async fn conpty_spawns_reads_output_resizes_and_reports_exit_inside_job() {
        let cmd = Command::new("cmd.exe").args(["/c", "echo hello-conpty"]);
        let job_name = format!("Local\\senate-conpty-test-{}", std::process::id());
        let (mut reader, mut writer, mut child) = spawn(&cmd, 24, 80, Some(&job_name)).unwrap();

        let pid = child.id().expect("child pid");
        let job = crate::win::JobObject::open_query(&job_name).unwrap();
        assert!(job.contains_pid(pid).unwrap());

        writer.resize(40, 120).unwrap();
        writer.write_all(b"").await.unwrap();

        let mut captured = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let mut chunk = [0u8; 4096];
            match tokio::time::timeout(Duration::from_millis(200), reader.read(&mut chunk)).await {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => {
                    captured.extend_from_slice(&chunk[..n]);
                    if String::from_utf8_lossy(&captured).contains("hello-conpty") {
                        break;
                    }
                }
                _ => {}
            }
        }
        assert!(
            String::from_utf8_lossy(&captured).contains("hello-conpty"),
            "captured output: {:?}",
            String::from_utf8_lossy(&captured)
        );
        let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(status.success(), "{status}");
    }

    #[tokio::test]
    async fn conpty_job_teardown_kills_child_tree() {
        let cmd = Command::new("cmd.exe").args(["/c", "timeout /t 30 /nobreak >nul"]);
        let (_reader, _writer, mut child) = spawn(&cmd, 24, 80, None).unwrap();
        let pid = child.id().expect("child pid");
        tokio::time::timeout(Duration::from_secs(5), child.terminate_group())
            .await
            .unwrap()
            .unwrap();
        assert!(!crate::process::pid_alive(pid));
    }
}
