//! One host process, one inherited capability, multiple fd-only FUSE sessions.
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use fuser::{Config, INodeNo, Session, SessionACL};
use nix::libc;
use serde::{Deserialize, Serialize};

use super::catalog::PreparedSource;
use super::filesystem::{ResourceFs, State};
use super::protocol::{BUDGET, Channel};
use super::{RequesterClass, ResourceSpec, SourceAdmission, SourceId};

mod lifetime;
use lifetime::Lifetime;

pub(super) const MAX_SLOTS: usize = 32;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Bootstrap {
    pub(super) session_dir: PathBuf,
    pub(super) log_dir: PathBuf,
    pub(super) runtime_dir: PathBuf,
    pub(super) mount_dir: PathBuf,
    pub(super) slots: Vec<String>,
    pub(super) host_uid: u32,
    pub(super) host_gid: u32,
    pub(super) uid: u32,
    pub(super) gid: u32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Command {
    Mount(Bootstrap),
    Add {
        slot: String,
        id: u64,
        revision: u64,
        class: u8,
    },
    Remove {
        id: u64,
    },
    Ping,
    Stop,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reply {
    pub(super) revision: u64,
    pub(super) pid: u32,
    pub(super) error: Option<String>,
}
impl Reply {
    fn success(revision: u64) -> Self {
        Self {
            revision,
            pid: std::process::id(),
            error: None,
        }
    }
}

pub(super) fn class(class: u8) -> io::Result<RequesterClass> {
    match class {
        0 => Ok(RequesterClass::Seed),
        1 => Ok(RequesterClass::Human),
        2 => Ok(RequesterClass::Agent),
        _ => Err(io::Error::other("invalid requester class")),
    }
}

/// Run only in the explicit host helper entry point, before any runtime or threads exist.
/// The launcher must place the private SOCK_SEQPACKET endpoint on stdin, through local
/// rootless `podman unshare`. This function exits the process; it never unmounts anything.
/// Embedders must not call it in a supervisor or container. The wire format is private.
#[doc(hidden)]
pub fn run_resource_daemon(nonce: &str) -> ! {
    let result = run(nonce);
    if let Err(e) = &result {
        eprintln!("resource daemon: {e}");
    }
    std::process::exit(if result.is_ok() { 0 } else { 1 })
}

fn run(nonce: &str) -> io::Result<()> {
    // A stdio socket survives the Podman wrapper without ambient inherited FD discovery.
    let fd = nix::unistd::dup(std::io::stdin())?;
    let channel = Arc::new(Channel::new(fd, nonce)?);
    if unsafe { libc::geteuid() } != 0 {
        return Err(io::Error::other(
            "resource daemon requires local rootless podman unshare",
        ));
    }
    if std::fs::read_to_string("/sys/fs/selinux/enforce").is_ok_and(|s| s.trim() == "1") {
        return Err(io::Error::other(
            "enforced SELinux resource backend is not yet proved",
        ));
    }
    channel.send(
        0,
        &Reply::success(0),
        Some(&File::open("/proc/self")?),
        Instant::now() + BUDGET,
    )?;
    // Nothing may mount before the supervisor has pinned this process and authorized it.
    let (Command::Mount(bootstrap), descriptor) = channel.receive(1, Instant::now() + BUDGET)?
    else {
        return Err(io::Error::other("expected resource mount authorization"));
    };
    let supervisor =
        descriptor.ok_or_else(|| io::Error::other("bootstrap requires the supervisor pidfd"))?;
    // Signal zero validates the capability and that its owner still lives; it sends no signal.
    if unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            supervisor.as_raw_fd(),
            0,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    let lifetime = Lifetime::new(channel.clone(), supervisor, bootstrap_budget());
    lifetime.start_monitor()?;
    lifetime.before_mount()?;
    if bootstrap.slots.is_empty() || bootstrap.slots.len() > MAX_SLOTS {
        return Err(io::Error::other("invalid resource bootstrap"));
    }
    for path in [
        &bootstrap.session_dir,
        &bootstrap.log_dir,
        &bootstrap.runtime_dir,
        &bootstrap.mount_dir,
    ] {
        if !path.is_absolute()
            || path.as_os_str().len() > 4096
            || path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            return Err(io::Error::other("invalid resource bootstrap path"));
        }
    }
    if !bootstrap.mount_dir.starts_with(&bootstrap.session_dir) {
        return Err(io::Error::other(
            "mount directory must be inside protected session state",
        ));
    }
    for (map, host) in [
        ("/proc/self/uid_map", bootstrap.host_uid),
        ("/proc/self/gid_map", bootstrap.host_gid),
    ] {
        let text = std::fs::read_to_string(map)?;
        let mapped = text.lines().any(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            fields.len() == 3
                && fields[0] == "0"
                && fields[1].parse::<u32>() == Ok(host)
                && fields[2] == "1"
        });
        if !mapped || host == 0 {
            return Err(io::Error::other(
                "unsupported resource user namespace mapping",
            ));
        }
    }
    let specs = bootstrap
        .slots
        .iter()
        .map(|name| {
            ResourceSpec::new(name, format!("/resources/{name}"), vec![], Path::new("/"))
                .map_err(io::Error::other)
        })
        .collect::<io::Result<Vec<_>>>()?;
    #[cfg(test)]
    tests::pause_bootstrap("admission");
    lifetime.before_mount()?;
    let admission = SourceAdmission::new(
        &Default::default(),
        &bootstrap.session_dir,
        &bootstrap.log_dir,
        &bootstrap.runtime_dir,
    )?;
    let state = Arc::new(Mutex::new(State::new(&specs)?));
    let mut sessions = Vec::new();
    let mut notifiers = BTreeMap::new();
    // Only the lifetime monitor exists during setup, and it drops its own capabilities.
    // Keep mount authority on this thread until all mounts exist; then drop it before serving.
    for spec in &specs {
        #[cfg(test)]
        tests::pause_bootstrap(spec.name());
        lifetime.before_mount()?;
        let fd = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/fuse")?;
        let target = super::admission::pin(&bootstrap.mount_dir.join(spec.name()))?;
        let path = CString::new(format!("/proc/self/fd/{}", target.as_raw_fd())).unwrap();
        let options = CString::new(format!(
            "fd={},rootmode=40000,user_id={},group_id={},default_permissions,allow_other",
            fd.as_raw_fd(),
            bootstrap.uid,
            bootstrap.gid
        ))
        .unwrap();
        let name = CString::new(format!("outrig-resource-{nonce}-{}", spec.name())).unwrap();
        lifetime.before_mount()?; // pin/open/setup may have outlived authorization
        // SAFETY: strings and FUSE descriptor remain live throughout mount. No auto-unmount.
        if unsafe {
            libc::mount(
                name.as_ptr(),
                path.as_ptr(),
                c"fuse".as_ptr(),
                libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                options.as_ptr().cast(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        let fs = ResourceFs {
            slot: spec.name().into(),
            state: state.clone(),
            uid: bootstrap.uid,
            gid: bootstrap.gid,
            #[cfg(test)]
            read_gate: None,
        };
        let session = Session::from_fd(fs, fd.into(), SessionACL::All, Config::default())?;
        notifiers.insert(spec.name().to_owned(), session.notifier());
        sessions.push(session);
    }
    drop_authority()?;
    for session in sessions {
        std::thread::spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| session.run()));
            std::process::exit(1); // Never leave other slots authorizing after a worker exits.
        });
    }
    lifetime.before_mount()?;
    channel.send(1, &Reply::success(0), None, Instant::now() + BUDGET)?;
    lifetime.idle();
    let mut sequence = 2;
    loop {
        let received = channel.receive(sequence, Instant::now() + BUDGET);
        let (command, descriptor) = match received {
            Err(e) if e.kind() == io::ErrorKind::TimedOut => continue, // idle is not failure
            other => other?,
        };
        lifetime.arm(BUDGET);
        let result = match command {
            Command::Add {
                slot,
                id,
                revision,
                class: requester,
            } => {
                let source = admission.receive_source(
                    descriptor
                        .ok_or_else(|| io::Error::other("addition requires one descriptor"))?,
                    class(requester)?,
                )?;
                let prepared = PreparedSource::new(source)?;
                let mut state = state.lock().unwrap();
                if state.catalog.next_id().get() != id
                    || state.catalog.revision().get() + 1 != revision
                {
                    return Err(io::Error::other(
                        "resource catalog divergence before publication",
                    ));
                }
                let (actual, _) = state.catalog.publish_prepared(&slot, &prepared)?;
                if actual.get() != id || state.catalog.revision().get() != revision {
                    return Err(io::Error::other("resource catalog divergence"));
                }
                Ok(())
            }
            command => {
                if descriptor.is_some() {
                    return Err(io::Error::other("unexpected resource descriptor"));
                }
                match command {
                    Command::Remove { id } => {
                        let (inodes, retired) = state.lock().unwrap().revoke(SourceId(id))?;
                        // This is NOT a FUSE request thread, and NO catalog/handle lock is held.
                        for (slot, inode) in inodes {
                            if let Err(e) = notifiers[&slot].inval_inode(INodeNo(inode), 0, 0)
                                && e.raw_os_error() != Some(libc::ENOENT)
                            {
                                return Err(e);
                            }
                        }
                        drop(retired); // A last backing-source close also runs outside State.
                        Ok(())
                    }
                    Command::Ping => Ok(()),
                    Command::Stop => {
                        state.lock().unwrap().disconnect();
                        channel.send(
                            sequence,
                            &Reply::success(state.lock().unwrap().catalog.revision().get()),
                            None,
                            Instant::now() + BUDGET,
                        )?;
                        return Ok(());
                    }
                    _ => Err(io::Error::other("unexpected resource command")),
                }
            }
        };
        result?;
        let revision = state.lock().unwrap().catalog.revision().get();
        channel.send(
            sequence,
            &Reply::success(revision),
            None,
            Instant::now() + BUDGET,
        )?;
        lifetime.idle();
        sequence = sequence
            .checked_add(1)
            .ok_or_else(|| io::Error::other("resource sequence exhausted"))?;
    }
}

fn drop_authority() -> io::Result<()> {
    let last: i32 = std::fs::read_to_string("/proc/sys/kernel/cap_last_cap")?
        .trim()
        .parse()
        .map_err(io::Error::other)?;
    if !(0..64).contains(&last) {
        return Err(io::Error::other("unknown capability ABI"));
    }
    for cap in 0..=last {
        if unsafe { libc::prctl(libc::PR_CAPBSET_DROP, cap, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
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
    if unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) } != 0
        || unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn bootstrap_budget() -> std::time::Duration {
    #[cfg(test)]
    if let Some(budget) = tests::bootstrap_budget() {
        return budget;
    }
    BUDGET
}

#[cfg(test)]
pub(super) mod tests;
