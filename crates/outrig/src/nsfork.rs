//! `fork(2)` + `setns(2)` plumbing, shared by the network interceptor and the
//! container user bootstrap.
//!
//! Joining a user namespace requires a single-threaded process, and tokio is
//! long since running by the time either caller needs one. So the work happens
//! in a forked child that talks back over a `SOCK_SEQPACKET` socketpair: an
//! 8-byte status payload, optionally carrying file descriptors as `SCM_RIGHTS`.
//!
//! Everything a child runs must be async-signal-safe. `fork()` in a
//! multi-threaded process gives the child a single thread but every lock the
//! other threads held, so a child that allocates can deadlock on the malloc
//! lock. The helpers here allocate nothing and return
//! [`io::Error::from_raw_os_error`] (which doesn't allocate either) rather than
//! [`io::Error::other`] on the paths a child can reach.
//!
//! A child that acts on a container's files enters it with [`UserMountNs`]: the
//! container's user namespace first -- `setns(CLONE_NEWUSER)` grants a full
//! capability set in the namespace it joins, so the child can use mapped
//! root (or retain its keep-id identity when 0 is unmapped) -- and only then
//! its mount namespace.
//! Joining the mount namespace straight from the host is `EPERM`. What runs
//! there is this process's own code: nothing is `exec`ed, so nothing the
//! container's image holds is ever run.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};

use nix::libc;

use crate::proc_pin::ProcPin;

/// The child's reply. `step` is zero on success; what a non-zero value means
/// is the caller's to define. Travels as `[step: u32, errno: i32]`,
/// little-endian -- a `SCM_RIGHTS` message needs a non-empty payload anyway,
/// so this rides along for free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Status {
    pub(crate) step: u32,
    pub(crate) errno: i32,
}

impl Status {
    pub(crate) const OK: Status = Status { step: 0, errno: 0 };

    pub(crate) fn failed(step: u32, errno: i32) -> Self {
        Self { step, errno }
    }

    fn to_bytes(self) -> [u8; 8] {
        let mut out = [0u8; 8];
        out[..4].copy_from_slice(&self.step.to_le_bytes());
        out[4..].copy_from_slice(&self.errno.to_le_bytes());
        out
    }

    fn from_bytes(b: [u8; 8]) -> Self {
        Self {
            step: u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            errno: i32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        }
    }
}

/// Most descriptors a child may hand back in one message.
pub(crate) const MAX_FDS: usize = 4;

const CTRL_LEN: usize = cmsg_space(size_of::<[RawFd; MAX_FDS]>());

/// `msg_control` is walked as a `cmsghdr`, so the buffer behind it has to be
/// aligned for one -- a bare `[u8; N]` is 1-aligned.
#[repr(C, align(8))]
struct CmsgBuf([u8; CTRL_LEN]);

/// Why [`fork_collect`] has no [`Status`] to hand back.
#[derive(Debug)]
pub(crate) enum CollectError {
    /// The socketpair or the fork failed: no child ever ran.
    Spawn(io::Error),
    /// The child ran, but its reply could not be received, was malformed, or
    /// never came -- it died first.
    Reply(io::Error),
}

impl From<CollectError> for io::Error {
    fn from(err: CollectError) -> Self {
        match err {
            CollectError::Spawn(e) | CollectError::Reply(e) => e,
        }
    }
}

/// The exit status of a child whose closure panicked -- the one Rust gives a
/// process whose `main` panics -- so [`silent_child`] can tell it from one that
/// simply returned.
const PANIC_EXIT: libc::c_int = 101;

/// Run `child` in a forked child process and collect the message it sends back
/// over the socketpair, plus any descriptors attached to it. `child` receives
/// its end of the socket, must send exactly one message (see [`send_status`]),
/// and must stay async-signal-safe. Its exit code carries no result: the parent
/// reads the [`Status`], or an error if the child died without one.
///
/// A panic in `child` ends the child on the spot, exiting with [`PANIC_EXIT`].
/// Unwinding on would drop the caller's values in this copy of the parent -- a
/// `Container` among them -- and carry the copy on wherever the unwind lands,
/// with the socket still open and the parent waiting on it. (A build with
/// `panic = "abort"` has nothing to catch: the child is aborted, and the
/// parent's error names the signal.)
///
/// Errors only when the fork machinery itself failed or the child never
/// replied -- a child that reports a failure through its [`Status`] still
/// returns `Ok`. A child killed before replying is named by its signal, and one
/// that panicked by the panic.
pub(crate) fn fork_collect<F>(child: F) -> Result<(Status, Vec<OwnedFd>), CollectError>
where
    F: FnOnce(RawFd),
{
    let mut sv = [0 as RawFd; 2];
    if unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            sv.as_mut_ptr(),
        )
    } == -1
    {
        return Err(CollectError::Spawn(io::Error::last_os_error()));
    }

    let pid = unsafe { libc::fork() };
    if pid == -1 {
        let err = io::Error::last_os_error();
        close_fd(sv[0]);
        close_fd(sv[1]);
        return Err(CollectError::Spawn(err));
    }

    if pid == 0 {
        close_fd(sv[0]);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| child(sv[1])));
        // `_exit` diverges, so nothing in this frame is ever dropped -- not even
        // the payload of a panic.
        unsafe { libc::_exit(if outcome.is_ok() { 0 } else { PANIC_EXIT }) };
    }

    close_fd(sv[1]);
    let received = recv_status(sv[0]);
    close_fd(sv[0]);

    // Reaping our own child doesn't race tokio's process driver: it only
    // waits on pids it spawned itself.
    // `EINTR` here just means a signal landed before the child changed state;
    // retry rather than leave a zombie behind. Any other failure leaves the
    // status at 0, which reads as a plain exit.
    let mut wait_status = 0;
    loop {
        let rc = unsafe { libc::waitpid(pid, &mut wait_status, 0) };
        if rc != -1 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            break;
        }
    }

    received
        .and_then(|reply| reply.ok_or_else(|| silent_child(wait_status)))
        .map_err(CollectError::Reply)
}

/// The error for a child that closed its socket without replying, naming the
/// signal that killed it, or the panic that ended it, when its `wait_status`
/// says so.
fn silent_child(wait_status: libc::c_int) -> io::Error {
    let message = if libc::WIFSIGNALED(wait_status) {
        let sig = libc::WTERMSIG(wait_status);
        let name = nix::sys::signal::Signal::try_from(sig)
            .map(|s| s.as_str().to_string())
            .unwrap_or_else(|_| format!("signal {sig}"));
        format!("namespace helper was killed by {name} before reporting a status")
    } else if libc::WIFEXITED(wait_status) && libc::WEXITSTATUS(wait_status) == PANIC_EXIT {
        "namespace helper panicked before reporting a status".to_string()
    } else {
        "namespace helper exited without reporting a status".to_string()
    };
    io::Error::new(io::ErrorKind::UnexpectedEof, message)
}

/// Report that the child stopped at `step`, with `errno`, passing nothing
/// back. Safe to call from a forked child.
pub(crate) fn send_failure(sock: RawFd, step: u32, errno: i32) {
    let _ = send_status(sock, Status::failed(step, errno), &[]);
}

/// Send one status message, optionally passing `fds` to the peer. Safe to call
/// from a forked child.
pub(crate) fn send_status(sock: RawFd, payload: Status, fds: &[RawFd]) -> io::Result<()> {
    if fds.len() > MAX_FDS {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }

    let mut bytes = payload.to_bytes();
    let mut iov = libc::iovec {
        iov_base: bytes.as_mut_ptr().cast(),
        iov_len: bytes.len(),
    };
    let mut control = CmsgBuf([0u8; CTRL_LEN]);
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;

    if !fds.is_empty() {
        let data_len = size_of_val(fds);
        msg.msg_control = control.0.as_mut_ptr().cast();
        // `as _` rather than a named type: these two fields are `size_t` in
        // glibc's headers and `socklen_t` in musl's, so naming either one
        // breaks the other libc.
        msg.msg_controllen = CTRL_LEN as _;
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            if cmsg.is_null() {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = cmsg_len(data_len) as _;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg).cast::<u8>(),
                data_len,
            );
            msg.msg_controllen = (*cmsg).cmsg_len;
        }
    }

    if unsafe { libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Receive one status message and the descriptors that came with it, or
/// `None` if the peer closed its end without sending one. The descriptors
/// arrive owned, so a caller that drops them closes them.
fn recv_status(sock: RawFd) -> io::Result<Option<(Status, Vec<OwnedFd>)>> {
    let mut payload = [0u8; 8];
    let mut iov = libc::iovec {
        iov_base: payload.as_mut_ptr().cast(),
        iov_len: payload.len(),
    };
    let mut control = CmsgBuf([0u8; CTRL_LEN]);
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.0.as_mut_ptr().cast();
    msg.msg_controllen = CTRL_LEN as _;

    let n = loop {
        let n = unsafe { libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n == -1 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        break n;
    };
    if n == 0 {
        return Ok(None);
    }

    let status = Status::from_bytes(payload);
    let mut out = Vec::new();
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() {
            return Ok(Some((status, out)));
        }
        if (*cmsg).cmsg_level != libc::SOL_SOCKET || (*cmsg).cmsg_type != libc::SCM_RIGHTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "namespace helper returned unexpected control data",
            ));
        }
        // Widen before the arithmetic for the same reason: `cmsg_len` is
        // `usize`, and on musl the field it is being compared against is not.
        let data_len = ((*cmsg).cmsg_len as usize).saturating_sub(cmsg_len(0));
        let count = data_len / size_of::<RawFd>();
        let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
        for i in 0..count {
            out.push(OwnedFd::from_raw_fd(*data.add(i)));
        }
    }
    Ok(Some((status, out)))
}

/// `setns(2)` as an [`io::Result`]. Safe to call from a forked child.
pub(crate) fn setns_raw(fd: RawFd, nstype: libc::c_int) -> io::Result<()> {
    let rc = unsafe { libc::setns(fd, nstype) };
    if rc == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn close_fd(fd: RawFd) {
    unsafe {
        libc::close(fd);
    }
}

/// The errno of the syscall that just failed. Safe to call from a forked
/// child.
pub(crate) fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// Which of a container's namespace files [`UserMountNs::open`] could not
/// open, in the parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NsFile {
    User,
    Mount,
}

/// Where [`UserMountNs::enter`] stopped, in the child. Each caller maps these
/// onto wire codes of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnterStep {
    SetnsUser,
    SetIds,
    SetnsMount,
}

/// A container's user and mount namespace files, opened in the parent so
/// that a failure to open them never involves a child at all.
#[derive(Debug)]
pub(crate) struct UserMountNs {
    user: File,
    mount: File,
}

impl UserMountNs {
    /// Opens them through `pin`, so they are the pinned process's and nobody
    /// else's, whatever its pid has been handed to since.
    pub(crate) fn open(pin: &ProcPin) -> Result<Self, (NsFile, io::Error)> {
        let user = pin.open_file("ns/user").map_err(|e| (NsFile::User, e))?;
        let mount = pin.open_file("ns/mnt").map_err(|e| (NsFile::Mount, e))?;
        Ok(Self { user, mount })
    }

    /// Descriptors a forked helper must retain when closing unrelated inherited capabilities.
    pub(crate) fn raw_fds(&self) -> [RawFd; 2] {
        [self.user.as_raw_fd(), self.mount.as_raw_fd()]
    }

    /// Join the container's namespaces as its root when mapped. For a rootless
    /// podman nested under keep-id with no subordinate IDs, only the caller's
    /// UID/GID are mapped; the image is unpacked as that user (with
    /// ignore_chown_errors). In that case keep those IDs rather than trying to
    /// switch to an unmapped 0. Runs in the forked child: syscalls only. A
    /// failure carries the errno of the call that failed, before anything else
    /// can overwrite it.
    pub(crate) fn enter(&self) -> Result<(), (EnterStep, i32)> {
        // EINVAL means the container has no user namespace of its own --
        // rootful podman -- so we are already where we need to be and are
        // already root.
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        match setns_raw(self.user.as_raw_fd(), libc::CLONE_NEWUSER) {
            Ok(()) => {
                // Joining grants capabilities in the target namespace. Use
                // root if mapped; EINVAL means 0 is *not* mapped, not that
                // this caller lacks a capability (that would be EPERM). The
                // keep-id mapping retains the caller's original ID instead.
                if unsafe { libc::setgid(0) } == -1
                    && (errno() != libc::EINVAL || unsafe { libc::setgid(gid) } == -1)
                {
                    return Err((EnterStep::SetIds, errno()));
                }
                if unsafe { libc::setuid(0) } == -1
                    && (errno() != libc::EINVAL || unsafe { libc::setuid(uid) } == -1)
                {
                    return Err((EnterStep::SetIds, errno()));
                }
            }
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {}
            Err(e) => return Err((EnterStep::SetnsUser, e.raw_os_error().unwrap_or(0))),
        }
        setns_raw(self.mount.as_raw_fd(), libc::CLONE_NEWNS)
            .map_err(|e| (EnterStep::SetnsMount, e.raw_os_error().unwrap_or(0)))
    }
}

const fn cmsg_align(len: usize) -> usize {
    let align = size_of::<usize>();
    (len + align - 1) & !(align - 1)
}

const fn cmsg_space(data_len: usize) -> usize {
    cmsg_align(size_of::<libc::cmsghdr>()) + cmsg_align(data_len)
}

const fn cmsg_len(data_len: usize) -> usize {
    cmsg_align(size_of::<libc::cmsghdr>()) + data_len
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};

    use super::*;

    #[test]
    fn status_round_trips_step_and_errno() {
        let status = Status::failed(7, libc::EPERM);
        assert_eq!(Status::from_bytes(status.to_bytes()), status);
        assert_eq!(Status::from_bytes(Status::OK.to_bytes()), Status::OK);
    }

    #[test]
    fn fork_collect_carries_status_and_descriptors_back() {
        let (reply, fds) = fork_collect(|sock| {
            // A pipe read end is the cheapest descriptor to hand back.
            let mut pipe = [0 as RawFd; 2];
            if unsafe { libc::pipe(pipe.as_mut_ptr()) } == -1 {
                let _ = send_status(sock, Status::failed(1, 0), &[]);
                return;
            }
            let _ = send_status(sock, Status::OK, &pipe[..1]);
        })
        .expect("fork_collect");

        assert_eq!(reply, Status::OK);
        assert_eq!(fds.len(), 1, "the pipe read end should arrive owned");
    }

    #[test]
    fn fork_collect_opens_the_socketpair_cloexec() {
        // #396: a non-CLOEXEC fd here is inherited by any child the helper's
        // own process forks or execs before its end is closed -- a podman
        // client another task spawns in the fork/close window -- which can
        // then hold the parent's read end open past the helper's own exit.
        let (reply, _fds) = fork_collect(|sock| {
            let flags = unsafe { libc::fcntl(sock, libc::F_GETFD) };
            let cloexec = flags != -1 && flags & libc::FD_CLOEXEC != 0;
            let _ = send_status(sock, Status::failed(0, i32::from(!cloexec)), &[]);
        })
        .expect("fork_collect");

        assert_eq!(reply.errno, 0, "the child's end of the pair is not CLOEXEC");
    }

    #[test]
    fn fork_collect_reports_a_child_failure_without_descriptors() {
        let (reply, fds) = fork_collect(|sock| {
            let _ = send_status(sock, Status::failed(4, libc::EPERM), &[]);
        })
        .expect("fork_collect");

        assert_eq!(reply, Status::failed(4, libc::EPERM));
        assert!(fds.is_empty());
    }

    #[test]
    fn fork_collect_errors_when_the_child_never_replies() {
        let err = fork_collect(|_sock| {}).expect_err("silent child");
        let CollectError::Reply(err) = err else {
            panic!("a silent child is a reply failure: {err:?}");
        };
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(err.to_string().contains("exited without"), "{err}");
    }

    #[test]
    fn fork_collect_names_the_signal_that_killed_a_silent_child() {
        let err = fork_collect(|_sock| unsafe {
            libc::raise(libc::SIGKILL);
        })
        .expect_err("killed child");
        let CollectError::Reply(err) = err else {
            panic!("a killed child is a reply failure: {err:?}");
        };
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(err.to_string().contains("killed by SIGKILL"), "{err}");
    }

    /// Writes a byte to its pipe when dropped in any process but the one that
    /// made it: a stand-in for a destructor of the frames that forked, such as
    /// `Drop for Container`.
    struct DropsInTheChild {
        owner: u32,
        pipe: io::PipeWriter,
    }

    impl Drop for DropsInTheChild {
        fn drop(&mut self) {
            if std::process::id() != self.owner {
                let _ = self.pipe.write_all(b"x");
            }
        }
    }

    /// #272. A panic in the child used to unwind out of `fork_collect` there,
    /// running the caller's destructors in a copy of the process and, where a
    /// runtime caught it, leaving the copy running with the parent waiting on
    /// it.
    ///
    /// The unwind is raised with `resume_unwind`, which does not run the panic
    /// hook: a forked child of this multi-threaded binary can wait forever on a
    /// lock (stderr, the backtrace printer) that another test's thread held at
    /// the fork.
    #[test]
    fn fork_collect_ends_a_child_that_panics_and_names_the_panic() {
        let (mut escaped, pipe) = io::pipe().expect("pipe");
        let caller = DropsInTheChild {
            owner: std::process::id(),
            pipe,
        };

        let err = fork_collect(|_sock| std::panic::resume_unwind(Box::new("injected")))
            .expect_err("a child that panicked sent no reply");
        let CollectError::Reply(err) = err else {
            panic!("a panicked child is a reply failure: {err:?}");
        };
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(err.to_string().contains("panicked"), "{err}");

        // The child is reaped, so dropping this process's end leaves nothing
        // that can still write, and the read ends at whatever the child did.
        drop(caller);
        let mut written = Vec::new();
        escaped.read_to_end(&mut written).expect("read");
        assert!(
            written.is_empty(),
            "the child unwound into the frames of its caller"
        );
    }
}
