use rig::completion::message::{
    CallId as RigCallId, LocalCallId, Reasoning, ToolCall, ToolFunction, ToolName,
};
use serde_json::json;

use super::*;

fn name() -> ToolName {
    ToolName::new("submit_python").expect("a name")
}

/// A reply holding every part a model's reply can, from an Anthropic model,
/// with the origin rig recorded and how it ended.
fn every_part() -> Message {
    let reasoning = |text: &str, redacted: bool, item| {
        AssistantContent::Reasoning(Reasoning {
            text: text.to_string(),
            redacted,
            native: None,
        })
        .with_native(item)
    };
    let mut origin = Origin::new("anthropic.messages", "anthropic", "claude-m");
    origin.response_model = Some("claude-m-20260101".into());
    origin.response_id = Some("msg_1".into());
    origin.context = Some(Fingerprint::of(&"the system prompt and tools"));
    let issued = ToolCall::new(
        RigCallId::Local(LocalCallId::new()),
        ToolFunction::new(name(), json!({"source": "2"})),
    );
    Message::Assistant(
        AssistantMessage::new(vec![
            reasoning(
                "plan",
                false,
                json!({"type": "thinking", "thinking": "plan", "signature": "sig"}),
            ),
            reasoning(
                "",
                true,
                json!({"type": "redacted_thinking", "data": "sealed"}),
            ),
            reasoning("mull", false, json!({"reasoning_content": "mull"})),
            reasoning(
                "summary",
                false,
                json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "c2ln"}),
            ),
            AssistantContent::text("hi").with_native(json!({"type": "text", "text": "hi"})),
            AssistantContent::tool_call("toolu_1", name(), json!({"source": "1"}))
                .with_native(json!({"type": "tool_use", "id": "toolu_1"})),
            AssistantContent::ToolCall(issued),
            AssistantContent::ToolCall(ToolCall::new(
                RigCallId::from_wire("toolu_3"),
                ToolFunction::parse(name(), "{\"source\": "),
            )),
            AssistantContent::Opaque(Opaque {
                item: json!({"type": "web_search_call", "id": "ws_1"}),
                replay: true,
            }),
        ])
        .with_origin(origin)
        .with_stop(StopReason::ToolUse),
    )
}

fn issuer() -> Issuer {
    Issuer {
        model: "opus".into(),
        provider: "claude".into(),
        wire: Wire::Messages,
        identifier: "claude-m".into(),
        call: Some(CallId::new(3)),
        session: None,
        imported: false,
    }
}

/// Out to OutRig's form and back in, a reply comes back as rig held it: each
/// provider's item, the reply's origin and how it ended included, which is
/// what lets its provider take it back as its own.
#[test]
fn every_part_of_a_reply_comes_back_as_rig_held_it() {
    let reply = every_part();
    let out = message_out(&reply, Some(&issuer()), Some("s1"));
    assert_eq!(message_in(&out).expect("rig holds it"), reply);

    let written = serde_json::to_value(&out).expect("encodes");
    let kinds: Vec<&str> = written["parts"]
        .as_array()
        .expect("parts")
        .iter()
        .map(|part| {
            part["kind"]
                .as_str()
                .unwrap_or(part["type"].as_str().unwrap_or(""))
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "signed-reasoning",
            "redacted-reasoning",
            "reasoning",
            "encrypted-reasoning",
            "text",
            "tool_call",
            "tool_call",
            "tool_call",
            "provider-item",
        ]
    );
    let provenance = json!({
        "identifier": "claude-m",
        "model": "opus",
        "provider_row": "claude",
        "call_id": 3,
        "session": "s1",
    });
    assert_eq!(written["parts"][0]["provider"], "messages");
    assert_eq!(written["parts"][0]["provenance"], provenance);
    assert_eq!(written["origin"]["provider"], "messages");
    assert_eq!(written["origin"]["api"], "anthropic.messages");
    assert_eq!(written["origin"]["response_id"], "msg_1");
    assert_eq!(written["stop"], "tool_use");
    assert_eq!(written["parts"][6]["issued"], true);
    assert_eq!(written["parts"][7]["invalid_arguments"], "{\"source\": ");
}

/// A prompt and the results of the calls it answers come back as rig held
/// them, text and JSON alike, an issued call's id and a failed call's flag
/// included.
#[test]
fn a_users_text_and_results_come_back_as_rig_held_them() {
    let issued = RigCallId::Local(LocalCallId::new());
    let message = Message::User {
        content: vec![
            UserContent::text("go"),
            UserContent::ToolResult(ToolResult {
                call: RigCallId::from_wire("toolu_1"),
                name: name(),
                content: vec![
                    ToolResultContent::text("1"),
                    ToolResultContent::json(json!({"n": 1})),
                ],
                is_error: true,
            }),
            UserContent::tool_result(issued, name(), vec![ToolResultContent::text("2")]),
        ],
    };
    let out = message_out(&message, None, None);
    assert_eq!(message_in(&out).expect("rig holds it"), message);
    let system = Message::System {
        content: "be brief".into(),
    };
    assert_eq!(
        message_in(&message_out(&system, None, None)).expect("rig holds it"),
        system
    );
}

/// An opaque part of a kind this OutRig does not know comes in as a
/// placeholder in its place, so what follows it keeps its place. No call is
/// sent it: `history_tests::what_this_outrig_does_not_know_is_kept_and_never_sent`.
#[test]
fn an_unknown_kind_comes_in_as_a_placeholder_no_call_is_sent() {
    let reply = every_part();
    let mut out = message_out(&reply, Some(&issuer()), None);
    let Part::Opaque(opaque) = &mut out.parts[0] else {
        panic!("signed reasoning is an opaque part");
    };
    opaque.kind = "quantum-reasoning".into();
    let Message::Assistant(back) = message_in(&out).expect("rig holds it") else {
        panic!("a reply");
    };
    let AssistantContent::Opaque(kept) = &back.content[0] else {
        panic!("a placeholder");
    };
    assert!(is_kept(kept));
    assert_eq!(back.content[1..], {
        let Message::Assistant(reply) = reply else {
            unreachable!()
        };
        reply.content[1..].to_vec()
    });
}

/// The model a reply an attached conversation brought names is the
/// conversation's, marked as brought.
#[test]
fn an_attached_reply_names_its_model_as_one_another_session_wrote() {
    let out = message_out(&every_part(), Some(&issuer()), Some("s1"));
    assert_eq!(
        issuer_in(&out),
        Some(Issuer {
            session: Some("s1".into()),
            imported: true,
            ..issuer()
        })
    );
}
