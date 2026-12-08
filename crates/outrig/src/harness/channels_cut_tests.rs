//! Registry-level suspension semantics, using the real interpreter control hook.
use super::*;
use crate::python::host::PRIMARY;
use crate::python::testing::{ok, start_on_host_rpyc, within};
use std::sync::Mutex;

struct Backend {
    answer: Option<WithdrawAnswer>,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
    fail: bool,
    withdrawals: Mutex<Vec<Withdrawal>>,
    settlements: Mutex<Vec<Settled>>,
}
impl ChannelBackend for Backend {
    fn send(&self, _: Outbound) -> BackendFuture<'_, SendAnswer> {
        panic!("must not repost")
    }
    fn consumed(&self, _: Consumed) -> BackendFuture<'_, io::Result<()>> {
        Box::pin(async { Ok(()) })
    }
    fn settled(&self, notice: Settled) -> BackendFuture<'_, io::Result<()>> {
        self.settlements.lock().unwrap().push(notice);
        Box::pin(async { Ok(()) })
    }
    fn withdrawn(&self, notice: Withdrawal) -> BackendFuture<'_, io::Result<WithdrawAnswer>> {
        self.withdrawals.lock().unwrap().push(notice);
        Box::pin(async {
            let gate = self.gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.await.unwrap();
            }
            if self.fail {
                return Err(io::Error::other("withdrawal failed"));
            }
            match &self.answer {
                Some(answer) => Ok(answer.clone()),
                None => std::future::pending().await,
            }
        })
    }
    fn resolve_send(&self, _: Query) -> BackendFuture<'_, SendAnswer> {
        panic!("must not resolve")
    }
    fn resolve_withdrawal(&self, _: Query) -> BackendFuture<'_, io::Result<WithdrawAnswer>> {
        panic!("must not resolve")
    }
    fn positions(&self, _: Positions) -> BackendFuture<'_, io::Result<()>> {
        Box::pin(async { Ok(()) })
    }
}
async fn fixture(answer: Option<WithdrawAnswer>) -> (Interpreter, Channels, Arc<Backend>) {
    fixture_gated(answer, None, false).await
}

async fn fixture_gated(
    answer: Option<WithdrawAnswer>,
    gate: Option<oneshot::Receiver<()>>,
    fail: bool,
) -> (Interpreter, Channels, Arc<Backend>) {
    let timeout = if gate.is_some() {
        Duration::from_secs(10)
    } else {
        Duration::from_millis(100)
    };
    let interpreter = start_on_host_rpyc(Events::off(), None).await;
    let lifecycle = Lifecycle::starting(Events::off());
    let backend = Arc::new(Backend {
        answer,
        gate: Mutex::new(gate),
        fail,
        withdrawals: Mutex::default(),
        settlements: Mutex::default(),
    });
    let channels = Channels::new(
        vec![
            (
                ChannelDefinition::new("asks")
                    .kind(ChannelKind::Request(Direction::Outbound))
                    .call_timeout(timeout),
                backend.clone() as Arc<dyn ChannelBackend>,
            ),
            (
                ChannelDefinition::new("owed").kind(ChannelKind::Request(Direction::Inbound)),
                backend.clone() as Arc<dyn ChannelBackend>,
            ),
        ],
        &interpreter,
        &lifecycle,
        None,
    );
    channels.restore(&[json!({"name":"asks","kind":"request","direction":"outbound","outstanding":[
        {"request":201,"item":104,"agent":"primary","state":"waiting","reference":"durable-201"}
    ]})]).unwrap();
    within(channels.declare(&interpreter, Duration::from_secs(10)))
        .await
        .unwrap();
    within(interpreter.open(PRIMARY)).await.unwrap();
    (interpreter, channels, backend)
}

#[tokio::test]
async fn save_keeps_requests_and_sleep_preserves_resume_positions() {
    let (interpreter, channels, backend) = fixture(Some(WithdrawAnswer::Withdrawn)).await;
    assert!(channels.cut_blockers().is_empty());
    let saved = within(channels.cut_positions(false)).await.unwrap();
    assert!(backend.withdrawals.lock().unwrap().is_empty());
    assert_eq!(
        saved["dispositions"][0]["disposition"],
        "recorded_outstanding"
    );
    assert_eq!(
        saved["positions"][0]["outstanding"][0]["reference"],
        "durable-201"
    );
    let sleeping = within(channels.cut_positions(true)).await.unwrap();
    assert_eq!(saved["positions"], sleeping["positions"]);
    assert_eq!(sleeping["dispositions"][0]["disposition"], "suspended");
    assert!(channels.cut_blockers().is_empty());
    {
        let calls = backend.withdrawals.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].end, WithdrawEnd::Suspended);
        assert_eq!(calls[0].reference.as_deref(), Some("durable-201"));
    }
    assert_eq!(
        within(
            channels
                .handle("asks")
                .unwrap()
                .settle(AgentRequestId::new(201), Settle::Reply(json!("late")))
        )
        .await,
        Err(SettleError::Ended(RequestEnd::Suspended))
    );
    channels
        .0
        .outbound_ended(PRIMARY, "asks", 201, &json!({"outcome":"closed"}));
    assert_eq!(backend.withdrawals.lock().unwrap().len(), 1);
    let state = channels.0.state.borrow();
    let chan = state.find("asks").unwrap();
    assert_eq!(chan.requests_after_close.len(), 1);
    assert_eq!(chan.requests_after_close[0].end, RequestEnd::Suspended);
    assert!(chan.requests_after_close[0].acknowledged);
    drop(state);
    interpreter.stop_live();
}

#[tokio::test]
async fn backend_recorded_reply_and_failure_win_suspension() {
    for answer in [
        WithdrawAnswer::Replied(json!("already answered")),
        WithdrawAnswer::Failed("already failed".into()),
    ] {
        let (interpreter, channels, backend) = fixture(Some(answer.clone())).await;
        let cut = within(channels.cut_positions(true)).await.unwrap();
        assert!(
            cut["positions"][0]["outstanding"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(cut["accepted_results"][0]["id"], 201);
        let expected = match answer {
            WithdrawAnswer::Replied(value) => {
                assert_eq!(cut["accepted_results"][0]["value"], value);
                RequestEnd::Accepted
            }
            WithdrawAnswer::Failed(error) => {
                assert_eq!(cut["accepted_results"][0]["error"], error);
                RequestEnd::Failed
            }
            _ => unreachable!(),
        };
        assert_eq!(
            channels.0.state.borrow().find("asks").unwrap().finished[&201].end,
            expected
        );
        assert!(channels.cut_blockers().is_empty());
        let retry = within(channels.cut_positions(false)).await.unwrap();
        assert_eq!(retry["accepted_results"], cut["accepted_results"]);
        channels
            .0
            .line(json!({"t":"channel.observed","agent":"primary","channel":"asks","request":201}));
        let observed = within(channels.cut_positions(false)).await.unwrap();
        assert!(observed["accepted_results"].as_array().unwrap().is_empty());
        assert!(channels.current_cut_results().is_empty());
        assert_eq!(backend.withdrawals.lock().unwrap().len(), 1);
        interpreter.stop_live();
    }
}

#[tokio::test]
async fn withdrawal_timeout_does_not_revive_or_withdraw_again_at_close() {
    let (interpreter, channels, backend) = fixture(None).await;
    let error = within(channels.cut_positions(true)).await.unwrap_err();
    assert!(error.contains("remains suspended"), "{error}");
    let retry = within(channels.cut_positions(false)).await.unwrap();
    assert_eq!(retry["positions"][0]["outstanding"][0]["request"], 201);
    assert_eq!(
        retry["positions"][0]["outstanding"][0]["reference"],
        "durable-201"
    );
    within(channels.cut_positions(true)).await.unwrap();
    assert_eq!(backend.withdrawals.lock().unwrap().len(), 1);
    channels
        .0
        .outbound_ended(PRIMARY, "asks", 201, &json!({"outcome":"closed"}));
    assert_eq!(backend.withdrawals.lock().unwrap().len(), 1);
    let state = channels.0.state.borrow();
    let chan = state.find("asks").unwrap();
    assert_eq!(chan.finished[&201].end, RequestEnd::Suspended);
    assert!(!chan.requests_after_close[0].acknowledged);
    drop(state);
    interpreter.stop_live();
}

#[tokio::test]
async fn inbound_suspension_notifies_durable_id_once_and_survives_close() {
    let (interpreter, channels, backend) = fixture(Some(WithdrawAnswer::Withdrawn)).await;
    channels.0.with(|state| {
        let chan = state.find_mut("owed").unwrap();
        chan.place(
            301,
            "durable-inbound",
            Some("backend-ref".into()),
            Position::Consumed,
        );
    });
    let saved = within(channels.cut_positions(false)).await.unwrap();
    assert_eq!(
        saved["positions"][1]["received"][0]["item"],
        "durable-inbound"
    );
    assert!(backend.settlements.lock().unwrap().is_empty());
    let mut line = json!({"t":"agent.ended","agent":"primary","request":301,"outcome":"suspended",
        "external":{"channel":"owed","item":"durable-inbound","reference":"backend-ref"}});
    channels.request_line(&line);
    // A terminal notice arriving again (including the ordinary close) cannot replace it.
    line["outcome"] = json!("closed");
    channels.request_line(&line);
    let mut state = channels.0.state.subscribe();
    within(state.wait_for(|s| s.find("owed").unwrap().asked.is_empty()))
        .await
        .unwrap();
    {
        let notices = backend.settlements.lock().unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].item.as_deref(), Some("durable-inbound"));
        assert_eq!(notices[0].reference.as_deref(), Some("backend-ref"));
        assert_eq!(notices[0].outcome, Settlement::Suspended);
    }
    let state = channels.0.state.borrow();
    let row = &state.find("owed").unwrap().requests_after_close[0];
    assert_eq!(row.end, RequestEnd::Suspended);
    assert!(row.acknowledged);
    drop(state);
    let retry = within(channels.cut_positions(false)).await.unwrap();
    assert_eq!(retry["positions"][1]["received"][0]["request"], 301);
    assert!(
        retry["positions"][1]["settled"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    interpreter.stop_live();
}

#[tokio::test]
async fn pause_refuses_new_admissions_but_keeps_repeat_receipts_readable() {
    let (interpreter, channels, _) = fixture(Some(WithdrawAnswer::Withdrawn)).await;
    channels.0.with(|state| {
        state
            .find_mut("owed")
            .unwrap()
            .place(301, "known", None, Position::Consumed);
    });
    let pause = channels.0.lifecycle.pause().unwrap();
    let owed = channels.handle("owed").unwrap();
    assert_eq!(
        within(owed.deliver(Inbound::request("new", "peer", json!("body")))).await,
        Err(DeliverError::Paused)
    );
    assert!(matches!(
        within(owed.deliver(Inbound::request("known", "peer", json!("ignored")))).await,
        Ok(Delivered::Repeat {
            position: Position::Consumed,
            ..
        })
    ));
    assert_eq!(
        within(
            channels
                .handle("asks")
                .unwrap()
                .settle(AgentRequestId::new(201), Settle::Reply(json!("reply")))
        )
        .await,
        Err(SettleError::Paused)
    );
    assert_eq!(
        owed.cancel(AgentRequestId::new(301)),
        Err(SettleError::Paused)
    );
    assert!(channels.cut_blockers().is_empty());
    channels.0.with(|state| {
        state
            .find_mut("asks")
            .unwrap()
            .outgoing
            .get_mut(&201)
            .unwrap()
            .state = Out::Sending { withdraw: false }
    });
    assert!(!channels.cut_blockers().is_empty());
    channels.0.with(|state| {
        state
            .find_mut("asks")
            .unwrap()
            .outgoing
            .get_mut(&201)
            .unwrap()
            .state = Out::Waiting
    });
    assert!(channels.cut_blockers().is_empty());
    drop(pause);
    interpreter.stop_live();
}

#[tokio::test]
async fn cancelled_cut_waiter_does_not_cancel_backend_suspension_or_lose_receipts() {
    let (interpreter, channels, backend) = fixture(None).await;
    let cutting = channels.clone();
    let waiter = tokio::spawn(async move { cutting.cut_positions(true).await });
    within(async {
        while backend.withdrawals.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    assert!(
        channels
            .cut_blockers()
            .iter()
            .any(|reason| reason.contains("suspension"))
    );
    within(channels.drained()).await;
    let state = channels.0.state.borrow();
    assert_eq!(state.suspending, 0);
    assert_eq!(
        state.find("asks").unwrap().finished[&201].end,
        RequestEnd::Suspended
    );
    drop(state);
    let retry = within(channels.cut_positions(true)).await.unwrap();
    assert_eq!(retry["positions"][0]["outstanding"][0]["request"], 201);
    assert_eq!(backend.withdrawals.lock().unwrap().len(), 1);
    interpreter.stop_live();
}

#[tokio::test]
async fn oversized_backend_failure_remains_an_explicit_retry_blocker() {
    let (interpreter, channels, backend) =
        fixture(Some(WithdrawAnswer::Failed("x".repeat(MESSAGE_MAX + 1)))).await;
    assert!(within(channels.cut_positions(true)).await.is_err());
    assert!(
        channels
            .cut_blockers()
            .iter()
            .any(|reason| reason.contains("exceeds the message bound"))
    );
    assert!(within(channels.cut_positions(false)).await.is_err());
    assert_eq!(backend.withdrawals.lock().unwrap().len(), 1);
    interpreter.stop_live();
}

#[test]
fn cut_positions_name_unread_messages_and_taken_requests_without_bodies() {
    let seeds: Vec<ChannelSeed> = serde_json::from_value(json!([
        {"name":"inbox","kind":"plain","unread":[{"item":"m","delivery":{"kind":"message","id":12}}]},
        {"name":"owed","kind":"request","direction":"inbound","received":[{"request":13,"item":"r"}]}
    ])).unwrap();
    let records = cut_position_records(&seeds, false);
    assert_eq!(records[0]["disposition"], "awaiting_redelivery");
    assert_eq!(records[0]["id"], "12");
    assert_eq!(records[1]["disposition"], "recorded_taken");
    assert_eq!(records[1]["id"], "13");
    assert!(records.iter().all(|record| record.get("body").is_none()));
    assert_eq!(
        cut_position_records(&seeds, true)[1]["disposition"],
        "reattach"
    );
}

// The backend cannot answer until the owner has closed the channel and the kernel's
// Cancelled terminal has reached the registry. Retaining/dropping the local handle
// exercises both a successful control with a conflicting terminal and missing work.
#[tokio::test]
async fn close_winner_never_exports_late_backend_reply_or_failure() {
    for drop_handle in [false, true] {
        for answer in [
            WithdrawAnswer::Replied(json!("too late")),
            WithdrawAnswer::Failed("too late".into()),
        ] {
            let (release, gate) = oneshot::channel();
            let (interpreter, channels, backend) =
                fixture_gated(Some(answer), Some(gate), false).await;
            let cutting = channels.clone();
            let cut = tokio::spawn(async move { cutting.cut_positions(true).await });
            let mut state = channels.0.state.subscribe();
            within(state.wait_for(|s| s.find("asks").unwrap().withdrawing == 1))
                .await
                .unwrap();
            channels
                .handle("asks")
                .unwrap()
                .close("closed while withdrawing");
            within(state.wait_for(|s| s.find("asks").unwrap().finished.contains_key(&201)))
                .await
                .unwrap();
            assert_eq!(
                state.borrow().find("asks").unwrap().finished[&201].end,
                RequestEnd::Cancelled
            );
            assert_eq!(
                within(
                    interpreter
                        .submit(
                            "assert runtime.continuation.restored['201']['outcome'] == 'cancelled'"
                        )
                        .unwrap()
                        .outcome()
                )
                .await,
                ok("")
            );
            if drop_handle {
                assert_eq!(
                    within(
                        interpreter
                            .submit(
                                "runtime.channels['asks']._restored_handles.clear()
import gc
gc.collect()
G = type(runtime.continuation)._restore.__globals__
assert 201 not in G['_cut_works']"
                            )
                            .unwrap()
                            .outcome()
                    )
                    .await,
                    ok("")
                );
            }
            release.send(()).unwrap();
            let error = within(cut).await.unwrap().unwrap_err();
            if drop_handle {
                assert!(error.contains("no request 201"), "{error}");
            } else {
                assert!(
                    error.contains("terminal end was Some(Cancelled)"),
                    "{error}"
                );
            }
            assert!(channels.current_cut_results().is_empty());
            within(channels.drained()).await;
            assert!(
                channels.cut_blockers().is_empty(),
                "{:?}",
                channels.cut_blockers()
            );
            let saved = within(channels.cut_positions(false)).await.unwrap();
            assert_eq!(saved["accepted_results"], json!([]));
            assert_eq!(backend.withdrawals.lock().unwrap().len(), 1);
            interpreter.stop_live();
        }
    }
}

#[tokio::test]
async fn unconfirmed_withdrawal_terminal_before_lost_ack_stays_unacknowledged() {
    for fail in [true, false] {
        let (interpreter, channels, backend) = fixture_gated(None, None, fail).await;
        // Publish the real terminal, then kill the interpreter instead of sending the
        // control acknowledgement. The backend's failure must already be durable locally.
        assert_eq!(
            within(
                interpreter
                    .submit(
                        r#"
G = type(runtime.continuation)._restore.__globals__
original_send = G['_send']
def lose_ack(message):
    if message.get('t') == 'restored':
        G['os']._exit(0)
    original_send(message)
G['_send'] = lose_ack
"#
                    )
                    .unwrap()
                    .outcome()
            )
            .await,
            ok("")
        );
        let error = within(channels.cut_positions(true)).await.unwrap_err();
        assert!(error.contains("kernel end unconfirmed"), "{error}");
        {
            let state = channels.0.state.borrow();
            let chan = state.find("asks").unwrap();
            assert_eq!(chan.finished[&201].end, RequestEnd::Suspended);
            assert_eq!(chan.requests_after_close.len(), 1);
            assert!(!chan.requests_after_close[0].acknowledged);
        }
        channels
            .0
            .outbound_ended(PRIMARY, "asks", 201, &json!({"outcome":"closed"}));
        assert!(
            !channels
                .0
                .state
                .borrow()
                .find("asks")
                .unwrap()
                .requests_after_close[0]
                .acknowledged
        );
        assert_eq!(backend.withdrawals.lock().unwrap().len(), 1);
        assert!(channels.current_cut_results().is_empty());
        interpreter.stop_live();
    }
}

#[tokio::test]
async fn collected_terminal_never_exports_late_backend_result_of_the_same_kind() {
    for failed in [false, true] {
        let (release, gate) = oneshot::channel();
        let answer = if failed {
            WithdrawAnswer::Failed("second".into())
        } else {
            WithdrawAnswer::Replied(json!("second"))
        };
        let (interpreter, channels, backend) = fixture_gated(Some(answer), Some(gate), false).await;
        let cutting = channels.clone();
        let cut = tokio::spawn(async move { cutting.cut_positions(true).await });
        let mut state = channels.0.state.subscribe();
        within(state.wait_for(|s| s.find("asks").unwrap().withdrawing == 1))
            .await
            .unwrap();
        // Deliver an already-admitted owner control at the kernel boundary. New public
        // settle admissions are deliberately refused while a suspension is in progress.
        let first = if failed {
            Settle::Fail("first".into())
        } else {
            Settle::Reply(json!("first"))
        };
        let mut line = settle_line(first);
        line["by"] = json!("owner");
        line["settle"] = json!(1);
        channels.0.tell("channel.settle", PRIMARY, 201, line);
        within(state.wait_for(|s| s.find("asks").unwrap().finished.contains_key(&201)))
            .await
            .unwrap();
        let expected = if failed {
            RequestEnd::Failed
        } else {
            RequestEnd::Accepted
        };
        assert_eq!(
            state.borrow().find("asks").unwrap().finished[&201].end,
            expected
        );
        let observe = if failed {
            "assert runtime.continuation.restored['201'] == {'outcome': 'failed', 'error': 'first'}"
        } else {
            "assert runtime.continuation.restored['201'] == 'first'"
        };
        assert_eq!(
            within(interpreter.submit(observe).unwrap().outcome()).await,
            ok("")
        );
        assert!(channels.current_cut_results().is_empty());
        release.send(()).unwrap();
        let saved = within(cut).await.unwrap().unwrap();
        assert_eq!(saved["accepted_results"], json!([]));
        assert!(channels.current_cut_results().is_empty());
        // Neither a duplicate same-kind terminal nor a later save can recreate the
        // already-observed result or replace its value with the withdrawal's answer.
        assert_eq!(
            within(interpreter.submit(observe).unwrap().outcome()).await,
            ok("")
        );
        let retry = within(channels.cut_positions(false)).await.unwrap();
        assert_eq!(retry["accepted_results"], json!([]));
        assert_eq!(backend.withdrawals.lock().unwrap().len(), 1);
        interpreter.stop_live();
    }
}
