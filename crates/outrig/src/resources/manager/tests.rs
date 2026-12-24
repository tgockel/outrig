use super::super::admission::tests::Fixture;
use super::*;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Trace {
    records: Vec<Record>,
    applied: Vec<String>,
    fail_record: Option<usize>,
    lose_reply: bool,
    fail_apply: bool,
    live: BTreeMap<u64, bool>,
    disconnected: bool,
}
struct TestAudit(Arc<Mutex<Trace>>);
impl Audit for TestAudit {
    fn persist(&mut self, record: &Record) -> io::Result<()> {
        let mut trace = self.0.lock().unwrap();
        if trace.fail_record == Some(trace.records.len()) {
            return Err(io::Error::other("injected audit failure"));
        }
        trace.records.push(record.clone());
        Ok(())
    }
}
struct ObservedWriter(Writer, Arc<Mutex<Trace>>);
impl Audit for ObservedWriter {
    fn persist(&mut self, record: &Record) -> io::Result<()> {
        self.0.persist(record)?;
        self.1.lock().unwrap().records.push(record.clone());
        Ok(())
    }
}

struct TestBackend {
    trace: Arc<Mutex<Trace>>,
    revision: u64,
}
impl Backend for TestBackend {
    fn apply(
        &mut self,
        command: Command,
        _: Option<&AdmittedSource>,
    ) -> Result<u64, ResourceFailure> {
        let mut trace = self.trace.lock().unwrap();
        if trace.fail_apply {
            return Err(failure(
                ResourceEffect::NotApplied,
                "injected before application",
            ));
        }
        match command {
            Command::Add { id, revision, .. } => {
                assert_eq!(
                    trace.records.last().unwrap().outcome,
                    "intent",
                    "publication before intent"
                );
                trace.live.insert(id, true);
                trace.applied.push(format!("add:{id}"));
                self.revision = revision;
            }
            Command::Remove { id } => {
                if trace.live.insert(id, false) == Some(true) {
                    self.revision += 1;
                }
                trace.applied.push(format!("remove:{id}"));
            }
            _ => {}
        }
        if trace.lose_reply {
            return Err(failure(
                ResourceEffect::PossiblyApplied,
                "injected lost reply",
            ));
        }
        Ok(self.revision)
    }
    fn health(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn disconnect(&mut self) {
        self.trace.lock().unwrap().disconnected = true;
    }
}
fn manager(f: Fixture) -> (tempfile::TempDir, ResourceManager, Arc<Mutex<Trace>>) {
    let spec = ResourceSpec::new("docs", "/docs", vec![], Path::new("/")).unwrap();
    let config = ResourceServiceConfig {
        session_id: "test".into(),
        resources: vec![spec],
        session_dir: f.path("state"),
        log_dir: f.path("logs"),
        runtime_dir: f.path("runtime"),
        mount_dir: f.path("state/mounts"),
    };
    let trace = Arc::new(Mutex::new(Trace::default()));
    let audit = Box::new(TestAudit(trace.clone()));
    let backend = Box::new(TestBackend {
        trace: trace.clone(),
        revision: 0,
    });
    let catalog = SourceCatalog::new(&config.resources).unwrap();
    let identity = ResourceDaemonIdentity {
        nonce: "test".into(),
        pid: 0,
        boot_id: "test".into(),
        start_time_ticks: 0,
        user_namespace: (0, 0),
        mount_namespace: (0, 0),
        mountpoints: vec![],
    };
    let mut manager =
        ResourceManager::with_parts(config, identity, f.admission, catalog, audit, backend);
    manager.started = true;
    (f.dir, manager, trace)
}
#[test]
fn intent_and_outcome_bracket_application_and_denials_are_audited() {
    let (dir, mut manager, trace) = manager(Fixture::new());
    let source = dir.path().join("allowed");
    let added = manager.add_human("operator", "docs", &source).unwrap();
    assert_eq!(added.revision, 1);
    let error = manager
        .remove_agent("claimed-owner", added.source_id)
        .unwrap_err();
    assert_eq!(error.effect, ResourceEffect::NotApplied);
    let records = &trace.lock().unwrap().records;
    assert_eq!(
        records.iter().map(|r| r.outcome).collect::<Vec<_>>(),
        ["intent", "applied", "refused"]
    );
    assert_eq!(records[0].source_id, Some(1));
    assert_eq!(records[1].revision, 1);
    assert!(records[0].admitted_identity.is_some());
    assert!(records[2].identity_is_claimed);
    assert_eq!(records[2].requester_class, "agent");
    assert!(manager.view_agent()[0].path.is_none());
}
#[test]
fn policy_failures_and_duplicate_additions_are_audited_without_publication() {
    let (dir, mut manager, trace) = manager(Fixture::new());
    manager
        .add_agent("child", "docs", &dir.path().join("allowed-other"))
        .unwrap_err();
    manager
        .add_human("operator", "docs", &dir.path().join("allowed"))
        .unwrap();
    manager
        .add_human("operator", "docs", &dir.path().join("allowed"))
        .unwrap_err();
    let trace = trace.lock().unwrap();
    assert_eq!(trace.applied.len(), 1);
    assert_eq!(trace.records.first().unwrap().outcome, "refused");
    assert_eq!(trace.records.last().unwrap().outcome, "refused");
}
#[test]
fn intent_failure_never_publishes_and_closes_both_mutation_paths() {
    let (dir, mut manager, trace) = manager(Fixture::new());
    trace.lock().unwrap().fail_record = Some(0);
    let notices = manager.subscribe_failures();
    let error = manager
        .add_agent("child", "docs", &dir.path().join("allowed"))
        .unwrap_err();
    assert_eq!(error.effect, ResourceEffect::NotApplied);
    assert!(notices.borrow().is_some());
    manager
        .add_human("operator", "docs", &dir.path().join("allowed"))
        .unwrap_err();
    manager.remove_human("operator", SourceId(1)).unwrap_err();
    assert!(trace.lock().unwrap().applied.is_empty());
}
#[test]
fn outcome_failure_revokes_only_the_unrecorded_addition_and_freezes_mutations() {
    let (dir, mut manager, trace) = manager(Fixture::new());
    let recorded = manager
        .add_human("operator", "docs", &dir.path().join("allowed-other"))
        .unwrap();
    trace.lock().unwrap().fail_record = Some(3);
    let error = manager
        .add_agent("child", "docs", &dir.path().join("allowed"))
        .unwrap_err();
    assert_eq!(error.effect, ResourceEffect::PossiblyApplied);
    manager
        .remove_human("operator", recorded.source_id)
        .unwrap_err();
    manager
        .add_agent("child", "docs", &dir.path().join("allowed"))
        .unwrap_err();
    let trace = trace.lock().unwrap();
    assert_eq!(trace.applied, ["add:1", "add:2", "remove:2"]);
    assert!(trace.live[&1]);
    assert!(!trace.live[&2]);
    assert!(!trace.disconnected, "recorded sources keep serving");
}
#[test]
fn removal_stands_when_its_outcome_cannot_be_recorded() {
    let (dir, mut manager, trace) = manager(Fixture::new());
    let added = manager
        .add_agent("child", "docs", &dir.path().join("allowed"))
        .unwrap();
    trace.lock().unwrap().fail_record = Some(3);
    let error = manager
        .remove_agent("different-child", added.source_id)
        .unwrap_err();
    assert_eq!(error.effect, ResourceEffect::PossiblyApplied);
    assert!(!trace.lock().unwrap().live[&1]);
    assert_eq!(manager.view_human()[0].active, Some(false));
}
#[test]
fn lost_reply_is_never_not_applied_or_replayed() {
    let (dir, mut manager, trace) = manager(Fixture::new());
    trace.lock().unwrap().lose_reply = true;
    let error = manager
        .add_human("operator", "docs", &dir.path().join("allowed"))
        .unwrap_err();
    assert_eq!(error.effect, ResourceEffect::PossiblyApplied);
    assert_eq!(
        trace.lock().unwrap().records.last().unwrap().outcome,
        "possibly_applied"
    );
    manager
        .add_human("operator", "docs", &dir.path().join("allowed"))
        .unwrap_err();
    assert_eq!(trace.lock().unwrap().applied, ["add:1"]);
}
#[test]
fn apply_failure_does_not_acknowledge_success() {
    let (dir, mut manager, trace) = manager(Fixture::new());
    trace.lock().unwrap().fail_apply = true;
    manager
        .add_human("operator", "docs", &dir.path().join("allowed"))
        .unwrap_err();
    assert!(trace.lock().unwrap().applied.is_empty());
    assert_eq!(
        trace.lock().unwrap().records.last().unwrap().outcome,
        "not_applied"
    );
}
#[test]
fn seeding_failure_disconnects_before_any_consumer_can_start() {
    let f = Fixture::new();
    let path = f.path("allowed");
    let (_dir, mut manager, trace) = manager(f);
    manager.started = false;
    manager.config.resources =
        vec![ResourceSpec::new("docs", "/docs", vec![path], Path::new("/")).unwrap()];
    trace.lock().unwrap().fail_record = Some(0);
    assert!(manager.start().is_err());
    assert!(trace.lock().unwrap().disconnected);
    assert!(trace.lock().unwrap().applied.is_empty());
}

#[test]
fn real_audit_writer_persists_jsonl_before_success_and_fails_closed_on_io_error() {
    let (dir, mut manager, trace) = manager(Fixture::new());
    let (file, parent) = manager.admission.audit_file().unwrap();
    manager.audit = Box::new(ObservedWriter(
        Writer::new(file, parent).unwrap(),
        trace.clone(),
    ));
    manager
        .add_human("operator", "docs", &dir.path().join("allowed"))
        .unwrap();
    let records = std::fs::read_to_string(dir.path().join("logs/resources.jsonl")).unwrap();
    let records = records
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["outcome"], "intent");
    assert_eq!(records[1]["outcome"], "applied");
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    manager.audit = Box::new(Writer::new(full, std::fs::File::open(dir.path()).unwrap()).unwrap());
    let error = manager
        .add_human("operator", "docs", &dir.path().join("allowed-other"))
        .unwrap_err();
    assert_eq!(error.effect, ResourceEffect::NotApplied);
    assert_eq!(trace.lock().unwrap().applied, ["add:1"]);
    assert!(manager.frozen);
}

/// Run on the host with OUTRIG_RESOURCE_DAEMON_EXE set to a freshly built CLI executable.
/// Unlike dropping the manager (which also kills by pidfd), this closes ONLY its channel.
#[cfg(feature = "e2e")]
#[test]
#[ignore = "requires local rootless Podman and OUTRIG_RESOURCE_DAEMON_EXE"]
fn supervisor_disconnect_stops_serving_without_unmounting() {
    supervisor_loss_test(true);
}

#[cfg(feature = "e2e")]
#[test]
#[ignore = "requires local rootless Podman and OUTRIG_RESOURCE_DAEMON_EXE"]
fn supervisor_death_stops_serving_even_when_its_channel_stays_open() {
    supervisor_loss_test(false);
}

#[cfg(feature = "e2e")]
fn supervisor_loss_test(close_channel: bool) {
    let executable = PathBuf::from(
        std::env::var_os("OUTRIG_RESOURCE_DAEMON_EXE").expect("absolute CLI executable"),
    );
    let f = Fixture::new();
    std::fs::create_dir_all(f.path("state/mounts/docs")).unwrap();
    std::fs::write(f.path("allowed/file"), b"recorded source").unwrap();
    let config = ResourceServiceConfig {
        session_id: "supervisor-loss-test".into(),
        resources: vec![
            ResourceSpec::new("docs", "/docs", vec![f.path("allowed")], Path::new("/")).unwrap(),
        ],
        session_dir: f.path("state"),
        log_dir: f.path("logs"),
        runtime_dir: f.path("runtime"),
        mount_dir: f.path("state/mounts"),
    };
    let root = f.dir.keep();
    let launcher = ResourceLauncher::new(executable, PathBuf::from("/usr/bin/podman")).unwrap();
    let mut manager = ResourceManager::prepare(config, f.admission, &launcher).unwrap();
    std::fs::write(root.join("owner.txt"), format!("{:?}", manager.identity())).unwrap();
    let mut lease_owner = if close_channel {
        None
    } else {
        let child = ProcessCommand::new("/usr/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) };
        assert!(fd >= 0);
        manager
            .backend
            .set_test_supervisor(unsafe { File::from_raw_fd(fd as i32) });
        Some(child)
    };
    manager.start().unwrap();
    if let Some(child) = &mut lease_owner {
        child.kill().unwrap();
        child.wait().unwrap();
        // The controller deliberately retains the socket, modeling a forked helper's copy.
    } else {
        manager.backend.disconnect();
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if manager.backend.health().is_err() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "orphan kept serving after supervisor loss"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let mount = root.join("state/mounts/docs");
    let output = ProcessCommand::new("/usr/bin/podman")
        .args(["unshare", "cat", "/proc/self/mountinfo"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let source = format!(" - fuse outrig-resource-{}-docs ", manager.identity().nonce);
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .any(|row| row.split_whitespace().nth(4) == mount.to_str() && row.contains(&source)),
        "EOF must not unmount underneath consumers"
    );
    assert!(
        ProcessCommand::new("/usr/bin/podman")
            .args(["unshare", "umount", "--"])
            .arg(mount)
            .status()
            .unwrap()
            .success()
    );
    drop(manager);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn repeated_removal_is_audited_as_unchanged_but_unknown_ids_are_refused() {
    let (dir, mut manager, trace) = manager(Fixture::new());
    let added = manager
        .add_human("operator", "docs", &dir.path().join("allowed"))
        .unwrap();
    assert!(added.changed);
    assert!(
        manager
            .remove_human("operator", added.source_id)
            .unwrap()
            .changed
    );
    let repeated = manager.remove_human("operator", added.source_id).unwrap();
    assert!(!repeated.changed);
    assert_eq!(repeated.revision, 2);
    assert_eq!(
        trace.lock().unwrap().records.last().unwrap().outcome,
        "unchanged"
    );
    assert_eq!(
        manager
            .remove_human("operator", SourceId(99))
            .unwrap_err()
            .effect,
        ResourceEffect::NotApplied
    );
}

#[cfg(feature = "e2e")]
fn bootstrap_fixture(
    point: &str,
    budget_ms: u64,
) -> (
    tempfile::TempDir,
    SourceAdmission,
    ResourceServiceConfig,
    ResourceLauncher,
) {
    let f = Fixture::new();
    for slot in ["first", "second"] {
        std::fs::create_dir_all(f.path(&format!("state/mounts/{slot}"))).unwrap();
    }
    let config = ResourceServiceConfig {
        session_id: "bootstrap-lifetime-test".into(),
        resources: ["first", "second"]
            .iter()
            .map(|name| {
                ResourceSpec::new(*name, format!("/{name}"), vec![], Path::new("/")).unwrap()
            })
            .collect(),
        session_dir: f.path("state"),
        log_dir: f.path("logs"),
        runtime_dir: f.path("runtime"),
        mount_dir: f.path("state/mounts"),
    };
    let launcher = super::super::daemon::tests::launcher(f.dir.path(), point, budget_ms);
    (f.dir, f.admission, config, launcher)
}

#[cfg(feature = "e2e")]
fn assert_bootstrap_mounts_and_cleanup(root: &Path, nonce: &str, first_mounted: bool) {
    let output = ProcessCommand::new("/usr/bin/podman")
        .args(["unshare", "cat", "/proc/self/mountinfo"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let mounts = String::from_utf8(output.stdout).unwrap();
    let mut found = Vec::new();
    for slot in ["first", "second"] {
        let target = root.join("state/mounts").join(slot);
        let source = format!(" - fuse outrig-resource-{nonce}-{slot} ");
        if mounts
            .lines()
            .any(|row| row.split_whitespace().nth(4) == target.to_str() && row.contains(&source))
        {
            found.push(slot);
            // No consumers have been started. The daemon is confirmed dead, and this is its
            // exact nonce-named mount, not merely a directory whose name resembles our slot.
            assert!(
                ProcessCommand::new("/usr/bin/podman")
                    .args(["unshare", "umount", "--"])
                    .arg(target)
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }
    assert_eq!(found, if first_mounted { vec!["first"] } else { vec![] });
}

#[cfg(feature = "e2e")]
#[test]
#[ignore = "requires local rootless Podman and /dev/fuse"]
fn retained_failed_manager_cannot_resume_bootstrap_after_cleanup() {
    for point in ["admission", "second"] {
        let (dir, admission, config, launcher) = bootstrap_fixture(point, 30_000);
        let root = dir.keep();
        eprintln!("retained-bootstrap evidence: {}", root.display());
        let mut manager = ResourceManager::prepare(config, admission, &launcher).unwrap();
        let pin = ProcPin::open(manager.identity().pid).unwrap();
        std::fs::write(root.join("owner.txt"), format!("{:?}", manager.identity())).unwrap();
        manager.backend.set_test_budget(Duration::from_secs(1));
        let error = manager.start().unwrap_err();
        assert_eq!(error.effect, ResourceEffect::PossiblyApplied);
        assert!(
            !error.message.contains("termination unconfirmed"),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(root.join("paused")).unwrap(), point);
        // The manager is deliberately retained, not dropped to trigger its destructor kill.
        // Its timeout must have already terminated the authenticated daemon.
        if let Ok(stat) = pin.stat() {
            let tail = &stat[stat.iter().rposition(|b| *b == b')').unwrap() + 1..];
            assert_eq!(
                std::str::from_utf8(tail).unwrap().split_whitespace().next(),
                Some("Z")
            );
        }
        assert_bootstrap_mounts_and_cleanup(&root, &manager.identity().nonce, point == "second");
        std::fs::write(root.join("resume"), "resume after owner's cleanup pass").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert_bootstrap_mounts_and_cleanup(&root, &manager.identity().nonce, false);
        drop(manager);
    }
}

#[cfg(feature = "e2e")]
#[test]
#[ignore = "requires local rootless Podman and /dev/fuse"]
fn bootstrap_monitor_covers_admission_and_gaps_between_mounts() {
    for point in ["admission", "second"] {
        for cause in ["channel", "supervisor", "deadline"] {
            let (dir, _admission, config, launcher) =
                bootstrap_fixture(point, if cause == "deadline" { 2_000 } else { 30_000 });
            let root = dir.keep();
            eprintln!("bootstrap {point}/{cause} evidence: {}", root.display());
            let nonce = format!("{:032x}", rand::random::<u128>());
            let (channel, endpoint) = Channel::pair(&nonce).unwrap();
            let child = ProcessCommand::new(&launcher.podman)
                .arg("unshare")
                .arg(&launcher.executable)
                .arg("__resource-daemon")
                .arg(&nonce)
                .stdin(Stdio::from(endpoint))
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap();
            let (hello, directory): (Reply, _) =
                channel.receive(0, Instant::now() + BUDGET).unwrap();
            let pin = ProcPin::from_directory(hello.pid, directory.unwrap()).unwrap();
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pin.pid(), 0) };
            assert!(fd >= 0);
            let pidfd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
            pin.ensure_live().unwrap();
            let mut lease = ProcessCommand::new("/usr/bin/sleep")
                .arg("60")
                .spawn()
                .unwrap();
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, lease.id(), 0) };
            assert!(fd >= 0);
            let supervisor = unsafe { File::from_raw_fd(fd as i32) };
            let probe = Probe::new(&pin, &[]).unwrap();
            // Use the process backend as an identity-safe kill/reap guard even on assertion
            // failure. Its destructor never unmounts or removes the retained evidence.
            let backend = ProcessBackend {
                channel,
                sequence: 1,
                child: Some(child),
                pidfd,
                supervisor,
                probe,
                budget: BUDGET,
            };
            let command = Command::Mount(Bootstrap {
                session_dir: config.session_dir,
                log_dir: config.log_dir,
                runtime_dir: config.runtime_dir,
                mount_dir: config.mount_dir,
                slots: vec!["first".into(), "second".into()],
                host_uid: unsafe { libc::geteuid() },
                host_gid: unsafe { libc::getegid() },
                uid: 0,
                gid: 0,
            });
            backend
                .channel
                .send(
                    1,
                    &command,
                    Some(&backend.supervisor),
                    Instant::now() + BUDGET,
                )
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !root.join("paused").exists() {
                assert!(Instant::now() < deadline, "bootstrap never reached pause");
                std::thread::sleep(Duration::from_millis(5));
            }
            match cause {
                "channel" => backend.channel.close(),
                "supervisor" => {
                    lease.kill().unwrap();
                    lease.wait().unwrap();
                }
                "deadline" => {}
                _ => unreachable!(),
            }
            super::super::protocol::wait(
                backend.pidfd.as_raw_fd(),
                libc::POLLIN,
                Instant::now() + Duration::from_secs(5),
            )
            .expect("bootstrap monitor must terminate the daemon");
            assert_bootstrap_mounts_and_cleanup(&root, &nonce, point == "second");
            std::fs::write(root.join("resume"), "late resume").unwrap();
            std::thread::sleep(Duration::from_millis(50));
            assert_bootstrap_mounts_and_cleanup(&root, &nonce, false);
            let _ = lease.kill();
            let _ = lease.wait();
            drop(backend);
        }
    }
}

#[test]
fn control_heavy_protected_path_refusal_preserves_the_healthy_audit_and_mutations() {
    let (dir, mut manager, trace) = manager(Fixture::new());
    let mut protected = dir.path().join("runtime");
    for _ in 0..17 {
        protected.push("\u{1}".repeat(200));
    }
    std::fs::create_dir_all(protected.join("denied")).unwrap();
    manager.config.runtime_dir = protected.clone();
    manager.admission = SourceAdmission::new(
        &Default::default(),
        &dir.path().join("state"),
        &dir.path().join("logs"),
        &protected,
    )
    .unwrap();
    let (file, parent) = manager.admission.audit_file().unwrap();
    manager.audit = Box::new(ObservedWriter(
        Writer::new(file, parent).unwrap(),
        trace.clone(),
    ));
    let denied = manager
        .add_human("operator", "docs", &protected.join("denied"))
        .unwrap_err();
    assert_eq!(denied.effect, ResourceEffect::NotApplied);
    assert!(
        !manager.frozen,
        "a large refusal must not disable a healthy sink"
    );
    let grant = manager
        .add_human("operator", "docs", &dir.path().join("allowed"))
        .unwrap();
    manager.remove_human("operator", grant.source_id).unwrap();
    let text = std::fs::read_to_string(dir.path().join("logs/resources.jsonl")).unwrap();
    let records = text
        .lines()
        .map(|line| {
            assert!(line.len() < 32 * 1024, "budget includes the newline");
            serde_json::from_str::<serde_json::Value>(line).unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(records.len(), 5);
    assert_eq!(records[0]["outcome"], "refused");
    assert_eq!(records[0]["requester_identity"], "operator");
    assert_eq!(
        records[0]["truncated_fields"],
        serde_json::json!(["reason"])
    );
    assert_eq!(records[4]["outcome"], "applied");
}
