//! Workspace files have exactly the lifetime of the terminal host. Only the
//! private host directory records where to prune them after a hard crash.
use super::{read_metadata, scoped::AgyPlan, write_metadata};
use senate_core::EventId;
use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const OWNED: &str = ".senate-owned";

#[derive(serde::Deserialize, serde::Serialize)]
struct Ownership {
    created_dir: bool,
    created_ignore: bool,
}

const MARKER: &str = "agy-workspace";

#[cfg(unix)]
mod platform {
    use super::*;
    use rustix::fs::{self, AtFlags, Mode, OFlags};

    // Keep the opened parent pinned across every create and unlink. A
    // workspace rename must never redirect a write into another tree.
    pub(super) struct Dir(pub File);
    impl Dir {
        const FLAGS: OFlags = OFlags::DIRECTORY
            .union(OFlags::NOFOLLOW)
            .union(OFlags::CLOEXEC)
            .union(OFlags::RDONLY);
        pub fn root(path: &Path) -> io::Result<Self> {
            Ok(Self(fs::open(path, Self::FLAGS, Mode::empty())?.into()))
        }
        pub fn open(&self, name: &str) -> io::Result<Self> {
            Ok(Self(
                fs::openat(&self.0, name, Self::FLAGS, Mode::empty())?.into(),
            ))
        }
        pub fn create(&self, name: &str, exclusive: bool) -> io::Result<Self> {
            match fs::mkdirat(&self.0, name, Mode::RWXU) {
                Ok(()) => (),
                Err(rustix::io::Errno::EXIST) if !exclusive => (),
                Err(e) => return Err(e.into()),
            }
            self.open(name)
        }
        pub fn file(&self, name: &str) -> io::Result<File> {
            Ok(fs::openat(
                &self.0,
                name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
            )?
            .into())
        }
        pub fn private_file(&self, name: &str) -> io::Result<File> {
            let file: File = fs::openat(
                &self.0,
                name,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?
            .into();
            check_private(&file, 0o600)?;
            Ok(file)
        }
        pub fn unlink(&self, name: &str, dir: bool) -> io::Result<()> {
            missing_ok(
                fs::unlinkat(
                    &self.0,
                    name,
                    if dir {
                        AtFlags::REMOVEDIR
                    } else {
                        AtFlags::empty()
                    },
                )
                .map_err(Into::into),
            )
        }
    }
    pub(super) fn check_private(file: &File, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o7777 != mode {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "expected private agy runtime permissions",
            ));
        }
        Ok(())
    }
}
#[cfg(windows)]
mod platform {
    use super::*;
    use std::{fs, os::windows::fs::MetadataExt};
    pub(super) struct Dir(PathBuf);
    impl Dir {
        pub fn root(path: &Path) -> io::Result<Self> {
            let meta = fs::symlink_metadata(path)?;
            if !meta.is_dir()
                || meta.file_attributes()
                    & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
                    != 0
            {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            Ok(Self(path.to_owned()))
        }
        pub fn open(&self, name: &str) -> io::Result<Self> {
            Self::root(&self.0.join(name))
        }
        pub fn create(&self, name: &str, exclusive: bool) -> io::Result<Self> {
            match fs::create_dir(self.0.join(name)) {
                Ok(()) => (),
                Err(e) if !exclusive && e.kind() == io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e),
            }
            self.open(name)
        }
        pub fn file(&self, name: &str) -> io::Result<File> {
            File::create_new(self.0.join(name))
        }
        pub fn private_file(&self, name: &str) -> io::Result<File> {
            super::super::open_regular(self.0.join(name))
        }
        pub fn unlink(&self, name: &str, dir: bool) -> io::Result<()> {
            let path = self.0.join(name);
            missing_ok(if dir {
                fs::remove_dir(path)
            } else {
                fs::remove_file(path)
            })
        }
    }
}

use platform::Dir;

fn missing_ok(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

impl Dir {
    fn open_if_present(&self, name: &str) -> io::Result<Option<Self>> {
        match self.open(name) {
            Ok(dir) => Ok(Some(dir)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn private_child(&self, name: &str) -> io::Result<Self> {
        let child = self.create(name, false)?;
        // O_DIRECTORY | O_NOFOLLOW plus fstat checks the pinned inode.
        #[cfg(unix)]
        platform::check_private(&child.0, 0o700)?;
        Ok(child)
    }

    fn ownership(&self) -> io::Result<Option<Ownership>> {
        match self.private_file(OWNED) {
            Ok(file) if file.metadata()?.is_file() => {
                Ok(Some(serde_json::from_reader(file.take(256))?))
            }
            Ok(_) => Err(io::ErrorKind::InvalidData.into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn verify_ignore(&self) -> io::Result<()> {
        let mut file = self.private_file(".gitignore")?;
        let meta = file.metadata()?;
        let mut bytes = [0; 2];
        if !meta.is_file()
            || meta.len() != 2
            || file.read_exact(&mut bytes).is_err()
            || &bytes != b"*\n"
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid agy runtime .gitignore",
            ));
        }
        Ok(())
    }
}

pub(super) fn install(
    cwd: &Path,
    private: &Path,
    id: &EventId,
    plan: AgyPlan,
) -> io::Result<PathBuf> {
    let root = cwd.canonicalize()?;
    let senate = Dir::root(&root)?.create(".senate", false)?;
    // Serialize parent creation against last-host removal across instances.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(root.join(".senate"))?;
        let opened = senate.0.metadata()?;
        if !meta.is_dir()
            || opened.uid() != rustix::process::geteuid().as_raw()
            || (meta.dev(), meta.ino()) != (opened.dev(), opened.ino())
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        senate.0.lock()?;
    }
    let (runtime, created_dir) = match senate.create("runtime", true) {
        Ok(dir) => (dir, true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (senate.open("runtime")?, false),
        Err(e) => return Err(e),
    };
    #[cfg(unix)]
    platform::check_private(&runtime.0, 0o700)?;
    // Only the first host records ownership. A later host must never
    // acquire a pre-existing file, even if it was removed in the meantime.
    let owner = runtime.ownership()?;
    let created_ignore = match runtime.file(".gitignore") {
        Ok(mut f) => {
            f.write_all(b"*\n")?;
            true
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(e),
    };
    runtime.verify_ignore()?;
    if owner.is_none() {
        serde_json::to_writer(
            runtime.file(OWNED)?,
            &Ownership {
                created_dir,
                created_ignore,
            },
        )?;
    }
    let agy = runtime.private_child("agy")?;
    let name = id.to_string();
    let host = agy.create(&name, true)?;
    if let Err(e) = write_metadata(private.join(MARKER), serde_json::to_vec(&root)?) {
        agy.unlink(&name, true)?;
        return Err(e);
    }
    let agents = host.create(".agents", true)?;
    for (file, data) in [("hooks.json", plan.hooks), ("mcp_config.json", plan.mcp)] {
        if let Some(data) = data {
            serde_json::to_writer(agents.file(file)?, &data)?;
        }
    }
    Ok(root.join(".senate/runtime/agy").join(name))
}

pub(super) fn cleanup(private: &Path) -> io::Result<()> {
    let data = match read_metadata(private.join(MARKER)) {
        Ok(data) => data,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let id = private
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.parse::<EventId>().ok())
        .ok_or(io::ErrorKind::InvalidData)?;
    let root: PathBuf = serde_json::from_str(&data)?;
    if !root.is_absolute() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    missing_ok(remove(&root, &id))
}

fn remove(root: &Path, id: &EventId) -> io::Result<()> {
    let senate = Dir::root(root)?.open(".senate")?;
    #[cfg(unix)]
    senate.0.lock()?;
    let runtime = senate.open("runtime")?;
    let name = id.to_string();
    // A retry may find any subset of the files already gone.
    if let Some(agy) = runtime.open_if_present("agy")? {
        if let Some(host) = agy.open_if_present(&name)? {
            if let Some(agents) = host.open_if_present(".agents")? {
                agents.unlink("hooks.json", false)?;
                agents.unlink("mcp_config.json", false)?;
            }
            host.unlink(".agents", true)?;
        }
        agy.unlink(&name, true)?;
    }
    // Other live hosts share the runtime root and its ignore file.
    match runtime.unlink("agy", true) {
        Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => return Ok(()),
        result => result?,
    }
    if let Some(owner) = runtime.ownership()? {
        if owner.created_ignore && runtime.verify_ignore().is_ok() {
            runtime.unlink(".gitignore", false)?;
        }
        runtime.unlink(OWNED, false)?;
        if owner.created_dir {
            match senate.unlink("runtime", true) {
                Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => (),
                result => result?,
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        process::Command,
    };

    fn plan() -> AgyPlan {
        AgyPlan {
            hooks: Some(serde_json::json!({})),
            mcp: Some(serde_json::json!({})),
        }
    }

    #[test]
    fn no_component_may_redirect_install_or_cleanup() -> anyhow::Result<()> {
        for level in 0..5 {
            let tmp = tempfile::tempdir()?;
            let id = EventId::new();
            let private = tmp.path().join(id.to_string());
            let cwd = tmp.path().join("repo");
            let outside = tmp.path().join("outside");
            fs::create_dir(&private)?;
            fs::create_dir(&outside)?;
            let path = cwd
                .join(".senate/runtime/agy")
                .join(id.to_string())
                .join(".agents");
            let link = path.ancestors().nth(level).unwrap();
            fs::create_dir_all(link.parent().unwrap())?;
            symlink(&outside, link)?;
            assert!(install(&cwd, &private, &id, plan()).is_err());
            cleanup(&private)?;
            assert!(outside.read_dir()?.next().is_none());
            assert!(link.is_symlink());
        }
        Ok(())
    }

    #[test]
    fn unsafe_parents_and_invalid_ignore_are_refused() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let id = EventId::new();
        let private = tmp.path().join(id.to_string());
        fs::create_dir(&private)?;
        let runtime = tmp.path().join(".senate/runtime");
        for dir in [&runtime, &runtime.join("agy")] {
            fs::create_dir_all(dir)?;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
            assert!(install(tmp.path(), &private, &id, plan()).is_err());
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        let ignore = runtime.join(".gitignore");
        fs::write(&ignore, [])?;
        assert!(install(tmp.path(), &private, &id, plan()).is_err());
        fs::remove_file(&ignore)?;
        symlink(private.join("outside"), &ignore)?;
        assert!(install(tmp.path(), &private, &id, plan()).is_err());
        Ok(())
    }

    #[test]
    fn overlapping_hosts_preserve_user_files_and_directories() -> anyhow::Result<()> {
        for (existing, modified) in [(true, false), (false, false), (false, true)] {
            let root = tempfile::tempdir()?;
            let runtime = root.path().join(".senate/runtime");
            let ignore = runtime.join(".gitignore");
            if !modified {
                fs::create_dir_all(&runtime)?;
                fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700))?;
                if existing {
                    fs::write(&ignore, b"*\n")?;
                    fs::set_permissions(&ignore, fs::Permissions::from_mode(0o600))?;
                }
            }
            let launch = || -> io::Result<PathBuf> {
                let id = EventId::new();
                let private = root.path().join(id.to_string());
                fs::create_dir(&private)?;
                install(root.path(), &private, &id, plan())?;
                Ok(private)
            };
            let first = launch()?;
            let second = launch()?;
            cleanup(&first)?;
            assert_eq!(fs::read(&ignore)?, b"*\n");
            if modified {
                fs::write(&ignore, "edited")?;
            }
            cleanup(&second)?;
            assert!(runtime.exists());
            assert!(!runtime.join(OWNED).exists());
            assert_eq!(ignore.exists(), existing || modified);
            if modified {
                assert_eq!(fs::read(&ignore)?, b"edited");
            }
        }
        Ok(())
    }

    #[test]
    fn failed_cleanup_keeps_private_state_for_retry() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let id = EventId::new();
        let private = tmp.path().join(id.to_string());
        fs::create_dir(&private)?;
        let scope = install(tmp.path(), &private, &id, plan())?;
        let obstacle = scope.join(".agents/unknown");
        fs::write(&obstacle, [])?;
        assert!(super::super::remove_if_ended(&private).is_err());
        assert!(private.join(MARKER).exists());
        fs::remove_file(obstacle)?;
        assert!(super::super::remove_if_ended(&private)?);
        assert!(!scope.exists());
        Ok(())
    }

    fn git(cwd: &Path, args: &[&str]) -> anyhow::Result<String> {
        let out = Command::new("git").current_dir(cwd).args(args).output()?;
        anyhow::ensure!(out.status.success(), "{out:?}");
        Ok(String::from_utf8(out.stdout)?)
    }

    #[tokio::test]
    async fn agy_hook_keeps_runtime_only_git_root_clean() -> anyhow::Result<()> {
        use crate::hook::{HookEnv, HookKind, HookTimeouts, run_as};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let tmp = crate::testenv::short_tempdir()?;
        let repo = tmp.path().join("repo");
        fs::create_dir(&repo)?;
        git(&repo, &["init", "-q"])?;
        let id = EventId::new();
        let private = tmp.path().join(id.to_string());
        fs::create_dir(&private)?;
        install(&repo, &private, &id, plan())?;
        let senate = repo.join(".senate");
        let ignore = senate.join(".gitignore");
        let socket = tmp.path().join("hook.sock");
        let listener = tokio::net::UnixListener::bind(&socket)?;
        let input = serde_json::json!({
            "conversationId":"0b1f6e9a-2c3d-4e5f-8a9b-0c1d2e3f4a5b", "cwd":repo,
            "lastUserInput":"genuine input"
        })
        .to_string();
        for deleted in [false, true] {
            if deleted {
                fs::write(&ignore, "*\n")?;
                fs::remove_file(&ignore)?;
            }
            let receive = async {
                let (stream, _) = listener.accept().await?;
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).await?;
                assert!(line.contains("git_root") && line.contains("agy:"));
                reader.get_mut().write_all(b"{\"ok\":true}\n").await
            };
            let env = HookEnv::default();
            let hook = run_as(
                HookKind::UserPromptSubmit,
                &socket,
                &input,
                &env,
                Some(crate::session::Runtime::Agy),
                HookTimeouts::default(),
            );
            let (_, received) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                tokio::join!(hook, receive)
            })
            .await?;
            received?;
            assert!(!ignore.exists());
            assert!(!senate.join(".branch").exists());
            assert_eq!(git(&repo, &["status", "--porcelain", "-uall"])?, "");
        }
        // Once branch files exist, follow owns the marker and heals an empty ignore.
        fs::write(&ignore, [])?;
        fs::write(senate.join("committee"), "west")?;
        let facts =
            crate::session::gather_git_facts(&repo, std::time::Duration::from_secs(1)).await;
        crate::follow::sync(&crate::Paths::new(tmp.path()), &facts.tree().unwrap())?;
        assert_eq!(fs::read(ignore)?, b"*\n");
        assert!(senate.join(".branch").exists());
        Ok(())
    }

    #[test]
    fn scopes_are_private_ignored_and_pruned_only_after_exit() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("project 空");
        let tree = tmp.path().join("worktree 空");
        fs::create_dir(&repo)?;
        git(&repo, &["init", "-q"])?;
        git(
            &repo,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@localhost",
                "-c",
                "commit.gpgSign=false",
                "commit",
                "--allow-empty",
                "-qm",
                "init",
            ],
        )?;
        git(
            &repo,
            &["worktree", "add", "--detach", tree.to_str().unwrap()],
        )?;
        for cwd in [repo, tree] {
            let id = EventId::new();
            let private = tmp.path().join(id.to_string());
            fs::create_dir(&private)?;
            let owner = File::create(private.join("owner"))?;
            owner.lock()?;
            let senate = cwd.join(".senate");
            fs::create_dir(&senate)?;
            fs::set_permissions(&senate, fs::Permissions::from_mode(0o700))?;
            fs::write(senate.join(".gitignore"), [])?;
            let scope = install(&cwd, &private, &id, plan())?;
            for dir in scope.join(".agents").ancestors().take(5) {
                assert_eq!(dir.metadata()?.permissions().mode() & 0o777, 0o700);
            }
            for name in ["hooks.json", "mcp_config.json"] {
                assert_eq!(
                    scope
                        .join(".agents")
                        .join(name)
                        .metadata()?
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
            }
            assert!(!super::super::remove_if_ended(&private)?);
            assert!(scope.exists());
            assert!(!cwd.join(".gitignore").exists());
            assert!(fs::read(senate.join(".gitignore"))?.is_empty());
            assert_eq!(fs::read(senate.join("runtime/.gitignore"))?, b"*\n");
            for file in crate::follow::MANAGED
                .into_iter()
                .chain([".branch", "notes"])
            {
                fs::write(senate.join(file), "keep")?;
            }
            let status = git(&cwd, &["status", "--porcelain", "-uall"])?;
            assert!(status.contains("?? .senate/notes"), "{status}");
            assert!(!status.contains(".senate/runtime"), "{status}");
            drop(owner);
            assert!(super::super::remove_if_ended(&private)?);
            assert!(!senate.join("runtime").exists());
            for file in crate::follow::MANAGED
                .into_iter()
                .chain([".branch", "notes"])
            {
                assert_eq!(fs::read_to_string(senate.join(file))?, "keep");
            }
        }
        Ok(())
    }
}
