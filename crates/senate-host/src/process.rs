//! Process instance data supplied by the kernel.

use std::io;
use std::path::{Path, PathBuf};

/// Whether two executable paths name the same binary. On Windows,
/// `QueryFullProcessImageNameW` returns plain drive paths (`C:\...`) while
/// `Path::canonicalize` returns verbatim paths (`\\?\C:\...`) and paths are
/// case-insensitive.
pub fn same_executable(actual: &Path, expected: &Path) -> bool {
    #[cfg(windows)]
    {
        same_windows_executable(actual, expected)
    }
    #[cfg(not(windows))]
    {
        actual == expected
    }
}

#[cfg(any(windows, test))]
fn same_windows_executable(actual: &Path, expected: &Path) -> bool {
    let normalize = |path: &Path| {
        let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let plain = {
            #[cfg(windows)]
            let path = crate::win::without_verbatim(&resolved);
            #[cfg(not(windows))]
            let path = resolved;
            path
        }
        .to_string_lossy()
        .replace('/', "\\");
        if let Some(unc) = plain.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{unc}")
        } else if let Some(disk) = plain.strip_prefix(r"\\?\") {
            disk.to_owned()
        } else {
            plain
        }
    };
    normalize(actual).eq_ignore_ascii_case(&normalize(expected))
}

/// Whether a kernel-reported process name belongs to `runtime` (for example
/// `"codex"` or the official Windows target-triple binary name
/// `"codex-x86_64-pc-windows-msvc"` that `winget` symlinks from `codex.exe`).
pub fn matches_runtime_name(process_name: &str, runtime: &str) -> bool {
    #[cfg(windows)]
    {
        process_name == runtime || matches_windows_runtime_name(process_name, runtime)
    }
    #[cfg(not(windows))]
    {
        process_name == runtime
    }
}

#[cfg(any(windows, test))]
fn matches_windows_runtime_name(process_name: &str, runtime: &str) -> bool {
    let name = process_name
        .strip_suffix(".exe")
        .or_else(|| process_name.strip_suffix(".EXE"))
        .unwrap_or(process_name);
    if name.eq_ignore_ascii_case(runtime) {
        return true;
    }
    runtime.eq_ignore_ascii_case("codex")
        && (name.eq_ignore_ascii_case("codex-x86_64-pc-windows-msvc")
            || name.eq_ignore_ascii_case("codex-aarch64-pc-windows-msvc"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub birth: u64,
}

/// A persisted process instance. PID and start identity are scoped to one boot.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BoundProcess {
    boot: String,
    pub pid: u32,
    birth: u64,
}

/// This boot's kernel identity, which scopes a PID and its start identity.
pub fn boot_id() -> io::Result<String> {
    #[cfg(target_os = "macos")]
    let boot = mac_boot_id()?;
    #[cfg(target_os = "linux")]
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned();
    #[cfg(windows)]
    let boot = crate::win::boot_id()?;
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    let boot = String::new();
    if boot.is_empty() {
        return Err(io::Error::other("kernel boot identity is unavailable"));
    }
    Ok(boot)
}

impl BoundProcess {
    pub fn capture(process: ProcessIdentity) -> io::Result<Self> {
        Ok(Self {
            boot: boot_id()?,
            pid: process.pid,
            birth: process.birth,
        })
    }

    #[cfg(all(unix, any(test, feature = "test-support")))]
    pub fn from_parts(boot: &str, pid: u32, birth: u64) -> Self {
        Self {
            boot: boot.into(),
            pid,
            birth,
        }
    }

    /// Whether this process instance still runs: `Some(false)` only on
    /// proof it ended (another boot, its PID gone or reused by a process
    /// born later), `None` when that cannot be told now (the boot identity
    /// or the process could not be read), which a caller must not take
    /// for an ended process.
    pub fn liveness(&self) -> Option<bool> {
        self.liveness_given(boot_id(), || {
            inspect(self.pid).map(|process| process.identity)
        })
    }

    fn liveness_given(
        &self,
        boot: io::Result<String>,
        process: impl FnOnce() -> io::Result<ProcessIdentity>,
    ) -> Option<bool> {
        if boot.ok()? != self.boot {
            return Some(false);
        }
        match process() {
            Ok(current) => Some(current.pid == self.pid && current.birth == self.birth),
            Err(_) if !pid_alive(self.pid) => Some(false),
            Err(_) => None,
        }
    }

    pub fn live(&self) -> bool {
        inspect(self.pid)
            .ok()
            .and_then(|process| Self::capture(process.identity).ok())
            .is_some_and(|current| current == *self)
    }

    pub fn contains(&self, caller: u32, limit: usize) -> bool {
        self.live()
            && (caller == self.pid
                || ancestors(caller, limit).is_ok_and(|ancestors| {
                    ancestors.contains(&ProcessIdentity {
                        pid: self.pid,
                        birth: self.birth,
                    })
                }))
    }
}

#[derive(Debug)]
pub struct Process {
    pub identity: ProcessIdentity,
    pub parent_pid: u32,
    pub parent_birth: Option<u64>,
    pub name: String,
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn inspect(pid: u32) -> io::Result<Process> {
    // PROC_PIDT_BSDINFOWITHUNIQID puts the BSD and process generation data in
    // one kernel snapshot. In particular p_puniqueid survives reparenting.
    const PROC_PIDT_BSDINFOWITHUNIQID: libc::c_int = 18;

    #[repr(C)]
    struct ProcessInfo {
        bsd: libc::proc_bsdinfo,
        executable_uuid: [u8; 16],
        unique_id: u64,
        original_parent_unique_id: u64,
        pid_version: i32,
        original_parent_pid_version: i32,
        reserved: [u64; 2],
    }

    // ProcessInfo matches the integer-only layout for this flavor.
    let info = unsafe { mac_info::<ProcessInfo>(pid, PROC_PIDT_BSDINFOWITHUNIQID) }?;
    let name = if info.bsd.pbi_name[0] == 0 {
        mac_path_bytes(info.bsd.pbi_comm)
    } else {
        mac_path_bytes(info.bsd.pbi_name)
    };
    Ok(Process {
        identity: ProcessIdentity {
            pid,
            birth: info.unique_id,
        },
        parent_pid: info.bsd.pbi_ppid,
        parent_birth: Some(info.original_parent_unique_id),
        name: String::from_utf8_lossy(&name).into_owned(),
    })
}

#[cfg(target_os = "linux")]
pub fn inspect(pid: u32) -> io::Result<Process> {
    let stat = std::fs::read(format!("/proc/{pid}/stat"))?;
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid process stat");
    let start = stat
        .iter()
        .position(|byte| *byte == b'(')
        .ok_or_else(invalid)?;
    let end = stat
        .iter()
        .rposition(|byte| *byte == b')')
        .ok_or_else(invalid)?;
    let name = stat.get(start + 1..end).ok_or_else(invalid)?;
    let fields = std::str::from_utf8(&stat[end + 1..]).map_err(|_| invalid())?;
    let mut fields = fields.split_ascii_whitespace();
    // After the final ')' the first field is state (#3). Parent PID is
    // field #4 and the process start time is field #22.
    let parent_pid = fields.nth(1).and_then(|field| field.parse::<u32>().ok());
    let birth = fields.nth(17).and_then(|field| field.parse::<u64>().ok());
    let (Some(parent_pid), Some(birth)) = (parent_pid, birth) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid process stat",
        ));
    };
    Ok(Process {
        identity: ProcessIdentity { pid, birth },
        parent_pid,
        parent_birth: None,
        name: String::from_utf8_lossy(name).into_owned(),
    })
}

/// Windows records a parent's pid and never reparents, so the recorded
/// pid may since belong to another process: a parent born after its child
/// is not its parent, and the chain ends there. The name is the image's
/// without `.exe`, as the runtimes are named on Unix (`codex`).
#[cfg(windows)]
pub fn inspect(pid: u32) -> io::Result<Process> {
    let birth = crate::win::birth(pid)?;
    let entry = crate::win::processes()?
        .into_iter()
        .find(|entry| entry.pid == pid)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such process"))?;
    let parent_birth = crate::win::birth(entry.parent)
        .ok()
        .filter(|born| *born < birth);
    let name = entry
        .name
        .strip_suffix(".exe")
        .or_else(|| entry.name.strip_suffix(".EXE"))
        .unwrap_or(&entry.name)
        .to_owned();
    Ok(Process {
        identity: ProcessIdentity { pid, birth },
        parent_pid: if parent_birth.is_some() {
            entry.parent
        } else {
            0
        },
        parent_birth,
        name,
    })
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn inspect(_pid: u32) -> io::Result<Process> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "process generations are unavailable",
    ))
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
unsafe fn mac_info<T>(pid: u32, flavor: libc::c_int) -> io::Result<T> {
    let pid = libc::pid_t::try_from(pid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid process ID"))?;
    let mut info = std::mem::MaybeUninit::<T>::uninit();
    let size = std::mem::size_of::<T>() as libc::c_int;
    // The caller supplies the kernel layout for this flavor. The buffer is
    // aligned and writable for the entire size passed to libproc.
    let written = unsafe { libc::proc_pidinfo(pid, flavor, 0, info.as_mut_ptr().cast(), size) };
    if written != size {
        return Err(if written == 0 {
            io::Error::last_os_error()
        } else {
            io::Error::new(io::ErrorKind::InvalidData, "unexpected process info layout")
        });
    }
    // The caller supplies an integer-only layout and all bytes were written.
    Ok(unsafe { info.assume_init() })
}

#[cfg(target_os = "macos")]
fn mac_path_bytes(chars: impl IntoIterator<Item = libc::c_char>) -> Vec<u8> {
    chars
        .into_iter()
        .take_while(|&ch| ch != 0)
        .map(|ch| ch as u8)
        .collect()
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn executable(pid: u32) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let pid = libc::pid_t::try_from(pid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid process ID"))?;
    let mut path = [0; 4096];
    let len = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    if len <= 0 {
        return Err(io::Error::last_os_error());
    }
    let bytes = path.into_iter().take_while(|&byte| byte != 0).collect();
    Ok(std::ffi::OsString::from_vec(bytes).into())
}

#[cfg(target_os = "linux")]
pub fn executable(pid: u32) -> io::Result<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe"))
}

#[cfg(windows)]
pub fn executable(pid: u32) -> io::Result<PathBuf> {
    crate::win::executable(pid)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn executable(_pid: u32) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "process executable unavailable",
    ))
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn started_at(pid: u32) -> Option<chrono::DateTime<chrono::Utc>> {
    let info = unsafe { mac_info::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO) }.ok()?;
    chrono::DateTime::from_timestamp(
        info.pbi_start_tvsec.try_into().ok()?,
        u32::try_from(info.pbi_start_tvusec)
            .ok()?
            .checked_mul(1_000)?,
    )
}

#[cfg(not(target_os = "macos"))]
pub fn started_at(_pid: u32) -> Option<chrono::DateTime<chrono::Utc>> {
    None
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn running_pids() -> Vec<u32> {
    let capacity = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) }.max(0) as usize;
    let mut pids = vec![0_i32; capacity + 64];
    let size = i32::try_from(std::mem::size_of_val(pids.as_slice())).unwrap_or_default();
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) }.max(0) as usize;
    pids.truncate(count);
    pids.into_iter()
        .filter_map(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 1)
        .collect()
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn terminal_foreground(pid: u32) -> Option<bool> {
    let process = unsafe { mac_info::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO) }.ok()?;
    let foreground = i32::try_from(process.e_tpgid)
        .ok()
        .filter(|pgid| *pgid > 0)?;
    let group = unsafe { libc::getpgid(i32::try_from(pid).ok()?) };
    (group > 0).then_some(group == foreground)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn terminal(pid: u32) -> Option<String> {
    use std::ffi::{CStr, c_char};
    unsafe extern "C" {
        fn devname_r(
            dev: libc::dev_t,
            kind: libc::mode_t,
            name: *mut c_char,
            len: i32,
        ) -> *mut c_char;
    }
    let info = unsafe { mac_info::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO) }.ok()?;
    let mut name = [0; 256];
    let kind = libc::mode_t::try_from(libc::S_IFCHR).ok()?;
    let result = unsafe { devname_r(info.e_tdev as libc::dev_t, kind, name.as_mut_ptr(), 256) };
    (!result.is_null()).then(|| {
        unsafe { CStr::from_ptr(result) }
            .to_string_lossy()
            .into_owned()
    })
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub fn cwd(pid: u32) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    // proc_vnodepathinfo is the integer-only layout for this kernel flavor.
    let info = unsafe { mac_info::<libc::proc_vnodepathinfo>(pid, libc::PROC_PIDVNODEPATHINFO) }?;
    let bytes = mac_path_bytes(info.pvi_cdir.vip_path.into_iter().flatten());
    Ok(std::ffi::OsString::from_vec(bytes).into())
}

#[cfg(target_os = "linux")]
pub fn cwd(pid: u32) -> io::Result<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd"))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn cwd(_pid: u32) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "process working directories are unavailable",
    ))
}

/// The pid of the process that started this one.
pub fn parent_id() -> u32 {
    #[cfg(unix)]
    return std::os::unix::process::parent_id();
    #[cfg(windows)]
    return crate::win::parent_id();
}

/// Whether the kernel refused to describe a process because another user
/// owns it. Terminal apps start shells under the root-owned `/usr/bin/login`
/// (Ghostty, Terminal, iTerm2 by default) and SSH under a root sshd, and
/// macOS answers EPERM for them: the user's own chain ends there.
#[cfg(unix)]
pub fn foreign(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EPERM)
}

/// On Windows: access denied, for a process of another user or the system.
#[cfg(windows)]
pub fn foreign(error: &io::Error) -> bool {
    crate::win::foreign(error)
}

/// Return the verified prefix of a live process's parent chain. A reparented
/// process has no link to its former parent through this lookup, and the
/// chain ends below a parent owned by another user ([`foreign`]): neither
/// is something an agent can do without already being able to detach.
pub fn ancestors(peer: u32, limit: usize) -> io::Result<Vec<ProcessIdentity>> {
    let mut child = inspect(peer)?;
    let origin = child.identity;
    let mut ancestors = Vec::new();
    while child.parent_pid > 1 && ancestors.len() < limit {
        let parent = match inspect(child.parent_pid) {
            Ok(parent) => parent,
            Err(error) if foreign(&error) => break,
            Err(error) => return Err(error),
        };
        if child
            .parent_birth
            .is_some_and(|birth| birth != parent.identity.birth)
        {
            break;
        }
        let checked_child = inspect(child.identity.pid)?;
        if checked_child.identity != child.identity
            || checked_child.parent_pid != parent.identity.pid
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "process ancestry changed",
            ));
        }
        if parent.identity == origin || ancestors.contains(&parent.identity) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cyclic process ancestry",
            ));
        }
        ancestors.push(parent.identity);
        child = parent;
    }
    if inspect(peer)?.identity != origin {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "peer process changed",
        ));
    }
    Ok(ancestors)
}

/// Whether a process with this pid exists (it may belong to another user).
#[cfg(windows)]
pub fn pid_alive(pid: u32) -> bool {
    crate::win::alive(pid)
}

/// Whether a process with this pid exists (it may belong to another user).
#[cfg(unix)]
#[allow(unsafe_code)]
pub fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill(2) with signal 0 sends nothing; it only checks that the
    // process exists and may be signalled. It reads and writes no memory of
    // ours, so there is no invariant for Rust to uphold.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
fn mac_boot_id() -> std::io::Result<String> {
    let mut bytes = [0_u8; 64];
    let mut len = bytes.len();
    // sysctl updates len and writes at most the supplied buffer size.
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            bytes.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let text = std::ffi::CStr::from_bytes_until_nul(bytes.get(..len).unwrap_or_default())
        .ok()
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| std::io::Error::other("invalid kernel boot identity"))?;
    Ok(text.to_owned())
}

#[cfg(test)]
#[cfg(windows)]
mod windows_tests {
    use super::*;

    #[test]
    fn live_process_identity_and_ancestry() -> io::Result<()> {
        let pid = std::process::id();
        let process = inspect(pid)?;
        assert_eq!(process.identity.pid, pid);
        assert_eq!(process.identity, inspect(pid)?.identity);
        assert!(
            process.parent_pid > 0,
            "cargo's test runner started this one"
        );
        let parent = inspect(process.parent_pid)?;
        assert_eq!(process.parent_birth, Some(parent.identity.birth));
        assert_eq!(ancestors(pid, 1)?, [parent.identity]);
        assert_eq!(executable(pid)?, std::env::current_exe()?);
        let bound = BoundProcess::capture(process.identity)?;
        assert!(bound.live());
        assert!(bound.contains(pid, 4));
        Ok(())
    }

    #[test]
    fn a_child_is_contained_by_its_parents_binding_and_not_the_reverse() -> io::Result<()> {
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "ping -n 3 127.0.0.1 >nul"])
            .spawn()?;
        let me = BoundProcess::capture(inspect(std::process::id())?.identity)?;
        let theirs = BoundProcess::capture(inspect(child.id())?.identity)?;
        assert!(me.contains(child.id(), 8));
        assert!(!theirs.contains(std::process::id(), 8));
        child.kill()?;
        child.wait()?;
        assert!(!theirs.live(), "a dead process's binding is not live");
        Ok(())
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;

    #[test]
    fn live_process_identity_matches_its_parent() -> io::Result<()> {
        let pid = std::process::id();
        let process = inspect(pid)?;
        let parent = std::os::unix::process::parent_id();
        assert_eq!(process.identity.pid, pid);
        assert_eq!(process.parent_pid, parent);
        assert_eq!(process.identity, inspect(pid)?.identity);
        assert_eq!(
            cwd(pid)?.canonicalize()?,
            std::env::current_dir()?.canonicalize()?
        );
        if parent > 1 {
            assert_eq!(ancestors(pid, 1)?, [inspect(parent)?.identity]);
        }
        Ok(())
    }

    fn bound(boot: &str, pid: u32, birth: u64) -> BoundProcess {
        BoundProcess::from_parts(boot, pid, birth)
    }

    #[test]
    fn a_binding_from_an_earlier_boot_has_ended() {
        let me = inspect(std::process::id()).unwrap().identity;
        // Even when this boot gave its PID and birth to a live process.
        let earlier = bound("earlier-boot", me.pid, me.birth);
        assert_eq!(
            earlier.liveness_given(Ok("this-boot".into()), || Ok(me)),
            Some(false)
        );
    }

    #[test]
    fn a_reused_pid_does_not_keep_a_binding_alive() {
        let me = inspect(std::process::id()).unwrap().identity;
        let older = bound("boot", me.pid, me.birth.wrapping_sub(1));
        assert_eq!(
            older.liveness_given(Ok("boot".into()), || Ok(me)),
            Some(false)
        );
        let same = bound("boot", me.pid, me.birth);
        assert_eq!(
            same.liveness_given(Ok("boot".into()), || Ok(me)),
            Some(true)
        );
    }

    #[test]
    fn an_unreadable_boot_or_process_is_unknown_not_ended() {
        let me = inspect(std::process::id()).unwrap().identity;
        let binding = bound("boot", me.pid, me.birth);
        assert_eq!(
            binding.liveness_given(Err(io::Error::other("sysctl failed")), || Ok(me)),
            None
        );
        // The process read failed but its PID still answers: unknown.
        assert_eq!(
            binding.liveness_given(Ok("boot".into()), || {
                Err(io::Error::from_raw_os_error(libc::EPERM))
            }),
            None
        );
    }

    #[test]
    fn a_binding_of_an_exited_process_has_ended() -> io::Result<()> {
        let mut child = std::process::Command::new("/bin/sleep").arg("30").spawn()?;
        let theirs = BoundProcess::capture(inspect(child.id())?.identity)?;
        assert_eq!(theirs.liveness(), Some(true));
        child.kill()?;
        child.wait()?;
        assert_eq!(theirs.liveness(), Some(false));
        // The live binding of this test process, for contrast.
        let mine = BoundProcess::capture(inspect(std::process::id())?.identity)?;
        assert_eq!(mine.liveness(), Some(true));
        Ok(())
    }
}

#[cfg(test)]
mod matching_tests {
    use super::*;

    #[test]
    fn windows_executable_comparison_ignores_verbatim_prefix_and_case() {
        assert!(same_windows_executable(
            Path::new(
                r"C:\Users\PC\AppData\Local\Microsoft\WinGet\Packages\OpenAI.Codex\codex-x86_64-pc-windows-msvc.exe"
            ),
            Path::new(
                r"\\?\c:\users\pc\appdata\local\microsoft\winget\packages\openai.codex\codex-x86_64-pc-windows-msvc.exe"
            ),
        ));
        assert!(!same_windows_executable(
            Path::new(r"C:\Users\PC\codex.exe"),
            Path::new(r"\\?\C:\Users\PC\other.exe"),
        ));
    }

    #[test]
    fn windows_runtime_name_matches_codex_target_triple_binaries_only() {
        assert!(matches_windows_runtime_name("codex", "codex"));
        assert!(matches_windows_runtime_name("Codex.EXE", "codex"));
        assert!(matches_windows_runtime_name(
            "codex-x86_64-pc-windows-msvc",
            "codex"
        ));
        assert!(matches_windows_runtime_name(
            "codex-aarch64-pc-windows-msvc",
            "codex"
        ));
        assert!(!matches_windows_runtime_name("codex-helper", "codex"));
        assert!(!matches_windows_runtime_name(
            "codex-x86_64-pc-windows-msvc",
            "claude"
        ));
    }
}
