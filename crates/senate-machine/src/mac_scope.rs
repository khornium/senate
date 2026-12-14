//! macOS person proofs bound to the request and to its Mach message sender.
#![allow(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, c_void};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::app_confirmation::{self, macos};
use crate::config::{SecurityConfig, TrustedTerminal};
use crate::kernel_process::{self, ProcessIdentity};

const TTL: Duration = Duration::from_secs(5);
const LIMIT: usize = 256;
const REFUSAL_WARNING_WINDOW: Duration = Duration::from_secs(5 * 60);
const REFUSAL_WARNING_LIMIT: usize = 1024;

/// Who a refusal warning is about. An agent app sends many short-lived
/// processes, each refused for the same reason: they are one origin, by the
/// resource coalition they share, else the process macOS holds responsible
/// for them, else (neither readable) their own PID.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum RefusalOrigin {
    Coalition(u64),
    Responsible(u32),
    Process(u32),
}

impl RefusalOrigin {
    fn of(pid: u32, version: u32) -> Self {
        i32::try_from(pid)
            .ok()
            .and_then(|pid| coalition(pid, Some(version)).ok())
            .map(Self::Coalition)
            .or_else(|| responsible_for(pid).map(Self::Responsible))
            .unwrap_or(Self::Process(pid))
    }
}

#[derive(Default)]
struct RefusalWarnings {
    until: HashMap<(RefusalOrigin, &'static str), Instant>,
    next_expiry: Option<Instant>,
}

impl RefusalWarnings {
    fn should_log(&mut self, origin: RefusalOrigin, reason: &'static str, now: Instant) -> bool {
        let key = (origin, reason);
        if self.until.get(&key).is_some_and(|until| now < *until) {
            return false;
        }
        if self.until.len() == REFUSAL_WARNING_LIMIT {
            if self.next_expiry.is_some_and(|expiry| now >= expiry) {
                self.until.retain(|_, until| now < *until);
                self.next_expiry = self.until.values().copied().min();
            }
            // Keep existing windows intact even if more callers arrive.
            if self.until.len() == REFUSAL_WARNING_LIMIT {
                return false;
            }
        }
        let until = now + REFUSAL_WARNING_WINDOW;
        self.until.insert(key, until);
        self.next_expiry = Some(self.next_expiry.map_or(until, |next| next.min(until)));
        true
    }
}

#[derive(Default)]
pub(crate) struct Scope {
    slots: macos::VerificationSlots,
    home: PathBuf,
    hosted: HashSet<u64>,
    allow_any_terminal: bool,
    trusted_terminals: Vec<TrustedTerminal>,
    receipts: Mutex<HashMap<String, Receipt>>,
    refusal_warnings: Mutex<RefusalWarnings>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ProofKind {
    #[default]
    Operator,
    Session,
    App,
    RemoteOperator,
}

struct Receipt {
    request: [u8; 32],
    sender: ProcessIdentity,
    kind: ProofKind,
    app_audit: Option<[u32; 8]>,
    expires: Instant,
}

#[derive(Serialize, Deserialize)]
struct Claim {
    #[serde(default)]
    kind: ProofKind,
    request: [u8; 32],
}

pub(crate) fn service(home: &Path) -> String {
    format!("{}.scope", app_confirmation::service_name(home))
}

unsafe extern "C" {
    fn responsibility_get_pid_responsible_for_pid(pid: i32) -> i32;
    fn __proc_info_extended_id(
        call: i32,
        pid: i32,
        flavor: u32,
        flags: u32,
        extended_id: u64,
        arg: u64,
        buffer: usize,
        size: i32,
    ) -> i32;
}

/// Why the daemon issued no proof. Sent back to the requesting process (the
/// same user) and logged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub(crate) enum Refusal {
    /// The claim was not a proof request this daemon understands.
    BadClaim,
    /// The message came from another user or from launchd.
    WrongUser,
    /// The kernel could not describe the requesting process or its parents.
    ProcessUnreadable {
        detail: String,
    },
    CoalitionUnreadable,
    /// The requester runs inside a Senate-hosted agent's coalition.
    HostedAgent,
    /// No known terminal app, SSH login or pinned app stands behind it.
    NoTrustedOrigin {
        detail: String,
    },
    /// Only the pinned Senate app may ask for an app proof.
    NotTheApp,
    /// A process changed while it was being checked.
    ProcessChanged,
    Busy,
}

impl Refusal {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::BadClaim => "bad_claim",
            Self::WrongUser => "wrong_user",
            Self::ProcessUnreadable { .. } => "process_unreadable",
            Self::CoalitionUnreadable => "coalition_unreadable",
            Self::HostedAgent => "hosted_agent",
            Self::NoTrustedOrigin { .. } => "no_trusted_origin",
            Self::NotTheApp => "not_the_app",
            Self::ProcessChanged => "process_changed",
            Self::Busy => "busy",
        }
    }
}

/// The daemon's reply: a ticket as a bare string (what 0.13.0 clients
/// decode), or why there is none.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Answer {
    Ticket(String),
    Refused { refused: Refusal },
}

const TERMINALS: &std::ffi::CStr = c"(\
(anchor apple generic and (identifier \"ai.elata.senate.macos\" or identifier \"dev.senate.app\") and certificate leaf[subject.OU] = \"C9389K29F8\") or \
(anchor apple and identifier \"com.apple.Terminal\") or \
(anchor apple generic and identifier \"com.mitchellh.ghostty\" and certificate leaf[subject.OU] = \"24VZTF6M5V\") or \
(anchor apple generic and identifier \"com.googlecode.iterm2\" and certificate leaf[subject.OU] = \"H7V7XYVQ7D\") or \
(anchor apple generic and identifier \"dev.warp.Warp-Stable\" and certificate leaf[subject.OU] = \"2BBY89MBSN\") or \
(anchor apple generic and identifier \"com.microsoft.VSCode\" and certificate leaf[subject.OU] = \"UBF8T346G9\") or \
(anchor apple generic and identifier \"com.todesktop.230313mzl4w4u92\" and certificate leaf[subject.OU] = \"VDXQ22DGB9\") or \
(anchor apple generic and identifier \"dev.zed.Zed\" and certificate leaf[subject.OU] = \"MQ55VZLNZQ\") or \
(anchor apple generic and certificate leaf[subject.OU] = \"2ZEFAR8TH3\" and (\
identifier \"com.jetbrains.goland\" or \
identifier \"com.jetbrains.intellij\" or \
identifier \"com.jetbrains.intellij.ce\" or \
identifier \"com.jetbrains.pycharm\" or \
identifier \"com.jetbrains.pycharm.ce\" or \
identifier \"com.jetbrains.WebStorm\" or \
identifier \"com.jetbrains.rustrover\" or \
identifier \"com.jetbrains.CLion\" or \
identifier \"com.jetbrains.rider\"))\
)";

fn is_safe_csreq_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

fn trusted_terminal_requirement(entry: &TrustedTerminal) -> Option<CString> {
    if !is_safe_csreq_token(&entry.identifier) {
        return None;
    }
    let team = entry.team.as_deref().filter(|t| !t.is_empty())?;
    if !is_safe_csreq_token(team) {
        return None;
    }
    CString::new(format!(
        "anchor apple generic and identifier \"{}\" and certificate leaf[subject.OU] = \"{}\"",
        entry.identifier, team
    ))
    .ok()
}

/// Signing identifiers of apps that run AI agents and the commands those
/// agents choose (ChatGPT and its Codex, Claude for desktop). What runs
/// under them is an agent's, never the person's at a terminal: they are
/// never suggested for, nor honoured in, `[security] trusted_terminals`.
const AGENT_APPS: [&str; 4] = [
    "com.openai.codex",
    "com.openai.chat",
    "com.anthropic.claudefordesktop",
    "com.anthropic.claude",
];

fn is_agent_app(identifier: &str) -> bool {
    AGENT_APPS.contains(&identifier)
}

fn matches_trusted_terminal(pid: u32, trusted: &[TrustedTerminal]) -> bool {
    if trusted.is_empty() {
        return false;
    }
    let (signing_id, _) = macos::signing_of(pid);
    if is_agent_app(&signing_id) {
        return false;
    }
    trusted.iter().any(|entry| {
        if !is_safe_csreq_token(&entry.identifier) || is_agent_app(&entry.identifier) {
            return false;
        }
        if entry.team.as_deref().is_some_and(|t| !t.is_empty()) {
            trusted_terminal_requirement(entry)
                .is_some_and(|req| macos::guest_hash(None, pid, &req).is_some())
        } else {
            !signing_id.is_empty() && signing_id == entry.identifier
        }
    })
}

/// Why the app responsible for a shell (`app`, as [`describe`] tells it,
/// signed as `identifier` by `team`) is no trusted origin, and what the
/// person can do. An agent app ([`AGENT_APPS`]) is not offered for
/// `trusted_terminals`: that would let its agents act as the person.
fn untrusted_origin(app: &str, identifier: &str, team: &str) -> String {
    if is_agent_app(identifier) {
        return format!(
            "the app responsible for this shell is {app}, an AI agent app: what runs under it is an agent's, not yours. Run this from your own terminal (Terminal, Ghostty, iTerm2, Warp, …) or the Senate app; an agent there can ask you through its Senate MCP tools"
        );
    }
    format!(
        "the app responsible for this shell is {app}, not a recognized signed terminal (Senate, Terminal, Ghostty, iTerm2, Warp, VS Code, Cursor, Zed, JetBrains); run from one of those, or {}",
        untrusted_terminal_hint(identifier, team),
    )
}

fn untrusted_terminal_hint(identifier: &str, team: &str) -> String {
    if is_safe_csreq_token(identifier) {
        let entry = if is_safe_csreq_token(team) {
            format!("{{ identifier = \"{identifier}\", team = \"{team}\" }}")
        } else {
            format!("{{ identifier = \"{identifier}\" }}")
        };
        format!(
            "add `trusted_terminals = [{entry}]` under `[security]` in senate.toml (and restart senated), or set `[security] user_presence_auth = false`"
        )
    } else {
        "set `[security] user_presence_auth = false` in senate.toml (and restart senated)"
            .to_owned()
    }
}

fn is_sshd(pid: u32) -> bool {
    kernel_process::executable(pid).is_ok_and(|path| {
        matches!(
            path.to_str(),
            Some("/usr/sbin/sshd" | "/usr/libexec/sshd-session")
        )
    })
}

/// Whether an SSH login stands behind `pid`: sshd among its own ancestors,
/// as the first process above them (a root sshd ends the user's readable
/// chain), or as the process macOS holds responsible for it. `None` when
/// the chain cannot be read.
pub(crate) fn behind_ssh(pid: u32) -> Option<bool> {
    let ancestry = kernel_process::ancestors(pid, 64).ok()?;
    Some(ssh_in(pid, &ancestry, responsible_for(pid)))
}

fn ssh_in(pid: u32, ancestry: &[ProcessIdentity], responsible: Option<u32>) -> bool {
    let top = ancestry.last().map_or(pid, |process| process.pid);
    let above = kernel_process::inspect(top)
        .ok()
        .map(|process| process.parent_pid)
        .filter(|parent| *parent > 1);
    ancestry
        .iter()
        .map(|process| process.pid)
        .chain(above)
        .chain(responsible)
        .any(is_sshd)
}

fn responsible_for(pid: u32) -> Option<u32> {
    let pid = i32::try_from(pid).ok()?;
    // A plain query of the kernel's responsibility record for a PID.
    u32::try_from(unsafe { responsibility_get_pid_responsible_for_pid(pid) })
        .ok()
        .filter(|pid| *pid > 0)
}

/// What a person reads about a process: its path, signing identifier and
/// team, as far as they can be read.
fn describe(pid: u32) -> String {
    let path = kernel_process::executable(pid).map_or_else(
        |_| "an unreadable executable".to_owned(),
        |path| path.display().to_string(),
    );
    let (identifier, team) = macos::signing_of(pid);
    let or_none = |text: String| {
        if text.is_empty() {
            "none".to_owned()
        } else {
            text
        }
    };
    format!(
        "{path} (pid {pid}, identifier {}, team {})",
        or_none(identifier),
        or_none(team)
    )
}

fn trusted_origin(
    pid: u32,
    allow_any_terminal: bool,
    trusted_terminals: &[TrustedTerminal],
) -> Result<ProofKind, Refusal> {
    let ancestry =
        kernel_process::ancestors(pid, 64).map_err(|error| Refusal::ProcessUnreadable {
            detail: format!("the requesting process's parents could not be read: {error}"),
        })?;
    let responsible = responsible_for(pid);
    if ssh_in(pid, &ancestry, responsible) {
        return Ok(ProofKind::RemoteOperator);
    }
    if allow_any_terminal {
        return Ok(ProofKind::Operator);
    }
    let responsible = responsible.ok_or_else(|| Refusal::NoTrustedOrigin {
        detail: format!("macOS names no process responsible for pid {pid}"),
    })?;
    let owner = kernel_process::inspect(responsible)
        .map_err(|error| Refusal::NoTrustedOrigin {
            detail: format!(
                "the process macOS holds responsible for this shell (pid {responsible}) is gone or unreadable ({error}); \
                 a tmux or screen server can outlive the terminal app that started it — start a new one from your terminal"
            ),
        })?
        .identity;
    let trusted = macos::guest_hash(None, responsible, TERMINALS).is_some()
        || macos::signed_app(responsible)
        || matches_trusted_terminal(responsible, trusted_terminals);
    if !trusted {
        let (identifier, team) = macos::signing_of(responsible);
        return Err(Refusal::NoTrustedOrigin {
            detail: untrusted_origin(&describe(responsible), &identifier, &team),
        });
    }
    if kernel_process::inspect(responsible)
        .ok()
        .map(|process| process.identity)
        != Some(owner)
    {
        return Err(Refusal::ProcessChanged);
    }
    Ok(ProofKind::Operator)
}

fn coalition(pid: i32, version: Option<u32>) -> std::io::Result<u64> {
    // XNU's PROC_PIDCOALITIONINFO has two IDs and three reserved words.
    let mut ids = [0_u64; 5];
    let size = std::mem::size_of_val(&ids) as i32;
    // The ABI takes a writable buffer of exactly this size. Comparing the
    // audit token's pidversion inside XNU makes PID lookup and validation atomic.
    let read = unsafe {
        match version {
            Some(version) => __proc_info_extended_id(
                2,
                pid,
                20,
                1,
                (version as i32) as u64,
                0,
                ids.as_mut_ptr() as usize,
                size,
            ),
            None => libc::proc_pidinfo(pid, 20, 0, ids.as_mut_ptr().cast(), size),
        }
    };
    if read != size || ids[0] <= 1 {
        return Err(std::io::Error::other("resource coalition unavailable"));
    }
    Ok(ids[0])
}

/// Whether the sender of `audit` runs in a hosted session's resource
/// coalition: this daemon's own, or one this boot's scope recorded. Fails
/// closed: an unreadable coalition or record counts as hosted. A
/// `self-built` app has no CDHash pin, so this keeps agents in hosted
/// sessions from passing as it.
pub(crate) fn hosted_peer(home: &Path, audit: &[u32; 8]) -> bool {
    let Ok(pid) = i32::try_from(audit[5]) else {
        return true;
    };
    let Ok(peer) = coalition(pid, Some(audit[7])) else {
        return true;
    };
    let own = i32::try_from(std::process::id())
        .ok()
        .and_then(|pid| coalition(pid, None).ok());
    if own.is_none_or(|own| own == peer) {
        return true;
    }
    let Ok(bytes) = std::fs::read(home.join("host-coalitions.json")) else {
        return true;
    };
    let Ok((boot, hosted)) = serde_json::from_slice::<(String, HashSet<u64>)>(&bytes) else {
        return true;
    };
    boot_id().map_or(true, |current| current != boot) || hosted.contains(&peer)
}

/// Whether this process runs in a hosted session's resource coalition, as
/// this boot's record under `home` names them: the daemon refuses a person
/// proof asked for from here ([`Refusal::HostedAgent`]). `false` when that
/// cannot be told; nothing is granted on it, the daemon still decides.
pub(crate) fn hosted_here(home: &Path) -> bool {
    i32::try_from(std::process::id())
        .ok()
        .and_then(|pid| coalition(pid, None).ok())
        .is_some_and(|own| recorded_hosted(home, own))
}

fn recorded_hosted(home: &Path, coalition: u64) -> bool {
    std::fs::read(home.join("host-coalitions.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<(String, HashSet<u64>)>(&bytes).ok())
        .is_some_and(|(boot, hosted)| {
            hosted.contains(&coalition) && boot_id().is_ok_and(|current| current == boot)
        })
}

pub(crate) fn boot_id() -> std::io::Result<String> {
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
    let text = CStr::from_bytes_until_nul(bytes.get(..len).unwrap_or_default())
        .ok()
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| std::io::Error::other("invalid kernel boot identity"))?;
    Ok(text.to_owned())
}

impl Scope {
    pub(crate) fn contains_process(&self, pid: u32) -> bool {
        i32::try_from(pid)
            .ok()
            .and_then(|pid| coalition(pid, None).ok())
            .is_some_and(|scope| self.hosted.contains(&scope))
    }

    /// A launchd job has a separate kernel resource coalition. The managed
    /// profile uses that coalition for its direct host processes.
    pub(crate) fn start(
        home: &Path,
        security: &SecurityConfig,
    ) -> anyhow::Result<(Arc<Self>, macos::Listener)> {
        use std::io::Write;
        anyhow::ensure!(
            std::os::unix::process::parent_id() == 1,
            "the daemon must run as a launchd job"
        );
        let boot = boot_id()?;
        let path = home.join("host-coalitions.json");
        let mut hosted = match std::fs::read(&path) {
            Ok(bytes) => {
                let (prior_boot, prior): (String, HashSet<u64>) = serde_json::from_slice(&bytes)?;
                if prior_boot == boot {
                    prior
                } else {
                    HashSet::new()
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashSet::new(),
            Err(error) => return Err(error.into()),
        };
        hosted.insert(coalition(i32::try_from(std::process::id())?, None)?);
        let mut pending = tempfile::NamedTempFile::new_in(home)?;
        serde_json::to_writer(&mut pending, &(boot, &hosted))?;
        pending.flush()?;
        pending.as_file().sync_all()?;
        pending.persist(&path).map_err(|error| error.error)?;

        let name = CString::new(service(home))?;
        let scope = Arc::new(Self {
            home: home.to_owned(),
            hosted,
            allow_any_terminal: !security.user_presence_auth_enabled(),
            trusted_terminals: security.trusted_terminals.clone(),
            slots: macos::VerificationSlots::default(),
            receipts: Mutex::default(),
            refusal_warnings: Mutex::default(),
        });
        // The listener takes ownership of the boxed Arc. Any same-user process
        // may ask for proof; the kernel audit token determines eligibility.
        let listener = unsafe {
            macos::senate_xpc_listen(
                name.as_ptr(),
                std::ptr::null(),
                Box::into_raw(Box::new(scope.clone())).cast(),
                drop_scope,
                handle,
            )
        };
        let listener = NonNull::new(listener)
            .ok_or_else(|| anyhow::anyhow!("cannot open the person scope service"))?;
        tracing::debug!(service = %service(home), "registered macOS scope listener");
        Ok((scope, macos::Listener(listener)))
    }

    fn issue(
        &self,
        token: [u32; 8],
        request: [u8; 32],
        kind: ProofKind,
    ) -> Result<String, Refusal> {
        let _slot = self.slots.enter().ok_or(Refusal::Busy)?;
        if token[1] != rustix::process::geteuid().as_raw() {
            return Err(Refusal::WrongUser);
        }
        let pid = i32::try_from(token[5])
            .ok()
            .filter(|pid| *pid > 1)
            .ok_or(Refusal::WrongUser)?;
        let unreadable = |error: std::io::Error| Refusal::ProcessUnreadable {
            detail: format!("pid {pid}: {error}"),
        };
        let sender = kernel_process::inspect(pid.unsigned_abs())
            .map_err(unreadable)?
            .identity;
        let scope = coalition(pid, Some(token[7])).map_err(|_| Refusal::CoalitionUnreadable)?;
        if kind != ProofKind::Session && self.hosted.contains(&scope) {
            return Err(Refusal::HostedAgent);
        }
        let kind = match kind {
            ProofKind::Operator | ProofKind::App if macos::trusted_app(&self.home, &token) => {
                ProofKind::App
            }
            ProofKind::Operator => {
                trusted_origin(sender.pid, self.allow_any_terminal, &self.trusted_terminals)?
            }
            ProofKind::App | ProofKind::RemoteOperator => return Err(Refusal::NotTheApp),
            ProofKind::Session => ProofKind::Session,
        };
        if kernel_process::inspect(sender.pid)
            .map_err(unreadable)?
            .identity
            != sender
        {
            return Err(Refusal::ProcessChanged);
        }
        let app_audit = (kind == ProofKind::App).then_some(token);
        let mut receipts = self.receipts.lock().map_err(|_| Refusal::Busy)?;
        let now = Instant::now();
        receipts.retain(|_, proof| proof.expires > now);
        if receipts.len() >= LIMIT {
            return Err(Refusal::Busy);
        }
        let mut token = [0_u8; 32];
        getrandom::fill(&mut token).map_err(|_| Refusal::Busy)?;
        let token = hex::encode(token);
        receipts.insert(
            token.clone(),
            Receipt {
                request,
                sender,
                kind,
                app_audit,
                expires: now + TTL,
            },
        );
        tracing::debug!(pid, scope, "issued one-time person scope proof");
        Ok(token)
    }

    pub(crate) fn consume(
        &self,
        token: &str,
        request: &[u8],
    ) -> Option<(ProcessIdentity, ProofKind)> {
        let proof = self.receipts.lock().ok()?.remove(token)?;
        let digest: [u8; 32] = Sha256::digest(request).into();
        if proof.expires <= Instant::now() || proof.request != digest {
            return None;
        }
        if proof
            .app_audit
            .is_some_and(|audit| !macos::trusted_app(&self.home, &audit))
        {
            return None;
        }
        let current = kernel_process::inspect(proof.sender.pid).ok()?;
        (current.identity == proof.sender).then_some((proof.sender, proof.kind))
    }
}

extern "C" fn drop_scope(context: *mut c_void) {
    // Paired with Box::into_raw in start. The listener owns this allocation.
    drop(unsafe { Box::from_raw(context.cast::<Arc<Scope>>()) });
}

extern "C" fn handle(
    context: *mut c_void,
    bytes: *const u8,
    len: usize,
    reply: *mut c_void,
    audit: *const u32,
) {
    // XPC supplies all pointers for the duration of this synchronous callback.
    let scope = unsafe { &*context.cast::<Arc<Scope>>() };
    let bytes = unsafe { std::slice::from_raw_parts(bytes, len) };
    let audit = unsafe { *audit.cast::<[u32; 8]>() };
    tracing::debug!("received scope proof request");
    let (kind, answer) = match serde_json::from_slice::<Claim>(bytes) {
        Ok(claim) => (
            Some(claim.kind),
            scope.issue(audit, claim.request, claim.kind),
        ),
        Err(_) => (None, Err(Refusal::BadClaim)),
    };
    let answer = match answer {
        Ok(ticket) => Answer::Ticket(ticket),
        Err(refused) => {
            let pid = audit[5];
            let stage = refused.code();
            let origin = RefusalOrigin::of(pid, audit[7]);
            let should_log = scope
                .refusal_warnings
                .lock()
                .is_ok_and(|mut warnings| warnings.should_log(origin, stage, Instant::now()));
            if should_log {
                let detail = match &refused {
                    Refusal::ProcessUnreadable { detail } | Refusal::NoTrustedOrigin { detail } => {
                        detail.as_str()
                    }
                    _ => "",
                };
                tracing::warn!(pid, ?origin, ?kind, stage, detail, "refused a caller proof");
            }
            Answer::Refused { refused }
        }
    };
    if let Ok(bytes) = serde_json::to_vec(&answer) {
        unsafe { macos::senate_xpc_send_reply(reply, bytes.as_ptr(), bytes.len()) };
    }
}

/// Why a request went without a proof of its caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ProofFailure {
    /// The socket path has no parent directory to name the service by.
    NoHome,
    Call(macos::CallFailure),
    TimedOut,
    /// The daemon answered, and declined.
    Refused(Refusal),
    /// The daemon declined without a reason (0.13.0 answers `null`).
    Unexplained,
}

impl ProofFailure {
    /// One sentence for the person, naming the stage.
    pub(crate) fn sentence(&self, service: &str) -> String {
        use macos::CallFailure;
        let why = match self {
            Self::NoHome => "the daemon socket has no home directory".to_owned(),
            Self::Call(CallFailure::NoTeam) => {
                "this senate is a debug build that checks no code identity, so it cannot prove where it runs (build it with --release)"
                    .to_owned()
            }
            Self::Call(CallFailure::Lookup) => format!(
                "the daemon's proof service {service} was not found: the signed daemon is not running as the launchd service for this home"
            ),
            Self::Call(CallFailure::Requirement | CallFailure::NoPin) => {
                "the running daemon's code did not satisfy this build's signing requirement and the installed daemon pin; do not mix release and self-built senate, senated and Senate.app, and reinstall the service from your terminal"
                    .to_owned()
            }
            Self::Call(CallFailure::TimedOut) | Self::TimedOut => {
                "the daemon's proof service did not answer in time".to_owned()
            }
            Self::Call(failure) => format!("the daemon's proof service failed ({failure:?})"),
            Self::Refused(Refusal::HostedAgent) => {
                "this command runs inside a Senate-hosted agent session, and an agent cannot act as the person: use your Senate MCP tools or ask the person to run it from their own terminal or the Senate app"
                    .to_owned()
            }
            Self::Refused(Refusal::NoTrustedOrigin { detail }) => {
                format!("your terminal could not be verified: {detail}")
            }
            Self::Refused(Refusal::ProcessUnreadable { detail }) => {
                format!("the daemon could not read this process: {detail}")
            }
            Self::Refused(refused) => format!("the daemon refused the proof ({})", refused.code()),
            Self::Unexplained => {
                "the daemon refused the proof without a reason; it may be an older daemon".to_owned()
            }
        };
        format!("could not prove which process sent this request: {why}")
    }
}

/// Ask the daemon for a one-time proof binding `request` to this process.
pub(crate) async fn prove(
    path: &Path,
    request: &[u8],
    kind: ProofKind,
) -> Result<String, (ProofFailure, String)> {
    let home = path
        .parent()
        .ok_or((ProofFailure::NoHome, String::new()))?
        .to_owned();
    let service = service(&home);
    let named = service.clone();
    let bytes = serde_json::to_vec(&Claim {
        kind,
        request: Sha256::digest(request).into(),
    })
    .map_err(|_| (ProofFailure::Unexplained, named.clone()))?;
    let reply = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(move || macos::exchange(&service, &bytes, &home, false)),
    )
    .await
    .map_err(|_| (ProofFailure::TimedOut, named.clone()))?
    .map_err(|_| (ProofFailure::TimedOut, named.clone()))?
    .map_err(|failure| (ProofFailure::Call(failure), named.clone()))?;
    match serde_json::from_slice::<Option<Answer>>(&reply) {
        Ok(Some(Answer::Ticket(ticket))) => Ok(ticket),
        Ok(Some(Answer::Refused { refused })) => Err((ProofFailure::Refused(refused), named)),
        Ok(None) | Err(_) => Err((ProofFailure::Unexplained, named)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_warnings_have_independent_origin_and_reason_windows() {
        let mut warnings = RefusalWarnings::default();
        let now = Instant::now();
        let reason = Refusal::HostedAgent.code();
        let one = RefusalOrigin::Coalition(1);
        let two = RefusalOrigin::Coalition(2);
        assert!(warnings.should_log(one, reason, now));
        assert!(!warnings.should_log(one, reason, now + Duration::from_secs(299)));
        assert!(warnings.should_log(two, reason, now + Duration::from_secs(299)));
        assert!(warnings.should_log(one, Refusal::BadClaim.code(), now));
        assert!(warnings.should_log(one, reason, now + Duration::from_secs(300)));
        assert!(!warnings.should_log(two, reason, now + Duration::from_secs(300)));
    }

    #[test]
    fn short_lived_processes_of_one_app_share_one_refusal_warning() {
        let mut warnings = RefusalWarnings::default();
        let now = Instant::now();
        let reason = Refusal::NoTrustedOrigin {
            detail: String::new(),
        }
        .code();
        // Thousands of one-shot children of one agent app, one coalition.
        assert!(warnings.should_log(RefusalOrigin::Coalition(77), reason, now));
        for step in 1..5_000_u64 {
            let at = now + Duration::from_millis(step * 50);
            assert!(!warnings.should_log(RefusalOrigin::Coalition(77), reason, at));
        }
        assert_eq!(warnings.until.len(), 1);
        // A responsible app stands for its children the same way.
        assert!(warnings.should_log(RefusalOrigin::Responsible(500), reason, now));
        assert!(!warnings.should_log(RefusalOrigin::Responsible(500), reason, now));
    }

    #[test]
    #[allow(deprecated)]
    fn this_process_reads_as_one_refusal_origin() {
        let mut audit = [0_u32; 8];
        let mut words = audit.len() as u32;
        // TASK_AUDIT_TOKEN returns eight words for our current task.
        let status = unsafe {
            libc::task_info(
                libc::mach_task_self(),
                15,
                audit.as_mut_ptr().cast(),
                &mut words,
            )
        };
        assert_eq!(status, libc::KERN_SUCCESS);
        let own = coalition(i32::try_from(audit[5]).unwrap(), Some(audit[7])).unwrap();
        assert_eq!(
            RefusalOrigin::of(audit[5], audit[7]),
            RefusalOrigin::Coalition(own)
        );
    }

    #[test]
    fn refusal_warnings_reclaim_expired_slots_at_capacity() {
        let mut warnings = RefusalWarnings::default();
        let now = Instant::now();
        let reason = Refusal::HostedAgent.code();
        let limit = u32::try_from(REFUSAL_WARNING_LIMIT).expect("limit fits a PID");
        let origin = RefusalOrigin::Process;
        assert!(warnings.should_log(origin(0), reason, now));
        let later = now + Duration::from_secs(1);
        for pid in 1..limit {
            assert!(warnings.should_log(origin(pid), reason, later));
        }
        assert!(!warnings.should_log(origin(limit), reason, later));
        let expiry = now + REFUSAL_WARNING_WINDOW;
        assert!(warnings.should_log(origin(limit), reason, expiry));
        assert!(!warnings.should_log(origin(0), reason, expiry));
        assert!(!warnings.should_log(origin(1), reason, expiry));
        assert_eq!(warnings.until.len(), REFUSAL_WARNING_LIMIT);
    }

    #[test]
    fn an_agent_app_is_never_offered_as_a_trusted_terminal() {
        for identifier in AGENT_APPS {
            let detail = untrusted_origin("/Applications/ChatGPT.app", identifier, "2DC432GLL2");
            assert!(!detail.contains("trusted_terminals"), "{detail}");
            assert!(!detail.contains("user_presence_auth"), "{detail}");
            assert!(detail.contains("AI agent app"), "{detail}");
            assert!(detail.contains("Senate app"), "{detail}");
        }
        // A terminal Senate does not know is still offered.
        let detail = untrusted_origin("/Applications/kitty.app", "net.kovidgoyal.kitty", "TEAM123");
        assert!(
            detail.contains(
                r#"trusted_terminals = [{ identifier = "net.kovidgoyal.kitty", team = "TEAM123" }]"#
            ),
            "{detail}"
        );
    }

    #[test]
    fn an_agent_app_entry_in_trusted_terminals_is_not_honoured() {
        let entry = TrustedTerminal {
            identifier: "com.openai.codex".into(),
            team: None,
        };
        // Whatever this test process is signed as, the entry matches nothing.
        assert!(!matches_trusted_terminal(std::process::id(), &[entry]));
    }

    #[test]
    fn the_hosted_coalition_record_is_read_for_this_boot_only() {
        let home = tempfile::tempdir().unwrap();
        assert!(
            !recorded_hosted(home.path(), 42),
            "no record: not known hosted"
        );
        let write = |boot: &str| {
            let record = (boot, HashSet::from([42_u64]));
            std::fs::write(
                home.path().join("host-coalitions.json"),
                serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
        };
        write(&boot_id().unwrap());
        assert!(recorded_hosted(home.path(), 42));
        assert!(!recorded_hosted(home.path(), 43));
        write("an-earlier-boot");
        assert!(!recorded_hosted(home.path(), 42));
    }

    #[test]
    #[allow(deprecated)]
    fn kernel_generation_and_hosted_coalition_are_independent_checks() {
        let mut audit = [0_u32; 8];
        let mut words = audit.len() as u32;
        // TASK_AUDIT_TOKEN returns eight words for our current task.
        let status = unsafe {
            libc::task_info(
                libc::mach_task_self(),
                15,
                audit.as_mut_ptr().cast(),
                &mut words,
            )
        };
        assert_eq!(status, libc::KERN_SUCCESS);
        assert_eq!(words, 8);
        let pid = i32::try_from(audit[5]).unwrap();
        let own_coalition = coalition(pid, Some(audit[7])).unwrap();
        let request = Sha256::digest(b"fixture").into();
        let eligible = Scope::default();
        let held: Vec<_> = (0..8).map(|_| eligible.slots.enter().unwrap()).collect();
        assert_eq!(
            eligible.issue(audit, request, ProofKind::Session),
            Err(Refusal::Busy)
        );
        drop(held);
        assert!(eligible.issue(audit, request, ProofKind::Session).is_ok());
        assert_eq!(
            eligible.issue(audit, request, ProofKind::App),
            Err(Refusal::NotTheApp)
        );

        let hosted = Scope {
            hosted: HashSet::from([own_coalition]),
            ..Scope::default()
        };
        assert_eq!(
            hosted.issue(audit, request, ProofKind::Operator),
            Err(Refusal::HostedAgent)
        );
        let hosted_msg =
            ProofFailure::Refused(Refusal::HostedAgent).sentence("dev.senate.test.scope");
        assert!(
            hosted_msg.contains("MCP tools") && hosted_msg.contains("ask the person"),
            "{hosted_msg}"
        );

        audit[7] ^= 1;
        assert_eq!(
            eligible.issue(audit, request, ProofKind::Session),
            Err(Refusal::CoalitionUnreadable)
        );
    }

    /// A terminal app starts its shells under the root-owned
    /// `/usr/bin/login`, whose details the kernel withholds from the user.
    /// The user's chain ends there instead of failing the whole check, so
    /// a shell in Ghostty or Terminal can reach its terminal app.
    #[test]
    fn a_root_login_above_the_shell_ends_the_chain() {
        let login = |pid: u32| {
            kernel_process::executable(pid).is_ok_and(|path| path == Path::new("/usr/bin/login"))
                && kernel_process::inspect(pid).is_err_and(|error| kernel_process::foreign(&error))
        };
        // Find a shell of this user whose parent is a root `login`.
        let Some(shell) = (2..100_000_u32).find(|pid| {
            kernel_process::inspect(*pid).is_ok_and(|process| login(process.parent_pid))
        }) else {
            eprintln!("no terminal shell under /usr/bin/login on this machine; skipped");
            return;
        };
        let chain = kernel_process::ancestors(shell, 64).expect("readable up to login");
        assert!(chain.is_empty(), "the chain stops at the root login");
        assert_eq!(behind_ssh(shell), Some(false));
    }

    #[test]
    fn answers_keep_the_bare_ticket_older_clients_decode() {
        let ticket = serde_json::to_vec(&Answer::Ticket("abc".into())).unwrap();
        assert_eq!(
            serde_json::from_slice::<Option<String>>(&ticket).unwrap(),
            Some("abc".into())
        );
        let refused = serde_json::to_vec(&Answer::Refused {
            refused: Refusal::NoTrustedOrigin {
                detail: "why".into(),
            },
        })
        .unwrap();
        assert!(serde_json::from_slice::<Option<String>>(&refused).is_err());
        assert!(matches!(
            serde_json::from_slice::<Option<Answer>>(&refused).unwrap(),
            Some(Answer::Refused {
                refused: Refusal::NoTrustedOrigin { .. }
            })
        ));
        assert!(
            serde_json::from_slice::<Option<Answer>>(b"null")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn proof_matches_one_exact_request_and_is_consumed() {
        let scope = Scope::default();
        let sender = kernel_process::inspect(std::process::id())
            .unwrap()
            .identity;
        let seal = |key: &str| {
            scope.receipts.lock().unwrap().insert(
                key.into(),
                Receipt {
                    request: Sha256::digest(b"first").into(),
                    sender,
                    kind: ProofKind::Operator,
                    app_audit: None,
                    expires: Instant::now() + TTL,
                },
            );
        };
        seal("first");
        assert_eq!(
            scope.consume("first", b"first"),
            Some((sender, ProofKind::Operator))
        );
        assert_eq!(scope.consume("first", b"first"), None);

        seal("second");
        assert_eq!(scope.consume("second", b"changed"), None);
        assert_eq!(scope.consume("second", b"first"), None);
    }

    #[test]
    fn trusted_terminal_requirement_validates_tokens_and_rejects_injection() {
        let with_team = TrustedTerminal {
            identifier: "com.vandyke.SecureCRT".into(),
            team: Some("TEAM123456".into()),
        };
        let req = trusted_terminal_requirement(&with_team)
            .expect("valid identifier and team produce a requirement");
        assert_eq!(
            req.to_str().unwrap(),
            "anchor apple generic and identifier \"com.vandyke.SecureCRT\" and certificate leaf[subject.OU] = \"TEAM123456\""
        );

        let without_team = TrustedTerminal {
            identifier: "com.vandyke.SecureCRT".into(),
            team: None,
        };
        assert!(trusted_terminal_requirement(&without_team).is_none());

        for bad in [
            TrustedTerminal {
                identifier: "com.bad\" or anchor apple".into(),
                team: Some("TEAM123456".into()),
            },
            TrustedTerminal {
                identifier: "com.example.Term".into(),
                team: Some("TEAM\" or true".into()),
            },
            TrustedTerminal {
                identifier: String::new(),
                team: Some("TEAM123456".into()),
            },
        ] {
            assert!(trusted_terminal_requirement(&bad).is_none());
        }
    }

    #[test]
    fn allow_any_terminal_accepts_non_hosted_origin_while_coalition_blocks_hosted_agents() {
        let pid = std::process::id();
        let origin = trusted_origin(pid, true, &[]);
        assert!(
            matches!(origin, Ok(ProofKind::Operator | ProofKind::RemoteOperator)),
            "expected operator or remote operator when allow_any_terminal = true, got {origin:?}"
        );
    }

    #[test]
    fn built_in_terminals_requirement_parses_in_security_framework() {
        #[link(name = "Security", kind = "framework")]
        unsafe extern "C" {
            fn SecRequirementCreateWithString(
                text: *const c_void,
                flags: u32,
                requirement: *mut *const c_void,
            ) -> i32;
        }
        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            fn CFStringCreateWithCString(
                alloc: *const c_void,
                c_str: *const std::ffi::c_char,
                encoding: u32,
            ) -> *const c_void;
            fn CFRelease(cf: *const c_void);
        }
        const UTF8: u32 = 0x0800_0100;
        unsafe {
            let text = CFStringCreateWithCString(std::ptr::null(), TERMINALS.as_ptr(), UTF8);
            assert!(!text.is_null());
            let mut req: *const c_void = std::ptr::null();
            let status = SecRequirementCreateWithString(text, 0, &mut req);
            CFRelease(text);
            if !req.is_null() {
                CFRelease(req);
            }
            assert_eq!(
                status, 0,
                "TERMINALS CSReq failed to parse: OSStatus {status}"
            );
        }
    }
}
