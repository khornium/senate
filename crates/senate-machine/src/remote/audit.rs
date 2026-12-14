//! Bounded best-effort diagnostics. Disk failures cannot authorize a request
//! or prevent a revoke. Only admitted actions can enter this queue.

use crate::fsmode::OpenOptionsExt;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::Device;

const FILE_LIMIT: u64 = 1024 * 1024;
const QUEUE_LIMIT: usize = 128;
const CRITICAL_FILE_LIMIT: u64 = 4 * FILE_LIMIT;
const ROUTINE_INTERVAL: Duration = Duration::from_secs(2);
const MAX_ROUTINE_KEYS: usize = 2048;

pub(super) struct Audit {
    routine: Sink,
    critical: Sink,
    attach: Sink,
    /// The app's writes and Speaker acts from a paired device, every one.
    app: Sink,
    recent: Mutex<BTreeMap<(String, &'static str), Instant>>,
    next_rejection: AtomicI64,
}

struct Sink {
    sender: SyncSender<Value>,
    queue_warning: AtomicBool,
}

impl Sink {
    fn open(path: std::path::PathBuf, limit: u64) -> io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(QUEUE_LIMIT);
        std::thread::Builder::new()
            .name("senate-remote-audit".into())
            .spawn(move || {
                let mut warned = false;
                for record in receiver {
                    match append(&path, &record, limit) {
                        Ok(()) => warned = false,
                        Err(error) if !warned => {
                            tracing::warn!(kind = ?error.kind(), file = ?path.file_name(), "remote audit unavailable");
                            warned = true;
                        }
                        Err(_) => {}
                    }
                }
            })?;
        Ok(Self {
            sender,
            queue_warning: AtomicBool::new(false),
        })
    }

    fn enqueue(&self, entry: Value) {
        if self.sender.try_send(entry).is_ok() {
            self.queue_warning.store(false, Ordering::Relaxed);
        } else if !self.queue_warning.swap(true, Ordering::Relaxed) {
            tracing::warn!("remote audit queue is full or stopped");
        }
    }
}

impl Audit {
    pub(super) fn open(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            routine: Sink::open(dir.join("audit.jsonl"), FILE_LIMIT)?,
            critical: Sink::open(dir.join("audit-important.jsonl"), CRITICAL_FILE_LIMIT)?,
            attach: Sink::open(dir.join("audit-attach.jsonl"), CRITICAL_FILE_LIMIT)?,
            app: Sink::open(dir.join("audit-app.jsonl"), CRITICAL_FILE_LIMIT)?,
            recent: Mutex::new(BTreeMap::new()),
            next_rejection: AtomicI64::new(0),
        })
    }

    fn allow_routine(&self, id: &str, action: &'static str) -> bool {
        let mut recent = super::locked(&self.recent);
        let now = Instant::now();
        let key = (id.to_owned(), action);
        if recent
            .get(&key)
            .is_some_and(|&last| now.duration_since(last) < ROUTINE_INTERVAL)
        {
            return false;
        }
        if recent.len() >= MAX_ROUTINE_KEYS {
            recent.retain(|_, last| now.duration_since(*last) < ROUTINE_INTERVAL);
            if recent.len() >= MAX_ROUTINE_KEYS {
                return false;
            }
        }
        recent.insert(key, now);
        true
    }

    pub(super) fn record(
        &self,
        device: &Device,
        action: &'static str,
        peer: Option<SocketAddr>,
        session: Option<&str>,
    ) {
        let sink = if matches!(
            action,
            "pair" | "revoke" | "node_connect" | "node_disconnect"
        ) {
            &self.critical
        } else if action == "attach_device_verified" {
            // Writable access the device confirmed itself: every one kept.
            &self.attach
        } else if !self.allow_routine(&device.id, action) {
            return;
        } else if action == "attach" {
            &self.attach
        } else {
            &self.routine
        };
        let session = session.filter(|value| value.len() <= 128);
        let entry = json!({
            "at": chrono::Utc::now(), "device": device.id, "name": device.name,
            "scopes": device.scopes, "expires": device.expires,
            "action": action, "peer": peer, "session": session,
        });
        sink.enqueue(entry);
    }

    /// One app request from a paired device: its kind (the request's
    /// `op`), the scope it needed, whether the device verified its user,
    /// and what became of it. Reads are sampled like the other routine
    /// records; every write and Speaker act is kept.
    pub(super) fn app_call(
        &self,
        device: &Device,
        peer: SocketAddr,
        kind: &str,
        scope: &'static str,
        user_verified: bool,
        outcome: &'static str,
    ) {
        let sink = if scope != "read" {
            &self.app
        } else if self.allow_routine(&device.id, "app_read") {
            &self.routine
        } else {
            return;
        };
        let kind: String = kind.chars().take(64).collect();
        sink.enqueue(json!({
            "at": chrono::Utc::now(), "device": device.id, "name": device.name,
            "action": "app_call", "kind": kind, "scope": scope,
            "user_verified": user_verified, "outcome": outcome, "peer": peer,
        }));
    }

    /// An act this machine sent to compute node `node` for its person or
    /// one of its agents (`caller`): every one kept, with the important.
    pub(super) fn node_act(
        &self,
        node: &str,
        kind: &str,
        caller: &'static str,
        user_verified: bool,
        outcome: &'static str,
    ) {
        let kind: String = kind.chars().take(64).collect();
        let node: String = node.chars().take(64).collect();
        self.critical.enqueue(json!({
            "at": chrono::Utc::now(), "action": "node_act", "node": node,
            "kind": kind, "caller": caller, "user_verified": user_verified,
            "outcome": outcome,
        }));
    }

    pub(super) fn rejected(&self, peer: SocketAddr) {
        let now = chrono::Utc::now().timestamp();
        let next = self.next_rejection.load(Ordering::Relaxed);
        if now >= next
            && self
                .next_rejection
                .compare_exchange(next, now + 30, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.routine.enqueue(
                json!({ "at": chrono::Utc::now(), "action": "handshake_rejected", "peer": peer }),
            );
        }
    }
}

fn open(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true).mode(0o600);
    let file = crate::fsmode::no_follow(&mut options).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || !crate::fsmode::private(path, &meta) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "remote audit must be a private file",
        ));
    }
    Ok(file)
}

fn append(path: &Path, record: &Value, limit: u64) -> io::Result<()> {
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    if line.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized audit record",
        ));
    }
    let mut file = open(path)?;
    if file.metadata()?.len().saturating_add(line.len() as u64) > limit {
        drop(file);
        fs::rename(path, path.with_extension("jsonl.1"))?;
        file = open(path)?;
    }
    file.write_all(&line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unauthenticated_operational_refusals_are_sampled() -> anyhow::Result<()> {
        let (sender, receiver) = mpsc::sync_channel(2);
        let dir = tempfile::tempdir()?;
        let audit = Audit {
            routine: Sink {
                sender,
                queue_warning: AtomicBool::new(false),
            },
            critical: Sink::open(dir.path().join("critical"), CRITICAL_FILE_LIMIT)?,
            attach: Sink::open(dir.path().join("attach"), CRITICAL_FILE_LIMIT)?,
            app: Sink::open(dir.path().join("app"), CRITICAL_FILE_LIMIT)?,
            recent: Mutex::new(BTreeMap::new()),
            next_rejection: AtomicI64::new(0),
        };
        let peer = "127.0.0.1:4000".parse()?;
        for _ in 0..128 {
            audit.rejected(peer);
        }
        let records: Vec<_> = receiver.try_iter().collect();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["action"], "handshake_rejected");
        Ok(())
    }

    #[test]
    fn routine_flood_is_sampled_and_kept_out_of_important_records() -> anyhow::Result<()> {
        let (routine, routine_records) = mpsc::sync_channel(2);
        let (critical, critical_records) = mpsc::sync_channel(2);
        let (attach, attach_records) = mpsc::sync_channel(2);
        let (app, app_records) = mpsc::sync_channel(4);
        let audit = Audit {
            routine: Sink {
                sender: routine,
                queue_warning: AtomicBool::new(false),
            },
            critical: Sink {
                sender: critical,
                queue_warning: AtomicBool::new(false),
            },
            attach: Sink {
                sender: attach,
                queue_warning: AtomicBool::new(false),
            },
            app: Sink {
                sender: app,
                queue_warning: AtomicBool::new(false),
            },
            recent: Mutex::new(BTreeMap::new()),
            next_rejection: AtomicI64::new(0),
        };
        let device = Device {
            id: "a".repeat(64),

            name: "device".into(),
            scopes: super::super::Scopes {
                watch: true,
                attach: true,
                ..Default::default()
            },
            expires: Some(0),
            deadline: 0,
        };
        for _ in 0..128 {
            audit.record(&device, "watch", None, None);
        }
        for _ in 0..128 {
            audit.record(&device, "attach", None, None);
        }
        audit.record(&device, "attach_device_verified", None, None);
        audit.record(&device, "revoke", None, None);
        let peer = "127.0.0.1:4000".parse()?;
        for _ in 0..3 {
            audit.app_call(&device, peer, "say", "control", false, "ok");
        }
        audit.app_call(&device, peer, "status", "read", false, "ok");
        audit.app_call(&device, peer, "desk_decide", "speaker", false, "unverified");
        assert_eq!(app_records.try_iter().count(), 4);
        assert_eq!(routine_records.try_iter().count(), 2);
        let attached: Vec<_> = attach_records.try_iter().collect();
        assert_eq!(attached.len(), 2);
        assert_eq!(attached[1]["action"], "attach_device_verified");
        let important = critical_records.try_recv()?;
        assert_eq!(important["action"], "revoke");
        Ok(())
    }

    #[test]
    fn audit_retains_at_most_two_bounded_files() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        #[cfg(windows)]
        crate::win::OwnerOnly::current()?.apply(dir.path())?;
        let path = dir.path().join("audit.jsonl");
        for n in 0..20 {
            append(&path, &json!({"action": "test", "n": n}), 100)?;
        }
        let files = fs::read_dir(dir.path())?.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(files.len(), 2);
        for file in files {
            assert!(file.metadata()?.len() <= 100);
        }
        assert!(fs::read_to_string(path)?.contains("\"n\":19"));
        Ok(())
    }
}
