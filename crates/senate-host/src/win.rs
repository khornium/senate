//! Windows primitives for the developer machine: the person's SID, an
//! owner-only security descriptor for the home directory and the daemon's
//! named pipe, the peer of a named pipe, and the kernel's facts about a
//! process (birth, parent, image).
//!
//! Each call checks its result and fails with the OS error, never with a
//! guess: callers treat an error as "no proof".
#![allow(unsafe_code)]

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::RawHandle;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, FILETIME, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, EqualSid, GetSecurityDescriptorDacl, GetTokenInformation,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    RevertToSelf, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, OpenJobObjectW,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Pipes::{
    GetNamedPipeClientProcessId, GetNamedPipeServerProcessId, ImpersonateNamedPipeClient,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetProcessTimes, OpenProcess, OpenProcessToken,
    OpenThreadToken, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA,
    PROCESS_TERMINATE, QueryFullProcessImageNameW,
};

/// A handle closed on drop.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle was returned open by the OS and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub fn decode_codepage(codepage: u32, bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    let Ok(len_in) = i32::try_from(bytes.len()) else {
        return String::from_utf8_lossy(bytes).into_owned();
    };
    // SAFETY: `bytes.as_ptr()` is readable for `len_in` bytes; with `cchwidechar == 0`
    // Windows returns the required UTF-16 code unit count without writing.
    let needed = unsafe {
        windows_sys::Win32::Globalization::MultiByteToWideChar(
            codepage,
            0,
            bytes.as_ptr(),
            len_in,
            std::ptr::null_mut(),
            0,
        )
    };
    if needed <= 0 {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut wide = vec![0u16; needed as usize];
    // SAFETY: `wide` is allocated for `needed` code units.
    let written = unsafe {
        windows_sys::Win32::Globalization::MultiByteToWideChar(
            codepage,
            0,
            bytes.as_ptr(),
            len_in,
            wide.as_mut_ptr(),
            needed,
        )
    };
    if written <= 0 {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    String::from_utf16_lossy(&wide[..written as usize])
}

/// Decode console/CLI output bytes (e.g. `schtasks /Query`) as UTF-8 when valid,
/// otherwise using the Windows OEM code page (`CP_OEMCP`, e.g. CP936 on Chinese
/// Windows) with lossy UTF-8 fallback.
pub fn decode_oem_or_utf8(bytes: &[u8]) -> String {
    decode_codepage(windows_sys::Win32::Globalization::CP_OEMCP, bytes)
}

/// A security identifier, copied out of a token.
#[derive(Clone)]
pub struct Sid(Vec<u8>);

impl Sid {
    fn ptr(&self) -> *mut core::ffi::c_void {
        self.0.as_ptr().cast_mut().cast()
    }

    /// `S-1-5-21-…`.
    pub fn string(&self) -> io::Result<String> {
        let mut text: *mut u16 = std::ptr::null_mut();
        // SAFETY: the SID bytes came from GetTokenInformation; the string
        // is allocated by the OS and freed below.
        check(unsafe { ConvertSidToStringSidW(self.ptr(), &mut text) })?;
        let mut len = 0;
        // SAFETY: the OS wrote a NUL-terminated string.
        while unsafe { *text.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: `len` u16s precede the NUL.
        let value = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
        // SAFETY: allocated by ConvertSidToStringSidW.
        unsafe { LocalFree(text.cast()) };
        Ok(value)
    }
}

impl PartialEq for Sid {
    fn eq(&self, other: &Self) -> bool {
        // SAFETY: both are valid SIDs copied from tokens.
        unsafe { EqualSid(self.ptr(), other.ptr()) != 0 }
    }
}

impl std::fmt::Debug for Sid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.string().unwrap_or_else(|_| "<sid>".into()))
    }
}

fn token_user(process: HANDLE) -> io::Result<Sid> {
    token_sid(process, TokenUser)
}

/// The owner a process gives what it creates: its user, or for an
/// elevated administrator the Administrators group.
pub fn current_default_owner() -> io::Result<Sid> {
    use windows_sys::Win32::Security::TokenOwner;
    // SAFETY: the pseudo-handle of the current process needs no closing.
    token_sid(unsafe { GetCurrentProcess() }, TokenOwner)
}

/// A SID-valued token field, TokenUser or TokenOwner, read from an already-open
/// token handle.
fn token_sid_from_token(
    token: HANDLE,
    class: windows_sys::Win32::Security::TOKEN_INFORMATION_CLASS,
) -> io::Result<Sid> {
    let mut needed = 0u32;
    // SAFETY: a size query with no buffer.
    let ok = unsafe { GetTokenInformation(token, class, std::ptr::null_mut(), 0, &mut needed) };
    if ok == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(error);
        }
    }
    // u64 storage keeps the structure aligned.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: the buffer holds `needed` bytes.
    check(unsafe {
        GetTokenInformation(
            token,
            class,
            buffer.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    })?;
    // SAFETY: the OS wrote a TOKEN_USER (whose first field, a
    // SID_AND_ATTRIBUTES, starts with the SID pointer) or a TOKEN_OWNER
    // (the SID pointer) at the start of the buffer.
    let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }.cast::<u8>();
    // A SID is 8 bytes plus 4 per sub-authority (byte 1 counts them).
    // SAFETY: `sid` points at a valid SID inside `buffer`.
    let len = 8 + 4 * usize::from(unsafe { *sid.add(1) });
    // SAFETY: `len` bytes of the SID are inside `buffer`.
    Ok(Sid(unsafe { std::slice::from_raw_parts(sid, len) }.to_vec()))
}

/// A SID-valued token field, TokenUser or TokenOwner: both structures
/// start with a pointer to the SID, which lies in the same buffer.
fn token_sid(
    process: HANDLE,
    class: windows_sys::Win32::Security::TOKEN_INFORMATION_CLASS,
) -> io::Result<Sid> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `process` is a live process handle with query access.
    check(unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) })?;
    let token = Owned(token);
    token_sid_from_token(token.0, class)
}

/// Reverts thread impersonation when dropped; strictly synchronous and never
/// held across `.await`.
struct ImpersonationGuard;

impl Drop for ImpersonationGuard {
    fn drop(&mut self) {
        // SAFETY: paired with a successful `ImpersonateNamedPipeClient` on the
        // current OS thread, with no `.await` while live.
        let _ = unsafe { RevertToSelf() };
    }
}

/// The user behind a connected named-pipe client, read via kernel pipe
/// impersonation (`ImpersonateNamedPipeClient` + `OpenThreadToken` with
/// `OpenAsSelf = TRUE`). Succeeds even when the client runs at High Integrity
/// (OpenSSH / elevated terminal) and the server runs at Medium Integrity.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn pipe_client_user(pipe: RawHandle) -> io::Result<Sid> {
    // SAFETY: `pipe` is a connected server named-pipe handle owned by caller.
    check(unsafe { ImpersonateNamedPipeClient(pipe) })?;
    let _guard = ImpersonationGuard;
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `GetCurrentThread()` returns a pseudo-handle needing no close;
    // `OpenAsSelf = 1` queries the impersonation token using the server's own
    // security context.
    check(unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) })?;
    let token = Owned(token);
    token_sid_from_token(token.0, TokenUser)
}

/// The user this process runs as.
pub fn current_user() -> io::Result<Sid> {
    // SAFETY: the pseudo-handle of the current process needs no closing.
    token_user(unsafe { GetCurrentProcess() })
}

fn open(pid: u32) -> io::Result<Owned> {
    // SAFETY: OpenProcess has no memory arguments.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(Owned(handle))
    }
}

/// The user process `pid` runs as.
pub fn process_user(pid: u32) -> io::Result<Sid> {
    token_user(open(pid)?.0)
}

/// Whether the OS refused to describe a process because another user (or
/// the system) owns it.
pub fn foreign(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
}

/// A self-relative security descriptor whose DACL grants all access to
/// one user and nobody else, protected from inheritance.
pub struct OwnerOnly {
    descriptor: PSECURITY_DESCRIPTOR,
    owner: Option<Sid>,
}

// SAFETY: the descriptor is immutable after creation.
unsafe impl Send for OwnerOnly {}
// SAFETY: the descriptor is immutable after creation.
unsafe impl Sync for OwnerOnly {}

impl OwnerOnly {
    /// For `user`; containers pass it on to what is created inside them.
    pub fn new(user: &Sid) -> io::Result<Self> {
        let mut security = Self::from_sddl(&format!("D:P(A;OICI;GA;;;{})", user.string()?))?;
        security.owner = Some(user.clone());
        Ok(security)
    }

    /// From an SDDL string. Tests use it to make a descriptor for someone
    /// else.
    pub fn from_sddl(sddl: &str) -> io::Result<Self> {
        let sddl = wide(sddl);
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: a NUL-terminated SDDL string; the OS allocates the
        // descriptor, freed on drop.
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        })?;
        Ok(Self {
            descriptor,
            owner: None,
        })
    }

    /// For the current user.
    pub fn current() -> io::Result<Self> {
        Self::new(&current_user()?)
    }

    /// Attributes for creating an object with this descriptor. They point
    /// into `self`, which must outlive the call that uses them.
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor,
            bInheritHandle: 0,
        }
    }

    fn dacl(&self) -> io::Result<*mut ACL> {
        let (mut present, mut defaulted) = (0, 0);
        let mut dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: a valid descriptor; the DACL points into it.
        check(unsafe {
            GetSecurityDescriptorDacl(self.descriptor, &mut present, &mut dacl, &mut defaulted)
        })?;
        if present == 0 || dacl.is_null() {
            return Err(io::Error::other("owner-only descriptor has no DACL"));
        }
        Ok(dacl)
    }

    /// Replace `path`'s owner (when known) and DACL with this one, inherited by nothing above it.
    pub fn apply(&self, path: &Path) -> io::Result<()> {
        let dacl = self.dacl()?;
        let path = wide_path(path);
        let mut info = DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION;
        let owner = match &self.owner {
            Some(owner) => {
                info |= OWNER_SECURITY_INFORMATION;
                owner.ptr()
            }
            None => std::ptr::null_mut(),
        };
        // SAFETY: a NUL-terminated path, and `dacl`/`owner` inside `self`.
        let status = unsafe {
            SetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                info,
                owner,
                std::ptr::null_mut(),
                dacl,
                std::ptr::null(),
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }
}

impl Drop for OwnerOnly {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(self.descriptor) };
    }
}

/// The process at the other end of a connected named pipe, as the kernel
/// reports it: the client, seen from the server.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn pipe_client(handle: RawHandle) -> io::Result<u32> {
    let mut pid = 0;
    // SAFETY: a live pipe handle owned by the caller.
    check(unsafe { GetNamedPipeClientProcessId(handle, &mut pid) })?;
    Ok(pid)
}

/// The server, seen from a client.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn pipe_server(handle: RawHandle) -> io::Result<u32> {
    let mut pid = 0;
    // SAFETY: a live pipe handle owned by the caller.
    check(unsafe { GetNamedPipeServerProcessId(handle, &mut pid) })?;
    Ok(pid)
}

/// A process's creation time (FILETIME, 100 ns since 1601): together with
/// its pid, the process instance.
pub fn birth(pid: u32) -> io::Result<u64> {
    let process = match open(pid) {
        Ok(process) => process,
        // `LeastPrivilege` (Medium IL) cannot `OpenProcess` an elevated
        // High-IL same-user peer; read `CreateTime` from the kernel table.
        Err(error) if foreign(&error) => return birth_from_system_info(pid),
        Err(error) => return Err(error),
    };
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: a live handle and four writable FILETIMEs.
    check(unsafe {
        GetProcessTimes(process.0, &mut created, &mut exited, &mut kernel, &mut user)
    })?;
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

/// One process in a snapshot of all of them.
pub struct Entry {
    pub pid: u32,
    pub parent: u32,
    /// The image file name, `codex.exe`.
    pub name: String,
}

/// Every process the kernel lists, at one instant.
pub fn processes() -> io::Result<Vec<Entry>> {
    // SAFETY: no memory arguments.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = Owned(snapshot);
    // SAFETY: PROCESSENTRY32W is plain data; dwSize is set before use.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut out = Vec::new();
    // SAFETY: a live snapshot and an entry with dwSize set.
    let mut more = unsafe { Process32FirstW(snapshot.0, &mut entry) } != 0;
    while more {
        let len = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        out.push(Entry {
            pid: entry.th32ProcessID,
            parent: entry.th32ParentProcessID,
            name: String::from_utf16_lossy(&entry.szExeFile[..len]),
        });
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot.0, &mut entry) } != 0;
    }
    Ok(out)
}

/// The full path of a process's image.
pub fn executable(pid: u32) -> io::Result<PathBuf> {
    let process = open(pid)?;
    let mut path = vec![0u16; 32_768];
    let mut len = path.len() as u32;
    // SAFETY: a live handle and a buffer of `len` u16s.
    check(unsafe {
        QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, path.as_mut_ptr(), &mut len)
    })?;
    path.truncate(len as usize);
    Ok(OsString::from_wide(&path).into())
}

/// Whether a process with this pid is running (it may belong to another
/// user: then the OS refuses to open it, which says it exists).
pub fn alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::STILL_ACTIVE;
    use windows_sys::Win32::System::Threading::GetExitCodeProcess;
    if pid == 0 {
        return false;
    }
    match open(pid) {
        Ok(process) => {
            let mut code = 0u32;
            // SAFETY: a live handle and a writable u32.
            unsafe { GetExitCodeProcess(process.0, &mut code) != 0 && code == STILL_ACTIVE as u32 }
        }
        Err(error) => foreign(&error),
    }
}

/// The parent this process was started by, as the kernel recorded it.
pub fn parent_id() -> u32 {
    let me = std::process::id();
    processes()
        .ok()
        .and_then(|list| list.into_iter().find(|entry| entry.pid == me))
        .map_or(0, |entry| entry.parent)
}

/// The owner of a file or directory.
pub fn file_owner(path: &Path) -> io::Result<Sid> {
    use windows_sys::Win32::Security::Authorization::GetNamedSecurityInfoW;
    use windows_sys::Win32::Security::{GetLengthSid, OWNER_SECURITY_INFORMATION};
    let path = wide_path(path);
    let mut owner: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: a NUL-terminated path; the OS allocates the descriptor that
    // `owner` points into, freed below.
    let status = unsafe {
        GetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    // SAFETY: `owner` is a valid SID inside `descriptor`.
    let len = unsafe { GetLengthSid(owner) } as usize;
    // SAFETY: `len` bytes of the SID are readable.
    let sid = Sid(unsafe { std::slice::from_raw_parts(owner.cast::<u8>(), len) }.to_vec());
    // SAFETY: allocated by GetNamedSecurityInfoW.
    unsafe { LocalFree(descriptor) };
    Ok(sid)
}

/// Whether `path`'s DACL lets nobody but this user in: every ACE that
/// allows access names this user's SID. A missing (null) DACL admits
/// everyone.
pub fn admits_only_me(path: &Path) -> io::Result<bool> {
    use windows_sys::Win32::Security::Authorization::GetNamedSecurityInfoW;
    use windows_sys::Win32::Security::{ACCESS_ALLOWED_ACE, ACE_HEADER, GetAce};
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    let me = current_user()?;
    let wide = wide_path(path);
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: a NUL-terminated path; the OS allocates the descriptor that
    // `dacl` points into, freed below.
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let mut only_me = !dacl.is_null();
    if only_me {
        // SAFETY: a valid ACL inside `descriptor`.
        let count = unsafe { (*dacl).AceCount };
        for index in 0..u32::from(count) {
            let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
            // SAFETY: `index` is below the ACL's count.
            if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
                only_me = false;
                break;
            }
            // SAFETY: every ACE starts with a header.
            let header = unsafe { &*ace.cast::<ACE_HEADER>() };
            if header.AceType != ACCESS_ALLOWED_ACE_TYPE {
                // A deny ACE takes access away; any other allowing kind
                // (object, callback) is not expected here: refuse it.
                if header.AceType == 1 {
                    continue;
                }
                only_me = false;
                break;
            }
            // SAFETY: an ACCESS_ALLOWED_ACE, whose SID starts at SidStart.
            let sid =
                unsafe { (&raw const (*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast::<u8>() };
            // SAFETY: byte 1 of a SID counts its sub-authorities.
            let len = 8 + 4 * usize::from(unsafe { *sid.add(1) });
            // SAFETY: the SID lies within the ACE.
            let sid = Sid(unsafe { std::slice::from_raw_parts(sid, len) }.to_vec());
            if sid != me {
                only_me = false;
                break;
            }
        }
    }
    // SAFETY: allocated by GetNamedSecurityInfoW.
    unsafe { LocalFree(descriptor) };
    Ok(only_me)
}

#[repr(C)]
struct TimeOfDay {
    boot_time: i64,
    current_time: i64,
    time_zone_bias: i64,
    time_zone_id: u32,
    reserved: u32,
    boot_time_bias: u64,
    sleep_time_bias: u64,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(
        class: u32,
        information: *mut core::ffi::c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
}

/// This boot, as the kernel's boot time (100 ns since 1601). It is fixed
/// for the life of the boot, unlike a boot time derived from uptime.
pub fn boot_id() -> io::Result<String> {
    const SYSTEM_TIME_OF_DAY_INFORMATION: u32 = 3;
    // SAFETY: plain data, fully written by the call on success.
    let mut info: TimeOfDay = unsafe { std::mem::zeroed() };
    let mut returned = 0;
    // SAFETY: the buffer is the documented layout for this class.
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_TIME_OF_DAY_INFORMATION,
            (&raw mut info).cast(),
            std::mem::size_of::<TimeOfDay>() as u32,
            &mut returned,
        )
    };
    if status != 0 || info.boot_time == 0 {
        return Err(io::Error::other(format!(
            "the boot time is unavailable (NTSTATUS {status:#x})"
        )));
    }
    Ok(format!("windows-boot-{}", info.boot_time))
}

#[repr(C)]
#[allow(dead_code)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

#[repr(C)]
#[allow(dead_code)]
struct SystemProcessInfo {
    next_entry_offset: u32,
    number_of_threads: u32,
    working_set_private_size: i64,
    hard_fault_count: u32,
    number_of_threads_high_watermark: u32,
    cycle_time: u64,
    create_time: i64,
    user_time: i64,
    kernel_time: i64,
    image_name: UnicodeString,
    base_priority: i32,
    unique_process_id: usize,
}

fn birth_from_system_info(pid: u32) -> io::Result<u64> {
    const SYSTEM_PROCESS_INFORMATION: u32 = 5;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
    if pid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "process id 0 has no birth time",
        ));
    }
    let mut bytes = 128 * 1024_usize;
    let mut returned = 0u32;
    let buffer = loop {
        let mut buffer = vec![0u64; bytes.div_ceil(std::mem::size_of::<u64>())];
        let buf_len = u32::try_from(buffer.len() * std::mem::size_of::<u64>())
            .map_err(|_| io::Error::other("system process buffer overflow"))?;
        // SAFETY: `buffer` is 8-byte aligned and `buf_len` bytes long.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESS_INFORMATION,
                buffer.as_mut_ptr().cast(),
                buf_len,
                &mut returned,
            )
        };
        if status == 0 {
            break buffer;
        }
        if status == STATUS_INFO_LENGTH_MISMATCH && bytes < 64 * 1024 * 1024 {
            let needed = (returned as usize).saturating_add(64 * 1024);
            bytes = needed.max(bytes.saturating_mul(2));
            continue;
        }
        return Err(io::Error::other(format!(
            "system process table is unavailable (NTSTATUS {status:#x})"
        )));
    };
    let raw = buffer.as_ptr().cast::<u8>();
    let cap = buffer.len() * std::mem::size_of::<u64>();
    let valid_len = if returned == 0 {
        cap
    } else {
        (returned as usize).min(cap)
    };
    let mut offset = 0usize;
    while offset + std::mem::size_of::<SystemProcessInfo>() <= valid_len {
        // SAFETY: `offset + size_of::<SystemProcessInfo>() <= valid_len` bounds
        // the read within `buffer`.
        let entry =
            unsafe { std::ptr::read_unaligned(raw.add(offset).cast::<SystemProcessInfo>()) };
        if entry.unique_process_id == pid as usize {
            return u64::try_from(entry.create_time)
                .ok()
                .filter(|&t| t > 0)
                .ok_or_else(|| io::Error::other("process creation time is unavailable"));
        }
        if entry.next_entry_offset == 0 {
            break;
        }
        let Some(next) = offset.checked_add(entry.next_entry_offset as usize) else {
            break;
        };
        offset = next;
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("process {pid} not found in system process table"),
    ))
}

const JOB_OBJECT_ASSIGN_PROCESS: u32 = 0x0001;
const JOB_OBJECT_SET_ATTRIBUTES: u32 = 0x0002;
const JOB_OBJECT_QUERY: u32 = 0x0004;
const JOB_OBJECT_TERMINATE: u32 = 0x0008;

fn configure_job(handle: HANDLE, kill_on_close: bool) -> io::Result<()> {
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // Leave JOB_OBJECT_LIMIT_BREAKAWAY_OK and JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK
    // unset so child processes cannot break out of containment.
    info.BasicLimitInformation.LimitFlags = if kill_on_close {
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    } else {
        0
    };
    // SAFETY: `handle` is a valid Job Object handle and `info` is the exact
    // layout for `JobObjectExtendedLimitInformation`.
    check(unsafe {
        SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    })
}

/// A Windows Job Object kernel handle, closed on drop.
///
/// Breakaway is disabled on creation so child processes cannot escape the job
/// with `CREATE_BREAKAWAY_FROM_JOB`. Phase C (`host/conpty.rs`) uses this to
/// contain spawned ConPTY and Codex processes.
pub struct JobObject(HANDLE);

// SAFETY: A Win32 Job Object handle is thread-safe across assign, query,
// terminate, and close calls.
unsafe impl Send for JobObject {}
// SAFETY: A Win32 Job Object handle is thread-safe across assign, query,
// terminate, and close calls.
unsafe impl Sync for JobObject {}

impl Drop for JobObject {
    fn drop(&mut self) {
        // SAFETY: `self.0` was returned open by CreateJobObjectW or OpenJobObjectW.
        unsafe { CloseHandle(self.0) };
    }
}

impl JobObject {
    /// Create an anonymous Job Object with breakaway disabled.
    ///
    /// When `kill_on_close` is `true`, `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` is
    /// set so all assigned processes terminate when the last handle closes.
    pub fn create(kill_on_close: bool) -> io::Result<Self> {
        // SAFETY: null security attributes and null name create a private job.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Self(handle);
        configure_job(job.0, kill_on_close)?;
        Ok(job)
    }

    /// Create (or open) a named Job Object protected by `security` with
    /// breakaway disabled.
    pub fn create_named(name: &str, security: &OwnerOnly, kill_on_close: bool) -> io::Result<Self> {
        let name = wide(name);
        let attrs = security.attributes();
        // SAFETY: `attrs` points into `security` which outlives this call, and
        // `name` is NUL-terminated UTF-16.
        let handle = unsafe { CreateJobObjectW(&raw const attrs, name.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Self(handle);
        configure_job(job.0, kill_on_close)?;
        Ok(job)
    }

    /// Open an existing named Job Object for `IsProcessInJob` membership queries.
    pub fn open_query(name: &str) -> io::Result<Self> {
        let name = wide(name);
        // SAFETY: `name` is NUL-terminated UTF-16.
        let handle = unsafe { OpenJobObjectW(JOB_OBJECT_QUERY, 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    /// Open an existing named Job Object with assign, query, and terminate rights.
    pub fn open(name: &str) -> io::Result<Self> {
        let name = wide(name);
        let access = JOB_OBJECT_ASSIGN_PROCESS
            | JOB_OBJECT_SET_ATTRIBUTES
            | JOB_OBJECT_QUERY
            | JOB_OBJECT_TERMINATE;
        // SAFETY: `name` is NUL-terminated UTF-16.
        let handle = unsafe { OpenJobObjectW(access, 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    /// Assign an already-open process handle (`PROCESS_SET_QUOTA | PROCESS_TERMINATE`)
    /// to this Job Object. Intended for `CREATE_SUSPENDED` processes before
    /// `ResumeThread`.
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn assign_process_handle(&self, process: RawHandle) -> io::Result<()> {
        // SAFETY: `self.0` is a valid Job Object handle and `process` is a valid
        // process handle supplied by the caller.
        check(unsafe { AssignProcessToJobObject(self.0, process) })
    }

    /// Assign a running process by PID to this Job Object.
    pub fn assign_pid(&self, pid: u32) -> io::Result<()> {
        // SAFETY: OpenProcess has no memory arguments.
        let handle = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = Owned(handle);
        self.assign_process_handle(process.0)
    }

    /// The child was created suspended and cannot launch descendants until its
    /// job membership is established. Its process handle is held by the caller.
    pub fn admit_suspended(&self, pid: u32) -> io::Result<()> {
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        };
        use windows_sys::Win32::System::Threading::{
            GetProcessIdOfThread, OpenThread, ResumeThread, THREAD_QUERY_LIMITED_INFORMATION,
            THREAD_SUSPEND_RESUME,
        };
        self.assign_pid(pid)?;
        // SAFETY: the snapshot call takes only scalar arguments.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = Owned(snapshot);
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        // SAFETY: the handle is live and the sized entry is writable.
        let mut more = unsafe { Thread32First(snapshot.0, &mut entry) } != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: the thread handle is checked and held while verifying its owner.
                let thread = unsafe {
                    OpenThread(
                        THREAD_QUERY_LIMITED_INFORMATION | THREAD_SUSPEND_RESUME,
                        0,
                        entry.th32ThreadID,
                    )
                };
                if thread.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let thread = Owned(thread);
                // SAFETY: both calls use the live thread handle and its granted rights.
                if unsafe { GetProcessIdOfThread(thread.0) } == pid {
                    if unsafe { ResumeThread(thread.0) } == u32::MAX {
                        return Err(io::Error::last_os_error());
                    }
                    return Ok(());
                }
            }
            // SAFETY: same live snapshot and writable entry.
            more = unsafe { Thread32Next(snapshot.0, &mut entry) } != 0;
        }
        Err(io::Error::other(
            "the suspended ACP process has no initial thread",
        ))
    }

    /// Check whether an open process handle (`PROCESS_QUERY_LIMITED_INFORMATION`)
    /// belongs to this Job Object (including via nested jobs).
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn contains_process_handle(&self, process: RawHandle) -> io::Result<bool> {
        let mut inside: i32 = 0;
        // SAFETY: `self.0` is a valid Job Object handle, `process` is a live
        // process handle, and `inside` is writable.
        check(unsafe { IsProcessInJob(process, self.0, &mut inside) })?;
        Ok(inside != 0)
    }

    /// Check whether `pid` belongs to this Job Object.
    #[allow(dead_code)]
    pub fn contains_pid(&self, pid: u32) -> io::Result<bool> {
        let process = match open(pid) {
            Ok(process) => process,
            // A process the daemon cannot open (High IL / SYSTEM) cannot be
            // inside the daemon's Medium-IL hosted Job Objects.
            Err(error) if foreign(&error) => return Ok(false),
            Err(error) => return Err(error),
        };
        self.contains_process_handle(process.0)
    }

    /// Return the current `JOBOBJECT_BASIC_LIMIT_INFORMATION::LimitFlags`.
    #[allow(dead_code)]
    pub fn limit_flags(&self) -> io::Result<u32> {
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        let mut returned = 0u32;
        // SAFETY: `self.0` is a valid Job Object handle and `info` matches
        // `JobObjectExtendedLimitInformation`.
        check(unsafe {
            QueryInformationJobObject(
                self.0,
                JobObjectExtendedLimitInformation,
                (&raw mut info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                &mut returned,
            )
        })?;
        Ok(info.BasicLimitInformation.LimitFlags)
    }

    /// Terminate every process inside this Job Object with `exit_code`.
    pub fn terminate(&self, exit_code: u32) -> io::Result<()> {
        // SAFETY: `self.0` is a valid Job Object handle.
        check(unsafe { TerminateJobObject(self.0, exit_code) })
    }

    /// Borrow the underlying raw Win32 handle.
    #[allow(dead_code)]
    pub fn raw_handle(&self) -> RawHandle {
        self.0
    }
}

/// Check whether `pid` is contained in any of `jobs`, opening `pid` once.
pub fn any_job_contains_pid<'a>(
    jobs: impl IntoIterator<Item = &'a JobObject>,
    pid: u32,
) -> io::Result<bool> {
    let mut jobs = jobs.into_iter().peekable();
    if jobs.peek().is_none() {
        return Ok(false);
    }
    let process = match open(pid) {
        Ok(process) => process,
        // A higher-IL/foreign process cannot belong to `senated`'s own
        // Medium-IL hosted Job Objects.
        Err(error) if foreign(&error) => return Ok(false),
        Err(error) => return Err(error),
    };
    for job in jobs {
        if job.contains_process_handle(process.0)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Terminates process `pid` with `exit_code`. Returns `Ok(())` if the process
/// has already exited.
pub fn terminate_pid(pid: u32, exit_code: u32) -> io::Result<()> {
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        // ERROR_INVALID_PARAMETER (87): process already exited on Windows.
        if error.raw_os_error() == Some(87) {
            return Ok(());
        }
        return Err(error);
    }
    let handle = Owned(handle);
    let ok =
        unsafe { windows_sys::Win32::System::Threading::TerminateProcess(handle.0, exit_code) };
    if ok == 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::PermissionDenied && alive(pid) {
            return Err(error);
        }
        if !alive(pid) {
            return Ok(());
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_described_by_the_kernel() -> io::Result<()> {
        let me = std::process::id();
        let user = current_user()?;
        assert_eq!(process_user(me)?, user);
        assert!(user.string()?.starts_with("S-1-"));
        let list = processes()?;
        let entry = list.iter().find(|entry| entry.pid == me).expect("listed");
        assert!(entry.name.to_ascii_lowercase().ends_with(".exe"));
        assert_eq!(birth(me)?, birth(me)?);
        assert!(birth(entry.parent)? < birth(me)?);
        assert_eq!(executable(me)?, std::env::current_exe()?);
        assert_eq!(boot_id()?, boot_id()?);
        Ok(())
    }

    #[test]
    fn system_info_birth_matches_open_process_birth() -> io::Result<()> {
        let me = std::process::id();
        assert_eq!(birth_from_system_info(me)?, birth(me)?);
        assert!(birth_from_system_info(0).is_err());
        Ok(())
    }

    #[test]
    fn the_system_account_is_not_the_person() -> io::Result<()> {
        // A process another account runs is either unreadable or not ours.
        let system = processes()?
            .into_iter()
            .find(|entry| entry.name.eq_ignore_ascii_case("lsass.exe"))
            .expect("lsass runs");
        match process_user(system.pid) {
            Ok(sid) => assert_ne!(sid, current_user()?),
            Err(error) => assert!(foreign(&error), "{error}"),
        }
        Ok(())
    }

    #[test]
    fn an_owner_only_directory_admits_only_its_owner() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        std::fs::create_dir(&home)?;
        assert!(
            !admits_only_me(&home)?,
            "a temp dir inherits the profile's ACL"
        );
        OwnerOnly::current()?.apply(&home)?;
        assert!(admits_only_me(&home)?);
        std::fs::write(home.join("token"), "x")?;
        assert!(admits_only_me(&home.join("token"))?, "inherited");
        assert_eq!(std::fs::read_to_string(home.join("token"))?, "x");
        Ok(())
    }

    #[test]
    fn job_object_contains_child_and_grandchild_and_disables_breakaway() -> io::Result<()> {
        use windows_sys::Win32::System::JobObjects::{
            JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
        };

        let job = JobObject::create(false)?;
        let flags = job.limit_flags()?;
        assert_eq!(flags & JOB_OBJECT_LIMIT_BREAKAWAY_OK, 0);
        assert_eq!(flags & JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, 0);
        assert_eq!(flags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, 0);
        assert!(!job.contains_pid(std::process::id())?);

        let mut child = std::process::Command::new("cmd")
            .args([
                "/c",
                "ping -n 2 127.0.0.1 >nul && ping -n 10 127.0.0.1 >nul",
            ])
            .spawn()?;
        job.assign_pid(child.id())?;
        assert!(job.contains_pid(child.id())?);

        // Wait for the second ping (born after assign_pid) to appear as a grandchild.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut grandchild_pid = None;
        while std::time::Instant::now() < deadline {
            if let Some(entry) = processes()?.into_iter().find(|entry| {
                entry.parent == child.id() && entry.name.eq_ignore_ascii_case("ping.exe")
            }) && job.contains_pid(entry.pid)?
            {
                grandchild_pid = Some(entry.pid);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let grandchild_pid = grandchild_pid.expect("grandchild process observed inside job");
        assert!(any_job_contains_pid([&job], grandchild_pid)?);

        job.terminate(1)?;
        let _ = child.wait()?;
        Ok(())
    }

    #[test]
    fn job_object_with_kill_on_close_terminates_children_on_drop() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let job_name = format!(
            "Local\\senate-test-job-{}-{}",
            std::process::id(),
            dir.path()
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("x")
        );
        let job = JobObject::create_named(&job_name, &OwnerOnly::current()?, true)?;
        assert_ne!(job.limit_flags()? & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, 0);
        let observer = JobObject::open_query(&job_name)?;

        let mut child = std::process::Command::new("cmd")
            .args(["/c", "ping -n 15 127.0.0.1 >nul"])
            .spawn()?;
        job.assign_pid(child.id())?;
        assert!(observer.contains_pid(child.id())?);

        drop(observer);
        drop(job);
        let status = child.wait()?;
        assert!(!status.success() || !alive(child.id()));
        Ok(())
    }
}

/// `path` without Windows' verbatim prefix: `\\?\C:\x` is `C:\x`, and
/// `\\?\UNC\server\share\x` is `\\server\share\x`. `canonicalize`
/// returns the verbatim form, which no shell and no coding agent writes:
/// a hook command or a config path compared against Codex's own carries
/// the plain one. Anything else is returned as it is.
pub fn without_verbatim(path: &Path) -> PathBuf {
    {
        use std::path::{Component, Prefix};
        let mut parts = path.components();
        if let Some(Component::Prefix(prefix)) = parts.next() {
            let plain = match prefix.kind() {
                Prefix::VerbatimDisk(drive) => Some(format!("{}:", char::from(drive))),
                Prefix::VerbatimUNC(server, share) => Some(format!(
                    r"\\{}\{}",
                    server.to_string_lossy(),
                    share.to_string_lossy()
                )),
                _ => None,
            };
            if let Some(plain) = plain {
                let mut out = PathBuf::from(plain);
                out.push(std::path::MAIN_SEPARATOR_STR);
                for part in parts.filter(|part| !matches!(part, Component::RootDir)) {
                    out.push(part);
                }
                return out;
            }
        }
    }
    path.to_path_buf()
}
