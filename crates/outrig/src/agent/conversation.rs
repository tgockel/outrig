//! The store's turns in the form of OutRig's own ([`crate::harness::history`]),
//! and back.
//!
//! The store holds rig's messages, which is what a model call is assembled
//! from; the event log and an exported conversation hold the form no rig
//! release can change. Out, a reply's provider items and its `origin` go into
//! the form as data, so that in again its provider takes it back as its own.
//! What rig's types cannot hold -- an opaque part of a kind this OutRig does
//! not know, content it never writes -- comes in as a placeholder that is never
//! sent ([`is_kept`]), and its turn keeps the form it came in beside it.

use rig::completion::message::{
    Api, AssistantContent, AssistantMessage, CallId as RigCallId, Fingerprint, Message, Opaque,
    Origin, Reasoning, StopReason, Text, ToolCall, ToolFunction, ToolName, ToolResult,
    ToolResultContent, UserContent,
};
use serde_json::{Map, Value, json};

use super::budget::Wire;
use super::history::Issuer;
use crate::harness::event::CallId;
use crate::harness::history::{self as format, Part, Provenance, ResultContent, Role, kind};

/// The `type` of the item a placeholder holds.
const KEPT: &str = "outrig.kept";

/// Whether `opaque` is a placeholder for a part rig cannot hold, which is never
/// sent.
pub(crate) fn is_kept(opaque: &Opaque) -> bool {
    opaque.kind() == Some(KEPT)
}

fn kept() -> AssistantContent {
    AssistantContent::Opaque(Opaque {
        item: json!({"type": KEPT}),
        replay: false,
    })
}

/// `message` as the form holds it, a reply naming `issuer` as the model that
/// wrote it, and `session`, when given, as the session a reply of this
/// session's was written in.
pub(crate) fn message_out(
    message: &Message,
    issuer: Option<&Issuer>,
    session: Option<&str>,
) -> format::Message {
    match message {
        Message::System { content } => plain(Role::System, vec![text_part(content, None)]),
        Message::User { content } => plain(Role::User, content.iter().map(user_out).collect()),
        Message::Assistant(reply) => {
            let origin = origin_out(reply, issuer, session);
            let parts = reply
                .content
                .iter()
                .map(|part| assistant_out(part, origin.as_ref()))
                .collect();
            format::Message {
                origin,
                stop: reply.stop.as_ref().and_then(stop_out),
                ..plain(Role::Assistant, parts)
            }
        }
    }
}

fn plain(role: Role, parts: Vec<Part>) -> format::Message {
    format::Message {
        role,
        parts,
        origin: None,
        stop: None,
        other: Map::new(),
    }
}

fn text_part(text: &str, item: Option<Value>) -> Part {
    Part::Text(format::Text {
        text: text.to_string(),
        item,
        other: Map::new(),
    })
}

fn unsupported(what: &str) -> Part {
    Part::Unsupported(format::Unsupported {
        what: what.to_string(),
        other: Map::new(),
    })
}

fn user_out(part: &UserContent) -> Part {
    match part {
        UserContent::Text(text) => text_part(&text.text, None),
        UserContent::ToolResult(result) => Part::ToolResult(format::ToolResult {
            call: result.call.wire().into_owned(),
            issued: result.call.is_local(),
            name: result.name.as_str().to_string(),
            error: result.is_error,
            content: result
                .content
                .iter()
                .map(|content| match content {
                    ToolResultContent::Text(text) => ResultContent::Text {
                        text: text.text.clone(),
                        other: Map::new(),
                    },
                    ToolResultContent::Json { value } => ResultContent::Json {
                        value: value.clone(),
                        other: Map::new(),
                    },
                    ToolResultContent::Image(_) => ResultContent::Unsupported {
                        what: "image".to_string(),
                        other: Map::new(),
                    },
                })
                .collect(),
            other: Map::new(),
        }),
        UserContent::Image(_) => unsupported("image"),
        UserContent::Audio(_) => unsupported("audio"),
        UserContent::Video(_) => unsupported("video"),
        UserContent::Document(_) => unsupported("document"),
    }
}

fn assistant_out(part: &AssistantContent, origin: Option<&format::Origin>) -> Part {
    let opaque = |style: Wire, kind: &str, text: Option<String>, data: Value, replay| {
        Part::Opaque(format::Opaque {
            provider: origin
                .map_or(style.style(), |origin| origin.provider.as_str())
                .to_string(),
            kind: kind.to_string(),
            text,
            data,
            replay,
            provenance: origin
                .map(|origin| origin.provenance.clone())
                .unwrap_or_default(),
            other: Map::new(),
        })
    };
    match part {
        AssistantContent::Text(text) => text_part(&text.text, part.native_item().cloned()),
        AssistantContent::ToolCall(call) => Part::ToolCall(format::ToolCall {
            id: call.id.wire().into_owned(),
            issued: call.id.is_local(),
            name: call.function.name.as_str().to_string(),
            arguments: call.function.arguments.clone(),
            invalid_arguments: call.function.invalid_arguments.clone(),
            item: part.native_item().cloned(),
            other: Map::new(),
        }),
        AssistantContent::Reasoning(reasoning) => {
            // Only an item that is still the block's: rig would not send another.
            let native = reasoning
                .native
                .as_ref()
                .filter(|_| part.native_item().is_some());
            let wire = Wire::of_native(native);
            let kind = match wire {
                _ if reasoning.redacted => kind::REDACTED,
                Wire::Messages => kind::SIGNED,
                Wire::Responses => kind::ENCRYPTED,
                Wire::ChatCompletions => kind::UNSIGNED,
            };
            let text = (!reasoning.text.is_empty()).then(|| reasoning.text.clone());
            let data = native.map_or(Value::Null, |native| native.item.clone());
            opaque(wire, kind, text, data, None)
        }
        AssistantContent::Opaque(item) if is_kept(item) => unsupported("kept"),
        AssistantContent::Opaque(item) => opaque(
            Wire::ChatCompletions,
            kind::PROVIDER_ITEM,
            None,
            item.item.clone(),
            Some(item.replay),
        ),
        AssistantContent::Image(_) => unsupported("image"),
        _ => unsupported("content"),
    }
}

/// Where `reply` came from: the style, rows and call `issuer` names, the
/// identifier and response rig recorded, and `session` for one this session
/// wrote. `None` for a reply neither says anything of.
fn origin_out(
    reply: &AssistantMessage,
    issuer: Option<&Issuer>,
    session: Option<&str>,
) -> Option<format::Origin> {
    let rig = reply.origin.as_ref();
    if rig.is_none() && issuer.is_none() {
        return None;
    }
    let style = issuer
        .map(|issuer| issuer.wire)
        .or_else(|| rig.and_then(|origin| Wire::of_api(&origin.api)))
        .map_or("unknown", Wire::style);
    let named = |value: &String| (!value.is_empty()).then(|| value.clone());
    let provenance = Provenance {
        identifier: rig
            .map(|origin| origin.model.clone())
            .or_else(|| issuer.map(|issuer| issuer.identifier.clone()))
            .unwrap_or_default(),
        model: issuer.and_then(|issuer| named(&issuer.model)),
        provider_row: issuer.and_then(|issuer| named(&issuer.provider)),
        call_id: issuer.and_then(|issuer| issuer.call).map(CallId::get),
        session: match issuer {
            Some(Issuer {
                imported: true,
                session,
                ..
            }) => session.clone(),
            _ => session.map(str::to_string),
        },
        other: Map::new(),
    };
    Some(format::Origin {
        provider: style.to_string(),
        provenance,
        api: rig.map(|origin| origin.api.to_string()),
        vendor: rig.map(|origin| origin.provider.clone()),
        response_model: rig.and_then(|origin| origin.response_model.clone()),
        response_id: rig.and_then(|origin| origin.response_id.clone()),
        context: rig
            .and_then(|origin| origin.context)
            .and_then(|context| serde_json::to_value(context).ok())
            .and_then(|context| context.as_str().map(str::to_string)),
    })
}

fn stop_out(stop: &StopReason) -> Option<format::Stop> {
    Some(match stop {
        StopReason::Stop => format::Stop::Stop,
        StopReason::Length => format::Stop::Length,
        StopReason::ToolUse => format::Stop::ToolUse,
        StopReason::Error(why) => format::Stop::Error(why.clone()),
        StopReason::Aborted(why) => format::Stop::Aborted(why.clone()),
        _ => return None,
    })
}

/// The model `message` names as having written it, for a reply an attached
/// conversation brought.
pub(crate) fn issuer_in(message: &format::Message) -> Option<Issuer> {
    let origin = message.origin.as_ref()?;
    let provenance = &origin.provenance;
    Some(Issuer {
        model: provenance.model.clone().unwrap_or_default(),
        provider: provenance.provider_row.clone().unwrap_or_default(),
        wire: Wire::of_style(&origin.provider)?,
        identifier: provenance.identifier.clone(),
        call: provenance.call_id.map(CallId::new),
        session: provenance.session.clone(),
        imported: true,
    })
}

/// `message` as the store holds it. `Err` names the field, under the message,
/// that rig cannot take, and why.
pub(crate) fn message_in(message: &format::Message) -> Result<Message, (String, String)> {
    let parts = message.parts.iter().enumerate();
    match message.role {
        Role::System => Ok(Message::System {
            content: message
                .parts
                .iter()
                .filter_map(|part| match part {
                    Part::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }),
        Role::User => {
            let mut content = Vec::new();
            for (p, part) in parts {
                match part {
                    Part::Text(text) => content.push(UserContent::text(text.text.clone())),
                    Part::ToolResult(result) => content.push(UserContent::ToolResult(ToolResult {
                        call: call_id(&result.call, result.issued)
                            .map_err(|why| (format!("parts[{p}].call"), why))?,
                        name: ToolName::new(result.name.clone())
                            .map_err(|_| (format!("parts[{p}].name"), "is empty".to_string()))?,
                        content: result.content.iter().filter_map(result_in).collect(),
                        is_error: result.error,
                    })),
                    // Kept beside the turn, and never sent.
                    _ => {}
                }
            }
            Ok(Message::User { content })
        }
        Role::Assistant => {
            let mut content = Vec::new();
            for (p, part) in parts {
                content.push(
                    assistant_in(part)
                        .map_err(|(field, why)| (format!("parts[{p}]{field}"), why))?,
                );
            }
            let reply = AssistantMessage::new(content)
                .with_origin(message.origin.as_ref().and_then(origin_in))
                .with_stop(message.stop.as_ref().map(stop_in));
            Ok(Message::Assistant(reply))
        }
    }
}

fn result_in(content: &ResultContent) -> Option<ToolResultContent> {
    match content {
        ResultContent::Text { text, .. } => Some(ToolResultContent::text(text.clone())),
        ResultContent::Json { value, .. } => Some(ToolResultContent::json(value.clone())),
        _ => None,
    }
}

fn assistant_in(part: &Part) -> Result<AssistantContent, (String, String)> {
    let with = |content: AssistantContent, item: &Option<Value>| match item {
        Some(item) => content.with_native(item.clone()),
        None => content,
    };
    Ok(match part {
        Part::Text(text) => with(
            AssistantContent::Text(Text::new(text.text.clone())),
            &text.item,
        ),
        Part::ToolCall(call) => {
            let id = call_id(&call.id, call.issued).map_err(|why| (".id".to_string(), why))?;
            let name = ToolName::new(call.name.clone())
                .map_err(|_| (".name".to_string(), "is empty".to_string()))?;
            let function = ToolFunction {
                name,
                arguments: call.arguments.clone(),
                invalid_arguments: call.invalid_arguments.clone(),
            };
            with(
                AssistantContent::ToolCall(ToolCall::new(id, function)),
                &call.item,
            )
        }
        Part::Opaque(opaque) if Wire::of_style(&opaque.provider).is_some() => {
            let data = (!opaque.data.is_null()).then(|| opaque.data.clone());
            match opaque.kind.as_str() {
                kind::SIGNED | kind::REDACTED | kind::UNSIGNED | kind::ENCRYPTED => {
                    let reasoning = Reasoning {
                        text: opaque.text.clone().unwrap_or_default(),
                        redacted: opaque.kind == kind::REDACTED,
                        native: None,
                    };
                    with(AssistantContent::Reasoning(reasoning), &data)
                }
                kind::PROVIDER_ITEM => AssistantContent::Opaque(Opaque {
                    item: opaque.data.clone(),
                    replay: opaque.replay.unwrap_or(false),
                }),
                _ => kept(),
            }
        }
        _ => kept(),
    })
}

fn call_id(id: &str, issued: bool) -> Result<RigCallId, String> {
    let tagged = if issued {
        json!({"local": id})
    } else {
        json!({"provider": id})
    };
    serde_json::from_value(tagged).map_err(|err| format!("{id:?} is not a call id: {err}"))
}

fn origin_in(origin: &format::Origin) -> Option<Origin> {
    let (Some(api), Some(vendor)) = (&origin.api, &origin.vendor) else {
        return None;
    };
    let mut rig = Origin::new(
        Api::from(api.clone()),
        vendor.clone(),
        origin.provenance.identifier.clone(),
    );
    rig.response_model = origin.response_model.clone();
    rig.response_id = origin.response_id.clone();
    rig.context = origin
        .context
        .as_ref()
        .and_then(|context| serde_json::from_value::<Fingerprint>(json!(context)).ok());
    Some(rig)
}

fn stop_in(stop: &format::Stop) -> StopReason {
    match stop {
        format::Stop::Stop => StopReason::Stop,
        format::Stop::Length => StopReason::Length,
        format::Stop::ToolUse => StopReason::ToolUse,
        format::Stop::Error(why) => StopReason::Error(why.clone()),
        format::Stop::Aborted(why) => StopReason::Aborted(why.clone()),
    }
}

#[cfg(test)]
#[path = "conversation_tests.rs"]
mod conversation_tests;
