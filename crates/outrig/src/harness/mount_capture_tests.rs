use super::super::{CutStatus, DesignatedPath, SaveOptions, Session, SessionBuilder, Storage};
use super::*;
use crate::python::testing::within;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

fn validate_snapshot(
    request: &MountCaptureRequest,
    snapshot: BTreeMap<PathBuf, SnapshotEntry>,
) -> Result<super::super::cut::Capture, String> {
    super::validate_snapshot(request, snapshot, &|| false)
}

#[derive(Default)]
struct Adapter {
    calls: AtomicUsize,
    fail: AtomicBool,
    wait: AtomicBool,
    dropped: AtomicBool,
}

impl MountCapture for Adapter {
    fn capture(
        &self,
        request: MountCaptureRequest,
    ) -> StorageFuture<'_, BTreeMap<PathBuf, SnapshotEntry>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                return Err("snapshot unavailable".into());
            }
            struct Dropped<'a>(&'a AtomicBool);
            impl Drop for Dropped<'_> {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            let _guard = Dropped(&self.dropped);
            if self.wait.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            // Simulate a writer advancing the live backing store after its snapshot point.
            // The package must retain the returned snapshot, not reread these newer bytes.
            for path in &request.paths {
                std::fs::write(
                    request
                        .host
                        .join(path.strip_prefix(&request.mount).unwrap()),
                    b"after snapshot",
                )
                .unwrap();
            }
            Ok(request
                .paths
                .into_iter()
                .map(|p| (p, SnapshotEntry::File(b"snapshot".to_vec())))
                .collect())
        })
    }
}

fn guarantee(writers: Vec<SnapshotWriter>) -> SnapshotGuarantee {
    SnapshotGuarantee::new(
        "test atomic mount snapshot including completed writes",
        writers,
    )
}

fn request() -> MountCaptureRequest {
    MountCaptureRequest {
        mount: "/mnt".into(),
        host: "/host".into(),
        paths: vec!["/mnt/tree".into()],
        max_bytes: 8,
        deadline: Instant::now() + Duration::from_secs(10),
    }
}

#[test]
fn snapshots_are_bounded_complete_selected_trees_with_engine_digests() {
    let req = request();
    let tree = BTreeMap::from([
        (PathBuf::from("/mnt/tree"), SnapshotEntry::Directory),
        ("/mnt/tree/empty".into(), SnapshotEntry::Directory),
        (
            "/mnt/tree/file".into(),
            SnapshotEntry::File(b"snapshot".to_vec()),
        ),
    ]);
    let capture = validate_snapshot(&req, tree.clone()).unwrap();
    assert_eq!(capture.entries.len(), 3);
    assert_eq!(capture.entries[2].host_path, Path::new("/host/tree/file"));
    assert_eq!(
        capture.entries[2].digest,
        blake3::hash(b"snapshot").to_hex().to_string()
    );
    let mut digest = blake3::Hasher::new();
    for name in [b"empty".as_slice(), b"file".as_slice()] {
        digest.update(&(name.len() as u64).to_le_bytes());
        digest.update(name);
    }
    assert_eq!(
        capture.entries[0].digest,
        digest.finalize().to_hex().to_string()
    );
    let source = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(source.path().join("tree/empty")).unwrap();
    std::fs::write(source.path().join("tree/file"), b"snapshot").unwrap();
    let selections =
        super::super::continuation::Selections::new(vec![("/mnt".into(), source.path().into())]);
    let designation = Designation {
        paths: vec![DesignatedPath {
            path: "/mnt/tree".into(),
            host_path: source.path().join("tree"),
            agent: "primary".into(),
        }],
        ..Default::default()
    };
    let direct = super::super::cut::capture(&selections, &designation, 8).unwrap();
    let mut local = req.clone();
    local.host = source.path().into();
    assert_eq!(
        validate_snapshot(&local, tree.clone()).unwrap().entries,
        direct.entries
    );
    let mut too_small = req.clone();
    too_small.max_bytes = 7;
    assert!(
        validate_snapshot(&too_small, tree.clone())
            .unwrap_err()
            .contains("byte budget")
    );
    for (path, entry, why) in [
        (
            "/mnt/extra",
            SnapshotEntry::File(Vec::new()),
            "undesignated",
        ),
        (
            "/mnt/tree/missing/file",
            SnapshotEntry::File(Vec::new()),
            "omitted directory",
        ),
        (
            "/mnt/tree/../escape",
            SnapshotEntry::File(Vec::new()),
            "non-normalized",
        ),
        (
            "/mnt/tree/bad\0name",
            SnapshotEntry::Directory,
            "non-normalized",
        ),
        (
            "/mnt/tree/file/child",
            SnapshotEntry::Directory,
            "file as a parent",
        ),
    ] {
        let mut bad = tree.clone();
        bad.insert(path.into(), entry);
        assert!(
            validate_snapshot(&req, bad).unwrap_err().contains(why),
            "{why}"
        );
    }
    let mut missing = tree;
    missing.remove(Path::new("/mnt/tree"));
    assert!(
        validate_snapshot(&req, missing)
            .unwrap_err()
            .contains("omitted selected")
    );
    let too_many = (0..10_001)
        .map(|n| {
            (
                PathBuf::from(format!("/mnt/tree/{n}")),
                SnapshotEntry::Directory,
            )
        })
        .collect();
    assert!(
        validate_snapshot(&req, too_many)
            .unwrap_err()
            .contains("entry bound")
    );
    let mut deep = BTreeMap::from([(PathBuf::from("/mnt/tree"), SnapshotEntry::Directory)]);
    let mut path = PathBuf::from("/mnt/tree");
    for _ in 0..129 {
        path.push("d");
        deep.insert(path.clone(), SnapshotEntry::Directory);
    }
    assert!(
        validate_snapshot(&req, deep)
            .unwrap_err()
            .contains("depth bound")
    );
}

#[test]
fn coverage_is_exact_and_requires_every_selected_mount_not_ancestor_registration() {
    let outer = tempfile::tempdir().unwrap();
    let inner = tempfile::tempdir().unwrap();
    std::fs::write(outer.path().join("file"), b"a").unwrap();
    std::fs::write(inner.path().join("file"), b"b").unwrap();
    let mounts = vec![
        (PathBuf::from("/mnt"), outer.path().into()),
        ("/mnt/nested".into(), inner.path().into()),
    ];
    let selections = super::super::continuation::Selections::new(mounts.clone());
    let writer = SnapshotWriter::McpService("writer".into());
    let mut registrations = vec![Registration {
        mount: "/mnt".into(),
        guarantee: guarantee(vec![writer.clone()]),
        adapter: Arc::new(Adapter::default()),
    }];
    let mut designation = Designation {
        paths: vec![DesignatedPath {
            path: "/mnt/file".into(),
            host_path: outer.path().join("file"),
            agent: "primary".into(),
        }],
        ..Default::default()
    };
    let make = |d: &Designation, r: &[Registration]| {
        CapturePlan::new(&selections, d, r, 100, Instant::now()).unwrap()
    };
    assert!(make(&designation, &registrations).covers(&writer));
    assert!(
        !make(&designation, &registrations)
            .covers(&SnapshotWriter::McpService("writer-two".into()))
    );
    designation.paths.push(DesignatedPath {
        path: "/mnt/nested/file".into(),
        host_path: inner.path().join("file"),
        agent: "primary".into(),
    });
    let partial = make(&designation, &registrations);
    assert_eq!(partial.direct.paths.len(), 1);
    assert!(!partial.covers(&writer));
    registrations.push(Registration {
        mount: "/mnt/nested".into(),
        ..registrations[0].clone()
    });
    assert!(make(&designation, &registrations).covers(&writer));
    assert!(validate_registrations(&registrations, &mounts).is_ok());
    registrations.push(registrations[0].clone());
    assert!(
        validate_registrations(&registrations, &mounts)
            .unwrap_err()
            .contains("duplicate")
    );
    registrations.pop();
    registrations[0].mount = "/unknown".into();
    assert!(
        validate_registrations(&registrations, &mounts)
            .unwrap_err()
            .contains("not a declared")
    );
    designation.paths[0].path = "/mnt".into();
    designation.paths[0].host_path = outer.path().into();
    assert!(CapturePlan::new(&selections, &designation, &[], 100, Instant::now()).is_err());
}

async fn session(
    root: &Path,
    adapter: Arc<dyn MountCapture>,
    covered: bool,
) -> (Session, Arc<super::super::cut::MemoryStorage>) {
    let storage = Arc::new(super::super::cut::MemoryStorage::default());
    let writers = if covered {
        vec![SnapshotWriter::Service("writer".into())]
    } else {
        Vec::new()
    };
    let session = within(
        SessionBuilder::new(crate::config::Config::default(), None, None)
            .no_primary()
            .host_workspace(root)
            .host_no_children()
            .serve("writer", super::super::services_tests::Fixture::new())
            .mount_capture(root, guarantee(writers), adapter)
            .storage(storage.clone())
            .start_on_host(),
    )
    .await
    .unwrap();
    (session, storage)
}

async fn select(session: &Session, file: &Path) {
    let worker = session
        .interpreter()
        .for_agent(crate::python::host::PRIMARY);
    within(worker.open(crate::python::host::PRIMARY))
        .await
        .unwrap();
    let mut execution = worker
        .submit(&format!(
            "runtime.continuation.designate(paths=[{file:?}], data={{'ticket': 42}})"
        ))
        .unwrap();
    assert!(matches!(
        within(execution.outcome()).await,
        crate::python::host::Outcome::Ok(_)
    ));
}

fn options() -> SaveOptions {
    SaveOptions {
        preparation: None,
        ..Default::default()
    }
}

#[tokio::test]
async fn successful_snapshot_is_used_once_and_coverage_is_not_reported_as_quiescence() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("file");
    std::fs::write(&file, b"before snapshot").unwrap();
    let adapter = Arc::new(Adapter::default());
    let (session, storage) = session(root.path(), adapter.clone(), true).await;
    let empty = within(session.save(options())).await;
    assert_eq!(empty.status, CutStatus::Staged, "{empty:?}");
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);
    select(&session, &file).await;
    let cut = within(session.save(options())).await;
    assert_eq!(cut.status, CutStatus::Staged, "{cut:?}");
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 1);
    let package = storage
        .read(cut.identity.as_ref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(package.file(&file).unwrap(), b"snapshot");
    assert_eq!(std::fs::read(&file).unwrap(), b"after snapshot");
    assert_eq!(package.manifest().designation.data[0].value, 42);
    assert_eq!(package.manifest().mount_captures.len(), 1);
    assert!(package.manifest().uncontrolled.is_empty());
    assert!(
        !package
            .manifest()
            .quiesced
            .iter()
            .any(|s| s.contains("writer"))
    );
    super::super::restore_files::validate_files(&package).unwrap();
    let slept = within(session.prepare_sleep(options())).await;
    assert!(matches!(
        slept,
        super::super::SleepPreparation::Committed { .. }
    ));
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 2);
    within(session.shutdown(super::super::DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn uncovered_writers_still_refuse_or_degrade_and_adapter_failure_never_falls_back() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("file");
    std::fs::write(&file, b"live").unwrap();
    let adapter = Arc::new(Adapter::default());
    let (session, storage) = session(root.path(), adapter.clone(), false).await;
    select(&session, &file).await;
    let refused = within(session.save(options())).await;
    assert_eq!(refused.status, CutStatus::Refused);
    assert!(
        refused
            .blockers
            .iter()
            .any(|b| b.contains("service writer"))
    );
    let degraded = within(session.save(SaveOptions {
        allow_degraded: true,
        ..options()
    }))
    .await;
    assert_eq!(degraded.status, CutStatus::Degraded, "{degraded:?}");
    let package = storage
        .read(degraded.identity.as_ref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(package.manifest().mount_captures.len(), 1);
    adapter.fail.store(true, Ordering::SeqCst);
    let failed = within(session.save(SaveOptions {
        allow_degraded: true,
        ..options()
    }))
    .await;
    assert!(!failed.staged);
    assert!(
        failed
            .blockers
            .iter()
            .any(|b| b.contains("snapshot unavailable"))
    );
    within(session.shutdown(super::super::DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn adapter_deadline_drops_its_future_releases_admission_and_a_later_save_can_succeed() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("file");
    std::fs::write(&file, b"live").unwrap();
    let adapter = Arc::new(Adapter::default());
    adapter.wait.store(true, Ordering::SeqCst);
    let (session, _) = session(root.path(), adapter.clone(), true).await;
    select(&session, &file).await;
    let failed = within(session.save(SaveOptions {
        deadline: Duration::from_secs(1),
        ..options()
    }))
    .await;
    assert!(!failed.staged);
    assert!(adapter.dropped.load(Ordering::SeqCst));
    adapter.wait.store(false, Ordering::SeqCst);
    let saved = within(session.save(options())).await;
    assert_eq!(saved.status, CutStatus::Staged, "{saved:?}");
    within(session.shutdown(super::super::DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn snapshot_coverage_does_not_settle_a_running_call() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("file");
    std::fs::write(&file, b"live").unwrap();
    let adapter = Arc::new(Adapter::default());
    let (session, _) = session(root.path(), adapter.clone(), true).await;
    select(&session, &file).await;
    let worker = session
        .interpreter()
        .for_agent(crate::python::host::PRIMARY);
    let mut call = worker.submit("writer.sleep(secs=2)").unwrap();
    // The live execution occupies its slot until its call has actually answered.
    let refused = within(session.save(SaveOptions {
        deadline: Duration::from_secs(1),
        ..options()
    }))
    .await;
    assert!(!refused.staged, "{refused:?}");
    assert!(!refused.blockers.is_empty());
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);
    assert!(matches!(
        within(call.outcome()).await,
        crate::python::host::Outcome::Ok(_)
    ));
    assert_eq!(
        within(session.save(options())).await.status,
        CutStatus::Staged
    );
    within(session.shutdown(super::super::DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn cancelling_an_adapter_releases_its_future_without_staging() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("file");
    std::fs::write(&file, b"live").unwrap();
    let adapter = Arc::new(Adapter::default());
    adapter.wait.store(true, Ordering::SeqCst);
    let (session, _) = session(root.path(), adapter.clone(), true).await;
    select(&session, &file).await;
    let options = options();
    let cancellation = options.cancellation.clone();
    let cancel = async {
        while adapter.calls.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cancellation.cancel();
    };
    let (failed, ()) = within(async { tokio::join!(session.save(options), cancel) }).await;
    assert_eq!(failed.status, CutStatus::Cancelled);
    assert!(!failed.staged);
    assert!(adapter.dropped.load(Ordering::SeqCst));
    within(session.shutdown(super::super::DEFAULT_DRAIN)).await;
}

#[test]
fn planning_does_not_open_roots_before_their_writers_are_held() {
    let source = tempfile::tempdir().unwrap();
    let path = source.path().join("selected");
    std::fs::write(&path, b"before").unwrap();
    let selections =
        super::super::continuation::Selections::new(vec![("/mnt".into(), source.path().into())]);
    let designation = Designation {
        paths: vec![DesignatedPath {
            path: "/mnt/selected".into(),
            host_path: path.clone(),
            agent: "primary".into(),
        }],
        ..Default::default()
    };
    std::fs::remove_file(&path).unwrap();
    // A writer can be between unlink and replacement before the cut establishes its hold.
    let plan = CapturePlan::new(&selections, &designation, &[], 100, Instant::now()).unwrap();
    assert_eq!(plan.direct.paths, designation.paths);
    std::fs::write(&path, b"after hold").unwrap();
    let captured = super::super::cut::capture(&selections, &plan.direct, 100).unwrap();
    assert_eq!(captured.files[Path::new("/mnt/selected")], b"after hold");
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink("missing", &path).unwrap();
    // Mapping still routes the path, but the actual post-hold reader rejects the symlink.
    assert!(CapturePlan::new(&selections, &designation, &[], 100, Instant::now()).is_ok());
    assert!(super::super::cut::capture(&selections, &designation, 100).is_err());
}

struct ChangingRoot {
    symlink: bool,
    replace_mount: bool,
}
impl MountCapture for ChangingRoot {
    fn capture(
        &self,
        request: MountCaptureRequest,
    ) -> StorageFuture<'_, BTreeMap<PathBuf, SnapshotEntry>> {
        Box::pin(async move {
            let selected = &request.paths[0];
            let root = request
                .host
                .join(selected.strip_prefix(&request.mount).unwrap());
            let directory = root.is_dir();
            let snapshot = if directory {
                BTreeMap::from([
                    (selected.clone(), SnapshotEntry::Directory),
                    (
                        selected.join("file"),
                        SnapshotEntry::File(std::fs::read(root.join("file")).unwrap()),
                    ),
                ])
            } else {
                BTreeMap::from([(
                    selected.clone(),
                    SnapshotEntry::File(std::fs::read(&root).unwrap()),
                )])
            };
            if self.replace_mount {
                std::fs::rename(&request.host, request.host.with_extension("old")).unwrap();
                std::fs::create_dir(&request.host).unwrap();
            } else {
                if directory {
                    std::fs::remove_dir_all(&root).unwrap();
                } else {
                    std::fs::remove_file(&root).unwrap();
                }
                if self.symlink {
                    std::os::unix::fs::symlink("missing-target", &root).unwrap();
                }
            }
            Ok(snapshot)
        })
    }
}

#[tokio::test]
async fn an_owned_snapshot_survives_unlinked_or_replaced_live_file_and_directory_roots() {
    for directory in [false, true] {
        for symlink in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("mount");
            std::fs::create_dir(&root).unwrap();
            let selected = root.join("selected");
            let file = if directory {
                std::fs::create_dir(&selected).unwrap();
                selected.join("file")
            } else {
                selected.clone()
            };
            std::fs::write(&file, b"snapshot").unwrap();
            let (session, storage) = session(
                &root,
                Arc::new(ChangingRoot {
                    symlink,
                    replace_mount: false,
                }),
                true,
            )
            .await;
            select(&session, &selected).await;
            let cut = within(session.save(options())).await;
            assert_eq!(
                cut.status,
                CutStatus::Staged,
                "directory={directory}, symlink={symlink}: {cut:?}"
            );
            let package = storage
                .read(cut.identity.as_ref().unwrap())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(package.file(&file).unwrap(), b"snapshot");
            assert_eq!(package.manifest().mount_captures.len(), 1);
            super::super::restore_files::validate_files(&package).unwrap();
            within(session.shutdown(super::super::DEFAULT_DRAIN)).await;
        }
    }
}

#[tokio::test]
async fn snapshot_coverage_does_not_waive_mounted_source_identity() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("mount");
    std::fs::create_dir(&root).unwrap();
    let selected = root.join("selected");
    std::fs::write(&selected, b"snapshot").unwrap();
    let (session, _) = session(
        &root,
        Arc::new(ChangingRoot {
            symlink: false,
            replace_mount: true,
        }),
        true,
    )
    .await;
    select(&session, &selected).await;
    let cut = within(session.save(options())).await;
    assert!(!cut.staged);
    assert!(
        cut.blockers.iter().any(|b| b.contains("launch identity")),
        "{cut:?}"
    );
    within(session.shutdown(super::super::DEFAULT_DRAIN)).await;
}

#[test]
fn indexed_validation_handles_ten_thousand_selected_files_and_checks_cancellation() {
    let mut request = request();
    request.paths = (0..10_000)
        .map(|n| PathBuf::from(format!("/mnt/file-{n}")))
        .collect();
    let snapshot: BTreeMap<_, _> = request
        .paths
        .iter()
        .map(|p| (p.clone(), SnapshotEntry::File(Vec::new())))
        .collect();
    assert_eq!(
        validate_snapshot(&request, snapshot.clone())
            .unwrap()
            .entries
            .len(),
        10_000
    );
    let checks = std::cell::Cell::new(0);
    let result = super::validate_snapshot(&request, snapshot, &|| {
        checks.set(checks.get() + 1);
        checks.get() > 10_100 // indexing finished; cancellation while validating entries
    });
    assert!(result.unwrap_err().contains("cancelled"));
    assert_eq!(checks.get(), 10_101);
    request.deadline = Instant::now();
    assert!(
        validate_snapshot(&request, BTreeMap::new())
            .unwrap_err()
            .contains("deadline")
    );
}

#[test]
fn cancellation_is_checked_between_snapshot_hash_chunks_and_the_next_validation_succeeds() {
    let mut request = request();
    request.max_bytes = 4 << 20;
    let snapshot = BTreeMap::from([(
        request.paths[0].clone(),
        SnapshotEntry::File(vec![255; 4 << 20]),
    )]);
    let checks = std::cell::Cell::new(0);
    let result = super::validate_snapshot(&request, snapshot, &|| {
        checks.set(checks.get() + 1);
        checks.get() > 16
    });
    assert!(result.unwrap_err().contains("cancelled"));
    assert_eq!(checks.get(), 17);
    let small = BTreeMap::from([(
        request.paths[0].clone(),
        SnapshotEntry::File(b"snapshot".to_vec()),
    )]);
    assert!(validate_snapshot(&request, small).is_ok());
}

#[tokio::test]
async fn invalid_live_roots_still_refuse_before_invoking_an_adapter() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("file");
    std::fs::write(&file, b"live").unwrap();
    let adapter = Arc::new(Adapter::default());
    let (session, _) = session(root.path(), adapter.clone(), true).await;
    select(&session, &file).await;
    std::fs::remove_file(&file).unwrap();
    assert!(!within(session.save(options())).await.staged);
    std::os::unix::fs::symlink("missing", &file).unwrap();
    assert!(!within(session.save(options())).await.staged);
    assert_eq!(adapter.calls.load(Ordering::SeqCst), 0);
    within(session.shutdown(super::super::DEFAULT_DRAIN)).await;
}

#[test]
fn mount_revalidation_checks_the_container_view_not_only_the_host_source() {
    let host = tempfile::tempdir().unwrap();
    let container = tempfile::tempdir().unwrap();
    let selections = super::super::continuation::Selections::new(vec![(
        container.path().into(),
        host.path().into(),
    )]);
    let view = crate::python::process_view::VerifiedView::read(Arc::new(
        crate::proc_pin::ProcPin::open(std::process::id()).unwrap(),
    ))
    .unwrap();
    assert!(
        selections
            .verify_capture_mount(container.path(), &view)
            .unwrap_err()
            .contains("does not match")
    );
}
