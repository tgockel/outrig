//! Entering a container's namespaces from the host to bootstrap its user.
//!
//! A forked child joins them through [`nsfork::UserMountNs`], which owns the
//! forced ordering: user namespace, then the mapped identity (root where
//! available), then the mount namespace.
//!
//! Separate passes, because a forked child of a live tokio process must stay to
//! raw syscalls (see [`crate::nsfork`]) and so cannot parse anything:
//!
//! 1. [`open_user_db`] hands back open descriptors for `/etc/passwd` and
//!    `/etc/group`. The parent can read and append through these descriptors.
//!    Truncation additionally checks current credentials on FUSE filesystems,
//!    so a rewrite runs in another helper inside the same namespaces.
//! 2. [`create_home`] creates and `chown`s the home directory, which cannot be
//!    expressed as a descriptor handed back out.
//! 3. [`UserDb::replace_tail`] rewrites an entry from inside the namespaces
//!    when the chosen home differs from the existing passwd entry.
//!
//! `/etc/shadow` is deliberately not written. Nothing in OutRig authenticates
//! as this user, `getpwnam` never consults shadow, and the entry `useradd`
//! writes is a locked (`!`) password -- so `su` and `sudo` fail identically
//! with or without it. It would also embed a date, which no test could pin.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::fd::{AsRawFd as _, RawFd};
use std::path::Path;

use nix::libc;

use crate::nsfork;
use crate::proc_pin::ProcPin;

/// Where the child stopped. The numbering is the wire format between the
/// child and its parent, so the values are stable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub(super) enum NsStep {
    OpenUserNsFile = 1,
    OpenMountNsFile = 2,
    Fork = 3,
    SetnsUser = 4,
    SetIds = 5,
    SetnsMount = 6,
    OpenPasswd = 7,
    OpenGroup = 8,
    Reply = 9,
    Mkdir = 10,
    Chown = 11,
    OpenHome = 12,
    Truncate = 13,
    Write = 14,
}

impl NsStep {
    /// Every step, in discriminant order -- the one place the wire codes are
    /// listed, so [`NsStep::from_code`] cannot drift from the enum.
    const ALL: [NsStep; 14] = [
        NsStep::OpenUserNsFile,
        NsStep::OpenMountNsFile,
        NsStep::Fork,
        NsStep::SetnsUser,
        NsStep::SetIds,
        NsStep::SetnsMount,
        NsStep::OpenPasswd,
        NsStep::OpenGroup,
        NsStep::Reply,
        NsStep::Mkdir,
        NsStep::Chown,
        NsStep::OpenHome,
        NsStep::Truncate,
        NsStep::Write,
    ];

    fn from_code(code: u32) -> Option<Self> {
        let index = usize::try_from(code).ok()?.checked_sub(1)?;
        NsStep::ALL.get(index).copied()
    }

    /// Human-readable step name, used in error messages.
    pub(super) fn label(self) -> &'static str {
        match self {
            NsStep::OpenUserNsFile => "open /proc/<pid>/ns/user",
            NsStep::OpenMountNsFile => "open /proc/<pid>/ns/mnt",
            NsStep::Fork => "fork",
            NsStep::SetnsUser => "setns(CLONE_NEWUSER)",
            NsStep::SetIds => "setuid/setgid in the container user namespace",
            NsStep::SetnsMount => "setns(CLONE_NEWNS)",
            NsStep::OpenPasswd => "open /etc/passwd",
            NsStep::OpenGroup => "open /etc/group",
            NsStep::Reply => "receive the helper's reply",
            NsStep::Mkdir => "mkdir the home directory",
            NsStep::Chown => "chown the home directory",
            NsStep::OpenHome => "open the home directory",
            NsStep::Truncate => "ftruncate the user database",
            NsStep::Write => "write the user database",
        }
    }

    /// [`label`](Self::label) with the container's PID in place of `<pid>`,
    /// so a failure at `/proc` names the process it looked for.
    pub(super) fn label_for(self, pid: u32) -> String {
        self.label().replace("<pid>", &pid.to_string())
    }
}

impl From<nsfork::NsFile> for NsStep {
    fn from(file: nsfork::NsFile) -> Self {
        match file {
            nsfork::NsFile::User => NsStep::OpenUserNsFile,
            nsfork::NsFile::Mount => NsStep::OpenMountNsFile,
        }
    }
}

impl From<nsfork::EnterStep> for NsStep {
    fn from(step: nsfork::EnterStep) -> Self {
        match step {
            nsfork::EnterStep::SetnsUser => NsStep::SetnsUser,
            nsfork::EnterStep::SetIds => NsStep::SetIds,
            nsfork::EnterStep::SetnsMount => NsStep::SetnsMount,
        }
    }
}

/// A failure entering the namespace or acting inside it. Only the parent
/// builds these: the child reports `(step, errno)`, which is all it can send.
#[derive(Debug)]
pub(super) struct NsError {
    pub(super) step: NsStep,
    pub(super) source: io::Error,
}

impl NsError {
    fn new(step: NsStep, source: io::Error) -> Self {
        Self { step, source }
    }

    fn errno(step: NsStep, errno: i32) -> Self {
        Self::new(step, io::Error::from_raw_os_error(errno))
    }
}

/// A helper that never ran failed at the fork; one that ran but never replied
/// -- killed first, say -- failed at the reply. Either way the error is kept
/// whole: a helper that died has no errno to keep instead.
impl From<nsfork::CollectError> for NsError {
    fn from(err: nsfork::CollectError) -> Self {
        match err {
            nsfork::CollectError::Spawn(e) => NsError::new(NsStep::Fork, e),
            nsfork::CollectError::Reply(e) => NsError::new(NsStep::Reply, e),
        }
    }
}

impl std::fmt::Display for NsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.step.label(), self.source)
    }
}

/// Which of the two databases a handle refers to.
#[derive(Debug, Clone, Copy)]
pub(super) enum Db {
    Passwd,
    Group,
}

impl Db {
    pub(super) fn path(self) -> &'static str {
        match self {
            Db::Passwd => "/etc/passwd",
            Db::Group => "/etc/group",
        }
    }
}

/// The container's user databases, opened inside its mount namespace by a
/// child holding credentials for the mapped identity.
#[derive(Debug)]
pub(super) struct UserDb {
    ns: nsfork::UserMountNs,
    passwd: File,
    group: File,
}

impl UserDb {
    fn file(&self, which: Db) -> &File {
        match which {
            Db::Passwd => &self.passwd,
            Db::Group => &self.group,
        }
    }

    /// Current contents, read from the start without disturbing where the
    /// next append lands (the descriptor carries `O_APPEND`, so writes always
    /// go to the end regardless of this offset).
    pub(super) fn read_raw(&self, which: Db) -> io::Result<Vec<u8>> {
        let mut file = self.file(which);
        file.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// [`UserDb::read_raw`], lossy-decoded: both files are ASCII in every
    /// image that has them, and the lookups only need the ids and names.
    pub(super) fn read(&self, which: Db) -> io::Result<String> {
        Ok(String::from_utf8_lossy(&self.read_raw(which)?).into_owned())
    }

    /// Append `blob` at end of file. Appending in place, rather than writing a
    /// replacement and renaming it over, is what keeps the file's owner and
    /// mode -- a replacement would land owned by whoever wrote it.
    pub(super) fn append(&self, which: Db, blob: &[u8]) -> io::Result<()> {
        let mut file = self.file(which);
        file.write_all(blob)?;
        file.flush()
    }

    /// Replace everything from byte `at` on with `tail`: truncate there, then
    /// append. Still the same inode, so owner and mode survive as they do for
    /// [`UserDb::append`], and nothing before `at` is written at all.
    ///
    /// Unlike an append it is not atomic: until the write lands, a reader sees
    /// the file cut off at `at`, a concurrent append is lost, and a failed
    /// write leaves it cut off for good. So the caller must own the container
    /// and have it to itself. Bootstrap does this only in a container it just
    /// started, before any exec, while the container's one process is its
    /// `sleep`, and a failure there tears the container down.
    pub(super) fn replace_tail(&self, which: Db, at: u64, tail: &[u8]) -> Result<(), NsError> {
        let fd = self.file(which).as_raw_fd();
        let at = libc::off_t::try_from(at)
            .map_err(|_| NsError::errno(NsStep::Truncate, libc::EINVAL))?;
        let (status, _) = nsfork::fork_collect(|sock| {
            if let Err((step, errno)) = self.ns.enter() {
                reply_failure(sock, step.into(), errno);
                return;
            }
            let status = match replace_tail_fd(fd, at, tail) {
                Ok(()) => nsfork::Status::OK,
                Err((step, errno)) => nsfork::Status::failed(step as u32, errno),
            };
            let _ = nsfork::send_status(sock, status, &[]);
        })?;
        check_reply(status)
    }
}

/// Rewrite through an append-mode descriptor while still in its filesystem's
/// namespaces. FUSE permits reads/writes using the opener's credentials, but
/// checks the current caller for setattr (including ftruncate). Passing an fd
/// back to the outer namespace is therefore not enough. Syscalls only: this
/// runs after fork in a multithreaded process.
fn replace_tail_fd(fd: RawFd, at: libc::off_t, mut tail: &[u8]) -> Result<(), (NsStep, i32)> {
    loop {
        if unsafe { libc::ftruncate(fd, at) } == 0 {
            break;
        }
        let errno = nsfork::errno();
        if errno != libc::EINTR {
            return Err((NsStep::Truncate, errno));
        }
    }
    while !tail.is_empty() {
        let n = unsafe { libc::write(fd, tail.as_ptr().cast(), tail.len()) };
        if n < 0 {
            let errno = nsfork::errno();
            if errno != libc::EINTR {
                return Err((NsStep::Write, errno));
            }
        } else if n == 0 {
            return Err((NsStep::Write, libc::EIO));
        } else {
            tail = &tail[n as usize..];
        }
    }
    Ok(())
}

/// Pass 1: open the container's user databases from inside its namespaces.
/// Reads nothing and writes nothing -- on any failure the container is exactly
/// as it was.
pub(super) fn open_user_db(pin: &ProcPin) -> Result<UserDb, NsError> {
    let ns = open_ns(pin)?;
    let passwd = CString::new(Db::Passwd.path()).expect("static path");
    let group = CString::new(Db::Group.path()).expect("static path");

    let (status, fds) = nsfork::fork_collect(|sock| {
        if let Err((step, errno)) = ns.enter() {
            reply_failure(sock, step.into(), errno);
            return;
        }
        // O_RDWR (not O_WRONLY): the parent reads through the same fd.
        let passwd_fd = unsafe { libc::open(passwd.as_ptr(), libc::O_RDWR | libc::O_APPEND) };
        if passwd_fd == -1 {
            reply_failure(sock, NsStep::OpenPasswd, nsfork::errno());
            return;
        }
        let group_fd = unsafe { libc::open(group.as_ptr(), libc::O_RDWR | libc::O_APPEND) };
        if group_fd == -1 {
            reply_failure(sock, NsStep::OpenGroup, nsfork::errno());
            return;
        }
        let _ = nsfork::send_status(sock, nsfork::Status::OK, &[passwd_fd, group_fd]);
    })?;

    check_reply(status)?;
    let mut fds = fds.into_iter();
    match (fds.next(), fds.next()) {
        (Some(passwd), Some(group)) => Ok(UserDb {
            ns,
            passwd: File::from(passwd),
            group: File::from(group),
        }),
        // A success status with the wrong descriptor count can't happen
        // unless the wire protocol changed under us; the fds we did get are
        // owned, so returning drops them.
        _ => Err(NsError::errno(NsStep::Reply, libc::EPROTO)),
    }
}

/// Pass 2: `mkdir -p` the home directory inside the container -- stricter
/// about the home directory itself, see [`make_home`] -- and give it to
/// `uid`:`gid`. Created inside the container's user namespace it would
/// otherwise belong to the container's root. A home that already belongs to
/// them is left as it is.
pub(super) fn create_home(pin: &ProcPin, home: &Path, uid: u32, gid: u32) -> Result<(), NsError> {
    let ns = open_ns(pin)?;
    let dirs = mkdir_p_paths(home)?;
    let overflow = (overflow_id("overflowuid"), overflow_id("overflowgid"));

    let (status, _fds) = nsfork::fork_collect(|sock| {
        if let Err((step, errno)) = ns.enter() {
            reply_failure(sock, step.into(), errno);
            return;
        }
        let status = match make_home(&dirs, uid, gid, overflow) {
            Ok(()) => nsfork::Status::OK,
            Err((step, errno)) => nsfork::Status::failed(step as u32, errno),
        };
        let _ = nsfork::send_status(sock, status, &[]);
    })?;

    check_reply(status)
}

/// Every path [`make_home`] needs, laid out before the fork, outermost first:
/// "/home", then "/home/<user>". This is `mkdir -p`, unrolled.
fn mkdir_p_paths(home: &Path) -> Result<Vec<CString>, NsError> {
    let mut dirs = Vec::new();
    for ancestor in home.ancestors() {
        if ancestor == Path::new("/") || ancestor.as_os_str().is_empty() {
            break;
        }
        dirs.push(cstring(ancestor)?);
    }
    dirs.reverse();
    Ok(dirs)
}

/// Create each of `dirs` in turn, then give the last of them -- the home
/// directory -- to `uid`:`gid`, unless it is theirs already. Runs in the
/// forked child: syscalls only.
///
/// Anything already at an ancestor is fine: `/home` as a symlink to a
/// directory is a normal layout, and a non-directory fails the next `mkdir`
/// with `ENOTDIR`. The home directory itself is where this departs from
/// `mkdir -p`: whatever is there must be a directory, not a file, a FIFO, or
/// a symlink even to a directory. Anything else would be passed off as
/// `$HOME` to every exec, and a symlink would carry the `chown` to wherever it
/// points -- the bind-mounted workspace included. Opening with `O_DIRECTORY |
/// O_NOFOLLOW` and changing ownership through that descriptor settles both in
/// one step, with no window between the check and the `chown`.
///
/// The `chown` is skipped when that descriptor's owner is already `uid`:`gid`
/// ([`owned_by`], given the `overflow` ids): it would change nothing, and it
/// fails with `EROFS` on a home that is a read-only mount -- the image's own
/// `/root` with a tools directory mounted over it, say -- aborting a bootstrap
/// with nothing wrong. Anything not theirs is still handed over, mount or not.
///
/// The `mkdir`s run under a cleared `umask`, restored before returning (#397):
/// a hardened `027` on a base image without `/home` would otherwise leave
/// `mkdir(dir, 0o755)` at `0750 root:root`, untraversable by the very user
/// it is created for. Safe only because this always runs in a freshly
/// forked, single-threaded child -- [`create_home`] guarantees that in
/// production, and the test exercising this below forks one of its own
/// rather than touching the test binary's shared umask directly.
fn make_home(
    dirs: &[CString],
    uid: u32,
    gid: u32,
    overflow: (u32, u32),
) -> Result<(), (NsStep, i32)> {
    let previous_umask = unsafe { libc::umask(0) };
    for dir in dirs {
        let rc = unsafe { libc::mkdir(dir.as_ptr(), 0o755) };
        if rc == -1 && nsfork::errno() != libc::EEXIST {
            let errno = nsfork::errno();
            unsafe { libc::umask(previous_umask) };
            return Err((NsStep::Mkdir, errno));
        }
    }
    unsafe { libc::umask(previous_umask) };
    // Only a home of `/` itself lays out no paths at all.
    let Some(home) = dirs.last() else {
        return Err((NsStep::Mkdir, libc::EINVAL));
    };
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(home.as_ptr(), flags) };
    if fd == -1 {
        return Err((NsStep::OpenHome, nsfork::errno()));
    }
    let result = if !owned_by(fd, uid, gid, overflow) && unsafe { libc::fchown(fd, uid, gid) } == -1
    {
        Err((NsStep::Chown, nsfork::errno()))
    } else {
        Ok(())
    };
    nsfork::close_fd(fd);
    result
}

/// Whether the file open at `fd` already belongs to `uid`:`gid`, as the
/// container's user namespace sees them -- the ids `fchown` takes. A failed
/// `fstat` is a no, which leaves the `chown` to report what is wrong.
///
/// So is a `uid` or `gid` equal to its `overflow` id, the one the kernel
/// shows for an owner the namespace has no mapping for: a user that is
/// itself that id cannot tell its own file from one that belongs to somebody
/// unmapped, and trusting the match would report success for a home it cannot
/// write. The `chown` then decides. Runs in the forked child: syscalls only.
fn owned_by(fd: RawFd, uid: u32, gid: u32, (overflow_uid, overflow_gid): (u32, u32)) -> bool {
    if uid == overflow_uid || gid == overflow_gid {
        return false;
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut st) };
    rc == 0 && st.st_uid == uid && st.st_gid == gid
}

/// The kernel's `overflowuid` or `overflowgid`, per `sysctl`: the id it shows for
/// an owner a user namespace has no mapping for, 65534 unless the host set it.
/// Read in the parent, before the fork: the child is limited to raw syscalls and
/// cannot parse a number.
fn overflow_id(sysctl: &str) -> u32 {
    std::fs::read_to_string(format!("/proc/sys/kernel/{sysctl}"))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(65534)
}

/// The container's namespace files, opened in the parent so that a failure to
/// open them never involves a child at all.
fn open_ns(pin: &ProcPin) -> Result<nsfork::UserMountNs, NsError> {
    nsfork::UserMountNs::open(pin).map_err(|(file, e)| NsError::new(file.into(), e))
}

/// Report `step`, with `errno`, to the parent. Runs in the forked child:
/// syscalls only.
fn reply_failure(sock: RawFd, step: NsStep, errno: i32) {
    nsfork::send_failure(sock, step as u32, errno);
}

fn check_reply(status: nsfork::Status) -> Result<(), NsError> {
    if status.step == 0 {
        return Ok(());
    }
    let step = NsStep::from_code(status.step)
        .ok_or_else(|| NsError::errno(NsStep::Reply, libc::EPROTO))?;
    Err(NsError::errno(step, status.errno))
}

/// A path the child can pass to `mkdir`/`chown`. Fails only on an interior
/// NUL, which a name read out of `/etc/passwd` cannot contain and a
/// [`sanitized`](super::userdb::sanitize_name) one cannot either -- but the
/// name may come from the container's own file, so this stays a `Result`
/// rather than an `expect`.
fn cstring(path: &Path) -> Result<CString, NsError> {
    CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| NsError::errno(NsStep::Mkdir, libc::EINVAL))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_codes_round_trip() {
        for (code, step) in (1u32..).zip(NsStep::ALL) {
            assert_eq!(step as u32, code);
            assert_eq!(NsStep::from_code(code), Some(step));
            assert!(!step.label().is_empty());
        }
        assert!(NsStep::from_code(0).is_none());
        assert!(NsStep::from_code(NsStep::ALL.len() as u32 + 1).is_none());
    }

    /// Entering our *own* namespaces exercises the whole round trip without a
    /// container: the user-namespace join returns EINVAL (already there, not a
    /// failure), and the mount-namespace join then needs CAP_SYS_ADMIN in the
    /// namespace that owns it, which an unprivileged process does not have.
    #[test]
    fn entry_failure_reports_the_step_and_errno() {
        if nix::unistd::Uid::effective().is_root() {
            return; // root can join its own mount namespace; nothing to assert
        }
        let err = open_user_db(&ProcPin::open(std::process::id()).expect("pin ourselves"))
            .expect_err("own mount namespace");
        assert_eq!(err.step, NsStep::SetnsMount, "unexpected step: {err}");
        assert_eq!(err.source.raw_os_error(), Some(libc::EPERM), "{err}");
    }

    /// A helper that died without replying carries no errno; its message has
    /// to survive, and the step is the reply, not the fork that worked (#357).
    #[test]
    fn a_helper_that_never_replied_keeps_its_message() {
        let err = NsError::from(nsfork::CollectError::Reply(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "namespace helper was killed by SIGKILL before reporting a status",
        )));
        assert_eq!(err.step, NsStep::Reply, "{err}");
        let shown = err.to_string();
        assert!(shown.contains("killed by SIGKILL"), "{shown}");
        assert!(!shown.contains("os error 0"), "{shown}");

        let err = NsError::from(nsfork::CollectError::Spawn(io::Error::from_raw_os_error(
            libc::EAGAIN,
        )));
        assert_eq!(err.step, NsStep::Fork, "{err}");
        assert_eq!(err.source.raw_os_error(), Some(libc::EAGAIN), "{err}");
    }

    #[test]
    fn a_missing_container_fails_before_forking() {
        // A reaped process has no namespaces to open, so this stops at the
        // parent's open.
        let mut child = std::process::Command::new("true").spawn().expect("spawn");
        let pin = ProcPin::open(child.id()).expect("pin the child");
        child.wait().expect("reap");
        let err = open_user_db(&pin).expect_err("no such process");
        assert_eq!(err.step, NsStep::OpenUserNsFile);
    }

    /// What the child does once inside the namespaces, run against `home` --
    /// a stand-in for `/home/<user>` under a tempdir -- and giving it to
    /// ourselves, which needs no privilege.
    ///
    /// Runs in a forked child, the same as [`create_home`] runs it, rather
    /// than in-process: [`make_home`] clears the process-wide `umask` for as
    /// long as its `mkdir`s take, and this test binary runs its tests on
    /// several threads at once, any of which may be creating files of its
    /// own at that moment (an image-cache test hashing a fixture's mode
    /// among them, see #397's second report). A fork's umask is its own
    /// copy, invisible to and unaffected by every other thread, so isolating
    /// it there is isolation for the whole test binary, not just this test.
    fn make_home_at(home: &Path) -> Result<(), NsError> {
        make_home_at_under(home, None, own_ids(), NO_OVERFLOW)
    }

    /// An `overflow` for a test that is not about it: `(uid_t)-1` is no one's id,
    /// so no owner can read as it, which is not true of the real `65534` in a
    /// user namespace that maps only the caller.
    const NO_OVERFLOW: (u32, u32) = (u32::MAX, u32::MAX);

    /// [`make_home_at`], additionally setting `umask` in the forked child
    /// before [`make_home`] runs -- a stand-in for a restrictive host shell,
    /// set where only the child can see it -- giving the home to `(uid, gid)`,
    /// and reading an unmapped owner as `overflow`.
    fn make_home_at_under(
        home: &Path,
        umask_override: Option<libc::mode_t>,
        (uid, gid): (u32, u32),
        overflow: (u32, u32),
    ) -> Result<(), NsError> {
        let dirs = mkdir_p_paths(home).expect("paths");

        let (status, _fds) = nsfork::fork_collect(|sock| {
            if let Some(mask) = umask_override {
                unsafe { libc::umask(mask) };
            }
            let status = match make_home(&dirs, uid, gid, overflow) {
                Ok(()) => nsfork::Status::OK,
                Err((step, errno)) => nsfork::Status::failed(step as u32, errno),
            };
            let _ = nsfork::send_status(sock, status, &[]);
        })
        .expect("fork_collect");

        check_reply(status)
    }

    fn own_ids() -> (u32, u32) {
        (
            nix::unistd::getuid().as_raw(),
            nix::unistd::getgid().as_raw(),
        )
    }

    #[test]
    fn an_absent_home_is_created_and_chowned() {
        use std::os::unix::fs::MetadataExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home/dev");
        make_home_at(&home).expect("absent home");
        let meta = std::fs::symlink_metadata(&home).expect("stat home");
        assert!(meta.is_dir());
        assert_eq!((meta.uid(), meta.gid()), own_ids());

        // Finding it already there on a second run is fine.
        make_home_at(&home).expect("existing home");
    }

    /// A home that already belongs to the user it is for is not `chown`ed. A
    /// `chown` that changes nothing still fails with `EROFS` on a read-only
    /// mount, which cannot be made without privilege, so `/proc` stands in: the
    /// one directory every Linux host has that an unprivileged caller does not
    /// own, and so cannot `chown` even to the owner it has (`EPERM`).
    #[test]
    fn a_home_that_already_belongs_to_its_user_is_not_chowned() {
        use std::os::unix::fs::MetadataExt as _;

        let owner = std::fs::metadata("/proc").expect("stat /proc");
        make_home_at_under(
            Path::new("/proc"),
            None,
            (owner.uid(), owner.gid()),
            NO_OVERFLOW,
        )
        .expect("a home owned by the user it is for needs no chown");
    }

    /// An owner that reads as an overflow id may be anyone the namespace has no
    /// mapping for, so for a user or group that is that id it proves nothing: the
    /// `chown` is still tried, and reports what it finds. In a user namespace
    /// mapping one id, `/proc` is such a case, owned by an unmapped root; in the
    /// host's it is root's, so its own ids stand in for overflow ones, one at a
    /// time.
    #[test]
    fn a_home_owned_by_an_overflow_id_is_still_chowned() {
        use std::os::unix::fs::MetadataExt as _;

        if nix::unistd::geteuid().is_root() {
            return; // root may give `/proc` away; there is no failure to see
        }
        let owner = std::fs::metadata("/proc").expect("stat /proc");
        let ids = (owner.uid(), owner.gid());
        for overflow in [(ids.0, NO_OVERFLOW.1), (NO_OVERFLOW.0, ids.1)] {
            let err = make_home_at_under(Path::new("/proc"), None, ids, overflow)
                .expect_err("a match on an overflow id is no proof, and /proc refuses");
            assert_eq!(err.step, NsStep::Chown, "{overflow:?}: {err}");
        }
    }

    /// The skip is for an owner that matches: a home that belongs to someone
    /// else is still handed over, so one the caller may not give away fails at
    /// the `chown`.
    #[test]
    fn a_home_that_belongs_to_another_user_is_still_chowned() {
        if nix::unistd::geteuid().is_root() {
            // Root can give a directory to anyone, so there is no failure to see.
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let (uid, gid) = own_ids();
        let err = make_home_at_under(tmp.path(), None, (uid + 1, gid), NO_OVERFLOW)
            .expect_err("a chown to another user");
        assert_eq!(err.step, NsStep::Chown, "{err}");
        // `EINVAL` where the other user is not mapped, as in a user namespace
        // that maps the caller and no one else.
        let errno = err.source.raw_os_error();
        assert!(matches!(errno, Some(libc::EPERM | libc::EINVAL)), "{err}");
    }

    #[test]
    fn owned_by_wants_both_ids_to_match() {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::MetadataExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = std::fs::File::open(tmp.path()).expect("open the directory");
        let meta = dir.metadata().expect("stat the directory");
        let (uid, gid) = (meta.uid(), meta.gid());

        assert!(owned_by(dir.as_raw_fd(), uid, gid, NO_OVERFLOW));
        assert!(!owned_by(dir.as_raw_fd(), uid + 1, gid, NO_OVERFLOW));
        assert!(!owned_by(dir.as_raw_fd(), uid, gid + 1, NO_OVERFLOW));
        assert!(
            !owned_by(-1, uid, gid, NO_OVERFLOW),
            "a failed fstat is not ownership"
        );
    }

    /// A user or group that is the overflow id cannot tell its own file from an
    /// unmapped owner's, which reads as that id too (#399): either one alone is
    /// enough to make a match no proof.
    #[test]
    fn owned_by_does_not_trust_a_match_on_an_overflow_id() {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::MetadataExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = std::fs::File::open(tmp.path()).expect("open the directory");
        let meta = dir.metadata().expect("stat the directory");
        let (uid, gid) = (meta.uid(), meta.gid());
        let fd = dir.as_raw_fd();

        assert!(owned_by(fd, uid, gid, (u32::MAX, u32::MAX)));
        assert!(owned_by(fd, uid, gid, (uid + 1, gid + 1)));
        assert!(!owned_by(fd, uid, gid, (uid, gid)));
        assert!(!owned_by(fd, uid, gid, (uid, u32::MAX)), "the uid alone");
        assert!(!owned_by(fd, uid, gid, (u32::MAX, gid)), "the gid alone");
    }

    /// The overflow ids are the sysctls' values, and 65534 -- the kernel's own
    /// default -- where a host does not show them.
    #[test]
    fn overflow_ids_are_what_the_kernel_reports() {
        for sysctl in ["overflowuid", "overflowgid"] {
            let reported = std::fs::read_to_string(format!("/proc/sys/kernel/{sysctl}"))
                .map_or(65534, |text| text.trim().parse().expect("a number"));
            assert_eq!(overflow_id(sysctl), reported, "{sysctl}");
        }
    }

    /// A hardened `umask 027` must not survive into the home directory's
    /// mode: `mkdir(dir, 0o755)` with that umask in force yields `0750`,
    /// untraversable by the very user it was created for (#397). The umask
    /// is set where [`make_home_at_under`] forks it, not here, for the
    /// reason given on [`make_home_at`].
    #[test]
    fn a_restrictive_umask_does_not_shrink_the_home_mode() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join("home/dev");

        make_home_at_under(&home, Some(0o027), own_ids(), NO_OVERFLOW)
            .expect("home created under a restrictive umask");

        let mode = std::fs::metadata(&home)
            .expect("stat home")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755, "home mode is {mode:o}, want 0755");
    }

    /// `/home` itself a symlink to a directory is a normal distro layout.
    #[test]
    fn a_symlinked_parent_is_followed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(tmp.path().join("real")).expect("mkdir");
        std::os::unix::fs::symlink(tmp.path().join("real"), tmp.path().join("home"))
            .expect("symlink");
        make_home_at(&tmp.path().join("home/dev")).expect("home under a symlink");
        assert!(tmp.path().join("real/dev").is_dir());
    }

    #[test]
    fn a_home_that_is_not_a_directory_is_refused() {
        use std::os::unix::fs::symlink;

        /// Plants one shape at the given path, and anything it points to
        /// beside it.
        type Plant = fn(&Path);
        let shapes: [(&str, Plant); 5] = [
            ("regular file", |at| std::fs::write(at, "").expect("write")),
            ("fifo", |at| {
                nix::unistd::mkfifo(at, nix::sys::stat::Mode::S_IRWXU).expect("mkfifo");
            }),
            ("symlink to a file", |at| {
                std::fs::write(at.with_file_name("target"), "").expect("write");
                symlink(at.with_file_name("target"), at).expect("symlink");
            }),
            ("symlink to a directory", |at| {
                std::fs::create_dir(at.with_file_name("target")).expect("mkdir");
                symlink(at.with_file_name("target"), at).expect("symlink");
            }),
            ("dangling symlink", |at| {
                symlink(at.with_file_name("nowhere"), at).expect("symlink");
            }),
        ];

        for (shape, plant) in shapes {
            let tmp = tempfile::tempdir().expect("tempdir");
            std::fs::create_dir(tmp.path().join("home")).expect("mkdir");
            let home = tmp.path().join("home/dev");
            plant(&home);
            let planted = std::fs::symlink_metadata(&home).expect("stat").file_type();

            let err = make_home_at(&home).expect_err(shape);
            assert_eq!(err.step, NsStep::OpenHome, "{shape}: {err}");
            let errno = err.source.raw_os_error();
            assert_eq!(errno, Some(libc::ENOTDIR), "{shape}: {err}");
            let after = std::fs::symlink_metadata(&home).expect("stat").file_type();
            assert_eq!(
                after, planted,
                "{shape}: the home path should be left as it was"
            );
        }
    }

    #[test]
    fn replace_tail_rewrites_only_from_the_offset_on_the_same_inode() {
        use std::os::unix::fs::MetadataExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("passwd");
        let head = b"root:x:0:0:root:/root:/bin/sh\n";
        std::fs::write(
            &path,
            [&head[..], b"dev:*:1000:1000::/workspace:/bin/sh\n"].concat(),
        )
        .expect("write");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .expect("open");
        let before = file.metadata().expect("stat");
        let tail = b"dev:*:1000:1000::/home/dev:/bin/sh\n";
        let (status, _) = nsfork::fork_collect(|sock| {
            let status = match replace_tail_fd(file.as_raw_fd(), head.len() as libc::off_t, tail) {
                Ok(()) => nsfork::Status::OK,
                Err((step, errno)) => nsfork::Status::failed(step as u32, errno),
            };
            let _ = nsfork::send_status(sock, status, &[]);
        })
        .expect("fork");
        check_reply(status).expect("replace_tail");
        assert_eq!(
            std::fs::read(&path).expect("read"),
            [&head[..], tail].concat()
        );
        let after = file.metadata().expect("stat");
        assert_eq!(
            (after.ino(), after.uid(), after.gid(), after.mode()),
            (before.ino(), before.uid(), before.gid(), before.mode())
        );
    }

    #[test]
    fn replace_tail_reports_the_failed_syscall() {
        assert_eq!(
            replace_tail_fd(-1, 0, b"tail"),
            Err((NsStep::Truncate, libc::EBADF))
        );
    }

    #[test]
    fn a_parent_that_is_not_a_directory_fails_the_mkdir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("home"), "").expect("write");
        let err = make_home_at(&tmp.path().join("home/dev")).expect_err("file at /home");
        assert_eq!(err.step, NsStep::Mkdir, "{err}");
        assert_eq!(err.source.raw_os_error(), Some(libc::ENOTDIR), "{err}");
    }
}
