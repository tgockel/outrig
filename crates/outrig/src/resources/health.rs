//! A bounded namespace probe. No engine command, shell, or host-namespace stat substitute.
use crate::{nsfork::UserMountNs, proc_pin::ProcPin};
use nix::libc;
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub(super) struct Probe {
    namespaces: UserMountNs,
    paths: Vec<CString>,
    failed: bool,
}
impl Probe {
    pub(super) fn new(pin: &ProcPin, paths: &[PathBuf]) -> io::Result<Self> {
        Ok(Self {
            failed: false,
            namespaces: UserMountNs::open(pin).map_err(|(_, e)| e)?,
            paths: paths
                .iter()
                .map(|p| CString::new(p.as_os_str().as_bytes()).map_err(io::Error::other))
                .collect::<io::Result<_>>()?,
        })
    }
    pub(super) fn check(&mut self) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other(
                "resource health probe is disabled after failure",
            ));
        }
        let mut fds = [-1; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        // All allocation happens before fork; the child uses syscalls and stack buffers only.
        let [user, mount] = self.namespaces.raw_fds();
        let mut keep = [user, mount, write.as_raw_fd()];
        keep.sort_unstable();
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            // Close lifetime/control capabilities BEFORE even setns can block. Keep only
            // the two namespace descriptors and our reply pipe, using precomputed ranges.
            let mut first = 0u32;
            for fd in keep {
                if first < fd as u32
                    && unsafe { libc::syscall(libc::SYS_close_range, first, fd as u32 - 1, 0u32) }
                        < 0
                {
                    unsafe {
                        libc::_exit(1);
                    }
                }
                first = fd as u32 + 1;
            }
            if unsafe { libc::syscall(libc::SYS_close_range, first, u32::MAX, 0u32) } < 0 {
                unsafe {
                    libc::_exit(1);
                }
            }
            let result = self.namespaces.enter().map_err(|(_, e)| e).and_then(|()| {
                // Namespace handles are no longer needed. Close every inherited capability
                // except the reply pipe before potentially blocking in the filesystem.
                let fd = write.as_raw_fd() as u32;
                unsafe {
                    if fd > 0 && libc::syscall(libc::SYS_close_range, 0u32, fd - 1, 0u32) < 0 {
                        return Err(crate::nsfork::errno());
                    }
                    if libc::syscall(libc::SYS_close_range, fd + 1, u32::MAX, 0u32) < 0 {
                        return Err(crate::nsfork::errno());
                    }
                }
                for path in &self.paths {
                    let dir = unsafe {
                        libc::open(
                            path.as_ptr(),
                            libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                        )
                    };
                    if dir < 0 {
                        return Err(crate::nsfork::errno());
                    }
                    // Root getattr has zero TTL and no backing-source I/O. Unlike a
                    // host-side statfs, fstat here must be answered by this FUSE worker.
                    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
                    let n = unsafe { libc::fstat(dir, metadata.as_mut_ptr()) };
                    let e = crate::nsfork::errno();
                    unsafe {
                        libc::close(dir);
                    }
                    if n < 0 {
                        return Err(e);
                    }
                }
                Ok(())
            });
            let code = result.err().unwrap_or(0);
            unsafe {
                libc::write(
                    write.as_raw_fd(),
                    (&code as *const i32).cast(),
                    size_of::<i32>(),
                );
                libc::_exit(0);
            }
        }
        drop(write);
        let deadline = Instant::now() + Duration::from_secs(3);
        let result =
            super::protocol::wait(read.as_raw_fd(), libc::POLLIN, deadline).and_then(|()| {
                let mut code = 0i32;
                let n = unsafe {
                    libc::read(
                        read.as_raw_fd(),
                        (&mut code as *mut i32).cast(),
                        size_of::<i32>(),
                    )
                };
                if n != size_of::<i32>() as isize {
                    return Err(io::Error::other(
                        "resource probe exited without a complete reply",
                    ));
                }
                if code != 0 {
                    return Err(io::Error::from_raw_os_error(code));
                }
                Ok(())
            });
        // We own this unreaped child, so its PID cannot be recycled before this signal.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        while Instant::now() < deadline {
            let reaped = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
            if reaped == pid
                || reaped < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
            {
                self.failed = result.is_err();
                return result;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.failed = true;
        // D-state I/O may prevent even SIGKILL from completing. Reaping is not a shutdown wait.
        std::thread::spawn(move || {
            loop {
                if unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) } >= 0
                    || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
                {
                    break;
                }
            }
        });
        result.and(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "resource probe did not exit",
        )))
    }
}
