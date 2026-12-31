//! A save and a fresh session against a mock model, with no replayed execution.
use super::mock_http::{self, MODEL, submit, text_reply};
use crate::harness::{DEFAULT_DRAIN, Reconciliation, SaveOptions, SessionBuilder, Storage};
use crate::python::testing::within;
use serde_json::json;
use std::sync::Arc;

fn config(addr: impl std::fmt::Display) -> crate::config::Config {
    crate::config::Config::load_from_str(&format!(
        r#"
default-model = "mock"
[providers.mock]
style = "messages"
base-url = "http://{addr}"
api-key = "${{OUTRIG_TEST_RESUME_KEY}}"
[models.mock]
provider = "mock"
identifier = "{MODEL}"
"#
    ))
    .unwrap()
}

#[tokio::test]
async fn checkpoint_round_trip_preserves_history_bytes_and_data_without_replay() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("index.json");
    let code = format!(
        "from pathlib import Path\np = Path({})\np.write_text('saved bytes')\nruntime.continuation.designate(paths=[str(p)], data={{'ticket':'u-42'}})",
        json!(file)
    );
    let (addr, mut requests) = mock_http::start(vec![submit("write", &code),text_reply("saved selection"),
        submit("inspect", &format!("assert len(runtime.history.turns) >= 2\nassert runtime.continuation.restored['ticket'] == 'u-42'\nfrom pathlib import Path\nassert Path({}).read_text() == 'saved bytes'\nassert 'p' not in globals()\nprint('restored assertions passed')",json!(file))),text_reply("continued")]).await;
    let storage: Arc<dyn Storage> = Arc::new(crate::harness::cut::MemoryStorage::default());
    let mut a = within(
        SessionBuilder::new(config(addr), None, None)
            .secrets(|_: &str| Some("test".into()))
            .host_workspace(workspace.path())
            .host_no_children()
            .storage(storage.clone())
            .start_on_host(),
    )
    .await
    .unwrap();
    a.user_channel()
        .unwrap()
        .send("prepare selected state")
        .await
        .unwrap();
    within(a.round()).await.unwrap();
    let before = a.export_history("primary").unwrap();
    let save = within(a.save(SaveOptions {
        preparation: None,
        ..Default::default()
    }))
    .await;
    assert!(save.staged, "{save:?}");
    let checkpoint = save.checkpoint.unwrap();
    within(a.shutdown(DEFAULT_DRAIN)).await;
    std::fs::remove_file(&file).unwrap();
    let mut builder = SessionBuilder::new(config(addr), None, None)
        .secrets(|_: &str| Some("test".into()))
        .host_workspace(workspace.path())
        .storage(storage.clone())
        .resume(checkpoint.clone(), Reconciliation::default());
    let mut events = builder.subscribe();
    let mut b = within(builder.start_on_host()).await.unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "saved bytes");
    assert_eq!(b.export_history("primary").unwrap().turns, before.turns);
    let outcome = b.resumed().unwrap();
    assert_eq!(outcome.checkpoint.as_ref(), Some(&checkpoint));
    assert!(outcome.notice.contains("index.json"));
    while let Ok(crate::harness::event::Received::Event(event)) = events.try_recv() {
        assert_ne!(event.kind(), "exec.submitted");
    }
    within(b.round()).await.unwrap();
    let history = b.export_history("primary").unwrap();
    assert!(
        serde_json::to_string(&history.turns[before.turns.len()])
            .unwrap()
            .contains("new interpreter")
    );
    let calls = mock_http::drain(&mut requests);
    assert_eq!(calls.len(), 4);
    let inspected = super::agent_tests::tool_result(&calls[3], "inspect");
    assert!(
        inspected.contains("restored assertions passed"),
        "{inspected}"
    );
    within(b.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn failure_after_file_restore_names_remaining_writes_and_stops_interpreter() {
    use crate::harness::{
        ApplicationSpec, CapturedFile, DesignatedPath, Designation, Manifest, Package,
    };
    let workspace = tempfile::tempdir().unwrap();
    let app = tempfile::tempdir().unwrap();
    let pid_file = workspace.path().join("interpreter.pid");
    std::fs::write(app.path().join("broken.py"),format!("import os\nfrom pathlib import Path\nPath({}).write_text(str(os.getpid()))\nraise RuntimeError('import deliberately failed')",json!(pid_file))).unwrap();
    let file = workspace.path().join("index.json");
    let bytes = b"restored before import".to_vec();
    let history =
        serde_json::from_value(json!({"format":"outrig.conversation","version":1,"turns":[]}))
            .unwrap();
    let manifest = Manifest {
        version: 1,
        identity: "old-1".into(),
        sequence: 0,
        designation: Designation {
            paths: vec![DesignatedPath {
                path: file.clone(),
                host_path: "/obsolete".into(),
                agent: "primary".into(),
            }],
            ..Default::default()
        },
        files: vec![CapturedFile {
            path: file.clone(),
            host_path: "/obsolete".into(),
            digest: blake3::hash(&bytes).to_hex().to_string(),
            size: bytes.len() as u64,
            directory: false,
        }],
        unsupported: vec![],
        quiesced: vec![],
        mount_captures: Vec::new(),
        uncontrolled: vec![],
        obligations: json!({}),
        dispositions: vec![],
        uncertainty: vec![],
    };
    let package = Package::new(
        manifest,
        [("primary".into(), history)].into(),
        [(file.clone(), bytes.clone())].into(),
    );
    let (addr, _requests) = mock_http::start(vec![]).await;
    let mut builder = SessionBuilder::new(config(addr), None, None)
        .secrets(|_: &str| Some("test".into()))
        .host_workspace(workspace.path())
        .application(ApplicationSpec::directory(app.path()).imports(["broken"]))
        .resume(package, Reconciliation::default());
    let mut events = builder.subscribe();
    let error = within(builder.start_on_host())
        .await
        .err()
        .expect("import must fail")
        .to_string();
    assert!(error.contains("import deliberately failed"), "{error}");
    assert!(
        error.contains("no rollback") && error.contains(file.to_str().unwrap()),
        "{error}"
    );
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    // Interrupted starts do not publish a normal shutdown report. The interpreter owner is
    // dropped by abandon; prove that the process which ran the failing import exits.
    let pid: i32 = std::fs::read_to_string(pid_file).unwrap().parse().unwrap();
    within(async {
        loop {
            if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None)
                == Err(nix::errno::Errno::ESRCH)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    while let Ok(crate::harness::event::Received::Event(event)) = events.try_recv() {
        assert_ne!(event.kind(), "exec.submitted");
    }
}

#[tokio::test]
async fn another_save_keeps_uncertain_tickets_and_authoritative_records_until_resolved() {
    use crate::harness::{
        DesignatedDatum, Designation, EffectOutcome, Manifest, Package, ReconciledFact,
    };
    let history =
        serde_json::from_value(json!({"format":"outrig.conversation","version":1,"turns":[]}))
            .unwrap();
    let uncertain = json!({"operation":"upload","ticket":"u-42","state":"uncertain"});
    let manifest = Manifest {
        version: 1,
        identity: "old-1".into(),
        sequence: 0,
        designation: Designation {
            data: vec![DesignatedDatum {
                name: "ticket".into(),
                r#type: "str".into(),
                value: json!("u-42"),
                agent: "primary".into(),
            }],
            ..Default::default()
        },
        files: vec![],
        unsupported: vec![],
        quiesced: vec![],
        mount_captures: Vec::new(),
        uncontrolled: vec![],
        obligations: json!({}),
        dispositions: vec![],
        uncertainty: vec![uncertain.clone()],
    };
    let mut package = Package::new(
        manifest,
        [("primary".into(), history)].into(),
        Default::default(),
    );
    let (addr, mut requests) = mock_http::start(vec![]).await;
    let storage: Arc<dyn Storage> = Arc::new(crate::harness::cut::MemoryStorage::default());
    for (id, outcome, remaining) in [
        ("next", EffectOutcome::Uncertain, 1),
        ("third", EffectOutcome::Completed, 0),
    ] {
        let facts = Reconciliation::default().with_fact(
            "upload ledger",
            ReconciledFact::Effect {
                ticket: "u-42".into(),
                outcome,
                detail: None,
            },
        );
        let session = within(
            SessionBuilder::new(config(addr), None, None)
                .secrets(|_: &str| Some("test".into()))
                .host_id(id)
                .storage(storage.clone())
                .resume(package, facts)
                .start_on_host(),
        )
        .await
        .unwrap();
        let parent = session.resumed().unwrap().checkpoint.unwrap();
        let saved = within(session.save(SaveOptions {
            preparation: None,
            ..Default::default()
        }))
        .await;
        assert!(saved.staged, "{saved:?}");
        assert_eq!(
            saved.checkpoint.as_ref().unwrap().resumed_from.as_deref(),
            Some(&parent)
        );
        package = storage
            .read(saved.identity.as_ref().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(package.manifest().uncertainty.len(), remaining);
        if remaining == 1 {
            assert_eq!(package.manifest().uncertainty[0], uncertain);
        }
        assert_eq!(package.manifest().designation.data[0].value, json!("u-42"));
        assert_eq!(
            package.manifest().obligations["reconciliation"]["facts"]
                .as_array()
                .unwrap()
                .len(),
            if id == "next" { 1 } else { 2 }
        );
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }
    assert!(
        mock_http::drain(&mut requests).is_empty(),
        "saving never replays the upload or calls the model"
    );
}
