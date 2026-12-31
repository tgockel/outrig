//! Resume acceptance against real fresh interpreters and mock model endpoints.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use serde_json::json;

use super::agent_tests::{round, round_end, tool_result};
use super::mock_http::{self, MODEL, submit, text_reply};
use crate::config::Config;
use crate::harness::history::Conversation;
use crate::harness::{
    ApplicationSpec, DEFAULT_DRAIN, Designation, Manifest, Package, Reconciliation, ResumeOptions,
    RoundOutcome, RoundStop, SaveOptions, SessionBuilder, Stopped, Storage,
};
use crate::python::testing::within;

fn config(addr: SocketAddr) -> Config {
    Config::load_from_str(&format!(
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

fn package(root: &str, continuation: serde_json::Value) -> Package {
    let history: Conversation = serde_json::from_value(json!({
        "format": "outrig.conversation", "version": 1, "turns": [], "promoted": [],
        "continuation": continuation,
    }))
    .unwrap();
    Package::new(
        Manifest {
            version: 1,
            identity: "acceptance-1".into(),
            sequence: 0,
            designation: Designation::default(),
            files: vec![],
            unsupported: vec![],
            quiesced: vec![],
            mount_captures: Vec::new(),
            uncontrolled: vec![],
            obligations: json!({}),
            dispositions: vec![],
            uncertainty: vec![],
        },
        BTreeMap::from([(root.into(), history)]),
        BTreeMap::new(),
    )
}

fn app_builder(addr: SocketAddr, root: &Path, app: &Path, label: &str) -> SessionBuilder {
    SessionBuilder::new(config(addr), None, None)
        .secrets(|_: &str| Some("test".into()))
        .host_workspace(root)
        .binding_places(&root.join("packages"), vec![], &root.join("approvals"))
        .application(
            ApplicationSpec::directory(app)
                .imports(["resume_fixture"])
                .label(label),
        )
}

/// A module factory is deliberately run at provisioning, not reconstructed from checkpoint
/// state. Its old object was mutated before saving; the replacement has a fresh token, its
/// factory has run exactly once, and none of the old object's attributes survives.
#[tokio::test]
async fn changed_application_identity_is_reported_and_factory_authority_is_fresh() {
    let root = tempfile::tempdir().unwrap();
    let app = tempfile::tempdir().unwrap();
    let source = |version: &str| {
        format!(
            r#"
import uuid
from types import SimpleNamespace
VERSION = {version:?}
factory_calls = 0
def make_resource():
    global factory_calls
    factory_calls += 1
    return SimpleNamespace(token=str(uuid.uuid4()))
resource = make_resource()
"#
        )
    };
    std::fs::write(app.path().join("resume_fixture.py"), source("old")).unwrap();
    let first_code = r#"
import resume_fixture
assert resume_fixture.VERSION == 'old'
assert resume_fixture.factory_calls == 1
resume_fixture.resource.obsolete_claim = 'old-authority'
runtime.continuation.designate(data={'old-token': resume_fixture.resource.token})
print('original factory checked')
"#;
    let resumed_code = r#"
import resume_fixture
assert resume_fixture.VERSION == 'new'
assert resume_fixture.factory_calls == 1, resume_fixture.factory_calls
assert not hasattr(resume_fixture.resource, 'obsolete_claim')
assert resume_fixture.resource.token != runtime.continuation.restored['old-token']
print('fresh factory checked')
"#;
    let (addr, mut requests) = mock_http::start(vec![
        submit("old-factory", first_code),
        text_reply("saved resource"),
        submit("fresh-factory", resumed_code),
        text_reply("fresh resource"),
    ])
    .await;
    let storage: Arc<dyn Storage> = Arc::new(crate::harness::cut::MemoryStorage::default());
    let mut first = within(
        app_builder(addr, root.path(), app.path(), "old-release")
            .storage(Arc::clone(&storage))
            .start_on_host(),
    )
    .await
    .unwrap();
    assert_eq!(
        round(&mut first, "inspect the original factory").await,
        "saved resource"
    );
    let old_identity = first.application().unwrap().clone();
    let saved = within(first.save(SaveOptions {
        preparation: None,
        ..Default::default()
    }))
    .await;
    assert!(saved.staged, "{saved:?}");
    let checkpoint = saved.checkpoint.unwrap();
    let report = within(first.shutdown(DEFAULT_DRAIN)).await;
    assert_eq!(report.stopped, Stopped::Proven, "{report:?}");

    std::fs::write(app.path().join("resume_fixture.py"), source("new")).unwrap();
    let mut resumed = within(
        app_builder(addr, root.path(), app.path(), "new-release")
            .storage(storage)
            .resume(checkpoint, Reconciliation::default())
            .start_on_host(),
    )
    .await
    .unwrap();
    let new_identity = resumed.application().unwrap();
    assert_ne!(old_identity.digest, new_identity.digest);
    let outcome = resumed.resumed().unwrap();
    let changed = outcome
        .changed
        .iter()
        .find(|entry| entry.starts_with("application code:"))
        .expect("application identity difference is reported");
    for identity in [&old_identity.digest, &new_identity.digest] {
        assert!(changed.contains(identity), "{changed}");
        assert!(outcome.notice.contains(identity), "{}", outcome.notice);
    }
    assert!(
        changed.contains("old-release") && changed.contains("new-release"),
        "{changed}"
    );
    let RoundOutcome::Ended(end) = within(resumed.round()).await.unwrap() else {
        panic!("the resume notice opens a round");
    };
    assert_eq!(end.reply, "fresh resource");
    let calls = mock_http::drain(&mut requests);
    assert_eq!(calls.len(), 4);
    assert!(tool_result(&calls[1], "old-factory").contains("original factory checked"));
    assert!(tool_result(&calls[3], "fresh-factory").contains("fresh factory checked"));
    let report = within(resumed.shutdown(DEFAULT_DRAIN)).await;
    assert_eq!(report.stopped, Stopped::Proven, "{report:?}");
}

/// Validation precedes provisioning and interpreter launch. Even a valid non-root history
/// cannot substitute for the missing required root, and no start-time factory is executed.
#[tokio::test]
async fn missing_required_root_history_fails_before_starting_resources() {
    let root = tempfile::tempdir().unwrap();
    let app = tempfile::tempdir().unwrap();
    let marker = root.path().join("factory-was-started");
    std::fs::write(
        app.path().join("resume_fixture.py"),
        format!(
            "from pathlib import Path\nPath({}).write_text('started')\n",
            json!(marker)
        ),
    )
    .unwrap();
    let (addr, mut requests) = mock_http::start(vec![text_reply("must not run")]).await;
    let mut builder = app_builder(addr, root.path(), app.path(), "current").resume(
        package("orphan-child", json!({})),
        Reconciliation::default(),
    );
    let mut events = builder.subscribe();
    let error = match within(builder.start_on_host()).await {
        Ok(session) => {
            within(session.shutdown(DEFAULT_DRAIN)).await;
            panic!("a missing required root history must fail start");
        }
        Err(error) => error.to_string(),
    };
    assert!(
        error.contains("missing required root history part"),
        "{error}"
    );
    assert!(
        !marker.exists(),
        "no application factory acquired resources"
    );
    assert!(
        !root.path().join("packages").exists(),
        "no application was provisioned"
    );
    assert!(mock_http::drain(&mut requests).is_empty());
    while let Ok(crate::harness::event::Received::Event(event)) = events.try_recv() {
        assert!(
            !matches!(
                event.kind(),
                "application.provisioned" | "agent.started" | "exec.submitted"
            ),
            "unexpected start activity: {event:?}"
        );
    }
}

fn alias_config(addresses: [SocketAddr; 3], order: &[&str]) -> Config {
    let mut text = String::from("default-model = \"smart\"\n");
    for (name, addr) in ["a", "b", "c"].into_iter().zip(addresses) {
        text.push_str(&format!(
            r#"
[providers.p{name}]
style = "messages"
base-url = "http://{addr}"
api-key = "${{OUTRIG_TEST_RESUME_KEY}}"
retry-budget-secs = 0
[models.{name}]
provider = "p{name}"
identifier = "{MODEL}"
"#
        ));
    }
    text.push_str(&format!(
        "\n[models.smart]\nalias = {}\nselection = \"sticky\"\n",
        serde_json::to_string(order).unwrap()
    ));
    Config::load_from_str(&text).unwrap()
}

#[tokio::test]
async fn resume_restores_alias_member_by_name_or_reports_actual_head_fallback() {
    let saved = package(
        "primary",
        json!({"selection": {
            "alias": "smart", "member": "b", "order": ["a", "b", "c"], "policy": "sticky",
        }}),
    );
    for (order, selected, expected) in [
        (vec!["c", "b", "a"], "b", [0, 1, 0]),
        (vec!["c", "a"], "c", [0, 0, 1]),
    ] {
        let (a, a_rx) = mock_http::start(vec![text_reply("a answered")]).await;
        let (b, b_rx) = mock_http::start(vec![text_reply("b answered")]).await;
        let (c, c_rx) = mock_http::start(vec![text_reply("c answered")]).await;
        let mut requests = [a_rx, b_rx, c_rx];
        let mut session = within(
            SessionBuilder::new(alias_config([a, b, c], &order), None, None)
                .secrets(|_: &str| Some("test".into()))
                .resume(saved.clone(), Reconciliation::default())
                .start_on_host(),
        )
        .await
        .unwrap();
        assert_eq!(session.model(), Some(selected));
        let outcome = session.resumed().unwrap();
        assert_eq!(outcome.alias_fallback.is_some(), selected != "b");
        assert!(outcome.notice.contains("saved \"b\""), "{}", outcome.notice);
        assert!(
            outcome.notice.contains(&format!("selected {selected:?}")),
            "{}",
            outcome.notice
        );
        if let Some(fallback) = &outcome.alias_fallback {
            assert!(
                fallback.contains("\"b\"") && fallback.contains("\"c\""),
                "{fallback}"
            );
        }
        let RoundOutcome::Ended(end) = within(session.round()).await.unwrap() else {
            panic!("the resume notice opens a round");
        };
        assert_eq!(end.reply, format!("{selected} answered"));
        assert_eq!(
            requests.each_mut().map(|rx| mock_http::drain(rx).len()),
            expected
        );
        let selection = session
            .export_history("primary")
            .unwrap()
            .continuation
            .selection
            .unwrap();
        assert_eq!(selection.member, selected);
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }
}

#[tokio::test]
async fn resume_keeps_spent_requests_and_enforces_saved_or_explicit_new_limit() {
    let saved = package(
        "primary",
        json!({"model_requests": {
            "spent": 7, "limit": 20, "warnings": [], "warned": [],
        }}),
    );
    for limit in [None, Some(50)] {
        let (addr, mut requests) = mock_http::start(vec![text_reply("answered")]).await;
        let mut session = within(
            SessionBuilder::new(config(addr), None, None)
                .secrets(|_: &str| Some("test".into()))
                .resume(saved.clone(), Reconciliation::default())
                .resume_options(ResumeOptions {
                    model_request_limit: limit,
                    ..Default::default()
                })
                .start_on_host(),
        )
        .await
        .unwrap();
        let effective = limit.unwrap_or(20);
        let before = session.model_requests("primary").unwrap();
        assert_eq!((before.spent, before.limit), (7, Some(effective)));
        assert!(
            session
                .resumed()
                .unwrap()
                .notice
                .contains(&format!("7 spent of {effective}"))
        );
        // Thirteen new requests spend the saved limit. The fourteenth must be blocked with
        // the saved limit, but actually reach the provider with the owner's raised limit.
        for index in 0..13 {
            assert_eq!(
                round(&mut session, &format!("request {index}")).await,
                "answered"
            );
        }
        let after_thirteen = session.model_requests("primary").unwrap();
        assert_eq!(
            (after_thirteen.spent, after_thirteen.limit),
            (20, Some(effective))
        );
        let fourteenth = round_end(&mut session, "one beyond the old limit").await;
        if limit.is_none() {
            assert!(matches!(
                fourteenth.stopped,
                Some(RoundStop::ModelRequestLimit {
                    spent: 20,
                    limit: 20
                })
            ));
            assert_eq!(mock_http::drain(&mut requests).len(), 13);
        } else {
            assert_eq!(fourteenth.reply, "answered");
            assert!(fourteenth.stopped.is_none());
            assert_eq!(mock_http::drain(&mut requests).len(), 14);
        }
        let spent = if limit.is_none() { 20 } else { 21 };
        let metadata = session
            .export_history("primary")
            .unwrap()
            .continuation
            .model_requests
            .unwrap();
        assert_eq!((metadata.spent, metadata.limit), (spent, Some(effective)));
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }
}

/// The actual host binding factory (not just application imports) is constructed once in
/// each fresh process. The owner's audit file survives both sessions, whereas the proxy's
/// mutated state and authority token must not.
#[tokio::test]
async fn resume_constructs_the_owner_supplied_binding_factory_once_with_fresh_authority() {
    use crate::config::{Binding, FactoryValue};
    use crate::python::testing::{pip_env, wheel_links};

    let root = tempfile::tempdir().unwrap();
    let audit = root.path().join("factory-calls.txt");
    // A trusted owner-supplied builtin factory keeps the fixture entirely in this test.
    // The tuple evaluates left-to-right; the final value is what the binding exposes.
    let expression = format!(
        r#"(
        setattr(__import__('builtins'), '_resume_factory_calls',
            getattr(__import__('builtins'), '_resume_factory_calls', 0) + 1),
        __import__('pathlib').Path({path}).write_text(
            (__import__('pathlib').Path({path}).read_text()
             if __import__('pathlib').Path({path}).exists() else '')
            + str(__import__('builtins')._resume_factory_calls) + '\n'),
        __import__('types').SimpleNamespace(
            factory_calls=__import__('builtins')._resume_factory_calls,
            token=__import__('uuid').uuid4().hex, claim='fresh')
    )[-1]"#,
        path = json!(audit)
    );
    let mut binding = Binding::new("builtins:eval", "resume construction-count fixture");
    binding.args.push(FactoryValue::String(expression));
    let wheels = std::thread::scope(|scope| scope.spawn(wheel_links).join().unwrap());
    let first_code = r#"
assert resource.factory_calls == 1
assert resource.claim == 'fresh'
resource.claim = 'obsolete'
runtime.continuation.designate(data={'old-binding-token': resource.token})
print('old binding checked')
"#;
    let resumed_code = r#"
assert resource.factory_calls == 1
assert resource.claim == 'fresh'
assert resource.token != runtime.continuation.restored['old-binding-token']
print('fresh binding checked')
"#;
    let (addr, mut requests) = mock_http::start(vec![
        submit("old-binding", first_code),
        text_reply("first"),
        submit("fresh-binding", resumed_code),
        text_reply("resumed"),
    ])
    .await;
    let storage: Arc<dyn Storage> = Arc::new(crate::harness::cut::MemoryStorage::default());
    let builder = || {
        SessionBuilder::new(config(addr), None, None)
            .secrets(|_: &str| Some("test".into()))
            .repo_root(root.path())
            .host_workspace(root.path())
            .binding_places(
                &root.path().join("packages"),
                pip_env(wheels),
                &root.path().join("approvals"),
            )
            .bind("resource", binding.clone())
            .storage(Arc::clone(&storage))
    };
    let mut first = within(builder().start_on_host()).await.unwrap();
    assert_eq!(round(&mut first, "inspect the binding").await, "first");
    assert_eq!(std::fs::read_to_string(&audit).unwrap(), "1\n");
    let saved = within(first.save(SaveOptions {
        preparation: None,
        // The host binding process cannot prove absence of background writers; this test
        // explicitly accepts that existing save limitation rather than claiming quiescence.
        allow_degraded: true,
        ..Default::default()
    }))
    .await;
    assert!(saved.staged, "{saved:?}");
    let checkpoint = saved.checkpoint.unwrap();
    let report = within(first.shutdown(DEFAULT_DRAIN)).await;
    assert_eq!(report.stopped, Stopped::Proven, "{report:?}");
    let mut resumed = within(
        builder()
            .resume(checkpoint, Reconciliation::default())
            .start_on_host(),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&audit).unwrap(), "1\n1\n");
    assert!(
        !resumed
            .resumed()
            .unwrap()
            .lost
            .iter()
            .any(|name| name.contains("resource"))
    );
    let RoundOutcome::Ended(end) = within(resumed.round()).await.unwrap() else {
        panic!("the resume notice opens a round");
    };
    assert_eq!(end.reply, "resumed");
    let calls = mock_http::drain(&mut requests);
    assert_eq!(calls.len(), 4);
    assert!(tool_result(&calls[1], "old-binding").contains("old binding checked"));
    assert!(tool_result(&calls[3], "fresh-binding").contains("fresh binding checked"));
    let report = within(resumed.shutdown(DEFAULT_DRAIN)).await;
    assert_eq!(report.stopped, Stopped::Proven, "{report:?}");
}
