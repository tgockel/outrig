//! The optional static keepalive, owned by the container rather than a session:
//! low-level library starts need it too, and a held start needs its host path
//! until release. A private directory avoids rewriting a running executable.

use std::io;
use std::mem::MaybeUninit;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use nix::libc;
use nix::sys::statvfs::{FsFlags, statvfs};

use crate::error::{IoPathExt, Result};

const BYTES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/outrig-pause"));
pub(super) const MOUNT: &str = "/outrig-pause";

pub(super) fn is_available() -> bool {
    !BYTES.is_empty()
}

#[derive(Debug)]
pub(super) struct Helper(tempfile::TempDir);

impl Helper {
    /// Decline the helper when staging fails or storage is noexec. This is
    /// optional launch machinery, not a new requirement on legacy images.
    /// Only staging errors are caught here; image inspection and mount
    /// validation still belong to the caller and remain fatal.
    pub(super) fn materialize() -> Option<Self> {
        Self::materialize_in(Path::new("/tmp"))
    }

    fn materialize_in(parent: &Path) -> Option<Self> {
        Self::try_materialize_in(parent).unwrap_or_else(|error| {
            tracing::warn!(target: "outrig::container",
                "could not stage outrig-pause: {error}; using the image's sleep infinity instead");
            None
        })
    }

    fn try_materialize_in(parent: &Path) -> Result<Option<Self>> {
        let dir = private_directory(parent)?;
        let stat = statvfs(dir.path())
            .map_err(std::io::Error::from)
            .path_ctx("inspect the filesystem of", dir.path())?;
        if stat.flags().contains(FsFlags::ST_NOEXEC) {
            tracing::warn!(target: "outrig::container",
                "{} is mounted noexec; using the image's sleep infinity instead of outrig-pause",
                parent.display());
            return Ok(None);
        }
        let helper = Self(dir);
        let path = helper.path();
        check_file_size_limit(BYTES.len()).path_ctx("check file-size limit for", &path)?;
        std::fs::write(&path, BYTES).path_ctx("write", &path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .path_ctx("set permissions on", &path)?;
        Ok(Some(helper))
    }

    pub(super) fn path(&self) -> std::path::PathBuf {
        self.0.path().join("outrig-pause")
    }
}

/// A write past the soft limit sends SIGXFSZ, whose default action kills the
/// embedding process before a write error can select the fallback. Query just
/// before each write; do not raise the caller's limit or change signal handling.
fn check_file_size_limit(len: usize) -> io::Result<()> {
    let mut limit = MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: the resource is valid and `limit` is writable for the full struct.
    if unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, limit.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: getrlimit succeeded and initialized the struct.
    let soft = unsafe { limit.assume_init() }.rlim_cur;
    if soft != libc::RLIM_INFINITY && len as u128 > soft as u128 {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!(
                "helper needs {len} bytes, exceeding soft RLIMIT_FSIZE of {soft} bytes; \
             writing it would send SIGXFSZ"
            ),
        ));
    }
    Ok(())
}

/// Set permissions at mkdir, not afterwards: even a permissive umask must
/// never expose a directory in which another group member can replace files.
fn private_directory(parent: &Path) -> Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix("outrig-pause-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .path_ctx("create pause helper directory in", parent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn helper_directory_stays_private_with_a_shared_group_umask() {
        const CHILD: &str = "OUTRIG_PAUSE_UMASK_TEST";
        if std::env::var_os(CHILD).is_some() {
            // Only this subprocess changes its process-wide umask.
            nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o002));
            let dir = private_directory(Path::new("/tmp")).unwrap();
            assert_eq!(
                std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777,
                0o700
            );
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                concat!(
                    module_path!(),
                    "::helper_directory_stays_private_with_a_shared_group_umask"
                )
                .trim_start_matches("outrig::"),
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[test]
    fn file_size_limit_selects_fallback_without_sigxfsz() {
        use nix::sys::resource::{Resource, getrlimit};
        use std::os::unix::process::{CommandExt, ExitStatusExt};

        const CHILD: &str = "OUTRIG_PAUSE_FSIZE_TEST";
        if !is_available() {
            eprintln!("no embedded helper to test against the file-size limit");
            return;
        }
        if let Some(parent) = std::env::var_os(CHILD) {
            let parent = Path::new(&parent);
            let before = getrlimit(Resource::RLIMIT_FSIZE).unwrap();
            let fits = before.0 == libc::RLIM_INFINITY || BYTES.len() as u128 <= before.0 as u128;
            let helper = Helper::materialize_in(parent);
            assert_eq!(
                helper.is_some(),
                fits,
                "limit {:?}, helper {} bytes",
                before,
                BYTES.len()
            );
            if let Some(helper) = &helper {
                assert_eq!(std::fs::read(helper.path()).unwrap(), BYTES);
            }
            drop(helper);
            assert_eq!(std::fs::read_dir(parent).unwrap().count(), 0);
            assert_eq!(getrlimit(Resource::RLIMIT_FSIZE).unwrap(), before);
            return;
        }

        let exe = std::env::current_exe().unwrap();
        // The test executable's filesystem permits execution even when /tmp
        // is noexec, which must not mask this test's file-size decision.
        let parent = private_directory(exe.parent().unwrap()).unwrap();
        let (_, hard) = getrlimit(Resource::RLIMIT_FSIZE).unwrap();
        let size = BYTES.len() as libc::rlim_t;
        for soft in [0, size - 1, size, libc::RLIM_INFINITY] {
            if hard != libc::RLIM_INFINITY && soft > hard {
                eprintln!("inherited hard limit {hard} prevents testing soft limit {soft}");
                continue;
            }
            let mut child = std::process::Command::new(&exe);
            child
                .args([
                    "--exact",
                    "container::pause::tests::file_size_limit_selects_fallback_without_sigxfsz",
                    "--nocapture",
                ])
                .env(CHILD, parent.path());
            // SAFETY: these async-signal-safe calls affect only the child,
            // before exec; the parent's limits and signal disposition stay put.
            unsafe {
                child.pre_exec(move || {
                    let limit = libc::rlimit {
                        rlim_cur: soft,
                        rlim_max: hard,
                    };
                    if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
                    Ok(())
                });
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "soft limit {soft}: child signal {:?} (SIGXFSZ={}), stdout={} stderr={}",
                output.status.signal(),
                libc::SIGXFSZ,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn helper_staging_errors_select_the_legacy_command() {
        let dir = private_directory(Path::new("/tmp")).unwrap();
        let missing = dir.path().join("missing");
        let not_directory = dir.path().join("file");
        std::fs::write(&not_directory, "keep this file").unwrap();
        for parent in [&missing, &not_directory] {
            // Confirm these are actual staging errors, not noexec declines.
            assert!(Helper::try_materialize_in(parent).is_err());
            assert!(Helper::materialize_in(parent).is_none());
        }
        assert!(!missing.exists());
        assert_eq!(
            std::fs::read_to_string(not_directory).unwrap(),
            "keep this file"
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn noexec_backing_storage_selects_the_legacy_command_and_leaves_no_helper() {
        let parent = Path::new("/dev/shm");
        let Ok(stat) = statvfs(parent) else {
            eprintln!("no /dev/shm for the noexec test");
            return;
        };
        if !stat.flags().contains(FsFlags::ST_NOEXEC) {
            eprintln!("/dev/shm is executable; no noexec filesystem to test");
            return;
        }
        let dir = private_directory(parent).unwrap();
        assert!(Helper::materialize_in(dir.path()).is_none());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn embedded_helper_is_static_executable_and_exits_on_sigterm() {
        // Other namespace tests fork without exec. If they inherit this test's
        // briefly open writer, exec can see ETXTBSY even after we close it.
        // Materialize and execute in a child with no unrelated forking threads.
        const CHILD: &str = "OUTRIG_PAUSE_SIGNAL_TEST";
        if std::env::var_os(CHILD).is_none() {
            let output = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "container::pause::tests::embedded_helper_is_static_executable_and_exits_on_sigterm", "--nocapture"])
                .env(CHILD, "1").output().await.unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        if !is_available() {
            eprintln!("no musl pause helper in this build");
            return;
        }
        assert!(matches!(
            crate::container::enter::elf::elf_interp(BYTES, |_, _| Vec::new()),
            Ok(crate::container::enter::elf::ElfKind::Static)
        ));
        let Some(helper) = Helper::materialize() else {
            eprintln!("no executable backing storage for pause helper");
            return;
        };
        let path = helper.path();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let mut child = tokio::process::Command::new(&path)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        // Wait for installed handlers, rather than racing startup with a sleep.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
                let caught = status
                    .lines()
                    .find_map(|line| line.strip_prefix("SigCgt:"))
                    .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
                    .unwrap();
                if caught & (1 << (15 - 1)) != 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("helper installed SIGTERM handler");
        assert!(child.try_wait().unwrap().is_none());
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid as i32),
            nix::sys::signal::Signal::SIGTERM,
        )
        .unwrap();
        let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .expect("SIGTERM exits without a grace timeout")
            .unwrap();
        assert!(status.success(), "{status}");
        drop(helper);
        assert!(!path.exists());
    }
}
