//! An agent's conversation, exported from one session and attached to an agent of another:
//! end to end, over host-run interpreters and the mock providers of every style.
//!
//! A conversation is attached where the owner creates the agent -- here, the primary, through
//! [`SessionBuilder::history`] -- and is what the new agent's store, `runtime.history` and
//! `runtime.context.promoted` hold before its first round. Each call it makes is sent what its own
//! model wrote of it, and the text, tool calls and results of every model.

use std::sync::Arc;

use serde_json::{Value, json};

use super::agent_tests::{
    BINDING_MODEL, blocks, dropped_round, every_cut_recorded, host_session, keyed, load,
    next_submission, round, shut_down, tool_result, watched,
};
use super::children_tests::{data, kind};
use super::mock_http::{self, CannedResponse, MODEL, RecordedRequest, Style};
use crate::harness::event::{Event, Received, Subscription};
use crate::harness::history::{Conversation, ImportError};
use crate::harness::{Session, SessionBuilder, SessionError};
use crate::python::testing::until;

/// Prints, as one JSON line, what `runtime.history` and `runtime.context` hold: each turn's id,
/// round, prompt, text, calls' sources and the first [`SHOWN`] characters of their results, and
/// whether its round ended while its calls ran; and the turns promoted.
const LOOK: &str = "import json; print(json.dumps({'turns': [[t.id, t.round, t.prompt, t.text, \
                    [[c.source, c.result[:40]] for c in t.calls], t.incomplete] for t in \
                    runtime.history.turns], 'promoted': list(runtime.context.promoted)}))";

/// How much of each result [`LOOK`] shows, in characters: enough to tell them apart, and few
/// enough that what it prints fits in one result.
const SHOWN: usize = 40;

/// A configuration with a model of each style at the mock at `addr` -- `opus`, Anthropic's;
/// `gpt`, Chat Completions'; `o`, Responses' -- `binding`, an Anthropic model each call to which
/// asks for `drop_block`, and `moving`, an alias that falls back from `opus` to `gpt`, with `top`
/// among its top-level keys.
fn config(addr: std::net::SocketAddr, var: &str, top: &str) -> crate::config::Config {
    let provider = |name: &str, style: Style| {
        format!(
            "[providers.{name}]\nstyle = \"{}\"\nbase-url = \"http://{addr}\"\napi-key = \
             \"${{{var}}}\"\nrequest-timeout-secs = 10\nretry-budget-secs = 0\n",
            style.name()
        )
    };
    load(&format!(
        r#"
default-model = "opus"
{top}

{}
{}
{}
[models.opus]
provider   = "claude"
identifier = "{MODEL}"

[models.gpt]
provider   = "chat"
identifier = "gpt-m"

[models.o]
provider   = "resp"
identifier = "o-m"

[models.binding]
provider   = "claude"
identifier = "{BINDING_MODEL}"

[models.moving]
alias = ["opus", "gpt"]

[agents.coding]
preamble = "You write Python."
max-tokens = 4096
"#,
        provider("claude", Style::Messages),
        provider("chat", Style::ChatCompletions),
        provider("resp", Style::Responses),
    ))
}

/// The model of `style`, in [`config`].
fn model_of(style: Style) -> &'static str {
    match style {
        Style::Messages => "opus",
        Style::ChatCompletions => "gpt",
        Style::Responses => "o",
    }
}

/// A session of the `coding` agent on `model`, answered in order by `script`, built further by
/// `build`, and what it publishes and what the mock received.
async fn session(
    var: &str,
    model: &str,
    top: &str,
    script: Vec<CannedResponse>,
    build: impl FnOnce(SessionBuilder) -> SessionBuilder,
) -> (
    Session,
    Subscription,
    tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
) {
    let (addr, requests) = mock_http::start(script).await;
    let (session, subscription) = session_at(addr, var, model, top, build).await;
    (session, subscription, requests)
}

/// [`session`], at the mock at `addr`.
async fn session_at(
    addr: std::net::SocketAddr,
    var: &str,
    model: &str,
    top: &str,
    build: impl FnOnce(SessionBuilder) -> SessionBuilder,
) -> (Session, Subscription) {
    let cfg = config(addr, var, top);
    let (events, subscription) = watched(None).await;
    let builder = host_session(&cfg, Some("coding"), Some(model), events).secrets(keyed(var));
    let session = build(builder)
        .start_on_host()
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    (session, subscription)
}

/// Every event `subscription` holds so far.
fn so_far(subscription: &mut Subscription) -> Vec<Arc<Event>> {
    let mut events = Vec::new();
    while let Ok(received) = subscription.try_recv() {
        match received {
            Received::Event(event) => events.push(event),
            Received::Missed(missed) => panic!("missed {missed} events"),
        }
    }
    events
}

/// The data of each event of `what` among `events`.
fn of_kind(events: &[Arc<Event>], what: &str) -> Vec<Value> {
    kind(events, what, None).into_iter().map(data).collect()
}

/// What [`LOOK`] printed, in the result of call `id` in the last request.
fn looked(requests: &[RecordedRequest], id: &str) -> Value {
    let result = tool_result(requests.last().expect("a request"), id);
    let line = result
        .lines()
        .find(|line| line.starts_with("{\"turns\""))
        .unwrap_or_else(|| panic!("no look in {result}"));
    serde_json::from_str(line).expect("the look is JSON")
}

/// What [`LOOK`] would print of `conversation`, read from its form alone: each turn's prompt is
/// its user text, its text the model's, and each call's source and result the call's arguments
/// and the result that answers it.
fn as_looked(conversation: &Value) -> Value {
    let turns: Vec<Value> = conversation["turns"]
        .as_array()
        .expect("turns")
        .iter()
        .map(|turn| {
            let parts = |role: &str| -> Vec<Value> {
                turn["messages"]
                    .as_array()
                    .expect("messages")
                    .iter()
                    .filter(|message| message["role"] == role)
                    .flat_map(|message| message["parts"].as_array().expect("parts").clone())
                    .collect()
            };
            let joined = |parts: &[Value], kind: &str| -> Vec<String> {
                parts
                    .iter()
                    .filter(|part| part["type"] == kind)
                    .map(|part| part["text"].as_str().expect("text").to_string())
                    .collect()
            };
            let (user, model) = (parts("user"), parts("assistant"));
            let prompt = joined(&user, "text");
            let calls: Vec<Value> = model
                .iter()
                .filter(|part| part["type"] == "tool_call")
                .map(|call| {
                    let result = user
                        .iter()
                        .find(|part| part["type"] == "tool_result" && part["call"] == call["id"])
                        .map(|result| {
                            result["content"]
                                .as_array()
                                .expect("content")
                                .iter()
                                .map(|content| content["text"].as_str().expect("text"))
                                .collect::<Vec<_>>()
                                .join("\n")
                                .chars()
                                .take(SHOWN)
                                .collect::<String>()
                        })
                        .unwrap_or_default();
                    json!([call["arguments"]["source"], result])
                })
                .collect();
            json!([
                turn["id"],
                turn["round"],
                (!prompt.is_empty()).then(|| prompt.join("\n")),
                joined(&model, "text").join("\n"),
                calls,
                turn["incomplete"],
            ])
        })
        .collect();
    json!({"turns": turns, "promoted": conversation["promoted"]})
}

/// Attach `conversation` to a new session's primary on `model`, whose first model is of
/// `style`, have it look at what it holds, and return what it saw, what it published and the
/// requests it made.
async fn attached(
    var: &str,
    (model, style): (&str, Style),
    conversation: Conversation,
    workspace: &std::path::Path,
) -> (Value, Vec<Arc<Event>>, Vec<RecordedRequest>) {
    let (mut session, mut subscription, mut requests) = session(
        var,
        model,
        "",
        vec![style.submit("look", LOOK), style.text("seen")],
        |builder| builder.history(conversation).repo_root(workspace),
    )
    .await;
    round(&mut session, "look").await;
    let events = so_far(&mut subscription);
    shut_down(session).await;
    let requests = mock_http::drain(&mut requests);
    (looked(&requests, "look"), events, requests)
}

/// An agent whose model moved from Anthropic's to a Chat Completions model mid-round wrote a
/// conversation holding Anthropic's signed and redacted thinking, the other model's
/// `reasoning_content`, text, calls and results, and two promotions. Exported between rounds and
/// attached to a new session's agent, it reads as it did -- `runtime.history.turns`, each under
/// its id, and `runtime.context.promoted` -- its next call carries what the old agent's would, and
/// nothing of it runs again: a file its code wrote is not written in the new workspace. The move
/// itself left the signed thinking out of the call it sent the Chat Completions model, which an
/// export taken after records.
#[tokio::test]
async fn a_conversation_exported_and_attached_reads_as_it_did() {
    let var = "OUTRIG_TEST_ATTACH_ROUND_TRIP";
    let (first_dir, second_dir) = (
        tempfile::tempdir().expect("a dir"),
        tempfile::tempdir().expect("a dir"),
    );
    let written_file = first_dir.path().join("written.txt");
    let writes = format!("open({:?}, 'w').write('x'); print('one')", written_file);
    let (mut first, mut first_events, mut first_requests) = session(
        var,
        "moving",
        "model-request-limit = 20",
        vec![
            Style::Messages
                .submit("t1", &writes)
                .with_redacted("sealed")
                .with_reasoning("provider-only-thought"),
            // The head fails once, and the call moves to the Chat Completions model.
            Style::Messages.failure(503),
            Style::ChatCompletions
                .submit("t2", "runtime.context.promote(0); print('two')")
                .with_reasoning("mull"),
            Style::Messages.text("done"),
            Style::Messages.submit("t3", "runtime.context.promote(1)"),
            Style::Messages.text("ok"),
        ],
        |builder| builder.repo_root(first_dir.path()),
    )
    .await;
    round(&mut first, "go").await;
    round(&mut first, "more").await;
    let conversation = first.export_history("primary").expect("between rounds");
    let spent = first
        .model_requests("primary")
        .expect("the primary's count")
        .spent;
    let events = so_far(&mut first_events);
    shut_down(first).await;
    let requests = mock_http::drain(&mut first_requests);
    std::fs::remove_file(&written_file).expect("its code wrote the file");

    let written = serde_json::to_value(&conversation).expect("encodes");
    assert_eq!(written["format"], "outrig.conversation");
    assert_eq!(written["version"], 1);
    assert_eq!(written["agent"]["id"], "primary");
    assert_eq!(written["promoted"], json!([0, 1]));
    assert_eq!(written["turns"].as_array().expect("turns").len(), 5);
    // The reasoning of each model, typed by who wrote it and how. A round's first turn opens on
    // its opening, and the reply follows it.
    let part = |turn: usize, at: usize| {
        let reply = usize::from(turn == 0);
        written["turns"][turn]["messages"][reply]["parts"][at].clone()
    };
    let typed = |turn, at| {
        let part = part(turn, at);
        (
            part["provider"].clone(),
            part["kind"].clone(),
            part["provenance"]["model"].clone(),
        )
    };
    assert_eq!(
        typed(0, 0),
        (json!("messages"), json!("signed-reasoning"), json!("opus"))
    );
    assert_eq!(
        typed(0, 1),
        (
            json!("messages"),
            json!("redacted-reasoning"),
            json!("opus")
        )
    );
    assert_eq!(
        typed(1, 0),
        (json!("chat-completions"), json!("reasoning"), json!("gpt"))
    );
    let signed = part(0, 0);
    assert_eq!(signed["data"]["signature"], mock_http::SIGNATURE);
    assert_eq!(signed["provenance"]["identifier"], MODEL);
    assert_eq!(signed["provenance"]["provider_row"], "claude");
    assert_eq!(signed["provenance"]["session"], written["session"]);
    assert!(signed["provenance"]["call_id"].is_u64());

    // The move: the Chat Completions model was sent none of Anthropic's thinking, which its
    // `model.call` names, as does the export's record of that call.
    let moved: Vec<Value> = of_kind(&events, "model.call")
        .into_iter()
        .filter(|call| call["budget"]["model"] == "gpt")
        .collect();
    let left_out = json!([
        {"turn": 0, "message": 1, "part": 0, "reason": "other-provider"},
        {"turn": 0, "message": 1, "part": 1, "reason": "other-provider"},
    ]);
    assert_eq!(moved.len(), 1, "{moved:#?}");
    assert_eq!(moved[0]["left_out"], left_out);
    assert!(
        written["calls"]
            .as_array()
            .expect("calls")
            .iter()
            .any(|call| call["budget"]["model"] == "gpt" && call["left_out"] == left_out),
        "the export records the omission"
    );
    let to_gpt = &requests[2];
    assert!(
        !to_gpt.body.to_string().contains("provider-only-thought"),
        "{:#}",
        to_gpt.body
    );
    assert_eq!(tool_result(to_gpt, "t1"), "one\n");
    assert_eq!(
        of_kind(&events, "history.exported"),
        [json!({"turns": 5, "sequence": written["sequence"]})]
    );

    // What the new session holds is unknown in part to this OutRig, and is kept.
    let mut extended = written.clone();
    extended["future"] = json!({"kept": true});
    extended["turns"][2]["future"] = json!(2);
    extended["turns"][0]["messages"][1]["parts"][2]["future"] = json!("part");
    extended["turns"][0]["messages"][2]["parts"][0]["content"][0]["future"] = json!("content");
    // Saved by a session on a sticky alias, and kept unapplied by one on `head`.
    extended["continuation"]["selection"] = json!({
        "alias": "moving",
        "member": "gpt",
        "order": ["opus", "gpt"],
        "policy": "sticky",
        "future": "kept",
    });
    let conversation = Conversation::from_json(extended.clone()).expect("a conversation");

    let (seen, events, requests) = attached(
        var,
        ("moving", Style::Messages),
        conversation,
        second_dir.path(),
    )
    .await;
    assert_eq!(seen, as_looked(&written), "it reads as it did");
    assert!(!written_file.exists(), "nothing ran again");
    let submitted = of_kind(&events, "exec.submitted");
    assert_eq!(submitted.len(), 1, "only its own look ran: {submitted:#?}");
    assert!(
        of_kind(&events, "turn.committed")
            .iter()
            .all(|turn| turn["turn"].as_u64() >= Some(5))
    );
    let imported = of_kind(&events, "history.imported");
    assert_eq!(
        imported,
        [json!({
            "version": 1,
            "from": {"session": written["session"], "agent": "primary"},
            "turns": 5,
            "promoted": [0, 1],
            "omitted": [{"reason": "other-provider", "count": 1}],
        })]
    );
    // Its first call is sent what the old agent's next would have been: every turn, Anthropic's
    // thinking whole, and the Chat Completions model's reasoning left out.
    let call = &of_kind(&events, "model.call")[0];
    assert_eq!(
        call["carried"],
        json!([
            {"turn": 0, "why": "promoted"},
            {"turn": 1, "why": "promoted"},
            {"turn": 2, "why": "first"},
            {"turn": 3, "why": "first"},
            {"turn": 4, "why": "first"},
        ])
    );
    assert_eq!(
        call["left_out"],
        json!([{"turn": 1, "message": 0, "part": 0, "reason": "other-provider"}])
    );
    let thinking = blocks(&requests[0], "thinking");
    assert_eq!(thinking.len(), 1, "{:#}", requests[0].body);
    assert_eq!(thinking[0]["signature"], mock_http::SIGNATURE);
    assert_eq!(blocks(&requests[0], "redacted_thinking").len(), 1);
    assert!(!requests[0].body.to_string().contains("mull"));
    assert_eq!(of_kind(&events, "round.started")[0]["round"], 3);

    // It exports again as it came, the fields it did not know included, and its count of model
    // requests went on from the old agent's.
    let (again, _events, _requests) = session(
        var,
        "moving",
        "model-request-limit = 20",
        vec![],
        |builder| {
            builder
                .history(Conversation::from_json(extended.clone()).expect("a conversation"))
                .repo_root(second_dir.path())
        },
    )
    .await;
    let count = again
        .model_requests("primary")
        .expect("the primary's count");
    assert_eq!((count.spent, count.limit), (spent, Some(20)));
    let exported =
        serde_json::to_value(again.export_history("primary").expect("idle")).expect("encodes");
    for pointer in ["/future", "/turns", "/promoted", "/continuation/selection"] {
        assert_eq!(
            exported.pointer(pointer),
            extended.pointer(pointer),
            "{pointer}"
        );
    }
    assert_eq!(exported["continuation"]["model_requests"]["spent"], spent);
    shut_down(again).await;
}

/// Anthropic's thinking, written through the model built not to ask for `drop_block` -- its
/// endpoint refused the asking -- is another provider's to rig, which would send it to a model
/// that asks as that model's own words. Attached to a session whose endpoint takes the asking, it
/// is left out, named `other-vendor`, and is not on the wire in any form; the text, the call and
/// its result are.
#[tokio::test]
async fn thinking_written_without_asking_for_drop_block_is_not_sent_to_a_call_that_asks() {
    let var = "OUTRIG_TEST_ATTACH_UNBOUND";
    let dir = tempfile::tempdir().expect("a dir");
    let (addr, _requests) = mock_http::start_unbinding(vec![
        Style::Messages
            .submit("t1", "print('one')")
            .with_reasoning("thought"),
        Style::Messages.text("done"),
    ])
    .await;
    let (mut first, _events) = session_at(addr, var, "binding", "", |builder| {
        builder.repo_root(dir.path())
    })
    .await;
    round(&mut first, "go").await;
    let conversation = first.export_history("primary").expect("between rounds");
    shut_down(first).await;
    let written = serde_json::to_value(&conversation).expect("encodes");
    assert_eq!(
        written["turns"][0]["messages"][1]["origin"]["vendor"],
        "anthropic-unbound"
    );

    let (_, events, requests) =
        attached(var, ("binding", Style::Messages), conversation, dir.path()).await;
    let request = &requests[0];
    assert!(
        request.body.pointer("/thinking/block_binding").is_some(),
        "{:#}",
        request.body
    );
    let wire = request.body.to_string();
    assert!(!wire.contains("thought"), "{:#}", request.body);
    assert!(wire.contains("\"done\""), "{:#}", request.body);
    assert_eq!(tool_result(request, "t1"), "one\n");
    assert_eq!(
        of_kind(&events, "model.call")[0]["left_out"],
        json!([{"turn": 0, "message": 1, "part": 0, "reason": "other-vendor"}])
    );
    assert_eq!(
        of_kind(&events, "history.imported")[0]["omitted"],
        json!([{"reason": "other-vendor", "count": 1}])
    );
}

/// A round its round ended while its calls ran left an incomplete turn, which an attached
/// conversation keeps as it was: `runtime.history` reads it incomplete in the new session too.
#[tokio::test]
async fn an_incomplete_turn_stays_incomplete() {
    let var = "OUTRIG_TEST_ATTACH_INCOMPLETE";
    let (agent, _, _) = every_cut_recorded(Style::Messages, var, None).await;
    let conversation = agent.export_history("primary").expect("between rounds");
    shut_down(agent).await;
    let written = serde_json::to_value(&conversation).expect("encodes");
    assert!(
        written["turns"]
            .as_array()
            .expect("turns")
            .iter()
            .any(|turn| turn["incomplete"] == true),
        "every cut ends a round mid-batch"
    );
    let dir = tempfile::tempdir().expect("a dir");
    let (seen, _, _) = attached(var, ("opus", Style::Messages), conversation, dir.path()).await;
    assert_eq!(seen, as_looked(&written));
}

/// Each model an attached conversation's agent runs on is sent what that model wrote of it, and
/// of every other model only text, tool calls and results: a conversation exported from an agent
/// on each style, attached to an agent on each. Anthropic's signed thinking goes back to
/// Anthropic's model whole; a Chat Completions model's reasoning goes back to it; a Responses
/// model's encrypted reasoning, written in another session, goes back to nothing. What is left
/// out is named with its reason, and counted as the conversation is attached.
#[tokio::test]
async fn each_model_is_sent_only_what_it_wrote_of_an_attached_conversation() {
    let var = "OUTRIG_TEST_ATTACH_PAIRS";
    for from in Style::ALL {
        let dir = tempfile::tempdir().expect("a dir");
        let (mut first, _events, _requests) = session(
            var,
            model_of(from),
            "",
            vec![
                from.submit("t1", "print('one')").with_reasoning("thought"),
                from.text("done"),
            ],
            |builder| builder.repo_root(dir.path()),
        )
        .await;
        round(&mut first, "go").await;
        let conversation = first.export_history("primary").expect("between rounds");
        shut_down(first).await;
        for to in Style::ALL {
            let (_, events, requests) =
                attached(var, (model_of(to), to), conversation.clone(), dir.path()).await;
            let request = &requests[0];
            let wire = request.body.to_string();
            let case = format!("{from:?} to {to:?}: {:#}", request.body);
            // Text, the call and its result, in every pairing.
            assert!(wire.contains("\"done\""), "{case}");
            assert_eq!(tool_result(request, "t1"), "one\n", "{case}");
            let reason = match (from, to) {
                (Style::Responses, Style::Responses) => Some("other-session"),
                _ if from == to => None,
                _ => Some("other-provider"),
            };
            assert_eq!(wire.contains("thought"), reason.is_none(), "{case}");
            let call = &of_kind(&events, "model.call")[0];
            let imported = &of_kind(&events, "history.imported")[0];
            match reason {
                None => {
                    assert_eq!(call["left_out"], json!([]), "{case}");
                    assert_eq!(imported["omitted"], json!([]), "{case}");
                }
                Some(reason) => {
                    assert_eq!(
                        call["left_out"],
                        json!([{"turn": 0, "message": 1, "part": 0, "reason": reason}]),
                        "{case}"
                    );
                    assert_eq!(
                        imported["omitted"],
                        json!([{"reason": reason, "count": 1}]),
                        "{case}"
                    );
                }
            }
            if (from, to) == (Style::Messages, Style::Messages) {
                assert_eq!(
                    blocks(request, "thinking")[0]["signature"],
                    mock_http::SIGNATURE
                );
            }
            if (from, to) == (Style::ChatCompletions, Style::ChatCompletions) {
                let reasoned = request.body["messages"]
                    .as_array()
                    .expect("messages")
                    .iter()
                    .any(|message| message["reasoning_content"] == "thought");
                assert!(reasoned, "{case}");
            }
        }
    }
}

/// An agent's conversation is exported where nothing of it runs: not while an execution of its
/// holds its interpreter -- here one a dropped round left running -- which the refusal names,
/// and once it has finished, it is.
#[tokio::test]
async fn an_export_waits_for_the_agents_execution_to_finish() {
    let var = "OUTRIG_TEST_ATTACH_BUSY";
    let dir = tempfile::tempdir().expect("a dir");
    let (mut first, mut events, _requests) = session(
        var,
        "opus",
        "",
        vec![
            Style::Messages.submit("t1", "import time; time.sleep(2)"),
            Style::Messages.text("done"),
        ],
        |builder| builder.repo_root(dir.path()),
    )
    .await;
    dropped_round(&mut first, "go", next_submission(&mut events)).await;
    match first.export_history("primary") {
        Err(SessionError::Busy(why)) => {
            assert!(why.contains("\"primary\"'s execution "), "{why}");
        }
        other => panic!("refused while it runs: {other:?}"),
    }
    match first.export_history("c9") {
        Err(SessionError::NoAgent(why)) => assert!(why.contains("c9"), "{why}"),
        other => panic!("no such agent: {other:?}"),
    }
    until("an export once the execution finished", || {
        first.export_history("primary").is_ok()
    })
    .await;
    shut_down(first).await;
}

/// A conversation is checked before anything starts: one of a version this OutRig does not
/// read, or one given to a session with no primary agent, fails the start, saying why.
#[tokio::test]
async fn a_conversation_that_cannot_be_attached_fails_the_start() {
    let var = "OUTRIG_TEST_ATTACH_REFUSED";
    let dir = tempfile::tempdir().expect("a dir");
    let (mut first, _events, _requests) = session(
        var,
        "opus",
        "",
        vec![Style::Messages.text("done")],
        |builder| builder.repo_root(dir.path()),
    )
    .await;
    round(&mut first, "go").await;
    let conversation = first.export_history("primary").expect("between rounds");
    shut_down(first).await;

    let (addr, _requests) = mock_http::start(vec![]).await;
    let cfg = config(addr, var, "");
    let mut written = serde_json::to_value(&conversation).expect("encodes");
    written["version"] = json!(2);
    let future: Conversation = serde_json::from_value(written).expect("a conversation's shape");
    let builder = SessionBuilder::new(cfg.clone(), Some("coding"), None).history(future);
    let refused = refused_start(builder, var, dir.path()).await;
    assert!(
        matches!(
            refused,
            SessionError::History(ImportError::Version { found: 2 })
        ),
        "{refused}"
    );
    assert!(refused.to_string().contains("version 2"), "{refused}");
    let builder = SessionBuilder::new(cfg, None, None)
        .no_primary()
        .history(conversation);
    let refused = refused_start(builder, var, dir.path()).await;
    assert!(
        matches!(refused, SessionError::History(ImportError::NoPrimary)),
        "{refused}"
    );
}

/// Why `builder`, its key `var` names and its workspace `dir`, does not start.
async fn refused_start(builder: SessionBuilder, var: &str, dir: &std::path::Path) -> SessionError {
    match builder
        .secrets(keyed(var))
        .repo_root(dir)
        .start_on_host()
        .await
    {
        Ok(session) => {
            shut_down(session).await;
            panic!("it started");
        }
        Err(refused) => refused,
    }
}

/// The mid-session move of the test above, on an alias whose `selection` is `sticky`: the call
/// that leaves Anthropic's model for an outage is answered by the Chat Completions model, sent
/// none of the thinking Anthropic signed -- its `model.call` says so -- and its visible and tool
/// history whole. Every call after starts there, and an export taken after records both the
/// omission and the member the agent's calls start at.
#[tokio::test]
async fn a_sticky_move_across_providers_leaves_out_what_the_next_cannot_take() {
    let var = "OUTRIG_TEST_ATTACH_STICKY_MOVE";
    let held = "[models.held]\nalias = [\"opus\", \"gpt\"]\nselection = \"sticky\"\n";
    let (mut session, mut subscription, mut requests) = session(
        var,
        "held",
        held,
        vec![
            Style::Messages
                .submit("t1", "print('one')")
                .with_reasoning("provider-only-thought"),
            Style::Messages.failure(503),
            Style::ChatCompletions.text("moved"),
            Style::ChatCompletions.text("stayed"),
        ],
        |builder| builder,
    )
    .await;
    assert_eq!(round(&mut session, "go").await, "moved");
    assert_eq!(session.model(), Some("gpt"));
    assert_eq!(round(&mut session, "more").await, "stayed");
    let written = serde_json::to_value(session.export_history("primary").expect("between rounds"))
        .expect("encodes");
    let events = so_far(&mut subscription);
    shut_down(session).await;
    let requests = mock_http::drain(&mut requests);

    let paths: Vec<&str> = requests
        .iter()
        .map(|request| request.path.as_str())
        .collect();
    assert_eq!(
        paths,
        [
            "/v1/messages",
            "/v1/messages",
            "/chat/completions",
            "/chat/completions"
        ],
        "the call after the move starts at gpt"
    );
    let left_out = json!([{"turn": 0, "message": 1, "part": 0, "reason": "other-provider"}]);
    let to_gpt: Vec<Value> = of_kind(&events, "model.call")
        .into_iter()
        .filter(|call| call["budget"]["model"] == "gpt")
        .collect();
    assert_eq!(to_gpt.len(), 2, "{to_gpt:#?}");
    assert!(to_gpt.iter().all(|call| call["left_out"] == left_out));
    assert!(
        !requests[2]
            .body
            .to_string()
            .contains("provider-only-thought")
    );
    assert_eq!(tool_result(&requests[2], "t1"), "one\n");
    assert_eq!(
        of_kind(&events, "model.selection.moved"),
        [json!({"alias": "held", "from": "opus", "to": "gpt", "class": "outage", "call_id": 2})]
    );
    assert!(
        written["calls"]
            .as_array()
            .expect("calls")
            .iter()
            .any(|call| call["budget"]["model"] == "gpt" && call["left_out"] == left_out),
        "the export records the omission"
    );
    assert_eq!(
        written["continuation"]["selection"],
        json!({"alias": "held", "member": "gpt", "order": ["opus", "gpt"], "policy": "sticky"})
    );
}
