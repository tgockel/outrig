use super::*;
use crate::resources::admission::tests::Fixture;

fn fs(f: &Fixture) -> ResourceFs {
    let spec = ResourceSpec::new("docs", "/docs", vec![], Path::new("/")).unwrap();
    let mut state = State::new(&[spec]).unwrap();
    state
        .catalog
        .add("docs", f.admission.admit_human(&f.path("allowed")).unwrap())
        .unwrap();
    ResourceFs {
        slot: "docs".into(),
        state: Arc::new(Mutex::new(state)),
        uid: 123,
        gid: 456,
        read_gate: None,
    }
}
fn add(fs: &ResourceFs, f: &Fixture) -> SourceId {
    fs.state
        .lock()
        .unwrap()
        .catalog
        .add(
            "docs",
            f.admission.admit_human(&f.path("allowed-other")).unwrap(),
        )
        .unwrap()
        .0
}
fn contents(node: &Node) -> Vec<u8> {
    let mut bytes = [0; 64];
    let n = node.file.read_at(&mut bytes, 0).unwrap();
    bytes[..n].to_vec()
}
#[test]
fn file_collisions_and_revoked_open_handles_never_switch_to_lower_layers() {
    let f = Fixture::new();
    std::fs::write(f.path("allowed/file"), b"low").unwrap();
    std::fs::write(f.path("allowed-other/file"), b"high").unwrap();
    let fs = fs(&f);
    let id = add(&fs, &f);
    let old = fs.lookup_node(1, OsStr::new("file")).unwrap();
    assert_eq!(contents(&old), b"high");
    let (notified, retired) = fs.state.lock().unwrap().revoke(id).unwrap();
    drop(retired);
    assert_eq!(notified, [("docs".into(), old.ino)]);
    assert_eq!(
        fs.state
            .lock()
            .unwrap()
            .check(&old)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ESTALE)
    );
    assert_eq!(
        contents(&fs.lookup_node(1, OsStr::new("file")).unwrap()),
        b"low"
    );
    let new_id = add(&fs, &f);
    let new = fs.lookup_node(1, OsStr::new("file")).unwrap();
    assert_ne!(new_id, id);
    assert_ne!(old.ino, new.ino);
}
#[test]
fn directory_union_stops_at_a_file_and_iterations_carry_revision() {
    let f = Fixture::new();
    std::fs::create_dir(f.path("allowed/tree")).unwrap();
    std::fs::create_dir(f.path("allowed-other/tree")).unwrap();
    std::fs::write(f.path("allowed/tree/a"), b"a").unwrap();
    std::fs::write(f.path("allowed-other/tree/b"), b"b").unwrap();
    let fs = fs(&f);
    let listing = fs.listing(1).unwrap();
    let id = add(&fs, &f);
    assert_eq!(
        fs.state
            .lock()
            .unwrap()
            .catalog
            .check_revision(listing.revision)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ESTALE)
    );
    let tree = fs.lookup_node(1, OsStr::new("tree")).unwrap();
    let listing = fs.listing(tree.ino).unwrap();
    assert_eq!(
        listing
            .entries
            .iter()
            .map(|(_, name, _)| name.to_str().unwrap())
            .collect::<Vec<_>>(),
        [".", "..", "a", "b"]
    );
    let (_, retired) = fs.state.lock().unwrap().revoke(id).unwrap();
    drop(retired);
    assert!(fs.listing(tree.ino).is_err());
    std::fs::remove_dir_all(f.path("allowed-other/tree")).unwrap();
    std::fs::write(f.path("allowed-other/tree"), b"file").unwrap();
    add(&fs, &f);
    assert_eq!(
        contents(&fs.lookup_node(1, OsStr::new("tree")).unwrap()),
        b"file"
    );
}
#[test]
fn host_changes_are_live_but_open_objects_remain_pinned() {
    let f = Fixture::new();
    let fs = fs(&f);
    assert!(fs.lookup_node(1, OsStr::new("new")).is_err());
    std::fs::write(f.path("allowed/new"), b"one").unwrap();
    let old = fs.lookup_node(1, OsStr::new("new")).unwrap();
    std::fs::write(f.path("allowed/new"), b"two").unwrap();
    assert_eq!(contents(&old), b"two");
    std::fs::rename(f.path("allowed/new"), f.path("allowed/moved")).unwrap();
    std::fs::write(f.path("allowed/new"), b"replacement").unwrap();
    assert_eq!(contents(&old), b"two");
    assert_eq!(
        contents(&fs.lookup_node(1, OsStr::new("new")).unwrap()),
        b"replacement"
    );
    let attr = fs.attributes(old.ino, Some(old.file.metadata().unwrap()));
    assert_eq!((attr.uid, attr.gid, attr.perm), (123, 456, 0o444));
}
#[test]
fn unsupported_winners_are_not_listed_or_replaced_by_lower_files() {
    let f = Fixture::new();
    std::fs::write(f.path("allowed/link"), b"must not reveal").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", f.path("allowed-other/link")).unwrap();
    nix::unistd::mkfifo(&f.path("allowed-other/fifo"), nix::sys::stat::Mode::S_IRUSR).unwrap();
    let fs = fs(&f);
    add(&fs, &f);
    assert!(fs.lookup_node(1, OsStr::new("link")).is_err());
    assert!(fs.lookup_node(1, OsStr::new("fifo")).is_err());
    assert_eq!(fs.listing(1).unwrap().entries.len(), 2);
}
#[test]
fn directory_and_inode_limits_fail_instead_of_truncating_or_evicting() {
    let f = Fixture::new();
    let fs = fs(&f);
    for n in 0..=MAX_DIRECTORY_ENTRIES {
        std::fs::write(f.path(&format!("allowed/{n}")), b"").unwrap();
    }
    assert_eq!(
        fs.listing(1).err().unwrap().raw_os_error(),
        Some(libc::EOVERFLOW)
    );
    let node = fs.lookup_node(1, OsStr::new("0")).unwrap();
    {
        let mut state = fs.state.lock().unwrap();
        for n in 2..MAX_INODES as u64 + 2 {
            state.nodes.insert(n, node.clone());
        }
    }
    assert_eq!(
        fs.lookup_node(1, OsStr::new("0"))
            .err()
            .unwrap()
            .raw_os_error(),
        Some(libc::ENOSPC)
    );
    assert!(fs.state.lock().unwrap().check(&node).is_ok());
}
#[test]
fn revocation_does_not_wait_for_a_read_to_release_the_catalog_lock() {
    let f = Fixture::new();
    std::fs::write(f.path("allowed-other/file"), b"high").unwrap();
    let fs = fs(&f);
    let id = add(&fs, &f);
    let node = fs.lookup_node(1, OsStr::new("file")).unwrap();
    // Read admission clones the node, then releases State before any backing read.
    let reading = {
        let state = fs.state.lock().unwrap();
        state.check(&node).unwrap();
        node.clone()
    };
    let (inodes, retired) = fs.state.lock().unwrap().revoke(id).unwrap();
    drop(retired);
    // The notifier can wait for that admitted read while the read can still finish.
    assert!(fs.state.try_lock().is_ok());
    assert_eq!(contents(&reading), b"high");
    assert_eq!(inodes.len(), 1);
    assert!(fs.state.lock().unwrap().check(&reading).is_err());
}

pub(crate) struct ReadGate {
    pub(super) entered: std::sync::mpsc::SyncSender<()>,
    pub(super) resume: Mutex<std::sync::mpsc::Receiver<()>>,
}

/// Run this exact test binary under `podman unshare`, with --ignored. It uses the
/// production filesystem and a test-only pause AFTER read admission, while the kernel
/// owns the page lock. No test hook exists in a production daemon build.
#[cfg(feature = "e2e")]
#[test]
#[ignore = "requires podman unshare and /dev/fuse; see resource service test instructions"]
fn pending_page_read_does_not_deadlock_revocation() {
    use std::os::fd::AsRawFd;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    assert_eq!(unsafe { libc::geteuid() }, 0, "run under podman unshare");
    assert!(
        !std::fs::read_to_string("/proc/self/uid_map")
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .starts_with(&["0", "0"]),
        "not a rootful test"
    );
    let f = Fixture::new();
    std::fs::write(f.path("allowed/file"), vec![b'x'; 4096]).unwrap();
    let mount = f.path("state/mount");
    std::fs::create_dir(&mount).unwrap();
    let mut fs = fs(&f);
    fs.uid = 0;
    fs.gid = 0;
    let state = fs.state.clone();
    let (entered, entry) = mpsc::sync_channel(1);
    let (resume, resume_rx) = mpsc::sync_channel(1);
    fs.read_gate = Some(Arc::new(ReadGate {
        entered,
        resume: Mutex::new(resume_rx),
    }));
    let fd = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")
        .unwrap();
    use std::os::unix::ffi::OsStrExt;
    let mount_c = std::ffi::CString::new(mount.as_os_str().as_bytes()).unwrap();
    let opts = std::ffi::CString::new(format!(
        "fd={},rootmode=40000,user_id=0,group_id=0,allow_other,default_permissions",
        fd.as_raw_fd()
    ))
    .unwrap();
    assert_eq!(
        unsafe {
            libc::mount(
                c"outrig-resource-pending-read-test".as_ptr(),
                mount_c.as_ptr(),
                c"fuse".as_ptr(),
                libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                opts.as_ptr().cast(),
            )
        },
        0
    );
    // Never recursively delete the fixture on a failed test while it may hold a mount.
    let evidence = f.dir.keep();
    eprintln!("pending-read fixture: {}", evidence.display());
    let session = Session::from_fd(fs, fd.into(), SessionACL::All, Config::default()).unwrap();
    let notifier = session.notifier();
    std::thread::spawn(move || {
        let _ = session.run();
    });
    let file = File::open(mount.join("file")).unwrap();
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0);
    if pid == 0 {
        // Syscalls and stack operations only in the forked child; no Rust runtime or I/O.
        let limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        unsafe {
            libc::setrlimit(libc::RLIMIT_CORE, &limit);
            let address = libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            );
            if address == libc::MAP_FAILED {
                libc::_exit(2);
            }
            std::ptr::read_volatile(address.cast::<u8>());
            libc::_exit(0);
        }
    }
    entry.recv_timeout(Duration::from_secs(3)).unwrap();
    let (inodes, retired) = state.lock().unwrap().revoke(SourceId(1)).unwrap();
    drop(retired);
    assert!(!inodes.is_empty());
    let (notifying, began) = mpsc::sync_channel(1);
    let (done, finished) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        notifying.send(()).unwrap();
        for (_, ino) in inodes {
            notifier.inval_inode(INodeNo(ino), 0, 0).unwrap();
        }
        done.send(()).unwrap();
    });
    began.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(
        matches!(
            finished.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        "invalidation must wait for the in-flight page"
    );
    assert!(
        state.try_lock().is_ok(),
        "notifier must hold no read-admission lock"
    );
    resume.send(()).unwrap();
    finished
        .recv_timeout(Duration::from_secs(3))
        .expect("revocation completes after the admitted read replies");
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let mut status = 0;
        if unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } == pid {
            // A load already admitted may finish; a refault after invalidation is SIGBUS.
            assert!(
                libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
                    || libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGBUS
            );
            break;
        }
        if Instant::now() >= deadline {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
            panic!("mapping child deadline");
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(file);
    assert_eq!(
        unsafe { libc::umount2(mount_c.as_ptr(), 0) },
        0,
        "explicit cleanup after the sole consumer exited"
    );
    std::fs::remove_dir_all(evidence).unwrap();
}

#[test]
fn handle_and_aggregate_directory_budgets_are_explicit_and_reclaimable() {
    let f = Fixture::new();
    let fs = fs(&f);
    let mut state = fs.state.lock().unwrap();
    let revision = state.catalog.revision();
    for _ in 0..MAX_HANDLES {
        state
            .handle(Handle::Directory(
                None,
                Directory {
                    revision,
                    entries: vec![],
                    bytes: 0,
                },
            ))
            .unwrap();
    }
    assert_eq!(
        state
            .handle(Handle::Directory(
                None,
                Directory {
                    revision,
                    entries: vec![],
                    bytes: 0
                }
            ))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EMFILE)
    );
    drop(state);
    fs.release_handle(1);
    let mut state = fs.state.lock().unwrap();
    let id = state
        .handle(Handle::Directory(
            None,
            Directory {
                revision,
                entries: vec![],
                bytes: MAX_BUFFERED_BYTES,
            },
        ))
        .unwrap();
    drop(state);
    fs.release_handle(2);
    let mut state = fs.state.lock().unwrap();
    assert_eq!(
        state
            .handle(Handle::Directory(
                None,
                Directory {
                    revision,
                    entries: vec![],
                    bytes: 1
                }
            ))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ENOMEM)
    );
    drop(state);
    fs.release_handle(id);
    let mut state = fs.state.lock().unwrap();
    assert_eq!(state.buffered_bytes, 0);
    state
        .handle(Handle::Directory(
            None,
            Directory {
                revision,
                entries: vec![],
                bytes: 1,
            },
        ))
        .unwrap();
}

#[test]
fn retained_layer_budget_survives_forget_until_the_last_handle_drops() {
    let f = Fixture::new();
    let fs = fs(&f);
    std::fs::write(f.path("allowed/file"), b"data").unwrap();
    let node = fs.lookup_node(1, OsStr::new("file")).unwrap();
    let mut state = fs.state.lock().unwrap();
    let handle = state.handle(Handle::File(node.clone())).unwrap();
    state.nodes.remove(&node.ino);
    drop(node);
    assert_eq!(state.node_layers.load(Ordering::Relaxed), 1);
    drop(state);
    fs.release_handle(handle);
    let state = fs.state.lock().unwrap();
    assert_eq!(state.node_layers.load(Ordering::Relaxed), 0);
    state.node_layers.store(MAX_NODE_LAYERS, Ordering::Relaxed);
    drop(state);
    assert_eq!(
        fs.lookup_node(1, OsStr::new("file"))
            .err()
            .unwrap()
            .raw_os_error(),
        Some(libc::ENOMEM)
    );
}

#[test]
fn directory_listing_does_not_require_reading_each_regular_file() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let fs = fs(&f);
    std::fs::write(f.path("allowed/denied"), b"private").unwrap();
    std::fs::set_permissions(
        f.path("allowed/denied"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    assert!(
        fs.listing(1)
            .unwrap()
            .entries
            .iter()
            .any(|(_, name, _)| name == "denied")
    );
    // Test runners can themselves hold DAC capabilities despite a nonzero UID. Only assert
    // denial when this runner lacks backing access; the real daemon gate proves capability
    // dropping and foreign mapped ownership independently.
    if File::open(f.path("allowed/denied")).is_err() {
        assert_eq!(
            fs.lookup_node(1, OsStr::new("denied"))
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::EACCES)
        );
    }
}

/// A destructor witness on the actual last Node reference, not just an assertion
/// after a release call has returned. Both FUSE release callbacks use release_handle.
pub(super) struct DropProbe {
    state: std::sync::Weak<Mutex<State>>,
    observed: Arc<AtomicUsize>,
}
impl Drop for DropProbe {
    fn drop(&mut self) {
        let state = self.state.upgrade().unwrap();
        self.observed.store(
            if state.try_lock().is_ok() { 1 } else { 2 },
            Ordering::Relaxed,
        );
    }
}

#[test]
fn forget_and_final_file_and_directory_release_destroy_nodes_outside_state() {
    for directory in [false, true] {
        for retain_handle in [false, true] {
            let f = Fixture::new();
            if directory {
                std::fs::create_dir(f.path("allowed/object")).unwrap();
            } else {
                std::fs::write(f.path("allowed/object"), b"data").unwrap();
            }
            let fs = fs(&f);
            let node = fs.lookup_node(1, OsStr::new("object")).unwrap();
            let ino = node.ino;
            drop(node);
            let observed = Arc::new(AtomicUsize::new(0));
            let handle = {
                let mut state = fs.state.lock().unwrap();
                let node = state.nodes.get_mut(&ino).unwrap();
                Arc::get_mut(node).unwrap()._drop_probe = Some(DropProbe {
                    state: Arc::downgrade(&fs.state),
                    observed: observed.clone(),
                });
                if retain_handle {
                    let node = node.clone();
                    let handle = if directory {
                        Handle::Directory(
                            Some(node),
                            Directory {
                                revision: state.catalog.revision(),
                                entries: vec![],
                                bytes: 256,
                            },
                        )
                    } else {
                        Handle::File(node)
                    };
                    Some(state.handle(handle).unwrap())
                } else {
                    None
                }
            };
            fs.forget_node(ino);
            if let Some(handle) = handle {
                assert_eq!(observed.load(Ordering::Relaxed), 0);
                assert_eq!(
                    fs.state.lock().unwrap().node_layers.load(Ordering::Relaxed),
                    1
                );
                fs.release_handle(handle);
            }
            assert_eq!(
                observed.load(Ordering::Relaxed),
                1,
                "State available during destruction"
            );
            let state = fs.state.lock().unwrap();
            assert_eq!(state.node_layers.load(Ordering::Relaxed), 0);
            assert_eq!(state.buffered_bytes, 0);
        }
    }
}

#[test]
fn unreadable_lower_file_stops_directory_union_without_opening_contents() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    std::fs::write(f.path("allowed/tree"), b"discarded").unwrap();
    std::fs::set_permissions(
        f.path("allowed/tree"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    std::fs::create_dir(f.path("allowed-other/tree")).unwrap();
    std::fs::write(f.path("allowed-other/tree/visible"), b"high").unwrap();
    let fs = fs(&f);
    add(&fs, &f);
    let tree = fs.lookup_node(1, OsStr::new("tree")).unwrap();
    assert!(tree.directory);
    assert_eq!(tree.layers.len(), 1);
    assert_eq!(
        contents(&fs.lookup_node(tree.ino, OsStr::new("visible")).unwrap()),
        b"high"
    );
    assert_eq!(fs.listing(tree.ino).unwrap().entries.len(), 3);
    // A winning unreadable file still requires read permission; do not accidentally
    // turn all lookups into O_PATH successes. Privileged runners can bypass DAC.
    if File::open(f.path("allowed/tree")).is_err() {
        let (_, retired) = fs.state.lock().unwrap().revoke(tree.layers[0].0).unwrap();
        drop(retired);
        assert_eq!(
            fs.lookup_node(1, OsStr::new("tree"))
                .err()
                .unwrap()
                .raw_os_error(),
            Some(libc::EACCES)
        );
    }
}

#[test]
fn nonroot_directory_paths_never_retarget_replaced_or_missing_layers() {
    // Replacing only a lower layer must invalidate the old merged inode too.
    for changed in ["allowed", "allowed-other"] {
        for replacement in [false, true] {
            let f = Fixture::new();
            for layer in ["allowed", "allowed-other"] {
                std::fs::create_dir(f.path(&format!("{layer}/tree"))).unwrap();
                std::fs::write(f.path(&format!("{layer}/tree/old")), b"old").unwrap();
            }
            let fs = fs(&f);
            add(&fs, &f);
            let tree = fs.lookup_node(1, OsStr::new("tree")).unwrap();
            let old = fs.lookup_node(tree.ino, OsStr::new("old")).unwrap();
            std::fs::rename(
                f.path(&format!("{changed}/tree")),
                f.path(&format!("{changed}/moved")),
            )
            .unwrap();
            if replacement {
                std::fs::create_dir(f.path(&format!("{changed}/tree"))).unwrap();
                std::fs::write(f.path(&format!("{changed}/tree/new")), b"new").unwrap();
            }
            assert_eq!(
                fs.lookup_node(tree.ino, OsStr::new("old"))
                    .err()
                    .unwrap()
                    .raw_os_error(),
                Some(libc::ESTALE)
            );
            assert_eq!(
                fs.listing(tree.ino).err().unwrap().raw_os_error(),
                Some(libc::ESTALE)
            );
            assert_eq!(
                fs.validate_directory(&tree).unwrap_err().raw_os_error(),
                Some(libc::ESTALE)
            );
            assert_eq!(contents(&old), b"old");
            let fresh = fs.lookup_node(1, OsStr::new("tree")).unwrap();
            assert!(fs.listing(fresh.ino).is_ok());
            if replacement {
                assert_eq!(
                    contents(&fs.lookup_node(fresh.ino, OsStr::new("new")).unwrap()),
                    b"new"
                );
            }
        }
    }
}

#[test]
fn replaced_directory_with_a_file_is_stale_but_admitted_root_rename_is_not() {
    let f = Fixture::new();
    std::fs::create_dir(f.path("allowed/tree")).unwrap();
    std::fs::write(f.path("allowed/tree/file"), b"pinned").unwrap();
    let fs = fs(&f);
    let tree = fs.lookup_node(1, OsStr::new("tree")).unwrap();
    std::fs::rename(f.path("allowed"), f.path("renamed-source")).unwrap();
    std::fs::create_dir(f.path("allowed")).unwrap();
    assert_eq!(
        contents(&fs.lookup_node(tree.ino, OsStr::new("file")).unwrap()),
        b"pinned"
    );
    std::fs::rename(
        f.path("renamed-source/tree"),
        f.path("renamed-source/moved"),
    )
    .unwrap();
    std::fs::write(f.path("renamed-source/tree"), b"replacement").unwrap();
    assert_eq!(
        fs.listing(tree.ino).err().unwrap().raw_os_error(),
        Some(libc::ESTALE)
    );
    assert_eq!(
        contents(&fs.lookup_node(1, OsStr::new("tree")).unwrap()),
        b"replacement"
    );
}

/// Kernel regression: an already-open nonroot directory must not serve its cached
/// listing after a backing layer is renamed, while a new root lookup sees replacement.
#[cfg(feature = "e2e")]
#[test]
#[ignore = "requires podman unshare and /dev/fuse; see resource service test instructions"]
fn open_directory_handle_is_stale_after_backing_path_replacement() {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    assert_eq!(unsafe { libc::geteuid() }, 0, "run under podman unshare");
    assert!(
        !std::fs::read_to_string("/proc/self/uid_map")
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .starts_with(&["0", "0"]),
        "not a rootful test"
    );
    let f = Fixture::new();
    std::fs::create_dir(f.path("allowed/tree")).unwrap();
    std::fs::write(f.path("allowed/tree/old"), b"old").unwrap();
    let mount = f.path("state/mount");
    std::fs::create_dir(&mount).unwrap();
    let mut fs = fs(&f);
    fs.uid = 0;
    fs.gid = 0;
    let fd = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")
        .unwrap();
    let mount_c = std::ffi::CString::new(mount.as_os_str().as_bytes()).unwrap();
    let opts = std::ffi::CString::new(format!(
        "fd={},rootmode=40000,user_id=0,group_id=0,allow_other,default_permissions",
        fd.as_raw_fd()
    ))
    .unwrap();
    assert_eq!(
        unsafe {
            libc::mount(
                c"outrig-resource-stale-directory-test".as_ptr(),
                mount_c.as_ptr(),
                c"fuse".as_ptr(),
                libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                opts.as_ptr().cast(),
            )
        },
        0
    );
    // Preserve evidence rather than recursively deleting a possibly mounted fixture
    // if any subsequent assertion fails.
    let evidence = f.dir.keep();
    eprintln!("stale-directory fixture: {}", evidence.display());
    let session = Session::from_fd(fs, fd.into(), SessionACL::All, Config::default()).unwrap();
    let serving = std::thread::spawn(move || {
        let _ = session.run();
    });
    let directory = File::open(mount.join("tree")).unwrap();
    std::fs::rename(
        evidence.join("allowed/tree"),
        evidence.join("allowed/moved"),
    )
    .unwrap();
    std::fs::create_dir(evidence.join("allowed/tree")).unwrap();
    std::fs::write(evidence.join("allowed/tree/new"), b"new").unwrap();
    let mut buffer = [0_u8; 4096];
    assert_eq!(
        unsafe {
            libc::syscall(
                libc::SYS_getdents64,
                directory.as_raw_fd(),
                buffer.as_mut_ptr(),
                buffer.len(),
            )
        },
        -1
    );
    assert_eq!(
        io::Error::last_os_error().raw_os_error(),
        Some(libc::ESTALE)
    );
    assert_eq!(
        directory.metadata().unwrap_err().raw_os_error(),
        Some(libc::ESTALE)
    );
    assert_eq!(std::fs::read(mount.join("tree/new")).unwrap(), b"new");
    drop(directory);
    assert_eq!(unsafe { libc::umount2(mount_c.as_ptr(), 0) }, 0);
    serving.join().unwrap();
    std::fs::remove_dir_all(evidence).unwrap();
}

/// Runs after the pre-traversal identity check and before the post-traversal check.
/// Only tests can install this callback; production nodes carry no traversal hook.
pub(super) struct TraversalHook(pub(super) Box<dyn Fn(bool) + Send + Sync>);

#[test]
fn directory_lookup_and_listing_use_layer_pins_during_pathname_aba() {
    for changed in ["allowed", "allowed-other"] {
        let f = Fixture::new();
        for (layer, child) in [("allowed", "low-only"), ("allowed-other", "high-only")] {
            std::fs::create_dir(f.path(&format!("{layer}/tree"))).unwrap();
            std::fs::write(f.path(&format!("{layer}/tree/{child}")), b"original").unwrap();
        }
        let child = if changed == "allowed" {
            "low-only"
        } else {
            "high-only"
        };
        std::fs::create_dir(f.path(&format!("{changed}/replacement"))).unwrap();
        std::fs::write(
            f.path(&format!("{changed}/replacement/{child}")),
            b"replacement",
        )
        .unwrap();
        std::fs::write(
            f.path(&format!("{changed}/replacement/replacement-only")),
            b"replacement",
        )
        .unwrap();
        let fs = fs(&f);
        add(&fs, &f);
        let tree = fs.lookup_node(1, OsStr::new("tree")).unwrap();
        let ino = tree.ino;
        drop(tree);
        let path = f.path(&format!("{changed}/tree"));
        let moved = f.path(&format!("{changed}/moved"));
        let replacement = f.path(&format!("{changed}/replacement"));
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let state_weak = Arc::downgrade(&fs.state);
        {
            let mut state = fs.state.lock().unwrap();
            let node = Arc::get_mut(state.nodes.get_mut(&ino).unwrap()).unwrap();
            node.traversal_hook = Some(TraversalHook(Box::new(move |before| {
                assert!(state_weak.upgrade().unwrap().try_lock().is_ok());
                counted.fetch_add(1, Ordering::Relaxed);
                if before {
                    std::fs::rename(&path, &moved).unwrap();
                    std::fs::rename(&replacement, &path).unwrap();
                } else {
                    std::fs::rename(&path, &replacement).unwrap();
                    std::fs::rename(&moved, &path).unwrap();
                }
            })));
        }
        // Both identity checks see the original path; only descriptor anchoring stops
        // the intervening replacement from supplying either data or directory names.
        let looked_up = fs.lookup_node(ino, OsStr::new(child)).unwrap();
        assert_eq!(contents(&looked_up), b"original");
        let listing = fs.listing(ino).unwrap();
        assert_eq!(
            listing
                .entries
                .iter()
                .map(|(_, name, _)| name.to_str().unwrap())
                .collect::<Vec<_>>(),
            [".", "..", "high-only", "low-only"]
        );
        assert_eq!(calls.load(Ordering::Relaxed), 4);
        // The pathname is restored and a fresh root lookup remains live.
        let fresh = fs.lookup_node(1, OsStr::new("tree")).unwrap();
        assert_eq!(
            contents(&fs.lookup_node(fresh.ino, OsStr::new(child)).unwrap()),
            b"original"
        );
    }
}

#[test]
fn revocation_retains_the_last_source_reference_until_after_unlocking() {
    let f = Fixture::new();
    let fs = fs(&f);
    let (weak, retired) = {
        let mut state = fs.state.lock().unwrap();
        let (id, generation) = state.catalog.sources("docs").unwrap()[0];
        let source = state.catalog.pinned_source(id, generation).unwrap();
        let weak = Arc::downgrade(&source);
        drop(source);
        let (inodes, retired) = state.revoke(id).unwrap();
        assert!(inodes.is_empty(), "no inode or handle retains this source");
        assert!(state.catalog.pinned_source(id, generation).is_err());
        assert_eq!(
            weak.strong_count(),
            1,
            "retirement retains the sole source reference"
        );
        (weak, retired)
    };
    assert!(fs.state.try_lock().is_ok());
    assert_eq!(weak.strong_count(), 1);
    drop(retired);
    assert!(
        weak.upgrade().is_none(),
        "the final close belongs outside State"
    );
}
