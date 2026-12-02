//! Recovery selections with a real interpreter and a mock model, never a workspace scan.

use super::*;
use crate::harness::{Fact, Preparation, PreparationKind, PrepareOptions};
use crate::python::testing::py;

const SCRIPT_OK: &str = "continuation script completed";

fn checked_py(source: &str) -> String {
    py(&format!("{source}\nprint({SCRIPT_OK:?})"))
}

fn scripts_succeeded(session: &Session) -> Result<(), String> {
    use crate::harness::history::{Part, ResultContent};
    let history = session
        .export_history("primary")
        .map_err(|e| e.to_string())?;
    let mut count = 0;
    for part in history
        .turns
        .iter()
        .flat_map(|t| &t.messages)
        .flat_map(|m| &m.parts)
    {
        if let Part::ToolResult(result) = part {
            count += 1;
            if result.error
                || !result.content.iter().any(|part| {
                    matches!(part,
                ResultContent::Text { text, .. } if text.contains(SCRIPT_OK))
                })
            {
                return Err(format!("script did not complete: {result:?}"));
            }
        }
    }
    if count == 0 {
        return Err("no Python execution was recorded".into());
    }
    Ok(())
}

fn present(result: Fact<Preparation>) -> Preparation {
    match result {
        Fact::Present(result) => result,
        other => panic!("{other:?}"),
    }
}

async fn selected_session(
    script: Vec<CannedResponse>,
    workspace: &std::path::Path,
) -> (
    Session,
    tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
    Subscription,
) {
    let (addr, requests) = mock_http::start(script).await;
    let var = "OUTRIG_TEST_CONTINUATION_KEY";
    let cfg = config(addr, var, MODEL, "max-tokens = 4096");
    let (events, subscription) = watched(None).await;
    let session = host_session(&cfg, Some("coding"), None, events)
        .host_workspace(workspace)
        .secrets(keyed(var))
        .start_on_host()
        .await
        .expect("started");
    (session, requests, subscription)
}

#[tokio::test]
async fn designation_selects_only_explicit_files_and_copied_data_and_records_history() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("index.json");
    let dirty = workspace.path().join("dirty.txt");
    let source = format!(
        r#"
from pathlib import Path
Path({file:?}).write_text('{{"index": 42}}')
Path({dirty:?}).write_text('not selected')
ticket = {{"upload": "u-42"}}
runtime.continuation.designate(paths=[{file:?}], data={{"ticket": ticket}})
ticket['upload'] = 'changed'
read = runtime.continuation.designated()
assert len(read['paths']) == 1, read
assert read['paths'][0]['host_path'] == {file:?}, read
assert read['paths'][0]['agent'] == 'primary', read
assert read['data'][0]['value'] == {{"upload": "u-42"}}, read
read['data'].clear()
assert len(runtime.continuation.designated()['data']) == 1
"#
    );
    let (session, mut requests, mut events) = selected_session(
        vec![
            submit("select", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let options = PrepareOptions {
        kind: PreparationKind::Sleep,
        ..Default::default()
    };
    let result = present(within(session.prepare(options)).await);
    assert_eq!(result.designation.paths.len(), 1);
    assert_eq!(result.designation.paths[0].path, file);
    assert_eq!(result.designation.paths[0].host_path, file);
    assert_eq!(result.designation.paths[0].agent, "primary");
    assert_eq!(result.designation.data[0].value, json!({"upload": "u-42"}));
    assert_eq!(result.designation.data[0].agent, "primary");
    assert!(result.refusals.is_empty());
    let assessed = within(session.assess(crate::harness::AssessOptions::default())).await;
    assert_eq!(
        assessed.designation,
        Fact::Present(json!(session.designated()))
    );
    use crate::harness::history::{Part, Role};
    let history = session.export_history("primary").unwrap();
    let prompt = &history.turns[0].messages[0];
    assert_eq!(prompt.role, Role::User);
    assert!(prompt.parts.iter().any(|part| matches!(part,
        Part::Text(text) if text.text.contains("the interpreter will restart"))));
    assert!(history.turns.iter().flat_map(|turn| &turn.messages)
        .filter(|message| message.role == Role::Assistant)
        .flat_map(|message| &message.parts).any(|part| matches!(part,
            Part::ToolCall(call) if call.arguments["source"].as_str().is_some_and(|source|
                source.contains("runtime.continuation.designate") && source.contains("write_text")))));
    let sent = mock_http::drain(&mut requests);
    assert!(
        mock_http::system_text(&sent[0].body)
            .contains("`runtime.continuation` designates files and data for saves and sleeps")
    );
    let opening = text_of(&messages(&sent[0])[0]["content"]);
    assert!(
        opening.contains("so far you have designated nothing"),
        "{opening}"
    );
    let mut found = false;
    while let Ok(Received::Event(event)) = events.try_recv() {
        if let Payload::ContinuationDesignated {
            paths,
            data,
            refusals,
            ..
        } = &event.payload
        {
            found = true;
            assert_eq!(paths, &result.designation.paths);
            assert_eq!(data.len(), 1);
            assert_eq!(data[0].name, "ticket");
            assert_eq!(data[0].agent, "primary");
            assert!(refusals.is_empty());
        }
    }
    assert!(found, "no designation event");
    scripts_succeeded(&session).expect("all Python assertions passed");
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn designation_refusals_are_atomic_and_reported_by_the_round() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let external = outside.path().join("external");
    std::fs::write(&external, "outside").unwrap();
    let socket = workspace.path().join("socket");
    let source = format!(
        r#"
import socket
sock = socket.socket(socket.AF_UNIX)
sock.bind({socket:?})
for paths, data, reason in [
    ([{external:?}], {{'also_not_selected': 1}}, 'outside every mounted directory'),
    ([{socket:?}], {{}}, 'neither a regular file nor a directory'),
    ([], {{'set': {{1, 2}}}}, 'serializable subset'),
    ([], {{'live': object()}}, 'serializable subset'),
]:
    try:
        runtime.continuation.designate(paths=paths, data=data)
    except ValueError as error:
        assert reason in str(error), str(error)
    else:
        raise AssertionError('accepted unsupported state')
assert runtime.continuation.designated()['paths'] == []
assert runtime.continuation.designated()['data'] == []
sock.close()
"#
    );
    let (session, _requests, mut events) = selected_session(
        vec![submit("refuse", &checked_py(&source)), text_reply("none")],
        workspace.path(),
    )
    .await;
    let result = present(within(session.prepare(PrepareOptions::default())).await);
    assert_eq!(result.refusals.len(), 4, "{result:?}");
    assert!(result.refusals.iter().all(|r| r.agent == "primary"));
    assert!(result.designation.paths.is_empty());
    assert!(result.designation.data.is_empty());
    let mut found = false;
    while let Ok(Received::Event(event)) = events.try_recv() {
        if let Payload::ContinuationDesignated { refusals, .. } = &event.payload {
            found = true;
            assert_eq!(refusals.len(), 4);
        }
    }
    assert!(found);
    scripts_succeeded(&session).expect("all Python assertions passed");
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn designation_save_refreshes_by_default_and_sleep_never_reuses() {
    let workspace = tempfile::tempdir().unwrap();
    let (session, mut requests, _) = selected_session(
        vec![
            submit("empty", &checked_py("runtime.continuation.designate()")),
            text_reply("explicitly none"),
            text_reply("checked again"),
            text_reply("sleep prepared"),
        ],
        workspace.path(),
    )
    .await;
    let reuse = PrepareOptions {
        refresh: false,
        ..Default::default()
    };
    // Even with reuse requested, a selection has never been made: ask first.
    let first = present(within(session.prepare(reuse)).await);
    assert!(first.refreshed);
    assert!(first.designation.at.is_some());
    assert!(first.designation.paths.is_empty() && first.designation.data.is_empty());
    let second = present(within(session.prepare(reuse)).await);
    assert!(!second.refreshed);
    assert!(second.rounds.is_empty());
    assert_eq!(mock_http::drain(&mut requests).len(), 2);
    assert!(present(within(session.prepare(PrepareOptions::default())).await).refreshed);
    let mut sleep = reuse;
    sleep.kind = PreparationKind::Sleep;
    assert!(present(within(session.prepare(sleep)).await).refreshed);
    assert_eq!(mock_http::drain(&mut requests).len(), 2);
    scripts_succeeded(&session).expect("all Python assertions passed");
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn designation_data_updates_and_withdrawal_are_shared_and_schema_checked() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("selected");
    let source = format!(
        r#"
import dataclasses
from pathlib import Path
@dataclasses.dataclass
class Ticket:
    upload: str
runtime.continuation.designate(data={{'ticket': Ticket('u-42')}})
assert runtime.continuation.designated()['data'][0]['type'] == 'Ticket'
bad = Ticket(42)
try:
    runtime.continuation.designate(data={{'ticket': bad}})
except ValueError as error:
    assert 'not data its class declares' in str(error), str(error)
else:
    raise AssertionError('accepted invalid dataclass')
assert runtime.continuation.designated()['data'][0]['value'] == {{'upload': 'u-42'}}
runtime.continuation.designate(data={{'ticket': 'replacement'}})
Path({file:?}).write_text('selected')
alias = Path({file:?} + '.alias')
alias.symlink_to({file:?})
runtime.continuation.designate(paths=[str(alias)])
assert runtime.continuation.designated()['paths'][0]['host_path'] == {file:?}
Path({file:?}).unlink()
runtime.continuation.withdraw(paths=[str(alias)], data=['ticket'])
assert runtime.continuation.designated()['paths'] == []
assert runtime.continuation.designated()['data'] == []
"#
    );
    let (session, _requests, _events) = selected_session(
        vec![submit("update", &checked_py(&source)), text_reply("done")],
        workspace.path(),
    )
    .await;
    let result = present(within(session.prepare(PrepareOptions::default())).await);
    assert_eq!(result.refusals.len(), 1, "{result:?}");
    assert!(result.designation.at.is_some());
    assert!(result.designation.paths.is_empty() && result.designation.data.is_empty());
    scripts_succeeded(&session).expect("all Python assertions passed");
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[test]
fn designation_openings_distinguish_sleep_and_save_and_name_existing_state() {
    use crate::harness::continuation::{DesignatedDatum, Designation, opening};
    let selection = Designation {
        data: vec![DesignatedDatum {
            name: "ticket".into(),
            r#type: "str".into(),
            value: json!("u-42"),
            agent: "child-1".into(),
        }],
        ..Default::default()
    };
    let sleep = opening(PreparationKind::Sleep, &selection);
    let save = opening(PreparationKind::Save, &selection);
    assert!(sleep.contains("interpreter will restart"));
    assert!(sleep.contains("every variable you hold will be gone"));
    assert!(save.contains("interpreter runs on"));
    assert!(!save.contains("restart"));
    for text in [&sleep, &save] {
        for required in [
            "ticket",
            "runtime.continuation.designate",
            "not promised to survive",
            "nothing is inferred",
            "threads and subprocesses",
            "facilities",
            "channels",
            "application code",
        ] {
            assert!(text.contains(required), "missing {required}: {text}");
        }
    }
}

#[tokio::test]
async fn designation_a_text_only_none_is_recorded_and_can_be_reused() {
    let workspace = tempfile::tempdir().unwrap();
    let (session, mut requests, mut events) =
        selected_session(vec![text_reply("nothing to keep")], workspace.path()).await;
    let result = present(within(session.prepare(PrepareOptions::default())).await);
    assert!(result.designation.at.is_some());
    assert!(result.designation.paths.is_empty() && result.designation.data.is_empty());
    let reuse = PrepareOptions {
        refresh: false,
        ..Default::default()
    };
    assert!(!present(within(session.prepare(reuse)).await).refreshed);
    assert_eq!(mock_http::drain(&mut requests).len(), 1);
    let mut found = false;
    while let Ok(Received::Event(event)) = events.try_recv() {
        if let Payload::ContinuationDesignated { paths, data, .. } = &event.payload {
            assert!(paths.is_empty() && data.is_empty());
            found = true;
        }
    }
    assert!(found);
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn designation_timeout_is_not_completed_preparation_and_the_round_records_its_late_result() {
    use std::time::Duration;
    let workspace = tempfile::tempdir().unwrap();
    let (session, _requests, mut events) = selected_session(vec![
        submit("late", &checked_py("await asyncio.sleep(0.15)\nruntime.continuation.designate(data={'ticket': 'late'})")),
        text_reply("prepared late"),
    ], workspace.path()).await;
    let options = PrepareOptions {
        deadline: Duration::from_millis(5),
        ..Default::default()
    };
    assert!(matches!(
        within(session.prepare(options)).await,
        Fact::TimedOut
    ));
    within(async {
        loop {
            if let Some(datum) = session.designated().data.first() {
                assert_eq!(datum.value, json!("late"));
                if session.export_history("primary").is_ok() {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let mut found = false;
    within(async {
        while !found {
            if let Received::Event(event) = events.recv().await.unwrap() {
                found = matches!(event.payload, Payload::ContinuationDesignated { .. });
            }
        }
    })
    .await;
    scripts_succeeded(&session).expect("all Python assertions passed");
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn designation_transport_refuses_lossy_numbers_unicode_and_excessive_depth() {
    let workspace = tempfile::tempdir().unwrap();
    let source = r#"
import dataclasses
@dataclasses.dataclass
class Count:
    n: int
numbers = [-(2**63), 2**64 - 1, 2**53 + 1]
runtime.continuation.designate(data={'numbers': numbers})
read = runtime.continuation.designated()
assert read['data'][0]['value'] == numbers, read
assert all(type(n) is int for n in read['data'][0]['value']), read
nested = 1
for _ in range(200):
    nested = [nested]
for data, reason in [
    ({'too_big': 2**100 + 1}, 'exact range'),
    ({'too_small': -(2**63) - 1}, 'exact range'),
    ({'record': Count(2**100 + 1)}, 'exact range'),
    ({'deep': nested}, 'nesting depth'),
    ({'key': {chr(0xd800): 1}}, 'surrogate'),
    ({chr(0xd800): 1}, 'surrogate'),
    ({'value': chr(0xd800)}, 'surrogate'),
]:
    try:
        runtime.continuation.designate(data=data)
    except ValueError as error:
        assert reason in str(error), str(error)
    else:
        raise AssertionError('accepted unrepresentable state')
    assert runtime.continuation.designated() == read
"#;
    let (session, _requests, _events) = selected_session(
        vec![
            submit("invalid-json", &checked_py(source)),
            text_reply("reviewed"),
        ],
        workspace.path(),
    )
    .await;
    let result = present(within(session.prepare(PrepareOptions::default())).await);
    scripts_succeeded(&session).expect("all Python assertions passed");
    assert_eq!(result.refusals.len(), 7, "{result:?}");
    assert_eq!(result.refusals_omitted, 0);
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn designation_malformed_inner_json_is_answered_and_does_not_strand_preparation() {
    let workspace = tempfile::tempdir().unwrap();
    let source = r#"
nested = 1
for _ in range(200):
    nested = [nested]
# Bypass local validation to exercise the host's error-producing payload parser.
for value, reason in [(nested, 'recursion limit'), ({chr(0xd800): 1}, 'invalid continuation payload')]:
    try:
        runtime.continuation._ask('designate', paths=[], resolved={},
            data=[{'name': 'bad', 'type': 'object', 'value': value, 'agent': 'ignored'}])
    except ValueError as error:
        assert reason in str(error), str(error)
    else:
        raise AssertionError('host accepted malformed JSON')
runtime.continuation.designate(data={'ticket': 'still running'})
"#;
    let (session, _requests, _events) = selected_session(
        vec![
            submit("malformed-json", &checked_py(source)),
            text_reply("reviewed"),
            text_reply("again"),
        ],
        workspace.path(),
    )
    .await;
    let result = present(within(session.prepare(PrepareOptions::default())).await);
    scripts_succeeded(&session).expect("all Python assertions passed");
    assert_eq!(result.refusals.len(), 2);
    assert_eq!(result.designation.data[0].value, json!("still running"));
    let next = present(within(session.prepare(PrepareOptions::default())).await);
    assert!(matches!(next.rounds[0].text, Fact::Present(_)));
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn designation_symlink_parent_spellings_are_refused_without_selecting_the_wrong_file() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    let source = format!(
        r#"
from pathlib import Path
root = Path({root:?})
(root / 'actual/sub').mkdir(parents=True)
(root / 'link').symlink_to(root / 'actual/sub', target_is_directory=True)
(root / 'state').write_text('wrong')
(root / 'actual/state').write_text('right')
path = str(root / 'link/../state')
assert Path(path).read_text() == 'right'
try:
    runtime.continuation.designate(paths=[str(root / 'state'), path], data={{'also_not_selected': 1}})
except ValueError as error:
    assert 'normalization changes the symlink target' in str(error), str(error)
else:
    raise AssertionError('selected the wrong file')
assert runtime.continuation.designated()['paths'] == []
assert runtime.continuation.designated()['data'] == []
runtime.continuation.designate(paths=[str((root / 'link/../state').resolve())])
assert runtime.continuation.designated()['paths'][0]['host_path'] == str(root / 'actual/state')
"#
    );
    let (session, _requests, _events) = selected_session(
        vec![
            submit("symlink-parent", &checked_py(&source)),
            text_reply("reviewed"),
        ],
        workspace.path(),
    )
    .await;
    let result = present(within(session.prepare(PrepareOptions::default())).await);
    scripts_succeeded(&session).expect("all Python assertions passed");
    assert_eq!(result.refusals.len(), 1);
    assert_eq!(
        result.designation.paths[0].host_path,
        root.join("actual/state")
    );
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn designation_refusal_overflow_is_explicit_in_result_and_event() {
    let workspace = tempfile::tempdir().unwrap();
    let source = r#"
for _ in range(150):
    try:
        runtime.continuation.designate(data={'x' * 8000: object()})
    except ValueError as error:
        assert len(str(error).encode('utf-8')) <= 1024
        assert 'serializable subset' in str(error), str(error)
    else:
        raise AssertionError('accepted a live object')
"#;
    let (session, _requests, mut events) = selected_session(
        vec![
            submit("many-refusals", &checked_py(source)),
            text_reply("reviewed"),
        ],
        workspace.path(),
    )
    .await;
    let result = present(within(session.prepare(PrepareOptions::default())).await);
    scripts_succeeded(&session).expect("all Python assertions passed");
    assert_eq!(result.refusals.len(), 64);
    assert_eq!(result.refusals_omitted, 86);
    assert!(
        result
            .refusals
            .iter()
            .all(|entry| entry.reason.len() <= 1024)
    );
    let mut found = false;
    while let Ok(Received::Event(event)) = events.try_recv() {
        if let Payload::ContinuationDesignated {
            refusals,
            refusals_omitted,
            ..
        } = &event.payload
        {
            assert_eq!(refusals.len(), 64);
            assert_eq!(*refusals_omitted, 86);
            found = true;
        }
    }
    assert!(found);
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn designation_script_guard_rejects_a_mock_reply_after_python_assertion_failure() {
    let workspace = tempfile::tempdir().unwrap();
    let (session, _requests, _events) = selected_session(
        vec![
            submit(
                "assert-false",
                &checked_py("assert False, 'intentional test failure'"),
            ),
            text_reply("this must not hide the failed execution"),
        ],
        workspace.path(),
    )
    .await;
    present(within(session.prepare(PrepareOptions::default())).await);
    assert!(scripts_succeeded(&session).is_err());
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn stopped_primary_preparation_is_not_reviewed_or_reused() {
    for (var, settings, spend) in [
        (
            "OUTRIG_TEST_PREPARE_TOKEN_STOP_KEY",
            "token-budget = 1",
            true,
        ),
        (
            "OUTRIG_TEST_PREPARE_REQUEST_STOP_KEY",
            "model-request-limit = 1",
            true,
        ),
    ] {
        let script = if spend {
            vec![text_reply("one request spent")]
        } else {
            vec![]
        };
        let (mut session, mut requests) = agent_over(
            var,
            MODEL,
            &format!("max-tokens = 4096\n{settings}"),
            script,
        )
        .await;
        if spend {
            round(&mut session, "spend the only request").await;
            assert_eq!(mock_http::drain(&mut requests).len(), 1);
        }
        for refresh in [true, false] {
            let options = PrepareOptions {
                refresh,
                ..Default::default()
            };
            let prepared = present(within(session.prepare(options)).await);
            assert!(prepared.refreshed);
            assert!(prepared.designation.at.is_none());
            assert!(
                matches!(&prepared.rounds[0].text, Fact::Unavailable { why }
                if why.contains("preparation stopped")),
                "{prepared:?}"
            );
        }
        assert!(mock_http::drain(&mut requests).is_empty());
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }
}

#[tokio::test]
async fn proactive_designation_does_not_skip_the_first_save_review() {
    let workspace = tempfile::tempdir().unwrap();
    let (mut session, mut requests, _events) = selected_session(
        vec![
            submit(
                "proactive",
                &checked_py("runtime.continuation.designate(data={'ticket': 'proactive'})"),
            ),
            text_reply("selected before a save"),
            text_reply("first save reviewed"),
        ],
        workspace.path(),
    )
    .await;
    round(&mut session, "work normally").await;
    let selected = session.designated();
    assert!(selected.at.is_some());
    assert!(selected.reviewed_at.is_none());
    let reuse = PrepareOptions {
        refresh: false,
        ..Default::default()
    };
    let first = present(within(session.prepare(reuse)).await);
    assert!(first.refreshed);
    assert_eq!(
        first.rounds[0].text,
        Fact::Present("first save reviewed".into())
    );
    assert!(first.designation.reviewed_at.is_some());
    assert!(!present(within(session.prepare(reuse)).await).refreshed);
    assert_eq!(mock_http::drain(&mut requests).len(), 3);
    scripts_succeeded(&session).expect("proactive designation completed");
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn a_stopped_rounds_designation_does_not_qualify_for_reuse() {
    let (session, mut requests) = agent_over(
        "OUTRIG_TEST_PREPARE_MUTATED_STOP_KEY",
        MODEL,
        "max-tokens = 4096\ntool-call-max = 1",
        vec![
            submit(
                "draft",
                &checked_py("runtime.continuation.designate(data={'ticket': 'draft'})"),
            ),
            submit("past-cap", &py("raise AssertionError('must not run')")),
            text_reply("review completed after stop"),
        ],
    )
    .await;
    let stopped = present(within(session.prepare(PrepareOptions::default())).await);
    assert!(matches!(stopped.rounds[0].text, Fact::Unavailable { .. }));
    assert_eq!(stopped.designation.data[0].value, json!("draft"));
    assert!(stopped.designation.at.is_some());
    assert!(stopped.designation.reviewed_at.is_none());
    let reuse = PrepareOptions {
        refresh: false,
        ..Default::default()
    };
    let first_complete = present(within(session.prepare(reuse)).await);
    assert!(first_complete.refreshed);
    assert_eq!(
        first_complete.rounds[0].text,
        Fact::Present("review completed after stop".into())
    );
    assert!(first_complete.designation.reviewed_at.is_some());
    assert!(!present(within(session.prepare(reuse)).await).refreshed);
    assert_eq!(mock_http::drain(&mut requests).len(), 3);
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn large_selections_keep_save_and_sleep_preparation_within_a_small_model_window() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    let source = format!(
        r#"
from pathlib import Path
root = Path({root:?})
paths = []
for n in range(350):
    path = root / (str(n) + '-' + 'long-file-name-' * 8)
    path.write_text('selected')
    paths.append(str(path))
name = 'ticket-!"\\\n恢复𝄞' * 3000
runtime.continuation.designate(paths=paths, data={{name: 'selected'}})
read = runtime.continuation.designated()
assert len(read['paths']) == 350
assert read['data'][0]['name'] == name
"#
    );
    let inspect = "read = runtime.continuation.designated()\nassert len(read['paths']) == 350\nassert len(read['data'][0]['name']) > 30000";
    let (addr, mut requests) = mock_http::start(vec![
        submit("large", &checked_py(&source)),
        text_reply("proactive selection ready"),
        submit("save-readback", &checked_py(inspect)),
        text_reply("save reviewed"),
        submit("sleep-readback", &checked_py(inspect)),
        text_reply("sleep reviewed"),
    ])
    .await;
    let var = "OUTRIG_TEST_PREPARE_SMALL_WINDOW_KEY";
    let cfg = config_in(
        Style::Messages,
        addr,
        var,
        MODEL,
        "context-window = 7000",
        "max-tokens = 512",
    );
    let (events, _subscription) = watched(None).await;
    let mut session = host_session(&cfg, Some("coding"), None, events)
        .host_workspace(workspace.path())
        .secrets(keyed(var))
        .start_on_host()
        .await
        .unwrap();
    round(&mut session, "designate a large selection").await;
    for kind in [PreparationKind::Save, PreparationKind::Sleep] {
        let result = present(
            within(session.prepare(PrepareOptions {
                kind,
                refresh: false,
                ..Default::default()
            }))
            .await,
        );
        assert!(result.refreshed);
        assert!(
            matches!(result.rounds[0].text, Fact::Present(_)),
            "{result:?}"
        );
        assert_eq!(result.designation.paths.len(), 350);
        assert!(result.designation.reviewed_at.is_some());
    }
    scripts_succeeded(&session)
        .expect("complete selection remains accessible without printing it all");
    let sent = mock_http::drain(&mut requests);
    assert_eq!(sent.len(), 6);
    for index in [2, 4] {
        let round_messages = messages(&sent[index]);
        let opening = text_of(&round_messages.last().unwrap()["content"]);
        assert!(opening.len() <= 2048, "{} bytes", opening.len());
        assert!(opening.contains("350 paths and 1 data values"), "{opening}");
        assert!(opening.contains("entries omitted"), "{opening}");
        assert!(opening.contains("runtime.continuation.designated()"));
    }
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn a_failed_refresh_revokes_reuse_until_another_review_completes() {
    let (session, mut requests) = agent_over("OUTRIG_TEST_PREPARE_REVOKE_REUSE_KEY", MODEL,
        "max-tokens = 4096\ntool-call-max = 1", vec![
            text_reply("first completed review"),
            submit("changed-draft", &checked_py("runtime.continuation.designate(data={'ticket': 'changed during stopped review'})")),
            submit("over-cap", &py("raise AssertionError('must not run')")),
            text_reply("replacement review completed"),
        ]).await;
    let first = present(within(session.prepare(PrepareOptions::default())).await);
    assert!(first.designation.reviewed_at.is_some());
    let stopped = present(within(session.prepare(PrepareOptions::default())).await);
    assert!(matches!(stopped.rounds[0].text, Fact::Unavailable { .. }));
    assert!(stopped.designation.reviewed_at.is_none());
    let reuse = PrepareOptions {
        refresh: false,
        ..Default::default()
    };
    let completed = present(within(session.prepare(reuse)).await);
    assert!(completed.refreshed);
    assert_eq!(
        completed.rounds[0].text,
        Fact::Present("replacement review completed".into())
    );
    assert!(completed.designation.reviewed_at.is_some());
    assert!(!present(within(session.prepare(reuse)).await).refreshed);
    assert_eq!(mock_http::drain(&mut requests).len(), 4);
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn a_background_mutation_does_not_review_its_own_returned_snapshot() {
    background_change_during_preparation(false).await;
}

#[tokio::test]
async fn foreground_inspection_can_cover_a_background_mutation() {
    background_change_during_preparation(true).await;
}

async fn background_change_during_preparation(reread: bool) {
    let workspace = tempfile::tempdir().unwrap();
    let ack = if reread {
        "assert runtime.continuation.designated()['data'][0]['value'] == 'new'"
    } else {
        ""
    };
    let source = format!(
        r#"
assert runtime.continuation.designated()['data'][0]['value'] == 'old'
async def mutate_in_background():
    runtime.continuation.designate(data={{'ticket': 'new'}})
await asyncio.create_task(mutate_in_background())
{ack}
"#
    );
    let (mut session, mut requests, _events) = selected_session(
        vec![
            submit(
                "old",
                &checked_py("runtime.continuation.designate(data={'ticket': 'old'})"),
            ),
            text_reply("normal work"),
            submit("review-bg", &checked_py(&source)),
            text_reply("preparation ended"),
            text_reply("latest revision reviewed"),
        ],
        workspace.path(),
    )
    .await;
    round(&mut session, "work normally").await;
    let first = present(within(session.prepare(PrepareOptions::default())).await);
    scripts_succeeded(&session).expect("background regression assertions passed");
    assert!(matches!(first.rounds[0].text, Fact::Present(_)));
    assert_eq!(first.designation.revision, 2);
    assert_eq!(first.designation.reviewed_at.is_some(), reread);
    let next = present(
        within(session.prepare(PrepareOptions {
            refresh: false,
            ..Default::default()
        }))
        .await,
    );
    assert_eq!(next.refreshed, !reread);
    assert!(next.designation.reviewed_at.is_some());
    assert_eq!(
        mock_http::drain(&mut requests).len(),
        if reread { 4 } else { 5 }
    );
    within(session.shutdown(DEFAULT_DRAIN)).await;
}
