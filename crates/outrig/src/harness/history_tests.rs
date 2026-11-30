use serde_json::{Value, json};

use super::*;

/// A conversation of two turns of one round -- a call and its result, then a
/// closing reply -- with turn 0 promoted.
fn conversation() -> Value {
    json!({
        "format": "outrig.conversation",
        "version": 1,
        "turns": [
            {"id": 0, "round": 1, "incomplete": false, "messages": [
                {"role": "user", "parts": [{"type": "text", "text": "go"}]},
                {"role": "assistant", "parts": [
                    {"type": "tool_call", "id": "t1", "name": "submit_python",
                     "arguments": {"source": "1"}},
                ]},
                {"role": "user", "parts": [
                    {"type": "tool_result", "call": "t1", "name": "submit_python",
                     "content": [{"type": "text", "text": "1"}]},
                ]},
            ]},
            {"id": 1, "round": 1, "incomplete": false, "messages": [
                {"role": "assistant", "parts": [{"type": "text", "text": "done"}]},
            ]},
        ],
        "promoted": [0],
    })
}

fn read(value: Value) -> Result<Conversation, ImportError> {
    Conversation::from_json(value).and_then(|conversation| {
        conversation.check()?;
        Ok(conversation)
    })
}

/// A change to the conversation's JSON.
type Edit = Box<dyn FnOnce(&mut Value)>;

/// What the conversation is refused for once `edit` has changed it.
fn refused(edit: impl FnOnce(&mut Value)) -> ImportError {
    let mut value = conversation();
    edit(&mut value);
    read(value).expect_err("refused")
}

#[test]
fn a_conversation_reads_back_as_it_was_written() {
    let conversation = read(conversation()).expect("a conversation");
    assert_eq!(conversation.turns.len(), 2);
    assert_eq!(conversation.promoted, [0]);
    assert_eq!(
        serde_json::to_value(&conversation).expect("encodes")["turns"],
        self::conversation()["turns"]
    );
    // The continuation metadata is there whether or not the document said it,
    // with both its fields.
    let written = serde_json::to_value(&conversation).expect("encodes");
    assert_eq!(
        written["continuation"],
        json!({"model_requests": null, "selection": null})
    );
}

/// Within one version, a field this OutRig does not know is kept where it
/// was, at any depth, and written back unchanged.
#[test]
fn a_field_this_outrig_does_not_know_is_kept_where_it_was() {
    let mut value = conversation();
    value["future"] = json!({"a": 1});
    value["turns"][0]["future"] = json!(2);
    value["turns"][0]["messages"][1]["future"] = json!("m");
    value["turns"][0]["messages"][1]["parts"][0]["future"] = json!([3]);
    value["turns"][0]["messages"][2]["parts"][0]["content"][0]["future"] = json!(4);
    value["continuation"] = json!({
        "selection": {
            "alias": "a",
            "member": "b",
            "order": ["a", "b"],
            "policy": "sticky",
            "future": 5,
        },
        "future": true,
    });
    let conversation = read(value.clone()).expect("a conversation");
    let written = serde_json::to_value(&conversation).expect("encodes");
    for pointer in [
        "/future",
        "/turns/0/future",
        "/turns/0/messages/1/future",
        "/turns/0/messages/1/parts/0/future",
        "/turns/0/messages/2/parts/0/content/0/future",
        "/continuation/future",
        "/continuation/selection",
        "/continuation/selection/future",
    ] {
        assert_eq!(
            written.pointer(pointer),
            value.pointer(pointer),
            "{pointer}"
        );
    }
}

#[test]
fn another_format_or_version_is_refused_by_name_before_anything_else() {
    let error = refused(|value| value["version"] = json!(2));
    assert_eq!(error, ImportError::Version { found: 2 });
    assert!(error.to_string().contains("version 2"), "{error}");
    // Before a turn is read: a version 2 conversation may hold anything.
    let error = refused(|value| {
        value["version"] = json!(7);
        value["turns"] = json!("not even a list");
    });
    assert_eq!(error, ImportError::Version { found: 7 });
    let error = refused(|value| value["format"] = json!("rig.history"));
    assert_eq!(
        error,
        ImportError::Format {
            found: "rig.history".into()
        }
    );
}

/// What cannot be read, or held, is named by the turn and the field where it
/// is.
#[test]
fn a_turn_that_fails_is_refused_naming_the_turn_and_the_field() {
    let turn = |error: ImportError| match error {
        ImportError::Turn { turn, field, .. } => (turn, field),
        other => panic!("not a turn's: {other}"),
    };
    let cases: Vec<(Edit, (u64, &str))> = vec![
        (
            Box::new(|v| v["turns"][1]["messages"][0]["parts"][0] = json!({"type": "hologram"})),
            (1, "messages[0].parts[0]"),
        ),
        (Box::new(|v| v["turns"][1]["id"] = json!(5)), (1, "id")),
        (
            Box::new(|v| v["turns"][0]["round"] = json!(0)),
            (0, "round"),
        ),
        (
            // Turn 1 opens round 2 on the model's reply, with no opening.
            Box::new(|v| v["turns"][1]["round"] = json!(2)),
            (1, "messages[0].role"),
        ),
        (
            // A call answered by nothing.
            Box::new(|v| {
                v["turns"][0]["messages"]
                    .as_array_mut()
                    .expect("a list")
                    .pop();
            }),
            (0, "messages"),
        ),
        (
            Box::new(|v| v["turns"][0]["messages"][2]["parts"][0]["call"] = json!("t9")),
            (0, "messages[2].parts[0].call"),
        ),
        (
            Box::new(|v| {
                v["turns"][0]["messages"][0]["parts"][0] = json!({
                    "type": "opaque", "provider": "messages", "kind": "signed-reasoning",
                    "provenance": {"identifier": "m"},
                });
            }),
            (0, "messages[0].parts[0]"),
        ),
        (
            Box::new(|v| v["turns"][0]["messages"][1]["parts"][0]["name"] = json!("")),
            (0, "messages[1].parts[0].name"),
        ),
    ];
    for (n, (edit, expected)) in cases.into_iter().enumerate() {
        let (at, field) = turn(refused(edit));
        assert_eq!((at, field.as_str()), expected, "case {n}");
    }
    assert_eq!(
        refused(|v| v["promoted"] = json!([0, 4])),
        ImportError::Field {
            field: "promoted[1]".into(),
            why: "turn 4 is not in the conversation, which has 2".into(),
        }
    );
}
