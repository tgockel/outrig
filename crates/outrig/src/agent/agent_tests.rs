//! The agent loop, driven against a scripted Anthropic endpoint and the
//! payload's real interpreter run on the host.
//!
//! What reached the model is read off the requests the mock recorded, so a
//! test asserts on the wire rather than on anything the loop reports about
//! itself. The e2e module at the end starts the interpreter through podman,
//! which is the one path the rest skips.

use std::future::Future;
use std::sync::{Arc, Mutex};

use rig::completion::CompletionRequest;
use rig::http_client::DynHttpClient;
use rig::providers::anthropic::wire::AnthropicConfig;
use rig::tool::{RegisteredTool, Tool, ToolContext, ToolErrorKind};
use serde_json::json;

use super::AgentError;
use super::budget::{ASSUMED_CONTEXT_WINDOW, DEFAULT_REPLY_RESERVE};
use super::build::{ANTHROPIC_FALLBACK_MAX_TOKENS, anthropic_model};
use super::channel::Announcer;
use super::history::{Manifest, Why, Window, as_sent};
use super::mock_http::{
    self, CannedResponse, MODEL, MODEL_CEILING, RecordedRequest, Style, check_wire, failure,
    strict_refusal, submit, text_reply, undecodable,
};
use super::orientation::Holdings;
use super::resolve::{LlmResolveError, ResolvedCandidate, ResolvedProvider, resolve_agent};
use super::retry::RetryingHttpClient;
use super::tool::{self, SubmitPython, render, truncate_for_llm};
use crate::config::{Config, EnvSecrets, LlmProvider, RoleAlternation};
use crate::events::{self, Events, StreamBuilder};
use crate::harness::event::{DEFAULT_CAPACITY, Payload, Received, Subscription, WindowSource};
use crate::harness::skills::SkillBrief;
use crate::harness::{
    DEFAULT_DRAIN, DirectorySource, RoundEnd, RoundOutcome, Session, SessionBuilder, SessionError,
    ShutdownReport,
};
use crate::python::host::{Background, ExecId, Late, Outcome, Report, Unknown};
use crate::python::recovery::{GaveUp, Verdict, Waited};
use crate::python::testing::{ok, slot_freed, start_on_host, within};

pub(super) const KEY: &str = "sk-ant-mock-key";

/// An identifier rig publishes no ceiling for.
const UNRECOGNIZED_MODEL: &str = "claude-3-5-sonnet-20241022";

/// An identifier whose signed thinking rig's catalog says is bound to the
/// conversation it was written in, so each call asks Anthropic to drop a
/// block whose conversation a cut of the view changed rather than refuse the
/// call. rig asks that for no other model, [`MODEL`] among them.
pub(super) const BINDING_MODEL: &str = "claude-sonnet-5-5";

/// A session that holds no binding and no skill.
const NOTHING_HELD: Holdings<'static> = Holdings {
    bindings: &[],
    services: &[],
    skills: &[],
    catalog: None,
    channels: &[],
};

/// Run `f` with the api-key variable `var` set.
///
/// SAFETY: edition 2024 marks `env::set_var` unsafe because of multi-thread
/// races. Every test uses a variable name of its own, so no two tests in this
/// binary race on one key.
fn with_key<T>(var: &str, f: impl FnOnce() -> T) -> T {
    unsafe { std::env::set_var(var, KEY) };
    let out = f();
    unsafe { std::env::remove_var(var) };
    out
}

/// `toml` loaded and validated.
pub(super) fn load(toml: &str) -> Config {
    let cfg = Config::load_from_str(toml).expect("config parses");
    cfg.validate(None).expect("config validates");
    cfg
}

/// A config with an `anthropic` provider at `addr` and a `coding` agent whose
/// block carries `agent_keys`.
fn config(addr: std::net::SocketAddr, var: &str, identifier: &str, agent_keys: &str) -> Config {
    config_in(Style::Messages, addr, var, identifier, "", agent_keys)
}

/// A config with a provider of `style` at `addr`, a `sonnet` model on it whose
/// row carries `model_keys`, and a `coding` agent whose block carries
/// `agent_keys`.
///
/// Retries are off, so each scripted response is what the call that asked for
/// it gets: a scripted failure fails its call rather than being retried into
/// the reply after it. The retry tests turn them on.
fn config_in(
    style: Style,
    addr: std::net::SocketAddr,
    var: &str,
    identifier: &str,
    model_keys: &str,
    agent_keys: &str,
) -> Config {
    load(&format!(
        r#"
default-model = "sonnet"

[providers.claude]
style                = "{style}"
base-url             = "http://{addr}"
api-key              = "${{{var}}}"
request-timeout-secs = 10
retry-budget-secs    = 0

[models.sonnet]
provider   = "claude"
identifier = "{identifier}"
{model_keys}

[agents.coding]
preamble = "You write Python."
{agent_keys}
"#,
        style = style.name(),
    ))
}

/// The library resolver serves both run-new and SessionBuilder. Its HTTP client
/// receives the resolved value, with None retaining the built-in 600-second default.
#[test]
fn remote_timeout_cascades_in_library_sessions() {
    let var = "OUTRIG_TEST_LIBRARY_TIMEOUT_CASCADE";
    with_key(var, || {
        for style in [Style::ChatCompletions, Style::Responses, Style::Messages] {
            for (top, provider, expected) in [
                ("", "", None),
                ("request-timeout-secs = 30", "", Some(30)),
                (
                    "request-timeout-secs = 30",
                    "request-timeout-secs = 45",
                    Some(45),
                ),
            ] {
                let cfg = load(&format!(
                    r#"
default-model = "sonnet"
{top}

[providers.claude]
style = "{style}"
base-url = "https://gateway.example/v1"
api-key = "${{{var}}}"
{provider}

[models.sonnet]
provider = "claude"
identifier = "model-id"
"#,
                    style = style.name(),
                ));
                let resolved = resolve_agent(&cfg, None, None, &EnvSecrets).expect("resolves");
                assert_eq!(
                    resolved.head().provider.request_timeout_secs(),
                    expected,
                    "style {style:?}, top {top:?}, provider {provider:?}"
                );
            }
        }
    });
}

/// A `coding` agent over a host-run interpreter, pointed at a mock scripted
/// with `script`.
async fn agent_over(
    var: &str,
    identifier: &str,
    agent_keys: &str,
    script: Vec<CannedResponse>,
) -> (
    Session,
    tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
) {
    agent_in(Style::Messages, var, identifier, "", agent_keys, script).await
}

/// [`agent_over`] against a provider of `style`, whose model row carries
/// `model_keys`.
async fn agent_in(
    style: Style,
    var: &str,
    identifier: &str,
    model_keys: &str,
    agent_keys: &str,
    script: Vec<CannedResponse>,
) -> (
    Session,
    tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
) {
    agent_with(
        Events::off(),
        style,
        var,
        identifier,
        model_keys,
        agent_keys,
        script,
    )
    .await
}

/// [`agent_in`], recording to `events`.
async fn agent_with(
    events: Events,
    style: Style,
    var: &str,
    identifier: &str,
    model_keys: &str,
    agent_keys: &str,
    script: Vec<CannedResponse>,
) -> (
    Session,
    tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
) {
    let (addr, requests) = mock_http::start(script).await;
    let cfg = config_in(style, addr, var, identifier, model_keys, agent_keys);
    (agent_of(&cfg, var, events).await, requests)
}

/// [`agent_in`] with no agent keys over a provider that reports `reply` when
/// asked a model's window, and every request it saw.
async fn agent_reporting(
    style: Style,
    var: &str,
    model_keys: &str,
    reply: CannedResponse,
) -> (
    Session,
    tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
) {
    let (addr, requests) = mock_http::start_reporting(vec![style.text("ok")], reply).await;
    let cfg = config_in(style, addr, var, MODEL, model_keys, "");
    (agent_of(&cfg, var, Events::off()).await, requests)
}

/// A resolver holding the one key `var` names.
pub(super) fn keyed(var: &str) -> impl Fn(&str) -> Option<String> + Send + Sync + 'static {
    let var = var.to_string();
    move |name: &str| (name == var).then(|| KEY.to_string())
}

/// `cfg`'s `coding` agent over a host-run interpreter recording to `events`,
/// with the key `var` names.
async fn agent_of(cfg: &Config, var: &str, events: Events) -> Session {
    host_session(cfg, Some("coding"), None, events)
        .secrets(keyed(var))
        .start_on_host()
        .await
        .unwrap_or_else(|e| panic!("{e}"))
}

/// A session of `agent` over `cfg`, `model` overriding, publishing to
/// `events`, to start on the host.
pub(super) fn host_session(
    cfg: &Config,
    agent: Option<&str>,
    model: Option<&str>,
    events: Events,
) -> SessionBuilder {
    SessionBuilder::new(cfg.clone(), agent, model).events(events)
}

/// A stream recording into `dir` when one is given, and a subscription to it.
pub(super) async fn watched(dir: Option<&std::path::Path>) -> (Events, Subscription) {
    let mut stream = StreamBuilder::default();
    let subscription = stream.subscribe_with(crate::harness::event::SubscriptionOptions {
        capacity: DEFAULT_CAPACITY,
        audience: crate::harness::event::Audience::Operator,
        ..Default::default()
    });
    if let Some(dir) = dir {
        stream
            .record(dir, events::TEST_SOURCE.to_string())
            .await
            .expect("open the log");
    }
    (stream.build(), subscription)
}

/// The source of the next submission `events` publishes as it starts to run.
pub(super) async fn next_submission(events: &mut Subscription) -> String {
    loop {
        match events.recv().await.expect("the session is running") {
            Received::Event(event) => {
                if let Payload::ExecSubmitted { source, .. } = &event.payload {
                    return source.clone();
                }
            }
            Received::Missed(missed) => panic!("missed {missed} events"),
        }
    }
}

/// The sources of every submission `events` has published so far.
fn submissions(events: &mut Subscription) -> Vec<String> {
    let mut sources = Vec::new();
    while let Ok(received) = events.try_recv() {
        if let Received::Event(event) = received
            && let Payload::ExecSubmitted { source, .. } = &event.payload
        {
            sources.push(source.clone());
        }
    }
    sources
}

/// Stop `agent`'s session, its log holding everything it was given.
pub(super) async fn shut_down(agent: Session) -> ShutdownReport {
    let report = within(agent.shutdown(DEFAULT_DRAIN)).await;
    if let Some(lost) = &report.events.log {
        panic!("{lost}");
    }
    report
}

/// Send `message` on the agent's user channel, as a person typing it does.
pub(super) async fn post(agent: &Session, message: &str) {
    within(agent.user_channel().expect("a primary agent").send(message))
        .await
        .unwrap_or_else(|e| panic!("the message was not delivered: {e}"));
}

/// Send `message`, then run the round it starts, to its end.
pub(super) async fn round_end(agent: &mut Session, message: &str) -> RoundEnd {
    post(agent, message).await;
    match within(agent.round())
        .await
        .unwrap_or_else(|e| panic!("the round failed: {e}"))
    {
        RoundOutcome::Ended(end) => end,
        RoundOutcome::NothingNew => panic!("a message was waiting, so a round ran"),
    }
}

/// [`round_end`], read as the text a round once returned: the reply, and why
/// a limit stopped it after it.
pub(super) async fn round(agent: &mut Session, message: &str) -> String {
    let end = round_end(agent, message).await;
    match &end.stopped {
        None => end.reply,
        Some(reason) if end.reply.trim().is_empty() => format!("(round ended: {reason})"),
        Some(reason) => format!("{}\n(round ended: {reason})", end.reply),
    }
}

/// Send `message`, then run the round it starts until `reached`, and drop it
/// there, as Ctrl-C at the REPL does. `biased` polls `reached` first, so a
/// round that could return in the same poll is dropped all the same.
pub(super) async fn dropped_round(agent: &mut Session, message: &str, reached: impl Future) {
    post(agent, message).await;
    tokio::select! {
        biased;
        _ = within(reached) => {}
        _ = agent.round() => panic!("the round returned before it could be dropped"),
    }
}

/// Send `message`, then drop the round it starts once its second call's
/// source goes to run -- by when the first call has returned. `events` is the
/// session's.
async fn dropped_inside_the_second(agent: &mut Session, events: &mut Subscription, message: &str) {
    // Only this round's count: those of rounds before it were shown already.
    submissions(events);
    let inside_the_second = async {
        next_submission(events).await;
        next_submission(events).await;
    };
    dropped_round(agent, message, inside_the_second).await;
}

/// The text of a message's `content`, or the system prompt, whether rig sent
/// it as one string or as blocks. Blocks without text are skipped.
pub(super) fn text_of(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect(),
        other => panic!("no text: {other}"),
    }
}

/// The system prompt `request` carried.
pub(super) fn system_prompt(request: &RecordedRequest) -> String {
    text_of(&request.body["system"])
}

/// The messages `request` carried, as the provider received them.
pub(super) fn messages(request: &RecordedRequest) -> Vec<serde_json::Value> {
    mock_http::conversation_of(&request.body)
}

/// The text of the `tool_result` for `id` in `request`, as the model reads it.
pub(super) fn tool_result(request: &RecordedRequest, id: &str) -> String {
    let messages = messages(request);
    // OpenAI's wire carries each result as a `tool` message of its own.
    if let Some(message) = messages
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
    {
        return match &message["content"] {
            serde_json::Value::String(text) => text.clone(),
            parts => parts
                .as_array()
                .expect("a tool message's content")
                .iter()
                .map(|part| part["text"].as_str().expect("a text part"))
                .collect(),
        };
    }
    let block = messages
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .find(|block| block["type"] == "tool_result" && block["tool_use_id"] == id)
        .unwrap_or_else(|| panic!("no tool_result for {id} in {:#}", request.body));
    block["content"]
        .as_array()
        .expect("tool_result content blocks")
        .iter()
        .map(|part| part["text"].as_str().expect("a text block"))
        .collect()
}

// ---------------------------------------------------------------------------- rounds on the wire

/// The whole thesis in one exchange: the model's only tool carries source, the
/// source runs in the interpreter, and what it printed is what the model reads
/// next. The second round reads a name the first bound, and its request
/// carries the first round's exchange.
#[tokio::test]
async fn submitted_source_runs_and_its_output_reaches_the_model() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_ROUND_TRIP",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit("toolu_1", "x = 6 * 7\nprint(f'x is {x}')"),
            text_reply("It is 42."),
            submit("toolu_2", "x + 1"),
            text_reply("And 43."),
        ],
    )
    .await;

    assert_eq!(round(&mut agent, "what is six sevens?").await, "It is 42.");
    assert_eq!(round(&mut agent, "and one more?").await, "And 43.");

    let recorded = mock_http::drain(&mut requests);
    assert_eq!(
        recorded.len(),
        4,
        "two model calls per round: {recorded:#?}"
    );

    let first = &recorded[0];
    assert_eq!(first.path, "/v1/messages");
    let tools = first.body["tools"].as_array().expect("a tools array");
    assert_eq!(tools.len(), 1, "the model has one tool: {tools:#?}");
    assert_eq!(tools[0]["name"], tool::NAME);
    assert_eq!(tools[0]["input_schema"]["required"], json!(["source"]));

    assert_eq!(tool_result(&recorded[1], "toolu_1"), "x is 42\n");

    // The second round opens on the first one's four messages plus its prompt.
    let second_round = messages(&recorded[2]);
    assert_eq!(second_round.len(), 5, "{second_round:#?}");
    assert_eq!(
        tool_result(&recorded[3], "toolu_2"),
        "43\n",
        "the name the first round bound is still bound"
    );
}

/// `tool-result-max` bounds what reaches the model, and a result past it
/// arrives cut, with the marker saying so, rather than whole.
#[tokio::test]
async fn a_result_past_the_ceiling_reaches_the_model_truncated_with_the_marker() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_TRUNCATION",
        MODEL,
        "max-tokens = 4096\ntool-result-max = 1024",
        vec![submit("toolu_big", "print('a' * 5000)"), text_reply("done")],
    )
    .await;

    round(&mut agent, "print a lot").await;

    let recorded = mock_http::drain(&mut requests);
    let result = tool_result(&recorded[1], "toolu_big");
    assert!(
        result.len() <= 1024,
        "{} bytes reached the model",
        result.len()
    );
    assert!(result.starts_with("aaaa"), "{result}");
    assert!(
        result.contains("[outrig: tool result truncated]")
            && result.contains("original size: 5001 bytes"),
        "{result}"
    );
}

/// A raise whose output alone fills the bound still reaches the model as a
/// raise: the status leads the result, and it is the output that is cut.
#[tokio::test]
async fn a_raise_past_the_ceiling_still_reaches_the_model_as_a_raise() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_TRUNCATED_RAISE",
        MODEL,
        "max-tokens = 4096\ntool-result-max = 1024",
        vec![
            submit(
                "toolu_raise",
                "print('x' * 4096)\nraise RuntimeError('failed')",
            ),
            text_reply("done"),
        ],
    )
    .await;

    round(&mut agent, "fail loudly").await;

    let recorded = mock_http::drain(&mut requests);
    let result = tool_result(&recorded[1], "toolu_raise");
    assert!(result.len() <= 1024, "{} bytes", result.len());
    assert!(
        result.starts_with("[this code raised RuntimeError: failed]\n"),
        "{result}"
    );
    assert!(
        result.contains("[outrig: tool result truncated]"),
        "{result}"
    );
}

/// A failing `TaskGroup` raises an exception group, whose traceback ends in
/// the border of a box: the status names the group. A traceback the interpreter
/// cuts cannot say what was raised -- the group may be only the cause of an
/// exception the cut took -- so the status names no group then.
#[tokio::test]
async fn a_groups_status_names_it_unless_the_traceback_was_cut() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_GROUP_RAISE",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit(
                "toolu_group",
                "async def fails():\n    raise ValueError('boom')\n\
                 async with asyncio.TaskGroup() as tg:\n    tg.create_task(fails())",
            ),
            submit(
                "toolu_cut",
                "async def fails():\n    raise ValueError('x' * 20000)\n\
                 try:\n    async with asyncio.TaskGroup() as tg:\n        tg.create_task(fails())\n\
                 except ExceptionGroup as earlier:\n    raise RuntimeError('final') from earlier",
            ),
            text_reply("done"),
        ],
    )
    .await;

    round(&mut agent, "fail in a group").await;

    let recorded = mock_http::drain(&mut requests);
    let group = tool_result(&recorded[1], "toolu_group");
    assert!(
        group.starts_with(
            "[this code raised ExceptionGroup: unhandled errors in a TaskGroup \
             (1 sub-exception)]\n"
        ),
        "{group}"
    );
    let cut = tool_result(&recorded[2], "toolu_cut");
    assert!(
        cut.starts_with("[this code raised [traceback truncated at "),
        "{:?}",
        cut.lines().next()
    );
}

/// A model call that fails after the round ran Python keeps what it ran. The
/// interpreter still holds what it did, so a conversation that forgot it
/// would invite running it again; the error says to continue instead.
#[tokio::test]
async fn a_failed_model_call_keeps_the_python_the_round_ran() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_FAILED_AFTER_WORK",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit("toolu_ran", "x = 41\nprint('ran')"),
            failure(500),
            text_reply("carried on"),
        ],
    )
    .await;

    post(&agent, "set x").await;
    let err = within(agent.round())
        .await
        .expect_err("the second model call failed");
    let err = err.to_string();
    assert!(
        err.contains("failed after the agent ran Python")
            && err.contains("What ran is kept in the conversation")
            && err.contains(SEND_TO_CONTINUE)
            && err.contains("not a copy of an earlier one"),
        "{err}"
    );
    assert_eq!(round(&mut agent, "continue").await, "carried on");

    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 3, "{recorded:#?}");
    assert_eq!(
        tool_result(&recorded[2], "toolu_ran"),
        "ran\n",
        "the next round's request carries the execution the failed round ran"
    );
}

/// A model call that fails before anything ran leaves the conversation as it
/// was, so resending the prompt is safe and does not repeat it.
#[tokio::test]
async fn a_failed_first_model_call_leaves_the_conversation_alone() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_FAILED_FIRST",
        MODEL,
        "max-tokens = 4096",
        vec![failure(500), text_reply("ok")],
    )
    .await;

    post(&agent, "hello").await;
    let err = within(agent.round())
        .await
        .expect_err("the model call failed")
        .to_string();
    assert!(
        err.starts_with("a model call failed: ")
            && err.contains("Nothing ran and the agent has not read your messages")
            && err.contains("still queued")
            && err.contains(SEND_ANY),
        "{err}"
    );
    assert!(!err.contains("ran Python"), "nothing ran: {err}");
    assert_eq!(round(&mut agent, "hello").await, "ok");

    let recorded = mock_http::drain(&mut requests);
    let sent = messages(&recorded[1]);
    assert_eq!(sent.len(), 1, "{sent:#?}");
}

/// A round that ends on a refused connection says what refused it, not only
/// that sending the request failed: a refused connect, a failed lookup, and a
/// TLS mismatch all read as the latter, and are the cause a fix starts from.
/// The model is alone, so its error reaches the round as it stands.
#[tokio::test]
async fn a_round_that_ends_on_a_refused_connection_names_the_cause() {
    let var = "OUTRIG_TEST_AGENT_REFUSED_CONNECTION";
    // Nothing listens there, so every connection is refused.
    let cfg = config_in(
        Style::Messages,
        std::net::SocketAddr::from(([127, 0, 0, 1], mock_http::REFUSED_PORT)),
        var,
        MODEL,
        "",
        "max-tokens = 4096",
    );
    let mut agent = agent_of(&cfg, var, Events::off()).await;

    post(&agent, "hello").await;
    let (err, ran) = failed_round(
        within(agent.round())
            .await
            .expect_err("nothing answers on the discard port"),
    );

    let cause = mock_http::refused_cause().await;
    assert!(
        err.starts_with("a model call failed: connection error: ") && err.contains(&cause),
        "{err}"
    );
    assert!(says_to_send(&err), "a refused connect may clear: {err}");
    assert!(!ran, "no Python ran: {err}");
    shut_down(agent).await;
}

/// rig reads a tool's output as JSON when it can, and an object carrying
/// `response` reaches the model as that field alone. What a program printed is
/// not a message to rig, so it arrives whole.
#[tokio::test]
async fn printed_json_reaches_the_model_whole() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_JSON",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit("toolu_json", r#"print('{"response": 1, "keep": 2}')"#),
            text_reply("done"),
        ],
    )
    .await;

    round(&mut agent, "print some json").await;

    let recorded = mock_http::drain(&mut requests);
    assert_eq!(
        tool_result(&recorded[1], "toolu_json"),
        "{\"response\": 1, \"keep\": 2}\n"
    );
}

/// Code that raises is a result the model reads, not a tool failure.
#[tokio::test]
async fn a_raise_reaches_the_model_as_its_traceback() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_RAISE",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit("toolu_raise", "print('before')\n1 / 0"),
            text_reply("oops"),
        ],
    )
    .await;

    round(&mut agent, "divide").await;

    let recorded = mock_http::drain(&mut requests);
    let result = tool_result(&recorded[1], "toolu_raise");
    assert!(
        result.starts_with("[this code raised ZeroDivisionError: division by zero]\nbefore\n"),
        "{result}"
    );
    assert!(result.contains("Traceback"), "{result}");
    assert!(!result.contains("ToolCallError"), "{result}");
}

/// The tool-call cap ends the round rather than the session, names itself, and
/// keeps what the round managed for the next prompt to carry on from.
#[tokio::test]
async fn the_tool_call_cap_ends_the_round_and_keeps_it() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_CAP",
        MODEL,
        "max-tokens = 4096\ntool-call-max = 1",
        vec![
            submit("toolu_a", "a = 1"),
            submit("toolu_b", "b = 2"),
            text_reply("carried on"),
        ],
    )
    .await;

    assert_eq!(
        round(&mut agent, "go").await,
        "(round ended: tool-call iteration max (1) reached)"
    );
    assert_eq!(round(&mut agent, "continue").await, "carried on");

    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 3, "{recorded:#?}");
    assert_eq!(tool_result(&recorded[1], "toolu_a"), "(no output)");
    assert!(
        tool_result(&recorded[2], "toolu_b").contains("tool call not executed"),
        "the call past the cap was skipped, and the next round's request says so"
    );
}

/// A round whose future is dropped after it ran Python -- which is what Ctrl-C
/// at the REPL does to it -- keeps what it ran, as a failed model call does.
/// The next round's request carries the execution, so the model is not invited
/// to run it again.
#[tokio::test]
async fn a_round_dropped_after_it_ran_python_keeps_what_it_ran() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_DROPPED",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit("toolu_ran", "x = 41\nprint('ran')"),
            text_reply("never read"),
            text_reply("carried on"),
        ],
    )
    .await;

    // Dropped once its second model call is on the wire: the Python has run
    // and its result was sent, but the round never returns. `biased` polls
    // the recorder first, and the mock records a request before it answers.
    let second_call = async {
        requests.recv().await.expect("the first model call");
        requests.recv().await.expect("the second model call");
    };
    dropped_round(&mut agent, "set x", second_call).await;
    assert_eq!(
        agent.primary().history.len(),
        1,
        "what the round ran is kept as it is dropped, not a round later"
    );

    assert_eq!(round(&mut agent, "continue").await, "carried on");
    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 1, "{recorded:#?}");
    assert_eq!(
        tool_result(&recorded[0], "toolu_ran"),
        "ran\n",
        "the next round's request carries the execution the dropped round ran"
    );
}

/// A turn asking for several calls runs them one at a time. Dropped while the
/// second runs, the round keeps the first's source and result: its effects
/// stand, and its outcome was already handed to the round, so no late result
/// would bring it back. Every other call in the turn is answered too, since a
/// provider refuses a call without its result -- the one in flight with a note
/// that it had not returned, the one after with a note that it never started.
#[tokio::test]
async fn a_round_dropped_mid_batch_keeps_the_calls_that_returned() {
    let batch = Style::Messages.batch(&[
        ("toolu_a", "x = 41\nprint('a ran')"),
        ("toolu_b", "import time\ntime.sleep(30)"),
        ("toolu_c", "print('c ran')"),
    ]);
    let (events, mut submitted) = watched(None).await;
    let (mut agent, mut requests) = agent_with(
        events,
        Style::Messages,
        "OUTRIG_TEST_AGENT_DROPPED_BATCH",
        MODEL,
        "",
        "max-tokens = 4096",
        vec![batch, text_reply("carried on")],
    )
    .await;
    dropped_inside_the_second(&mut agent, &mut submitted, "run three").await;

    assert_eq!(round(&mut agent, "continue").await, "carried on");
    let recorded = mock_http::drain(&mut requests);
    let next = recorded.last().expect("the next round's request");
    assert_eq!(tool_result(next, "toolu_a"), "a ran\n");
    assert!(
        tool_result(next, "toolu_b").contains("had not returned when the round ended"),
        "{}",
        tool_result(next, "toolu_b")
    );
    assert!(
        tool_result(next, "toolu_c").contains("not run"),
        "{}",
        tool_result(next, "toolu_c")
    );
}

/// A submission the interpreter refuses, because code a dropped round left
/// running still holds its slot, is not published as running: it never ran.
#[tokio::test]
async fn a_refused_submission_is_not_published_as_running() {
    let (events, mut submitted) = watched(None).await;
    let (mut agent, _requests) = agent_with(
        events,
        Style::Messages,
        "OUTRIG_TEST_AGENT_OBSERVER_REFUSED",
        MODEL,
        "",
        "max-tokens = 4096",
        vec![
            submit("toolu_slow", "import time\ntime.sleep(30)"),
            submit("toolu_next", "print('next')"),
            text_reply("refused"),
        ],
    )
    .await;

    let mut seen = Vec::new();
    dropped_round(&mut agent, "sleep", async {
        seen.push(next_submission(&mut submitted).await);
    })
    .await;
    assert_eq!(round(&mut agent, "go on").await, "refused");

    seen.extend(submissions(&mut submitted));
    assert_eq!(seen, ["import time\ntime.sleep(30)"]);
}

/// Each submission's source is published as it goes to run, and not a call
/// the cap refuses, since that one does not run.
#[tokio::test]
async fn each_source_that_runs_is_published() {
    let (events, mut submitted) = watched(None).await;
    let (mut agent, _requests) = agent_with(
        events,
        Style::Messages,
        "OUTRIG_TEST_AGENT_OBSERVER",
        MODEL,
        "",
        "max-tokens = 4096\ntool-call-max = 2",
        vec![
            submit("toolu_a", "x = 1"),
            submit("toolu_b", "print(x)"),
            submit("toolu_c", "print('past the cap')"),
        ],
    )
    .await;

    round(&mut agent, "go").await;

    assert_eq!(submissions(&mut submitted), ["x = 1", "print(x)"]);
}

/// The model is oriented before the agent's own preamble, and an agentless
/// session, which has no preamble of its own, is oriented all the same.
#[tokio::test]
async fn the_system_prompt_is_the_orientation_then_the_configured_preamble() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_ORIENTATION",
        MODEL,
        "max-tokens = 4096",
        vec![text_reply("hi")],
    )
    .await;
    round(&mut agent, "hello").await;
    let recorded = mock_http::drain(&mut requests);
    let system = system_prompt(&recorded[0]);
    assert!(
        system.starts_with("You act on this project by writing Python.")
            && system.contains("`runtime.channels[\"user\"].pending()` counts them")
            && system.contains("With none waiting it does not return until the user sends one")
            && system.contains(
                "To wait for the user, stop writing -- reply without calling `submit_python`",
            )
            && system.contains("`runtime.wait` is `asyncio.wait`")
            && system.contains("`runtime.MessageAvailable`, which `except Exception` does not")
            && system.contains("Wait with it, with a `timeout=`, for anything that may not return")
            && system.contains("`pip install` adds pure-Python packages, which import at once")
            && system.contains("Nothing compiled loads here")
            && system.contains("`help(runtime)` describes what OutRig gives you.")
            && system.ends_with("\n\nYou write Python."),
        "{system}"
    );
    // Run on the host, the interpreter has no workspace to name.
    assert!(!system.contains("working directory"), "{system}");
    // Long work is a task waited on with a timeout: a bare `await` is ended
    // by nothing but Ctrl-C, so a hung subprocess awaited that way holds the
    // session with the user's messages unread.
    let description = recorded[0].body["tools"][0]["description"]
        .as_str()
        .expect("a tool description");
    assert!(
        description.contains("asyncio.create_task(asyncio.to_thread(...), name=\"tests\")")
            && description.contains("`await runtime.wait({t}, timeout=...)`")
            && !description.contains("`await asyncio.to_thread(")
            && description.contains("only the user's Ctrl-C ends a bare `await`"),
        "{description}"
    );

    let (addr, mut requests) = mock_http::start(vec![text_reply("hi")]).await;
    let var = "OUTRIG_TEST_AGENT_ORIENTATION_AGENTLESS";
    let cfg = config(addr, var, MODEL, "max-tokens = 4096");
    let mut agentless = host_session(&cfg, None, None, Events::off())
        .secrets(keyed(var))
        .start_on_host()
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    round(&mut agentless, "hello").await;
    let system = system_prompt(&mock_http::drain(&mut requests)[0]);
    assert!(
        system.starts_with("You act on this project by writing Python.")
            && !system.contains("You write Python."),
        "{system}"
    );
}

/// An instance must end its preparation round before an owner waiting at ready() can send.
#[test]
fn an_instances_opening_explains_how_to_become_ready() {
    let opening = super::orientation::orienting(false, "");
    for instruction in [
        "this round is for getting ready",
        "Requests are taken in the rounds after this one, unless one is already queued",
        "reply without calling `submit_python`",
        "Your owner may send nothing until this round ends",
        "the next round begins when a request is waiting",
    ] {
        assert!(opening.contains(instruction), "{opening}");
    }
}

/// Receiving is channel-local; a request child rests between requests, not
/// inside a receive on the channel it last answered (#856).
#[test]
fn request_briefs_explain_how_to_wait_for_the_next_request() {
    use super::orientation::{ChannelText, ChildBrief, View, child_preamble};

    let channels: Vec<_> = ["A", "B"]
        .into_iter()
        .map(|name| ChannelText {
            name: name.into(),
            doc: None,
            request_type: "str".into(),
            reply_type: "str".into(),
            request: r#"{"type":"string"}"#.into(),
            reply: r#"{"type":"string"}"#.into(),
        })
        .collect();
    for brief in [
        ChildBrief::Request(&channels),
        ChildBrief::Instance {
            channels: &channels,
            own: None,
            sections: &[],
            root: false,
            skills: &[],
        },
        ChildBrief::Instance {
            channels: &channels,
            own: None,
            sections: &[],
            root: true,
            skills: &[],
        },
    ] {
        let text = child_preamble(
            None,
            View::Session {
                bindings: &[],
                services: &[],
            },
            Window::DEFAULT,
            "Answer requests.",
            &[],
            &brief,
            &[],
        );
        for instruction in [
            "`receive()` takes the next request on that channel only",
            "With none queued there, it does not return until one arrives there",
            "a request on another channel does not end it",
            "the `submit_python` call that awaits it does not finish until then",
            "To wait for the next request, stop writing -- reply without calling `submit_python`",
            "a new round begins when a request is waiting, its opening line naming the channel",
            "Use `receive()` for a request the round has said is waiting",
            "For work you started, ending your round is not waiting",
            "nothing opens a round when a task you started finishes",
            "wait for that inside the round, with `runtime.wait`",
        ] {
            assert!(
                text.contains(instruction),
                "missing {instruction:?}: {text}"
            );
        }
        assert!(
            !text.contains("Ending your round is not waiting:"),
            "{text}"
        );
    }
}

/// Children have no user to interrupt a stuck await (#856).
#[tokio::test]
async fn a_childs_tool_description_names_its_owner_not_ctrl_c() {
    let interpreter = start_on_host().await;
    let tool = SubmitPython::new(
        interpreter.clone(),
        1024,
        Announcer::new(interpreter),
        None,
        Default::default(),
    );
    let description = tool.description();
    assert!(!description.contains("Ctrl-C"), "{description}");
    for instruction in [
        "only your owner's release or the session's close ends a bare `await`",
        "asyncio.create_task(asyncio.to_thread(...), name=\"tests\")",
        "`await runtime.wait({t}, timeout=...)`",
    ] {
        assert!(description.contains(instruction), "{description}");
    }
}

/// A `coding` agent over a host-run interpreter whose workspace is
/// `workspace`, recording to `events`, and the requests its mock model
/// receives. `agent_keys` is config the agent has beside its `max-tokens`.
async fn agent_in_workspace(
    var: &str,
    agent_keys: &str,
    workspace: &std::path::Path,
    events: Events,
) -> (
    Session,
    tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
) {
    let (addr, requests) = mock_http::start(vec![text_reply("hi")]).await;
    let keys = format!("max-tokens = 4096\n{agent_keys}");
    let cfg = config_in(Style::Messages, addr, var, MODEL, "", &keys);
    let session = host_session(&cfg, Some("coding"), None, events)
        .host_workspace(workspace)
        .secrets(keyed(var))
        .start_on_host()
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    (session, requests)
}

/// The repository's instructions end the system prompt, after the agent's own
/// preamble, and the event that records the prompt carries them.
#[tokio::test]
async fn the_system_prompt_ends_with_the_instructions_the_workspace_holds() {
    let workspace = tempfile::tempdir().expect("a workspace");
    let file = workspace.path().join(".agents/AGENTS.md");
    std::fs::create_dir_all(file.parent().expect("a parent")).expect("its directory");
    std::fs::write(&file, "Run the tests before you finish.\n").expect("the file");
    let logs = tempfile::tempdir().expect("a log directory");
    let (events, _subscription) = watched(Some(logs.path())).await;

    let (mut agent, mut requests) = agent_in_workspace(
        "OUTRIG_TEST_AGENT_REPO_INSTRUCTIONS",
        "",
        workspace.path(),
        events,
    )
    .await;
    round(&mut agent, "hello").await;
    let system = system_prompt(&mock_http::drain(&mut requests)[0]);
    let section = format!(
        "The project's instructions for agents, from `{}`:\n\nRun the tests before you finish.",
        file.display()
    );
    assert!(
        system.ends_with(&format!("\n\nYou write Python.\n\n{section}")),
        "{system}"
    );

    shut_down(agent).await;
    let records = events::recorded(logs.path());
    assert_eq!(
        events::of_kind(&records, "model.instructions")[0]["preamble"],
        system.as_str()
    );
}

/// A workspace that holds no instructions, or an agent told to leave them out,
/// is sent the prompt it always was: the preamble last.
#[tokio::test]
async fn without_instructions_the_system_prompt_ends_with_the_preamble() {
    for (var, agent_keys, file) in [
        ("OUTRIG_TEST_AGENT_REPO_INSTRUCTIONS_NONE_THERE", "", None),
        (
            "OUTRIG_TEST_AGENT_REPO_INSTRUCTIONS_OFF",
            "repo-instructions = \"none\"",
            Some("Run the tests."),
        ),
    ] {
        let workspace = tempfile::tempdir().expect("a workspace");
        if let Some(text) = file {
            std::fs::write(workspace.path().join("AGENTS.md"), text).expect("the file");
        }
        let (mut agent, mut requests) =
            agent_in_workspace(var, agent_keys, workspace.path(), Events::off()).await;
        round(&mut agent, "hello").await;
        let system = system_prompt(&mock_http::drain(&mut requests)[0]);
        assert!(system.ends_with("\n\nYou write Python."), "{system}");
        assert!(!system.contains("instructions for agents"), "{system}");
        assert!(!system.contains("Run the tests."), "{system}");
    }
}

#[test]
fn the_orientation_names_each_binding_and_says_a_call_blocks_the_loop() {
    use crate::harness::bindings::Brief;
    let brief = |name: &str, description: &str, serialize| Brief {
        name: name.to_string(),
        description: description.to_string(),
        type_name: "m.T".to_string(),
        serialize,
    };
    let text = super::orientation::preamble(
        None,
        Holdings {
            bindings: &[
                brief("repo", "The project's Git repository.", true),
                brief("tasks", "The task tracker.", false),
            ],
            services: &[],
            skills: &[],
            catalog: None,
            channels: &[],
        },
        Some("You write Python."),
        None,
        Window::DEFAULT,
    );
    assert!(
        text.contains("\n- `repo`: The project's Git repository. Runs one call at a time.\n"),
        "{text}"
    );
    assert!(text.contains("\n- `tasks`: The task tracker.\n"), "{text}");
    for rule in [
        "use each as its library documents",
        "Importing the same library here gives a local copy that knows nothing of them",
        "`help()` on that copy's classes describes the library without asking the host",
        "it blocks your event loop until the host answers: no message arrives and no timer \
         fires meanwhile",
        "`await asyncio.to_thread(lambda: repo.f(x))` runs the whole expression on a worker",
    ] {
        assert!(text.contains(rule), "{rule}: {text}");
    }
    // Nothing of the awaited facade, withdrawn on 2026-10-14, is taught.
    for gone in ["await repo.", "async for", "_set(", "_delete("] {
        assert!(!text.contains(gone), "{gone}: {text}");
    }
    assert!(text.ends_with("\n\nYou write Python."), "{text}");

    let without = super::orientation::preamble(None, NOTHING_HELD, None, None, Window::DEFAULT);
    assert!(!without.contains("on the host"), "{without}");
}

#[test]
fn the_orientation_names_the_workspace_when_there_is_one() {
    let text = super::orientation::preamble(
        Some(std::path::Path::new("/workspace")),
        NOTHING_HELD,
        None,
        None,
        Window::DEFAULT,
    );
    assert!(
        text.contains(
            "Your working directory is /workspace, which holds the project's files; its Python \
             modules import too."
        ),
        "{text}"
    );
}

/// This repository's root, whose `.agents/skills` holds its own skills.
fn repo_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The description `SKILL.md`'s frontmatter gives on one line of its own.
fn description_of(skill_md: &std::path::Path) -> String {
    let text = std::fs::read_to_string(skill_md).expect("a SKILL.md");
    text.lines()
        .find_map(|line| line.strip_prefix("description: "))
        .expect("a description")
        .to_string()
}

/// The primary is told each skill the session serves, by name and description, and the package
/// of one with code -- this repository's own among them, through a project source -- and finding
/// them ran none of their code.
#[tokio::test]
async fn the_primary_is_told_the_skills_and_listing_them_ran_none() {
    let skills = tempfile::tempdir().expect("a skills directory");
    let sentinel = skills.path().join("ran");
    let review = skills.path().join("review");
    std::fs::create_dir(&review).expect("a skill");
    std::fs::write(
        review.join("SKILL.md"),
        "---\nname: review\ndescription: Reviews a\n  change.\n---\nSteps.\n",
    )
    .expect("its instructions");
    std::fs::write(
        review.join("skill.py"),
        format!("open({:?}, 'w').close()\n", sentinel.to_string_lossy()),
    )
    .expect("its code");
    let (addr, mut requests) = mock_http::start(vec![text_reply("hi")]).await;
    let var = "OUTRIG_TEST_AGENT_SKILLS";
    let cfg = config(addr, var, MODEL, "max-tokens = 4096");
    let mut agent = host_session(&cfg, Some("coding"), None, Events::off())
        .secrets(keyed(var))
        .skill_source("temporary", DirectorySource::new(skills.path()))
        .skill_source(
            "project",
            DirectorySource::within(repo_root(), ".agents/skills"),
        )
        .start_on_host()
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    round(&mut agent, "hello").await;
    let system = system_prompt(&mock_http::drain(&mut requests)[0]);
    assert!(
        system.contains("\n- `review` (`outrig_skills.review`): Reviews a change.\n"),
        "{system}"
    );
    for skill in ["groom-plan", "next-task"] {
        let skill_md = repo_root()
            .join(".agents/skills")
            .join(skill)
            .join("SKILL.md");
        let line = format!("\n- `{skill}`: {}", description_of(&skill_md));
        assert!(system.contains(&line), "{line}: {system}");
    }
    assert!(
        system.contains("`outrig.skills.read(name)` returns them"),
        "{system}"
    );
    // What a message naming a skill asks.
    for said in [
        "whose delivery names a skill, as `d.skill`",
        "`await outrig.skills.invoke(d.skill, (d.body.split(maxsplit=1) + [\"\"])[1])`",
        "`outrig.skills.SkillNeedsClarification`",
        "`params=outrig.skills.params(d.skill)(...)`",
        "the message is its instructions followed by what the user typed",
    ] {
        assert!(system.contains(said), "{said}: {system}");
    }
    assert!(!sentinel.exists(), "listing a skill ran its code");
}

#[test]
fn the_orientation_lists_skills_within_its_bounds_and_counts_the_rest() {
    let brief = |name: String, description: String| SkillBrief {
        name,
        description,
        package: None,
    };
    let told = |skills: &[SkillBrief]| {
        super::orientation::preamble(
            None,
            Holdings {
                bindings: &[],
                services: &[],
                skills,
                catalog: None,
                channels: &[],
            },
            None,
            None,
            Window::DEFAULT,
        )
    };
    let many: Vec<SkillBrief> = (0..60)
        .map(|i| brief(format!("s{i}"), "d".into()))
        .collect();
    let text = told(&many);
    assert!(
        text.contains("\n- `s49`: d") && !text.contains("`s50`"),
        "{text}"
    );
    assert!(
        text.contains("10 more are not listed here; `outrig.skills.catalog()` has every one."),
        "{text}"
    );
    let text = told(&many[..51]);
    assert!(text.contains("1 more is not listed here"), "{text}");
    let text = told(&many[..50]);
    assert!(!text.contains("not listed here"), "{text}");

    let long: Vec<SkillBrief> = (0..20)
        .map(|i| brief(format!("l{i}"), "x".repeat(1024)))
        .collect();
    let text = told(&long);
    let listed = text.matches("\n- `l").count();
    assert!((1..20).contains(&listed), "{listed}");
    assert!(
        text.contains(&format!("{} more are not listed", 20 - listed)),
        "{text}"
    );

    assert!(!told(&[]).contains("outrig.skills"));
}

/// What a startup line reports: the model row the agent runs against, never
/// an alias, and the version the interpreter itself reported.
#[tokio::test]
async fn the_agent_names_its_model_and_its_python() {
    let (agent, _requests) = agent_over(
        "OUTRIG_TEST_AGENT_NAMES",
        MODEL,
        "max-tokens = 4096",
        vec![text_reply("unused")],
    )
    .await;
    assert_eq!(agent.model(), Some("sonnet"));
    assert_eq!(
        agent.python_version(),
        start_on_host().await.version(),
        "the version the interpreter greeted with"
    );
}

// ---------------------------------------------------------------------------- the user channel

/// The text of the last user message `request` carried.
fn last_user_text(request: &RecordedRequest) -> String {
    let messages = messages(request);
    let message = messages
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .unwrap_or_else(|| panic!("no user message in {:#}", request.body));
    text_of(&message["content"])
}

/// Every recorded request, as the text on the wire.
fn wire(recorded: &[RecordedRequest]) -> String {
    recorded
        .iter()
        .map(|request| request.body.to_string())
        .collect()
}

/// A message is announced by channel and count, and `pending()` answers with
/// a count: the model learns one is waiting, and nothing it is sent carries
/// what the message says. Asserted on every request the model received.
#[tokio::test]
async fn pending_reports_a_count_without_the_body_reaching_the_model() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_PENDING",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit("toolu_count", "runtime.channels['user'].pending()"),
            text_reply("one is waiting"),
        ],
    )
    .await;

    assert_eq!(
        round(&mut agent, "the secret is xyzzy").await,
        "one is waiting"
    );

    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 2, "{recorded:#?}");
    assert_eq!(
        last_user_text(&recorded[0]),
        "[outrig] 1 message is waiting on runtime.channels[\"user\"]."
    );
    assert_eq!(tool_result(&recorded[1], "toolu_count"), "1\n");
    assert!(
        !wire(&recorded).contains("xyzzy"),
        "the body reached the model: {recorded:#?}"
    );
}

/// Receiving takes a message; being told of it does not. A message the model
/// declines to read stays queued, and the next round counts it with the new
/// one. Reading both leaves nothing, and with nothing new there is no round.
#[tokio::test]
async fn receiving_consumes_and_an_announcement_does_not() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_CONSUME",
        MODEL,
        "max-tokens = 4096",
        vec![
            text_reply("not now"),
            submit(
                "toolu_read",
                "ch = runtime.channels['user']\na = await ch.receive()\nb = await ch.receive()\n\
                 print(a.body, b.body, a.sender, ch.pending())",
            ),
            text_reply("read both"),
        ],
    )
    .await;

    assert_eq!(round(&mut agent, "first").await, "not now");
    assert!(
        matches!(
            within(agent.round()).await.expect("no model call to fail"),
            RoundOutcome::NothingNew
        ),
        "nothing new arrived, so no round runs"
    );
    assert_eq!(round(&mut agent, "second").await, "read both");
    assert!(matches!(
        within(agent.round()).await.expect("no model call to fail"),
        RoundOutcome::NothingNew
    ));

    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 3, "{recorded:#?}");
    assert_eq!(
        last_user_text(&recorded[1]),
        "[outrig] 2 messages are waiting on runtime.channels[\"user\"]."
    );
    assert_eq!(
        tool_result(&recorded[2], "toolu_read"),
        "first second user 0\n"
    );
}

/// Messages reach the agent's code in the order they were sent, and what it
/// sends back reaches the user in the order it sent it. Each send is counted
/// with those already waiting.
#[tokio::test]
async fn messages_and_replies_keep_their_order() {
    let (mut agent, _requests) = agent_over(
        "OUTRIG_TEST_AGENT_ORDER",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit(
                "toolu_echo",
                "ch = runtime.channels['user']\nfor _ in range(3):\n    \
                 await ch.send((await ch.receive()).body.upper())",
            ),
            text_reply("echoed"),
        ],
    )
    .await;
    let user = agent.user_channel().expect("a primary agent");
    for (n, text) in ["one", "two", "three"].into_iter().enumerate() {
        let waiting = within(user.send(text)).await.expect("delivered");
        assert_eq!(waiting, n + 1);
    }

    let reply = within(agent.round()).await.expect("the round ran");
    assert!(
        matches!(&reply, RoundOutcome::Ended(end) if end.reply == "echoed"),
        "{reply:?}"
    );
    for want in ["ONE", "TWO", "THREE"] {
        assert_eq!(within(user.receive()).await.as_deref(), Some(want));
    }
}

/// A task the round's code leaves running can still reach the user once the
/// round is over: a send is the one way code running after the model stopped
/// writing has.
#[tokio::test]
async fn a_send_from_a_background_task_reaches_the_user_after_the_round() {
    let release = Running::new();
    let (mut agent, _requests) = agent_over(
        "OUTRIG_TEST_AGENT_BACKGROUND_SEND",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit(
                "toolu_later",
                &format!(
                    "import os\nasync def later():\n    \
                     while not os.path.exists({:?}):\n        await asyncio.sleep(0.01)\n    \
                     await runtime.channels['user'].send('done later')\n\
                     task = asyncio.create_task(later())",
                    release.path()
                ),
            ),
            text_reply("started it"),
        ],
    )
    .await;
    let user = agent.user_channel().expect("a primary agent");

    assert_eq!(round(&mut agent, "start it").await, "started it");
    std::fs::write(release.path(), b"").expect("release the task");
    assert_eq!(within(user.receive()).await.as_deref(), Some("done later"));
}

/// Taking what is waiting never waits, even behind a receive another clone
/// has outstanding: messages arriving now are that receive's to take.
#[tokio::test]
async fn taking_what_is_waiting_does_not_wait_behind_a_listener() {
    let (agent, _requests) = agent_over(
        "OUTRIG_TEST_AGENT_SNAPSHOT",
        MODEL,
        "max-tokens = 4096",
        vec![text_reply("unused")],
    )
    .await;
    let user = agent.user_channel().expect("a primary agent");
    let listener = user.clone();
    let listening = listener.receive();
    tokio::pin!(listening);
    assert!(futures_util::poll!(&mut listening).is_pending());

    assert!(user.receive_waiting().is_empty());
}

/// A message sent while the round's code runs is announced at the head of the
/// next result the model reads, by count -- counting the one that opened the
/// round, still unread -- and survives a result cut to the ceiling. The model
/// has then been told, so no round follows for it.
#[tokio::test]
async fn a_message_arriving_mid_round_is_announced_in_the_next_result() {
    let running = Running::new();
    let release = Running::new();
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_MID_ROUND",
        MODEL,
        "max-tokens = 4096\ntool-result-max = 1024",
        vec![
            submit(
                "toolu_wait",
                &running.then(&format!(
                    "import os\nwhile not os.path.exists({:?}):\n    \
                     await asyncio.sleep(0.01)\nprint('a' * 5000)",
                    release.path()
                )),
            ),
            text_reply("told"),
        ],
    )
    .await;
    let user = agent.user_channel().expect("a primary agent");
    let meanwhile = async {
        running.reached().await;
        user.send("the password is xyzzy").await.expect("delivered");
        std::fs::write(release.path(), b"").expect("release the code");
    };
    let (reply, ()) = tokio::join!(round(&mut agent, "go"), within(meanwhile));
    assert_eq!(reply, "told");
    assert!(
        matches!(
            within(agent.round()).await.expect("no model call to fail"),
            RoundOutcome::NothingNew
        ),
        "the model was told in the result"
    );

    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 2, "{recorded:#?}");
    let result = tool_result(&recorded[1], "toolu_wait");
    assert!(
        result.starts_with("[2 messages are waiting on runtime.channels[\"user\"]]\naaa"),
        "{result}"
    );
    assert!(
        result.len() <= 1024 && result.contains("[outrig: tool result truncated]"),
        "{} bytes: {result}",
        result.len()
    );
    assert!(!wire(&recorded).contains("xyzzy"));
}

/// A message sent while the round's code waits in `runtime.wait` ends the
/// wait and not the work: the model reads that a message waits and why its
/// code stopped, the code it runs next reads the message and finds the
/// operation still running, and all of it is one round.
#[tokio::test]
async fn a_message_ends_a_wait_and_the_round_goes_on() {
    let parked = Running::new();
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_REDIRECT",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit(
                "toolu_wait",
                &format!(
                    "await runtime.channels['user'].receive()\n\
                     forever = asyncio.create_task(asyncio.Event().wait(), name='forever')\n\
                     {}\ndone, pending = await runtime.wait({{forever}})",
                    parked.when_parked()
                ),
            ),
            submit(
                "toolu_read",
                "print((await runtime.channels['user'].receive()).body, forever.done())",
            ),
            text_reply("redirected"),
        ],
    )
    .await;
    let user = agent.user_channel().expect("a primary agent");
    let meanwhile = async {
        parked.reached().await;
        user.send("change of plan").await.expect("delivered");
    };
    let (reply, ()) = tokio::join!(round(&mut agent, "wait for it"), within(meanwhile));
    assert_eq!(reply, "redirected");
    assert!(
        matches!(
            within(agent.round()).await.expect("no model call to fail"),
            RoundOutcome::NothingNew
        ),
        "the model was told in the result, so no round follows"
    );

    // The mock repeats its last answer, so only the count would show a
    // second round.
    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 3, "{recorded:#?}");
    let waited = tool_result(&recorded[1], "toolu_wait");
    assert!(
        waited.starts_with(
            "[1 message is waiting on runtime.channels[\"user\"]]\n[this code raised \
             MessageAvailable: input is waiting on runtime.channels[\"user\"]"
        ),
        "{waited}"
    );
    assert_eq!(
        tool_result(&recorded[2], "toolu_read"),
        "change of plan False\n"
    );
}

/// A round whose model call fails before it ran anything leaves the model
/// unaware of what it announced, so the next round announces it again -- with
/// nothing new sent in between.
#[tokio::test]
async fn an_announcement_the_model_never_read_is_made_again() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_ANNOUNCE_AGAIN",
        MODEL,
        "max-tokens = 4096",
        vec![failure(500), text_reply("ok")],
    )
    .await;

    post(&agent, "hello").await;
    within(agent.round())
        .await
        .expect_err("the model call failed");
    let reply = within(agent.round())
        .await
        .expect("the second call answers");
    assert!(
        matches!(&reply, RoundOutcome::Ended(end) if end.reply == "ok"),
        "{reply:?}"
    );

    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 2, "{recorded:#?}");
    assert_eq!(
        last_user_text(&recorded[1]),
        "[outrig] 1 message is waiting on runtime.channels[\"user\"]."
    );
}

/// A call whose code has finished is not lost when its round is dropped while
/// the interpreter is asked what waits -- the one thing a call still awaits
/// after its code reports. Its outcome reaches the model as a late result, as
/// one nobody was waiting for does.
#[tokio::test]
async fn a_round_dropped_while_asking_what_waits_keeps_the_calls_outcome() {
    let asked = Running::new();
    // The interpreter's next question about what waits goes unanswered, once,
    // and marks the moment it arrives.
    let withhold = format!(
        "import __main__\n\
         def withheld(kernel, request_id, message):\n    \
         __main__._ROUTES['pending'] = __main__._pending\n    \
         open({:?}, 'w').close()\n\
         __main__._ROUTES['pending'] = withheld\n\
         print('the outcome')",
        asked.path()
    );
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_DROPPED_ASKING",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit("toolu_withheld", &withhold),
            submit("toolu_next", "1 + 1"),
            text_reply("carried on"),
        ],
    )
    .await;

    dropped_round(&mut agent, "go", asked.reached()).await;
    assert_eq!(round(&mut agent, "continue").await, "carried on");

    let recorded = mock_http::drain(&mut requests);
    let next = tool_result(recorded.last().expect("a request"), "toolu_next");
    assert!(
        next.contains("has since finished: it ran to completion") && next.contains("the outcome"),
        "{next}"
    );
}

// ---------------------------------------------------------------------------- the conversation

/// Where the first message carrying `needle` sits in `request`, if one does.
fn position(request: &RecordedRequest, needle: &str) -> Option<usize> {
    messages(request)
        .iter()
        .position(|message| message.to_string().contains(needle))
}

/// A window of the first round and the one before the round in progress, so
/// a conversation of four rounds already leaves one out.
const NARROW: Window = Window {
    first: 1,
    recent: 1,
};

/// The Python that finds the turn a result mentioning `7f3a` came back in,
/// written so that the source never says what the result did.
const FIND_THE_NEEDLE: &str =
    "[t for t in runtime.history.turns if any('7f3a' in c.result for c in t.calls)]";

/// An agent on the [`NARROW`] window, three rounds into `script`, and what
/// those rounds sent.
async fn three_narrow_rounds(
    var: &str,
    script: Vec<CannedResponse>,
) -> (
    Session,
    tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
    Vec<RecordedRequest>,
) {
    let (mut agent, mut requests) = agent_over(var, MODEL, "max-tokens = 4096", script).await;
    agent.primary().history.set_window(NARROW);
    for message in ["one", "two", "three"] {
        round(&mut agent, message).await;
    }
    let earlier = mock_http::drain(&mut requests);
    (agent, requests, earlier)
}

/// Three rounds' script, the second of which read back a needle: by the
/// fourth, on the narrow window, the second is out of view.
fn needle_rounds(fourth: Vec<CannedResponse>) -> Vec<CannedResponse> {
    let mut script = vec![
        text_reply("first round"),
        submit("toolu_needle", "print('needle-' + '7f3a')"),
        text_reply("second round"),
        text_reply("third round"),
    ];
    script.extend(fourth);
    script
}

/// Reading the whole conversation from Python costs the model nothing: a round
/// the view has left out is found by code, and only what that code printed is
/// sent. Asserted on the wire, where the needle never appears.
#[tokio::test]
async fn a_scan_of_the_history_costs_no_context() {
    let (mut agent, mut requests, earlier) = three_narrow_rounds(
        "OUTRIG_TEST_AGENT_SCAN",
        needle_rounds(vec![
            submit("toolu_scan", &format!("[t.id for t in {FIND_THE_NEEDLE}]")),
            text_reply("found it"),
        ]),
    )
    .await;
    assert!(
        wire(&earlier).contains("needle-7f3a"),
        "the needle was read back once, in its own round"
    );

    assert_eq!(round(&mut agent, "find it").await, "found it");
    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 2, "{recorded:#?}");
    // Nothing reads the messages, so they pile up; the note is what matters.
    let opening = last_user_text(&recorded[0]);
    assert!(
        opening.ends_with(". 2 earlier turns are not shown; runtime.history has them."),
        "{opening}"
    );
    assert_eq!(
        tool_result(&recorded[1], "toolu_scan"),
        "[1]\n",
        "the scan found the second round's first turn"
    );
    assert!(
        !wire(&recorded).contains("needle-7f3a"),
        "the scanned turn reached the model: {recorded:#?}"
    );
}

/// A turn the agent's code promotes is sent from the next model call on --
/// the same round's, since the code ran in it -- and in its original place:
/// after the first round, before the one the window keeps, not at the end.
#[tokio::test]
async fn a_promoted_turn_is_sent_in_its_place_from_the_next_call() {
    let (mut agent, mut requests, _) = three_narrow_rounds(
        "OUTRIG_TEST_AGENT_PROMOTE",
        needle_rounds(vec![
            submit(
                "toolu_promote",
                &format!("runtime.context.promote({FIND_THE_NEEDLE})"),
            ),
            text_reply("promoted"),
        ]),
    )
    .await;

    assert_eq!(round(&mut agent, "bring it back").await, "promoted");
    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 2, "{recorded:#?}");
    assert_eq!(position(&recorded[0], "needle-7f3a"), None);

    let after = &recorded[1];
    // The first round's two messages, the promoted turn's three, the third
    // round's two, and this round's call so far -- less one: rig sends the
    // promoted turn's result and the third round's opening as one user
    // message.
    assert_eq!(
        messages(after).len(),
        2 + 3 + 2 + 3 - 1,
        "{:#?}",
        messages(after)
    );
    let first = position(after, "first round").expect("the first round");
    let needle = position(after, "needle-7f3a").expect("the promoted turn");
    let third = position(after, "third round").expect("the third round");
    assert!(
        first < needle && needle < third,
        "in its place: {first} < {needle} < {third}"
    );
    assert_eq!(
        position(after, "second round"),
        None,
        "only the turn promoted, not the rest of its round"
    );
}

/// The view is sent on every model call of a round, not only the first: rig
/// holds the round alone, so a call the view was not applied to would lose
/// everything before it, and one it was applied to wrongly would regain what
/// the window leaves out.
#[tokio::test]
async fn the_view_is_sent_on_every_call_of_a_round() {
    let (mut agent, mut requests, _) = three_narrow_rounds(
        "OUTRIG_TEST_AGENT_EVERY_CALL",
        vec![
            text_reply("first round"),
            text_reply("pruned-bd81"),
            text_reply("third round"),
            submit("toolu_a", "a = 1"),
            submit("toolu_b", "b = 2"),
            text_reply("done"),
        ],
    )
    .await;

    round(&mut agent, "go").await;
    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 3, "{recorded:#?}");
    let view = &messages(&recorded[0])[..4];
    for (n, request) in recorded.iter().enumerate() {
        let sent = messages(request);
        assert_eq!(sent.len(), 5 + 2 * n, "call {n}: {sent:#?}");
        assert_eq!(&sent[..4], view, "call {n} opens on the same view");
        assert_eq!(position(request, "pruned-bd81"), None, "call {n}");
    }
    assert!(text_of(&view[1]["content"]).contains("first round"));
    assert!(text_of(&view[3]["content"]).contains("third round"));
}

/// Nothing rig hands back is spliced against the store, so a round ending
/// in any of the ways that once did so leaves every turn in it once and
/// brings back none the view left out: the tool-call cap, whose error carries
/// the round; a model call failing after Python ran; and a round dropped
/// mid-call.
#[tokio::test]
async fn a_pruned_view_does_not_bring_back_what_it_left_out() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_NO_RESURRECTION",
        MODEL,
        "max-tokens = 4096\ntool-call-max = 1",
        vec![
            text_reply("first round"),
            text_reply("second round"),
            submit("toolu_a", "a = 1"),
            submit("toolu_b", "b = 2"),
            submit("toolu_c", "c = 3"),
            failure(500),
            submit("toolu_d", "d = 4"),
            text_reply("never read"),
            text_reply("done"),
        ],
    )
    .await;
    agent.primary().history.set_window(NARROW);
    round(&mut agent, "one").await;
    round(&mut agent, "two").await;
    assert_eq!(
        round(&mut agent, "capped").await,
        "(round ended: tool-call iteration max (1) reached)"
    );
    assert_eq!(
        agent.primary().history.len(),
        4,
        "the capped round's two turns, once"
    );

    post(&agent, "fails").await;
    within(agent.round())
        .await
        .expect_err("the second model call failed");
    assert_eq!(
        agent.primary().history.len(),
        5,
        "the failed round's finished turn"
    );

    mock_http::drain(&mut requests);
    let second_call = async {
        requests.recv().await.expect("the first model call");
        requests.recv().await.expect("the second model call");
    };
    dropped_round(&mut agent, "dropped", second_call).await;
    assert_eq!(
        agent.primary().history.len(),
        6,
        "the dropped round's finished turn"
    );

    round(&mut agent, "done?").await;
    assert_eq!(agent.primary().history.len(), 7);
    let last = mock_http::drain(&mut requests)
        .pop()
        .expect("the last round's request");
    // The first round, the dropped round's turn, and this round's prompt,
    // which rig sends in the one user message with the turn's result.
    assert_eq!(
        messages(&last).len(),
        2 + 3 + 1 - 1,
        "{:#?}",
        messages(&last)
    );
    for gone in ["second round", "toolu_a", "toolu_b", "toolu_c"] {
        assert_eq!(position(&last, gone), None, "{gone} came back");
    }
    assert_eq!(tool_result(&last, "toolu_d"), "(no output)");
    assert!(
        last_user_text(&last).ends_with("4 earlier turns are not shown; runtime.history has them."),
        "{}",
        last_user_text(&last)
    );
}

/// A provider whose input limit is below the row's `context-window` rejects a
/// call that fit the window. The call is sent again, held to a window below
/// the request it rejected, with the view cut to fit; the round completes,
/// and the resend's manifest names the lowered window and where it came from.
#[tokio::test]
async fn a_call_the_provider_rejects_for_size_is_sent_again_cut_to_fit() {
    let var = "OUTRIG_TEST_AGENT_REJECTED_FOR_SIZE";
    let (addr, mut requests) = mock_http::start_limited(vec![
        text_reply("first"),
        submit("toolu_a", "print('needle-a-' + 'x' * 13000)"),
        text_reply("second"),
        submit("toolu_b", "print('needle-b-' + 'y' * 13000)"),
        text_reply("done"),
    ])
    .await;
    let cfg = config_in(
        Style::Messages,
        addr,
        var,
        MODEL,
        "context-window = 200000",
        "max-tokens = 1024",
    );
    let mut agent = agent_of(&cfg, var, Events::off()).await;
    let seen = manifests(&agent);

    assert_eq!(round(&mut agent, "one").await, "first");
    assert_eq!(round(&mut agent, "two").await, "second");
    assert_eq!(round(&mut agent, "three").await, "done");

    let recorded = mock_http::drain(&mut requests);
    // Round one's call, round two's two, and round three's: the call that
    // was rejected, and the same call sent again smaller.
    let sizes: Vec<usize> = recorded
        .iter()
        .map(|request| request.body["messages"].to_string().len())
        .collect();
    assert_eq!(
        recorded.len(),
        1 + 2 + 3,
        "messages sent, in bytes: {sizes:?}"
    );
    let rejected = &recorded[4];
    let resent = &recorded[5];
    assert!(
        position(rejected, "needle-a-").is_some() && position(rejected, "needle-b-").is_some(),
        "the rejected call carried both results"
    );
    assert_eq!(
        position(resent, "needle-a-"),
        None,
        "the cut left the earlier result out"
    );
    assert!(
        position(resent, "needle-b-").is_some(),
        "the turn the call answers is never left out"
    );
    assert!(
        resent.body["messages"].to_string().len() <= mock_http::LIMIT_BYTES,
        "the resend fits the provider's limit"
    );

    let seen = seen.lock().expect("manifests");
    let budgets: Vec<_> = seen
        .iter()
        .map(|m| {
            (
                m.budget.window,
                m.budget.window_source,
                m.cut.is_some(),
                m.evicted.len(),
            )
        })
        .collect();
    let (&(window, source, cut, evicted), before) = budgets.split_last().expect("the resend");
    assert!(
        before
            .iter()
            .all(|&(window, source, ..)| (window, source) == (200_000, WindowSource::Configured)),
        "{budgets:?}"
    );
    assert_eq!(source, WindowSource::Rejected, "{budgets:?}");
    assert!(window < 200_000, "{budgets:?}");
    assert!(cut && evicted > 0, "the resend's view was cut: {budgets:?}");
}

/// The window the model is told about is the one it gets: the first two
/// rounds and the six before the current one, so the tenth round is the first
/// to leave one out, and says so.
#[tokio::test]
async fn the_default_window_leaves_out_the_third_round_of_ten() {
    let script = (1..=10)
        .map(|n| text_reply(&format!("round-{n}.")))
        .collect();
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_WINDOW",
        MODEL,
        "max-tokens = 4096",
        script,
    )
    .await;
    for n in 1..=10 {
        round(&mut agent, &format!("message {n}")).await;
    }
    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 10);

    let ninth = &recorded[8];
    assert_eq!(
        messages(ninth).len(),
        2 * 8 + 1,
        "the ninth is sent everything"
    );
    assert!(
        !last_user_text(ninth).contains("earlier turn"),
        "{}",
        last_user_text(ninth)
    );

    let tenth = &recorded[9];
    assert_eq!(messages(tenth).len(), 2 * 8 + 1);
    assert_eq!(position(tenth, "round-3."), None);
    for kept in [1, 2, 4, 9] {
        assert!(
            position(tenth, &format!("round-{kept}.")).is_some(),
            "round {kept}"
        );
    }
    let opening = last_user_text(tenth);
    assert!(
        opening.ends_with(". 1 earlier turn is not shown; runtime.history has it."),
        "{opening}"
    );
}

/// The interrupt history loss `outrig run` had until 0.2.1, in `run-new`: interrupting a
/// round -- which drops its future, while the model is being called or while
/// Python runs -- no longer takes the conversation with it. The store owns
/// it, not the round.
#[tokio::test]
async fn run_new_keeps_the_conversation_when_a_round_is_interrupted() {
    let (events, mut submitted) = watched(None).await;
    let (mut agent, mut requests) = agent_with(
        events,
        Style::Messages,
        "OUTRIG_TEST_AGENT_INTERRUPTED",
        MODEL,
        "",
        "max-tokens = 4096",
        vec![
            submit("toolu_first", "x = 1\nprint('first')"),
            text_reply("set"),
            // Dropped while the model is called.
            text_reply("never read"),
            // Dropped while its Python runs.
            submit("toolu_slow", "print('started')\nawait asyncio.sleep(3600)"),
            text_reply("carried on"),
        ],
    )
    .await;
    assert_eq!(round(&mut agent, "set x").await, "set");
    next_submission(&mut submitted).await;
    mock_http::drain(&mut requests);

    dropped_round(
        &mut agent,
        "interrupted while the model is called",
        requests.recv(),
    )
    .await;
    dropped_round(
        &mut agent,
        "interrupted while Python runs",
        next_submission(&mut submitted),
    )
    .await;

    assert_eq!(round(&mut agent, "still there?").await, "carried on");
    let last = mock_http::drain(&mut requests)
        .pop()
        .expect("the last round's request");
    assert_eq!(
        tool_result(&last, "toolu_first"),
        "first\n",
        "run-new's loop (`Session::round`) lost the conversation to an interrupted round"
    );
    assert!(
        tool_result(&last, "toolu_slow").contains("had not returned when the round ended"),
        "{}",
        tool_result(&last, "toolu_slow")
    );
    // The first round's four, the interrupted Python's three, and this prompt,
    // which rig sends in the one user message with the notice.
    assert_eq!(
        messages(&last).len(),
        4 + 3 + 1 - 1,
        "{:#?}",
        messages(&last)
    );
}

/// A reply of two calls, as an OpenAI-style endpoint sends them: one whose
/// arguments are no JSON object, which rig answers without running it, and
/// one that runs `source`. Anthropic's wire cannot carry the first: rig reads
/// a non-object `input` there as an empty one, which the tool refuses.
fn an_unrun_call_then(source: &str) -> CannedResponse {
    mock_http::chat(
        json!({
            "role": "assistant",
            "tool_calls": [
                {
                    "id": "call_array",
                    "type": "function",
                    "function": { "name": tool::NAME, "arguments": "[]" },
                },
                {
                    "id": "call_slow",
                    "type": "function",
                    "function": {
                        "name": tool::NAME,
                        "arguments": json!({ "source": source }).to_string(),
                    },
                },
            ],
        }),
        "tool_calls",
    )
}

/// A call rig answers without running it keeps its place among the turn's
/// calls when the round is dropped: each result is kept by its call's id, so
/// the call after it is not paired with its answer, and the one that was
/// running when the round ended is the one said to have not returned.
#[tokio::test]
async fn a_call_rig_answered_unrun_keeps_its_place_when_the_round_is_dropped() {
    let (events, mut submitted) = watched(None).await;
    let (mut agent, mut requests) = agent_with(
        events,
        Style::ChatCompletions,
        "OUTRIG_TEST_AGENT_UNRUN_PLACE",
        MODEL,
        "",
        "max-tokens = 4096",
        vec![
            an_unrun_call_then("print('started')\nawait asyncio.sleep(3600)"),
            Style::ChatCompletions.text("carried on"),
        ],
    )
    .await;
    dropped_round(&mut agent, "go", next_submission(&mut submitted)).await;

    assert_eq!(round(&mut agent, "still there?").await, "carried on");
    let last = mock_http::drain(&mut requests)
        .pop()
        .expect("the last round's request");
    for (id, answer) in [
        ("call_array", "not a JSON object"),
        ("call_slow", "had not returned when the round ended"),
    ] {
        assert!(
            tool_result(&last, id).contains(answer),
            "{id}: {}",
            tool_result(&last, id)
        );
    }
}

/// A call rig answers without running it counts against the round's tool-call
/// cap as one that ran would: a model that keeps sending one is stopped at
/// the cap, not at rig's turn limit.
#[tokio::test]
async fn a_call_rig_answered_unrun_counts_against_the_cap() {
    let (mut agent, mut requests) = agent_in(
        Style::ChatCompletions,
        "OUTRIG_TEST_AGENT_UNRUN_CAP",
        MODEL,
        "",
        "max-tokens = 4096\ntool-call-max = 1",
        vec![
            an_unrun_call_then("x = 1"),
            Style::ChatCompletions.text("never asked"),
        ],
    )
    .await;
    assert_eq!(
        round(&mut agent, "go").await,
        "(round ended: tool-call iteration max (1) reached)"
    );
    assert_eq!(mock_http::drain(&mut requests).len(), 1);
}

/// A call naming no tool is answered with a note naming the tools, and the
/// round goes on, where rig's own default would fail it. The batch's other
/// calls are answered as not run: rig's rule for a batch with an invalid call
/// in it.
#[tokio::test]
async fn a_call_naming_no_tool_is_answered_and_the_round_goes_on() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_NO_SUCH_TOOL",
        MODEL,
        "max-tokens = 4096",
        vec![
            mock_http::message(
                json!([
                    {"type": "tool_use", "id": "toolu_nobody", "name": "no_such_tool", "input": {}},
                    {"type": "tool_use", "id": "toolu_x", "name": tool::NAME, "input": {"source": "x = 1"}},
                ]),
                "tool_use",
            ),
            text_reply("asked"),
        ],
    )
    .await;
    assert_eq!(round(&mut agent, "go").await, "asked");
    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 2);
    assert!(
        tool_result(&recorded[1], "toolu_nobody").contains("no tool named `no_such_tool`"),
        "{}",
        tool_result(&recorded[1], "toolu_nobody")
    );
    assert!(
        tool_result(&recorded[1], "toolu_x").contains("not executed"),
        "{}",
        tool_result(&recorded[1], "toolu_x")
    );
}

// ---------------------------------------------------------------------------- the budget

/// Every manifest `agent`'s model calls are assembled with, from now on.
fn manifests(agent: &Session) -> Arc<Mutex<Vec<Manifest>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    agent
        .primary()
        .history
        .on_manifest(move |manifest| record.lock().expect("manifests").push(manifest.clone()));
    seen
}

/// How many times `needle` appears in the messages `request` carried.
pub(super) fn count(request: &RecordedRequest, needle: &str) -> usize {
    messages(request)
        .iter()
        .map(|message| message.to_string())
        .collect::<String>()
        .matches(needle)
        .count()
}

/// The failure this task exists to remove: a turn too large for the model's
/// window used to be sent anyway, refused, and resent every round after. Now
/// the call is not made; the round ends naming the turn, keeps it, and the
/// next round leaves it out and goes on. One execution's output is at most 16
/// KiB, about 5,500 tokens, so the window here leaves less room than that.
#[tokio::test]
async fn a_turn_too_large_for_the_window_ends_its_round_and_later_rounds_go_on() {
    let (mut agent, mut requests) = agent_in(
        Style::Messages,
        "OUTRIG_TEST_AGENT_TOO_LARGE",
        MODEL,
        "context-window = 7000",
        "max-tokens = 1024",
        vec![
            submit("toolu_big", "print('x' * 60000)"),
            text_reply("two"),
            text_reply("three"),
        ],
    )
    .await;
    let reply = round(&mut agent, "one").await;
    assert!(
        reply.starts_with("(round ended: turn 0 of round 1 -- the model's last call and what it returned -- is about "),
        "{reply}"
    );
    for needle in [
        "7000-token context window",
        "1024 reserved for the reply",
        "stays in runtime.history",
        "Lower tool-result-max or max-tokens",
    ] {
        assert!(reply.contains(needle), "{needle:?} in {reply}");
    }
    assert_eq!(agent.primary().history.len(), 1, "the turn is kept");
    assert_eq!(
        mock_http::drain(&mut requests).len(),
        1,
        "the call was not made"
    );

    assert_eq!(round(&mut agent, "two").await, "two");
    let second = mock_http::drain(&mut requests).pop().expect("round two");
    assert_eq!(count(&second, "xxxxxxxxxx"), 0, "{:#}", second.body);
    let opening = last_user_text(&second);
    assert!(
        opening.ends_with(". 1 earlier turn is not shown; runtime.history has it."),
        "{opening}"
    );
    assert_eq!(round(&mut agent, "three").await, "three");
    assert_eq!(mock_http::drain(&mut requests).len(), 1);
}

/// A turn promoted while the window already holds it is sent once, and in its
/// place; promoting it twice is promoting it once; promoted out of order,
/// turns go in order.
#[tokio::test]
async fn a_promoted_turn_inside_the_window_is_sent_once_and_in_order() {
    let (mut agent, mut requests, _) = three_narrow_rounds(
        "OUTRIG_TEST_AGENT_PROMOTE_TWICE",
        needle_rounds(vec![
            // Turn 3 is the third round's, inside the window; turn 1 is the
            // needle's, outside it.
            submit(
                "toolu_promote",
                "runtime.context.promote(3)\nruntime.context.promote(1, 3)",
            ),
            text_reply("promoted"),
        ]),
    )
    .await;
    let seen = manifests(&agent);
    assert_eq!(round(&mut agent, "promote").await, "promoted");
    let after = mock_http::drain(&mut requests)
        .pop()
        .expect("the second call");
    assert_eq!(count(&after, "third round"), 1, "{:#}", after.body);
    assert_eq!(count(&after, "needle-7f3a"), 1, "{:#}", after.body);
    let first = position(&after, "first round").expect("the first round");
    let needle = position(&after, "needle-7f3a").expect("the promoted turn");
    let third = position(&after, "third round").expect("the third round");
    assert!(
        first < needle && needle < third,
        "{first} < {needle} < {third}"
    );

    let manifest = seen
        .lock()
        .expect("manifests")
        .last()
        .cloned()
        .expect("a call");
    let why: Vec<(usize, Why)> = manifest
        .carried
        .into_iter()
        .filter(|(id, _)| *id < 4)
        .collect();
    assert_eq!(
        why,
        [(0, Why::First), (1, Why::Promoted), (3, Why::Promoted)]
    );
}

/// A demotion takes effect from the next model call, in the same round, and a
/// turn promoted again is sent again.
#[tokio::test]
async fn a_demoted_turn_leaves_the_next_call() {
    let (mut agent, mut requests, _) = three_narrow_rounds(
        "OUTRIG_TEST_AGENT_DEMOTE",
        needle_rounds(vec![
            submit("toolu_promote", "runtime.context.promote(1)"),
            submit("toolu_demote", "runtime.context.demote(1)"),
            submit("toolu_again", "runtime.context.promote(1)"),
            text_reply("done"),
        ]),
    )
    .await;
    round(&mut agent, "go").await;
    let recorded = mock_http::drain(&mut requests);
    let needles: Vec<usize> = recorded.iter().map(|r| count(r, "needle-7f3a")).collect();
    assert_eq!(needles, [0, 1, 0, 1]);
}

/// A turn is promotable once it has committed and not before: the call in
/// flight is not a turn yet, and by the next call it is.
#[tokio::test]
async fn the_turn_in_flight_is_promotable_once_it_commits() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_IN_FLIGHT",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit("toolu_early", "runtime.context.promote(0)"),
            submit(
                "toolu_late",
                "runtime.context.promote(0)\nprint('promoted')",
            ),
            text_reply("done"),
        ],
    )
    .await;
    round(&mut agent, "go").await;
    let last = mock_http::drain(&mut requests)
        .pop()
        .expect("the last call");
    assert!(
        tool_result(&last, "toolu_early").contains("ValueError: no finished turn has id 0"),
        "{}",
        tool_result(&last, "toolu_early")
    );
    assert_eq!(tool_result(&last, "toolu_late"), "promoted\n");
}

/// A round that ends while its calls run keeps the ones that returned and a
/// turn marked incomplete -- in the store the agent's code reads -- and
/// nothing is run again for it: the only source that runs afterwards is the
/// next round's own.
#[tokio::test]
async fn a_round_ended_mid_batch_keeps_an_incomplete_turn_and_runs_nothing_again() {
    let (events, mut submitted) = watched(None).await;
    let (mut agent, mut requests) = agent_with(
        events,
        Style::Messages,
        "OUTRIG_TEST_AGENT_INCOMPLETE",
        MODEL,
        "",
        "max-tokens = 4096",
        vec![
            Style::Messages.batch(&[
                ("toolu_a", "print('a ran')"),
                ("toolu_b", "import time\ntime.sleep(3)"),
                ("toolu_c", "print('c ran')"),
            ]),
            submit(
                "toolu_look",
                "print([(t.id, t.incomplete) for t in runtime.history.turns])",
            ),
            text_reply("looked"),
        ],
    )
    .await;
    dropped_inside_the_second(&mut agent, &mut submitted, "run three").await;

    // The second call keeps the interpreter until it finishes, which the next
    // round's submission waits out by being refused; so look once it is done.
    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
    assert_eq!(round(&mut agent, "look").await, "looked");
    let last = mock_http::drain(&mut requests)
        .pop()
        .expect("the last call");
    // Its result follows word that the call the round stopped waiting for
    // has since finished.
    let look = tool_result(&last, "toolu_look");
    assert!(look.contains("[this call]\n[(0, True)]\n"), "{look}");
    assert_eq!(
        submissions(&mut submitted),
        ["print([(t.id, t.incomplete) for t in runtime.history.turns])"],
        "nothing of the ended round ran again"
    );
}

/// A model call that fails leaves the turns before it whole, and no marker:
/// there is no turn of its own to mark, and the one before it is complete.
#[tokio::test]
async fn a_failed_model_call_leaves_complete_turns_and_no_marker() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_NO_MARKER",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit("toolu_ran", "print('ran')"),
            failure(500),
            submit(
                "toolu_look",
                "print([(t.id, t.incomplete) for t in runtime.history.turns])",
            ),
            text_reply("looked"),
        ],
    )
    .await;
    post(&agent, "go").await;
    let err = within(agent.round()).await.expect_err("the call failed");
    assert!(!err.to_string().contains("in a row"), "{err}");
    assert_eq!(round(&mut agent, "look").await, "looked");
    let last = mock_http::drain(&mut requests)
        .pop()
        .expect("the last call");
    assert_eq!(
        tool_result(&last, "toolu_look"),
        "[(0, False)]\n",
        "the failed round's turn, whole; this round's is not a turn until it ends"
    );
}

/// `messages` as `style`'s wire in rig puts them on the wire: prepared for
/// the wire's model and encoded as a request's body, whose `messages` this is.
/// The request declares the tool, as the loop's do: rig sends the calls of a
/// request that declares none as text.
fn on_the_wire(style: Style, messages: Vec<rig::completion::Message>) -> Vec<serde_json::Value> {
    on_the_wire_as(style, MODEL, messages)
}

fn on_the_wire_as(
    style: Style,
    model: &str,
    messages: Vec<rig::completion::Message>,
) -> Vec<serde_json::Value> {
    use rig::operation::Completion;
    use rig::wire::{Body, Mode, Operation, Wire};

    fn encoded<W: Wire<Op = Completion, Payload = rig::wire::Encoded>>(
        wire: &W,
        messages: Vec<rig::completion::Message>,
    ) -> Vec<serde_json::Value> {
        let tool = rig::completion::ToolDefinition::new(
            rig::completion::message::ToolName::new(tool::NAME).expect("a name"),
            "",
            json!({"type": "object"}),
        );
        let request = <Completion as Operation>::prepare(
            CompletionRequest::from(messages).tool(tool),
            &wire.describe(),
        )
        .expect("prepares");
        let encoded = wire.encode(request, Mode::Unary).expect("encodes");
        let Body::Bytes(bytes) = encoded.request.into_body() else {
            panic!("a JSON body");
        };
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON");
        mock_http::conversation_of(&body)
    }
    match style {
        Style::Messages => encoded(&AnthropicConfig::new(KEY).completion(model), messages),
        Style::ChatCompletions => encoded(
            &rig::providers::openai::OpenAIConfig::new(KEY).chat(model),
            messages,
        ),
        Style::Responses => encoded(
            &rig::providers::openai::responses_api::wire::Responses::new(
                rig::providers::openai::OpenAIConfig::new(KEY),
                model,
            ),
            messages,
        ),
    }
}

/// The messages `request` carried, without the system prompt OpenAI's
/// protocol carries among them.
fn conversation(style: Style, request: &RecordedRequest) -> Vec<serde_json::Value> {
    let skip = usize::from(style != Style::Messages);
    messages(request)[skip..].to_vec()
}

/// A session that cuts the conversation every way the view can: a turn a
/// promotion brings back without the rest of its round, a round cut short by
/// the cap followed by the next opening, the budget dropping this round's
/// earlier turn, and a round ended mid-batch leaving an incomplete turn.
async fn every_cut(style: Style, var: &str) -> (Session, Vec<RecordedRequest>, Vec<Manifest>) {
    every_cut_recorded(style, var, None).await
}

/// [`every_cut`], recording in `dir` when one is given.
pub(super) async fn every_cut_recorded(
    style: Style,
    var: &str,
    dir: Option<&std::path::Path>,
) -> (Session, Vec<RecordedRequest>, Vec<Manifest>) {
    let (events, submitted) = watched(dir).await;
    let (agent, requests) = agent_with(
        events,
        style,
        var,
        MODEL,
        "",
        EVERY_CUT_AGENT,
        every_cut_script(style),
    )
    .await;
    every_cut_driven(agent, requests, submitted).await
}

/// [`every_cut`] against a provider that requires the user's and the model's
/// turns to alternate -- the mock refusing a request whose roles repeat --
/// whose row says so.
async fn every_cut_strict(
    style: Style,
    var: &str,
) -> (Session, Vec<RecordedRequest>, Vec<Manifest>) {
    let (events, submitted) = watched(None).await;
    let (agent, requests) = agent_on_a_strict_mock(style, var, true, events).await;
    every_cut_driven(agent, requests, submitted).await
}

/// An agent scripted by [`every_cut_script`] over a mock that refuses a
/// request whose roles repeat, as a strict provider does; its provider's row
/// says so when `says_so`.
async fn agent_on_a_strict_mock(
    style: Style,
    var: &str,
    says_so: bool,
    events: Events,
) -> (
    Session,
    tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
) {
    let (addr, requests) = mock_http::start_strict(every_cut_script(style)).await;
    let mut cfg = config_in(style, addr, var, MODEL, "", EVERY_CUT_AGENT);
    if says_so {
        strict(&mut cfg, "claude");
    }
    (agent_of(&cfg, var, events).await, requests)
}

/// Three rounds on the [`NARROW`] window, then a fourth the provider refuses:
/// the error that round ends with.
async fn refused_fourth_round(agent: &mut Session) -> String {
    agent.primary().history.set_window(NARROW);
    for message in ["one", "two", "three"] {
        round(agent, message).await;
    }
    post(agent, "four").await;
    within(agent.round())
        .await
        .expect_err("the provider refused")
        .to_string()
}

/// Each of `manifests`, with the store, rebuilds exactly what the matching
/// request in `recorded` carried, through `style`'s adapter.
fn each_call_reconstructs(
    style: Style,
    agent: &Session,
    recorded: &[RecordedRequest],
    manifests: &[Manifest],
) {
    for (n, (request, manifest)) in recorded.iter().zip(manifests).enumerate() {
        let rebuilt = on_the_wire(style, agent.primary().history.reconstruct(manifest));
        assert_eq!(
            rebuilt,
            conversation(style, request),
            "{style:?} call {n}: {manifest:#?}"
        );
    }
}

/// The `coding` agent's block for [`every_cut`]: a cap of two tool calls a
/// round.
const EVERY_CUT_AGENT: &str = "max-tokens = 4096\ntool-call-max = 2";

/// The replies [`every_cut`] scripts, by round.
fn every_cut_script(style: Style) -> Vec<CannedResponse> {
    vec![
        // 1: turn 0.
        style.text("first"),
        // 2: turns 1 to 3; turn 2 opens on a call, mid-round.
        style.submit("call_a", "a = 1"),
        style.submit("call_b", "b = 2"),
        style.text("second"),
        // 3: the cap stops it after turn 6's results.
        style.submit("call_c", "c = 3"),
        style.submit("call_d", "d = 4"),
        style.submit("call_e", "e = 5"),
        // 4: the promoted turn 2 follows turn 0's text.
        style.submit("call_p", "runtime.context.promote(2)"),
        style.text("promoted"),
        // 5: two large turns, of which the budget sends one at a time.
        style.submit("call_y", "print('y' * 18000)"),
        style.submit("call_z", "print('z' * 18000)"),
        style.text("fifth"),
        // 6: ended while its second call runs.
        style.batch(&[
            ("call_g", "g = 1"),
            ("call_h", "import time\ntime.sleep(2)"),
            ("call_i", "i = 1"),
        ]),
        // 7.
        style.text("done"),
    ]
}

/// Drive `agent`, scripted by [`every_cut_script`], through its seven rounds
/// on the window and the budget that make every cut, and collect what
/// `requests` saw and each call's manifest.
async fn every_cut_driven(
    mut agent: Session,
    mut requests: tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
    mut submitted: Subscription,
) -> (Session, Vec<RecordedRequest>, Vec<Manifest>) {
    agent.primary().history.set_window(NARROW);
    // Room for either of round 5's large turns and what else there is, not
    // both: the model's own budget, its window shrunk to leave that room.
    let real = agent.primary().agent.model.start_budget();
    let window = real.reserve + u32::try_from(real.overhead).expect("small") + 10_000;
    agent.primary_mut().agent.narrow_head(window);
    let seen = manifests(&agent);
    for message in ["one", "two", "three", "four", "five"] {
        round(&mut agent, message).await;
    }
    dropped_inside_the_second(&mut agent, &mut submitted, "six").await;
    round(&mut agent, "seven").await;
    let recorded = mock_http::drain(&mut requests);
    let seen = seen.lock().expect("manifests").clone();
    (agent, recorded, seen)
}

/// `history.md`'s acceptance gate: a shortened history, exercised against each
/// adapter. Every request keeps each tool call beside its result, which is
/// what every provider requires; and where roles repeat is what the manifest
/// said, which is what a strict provider would refuse.
#[tokio::test]
async fn a_shortened_history_keeps_every_call_beside_its_result_on_both_adapters() {
    for style in Style::ALL {
        let var = format!(
            "OUTRIG_TEST_AGENT_CUTS_{}",
            style.name().to_uppercase().replace('-', "_")
        );
        let (_, recorded, manifests) = every_cut(style, &var).await;
        assert_eq!(
            recorded.len(),
            manifests.len(),
            "{style:?}: a manifest a call"
        );
        let mut assistant_pairs = 0;
        let mut user_pairs = 0;
        for (n, request) in recorded.iter().enumerate() {
            let wire = check_wire(style, &request.body);
            assert!(
                wire.unpaired.is_empty(),
                "{style:?} call {n}: {wire:?} {:#}",
                request.body
            );
            assistant_pairs += wire
                .adjacent
                .iter()
                .filter(|(_, r)| r == "assistant")
                .count();
            user_pairs += wire.adjacent.iter().filter(|(_, r)| r == "user").count();
        }
        assert!(
            assistant_pairs > 0,
            "{style:?}: the promotion puts a call after text"
        );
        // A cut after results puts the next opening after them, which no
        // wire shows as a pair: rig sends both in one user message, which on
        // OpenAI's wire is a `tool` message the opening follows.
        assert_eq!(user_pairs, 0, "{style:?}");

        // Round 5's third call left its first large turn out, and carried the
        // second -- the latest -- whole.
        let fifth = recorded
            .iter()
            .position(|r| count(r, "zzzzzzzzzz") > 0)
            .expect("round 5's last call");
        assert_eq!(count(&recorded[fifth], "yyyyyyyyyy"), 0, "{style:?}");
        let evicted = &manifests[fifth].evicted;
        assert!(
            evicted.iter().any(|(_, why)| *why == Why::Round),
            "{style:?}: {evicted:?}"
        );

        // The last request carries the incomplete turn, answered in full.
        let last = recorded.last().expect("round 7");
        let text = serde_json::Value::Array(messages(last)).to_string();
        for id in ["call_g", "call_h", "call_i"] {
            assert!(text.contains(id), "{style:?}: {id}");
        }
        assert!(
            text.contains("had not returned when the round ended"),
            "{style:?}"
        );
    }
}

/// Each call's manifest, with the store, rebuilds exactly what the provider
/// received, through each adapter.
#[tokio::test]
async fn each_calls_manifest_reconstructs_what_the_provider_received() {
    for style in Style::ALL {
        let var = format!(
            "OUTRIG_TEST_AGENT_MANIFEST_{}",
            style.name().to_uppercase().replace('-', "_")
        );
        let (agent, recorded, manifests) = every_cut(style, &var).await;
        for (n, manifest) in manifests.iter().enumerate() {
            assert_eq!(manifest.call, n as u64);
            assert_eq!(manifest.budget, agent.primary().agent.model.start_budget());
        }
        each_call_reconstructs(style, &agent, &recorded, &manifests);
    }
}

/// A provider's refusal of a call whose view put one role after itself says
/// so, and where; that is the one request shape this loop sends that a strict
/// provider refuses.
#[tokio::test]
async fn a_refused_call_that_carried_a_same_role_pair_says_so() {
    for style in Style::ALL {
        let var = format!(
            "OUTRIG_TEST_AGENT_REFUSED_{}",
            style.name().to_uppercase().replace('-', "_")
        );
        let (mut agent, _requests) = agent_in(
            style,
            &var,
            MODEL,
            "",
            "max-tokens = 4096",
            vec![
                style.text("first"),
                style.submit("call_a", "a = 1"),
                style.submit("call_b", "b = 2"),
                style.text("second"),
                style.text("third"),
                style.submit("call_p", "runtime.context.promote(2)"),
                style.failure(400),
            ],
        )
        .await;
        let err = refused_fourth_round(&mut agent).await;
        assert!(
            err.contains(
                "The conversation it was sent left turns out, which put two of the model's \
                 replies in a row, where turn 2 begins"
            ) && err.contains(r#"set [providers.claude].role-alternation = "strict""#)
                && err.contains("doc/reference/cli.md"),
            "{style:?}: {err}"
        );
    }
}

/// A provider that requires the user's and the model's turns to alternate,
/// whose row says so, is sent every cut the view makes in a form it accepts:
/// no request repeats a role as a gateway sees them or opens on the model's,
/// every call keeps each tool call beside its result, the manifest names the
/// turns withheld for it, and the record rebuilds each call. What it costs: a
/// turn promoted without the rest of its round is withheld, and a round cut
/// short goes once the next round opens.
#[tokio::test]
async fn a_strict_provider_is_sent_a_conversation_that_alternates_on_both_adapters() {
    for style in Style::ALL {
        let var = format!(
            "OUTRIG_TEST_AGENT_STRICT_{}",
            style.name().to_uppercase().replace('-', "_")
        );
        let (agent, recorded, manifests) = every_cut_strict(style, &var).await;
        assert_eq!(
            recorded.len(),
            manifests.len(),
            "{style:?}: a manifest a call, and none refused"
        );
        for (n, (request, manifest)) in recorded.iter().zip(&manifests).enumerate() {
            assert!(
                strict_refusal(&request.body).is_none(),
                "{style:?} call {n}: {:#}",
                request.body
            );
            let wire = check_wire(style, &request.body);
            assert!(wire.unpaired.is_empty(), "{style:?} call {n}: {wire:?}");
            assert!(
                manifest.adjacent.is_empty(),
                "{style:?} call {n}: {manifest:#?}"
            );
        }
        each_call_reconstructs(style, &agent, &recorded, &manifests);
        // Round 4 opens after the capped round 3's last result, so round 3
        // goes; its second call would put the promoted turn 2 after turn 0's
        // reply, so turn 2 goes too.
        let fourth: Vec<&Manifest> = manifests.iter().filter(|m| m.round == 4).collect();
        assert_eq!(fourth.len(), 2, "{style:?}");
        assert_eq!(
            fourth[0].withheld,
            [(4, Why::Recent), (5, Why::Recent), (6, Why::Recent)],
            "{style:?}"
        );
        assert_eq!(
            fourth[1].withheld,
            [
                (2, Why::Promoted),
                (4, Why::Recent),
                (5, Why::Recent),
                (6, Why::Recent)
            ],
            "{style:?}"
        );
        // Round 5's third call: its own first turn is too large, so the
        // latest would follow round 4's closing reply, which yields instead.
        let fifth = recorded
            .iter()
            .position(|r| count(r, "zzzzzzzzzz") > 0)
            .expect("round 5's last call");
        assert_eq!(count(&recorded[fifth], "yyyyyyyyyy"), 0, "{style:?}");
        assert_eq!(manifests[fifth].evicted, [(9, Why::Round)], "{style:?}");
        assert!(
            manifests[fifth].withheld.contains(&(8, Why::Recent)),
            "{style:?}: {:?}",
            manifests[fifth].withheld
        );
        assert!(
            count(&recorded[fifth], "call_p") > 0,
            "{style:?}: the latest follows round 4's results"
        );
    }
}

/// The same provider, whose row does not say so yet, refuses the first call
/// whose view puts one role after itself as its wire shows it, and the error
/// says where the pair is and what to set. On OpenAI's wire that is round 4's
/// opening after the capped round 3's results, `tool` messages a gateway in
/// front of a strict provider reads as the user's. Anthropic's wire carries
/// results in user messages, and rig sends the opening in the same one, so
/// the first pair it shows is the next call's: the promoted turn 2 after
/// turn 0's reply.
#[tokio::test]
async fn a_strict_provider_whose_row_does_not_say_so_refuses_and_the_error_names_the_key() {
    for style in Style::ALL {
        let var = format!(
            "OUTRIG_TEST_AGENT_UNSAID_{}",
            style.name().to_uppercase().replace('-', "_")
        );
        let (mut agent, mut requests) =
            agent_on_a_strict_mock(style, &var, false, Events::off()).await;
        let err = refused_fourth_round(&mut agent).await;
        let (pair, calls) = match style {
            Style::Messages => (
                "two of the model's replies in a row, where turn 2 begins",
                9,
            ),
            Style::ChatCompletions | Style::Responses => (
                "a prompt right after a prompt or tool results the model never answered, \
                 where the round's opening begins",
                8,
            ),
        };
        assert!(
            err.contains("roles must alternate")
                && err.contains(pair)
                && err.contains(r#"set [providers.claude].role-alternation = "strict""#),
            "{style:?}: {err}"
        );
        let recorded = mock_http::drain(&mut requests);
        assert_eq!(
            recorded.len(),
            calls,
            "{style:?}: every call but the last answered"
        );
    }
}

/// The window configured on the model row is the one each call is held to,
/// through the whole configuration path: parsed, validated, resolved, built,
/// and on the call's manifest -- with the reply's reserve the ceiling that
/// reaches the wire, lowered where the provider lowers it.
#[tokio::test]
async fn an_explicit_context_window_is_the_budget_a_call_is_held_to() {
    for (window, agent_keys, reserve) in [
        (200_000, "max-tokens = 4096", 4_096),
        // rig's catalog publishes a ceiling for this identifier and lowers to it.
        (1_000_000, "max-tokens = 999999", MODEL_CEILING),
    ] {
        let (mut agent, _requests) = agent_in(
            Style::Messages,
            "OUTRIG_TEST_AGENT_EXPLICIT_WINDOW",
            MODEL,
            &format!("context-window = {window}"),
            agent_keys,
            vec![text_reply("ok")],
        )
        .await;
        let budget = agent.primary().agent.model.start_budget();
        assert_eq!(
            (
                budget.model.as_str(),
                budget.window,
                budget.window_source,
                budget.reserve
            ),
            ("sonnet", window, WindowSource::Configured, reserve),
        );
        let seen = manifests(&agent);
        round(&mut agent, "go").await;
        let manifest = seen.lock().expect("manifests")[0].clone();
        assert_eq!(
            manifest.budget,
            agent.primary().agent.model.start_budget(),
            "the call was held to it"
        );
    }
}

/// A provider that reports a request larger than the rule estimated scales the
/// next call's allowance, through both protocols and however each counts what it
/// cached: Anthropic's `input_tokens` leaves the cache out, and OpenAI's
/// `prompt_tokens` has it in. The latest answered call decides, so one that
/// reports a request under its estimate puts the next back at the rule.
#[tokio::test]
async fn a_request_reported_over_its_estimate_scales_the_next_calls_allowance() {
    for style in Style::ALL {
        // About 60,000 tokens against an estimate of a few thousand, which is
        // past anything the scale is allowed to believe.
        let large = match style {
            Style::Messages => json!({
                "input_tokens": 10,
                "output_tokens": 7,
                "cache_read_input_tokens": 60_000,
            }),
            Style::ChatCompletions => json!({
                "prompt_tokens": 60_000,
                "completion_tokens": 7,
                "total_tokens": 60_007,
                "prompt_tokens_details": { "cached_tokens": 59_000 },
            }),
            Style::Responses => json!({
                "input_tokens": 60_000,
                "output_tokens": 7,
                "total_tokens": 60_007,
                "input_tokens_details": { "cached_tokens": 59_000 },
            }),
        };
        let (mut agent, _requests) = agent_in(
            style,
            "OUTRIG_TEST_AGENT_SCALED_ESTIMATE",
            MODEL,
            "context-window = 200000",
            "max-tokens = 4096",
            vec![
                style.text("one").usage(large),
                style.text("two"),
                style.text("three"),
            ],
        )
        .await;
        let seen = manifests(&agent);
        for message in ["go", "again", "once more"] {
            round(&mut agent, message).await;
        }

        let seen = seen.lock().expect("manifests");
        let ratios: Vec<f64> = seen.iter().map(|m| m.budget.scale.ratio()).collect();
        assert_eq!(
            ratios,
            [1.0, 3.0, 1.0],
            "{style:?}: the first call is held to the rule, the second to what the first was \
             reported at, at most three times it, and the third, after a call that reported \
             less than it was estimated at, to the rule again"
        );
    }
}

/// With no window on the model row, one is assumed -- the same whatever the
/// identifier says -- and the reply's reserve is at most a quarter of it.
#[tokio::test]
async fn no_context_window_assumes_one_whatever_the_identifier() {
    for (style, identifier, reserve) in [
        (Style::Messages, MODEL, ASSUMED_CONTEXT_WINDOW / 4),
        (
            Style::Messages,
            UNRECOGNIZED_MODEL,
            ASSUMED_CONTEXT_WINDOW / 4,
        ),
        (Style::ChatCompletions, "gpt-4o", DEFAULT_REPLY_RESERVE),
    ] {
        let (agent, _requests) = agent_in(
            style,
            "OUTRIG_TEST_AGENT_ASSUMED_WINDOW",
            identifier,
            "",
            "",
            vec![style.text("ok")],
        )
        .await;
        let budget = agent.primary().agent.model.start_budget();
        assert_eq!(
            (budget.window, budget.window_source, budget.reserve),
            (ASSUMED_CONTEXT_WINDOW, WindowSource::Assumed, reserve),
            "{identifier}"
        );
    }
}

/// With no window on the model row, the one its provider reports when the
/// session starts is the budget each call is held to, through both protocols;
/// a row that sets one asks its provider nothing.
#[tokio::test]
async fn no_context_window_is_held_to_what_its_provider_reports() {
    for style in Style::ALL {
        let (mut agent, mut requests) = agent_reporting(
            style,
            "OUTRIG_TEST_AGENT_REPORTED_WINDOW",
            "",
            style.window(MODEL, Some(1_000_000)),
        )
        .await;
        let budget = agent.primary().agent.model.start_budget();
        assert_eq!(
            (budget.window, budget.window_source),
            (1_000_000, WindowSource::Provider),
            "{style:?}"
        );
        let asked = mock_http::drain(&mut requests);
        assert_eq!(
            asked.iter().map(|r| r.method.as_str()).collect::<Vec<_>>(),
            ["GET"],
            "{style:?}: one question, before any call"
        );

        let seen = manifests(&agent);
        round(&mut agent, "go").await;
        let manifest = seen.lock().expect("manifests")[0].clone();
        assert_eq!(
            (manifest.budget.window, manifest.budget.window_source),
            (1_000_000, WindowSource::Provider),
            "{style:?}: the call was held to it"
        );

        let (agent, mut requests) = agent_reporting(
            style,
            "OUTRIG_TEST_AGENT_CONFIGURED_NOT_ASKED",
            "context-window = 200000",
            style.window(MODEL, Some(1_000_000)),
        )
        .await;
        let budget = agent.primary().agent.model.start_budget();
        assert_eq!(
            (budget.window, budget.window_source),
            (200_000, WindowSource::Configured),
            "{style:?}"
        );
        assert!(
            mock_http::drain(&mut requests).is_empty(),
            "{style:?}: a row that sets its window asks nothing"
        );
    }
}

/// A reply ceiling that fills the window is a contradiction in the file, found
/// before anything starts; a window too small for the system prompt and the
/// reply is found as the agent is built.
#[tokio::test]
async fn a_window_the_reply_or_the_prompt_fills_is_refused() {
    const VAR: &str = "OUTRIG_TEST_AGENT_WINDOW_FILLED";
    let (addr, _requests) = mock_http::start(vec![text_reply("never")]).await;
    let cfg = config_in(
        Style::Messages,
        addr,
        VAR,
        MODEL,
        "context-window = 4096",
        "max-tokens = 4096",
    );
    let err = SessionBuilder::new(cfg, Some("coding"), None)
        .secrets(keyed(VAR))
        .check()
        .expect_err("the reply fills the window")
        .to_string();
    assert!(
        err.starts_with(
            "[agents.coding].max-tokens is 4096, but [models.sonnet].context-window is 4096"
        ),
        "{err}"
    );

    let cfg = config_in(
        Style::Messages,
        addr,
        VAR,
        MODEL,
        "context-window = 3000",
        "max-tokens = 1000",
    );
    let session = SessionBuilder::new(cfg, Some("coding"), None).secrets(keyed(VAR));
    session
        .check()
        .expect("nothing in the file is contradictory");
    let err = session
        .start_on_host()
        .await
        .err()
        .expect("no room for a round")
        .to_string();
    assert!(
        err.starts_with("model \"sonnet\": a 3000-token context window leaves about ")
            && err.contains("1000 reserved for the reply"),
        "{err}"
    );
}

// ---------------------------------------------------------------------------- the tool

/// The tool alone, over `interpreter`, at the smallest ceiling config allows.
fn tool_over(interpreter: crate::python::host::Interpreter) -> SubmitPython {
    SubmitPython::new(
        interpreter.clone(),
        1024,
        Announcer::new(interpreter),
        Some(crate::harness::lifecycle::Lifecycle::starting(Events::off())),
        Default::default(),
    )
}

/// Arguments the schema does not allow are the model's mistake to fix, so
/// they fail as arguments, and nothing is submitted.
#[tokio::test]
async fn malformed_arguments_are_a_tool_error() {
    let interpreter = start_on_host().await;
    for args in [
        "",
        "{}",
        r#"{"src": "1"}"#,
        r#"{"source": "1", "extra": true}"#,
    ] {
        // Through rig's registry, which is what decodes the arguments.
        let tool = RegisteredTool::from_tool(tool_over(interpreter.clone()));
        let result = within(tool.execute(args.to_string(), &mut ToolContext::new())).await;
        assert!(
            result.is_error_kind(ToolErrorKind::InvalidArgs),
            "{args:?}: {result:?}"
        );
    }
}

fn exec_id(n: u64) -> ExecId {
    serde_json::from_value(json!(n)).expect("an id")
}

/// A bound no rendering here comes near.
const WIDE: usize = 1 << 20;

/// [`render`]'s text, where every late result it was given has room.
fn all_shown(late: Vec<Late>, outcome: &Outcome, max: usize) -> String {
    let (text, unreported) = render(late, outcome, Waited::default(), max);
    assert!(
        unreported.is_empty(),
        "{} left unreported",
        unreported.len()
    );
    text
}

#[test]
fn an_empty_result_reads_as_no_output() {
    assert_eq!(all_shown(vec![], &ok(""), WIDE), "(no output)");
    assert_eq!(all_shown(vec![], &ok("\n"), WIDE), "(no output)");
}

#[test]
fn a_result_says_what_it_dropped_and_whose_output_came_with_it() {
    let outcome = Outcome::Ok(Report {
        output: "mine".to_string(),
        dropped: 7,
        background: vec![Background {
            id: Some(exec_id(2)),
            output: "theirs\n".to_string(),
            dropped: 3,
        }],
    });
    assert_eq!(
        all_shown(vec![], &outcome, WIDE),
        "mine\n\
         [7 more bytes of output were dropped]\n\
         [output from execution 2, written after it reported]\n\
         theirs\n\
         [3 more bytes were dropped]"
    );
}

fn raised(output: &str, exception: &str) -> Outcome {
    Outcome::Error {
        report: Report {
            output: output.to_string(),
            ..Report::default()
        },
        traceback: format!("Traceback ...\n{exception}\n"),
    }
}

/// An error says so first, naming the exception, then gives its output and
/// traceback.
#[test]
fn an_error_says_it_raised_then_gives_its_output_and_traceback() {
    assert_eq!(
        all_shown(
            vec![],
            &raised("before", "ZeroDivisionError: division by zero"),
            WIDE
        ),
        "[this code raised ZeroDivisionError: division by zero]\n\
         before\n\
         Traceback ...\n\
         ZeroDivisionError: division by zero\n"
    );
}

/// The status line `render` gives code that raised with `traceback`.
fn status_for(traceback: &[&str]) -> String {
    let outcome = Outcome::Error {
        report: Report::default(),
        traceback: traceback.join("\n") + "\n",
    };
    let text = all_shown(vec![], &outcome, WIDE);
    text.lines().next().expect("a status line").to_string()
}

/// What Python 3.13 formats for a `TaskGroup` with a failing task.
const TASK_GROUP_TRACEBACK: &[&str] = &[
    "  + Exception Group Traceback (most recent call last):",
    "  |   File \"<execution>\", line 2, in <module>",
    "  |     async with asyncio.TaskGroup() as tg:",
    "  |                ~~~~~~~~~~~~~~~~~^^",
    "  |   File \"/usr/lib/python3.13/asyncio/taskgroups.py\", line 174, in _aexit",
    "  |     raise BaseExceptionGroup(",
    "  |     ...<2 lines>...",
    "  |     ) from None",
    "  | ExceptionGroup: unhandled errors in a TaskGroup (1 sub-exception)",
    "  +-+---------------- 1 ----------------",
    "    | Traceback (most recent call last):",
    "    |   File \"<execution>\", line 2, in fails",
    "    | ValueError: boom",
    "    +------------------------------------",
];

/// A group's traceback ends in a box's border, and its last member's
/// exception is not what was raised: the group is.
#[test]
fn an_exception_groups_status_names_the_group_not_its_border() {
    assert_eq!(
        status_for(TASK_GROUP_TRACEBACK),
        "[this code raised ExceptionGroup: unhandled errors in a TaskGroup (1 sub-exception)]"
    );
}

/// A redirection raised in a task of a `TaskGroup` arrives as a
/// `BaseExceptionGroup`, because `MessageAvailable` is a `BaseException`.
#[test]
fn a_redirections_group_status_names_the_group() {
    assert_eq!(
        status_for(&[
            "  + Exception Group Traceback (most recent call last):",
            "  |   File \"<execution>\", line 2, in <module>",
            "  |     async with asyncio.TaskGroup() as tg:",
            "  |                ~~~~~~~~~~~~~~~~~^^",
            "  | BaseExceptionGroup: unhandled errors in a TaskGroup (1 sub-exception)",
            "  +-+---------------- 1 ----------------",
            "    | Traceback (most recent call last):",
            "    |   File \"<execution>\", line 3, in <module>",
            "    | MessageAvailable: input is waiting on runtime.channels[\"user\"]",
            "    +------------------------------------",
        ]),
        "[this code raised BaseExceptionGroup: unhandled errors in a TaskGroup (1 sub-exception)]"
    );
}

/// Lines below the group's own -- a note, the rest of a message -- are in
/// its box, and are not what was raised.
#[test]
fn a_groups_notes_and_message_lines_do_not_stand_for_it() {
    assert_eq!(
        status_for(&[
            "  + Exception Group Traceback (most recent call last):",
            "  |   File \"<execution>\", line 1, in <module>",
            "  |     raise eg",
            "  | ExceptionGroup: multi",
            "  | line msg (1 sub-exception)",
            "  | a hint",
            "  | ",
            "  +-+---------------- 1 ----------------",
            "    | ValueError: v",
            "    +------------------------------------",
        ]),
        "[this code raised ExceptionGroup: multi]"
    );
}

/// A member that is itself a group does not take the outer one's place.
#[test]
fn a_nested_groups_status_names_the_outer_group() {
    assert_eq!(
        status_for(&[
            "  + Exception Group Traceback (most recent call last):",
            "  |   File \"<execution>\", line 1, in <module>",
            "  | ExceptionGroup: outer (1 sub-exception)",
            "  +-+---------------- 1 ----------------",
            "    | ExceptionGroup: inner (2 sub-exceptions)",
            "    +-+---------------- 1 ----------------",
            "      | ValueError: x",
            "      +---------------- 2 ----------------",
            "      | TypeError: y",
            "      +------------------------------------",
        ]),
        "[this code raised ExceptionGroup: outer (1 sub-exception)]"
    );
}

/// What was raised is the last exception in a chain, whichever kind came
/// first.
#[test]
fn a_chains_status_names_the_exception_that_ended_it() {
    assert_eq!(
        status_for(&[
            "Traceback (most recent call last):",
            "  File \"<execution>\", line 1, in <module>",
            "KeyError: 'k'",
            "",
            "During handling of the above exception, another exception occurred:",
            "",
            "  + Exception Group Traceback (most recent call last):",
            "  |   File \"<execution>\", line 2, in <module>",
            "  | ExceptionGroup: after (1 sub-exception)",
            "  +-+---------------- 1 ----------------",
            "    | ValueError: v",
            "    +------------------------------------",
        ]),
        "[this code raised ExceptionGroup: after (1 sub-exception)]",
        "a group raised while handling an exception"
    );
    assert_eq!(
        status_for(&[
            "  + Exception Group Traceback (most recent call last):",
            "  |   File \"<execution>\", line 1, in <module>",
            "  | ExceptionGroup: first (1 sub-exception)",
            "  +-+---------------- 1 ----------------",
            "    | ValueError: v",
            "    +------------------------------------",
            "",
            "During handling of the above exception, another exception occurred:",
            "",
            "Traceback (most recent call last):",
            "  File \"<execution>\", line 2, in <module>",
            "RuntimeError: then this",
        ]),
        "[this code raised RuntimeError: then this]",
        "an exception raised while handling a group"
    );
}

/// The interpreter cuts a traceback past its bound and says so on a line of
/// its own. What follows the cut is unknown, and the group may be only the
/// cause of the exception that was raised, so no group is named.
#[test]
fn a_cut_traceback_does_not_name_a_group_that_may_be_a_cause() {
    let first_member = TASK_GROUP_TRACEBACK
        .iter()
        .position(|line| line.starts_with("  +-+"))
        .expect("a member's separator");
    let mut cut = TASK_GROUP_TRACEBACK[..=first_member].to_vec();
    cut.push("[traceback truncated at 16384 bytes]");
    assert_eq!(
        status_for(&cut),
        "[this code raised [traceback truncated at 16384 bytes]]"
    );
}

#[test]
fn a_refusal_names_the_execution_holding_the_slot() {
    let refused = Outcome::Refused {
        holder: exec_id(4),
        checked: None,
    };
    let text = all_shown(vec![], &refused, WIDE);
    assert!(text.contains("execution 4 has not finished"), "{text}");
    assert!(text.contains("Nothing from this call ran"), "{text}");
}

/// Neither kind of unknown may read as a failure worth retrying: nothing is
/// rolled back, so a second run of something that happened is a second
/// effect.
#[test]
fn an_unknown_outcome_says_not_to_run_it_again() {
    let exited = all_shown(
        vec![],
        &Outcome::Unknown(Unknown::Exited {
            id: exec_id(5),
            cause: "its process exited (exit status: 3)".into(),
        }),
        WIDE,
    );
    assert!(exited.contains("execution 5 is unknown"), "{exited}");
    assert!(exited.contains("exit status: 3"), "{exited}");
    assert!(exited.contains("rather than running it again"), "{exited}");

    let unresolved = all_shown(
        vec![],
        &Outcome::Unknown(Unknown::Unresolved { id: exec_id(6) }),
        WIDE,
    );
    assert!(
        unresolved.contains("execution 6 is unknown"),
        "{unresolved}"
    );
    assert!(unresolved.contains("may still be running"), "{unresolved}");
    assert!(unresolved.contains("Do not run it again"), "{unresolved}");
}

/// A result nobody was waiting for is reported with the current one, and
/// labeled, so the model can tie it to the execution it was told was unknown.
#[test]
fn a_late_result_says_whose_it_is_and_how_it_ended() {
    let late = [Late {
        id: exec_id(3),
        outcome: ok("finally\n"),
    }];
    assert_eq!(
        all_shown(late.to_vec(), &ok("now\n"), WIDE),
        "[execution 3, whose call stopped waiting for it, has since finished: it ran to \
         completion]\n\
         [this call]\n\
         now\n\
         [execution 3]\n\
         finally\n"
    );
}

/// Cutting a result to fit keeps how every execution in it ended. The status
/// is the only sign an execution raised or must not be re-run, and cutting
/// the tail of the text would take the traceback, and that sign, with it.
///
/// Eight executions' statuses fill about 730 of 1024 bytes: more than a cut
/// that kept only the head would leave before its 370-byte marker.
#[test]
fn a_cut_result_still_says_how_every_execution_ended() {
    let late: Vec<Late> = (1..=7)
        .map(|n| Late {
            id: exec_id(n),
            outcome: raised(&"y".repeat(4000), &format!("ValueError: late {n}")),
        })
        .collect();
    let text = all_shown(
        late.to_vec(),
        &raised(&"x".repeat(4000), "RuntimeError: failed"),
        1024,
    );
    assert!(text.len() <= 1024, "{} bytes", text.len());
    assert!(
        text.starts_with("[this code raised RuntimeError: failed]\n"),
        "{text}"
    );
    for n in 1..=7 {
        assert!(
            text.contains(&format!(
                "has since finished: it raised ValueError: late {n}]"
            )),
            "late {n}: {text}"
        );
    }

    let exited = all_shown(
        vec![],
        &Outcome::Unknown(Unknown::Exited {
            id: exec_id(5),
            cause: "z".repeat(100_000).into(),
        }),
        1024,
    );
    assert!(exited.len() <= 1024, "{} bytes", exited.len());
    assert!(exited.contains("rather than running it again"), "{exited}");
}

/// Late statuses that do not fit are neither cut mid-line nor dropped. Those
/// that fit are shown whole, in order; the rest are counted and handed back,
/// and the next rendering shows them.
#[test]
fn late_statuses_past_the_ceiling_are_counted_and_handed_back() {
    let late: Vec<Late> = (1..=3)
        .map(|n| Late {
            id: exec_id(n),
            outcome: raised("", &format!("ValueError: {}", n.to_string().repeat(400))),
        })
        .collect();
    let (text, unreported) = render(late, &ok("now\n"), Waited::default(), 1024);
    assert!(text.len() <= 1024, "{} bytes", text.len());
    assert_eq!(unreported.len(), 1, "{text}");
    assert_eq!(unreported[0].id, exec_id(3));
    for n in 1..=2 {
        let line =
            format!("[execution {n}, whose call stopped waiting for it, has since finished: ");
        let at = text
            .find(&line)
            .unwrap_or_else(|| panic!("execution {n}: {text}"));
        assert!(text[at..].contains("]\n"), "a whole line for {n}: {text}");
    }
    assert!(
        text.contains("[1 more results that arrived late will be reported with a later call]"),
        "{text}"
    );

    let (next, rest) = render(unreported, &ok("later\n"), Waited::default(), 1024);
    assert!(rest.is_empty());
    assert!(
        next.starts_with("[execution 3, whose call stopped waiting for it, has since finished"),
        "{next}"
    );
}

/// Through the tool: what one result has no room for leads the next, and
/// every late result is reported exactly once.
#[tokio::test]
async fn the_tool_reports_every_late_result_across_calls() {
    let late: Vec<Late> = (101..=103)
        .map(|n| Late {
            id: exec_id(n),
            outcome: raised("", &format!("ValueError: {}", "z".repeat(400))),
        })
        .collect();
    let tool = tool_over(start_on_host().await).with_unreported(late);
    let mut reported = String::new();
    for _ in 0..2 {
        let text = within(tool.call(
            &mut ToolContext::new(),
            tool::Args {
                source: "None".into(),
            },
        ))
        .await
        .expect("the call runs")
        .render();
        assert!(text.len() <= 1024, "{} bytes", text.len());
        reported.push_str(&text);
    }
    for n in 101..=103 {
        assert_eq!(
            reported
                .matches(&format!(
                    "[execution {n}, whose call stopped waiting for it, has since finished: \
                     it raised ValueError: "
                ))
                .count(),
            1,
            "execution {n} is reported once: {reported}"
        );
    }
}

#[test]
fn truncation_leaves_a_result_at_the_ceiling_alone() {
    let exact = "a".repeat(1024);
    assert_eq!(truncate_for_llm(&exact, 1024), exact);
    assert_eq!(truncate_for_llm("", 1024), "");
}

#[test]
fn truncation_cuts_on_a_character_boundary() {
    let input = format!("{}{}", "a".repeat(900), "🙂".repeat(200));
    let output = truncate_for_llm(&input, 1024);
    assert!(output.len() <= 1024, "{}", output.len());
    assert!(output.contains("[outrig: tool result truncated]"));
}

// ---------------------------------------------------------------------------- the ceiling

/// A candidate on an Anthropic provider, with only the fields `anthropic_model`
/// reads.
fn anthropic_candidate(identifier: &str, max_tokens: Option<u32>) -> ResolvedCandidate {
    ResolvedCandidate {
        model_name: identifier.to_string(),
        model_identifier: identifier.to_string(),
        provider_name: "claude".to_string(),
        provider: ResolvedProvider::Messages {
            base_url: "http://127.0.0.1:1".to_string(),
            api_key: KEY.into(),
            request_timeout_secs: None,
            retry_budget_secs: None,
            role_alternation: RoleAlternation::Relaxed,
        },
        max_tokens,
        context_window: None,
        reported_window: None,
    }
}

/// The ceiling handed back is the one in force, not just one the config named:
/// rig's published ceiling fills in and caps, and outrig's fallback fills in
/// where rig publishes none.
#[test]
fn the_ceiling_handed_back_is_the_one_in_force() {
    let ceiling = |identifier: &str, configured| {
        anthropic_model(
            AnthropicConfig::new(KEY).with_base_url("http://127.0.0.1:1"),
            DynHttpClient::new(RetryingHttpClient::default()),
            &anthropic_candidate(identifier, configured),
        )
        .1
    };

    assert_eq!(ceiling(MODEL, None), MODEL_CEILING);
    assert_eq!(
        ceiling(UNRECOGNIZED_MODEL, None),
        ANTHROPIC_FALLBACK_MAX_TOKENS
    );
    assert_eq!(ceiling(MODEL, Some(8_192)), 8_192);
    assert_eq!(ceiling(MODEL, Some(999_999)), MODEL_CEILING);
}

/// The ceiling building settles is the one that reached the wire, including
/// when it is not the configured one. This is what makes it worth reading
/// outside construction.
#[tokio::test]
async fn the_reported_ceiling_is_the_one_on_the_wire() {
    for (var, identifier, keys, expected) in [
        (
            "OUTRIG_TEST_AGENT_CEILING_CLAMPED",
            MODEL,
            "max-tokens = 999999",
            MODEL_CEILING,
        ),
        (
            "OUTRIG_TEST_AGENT_CEILING_FALLBACK",
            UNRECOGNIZED_MODEL,
            "",
            ANTHROPIC_FALLBACK_MAX_TOKENS,
        ),
    ] {
        let (mut agent, mut requests) =
            agent_over(var, identifier, keys, vec![text_reply("ok")]).await;
        let head = agent
            .primary()
            .agent
            .model
            .budgets()
            .next()
            .expect("a head");
        assert_eq!(head.max_tokens, Some(expected), "{identifier}");
        round(&mut agent, "hi").await;
        let recorded = mock_http::drain(&mut requests);
        assert_eq!(
            recorded[0].body["max_tokens"],
            json!(expected),
            "{identifier}"
        );
    }
}

// ---------------------------------------------------------------------------- caching

/// Every call asks Anthropic to cache the growing conversation, with separate
/// breakpoints for the tools and system prompt that survive a history cut.
#[tokio::test]
async fn an_anthropic_call_asks_for_prompt_caching() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_PROMPT_CACHING",
        MODEL,
        "",
        vec![text_reply("first"), text_reply("second")],
    )
    .await;
    round(&mut agent, "hi").await;
    round(&mut agent, "and then?").await;

    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 2, "one call per round: {recorded:#?}");
    for request in &recorded {
        assert_prompt_caching(request);
    }
}

/// The moving marker and both static breakpoints, at the default TTL.
fn assert_prompt_caching(request: &RecordedRequest) {
    let ephemeral = json!({ "type": "ephemeral" });
    let body = &request.body;
    assert_eq!(body["cache_control"], ephemeral, "{body:#}");
    let tools = body["tools"].as_array().expect("tool definitions");
    assert_eq!(
        tools.last().expect("a tool")["cache_control"],
        ephemeral,
        "{body:#}",
    );
    let system = body["system"].as_array().expect("system blocks");
    assert_eq!(
        system.last().expect("a system block")["cache_control"],
        ephemeral,
        "{body:#}",
    );
    assert_eq!(
        body.to_string().matches("\"cache_control\"").count(),
        3,
        "{body:#}"
    );
}

// ---------------------------------------------------------------------------- resolution

/// Two providers, each keyed by `{vars}_FIRST` and `{vars}_SECOND`, and an
/// alias over a model on each. `vars` is the test's own prefix.
fn two_provider_config(vars: &str, agent_keys: &str) -> Config {
    load(&format!(
        r#"
default-model = "head"

[providers.first]
style    = "messages"
base-url = "http://127.0.0.1:1"
api-key  = "${{{vars}_FIRST}}"

[providers.second]
style    = "chat-completions"
base-url = "http://127.0.0.1:2"
api-key  = "${{{vars}_SECOND}}"

[models.head]
provider   = "first"
identifier = "claude-head"

[models.tail]
provider   = "second"
identifier = "gpt-tail"

[models.chain]
alias = ["head", "tail"]

[agents.coding]
{agent_keys}
"#
    ))
}

fn with_both_keys<T>(vars: &str, f: impl FnOnce() -> T) -> T {
    with_key(&format!("{vars}_FIRST"), || {
        with_key(&format!("{vars}_SECOND"), f)
    })
}

/// A resolver holding both keys `vars` names, as [`with_both_keys`] sets them.
fn both_keys(vars: &str) -> impl Fn(&str) -> Option<String> + Send + Sync + 'static {
    let names = [format!("{vars}_FIRST"), format!("{vars}_SECOND")];
    move |name: &str| {
        names
            .iter()
            .any(|known| known == name)
            .then(|| KEY.to_string())
    }
}

#[test]
fn an_agentless_session_takes_the_default_model_and_the_default_limits() {
    let vars = "OUTRIG_TEST_AGENT_RESOLVE_AGENTLESS";
    let cfg = two_provider_config(vars, "");
    let resolved =
        with_both_keys(vars, || resolve_agent(&cfg, None, None, &EnvSecrets)).expect("resolves");
    assert_eq!(resolved.head().model_name, "head");
    assert_eq!(resolved.preamble, None);
    assert_eq!(
        resolved.tool_result_max_bytes,
        crate::config::DEFAULT_TOOL_RESULT_MAX_BYTES as usize
    );
}

#[test]
fn a_model_override_wins_over_the_agent_and_the_default() {
    let vars = "OUTRIG_TEST_AGENT_RESOLVE_OVERRIDE";
    let cfg = two_provider_config(vars, "model = \"head\"");
    let resolved = with_both_keys(vars, || {
        resolve_agent(&cfg, Some("coding"), Some("tail"), &EnvSecrets)
    })
    .expect("resolves");
    assert_eq!(resolved.head().model_identifier, "gpt-tail");
    assert!(matches!(
        resolved.head().provider,
        ResolvedProvider::ChatCompletions { .. }
    ));
}

/// A model is called with its own `style`, else its provider's: on a provider
/// of each style, a row that sets none resolves as it always did, and a row
/// that sets one resolves to that one -- at the provider's `base-url`, with
/// its key.
#[test]
fn a_model_resolves_to_its_own_style_else_its_providers() {
    let var = "OUTRIG_TEST_AGENT_RESOLVE_MODEL_STYLE";
    let addr: std::net::SocketAddr = "127.0.0.1:9".parse().unwrap();
    for provider_style in Style::ALL {
        for own in std::iter::once(None).chain(Style::ALL.map(Some)) {
            let keys = own.map_or(String::new(), |style| {
                format!("style = \"{}\"", style.name())
            });
            let cfg = config_in(provider_style, addr, var, MODEL, &keys, "");
            let resolved = resolve_agent(&cfg, None, None, &keyed(var)).expect("resolves");
            let (style, base_url, api_key) = match &resolved.head().provider {
                ResolvedProvider::ChatCompletions {
                    base_url, api_key, ..
                } => (Style::ChatCompletions, base_url, api_key),
                ResolvedProvider::Responses {
                    base_url, api_key, ..
                } => (Style::Responses, base_url, api_key),
                ResolvedProvider::Messages {
                    base_url, api_key, ..
                } => (Style::Messages, base_url, api_key),
            };
            let case = format!("a {provider_style:?} provider's model setting {own:?}");
            assert_eq!(style, own.unwrap_or(provider_style), "{case}");
            assert_eq!(base_url, &format!("http://{addr}"), "{case}");
            assert_eq!(api_key.expose(), KEY, "{case}");
        }
    }
}

#[test]
fn an_unknown_agent_names_the_ones_that_exist() {
    let vars = "OUTRIG_TEST_AGENT_RESOLVE_UNKNOWN";
    let cfg = two_provider_config(vars, "");
    let err = with_both_keys(vars, || {
        resolve_agent(&cfg, Some("nope"), None, &EnvSecrets)
    })
    .expect_err("an unknown agent does not resolve");
    assert!(
        matches!(
            &err,
            AgentError::Resolve(LlmResolveError::UnknownAgent { known, .. }) if known == "coding"
        ),
        "{err}"
    );
}

/// `check` is `start`'s resolution with nothing started: it passes what
/// `start` would run and fails, with the same error, on what `start` would
/// refuse.
#[tokio::test]
async fn check_agrees_with_start() {
    let vars = "OUTRIG_TEST_AGENT_CHECK";
    let cfg = two_provider_config(vars, "");
    SessionBuilder::new(cfg.clone(), Some("coding"), None)
        .secrets(both_keys(vars))
        .check()
        .unwrap_or_else(|e| panic!("{e}"));

    // Read from the environment, where the key is unset.
    let unset = SessionBuilder::new(cfg, Some("coding"), Some("head")).secrets(EnvSecrets);
    let checked = unset.check().expect_err("the key is unset").to_string();
    let started = unset
        .start_on_host()
        .await
        .err()
        .expect("the key is unset")
        .to_string();
    assert_eq!(checked, started);
    assert!(checked.contains(&format!("{vars}_FIRST")), "{checked}");
}

/// The models an agent's resolution kept, in order.
fn names(resolved: &super::resolve::ResolvedAgent) -> Vec<&str> {
    resolved
        .candidates
        .iter()
        .map(|candidate| candidate.model_name.as_str())
        .collect()
}

/// An alias resolves to every one of its models this build can reach, in
/// order -- the chain a failed call moves along. One whose key is unset is
/// left out rather than tried, and when none can be reached the error names
/// each and why.
#[test]
fn an_alias_resolves_to_each_reachable_model_in_order() {
    let vars = "OUTRIG_TEST_AGENT_RESOLVE_ALIAS";
    let cfg = two_provider_config(vars, "");
    let both = with_both_keys(vars, || {
        resolve_agent(&cfg, None, Some("chain"), &EnvSecrets)
    })
    .expect("resolves");
    assert_eq!(names(&both), ["head", "tail"]);

    let second = format!("{vars}_SECOND");
    let tail_only = with_key(&second, || {
        resolve_agent(&cfg, None, Some("chain"), &EnvSecrets)
    });
    assert_eq!(names(&tail_only.expect("resolves")), ["tail"]);

    let err = resolve_agent(&cfg, None, Some("chain"), &EnvSecrets).expect_err("no key is set");
    let rendered = err.to_string();
    assert!(
        rendered.contains("no usable model for alias \"chain\"")
            && rendered.contains(&format!("{vars}_FIRST"))
            && rendered.contains(&second),
        "{rendered}"
    );
}

// ---------------------------------------------------------------------------- the event log

/// Where an event of `kind` is among `kinds`, the first after `from`.
fn at(kinds: &[String], kind: &str, from: usize) -> usize {
    kinds[from..]
        .iter()
        .position(|k| k == kind)
        .map(|n| n + from)
        .unwrap_or_else(|| panic!("no {kind} after event {from}"))
}

/// Identical source in a single batch is joined by the provider's ids, not text.
#[tokio::test]
async fn identical_submissions_name_their_own_tool_calls() {
    let dir = tempfile::tempdir().expect("a log dir");
    let (mut agent, _requests) = agent_with(
        events::opened(dir.path()).await,
        Style::Messages,
        "OUTRIG_TEST_EXEC_CALL_CORRELATION",
        MODEL,
        "",
        "",
        vec![
            Style::Messages.batch(&[
                ("toolu_first", "print('same')"),
                ("toolu_second", "print('same')"),
            ]),
            text_reply("done"),
        ],
    )
    .await;
    assert_eq!(round(&mut agent, "run twice").await, "done");
    shut_down(agent).await;
    let records = events::recorded(dir.path());
    let submitted = events::of_kind(&records, "exec.submitted");
    assert_eq!(submitted.len(), 2);
    assert_eq!(submitted[0]["source"], submitted[1]["source"]);
    assert_ne!(submitted[0]["execid"], submitted[1]["execid"]);
    assert_eq!(submitted[0]["call"], "toolu_first");
    assert_eq!(submitted[1]["call"], "toolu_second");
    let turns = events::of_kind(&records, "turn.committed");
    let calls: Vec<_> = turns
        .iter()
        .flat_map(|turn| turn["messages"].as_array().expect("messages"))
        .filter(|message| message["role"] == "assistant")
        .flat_map(|message| message["parts"].as_array().expect("parts"))
        .filter(|part| part["type"] == "tool_call")
        .map(|part| part["id"].clone())
        .collect();
    assert_eq!(
        calls,
        submitted
            .iter()
            .map(|event| event["call"].clone())
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn a_submission_without_a_provider_id_records_null_call() {
    let dir = tempfile::tempdir().expect("a log dir");
    let (mut agent, _requests) = agent_with(
        events::opened(dir.path()).await,
        Style::Messages,
        "OUTRIG_TEST_EXEC_NO_CALL_ID",
        MODEL,
        "",
        "",
        vec![submit("", "print('no id')"), text_reply("done")],
    )
    .await;
    assert_eq!(round(&mut agent, "run").await, "done");
    shut_down(agent).await;
    let records = events::recorded(dir.path());
    let submitted = events::of_kind(&records, "exec.submitted");
    assert_eq!(submitted.len(), 1);
    assert_eq!(submitted[0].get("call"), Some(&serde_json::Value::Null));
    let turns = events::of_kind(&records, "turn.committed");
    let call = turns
        .iter()
        .flat_map(|turn| turn["messages"].as_array().expect("messages"))
        .filter(|message| message["role"] == "assistant")
        .flat_map(|message| message["parts"].as_array().expect("parts"))
        .find(|part| part["type"] == "tool_call")
        .expect("the turn retains the tool call");
    assert_eq!(call["issued"], true);
    assert!(!call["id"].as_str().expect("a rig-local id").is_empty());
}

/// What the agent did, in the order it did it, read back from the file it is
/// in by the time `shutdown` returns: a parseable stream whose records are
/// numbered by their place in it, carrying the standard attributes and
/// nothing else. The agent's taking a message, its promotion, and its reply
/// each land between its code going to run and its code's result, and the
/// promoted turn is carried by the call after it, as promoted.
#[tokio::test]
async fn a_recorded_session_is_the_agents_timeline() {
    let dir = tempfile::tempdir().expect("a log dir");
    let (mut agent, _requests) = agent_with(
        events::opened(dir.path()).await,
        Style::Messages,
        "OUTRIG_TEST_AGENT_EVENTS_TIMELINE",
        MODEL,
        "",
        "max-tokens = 4096",
        vec![
            text_reply("first"),
            submit(
                "toolu_1",
                "d = await runtime.channels['user'].receive()\n\
                 runtime.context.promote(0)\n\
                 await runtime.channels['user'].send('got ' + d.body)",
            ),
            text_reply("done"),
        ],
    )
    .await;
    assert_eq!(round(&mut agent, "hello").await, "first");
    assert_eq!(round(&mut agent, "promote").await, "done");
    let user = agent.user_channel().expect("a primary agent");
    assert_eq!(
        within(user.receive()).await.as_deref(),
        Some("got hello"),
        "the agent's reply"
    );
    shut_down(agent).await;

    // Read at once: what shutdown returned after is in the file.
    let records = events::recorded(dir.path());
    let kinds = events::kinds(&records);
    // The producer precedes the session's own states: starting, and the
    // report's last; built-in channel attachment precedes the agent's start, which stops before
    // the report.
    assert_eq!(kinds.first().map(String::as_str), Some("session.producer"));
    assert_eq!(
        records[0]["data"],
        json!({
            "name": "outrig", "version": env!("CARGO_PKG_VERSION"),
            "schema": crate::harness::event::SCHEMA, "task": null,
        })
    );
    assert_eq!(records[1]["data"], json!({"state": "starting"}));
    assert_eq!(
        kinds
            .iter()
            .find(|kind| !kind.starts_with("session.") && *kind != "channel.attached"),
        Some(&"agent.started".to_string())
    );
    assert_eq!(
        kinds[kinds.len() - 3..],
        ["agent.stopped", "session.report", "session.state"]
    );
    assert_eq!(
        records.last().expect("a record")["data"],
        json!({"state": "reported"})
    );
    for (n, record) in records.iter().enumerate() {
        assert_eq!(record["id"], (n + 1).to_string(), "{record}");
        assert_eq!(record["specversion"], "1.0");
        assert_eq!(record["source"], events::TEST_SOURCE);
        assert_eq!(record["datacontenttype"], "application/json");
        let mut keys: Vec<&str> = record
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        // Only an event about the session, or the interpreter every agent
        // shares, names no agent.
        let kind = &kinds[n];
        let shared = kind.starts_with("session.")
            || kind.starts_with("interpreter.")
            || kind == "output.unattributed";
        let mut expected = vec![
            "data",
            "datacontenttype",
            "id",
            "source",
            "specversion",
            "subject",
            "time",
            "type",
        ];
        if shared {
            expected.retain(|key| *key != "subject");
        }
        assert_eq!(keys, expected, "{record}");
    }

    let instructions = events::of_kind(&records, "model.instructions");
    assert_eq!(instructions[0]["max_tokens"], 4096, "the ceiling in force");
    assert_eq!(instructions[0]["tools"][0]["name"], tool::NAME);
    assert_eq!(
        events::of_kind(&records, "round.started"),
        [
            &json!({"round": 1, "requests": null}),
            &json!({"round": 2, "requests": null})
        ]
    );

    // The second round, in order.
    let submitted = at(&kinds, "exec.submitted", 0);
    let took = at(&kinds, "message.received", submitted);
    let promoted = at(&kinds, "context.promoted", took);
    let replied = at(&kinds, "message.sent", promoted);
    let completed = at(&kinds, "exec.completed", replied);
    let call = at(&kinds, "model.call", completed);
    let ended = at(&kinds, "model.round.completed", call);
    assert!(submitted < took && took < promoted && promoted < replied);
    assert!(replied < completed && completed < call && call < ended);
    assert_eq!(records[promoted]["data"], json!({"turns": [0]}));
    assert_eq!(records[completed]["data"]["status"], "ok");
    assert!(
        records[call]["data"]["carried"]
            .as_array()
            .expect("carried")
            .contains(&json!({"turn": 0, "why": "promoted"})),
        "{}",
        records[call]["data"]
    );

    // The user's message, by the id it was sent under, taken by the agent's
    // code; the agent's reply, taken by the user.
    let sent = events::of_kind(&records, "message.sent");
    let received = events::of_kind(&records, "message.received");
    assert_eq!(sent.len(), 3, "two posts and a reply: {sent:#?}");
    let hello = sent
        .iter()
        .find(|m| m["body"] == "hello")
        .expect("the first post");
    assert_eq!(hello["from"], "user");
    assert_eq!(hello["to"], "agent/primary");
    assert_eq!(
        records[took]["data"],
        json!({"message": hello["message"], "channel": "user", "from": "user", "to": "agent/primary", "execid": records[submitted]["data"]["execid"]})
    );
    let reply = sent
        .iter()
        .find(|m| m["body"] == "got hello")
        .expect("the reply");
    assert!(
        received.contains(&&json!({
            "message": reply["message"],
            "execid": null,
            "channel": "user",
            "from": "agent/primary",
            "to": "user",
        })),
        "{received:#?}"
    );
}

/// What a round used is what the provider reported: each call's tokens from
/// the response rig hands the hook, the round's from rig's `usage`, which the
/// loop used to drop. A round's high-water input is the largest a call
/// reported.
#[tokio::test]
async fn token_usage_is_what_the_provider_reported() {
    let dir = tempfile::tempdir().expect("a log dir");
    let (mut agent, _requests) = agent_with(
        events::opened(dir.path()).await,
        Style::Messages,
        "OUTRIG_TEST_AGENT_EVENTS_USAGE",
        MODEL,
        "",
        "max-tokens = 4096",
        vec![
            submit("toolu_1", "1").usage(json!({
                "input_tokens": 100,
                "output_tokens": 10,
                "cache_read_input_tokens": 50,
            })),
            text_reply("done").usage(json!({"input_tokens": 300, "output_tokens": 20})),
        ],
    )
    .await;
    round(&mut agent, "count").await;
    shut_down(agent).await;

    let records = events::recorded(dir.path());
    let ended = events::of_kind(&records, "model.round.completed");
    let usage = |input, output, total, cached| {
        json!({
            "input_tokens": input,
            "output_tokens": output,
            "total_tokens": total,
            "cached_input_tokens": cached,
            "cache_creation_input_tokens": 0,
            "reasoning_tokens": 0,
        })
    };
    assert_eq!(
        *ended[0],
        json!({
            "round": 1,
            "stopped": null,
            // Anthropic reports what it read from its cache apart from
            // `input_tokens`; rig counts it in, as OpenAI's does.
            "usage": usage(450, 30, 480, 50),
            "calls": [
                {
                    "index": 0,
                    "model": "sonnet",
                    "call_id": 1,
                    "attempt_id": 1,
                    "usage": usage(150, 10, 160, 50),
                },
                {
                    "index": 1,
                    "model": "sonnet",
                    "call_id": 2,
                    "attempt_id": 2,
                    "usage": usage(300, 20, 320, 0),
                },
            ],
            "attempts": [1, 2],
            "input_tokens_max": 300,
            "descendants": [],
            "total": usage(450, 30, 480, 50),
        })
    );
}

/// What the `model.call` manifest `call` says its call sent, from `turns`, the
/// committed turns' messages as the log recorded them: each carried turn, then
/// the opening the call held.
fn rebuilt(
    turns: &[Vec<rig::completion::Message>],
    call: &serde_json::Value,
) -> Vec<rig::completion::Message> {
    let place = |value: &serde_json::Value, key: &str| {
        usize::try_from(value[key].as_u64().expect("a place")).expect("a place fits")
    };
    let left_out: Vec<(usize, usize, usize)> = call["left_out"]
        .as_array()
        .expect("left_out")
        .iter()
        .map(|part| {
            (
                place(part, "turn"),
                place(part, "message"),
                place(part, "part"),
            )
        })
        .collect();
    let mut messages: Vec<rig::completion::Message> = call["carried"]
        .as_array()
        .expect("carried")
        .iter()
        .flat_map(|chosen| {
            let turn = place(chosen, "turn");
            let mut messages = turns[turn].clone();
            // Replace original results before overlaying retained instances.
            // Work on base indices, before as_sent can omit whole messages.
            if let Some(refused) = call["refused"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|r| place(r, "turn") == turn)
            {
                for message in &mut messages {
                    if let rig::completion::Message::User { content } = message {
                        for part in content {
                            if let rig::completion::message::UserContent::ToolResult(result) = part
                            {
                                result.content =
                                    vec![rig::completion::message::ToolResultContent::text(
                                        refused["notice"].as_str().unwrap(),
                                    )];
                            }
                        }
                    }
                }
            }
            for instance in call["retained"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|i| place(i, "turn") == turn)
            {
                let rig::completion::Message::User { content } =
                    &mut messages[place(instance, "message")]
                else {
                    panic!("retained placement")
                };
                let text = instance["text"].as_str().unwrap();
                match content.last_mut() {
                    Some(rig::completion::message::UserContent::ToolResult(result)) => result
                        .content
                        .push(rig::completion::message::ToolResultContent::text(text)),
                    Some(rig::completion::message::UserContent::Text(part)) => {
                        part.text.push_str("\n\n");
                        part.text.push_str(text);
                    }
                    _ => content.push(rig::completion::message::UserContent::text(text)),
                }
            }
            as_sent(turn, &messages, &left_out)
        })
        .collect();
    if !call["opening"].is_null() {
        messages.push(from_log(&call["opening"]));
    }
    messages
}

/// Each committed turn's messages, as `records` holds them, read back into
/// rig's form.
fn logged_turns(records: &[serde_json::Value]) -> Vec<Vec<rig::completion::Message>> {
    events::of_kind(records, "turn.committed")
        .iter()
        .map(|turn| {
            turn["messages"]
                .as_array()
                .expect("a turn's messages")
                .iter()
                .map(from_log)
                .collect()
        })
        .collect()
}

/// A message as the log records it, in OutRig's own form, read back into
/// rig's.
fn from_log(message: &serde_json::Value) -> rig::completion::Message {
    let message = serde_json::from_value(message.clone()).expect("OutRig's form of a message");
    super::conversation::message_in(&message).expect("a message rig holds")
}

/// Every `model.call` in `records` rebuilds, from the log alone, what its
/// model received: `received` gives each model's row, its provider's style,
/// and the requests its mock recorded, in order, and each call is matched with
/// the next request to the model its budget names.
fn each_call_rebuilds(
    records: &[serde_json::Value],
    received: &[(&str, Style, &[RecordedRequest])],
) {
    let turns = logged_turns(records);
    let mut next = vec![0; received.len()];
    for call in events::of_kind(records, "model.call") {
        let model = call["budget"]["model"].as_str().expect("a model");
        let at = received
            .iter()
            .position(|(name, ..)| *name == model)
            .unwrap_or_else(|| panic!("no requests to {model}"));
        let (_, style, requests) = received[at];
        let request = &requests[next[at]];
        next[at] += 1;
        assert_eq!(
            on_the_wire_as(
                style,
                request.body["model"].as_str().expect("model"),
                rebuilt(&turns, call)
            ),
            conversation(style, request),
            "call {} to {model}: {call:#}",
            call["call"]
        );
    }
    for ((model, _, requests), used) in received.iter().zip(next) {
        assert_eq!(used, requests.len(), "a manifest for each call to {model}");
    }
}

/// The log alone rebuilds what each call sent the provider: every committed
/// turn's messages, in OutRig's own form, and each call's manifest naming which
/// it carried. Exercised across every cut the view makes, through each
/// adapter, against what the mock received.
#[tokio::test]
async fn each_call_is_rebuilt_from_the_event_log_alone() {
    for style in Style::ALL {
        let dir = tempfile::tempdir().expect("a log dir");
        let var = format!(
            "OUTRIG_TEST_AGENT_EVENTS_REBUILD_{}",
            style.name().to_uppercase().replace('-', "_")
        );
        let (agent, recorded, _) = every_cut_recorded(style, &var, Some(dir.path())).await;
        shut_down(agent).await;

        let records = events::recorded(dir.path());
        let mut turns: Vec<Vec<rig::completion::Message>> = Vec::new();
        let mut calls = 0;
        for (kind, record) in events::kinds(&records).iter().zip(&records) {
            let data = &record["data"];
            match kind.as_str() {
                "turn.committed" => {
                    assert_eq!(data["turn"], turns.len(), "{style:?}: turns in order");
                    turns.push(
                        data["messages"]
                            .as_array()
                            .expect("a turn's messages")
                            .iter()
                            .map(from_log)
                            .collect(),
                    );
                }
                "model.call" => {
                    assert_eq!(data["call"], calls, "{style:?}");
                    assert_eq!(
                        on_the_wire(style, rebuilt(&turns, data)),
                        conversation(style, &recorded[calls]),
                        "{style:?} call {calls}: {data:#}"
                    );
                    calls += 1;
                }
                _ => {}
            }
        }
        assert_eq!(calls, recorded.len(), "{style:?}: a manifest a call");

        let preamble = events::of_kind(&records, "model.instructions")[0]["preamble"]
            .as_str()
            .expect("a preamble")
            .to_string();
        let sent = match style {
            Style::Messages => system_prompt(&recorded[0]),
            Style::ChatCompletions | Style::Responses => {
                text_of(&messages(&recorded[0])[0]["content"])
            }
        };
        assert_eq!(
            preamble, sent,
            "{style:?}: the system prompt every call carries"
        );
        let kinds = events::kinds(&records);
        for kind in ["context.promoted", "model.round.dropped"] {
            assert!(kinds.iter().any(|k| k == kind), "{style:?}: {kind}");
        }
    }
}

/// Unless the session is asked to record, there is no log: not an empty one,
/// no file at all, and nothing a whole session does writes one. Asked to, it
/// records under its own id, and a second recording in one log is refused.
#[tokio::test]
async fn with_events_off_no_log_is_written() {
    let dir = tempfile::tempdir().expect("a log dir");
    let var = "OUTRIG_TEST_AGENT_EVENTS_OFF";
    let (addr, _requests) =
        mock_http::start(vec![submit("toolu_1", "print(1)"), text_reply("done")]).await;
    let cfg = config(addr, var, MODEL, "max-tokens = 4096");
    let session = || {
        SessionBuilder::new(cfg.clone(), Some("coding"), None)
            .secrets(keyed(var))
            .log_in(dir.path())
    };
    let mut agent = session()
        .start_on_host()
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    round(&mut agent, "go").await;
    shut_down(agent).await;
    assert_eq!(
        std::fs::read_dir(dir.path()).expect("list").count(),
        0,
        "nothing in the log directory"
    );

    let agent = session()
        .record_events()
        .start_on_host()
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    shut_down(agent).await;
    let records = events::recorded(dir.path());
    assert_eq!(records[0]["source"], events::TEST_SOURCE);
    events::released(dir.path()).await;

    // A session started again on the log would repeat those events' `source`
    // and ids, so its start is refused instead.
    let again = session()
        .record_events()
        .start_on_host()
        .await
        .err()
        .expect("a second recording in one log")
        .to_string();
    assert!(again.contains("already holds a recording"), "{again}");
}

/// A round that fails says so, with what it used; one that is dropped says so
/// too; and a result cut to fit says how much was cut.
#[tokio::test]
async fn failed_dropped_and_truncated_are_recorded() {
    let dir = tempfile::tempdir().expect("a log dir");
    let (events, mut submitted) = watched(Some(dir.path())).await;
    let (mut agent, _requests) = agent_with(
        events,
        Style::Messages,
        "OUTRIG_TEST_AGENT_EVENTS_ENDINGS",
        MODEL,
        "",
        "max-tokens = 4096\ntool-result-max = 1024",
        vec![
            failure(500),
            submit("toolu_big", "print('x' * 5000)"),
            text_reply("cut"),
            submit("toolu_slow", "import time\ntime.sleep(1)"),
            text_reply("never"),
        ],
    )
    .await;
    post(&agent, "fail").await;
    within(agent.round()).await.expect_err("the call failed");
    assert_eq!(round(&mut agent, "big").await, "cut");
    submissions(&mut submitted);
    dropped_round(&mut agent, "slow", next_submission(&mut submitted)).await;
    shut_down(agent).await;

    let records = events::recorded(dir.path());
    let failed = events::of_kind(&records, "model.round.failed");
    assert_eq!(failed.len(), 1, "{failed:#?}");
    assert!(
        failed[0]["error"]
            .as_str()
            .expect("an error")
            .contains("a model call failed"),
        "{}",
        failed[0]
    );
    let truncated = events::of_kind(&records, "tool.result.truncated");
    assert_eq!(truncated.len(), 1, "{truncated:#?}");
    assert!(truncated[0]["size"].as_u64().expect("a size") > 5000);
    assert!(truncated[0]["kept"].as_u64() < truncated[0]["max"].as_u64());
    let dropped = events::of_kind(&records, "model.round.dropped");
    assert_eq!(dropped.len(), 1, "{dropped:#?}");
    assert_eq!(
        dropped[0]["calls"].as_array().expect("calls").len(),
        1,
        "the call that started the slow code"
    );
}

// ---------------------------------------------------------------------------- retry and failover

/// [`agent_with`]'s agent against Anthropic, recording to `events`, with
/// retries on -- thirty seconds of them -- where [`config_in`] turns them off.
async fn retrying_agent(
    var: &str,
    events: Events,
    script: Vec<CannedResponse>,
) -> (
    Session,
    tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
) {
    retrying_agent_in(Style::Messages, var, events, script).await
}

/// [`retrying_agent`] against a provider of `style`.
async fn retrying_agent_in(
    style: Style,
    var: &str,
    events: Events,
    script: Vec<CannedResponse>,
) -> (
    Session,
    tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
) {
    let (addr, requests) = mock_http::start(script).await;
    let mut cfg = config_in(style, addr, var, MODEL, "", "max-tokens = 4096");
    retrying(&mut cfg, "claude");
    (agent_of(&cfg, var, events).await, requests)
}

/// A usage as a `model.attempt` or round record carries it, for a provider
/// that reported input and output tokens and nothing else.
fn usage_json(input: u64, output: u64) -> serde_json::Value {
    json!({
        "input_tokens": input,
        "output_tokens": output,
        "total_tokens": input + output,
        "cached_input_tokens": 0,
        "cache_creation_input_tokens": 0,
        "reasoning_tokens": 0,
    })
}

/// Turn retries on for `cfg`'s provider `provider`: thirty seconds of them.
fn retrying(cfg: &mut Config, provider: &str) {
    match cfg.providers.get_mut(provider) {
        Some(
            LlmProvider::Messages {
                retry_budget_secs, ..
            }
            | LlmProvider::Responses {
                retry_budget_secs, ..
            }
            | LlmProvider::ChatCompletions {
                retry_budget_secs, ..
            },
        ) => *retry_budget_secs = Some(30),
        None => panic!("no provider {provider}"),
    }
}

/// Say in `cfg` that its provider `provider` requires the user's and the
/// model's turns to alternate: `role-alternation = "strict"` on its row.
fn strict(cfg: &mut Config, provider: &str) {
    match cfg.providers.get_mut(provider) {
        Some(
            LlmProvider::Messages {
                role_alternation, ..
            }
            | LlmProvider::Responses {
                role_alternation, ..
            }
            | LlmProvider::ChatCompletions {
                role_alternation, ..
            },
        ) => *role_alternation = Some(RoleAlternation::Strict),
        None => panic!("no provider {provider}"),
    }
}

/// Two models, `head` and `tail`, and the alias `chain` over both, which the
/// session runs. Each is given as its provider's style, that provider's
/// address, and the keys its `[models.<name>]` row carries, and each provider
/// is its own, keyed by `{vars}_FIRST` and `{vars}_SECOND`. The head's
/// provider sets the chain's retry budget, which is none: a failed call moves
/// at once.
fn chain_config(
    vars: &str,
    (head_style, head_url, head_keys): (Style, &str, &str),
    (tail_style, tail_url, tail_keys): (Style, &str, &str),
) -> Config {
    load(&format!(
        r#"
default-model = "chain"

[providers.first]
style             = "{head_style}"
base-url          = "{head_url}"
api-key           = "${{{vars}_FIRST}}"
retry-budget-secs = 0

[providers.second]
style    = "{tail_style}"
base-url = "{tail_url}"
api-key  = "${{{vars}_SECOND}}"

[models.head]
provider   = "first"
identifier = "{MODEL}"
{head_keys}

[models.tail]
provider   = "second"
identifier = "{MODEL}"
{tail_keys}

[models.chain]
alias = ["head", "tail"]
"#,
        head_style = head_style.name(),
        tail_style = tail_style.name(),
    ))
}

/// An agent over `cfg`'s chain and a host-run interpreter, recording to
/// `events`.
async fn chained_agent(vars: &str, events: Events, cfg: &Config) -> Session {
    host_session(cfg, None, None, events)
        .secrets(both_keys(vars))
        .start_on_host()
        .await
        .unwrap_or_else(|e| panic!("{e}"))
}

/// A rate-limited call waits as long as the provider asks, is made again, and
/// the round completes. The retry is recorded, not only announced: the model,
/// the attempt that failed, the wait, and why -- without the provider's body.
#[tokio::test]
async fn a_rate_limited_call_is_retried_and_the_retry_recorded() {
    let dir = tempfile::tempdir().expect("a log dir");
    let (mut agent, mut requests) = retrying_agent(
        "OUTRIG_TEST_AGENT_RETRY_RATE_LIMITED",
        events::opened(dir.path()).await,
        vec![failure(429).header("Retry-After", 1), text_reply("ok")],
    )
    .await;

    let started = std::time::Instant::now();
    assert_eq!(round(&mut agent, "hi").await, "ok");
    let waited = started.elapsed();
    shut_down(agent).await;

    assert!(
        waited >= std::time::Duration::from_millis(950),
        "Retry-After: 1 is honored, not {waited:?}"
    );
    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 2, "{recorded:#?}");
    assert_eq!(
        recorded[0].body, recorded[1].body,
        "a retry replays the call"
    );
    let records = events::recorded(dir.path());
    assert_eq!(
        events::of_kind(&records, "model.retry"),
        [&json!({
            "model": "sonnet",
            "attempt": 1,
            "delay": 1.0,
            "error": "HTTP 429 Too Many Requests",
            "call_id": 1,
            "attempt_id": 1,
        })]
    );
    assert_eq!(
        events::of_kind(&records, "model.call").len(),
        1,
        "a retry resends the view it was assembled, rather than assembling another"
    );
}

/// A transport failure after success headers is still the HTTP loop's:
/// retry the same request, name the cause, and bill only the complete reply.
#[tokio::test]
async fn a_cut_off_body_is_retried_and_recorded() {
    let dir = tempfile::tempdir().expect("a log dir");
    let (mut agent, mut requests) = retrying_agent(
        "OUTRIG_TEST_AGENT_RETRY_CUT_OFF",
        events::opened(dir.path()).await,
        vec![
            text_reply("lost").cut_off().header("Retry-After", 1),
            text_reply("ok"),
        ],
    )
    .await;

    let started = std::time::Instant::now();
    assert_eq!(round(&mut agent, "hi").await, "ok");
    assert!(started.elapsed() >= std::time::Duration::from_secs(1));
    shut_down(agent).await;

    let requests = mock_http::drain(&mut requests);
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body, requests[1].body);
    let records = events::recorded(dir.path());
    let retries = events::of_kind(&records, "model.retry");
    assert_eq!(retries.len(), 1);
    assert_eq!(retries[0]["delay"], 1.0);
    let error = retries[0]["error"].as_str().unwrap();
    assert!(
        error.contains("end of file before message length reached"),
        "{error}"
    );
    let attempts = events::of_kind(&records, "model.attempt");
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["error"], error);
    assert_eq!(attempts[0]["usage"], serde_json::Value::Null);
    assert_eq!(attempts[1]["usage"], usage_json(12, 7));
    assert_eq!(
        events::of_kind(&records, "model.round.completed")[0]["usage"],
        usage_json(12, 7)
    );
    assert_eq!(
        super::ledger::replay(&records)
            .session_total()
            .unwrap()
            .total_tokens,
        19
    );
}

#[tokio::test]
async fn a_cut_off_body_with_retries_disabled_is_not_retried() {
    let dir = tempfile::tempdir().expect("a log dir");
    let (addr, mut requests) =
        mock_http::start(vec![text_reply("lost").cut_off(), text_reply("no")]).await;
    let cfg = config_in(
        Style::Messages,
        addr,
        "OUTRIG_TEST_AGENT_CUT_OFF_ONCE",
        MODEL,
        "",
        "",
    );
    let mut agent = agent_of(
        &cfg,
        "OUTRIG_TEST_AGENT_CUT_OFF_ONCE",
        events::opened(dir.path()).await,
    )
    .await;
    post(&agent, "hi").await;
    let error = within(agent.round())
        .await
        .expect_err("body read fails")
        .to_string();
    assert!(
        error.contains("end of file before message length reached"),
        "{error}"
    );
    shut_down(agent).await;
    assert_eq!(mock_http::drain(&mut requests).len(), 1);
    let records = events::recorded(dir.path());
    assert!(events::of_kind(&records, "model.retry").is_empty());
    assert_eq!(events::of_kind(&records, "model.attempt").len(), 1);
}

/// A `200` rig cannot use is retried below the round: the call is made again
/// with what it carried, so the Python an earlier call ran does not run again.
/// It is recorded as a retry like any other.
#[tokio::test]
async fn an_unusable_response_is_retried_without_running_python_again() {
    let dir = tempfile::tempdir().expect("a log dir");
    let (events, mut submitted) = watched(Some(dir.path())).await;
    let (mut agent, mut requests) = retrying_agent(
        "OUTRIG_TEST_AGENT_RETRY_UNUSABLE",
        events,
        vec![
            submit("toolu_1", "print('ran')"),
            mock_http::unusable(),
            text_reply("done"),
        ],
    )
    .await;

    assert_eq!(round(&mut agent, "run it").await, "done");
    shut_down(agent).await;

    assert_eq!(submissions(&mut submitted), ["print('ran')"]);
    let recorded = mock_http::drain(&mut requests);
    assert_eq!(
        recorded.len(),
        3,
        "the tool call, the unusable reply, the retry"
    );
    assert_eq!(
        recorded[1].body, recorded[2].body,
        "the retried call carries what the unusable one did"
    );
    assert_eq!(tool_result(&recorded[2], "toolu_1"), "ran\n");
    let records = events::recorded(dir.path());
    let retries = events::of_kind(&records, "model.retry");
    assert_eq!(retries.len(), 1, "{retries:#?}");
    assert!(
        retries[0]["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("unusable response")),
        "{}",
        retries[0]
    );

    // The provider billed the unusable response all the same, so its attempt
    // carries what the body said beside the error, and every total counts it.
    let attempts = events::of_kind(&records, "model.attempt");
    assert_eq!(attempts.len(), 3, "{attempts:#?}");
    assert_eq!(attempts[1]["attempt_id"], 2);
    assert!(
        attempts[1]["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("unusable response")),
        "{}",
        attempts[1]
    );
    assert_eq!(attempts[1]["usage"], usage_json(12, 7));
    let ended = events::of_kind(&records, "model.round.completed");
    assert_eq!(ended[0]["usage"], usage_json(36, 21), "all three responses");
    assert_eq!(
        super::ledger::replay(&records)
            .session_total()
            .map(|usage| usage.total_tokens),
        Some(57),
        "the session's total counts what the round's does"
    );
}

/// An unusable response that spends the session's token budget is not tried
/// again: the provider billed it, so the retry it would have had is refused,
/// and the round stops naming `token-budget`, as one the budget stops before a
/// call does.
#[tokio::test]
async fn an_unusable_response_that_spends_the_budget_is_not_retried() {
    let var = "OUTRIG_TEST_AGENT_UNUSABLE_SPENDS_BUDGET";
    let (addr, mut requests) =
        mock_http::start(vec![mock_http::unusable(), text_reply("never sent")]).await;
    let mut cfg = config_in(
        Style::Messages,
        addr,
        var,
        MODEL,
        "",
        "max-tokens = 4096\ntoken-budget = 10",
    );
    retrying(&mut cfg, "claude");
    let mut agent = agent_of(&cfg, var, Events::off()).await;

    let ended = round(&mut agent, "go").await;
    shut_down(agent).await;

    assert!(
        ended.contains("token-budget (10 tokens) is spent"),
        "{ended}"
    );
    assert_eq!(mock_http::drain(&mut requests).len(), 1, "no request after");
}

/// An unusable response is counted from OpenAI's usage object too, and one
/// whose body reported no usage is `null` rather than zero: unknown stays
/// unknown, and the totals count only the attempts that said.
#[tokio::test]
async fn an_unusable_openai_response_is_counted_unless_its_body_reported_no_usage() {
    let dir = tempfile::tempdir().expect("a log dir");
    let (mut agent, _requests) = retrying_agent_in(
        Style::ChatCompletions,
        "OUTRIG_TEST_AGENT_UNUSABLE_OPENAI_USAGE",
        events::opened(dir.path()).await,
        vec![
            Style::ChatCompletions.unusable(),
            Style::ChatCompletions.unusable().without_usage(),
            Style::ChatCompletions.text("done"),
        ],
    )
    .await;

    assert_eq!(round(&mut agent, "go").await, "done");
    shut_down(agent).await;

    let records = events::recorded(dir.path());
    let attempts = events::of_kind(&records, "model.attempt");
    let errored: Vec<_> = attempts
        .iter()
        .map(|attempt| attempt["error"].is_string())
        .collect();
    assert_eq!(errored, [true, true, false], "{attempts:#?}");
    let usages: Vec<_> = attempts.iter().map(|attempt| &attempt["usage"]).collect();
    assert_eq!(
        usages,
        [&usage_json(12, 7), &json!(null), &usage_json(12, 7)],
        "null, not zeros, for the body that reported none"
    );
    let ended = events::of_kind(&records, "model.round.completed");
    assert_eq!(ended[0]["usage"], usage_json(24, 14));
    assert_eq!(
        super::ledger::replay(&records)
            .session_total()
            .map(|usage| usage.total_tokens),
        Some(38)
    );
}

/// A model with nothing to add after a tool call can end its turn with an
/// empty reply, which is the model's to give -- the provider says it stopped of
/// its own accord -- and no defect. The round ends on it as it would on a reply
/// of nothing: no retry, no failure, the Python it ran kept, and the attempt
/// recorded as the answer it was, with what the provider billed and why the
/// model stopped. rig reads one wire's empty reply this way and rejects the
/// other's, so both are held to it.
#[tokio::test]
async fn an_empty_reply_the_model_ended_on_its_own_ends_the_round_without_a_retry() {
    for style in Style::ALL {
        let var = format!(
            "OUTRIG_TEST_AGENT_EMPTY_STOP_{}",
            style.name().to_uppercase().replace('-', "_")
        );
        let dir = tempfile::tempdir().expect("a log dir");
        let (events, mut submitted) = watched(Some(dir.path())).await;
        let (mut agent, mut requests) = retrying_agent_in(
            style,
            &var,
            events,
            vec![style.submit("call_1", "print('ran')"), style.empty_stop()],
        )
        .await;

        let end = round_end(&mut agent, "run it").await;
        shut_down(agent).await;

        assert_eq!(end.reply, "", "{style:?}");
        assert_eq!(end.stopped, None, "{style:?}");
        assert_eq!(submissions(&mut submitted), ["print('ran')"], "{style:?}");
        assert_eq!(
            mock_http::drain(&mut requests).len(),
            2,
            "{style:?}: the call, then one after its result"
        );
        let records = events::recorded(dir.path());
        assert!(
            events::of_kind(&records, "model.retry").is_empty(),
            "{style:?}"
        );
        let (asked, stopped) = match style {
            Style::Messages => ("tool_use", "end_turn"),
            Style::ChatCompletions => ("tool_calls", "stop"),
            Style::Responses => ("completed", "completed"),
        };
        let attempts = events::of_kind(&records, "model.attempt");
        assert_eq!(attempts.len(), 2, "{style:?}: {attempts:#?}");
        assert_eq!(attempts[0]["finish_reason"], asked, "{style:?}");
        assert_eq!(attempts[1]["error"], json!(null), "{style:?}");
        assert_eq!(attempts[1]["usage"], usage_json(12, 7), "{style:?}");
        assert_eq!(attempts[1]["finish_reason"], stopped, "{style:?}");
        let ended = events::of_kind(&records, "model.round.completed");
        assert_eq!(ended.len(), 1, "{style:?}");
        assert_eq!(ended[0]["stopped"], json!(null), "{style:?}");
        assert_eq!(ended[0]["usage"], usage_json(24, 14), "{style:?}");
        assert_eq!(
            ended[0]["calls"].as_array().map(Vec::len),
            Some(2),
            "{style:?}: the empty reply is a call of the round, as any other"
        );
        assert!(
            events::of_kind(&records, "model.round.failed").is_empty(),
            "{style:?}"
        );
    }
}

/// Nothing is committed for a turn the model ended with nothing to say, so the
/// conversation the next round is sent has no empty message of the model's in
/// it, which a provider may refuse.
#[tokio::test]
async fn the_round_after_an_empty_reply_is_sent_no_trace_of_it() {
    for style in Style::ALL {
        let var = format!(
            "OUTRIG_TEST_AGENT_AFTER_EMPTY_{}",
            style.name().to_uppercase().replace('-', "_")
        );
        let (mut agent, mut requests) = retrying_agent_in(
            style,
            &var,
            Events::default(),
            vec![
                style.submit("call_1", "print('ran')"),
                style.empty_stop(),
                style.text("done"),
            ],
        )
        .await;

        assert_eq!(round(&mut agent, "run it").await, "", "{style:?}");
        assert_eq!(round(&mut agent, "again").await, "done", "{style:?}");
        shut_down(agent).await;

        let recorded = mock_http::drain(&mut requests);
        assert_eq!(recorded.len(), 3, "{style:?}");
        // The request after the empty reply is the one before it, which ended on
        // the `send`'s result, and the round's opening: no message of the model's
        // between them. rig sends the opening in the result's user message,
        // which on OpenAI's wire is a `tool` message the opening follows.
        let opening = match style {
            Style::Messages => 0,
            Style::ChatCompletions | Style::Responses => 1,
        };
        assert_eq!(
            messages(&recorded[2]).len(),
            messages(&recorded[1]).len() + opening,
            "{style:?}: {:#}",
            recorded[2].body
        );
    }
}

/// A reply rig rejects that is not an empty reply the model ended on its own --
/// cut off or filtered, or with something in it rig set aside -- is the
/// provider's defect: retried twice unless it is a content refusal, and then
/// the round fails, keeping the Python it ran. The attempts record why each stopped.
async fn a_rejected_reply_that_is_no_empty_stop_fails_the_round(
    style: Style,
    kind: &str,
    reply: mock_http::CannedResponse,
    finish_reason: &str,
) {
    let var = format!(
        "OUTRIG_TEST_AGENT_EMPTY_{}_{}",
        style.name().to_uppercase().replace('-', "_"),
        kind.to_uppercase()
    );
    let dir = tempfile::tempdir().expect("a log dir");
    let (events, mut submitted) = watched(Some(dir.path())).await;
    let (mut agent, mut requests) = retrying_agent_in(
        style,
        &var,
        events,
        vec![style.submit("call_1", "print('ran')"), reply],
    )
    .await;

    post(&agent, "run it").await;
    let (err, ran) = failed_round(
        within(agent.round())
            .await
            .expect_err("a reply that is never usable"),
    );
    shut_down(agent).await;

    // Every text that says why names the provider's reason, not only rig's
    // "empty".
    let named = format!("finish reason {finish_reason}: ");
    assert!(ran, "{err}");
    assert!(err.contains(&named), "{err}");
    assert_eq!(submissions(&mut submitted), ["print('ran')"]);
    // A refusal of what the call carried is sent once more, without the
    // results of the turn it answers; nothing else is.
    let refused = super::retry::is_content_refusal(finish_reason);
    let recorded = mock_http::drain(&mut requests);
    assert_eq!(
        recorded.len(),
        if refused { 3 } else { 4 },
        "the tool call, the unusable reply, then a withheld call or two retries"
    );
    let records = events::recorded(dir.path());
    let withheld = events::of_kind(&records, "model.withheld");
    assert_eq!(withheld.len(), usize::from(refused), "{withheld:#?}");
    if refused {
        assert_eq!(withheld[0]["turn"], 0);
        assert_eq!(withheld[0]["finish_reason"], finish_reason);
        let (sent, resent) = (recorded[1].body.to_string(), recorded[2].body.to_string());
        assert!(sent.contains(r"ran\n"), "{sent}");
        assert!(
            !resent.contains(r"ran\n") && resent.contains(NOTICE),
            "{resent}"
        );
    }
    let retries = events::of_kind(&records, "model.retry");
    assert_eq!(
        retries.len(),
        if refused { 0 } else { 2 },
        "neither a refusal nor the call without its results is retried"
    );
    let attempts = events::of_kind(&records, "model.attempt");
    for attempt in &attempts[1..] {
        assert!(
            attempt["error"]
                .as_str()
                .is_some_and(|error| error.starts_with("unusable response")),
            "{attempt}"
        );
        assert_eq!(attempt["finish_reason"], finish_reason);
    }
    assert!(events::of_kind(&records, "model.round.completed").is_empty());
    let failed = events::of_kind(&records, "model.round.failed");
    assert_eq!(failed.len(), 1);
    for event in retries.iter().chain(&attempts[1..]).chain(&failed) {
        let error = event["error"].as_str().unwrap_or_default();
        assert!(error.contains(&named), "{event}");
    }
}

#[tokio::test]
async fn an_anthropic_reply_cut_off_with_nothing_in_it_still_fails_the_round() {
    let style = Style::Messages;
    a_rejected_reply_that_is_no_empty_stop_fails_the_round(
        style,
        "max_tokens",
        style.empty("max_tokens"),
        "max_tokens",
    )
    .await;
}

#[tokio::test]
async fn an_openai_reply_cut_off_with_nothing_in_it_still_fails_the_round() {
    let style = Style::ChatCompletions;
    a_rejected_reply_that_is_no_empty_stop_fails_the_round(
        style,
        "length",
        style.empty("length"),
        "length",
    )
    .await;
}

#[tokio::test]
async fn an_openai_reply_filtered_to_nothing_still_fails_the_round() {
    let style = Style::ChatCompletions;
    a_rejected_reply_that_is_no_empty_stop_fails_the_round(
        style,
        "content_filter",
        style.empty("content_filter"),
        "content_filter",
    )
    .await;
}

/// A reply the provider ends in a tool call, with no call in it, is not a
/// model stopping: the provider says a call was made and none came. It is
/// retried and fails the round as any other defective reply does, rather than
/// ending the round as an answer and losing the call.
#[tokio::test]
async fn an_anthropic_reply_that_ends_in_a_tool_call_and_holds_none_still_fails_the_round() {
    let style = Style::Messages;
    a_rejected_reply_that_is_no_empty_stop_fails_the_round(
        style,
        "tool_use",
        style.empty("tool_use"),
        "tool_use",
    )
    .await;
}

#[tokio::test]
async fn an_openai_reply_that_ends_in_a_tool_call_and_holds_none_still_fails_the_round() {
    let style = Style::ChatCompletions;
    a_rejected_reply_that_is_no_empty_stop_fails_the_round(
        style,
        "tool_calls",
        style.empty("tool_calls"),
        "tool_calls",
    )
    .await;
}

/// A reply with `content` in it, as a provider's `style` sends it, ending in
/// `finish_reason`: the model's reasoning, and then what it said.
fn said(style: Style, content: &str, finish_reason: &str) -> mock_http::CannedResponse {
    let reasoned = |reply: mock_http::CannedResponse| reply.with_reasoning("weighing the request");
    match style {
        Style::Messages => reasoned(mock_http::message(
            json!([{ "type": "text", "text": content }]),
            finish_reason,
        )),
        Style::ChatCompletions => reasoned(mock_http::chat(
            json!({ "role": "assistant", "content": content }),
            finish_reason,
        )),
        Style::Responses => reasoned(mock_http::responses(
            json!([{
                "type": "message",
                "id": "msg_mock",
                "status": "completed",
                "role": "assistant",
                "content": [{ "type": "output_text", "annotations": [], "text": content }],
            }]),
            finish_reason,
        )),
    }
}

/// A provider's filter that ends a reply after the model reasoned, or after it
/// said some of what it meant to, has not had the model end its turn. It follows
/// the content-refusal path -- sent without its results once, and the round
/// fails naming the finish reason -- and is no assistant turn in the conversation.
#[tokio::test]
async fn a_reply_filtered_after_the_model_reasoned_fails_the_round() {
    for (style, reason) in [
        (Style::Messages, "refusal"),
        (Style::ChatCompletions, "content_filter"),
        (Style::Responses, "content_filter"),
    ] {
        let reasoned = style.empty(reason).with_reasoning("weighing the request");
        a_rejected_reply_that_is_no_empty_stop_fails_the_round(
            style,
            &format!("reasoned_{reason}"),
            reasoned,
            reason,
        )
        .await;
        a_rejected_reply_that_is_no_empty_stop_fails_the_round(
            style,
            &format!("said_{reason}"),
            said(style, "I was about to", reason),
            reason,
        )
        .await;
    }
}

/// A filter's reply that is not usable is not left in the conversation: the
/// next round is sent what the round before it was, and no trace of the reply.
#[tokio::test]
async fn the_round_after_a_filtered_reply_is_sent_no_trace_of_it() {
    let style = Style::ChatCompletions;
    let (mut agent, mut requests) = retrying_agent_in(
        style,
        "OUTRIG_TEST_AGENT_AFTER_FILTERED",
        Events::off(),
        vec![
            style.submit("call_1", "print('ran')"),
            // The refusal, then the call without its results.
            said(style, "I was about to", "content_filter"),
            said(style, "I was about to", "content_filter"),
            style.text("done"),
        ],
    )
    .await;

    post(&agent, "run it").await;
    within(agent.round())
        .await
        .expect_err("every reply of the round is filtered");
    assert_eq!(round(&mut agent, "again").await, "done");
    shut_down(agent).await;

    let recorded = mock_http::drain(&mut requests);
    let last = recorded.last().expect("a request").body.to_string();
    assert!(!last.contains("I was about to"), "{last}");
}

/// The same content ending `stop` or `length` is an ordinary turn: the filter
/// is what makes a reply unusable, not what is in it.
#[tokio::test]
async fn a_reply_that_stops_or_runs_to_length_with_the_same_content_is_unchanged() {
    for (style, reason) in [
        (Style::Messages, "end_turn"),
        (Style::Messages, "max_tokens"),
        (Style::ChatCompletions, "stop"),
        (Style::ChatCompletions, "length"),
    ] {
        let var = format!(
            "OUTRIG_TEST_AGENT_ORDINARY_{}_{}",
            style.name().to_uppercase().replace('-', "_"),
            reason.to_uppercase()
        );
        let (mut agent, mut requests) = retrying_agent_in(
            style,
            &var,
            Events::off(),
            vec![said(style, "I was about to", reason)],
        )
        .await;

        let reply = round(&mut agent, "go").await;
        shut_down(agent).await;
        assert!(
            reply.starts_with("I was about to"),
            "{style:?} {reason}: {reply}"
        );
        assert_eq!(
            mock_http::drain(&mut requests).len(),
            1,
            "{style:?} {reason}"
        );
    }
}

/// How the notice sent in place of a result a provider would not read begins.
const NOTICE: &str = "[outrig: not sent -- the model's provider refused";

/// A provider that will not read one result refuses the call that first
/// carries it, and that call is sent again with a notice in the result's place,
/// and answered: the round goes on, every later call is sent the notice, and
/// `runtime.history` holds the result whole. The record says what was left
/// out, why, and what was sent in its place.
#[tokio::test]
async fn a_result_the_provider_will_not_read_is_left_out_and_the_round_goes_on() {
    for style in Style::ALL {
        let var = format!(
            "OUTRIG_TEST_AGENT_WITHHELD_{}",
            style.name().to_uppercase().replace('-', "_")
        );
        let dir = tempfile::tempdir().expect("a log dir");
        let (events, mut submitted) = watched(Some(dir.path())).await;
        // The marker is only ever whole in what the code printed.
        let split = "'the-mock-will-' + 'not-read-this'";
        let held =
            format!("print('held whole:', ({split}) in runtime.history.turns[0].calls[0].result)");
        let (addr, mut requests) = mock_http::start_filtering(vec![
            style.submit("call_1", &format!("print({split})")),
            style.submit("call_2", &held),
            style.text("done"),
        ])
        .await;
        let mut cfg = config_in(style, addr, &var, MODEL, "", "max-tokens = 4096");
        retrying(&mut cfg, "claude");
        let mut agent = agent_of(&cfg, &var, events).await;

        assert_eq!(round(&mut agent, "read it").await, "done", "{style:?}");
        shut_down(agent).await;

        assert_eq!(submissions(&mut submitted).len(), 2, "{style:?}");
        let bodies: Vec<String> = mock_http::drain(&mut requests)
            .iter()
            .map(|request| request.body.to_string())
            .collect();
        let carried: Vec<bool> = bodies
            .iter()
            .map(|body| body.contains(mock_http::FILTERED))
            .collect();
        assert_eq!(
            carried,
            [false, true, false, false],
            "{style:?}: refused once, then sent without it, and never again"
        );
        for body in &bodies[2..] {
            assert!(body.contains(NOTICE), "{style:?}: {body}");
        }
        assert!(
            bodies[3].contains("held whole: True"),
            "{style:?}: {}",
            bodies[3]
        );

        let records = events::recorded(dir.path());
        let reason = match style {
            Style::Messages => "refusal",
            Style::ChatCompletions | Style::Responses => "content_filter",
        };
        let withheld = events::of_kind(&records, "model.withheld");
        assert_eq!(withheld.len(), 1, "{style:?}: {withheld:#?}");
        assert_eq!(
            (&withheld[0]["turn"], &withheld[0]["finish_reason"]),
            (&json!(0), &json!(reason)),
            "{style:?}"
        );
        let calls = events::of_kind(&records, "model.call");
        let refused: Vec<Vec<u64>> = calls
            .iter()
            .map(|call| {
                call["refused"]
                    .as_array()
                    .expect("refused")
                    .iter()
                    .map(|turn| turn["turn"].as_u64().expect("a turn"))
                    .collect()
            })
            .collect();
        assert_eq!(
            refused,
            [vec![], vec![], vec![0], vec![0]],
            "{style:?}: the call sent again is assembled again, and so is each after it"
        );
        let notice = calls[2]["refused"][0]["notice"].as_str().expect("a notice");
        assert!(
            notice.contains(&format!("finish reason {reason}")),
            "{style:?}: {notice}"
        );
        assert_eq!(
            events::of_kind(&records, "model.round.completed").len(),
            1,
            "{style:?}"
        );
    }
}

/// A provider that refuses every call refuses the one sent without the latest
/// results too: the round fails once, naming why, and nothing stays left out,
/// so the next message's call carries the result whole.
#[tokio::test]
async fn a_provider_that_refuses_everything_fails_the_round_and_leaves_nothing_out() {
    let style = Style::ChatCompletions;
    let (mut agent, mut requests) = retrying_agent_in(
        style,
        "OUTRIG_TEST_AGENT_REFUSES_EVERYTHING",
        Events::off(),
        vec![
            style.submit("call_1", "print('read ' + 'me')"),
            style.empty("content_filter"),
        ],
    )
    .await;

    post(&agent, "run it").await;
    let (err, _) = failed_round(
        within(agent.round())
            .await
            .expect_err("every reply is refused"),
    );
    assert!(err.contains("finish reason content_filter: "), "{err}");
    assert_eq!(mock_http::drain(&mut requests).len(), 1 + 1 + 1);

    post(&agent, "try again").await;
    within(agent.round())
        .await
        .expect_err("every reply is still refused");
    shut_down(agent).await;
    let next = mock_http::drain(&mut requests);
    assert_eq!(
        next.len(),
        1,
        "a round's opening has no results to leave out, and a refusal is not retried"
    );
    let body = next[0].body.to_string();
    assert!(body.contains("read me") && !body.contains(NOTICE), "{body}");
}

/// A provider that refuses on content policy with a `400`, and so with no
/// finish reason, is sent the call once more without the latest results, as one
/// that ends a reply with `content_filter` is.
#[tokio::test]
async fn a_result_refused_with_a_policy_400_is_left_out_and_the_round_goes_on() {
    for style in Style::ALL {
        let var = format!(
            "OUTRIG_TEST_AGENT_POLICY_400_{}",
            style.name().to_uppercase().replace('-', "_")
        );
        let dir = tempfile::tempdir().expect("a log dir");
        let (addr, mut requests) = mock_http::start_policing(vec![
            style.submit("call_1", "print('the-mock-will-' + 'not-read-this')"),
            style.text("done"),
            style.text("and again"),
        ])
        .await;
        let mut cfg = config_in(style, addr, &var, MODEL, "", "max-tokens = 4096");
        retrying(&mut cfg, "claude");
        let mut agent = agent_of(&cfg, &var, events::opened(dir.path()).await).await;

        assert_eq!(round(&mut agent, "read it").await, "done", "{style:?}");
        assert_eq!(round(&mut agent, "more").await, "and again", "{style:?}");
        shut_down(agent).await;

        let carried: Vec<(bool, bool)> = mock_http::drain(&mut requests)
            .iter()
            .map(|request| request.body.to_string())
            .map(|body| (body.contains(mock_http::FILTERED), body.contains(NOTICE)))
            .collect();
        assert_eq!(
            carried,
            [(false, false), (true, false), (false, true), (false, true)],
            "{style:?}: refused once, then sent the note, in the next round too"
        );
        let records = events::recorded(dir.path());
        let withheld = events::of_kind(&records, "model.withheld");
        assert_eq!(withheld.len(), 1, "{style:?}: {withheld:#?}");
        assert_eq!(withheld[0]["finish_reason"], "cyber_policy", "{style:?}");
        let attempts = events::of_kind(&records, "model.attempt");
        assert_eq!(
            (&attempts[1]["error"], &attempts[1]["finish_reason"]),
            (&json!("HTTP 400 Bad Request"), &json!("cyber_policy")),
            "{style:?}"
        );
        assert!(
            events::of_kind(&records, "model.retry").is_empty(),
            "{style:?}: the same request is not sent again"
        );
    }
}

/// Refused with a `400` without the results too, the round fails with nothing
/// left out. Its error does not call the session over, and it is not: the
/// provider's next verdict on the same conversation can differ.
#[tokio::test]
async fn a_policy_400_refused_twice_fails_the_round_but_not_the_session() {
    let style = Style::Responses;
    let refusal = || mock_http::policy_refusal("cyber_policy");
    let (mut agent, mut requests) = retrying_agent_in(
        style,
        "OUTRIG_TEST_AGENT_POLICY_400_TWICE",
        Events::off(),
        vec![
            style.submit("call_1", "print('read ' + 'me')"),
            refusal(),
            refusal(),
            style.text("done"),
        ],
    )
    .await;

    post(&agent, "run it").await;
    let (err, ran) = failed_round(
        within(agent.round())
            .await
            .expect_err("both calls are refused"),
    );
    assert!(ran, "{err}");
    assert!(err.contains("cyber_policy"), "{err}");
    assert!(
        err.contains("Send a message to continue") && !err.contains("start a new session"),
        "{err}"
    );
    assert_eq!(mock_http::drain(&mut requests).len(), 1 + 1 + 1);

    assert_eq!(round(&mut agent, "continue").await, "done");
    shut_down(agent).await;
    let body = mock_http::drain(&mut requests)[0].body.to_string();
    assert!(body.contains("read me") && !body.contains(NOTICE), "{body}");
}

/// The model declined -- in OpenAI's `refusal` field, which rig reads as the
/// reply's text -- and stopped. That is the model's word, not an empty turn:
/// the round ends on it, and nothing is retried.
#[tokio::test]
async fn an_openai_refusal_that_stopped_normally_is_the_models_reply() {
    let style = Style::ChatCompletions;
    let (mut agent, mut requests) = retrying_agent_in(
        style,
        "OUTRIG_TEST_AGENT_EMPTY_OPENAI_REFUSAL",
        Events::off(),
        vec![mock_http::chat(
            json!({ "role": "assistant", "content": null, "refusal": "I can't help with that." }),
            "stop",
        )],
    )
    .await;

    assert_eq!(round(&mut agent, "run it").await, "I can't help with that.");
    shut_down(agent).await;
    assert_eq!(mock_http::drain(&mut requests).len(), 1, "nothing to retry");
}

/// A chain whose first model cannot be reached answers from the second, and
/// the record says so: the move, and the model that answered the call.
#[tokio::test]
async fn an_unreachable_head_moves_to_the_next_model_which_is_named_as_answering() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_UNREACHABLE";
    let (tail, mut requests) = mock_http::start(vec![text_reply("from the tail")]).await;
    // The discard port: nothing listens there, so every connection is refused.
    let cfg = chain_config(
        vars,
        (Style::Messages, "http://127.0.0.1:9", ""),
        (Style::Messages, &format!("http://{tail}"), ""),
    );
    let dir = tempfile::tempdir().expect("a log dir");
    let mut agent = chained_agent(vars, events::opened(dir.path()).await, &cfg).await;
    assert_eq!(
        agent.model(),
        Some("head"),
        "what every call is tried against first"
    );

    assert_eq!(round(&mut agent, "hi").await, "from the tail");
    shut_down(agent).await;

    assert_eq!(mock_http::drain(&mut requests).len(), 1);
    let records = events::recorded(dir.path());
    let moves = events::of_kind(&records, "model.failover");
    assert_eq!(moves.len(), 1, "{moves:#?}");
    assert_eq!(
        (&moves[0]["from"], &moves[0]["to"]),
        (&json!("head"), &json!("tail"))
    );
    assert!(
        moves[0]["error"]
            .as_str()
            .is_some_and(|error| error.contains("127.0.0.1:9")),
        "{}",
        moves[0]
    );
    // The cause, which is only in the error's `source()`, and none of rig's
    // wrapper around the text.
    let error = moves[0]["error"].as_str().expect("an error");
    assert!(
        error.starts_with("connection error: ")
            && error.ends_with(&mock_http::refused_cause().await),
        "{error}"
    );
    let ended = events::of_kind(&records, "model.round.completed");
    assert_eq!(
        ended[0]["calls"][0]["model"], "tail",
        "the call is attributed to the model that answered it, not the head"
    );
}

/// A Responses call posts to `{base-url}/responses` with the whole conversation
/// as `input`, the output ceiling as `max_output_tokens`, and `store: false`:
/// the conversation is OutRig's to carry, so nothing is kept by the provider
/// or chained by `previous_response_id`. A call to a tool is answered by the
/// next request, each `function_call` with one `function_call_output`.
#[tokio::test]
async fn a_responses_call_sends_the_conversation_and_asks_the_provider_to_keep_nothing() {
    let (mut agent, mut requests) = agent_in(
        Style::Responses,
        "OUTRIG_TEST_AGENT_RESPONSES_WIRE",
        MODEL,
        "",
        "max-tokens = 4096",
        vec![
            Style::Responses.submit("call_1", "print('ran')"),
            Style::Responses.text("done"),
            Style::Responses.text("and again"),
        ],
    )
    .await;

    assert_eq!(round(&mut agent, "run it").await, "done");
    assert_eq!(round(&mut agent, "once more").await, "and again");
    shut_down(agent).await;

    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 3);
    for request in &recorded {
        assert_eq!(request.method, "POST");
        assert!(request.path.ends_with("/responses"), "{}", request.path);
        assert!(
            request
                .header("authorization")
                .is_some_and(|value| value.starts_with("Bearer ")),
            "{:?}",
            request.headers
        );
        assert!(request.body["input"].is_array(), "{:#}", request.body);
        assert_eq!(
            request.body["max_output_tokens"], 4096,
            "{:#}",
            request.body
        );
        assert_eq!(request.body["store"], json!(false), "{:#}", request.body);
        assert!(
            request.body.get("previous_response_id").is_none(),
            "{:#}",
            request.body
        );
        assert!(
            check_wire(Style::Responses, &request.body)
                .unpaired
                .is_empty()
        );
    }
    let items = |request: &RecordedRequest, kind: &str| {
        request.body["input"]
            .as_array()
            .expect("input")
            .iter()
            .filter(|item| item["type"] == kind)
            .count()
    };
    assert_eq!(items(&recorded[0], "function_call"), 0);
    assert_eq!(items(&recorded[1], "function_call"), 1);
    assert_eq!(items(&recorded[1], "function_call_output"), 1);
    // The second round's request still carries the first, whole.
    assert_eq!(items(&recorded[2], "function_call_output"), 1);
}

/// An alias chain moves between providers of every style, in either direction:
/// the head cannot be reached, and the tail answers in its own wire format.
#[tokio::test]
async fn a_chain_moves_between_every_pair_of_styles() {
    for head_style in Style::ALL {
        for tail_style in Style::ALL {
            if head_style == tail_style {
                continue;
            }
            let vars = format!(
                "OUTRIG_TEST_AGENT_FAILOVER_{}_TO_{}",
                head_style.name().to_uppercase().replace('-', "_"),
                tail_style.name().to_uppercase().replace('-', "_")
            );
            let (tail, mut requests) =
                mock_http::start(vec![tail_style.text("from the tail")]).await;
            let cfg = chain_config(
                &vars,
                (head_style, "http://127.0.0.1:9", ""),
                (tail_style, &format!("http://{tail}"), ""),
            );
            let mut agent = chained_agent(&vars, Events::off(), &cfg).await;

            assert_eq!(
                round(&mut agent, "hi").await,
                "from the tail",
                "{head_style:?} -> {tail_style:?}"
            );
            shut_down(agent).await;
            assert_eq!(
                mock_http::drain(&mut requests).len(),
                1,
                "{head_style:?} -> {tail_style:?}"
            );
        }
    }
}

/// The style whose path and auth `request` was sent with, by a provider whose
/// `base-url` ends in `/v1`: Anthropic's posts to `/v1/messages` with
/// `x-api-key`, and OpenAI's two post to their own paths with a bearer token.
fn sent_in(request: &RecordedRequest) -> Style {
    let style = match request.path.as_str() {
        "/v1/messages" => Style::Messages,
        "/v1/chat/completions" => Style::ChatCompletions,
        "/v1/responses" => Style::Responses,
        other => panic!("no style posts to {other}"),
    };
    let bearer = format!("Bearer {KEY}");
    let expected = match style {
        Style::Messages => (Some(KEY), None),
        Style::ChatCompletions | Style::Responses => (None, Some(bearer.as_str())),
    };
    let auth = (request.header("x-api-key"), request.header("authorization"));
    assert_eq!(auth, expected, "{}", request.path);
    style
}

/// A provider's `style` is the default for its models, and a model's own
/// overrides it for that model alone, whichever file declares the model: the
/// global file's `gateway` speaks Chat Completions at a `base-url` ending in
/// `/v1`, and the repo file's `sonnet` says `anthropic`. Each model's round
/// goes to that `base-url` in its own style -- `fast` to
/// `/v1/chat/completions` with a bearer token, `sonnet` to `/v1/messages`
/// with `x-api-key` -- and so does the question about its window.
#[tokio::test]
async fn one_provider_serves_each_model_in_its_own_style() {
    let var = "OUTRIG_TEST_AGENT_MODEL_STYLE";
    let (addr, mut requests) = mock_http::start_reporting(
        vec![
            Style::ChatCompletions.text("over chat completions"),
            Style::Messages.text("over messages"),
        ],
        failure(404),
    )
    .await;
    let dir = tempfile::tempdir().expect("a config dir");
    let global = dir.path().join("global.toml");
    let provider = format!(
        r#"
[providers.gateway]
style                = "chat-completions"
base-url             = "http://{addr}/v1"
api-key              = "${{{var}}}"
request-timeout-secs = 10
retry-budget-secs    = 0
"#
    );
    std::fs::write(&global, provider).expect("write the global config");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".agents/outrig")).expect("a repo config dir");
    let models = format!(
        r#"
[models.fast]
provider   = "gateway"
identifier = "{MODEL}"

[models.sonnet]
provider   = "gateway"
identifier = "{MODEL}"
style      = "messages"
"#
    );
    std::fs::write(repo.join(".agents/outrig/config.toml"), models).expect("write the repo config");
    let cfg = Config::load(&repo, Some(&global)).expect("a repo model may set its style");

    for (model, reply) in [
        ("fast", "over chat completions"),
        ("sonnet", "over messages"),
    ] {
        let mut agent = host_session(&cfg, None, Some(model), Events::off())
            .secrets(keyed(var))
            .start_on_host()
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(round(&mut agent, "hi").await, reply, "{model}");
        shut_down(agent).await;
    }

    let recorded = mock_http::drain(&mut requests);
    let (asked, called): (Vec<_>, Vec<_>) = recorded.iter().partition(|r| r.method == "GET");
    let called: Vec<_> = called.into_iter().map(sent_in).collect();
    assert_eq!(called, [Style::ChatCompletions, Style::Messages]);
    let window = format!("/v1/models/{MODEL}");
    let paths: Vec<_> = asked.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, ["/v1/model/info", window.as_str()]);
    let bearer = format!("Bearer {KEY}");
    assert_eq!(asked[0].header("authorization"), Some(bearer.as_str()));
    assert_eq!(asked[1].header("x-api-key"), Some(KEY));
}

/// A provider's redirect is not followed, so the key goes nowhere but the
/// provider: the call fails there, and the address the redirect names is sent
/// nothing -- not the key, which Anthropic's wire carries in `x-api-key` and
/// reqwest keeps across origins, nor the conversation, which a `307` would send
/// again. So for every style a model of a `chat-completions` provider can set,
/// `anthropic` included.
#[tokio::test]
async fn a_providers_redirect_is_not_followed() {
    let (elsewhere, mut sent_elsewhere) =
        mock_http::start_reporting(vec![Style::Messages.text("leaked")], failure(404)).await;
    let location = format!("http://{elsewhere}/v1/messages");
    for style in Style::ALL {
        for status in [302, 307] {
            let case = format!("a {style:?} model, {status}");
            let var = format!(
                "OUTRIG_TEST_AGENT_REDIRECT_{}_{status}",
                style.name().to_uppercase().replace('-', "_")
            );
            let (addr, mut requests) =
                mock_http::start(vec![failure(status).header("Location", &location)]).await;
            let cfg = load(&format!(
                r#"
default-model = "m"

[providers.gateway]
style                = "chat-completions"
base-url             = "http://{addr}/v1"
api-key              = "${{{var}}}"
request-timeout-secs = 10
retry-budget-secs    = 0

[models.m]
provider   = "gateway"
identifier = "{MODEL}"
style      = "{style}"
"#,
                style = style.name(),
            ));
            let mut agent = host_session(&cfg, None, None, Events::off())
                .secrets(keyed(&var))
                .start_on_host()
                .await
                .unwrap_or_else(|e| panic!("{e}"));

            post(&agent, "hi").await;
            let err = within(agent.round())
                .await
                .expect_err("a redirect fails the call")
                .to_string();
            assert!(err.contains(&status.to_string()), "{case}: {err}");
            shut_down(agent).await;
            assert_eq!(mock_http::drain(&mut requests).len(), 1, "{case}");
        }
    }
    let leaked = mock_http::drain(&mut sent_elsewhere);
    assert!(leaked.is_empty(), "{leaked:#?}");
}

/// An alias over two models of one provider that are called in different
/// styles moves between them in either direction, and each call goes out in
/// its model's style: the head's in its own, and the tail's in the tail's,
/// carrying the head's tool call and its result as the tail's wire requires.
#[tokio::test]
async fn a_chain_moves_between_the_styles_of_one_providers_models() {
    for head_style in Style::ALL {
        for tail_style in Style::ALL {
            if head_style == tail_style {
                continue;
            }
            let case = format!("{head_style:?} -> {tail_style:?}");
            let var = format!(
                "OUTRIG_TEST_AGENT_ONE_PROVIDER_{}_TO_{}",
                head_style.name().to_uppercase().replace('-', "_"),
                tail_style.name().to_uppercase().replace('-', "_")
            );
            let (addr, mut requests) = mock_http::start(vec![
                head_style.submit("call_1", "print('ran')"),
                head_style.failure(503),
                tail_style.text("on the tail"),
            ])
            .await;
            let cfg = load(&format!(
                r#"
default-model = "chain"

[providers.gateway]
style                = "{head}"
base-url             = "http://{addr}/v1"
api-key              = "${{{var}}}"
request-timeout-secs = 10
retry-budget-secs    = 0

[models.head]
provider   = "gateway"
identifier = "{MODEL}"

[models.tail]
provider   = "gateway"
identifier = "{MODEL}"
style      = "{tail}"

[models.chain]
alias = ["head", "tail"]
"#,
                head = head_style.name(),
                tail = tail_style.name(),
            ));
            let mut agent = host_session(&cfg, None, None, Events::off())
                .secrets(keyed(&var))
                .start_on_host()
                .await
                .unwrap_or_else(|e| panic!("{e}"));

            assert_eq!(round(&mut agent, "run it").await, "on the tail", "{case}");
            shut_down(agent).await;

            let recorded = mock_http::drain(&mut requests);
            let styles: Vec<_> = recorded.iter().map(sent_in).collect();
            assert_eq!(styles, [head_style, head_style, tail_style], "{case}");
            let wire = check_wire(tail_style, &recorded[2].body);
            assert!(wire.unpaired.is_empty(), "{case}: {wire:?}");
            assert_eq!(tool_result(&recorded[2], "call_1"), "ran\n", "{case}");
        }
    }
}

/// A call that moves to a Responses provider carries the conversation without
/// the reasoning another provider's model did: the item is not the Responses
/// provider's, which has no stored item to resolve it against.
#[tokio::test]
async fn a_move_to_a_responses_provider_sends_no_reasoning_it_did_not_issue() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_REASONING_TO_RESPONSES";
    let (head, _head_requests) = mock_http::start(vec![
        Style::ChatCompletions
            .submit("call_1", "print('ran')")
            .with_reasoning("weighing the request"),
        Style::ChatCompletions.failure(503),
    ])
    .await;
    let (tail, mut tail_requests) =
        mock_http::start(vec![Style::Responses.text("on the tail")]).await;
    let cfg = chain_config(
        vars,
        (Style::ChatCompletions, &format!("http://{head}"), ""),
        (Style::Responses, &format!("http://{tail}"), ""),
    );
    let mut agent = chained_agent(vars, Events::off(), &cfg).await;

    assert_eq!(round(&mut agent, "run it").await, "on the tail");
    shut_down(agent).await;

    let moved = mock_http::drain(&mut tail_requests);
    assert_eq!(moved.len(), 1);
    let sent = moved[0].body.to_string();
    assert!(!sent.contains("weighing the request"), "{sent}");
    assert!(!sent.contains(r#""type":"reasoning""#), "{sent}");
    assert_eq!(tool_result(&moved[0], "call_1"), "ran\n");
}

/// Reasoning one Responses row wrote is not sent to another, though both name
/// the same model: its ciphertext is bound to the account of the row that
/// wrote it, which the other would reject. The row that wrote it is sent it,
/// and the tool call beside it goes to both.
#[tokio::test]
async fn a_move_between_responses_rows_sends_no_reasoning_the_tail_did_not_issue() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_RESPONSES_TO_RESPONSES";
    let (head, mut head_requests) = mock_http::start(vec![
        Style::Responses
            .submit("call_1", "print('ran')")
            .with_reasoning("weighing the request"),
        Style::Responses.failure(503),
    ])
    .await;
    let (tail, mut tail_requests) =
        mock_http::start(vec![Style::Responses.text("on the tail")]).await;
    let cfg = chain_config(
        vars,
        (Style::Responses, &format!("http://{head}"), ""),
        (Style::Responses, &format!("http://{tail}"), ""),
    );
    let mut agent = chained_agent(vars, Events::off(), &cfg).await;

    assert_eq!(round(&mut agent, "run it").await, "on the tail");
    shut_down(agent).await;

    let issued = mock_http::drain(&mut head_requests);
    assert_eq!(issued.len(), 2);
    let sent = issued[1].body.to_string();
    assert!(sent.contains(r#""type":"reasoning""#), "{sent}");
    let moved = mock_http::drain(&mut tail_requests);
    assert_eq!(moved.len(), 1);
    let sent = moved[0].body.to_string();
    assert!(!sent.contains("weighing the request"), "{sent}");
    assert!(!sent.contains(r#""type":"reasoning""#), "{sent}");
    assert_eq!(tool_result(&moved[0], "call_1"), "ran\n");
}

/// A call naming no tool is a turn too, and the turns after it are still
/// attributed to the row that wrote them: a later reply's reasoning goes back
/// to that row, beside the tool call whose required item it is.
#[tokio::test]
async fn reasoning_after_a_call_naming_no_tool_goes_back_to_its_own_row() {
    let (mut agent, mut requests) = agent_in(
        Style::Responses,
        "OUTRIG_TEST_AGENT_RESPONSES_AFTER_NO_SUCH_TOOL",
        MODEL,
        "",
        "max-tokens = 4096",
        vec![
            mock_http::responses(
                json!([{
                    "type": "function_call",
                    "id": "fc_nobody",
                    "call_id": "call_nobody",
                    "status": "completed",
                    "name": "no_such_tool",
                    "arguments": "{}",
                }]),
                "tool_calls",
            ),
            Style::Responses
                .submit("call_1", "print('ran')")
                .with_reasoning("weighing the request"),
            Style::Responses.text("done"),
        ],
    )
    .await;

    assert_eq!(round(&mut agent, "run it").await, "done");
    shut_down(agent).await;

    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 3);
    let sent = recorded[2].body.to_string();
    assert!(sent.contains(r#""type":"reasoning""#), "{sent}");
    assert_eq!(tool_result(&recorded[2], "call_1"), "ran\n");
}

/// A move replays one model call against the next model, not the round around
/// it: the Python the head's earlier call ran does not run again, and the
/// moved call carries its result. Each call is named for its own model.
#[tokio::test]
async fn python_run_before_a_move_is_not_run_again() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_MID_ROUND";
    let (head, mut head_requests) =
        mock_http::start(vec![submit("toolu_1", "print('ran')"), failure(503)]).await;
    let (tail, mut tail_requests) =
        mock_http::start(vec![text_reply("finished on the tail")]).await;
    let cfg = chain_config(
        vars,
        (Style::Messages, &format!("http://{head}"), ""),
        (Style::Messages, &format!("http://{tail}"), ""),
    );
    let dir = tempfile::tempdir().expect("a log dir");
    let (events, mut submitted) = watched(Some(dir.path())).await;
    let mut agent = chained_agent(vars, events, &cfg).await;

    assert_eq!(round(&mut agent, "run it").await, "finished on the tail");
    shut_down(agent).await;

    assert_eq!(submissions(&mut submitted), ["print('ran')"]);
    assert_eq!(mock_http::drain(&mut head_requests).len(), 2);
    let moved = mock_http::drain(&mut tail_requests);
    assert_eq!(moved.len(), 1);
    assert_eq!(tool_result(&moved[0], "toolu_1"), "ran\n");
    let records = events::recorded(dir.path());
    let calls = &events::of_kind(&records, "model.round.completed")[0]["calls"];
    let models: Vec<_> = calls
        .as_array()
        .expect("calls")
        .iter()
        .map(|call| (call["index"].clone(), call["model"].clone()))
        .collect();
    assert_eq!(
        models,
        [(json!(0), json!("head")), (json!(1), json!("tail"))]
    );
}

/// When every model fails, the round ends with each one's reason and keeps
/// the Python it ran, in the wording any failed round uses: continue rather
/// than repeat. The session goes on, and the next round carries what ran.
#[tokio::test]
async fn an_exhausted_chain_ends_the_round_and_keeps_what_it_ran() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_EXHAUSTED";
    let (head, mut head_requests) = mock_http::start(vec![
        submit("toolu_1", "x = 41\nprint('ran')"),
        failure(503),
        text_reply("carried on"),
    ])
    .await;
    let (tail, _tail_requests) = mock_http::start(vec![failure(401)]).await;
    let cfg = chain_config(
        vars,
        (Style::Messages, &format!("http://{head}"), ""),
        (Style::Messages, &format!("http://{tail}"), ""),
    );
    let (events, mut submitted) = watched(None).await;
    let mut agent = chained_agent(vars, events, &cfg).await;

    post(&agent, "set x").await;
    let err = within(agent.round())
        .await
        .expect_err("every model failed")
        .to_string();
    assert!(
        err.contains("every model candidate failed; tried:"),
        "a 503 can clear, so the chain does not say terminally: {err}"
    );
    for reason in ["head", "503", "tail", "401"] {
        assert!(err.contains(reason), "{reason}: {err}");
    }
    assert!(
        err.contains("failed after the agent ran Python")
            && err.contains(SEND_TO_CONTINUE)
            && err.contains("not a copy of an earlier one"),
        "{err}"
    );

    assert_eq!(round(&mut agent, "continue").await, "carried on");
    assert_eq!(submissions(&mut submitted), ["x = 41\nprint('ran')"]);
    let recorded = mock_http::drain(&mut head_requests);
    assert_eq!(recorded.len(), 3, "{recorded:#?}");
    assert_eq!(
        tool_result(&recorded[2], "toolu_1"),
        "ran\n",
        "the next round carries what the failed one ran"
    );
}

/// The round's failure, with whether the round had run Python.
fn failed_round(err: SessionError) -> (String, bool) {
    match err {
        SessionError::Round(failure) => (failure.to_string(), failure.ran_python()),
        other => panic!("not a failed round: {other}"),
    }
}

/// What a failed round that ran no Python tells the reader to do, when the
/// failure may clear.
const SEND_ANY: &str = "Send any message to try again";

/// ...and what one that had already run some tells them instead: continue,
/// rather than repeat what already ran.
const SEND_TO_CONTINUE: &str = "Send a message to continue";

/// What a failure that does not clear says in place of either.
const RESEND_FAILS: &str = "fails the same way until the cause is fixed";

/// Whether `err` says that sending a message is worth anything, which only a
/// failure that may clear does.
fn says_to_send(err: &str) -> bool {
    err.contains(SEND_ANY) || err.contains(SEND_TO_CONTINUE)
}

/// Every form a failed round takes is written for the person who sent the
/// messages: it names the failed model call, carries its cause, says what
/// became of the messages the agent had not read, and tells them what to do
/// next. None speaks of a "round", which is the agent's unit rather than
/// theirs, nor of what the model "was told of" (#848).
#[test]
fn a_failed_rounds_wording_is_written_for_the_person_who_sent_the_messages() {
    let cause = "ProviderResponseError: status 500 Internal Server Error";
    let forms = [
        AgentError::Prompt(cause.into()),
        AgentError::PromptAfterWork(cause.into()),
        AgentError::PromptTerminal(cause.into()),
        AgentError::PromptAfterWorkTerminal(cause.into()),
    ];
    for form in &forms {
        let text = form.to_string();
        assert!(text.starts_with("a model call failed"), "{text}");
        assert!(text.contains(cause), "{text}");
        assert!(!text.contains("round"), "{text}");
        assert!(!text.contains("told of"), "{text}");
    }

    let [prompt, after_work, terminal, after_work_terminal] = forms.map(|e| e.to_string());
    // A refused call is worded as the failure it holds.
    for (refused, worded) in [
        (AgentError::Prompt(cause.into()), &prompt),
        (AgentError::PromptAfterWork(cause.into()), &after_work),
    ] {
        assert_eq!(&AgentError::Refused(Box::new(refused)).to_string(), worded);
    }
    assert!(
        prompt.contains("Nothing ran")
            && prompt.contains("has not read your messages")
            && prompt.contains("still queued")
            && prompt.contains(SEND_ANY),
        "{prompt}"
    );
    assert!(
        after_work.contains("ran Python")
            && after_work.contains("What ran is kept in the conversation")
            && after_work.contains("still queued")
            && after_work.contains(SEND_TO_CONTINUE)
            && after_work.contains("not a copy of an earlier one"),
        "{after_work}"
    );
    for text in [&terminal, &after_work_terminal] {
        assert!(
            text.contains(RESEND_FAILS) && text.contains("start a new session"),
            "{text}"
        );
        assert!(!says_to_send(text), "{text}");
    }
    assert!(
        after_work_terminal.contains("What ran is kept in the conversation"),
        "{after_work_terminal}"
    );
    assert!(!terminal.contains("ran Python"), "{terminal}");
}

/// A key every model of an alias refuses is not an outage to wait out, and the
/// round says so rather than advising a resend that fails the same way. The
/// reasons stay: they are how the person finds which key.
#[tokio::test]
async fn a_key_every_model_refuses_is_not_worth_resending() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_REFUSED_EVERYWHERE";
    let (head, _head_requests) = mock_http::start(vec![failure(401)]).await;
    let (tail, _tail_requests) = mock_http::start(vec![failure(401)]).await;
    let cfg = chain_config(
        vars,
        (Style::Messages, &format!("http://{head}"), ""),
        (Style::Messages, &format!("http://{tail}"), ""),
    );
    let mut agent = chained_agent(vars, Events::off(), &cfg).await;

    post(&agent, "hello").await;
    let (err, ran) = failed_round(
        within(agent.round())
            .await
            .expect_err("every model refused"),
    );
    assert!(
        err.contains("every model candidate failed terminally; tried:"),
        "{err}"
    );
    for reason in ["head", "tail", "401"] {
        assert!(err.contains(reason), "{reason}: {err}");
    }
    assert!(
        err.contains(RESEND_FAILS) && err.contains("start a new session"),
        "{err}"
    );
    assert!(!says_to_send(&err), "{err}");
    assert!(!ran, "no Python ran: {err}");
    shut_down(agent).await;
}

/// ...and when the round had already run Python, it still says what that
/// kept, and no longer says to continue.
#[tokio::test]
async fn a_refusal_after_python_ran_keeps_it_and_says_resending_will_not_help() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_REFUSED_AFTER_WORK";
    let (head, _head_requests) =
        mock_http::start(vec![submit("toolu_1", "x = 41"), failure(401)]).await;
    let (tail, _tail_requests) = mock_http::start(vec![failure(403)]).await;
    let cfg = chain_config(
        vars,
        (Style::Messages, &format!("http://{head}"), ""),
        (Style::Messages, &format!("http://{tail}"), ""),
    );
    let (events, mut submitted) = watched(None).await;
    let mut agent = chained_agent(vars, events, &cfg).await;

    post(&agent, "set x").await;
    let (err, ran) = failed_round(
        within(agent.round())
            .await
            .expect_err("every model refused"),
    );
    assert!(ran, "{err}");
    assert_eq!(submissions(&mut submitted), ["x = 41"]);
    assert!(
        err.contains("failed after the agent ran Python")
            && err.contains("What ran is kept in the conversation"),
        "{err}"
    );
    assert!(
        err.contains(RESEND_FAILS) && err.contains("start a new session"),
        "{err}"
    );
    assert!(
        !says_to_send(&err) && !err.contains("not a copy of an earlier one"),
        "{err}"
    );
    shut_down(agent).await;
}

/// A lone model's refusal is the same failure with one reason, and the same
/// advice. Nothing about it needed a chain.
#[tokio::test]
async fn a_lone_model_that_is_refused_says_resending_will_not_help() {
    let (mut agent, _requests) = agent_over(
        "OUTRIG_TEST_AGENT_REFUSED_ALONE",
        MODEL,
        "max-tokens = 4096",
        vec![failure(401)],
    )
    .await;

    post(&agent, "hello").await;
    let (err, ran) = failed_round(within(agent.round()).await.expect_err("the model refused"));
    assert!(err.contains("401"), "{err}");
    assert!(err.contains(RESEND_FAILS) && !says_to_send(&err), "{err}");
    assert!(!ran, "{err}");
    shut_down(agent).await;
}

/// A failure that can lift still says to send another message: a rate limit
/// that outlasted the budget, alone or as the one reason in a chain that could.
/// The chain's other model being refused does not change that.
#[tokio::test]
async fn a_rate_limit_that_outlasted_the_budget_still_says_to_send_another() {
    let (mut agent, _requests) = agent_over(
        "OUTRIG_TEST_AGENT_RATE_LIMITED_ALONE",
        MODEL,
        "max-tokens = 4096",
        vec![failure(429)],
    )
    .await;
    post(&agent, "hello").await;
    let (err, _) = failed_round(within(agent.round()).await.expect_err("rate limited"));
    assert!(err.contains("429") && err.contains(SEND_ANY), "{err}");
    assert!(!err.contains(RESEND_FAILS), "{err}");
    shut_down(agent).await;

    let vars = "OUTRIG_TEST_AGENT_FAILOVER_RATE_LIMITED_TAIL";
    let (head, _head_requests) = mock_http::start(vec![failure(401)]).await;
    let (tail, _tail_requests) = mock_http::start(vec![failure(429)]).await;
    let cfg = chain_config(
        vars,
        (Style::Messages, &format!("http://{head}"), ""),
        (Style::Messages, &format!("http://{tail}"), ""),
    );
    let mut agent = chained_agent(vars, Events::off(), &cfg).await;
    post(&agent, "hello").await;
    let (err, _) = failed_round(within(agent.round()).await.expect_err("every model failed"));
    assert!(
        err.contains("every model candidate failed; tried:") && err.contains(SEND_ANY),
        "{err}"
    );
    assert!(!err.contains(RESEND_FAILS), "{err}");
    shut_down(agent).await;
}

/// A response that did not decode -- a `200` whose body is no message, which
/// rig reads as a reply the provider never ended -- fails the round when no
/// retry budget lets the call be made again, but a later call may not come
/// back that way, so the round still says to send another -- and the next
/// round, sent, goes on.
#[tokio::test]
async fn a_response_that_did_not_decode_still_says_to_send_another() {
    let (mut agent, _requests) = agent_over(
        "OUTRIG_TEST_AGENT_UNDECODABLE",
        MODEL,
        "max-tokens = 4096",
        vec![undecodable(), text_reply("recovered")],
    )
    .await;

    post(&agent, "hello").await;
    let (err, ran) = failed_round(
        within(agent.round())
            .await
            .expect_err("the response did not decode"),
    );
    assert!(
        err.contains("the reply ended before the provider ended it"),
        "{err}"
    );
    assert!(
        err.contains(SEND_ANY) && !err.contains(RESEND_FAILS),
        "{err}"
    );
    assert!(!ran, "{err}");

    assert_eq!(round(&mut agent, "again").await, "recovered");
    shut_down(agent).await;
}

/// A gateway that accepted a request which then failed -- an overload, a
/// timeout -- answers `200` with the provider's error envelope. rig reads that as
/// a provider response with a success status, and nothing in the status says it
/// cannot clear: the next request can succeed in the same session, so the round
/// says to send another.
#[tokio::test]
async fn an_error_sent_with_a_success_status_still_says_to_send_another() {
    for style in Style::ALL {
        let (mut agent, _requests) = agent_in(
            style,
            "OUTRIG_TEST_AGENT_ERROR_IN_A_200",
            MODEL,
            "",
            "max-tokens = 4096",
            vec![style.failed_after_accepting(), style.text("recovered")],
        )
        .await;

        post(&agent, "hello").await;
        let (err, ran) = failed_round(
            within(agent.round())
                .await
                .expect_err("the provider reported a failure"),
        );
        assert!(err.contains("ProviderResponseError"), "{style:?}: {err}");
        assert!(
            err.contains(SEND_ANY) && !err.contains(RESEND_FAILS),
            "{style:?}: {err}"
        );
        assert!(!ran, "{style:?}: {err}");

        assert_eq!(round(&mut agent, "again").await, "recovered", "{style:?}");
        shut_down(agent).await;
    }
}

/// A fallback whose window cannot hold the round's latest turn is not sent the
/// call, and with a head that refuses every call that exhausts the chain. The
/// turn stays in the conversation and the next round's view leaves it out, so
/// the fallback answers it: the round says to send another rather than to start
/// a new session.
#[tokio::test]
async fn a_turn_a_fallback_cannot_hold_does_not_end_the_session() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_TAIL_TOO_SMALL";
    let (head, _head_requests) =
        mock_http::start(vec![failure(401), failure(401), failure(401)]).await;
    let (tail, mut tail_requests) = mock_http::start(vec![
        submit("toolu_big", "print('x' * 60000)"),
        text_reply("recovered"),
    ])
    .await;
    let cfg = chain_config(
        vars,
        (Style::Messages, &format!("http://{head}"), ""),
        (
            Style::Messages,
            &format!("http://{tail}"),
            "context-window = 7000\nmax-tokens = 1024",
        ),
    );
    let mut agent = chained_agent(vars, Events::off(), &cfg).await;

    post(&agent, "print a lot").await;
    let (err, ran) = failed_round(
        within(agent.round())
            .await
            .expect_err("the head refused and the tail could not hold the turn"),
    );
    assert!(ran, "the tail ran the call before it was too large: {err}");
    assert!(
        err.contains("401") && err.contains("7000-token context window"),
        "{err}"
    );
    assert!(
        err.contains(SEND_TO_CONTINUE) && !err.contains(RESEND_FAILS),
        "{err}"
    );
    assert!(!err.contains("failed terminally"), "{err}");
    assert_eq!(
        mock_http::drain(&mut tail_requests).len(),
        1,
        "the tail was never sent the call it could not hold"
    );

    assert_eq!(round(&mut agent, "go on").await, "recovered");
    let second = mock_http::drain(&mut tail_requests)
        .pop()
        .expect("the tail's second request");
    assert_eq!(count(&second, "xxxxxxxxxx"), 0, "{:#}", second.body);
    shut_down(agent).await;
}

/// The fourth round's replies [`a_refused_call_that_carried_a_same_role_pair_says_so`]
/// scripts, ending in `last`.
fn refused_pair_script(last: CannedResponse) -> Vec<CannedResponse> {
    vec![
        text_reply("first"),
        submit("call_a", "a = 1"),
        submit("call_b", "b = 2"),
        text_reply("second"),
        text_reply("third"),
        submit("call_p", "runtime.context.promote(2)"),
        last,
    ]
}

/// A refusal at the head of a chain says where it came from, as it does for a
/// model with no alias, though the chain's own error carries no status of its
/// own: it is the head's reason that does.
#[tokio::test]
async fn a_refused_call_through_a_chain_says_where_it_was_refused() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_REFUSED_PAIR";
    let (head, _head_requests) = mock_http::start(refused_pair_script(failure(400))).await;
    let (tail, _tail_requests) = mock_http::start(vec![failure(401)]).await;
    let cfg = chain_config(
        vars,
        (Style::Messages, &format!("http://{head}"), ""),
        (Style::Messages, &format!("http://{tail}"), ""),
    );
    let mut agent = chained_agent(vars, Events::off(), &cfg).await;

    let err = refused_fourth_round(&mut agent).await;
    assert!(
        err.contains(
            "The conversation it was sent left turns out, which put two of the model's \
             replies in a row, where turn 2 begins"
        ) && err.contains(r#"set [providers.first].role-alternation = "strict""#)
            && err.contains("doc/reference/cli.md"),
        "{err}"
    );
    assert!(
        err.contains("tail") && err.contains("401"),
        "the chain's reasons stay: {err}"
    );
}

/// The hint names the row of the model that refused and speaks of the view it
/// was sent, so a refusal by a later model, when the head failed some other
/// way, earns one that names the later model's provider and not the head's.
#[tokio::test]
async fn a_later_models_refusal_earns_a_hint_naming_its_own_row() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_REFUSED_LATER";
    let (head, _head_requests) = mock_http::start(refused_pair_script(failure(503))).await;
    let (tail, _tail_requests) = mock_http::start(vec![failure(400)]).await;
    let cfg = chain_config(
        vars,
        (Style::Messages, &format!("http://{head}"), ""),
        (Style::Messages, &format!("http://{tail}"), ""),
    );
    let mut agent = chained_agent(vars, Events::off(), &cfg).await;

    let err = refused_fourth_round(&mut agent).await;
    assert!(err.contains("503") && err.contains("400"), "{err}");
    assert!(
        err.contains("where turn 2 begins")
            && err.contains(r#"set [providers.second].role-alternation = "strict""#),
        "{err}"
    );
    assert!(
        !err.contains("[providers.first]"),
        "the head was not refused: {err}"
    );
}

/// A call that moves to a model whose provider requires the user's and the
/// model's turns to alternate is assembled again for it: the head was sent
/// the pair, and the model the call moved to is not. The move's own
/// `model.call` names what was withheld, and the log rebuilds both.
#[tokio::test]
async fn a_move_to_a_strict_model_is_sent_a_conversation_that_alternates() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_STRICT";
    let (head, mut head_requests) = mock_http::start(vec![
        text_reply("first"),
        submit("call_a", "a = 1"),
        submit("call_b", "b = 2"),
        text_reply("second"),
        text_reply("third"),
        submit("call_p", "runtime.context.promote(2)"),
        failure(503),
    ])
    .await;
    let (tail, mut tail_requests) =
        mock_http::start_strict(vec![Style::ChatCompletions.text("promoted")]).await;
    let mut cfg = chain_config(
        vars,
        (
            Style::Messages,
            &format!("http://{head}"),
            "max-tokens = 4096",
        ),
        (
            Style::ChatCompletions,
            &format!("http://{tail}"),
            "max-tokens = 4096",
        ),
    );
    strict(&mut cfg, "second");
    let dir = tempfile::tempdir().expect("a log dir");
    let mut agent = chained_agent(vars, events::opened(dir.path()).await, &cfg).await;
    agent.primary().history.set_window(NARROW);
    let alternation: Vec<_> = agent
        .primary()
        .agent
        .model
        .budgets()
        .map(|budget| (budget.model.as_str(), budget.alternation))
        .collect();
    assert_eq!(
        alternation,
        [
            ("head", RoleAlternation::Relaxed),
            ("tail", RoleAlternation::Strict)
        ]
    );

    for (message, reply) in [
        ("one", "first"),
        ("two", "second"),
        ("three", "third"),
        ("four", "promoted"),
    ] {
        assert_eq!(round(&mut agent, message).await, reply);
    }
    shut_down(agent).await;

    let at_head = mock_http::drain(&mut head_requests);
    let at_tail = mock_http::drain(&mut tail_requests);
    assert_eq!((at_head.len(), at_tail.len()), (7, 1));
    // The same call, as each model was sent it: the head with the promoted
    // turn 2 right after turn 0's reply (and round 3's opening after turn 2's
    // result, which rig sends in the one user message); the tail without
    // turn 2.
    let (headed, moved) = (&at_head[6], &at_tail[0]);
    assert_eq!(
        check_wire(Style::Messages, &headed.body).adjacent.len(),
        1,
        "{:#}",
        headed.body
    );
    assert!(count(headed, "call_b") > 0);
    assert_eq!(count(moved, "call_b"), 0, "{:#}", moved.body);
    assert!(strict_refusal(&moved.body).is_none(), "{:#}", moved.body);
    assert!(
        check_wire(Style::ChatCompletions, &moved.body)
            .unpaired
            .is_empty()
    );

    let records = events::recorded(dir.path());
    let kinds = events::kinds(&records);
    let failover = at(&kinds, "model.failover", 0);
    let head_call = *events::of_kind(&records[..failover], "model.call")
        .last()
        .expect("the head's manifest of the call");
    let moved_call = &records[at(&kinds, "model.call", failover)]["data"];
    assert_eq!(head_call["budget"]["model"], "head");
    assert_eq!(
        head_call["adjacent"],
        json!([{"turn": 2, "role": "assistant"}, {"turn": 4, "role": "user"}]),
        "{head_call:#}"
    );
    assert_eq!(head_call["withheld"], json!([]));
    assert_eq!(moved_call["budget"]["model"], "tail");
    assert_eq!(moved_call["adjacent"], json!([]), "{moved_call:#}");
    assert_eq!(
        moved_call["withheld"],
        json!([{"turn": 2, "why": "promoted"}]),
        "{moved_call:#}"
    );
    each_call_rebuilds(
        &records,
        &[
            ("head", Style::Messages, &at_head),
            ("tail", Style::ChatCompletions, &at_tail),
        ],
    );
}

/// The check `0003-12` left for this task: a call that moves to a model with
/// a smaller window is sent a view assembled for that window, not the head's.
/// The head's view carried round 1's large turn; the tail's leaves it out, and
/// the move's manifest says so, names the tail's allowance, and rebuilds what
/// the tail received. Each model's own output ceiling reaches the wire with
/// it, as building settled and the log recorded it.
#[tokio::test]
async fn a_move_to_a_smaller_window_is_sent_a_view_assembled_for_it() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_REBUDGET";
    let (head, mut head_requests) = mock_http::start(vec![
        submit("toolu_big", "print('a' * 15000)"),
        text_reply("first"),
        failure(503),
    ])
    .await;
    let (tail, mut tail_requests) = mock_http::start(vec![text_reply("second")]).await;
    let cfg = chain_config(
        vars,
        (
            Style::Messages,
            &format!("http://{head}"),
            "max-tokens = 4096",
        ),
        (
            Style::Messages,
            &format!("http://{tail}"),
            "max-tokens = 1024\ncontext-window = 6000",
        ),
    );
    let dir = tempfile::tempdir().expect("a log dir");
    let mut agent = chained_agent(vars, events::opened(dir.path()).await, &cfg).await;
    let ceilings: Vec<_> = agent
        .primary()
        .agent
        .model
        .budgets()
        .map(|budget| (budget.model.as_str(), budget.max_tokens))
        .collect();
    assert_eq!(ceilings, [("head", Some(4096)), ("tail", Some(1024))]);

    assert_eq!(round(&mut agent, "make a large result").await, "first");
    assert_eq!(round(&mut agent, "and then?").await, "second");
    shut_down(agent).await;

    let at_head = mock_http::drain(&mut head_requests);
    let at_tail = mock_http::drain(&mut tail_requests);
    assert_eq!((at_head.len(), at_tail.len()), (3, 1));
    // The same call, as each model was sent it.
    let (headed, moved) = (&at_head[2], &at_tail[0]);
    tool_result(headed, "toolu_big");
    assert!(
        !moved.body.to_string().contains("toolu_big"),
        "the tail's window leaves the large turn out: {:#}",
        moved.body
    );
    assert!(check_wire(Style::Messages, &moved.body).unpaired.is_empty());
    assert_eq!(headed.body["max_tokens"], 4096);
    assert_eq!(moved.body["max_tokens"], 1024);

    let records = events::recorded(dir.path());
    let kinds = events::kinds(&records);
    assert_eq!(
        events::of_kind(&records, "model.instructions")[0]["max_tokens"],
        4096,
        "the head's ceiling, as the head's call carried it"
    );
    let failover = at(&kinds, "model.failover", 0);
    let head_call = *events::of_kind(&records[..failover], "model.call")
        .last()
        .expect("the head's manifest of the call");
    let moved_call = &records[at(&kinds, "model.call", failover)]["data"];
    assert_eq!(head_call["budget"]["model"], "head");
    assert_eq!(
        moved_call["budget"],
        json!({
            "model": "tail",
            "window": 6000,
            "window_source": "configured",
            "reserve": 1024,
            "overhead": moved_call["budget"]["overhead"],
            "estimate_scale": 1.0,
            "max_tokens": 1024,
            "role_alternation": "relaxed",
        })
    );
    // Turn 0 is round 1's opening, the call, and its large result.
    assert_eq!(head_call["evicted"], json!([]), "{head_call:#}");
    assert_eq!(
        moved_call["evicted"],
        json!([{"turn": 0, "why": "first"}]),
        "{moved_call:#}"
    );

    let turns = logged_turns(&records);
    for (call, request) in [(head_call, headed), (moved_call, moved)] {
        assert_eq!(
            on_the_wire(Style::Messages, rebuilt(&turns, call)),
            conversation(Style::Messages, request)
        );
    }
}

/// A turn too large for the head's window, whose fallback's window holds it,
/// is sent to the fallback: the chain is what assembles each model's view, and
/// the head's window is no more the call's last word than any other's. The
/// head was sent the call before it, whose view fit. Its manifest is not
/// recorded, since no view was sent, and the fallback's is, naming its own
/// allowance; the log rebuilds what each received.
#[tokio::test]
async fn a_turn_too_large_for_the_head_is_sent_to_a_fallback_that_holds_it() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_HEAD_TOO_SMALL";
    let (head, mut head_requests) =
        mock_http::start(vec![submit("toolu_big", "print('x' * 60000)")]).await;
    let (tail, mut tail_requests) = mock_http::start(vec![text_reply("done")]).await;
    let cfg = chain_config(
        vars,
        (
            Style::Messages,
            &format!("http://{head}"),
            "context-window = 7000\nmax-tokens = 1024",
        ),
        (Style::Messages, &format!("http://{tail}"), ""),
    );
    let dir = tempfile::tempdir().expect("a log dir");
    let mut agent = chained_agent(vars, events::opened(dir.path()).await, &cfg).await;

    assert_eq!(round(&mut agent, "print a lot").await, "done");
    shut_down(agent).await;

    let at_head = mock_http::drain(&mut head_requests);
    let at_tail = mock_http::drain(&mut tail_requests);
    assert_eq!((at_head.len(), at_tail.len()), (1, 1));
    assert!(
        count(&at_tail[0], "xxxxxxxxxx") > 0,
        "the fallback carried the turn: {:#}",
        at_tail[0].body
    );

    let records = events::recorded(dir.path());
    let kinds = events::kinds(&records);
    let failover = &records[at(&kinds, "model.failover", 0)]["data"];
    assert_eq!(
        (&failover["from"], &failover["to"]),
        (&json!("head"), &json!("tail"))
    );
    assert!(
        failover["error"]
            .as_str()
            .is_some_and(|error| error.contains("7000-token context window")),
        "{failover:#}"
    );
    let models: Vec<_> = events::of_kind(&records, "model.call")
        .iter()
        .map(|call| call["budget"]["model"].as_str().expect("a model"))
        .collect();
    assert_eq!(
        models,
        ["head", "tail"],
        "the head's second call was not assembled, so none is recorded for it"
    );
    each_call_rebuilds(
        &records,
        &[
            ("head", Style::Messages, &at_head),
            ("tail", Style::Messages, &at_tail),
        ],
    );
}

/// A turn no model of the chain can hold ends the round as a lone model's
/// does, keeping the turn and saying which one it was and what each model had
/// room for; the call is made to none, and the next round, whose view leaves
/// the turn out, goes on.
#[tokio::test]
async fn a_turn_no_model_of_the_chain_can_hold_ends_its_round_and_later_rounds_go_on() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_NONE_HOLDS";
    let (head, mut head_requests) = mock_http::start(vec![
        submit("toolu_big", "print('x' * 60000)"),
        text_reply("two"),
    ])
    .await;
    let (tail, mut tail_requests) = mock_http::start(vec![text_reply("unused")]).await;
    let cfg = chain_config(
        vars,
        (
            Style::Messages,
            &format!("http://{head}"),
            "context-window = 7000\nmax-tokens = 1024",
        ),
        (
            Style::Messages,
            &format!("http://{tail}"),
            "context-window = 8000\nmax-tokens = 1024",
        ),
    );
    let mut agent = chained_agent(vars, Events::off(), &cfg).await;

    let reply = round(&mut agent, "print a lot").await;
    assert!(
        reply.starts_with("(round ended: no model candidate has room for the call; tried:\n"),
        "{reply}"
    );
    for needle in [
        "  head -- turn 0 of round 1",
        "  tail -- turn 0 of round 1",
        "a call to head has room for",
        "a call to tail has room for",
        "7000-token context window",
        "8000-token context window",
    ] {
        assert!(reply.contains(needle), "{needle:?} in {reply}");
    }
    assert_eq!(agent.primary().history.len(), 1, "the turn is kept");
    assert_eq!(
        mock_http::drain(&mut head_requests).len(),
        1,
        "the head was sent the call before the turn existed, and none after"
    );
    assert!(
        mock_http::drain(&mut tail_requests).is_empty(),
        "no call was made to the fallback"
    );

    assert_eq!(round(&mut agent, "two").await, "two");
    let second = mock_http::drain(&mut head_requests)
        .pop()
        .expect("round two");
    assert_eq!(count(&second, "xxxxxxxxxx"), 0, "{:#}", second.body);
    shut_down(agent).await;
}

/// The blocks of `kind` in the messages `request` carried, as the Anthropic
/// API received them.
pub(super) fn blocks(request: &RecordedRequest, kind: &str) -> Vec<serde_json::Value> {
    messages(request)
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == kind)
        .cloned()
        .collect()
}

/// Anthropic's own signed thinking goes back to Anthropic as it came: what
/// keeps a call to another provider valid must not strip it from the one that
/// wrote it. Each call asks the API to drop a block whose conversation a cut
/// of the view changed, rather than refuse the call, under the beta that lets
/// it ask.
#[tokio::test]
async fn signed_thinking_goes_back_to_anthropic_whole() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_SIGNED_THINKING",
        BINDING_MODEL,
        "max-tokens = 4096",
        vec![
            submit("toolu_1", "print('ran')").with_reasoning("weighing it"),
            text_reply("done"),
        ],
    )
    .await;

    assert_eq!(round(&mut agent, "run it").await, "done");

    let recorded = mock_http::drain(&mut requests);
    assert_eq!(
        blocks(&recorded[1], "thinking"),
        [json!({
            "type": "thinking",
            "thinking": "weighing it",
            "signature": mock_http::SIGNATURE,
        })]
    );
    for request in &recorded {
        assert_eq!(
            request.body["thinking"],
            json!({
                "type": "adaptive",
                "block_binding": {"prefix_mismatch_behavior": "drop_block"},
            })
        );
        assert_eq!(
            request.header("anthropic-beta"),
            Some("thinking-binding-controls-2026-08-01")
        );
    }
}

/// An endpoint that does not take the thinking-binding beta refuses a call
/// that asks for `drop_block`. The call is sent again without the field or
/// the header, and so is every later one, and the round goes on. Stale
/// thinking is left out on the client either way, so the thinking the
/// answer to it holds goes back as before.
#[tokio::test]
async fn a_refused_drop_block_is_sent_again_without_it() {
    let var = "OUTRIG_TEST_AGENT_UNBINDING";
    let (addr, mut requests) = mock_http::start_unbinding(vec![
        submit("toolu_1", "print('ran')").with_reasoning("weighing it"),
        text_reply("done"),
    ])
    .await;
    let cfg = config_in(
        Style::Messages,
        addr,
        var,
        BINDING_MODEL,
        "",
        "max-tokens = 4096",
    );
    let mut agent = agent_of(&cfg, var, Events::off()).await;

    assert_eq!(round(&mut agent, "run it").await, "done");
    shut_down(agent).await;

    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 3, "refused, sent again, then the next call");
    assert!(
        recorded[0]
            .body
            .pointer("/thinking/block_binding")
            .is_some(),
        "{:#}",
        recorded[0].body
    );
    assert_eq!(
        recorded[0].header("anthropic-beta"),
        Some("thinking-binding-controls-2026-08-01")
    );
    for request in &recorded {
        assert_prompt_caching(request);
    }
    for request in &recorded[1..] {
        assert!(request.body.get("thinking").is_none(), "{:#}", request.body);
        assert_eq!(request.header("anthropic-beta"), None);
    }
    assert_eq!(
        blocks(&recorded[2], "thinking").len(),
        1,
        "{:#}",
        recorded[2].body
    );
}

/// A call that moves from an OpenAI-compatible model to Anthropic's is sent
/// the earlier reasoning the first one wrote as Anthropic takes it: not at
/// all, since there is no signature to send it with, and a thinking block
/// without one is a request Anthropic refuses. The conversation keeps it.
#[tokio::test]
async fn reasoning_another_provider_wrote_is_not_sent_to_anthropic() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_FOREIGN_REASONING";
    let (head, mut head_requests) = mock_http::start(vec![
        Style::ChatCompletions
            .submit("call_1", "print('ran')")
            .with_reasoning("thinking it over"),
        Style::ChatCompletions.failure(503),
    ])
    .await;
    let (tail, mut tail_requests) =
        mock_http::start(vec![text_reply("finished on Anthropic")]).await;
    let cfg = chain_config(
        vars,
        (Style::ChatCompletions, &format!("http://{head}"), ""),
        (Style::Messages, &format!("http://{tail}"), ""),
    );
    let dir = tempfile::tempdir().expect("a log dir");
    let mut agent = chained_agent(vars, events::opened(dir.path()).await, &cfg).await;

    assert_eq!(round(&mut agent, "run it").await, "finished on Anthropic");
    shut_down(agent).await;

    let moved = mock_http::drain(&mut tail_requests);
    assert_eq!(moved.len(), 1);
    assert_prompt_caching(&moved[0]);
    assert!(
        blocks(&moved[0], "thinking").is_empty(),
        "{:#}",
        moved[0].body
    );
    assert!(
        check_wire(Style::Messages, &moved[0].body)
            .unpaired
            .is_empty()
    );
    assert_eq!(tool_result(&moved[0], "call_1"), "ran\n");
    let records = events::recorded(dir.path());
    assert!(
        events::of_kind(&records, "turn.committed")[0]["messages"]
            .to_string()
            .contains("thinking it over"),
        "the conversation keeps what the model wrote"
    );
    let headed = mock_http::drain(&mut head_requests);
    for request in &headed {
        assert!(
            !request.body.to_string().contains("cache_control"),
            "{:#}",
            request.body
        );
        assert!(request.body.get("thinking").is_none(), "{:#}", request.body);
        assert_eq!(request.header("anthropic-beta"), None);
    }
    each_call_rebuilds(
        &records,
        &[
            ("head", Style::ChatCompletions, &headed),
            ("tail", Style::Messages, &moved),
        ],
    );
}

/// The same when the Anthropic model is the head: a later call starts there
/// again, and leaves out what the OpenAI-compatible model it moved to on the
/// call before reasoned. Every call's record rebuilds what its model received.
#[tokio::test]
async fn the_anthropic_head_is_sent_none_of_the_reasoning_its_fallback_wrote() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_FOREIGN_REASONING_HEAD";
    let (head, mut head_requests) =
        mock_http::start(vec![failure(503), text_reply("finished on the head")]).await;
    let (tail, mut tail_requests) = mock_http::start(vec![
        Style::ChatCompletions
            .submit("call_1", "print('ran')")
            .with_reasoning("thinking it over"),
    ])
    .await;
    let cfg = chain_config(
        vars,
        (Style::Messages, &format!("http://{head}"), ""),
        (Style::ChatCompletions, &format!("http://{tail}"), ""),
    );
    let dir = tempfile::tempdir().expect("a log dir");
    let mut agent = chained_agent(vars, events::opened(dir.path()).await, &cfg).await;

    assert_eq!(round(&mut agent, "run it").await, "finished on the head");
    shut_down(agent).await;

    let headed = mock_http::drain(&mut head_requests);
    let moved = mock_http::drain(&mut tail_requests);
    assert_eq!((headed.len(), moved.len()), (2, 1));
    assert!(
        blocks(&headed[1], "thinking").is_empty(),
        "{:#}",
        headed[1].body
    );
    assert_eq!(
        tool_result(&headed[1], "call_1"),
        "ran
"
    );
    let records = events::recorded(dir.path());
    let calls = events::of_kind(&records, "model.call");
    assert_eq!(
        calls.last().expect("the head's second call")["left_out"],
        json!([{"turn": 0, "message": 1, "part": 0, "reason": "other-provider"}]),
        "the opening, then the reply whose reasoning is left out"
    );
    each_call_rebuilds(
        &records,
        &[
            ("head", Style::Messages, &headed),
            ("tail", Style::ChatCompletions, &moved),
        ],
    );
}

/// A request that cannot succeed as sent -- one a provider answers with a
/// redirect, which is not followed, even to its own address -- is not
/// retried: the call moves to the next model at once, with its retry budget
/// unspent.
#[tokio::test]
async fn a_redirect_moves_on_without_retrying() {
    let vars = "OUTRIG_TEST_AGENT_FAILOVER_REDIRECT_LOOP";
    let (head, mut head_requests) =
        mock_http::start(vec![failure(307).header("Location", "/v1/messages")]).await;
    let (tail, _tail_requests) = mock_http::start(vec![text_reply("from the tail")]).await;
    let mut cfg = chain_config(
        vars,
        (Style::Messages, &format!("http://{head}"), ""),
        (Style::Messages, &format!("http://{tail}"), ""),
    );
    retrying(&mut cfg, "first");
    let dir = tempfile::tempdir().expect("a log dir");
    let mut agent = chained_agent(vars, events::opened(dir.path()).await, &cfg).await;

    assert_eq!(round(&mut agent, "hi").await, "from the tail");
    shut_down(agent).await;

    assert_eq!(
        mock_http::drain(&mut head_requests).len(),
        1,
        "the redirect is neither followed nor retried"
    );
    let records = events::recorded(dir.path());
    assert_eq!(
        events::of_kind(&records, "model.retry"),
        Vec::<&serde_json::Value>::new()
    );
    assert_eq!(events::of_kind(&records, "model.failover").len(), 1);
}

/// Anthropic's overloaded status is temporary: the same model is asked again
/// after the wait, and the call does not move.
#[tokio::test]
async fn an_overloaded_model_is_retried_rather_than_left() {
    assert_retried_rather_than_left("OUTRIG_TEST_AGENT_RETRY_OVERLOADED", 529).await;
}

/// Cloudflare's `520`, in front of a proxied endpoint, is in no list of the
/// standard statuses and is as temporary: every `5xx` is retried.
#[tokio::test]
async fn a_cloudflare_status_is_retried_rather_than_left() {
    assert_retried_rather_than_left("OUTRIG_TEST_AGENT_RETRY_CLOUDFLARE", 520).await;
}

/// A head that answers `status` once and then replies: the call is asked of
/// the head again after the wait, and does not move to the tail.
async fn assert_retried_rather_than_left(vars: &str, status: u16) {
    assert_response_retried_rather_than_left(vars, failure(status), &status.to_string()).await;
}

#[tokio::test]
async fn a_cut_off_body_is_retried_rather_than_left() {
    assert_response_retried_rather_than_left(
        "OUTRIG_TEST_AGENT_CHAIN_CUT_OFF",
        text_reply("lost").cut_off(),
        "end of file before message length reached",
    )
    .await;
}

async fn assert_response_retried_rather_than_left(
    vars: &str,
    response: CannedResponse,
    cause: &str,
) {
    let (head, mut head_requests) = mock_http::start(vec![
        response.header("Retry-After", 0),
        text_reply("from the head"),
    ])
    .await;
    let (tail, mut tail_requests) = mock_http::start(vec![text_reply("from the tail")]).await;
    let mut cfg = chain_config(
        vars,
        (Style::Messages, &format!("http://{head}"), ""),
        (Style::Messages, &format!("http://{tail}"), ""),
    );
    retrying(&mut cfg, "first");
    let dir = tempfile::tempdir().expect("a log dir");
    let mut agent = chained_agent(vars, events::opened(dir.path()).await, &cfg).await;

    assert_eq!(round(&mut agent, "hi").await, "from the head");
    shut_down(agent).await;

    assert_eq!(mock_http::drain(&mut head_requests).len(), 2);
    assert!(mock_http::drain(&mut tail_requests).is_empty());
    let records = events::recorded(dir.path());
    let retries = events::of_kind(&records, "model.retry");
    assert_eq!(retries.len(), 1, "{retries:#?}");
    assert!(
        retries[0]["error"]
            .as_str()
            .is_some_and(|error| error.contains(cause)),
        "{}",
        retries[0]
    );
    assert!(events::of_kind(&records, "model.failover").is_empty());
}

// ---------------------------------------------------------------------------- through podman

// ---------------------------------------------------------------------------- Ctrl-C

/// What the host did while it waited is said alongside the outcome, each thing
/// on its own. A runaway interrupt is not pinned on a target: it may have
/// ended another execution's task, or this code may have caught it, and a
/// clean run is described as one either way. A user's stop is still said when
/// the host went on to interrupt a runaway, and an automatic give-up after it
/// is not reported as the user asking twice.
#[test]
fn what_was_done_is_rendered_with_the_outcome_it_led_to() {
    let render_one = |outcome: &Outcome, waited| render(Vec::new(), outcome, waited, 4096).0;
    let interrupted = raised("", "KeyboardInterrupt: interrupted by outrig");
    let user = Waited {
        user_stopped: true,
        ..Waited::default()
    };
    let runaway = Waited {
        runaway_interrupted: true,
        ..Waited::default()
    };
    let both = Waited {
        user_stopped: true,
        ..runaway
    };

    let raised_runaway = render_one(&interrupted, runaway);
    assert!(
        raised_runaway.starts_with(
            "[this code raised KeyboardInterrupt: interrupted by outrig: the event loop"
        ),
        "{raised_runaway}"
    );
    assert!(
        raised_runaway.contains("asyncio.create_task(asyncio.to_thread(...), name=\"tests\")")
            && raised_runaway.contains("`runtime.wait` and a `timeout=`"),
        "{raised_runaway}"
    );

    let finished = render_one(&ok("fine\n"), runaway);
    assert!(
        finished.contains("the call then ran to completion"),
        "{finished}"
    );
    assert!(!finished.contains("not this code"), "{finished}");
    assert!(finished.ends_with("fine\n"), "{finished}");

    for outcome in [&interrupted, &ok("fine\n")] {
        let text = render_one(outcome, both);
        assert!(
            text.starts_with("[the user interrupted this call, and the event loop"),
            "{text}"
        );
        assert!(text.contains("does not stop the processes"), "{text}");
    }
    assert!(
        render_one(&ok("fine\n"), user).starts_with("[the user interrupted this call, but it ran")
    );

    let id = exec_id(7);
    let unresolved = Outcome::Unknown(Unknown::Unresolved { id });
    let exhausted = render_one(
        &unresolved,
        Waited {
            gave_up: Some(GaveUp::Runaway),
            ..both
        },
    );
    assert!(
        exhausted.contains("kept spinning through 3 interrupts"),
        "{exhausted}"
    );
    assert!(!exhausted.contains("twice"), "{exhausted}");
    let twice = render_one(
        &unresolved,
        Waited {
            gave_up: Some(GaveUp::User),
            ..user
        },
    );
    assert!(twice.contains("the user interrupted it twice"), "{twice}");

    for (verdict, says) in [
        (Verdict::Spinning, "has interrupted it"),
        (Verdict::Blocked, "blocked in a call"),
        (Verdict::Turning, "suspended on an await"),
        (Verdict::Starved, "native code"),
    ] {
        let refused = render_one(
            &Outcome::Refused {
                holder: id,
                checked: Some(verdict),
            },
            Waited::default(),
        );
        assert!(
            refused.starts_with("Not run: execution 7 still holds"),
            "{refused}"
        );
        assert!(refused.contains(says), "{verdict:?}: {refused}");
    }
}

/// A file the code under test creates once it is running, so a press lands
/// in its body rather than before it starts.
struct Running(tempfile::TempDir);

impl Running {
    fn new() -> Self {
        Self(tempfile::tempdir().expect("tempdir"))
    }

    fn path(&self) -> std::path::PathBuf {
        self.0.path().join("running")
    }

    /// `source`, run once the file exists.
    fn then(&self, source: &str) -> String {
        format!("open({:?}, 'w').close()\n{source}", self.path())
    }

    /// Python that creates the file once the loop turns again. Put just before
    /// an `await`, it is created once that await has suspended.
    fn when_parked(&self) -> String {
        format!(
            "asyncio.get_running_loop().call_soon(lambda: open({:?}, 'w').close())",
            self.path()
        )
    }

    /// Wait for the file to exist.
    async fn reached(&self) {
        while !self.path().exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }
}

/// Run `prompt` as a round, pressing Ctrl-C `presses` times once `running`
/// exists, and return the round's reply with what each press said.
async fn round_pressed(
    agent: &mut Session,
    prompt: &str,
    running: &Running,
    presses: usize,
) -> (String, Vec<Option<String>>) {
    let interrupt = agent.interrupter().expect("a primary agent");
    let pressing = async {
        running.reached().await;
        (0..presses).map(|_| interrupt()).collect()
    };
    tokio::join!(round(agent, prompt), within(pressing))
}

/// A bare `await` on something that never resolves is what a user is most
/// likely to need Ctrl-C for, and what no probe can see. The press cancels it,
/// the model reads how it ended and carries on, and the slot is free for the
/// next round's code.
#[tokio::test]
async fn ctrl_c_ends_an_await_that_never_resolves_and_the_model_reads_it() {
    let running = Running::new();
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_CTRL_C_AWAIT",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit(
                "toolu_wait",
                &running.then("await asyncio.get_running_loop().create_future()"),
            ),
            text_reply("stopped it"),
            submit("toolu_next", "1 + 1"),
            text_reply("two"),
        ],
    )
    .await;

    let (reply, said) = round_pressed(&mut agent, "wait forever", &running, 1).await;
    assert_eq!(reply, "stopped it");
    let said = said[0].as_deref().expect("a call was waiting");
    assert!(said.starts_with("stopping execution"), "{said}");

    assert_eq!(round(&mut agent, "then add").await, "two");
    let recorded = mock_http::drain(&mut requests);
    let stopped = tool_result(&recorded[1], "toolu_wait");
    assert!(
        stopped.starts_with("[the user interrupted this call, and this code raised"),
        "{stopped}"
    );
    assert!(stopped.contains("CancelledError"), "{stopped}");
    assert!(!stopped.contains("before it started"), "{stopped}");
    assert!(stopped.contains("does not stop the processes"), "{stopped}");
    assert_eq!(tool_result(&recorded[3], "toolu_next"), "2\n");
}

/// With no Python running there is nothing for Ctrl-C to reach here, during
/// a round or at the prompt; the caller stops a round there by dropping it.
#[tokio::test]
async fn ctrl_c_with_no_python_running_does_nothing() {
    let (mut agent, _requests) = agent_over(
        "OUTRIG_TEST_AGENT_CTRL_C_IDLE",
        MODEL,
        "max-tokens = 4096",
        vec![submit("toolu_x", "x = 1"), text_reply("bound")],
    )
    .await;
    let interrupt = agent.interrupter().expect("a primary agent");
    assert_eq!(interrupt(), None);
    assert_eq!(agent.stop_held(), None);
    assert_eq!(round(&mut agent, "bind").await, "bound");
    assert_eq!(interrupt(), None);
    assert_eq!(agent.stop_held(), None);
}

/// Stopping one call in a turn stops the turn: the model wrote the next call
/// before it knew the first would be stopped, so it does not run until the
/// model has read that.
#[tokio::test]
async fn a_later_call_in_a_stopped_turn_is_not_run() {
    let running = Running::new();
    let batch = mock_http::message(
        json!([
            { "type": "tool_use", "id": "toolu_wait", "name": tool::NAME,
              "input": { "source": running.then("await asyncio.get_running_loop().create_future()") } },
            { "type": "tool_use", "id": "toolu_after", "name": tool::NAME,
              "input": { "source": "after = True" } },
        ]),
        "tool_use",
    );
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_CTRL_C_BATCH",
        MODEL,
        "max-tokens = 4096",
        vec![
            batch,
            text_reply("read it"),
            submit("toolu_check", "'after' in globals()"),
            text_reply("checked"),
        ],
    )
    .await;

    let (reply, _) = round_pressed(&mut agent, "two things", &running, 1).await;
    assert_eq!(reply, "read it");
    assert_eq!(round(&mut agent, "did the second run?").await, "checked");
    let recorded = mock_http::drain(&mut requests);
    let skipped = tool_result(&recorded[1], "toolu_after");
    assert!(
        skipped.contains("not run: the user interrupted"),
        "{skipped}"
    );
    assert_eq!(tool_result(&recorded[3], "toolu_check"), "False\n");
}

/// A synchronous `subprocess.run` blocks the loop, so the cancel cannot reach
/// it; the press interrupts the blocking call instead. What the child started
/// is not stopped with it, and the model is told so.
#[tokio::test]
async fn ctrl_c_on_a_blocking_run_says_what_it_leaves_running() {
    let running = Running::new();
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_CTRL_C_RUN",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit(
                "toolu_run",
                &running.then("import subprocess\nsubprocess.run(['sleep', '60'])"),
            ),
            text_reply("interrupted"),
        ],
    )
    .await;

    let (reply, _) = round_pressed(&mut agent, "sleep", &running, 1).await;
    assert_eq!(reply, "interrupted");
    let recorded = mock_http::drain(&mut requests);
    let result = tool_result(&recorded[1], "toolu_run");
    assert!(
        result.contains("KeyboardInterrupt: interrupted by outrig"),
        "{result}"
    );
    assert!(result.contains("does not stop the processes"), "{result}");
}

/// Pressed twice, the call stops waiting: the model is told the outcome is
/// unknown and not to run it again, and the execution keeps the slot, so the
/// next submission is refused behind it. The stop with nobody waiting --
/// Ctrl-C at the prompt -- cancels it again (#468), and the round after runs
/// its code, with how the holder ended reported ahead of the result.
#[tokio::test]
async fn ctrl_c_twice_stops_waiting_and_a_stop_at_the_prompt_ends_it() {
    let running = Running::new();
    let caught = running.then(
        "try:\n    await asyncio.get_running_loop().create_future()\n\
         except asyncio.CancelledError:\n    pass\n\
         await asyncio.get_running_loop().create_future()",
    );
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_CTRL_C_TWICE",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit("toolu_stubborn", &caught),
            text_reply("gave up"),
            submit("toolu_next", "1"),
            text_reply("refused"),
            submit("toolu_again", "2"),
            text_reply("ran"),
        ],
    )
    .await;

    let (reply, said) = round_pressed(&mut agent, "wait", &running, 2).await;
    assert_eq!(reply, "gave up");
    let second = said[1].as_deref().expect("a call was still waiting");
    assert!(
        second.starts_with("no longer waiting for execution"),
        "{second}"
    );
    assert_eq!(round(&mut agent, "try again").await, "refused");

    let said = agent
        .stop_held()
        .expect("an execution was left holding the interpreter");
    assert!(said.starts_with("stopping execution"), "{said}");
    slot_freed(agent.interpreter()).await;
    assert_eq!(agent.stop_held(), None);
    assert_eq!(round(&mut agent, "once more").await, "ran");

    let recorded = mock_http::drain(&mut requests);
    let unknown = tool_result(&recorded[1], "toolu_stubborn");
    assert!(unknown.contains("interrupted it twice"), "{unknown}");
    assert!(unknown.contains("Do not run it again"), "{unknown}");
    let refused = tool_result(&recorded[3], "toolu_next");
    assert!(refused.starts_with("Not run: execution"), "{refused}");
    let again = tool_result(&recorded[5], "toolu_again");
    assert!(again.contains("has since finished: it raised"), "{again}");
    assert!(again.contains("CancelledError"), "{again}");
    assert!(again.contains("[this call]\n2\n"), "{again}");
}

/// A round dropped while its code blocks in a call -- `time.sleep` here --
/// leaves that code holding the interpreter, and a cancel cannot reach a call
/// that never yields. The stop interrupts it, and the next round runs.
#[tokio::test]
async fn a_stop_breaks_the_blocking_call_a_dropped_round_left_running() {
    let running = Running::new();
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_AGENT_STOP_BLOCKED",
        MODEL,
        "max-tokens = 4096",
        vec![
            submit("toolu_sleep", &running.then("import time\ntime.sleep(60)")),
            submit("toolu_next", "2"),
            text_reply("ran"),
        ],
    )
    .await;

    dropped_round(&mut agent, "sleep", running.reached()).await;
    let said = agent
        .stop_held()
        .expect("an execution was left holding the interpreter");
    assert!(said.starts_with("stopping execution"), "{said}");
    slot_freed(agent.interpreter()).await;

    assert_eq!(round(&mut agent, "again").await, "ran");
    let recorded = mock_http::drain(&mut requests);
    let next = tool_result(&recorded[2], "toolu_next");
    assert!(next.contains("has since finished: it raised"), "{next}");
    assert!(next.contains("KeyboardInterrupt"), "{next}");
    assert!(next.contains("[this call]\n2\n"), "{next}");
}

// ---------------------------------------------------------------------------- the session

/// Every `session.state` `events` has published, in order, until its stream
/// ends.
async fn states(events: &mut Subscription) -> Vec<String> {
    let mut states = Vec::new();
    while let Some(received) = within(events.recv()).await {
        if let Received::Event(event) = received
            && let Payload::SessionState { state, .. } = &event.payload
        {
            states.push(
                serde_json::to_value(state)
                    .expect("a state encodes")
                    .as_str()
                    .expect("as its name")
                    .to_string(),
            );
        }
    }
    states
}

/// A subscriber that stops reading never holds a round up: a round fills
/// its subscription past what it holds, and runs to its end all the same.
/// When it reads again, it is told how many events it lost, and the next one
/// it gets is that many past the last it saw.
#[tokio::test]
async fn a_stalled_subscriber_never_delays_a_round() {
    let mut stream = StreamBuilder::default();
    let mut stalled = stream.subscribe(1);
    let (mut agent, _requests) = agent_with(
        stream.build(),
        Style::Messages,
        "OUTRIG_TEST_AGENT_STALLED_SUBSCRIBER",
        MODEL,
        "",
        "max-tokens = 4096",
        vec![
            submit("toolu_1", "print('one')"),
            submit("toolu_2", "print('two')"),
            text_reply("done"),
        ],
    )
    .await;

    // `round` bounds it: a round that waited on its subscriber would not end.
    assert_eq!(round(&mut agent, "go").await, "done");

    let Ok(Received::Missed(missed)) = stalled.try_recv() else {
        panic!("a subscriber that fell behind is told so first");
    };
    assert!(missed > 0);
    let Ok(Received::Event(next)) = stalled.try_recv() else {
        panic!("and then gets the event after the gap");
    };
    assert_eq!(next.id, missed + 1, "every id it did not see is counted");
    assert_eq!(stalled.missed(), missed);
    shut_down(agent).await;
}

/// One model call, retried once and then moved to the next model, is one
/// call of three attempts: each request sent is recorded once, failed ones
/// included, with what it was sent with -- the model, its identifier, its
/// ceiling -- and a usage that is null where the provider reported none, and
/// what it reported where it did, and a `finish_reason` that is null where no
/// response came back.
#[tokio::test]
async fn a_retried_then_moved_call_has_one_call_id_and_three_attempts() {
    let vars = "OUTRIG_TEST_AGENT_ATTEMPTS";
    let (head, mut head_requests) =
        mock_http::start(vec![failure(429).header("Retry-After", 0), failure(401)]).await;
    let (tail, mut tail_requests) = mock_http::start(vec![
        text_reply("moved").usage(json!({"input_tokens": 40, "output_tokens": 5})),
    ])
    .await;
    let mut cfg = chain_config(
        vars,
        (
            Style::Messages,
            &format!("http://{head}"),
            "max-tokens = 1024",
        ),
        (
            Style::Messages,
            &format!("http://{tail}"),
            "max-tokens = 2048",
        ),
    );
    retrying(&mut cfg, "first");
    let dir = tempfile::tempdir().expect("a log dir");
    let mut agent = chained_agent(vars, events::opened(dir.path()).await, &cfg).await;
    assert_eq!(round(&mut agent, "go").await, "moved");
    shut_down(agent).await;

    let records = events::recorded(dir.path());
    let attempts = events::of_kind(&records, "model.attempt");
    assert_eq!(
        attempts,
        [
            &json!({
                "call_id": 1,
                "attempt_id": 1,
                "model": "head",
                "identifier": MODEL,
                "max_tokens": 1024,
                "error": "HTTP 429 Too Many Requests",
                "usage": null,
                "finish_reason": null,
            }),
            &json!({
                "call_id": 1,
                "attempt_id": 2,
                "model": "head",
                "identifier": MODEL,
                "max_tokens": 1024,
                "error": "HTTP 401 Unauthorized",
                "usage": null,
                "finish_reason": null,
            }),
            &json!({
                "call_id": 1,
                "attempt_id": 3,
                "model": "tail",
                "identifier": MODEL,
                "max_tokens": 2048,
                "error": null,
                "usage": usage_json(40, 5),
                "finish_reason": "end_turn",
            }),
        ]
    );
    // The settings each attempt names are the ones its request carried.
    let sent: Vec<_> = mock_http::drain(&mut head_requests)
        .into_iter()
        .chain(mock_http::drain(&mut tail_requests))
        .map(|request| {
            (
                request.body["model"].clone(),
                request.body["max_tokens"].clone(),
            )
        })
        .collect();
    assert_eq!(
        sent,
        [
            (json!(MODEL), json!(1024)),
            (json!(MODEL), json!(1024)),
            (json!(MODEL), json!(2048)),
        ]
    );

    let retry = events::of_kind(&records, "model.retry");
    assert_eq!(
        (&retry[0]["call_id"], &retry[0]["attempt_id"]),
        (&json!(1), &json!(1))
    );
    let moved = events::of_kind(&records, "model.failover");
    assert_eq!(
        (&moved[0]["call_id"], &moved[0]["attempt_id"]),
        (&json!(1), &json!(2))
    );
    let ended = events::of_kind(&records, "model.round.completed");
    assert_eq!(ended[0]["attempts"], json!([1, 2, 3]));
    assert_eq!(ended[0]["calls"][0]["call_id"], 1);
    assert_eq!(ended[0]["calls"][0]["attempt_id"], 3);
    assert_eq!(
        ended[0]["usage"],
        usage_json(40, 5),
        "the one that answered"
    );
}

/// A session's spend is its unique attempts': totalled from the session's own
/// book and from the attempts' events in its log, the two agree. A round's
/// total is inclusive of the calls beneath it, so adding the two counts every
/// attempt twice.
#[tokio::test]
async fn session_usage_is_the_unique_attempts_and_a_round_total_is_inclusive() {
    let var = "OUTRIG_TEST_AGENT_UNIQUE_ATTEMPTS";
    let dir = tempfile::tempdir().expect("a log dir");
    // Held, not dropped: the mock stops serving once nothing reads what it
    // records.
    let (addr, _requests) = mock_http::start(vec![
        submit("toolu_1", "x = 1").usage(json!({"input_tokens": 100, "output_tokens": 10})),
        text_reply("set").usage(json!({"input_tokens": 200, "output_tokens": 20})),
        failure(503).header("Retry-After", 0),
        text_reply("again").usage(json!({"input_tokens": 300, "output_tokens": 30})),
    ])
    .await;
    let mut cfg = config(addr, var, MODEL, "max-tokens = 4096");
    retrying(&mut cfg, "claude");
    let mut agent = agent_of(&cfg, var, events::opened(dir.path()).await).await;
    round(&mut agent, "set x").await;
    round(&mut agent, "again").await;
    let live = agent.primary().ledger().session_total();
    shut_down(agent).await;

    let records = events::recorded(dir.path());
    let replayed = super::ledger::replay(&records).session_total();
    let total = |usage: &serde_json::Value| usage["total_tokens"].as_u64().unwrap_or(0);
    let from_attempts: u64 = events::of_kind(&records, "model.attempt")
        .iter()
        .map(|attempt| total(&attempt["usage"]))
        .sum();
    let from_rounds: u64 = events::of_kind(&records, "model.round.completed")
        .iter()
        .map(|round| total(&round["usage"]))
        .sum();
    assert_eq!(live.map(|usage| usage.total_tokens), Some(660));
    assert_eq!(live, replayed);
    assert_eq!(from_attempts, 660);
    assert_eq!(from_rounds, 660, "each round's total is its attempts'");

    let first = events::of_kind(&records, "model.round.completed")[0];
    let beneath: u64 = first["calls"]
        .as_array()
        .expect("calls")
        .iter()
        .map(|call| total(&call["usage"]))
        .sum();
    assert_eq!(total(&first["usage"]), beneath, "inclusive of its calls");
    assert_eq!(
        total(&first["usage"]) + beneath,
        2 * total(&first["usage"]),
        "adding the two counts each attempt twice"
    );
    let failed: Vec<_> = events::of_kind(&records, "model.attempt")
        .into_iter()
        .filter(|attempt| attempt["error"].is_string())
        .collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(
        failed[0]["usage"],
        serde_json::Value::Null,
        "null, never zero"
    );
}

/// A usage record arriving after its attempt's event replaces that attempt's
/// null usage once: the round's total changes once, to it. A second record
/// for the attempt is refused, and both are told apart in the log, each naming
/// the attempt. Rebuilt from the log alone, through the fold the session used,
/// the total is the one the session reached -- not what applying the refused
/// record would give -- and another session's attempt of the same id is
/// touched by neither record.
#[tokio::test]
async fn a_late_usage_record_replaces_a_null_once_and_a_replay_agrees() {
    use crate::harness::event::{AttemptId, Usage};

    let var = "OUTRIG_TEST_AGENT_LATE_USAGE";
    let dir = tempfile::tempdir().expect("a log dir");
    let (addr, _requests) = mock_http::start(vec![failure(500)]).await;
    let cfg = config(addr, var, MODEL, "max-tokens = 4096");
    let mut agent = agent_of(&cfg, var, events::opened(dir.path()).await).await;
    post(&agent, "fail").await;
    within(agent.round()).await.expect_err("the call failed");
    let attempt = AttemptId::new(1);
    let ledger = agent.primary().ledger().clone();
    assert_eq!(ledger.total(&[attempt]), None, "null, never zero");

    assert!(matches!(
        ledger.late_usage(attempt, Usage::total(7)),
        super::ledger::Late::Replaced { .. }
    ));
    assert_eq!(ledger.total(&[attempt]), Some(Usage::total(7)));
    assert!(matches!(
        ledger.late_usage(attempt, Usage::total(9)),
        super::ledger::Late::Refused { .. }
    ));
    assert_eq!(ledger.total(&[attempt]), Some(Usage::total(7)), "once");

    // A second session in the process, with an attempt of the same id.
    let other_dir = tempfile::tempdir().expect("a log dir");
    let other_var = "OUTRIG_TEST_AGENT_LATE_USAGE_OTHER";
    let (other_addr, _other_requests) = mock_http::start(vec![
        failure(503).header("Retry-After", 0),
        text_reply("ok").usage(json!({"input_tokens": 12, "output_tokens": 7})),
    ])
    .await;
    let mut other_cfg = config(other_addr, other_var, MODEL, "max-tokens = 4096");
    retrying(&mut other_cfg, "claude");
    let mut other = agent_of(
        &other_cfg,
        other_var,
        events::opened(other_dir.path()).await,
    )
    .await;
    round(&mut other, "go").await;
    let other_ledger = other.primary().ledger().clone();
    assert_eq!(
        other_ledger.usage_of(attempt),
        None,
        "its own attempt 1 failed"
    );
    assert_eq!(
        other_ledger.session_total().map(|usage| usage.total_tokens),
        Some(19)
    );
    shut_down(agent).await;
    shut_down(other).await;

    let records = events::recorded(dir.path());
    let replaced = events::of_kind(&records, "model.usage.replaced");
    let refused = events::of_kind(&records, "model.usage.refused");
    assert_eq!(replaced.len(), 1);
    assert_eq!(refused.len(), 1);
    assert_eq!(replaced[0]["attempt_id"], 1);
    assert_eq!(replaced[0]["usage"]["total_tokens"], 7);
    assert_eq!(refused[0]["attempt_id"], 1);
    assert_eq!(refused[0]["usage"]["total_tokens"], 9);
    assert_eq!(refused[0]["reason"], "replaced");
    let failed = events::of_kind(&records, "model.round.failed");
    assert_eq!(failed[0]["attempts"], json!([1]));
    assert_eq!(failed[0]["usage"], serde_json::Value::Null);

    let book = super::ledger::replay(&records);
    assert_eq!(
        book.total(&[attempt]).map(|usage| usage.total_tokens),
        Some(7),
        "the replay agrees with the session"
    );
    // A reconstruction that let the last record win would read 9.
    let last_wins = records
        .iter()
        .filter(|record| {
            record["type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("org.outrig.model.usage."))
        })
        .filter_map(|record| record["data"]["usage"]["total_tokens"].as_u64())
        .next_back();
    assert_eq!(last_wins, Some(9));

    let other_records = events::recorded(other_dir.path());
    assert!(
        events::of_kind(&other_records, "model.usage.replaced").is_empty()
            && events::of_kind(&other_records, "model.usage.refused").is_empty(),
        "the other session's log has no record of either"
    );
    assert_eq!(
        super::ledger::replay(&other_records)
            .session_total()
            .map(|usage| usage.total_tokens),
        Some(19)
    );
}

/// What the session is doing is in its events: one round, in which the model
/// runs one execution, and a shutdown, publish these states in this order --
/// closing as admission closes, and reported once the report exists, with
/// nothing between.
#[tokio::test]
async fn a_session_publishes_its_states_in_order() {
    let (events, mut watched) = watched(None).await;
    let (mut agent, _requests) = agent_with(
        events,
        Style::Messages,
        "OUTRIG_TEST_AGENT_STATES",
        MODEL,
        "",
        "max-tokens = 4096",
        vec![submit("toolu_1", "x = 1"), text_reply("set")],
    )
    .await;
    assert_eq!(round(&mut agent, "set x").await, "set");
    let report = shut_down(agent).await;

    assert_eq!(
        states(&mut watched).await,
        [
            "starting",
            "idle",
            "round_running",
            "executing",
            "round_running",
            "idle",
            "closing",
            "reported",
        ]
    );
    assert_eq!(report.verdict(), crate::harness::Verdict::Clean);
    assert!(report.executions.is_empty(), "nothing ran at the close");
}

/// Agent code that ends the interpreter ends the session: the exit is an
/// event and not a state, after which the session is closing; a later round
/// is refused for it; and the shutdown report names the execution that was
/// running as unknown, with reported last.
#[tokio::test]
async fn the_interpreter_exiting_is_an_event_then_a_close() {
    let (events, mut watched) = watched(None).await;
    let (mut agent, _requests) = agent_with(
        events,
        Style::Messages,
        "OUTRIG_TEST_AGENT_EXIT",
        MODEL,
        "",
        "max-tokens = 4096",
        vec![
            submit("toolu_exit", "import os\nos._exit(1)"),
            text_reply("it is gone"),
        ],
    )
    .await;
    round(&mut agent, "exit").await;
    post_unchecked(&agent, "again").await;
    let refused = within(agent.round()).await.expect_err("the session closed");
    let SessionError::Closed(closed) = &refused else {
        panic!("{refused}");
    };
    assert!(
        matches!(
            closed.by(),
            crate::harness::ClosedBy::InterpreterExited { .. }
        ),
        "{refused}"
    );
    let report = shut_down(agent).await;
    assert_eq!(report.executions.len(), 1, "{report:?}");
    assert_eq!(
        report.executions[0].status,
        crate::harness::ExecutionStatus::Unknown
    );

    let mut kinds = Vec::new();
    while let Some(received) = within(watched.recv()).await {
        if let Received::Event(event) = received {
            let state = match &event.payload {
                Payload::SessionState { state, .. } => Some(*state),
                _ => None,
            };
            kinds.push((event.kind(), state));
        }
    }
    let at = |kind: &str| {
        kinds
            .iter()
            .position(|(k, _)| *k == kind)
            .unwrap_or_else(|| panic!("no {kind}: {kinds:?}"))
    };
    let closing = kinds
        .iter()
        .position(|(_, state)| *state == Some(crate::harness::event::SessionState::Closing))
        .expect("closing");
    assert!(at("exec.completed") < at("interpreter.exited"), "{kinds:?}");
    assert!(at("interpreter.exited") < closing, "{kinds:?}");
    let after: Vec<_> = kinds[closing + 1..]
        .iter()
        .filter_map(|(_, state)| *state)
        .collect();
    assert_eq!(
        after,
        [crate::harness::event::SessionState::Reported],
        "no state between closing and reported"
    );
}

/// Send `message`, whether or not the agent's channel takes it.
async fn post_unchecked(agent: &Session, message: &str) {
    let _ = within(agent.user_channel().expect("a primary agent").send(message)).await;
}

/// Two sessions in one process, each resolving the same `${VAR}` through a
/// resolver of its own: each one's model calls carry its own key, and the
/// process environment is never touched.
#[tokio::test]
async fn each_session_sends_its_own_key() {
    let var = "OUTRIG_TEST_AGENT_OWN_KEY";
    assert!(std::env::var_os(var).is_none());
    let start = |key: &'static str| async move {
        let (addr, requests) = mock_http::start(vec![text_reply("hi")]).await;
        let cfg = config(addr, var, MODEL, "max-tokens = 4096");
        let session = host_session(&cfg, Some("coding"), None, Events::off())
            .secrets(move |name: &str| (name == var).then(|| key.to_string()))
            .start_on_host()
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        (session, requests)
    };
    let (mut first, mut first_requests) = start("sk-ant-session-a").await;
    let (mut second, mut second_requests) = start("sk-ant-session-b").await;
    let (a, b) = tokio::join!(round(&mut first, "hi"), round(&mut second, "hi"));
    assert_eq!((a.as_str(), b.as_str()), ("hi", "hi"));
    for (requests, key) in [
        (&mut first_requests, "sk-ant-session-a"),
        (&mut second_requests, "sk-ant-session-b"),
    ] {
        let recorded = mock_http::drain(requests);
        assert!(!recorded.is_empty());
        for request in recorded {
            assert_eq!(request.header("x-api-key"), Some(key));
        }
    }
    shut_down(first).await;
    shut_down(second).await;
}

/// A reply of reasoning alone, as the mock's Anthropic endpoint ends it with
/// `stop_reason`.
fn reasoning_only(stop_reason: &str) -> CannedResponse {
    mock_http::message(
        json!([{
            "type": "thinking",
            "thinking": "weighing it",
            "signature": mock_http::SIGNATURE,
        }]),
        stop_reason,
    )
}

/// A turn whose final message held only reasoning, which the model ended on
/// its own, ends in an outcome that says so and carries the reasoning, rather
/// than reading as a model that chose to say nothing.
#[tokio::test]
async fn a_reasoning_only_round_says_so_and_carries_the_reasoning() {
    let (mut agent, _requests) = agent_over(
        "OUTRIG_TEST_AGENT_REASONING_ONLY",
        MODEL,
        "max-tokens = 4096",
        vec![reasoning_only("end_turn"), text_reply("ok")],
    )
    .await;
    let end = round_end(&mut agent, "think").await;
    assert!(end.reply.trim().is_empty(), "{end:?}");
    assert_eq!(end.stopped, None);
    assert_eq!(end.reasoning.as_deref(), Some("weighing it"));

    let end = round_end(&mut agent, "now say it").await;
    assert_eq!((end.reply.as_str(), end.reasoning), ("ok", None));
}

/// A turn cut off at its output ceiling while the model was still thinking
/// holds no answer, and rig fails the round on it, naming the ceiling as the
/// remedy. Nothing of the turn ran, so the round says to send another, and
/// the next round goes on without it.
#[tokio::test]
async fn a_reasoning_only_reply_cut_at_the_ceiling_fails_the_round() {
    let (mut agent, _requests) = agent_over(
        "OUTRIG_TEST_AGENT_REASONING_CUT",
        MODEL,
        "max-tokens = 4096",
        vec![reasoning_only("max_tokens"), text_reply("ok")],
    )
    .await;
    post(&agent, "think").await;
    let (err, ran) = failed_round(
        within(agent.round())
            .await
            .expect_err("reasoning alone is no answer"),
    );
    assert!(
        err.contains("finish_reason=Length")
            && err.contains("raise max_tokens")
            && err.contains(SEND_ANY),
        "{err}"
    );
    assert!(!ran, "{err}");

    let end = round_end(&mut agent, "now say it").await;
    assert_eq!((end.reply.as_str(), end.reasoning), ("ok", None));
}

/// A round ending is the model yielding, not the work being done: one whose
/// code left a task running names it, and one that left nothing names
/// nothing.
#[tokio::test]
async fn a_round_that_leaves_a_task_running_names_it() {
    let (events, mut watched) = watched(None).await;
    let (mut agent, mut requests) = agent_with(
        events,
        Style::Messages,
        "OUTRIG_TEST_AGENT_STILL_RUNNING",
        MODEL,
        "",
        "max-tokens = 4096",
        vec![
            submit("toolu_1", "x = 1"),
            text_reply("set"),
            submit(
                "toolu_2",
                "ci = asyncio.create_task(asyncio.sleep(60), name='ci_run')",
            ),
            text_reply("started"),
        ],
    )
    .await;
    let end = round_end(&mut agent, "set x").await;
    assert!(end.still_running.is_empty(), "{end:?}");
    let end = round_end(&mut agent, "start ci").await;
    assert_eq!(
        end.still_running.tasks,
        crate::harness::Tasks::Listed {
            names: vec!["ci_run".to_string()],
            more: 0
        }
    );
    assert_eq!(mock_http::drain(&mut requests).len(), 4);
    assert_eq!(submissions(&mut watched).len(), 2);
    let workspace = tempfile::tempdir().expect("workspace");
    let unchanged = workspace.path().join("untouched");
    std::fs::write(&unchanged, b"as it was").expect("file");
    let before = agent
        .export_history("primary")
        .expect("resting")
        .turns
        .len();
    for _ in 0..10 {
        let assessed = within(agent.assess(crate::harness::AssessOptions::default())).await;
        let primary = assessed
            .loops
            .iter()
            .find(|row| row.agent == "primary")
            .expect("loop");
        assert_eq!(
            primary.tasks,
            crate::harness::Fact::Present(vec!["ci_run".into()])
        );
        assert!(assessed.at <= std::time::SystemTime::now());
    }
    assert!(
        submissions(&mut watched).is_empty(),
        "assessment submitted code"
    );
    assert!(
        mock_http::drain(&mut requests).is_empty(),
        "assessment called the model"
    );
    assert_eq!(std::fs::read(&unchanged).expect("file"), b"as it was");
    assert_eq!(
        agent
            .export_history("primary")
            .expect("resting")
            .turns
            .len(),
        before
    );
}

/// Closing admission takes effect at once, from another task, while a round
/// runs: the round runs on, and its next submission is refused with the
/// reason as its result, which the model reads. A round asked for after is
/// refused, and the report has the execution that was running end `ok`.
#[tokio::test]
async fn after_the_close_round_refuses_and_a_running_round_reads_why() {
    let dir = tempfile::tempdir().expect("a dir");
    let release = dir.path().join("release");
    let (events, mut watched) = watched(None).await;
    let (mut agent, mut requests) = agent_with(
        events,
        Style::Messages,
        "OUTRIG_TEST_AGENT_CLOSE",
        MODEL,
        "",
        "max-tokens = 4096",
        vec![
            submit(
                "toolu_a",
                &format!(
                    "import os\nwhile not os.path.exists({release:?}):\n    \
                     await asyncio.sleep(0.05)\nprint('a done')",
                    release = release.to_str().expect("a path")
                ),
            ),
            submit("toolu_b", "print('b')"),
            text_reply("closing"),
        ],
    )
    .await;
    let closer = agent.closer();
    let (end, ()) = tokio::join!(round_end(&mut agent, "go"), async {
        next_submission(&mut watched).await;
        closer.close_admission();
        std::fs::write(&release, "").expect("release a");
    });
    assert_eq!(end.reply, "closing");

    let recorded = mock_http::drain(&mut requests);
    assert_eq!(tool_result(&recorded[1], "toolu_a"), "a done\n");
    let refused = tool_result(&recorded[2], "toolu_b");
    assert!(
        refused.contains("not run: this session is closing")
            && refused.contains("its owner closed admission"),
        "{refused}"
    );

    post_unchecked(&agent, "more").await;
    let err = within(agent.round()).await.expect_err("closed");
    assert!(
        matches!(err, SessionError::Closed(_)),
        "a documented error: {err}"
    );
    assert!(err.to_string().contains("closed to new work"), "{err}");
    let report = shut_down(agent).await;
    assert_eq!(report.executions.len(), 1);
    assert_eq!(
        report.executions[0].status,
        crate::harness::ExecutionStatus::Ok
    );

    let mut refusals = Vec::new();
    while let Some(received) = within(watched.recv()).await {
        if let Received::Event(event) = received
            && let Payload::ExecRefused { holder, reason, .. } = &event.payload
        {
            refusals.push((*holder, *reason));
        }
    }
    assert_eq!(
        refusals,
        [(None, crate::harness::event::Refusal::Closed)],
        "the refusal is recorded, naming no holder"
    );
}

#[cfg(feature = "e2e")]
mod e2e {
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::config::McpServerSpec;
    use crate::container::ExecOptions;
    use crate::harness::{ExecutionStatus, Stopped, Verdict};
    use crate::python::testing::{ALPINE, pull};
    use crate::{LaunchSpec, Outrig, WorkspaceSpec};

    /// How long past its deadline a shutdown may take: an interrupt's grace,
    /// the container's stop, the interpreter's exit, and the log's finish,
    /// with room for a loaded machine.
    const PAST_THE_DEADLINE: Duration = Duration::from_secs(15);

    /// A session of the `coding` agent over `cfg`, in an Alpine container
    /// whose logs go to `logs`, with the key `var` names.
    fn in_a_container(cfg: &Config, var: &str, logs: &std::path::Path) -> SessionBuilder {
        SessionBuilder::new(cfg.clone(), Some("coding"), None)
            .secrets(keyed(var))
            .container(LaunchSpec::from_image(
                ALPINE,
                BTreeMap::new(),
                logs.to_path_buf(),
            ))
    }

    /// What the container named `name` mounts, each as its source, destination and whether it is
    /// writable, read off the engine. Only the pause helper's per-container source is normalized;
    /// its destination and access, and every other mount's source, remain part of the comparison.
    async fn mounts(name: &str) -> String {
        let output = tokio::process::Command::new("podman")
            .args(["container", "inspect", "--format"])
            .arg("{{range .Mounts}}{{.Source}} {{.Destination}} {{.RW}}\n{{end}}")
            .arg(name)
            .output()
            .await
            .expect("podman container inspect runs");
        assert!(output.status.success(), "{output:?}");
        let mut lines: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(normalize_pause_mount_source)
            .collect();
        lines.sort();
        lines.join("\n")
    }

    fn normalize_pause_mount_source(line: &str) -> String {
        if let Some((source_and_destination, writable)) = line.rsplit_once(' ')
            && let Some((_, destination)) = source_and_destination.rsplit_once(' ')
            && destination == "/outrig-pause"
        {
            format!("<outrig-pause> {destination} {writable}")
        } else {
            line.to_string()
        }
    }

    #[test]
    fn mount_comparison_normalizes_only_the_pause_source() {
        let first = "/tmp/outrig-pause-a/outrig-pause /outrig-pause false";
        let second = "/tmp/outrig-pause-b/outrig-pause /outrig-pause false";
        assert_eq!(
            normalize_pause_mount_source(first),
            normalize_pause_mount_source(second)
        );
        assert_eq!(
            normalize_pause_mount_source(first),
            "<outrig-pause> /outrig-pause false"
        );
        assert_ne!(
            normalize_pause_mount_source(first),
            normalize_pause_mount_source("/tmp/outrig-pause-a/outrig-pause /outrig-pause true")
        );
        for unchanged in [
            "/tmp/outrig-pause-a/outrig-pause /another-destination false",
            "/tmp/outrig-pause-a/outrig-pause /outrig-pause/child false",
            "/workspace /workspace true",
            "/skills /skills false",
            "/a path containing /outrig-pause words /other false",
        ] {
            assert_eq!(normalize_pause_mount_source(unchanged), unchanged);
        }
    }

    /// A session with skills mounts nothing a session without them does, and its agent imports a
    /// skill in the container all the same: the skill's files cross the interpreter's pipe, and
    /// its module names no file.
    #[tokio::test]
    async fn a_skill_imports_in_the_container_with_nothing_mounted_for_it() {
        pull(ALPINE).await;
        let skills = tempfile::tempdir().expect("a skills directory");
        let greet = skills.path().join("greet");
        std::fs::create_dir(&greet).expect("a skill");
        std::fs::write(
            greet.join("SKILL.md"),
            "---\nname: greet\ndescription: Greets.\n---\nSay hello.\n",
        )
        .expect("its instructions");
        std::fs::write(greet.join("skill.py"), "def hello():\n    return 'hello'\n")
            .expect("its code");
        let (addr, mut requests) = mock_http::start(vec![
            submit(
                "toolu_skill",
                "import outrig_skills.greet.skill as g\nprint(g.hello(), hasattr(g, '__file__'))",
            ),
            text_reply("greeted"),
        ])
        .await;
        let var = "OUTRIG_TEST_AGENT_E2E_SKILLS";
        let cfg = config(addr, var, MODEL, "max-tokens = 4096");
        let (with_logs, without_logs) = (
            tempfile::tempdir().expect("a log dir"),
            tempfile::tempdir().expect("a log dir"),
        );
        let mut with = within(
            in_a_container(&cfg, var, with_logs.path())
                .skill_source("project", DirectorySource::new(skills.path()))
                .start(),
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let without = within(in_a_container(&cfg, var, without_logs.path()).start())
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let (mounted, plain) = (
            mounts(with.container_name()).await,
            mounts(without.container_name()).await,
        );
        assert_eq!(mounted, plain, "the skills mounted something");
        assert!(
            !mounted.contains(&*skills.path().to_string_lossy()),
            "{mounted}"
        );

        assert_eq!(round(&mut with, "greet").await, "greeted");
        let recorded = mock_http::drain(&mut requests);
        assert_eq!(tool_result(&recorded[1], "toolu_skill"), "hello False\n");
        for session in [with, without] {
            let report = within(session.shutdown(DEFAULT_DRAIN)).await;
            assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
        }
    }

    /// Whether the container named `name` is gone.
    async fn gone(name: &str) -> bool {
        let listed = tokio::process::Command::new("podman")
            .args(["ps", "-a", "--format", "{{.Names}}", "--filter"])
            .arg(format!("name=^{name}$"))
            .output()
            .await
            .expect("podman ps runs");
        String::from_utf8_lossy(&listed.stdout).trim().is_empty()
    }

    /// The repository's instructions are read through the interpreter in the
    /// container, from the workspace mounted there: the prompt the model is
    /// sent ends with the file the host directory holds, under the path the
    /// container knows it by, and the read is none of the agent's executions.
    #[tokio::test]
    async fn the_instructions_are_read_from_the_workspace_in_the_container() {
        pull(ALPINE).await;
        let session = tempfile::tempdir().expect("a session dir");
        let logs = session.path().join("logs");
        let workspace = tempfile::tempdir().expect("a workspace");
        std::fs::write(
            workspace.path().join("AGENTS.md"),
            "Run the tests before you finish.\n",
        )
        .expect("the file");

        let (addr, mut requests) = mock_http::start(vec![text_reply("hi")]).await;
        let var = "OUTRIG_TEST_AGENT_E2E_INSTRUCTIONS";
        let cfg = config_in(
            Style::Messages,
            addr,
            var,
            MODEL,
            "[events]\nmode = \"record\"",
            "max-tokens = 4096",
        );
        let spec = LaunchSpec::from_image(ALPINE, BTreeMap::new(), logs.clone())
            .with_workspace(crate::WorkspaceSpec::new(workspace.path(), "/workspace"));
        let mut agent = within(
            SessionBuilder::new(cfg.clone(), Some("coding"), None)
                .secrets(keyed(var))
                .container(spec)
                .record_events()
                .start(),
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));

        round(&mut agent, "hello").await;
        let system = system_prompt(&mock_http::drain(&mut requests)[0]);
        assert!(
            system.ends_with(
                "\n\nYou write Python.\n\nThe project's instructions for agents, from \
                 `/workspace/AGENTS.md`:\n\nRun the tests before you finish."
            ),
            "{system}"
        );

        let report = within(agent.shutdown(DEFAULT_DRAIN)).await;
        assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
        let records = events::recorded(&logs);
        assert!(events::of_kind(&records, "exec.submitted").is_empty());
    }

    /// The public entry end to end: the session launches its container,
    /// starts the interpreter there, and what the model's source reads is the
    /// container's filesystem, not the host's. Recorded, the session's log
    /// directory holds what it did, under the session its containers are named
    /// for, readable by its owner alone.
    #[tokio::test]
    async fn a_round_runs_its_source_in_the_session_container() {
        pull(ALPINE).await;
        let session = tempfile::tempdir().expect("a session dir");
        let logs = session.path().join("logs");

        let (addr, mut requests) = mock_http::start(vec![
            submit(
                "toolu_e2e",
                "print(open('/etc/alpine-release').read(), end='')",
            ),
            text_reply("read it"),
        ])
        .await;
        let var = "OUTRIG_TEST_AGENT_E2E";
        // The model row's keys end the row, so a table after them is the
        // config's own.
        let cfg = config_in(
            Style::Messages,
            addr,
            var,
            MODEL,
            "[events]\nmode = \"record\"",
            "max-tokens = 4096",
        );
        let mut agent = within(in_a_container(&cfg, var, &logs).record_events().start())
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(
            agent.container_name().starts_with("outrig-"),
            "{}",
            agent.container_name()
        );
        assert_eq!(agent.container_name(), format!("outrig-{}", agent.id()));

        assert_eq!(round(&mut agent, "which alpine?").await, "read it");

        let release = agent
            .outrig()
            .expect("a container")
            .exec_capture(
                &["cat".to_string(), "/etc/alpine-release".to_string()],
                &ExecOptions::new(),
            )
            .await
            .expect("cat runs");
        let recorded = mock_http::drain(&mut requests);
        assert_eq!(
            tool_result(&recorded[1], "toolu_e2e"),
            String::from_utf8_lossy(&release.stdout)
        );

        let container = agent.container_name().to_string();
        let id = agent.id().to_string();
        let report = within(agent.shutdown(DEFAULT_DRAIN)).await;
        assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
        assert!(gone(&container).await, "the container is stopped");

        let records = events::recorded(&logs);
        assert_eq!(records[0]["source"], format!("/outrig/session/{id}"));
        assert_eq!(
            events::of_kind(&records, "agent.started")[0]["container"],
            json!(container)
        );
        assert!(!events::of_kind(&records, "exec.submitted").is_empty());
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(logs.join(crate::events::EVENTS_LOG))
            .expect("stat")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// Start a session in a container whose model submits `source` once,
    /// drive its round until the source is running, and drop the round there.
    /// The session, its subscription, and the mock's recorder.
    async fn running(
        var: &str,
        logs: &std::path::Path,
        source: &str,
        capacity: Option<usize>,
    ) -> (
        Session,
        Subscription,
        tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
    ) {
        pull(ALPINE).await;
        let (addr, requests) =
            mock_http::start(vec![submit("toolu_run", source), text_reply("done")]).await;
        let cfg = config(addr, var, MODEL, "max-tokens = 4096");
        let mut builder = in_a_container(&cfg, var, logs);
        let mut watched = builder.subscribe();
        let _stalled = capacity.map(|capacity| builder.subscribe_with_capacity(capacity));
        let mut agent = within(builder.start())
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        dropped_round(&mut agent, "run it", next_submission(&mut watched)).await;
        (agent, watched, requests)
    }

    /// Code that catches every interrupt cannot keep a session from stopping:
    /// shutdown interrupts it once the deadline has passed, stops the
    /// container, which ends it, and returns a bounded time after the
    /// deadline, reporting the execution unknown and the session stopped.
    #[tokio::test]
    async fn shutdown_cuts_off_code_that_catches_every_interrupt() {
        let logs = tempfile::tempdir().expect("a log dir");
        let (agent, _watched, _requests) = running(
            "OUTRIG_TEST_AGENT_E2E_STUBBORN",
            logs.path(),
            "import time\nwhile True:\n    try:\n        time.sleep(0.1)\n    except BaseException:\n        pass",
            None,
        )
        .await;
        let container = agent.container_name().to_string();
        let deadline = Duration::from_secs(2);
        let started = Instant::now();
        let report = agent.shutdown(deadline).await;
        let took = started.elapsed();
        assert!(took < deadline + PAST_THE_DEADLINE, "{took:?}");
        assert!(
            took >= deadline,
            "the drain waited out its deadline: {took:?}"
        );
        assert_eq!(report.executions.len(), 1, "{report:?}");
        assert_eq!(report.executions[0].status, ExecutionStatus::Unknown);
        assert_eq!(report.stopped, Stopped::Proven);
        assert_eq!(report.verdict(), Verdict::StoppedWithUnknown);
        assert!(gone(&container).await, "the container is stopped");
    }

    /// An execution that finishes within the drain is reported as it ended:
    /// `ok` for one that returns, `error` for one that raises.
    #[tokio::test]
    async fn the_report_says_ok_or_error_for_each_execution() {
        for (source, status) in [
            ("await asyncio.sleep(1)", ExecutionStatus::Ok),
            (
                "await asyncio.sleep(1)\nraise ValueError('late')",
                ExecutionStatus::Error,
            ),
        ] {
            let logs = tempfile::tempdir().expect("a log dir");
            let (agent, _watched, _requests) =
                running("OUTRIG_TEST_AGENT_E2E_DRAINED", logs.path(), source, None).await;
            let deadline = Duration::from_secs(10);
            let started = Instant::now();
            let report = agent.shutdown(deadline).await;
            assert!(
                started.elapsed() < deadline,
                "it did not wait out the drain: {:?}",
                started.elapsed()
            );
            assert_eq!(report.executions.len(), 1, "{report:?}");
            assert_eq!(report.executions[0].status, status, "{source}");
            assert_eq!(report.verdict(), Verdict::Clean);
        }
    }

    /// A subscriber that takes nothing while more events are published than
    /// it holds does not hold shutdown back, and the report counts what it
    /// missed.
    #[tokio::test]
    async fn a_stalled_subscriber_does_not_hold_shutdown_back() {
        let logs = tempfile::tempdir().expect("a log dir");
        let (agent, _watched, _requests) = running(
            "OUTRIG_TEST_AGENT_E2E_STALLED",
            logs.path(),
            "print('ran')",
            Some(2),
        )
        .await;
        let deadline = Duration::from_secs(2);
        let started = Instant::now();
        let report = agent.shutdown(deadline).await;
        assert!(
            started.elapsed() < deadline + PAST_THE_DEADLINE,
            "{:?}",
            started.elapsed()
        );
        assert_eq!(report.events.missed.len(), 2, "two subscriptions");
        assert!(
            report.events.missed[1] > 0,
            "the stalled one missed some: {report:?}"
        );
        assert!(report.events.last_sequence > 2);
    }

    /// A `Config` built in code starts a session with the one call alone:
    /// keys from the environment, the container from the config's image, and
    /// no other input.
    #[tokio::test]
    async fn a_config_built_in_code_starts_with_one_call() {
        use crate::config::{ApiKeyRef, ImageConfig, LlmProvider, MessagesOptions, Model};

        pull(ALPINE).await;
        let sessions = tempfile::tempdir().expect("a session root");
        let (addr, _requests) = mock_http::start(vec![text_reply("built in code")]).await;
        let var = "OUTRIG_TEST_AGENT_E2E_IN_CODE";
        let mut cfg = Config::default();
        cfg.providers.insert(
            "claude".to_string(),
            LlmProvider::messages(
                format!("http://{addr}"),
                ApiKeyRef::parse(&format!("${{{var}}}")).expect("a reference"),
                MessagesOptions::new(),
            ),
        );
        let mut model = Model::new("claude");
        model.identifier = Some(MODEL.to_string());
        model.max_tokens = Some(4096);
        cfg.models.insert("sonnet".to_string(), model);
        cfg.default_model = Some("sonnet".to_string());
        cfg.images
            .insert("alpine".to_string(), ImageConfig::from_image_name(ALPINE));
        cfg.default_image = Some("alpine".to_string());
        cfg.session_root = Some(sessions.path().to_path_buf());

        // SAFETY: edition 2024 marks `env::set_var` unsafe because of
        // multi-thread races; the variable is this test's alone.
        unsafe { std::env::set_var(var, KEY) };
        let started = within(Session::start(cfg, None, None)).await;
        unsafe { std::env::remove_var(var) };
        let mut session = started.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(round(&mut session, "hi").await, "built in code");
        let id = session.id().to_string();
        let report = within(session.shutdown(DEFAULT_DRAIN)).await;
        assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
        assert!(
            sessions.path().join(id).join("logs").is_dir(),
            "its logs under the session root"
        );
    }

    /// Which of a facade's container and a session is stopped first.
    #[derive(Clone, Copy)]
    enum First {
        Session,
        Facade,
    }

    /// Held across the fixture's launch, so two tests on a cold store build its image once.
    static FIXTURE_BUILD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Whether `facade`'s filesystem server lists the workspace's `MARKER.txt`.
    async fn lists_the_marker(facade: &Outrig) -> bool {
        let listed = facade
            .call_tool("fs", "list_directory", json!({ "path": "/workspace" }))
            .await
            .unwrap_or_else(|e| panic!("the facade's tool call failed: {e}"));
        !listed.is_error && listed.render_text().contains("MARKER.txt")
    }

    /// Stop `session`, cleanly, and its container with it.
    async fn stop_session(session: Session) {
        let container = session.container_name().to_string();
        let report = within(session.shutdown(DEFAULT_DRAIN)).await;
        assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
        assert!(gone(&container).await, "the session's container is stopped");
    }

    /// Stop `facade`, and its container with it.
    async fn stop_facade(facade: Outrig) {
        let container = facade.primary().name().to_string();
        facade.shutdown().await.expect("the facade stops");
        assert!(gone(&container).await, "the facade's container is stopped");
    }

    /// A container launched through the facade and a session, in one process, as an application
    /// running an engine over each does: each has its own id, container and log directory, each
    /// answers while the other runs, and stopping either leaves the other answering until its own
    /// shutdown.
    async fn a_facade_container_beside_a_session(first: First) {
        pull(ALPINE).await;
        let dir = tempfile::tempdir().expect("a test dir");
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace).expect("a workspace");
        std::fs::write(workspace.join("MARKER.txt"), "hi\n").expect("write MARKER.txt");
        let session_logs = dir.path().join("session").join("logs");

        // The facade as `tests/library_surface.rs` drives it: an image built from the fixture,
        // its one MCP server, and the workspace that server lists.
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcp-fs");
        let mcp = BTreeMap::from([(
            "fs".to_string(),
            McpServerSpec::Short(vec![
                "mcp-server-filesystem".to_string(),
                "/workspace".to_string(),
            ]),
        )]);
        let spec = LaunchSpec::build(
            fixture.join("Dockerfile"),
            fixture,
            BTreeMap::new(),
            WorkspaceSpec::new(&workspace, "/workspace"),
            mcp,
            dir.path().join("facade").join("logs"),
        );
        // Not bounded by `within`: the fixture's first build installs node packages.
        let facade = {
            let _build = FIXTURE_BUILD.lock().await;
            Outrig::launch(&spec)
                .await
                .unwrap_or_else(|e| panic!("{e}"))
        };
        let facade_id = facade.primary().session_suffix().to_string();

        let (addr, _requests) = mock_http::start(vec![
            submit("toolu_first", "print('first')"),
            text_reply("first"),
            submit("toolu_second", "print('second')"),
            text_reply("second"),
        ])
        .await;
        let var = "OUTRIG_TEST_AGENT_E2E_BESIDE_A_FACADE";
        let cfg = config_in(
            Style::Messages,
            addr,
            var,
            MODEL,
            "[events]\nmode = \"record\"",
            "max-tokens = 4096",
        );
        let mut session = within(
            in_a_container(&cfg, var, &session_logs)
                .record_events()
                .start(),
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));
        let id = session.id().to_string();
        assert_ne!(facade_id, id, "each mints a session id of its own");

        assert!(lists_the_marker(&facade).await);
        assert_eq!(round(&mut session, "first").await, "first");

        match first {
            First::Session => {
                stop_session(session).await;
                assert!(
                    lists_the_marker(&facade).await,
                    "the session's stop left the facade's server answering"
                );
                stop_facade(facade).await;
            }
            First::Facade => {
                stop_facade(facade).await;
                assert_eq!(
                    round(&mut session, "second").await,
                    "second",
                    "the facade's stop left the session's interpreter answering"
                );
                stop_session(session).await;
            }
        }

        // The session's log is its own: every record names it, and none names the facade.
        let source = json!(format!("/outrig/session/{id}"));
        let records = events::recorded(&session_logs);
        assert!(!records.is_empty());
        assert!(
            records.iter().all(
                |record| record["source"] == source && !record.to_string().contains(&facade_id)
            ),
            "{records:?}"
        );
    }

    /// A session stopped first leaves a facade's container in the same process running and its
    /// server answering.
    #[tokio::test]
    async fn a_session_stopped_first_leaves_a_facade_container_running() {
        a_facade_container_beside_a_session(First::Session).await;
    }

    /// A facade's container stopped first leaves a session in the same process running and its
    /// interpreter answering.
    #[tokio::test]
    async fn a_facade_container_stopped_first_leaves_a_session_running() {
        a_facade_container_beside_a_session(First::Facade).await;
    }
}

/// Consultation is one recorded round, not a submission or preparation. Its fixed opening
/// explicitly says the owner is only asking, and the model's text is advisory.
#[tokio::test]
async fn consulting_the_primary_opens_one_advisory_round() {
    let (agent, mut requests) = agent_over(
        "OUTRIG_TEST_ASSESS_CONSULT_KEY",
        MODEL,
        "max-tokens = 4096",
        vec![text_reply("restore would take five minutes")],
    )
    .await;
    let options = crate::harness::AssessOptions {
        consult: true,
        ..Default::default()
    };
    let assessed = within(agent.assess(options)).await;
    assert_eq!(assessed.advice.len(), 1);
    assert_eq!(assessed.advice[0].agent, "primary");
    assert_eq!(
        assessed.advice[0].text,
        crate::harness::Fact::Present("restore would take five minutes".into())
    );
    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 1);
    let opening = text_of(&messages(&recorded[0])[0]["content"]);
    assert_eq!(
        opening,
        format!("[outrig] {}.", crate::harness::assessment::CONSULT_OPENING)
    );
    assert_eq!(
        agent
            .export_history("primary")
            .expect("resting")
            .turns
            .len(),
        1
    );
}

/// When the owner's bound ends, the model call is not cancelled: its reply later commits a turn.
#[tokio::test]
async fn primary_consultation_survives_the_owners_deadline() {
    let release = Arc::new(tokio::sync::Notify::new());
    let waiting = Arc::clone(&release);
    let responder: mock_http::Responder = Arc::new(move |_| {
        let release = Arc::clone(&waiting);
        Box::pin(async move {
            release.notified().await;
            text_reply("late advice")
        })
    });
    let (addr, mut requests, _) = mock_http::routed(vec![("", responder)], None).await;
    let var = "OUTRIG_TEST_ASSESS_PRIMARY_TIMEOUT_KEY";
    let cfg = config(addr, var, MODEL, "max-tokens = 4096");
    let agent = agent_of(&cfg, var, Events::off()).await;
    let options = crate::harness::AssessOptions {
        consult: true,
        deadline: std::time::Duration::from_millis(20),
        ..Default::default()
    };
    let assessed = within(agent.assess(options)).await;
    assert!(
        matches!(&assessed.advice[0].text, crate::harness::Fact::Unavailable { why }
        if why.contains("deadline"))
    );
    assert_eq!(mock_http::drain(&mut requests).len(), 1);
    assert!(
        matches!(agent.export_history("primary"), Err(crate::harness::SessionError::Busy(why))
        if why.contains("round open")),
        "a detached model round must block export"
    );
    release.notify_one();
    within(async {
        loop {
            if agent
                .export_history("primary")
                .is_ok_and(|h| h.turns.len() == 1)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
}

/// A consultation carries the model-limit notice it acknowledges: a reset must not disappear
/// merely because this opening asks for advice instead of working a request.
#[tokio::test]
async fn consultation_tells_the_model_of_a_queued_limit_reset() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_ASSESS_LIMIT_NOTICE_KEY",
        MODEL,
        "max-tokens = 4096\nmodel-request-limit = 4",
        vec![text_reply("first"), text_reply("advice")],
    )
    .await;
    assert_eq!(round(&mut agent, "go").await, "first");
    agent.reset_model_requests("primary", None).expect("reset");
    let assessed = within(agent.assess(crate::harness::AssessOptions {
        consult: true,
        ..Default::default()
    }))
    .await;
    assert_eq!(
        assessed.advice[0].text,
        crate::harness::Fact::Present("advice".into())
    );
    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 2);
    let sent = messages(&recorded[1]);
    let opening = text_of(&sent.last().expect("consultation opening")["content"]);
    assert!(opening.contains("reset"), "{opening}");
}

/// A threshold warning is as visible in a paid consultation as in a normal next round.
#[tokio::test]
async fn consultation_tells_the_model_of_a_queued_limit_warning() {
    let (mut agent, mut requests) = agent_over(
        "OUTRIG_TEST_ASSESS_LIMIT_WARNING_KEY",
        MODEL,
        "max-tokens = 4096\nmodel-request-limit = 3\nmodel-request-warnings = [2]",
        vec![text_reply("first"), text_reply("advice")],
    )
    .await;
    assert_eq!(round(&mut agent, "go").await, "first");
    within(agent.assess(crate::harness::AssessOptions {
        consult: true,
        ..Default::default()
    }))
    .await;
    let recorded = mock_http::drain(&mut requests);
    assert_eq!(recorded.len(), 2);
    let sent = messages(&recorded[1]);
    let opening = text_of(&sent.last().expect("consultation opening")["content"]);
    assert!(opening.contains("2 model requests remain"), "{opening}");
}

#[path = "continuation_tests.rs"]
mod continuation_tests;

/// Retained state is appended once, stays where its response saw it, and
/// never spoils thinking. Publications made during assembly wait one call.
#[tokio::test]
async fn retained_state_preserves_wire_prefixes_and_thinking_and_rebuilds() {
    for style in Style::ALL {
        let var = format!(
            "OUTRIG_TEST_RETAINED_{}",
            style.name().to_uppercase().replace('-', "_")
        );
        let dir = tempfile::tempdir().unwrap();
        let (addr, mut requests) = mock_http::start_strict(vec![
            style
                .submit("call_a", "print('first')")
                .with_reasoning("thinking one"),
            style
                .submit("call_b", "print('second')")
                .with_reasoning("thinking two"),
            style.text("done"),
        ])
        .await;
        let mut cfg = config_in(style, addr, &var, BINDING_MODEL, "", "max-tokens = 4096");
        strict(&mut cfg, "claude");
        let mut agent = agent_of(&cfg, &var, events::opened(dir.path()).await).await;
        let history = agent.primary().history.clone();
        history
            .publish_retained("planner/lists", "planner", "first state")
            .unwrap();
        let producer = history.clone();
        history.on_manifest(move |manifest| {
            if manifest.call == 0 {
                producer
                    .publish_retained("planner/lists", "planner", "second state")
                    .unwrap();
            }
        });
        assert_eq!(round(&mut agent, "go").await, "done");
        let exported = history.export("test");
        assert!(
            serde_json::to_string(&exported)
                .unwrap()
                .contains("second state")
        );
        shut_down(agent).await;
        let recorded = mock_http::drain(&mut requests);
        assert_eq!(recorded.len(), 3);
        for request in &recorded {
            assert!(
                mock_http::strict_refusal(&request.body).is_none(),
                "{style:?}: {:#}",
                request.body
            );
        }
        assert_eq!(count(&recorded[0], "first state"), 1);
        assert_eq!(count(&recorded[0], "second state"), 0);
        assert_eq!(count(&recorded[1], "first state"), 1);
        assert_eq!(count(&recorded[1], "second state"), 1);
        assert_eq!(count(&recorded[2], "second state"), 1);
        for pair in recorded.windows(2) {
            let before = conversation(style, &pair[0]);
            let after = conversation(style, &pair[1]);
            assert_eq!(&after[..before.len()], &before, "{style:?}");
        }
        if style == Style::Messages {
            assert_eq!(blocks(&recorded[1], "thinking").len(), 1);
            assert_eq!(blocks(&recorded[2], "thinking").len(), 2);
        }
        let records = events::recorded(dir.path());
        each_call_rebuilds(&records, &[("sonnet", style, &recorded)]);
    }
}

#[tokio::test]
async fn retained_publications_after_the_hook_wait_through_failover() {
    let var = "OUTRIG_TEST_RETAINED_FAILOVER";
    let (head, mut headed) = mock_http::start(vec![Style::ChatCompletions.failure(503)]).await;
    let (tail, mut tailed) = mock_http::start(vec![
        Style::Messages.submit("a", "print('ran')"),
        Style::Messages.text("done"),
    ])
    .await;
    let cfg = chain_config(
        var,
        (Style::ChatCompletions, &format!("http://{head}"), ""),
        (Style::Messages, &format!("http://{tail}"), ""),
    );
    let mut agent = chained_agent(var, Events::off(), &cfg).await;
    let history = agent.primary().history.clone();
    history
        .publish_retained("planner/lists", "planner", "before hook")
        .unwrap();
    let producer = history.clone();
    history.on_manifest(move |manifest| {
        if manifest.call == 0 {
            producer
                .publish_retained("planner/lists", "planner", "after hook")
                .unwrap();
        }
    });
    assert_eq!(round(&mut agent, "go").await, "done");
    shut_down(agent).await;
    let head = mock_http::drain(&mut headed);
    let tail = mock_http::drain(&mut tailed);
    assert_eq!(head.len(), 2);
    assert_eq!(tail.len(), 2);
    for request in [&head[0], &tail[0]] {
        assert_eq!(count(request, "before hook"), 1);
        assert_eq!(count(request, "after hook"), 0);
    }
    assert_eq!(count(&head[1], "after hook"), 1);
    assert_eq!(count(&tail[1], "after hook"), 1);
}

#[tokio::test]
async fn retained_overflow_ends_the_round_and_the_next_opening_carries_state() {
    let (mut agent, mut requests) = agent_in(
        Style::Messages,
        "OUTRIG_TEST_RETAINED_NO_ROOM",
        MODEL,
        "context-window = 7000",
        "max-tokens = 1024",
        vec![submit("big", "print('x' * 60000)"), text_reply("recovered")],
    )
    .await;
    agent
        .primary()
        .history
        .publish_retained("planner/lists", "planner", "current state")
        .unwrap();
    let ended = round(&mut agent, "go").await;
    assert!(
        ended.starts_with("(round ended: turn 0 of round 1"),
        "{ended}"
    );
    assert!(
        ended.contains("retained block \"planner/lists\""),
        "{ended}"
    );
    assert_eq!(mock_http::drain(&mut requests).len(), 1);
    assert_eq!(round(&mut agent, "recover").await, "recovered");
    let next = mock_http::drain(&mut requests);
    assert_eq!(next.len(), 1);
    assert_eq!(count(&next[0], "current state"), 1);
    assert_eq!(count(&next[0], "xxxxxxxxxx"), 0);
    shut_down(agent).await;
}

#[tokio::test]
async fn retained_state_survives_refusal_resends_on_every_wire() {
    for style in Style::ALL {
        let var = format!(
            "OUTRIG_TEST_RETAINED_REFUSAL_{}",
            style.name().to_uppercase().replace('-', "_")
        );
        let dir = tempfile::tempdir().unwrap();
        let split = "'the-mock-will-' + 'not-read-this'";
        let (addr, mut requests) = mock_http::start_filtering(vec![
            style.submit("a", &format!("print({split})")),
            style.submit("b", "print('later')"),
            style.text("done"),
        ])
        .await;
        let mut cfg = config_in(style, addr, &var, MODEL, "", "max-tokens = 4096");
        retrying(&mut cfg, "claude");
        let mut agent = agent_of(&cfg, &var, events::opened(dir.path()).await).await;
        let producer = agent.primary().history.clone();
        agent.primary().history.on_manifest(move |manifest| {
            if manifest.call == 0 {
                producer
                    .publish_retained("planner/lists", "planner", "retained-through-refusal")
                    .unwrap();
            }
        });
        assert_eq!(round(&mut agent, "go").await, "done");
        shut_down(agent).await;
        let recorded = mock_http::drain(&mut requests);
        assert_eq!(recorded.len(), 4, "{style:?}");
        assert_eq!(count(&recorded[0], "retained-through-refusal"), 0);
        for request in &recorded[1..] {
            assert_eq!(
                count(request, "retained-through-refusal"),
                1,
                "{style:?}: {:#}",
                request.body
            );
        }
        for request in &recorded[2..] {
            assert!(request.body.to_string().contains(NOTICE));
            assert!(!request.body.to_string().contains(mock_http::FILTERED));
        }
        let records = events::recorded(dir.path());
        each_call_rebuilds(&records, &[("sonnet", style, &recorded)]);
    }
}

/// Publishing an empty planner projection is byte-for-byte inert on the wire.
#[tokio::test]
async fn no_active_plans_leave_mock_requests_identical() {
    for style in Style::ALL {
        let var = format!(
            "OUTRIG_TEST_NO_PLAN_{}",
            style.name().to_uppercase().replace('-', "_")
        );
        let (addr, mut requests) =
            mock_http::start(vec![style.text("done"), style.text("done")]).await;
        let cfg = config_in(style, addr, &var, BINDING_MODEL, "", "max-tokens = 4096");
        for empty_producer in [false, true] {
            let mut agent = agent_of(&cfg, &var, Events::off()).await;
            if empty_producer {
                agent.primary().history.publish_plans(None).unwrap();
            }
            assert_eq!(round(&mut agent, "go").await, "done");
            shut_down(agent).await;
        }
        let sent = mock_http::drain(&mut requests);
        assert_eq!(sent.len(), 2);
        assert_eq!(
            serde_json::to_vec(&sent[0].body).unwrap(),
            serde_json::to_vec(&sent[1].body).unwrap()
        );
    }
}
