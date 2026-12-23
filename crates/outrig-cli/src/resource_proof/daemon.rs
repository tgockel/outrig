//! A deliberately tiny filesystem: one pinned fixture directory, one revocable generation,
//! one added entry. No union, source admission API, audit, or production recovery policy.
use std::ffi::{CString, OsStr};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, bail, ensure};
use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    InitFlags, KernelConfig, LockOwner, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory,
    ReplyEntry, ReplyOpen, Request, Session, SessionACL,
};
use nix::libc;

use super::{read_frame, reply};

const FILE: INodeNo = INodeNo(2);
const ADDED: INodeNo = INodeNo(3);
const DENIED: INodeNo = INodeNo(4);
const HEALTH: INodeNo = INodeNo(5);

#[derive(Default)]
struct Catalog {
    added: bool,
    revoked: bool,
    revision: u64,
}
struct Fixture {
    source: File,
    catalog: Arc<Mutex<Catalog>>,
}

fn attr(ino: INodeNo) -> FileAttr {
    let dir = ino == INodeNo::ROOT;
    FileAttr {
        ino,
        size: if dir {
            0
        } else if ino == HEALTH {
            2
        } else {
            4096
        },
        blocks: 8,
        atime: SystemTime::UNIX_EPOCH,
        mtime: SystemTime::UNIX_EPOCH,
        ctime: SystemTime::UNIX_EPOCH,
        crtime: SystemTime::UNIX_EPOCH,
        kind: if dir {
            FileType::Directory
        } else {
            FileType::RegularFile
        },
        perm: if dir { 0o555 } else { 0o444 },
        nlink: 1,
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

impl Filesystem for Fixture {
    fn init(&mut self, _: &Request, config: &mut KernelConfig) -> io::Result<()> {
        config.remove_capabilities(InitFlags::FUSE_DIRECT_IO_ALLOW_MMAP);
        Ok(())
    }
    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let catalog = self.catalog.lock().unwrap();
        let ino = if parent != INodeNo::ROOT {
            None
        } else if name == "health" {
            Some(HEALTH)
        } else if catalog.revoked {
            None
        } else if name == "file" {
            Some(FILE)
        } else if name == "added" && catalog.added {
            Some(ADDED)
        } else if name == "denied" {
            Some(DENIED)
        } else {
            None
        };
        match ino {
            Some(ino) => reply.entry(&Duration::ZERO, &attr(ino), Generation(1)),
            // An ENOENT reply carries no negative-cache entry, unlike an entry with ino=0.
            None => reply.error(Errno::ENOENT),
        }
    }
    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        if ino != INodeNo::ROOT && ino != HEALTH && self.catalog.lock().unwrap().revoked {
            reply.error(Errno::ESTALE);
        } else {
            reply.attr(&Duration::ZERO, &attr(ino));
        }
    }
    fn open(&self, _: &Request, ino: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        if flags.0 & libc::O_ACCMODE != libc::O_RDONLY {
            reply.error(Errno::EROFS);
        } else if ino != HEALTH && self.catalog.lock().unwrap().revoked {
            reply.error(Errno::ESTALE);
        } else {
            reply.opened(FileHandle(ino.0), FopenFlags::FOPEN_DIRECT_IO);
        }
    }
    fn read(
        &self,
        _: &Request,
        ino: INodeNo,
        _: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let catalog = self.catalog.lock().unwrap();
        if ino == HEALTH {
            let start = offset.min(2) as usize;
            let end = (start + size as usize).min(2);
            reply.data(&b"ok"[start..end]);
            return;
        }
        if catalog.revoked {
            reply.error(Errno::ESTALE);
            return;
        }
        let name = match ino {
            FILE => c"file",
            ADDED => c"added",
            DENIED => c"denied",
            _ => {
                reply.error(Errno::ENOENT);
                return;
            }
        };
        // Open after dropping capabilities: a namespace-root daemon must not bypass DAC.
        // The fixed fixture names are not a source-admission implementation.
        let fd = unsafe {
            libc::openat(
                self.source.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            reply.error(Errno::from_i32(
                io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO),
            ));
            return;
        }
        let file = unsafe { File::from_raw_fd(fd) };
        use std::os::unix::fs::FileExt as _;
        let mut bytes = vec![0; (size as usize).min(4096)];
        match file.read_at(&mut bytes, offset) {
            Ok(n) => reply.data(&bytes[..n]),
            Err(e) => reply.error(Errno::from_i32(e.raw_os_error().unwrap_or(libc::EIO))),
        }
    }
    fn opendir(&self, _: &Request, _: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        reply.opened(
            FileHandle(self.catalog.lock().unwrap().revision),
            FopenFlags::empty(),
        );
    }
    fn readdir(
        &self,
        _: &Request,
        _: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let catalog = self.catalog.lock().unwrap();
        if fh.0 != catalog.revision {
            reply.error(Errno::ESTALE);
            return;
        }
        let mut entries = vec![
            (INodeNo::ROOT, FileType::Directory, "."),
            (INodeNo::ROOT, FileType::Directory, ".."),
        ];
        if !catalog.revoked {
            if catalog.added {
                entries.push((ADDED, FileType::RegularFile, "added"));
            }
            entries.push((DENIED, FileType::RegularFile, "denied"));
            entries.push((FILE, FileType::RegularFile, "file"));
        }
        entries.push((HEALTH, FileType::RegularFile, "health"));
        for (i, (ino, kind, name)) in entries.into_iter().enumerate().skip(offset as usize) {
            if reply.add(ino, (i + 1) as u64, kind, name) {
                break;
            }
        }
        reply.ok();
    }
}

/// Applies to the only thread, before starting the FUSE loop. Dropping only effective caps is
/// insufficient: record and test permitted, inheritable, bounding and ambient sets too.
fn drop_authority() -> anyhow::Result<()> {
    let last: i32 = std::fs::read_to_string("/proc/sys/kernel/cap_last_cap")?
        .trim()
        .parse()?;
    ensure!(last < 64, "unrecognized capability ABI");
    for cap in 0..=last {
        if unsafe { libc::prctl(libc::PR_CAPBSET_DROP, cap, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let header = Header {
        version: 0x20080522,
        pid: 0,
    };
    let data = [Data {
        effective: 0,
        permitted: 0,
        inheritable: 0,
    }; 2];
    if unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

pub(super) fn run(
    nonce: &str,
    mount: &Path,
    source: &Path,
    allow_other: bool,
) -> anyhow::Result<()> {
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "must launch through local rootless podman unshare"
    );
    // A malformed bootstrap cannot leave a mount. The runner owns a finite bootstrap deadline.
    let mut input = io::BufReader::new(io::stdin());
    ensure!(
        read_frame(&mut input, nonce)?.is_some_and(|f| f.op == "hello"),
        "missing hello"
    );
    reply(nonce, "hello")?; // actual PID, before any mount operation
    ensure!(
        read_frame(&mut input, nonce)?.is_some_and(|f| f.op == "mount"),
        "missing mount authorization"
    );
    let source = OpenOptions::new().read(true).open(source)?;
    ensure!(
        source.metadata()?.is_dir(),
        "fixture source is not a directory"
    );
    let fd = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")?;
    let path = CString::new(mount.as_os_str().as_bytes())?;
    let opts = CString::new(format!(
        "fd={},rootmode=40000,user_id=0,group_id=0,default_permissions{}",
        fd.as_raw_fd(),
        if allow_other { ",allow_other" } else { "" }
    ))?;
    let name = CString::new(format!("outrig-resource-proof-{nonce}"))?;
    // Do not use Session::new/spawn_mount or an auto-unmount helper. The runner records this
    // location before launch; every exit after mount leaves it there for explicit recovery.
    if unsafe {
        libc::mount(
            name.as_ptr(),
            path.as_ptr(),
            c"fuse".as_ptr(),
            libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            opts.as_ptr().cast(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error().into());
    }
    drop_authority().context("drop daemon authority")?;
    let catalog = Arc::new(Mutex::new(Catalog::default()));
    let session = Session::from_fd(
        Fixture {
            source,
            catalog: catalog.clone(),
        },
        fd.into(),
        if allow_other {
            SessionACL::All
        } else {
            SessionACL::Owner
        },
        Config::default(),
    )?;
    let notifier = session.notifier();
    std::thread::spawn(move || {
        if let Err(e) = session.run() {
            eprintln!("resource proof FUSE loop: {e}");
        }
        // No unmount or indefinitely blocked control read if the kernel ends the session.
        std::process::exit(1);
    });
    reply(nonce, "ready")?;
    while let Some(frame) = read_frame(&mut input, nonce)? {
        match frame.op.as_str() {
            "add" => {
                let mut c = catalog.lock().unwrap();
                ensure!(!c.added && !c.revoked, "addition is not repeatable");
                c.added = true;
                c.revision += 1;
            }
            "revoke" => {
                {
                    let mut c = catalog.lock().unwrap();
                    ensure!(!c.revoked, "revocation is not repeatable");
                    c.revoked = true;
                    c.revision += 1;
                }
                // Never hold the catalog lock while the kernel waits for an in-flight read.
                for ino in [FILE, ADDED, DENIED] {
                    notifier.inval_inode(ino, 0, 0)?;
                }
            }
            "stop" => return Ok(()),
            _ => bail!("unknown proof operation"),
        }
        reply(nonce, &frame.op)?;
    }
    // Private supervisor-lifetime pipe closed. Close /dev/fuse on process exit; leave the mount.
    Ok(())
}
