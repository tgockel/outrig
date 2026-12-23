//! A scripted LLM endpoint on loopback, for driving rounds without a provider.
//!
//! A copy of `outrig-cli`'s `tests/common/mod.rs` mock and the Anthropic
//! envelope helpers in its `tests/anthropic_mock.rs` -- the first in this
//! crate, which a unit test cannot reach across the crate boundary for. It
//! asserts on what was *sent*, which is how a round proves what reached the
//! model.
//!
//! It speaks Anthropic's Messages API by default and OpenAI's chat completions
//! through [`Style`], and accepts any request either way. What a provider
//! would refuse is [`check_wire`]'s to find -- except as [`start_strict`], a
//! provider that requires the user's and the model's turns to alternate, which
//! refuses a request whose roles repeat as a gateway in front of one would, and
//! as [`start_filtering`], a provider whose content filter refuses a request
//! carrying [`FILTERED`], or [`start_policing`], one that refuses it with a
//! `400`.
//!
//! A session asks a model's provider for its window before it starts, which is
//! no part of any script: that request is answered `404`, and not recorded,
//! unless the mock was started as [`start_reporting`], which answers it as given
//! and records it.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};

/// The identifier every canned response names. Recognized by rig, with a
/// published ceiling of 128 000 ([`MODEL_CEILING`]).
pub(crate) const MODEL: &str = "claude-sonnet-4-6";

/// The output-token ceiling rig's catalog publishes for [`MODEL`].
pub(crate) const MODEL_CEILING: u32 = 128_000;

/// The signature on the thinking an Anthropic canned response carries.
pub(super) const SIGNATURE: &str = "signed-by-the-mock";

/// One request as the mock saw it, before any client library is asked to
/// interpret it.
#[derive(Debug, Clone)]
pub(crate) struct RecordedRequest {
    pub(super) method: String,
    pub(super) path: String,
    /// Each header as sent, its name lowercased.
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: Value,
}

impl RecordedRequest {
    /// The value of the header `name`, matched without regard to case.
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(sent, _)| sent.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// One canned response.
#[derive(Clone)]
pub(crate) struct CannedResponse {
    status: u16,
    body: Value,
    /// Close after sending only half of the declared body.
    cut_off: bool,
    /// Sent in place of `body` when it is not JSON.
    text: Option<String>,
    /// Sent besides the content type, length, and `Connection: close`.
    headers: Vec<(&'static str, String)>,
}

impl CannedResponse {
    fn new(status: u16, body: Value) -> Self {
        Self {
            status,
            body,
            cut_off: false,
            text: None,
            headers: Vec::new(),
        }
    }

    /// Drop the connection halfway through this response's body.
    pub(super) fn cut_off(mut self) -> Self {
        self.cut_off = true;
        self
    }

    /// The same response, reporting `usage` -- in the provider's own shape --
    /// rather than the fixed counts every canned response starts with.
    pub(super) fn usage(mut self, usage: Value) -> Self {
        self.body["usage"] = usage;
        self
    }

    /// The body it is sent with.
    pub(super) fn body(&self) -> &Value {
        &self.body
    }

    /// The same response, reporting no `usage` at all.
    pub(super) fn without_usage(mut self) -> Self {
        if let Some(body) = self.body.as_object_mut() {
            body.remove("usage");
        }
        self
    }

    /// The same reply, with the model's reasoning `text` before the rest: as
    /// OpenAI-compatible providers send it, a `reasoning_content` beside the
    /// message, or as Anthropic does, a thinking block signed [`SIGNATURE`].
    pub(super) fn with_reasoning(mut self, text: &str) -> Self {
        if self.body.get("choices").is_some() {
            self.body["choices"][0]["message"]["reasoning_content"] = json!(text);
        } else if let Some(output) = self.body["output"].as_array_mut() {
            output.insert(
                0,
                json!({
                    "type": "reasoning",
                    "id": "rs_mock",
                    "encrypted_content": "sealed",
                    "summary": [{ "type": "summary_text", "text": text }],
                }),
            );
        } else if let Some(content) = self.body["content"].as_array_mut() {
            content.insert(
                0,
                json!({ "type": "thinking", "thinking": text, "signature": SIGNATURE }),
            );
        }
        self
    }

    /// The same Anthropic reply, with a thinking block Anthropic withheld the
    /// text of before the rest: `redacted_thinking`, sealed as `data`.
    pub(super) fn with_redacted(mut self, data: &str) -> Self {
        if let Some(content) = self.body["content"].as_array_mut() {
            content.insert(0, json!({ "type": "redacted_thinking", "data": data }));
        }
        self
    }

    /// The same response, carrying the header `name: value` -- a
    /// `Retry-After`, say.
    pub(super) fn header(mut self, name: &'static str, value: impl ToString) -> Self {
        self.headers.push((name, value.to_string()));
        self
    }
}

/// A `200` whose body is a page rather than JSON, as a gateway in front of a
/// provider answers a path it does not serve.
pub(super) fn not_json() -> CannedResponse {
    CannedResponse {
        text: Some("<html>gateway</html>".to_string()),
        ..CannedResponse::new(200, Value::Null)
    }
}

/// A `302` sending the request on to `location`, as a gateway does for a route
/// it does not serve.
pub(super) fn redirect(location: &str) -> CannedResponse {
    CannedResponse::new(302, json!({})).header("Location", location)
}

/// A LiteLLM proxy's `model/info`, listing each of `models` -- a name, and the
/// input window its deployment reports -- once.
pub(super) fn proxy_listing(models: &[(&str, Option<u64>)]) -> CannedResponse {
    let data: Vec<Value> = models
        .iter()
        .map(|(name, tokens)| {
            json!({
                "model_name": name,
                "litellm_params": { "model": "mock" },
                "model_info": {
                    "max_input_tokens": tokens,
                    "max_output_tokens": 32_768,
                },
            })
        })
        .collect();
    CannedResponse::new(200, json!({ "data": data }))
}

/// A provider failing: `status` with Anthropic's error envelope.
pub(super) fn failure(status: u16) -> CannedResponse {
    CannedResponse::new(
        status,
        json!({
            "type": "error",
            "error": { "type": "api_error", "message": "the mock failed on purpose" },
        }),
    )
}

/// A `200` whose body is not a message, so rig's decode of it fails.
pub(super) fn undecodable() -> CannedResponse {
    CannedResponse::new(200, json!({ "not": "a message" }))
}

/// An Anthropic message envelope in the shape rig's `ApiResponse`
/// deserializes.
pub(super) fn message(content: Value, stop_reason: &str) -> CannedResponse {
    CannedResponse::new(
        200,
        json!({
            "type": "message",
            "id": "msg_mock",
            "model": MODEL,
            "role": "assistant",
            "stop_reason": stop_reason,
            "stop_sequence": null,
            "content": content,
            "usage": { "input_tokens": 12, "output_tokens": 7 },
        }),
    )
}

/// A `200 OK` rig cannot make a completion of: no content at all. Its
/// `stop_reason` is not `end_turn`, which rig would read as an empty reply.
pub(super) fn unusable() -> CannedResponse {
    Style::Messages.unusable()
}

/// One text block, round over.
pub(crate) fn text_reply(text: &str) -> CannedResponse {
    message(json!([{ "type": "text", "text": text }]), "end_turn")
}

/// A turn that asks for `submit_python` with `source`.
pub(super) fn submit(id: &str, source: &str) -> CannedResponse {
    Style::Messages.submit(id, source)
}

/// Which provider's protocol a canned response speaks, and a config names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Style {
    Messages,
    ChatCompletions,
    Responses,
}

impl Style {
    pub(super) const ALL: [Style; 3] = [Style::Messages, Style::ChatCompletions, Style::Responses];

    /// What `[providers.<name>].style` says for it.
    pub(super) fn name(self) -> &'static str {
        match self {
            Style::Messages => "messages",
            Style::ChatCompletions => "chat-completions",
            Style::Responses => "responses",
        }
    }

    /// One text reply, round over.
    pub(super) fn text(self, text: &str) -> CannedResponse {
        match self {
            Style::Messages => text_reply(text),
            Style::ChatCompletions => chat(json!({"role": "assistant", "content": text}), "stop"),
            Style::Responses => responses(
                json!([{
                    "type": "message",
                    "id": "msg_mock",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{"type": "output_text", "annotations": [], "text": text}],
                }]),
                "stop",
            ),
        }
    }

    /// A `200 OK` rig cannot make a completion of: no content at all, cut off.
    pub(super) fn unusable(self) -> CannedResponse {
        match self {
            Style::Messages => self.empty("max_tokens"),
            Style::ChatCompletions | Style::Responses => self.empty("length"),
        }
    }

    /// A `200 OK` with no content at all, whose finish reason is
    /// `finish_reason`.
    pub(super) fn empty(self, finish_reason: &str) -> CannedResponse {
        match self {
            Style::Messages => message(json!([]), finish_reason),
            Style::ChatCompletions => {
                chat(json!({"role": "assistant", "content": ""}), finish_reason)
            }
            Style::Responses => responses(json!([]), finish_reason),
        }
    }

    /// A model with nothing to add ending its turn: no content, and the
    /// finish reason a provider gives for the model stopping of its own accord.
    pub(super) fn empty_stop(self) -> CannedResponse {
        match self {
            Style::Messages => self.empty("end_turn"),
            Style::ChatCompletions | Style::Responses => self.empty("stop"),
        }
    }

    /// A turn that asks for `submit_python` with `source`.
    pub(super) fn submit(self, id: &str, source: &str) -> CannedResponse {
        self.batch(&[(id, source)])
    }

    /// A turn that asks for `submit_python` once per `(id, source)`.
    pub(super) fn batch(self, calls: &[(&str, &str)]) -> CannedResponse {
        match self {
            Style::Messages => message(
                calls
                    .iter()
                    .map(|(id, source)| {
                        json!({
                            "type": "tool_use",
                            "id": id,
                            "name": super::tool::NAME,
                            "input": { "source": source },
                        })
                    })
                    .collect(),
                "tool_use",
            ),
            Style::ChatCompletions => chat(
                json!({
                    "role": "assistant",
                    "tool_calls": calls
                        .iter()
                        .map(|(id, source)| json!({
                            "id": id,
                            "type": "function",
                            "function": {
                                "name": super::tool::NAME,
                                "arguments": json!({"source": source}).to_string(),
                            },
                        }))
                        .collect::<Vec<_>>(),
                }),
                "tool_calls",
            ),
            Style::Responses => responses(
                calls
                    .iter()
                    .map(|(id, source)| {
                        json!({
                            "type": "function_call",
                            "id": format!("fc_{id}"),
                            "call_id": id,
                            "status": "completed",
                            "name": super::tool::NAME,
                            "arguments": json!({"source": source}).to_string(),
                        })
                    })
                    .collect(),
                "tool_calls",
            ),
        }
    }

    /// The provider's answer to a lookup of the window of the model
    /// `identifier`, which holds `tokens` as its input, or none: Anthropic's
    /// model object, or a LiteLLM proxy's `model/info`.
    pub(super) fn window(self, identifier: &str, tokens: Option<u64>) -> CannedResponse {
        match self {
            Style::Messages => CannedResponse::new(
                200,
                json!({
                    "type": "model",
                    "id": identifier,
                    "display_name": "Mock",
                    "created_at": "2026-01-01T00:00:00Z",
                    "max_input_tokens": tokens,
                    "max_tokens": 64_000,
                }),
            ),
            Style::ChatCompletions | Style::Responses => proxy_listing(&[(identifier, tokens)]),
        }
    }

    /// The provider refusing a request with `status`.
    pub(super) fn failure(self, status: u16) -> CannedResponse {
        match self {
            Style::Messages => failure(status),
            Style::ChatCompletions | Style::Responses => CannedResponse::new(
                status,
                json!({
                    "error": {
                        "type": "invalid_request_error",
                        "message": "the mock failed on purpose",
                    },
                }),
            ),
        }
    }

    /// A `200` carrying the provider's error envelope, as a gateway answers a
    /// request it accepted and that then failed from an overload or a timeout.
    /// rig reads it as a provider response with a success status.
    pub(super) fn failed_after_accepting(self) -> CannedResponse {
        match self {
            Style::Messages => {
                CannedResponse::new(200, json!({ "type": "error", "message": "Overloaded" }))
            }
            Style::ChatCompletions | Style::Responses => CannedResponse::new(
                200,
                json!({ "error": { "code": 502, "message": "Provider returned error" } }),
            ),
        }
    }
}

/// A chat completion choosing `message`, in the shape rig's OpenAI
/// `CompletionResponse` deserializes.
pub(super) fn chat(message: Value, finish_reason: &str) -> CannedResponse {
    CannedResponse::new(
        200,
        json!({
            "id": "chatcmpl-mock",
            "object": "chat.completion",
            "created": 0,
            "model": "gpt-mock",
            "system_fingerprint": null,
            "choices": [{
                "index": 0,
                "message": message,
                "logprobs": null,
                "finish_reason": finish_reason,
            }],
            "usage": { "prompt_tokens": 12, "completion_tokens": 7, "total_tokens": 19 },
        }),
    )
}

/// A Responses reply holding `output`, in the shape rig's Responses decoder
/// reads. `finish_reason` is spelled as the other styles' are: `length` and
/// `content_filter` cut the reply short, and anything else completes it.
pub(super) fn responses(output: Value, finish_reason: &str) -> CannedResponse {
    let (status, incomplete) = match finish_reason {
        "length" | "max_output_tokens" => ("incomplete", json!({"reason": "max_output_tokens"})),
        "content_filter" => ("incomplete", json!({"reason": "content_filter"})),
        _ => ("completed", Value::Null),
    };
    CannedResponse::new(
        200,
        json!({
            "id": "resp_mock",
            "object": "response",
            "created_at": 0,
            "status": status,
            "incomplete_details": incomplete,
            "model": "gpt-mock",
            "output": output,
            "tools": [],
            "usage": {
                "input_tokens": 12,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 7,
                "output_tokens_details": {"reasoning_tokens": 0},
                "total_tokens": 19,
            },
        }),
    )
}

/// The conversation of a request `body` as a list of Chat Completions-shaped
/// messages: its `messages`, or a Responses request's `input` read the same
/// way -- a run of `function_call` items is one assistant message's
/// `tool_calls`, a `function_call_output` is a `tool` message, and a
/// reasoning item is no message at all. The `instructions` lead as the system
/// message Chat Completions would carry them in.
pub(super) fn conversation_of(body: &Value) -> Vec<Value> {
    let Some(items) = body["input"].as_array() else {
        return body["messages"].as_array().cloned().unwrap_or_default();
    };
    let mut messages: Vec<Value> = Vec::new();
    if let Some(instructions) = body["instructions"].as_str() {
        messages.push(json!({"role": "system", "content": instructions}));
    }
    for item in items {
        match item["type"].as_str() {
            Some("function_call") => {
                let call = json!({"id": item["call_id"]});
                match messages.last_mut() {
                    Some(last) if last["tool_calls"].is_array() => {
                        last["tool_calls"].as_array_mut().unwrap().push(call)
                    }
                    _ => messages.push(json!({"role": "assistant", "tool_calls": [call]})),
                }
            }
            Some("function_call_output") => messages.push(json!({
                "role": "tool",
                "tool_call_id": item["call_id"],
                "content": item["output"],
            })),
            Some("reasoning") => {}
            _ => messages.push(item.clone()),
        }
    }
    messages
}

/// What [`check_wire`] found in one request's `messages`.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Wire {
    /// Tool-call ids without their result where the provider requires it, and
    /// results without the call they answer.
    pub(super) unpaired: Vec<String>,
    /// Where a user or assistant message follows another of its role, by index
    /// into `messages`, with the role.
    pub(super) adjacent: Vec<(usize, String)>,
}

/// Check a request `body` against what `style`'s provider requires of the
/// history every request we send relies on, and say where roles repeat.
///
/// - Anthropic: each `tool_use` block is answered by a `tool_result` in the
///   very next message, and each `tool_result` answers a `tool_use` in the one
///   before.
/// - OpenAI, either API: each of an assistant message's `tool_calls` is answered by a
///   `tool` message before the next message of any other role, and each
///   `tool` message answers a call of the assistant message before its run.
pub(super) fn check_wire(style: Style, body: &Value) -> Wire {
    let messages = conversation_of(body);
    let role = |n: usize| messages[n]["role"].as_str().unwrap_or("").to_string();
    let mut wire = Wire::default();
    match style {
        Style::Messages => {
            let blocks = |n: usize, kind: &str, key: &str| -> Vec<String> {
                messages[n]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|block| block["type"] == kind)
                    .filter_map(|block| block[key].as_str().map(str::to_string))
                    .collect()
            };
            for n in 0..messages.len() {
                let answered = if n + 1 < messages.len() {
                    blocks(n + 1, "tool_result", "tool_use_id")
                } else {
                    Vec::new()
                };
                for id in blocks(n, "tool_use", "id") {
                    if !answered.contains(&id) {
                        wire.unpaired.push(id);
                    }
                }
                let asked = if n > 0 {
                    blocks(n - 1, "tool_use", "id")
                } else {
                    Vec::new()
                };
                for id in blocks(n, "tool_result", "tool_use_id") {
                    if !asked.contains(&id) {
                        wire.unpaired.push(id);
                    }
                }
            }
        }
        Style::ChatCompletions | Style::Responses => {
            let mut asked: Vec<String> = Vec::new();
            for message in &messages {
                if message["role"] == "tool" {
                    let id = message["tool_call_id"].as_str().unwrap_or("").to_string();
                    match asked.iter().position(|asked| *asked == id) {
                        Some(at) => {
                            asked.remove(at);
                        }
                        None => wire.unpaired.push(id),
                    }
                    continue;
                }
                wire.unpaired.append(&mut asked);
                asked = message["tool_calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|call| call["id"].as_str().map(str::to_string))
                    .collect();
            }
            wire.unpaired.append(&mut asked);
        }
    }
    for n in 1..messages.len() {
        let here = role(n);
        if (here == "user" || here == "assistant") && role(n - 1) == here {
            wire.adjacent.push((n, here));
        }
    }
    wire
}

/// The roles of a request `body`'s `messages` as a gateway in front of a
/// strict provider sees them: the system prompt apart, and a run of OpenAI
/// `tool` messages -- one turn's results -- as the one user message it
/// becomes. Anthropic's wire already carries results in user messages, so its
/// roles come through as they are.
fn gateway_roles(messages: &[Value]) -> Vec<&str> {
    let mut roles: Vec<&str> = messages
        .iter()
        .filter_map(|message| message["role"].as_str())
        .filter(|role| *role != "system")
        .collect();
    roles.dedup_by(|a, b| *a == "tool" && *b == "tool");
    roles
        .into_iter()
        .map(|role| if role == "tool" { "user" } else { role })
        .collect()
}

/// How a provider that requires the user's and the model's turns to alternate
/// refuses `body`, in the words Bedrock's Claude uses: a 400 naming the role
/// that repeats, or the first message when it is not the user's. `None` when
/// the request is one it takes.
pub(super) fn strict_refusal(body: &Value) -> Option<CannedResponse> {
    let messages = conversation_of(body);
    let roles = gateway_roles(&messages);
    let message = match roles.first() {
        Some(&first) if first != "user" => {
            r#"messages: first message must use the "user" role"#.to_string()
        }
        _ => {
            let repeated = roles.windows(2).find(|pair| pair[0] == pair[1])?;
            format!(
                r#"messages: roles must alternate between "user" and "assistant", but found multiple "{}" roles in a row"#,
                repeated[0]
            )
        }
    };
    Some(CannedResponse::new(
        400,
        json!({
            "error": {
                "type": "invalid_request_error",
                "message": message,
            },
        }),
    ))
}

/// Start the mock on an ephemeral loopback port. Returns its address and the
/// channel on which every request arrives.
///
/// The server answers `script` in order, one response per connection. Past
/// the end of the script it repeats the last entry rather than hanging, so an
/// unexpected extra request fails a count assertion instead of a timeout.
pub(crate) async fn start(
    script: Vec<CannedResponse>,
) -> (
    std::net::SocketAddr,
    mpsc::UnboundedReceiver<RecordedRequest>,
) {
    start_with(script, |_| None, None).await
}

/// [`start`], as a provider that answers a lookup of a model's window with
/// `reply` -- see [`Style::window`] -- and records it, which the script does
/// not advance past.
pub(super) async fn start_reporting(
    script: Vec<CannedResponse>,
    reply: CannedResponse,
) -> (
    std::net::SocketAddr,
    mpsc::UnboundedReceiver<RecordedRequest>,
) {
    start_with(script, |_| None, Some(reply)).await
}

/// Whether `request` asks a provider about a model rather than for a
/// completion, which is always a `POST`.
fn is_lookup(request: &RecordedRequest) -> bool {
    request.method == "GET"
}

/// The answer to `recorded`, a lookup: `reply`, with the request recorded, or
/// a `404` that is not recorded when there is none.
fn lookup_reply(
    recorded: RecordedRequest,
    tx: &mpsc::UnboundedSender<RecordedRequest>,
    reply: Option<&CannedResponse>,
) -> CannedResponse {
    match reply {
        Some(reply) => {
            let _ = tx.send(recorded);
            reply.clone()
        }
        None => failure(404),
    }
}

/// [`start`], as a provider that requires the user's and the model's turns to
/// alternate: a request whose roles repeat as a gateway sees them, or that does
/// not open on the user's, is answered with [`strict_refusal`] rather than from
/// the script, which it does not advance. The request is recorded either way.
pub(super) async fn start_strict(
    script: Vec<CannedResponse>,
) -> (
    std::net::SocketAddr,
    mpsc::UnboundedReceiver<RecordedRequest>,
) {
    start_with(script, strict_refusal, None).await
}

/// [`start`], as an Anthropic endpoint that does not take the thinking-binding
/// beta: a request that asks for `drop_block` is refused as Anthropic refuses
/// the field without its header, and does not advance the script.
pub(super) async fn start_unbinding(
    script: Vec<CannedResponse>,
) -> (
    std::net::SocketAddr,
    mpsc::UnboundedReceiver<RecordedRequest>,
) {
    start_with(script, binding_refusal, None).await
}

/// How [`start_unbinding`]'s endpoint answers `body`: `None` unless it carries
/// `thinking.block_binding`.
fn binding_refusal(body: &Value) -> Option<CannedResponse> {
    body.pointer("/thinking/block_binding")?;
    let mut refusal = failure(400);
    refusal.body["error"]["message"] =
        "thinking.block_binding: Extra inputs are not permitted".into();
    Some(refusal)
}

/// What [`start_filtering`]'s provider will not read.
pub(super) const FILTERED: &str = "the-mock-will-not-read-this";

/// [`start`], as a provider whose content filter refuses a request carrying
/// [`FILTERED`] anywhere in its body, with an empty reply: ending in `refusal`
/// as Anthropic's does, or in `content_filter` as an OpenAI-style provider's
/// does. A request refused so does not advance the script.
pub(super) async fn start_filtering(
    script: Vec<CannedResponse>,
) -> (
    std::net::SocketAddr,
    mpsc::UnboundedReceiver<RecordedRequest>,
) {
    start_with(script, content_refusal, None).await
}

/// How [`start_filtering`]'s provider answers `body`: `None` unless it carries
/// [`FILTERED`]. Only Anthropic's requests carry the system prompt apart.
fn content_refusal(body: &Value) -> Option<CannedResponse> {
    if !body.to_string().contains(FILTERED) {
        return None;
    }
    Some(match body.get("system") {
        Some(_) => Style::Messages.empty("refusal"),
        None => Style::ChatCompletions.empty("content_filter"),
    })
}

/// [`start_filtering`], as a provider that refuses such a request with
/// [`policy_refusal`] rather than a reply.
pub(super) async fn start_policing(
    script: Vec<CannedResponse>,
) -> (
    std::net::SocketAddr,
    mpsc::UnboundedReceiver<RecordedRequest>,
) {
    start_with(
        script,
        |body| {
            body.to_string()
                .contains(FILTERED)
                .then(|| policy_refusal("cyber_policy"))
        },
        None,
    )
    .await
}

/// A `400` refusing a request on content policy, as LiteLLM hands on OpenAI's:
/// its own `code` is the status, and the provider's, `code`, is beside it.
pub(super) fn policy_refusal(code: &str) -> CannedResponse {
    CannedResponse::new(
        400,
        json!({
            "error": {
                "message": "litellm.BadRequestError: litellm.ContentPolicyViolationError: \
                            ContentPolicyViolationError: OpenaiException - This content was \
                            flagged for possible cybersecurity risk.",
                "type": "invalid_request",
                "param": null,
                "code": "400",
                "provider_specific_fields": { "code": code },
            },
        }),
    )
}

/// The most a conversation [`start_limited`]'s provider takes, in bytes of its
/// `messages` as sent.
pub(super) const LIMIT_BYTES: usize = 24_000;

/// [`start`], as a Messages provider whose input limit is below any window a
/// row would set: a request whose `messages` run past [`LIMIT_BYTES`] is
/// rejected as Anthropic rejects a prompt over its limit, with the request's
/// size and the limit in tokens by OutRig's own rule of three bytes to one,
/// the system prompt counted in both; it does not advance the script.
pub(super) async fn start_limited(
    script: Vec<CannedResponse>,
) -> (
    std::net::SocketAddr,
    mpsc::UnboundedReceiver<RecordedRequest>,
) {
    start_with(script, size_rejection, None).await
}

/// How [`start_limited`]'s provider answers `body`: `None` unless its
/// `messages` run past [`LIMIT_BYTES`].
fn size_rejection(body: &Value) -> Option<CannedResponse> {
    let messages = body["messages"].to_string().len();
    if messages <= LIMIT_BYTES {
        return None;
    }
    let system = system_text(body).len();
    let mut rejection = failure(400);
    rejection.body["error"]["type"] = "invalid_request_error".into();
    rejection.body["error"]["message"] = format!(
        "prompt is too long: {} tokens > {} maximum",
        (messages + system).div_ceil(3),
        (LIMIT_BYTES + system).div_ceil(3)
    )
    .into();
    Some(rejection)
}

/// [`start`], refusing each request `refuses` answers for, which the script
/// does not advance past, and answering a lookup of a model's window with
/// `lookup`, or not at all.
async fn start_with(
    script: Vec<CannedResponse>,
    refuses: fn(&Value) -> Option<CannedResponse>,
    lookup: Option<CannedResponse>,
) -> (
    std::net::SocketAddr,
    mpsc::UnboundedReceiver<RecordedRequest>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock listener");
    let addr = listener.local_addr().expect("mock local_addr");
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(serve(listener, script, tx, refuses, lookup));
    (addr, rx)
}

/// The discard port: assigned to a service essentially nothing runs, and below
/// the ephemeral range so no test can be handed it. Every unreachable-endpoint
/// fixture points here.
pub(super) const REFUSED_PORT: u16 = 9;

/// The innermost `source()` text of a refused connect to [`REFUSED_PORT`],
/// which is what a failure line should name instead of reqwest's outer text.
/// Taken from the error itself because the OS wording varies.
///
/// `no_proxy` for the same reason `remote_http_client` sets it under
/// `cfg(test)`: on a machine behind a proxy the request would go to the proxy
/// and never be refused.
pub(super) async fn refused_cause() -> String {
    let err = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("a bare client builds")
        .get(format!("http://127.0.0.1:{REFUSED_PORT}/"))
        .send()
        .await
        .expect_err("nothing listens");
    super::retry::innermost_cause(&err).to_string()
}

/// A chain of errors: each link's `Display` is its own text, and its `source()`
/// the next link.
#[derive(Debug)]
pub(super) struct Link(pub(super) &'static str, pub(super) Option<Box<Link>>);

impl std::fmt::Display for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Link {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.1.as_deref().map(|link| link as _)
    }
}

/// A transport failure as reqwest raises one: the outer text says only that
/// sending failed, and the cause is in its `source()`.
pub(super) fn transport_failure() -> rig::error::ProviderError {
    rig::error::ProviderError::Http(std::sync::Arc::new(rig::http_client::Error::transient(
        Link(
            "error sending request",
            Some(Box::new(Link("Connection refused", None))),
        ),
    )))
}

/// Everything the mock has recorded so far.
pub(crate) fn drain(rx: &mut mpsc::UnboundedReceiver<RecordedRequest>) -> Vec<RecordedRequest> {
    let mut out = Vec::new();
    while let Ok(recorded) = rx.try_recv() {
        out.push(recorded);
    }
    out
}

async fn serve(
    listener: TcpListener,
    script: Vec<CannedResponse>,
    tx: mpsc::UnboundedSender<RecordedRequest>,
    refuses: fn(&Value) -> Option<CannedResponse>,
    lookup: Option<CannedResponse>,
) {
    let mut served = 0usize;
    loop {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        let Some(recorded) = read_request(&mut sock).await else {
            continue;
        };
        if is_lookup(&recorded) {
            respond(&mut sock, &lookup_reply(recorded, &tx, lookup.as_ref())).await;
            continue;
        }
        let refused = refuses(&recorded.body);
        if tx.send(recorded).is_err() {
            return;
        }
        let canned = match refused {
            Some(refusal) => refusal,
            None => {
                let Some(canned) = script.get(served).or(script.last()).cloned() else {
                    return;
                };
                served += 1;
                canned
            }
        };

        respond(&mut sock, &canned).await;
    }
}

/// Write `canned` to `sock`, and close it.
async fn respond(sock: &mut TcpStream, canned: &CannedResponse) {
    let body = canned
        .text
        .clone()
        .unwrap_or_else(|| serde_json::to_string(&canned.body).expect("canned body serializes"));
    let headers: String = canned
        .headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect();
    let response = format!(
        "HTTP/1.1 {} MOCK\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n{headers}\r\n",
        canned.status,
        body.len(),
    );
    let _ = sock.write_all(response.as_bytes()).await;
    let bytes = body.as_bytes();
    let sent = if canned.cut_off {
        &bytes[..bytes.len() / 2]
    } else {
        bytes
    };
    let _ = sock.write_all(sent).await;
    let _ = sock.flush().await;
    let _ = sock.shutdown().await;
}

/// What the routed mock answers one request with: a response, ready when the
/// future is -- at once, or once the test lets it go.
pub(crate) type Responder = Arc<
    dyn Fn(&RecordedRequest) -> Pin<Box<dyn Future<Output = CannedResponse> + Send>> + Send + Sync,
>;

/// A responder answering `script` in order, one each request, repeating the
/// last past its end.
pub(crate) fn scripted(script: Vec<CannedResponse>) -> Responder {
    let next = Arc::new(AtomicUsize::new(0));
    Arc::new(move |_| {
        let n = next.fetch_add(1, Ordering::SeqCst);
        let canned = script
            .get(n)
            .or(script.last())
            .cloned()
            .expect("a script of at least one response");
        Box::pin(async move { canned })
    })
}

/// How many requests the routed mock holds open at once, and the most it ever
/// has.
#[derive(Default)]
pub(crate) struct Gauge {
    open: AtomicUsize,
    most: AtomicUsize,
    changed: Notify,
}

impl Gauge {
    pub(crate) fn most(&self) -> usize {
        self.most.load(Ordering::SeqCst)
    }

    pub(crate) fn open(&self) -> usize {
        self.open.load(Ordering::SeqCst)
    }
}

/// The system prompt `body` carries, whether as one string or as blocks.
pub(crate) fn system_text(body: &Value) -> String {
    match &body["system"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect(),
        _ => String::new(),
    }
}

/// The mock as several agents share it. Each request goes to the responder of
/// the first route whose marker its system prompt holds -- `""` holds in any --
/// and is answered on a task of its own, so requests overlap. With `hold`, each
/// waits until `hold` requests are open at once, or until a second has passed
/// with fewer, before its responder is asked.
pub(crate) async fn routed(
    routes: Vec<(&'static str, Responder)>,
    hold: Option<usize>,
) -> (
    std::net::SocketAddr,
    mpsc::UnboundedReceiver<RecordedRequest>,
    Arc<Gauge>,
) {
    routed_with(routes, hold, None).await
}

/// [`routed`], as a provider that answers a lookup of a model's window with
/// `lookup`, when there is one, and records it: not a request to a route, so it
/// is not held or counted by the gauge.
pub(crate) async fn routed_with(
    routes: Vec<(&'static str, Responder)>,
    hold: Option<usize>,
    lookup: Option<CannedResponse>,
) -> (
    std::net::SocketAddr,
    mpsc::UnboundedReceiver<RecordedRequest>,
    Arc<Gauge>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock listener");
    let addr = listener.local_addr().expect("mock local_addr");
    let (tx, rx) = mpsc::unbounded_channel();
    let gauge = Arc::new(Gauge::default());
    let routes = Arc::new(routes);
    tokio::spawn({
        let gauge = Arc::clone(&gauge);
        async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    return;
                };
                let (routes, tx, gauge) = (Arc::clone(&routes), tx.clone(), Arc::clone(&gauge));
                tokio::spawn(answer_routed(sock, routes, tx, gauge, hold, lookup.clone()));
            }
        }
    });
    (addr, rx, gauge)
}

async fn answer_routed(
    mut sock: TcpStream,
    routes: Arc<Vec<(&'static str, Responder)>>,
    tx: mpsc::UnboundedSender<RecordedRequest>,
    gauge: Arc<Gauge>,
    hold: Option<usize>,
    lookup: Option<CannedResponse>,
) {
    let Some(recorded) = read_request(&mut sock).await else {
        return;
    };
    // Not a model call: it is not held with them or counted.
    if is_lookup(&recorded) {
        respond(&mut sock, &lookup_reply(recorded, &tx, lookup.as_ref())).await;
        return;
    }
    let open = gauge.open.fetch_add(1, Ordering::SeqCst) + 1;
    gauge.most.fetch_max(open, Ordering::SeqCst);
    gauge.changed.notify_waiters();
    if let Some(hold) = hold {
        loop {
            let changed = gauge.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if gauge.open() >= hold {
                gauge.changed.notify_waiters();
                break;
            }
            if tokio::time::timeout(Duration::from_secs(1), changed)
                .await
                .is_err()
            {
                break;
            }
        }
    }
    let system = system_text(&recorded.body);
    let responder = routes
        .iter()
        .find(|(marker, _)| system.contains(marker))
        .map(|(_, responder)| Arc::clone(responder))
        .expect("a route for every request");
    let _ = tx.send(recorded.clone());
    let canned = responder(&recorded).await;
    respond(&mut sock, &canned).await;
    gauge.open.fetch_sub(1, Ordering::SeqCst);
    gauge.changed.notify_waiters();
}

/// Read one HTTP/1.1 request: the request line, its headers, and a
/// `Content-Length`-delimited JSON body.
async fn read_request(sock: &mut TcpStream) -> Option<RecordedRequest> {
    let mut buf = vec![0u8; 8192];
    let mut total = Vec::new();

    let header_end = loop {
        let n = sock.read(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        total.extend_from_slice(&buf[..n]);
        if let Some(idx) = total.windows(4).position(|w| w == b"\r\n\r\n") {
            break idx + 4;
        }
        if total.len() > 1 << 20 {
            return None;
        }
    };

    let head = String::from_utf8_lossy(&total[..header_end]).into_owned();
    let mut lines = head.lines();
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_string();
    let path = request_line.next()?.to_string();

    let mut content_length = 0usize;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let (name, value) = (name.trim().to_ascii_lowercase(), value.trim());
            if name == "content-length" {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value.to_string()));
        }
    }

    while total.len() < header_end + content_length {
        let n = sock.read(&mut buf).await.ok()?;
        if n == 0 {
            break;
        }
        total.extend_from_slice(&buf[..n]);
    }
    let body = serde_json::from_slice(&total[header_end..]).unwrap_or(Value::Null);

    Some(RecordedRequest {
        method,
        path,
        headers,
        body,
    })
}
