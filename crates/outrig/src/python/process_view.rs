//! Host-side observations: no filesystem or thread facts supplied by agent-mutable Python.
use crate::proc_pin::ProcPin;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug)]
pub(crate) struct ProcessView {
    pub(crate) process: Arc<ProcPin>,
    startup_threads: Vec<ProcPin>,
}

fn tasks(process: &ProcPin) -> Result<Vec<ProcPin>, String> {
    process.ensure_live().map_err(|e| e.to_string())?;
    let directory = process.open_file("task").map_err(|e| e.to_string())?;
    let entries = std::fs::read_dir(format!("/proc/self/fd/{}", directory.as_raw_fd()))
        .map_err(|e| e.to_string())?;
    let mut result = Vec::new();
    for (index, entry) in entries.enumerate() {
        if index >= 4096 {
            return Err("native thread inventory exceeds its bound".into());
        }
        let entry = entry.map_err(|e| e.to_string())?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        match process.task(pid).and_then(|pin| {
            pin.ensure_live()?;
            Ok(pin)
        }) {
            Ok(pin) => result.push(pin),
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(nix::libc::ENOENT | nix::libc::ESRCH)
                ) => {}
            Err(error) => return Err(format!("cannot verify native thread {pid}: {error}")),
        }
    }
    process.ensure_live().map_err(|e| e.to_string())?;
    Ok(result)
}

impl ProcessView {
    /// Called only before agent code can run, after the reader thread has started.
    pub(crate) fn startup(process: Arc<ProcPin>) -> Result<Self, String> {
        let startup_threads = tasks(&process)?;
        if !startup_threads
            .iter()
            .any(|thread| thread.pid() == process.pid())
        {
            return Err("the interpreter main thread could not be pinned".into());
        }
        Ok(Self {
            process,
            startup_threads,
        })
    }

    pub(crate) fn native_writers(&self) -> Result<Vec<String>, String> {
        Ok(tasks(&self.process)?
            .into_iter()
            .filter(|current| {
                !self
                    .startup_threads
                    .iter()
                    .any(|startup| startup.pid() == current.pid() && startup.ensure_live().is_ok())
            })
            .map(|thread| {
                format!(
                    "native thread {} is live and not startup-pinned",
                    thread.pid()
                )
            })
            .collect())
    }
}

fn namespace(pin: &ProcPin, kind: &str) -> Result<(u64, u64), String> {
    let metadata = pin
        .open_file(kind)
        .and_then(|file| file.metadata())
        .map_err(|e| e.to_string())?;
    Ok((metadata.dev(), metadata.ino()))
}

/// Resolve a startup PID in the container PID namespace without trusting later Python code.
pub(crate) fn container_process(init: Arc<ProcPin>, inner_pid: u32) -> Result<ProcessView, String> {
    let expected = namespace(&init, "ns/pid")?;
    for entry in std::fs::read_dir("/proc").map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(pin) = ProcPin::open(pid) else {
            continue;
        };
        if namespace(&pin, "ns/pid").ok() != Some(expected) {
            continue;
        }
        let mut status = String::new();
        if pin
            .open_file("status")
            .and_then(|mut file| file.read_to_string(&mut status))
            .is_err()
        {
            continue;
        }
        let found = status.lines().find_map(|line| {
            line.strip_prefix("NSpid:")
                .and_then(|ids| ids.split_whitespace().last())
                .and_then(|id| id.parse::<u32>().ok())
        });
        if found == Some(inner_pid) {
            init.ensure_live().map_err(|e| e.to_string())?;
            return ProcessView::startup(Arc::new(pin));
        }
    }
    Err("the interpreter's startup process could not be verified in its PID namespace".into())
}

pub(crate) struct VerifiedView {
    process: Arc<ProcPin>,
    root: File,
    namespace: (u64, u64),
    mountinfo: Vec<u8>,
    pub(crate) mounts: Vec<PathBuf>,
}

fn mountinfo(process: &ProcPin) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    process
        .open_file("mountinfo")
        .map_err(|e| e.to_string())?
        .take((4 << 20) + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > 4 << 20 {
        return Err("mount inventory exceeds its bound".into());
    }
    Ok(bytes)
}

impl VerifiedView {
    pub(crate) fn read(process: Arc<ProcPin>) -> Result<Self, String> {
        process.ensure_live().map_err(|e| e.to_string())?;
        let namespace = namespace(&process, "ns/mnt")?;
        let root = process.open_file("root").map_err(|e| e.to_string())?;
        let mountinfo = mountinfo(&process)?;
        let mounts = parse_mountinfo(&mountinfo)?;
        let view = Self {
            process,
            root,
            namespace,
            mountinfo,
            mounts,
        };
        view.verify()?;
        Ok(view)
    }

    pub(crate) fn check(&self, path: &Path, host: &std::fs::Metadata) -> Result<(), String> {
        let relative = path.strip_prefix("/").map_err(|e| e.to_string())?;
        let relative = if relative.as_os_str().is_empty() {
            Path::new(".")
        } else {
            relative
        };
        let name =
            std::ffi::CString::new(relative.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
        #[repr(C)]
        struct How {
            flags: u64,
            mode: u64,
            resolve: u64,
        }
        let how = How {
            flags: (nix::libc::O_PATH | nix::libc::O_CLOEXEC) as u64,
            mode: 0,
            resolve: 0x08 | 0x04,
        }; // allow crossing verified container mounts, never symlinks
        // SAFETY: arguments live through the syscall and a successful descriptor is owned.
        let fd = unsafe {
            nix::libc::syscall(
                nix::libc::SYS_openat2,
                self.root.as_raw_fd(),
                name.as_ptr(),
                &how as *const How,
                std::mem::size_of::<How>(),
            )
        };
        if fd < 0 {
            return Err(format!(
                "cannot verify container path {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: the successful syscall returned a fresh descriptor.
        let file = unsafe { File::from_raw_fd(fd as i32) };
        let visible = file.metadata().map_err(|e| e.to_string())?;
        if (visible.dev(), visible.ino(), visible.file_type())
            != (host.dev(), host.ino(), host.file_type())
        {
            return Err(format!(
                "container view of {} does not match the selected host object",
                path.display()
            ));
        }
        Ok(())
    }

    pub(crate) fn verify(&self) -> Result<(), String> {
        self.process.ensure_live().map_err(|e| e.to_string())?;
        if namespace(&self.process, "ns/mnt")? != self.namespace
            || mountinfo(&self.process)? != self.mountinfo
        {
            return Err("the interpreter mount namespace changed during capture".into());
        }
        let current = self
            .process
            .open_file("root")
            .and_then(|file| file.metadata())
            .map_err(|e| e.to_string())?;
        let root = self.root.metadata().map_err(|e| e.to_string())?;
        if (current.dev(), current.ino()) != (root.dev(), root.ino()) {
            return Err("the interpreter root changed during capture".into());
        }
        Ok(())
    }
}

fn parse_mountinfo(bytes: &[u8]) -> Result<Vec<PathBuf>, String> {
    let mut result = Vec::new();
    for line in bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let field = line
            .split(|byte| *byte == b' ')
            .nth(4)
            .ok_or("invalid kernel mount inventory")?;
        let mut decoded = Vec::new();
        let mut index = 0;
        while index < field.len() {
            if field[index] == b'\\' {
                let octal = field
                    .get(index + 1..index + 4)
                    .ok_or("invalid mountpoint escape")?;
                if !octal.iter().all(|byte| (b'0'..=b'7').contains(byte)) {
                    return Err("invalid mountpoint escape".into());
                }
                let value = ((octal[0] - b'0') as u16) * 64
                    + ((octal[1] - b'0') as u16) * 8
                    + (octal[2] - b'0') as u16;
                decoded.push(u8::try_from(value).map_err(|e| e.to_string())?);
                index += 4;
            } else {
                decoded.push(field[index]);
                index += 1;
            }
        }
        use std::os::unix::ffi::OsStringExt;
        let path = PathBuf::from(std::ffi::OsString::from_vec(decoded));
        if !path.is_absolute() {
            return Err("non-absolute kernel mountpoint".into());
        }
        result.push(path);
    }
    if result.is_empty() {
        return Err("empty kernel mount inventory".into());
    }
    Ok(result)
}

pub(crate) struct FrozenProcess {
    process: Arc<ProcPin>,
    signal: std::os::fd::OwnedFd,
    active: bool,
}

impl ProcessView {
    pub(crate) fn freeze(&self) -> Result<FrozenProcess, String> {
        // Open first, then verify the pinned identity: the pidfd can never signal a recycled PID.
        // SAFETY: pidfd_open takes scalar arguments and returns a new owned descriptor.
        let fd = unsafe { nix::libc::syscall(nix::libc::SYS_pidfd_open, self.process.pid(), 0) };
        if fd < 0 {
            return Err(format!(
                "cannot pin interpreter signalling: {}",
                std::io::Error::last_os_error()
            ));
        }
        // SAFETY: the successful syscall returned a fresh descriptor.
        let signal = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) };
        let stat = self.process.stat().map_err(|e| e.to_string())?;
        let state = stat.iter().rposition(|byte| *byte == b')').and_then(|at| {
            stat[at + 1..]
                .iter()
                .copied()
                .find(|byte| !byte.is_ascii_whitespace())
        });
        if matches!(state, Some(b'T' | b't')) {
            return Err("interpreter is already stopped outside this save".into());
        }
        let mut hold = FrozenProcess {
            process: self.process.clone(),
            signal,
            active: false,
        };
        hold.send(nix::libc::SIGSTOP)?;
        hold.active = true;
        Ok(hold)
    }
}

impl FrozenProcess {
    fn send(&self, signal: i32) -> Result<(), String> {
        // SAFETY: the pidfd is owned; a null siginfo requests ordinary process-directed delivery.
        let result = unsafe {
            nix::libc::syscall(
                nix::libc::SYS_pidfd_send_signal,
                self.signal.as_raw_fd(),
                signal,
                std::ptr::null::<nix::libc::siginfo_t>(),
                0,
            )
        };
        if result < 0 {
            Err(format!(
                "interpreter execution control failed: {}",
                std::io::Error::last_os_error()
            ))
        } else {
            Ok(())
        }
    }

    pub(crate) async fn stopped(&self, end: tokio::time::Instant) -> Result<(), String> {
        loop {
            let mut all = true;
            for task in tasks(&self.process)? {
                let stat = task.stat().map_err(|e| e.to_string())?;
                let state = stat.iter().rposition(|byte| *byte == b')').and_then(|at| {
                    stat[at + 1..]
                        .iter()
                        .copied()
                        .find(|byte| !byte.is_ascii_whitespace())
                });
                all &= matches!(state, Some(b'T' | b'Z' | b'X'));
            }
            if all {
                return Ok(());
            }
            if tokio::time::Instant::now() >= end {
                return Err("the interpreter did not establish a stopped execution barrier".into());
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    }

    pub(crate) fn resume(&mut self) -> Result<(), String> {
        if self.active {
            self.send(nix::libc::SIGCONT)?;
            self.active = false;
        }
        Ok(())
    }
}
impl Drop for FrozenProcess {
    fn drop(&mut self) {
        let _ = self.resume();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_kernel_view_rejects_a_selected_path_with_different_host_identity() {
        let root = tempfile::tempdir().unwrap();
        let visible = root.path().join("selected");
        let hidden = root.path().join("hidden");
        std::fs::write(&visible, "visible bytes").unwrap();
        std::fs::write(&hidden, "hidden bytes").unwrap();
        let view =
            VerifiedView::read(Arc::new(ProcPin::open(std::process::id()).unwrap())).unwrap();
        assert!(
            view.check(&visible, &std::fs::metadata(&visible).unwrap())
                .is_ok()
        );
        assert!(
            view.check(&visible, &std::fs::metadata(&hidden).unwrap())
                .unwrap_err()
                .contains("does not match")
        );
        // The selection may itself be a mountpoint: root equality never skips identity checks.
        let hostname = Path::new("/etc/hostname");
        if hostname.exists() {
            assert!(
                view.check(hostname, &std::fs::metadata(&hidden).unwrap())
                    .is_err()
            );
        }
    }

    #[test]
    fn kernel_mountinfo_escapes_are_decoded_without_python() {
        let roots = parse_mountinfo(
            b"1 0 1:1 / / rw - ext4 dev rw\n2 1 1:2 / /space\\040name rw - tmpfs dev rw\n",
        )
        .unwrap();
        assert_eq!(roots, [PathBuf::from("/"), PathBuf::from("/space name")]);
    }
}
