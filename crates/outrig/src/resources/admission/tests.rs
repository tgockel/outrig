use super::*;
use std::io::Read;
use std::os::unix::fs::symlink;

pub(crate) struct Fixture {
    pub dir: tempfile::TempDir,
    pub admission: SourceAdmission,
}
impl Fixture {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "allowed",
            "allowed-other",
            "state",
            "logs",
            "runtime",
            "home",
        ] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let policy = ResourcePolicy::new(vec![dir.path().join("allowed")]);
        let admission = SourceAdmission::with_home(
            &policy,
            &dir.path().join("state"),
            &dir.path().join("logs"),
            &dir.path().join("runtime"),
            &dir.path().join("home"),
        )
        .unwrap();
        Self { dir, admission }
    }
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

#[test]
fn roots_are_component_bounded_and_empty_by_default() {
    let f = Fixture::new();
    assert!(f.admission.admit_agent(&f.path("allowed")).is_ok());
    for path in [
        f.path("allowed-other"),
        f.path("allowed/../allowed-other"),
        PathBuf::from("allowed"),
    ] {
        assert!(
            f.admission.admit_agent(&path).is_err(),
            "{}",
            path.display()
        );
    }
    let empty = SourceAdmission::with_home(
        &ResourcePolicy::default(),
        &f.path("state"),
        &f.path("logs"),
        &f.path("runtime"),
        &f.path("home"),
    )
    .unwrap();
    assert!(empty.admit_agent(&f.path("allowed")).is_err());
    assert!(empty.admit_human(&f.path("allowed")).is_ok());
}

#[test]
fn symlinks_parent_traversal_and_special_files_are_refused() {
    let f = Fixture::new();
    symlink(f.path("home"), f.path("allowed/escape")).unwrap();
    symlink("/proc/self/fd/0", f.path("allowed/magic")).unwrap();
    nix::unistd::mkfifo(&f.path("allowed/fifo"), nix::sys::stat::Mode::S_IRUSR).unwrap();
    assert!(f.admission.admit_agent(&f.path("allowed/escape")).is_err());
    let source = f.admission.admit_agent(&f.path("allowed")).unwrap();
    for path in ["escape", "magic", "fifo", "../home", "/etc/passwd"] {
        assert!(source.open_relative(Path::new(path)).is_err(), "{path}");
    }
    assert!(f.admission.admit_human(&f.path("allowed/escape")).is_err());
}

#[test]
fn a_pinned_root_rename_and_path_replacement_do_not_redirect_authority() {
    let f = Fixture::new();
    std::fs::write(f.path("allowed/file"), b"original").unwrap();
    std::fs::rename(f.path("allowed"), f.path("renamed")).unwrap();
    std::fs::create_dir(f.path("allowed")).unwrap();
    std::fs::write(f.path("allowed/file"), b"replacement").unwrap();
    let source = f.admission.admit_agent(&f.path("allowed")).unwrap();
    let mut file = source.open_relative(Path::new("file")).unwrap();
    std::fs::rename(f.path("renamed/file"), f.path("renamed/old")).unwrap();
    std::fs::write(f.path("renamed/file"), b"new file").unwrap();
    let mut text = String::new();
    file.read_to_string(&mut text).unwrap();
    assert_eq!(text, "original");
    text.clear();
    source
        .open_relative(Path::new("file"))
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "new file");
}

#[test]
fn replacing_a_directory_with_a_link_never_redirects_the_pinned_source() {
    let f = Fixture::new();
    std::fs::create_dir(f.path("allowed/docs")).unwrap();
    std::fs::write(f.path("allowed/docs/file"), b"safe").unwrap();
    let source = f.admission.admit_agent(&f.path("allowed/docs")).unwrap();
    std::fs::rename(f.path("allowed/docs"), f.path("allowed/old")).unwrap();
    symlink(f.path("state"), f.path("allowed/docs")).unwrap();
    assert!(f.admission.admit_agent(&f.path("allowed/docs")).is_err());
    let mut text = String::new();
    source
        .open_relative(Path::new("file"))
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "safe");
}

#[test]
fn mount_crossing_is_refused_but_a_filesystem_can_be_granted_explicitly() {
    // /proc is a nested mount even without mount privileges or an engine.
    let root = pin(Path::new("/")).unwrap();
    let err = open(&root, Path::new("proc"), true, true).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(nix::libc::EXDEV));
    assert!(pin(Path::new("/proc")).is_ok());
}

#[test]
fn protected_state_ancestors_descendants_aliases_and_path_swaps_fail_closed() {
    let f = Fixture::new();
    std::fs::create_dir(f.path("state/child")).unwrap();
    for path in [
        f.path("state"),
        f.path("state/child"),
        f.dir.path().to_owned(),
        f.path("runtime"),
        f.path("logs"),
    ] {
        assert!(
            f.admission.admit_human(&path).is_err(),
            "{}",
            path.display()
        );
        assert!(f.admission.check_visible_tree(&path).is_err());
    }
    symlink(f.path("state"), f.path("alias")).unwrap();
    assert!(f.admission.check_visible_tree(&f.path("alias")).is_err());
    let source = f.admission.admit_agent(&f.path("allowed")).unwrap();
    std::fs::rename(f.path("state"), f.path("old-state")).unwrap();
    std::fs::create_dir(f.path("state")).unwrap();
    assert!(source.open_relative(Path::new(".")).is_err());
    assert!(f.admission.admit_human(&f.path("home")).is_err());
    assert!(f.admission.check_visible_tree(&f.path("home")).is_err());
}

#[test]
fn bind_alias_coordinates_use_filesystem_root_not_mountpoint() {
    let a = Location {
        device: 7,
        path: PathBuf::from("/private/session"),
    };
    let alias = Location {
        device: 7,
        path: PathBuf::from("/private"),
    };
    assert!(a.overlaps(&alias));
    assert!(!a.overlaps(&Location {
        device: 8,
        path: alias.path.clone()
    }));
    assert!(!a.overlaps(&Location {
        device: 7,
        path: PathBuf::from("/private/session-other")
    }));
    assert_eq!(
        unescape(r"/with\040space\134slash").unwrap(),
        Path::new("/with space\\slash")
    );
}

#[test]
fn repo_seeds_keep_provenance_and_cannot_grant_the_operators_home() {
    let f = Fixture::new();
    let path = f.path("repo.toml");
    std::fs::write(
        &path,
        format!(
            "[[workspace.resources]]\nname='docs'\ncontainer-path='/docs'\nsources=[{:?}]\n",
            f.path("home").to_str().unwrap()
        ),
    )
    .unwrap();
    let cfg = crate::config::Config::load_file_unvalidated(&path, None).unwrap();
    let spec = cfg.workspace.resources[0].resolve(f.dir.path()).unwrap();
    assert!(
        f.admission
            .admit_seed(&spec, 0)
            .unwrap_err()
            .to_string()
            .contains("home directory")
    );
    let global = crate::config::Config::load_global(&path).unwrap();
    let spec = global.workspace.resources[0].resolve(f.dir.path()).unwrap();
    let source = f.admission.admit_seed(&spec, 0).unwrap();
    assert_eq!(source.requester_class(), RequesterClass::Seed);
}

#[test]
fn concurrent_directory_replacements_never_admit_the_link_target() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let f = Fixture::new();
    std::fs::create_dir(f.path("allowed/docs")).unwrap();
    std::fs::write(f.path("allowed/docs/file"), b"safe").unwrap();
    std::fs::write(f.path("home/file"), b"not authorized").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let done = Arc::clone(&stop);
    let root = f.path("allowed");
    let target = f.path("home");
    let thread = std::thread::spawn(move || {
        while !done.load(Ordering::Relaxed) {
            std::fs::rename(root.join("docs"), root.join("away")).unwrap();
            symlink(&target, root.join("docs")).unwrap();
            std::fs::remove_file(root.join("docs")).unwrap();
            std::fs::rename(root.join("away"), root.join("docs")).unwrap();
        }
    });
    let mut wrong = false;
    for _ in 0..200 {
        if let Ok(source) = f.admission.admit_agent(&f.path("allowed/docs"))
            && let Ok(mut file) = source.open_relative(Path::new("file"))
        {
            let mut text = String::new();
            file.read_to_string(&mut text).unwrap();
            wrong |= text != "safe";
        }
    }
    stop.store(true, Ordering::Relaxed);
    thread.join().unwrap();
    assert!(
        !wrong,
        "the symlink target must never become an admitted source"
    );
}

#[test]
fn mountpoint_inspection_accepts_regular_files_without_relaxing_source_roots() {
    let f = Fixture::new();
    let file = f.path("allowed/reference");
    std::fs::write(&file, b"public reference").unwrap();
    assert!(
        pin_path(&file, false)
            .unwrap()
            .metadata()
            .unwrap()
            .is_file()
    );
    assert!(pin(&file).is_err());
    assert!(f.admission.admit_human(&file).is_err());
    symlink(&file, f.path("allowed/link")).unwrap();
    assert!(pin_path(&f.path("allowed/link"), false).is_err());
}

#[test]
fn mounted_descendants_include_files_and_nested_filesystems_not_prefix_lookalikes() {
    let mounts = "1 0 0:1 / / rw - rootfs rootfs rw\n\
        2 1 0:2 / /state/private rw - tmpfs tmpfs rw\n\
        3 2 0:3 / /state/private/deeper rw - tmpfs tmpfs rw\n\
        4 1 0:4 /secret /state/private-file rw - tmpfs tmpfs rw\n\
        5 1 0:5 / /state-other rw - tmpfs tmpfs rw\n\
        6 1 0:6 / /state/with\\040space rw - tmpfs tmpfs rw\n";
    assert_eq!(
        mounted_trees_beneath(mounts, Path::new("/state"))
            .unwrap()
            .into_iter()
            .map(|(path, _)| path)
            .collect::<Vec<_>>(),
        [
            "/state/private",
            "/state/private/deeper",
            "/state/private-file",
            "/state/with space"
        ]
        .map(PathBuf::from)
    );
}

/// Run in a disposable user/mount namespace, with no engine or FUSE:
/// `unshare -Urm env OUTRIG_TEST_RESOURCE_MOUNTS=1 <test-binary>
/// --ignored --exact resources::admission::tests::protected_submounts_and_file_binds`.
#[test]
#[ignore = "requires a disposable user/mount namespace"]
fn protected_submounts_and_file_binds() {
    assert_eq!(
        std::env::var("OUTRIG_TEST_RESOURCE_MOUNTS").as_deref(),
        Ok("1")
    );
    // SAFETY: constant valid path; isolate propagation inside the disposable namespace.
    assert_eq!(
        unsafe {
            nix::libc::mount(
                std::ptr::null(),
                c"/".as_ptr(),
                std::ptr::null(),
                nix::libc::MS_REC | nix::libc::MS_PRIVATE,
                std::ptr::null(),
            )
        },
        0,
        "{}",
        io::Error::last_os_error()
    );

    struct Mounts(Vec<CString>);
    impl Mounts {
        fn add(
            &mut self,
            source: &Path,
            target: &Path,
            kind: Option<&str>,
            flags: nix::libc::c_ulong,
        ) {
            let source = CString::new(source.as_os_str().as_bytes()).unwrap();
            let target = CString::new(target.as_os_str().as_bytes()).unwrap();
            let kind = kind.map(|value| CString::new(value).unwrap());
            // SAFETY: all strings live through mount; no mount options are supplied.
            let result = unsafe {
                nix::libc::mount(
                    source.as_ptr(),
                    target.as_ptr(),
                    kind.as_ref().map_or(std::ptr::null(), |kind| kind.as_ptr()),
                    flags,
                    std::ptr::null(),
                )
            };
            assert_eq!(
                result,
                0,
                "mount {target:?}: {}",
                io::Error::last_os_error()
            );
            self.0.push(target);
        }
    }
    impl Drop for Mounts {
        fn drop(&mut self) {
            for path in self.0.iter().rev() {
                // SAFETY: paths are this test's mounts, removed before its tempdir.
                unsafe {
                    nix::libc::umount2(path.as_ptr(), nix::libc::MNT_DETACH);
                }
            }
        }
    }

    let f = Fixture::new();
    let mut mounts = Mounts(Vec::new());
    // These mounts arrive after the protected roots have been pinned. Each must
    // join the exclusion proof at the next admission/read/late-sidecar check.
    for name in ["state", "logs", "runtime"] {
        let private = f.path(&format!("{name}/private"));
        let deeper = private.join("deeper");
        let alias = f.path(&format!("{name}-alias"));
        let deep_alias = f.path(&format!("{name}-deep-alias"));
        std::fs::create_dir(&private).unwrap();
        mounts.add(Path::new("tmpfs"), &private, Some("tmpfs"), 0);
        std::fs::write(private.join("secret"), b"private state").unwrap();
        std::fs::create_dir(&deeper).unwrap();
        mounts.add(Path::new("tmpfs"), &deeper, Some("tmpfs"), 0);
        std::fs::write(deeper.join("secret"), b"deeper private state").unwrap();
        for (source, target) in [(&private, &alias), (&deeper, &deep_alias)] {
            std::fs::create_dir(target).unwrap();
            mounts.add(source, target, None, nix::libc::MS_BIND);
        }
        let policy = ResourcePolicy::new(vec![
            private.clone(),
            deeper.clone(),
            alias.clone(),
            deep_alias.clone(),
        ]);
        let admission = SourceAdmission::with_home(
            &policy,
            &f.path("state"),
            &f.path("logs"),
            &f.path("runtime"),
            &f.path("home"),
        )
        .unwrap();
        for path in [&private, &deeper, &alias, &deep_alias] {
            for result in [
                f.admission.admit_human(path),
                admission.admit_agent(path),
                f.admission.check_visible_tree(path),
            ] {
                let error = result.unwrap_err();
                assert!(
                    error.to_string().contains("overlaps protected state"),
                    "{path:?}: {error}"
                );
            }
            let spec =
                ResourceSpec::new("docs", "/docs", vec![path.clone()], f.dir.path()).unwrap();
            assert!(
                f.admission
                    .admit_seed(&spec, 0)
                    .unwrap_err()
                    .to_string()
                    .contains("overlaps protected state")
            );
        }
        // A covering mount must not make the old private filesystem's external
        // aliases public. Nor should its now-hidden descendant paths cause an
        // unrelated, safe source to fail with ENOENT.
        mounts.add(Path::new("tmpfs"), &private, Some("tmpfs"), 0);
        std::fs::write(private.join("secret"), b"new private state").unwrap();
        assert_eq!(
            std::fs::read(alias.join("secret")).unwrap(),
            b"private state"
        );
        for path in [&alias, &deep_alias] {
            let error = f.admission.admit_human(path).unwrap_err();
            assert!(
                error.to_string().contains("overlaps protected state"),
                "{path:?}: {error}"
            );
        }
        f.admission.admit_human(&f.path("home")).unwrap();
    }

    let public = f.path("home/reference");
    let public_bind = f.path("allowed/reference");
    std::fs::write(&public, b"public reference").unwrap();
    std::fs::write(&public_bind, b"").unwrap();
    mounts.add(&public, &public_bind, None, nix::libc::MS_BIND);
    // File binds are legitimate in a workspace even though sources themselves
    // remain directories and their own traversal refuses crossing any mount.
    let visible = f.admission.check_visible_tree(&f.path("allowed")).unwrap();
    assert!(visible.open_relative(Path::new("reference")).is_err());
    assert!(f.admission.admit_human(&public_bind).is_err());

    let private_bind = f.path("allowed/private-file");
    std::fs::write(&private_bind, b"").unwrap();
    mounts.add(
        &f.path("state/private/secret"),
        &private_bind,
        None,
        nix::libc::MS_BIND,
    );
    let error = f
        .admission
        .check_visible_tree(&f.path("allowed"))
        .unwrap_err();
    assert!(
        error.to_string().contains("overlaps protected state"),
        "{error}"
    );
}

#[test]
fn protected_mount_locations_cover_aliases_of_both_visible_and_covered_filesystems() {
    let mounts = "1 0 0:1 / / rw - rootfs rootfs rw\n\
        2 1 0:2 /tenant/private /state/private rw - tmpfs tmpfs rw\n\
        3 2 0:3 / /state/private/deeper rw - tmpfs tmpfs rw\n\
        4 1 0:4 / /state/private rw - tmpfs tmpfs rw\n";
    let excluded = mounted_trees_beneath(mounts, Path::new("/state")).unwrap();
    for (minor, path) in [
        (2, "/tenant/private/secret"),
        (3, "/secret"),
        (4, "/secret"),
    ] {
        let alias = Location {
            device: nix::libc::makedev(0, minor),
            path: path.into(),
        };
        assert!(
            excluded.iter().any(|(_, root)| alias.overlaps(root)),
            "{alias:?}"
        );
    }
    let public = Location {
        device: nix::libc::makedev(0, 2),
        path: "/tenant/public".into(),
    };
    assert!(!excluded.iter().any(|(_, root)| public.overlaps(root)));
}
