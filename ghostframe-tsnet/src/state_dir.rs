// SPDX-License-Identifier: MIT OR Apache-2.0
//! The tsnet state directory: a private directory holding the node's keys
//! (`tailscaled.state`), and the lock that keeps two tsnet instances off it.
//!
//! Moved here from `ghostframe-server` (relicensed from AGPL-3.0-or-later to
//! MIT OR Apache-2.0 by the owner) so the
//! native client's CLI can use the same checks: a permissive crate may not
//! depend on the server. The server re-imports them from here.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// The lock file's name inside the state directory.
pub const LOCK_FILE: &str = ".lock";

/// Written once a join has completed. Its absence means "never joined" to
/// `ghostframe-server`, which refuses to start an interactive tsnet.
pub const JOINED_FILE: &str = ".joined";

/// Record that a join completed. Durable before it returns: the marker is
/// what keeps `ghostframe-server capture` from starting an interactive tsnet.
pub fn mark_joined(state_dir: &Path) -> std::io::Result<()> {
    let f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(state_dir.join(JOINED_FILE))?;
    f.sync_all()?;
    File::open(state_dir)?.sync_all()
}

/// Create (mode 0700) or validate the tsnet state directory, which holds the
/// node's private keys. Fails closed: an existing directory that is not a
/// directory, is owned by another user, or is accessible to group or others
/// is refused rather than repaired, since its contents may already have been
/// read. A symlink is refused too (`symlink_metadata`), so a planted link
/// cannot redirect the keys.
pub fn ensure_private_dir(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(path)
                .map_err(|e| format!("cannot create state dir {}: {e}", path.display()))?;
        }
        Err(e) => return Err(format!("cannot stat state dir {}: {e}", path.display())),
        Ok(_) => {}
    }
    let md = std::fs::symlink_metadata(path)
        .map_err(|e| format!("cannot stat state dir {}: {e}", path.display()))?;
    if !md.is_dir() {
        return Err(format!(
            "state dir {} is not a directory (symlinks are refused)",
            path.display()
        ));
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    if md.uid() != euid {
        return Err(format!(
            "state dir {} is owned by uid {}, not the current user (uid {euid}); refusing to start",
            path.display(),
            md.uid()
        ));
    }
    let mode = md.mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(format!(
            "state dir {} has mode {mode:03o}, which lets other users read the tailnet node keys; \
             run `chmod 700 {}` and re-check who may have read it",
            path.display(),
            path.display()
        ));
    }
    Ok(())
}

#[derive(Debug)]
pub enum LockError {
    /// Another process holds the lock; `path` is the lock file.
    Busy { path: PathBuf },
    /// The lock file could not be opened or locked.
    Io(std::io::Error),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LockError::Busy { path } => write!(
                f,
                "another ghostframe process is using this state directory \
                 (lock: {}; `fuser {}` shows the holder)",
                path.display(),
                path.display()
            ),
            LockError::Io(e) => write!(f, "cannot lock the state directory: {e}"),
        }
    }
}

impl std::error::Error for LockError {}

/// Held for as long as this process uses the state directory; dropping it,
/// or exiting, releases it.
#[derive(Debug)]
pub struct StateLock {
    _file: File,
}

impl StateLock {
    /// Take the lock, or fail at once with [`LockError::Busy`].
    pub fn acquire(state_dir: &Path) -> Result<Self, LockError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(state_dir.join(LOCK_FILE))
            .map_err(LockError::Io)?;
        // SAFETY: flock on a descriptor this function owns; LOCK_NB makes it
        // fail instead of waiting.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let e = std::io::Error::last_os_error();
            return Err(if e.kind() == std::io::ErrorKind::WouldBlock {
                LockError::Busy {
                    path: state_dir.join(LOCK_FILE),
                }
            } else {
                LockError::Io(e)
            });
        }
        Ok(Self { _file: file })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn tmp(label: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("gf-statedir-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn creates_missing_nested_dir_as_0700() {
        let root = tmp("create");
        let d = root.join("a/b/ghostframe");
        ensure_private_dir(&d).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&d), 0o700);
        ensure_private_dir(&d).expect("idempotent on an existing 0700 dir");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn refuses_group_or_world_accessible() {
        let root = tmp("loose");
        for bad in [0o770, 0o750, 0o705, 0o755, 0o701] {
            let d = root.join(format!("m{bad:o}"));
            std::fs::create_dir(&d).unwrap();
            std::fs::set_permissions(&d, std::fs::Permissions::from_mode(bad)).unwrap();
            let e = ensure_private_dir(&d).expect_err(&format!("{bad:o} must be refused"));
            assert!(e.contains("chmod 700"), "{e}");
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn refuses_symlink_and_file() {
        let root = tmp("link");
        let real = root.join("real");
        ensure_private_dir(&real).unwrap();
        let link = root.join("link");
        symlink(&real, &link).unwrap();
        assert!(ensure_private_dir(&link).is_err());
        let f = root.join("file");
        std::fs::write(&f, b"x").unwrap();
        assert!(ensure_private_dir(&f).is_err());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn refuses_dir_owned_by_another_user() {
        // /proc/1 is root-owned; when not root the ownership branch trips.
        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } != 0 {
            let e = ensure_private_dir(Path::new("/proc/1")).unwrap_err();
            assert!(e.contains("owned by uid") || e.contains("mode"), "{e}");
        }
    }

    #[test]
    fn a_second_holder_is_refused_until_the_first_drops() {
        let root = tmp("lock");
        let first = StateLock::acquire(&root).unwrap();
        // flock locks belong to the open file description, so a second open
        // in the same process conflicts exactly as another process would.
        let second = StateLock::acquire(&root);
        assert!(matches!(second, Err(LockError::Busy { .. })), "{second:?}");
        drop(first);
        StateLock::acquire(&root).expect("free again once dropped");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_busy_message_names_the_lock_and_does_not_assume_a_service() {
        let path = PathBuf::from("/state/.lock");
        let msg = LockError::Busy { path }.to_string();
        assert!(msg.contains("lock: /state/.lock"), "{msg}");
        assert!(msg.contains("`fuser /state/.lock`"), "{msg}");
        assert!(!msg.contains("systemctl"), "{msg}");
    }
}
