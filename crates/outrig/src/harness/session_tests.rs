//! A session with no primary agent, on the host: what it publishes, what it asks of nobody, what
//! it refuses, and how it stops. The e2e module at the end starts one in a container.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::event::{Event, Payload, Received, SessionState, Subscription};
use super::{DEFAULT_DRAIN, Session, SessionBuilder, SessionError, Stopped, Verdict};
use crate::agent::mock_http::{self, MODEL};
use crate::config::{Config, Secrets};
use crate::python::testing::within;

const VAR: &str = "OUTRIG_TEST_NO_PRIMARY_KEY";

/// Where no model is served: a session that called one would fail its call.
const NOWHERE: &str = "127.0.0.1:9";

/// A configuration whose one model is served at `addr`, and is the default only with `default`,
/// and whose one agent, `coding`, runs that model and names no image.
fn config(addr: impl std::fmt::Display, default: bool) -> Config {
    let default = if default {
        r#"default-model = "sonnet""#
    } else {
        ""
    };
    let cfg = Config::load_from_str(&format!(
        r#"
{default}

[providers.claude]
style    = "messages"
base-url = "http://{addr}"
api-key  = "${{{VAR}}}"

[models.sonnet]
provider   = "claude"
identifier = "{MODEL}"

[agents.coding]
model = "sonnet"
"#
    ))
    .expect("config parses");
    cfg.validate(None).expect("config validates");
    cfg
}

/// A resolver that has every key, and counts how often it is asked for one.
fn counting() -> (impl Secrets + Clone + 'static, Arc<AtomicUsize>) {
    let asked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&asked);
    let secrets = move |_: &str| {
        counter.fetch_add(1, Ordering::SeqCst);
        Some("sk-test".to_string())
    };
    (secrets, asked)
}

async fn start(builder: SessionBuilder) -> Session {
    within(builder.start_on_host())
        .await
        .unwrap_or_else(|e| panic!("the session did not start: {e}"))
}

/// Every event `events` held, in order, once its session has reported.
fn received(events: &mut Subscription) -> Vec<Arc<Event>> {
    let mut seen = Vec::new();
    while let Ok(received) = events.try_recv() {
        match received {
            Received::Event(event) => seen.push(event),
            Received::Missed(missed) => panic!("the subscription missed {missed} events"),
        }
    }
    seen
}

/// Each state `events` published, in order.
fn states(events: &[Arc<Event>]) -> Vec<SessionState> {
    events
        .iter()
        .filter_map(|event| match &event.payload {
            Payload::SessionState { state } => Some(*state),
            _ => None,
        })
        .collect()
}

/// A session with no primary agent is idle from its start until it closes: it resolves no model,
/// asks the resolver for nothing and calls no model, and runs no round, having no user channel and
/// no interrupter. Its report says it stopped, with no execution in it, and its events name no
/// agent: nothing says an agent started or stopped.
#[tokio::test]
async fn a_session_with_no_primary_agent_runs_no_round_and_calls_no_model() {
    let (addr, mut requests) = mock_http::start(Vec::new()).await;
    let (secrets, asked) = counting();
    let mut builder = SessionBuilder::new(config(addr, true), None, None)
        .secrets(secrets)
        .no_primary();
    let mut events = builder.subscribe();
    let mut session = start(builder).await;

    assert!(
        matches!(within(session.round()).await, Err(SessionError::NoPrimary)),
        "a round ran"
    );
    assert!(session.user_channel().is_none(), "a user channel");
    assert!(session.interrupter().is_none(), "an interrupter");
    assert_eq!(session.model(), None);
    assert_eq!(session.stop_held(), None);
    // The interpreter's own, which it greeted with before any kernel was open.
    assert!(
        session.python_version().starts_with("3."),
        "{}",
        session.python_version()
    );

    let report = within(session.shutdown(DEFAULT_DRAIN)).await;
    assert_eq!(report.stopped, Stopped::Proven, "{report:?}");
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    assert!(report.executions.is_empty(), "{report:?}");
    assert!(report.bindings.is_none(), "{report:?}");

    let events = received(&mut events);
    assert_eq!(
        states(&events),
        [
            SessionState::Starting,
            SessionState::Idle,
            SessionState::Closing,
            SessionState::Reported,
        ]
    );
    let kinds: Vec<&str> = events.iter().map(|event| event.kind()).collect();
    for absent in ["agent.started", "agent.stopped", "interpreter.diagnostic"] {
        assert!(!kinds.contains(&absent), "{absent} in {kinds:?}");
    }
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| **kind == "session.report")
            .count(),
        1,
        "{kinds:?}"
    );
    let subjects: Vec<_> = events
        .iter()
        .filter_map(|event| event.subject.as_ref())
        .collect();
    assert!(subjects.is_empty(), "events of an agent: {subjects:?}");

    assert_eq!(asked.load(Ordering::SeqCst), 0, "the resolver was asked");
    assert!(
        mock_http::drain(&mut requests).is_empty(),
        "the model was called"
    );
}

/// A configuration with no `default-model`, under a builder that names neither an agent nor a
/// model, is enough for a session with no primary agent, where one with a primary would fail on
/// it. A model the builder names is still checked: a name that does not exist fails `check`,
/// before anything starts.
#[tokio::test]
async fn a_session_with_no_primary_agent_needs_no_model() {
    let cfg = config(NOWHERE, false);
    let builder = || {
        SessionBuilder::new(cfg.clone(), None, None)
            .secrets(counting().0)
            .no_primary()
    };
    builder().check().expect("nothing to resolve");
    let report = within(start(builder()).await.shutdown(DEFAULT_DRAIN)).await;
    assert_eq!(report.stopped, Stopped::Proven, "{report:?}");
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");

    let named = SessionBuilder::new(cfg.clone(), None, Some("nope"))
        .secrets(counting().0)
        .no_primary();
    match named.check() {
        Err(SessionError::Resolve(failure)) => {
            assert!(failure.to_string().contains("nope"), "{failure}");
        }
        other => panic!("expected the model to fail to resolve, got {other:?}"),
    }
    let with_primary = SessionBuilder::new(cfg, None, None).secrets(counting().0);
    assert!(
        matches!(with_primary.check(), Err(SessionError::Resolve(_))),
        "a primary agent with no model resolved one"
    );
}

/// The agent a builder with no primary names still chooses its container's image, so one the
/// configuration does not hold fails `check` and the start before anything starts, as it would
/// with a primary, and without asking for a key. One it holds, though it names no image of its
/// own, starts as a session that names none.
#[tokio::test]
async fn a_session_with_no_primary_agent_refuses_an_agent_it_does_not_know() {
    let cfg = config(NOWHERE, false);
    let (secrets, asked) = counting();
    let builder = |agent| {
        SessionBuilder::new(cfg.clone(), Some(agent), None)
            .secrets(secrets.clone())
            .no_primary()
    };
    let started = within(builder("typo").start()).await.map(drop);
    for refused in [builder("typo").check(), started] {
        match refused {
            Err(SessionError::Resolve(failure)) => {
                let text = failure.to_string();
                assert!(
                    text.contains("\"typo\" is not defined") && text.contains("coding"),
                    "{text}"
                );
            }
            other => panic!("expected the agent to fail to resolve, got {other:?}"),
        }
    }
    assert_eq!(asked.load(Ordering::SeqCst), 0, "the resolver was asked");

    builder("coding").check().expect("a configured agent");
    let report = within(start(builder("coding")).await.shutdown(DEFAULT_DRAIN)).await;
    assert_eq!(report.stopped, Stopped::Proven, "{report:?}");
}

#[cfg(feature = "e2e")]
mod e2e {
    use std::collections::BTreeMap;

    use super::*;
    use crate::LaunchSpec;
    use crate::python::testing::{ALPINE, pull};

    /// In a container, a session with no primary agent starts its interpreter with no kernel,
    /// is idle, and stops proven, having asked the resolver for nothing.
    #[tokio::test]
    async fn a_session_with_no_primary_agent_runs_in_a_container() {
        pull(ALPINE).await;
        let logs = tempfile::tempdir().expect("a log dir");
        let (secrets, asked) = counting();
        let mut builder = SessionBuilder::new(config(NOWHERE, true), None, None)
            .secrets(secrets)
            .container(LaunchSpec::from_image(
                ALPINE,
                BTreeMap::new(),
                logs.path().to_path_buf(),
            ))
            .no_primary();
        let mut events = builder.subscribe();
        let session = within(builder.start())
            .await
            .unwrap_or_else(|e| panic!("the session did not start: {e}"));
        assert_eq!(session.container_name(), format!("outrig-{}", session.id()));
        assert_eq!(session.model(), None);

        let report = within(session.shutdown(DEFAULT_DRAIN)).await;
        assert_eq!(report.stopped, Stopped::Proven, "{report:?}");
        assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
        assert_eq!(
            states(&received(&mut events)),
            [
                SessionState::Starting,
                SessionState::Idle,
                SessionState::Closing,
                SessionState::Reported,
            ]
        );
        assert_eq!(asked.load(Ordering::SeqCst), 0, "the resolver was asked");
    }
}

/// A cheap read of a session with no agents does not start a round or call a model.
#[tokio::test]
async fn assessing_without_consultation_does_not_start_work() {
    let (addr, mut requests) = mock_http::start(Vec::new()).await;
    let mut builder = SessionBuilder::new(config(addr, true), None, None)
        .secrets(counting().0)
        .no_primary();
    let mut events = builder.subscribe();
    let session = start(builder).await;
    let before = session.roster().seq;
    let mut seen = received(&mut events);
    for _ in 0..10 {
        let last = seen.last().expect("start emitted an event").id;
        let assessment = within(session.assess(super::AssessOptions::default())).await;
        assert_eq!(assessment.sequence, last);
        let new = received(&mut events);
        assert_eq!(new.len(), 1);
        assert!(matches!(new[0].payload, Payload::ContinuationAssessed {
            sequence, consulted: false, hook: false,
        } if sequence == last));
        seen.extend(new);
        assert_eq!(assessment.roster.seq, before);
        assert!(assessment.roster.agents.is_empty());
        assert!(assessment.loops.is_empty());
        assert!(assessment.advice.is_empty());
        assert!(assessment.at <= std::time::SystemTime::now());
    }
    let huge = within(session.assess(super::AssessOptions {
        deadline: std::time::Duration::MAX,
        ..Default::default()
    }))
    .await;
    assert!(huge.loops.is_empty(), "an enormous deadline must not panic");
    let report = within(session.shutdown(DEFAULT_DRAIN)).await;
    assert_eq!(report.stopped, Stopped::Proven);
    seen.extend(received(&mut events));
    assert!(
        seen.iter().all(|event| !matches!(
            event.payload,
            Payload::ExecSubmitted { .. } | Payload::TurnCommitted { .. }
        )),
        "assessment started work"
    );
    assert!(mock_http::drain(&mut requests).is_empty(), "model called");
}

/// The interpreter, not a cached event tally, counts unread user messages.
#[tokio::test]
async fn assessment_reads_primary_channel_without_a_model_round() {
    let (addr, mut requests) = mock_http::start(Vec::new()).await;
    let builder =
        SessionBuilder::new(config(addr, true), Some("coding"), None).secrets(counting().0);
    let session = start(builder).await;
    let user = session.user_channel().expect("primary user channel");
    within(user.send("first")).await.expect("first message");
    within(user.send("second")).await.expect("second message");
    let assessed = within(session.assess(super::AssessOptions::default())).await;
    assert_eq!(assessed.roster.agents.len(), 1);
    assert!(assessed.slots.is_empty());
    let loop_state = &assessed.loops[0];
    assert_eq!(loop_state.agent, "primary");
    assert_eq!(loop_state.tasks, super::Fact::Present(Vec::new()));
    let super::Fact::Present(channels) = &loop_state.channels else {
        panic!("channel count unavailable: {:?}", loop_state.channels);
    };
    let user = channels
        .iter()
        .find(|channel| channel.channel == "user")
        .expect("user");
    assert_eq!(user.delivered, 2);
    assert_eq!(user.unread, 2);
    assert!(mock_http::drain(&mut requests).is_empty());
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

/// The stream, the file and the out-of-band accessor all name the same producer,
/// whether the builder opens the stream itself or a test supplies one.
#[tokio::test]
async fn every_start_names_its_producer_before_starting() {
    for primary in [false, true] {
        for supplied in [false, true] {
            let logs = tempfile::tempdir().unwrap();
            let mut builder = SessionBuilder::new(config(NOWHERE, true), None, None)
                .secrets(counting().0)
                .log_in(logs.path())
                .record_events();
            let task = if primary { Some("job-42") } else { None };
            if let Some(task) = task {
                builder = builder.task(task);
            }
            if !primary {
                builder = builder.no_primary();
            }
            let mut events = if supplied {
                let mut stream = crate::events::StreamBuilder::default();
                let events = stream.subscribe(4096);
                stream
                    .record(logs.path(), "/outrig/session/test".into())
                    .await
                    .unwrap();
                builder = builder.events(stream.build());
                events
            } else {
                builder.subscribe()
            };
            let session = start(builder).await;
            let producer = serde_json::to_value(session.producer()).unwrap();
            assert_eq!(
                producer,
                serde_json::json!({
                    "name": "outrig", "version": env!("CARGO_PKG_VERSION"),
                    "schema": super::event::SCHEMA, "task": task,
                })
            );
            within(session.shutdown(DEFAULT_DRAIN)).await;
            let seen = received(&mut events);
            assert_eq!(seen[0].id, 1);
            assert_eq!(seen[0].kind(), "session.producer");
            assert!(seen[0].subject.is_none());
            assert_eq!(serde_json::to_value(&seen[0].payload).unwrap(), producer);
            assert_eq!(seen[1].id, 2);
            assert!(matches!(
                seen[1].payload,
                Payload::SessionState {
                    state: SessionState::Starting
                }
            ));
            let log = std::fs::read_to_string(logs.path().join("events.jsonl")).unwrap();
            let first: serde_json::Value =
                serde_json::from_str(log.lines().next().unwrap()).unwrap();
            assert_eq!(first["id"], "1");
            assert_eq!(first["source"], "/outrig/session/test");
            assert_eq!(first["type"], "org.outrig.session.producer");
            assert!(first.get("subject").is_none());
            assert_eq!(first["data"], producer);
        }
    }
}

/// Task identities are opaque and bounded in UTF-8 bytes, not characters. Validation happens
/// before either start can allocate resources, even without a preceding check.
#[tokio::test]
async fn task_identity_is_bounded_at_check_and_start() {
    let builder = |task: &str| {
        SessionBuilder::new(config(NOWHERE, false), None, None)
            .no_primary()
            .task(task)
    };
    for task in ["a".repeat(300), "é".repeat(129)] {
        let checked = builder(&task).check().expect_err("too long");
        let started = builder(&task).start().await.err().expect("too long");
        let hosted = builder(&task)
            .start_on_host()
            .await
            .err()
            .expect("too long");
        for error in [checked, started, hosted] {
            assert!(error.to_string().contains("256 UTF-8 bytes"), "{error}");
        }
    }
    for task in [String::new(), "a".repeat(256), "é".repeat(128)] {
        builder(&task).check().expect("within bound");
        let session = start(builder(&task)).await;
        assert_eq!(session.producer().task.as_deref(), Some(task.as_str()));
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }
}
