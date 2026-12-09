//! The host's half, driven two ways. Against the payload this build embedded,
//! run on the host as `interpreter_tests.rs` runs it, for what the real
//! interpreter does. Against a fake transport, for what it will not do on
//! request: withhold a reply, answer late, or answer for the wrong id. The e2e
//! pair at the end starts it through podman, in an image with and without the
//! payload.
//!
//! Nothing waits on a wall clock. Where a test needs a wait to give up, time
//! is paused and tokio advances it once nothing else can run; where it needs
//! the reader to have caught up, an inventory round-trip orders it, since
//! replies are read in the order they were written.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use super::host::{
    Background, ContextChange, Counts, Interpreter, InterpreterError, Late, MESSAGE_MAX, Outcome,
    PRIMARY, Report, USER, Unknown,
};
use super::payload::PAYLOAD;
use super::recovery::Timings;
use super::testing::{
    Fake, HUNG_UP, connect, ok, round_trip, spawn, start_on_host, start_on_host_with, within,
};
use crate::events::{Events, kinds, of_kind, opened, recorded};
use crate::harness::event::{Awaited, ReturnWhen, SessionState};
use crate::harness::lifecycle::Lifecycle;
use crate::harness::{ClosedBy, ExecutionStatus};

/// The message of the startup error `started` must be.
fn startup_error(started: Result<Interpreter, InterpreterError>) -> String {
    match started {
        Err(InterpreterError::Startup(message)) => message,
        Err(other) => panic!("expected a startup error, got: {other}"),
        Ok(_) => panic!("expected a startup error, but it started"),
    }
}

/// The reason of the refusal `result` must be.
fn refused<T>(result: Result<T, InterpreterError>) -> String {
    match result {
        Err(InterpreterError::Refused(reason)) => reason,
        Err(other) => panic!("expected a refusal, got: {other}"),
        Ok(_) => panic!("expected a refusal, but it went through"),
    }
}

/// The cause of the `Gone` that `result` must be.
fn gone<T>(result: Result<T, InterpreterError>) -> Arc<str> {
    match result {
        Err(InterpreterError::Gone(cause)) => cause,
        Err(other) => panic!("expected the interpreter gone, got: {other}"),
        Ok(_) => panic!("expected the interpreter gone, but it answered"),
    }
}

// ---------------------------------------------------------------------------- the real payload

async fn run(interpreter: &Interpreter, source: &str) -> Outcome {
    let mut execution = interpreter.submit(source).expect("submitted");
    within(execution.outcome()).await
}

#[tokio::test]
async fn attributed_thread_pool_forwards_target_keyword_names_unchanged() {
    let interpreter = start_on_host().await;
    assert_eq!(
        run(
            &interpreter,
            "from multiprocessing.pool import ThreadPool\ndef target(*, function, _thread_name):\n    return (function, _thread_name)\nwith ThreadPool(1) as pool:\n    print(pool.apply(target, kwds={'function': 'call', '_thread_name': 'worker'}))",
        )
        .await,
        ok("('call', 'worker')\n"),
    );
}

#[tokio::test]
async fn attributed_thread_inventory_uses_its_real_name_before_bootstrap_registration() {
    let interpreter = start_on_host().await;
    assert_eq!(
        run(
            &interpreter,
            "import threading\ncheckpoint_done = threading.Event()\ncheckpoint_started = threading.Event()\ndef work():\n    checkpoint_started.set()\n    checkpoint_done.wait()\ncheckpoint_thread = threading.Thread(target=work, name='checkpoint-writer', daemon=True)\ncheckpoint_thread.start()\ncheckpoint_started.wait()\npass",
        )
        .await,
        ok(""),
    );
    let writers = within(interpreter.writers())
        .await
        .expect("writer inventory");
    assert!(
        writers
            .writers
            .iter()
            .any(|name| name.contains("checkpoint-writer")),
        "{writers:?}"
    );
    assert_eq!(run(&interpreter, "checkpoint_done.set()").await, ok(""));
}

#[tokio::test]
async fn one_plus_one_comes_back_as_its_echo() {
    let interpreter = start_on_host().await;
    assert_eq!(run(&interpreter, "1 + 1").await, ok("2\n"));
}

/// The version a startup line reports is the one the interpreter said it is,
/// and that is the one this build pinned.
#[tokio::test]
async fn the_version_it_greets_with_is_the_pinned_one() {
    let interpreter = start_on_host().await;
    let version = interpreter.version();
    assert!(
        version.starts_with("3.") && PAYLOAD.starts_with(&format!("cpython-{version}+")),
        "greeted with {version:?}; the payload is {PAYLOAD:?}"
    );
}

/// The point of the outcome split: code that raises is a result the model
/// can act on, not a transport failure.
#[tokio::test]
async fn a_raise_is_an_error_result_and_the_interpreter_carries_on() {
    let interpreter = start_on_host().await;
    let Outcome::Error { report, traceback } = run(&interpreter, "print('before')\n1 / 0").await
    else {
        panic!("expected an error result");
    };
    assert_eq!(report.output, "before\n");
    assert!(
        traceback.contains("<execution>") && traceback.contains("ZeroDivisionError"),
        "{traceback}"
    );
    assert_eq!(run(&interpreter, "1 + 1").await, ok("2\n"));
}

/// The rest of a result, as the real interpreter fills it in: output past
/// the bound is counted, and what a task an earlier execution started printed
/// arrives with a later result, billed to the execution that started it.
#[tokio::test]
async fn a_result_counts_what_it_dropped_and_carries_earlier_output() {
    let interpreter = start_on_host().await;
    let Outcome::Ok(flooded) = run(&interpreter, "print('x' * 20000)").await else {
        panic!("expected a clean run");
    };
    assert_eq!(flooded.output, "x".repeat(16 * 1024));
    assert_eq!(flooded.dropped, 20_001 - 16 * 1024);

    let mut starter = interpreter
        .submit(
            "go = asyncio.Event()\n\
             async def later():\n    await go.wait()\n    print('from the starter')\n\
             task = asyncio.create_task(later())",
        )
        .expect("submitted");
    let starter_id = starter.id();
    assert_eq!(within(starter.outcome()).await, ok(""));
    assert_eq!(
        run(&interpreter, "go.set()\nawait task").await,
        Outcome::Ok(Report {
            background: vec![Background {
                id: Some(starter_id),
                output: "from the starter\n".to_string(),
                dropped: 0,
            }],
            ..Report::default()
        })
    );
}

/// A listing cut short says so: how many names there are, and how many it
/// left out.
#[tokio::test]
async fn the_inventory_names_what_the_namespace_holds_and_counts_the_rest() {
    let interpreter = start_on_host().await;
    let bind = "answer = 42\nglobals().update({f'v{i:03}': i for i in range(250)})";
    assert_eq!(run(&interpreter, bind).await, ok(""));
    let inventory = within(interpreter.inventory()).await.expect("an inventory");
    assert!(
        inventory
            .globals
            .contains(&("answer".to_string(), "int".to_string())),
        "{inventory:?}"
    );
    assert_eq!(
        (inventory.globals.len(), inventory.total, inventory.more),
        (200, 251, 51)
    );
}

/// The confirmed-exit half of `unknown`: the execution is over, and the
/// interpreter with it.
#[tokio::test]
async fn an_interpreter_that_exits_mid_execution_is_an_exit_not_an_error() {
    let interpreter = start_on_host().await;
    let mut execution = interpreter
        .submit("import os\nos._exit(3)")
        .expect("submitted");
    let Outcome::Unknown(Unknown::Exited { id, cause }) = within(execution.outcome()).await else {
        panic!("expected an exit");
    };
    assert_eq!(id, execution.id());
    assert!(cause.contains("exit status: 3"), "{cause}");
    assert_eq!(gone(interpreter.submit("1 + 1")), cause);
}

/// The interpreter's own stderr is what explains a failed start.
#[tokio::test]
async fn an_interpreter_that_cannot_start_says_why() {
    let message = startup_error(
        within(Interpreter::from_child(
            spawn(&[]).await,
            crate::events::Events::off(),
        ))
        .await,
    );
    assert!(
        message.contains("usage:") && message.contains("exit status: 2"),
        "{message}"
    );
}

// ---------------------------------------------------------------------------- a fake transport

/// The acceptance case for `unknown`: an unanswered execution keeps its slot
/// and its id, and the reply, when it comes, is its own.
#[tokio::test(start_paused = true)]
async fn an_unanswered_execution_keeps_its_slot_and_its_late_reply() {
    let (interpreter, mut fake) = Fake::connected().await;
    // The watch is `recovery`'s to test. Checking later than this waits keeps
    // its requests off the wire the fake reads.
    interpreter.set_timings(Timings {
        check_every: Duration::from_secs(3600),
        ..Timings::default()
    });

    let mut first = interpreter
        .submit("await never_resolves()")
        .expect("submitted");
    let id = first.id();
    assert!(first.queued(), "a free slot takes the source");
    fake.exec(id).await;
    assert!(
        tokio::time::timeout(Duration::from_secs(60), first.outcome())
            .await
            .is_err(),
        "the fake withheld the reply"
    );
    assert_eq!(
        first.stop_waiting(),
        Outcome::Unknown(Unknown::Unresolved { id })
    );

    // The slot is still the first's. The host refuses without writing, so the
    // next thing on the wire is the inventory.
    let mut second = interpreter.submit("1 + 1").expect("submitted");
    assert!(!second.queued(), "a refused submission never went to run");
    assert_eq!(
        within(second.outcome()).await,
        Outcome::Refused {
            holder: id,
            checked: None
        }
    );
    round_trip(&interpreter, &mut fake).await;

    // The late reply is a new observation of the first.
    fake.ok(id, "late\n").await;
    round_trip(&interpreter, &mut fake).await;
    assert_eq!(
        interpreter.take_late(),
        [Late {
            id,
            outcome: ok("late\n")
        }]
    );
    assert_eq!(
        within(second.outcome()).await,
        Outcome::Refused {
            holder: id,
            checked: None
        }
    );

    // The slot is free. A stray reply for the first id, arriving while the
    // third runs, is not the third's.
    let mut third = interpreter.submit("'three'").expect("submitted");
    assert_ne!(third.id(), id);
    fake.exec(third.id()).await;
    fake.ok(id, "stray\n").await;
    fake.ok(third.id(), "'three'\n").await;
    assert_eq!(within(third.outcome()).await, ok("'three'\n"));
    assert!(interpreter.take_late().is_empty());
}

#[tokio::test]
async fn a_closed_transport_is_an_exit_and_nothing_more_is_sent() {
    let (interpreter, mut fake) = Fake::connected().await;
    let mut execution = interpreter.submit("print('hi')").expect("submitted");
    let id = execution.id();
    fake.exec(id).await;
    drop(fake);

    assert_eq!(
        within(execution.outcome()).await,
        Outcome::Unknown(Unknown::Exited {
            id,
            cause: HUNG_UP.into()
        })
    );
    assert_eq!(&*gone(interpreter.submit("1")), HUNG_UP);
    assert_eq!(&*gone(within(interpreter.inventory()).await), HUNG_UP);
}

/// A result is never lost to a handle nobody reads: dropped before the reply,
/// dropped after it, or given up on after it had already arrived.
#[tokio::test]
async fn a_reply_nobody_read_is_kept_as_late() {
    let (interpreter, mut fake) = Fake::connected().await;

    let before = interpreter.submit("'one'").expect("submitted");
    let one = before.id();
    fake.exec(one).await;
    drop(before);
    fake.ok(one, "'one'\n").await;
    round_trip(&interpreter, &mut fake).await;

    let after = interpreter.submit("'two'").expect("submitted");
    let two = after.id();
    fake.exec(two).await;
    fake.ok(two, "'two'\n").await;
    round_trip(&interpreter, &mut fake).await;
    drop(after);

    assert_eq!(
        interpreter.take_late(),
        [
            Late {
                id: one,
                outcome: ok("'one'\n")
            },
            Late {
                id: two,
                outcome: ok("'two'\n")
            },
        ]
    );
    assert!(interpreter.take_late().is_empty(), "each is reported once");

    let given_up = interpreter.submit("'three'").expect("submitted");
    fake.exec(given_up.id()).await;
    fake.ok(given_up.id(), "'three'\n").await;
    round_trip(&interpreter, &mut fake).await;
    assert_eq!(given_up.stop_waiting(), ok("'three'\n"));
    assert!(interpreter.take_late().is_empty());
}

/// Each status the interpreter sends, as the host reports it.
#[tokio::test]
async fn the_interpreters_results_decode_into_outcomes() {
    let (interpreter, mut fake) = Fake::connected().await;

    let mut ran = interpreter.submit("x").expect("submitted");
    let id = ran.id();
    fake.exec(id).await;
    fake.result(
        id,
        json!({
            "status": "ok", "output": "x\n", "dropped": 5,
            "background": [{"id": id, "output": "bg", "dropped": 2}],
        }),
    )
    .await;
    assert_eq!(
        within(ran.outcome()).await,
        Outcome::Ok(Report {
            output: "x\n".to_string(),
            dropped: 5,
            background: vec![Background {
                id: Some(id),
                output: "bg".to_string(),
                dropped: 2
            }],
        })
    );

    let mut raised = interpreter.submit("1 / 0").expect("submitted");
    fake.exec(raised.id()).await;
    fake.result(
        raised.id(),
        json!({"status": "error", "output": "partial", "error": "ZeroDivisionError"}),
    )
    .await;
    assert_eq!(
        within(raised.outcome()).await,
        Outcome::Error {
            report: Report {
                output: "partial".to_string(),
                ..Report::default()
            },
            traceback: "ZeroDivisionError".to_string(),
        }
    );

    // The host gates the slot before sending, so the interpreter refusing is
    // a disagreement; it is still reported as the refusal it is.
    let mut refused = interpreter.submit("2").expect("submitted");
    fake.exec(refused.id()).await;
    fake.result(refused.id(), json!({"status": "refused", "holder": 77}))
        .await;
    let Outcome::Refused { holder, .. } = within(refused.outcome()).await else {
        panic!("expected a refusal");
    };
    assert_eq!(holder.to_string(), "77");
}

/// What the host cannot place is logged and skipped, and correlation carries
/// on: a malformed line, a kind from a newer interpreter, a reply for an agent
/// this host never opened, an inventory nobody asked for.
#[tokio::test]
async fn lines_the_host_cannot_place_are_ignored() {
    let (interpreter, mut fake) = Fake::connected().await;
    let mut execution = interpreter.submit("1").expect("submitted");
    let id = execution.id();
    fake.exec(id).await;

    fake.replies
        .write_all(b"not json\n\n[1]\n")
        .await
        .expect("written");
    fake.send(json!({"t": "from-a-newer-interpreter", "agent": PRIMARY}))
        .await;
    fake.send(json!({"t": "ready", "agent": "other"})).await;
    fake.send(json!({
        "t": "result", "agent": "other", "id": id, "status": "ok", "output": "not ours",
    }))
    .await;
    fake.inventory(&json!(999)).await;
    fake.ok(id, "1\n").await;

    assert_eq!(within(execution.outcome()).await, ok("1\n"));
}

#[tokio::test(start_paused = true)]
async fn an_interpreter_that_never_greets_is_a_startup_error() {
    let (_fake, host) = Fake::pair();
    let message = startup_error(connect(host).await);
    assert!(
        message.contains("did not report ready within 30s") && message.contains(HUNG_UP),
        "{message}"
    );
}

/// The interpreter greets before it has any kernel, so its `ready` names no
/// agent, and a kernel's `ready` -- the primary's included -- is not a greeting.
#[tokio::test]
async fn a_greeting_that_is_not_the_interpreters_ready_is_a_startup_error() {
    for greeting in [
        json!({"t": "ready", "agent": PRIMARY, "version": "3.13"}),
        json!({"t": "ready"}),
        json!({"t": "ready", "error": "no kernel"}),
        json!({"t": "result", "agent": PRIMARY, "id": 1, "status": "ok"}),
    ] {
        let (mut fake, host) = Fake::pair();
        fake.send(greeting.clone()).await;
        let message = startup_error(within(connect(host)).await);
        assert!(message.contains("greeted with"), "{greeting}: {message}");
    }
}

// ---------------------------------------------------------------------------- opening a kernel

/// An open is done when its kernel says it is ready: the primary agent's is
/// asked for on the interpreter's main thread, and any other on a thread of
/// its own.
#[tokio::test]
async fn an_open_is_done_when_its_kernel_is_ready() {
    let (interpreter, mut fake) = Fake::connected().await;
    for (agent, main) in [(PRIMARY, true), ("child", false)] {
        let (opened, ()) = tokio::join!(within(interpreter.open(agent)), async {
            let open = fake.expect("open").await;
            assert_eq!(open, json!({"t": "open", "agent": agent, "main": main}));
            fake.send(json!({"t": "ready", "agent": agent, "version": "3.13"}))
                .await;
        });
        opened.unwrap_or_else(|e| panic!("{agent}: {e}"));
    }
}

/// A kernel the interpreter could not build fails its open at once, with why.
#[tokio::test]
async fn an_open_the_interpreter_refuses_fails_with_why() {
    let (interpreter, mut fake) = Fake::connected().await;
    let (opened, ()) = tokio::join!(within(interpreter.open("child")), async {
        fake.expect("open").await;
        fake.send(json!({"t": "ready", "agent": "child", "error": "no thread to run it on"}))
            .await;
    });
    match opened {
        Err(InterpreterError::Open { agent, reason }) => {
            assert_eq!(
                (agent.as_str(), reason.as_str()),
                ("child", "no thread to run it on")
            );
        }
        other => panic!("expected the open to fail, got {other:?}"),
    }
}

/// An open never answered fails once its bound has passed.
#[tokio::test(start_paused = true)]
async fn an_open_that_is_never_answered_fails_after_its_bound() {
    let (interpreter, mut fake) = Fake::connected().await;
    let (opened, _) = tokio::join!(interpreter.open("child"), fake.expect("open"));
    match opened {
        Err(InterpreterError::Open { reason, .. }) => assert!(
            reason.contains("did not report ready within 30s"),
            "{reason}"
        ),
        other => panic!("expected the open to fail, got {other:?}"),
    }
}

/// An open whose interpreter exits before answering fails with how it ended.
#[tokio::test]
async fn an_open_the_interpreter_exits_before_answering_fails_with_how() {
    let (interpreter, mut fake) = Fake::connected().await;
    let (opened, ()) = tokio::join!(within(interpreter.open("child")), async move {
        fake.expect("open").await;
        drop(fake);
    });
    match opened {
        Err(InterpreterError::Gone(cause)) => assert!(cause.contains(HUNG_UP), "{cause}"),
        other => panic!("expected the interpreter gone, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------- the user channel

/// A post is on the wire as soon as it is made, before anyone awaits it, and
/// behind what was sent before it. Its future is the interpreter's answer: how
/// many then wait, or why it was refused.
#[tokio::test]
async fn a_post_is_queued_when_made_and_answered_with_the_count() {
    let (interpreter, mut fake) = Fake::connected().await;
    let first = interpreter.post("user", "hello").expect("queued");
    let second = interpreter.post("user", "again").expect("queued");

    let request = fake.expect("msg").await;
    assert_eq!(request["agent"], PRIMARY);
    assert_eq!(request["channel"], "user");
    assert_eq!(request["body"], "hello");
    let again = fake.expect("msg").await;
    assert_eq!(again["body"], "again");

    fake.send(json!({"t": "msg", "agent": PRIMARY, "id": request["id"], "pending": 3}))
        .await;
    fake.send(json!({"t": "msg", "agent": PRIMARY, "id": again["id"], "error": "full"}))
        .await;
    assert_eq!(within(first).await.expect("delivered"), 3);
    assert_eq!(refused(within(second).await), "full");
}

/// A message past the bound is refused on the host, and never sent.
#[tokio::test]
async fn a_post_past_the_bound_is_refused_without_being_sent() {
    let (interpreter, mut fake) = Fake::connected().await;
    let reason = refused(
        interpreter
            .post("user", &"x".repeat(MESSAGE_MAX + 1))
            .map(|_| ()),
    );
    assert!(reason.contains("past the"), "{reason}");
    // The next request on the wire is the inventory, not the message.
    round_trip(&interpreter, &mut fake).await;
}

#[tokio::test]
async fn pending_counts_come_back_by_channel() {
    let (interpreter, mut fake) = Fake::connected().await;
    let (pending, ()) = tokio::join!(within(interpreter.pending()), async {
        let request = fake.expect("pending").await;
        let counts = json!({"user": {"pending": 2, "delivered": 5}});
        fake.send(
            json!({"t": "pending", "agent": PRIMARY, "id": request["id"], "channels": counts}),
        )
        .await;
    });
    let pending = pending.expect("answered");
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending["user"],
        Counts {
            pending: 2,
            delivered: 5,
            requests: false,
            restored: Vec::new(),
            restored_omitted: 0,
        }
    );
}

/// What the agent sends the user arrives in the order it was sent. A send on
/// another channel, or one no subscriber is there for, goes nowhere, and is
/// acknowledged at once so the agent is not held back waiting on it. The
/// subscriber hears the interpreter exit as the end of its stream.
#[tokio::test]
async fn sends_reach_the_subscriber_in_order_until_the_interpreter_exits() {
    let (interpreter, mut fake) = Fake::connected().await;
    fake.send(json!({"t": "send", "agent": PRIMARY, "channel": "user", "body": "unheard"}))
        .await;
    // Acknowledged at once: nothing on the host will receive it, and the
    // agent must not wait for that.
    assert_eq!(fake.expect("received").await["channel"], "user");

    let mut sent = interpreter.subscribe();
    for body in ["one", "two"] {
        fake.send(json!({"t": "send", "agent": PRIMARY, "channel": "user", "body": body}))
            .await;
    }
    fake.send(json!({"t": "send", "agent": PRIMARY, "channel": "work", "body": "elsewhere"}))
        .await;
    fake.send(json!({"t": "send", "agent": PRIMARY, "channel": "user", "body": "three"}))
        .await;
    for want in ["one", "two", "three"] {
        assert_eq!(within(sent.recv()).await.as_deref(), Some(want));
    }

    drop(fake);
    assert_eq!(within(sent.recv()).await, None);
    assert_eq!(
        &*gone(interpreter.post("user", "anyone?").map(|_| ())),
        HUNG_UP
    );
    assert!(
        within(interpreter.subscribe().recv()).await.is_none(),
        "a subscriber after the exit hears nothing"
    );
}

/// A send that waits under an id is answered with the id the host gave its
/// message, which its `message.sent` carries.
#[tokio::test]
async fn a_send_is_answered_with_its_messages_id() {
    let (interpreter, mut fake) = Fake::connected().await;
    let mut sent = interpreter.subscribe();
    fake.send(json!({"t": "send", "agent": PRIMARY, "channel": "user", "id": 7, "body": "one"}))
        .await;
    let answer = fake.expect("sent").await;
    assert_eq!(answer["agent"], PRIMARY);
    assert_eq!(answer["id"], 7);
    assert!(answer["message"].is_u64(), "{answer}");
    assert_eq!(within(sent.recv()).await.as_deref(), Some("one"));
}

/// A message the agent sent is acknowledged when the user receives it, not
/// when it arrives: the acknowledgment is what lets the agent send past its
/// window, so what the host holds is bounded by the user keeping up.
#[tokio::test]
async fn a_send_is_acknowledged_when_the_user_receives_it() {
    let (interpreter, mut fake) = Fake::connected().await;
    let mut sent = interpreter.subscribe();
    for body in ["one", "two"] {
        fake.send(json!({"t": "send", "agent": PRIMARY, "channel": "user", "body": body}))
            .await;
    }
    // Both arrived, and nothing was acknowledged.
    round_trip(&interpreter, &mut fake).await;

    assert_eq!(within(sent.recv()).await.as_deref(), Some("one"));
    let ack = fake.expect("received").await;
    assert_eq!(ack["agent"], PRIMARY);
    assert_eq!(ack["channel"], "user");
    // One receive, one acknowledgment.
    round_trip(&interpreter, &mut fake).await;
}

// ---------------------------------------------------------------------------- the conversation

/// A turn goes out under its own id, with the fields it was given, and nothing
/// answers it. Once the interpreter has gone, nothing more is pushed.
#[tokio::test]
async fn a_turn_is_pushed_under_its_id_and_not_once_the_interpreter_is_gone() {
    let (interpreter, mut fake) = Fake::connected().await;
    interpreter.push_turn(0, json!({"round": 1, "text": "hello"}));
    let turn = fake.expect("turn").await;
    assert_eq!(
        turn,
        json!({"t": "turn", "agent": PRIMARY, "id": 0, "round": 1, "text": "hello"})
    );

    drop(fake);
    let cause = gone(within(interpreter.pending()).await);
    assert_eq!(&*cause, HUNG_UP);
    // Nothing to write to, and nothing panics for want of it.
    interpreter.push_turn(1, json!({"round": 1}));
}

/// What `on_context` registered is handed each promotion and demotion as it
/// arrives, in order and as the agent named it: what a change names is the
/// store's to judge.
#[tokio::test]
async fn promotions_and_demotions_are_handed_over_in_order() {
    let (interpreter, mut fake) = Fake::connected().await;
    let (changed, handed) = recorder();
    interpreter.on_context(changed);
    fake.send(json!({"t": "promote", "agent": PRIMARY, "turns": [2, 0, 1000]}))
        .await;
    fake.send(json!({"t": "demote", "agent": PRIMARY, "turns": [0]}))
        .await;
    fake.send(json!({"t": "promote", "agent": PRIMARY, "turns": [2]}))
        .await;
    round_trip(&interpreter, &mut fake).await;
    assert_eq!(
        *handed.lock().expect("handed"),
        [
            ContextChange::Promote(vec![2, 0, 1000]),
            ContextChange::Demote(vec![0]),
            ContextChange::Promote(vec![2]),
        ]
    );
}

/// A promotion or demotion made by an execution has been handed over by the
/// time that execution's outcome is here: its line is written ahead of the
/// result, and the host reads in order. That is what lets it reach the round's
/// next model call.
#[tokio::test]
async fn a_change_is_handed_over_before_the_execution_that_made_it_ends() {
    let interpreter = start_on_host().await;
    let (changed, handed) = recorder();
    interpreter.on_context(changed);
    interpreter.push_turn(
        0,
        json!({"round": 1, "prompt": "go", "text": "", "calls": []}),
    );
    let outcome = run(
        &interpreter,
        "runtime.context.promote(runtime.history.turns[0])",
    )
    .await;
    assert_eq!(outcome, ok(""));
    assert_eq!(
        *handed.lock().expect("handed"),
        [ContextChange::Promote(vec![0])]
    );
    let outcome = run(&interpreter, "runtime.context.demote(0)").await;
    assert_eq!(outcome, ok(""));
    assert_eq!(
        handed.lock().expect("handed").last(),
        Some(&ContextChange::Demote(vec![0]))
    );
}

/// Every change a handler was handed, in order.
type Handed = Arc<Mutex<Vec<ContextChange>>>;

/// A context handler that records what it is handed.
fn recorder() -> (impl Fn(ContextChange) + Send + Sync + 'static, Handed) {
    let handed = Handed::default();
    let record = Arc::clone(&handed);
    (
        move |change| record.lock().expect("handed").push(change),
        handed,
    )
}

// ---------------------------------------------------------------------------- the event log

/// A log in a directory of its own, and the directory.
async fn recording() -> (tempfile::TempDir, Events) {
    let dir = tempfile::tempdir().expect("a log dir");
    let events = opened(dir.path()).await;
    (dir, events)
}

/// An execution that runs out of memory is recorded as one, beside the result
/// that says so.
#[tokio::test]
async fn an_execution_that_ran_out_of_memory_is_recorded_as_such() {
    let (dir, events) = recording().await;
    let (interpreter, mut fake) = Fake::connected_with(events.clone()).await;
    let mut execution = interpreter.submit("x = [0] * 10**12").expect("submitted");
    let id = execution.id();
    fake.exec(id).await;
    fake.result(
        id,
        json!({
            "status": "error",
            "error": "Traceback (most recent call last):\n  File \"<agent>\", line 1\nMemoryError\n",
            "raised": "MemoryError",
        }),
    )
    .await;
    within(execution.outcome()).await;
    events.close().await.expect("nothing lost");

    let records = recorded(dir.path());
    assert_eq!(
        kinds(&records),
        ["exec.submitted", "exec.completed", "memory.exhausted"]
    );
    let completed = of_kind(&records, "exec.completed")[0];
    assert_eq!(completed["status"], "error");
    assert!(completed["duration"].as_f64().is_some(), "{completed}");
    assert_eq!(
        *of_kind(&records, "memory.exhausted")[0],
        json!({"execid": id})
    );
}

/// An interpreter that exits while an execution runs: the execution recorded
/// as lost, then the exit and what explains it.
#[tokio::test]
async fn an_interpreter_that_exits_is_recorded_with_what_it_was_running() {
    let (dir, events) = recording().await;
    let (interpreter, mut fake) = Fake::connected_with(events.clone()).await;
    let mut execution = interpreter.submit("work()").expect("submitted");
    fake.exec(execution.id()).await;
    drop(fake);
    within(execution.outcome()).await;
    events.close().await.expect("nothing lost");

    let records = recorded(dir.path());
    assert_eq!(
        kinds(&records),
        ["exec.submitted", "exec.completed", "interpreter.exited"]
    );
    assert_eq!(of_kind(&records, "exec.completed")[0]["status"], "lost");
    assert_eq!(
        *of_kind(&records, "interpreter.exited")[0],
        json!({"cause": HUNG_UP, "expected": false})
    );
    assert!(
        records[2].get("subject").is_none(),
        "the interpreter is no one agent's"
    );
}

/// A message the channel refuses is recorded refused, under the id it was
/// sent under.
#[tokio::test]
async fn a_post_the_channel_refuses_is_recorded_refused() {
    let (dir, events) = recording().await;
    let (interpreter, mut fake) = Fake::connected_with(events.clone()).await;
    let answer = interpreter.post(USER, "hi").expect("queued");
    let request = fake.expect("msg").await;
    fake.send(json!({"t": "msg", "agent": PRIMARY, "id": request["id"], "error": "full"}))
        .await;
    assert_eq!(refused(within(answer).await), "full");
    events.close().await.expect("nothing lost");

    let records = recorded(dir.path());
    assert_eq!(kinds(&records), ["message.sent", "message.refused"]);
    let refusal = of_kind(&records, "message.refused")[0];
    assert_eq!(refusal["message"], request["id"]);
    assert_eq!(refusal["reason"], "full");
}

/// A directive goes as a message naming its skill, and is recorded twice: the
/// message, then the directive, under the message's id.
#[tokio::test]
async fn a_directive_names_its_skill_and_is_recorded_beside_its_message() {
    let (dir, events) = recording().await;
    let (interpreter, mut fake) = Fake::connected_with(events.clone()).await;
    let answer = interpreter
        .post_directive(USER, "/review-diff a.py", "review-diff", "project")
        .expect("queued");
    let request = fake.expect("msg").await;
    assert_eq!(request["body"], "/review-diff a.py");
    assert_eq!(request["skill"], "review-diff");
    fake.send(json!({"t": "msg", "agent": PRIMARY, "id": request["id"], "pending": 1}))
        .await;
    assert_eq!(within(answer).await.expect("delivered"), 1);
    let plain = interpreter.post(USER, "hi").expect("queued");
    let request = fake.expect("msg").await;
    assert!(request.get("skill").is_none(), "{request}");
    fake.send(json!({"t": "msg", "agent": PRIMARY, "id": request["id"], "pending": 2}))
        .await;
    within(plain).await.expect("delivered");
    events.close().await.expect("nothing lost");

    let records = recorded(dir.path());
    assert_eq!(
        kinds(&records),
        ["message.sent", "skill.directive.received", "message.sent"]
    );
    let sent = of_kind(&records, "message.sent")[0];
    let directive = of_kind(&records, "skill.directive.received")[0];
    assert_eq!(directive["skill"], "review-diff");
    assert_eq!(directive["source"], "project");
    assert_eq!(directive["message"], sent["message"]);
}

/// What reaches the interpreter's stderr is recorded: its own diagnostics as
/// such, and output no execution wrote -- which no result carries -- as
/// unattributed, rather than vanishing.
#[tokio::test]
async fn output_no_execution_wrote_is_recorded_unattributed() {
    let (dir, events) = recording().await;
    let interpreter = start_on_host_with(events.clone()).await;
    run(
        &interpreter,
        "import os\nos.write(1, b'RAW-ONE\\n')\nos.write(2, b'outrig-interpreter: a note\\n')",
    )
    .await;
    let path = dir.path().join(crate::events::EVENTS_LOG);
    within(async {
        while !std::fs::read_to_string(&path)
            .is_ok_and(|text| text.contains("RAW-ONE") && text.contains("a note"))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    events.close().await.expect("nothing lost");

    let records = recorded(dir.path());
    assert!(
        of_kind(&records, "output.unattributed").contains(&&json!({"text": "RAW-ONE"})),
        "{records:#?}"
    );
    assert!(
        of_kind(&records, "interpreter.diagnostic").contains(&&json!({"text": "a note"})),
        "{records:#?}"
    );
}

/// The interpreter says when the agent's code takes a message only once the
/// host asks it to, which only a recording host does.
#[tokio::test]
async fn a_take_is_reported_only_to_a_host_that_observes() {
    for observing in [false, true] {
        let (dir, events) = recording().await;
        let interpreter = if observing {
            start_on_host_with(events.clone()).await
        } else {
            start_on_host().await
        };
        within(interpreter.post(USER, "hi").expect("queued"))
            .await
            .expect("taken");
        run(
            &interpreter,
            "(await runtime.channels['user'].receive()).body",
        )
        .await;
        round_trip_real(&interpreter).await;
        events.close().await.expect("nothing lost");
        let records = if observing {
            recorded(dir.path())
        } else {
            Vec::new()
        };
        assert_eq!(
            of_kind(&records, "message.received").len(),
            usize::from(observing),
            "{records:#?}"
        );
    }
}

/// The receive reports its execution context, including a task deliberately
/// started outside every execution's context.
#[tokio::test]
async fn a_take_names_its_execution_or_no_execution() {
    let (dir, events) = recording().await;
    let interpreter = start_on_host_with(events.clone()).await;
    run(&interpreter, "pass").await;
    run(&interpreter, "pass").await;
    within(interpreter.post(USER, "inside").expect("queued"))
        .await
        .expect("posted");
    let mut execution = interpreter
        .submit("await runtime.channels['user'].receive()")
        .expect("submitted");
    let id = execution.id();
    assert_eq!(json!(id), 4);
    within(execution.outcome()).await;
    within(interpreter.post(USER, "outside").expect("queued"))
        .await
        .expect("posted");
    run(&interpreter, "import contextvars\nasync def receive_outside():\n    await runtime.channels['user'].receive()\nawait asyncio.create_task(receive_outside(), context=contextvars.Context())").await;
    round_trip_real(&interpreter).await;
    events.close().await.expect("nothing lost");
    let records = recorded(dir.path());
    let received = of_kind(&records, "message.received");
    assert_eq!(received.len(), 2);
    assert_eq!(received[0]["execid"], json!(id));
    assert_eq!(received[1]["execid"], Value::Null);
}

#[tokio::test]
async fn refused_submissions_keep_their_source_and_provider_call() {
    let (dir, events) = recording().await;
    let (interpreter, mut fake) = Fake::connected_with(events.clone()).await;
    let running = interpreter
        .submit_call("held()", Some("first".into()))
        .expect("submitted");
    fake.exec(running.id()).await;
    let refused = interpreter
        .submit_call("held_refusal()", Some("second".into()))
        .expect("refused outcome");
    assert!(!refused.queued());
    interpreter.gate().close(ClosedBy::Owner);
    assert!(matches!(
        interpreter.submit_call("closed_refusal()", Some("third".into())),
        Err(InterpreterError::Closed(_))
    ));
    events.close().await.expect("nothing lost");
    let records = recorded(dir.path());
    let refused = of_kind(&records, "exec.refused");
    assert_eq!(refused.len(), 2);
    for (event, source, call, reason) in [
        (refused[0], "held_refusal()", "second", "held"),
        (refused[1], "closed_refusal()", "third", "closed"),
    ] {
        assert_eq!(event["source"], source);
        assert_eq!(event["call"], call);
        assert_eq!(event["reason"], reason);
    }
}

/// Wait for the reader to have read every line written before now: an
/// inventory is answered on the agent's loop, after them.
async fn round_trip_real(interpreter: &Interpreter) {
    within(interpreter.inventory()).await.expect("an inventory");
}

// ---------------------------------------------------------------------------- through podman

#[cfg(feature = "e2e")]
mod e2e {
    use super::*;
    use crate::container::{Container, ContainerLaunchSpec};
    use crate::image::ImageTag;
    use crate::python::payload;
    use crate::python::testing::{ALPINE, PIP_PROBE, PYTHON_ALPINE, pull};

    /// A running `image` with its user bootstrapped, and the payload's mounts
    /// as every session has them when `with_payload`.
    async fn session(image: &str, with_payload: bool) -> Container {
        pull(image).await;
        let mut launch = ContainerLaunchSpec::default();
        if with_payload {
            launch
                .mounts
                .extend(payload::mounts().await.expect("the payload"));
        }
        let mut container = Container::start(&ImageTag::new(image), launch)
            .await
            .expect("the container starts");
        container
            .bootstrap_user()
            .await
            .expect("the user bootstraps");
        container
    }

    #[tokio::test]
    async fn the_interpreter_starts_in_a_session_container_and_answers() {
        let container = session(ALPINE, true).await;
        let interpreter = within(Interpreter::start(&container, Events::off(), None, None))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        within(interpreter.open(PRIMARY))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(run(&interpreter, "1 + 1").await, ok("2\n"));
        // The memory ceiling, read from what the container sees -- its cgroup
        // and its memory -- and inherited by a program the interpreter starts.
        let ceiling = "import resource, subprocess\n\
                       soft = resource.getrlimit(resource.RLIMIT_DATA)[0]\n\
                       shell = subprocess.run(['sh', '-c', 'ulimit -d'], capture_output=True)\n\
                       print(soft != resource.RLIM_INFINITY, int(shell.stdout) == soft // 1024)";
        assert_eq!(run(&interpreter, ceiling).await, ok("True True\n"));
        drop(interpreter);
        container
            .stop(Duration::from_secs(2))
            .await
            .expect("the container stops");
    }

    /// The program runs from the mounted package by its path: `/outrig/lib` is on
    /// `sys.path` and the program's own directory is not, the program will not
    /// be imported as a module, and a failure in its own code names its file
    /// where the container sees it.
    #[tokio::test]
    async fn the_program_runs_from_the_mounted_package() {
        let container = session(ALPINE, true).await;
        let interpreter = within(Interpreter::start(&container, Events::off(), None, None))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        within(interpreter.open(PRIMARY))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let paths =
            "import sys\nprint('/outrig/lib' in sys.path, '/outrig/lib/outrig' in sys.path)";
        assert_eq!(run(&interpreter, paths).await, ok("True False\n"));
        let Outcome::Error { traceback, .. } =
            run(&interpreter, "import outrig._interpreter").await
        else {
            panic!("the program was imported");
        };
        assert!(
            traceback.contains("ImportError: outrig._interpreter is OutRig's interpreter program"),
            "{traceback}"
        );
        // `Runtime.__getattr__`, in the program's own code, refuses the name.
        let Outcome::Error { traceback, .. } = run(&interpreter, "runtime.nothing").await else {
            panic!("runtime.nothing did not raise");
        };
        assert!(
            traceback.contains("File \"/outrig/lib/outrig/_interpreter.py\", line"),
            "{traceback}"
        );
        drop(interpreter);
        container
            .stop(Duration::from_secs(2))
            .await
            .expect("the container stops");
    }

    /// The payload is read-only in a session, and a plain `pip install` puts a
    /// package in the interpreter's environment under the container user's
    /// home -- which the interpreter reads, so it imports at once, with no
    /// restart and no `--user`.
    #[tokio::test]
    async fn a_plain_pip_install_imports_at_once_in_a_session_container() {
        let container = session(ALPINE, true).await;
        let interpreter = within(Interpreter::start(&container, Events::off(), None, None))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        within(interpreter.open(PRIMARY))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(run(&interpreter, PIP_PROBE).await, ok(""));
        let installed = "pip('install', '--no-index', wheel('/tmp', 'outrig_probe'))\n\
                         import outrig_probe\n\
                         home = os.path.expanduser('~/.local/share/outrig/')\n\
                         print(outrig_probe.ANSWER, outrig_probe.__file__.startswith(home))";
        assert_eq!(run(&interpreter, installed).await, ok("42 True\n"));
        drop(interpreter);
        container
            .stop(Duration::from_secs(2))
            .await
            .expect("the container stops");
    }

    /// An image Python of the payload's version shares the container user's
    /// `HOME` with the agent's interpreter, and not a site: what the agent's
    /// `pip` installs is not that Python's, and what that Python installs for
    /// the user is not the agent's.
    #[tokio::test]
    async fn the_agents_pip_and_the_images_python_do_not_share_a_site() {
        let container = session(PYTHON_ALPINE, true).await;
        let interpreter = within(Interpreter::start(&container, Events::off(), None, None))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        within(interpreter.open(PRIMARY))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(run(&interpreter, PIP_PROBE).await, ok(""));
        let agents = "pip('install', '--no-index', wheel('/tmp', 'outrig_probe'))\n\
                      import outrig_probe\n\
                      theirs = subprocess.run(['python3', '-c', 'import outrig_probe'], capture_output=True)\n\
                      print(runtime.python.image_python, outrig_probe.ANSWER, theirs.returncode != 0)";
        assert_eq!(
            run(&interpreter, agents).await,
            ok("/usr/local/bin/python3 42 True\n")
        );
        let images = "import importlib.util\n\
                      pip('install', '--no-index', '--user', wheel('/tmp', 'outrig_image'), python='python3')\n\
                      theirs = subprocess.run(['python3', '-c', 'import outrig_image; print(outrig_image.ANSWER)'], \
                                              capture_output=True, text=True)\n\
                      print(theirs.stdout.strip(), importlib.util.find_spec('outrig_image'))";
        assert_eq!(run(&interpreter, images).await, ok("42 None\n"));
        drop(interpreter);
        container
            .stop(Duration::from_secs(2))
            .await
            .expect("the container stops");
    }

    /// The note on a package with compiled parts is the payload's pip alone,
    /// because only that interpreter cannot load them. In the same container
    /// the image's own `python3 -m pip` builds the same source distribution
    /// and fails with its own error and no note: it can load what it builds.
    #[tokio::test]
    async fn the_compiled_parts_note_is_the_payloads_pip_and_not_the_images() {
        let container = session(PYTHON_ALPINE, true).await;
        let interpreter = within(Interpreter::start(&container, Events::off(), None, None))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        within(interpreter.open(PRIMARY))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(run(&interpreter, PIP_PROBE).await, ok(""));
        let setup = "os.makedirs('/tmp/index')\n\
                     project('/tmp/index', 'ext', tag=COMPILED, build='fails')\n\
                     def failure(python=None):\n\
                     \x20   try:\n\
                     \x20       pip('install', '--no-index', *(['--user'] if python else []), \
                              '--find-links', '/tmp/index', 'ext', python=python)\n\
                     \x20   except RuntimeError as e:\n\
                     \x20       return str(e)";
        assert_eq!(run(&interpreter, setup).await, ok(""));
        let agents = "text = failure()\n\
                      ('the build failed' in text, 'ext 1.0 has compiled parts' in text, \
                       '`/usr/local/bin/python3 -m pip` installs packages for it' in text)";
        assert_eq!(run(&interpreter, agents).await, ok("(True, True, True)\n"));
        let images = "text = failure('python3')\n\
                      ('the build failed' in text, 'compiled parts' in text)";
        assert_eq!(run(&interpreter, images).await, ok("(True, False)\n"));
        drop(interpreter);
        container
            .stop(Duration::from_secs(2))
            .await
            .expect("the container stops");
    }

    /// podman's own error is the cause, and it arrives when podman gives up
    /// rather than when the ready timeout would.
    #[tokio::test]
    async fn an_image_without_the_payload_is_a_startup_error_naming_the_cause() {
        let container = session(ALPINE, false).await;
        let message =
            startup_error(within(Interpreter::start(&container, Events::off(), None, None)).await);
        assert!(
            message.contains(&format!("{}/bin/python3", payload::PAYLOAD_MOUNT))
                && !message.contains("did not report ready"),
            "{message}"
        );
        container
            .stop(Duration::from_secs(2))
            .await
            .expect("the container stops");
    }
}

/// Closing admission is decided where the slot is claimed: an execution
/// running at the close is live at it, and drains when its result arrives,
/// recorded as it ended; every submission after it is refused, sending
/// nothing. A second close changes nothing.
#[tokio::test]
async fn a_close_refuses_what_follows_and_drains_what_runs() {
    let interpreter = start_on_host().await;
    let gate = interpreter.gate();
    let mut running = interpreter
        .submit("await asyncio.sleep(0.3)\nprint('drained')")
        .expect("submitted");
    let id = running.id();

    assert!(gate.close(ClosedBy::Owner));
    assert!(!gate.close(ClosedBy::Owner), "once");
    assert_eq!(gate.closed(), Some(ClosedBy::Owner));
    assert_eq!(gate.live_at_close(), [(id, None)]);
    assert!(matches!(
        interpreter.submit("print('late')"),
        Err(InterpreterError::Closed(closed)) if *closed.by() == ClosedBy::Owner
    ));

    within(gate.drained()).await;
    assert_eq!(within(running.outcome()).await, ok("drained\n"));
    assert_eq!(gate.live_at_close(), [(id, Some(ExecutionStatus::Ok))]);
}

/// An interpreter that exits closes admission itself, and what was running is
/// over, however it ended: the hook is told before its caller hears, and the
/// exit is recorded as unexpected.
#[tokio::test]
async fn an_exit_closes_admission_and_tells_the_hook_first() {
    let dir = tempfile::tempdir().expect("a log dir");
    let interpreter = start_on_host_with(opened(dir.path()).await).await;
    let told = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&told);
    let gate = interpreter.gate();
    interpreter.on_exit(move || {
        seen.lock().expect("unpoisoned").push(gate.closed());
    });
    let mut exiting = interpreter.submit("import os\nos._exit(1)").expect("sent");
    let id = exiting.id();
    let outcome = within(exiting.outcome()).await;
    assert!(matches!(outcome, Outcome::Unknown(Unknown::Exited { .. })));
    let told = told.lock().expect("unpoisoned").clone();
    assert!(
        matches!(told[..], [Some(ClosedBy::InterpreterExited { .. })]),
        "admission had closed by then: {told:?}"
    );
    assert_eq!(
        interpreter.gate().live_at_close(),
        [(id, Some(ExecutionStatus::Unknown))]
    );
    within(interpreter.gone()).await;
    // An exit is still `Gone` to a submission, as it always was.
    gone(interpreter.submit("print(1)"));
    let events = interpreter.events().clone();
    drop(interpreter);
    events.close().await.expect("nothing lost");
    let exited = of_kind(&recorded(dir.path()), "interpreter.exited")
        .first()
        .copied()
        .cloned()
        .expect("recorded");
    assert_eq!(exited["expected"], false, "{exited}");
}

/// An interpreter the session stops is recorded as stopped on purpose, not as
/// having died.
#[tokio::test]
async fn an_exit_the_session_asked_for_is_expected() {
    let dir = tempfile::tempdir().expect("a log dir");
    let interpreter = start_on_host_with(opened(dir.path()).await).await;
    interpreter.hang_up();
    within(interpreter.gone()).await;
    let events = interpreter.events().clone();
    drop(interpreter);
    events.close().await.expect("nothing lost");
    let exited = of_kind(&recorded(dir.path()), "interpreter.exited")
        .first()
        .copied()
        .cloned()
        .expect("recorded");
    assert_eq!(exited["expected"], true, "{exited}");
}

/// An exit seen before anyone closes the session is the interpreter's death,
/// however soon its owner closes after. The user's channel ends as the output
/// closes, while the exit's cause is still awaited, and an owner who closes on
/// seeing that -- as `run-new` does -- closes nothing: the exit is the close,
/// asking for it then does not make it expected, and closing is published after
/// its event. Meanwhile the session reads as closed by the exit, as far as it
/// is known, so a round is refused as closed rather than failing.
#[tokio::test]
async fn an_exit_seen_before_the_owner_closes_is_still_the_close() {
    let (dir, events) = recording().await;
    let (mut fake, (replies, requests)) = Fake::pair();
    fake.send(json!({"t": "ready", "version": "3.13"})).await;
    let (diagnose, diagnosed) = tokio::sync::oneshot::channel::<()>();
    let cause = async move {
        let _ = diagnosed.await;
        HUNG_UP.to_string()
    };
    let interpreter = within(Interpreter::connect(
        replies,
        requests,
        cause,
        events.clone(),
    ))
    .await
    .expect("connected");
    fake.expect("observe").await;
    let lifecycle = Lifecycle::starting(events.clone());
    lifecycle.attach(interpreter.gate());
    let weak = Arc::downgrade(&lifecycle);
    interpreter.on_exit(move || {
        if let Some(lifecycle) = weak.upgrade() {
            lifecycle.exited();
        }
    });
    let mut user = interpreter.subscribe();

    drop(fake);
    assert_eq!(within(user.recv()).await, None, "ended with the output");
    lifecycle.close(ClosedBy::Owner);
    interpreter.expect_exit();
    let so_far = ClosedBy::InterpreterExited {
        cause: "its output closed".to_string(),
    };
    assert_eq!(lifecycle.closed(), Some(so_far.clone()));
    assert!(
        matches!(lifecycle.open_round(PRIMARY), Err(crate::agent::AgentError::Closed(closed)) if *closed.by() == so_far)
    );
    lifecycle.set(SessionState::Idle);
    diagnose.send(()).expect("the cause is still awaited");
    within(interpreter.gone()).await;

    assert_eq!(
        lifecycle.closed(),
        Some(ClosedBy::InterpreterExited {
            cause: HUNG_UP.to_string()
        })
    );
    drop(interpreter);
    events.close().await.expect("nothing lost");
    let records = recorded(dir.path());
    let order: Vec<String> = kinds(&records)
        .into_iter()
        .filter(|kind| kind == "session.state" || kind == "interpreter.exited")
        .collect();
    assert_eq!(
        order,
        ["session.state", "interpreter.exited", "session.state"]
    );
    let states: Vec<&Value> = of_kind(&records, "session.state")
        .into_iter()
        .map(|data| &data["state"])
        .collect();
    assert_eq!(states, ["starting", "closing"]);
    assert_eq!(
        of_kind(&records, "interpreter.exited")[0]["expected"],
        false
    );
}

/// A wait the interpreter tells of is recorded under its agent and listed as
/// open, with when it began, until its end, its execution's result, its
/// kernel's end, or the interpreter's exit says it is over.
#[tokio::test]
async fn a_wait_told_of_is_recorded_and_listed_until_it_is_over() {
    let (dir, events) = recording().await;
    let (interpreter, mut fake) = Fake::connected_with(events.clone()).await;
    let waits = interpreter.waits();
    let (opened, ()) = tokio::join!(within(interpreter.open("c1")), async {
        fake.expect("open").await;
        fake.send(json!({"t": "ready", "agent": "c1", "version": "3.13"}))
            .await;
    });
    opened.expect("c1 opened");
    let mut execution = interpreter
        .submit("await runtime.wait({t})")
        .expect("submitted");
    let id = execution.id();
    fake.exec(id).await;
    let on = json!([{"kind": "task", "name": "ci_run", "code": "watch", "call": null}]);
    fake.send(json!({
        "t": "wait", "agent": PRIMARY, "wait": 1, "exec": id, "on": on, "more": 0,
        "return_when": "FIRST_COMPLETED", "timeout": 30.0, "elapsed": 1.0,
    }))
    .await;
    fake.send(json!({
        "t": "wait", "agent": "c1", "wait": 2, "exec": 99,
        "on": [{"kind": "future", "type": "Future"}], "more": 3,
        "return_when": "ALL_COMPLETED", "timeout": null, "elapsed": 1.2,
    }))
    .await;
    round_trip(&interpreter, &mut fake).await;
    let open = waits.open();
    assert_eq!(open.len(), 2, "{open:?}");
    assert_eq!(open[0].agent.as_str(), "agent/c1");
    assert_eq!((open[0].wait, open[0].more, open[0].timeout), (2, 3, None));
    let primary = &open[1];
    assert_eq!(primary.agent.as_str(), "agent/primary");
    assert_eq!(primary.execid, id.public());
    assert_eq!(primary.wait, 1);
    assert_eq!(
        primary.on,
        [Awaited::Task {
            name: "ci_run".into(),
            code: Some("watch".into()),
            call: None,
        }]
    );
    assert_eq!(primary.return_when, ReturnWhen::FirstCompleted);
    assert_eq!(primary.timeout, Some(Duration::from_secs(30)));
    let ago = Instant::now().saturating_duration_since(primary.since);
    assert!(
        ago >= Duration::from_secs(1) && ago < Duration::from_secs(10),
        "began {ago:?} ago: `elapsed` backdates it"
    );

    // Its end.
    fake.send(json!({
        "t": "waited", "agent": PRIMARY, "wait": 1, "exec": id, "how": "message",
        "done": [], "channels": ["user"], "error": null, "elapsed": 4.5,
    }))
    .await;
    round_trip(&interpreter, &mut fake).await;
    assert_eq!(waits.open().len(), 1);
    // Its execution's result.
    fake.send(json!({
        "t": "wait", "agent": PRIMARY, "wait": 3, "exec": id, "on": on, "more": 0,
        "return_when": "ALL_COMPLETED", "timeout": null, "elapsed": 1.0,
    }))
    .await;
    fake.ok(id, "").await;
    within(execution.outcome()).await;
    let ids: Vec<u64> = waits.open().iter().map(|wait| wait.wait).collect();
    assert_eq!(ids, [2], "the result ended the primary's wait");
    // Its kernel's end.
    fake.send(json!({"t": "ended", "agent": "c1"})).await;
    round_trip(&interpreter, &mut fake).await;
    assert!(waits.open().is_empty());
    // The interpreter's exit.
    fake.send(json!({
        "t": "wait", "agent": PRIMARY, "wait": 4, "exec": id, "on": on, "more": 0,
        "return_when": "ALL_COMPLETED", "timeout": null, "elapsed": 1.0,
    }))
    .await;
    round_trip(&interpreter, &mut fake).await;
    assert_eq!(waits.open().len(), 1);
    drop(fake);
    within(interpreter.gone()).await;
    assert!(waits.open().is_empty());
    drop(interpreter);
    events.close().await.expect("nothing lost");

    let records = recorded(dir.path());
    let subjects = |kind: &str| -> Vec<String> {
        records
            .iter()
            .filter(|record| record["type"] == format!("org.outrig.{kind}"))
            .map(|record| record["subject"].as_str().unwrap_or_default().to_string())
            .collect()
    };
    assert_eq!(
        subjects("exec.wait.started"),
        [
            "agent/primary",
            "agent/c1",
            "agent/primary",
            "agent/primary"
        ]
    );
    assert_eq!(subjects("exec.wait.ended"), ["agent/primary"]);
    assert_eq!(
        *of_kind(&records, "exec.wait.started")[0],
        json!({
            "execid": id, "wait": 1, "on": on, "more": 0,
            "return_when": "FIRST_COMPLETED", "timeout": 30.0, "elapsed": 1.0,
        })
    );
    assert_eq!(
        *of_kind(&records, "exec.wait.ended")[0],
        json!({
            "execid": id, "wait": 1, "how": "message", "done": [], "channels": ["user"],
            "error": null, "duration": 4.5,
        })
    );
}

/// What a round leaves running is named by the task: the executions' own
/// wrappers are not listed, whatever a task is called, and past the bound the
/// rest are counted.
#[tokio::test]
async fn the_tasks_left_running_are_listed_by_name() {
    let interpreter = start_on_host().await;
    assert_eq!(
        within(interpreter.tasks()).await.expect("answered").names,
        Vec::<String>::new()
    );
    run(
        &interpreter,
        "never = asyncio.Event()\n\
         lookalike = asyncio.create_task(never.wait(), name='execution-9')\n\
         many = [asyncio.create_task(never.wait(), name=f'w{n:02}') for n in range(60)]",
    )
    .await;
    let tasks = within(interpreter.tasks()).await.expect("answered");
    assert_eq!(tasks.names.len(), 50);
    assert_eq!(tasks.more, 11, "61 running, 50 named");
    assert_eq!(
        tasks.names[0], "execution-9",
        "named as agent code named it"
    );
    // The listing is asked while an execution is suspended: its wrapper is
    // not among what it names.
    let mut suspended = interpreter
        .submit("await asyncio.sleep(0.5)")
        .expect("submitted");
    let during = within(interpreter.tasks()).await.expect("answered");
    assert_eq!((during.names.len(), during.more), (50, 11));
    within(suspended.outcome()).await;
}
