//! Workspace files have exactly the lifetime of the terminal host. Only the
//! private host directory records where to prune them after a hard crash.
use super::{read_metadata, scoped::AgyPlan, write_metadata};
use senate_core::EventId;
use std::{
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
};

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
        pub fn unlink(&self, name: &str, dir: bool) {
            let _ = fs::unlinkat(
                &self.0,
                name,
                if dir {
                    AtFlags::REMOVEDIR
                } else {
                    AtFlags::empty()
                },
            );
        }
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
        pub fn unlink(&self, name: &str, dir: bool) {
            let path = self.0.join(name);
            let _ = if dir {
                fs::remove_dir(path)
            } else {
                fs::remove_file(path)
            };
        }
    }
}

use platform::Dir;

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
    senate.0.lock()?;
    match senate.file(".gitignore") {
        Ok(mut f) => f.write_all(b"*\n")?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    let runtime = senate.create("runtime", false)?;
    let agy = runtime.create("agy", false)?;
    let name = id.to_string();
    let host = agy.create(&name, true)?;
    if let Err(e) = write_metadata(private.join(MARKER), serde_json::to_vec(&root)?) {
        agy.unlink(&name, true);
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

pub(super) fn cleanup(private: &Path) {
    let Some(id) = private
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.parse::<EventId>().ok())
    else {
        return;
    };
    let Ok(data) = read_metadata(private.join(MARKER)) else {
        return;
    };
    let Ok(root) = serde_json::from_str::<PathBuf>(&data) else {
        return;
    };
    if !root.is_absolute() {
        return;
    }
    if let Err(error) = remove(&root, &id) {
        tracing::warn!(%id,%error,"cleaning up agy scope");
    }
}

fn remove(root: &Path, id: &EventId) -> io::Result<()> {
    let senate = Dir::root(root)?.open(".senate")?;
    #[cfg(unix)]
    senate.0.lock()?;
    let runtime = senate.open("runtime")?;
    let agy = runtime.open("agy")?;
    let name = id.to_string();
    let host = agy.open(&name)?;
    if let Ok(agents) = host.open(".agents") {
        agents.unlink("hooks.json", false);
        agents.unlink("mcp_config.json", false);
    }
    host.unlink(".agents", true);
    agy.unlink(&name, true);
    runtime.unlink("agy", true);
    senate.unlink("runtime", true);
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
            cleanup(&private);
            assert!(outside.read_dir()?.next().is_none());
            assert!(link.is_symlink());
        }
        Ok(())
    }

    fn git(cwd: &Path, args: &[&str]) -> anyhow::Result<String> {
        let out = Command::new("git").current_dir(cwd).args(args).output()?;
        anyhow::ensure!(out.status.success(), "{out:?}");
        Ok(String::from_utf8(out.stdout)?)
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
            let senate = cwd.join(".senate");
            assert_eq!(fs::read(senate.join(".gitignore"))?, b"*\n");
            for file in crate::follow::MANAGED
                .into_iter()
                .chain([".branch", "notes"])
            {
                fs::write(senate.join(file), "keep")?;
            }
            assert!(git(&cwd, &["status", "--porcelain"])?.is_empty());
            assert_eq!(
                git(&cwd, &["status", "--porcelain", "--ignored"])?.trim(),
                "!! .senate/"
            );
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
