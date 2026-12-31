//! The temporary root shared by library sessions and the CLI without a data directory.

use std::io;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};

use crate::error::{IoPathExt as _, OutrigError, Result};

/// The session root used when no persistent location is available.
///
/// Creates `outrig-sessions` under [`std::env::temp_dir`] with mode `0700` if absent.
/// Refuses an existing symlink, non-directory, directory owned by another effective uid,
/// or directory writable by group or others. An unsafe existing root is never repaired:
/// choose a private `session-root` or have its owner move it aside instead.
///
/// The temporary directory itself must be trusted (a private directory or a system temporary
/// directory with the sticky bit). Explicitly configured roots are the caller's responsibility.
pub fn fallback_session_root() -> Result<PathBuf> {
    let root = std::env::temp_dir().join("outrig-sessions");
    prepare(&root, nix::unistd::geteuid().as_raw())?;
    Ok(root)
}

/// Locate the temporary session root without creating it.
///
/// Applies the same safety checks as [`fallback_session_root`] when the root exists, but
/// returns its path unchanged when it is absent. This lets listing and cleanup commands
/// handle an empty session store without needing write access to the temporary directory.
/// Other filesystem errors still fail. Launchers must use [`fallback_session_root`] instead
/// to create and check the root before allocating a session.
pub fn locate_fallback_session_root() -> Result<PathBuf> {
    let root = std::env::temp_dir().join("outrig-sessions");
    check(&root, nix::unistd::geteuid().as_raw(), true)?;
    Ok(root)
}

fn prepare(root: &Path, uid: u32) -> Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(root) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).path_ctx("create temporary session root", root),
    }
    check(root, uid, false)
}

fn check(root: &Path, uid: u32, missing_ok: bool) -> Result<()> {
    // Do not follow an existing symlink, even one pointing to a directory we own.
    let metadata = match std::fs::symlink_metadata(root) {
        Err(e) if missing_ok && e.kind() == io::ErrorKind::NotFound => return Ok(()),
        metadata => metadata.path_ctx("stat temporary session root", root)?,
    };
    let reason = if !metadata.is_dir() {
        Some("it is not a directory (symlinks are not allowed)".to_string())
    } else if metadata.uid() != uid {
        Some(format!(
            "it is owned by uid {}, not current uid {uid}",
            metadata.uid()
        ))
    } else if metadata.mode() & 0o022 != 0 {
        Some("it is writable by group or others".to_string())
    } else {
        None
    };
    if let Some(reason) = reason {
        return Err(OutrigError::Configuration(format!(
            "unsafe temporary session root {}: {reason}; choose a private session-root or have \
             its owner move it aside",
            root.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    #[test]
    fn lookup_leaves_an_absent_root_absent_even_in_a_read_only_parent() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("outrig-sessions");
        let uid = nix::unistd::geteuid().as_raw();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        check(&root, uid, true).unwrap();
        assert!(!root.exists());
        if !nix::unistd::geteuid().is_root() {
            assert!(
                prepare(&root, uid).is_err(),
                "launch still requires creation"
            );
        }
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        prepare(&root, uid).unwrap();
        check(&root, uid, true).unwrap();
    }

    #[test]
    fn lookup_does_not_hide_other_stat_errors_or_dangling_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("outrig-sessions");
        let uid = nix::unistd::geteuid().as_raw();
        symlink(temp.path().join("absent"), &root).unwrap();
        assert!(check(&root, uid, true).is_err());
        std::fs::remove_file(&root).unwrap();
        std::fs::write(&root, "not a directory").unwrap();
        assert!(check(&root.join("child"), uid, true).is_err());
    }

    #[test]
    fn a_new_root_is_private_and_can_be_reused() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("outrig-sessions");
        let uid = nix::unistd::geteuid().as_raw();
        prepare(&root, uid).unwrap();
        let metadata = std::fs::symlink_metadata(&root).unwrap();
        assert!(metadata.is_dir());
        assert_eq!(metadata.uid(), uid);
        assert_eq!(metadata.mode() & 0o777, 0o700);
        prepare(&root, uid).unwrap();
    }

    #[test]
    fn an_existing_root_is_checked_not_repaired() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("outrig-sessions");
        let uid = nix::unistd::geteuid().as_raw();
        prepare(&root, uid).unwrap();
        for mode in [0o777, 0o770, 0o702] {
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(mode)).unwrap();
            let error = prepare(&root, uid).unwrap_err().to_string();
            assert!(error.contains("writable by group or others"), "{error}");
            assert!(
                check(&root, uid, true).is_err(),
                "lookup must also refuse it"
            );
            assert!(error.contains(&root.display().to_string()), "{error}");
            assert_eq!(std::fs::metadata(&root).unwrap().mode() & 0o777, mode);
        }
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        prepare(&root, uid).unwrap();
        let error = prepare(&root, uid.wrapping_add(1)).unwrap_err().to_string();
        assert!(error.contains("owned by uid"), "{error}");
        assert!(check(&root, uid.wrapping_add(1), true).is_err());
    }

    #[test]
    fn a_symlink_or_file_is_not_a_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("outrig-sessions");
        let uid = nix::unistd::geteuid().as_raw();
        symlink(temp.path(), &root).unwrap();
        let error = prepare(&root, uid).unwrap_err().to_string();
        assert!(error.contains("symlinks are not allowed"), "{error}");
        assert!(check(&root, uid, true).is_err());
        std::fs::remove_file(&root).unwrap();
        std::fs::write(&root, "keep").unwrap();
        let error = prepare(&root, uid).unwrap_err().to_string();
        assert!(error.contains("not a directory"), "{error}");
        assert!(check(&root, uid, true).is_err());
        assert_eq!(std::fs::read_to_string(root).unwrap(), "keep");
    }
}
