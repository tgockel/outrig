//! The Python holding factory bindings, checked before any requirement is installed.

use std::ffi::OsStr;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::error::{OutrigError, Result};

/// The selected executable and, for native wheels, its version/platform cache identity.
#[derive(Debug)]
pub(crate) struct Python {
    pub(crate) path: PathBuf,
    pub(crate) native: Option<String>,
}

// The host program and bindings use one supported-version policy. Run it before importing
// anything beyond sys, including modules the chosen Python cannot support.
const PROBE: &str = concat!(
    include_str!("host_version.py"),
    "\n",
    r#"
import json, os, platform, signal, sysconfig

# The supervisor left the parent-death signal blocked until this handler is installed.
signal.signal(signal.SIGHUP, lambda *_: os.killpg(os.getpgrp(), signal.SIGKILL))
signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGHUP})
print(json.dumps({
    "version": platform.python_version(),
    "platform": sysconfig.get_platform(),
    "abi": sysconfig.get_config_var("SOABI"),
    "cache_tag": sys.implementation.cache_tag,
    "machine": platform.machine(),
    "libc": platform.libc_ver(),
}))
"#
);

/// Resolve a bare executable through the owner's PATH once, before any subprocess changes its
/// environment or working directory. Explicit paths are relative to the launch directory.
/// Never canonicalize: a venv is identified by the directory containing its symlink.
pub(crate) fn resolve(path: &Path, cwd: &Path) -> Result<PathBuf> {
    resolve_on_path(path, cwd, std::env::var_os("PATH").as_deref())
}

fn resolve_on_path(path: &Path, cwd: &Path, search: Option<&OsStr>) -> Result<PathBuf> {
    if path.as_os_str().as_encoded_bytes().contains(&b'/') {
        return Ok(std::path::absolute(cwd.join(path))?);
    }
    // Use a conventional system path when PATH is absent; an explicitly empty PATH searches
    // the launch directory. Relative entries likewise resolve against that directory.
    let search = search.unwrap_or_else(|| OsStr::new("/bin:/usr/bin"));
    if !path.as_os_str().is_empty() {
        for dir in std::env::split_paths(search) {
            let candidate = std::path::absolute(cwd.join(dir).join(path))?;
            if candidate.is_file()
                && nix::unistd::access(&candidate, nix::unistd::AccessFlags::X_OK).is_ok()
            {
                return Ok(candidate);
            }
        }
    }
    Err(OutrigError::Configuration(format!(
        "cannot find executable host Python {:?} on PATH {:?}",
        path, search
    )))
}

/// Check the chosen interpreter before installing any requirements. `cwd` is the subprocess's
/// workspace, not the base for executable selection, which uses the caller's launch directory.
pub(crate) async fn select(path: Option<&Path>, cwd: &Path) -> Result<Python> {
    let Some(path) = path else {
        return Ok(Python {
            path: super::payload::host_python().await?,
            native: None,
        });
    };
    let path = resolve(path, Path::new("."))?;
    let native = probe(&path, cwd, PROBE).await?;
    Ok(Python {
        path,
        native: Some(native),
    })
}

async fn probe(path: &Path, cwd: &Path, code: &str) -> Result<String> {
    let fail = |why| OutrigError::Configuration(format!("[host] python {}: {why}", path.display()));
    // Capture in files, not pipes: startup hooks cannot hold an inherited pipe open or make
    // this allocate without bound. The supervised handle owns group cleanup on cancellation.
    let mut stdout = tempfile::tempfile()?;
    let mut stderr = tempfile::tempfile()?;
    let mut command = tokio::process::Command::new(path);
    command
        .args(["-I", "-c", code])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?);
    super::supervisor::supervise(&mut command, super::supervisor::Supervision::default());
    let mut child = super::supervisor::spawn_supervised(command)
        .await
        .map_err(|e| fail(format!("cannot check the interpreter: {e}")))?;
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
        .await
        .map_err(|_| fail("version check timed out".to_string()))?
        .map_err(|e| fail(format!("cannot wait for the version check: {e}")))?;
    if !status.success() {
        stderr.rewind()?;
        let mut text = Vec::new();
        stderr.take(4096).read_to_end(&mut text)?;
        return Err(fail(format!(
            "version check failed: {}",
            String::from_utf8_lossy(&text).trim_end()
        )));
    }
    stdout.rewind()?;
    let mut text = Vec::new();
    stdout.take(16 * 1024 + 1).read_to_end(&mut text)?;
    if text.len() > 16 * 1024 {
        return Err(fail("interpreter metadata exceeds 16 KiB".to_string()));
    }
    let info: serde_json::Value = serde_json::from_slice(&text)
        .map_err(|e| fail(format!("invalid interpreter metadata: {e}")))?;
    if !info.is_object() {
        return Err(fail("interpreter metadata is not an object".to_string()));
    }
    Ok(info.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_search_skips_directories_and_non_executables_and_keeps_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let dirs: Vec<_> = ["directory", "not-executable", "first", "second"]
            .iter()
            .map(|name| {
                let dir = root.path().join(name);
                std::fs::create_dir(&dir).unwrap();
                dir
            })
            .collect();
        std::fs::create_dir(dirs[0].join("python3")).unwrap();
        std::fs::write(dirs[1].join("python3"), "not executable").unwrap();
        std::fs::set_permissions(
            dirs[1].join("python3"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        for dir in &dirs[2..] {
            symlink(std::env::current_exe().unwrap(), dir.join("python3")).unwrap();
        }
        let search = std::env::join_paths(&dirs).unwrap();
        assert_eq!(
            resolve_on_path(Path::new("python3"), root.path(), Some(&search)).unwrap(),
            dirs[2].join("python3")
        );
        let explicit = resolve_on_path(Path::new("./python3"), root.path(), Some(&search)).unwrap();
        assert_eq!(
            explicit,
            root.path().join("python3"),
            "explicit paths never search PATH"
        );
    }

    #[test]
    fn empty_and_relative_path_entries_use_the_launch_directory_and_missing_names_fail() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("bin")).unwrap();
        std::os::unix::fs::symlink(
            std::env::current_exe().unwrap(),
            root.path().join("bin/python3"),
        )
        .unwrap();
        assert_eq!(
            resolve_on_path(Path::new("python3"), root.path(), Some(OsStr::new("bin"))).unwrap(),
            root.path().join("bin/python3")
        );
        std::os::unix::fs::symlink(
            std::env::current_exe().unwrap(),
            root.path().join("python3"),
        )
        .unwrap();
        assert_eq!(
            resolve_on_path(Path::new("python3"), root.path(), Some(OsStr::new(""))).unwrap(),
            root.path().join("python3")
        );
        let error = resolve_on_path(
            Path::new("missing-python"),
            root.path(),
            Some(OsStr::new("bin")),
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("missing-python") && error.contains("PATH") && error.contains("bin"),
            "{error}"
        );
        assert!(resolve_on_path(Path::new(""), root.path(), Some(OsStr::new("bin"))).is_err());
    }

    #[test]
    fn unset_path_reports_the_system_fallback_for_missing_names() {
        let root = tempfile::tempdir().unwrap();
        let error = resolve_on_path(Path::new("outrig-test-missing-python"), root.path(), None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("/bin:/usr/bin"), "{error}");
    }

    #[tokio::test]
    async fn the_static_default_keeps_the_pure_wheel_policy() {
        let cwd = tempfile::tempdir().unwrap();
        let python = select(None, cwd.path()).await.unwrap();
        assert!(python.native.is_none());
        assert_eq!(
            python.path,
            super::super::payload::host_python().await.unwrap()
        );
    }

    #[tokio::test]
    async fn a_selected_symlink_keeps_its_path_and_reports_the_cache_identity() {
        let cwd = tempfile::tempdir().unwrap();
        let path = cwd.path().join("selected-python");
        let payload = super::super::payload::host_python().await.unwrap();
        std::os::unix::fs::symlink(&payload, &path).unwrap();
        let python = select(Some(&path), cwd.path()).await.unwrap();
        assert_eq!(python.path, path);
        let info: serde_json::Value =
            serde_json::from_str(python.native.as_deref().unwrap()).unwrap();
        for field in ["version", "platform", "abi", "cache_tag", "machine", "libc"] {
            assert!(info.get(field).is_some(), "missing {field}: {info}");
        }
    }

    #[tokio::test]
    async fn unsupported_versions_name_the_version_and_the_shared_range() {
        let cwd = tempfile::tempdir().unwrap();
        let python = super::super::payload::host_python().await.unwrap();
        for version in ["(3, 11, 9)", "(3, 14, 0)"] {
            let code = format!("import sys; sys.version_info = {version}\n{PROBE}");
            let error = probe(&python, cwd.path(), &code)
                .await
                .unwrap_err()
                .to_string();
            let dotted = version.trim_matches(['(', ')']).replace(", ", ".");
            assert!(
                error.contains(&dotted) && error.contains(">=3.12,<3.14"),
                "{error}"
            );
        }
    }
}
