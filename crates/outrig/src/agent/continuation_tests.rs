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
    selected_session_policy(script, workspace, true).await
}

async fn uncontained_session(
    script: Vec<CannedResponse>,
    workspace: &std::path::Path,
) -> (
    Session,
    tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
    Subscription,
) {
    selected_session_policy(script, workspace, false).await
}

async fn selected_session_policy(
    script: Vec<CannedResponse>,
    workspace: &std::path::Path,
    no_children: bool,
) -> (
    Session,
    tokio::sync::mpsc::UnboundedReceiver<RecordedRequest>,
    Subscription,
) {
    let (addr, requests) = mock_http::start(script).await;
    let var = "OUTRIG_TEST_CONTINUATION_KEY";
    let cfg = config(addr, var, MODEL, "max-tokens = 4096");
    let (events, subscription) = watched(None).await;
    let mut builder = host_session(&cfg, Some("coding"), None, events)
        .host_workspace(workspace)
        .secrets(keyed(var));
    if no_children {
        builder = builder.host_no_children();
    }
    let session = builder.start_on_host().await.expect("started");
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

use crate::harness::cut::MemoryStorage;

#[tokio::test]
async fn save_captures_matching_history_and_only_selected_bytes_immutably() {
    use crate::harness::{CutStatus, SaveOptions, Storage};
    let workspace = tempfile::tempdir().unwrap();
    let selected = workspace.path().join("index.json");
    let dirty = workspace.path().join("dirty.txt");
    let source = format!(
        "from pathlib import Path\nPath({selected:?}).write_text('written')\nPath({dirty:?}).write_text('excluded')\nruntime.continuation.designate(paths=[{selected:?}], data={{'ticket': 'one'}})"
    );
    let (session, _requests, mut events) = selected_session(
        vec![
            submit("write", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let storage = std::sync::Arc::new(MemoryStorage::default());
    let session = session.with_storage(Some(storage.clone()));
    let result = within(session.save(SaveOptions::default())).await;
    assert_eq!(result.status, CutStatus::Staged, "{result:?}");
    let identity = result.identity.unwrap();
    let package = storage.read(&identity).await.unwrap().unwrap();
    assert_eq!(package.file(&selected), Some(b"written".as_slice()));
    assert!(package.file(&dirty).is_none());
    assert_eq!(package.manifest().files.len(), 1);
    assert_eq!(
        package.manifest().files[0].digest,
        blake3::hash(b"written").to_hex().to_string()
    );
    assert_eq!(package.manifest().designation.data[0].value, json!("one"));
    let history = &package.histories()["primary"];
    assert_eq!(history.sequence, Some(package.manifest().sequence));
    assert!(
        serde_json::to_string(history)
            .unwrap()
            .contains("write_text")
    );
    std::fs::write(&selected, "later bytes").unwrap();
    assert_eq!(package.file(&selected), Some(b"written".as_slice()));
    let encoded = serde_json::to_value(&package).unwrap();
    let decoded: crate::harness::Package = serde_json::from_value(encoded.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
    let mut states = Vec::new();
    let mut staged_event = false;
    while let Ok(Received::Event(event)) = events.try_recv() {
        if let Payload::ContinuationCutStaged {
            identity: event_id,
            data,
            ..
        } = &event.payload
        {
            assert_eq!(event_id, &identity);
            assert_eq!(data[0].name, "ticket");
            staged_event = true;
        }
        if let Payload::SessionState { state } = event.payload {
            states.push(state);
        }
    }
    assert!(staged_event);
    assert!(
        states.windows(3).any(|window| window
            == [
                crate::harness::event::SessionState::Pausing,
                crate::harness::event::SessionState::Paused,
                crate::harness::event::SessionState::Idle
            ]),
        "{states:?}"
    );
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn save_names_background_tasks_and_subprocesses_under_both_policies() {
    use crate::harness::{CutStatus, SaveOptions};
    let workspace = tempfile::tempdir().unwrap();
    let selected = workspace.path().join("selected");
    let source = format!(
        "import subprocess\nfrom pathlib import Path\nPath({selected:?}).write_text('stable')\nruntime.continuation.designate(paths=[{selected:?}])\nwriter = asyncio.create_task(asyncio.sleep(60), name='unproven-writer')\nprocess = subprocess.Popen(['sleep', '60'])"
    );
    let (session, _requests, _) = uncontained_session(
        vec![submit("writers", &checked_py(&source)), text_reply("ready")],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let mut options = SaveOptions {
        barrier: std::time::Duration::from_millis(10),
        ..Default::default()
    };
    let refused = within(session.save(options.clone())).await;
    assert_eq!(refused.status, CutStatus::Refused, "{refused:?}");
    assert!(
        refused
            .blockers
            .iter()
            .any(|why| why.contains("unproven-writer")),
        "{refused:?}"
    );
    assert!(
        refused
            .blockers
            .iter()
            .any(|why| why.contains("subprocess")),
        "{refused:?}"
    );
    options.preparation = None;
    options.allow_degraded = true;
    let degraded = within(session.save(options)).await;
    assert_eq!(degraded.status, CutStatus::Degraded, "{degraded:?}");
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn save_history_only_and_missing_storage_refusal() {
    use crate::harness::{CutStatus, SaveOptions};
    let workspace = tempfile::tempdir().unwrap();
    let (session, _requests, _) = selected_session(vec![], workspace.path()).await;
    let options = SaveOptions {
        preparation: None,
        ..Default::default()
    };
    let refused = within(session.save(options.clone())).await;
    assert_eq!(refused.status, CutStatus::Refused);
    assert!(refused.blockers[0].contains("storage"));
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let result = within(session.save(options)).await;
    assert_eq!(result.status, CutStatus::Staged, "{result:?}");
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[derive(Default)]
struct HeldStorage {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    memory: MemoryStorage,
}
impl crate::harness::Storage for HeldStorage {
    fn stage<'a>(
        &'a self,
        identity: &'a str,
        package: crate::harness::Package,
    ) -> crate::harness::StorageFuture<'a, ()> {
        Box::pin(async move {
            self.entered.notify_one();
            self.release.notified().await;
            self.memory.stage(identity, package).await
        })
    }
    fn read<'a>(
        &'a self,
        identity: &'a str,
    ) -> crate::harness::StorageFuture<'a, Option<crate::harness::Package>> {
        self.memory.read(identity)
    }
}

#[tokio::test]
async fn save_waits_for_the_running_round_admits_its_next_submission_and_reopens() {
    use crate::harness::{CutStatus, SaveOptions};
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("written");
    let write = format!(
        "from pathlib import Path\nPath({file:?}).write_text('next submission ran')\nruntime.continuation.designate(paths=[{file:?}])"
    );
    let (session, _requests, mut events) = selected_session(
        vec![
            submit("first", &checked_py("await asyncio.sleep(0.1)")),
            submit("second", &checked_py(&write)),
            text_reply("round ended"),
            text_reply("after release"),
        ],
        workspace.path(),
    )
    .await;
    let storage = std::sync::Arc::new(HeldStorage::default());
    let session = std::sync::Arc::new(session.with_storage(Some(storage.clone())));
    let primary = session.primary().consultation();
    let round = tokio::spawn(async move { primary.consult(true).await });
    loop {
        if let Some(Received::Event(event)) = within(events.recv()).await
            && matches!(event.payload, Payload::ExecSubmitted { .. })
        {
            break;
        }
    }
    let saved = {
        let session = session.clone();
        tokio::spawn(async move {
            let options = SaveOptions {
                preparation: None,
                ..Default::default()
            };
            session.save(options).await
        })
    };
    within(storage.entered.notified()).await;
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "next submission ran"
    );
    assert!(matches!(
        session.primary().consult(true).await,
        Err(AgentError::Paused)
    ));
    assert_eq!(within(round).await.unwrap().unwrap().reply, "round ended");
    storage.release.notify_one();
    let result = within(saved).await.unwrap();
    assert_eq!(result.status, CutStatus::Staged, "{result:?}");
    let next = within(session.primary().consult(true)).await.unwrap();
    assert_eq!(next.reply, "after release");
    let session =
        std::sync::Arc::try_unwrap(session).unwrap_or_else(|_| panic!("session still held"));
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn close_supersedes_a_held_cut_and_never_publishes_idle_after_closing() {
    use crate::harness::{CutStatus, SaveOptions};
    let workspace = tempfile::tempdir().unwrap();
    let (session, _requests, mut events) = selected_session(vec![], workspace.path()).await;
    let storage = std::sync::Arc::new(HeldStorage::default());
    let session = std::sync::Arc::new(session.with_storage(Some(storage.clone())));
    let saving = {
        let session = session.clone();
        tokio::spawn(async move {
            let options = SaveOptions {
                preparation: None,
                ..Default::default()
            };
            session.save(options).await
        })
    };
    within(storage.entered.notified()).await;
    session.close_admission();
    let outcome = within(saving).await.unwrap();
    assert_eq!(outcome.status, CutStatus::Failed, "{outcome:?}");
    assert!(outcome.blockers.iter().any(|why| why.contains("closed")));
    assert!(matches!(
        session.primary().consult(true).await,
        Err(AgentError::Closed(_))
    ));
    let mut closing = false;
    while let Ok(Received::Event(event)) = events.try_recv() {
        if let Payload::SessionState { state } = event.payload {
            if state == crate::harness::event::SessionState::Closing {
                closing = true;
            }
            if closing {
                assert_ne!(state, crate::harness::event::SessionState::Idle);
            }
        }
    }
    assert!(closing);
    let session =
        std::sync::Arc::try_unwrap(session).unwrap_or_else(|_| panic!("session still held"));
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn save_deadline_names_the_running_round_and_execution_and_releases() {
    use crate::harness::{CutStatus, SaveOptions};
    let workspace = tempfile::tempdir().unwrap();
    let (session, _requests, mut events) = selected_session(
        vec![
            submit("slow", &checked_py("await asyncio.sleep(0.2)")),
            text_reply("ended"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let primary = session.primary().consultation();
    let round = tokio::spawn(async move { primary.consult(true).await });
    loop {
        if let Some(Received::Event(event)) = within(events.recv()).await
            && matches!(event.payload, Payload::ExecSubmitted { .. })
        {
            break;
        }
    }
    let options = SaveOptions {
        preparation: None,
        deadline: std::time::Duration::from_millis(20),
        ..Default::default()
    };
    let refused = within(session.save(options)).await;
    assert_eq!(refused.status, CutStatus::Refused, "{refused:?}");
    assert!(
        refused
            .blockers
            .iter()
            .any(|why| why.contains("round primary")),
        "{refused:?}"
    );
    assert!(
        refused.blockers.iter().any(|why| why.contains("execid")),
        "{refused:?}"
    );
    within(round).await.unwrap().unwrap();
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn cancelled_save_reports_observed_preparation_effects_without_rollback() {
    use crate::harness::{CutStatus, SaveOptions};
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("prepared");
    let source = format!(
        "from pathlib import Path\nPath({file:?}).write_text('keep this effect')\nruntime.continuation.designate(paths=[{file:?}], data={{'prepared': True}})"
    );
    let (session, _requests, mut events) = selected_session(
        vec![
            submit("prepare-write", &checked_py(&source)),
            submit("still-preparing", &checked_py("await asyncio.sleep(0.2)")),
            text_reply("prepared eventually"),
        ],
        workspace.path(),
    )
    .await;
    let session = std::sync::Arc::new(
        session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default()))),
    );
    let options = SaveOptions::default();
    let cancel = options.cancellation.clone();
    let save = {
        let session = session.clone();
        tokio::spawn(async move { session.save(options).await })
    };
    let mut completed = false;
    loop {
        if let Some(Received::Event(event)) = within(events.recv()).await {
            if matches!(event.payload, Payload::ExecCompleted { .. }) {
                completed = true;
            }
            if completed && matches!(event.payload, Payload::ExecSubmitted { .. }) {
                break;
            }
        }
    }
    cancel.cancel();
    let outcome = within(save).await.unwrap();
    assert_eq!(outcome.status, CutStatus::Cancelled, "{outcome:?}");
    let effects = outcome.effects.unwrap();
    assert!(effects.incomplete);
    assert!(
        effects
            .write_attempts
            .iter()
            .any(|attempt| attempt.path == file.to_str().unwrap()),
        "{effects:?}"
    );
    assert_eq!(effects.designation.paths[0].host_path, file);
    assert!(
        effects.turns["primary"]
            .iter()
            .any(|turn| serde_json::to_string(turn).unwrap().contains("write_text"))
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep this effect");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let session =
        std::sync::Arc::try_unwrap(session).unwrap_or_else(|_| panic!("preparation still running"));
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn cancelled_sleep_reports_observed_preparation_effects_without_rollback() {
    use crate::harness::{CutStatus, SaveOptions, SleepOutcome};
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("prepared");
    let source = format!(
        "from pathlib import Path\nPath({file:?}).write_text('keep this effect')\nruntime.continuation.designate(paths=[{file:?}], data={{'prepared': True}})"
    );
    let (session, _requests, mut events) = selected_session(
        vec![
            submit("prepare-write", &checked_py(&source)),
            submit("still-preparing", &checked_py("await asyncio.sleep(0.2)")),
            text_reply("prepared eventually"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let options = SaveOptions::default();
    let cancel = options.cancellation.clone();
    let sleeping = tokio::spawn(async move { session.sleep(options).await });
    let mut completed = false;
    loop {
        if let Some(Received::Event(event)) = within(events.recv()).await {
            if matches!(event.payload, Payload::ExecCompleted { .. }) {
                completed = true;
            }
            if completed && matches!(event.payload, Payload::ExecSubmitted { .. }) {
                break;
            }
        }
    }
    cancel.cancel();
    let outcome = within(sleeping).await.unwrap();
    let SleepOutcome::NotStaged { session, cut } = outcome else {
        panic!("cancelled preparation must return its reopened session");
    };
    assert_eq!(cut.status, CutStatus::Cancelled, "{cut:?}");
    let effects = cut.effects.unwrap();
    assert!(effects.incomplete);
    assert!(
        effects
            .write_attempts
            .iter()
            .any(|attempt| attempt.path == file.to_str().unwrap()),
        "{effects:?}"
    );
    assert_eq!(effects.designation.paths[0].host_path, file);
    assert!(
        effects.turns["primary"]
            .iter()
            .any(|turn| serde_json::to_string(turn).unwrap().contains("write_text"))
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep this effect");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    within((*session).shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn save_barrier_names_a_path_changed_by_a_known_subprocess() {
    use crate::harness::{CutStatus, SaveOptions};
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("selected");
    let child = format!(
        "import time\nf = open({file:?}, 'ab', buffering=0)\nwhile True:\n f.write(b'x')\n time.sleep(0.005)\n"
    );
    let source = format!(
        "import sys, subprocess\nfrom pathlib import Path\nPath({file:?}).write_bytes(b'initial')\nruntime.continuation.designate(paths=[{file:?}])\nwriter_process = subprocess.Popen([sys.executable, '-c', {child:?}])\nawait asyncio.sleep(0.03)"
    );
    let (session, _requests, _) = uncontained_session(
        vec![
            submit("subprocess-writer", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let result = within(session.save(SaveOptions::default())).await;
    assert_eq!(result.status, CutStatus::Refused, "{result:?}");
    assert!(
        result
            .blockers
            .iter()
            .any(|why| why.contains("uncontrolled writer at") && why.contains("selected")),
        "{result:?}"
    );
    assert!(
        result.blockers.iter().any(|why| why.contains("subprocess")),
        "{result:?}"
    );
    let mut stop = session
        .interpreter()
        .submit("writer_process.terminate()\nwriter_process.wait()")
        .unwrap();
    within(stop.outcome()).await;
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn sleep_refuses_a_running_writer_without_staging_a_package() {
    use crate::harness::{CutStatus, SaveOptions, SleepOutcome};
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("selected");
    let child = format!(
        "import time\nf = open({file:?}, 'ab', buffering=0)\nwhile True:\n f.write(b'x')\n time.sleep(0.005)\n"
    );
    let source = format!(
        "import sys, subprocess\nfrom pathlib import Path\nPath({file:?}).write_bytes(b'initial')\nruntime.continuation.designate(paths=[{file:?}])\nwriter_process = subprocess.Popen([sys.executable, '-c', {child:?}])\nawait asyncio.sleep(0.03)"
    );
    let (session, _requests, _) = uncontained_session(
        vec![
            submit("subprocess-writer", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let result = within(session.sleep(SaveOptions::default())).await;
    let SleepOutcome::NotStaged {
        session,
        cut: result,
    } = result
    else {
        panic!("a running writer cannot stage a sleep package");
    };
    assert_eq!(result.status, CutStatus::Refused, "{result:?}");
    assert!(result.identity.is_none());
    assert!(
        result
            .blockers
            .iter()
            .any(|why| why.contains("uncontrolled writer at") && why.contains("selected")),
        "{result:?}"
    );
    assert!(
        result.blockers.iter().any(|why| why.contains("subprocess")),
        "{result:?}"
    );
    let mut stop = session
        .interpreter()
        .submit("writer_process.terminate()\nwriter_process.wait()")
        .unwrap();
    within(stop.outcome()).await;
    within((*session).shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn round_answers_paused_and_drives_new_work_after_release() {
    let workspace = tempfile::tempdir().unwrap();
    let (mut session, _requests, _) =
        selected_session(vec![text_reply("after release")], workspace.path()).await;
    let lifecycle = std::sync::Arc::clone(&session.primary().lifecycle);
    let pause = lifecycle.pause().unwrap();
    lifecycle.held();
    assert!(matches!(
        within(session.round()).await,
        Err(SessionError::Paused)
    ));
    drop(pause);
    session
        .user_channel()
        .unwrap()
        .send("new work")
        .await
        .unwrap();
    assert!(
        matches!(within(session.round()).await.unwrap(), RoundOutcome::Ended(end) if end.reply == "after release")
    );
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn an_exited_parent_does_not_hide_its_delayed_writer_descendant() {
    use crate::harness::{CutStatus, SaveOptions};
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("selected");
    let release = workspace.path().join("release-grandchild");
    let grandchild = format!(
        "from pathlib import Path\nimport time\nend = time.monotonic() + 10\nwhile not Path({release:?}).exists() and time.monotonic() < end:\n time.sleep(0.01)\nif Path({release:?}).exists(): Path({file:?}).write_text('late descendant write')\n"
    );
    let parent = format!(
        "import subprocess, sys\nsubprocess.Popen([sys.executable, '-c', {grandchild:?}], start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\n"
    );
    let source = format!(
        "import subprocess, sys\nfrom pathlib import Path\nPath({file:?}).write_text('initial')\nparent = subprocess.Popen([sys.executable, '-c', {parent:?}], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\nassert parent.wait() == 0\nruntime.continuation.designate(paths=[{file:?}])"
    );
    let (session, _requests, _) = uncontained_session(
        vec![
            submit("exited-parent", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let refused = within(session.save(SaveOptions {
        barrier: std::time::Duration::from_millis(10),
        ..Default::default()
    }))
    .await;
    assert_eq!(refused.status, CutStatus::Refused, "{refused:?}");
    assert!(
        refused
            .blockers
            .iter()
            .any(|writer| writer.contains("descendant absence unproven")),
        "{refused:?}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "initial");
    let degraded = within(session.save(SaveOptions {
        preparation: None,
        allow_degraded: true,
        barrier: std::time::Duration::from_millis(10),
        ..Default::default()
    }))
    .await;
    assert_eq!(degraded.status, CutStatus::Degraded, "{degraded:?}");
    std::fs::write(&release, "go").unwrap();
    within(async {
        while std::fs::read_to_string(&file).unwrap() != "late descendant write" {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn direct_fork_and_posix_spawn_remain_unproven_until_descendant_absence_is_established() {
    use crate::harness::{CutStatus, SaveOptions};
    for kind in ["fork", "posix_spawn", "multiprocessing"] {
        let workspace = tempfile::tempdir().unwrap();
        let file = workspace.path().join("selected");
        let release = workspace.path().join("release");
        let child = format!(
            "from pathlib import Path\nimport time\nend = time.monotonic() + 10\nwhile not Path({release:?}).exists() and time.monotonic() < end:\n time.sleep(0.01)\nif Path({release:?}).exists(): Path({file:?}).write_text('late write')"
        );
        let launch = if kind == "fork" {
            format!("child_pid = os.fork()\nif child_pid == 0:\n exec({child:?})\n os._exit(0)")
        } else if kind == "posix_spawn" {
            format!(
                "child_pid = os.posix_spawn(sys.executable, [sys.executable, '-c', {child:?}], os.environ)"
            )
        } else {
            let module = workspace.path().join("delayed_writer.py");
            std::fs::write(
                &module,
                format!(
                    "def run():\n{}\n",
                    child
                        .lines()
                        .map(|line| format!("    {line}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
            )
            .unwrap();
            format!(
                "import multiprocessing\nsys.path.insert(0, {:?})\nimport delayed_writer\nprocess = multiprocessing.get_context('spawn').Process(target=delayed_writer.run)\nprocess.start()\nchild_pid = process.pid",
                workspace.path()
            )
        };
        let source = format!(
            "import os, sys\nfrom pathlib import Path\nPath({file:?}).write_text('initial')\n{launch}\nruntime.continuation.designate(paths=[{file:?}])"
        );
        let (session, _requests, _) = uncontained_session(
            vec![
                submit("direct-child", &checked_py(&source)),
                text_reply("prepared"),
            ],
            workspace.path(),
        )
        .await;
        let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
        let outcome = within(session.save(SaveOptions {
            barrier: std::time::Duration::from_millis(10),
            ..Default::default()
        }))
        .await;
        assert_eq!(outcome.status, CutStatus::Refused, "{kind}: {outcome:?}");
        assert!(
            outcome
                .blockers
                .iter()
                .any(|writer| writer.contains(kind)
                    && writer.contains("descendant absence unproven")),
            "{outcome:?}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "initial");
        std::fs::write(&release, "go").unwrap();
        let reap = if kind == "multiprocessing" {
            "process.join()"
        } else {
            "os.waitpid(child_pid, 0)"
        };
        let mut reaped = session.interpreter().submit(reap).unwrap();
        assert!(matches!(
            within(reaped.outcome()).await,
            crate::python::host::Outcome::Ok(_)
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "late write");
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }
}

#[tokio::test]
async fn process_ancestry_does_not_retain_discarded_popen_handles_or_pipes() {
    let workspace = tempfile::tempdir().unwrap();
    let source = r#"
import gc, os, subprocess, sys, time, weakref
child = subprocess.Popen([sys.executable, '-c', 'pass'], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
pid = child.pid
fds = (child.stdout.fileno(), child.stderr.fileno())
end = time.monotonic() + 5
while os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is None:
    assert time.monotonic() < end
    await asyncio.sleep(0.005)
reference = weakref.ref(child)
del child
gc.collect()
assert reference() is None, 'ancestry retained the completed Popen object'
try:
    os.waitpid(pid, os.WNOHANG)
except ChildProcessError:
    pass
else:
    raise AssertionError('discarded exited child was not reaped')
for fd in fds:
    try: os.fstat(fd)
    except OSError: pass
    else: raise AssertionError('discarded Popen pipe remained open')
"#;
    let (session, _requests, _) = uncontained_session(
        vec![
            submit("discarded-process", &checked_py(source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    present(within(session.prepare(PrepareOptions::default())).await);
    scripts_succeeded(&session).unwrap();
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn agent_patched_open_cannot_falsify_the_trusted_mount_view() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("selected");
    let source = format!(
        r#"
import builtins, io
from pathlib import Path
Path({file:?}).write_text('visible')
runtime.continuation.designate(paths=[{file:?}])
original_open = builtins.open
def patched_open(path, *args, **kwargs):
    if str(path) == '/proc/self/mountinfo': return io.StringIO('')
    return original_open(path, *args, **kwargs)
builtins.open = patched_open
"#
    );
    let (session, _requests, _) = selected_session(
        vec![
            submit("patch-open", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let store = std::sync::Arc::new(MemoryStorage::default());
    let session = session.with_storage(Some(store.clone()));
    let outcome = within(session.save(crate::harness::SaveOptions::default())).await;
    assert_eq!(
        outcome.status,
        crate::harness::CutStatus::Staged,
        "{outcome:?}"
    );
    let process = session.interpreter().process_view().unwrap();
    let view = crate::python::process_view::VerifiedView::read(process.process.clone()).unwrap();
    assert!(view.mounts.contains(&std::path::PathBuf::from("/proc")));
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn raw_native_thread_is_uncontrolled_even_when_it_waits_through_the_barrier() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("selected");
    let release = workspace.path().join("release");
    let source = format!(
        r#"
import _thread, time
from pathlib import Path
Path({file:?}).write_text('initial')
def writer():
    end = time.monotonic() + 10
    while not Path({release:?}).exists() and time.monotonic() < end: time.sleep(0.005)
    if Path({release:?}).exists(): Path({file:?}).write_text('late')
_thread.start_new_thread(writer, ())
runtime.continuation.designate(paths=[{file:?}])
"#
    );
    let (session, _requests, _) = selected_session(
        vec![
            submit("native-thread", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let outcome = within(session.save(crate::harness::SaveOptions {
        barrier: std::time::Duration::from_millis(10),
        ..Default::default()
    }))
    .await;
    assert_eq!(
        outcome.status,
        crate::harness::CutStatus::Refused,
        "{outcome:?}"
    );
    assert!(
        outcome
            .blockers
            .iter()
            .any(|why| why.contains("native thread")),
        "{outcome:?}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "initial");
    std::fs::write(&release, "go").unwrap();
    within(async {
        while std::fs::read_to_string(&file).unwrap() != "late" {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await;
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn python_313_spawnv_passfds_cannot_evade_process_ancestry() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("selected");
    let release = workspace.path().join("release");
    let child = format!(
        "import time\nfrom pathlib import Path\nend = time.monotonic() + 10\nwhile not Path({release:?}).exists() and time.monotonic() < end: time.sleep(0.005)\nif Path({release:?}).exists(): Path({file:?}).write_text('late')"
    );
    let source = format!(
        "import os, sys, subprocess, _posixsubprocess, multiprocessing.util\nfrom pathlib import Path\nPath({file:?}).write_text('initial')\nassert _posixsubprocess.fork_exec is subprocess._fork_exec\nchild_pid = multiprocessing.util.spawnv_passfds(os.fsencode(sys.executable), [os.fsencode(sys.executable), b'-c', os.fsencode({child:?})], [])\nruntime.continuation.designate(paths=[{file:?}])"
    );
    let (session, _requests, _) = uncontained_session(
        vec![
            submit("fork-exec", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let outcome = within(session.save(crate::harness::SaveOptions {
        barrier: std::time::Duration::from_millis(10),
        ..Default::default()
    }))
    .await;
    scripts_succeeded(&session).unwrap();
    assert_eq!(
        outcome.status,
        crate::harness::CutStatus::Refused,
        "{outcome:?}"
    );
    assert!(
        outcome.blockers.iter().any(|why| why.contains("fork_exec")),
        "{outcome:?}"
    );
    std::fs::write(&release, "go").unwrap();
    let mut wait = session
        .interpreter()
        .submit("os.waitpid(child_pid, 0)")
        .unwrap();
    within(wait.outcome()).await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "late");
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn held_task_inventory_does_not_trust_a_patched_public_all_tasks() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("selected");
    let source = format!(
        r#"
from pathlib import Path
Path({file:?}).write_text('initial')
original_tasks = asyncio.all_tasks
async def delayed():
    await asyncio.sleep(0.25)
    Path({file:?}).write_text('late')
    asyncio.all_tasks = original_tasks
hidden = asyncio.create_task(delayed(), name='hidden-writer')
asyncio.all_tasks = lambda *args, **kwargs: set()
runtime.continuation.designate(paths=[{file:?}])
"#
    );
    let (session, _requests, _) = selected_session(
        vec![
            submit("hidden-loop", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let outcome = within(session.save(crate::harness::SaveOptions {
        barrier: std::time::Duration::from_millis(10),
        ..Default::default()
    }))
    .await;
    assert_eq!(
        outcome.status,
        crate::harness::CutStatus::Refused,
        "{outcome:?}"
    );
    assert!(
        outcome
            .blockers
            .iter()
            .any(|why| why.contains("hidden-writer")),
        "{outcome:?}"
    );
    within(async {
        while std::fs::read_to_string(&file).unwrap() != "late" {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await;
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn cancellation_with_no_new_turns_does_not_return_a_pre_save_boundary_turn() {
    let workspace = tempfile::tempdir().unwrap();
    let (mut session, _requests, _) =
        selected_session(vec![text_reply("prior history")], workspace.path()).await;
    session
        .user_channel()
        .unwrap()
        .send("populate")
        .await
        .unwrap();
    within(session.round()).await.unwrap();
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let options = crate::harness::SaveOptions::default();
    options.cancellation.cancel();
    let outcome = within(session.save(options)).await;
    assert_eq!(outcome.status, crate::harness::CutStatus::Cancelled);
    let effects = outcome.effects.unwrap();
    assert!(effects.turns["primary"].is_empty());
    assert_eq!(effects.turns_omitted["primary"], Some(0));
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn restored_native_fork_exec_cannot_authorize_a_clean_uncontained_cut() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("selected");
    let release = workspace.path().join("release");
    let child = format!(
        "import time\nfrom pathlib import Path\nend = time.monotonic() + 10\nwhile not Path({release:?}).exists() and time.monotonic() < end: time.sleep(0.005)\nif Path({release:?}).exists(): Path({file:?}).write_text('late')"
    );
    let source = format!(
        "import os, sys, subprocess, _posixsubprocess, multiprocessing.util\nfrom pathlib import Path\nPath({file:?}).write_text('initial')\nnative = _posixsubprocess.fork_exec.__globals__['_native_fork_exec']\n_posixsubprocess.fork_exec = native\nsubprocess._fork_exec = native\nchild_pid = multiprocessing.util.spawnv_passfds(os.fsencode(sys.executable), [os.fsencode(sys.executable), b'-c', os.fsencode({child:?})], [])\nruntime.continuation.designate(paths=[{file:?}])"
    );
    let (session, _requests, _) = uncontained_session(
        vec![
            submit("native-bypass", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let outcome = within(session.save(crate::harness::SaveOptions {
        barrier: std::time::Duration::from_millis(10),
        ..Default::default()
    }))
    .await;
    scripts_succeeded(&session).unwrap();
    assert_eq!(
        outcome.status,
        crate::harness::CutStatus::Refused,
        "{outcome:?}"
    );
    assert!(
        outcome
            .blockers
            .iter()
            .any(|why| why.contains("descendant absence cannot be proven")),
        "{outcome:?}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "initial");
    std::fs::write(&release, "go").unwrap();
    let mut wait = session
        .interpreter()
        .submit("os.waitpid(child_pid, 0)")
        .unwrap();
    within(wait.outcome()).await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "late");
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn kernel_containment_denies_the_saved_native_call_without_trusting_python_records() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("selected");
    let source = format!(
        r#"
import os, sys, subprocess, _posixsubprocess, multiprocessing.util
from pathlib import Path
Path({file:?}).write_text('initial')
native = _posixsubprocess.fork_exec.__globals__['_native_fork_exec']
_posixsubprocess.fork_exec = native
subprocess._fork_exec = native
# It emits no 3.13 audit event and bypasses all wrappers, but kernel policy still denies it.
pid = multiprocessing.util.spawnv_passfds(os.fsencode(sys.executable), [os.fsencode(sys.executable), b'-c', b'pass'], [])
_, status = os.waitpid(pid, 0)
assert False, ('native process creation was allowed', status)
"#
    );
    // spawnv_passfds propagates EPERM from the inherited seccomp filter.
    let guarded = format!(
        "try:\n{}\nexcept PermissionError:\n pass\nruntime.continuation.designate(paths=[{file:?}])",
        source
            .lines()
            .map(|line| format!("    {line}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let (session, _requests, _) = selected_session(
        vec![
            submit("kernel-denial", &checked_py(&guarded)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let outcome = within(session.save(crate::harness::SaveOptions::default())).await;
    scripts_succeeded(&session).unwrap();
    assert_eq!(
        outcome.status,
        crate::harness::CutStatus::Staged,
        "{outcome:?}"
    );
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn the_loop_inventory_parks_before_a_timer_can_start_native_work() {
    let workspace = tempfile::tempdir().unwrap();
    let state = workspace.path().join("state");
    let trigger = workspace.path().join("trigger");
    let started = workspace.path().join("started");
    let release = workspace.path().join("release");
    let source = format!(
        r#"
import _thread, time
from pathlib import Path
Path({state:?}).write_text('initial')
def worker():
    Path({started:?}).touch()
    end = time.monotonic() + 10
    while not Path({release:?}).exists() and time.monotonic() < end: time.sleep(0.005)
    if Path({release:?}).exists(): Path({state:?}).write_text('late')
def poll():
    if Path({trigger:?}).exists(): _thread.start_new_thread(worker, ())
    else: asyncio.get_running_loop().call_later(0.005, poll)
asyncio.get_running_loop().call_later(0.005, poll)
runtime.continuation.designate(paths=[{state:?}])
"#
    );
    let (session, _requests, _) = selected_session(
        vec![
            submit("late-native", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let hook = crate::harness::cut::BeforeExecution(std::sync::Arc::new(move || {
        std::fs::write(&trigger, "go").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(40));
        assert!(
            !started.exists(),
            "the loop ran a timer after its inventory acknowledged the hold"
        );
    }));
    let outcome = within(session.save(crate::harness::SaveOptions {
        before_execution: Some(hook),
        ..Default::default()
    }))
    .await;
    scripts_succeeded(&session).unwrap();
    assert_eq!(
        outcome.status,
        crate::harness::CutStatus::Staged,
        "{outcome:?}"
    );
    assert_eq!(std::fs::read_to_string(&state).unwrap(), "initial");
    std::fs::write(&release, "go").unwrap();
    within(async {
        while std::fs::read_to_string(&state).unwrap() != "late" {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await;
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn a_timer_cannot_create_an_asyncio_writer_between_inventory_and_host_stop() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("state");
    let trigger = workspace.path().join("trigger");
    let created = workspace.path().join("created");
    let release = workspace.path().join("release");
    let source = format!(
        r#"
from pathlib import Path
Path({file:?}).write_text('initial')
async def writer():
    while not Path({release:?}).exists(): await asyncio.sleep(0.005)
    Path({file:?}).write_text('late')
def poll():
    if Path({trigger:?}).exists():
        asyncio.create_task(writer(), name='between-scan-and-stop')
        Path({created:?}).touch()
    else: asyncio.get_running_loop().call_later(0.005, poll)
asyncio.get_running_loop().call_later(0.005, poll)
runtime.continuation.designate(paths=[{file:?}])
"#
    );
    let (session, _requests, _) = selected_session(
        vec![
            submit("late-asyncio", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let before = crate::harness::cut::BeforeExecution(std::sync::Arc::new(move || {
        std::fs::write(&trigger, "go").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !created.exists(),
            "a timer ran between inventory and the host stop"
        );
    }));
    let outcome = within(session.save(crate::harness::SaveOptions {
        before_execution: Some(before),
        ..Default::default()
    }))
    .await;
    scripts_succeeded(&session).unwrap();
    assert_eq!(
        outcome.status,
        crate::harness::CutStatus::Staged,
        "{outcome:?}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "initial");
    std::fs::write(&release, "go").unwrap();
    within(async {
        while std::fs::read_to_string(&file).unwrap() != "late" {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await;
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn kernel_denied_popen_does_not_poison_later_clean_file_cuts() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("state");
    let source = format!(
        r#"
import subprocess, sys
from pathlib import Path
for _ in range(3):
    try: subprocess.Popen([sys.executable, '-c', 'pass'])
    except PermissionError: pass
    else: raise AssertionError('the kernel process policy was not installed')
Path({file:?}).write_text('initial')
runtime.continuation.designate(paths=[{file:?}])
"#
    );
    let (session, _requests, _) = selected_session(
        vec![
            submit("denied-popen", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let outcome = within(session.save(crate::harness::SaveOptions::default())).await;
    scripts_succeeded(&session).unwrap();
    assert_eq!(
        outcome.status,
        crate::harness::CutStatus::Staged,
        "{outcome:?}"
    );
    assert!(
        within(session.interpreter().writers())
            .await
            .unwrap()
            .writers
            .is_empty()
    );
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn popen_argument_validation_failures_do_not_become_file_cut_writers() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("selected");
    let source = format!(
        r#"
import subprocess, sys
from pathlib import Path
for attempt in (lambda: subprocess.Popen(), lambda: subprocess.Popen([sys.executable, '-c', 'pass'], bufsize='invalid')):
    try: attempt()
    except TypeError: pass
    else: raise AssertionError('invalid Popen arguments were accepted')
Path({file:?}).write_text('selected')
runtime.continuation.designate(paths=[{file:?}])
"#
    );
    let (session, _requests, _) = selected_session(
        vec![
            submit("invalid-popen", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let outcome = within(session.save(crate::harness::SaveOptions::default())).await;
    scripts_succeeded(&session).unwrap();
    assert_eq!(
        outcome.status,
        crate::harness::CutStatus::Staged,
        "{outcome:?}"
    );
    assert!(
        within(session.interpreter().writers())
            .await
            .unwrap()
            .writers
            .is_empty()
    );
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn failed_native_spawn_exec_is_not_ancestry_but_success_and_partial_popen_are() {
    let workspace = tempfile::tempdir().unwrap();
    // An unconfined native path is needed to exercise ENOENT rather than kernel EPERM.
    let source = format!(
        r#"
import os, sys, subprocess, __main__
missing = {missing:?}
for spawn in (os.posix_spawn, os.posix_spawnp):
    try: spawn(missing, [missing], os.environ)
    except FileNotFoundError: pass
    else: raise AssertionError('missing executable was launched')
assert not __main__._writer_inventory(), __main__._writer_inventory()
# A successful native creation remains observed after its direct child is reaped.
pid = os.posix_spawn(sys.executable, [sys.executable, '-c', 'pass'], os.environ)
os.waitpid(pid, 0)
assert any('posix_spawn' in item for item in __main__._writer_inventory())
# A real fork followed by exec failure returned a PID first and remains uncertain.
try: subprocess.Popen([missing])
except FileNotFoundError: pass
else: raise AssertionError('missing executable was launched')
assert any('fork_exec' in item for item in __main__._writer_inventory())
"#,
        missing = workspace.path().join("not-an-executable")
    );
    let (session, _requests, _) = uncontained_session(
        vec![
            submit("spawn-outcomes", &checked_py(&source)),
            text_reply("done"),
        ],
        workspace.path(),
    )
    .await;
    present(within(session.prepare(crate::harness::PrepareOptions::default())).await);
    scripts_succeeded(&session).unwrap();
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn malformed_native_calls_and_denied_forks_do_not_poison_clean_file_saves() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("selected");
    let source = format!(
        r#"
import os, _posixsubprocess
from pathlib import Path
for attempt in (lambda: os.posix_spawn(), lambda: os.posix_spawnp(), lambda: _posixsubprocess.fork_exec(),
                lambda: os.posix_spawn('/no-such-file', ['/no-such-file'], {{}}, file_actions=[(999,)])):
    try: attempt()
    except (TypeError, ValueError): pass
    else: raise AssertionError('malformed native call was accepted')
for _ in range(3):
    try: os.fork()
    except PermissionError: pass
    else: raise AssertionError('fork was not denied')
Path({file:?}).write_text('selected')
runtime.continuation.designate(paths=[{file:?}])
"#
    );
    let (session, _requests, _) = selected_session(
        vec![
            submit("invalid-native", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let outcome = within(session.save(crate::harness::SaveOptions::default())).await;
    scripts_succeeded(&session).unwrap();
    assert_eq!(
        outcome.status,
        crate::harness::CutStatus::Staged,
        "{outcome:?}"
    );
    assert!(
        within(session.interpreter().writers())
            .await
            .unwrap()
            .writers
            .is_empty()
    );
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn rejected_multiprocessing_start_preserves_only_real_creation_ancestry() {
    let workspace = tempfile::tempdir().unwrap();
    let source = r#"
import multiprocessing, __main__
p = multiprocessing.Process(target=lambda: None)
p.close()
try: p.start()
except ValueError: pass
else: raise AssertionError('closed process started')
assert not __main__._writer_inventory(), __main__._writer_inventory()
p = multiprocessing.get_context('fork').Process(target=lambda: None)
p.start()
p.join()
before = list(__main__._writer_inventory())
assert before, 'actual launch was not recorded'
try: p.start()
except AssertionError: pass
else: raise AssertionError('repeat start was accepted')
assert __main__._writer_inventory() == before, (__main__._writer_inventory(), before)
"#;
    let (session, _requests, _) = uncontained_session(
        vec![
            submit("start-validation", &checked_py(source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    present(within(session.prepare(crate::harness::PrepareOptions::default())).await);
    scripts_succeeded(&session).unwrap();
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn audit_rejected_fork_is_not_a_writer_and_allows_a_clean_file_save() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("selected");
    let source = format!(
        r#"
import os, sys, __main__
from pathlib import Path
class AuditDenied(RuntimeError): pass
def reject(event, args):
    if event == 'os.fork': raise AuditDenied('no child was created')
sys.addaudithook(reject)
for _ in range(3):
    try: os.fork()
    except AuditDenied: pass
    else: raise AssertionError('the rejecting hook was not called')
assert not __main__._writer_inventory(), __main__._writer_inventory()
Path({file:?}).write_text('selected')
runtime.continuation.designate(paths=[{file:?}])
"#
    );
    let (session, _requests, _) = selected_session(
        vec![
            submit("audit-rejected", &checked_py(&source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
    let outcome = within(session.save(crate::harness::SaveOptions::default())).await;
    scripts_succeeded(&session).unwrap();
    assert_eq!(
        outcome.status,
        crate::harness::CutStatus::Staged,
        "{outcome:?}"
    );
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn audit_rejection_does_not_erase_a_nested_successful_native_launch() {
    let workspace = tempfile::tempdir().unwrap();
    let source = r#"
import os, sys, __main__
children = []
def reject_after_nested_launch(event, args):
    if event == 'os.fork':
        children.append(os.posix_spawn(sys.executable, [sys.executable, '-c', 'pass'], os.environ))
        raise RuntimeError('the outer fork was rejected')
sys.addaudithook(reject_after_nested_launch)
try: os.fork()
except RuntimeError: pass
else: raise AssertionError('outer audit did not reject')
assert len(children) == 1
os.waitpid(children[0], 0)
writers = __main__._writer_inventory()
assert any('posix_spawn' in writer for writer in writers), writers
assert not any(', fork)' in writer for writer in writers), writers
"#;
    let (session, _requests, _) = uncontained_session(
        vec![
            submit("nested-audit", &checked_py(source)),
            text_reply("prepared"),
        ],
        workspace.path(),
    )
    .await;
    present(within(session.prepare(crate::harness::PrepareOptions::default())).await);
    scripts_succeeded(&session).unwrap();
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn rebound_asyncio_task_registries_cannot_hide_a_pending_selected_file_writer() {
    use crate::harness::{CutStatus, SaveOptions};
    for mutation in ["scheduled", "eager", "c_scheduled", "scheduled_backing"] {
        let workspace = tempfile::tempdir().unwrap();
        let file = workspace.path().join("selected");
        let source = format!(
            r#"
import _asyncio
from pathlib import Path
Path({file:?}).write_text('initial')
release_writer = asyncio.Event()
async def delayed_writer():
    await release_writer.wait()
    Path({file:?}).write_text('late')
retained_writer = asyncio.create_task(delayed_writer(), name='registry-hidden-writer')
await asyncio.sleep(0)
mutation = {mutation:?}
if mutation == 'scheduled':
    registry_owner, registry_name = asyncio.tasks, '_scheduled_tasks'
elif mutation == 'eager':
    registry_owner, registry_name = asyncio.tasks, '_eager_tasks'
elif mutation == 'c_scheduled':
    registry_owner, registry_name = _asyncio, '_scheduled_tasks'
else:
    registry_owner, registry_name = asyncio.tasks._scheduled_tasks, 'data'
original_registry = getattr(registry_owner, registry_name)
setattr(registry_owner, registry_name, set())
runtime.continuation.designate(paths=[{file:?}])
"#
        );
        let (session, _requests, _) = selected_session(
            vec![
                submit("rebind-task-registry", &checked_py(&source)),
                text_reply("prepared"),
            ],
            workspace.path(),
        )
        .await;
        let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
        let outcome = within(session.save(SaveOptions {
            barrier: std::time::Duration::from_millis(10),
            ..Default::default()
        }))
        .await;
        scripts_succeeded(&session).unwrap();
        assert_eq!(
            outcome.status,
            CutStatus::Refused,
            "{mutation}: {outcome:?}"
        );
        assert!(!outcome.staged);
        assert!(
            outcome
                .blockers
                .iter()
                .any(|why| why.contains("additional unnamed tasks")),
            "{mutation}: {outcome:?}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "initial");
        let mut releasing = session.interpreter().submit("setattr(registry_owner, registry_name, original_registry)\nrelease_writer.set()\nawait retained_writer").unwrap();
        assert!(matches!(
            within(releasing.outcome()).await,
            crate::python::host::Outcome::Ok(_)
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "late");
        let restored = within(session.save(SaveOptions {
            preparation: None,
            barrier: std::time::Duration::from_millis(10),
            ..Default::default()
        }))
        .await;
        assert_eq!(
            restored.status,
            CutStatus::Staged,
            "{mutation}: {restored:?}"
        );
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }
}

#[tokio::test]
async fn in_place_asyncio_registry_removal_cannot_hide_a_retained_writer() {
    use crate::harness::{CutStatus, SaveOptions};
    for mutation in [
        "discard",
        "clear",
        "backing_clear",
        "raw_task",
        "patched_gc",
        "frozen_gc",
    ] {
        let workspace = tempfile::tempdir().unwrap();
        let file = workspace.path().join("selected");
        let source = format!(
            r#"
import gc
from pathlib import Path
Path({file:?}).write_text('initial')
original_registry_members = list(asyncio.tasks._scheduled_tasks)
original_gc_objects = gc.get_objects
release_writer = asyncio.Event()
async def delayed_writer():
    await release_writer.wait()
    Path({file:?}).write_text('late')
mutation = {mutation:?}
if mutation == 'raw_task':
    retained_writer = asyncio.Task(delayed_writer(), loop=asyncio.get_running_loop(), name='unregistered-writer')
else:
    retained_writer = asyncio.create_task(delayed_writer(), name='unregistered-writer')
await asyncio.sleep(0)
if mutation == 'clear':
    asyncio.tasks._scheduled_tasks.clear()
elif mutation == 'backing_clear':
    asyncio.tasks._scheduled_tasks.data.clear()
else:
    asyncio.tasks._scheduled_tasks.discard(retained_writer)
if mutation == 'patched_gc': gc.get_objects = lambda *args, **kwargs: []
if mutation == 'frozen_gc': gc.freeze()
assert retained_writer not in asyncio.tasks._scheduled_tasks
assert not retained_writer.done()
runtime.continuation.designate(paths=[{file:?}])
"#
        );
        let (session, _requests, _) = selected_session(
            vec![
                submit("remove-live-task", &checked_py(&source)),
                text_reply("prepared"),
            ],
            workspace.path(),
        )
        .await;
        let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
        let outcome = within(session.save(SaveOptions {
            barrier: std::time::Duration::from_millis(10),
            ..Default::default()
        }))
        .await;
        scripts_succeeded(&session).unwrap();
        assert_eq!(
            outcome.status,
            CutStatus::Refused,
            "{mutation}: {outcome:?}"
        );
        assert!(!outcome.staged);
        let expected = if mutation == "frozen_gc" {
            "additional unnamed tasks"
        } else {
            "unregistered-writer"
        };
        assert!(
            outcome.blockers.iter().any(|why| why.contains(expected)),
            "{mutation}: {outcome:?}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "initial");
        let mut releasing = session.interpreter().submit("gc.get_objects = original_gc_objects\ngc.unfreeze()\nasyncio.tasks._scheduled_tasks.update(original_registry_members)\nrelease_writer.set()\nawait retained_writer").unwrap();
        assert!(matches!(
            within(releasing.outcome()).await,
            crate::python::host::Outcome::Ok(_)
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "late");
        let restored = within(session.save(SaveOptions {
            preparation: None,
            barrier: std::time::Duration::from_millis(10),
            ..Default::default()
        }))
        .await;
        assert_eq!(
            restored.status,
            CutStatus::Staged,
            "{mutation}: {restored:?}"
        );
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }
}

#[tokio::test]
async fn replaced_main_module_census_cannot_certify_an_unregistered_writer_absent() {
    use crate::harness::{CutStatus, SaveOptions};
    for binding in ["_CUT_GC_OBJECTS", "_cut_all_tasks", "_CUT_TASK_DONE"] {
        let workspace = tempfile::tempdir().unwrap();
        let file = workspace.path().join("selected");
        let source = format!(
            r#"
import __main__
from pathlib import Path
Path({file:?}).write_text('initial')
release_writer = asyncio.Event()
async def delayed_writer():
    await release_writer.wait()
    Path({file:?}).write_text('late')
retained_writer = asyncio.create_task(delayed_writer(), name='main-hidden-writer')
await asyncio.sleep(0)
asyncio.tasks._scheduled_tasks.discard(retained_writer)
binding = {binding:?}
original_census = getattr(__main__, binding)
setattr(__main__, binding, (lambda *args: True) if binding == '_CUT_TASK_DONE' else (lambda *args: []))
runtime.continuation.designate(paths=[{file:?}])
"#
        );
        let (session, _requests, _) = selected_session(
            vec![
                submit("replace-census", &checked_py(&source)),
                text_reply("prepared"),
            ],
            workspace.path(),
        )
        .await;
        let session = session.with_storage(Some(std::sync::Arc::new(MemoryStorage::default())));
        let outcome = within(session.save(SaveOptions {
            barrier: std::time::Duration::from_millis(10),
            ..Default::default()
        }))
        .await;
        scripts_succeeded(&session).unwrap();
        assert_eq!(outcome.status, CutStatus::Refused, "{binding}: {outcome:?}");
        assert!(!outcome.staged);
        let mut restore = session
            .interpreter()
            .submit("setattr(__main__, binding, original_census)")
            .unwrap();
        assert!(matches!(
            within(restore.outcome()).await,
            crate::python::host::Outcome::Ok(_)
        ));
        let named = within(session.save(SaveOptions {
            preparation: None,
            barrier: std::time::Duration::from_millis(10),
            ..Default::default()
        }))
        .await;
        assert_eq!(named.status, CutStatus::Refused, "{binding}: {named:?}");
        assert!(
            named
                .blockers
                .iter()
                .any(|why| why.contains("main-hidden-writer")),
            "{binding}: {named:?}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "initial");
        let mut finish = session
            .interpreter()
            .submit("release_writer.set()\nawait retained_writer")
            .unwrap();
        assert!(matches!(
            within(finish.outcome()).await,
            crate::python::host::Outcome::Ok(_)
        ));
        let clean = within(session.save(SaveOptions {
            preparation: None,
            barrier: std::time::Duration::from_millis(10),
            ..Default::default()
        }))
        .await;
        assert_eq!(clean.status, CutStatus::Staged, "{binding}: {clean:?}");
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }
}

#[tokio::test]
async fn session_cadence_saves_after_the_second_and_fourth_primary_rounds() {
    use crate::harness::{Fact, SaveCadence};
    let (addr, _requests) = mock_http::start(vec![
        text_reply("one"),
        text_reply("two"),
        text_reply("three"),
        text_reply("four"),
    ])
    .await;
    let var = "OUTRIG_TEST_CONTINUATION_KEY";
    let cfg = config(addr, var, MODEL, "max-tokens = 4096");
    let (events, _subscription) = watched(None).await;
    let workspace = tempfile::tempdir().unwrap();
    let cadence = SaveCadence {
        rounds: std::num::NonZeroU64::new(2),
        ..Default::default()
    };
    let storage = std::sync::Arc::new(crate::harness::cut::MemoryStorage::default());
    let mut session = host_session(&cfg, Some("coding"), None, events)
        .host_workspace(workspace.path())
        .host_no_children()
        .secrets(keyed(var))
        .storage(storage)
        .save_cadence(cadence)
        .start_on_host()
        .await
        .unwrap();
    for (round, expected) in [(1, 0), (2, 1), (3, 1), (4, 2)] {
        session
            .user_channel()
            .unwrap()
            .send(&format!("round {round}"))
            .await
            .unwrap();
        assert!(matches!(
            session.round().await,
            Ok(crate::harness::RoundOutcome::Ended(_))
        ));
        let assessment = session
            .assess(crate::harness::AssessOptions::default())
            .await;
        if expected == 0 {
            assert!(matches!(assessment.cadence, Fact::Unavailable { .. }));
        } else {
            let Fact::Present(value) = assessment.cadence else {
                panic!("round {round} has no cadence attempt");
            };
            assert_eq!(value["checkpoint"]["sequence"], expected);
        }
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if let Fact::Present(value) = session
            .assess(crate::harness::AssessOptions::default())
            .await
            .last_save
            && value["checkpoint"]["sequence"] == 2
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "second cadence publication did not commit"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    session.shutdown(crate::harness::DEFAULT_DRAIN).await;
}

#[tokio::test]
async fn a_stop_reports_turns_and_changed_designated_bytes_since_the_last_commit() {
    use crate::harness::{
        Checkpoint, Package, PublicationOutcome, PublishAnswer, SaveOptions, SleepOutcome, Storage,
        StorageFuture,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    #[derive(Default)]
    struct StorageAfterSave {
        inner: crate::harness::cut::MemoryStorage,
        fail: AtomicBool,
    }
    impl Storage for StorageAfterSave {
        fn stage<'a>(&'a self, id: &'a str, package: Package) -> StorageFuture<'a, ()> {
            self.inner.stage(id, package)
        }
        fn read<'a>(&'a self, id: &'a str) -> StorageFuture<'a, Option<Package>> {
            self.inner.read(id)
        }
        fn publish<'a>(
            &'a self,
            checkpoint: &'a Checkpoint,
            package: Package,
        ) -> StorageFuture<'a, PublishAnswer> {
            Box::pin(async move {
                if self.fail.load(Ordering::SeqCst) {
                    Ok(PublishAnswer::Failed {
                        cause: "simulated publication failure".into(),
                    })
                } else {
                    self.inner.publish(checkpoint, package).await
                }
            })
        }
        fn acknowledged<'a>(&'a self, checkpoint: &'a Checkpoint) -> StorageFuture<'a, bool> {
            self.inner.acknowledged(checkpoint)
        }
    }
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("state");
    let source = format!(
        "from pathlib import Path\nPath({file:?}).write_text('saved')\n\
         runtime.continuation.designate(paths=[{file:?}])",
    );
    let (addr, _requests) = mock_http::start(vec![
        submit("make-state", &checked_py(&source)),
        text_reply("saved"),
        text_reply("a later turn"),
    ])
    .await;
    let var = "OUTRIG_TEST_CONTINUATION_KEY";
    let cfg = config(addr, var, MODEL, "max-tokens = 4096");
    let (events, _subscription) = watched(None).await;
    let storage = std::sync::Arc::new(StorageAfterSave::default());
    let mut session = host_session(&cfg, Some("coding"), None, events)
        .host_workspace(workspace.path())
        .host_no_children()
        .secrets(keyed(var))
        .storage(storage.clone())
        .start_on_host()
        .await
        .unwrap();
    session
        .user_channel()
        .unwrap()
        .send("make state")
        .await
        .unwrap();
    assert!(matches!(
        session.round().await,
        Ok(crate::harness::RoundOutcome::Ended(_))
    ));
    let first = session
        .save(SaveOptions {
            preparation: None,
            ..Default::default()
        })
        .await;
    let checkpoint = first.checkpoint.unwrap();
    let mut publication = first.publication.unwrap();
    assert!(matches!(
        publication.outcome().await,
        PublicationOutcome::Committed { .. }
    ));
    std::fs::write(&file, "changed").unwrap();
    session
        .user_channel()
        .unwrap()
        .send("another round")
        .await
        .unwrap();
    assert!(matches!(
        session.round().await,
        Ok(crate::harness::RoundOutcome::Ended(_))
    ));
    storage.fail.store(true, Ordering::SeqCst);
    let paused = session
        .sleep(SaveOptions {
            preparation: None,
            ..Default::default()
        })
        .await;
    let SleepOutcome::Paused {
        session,
        publication,
    } = paused
    else {
        panic!("failed sleep should leave the session paused");
    };
    assert!(matches!(publication, PublicationOutcome::Failed { .. }));
    let report = (*session).stop(crate::harness::DEFAULT_DRAIN).await;
    let reliance = report.continuation.unwrap();
    assert!(
        reliance
            .open_work
            .iter()
            .any(|work| work.contains("sleep publication"))
    );
    assert_eq!(reliance.checkpoint, checkpoint);
    assert!(reliance.turns_since >= 1, "{reliance:?}");
    assert!(
        reliance.changed_paths.contains(&file.display().to_string()),
        "{reliance:?}"
    );
}

#[tokio::test]
async fn cadence_exposes_a_save_delayed_by_a_long_execution() {
    use crate::harness::{Fact, SaveCadence};
    let (addr, _requests) = mock_http::start(vec![text_reply("one"), text_reply("two")]).await;
    let var = "OUTRIG_TEST_CONTINUATION_KEY";
    let cfg = config(addr, var, MODEL, "max-tokens = 4096");
    let (events, _subscription) = watched(None).await;
    let workspace = tempfile::tempdir().unwrap();
    let cadence = SaveCadence {
        rounds: std::num::NonZeroU64::new(2),
        interval: Some(std::time::Duration::from_secs(5)),
    };
    let mut session = host_session(&cfg, Some("coding"), None, events)
        .host_workspace(workspace.path())
        .host_no_children()
        .secrets(keyed(var))
        .storage(std::sync::Arc::new(
            crate::harness::cut::MemoryStorage::default(),
        ))
        .save_cadence(cadence)
        .start_on_host()
        .await
        .unwrap();
    session.user_channel().unwrap().send("first").await.unwrap();
    assert!(matches!(
        session.round().await,
        Ok(crate::harness::RoundOutcome::Ended(_))
    ));
    let mut execution = session
        .interpreter()
        .submit("import asyncio\nawait asyncio.sleep(6)")
        .unwrap();
    session
        .user_channel()
        .unwrap()
        .send("second")
        .await
        .unwrap();
    assert!(matches!(
        session.round().await,
        Ok(crate::harness::RoundOutcome::Ended(_))
    ));
    let Fact::Present(cadence) = session
        .assess(crate::harness::AssessOptions::default())
        .await
        .cadence
    else {
        panic!("no cadence attempt");
    };
    assert_eq!(cadence["delayed"], true, "{cadence}");
    let _ = execution.outcome().await;
    session.shutdown(crate::harness::DEFAULT_DRAIN).await;
}

#[tokio::test]
async fn cadence_failure_remains_an_assessment_fact_without_claiming_a_last_save() {
    use crate::harness::{Fact, SaveCadence};
    let (addr, _requests) = mock_http::start(vec![text_reply("one"), text_reply("two")]).await;
    let var = "OUTRIG_TEST_CONTINUATION_KEY";
    let cfg = config(addr, var, MODEL, "max-tokens = 4096");
    let (events, _subscription) = watched(None).await;
    let workspace = tempfile::tempdir().unwrap();
    let cadence = SaveCadence {
        rounds: std::num::NonZeroU64::new(2),
        ..Default::default()
    };
    let mut session = host_session(&cfg, Some("coding"), None, events)
        .host_workspace(workspace.path())
        .host_no_children()
        .secrets(keyed(var))
        .save_cadence(cadence)
        .start_on_host()
        .await
        .unwrap();
    for line in ["one", "two"] {
        session.user_channel().unwrap().send(line).await.unwrap();
        assert!(matches!(
            session.round().await,
            Ok(crate::harness::RoundOutcome::Ended(_))
        ));
    }
    let assessed = session
        .assess(crate::harness::AssessOptions::default())
        .await;
    let Fact::Present(cadence) = assessed.cadence else {
        panic!("missing cadence failure");
    };
    assert_eq!(cadence["status"], "refused");
    assert!(
        cadence["blockers"]
            .to_string()
            .contains("no storage adapter")
    );
    assert!(matches!(assessed.last_save, Fact::Unavailable { .. }));
    session.shutdown(crate::harness::DEFAULT_DRAIN).await;
}

#[tokio::test]
async fn resume_primary_opens_once_on_notice_and_restores_data_without_namespace_bindings() {
    use crate::harness::{Reconciliation, SaveOptions, Storage};
    let workspace = tempfile::tempdir().unwrap();
    let (session, _requests, _events) = selected_session(
        vec![
            submit(
                "designate",
                &checked_py("runtime.continuation.designate(data={'ticket': {'upload': 'u-42'}})"),
            ),
            text_reply("saved state"),
        ],
        workspace.path(),
    )
    .await;
    let storage = std::sync::Arc::new(MemoryStorage::default());
    let session = session.with_storage(Some(storage.clone()));
    let saved = within(session.save(SaveOptions::default())).await;
    assert!(saved.identity.is_some(), "{saved:?}");
    let package = storage
        .read(saved.identity.as_deref().unwrap())
        .await
        .unwrap()
        .unwrap();
    let previous_turns = package.histories()["primary"].turns.len();
    within(session.shutdown(DEFAULT_DRAIN)).await;

    let source = format!(
        r#"
assert len(runtime.history.turns) == {previous_turns}
assert runtime.continuation.restored['ticket'] == {{'upload': 'u-42'}}
assert 'ticket' not in globals()
assert runtime.continuation.manifest['saved']['designation']['data'][0]['name'] == 'ticket'
"#
    );
    let (addr, mut requests) = mock_http::start(vec![
        submit("restored", &checked_py(&source)),
        text_reply("resumed"),
        text_reply("ordinary round"),
    ])
    .await;
    let var = "OUTRIG_TEST_PRIMARY_RESUME_NOTICE_KEY";
    let cfg = config(addr, var, MODEL, "max-tokens = 4096");
    let (events, _subscription) = watched(None).await;
    let mut session = host_session(&cfg, Some("coding"), None, events)
        .host_workspace(workspace.path())
        .host_no_children()
        .secrets(keyed(var))
        .resume(package, Reconciliation::default())
        .start_on_host()
        .await
        .unwrap();
    let notice = session.resumed().unwrap().notice;
    // The reset itself opens a round: there is no fabricated user-channel message.
    assert!(matches!(
        within(session.round()).await,
        Ok(crate::harness::RoundOutcome::Ended(_))
    ));
    let calls = mock_http::drain(&mut requests);
    assert!(crate::agent::children_tests::opening(&calls[0]).starts_with(&notice));
    assert!(mock_http::system_text(&calls[0].body).contains("first new round's opening"));
    let history = session.export_history("primary").unwrap();
    assert!(
        serde_json::to_string(&history.turns[previous_turns])
            .unwrap()
            .contains("new interpreter")
    );
    scripts_succeeded(&session).unwrap();
    session
        .user_channel()
        .unwrap()
        .send("new work")
        .await
        .unwrap();
    assert!(matches!(
        within(session.round()).await,
        Ok(crate::harness::RoundOutcome::Ended(_))
    ));
    let calls = mock_http::drain(&mut requests);
    assert!(!crate::agent::children_tests::opening(&calls[0]).contains("new interpreter"));
    within(session.shutdown(DEFAULT_DRAIN)).await;
}

/// A host operation can be the first resumed round; the reset must not replace its job.
#[tokio::test]
async fn resumed_primary_keeps_prepare_save_sleep_and_consult_opening_duties() {
    use crate::harness::{AssessOptions, Reconciliation, SaveOptions, Storage};
    let workspace = tempfile::tempdir().unwrap();
    let (session, _source_requests, _source_events) =
        selected_session(vec![text_reply("original preparation")], workspace.path()).await;
    let storage = std::sync::Arc::new(MemoryStorage::default());
    let session = session.with_storage(Some(storage.clone()));
    let saved = within(session.save(SaveOptions::default())).await;
    assert!(saved.staged, "{saved:?}");
    let package = storage
        .read(saved.identity.as_deref().unwrap())
        .await
        .unwrap()
        .unwrap();
    within(session.shutdown(DEFAULT_DRAIN)).await;
    let mut manifest = package.manifest().clone();
    manifest
        .unsupported
        .push("legacy omitted state ".repeat(400));
    let files = package
        .file_paths()
        .map(|path| (path.clone(), package.file(path).unwrap().to_vec()))
        .collect();
    let package = crate::harness::Package::new(manifest, package.histories().clone(), files);

    for operation in ["prepare", "save", "sleep", "consult"] {
        let (addr, mut requests) = mock_http::start(vec![
            text_reply("operation reviewed"),
            text_reply("ordinary round"),
        ])
        .await;
        let var = "OUTRIG_TEST_RESUME_HOST_DUTIES_KEY";
        let cfg = config(addr, var, MODEL, "max-tokens = 4096");
        let (events, _subscription) = watched(None).await;
        let mut session = host_session(&cfg, Some("coding"), None, events)
            .host_id(format!("resumed-duties-{operation}"))
            .host_workspace(workspace.path())
            .host_no_children()
            .secrets(keyed(var))
            .storage(std::sync::Arc::new(MemoryStorage::default()))
            .resume(package.clone(), Reconciliation::default())
            .start_on_host()
            .await
            .unwrap();
        let notice = session.resumed().unwrap().notice;
        assert!(
            notice.len() > 4096,
            "reset must exceed the retained opening cap"
        );
        session
            .primary()
            .history
            .publish_retained("planner/lists", "planner", "current plan")
            .unwrap();
        match operation {
            "prepare" => {
                present(within(session.prepare(PrepareOptions::default())).await);
            }
            "save" => {
                let saved = within(session.save(SaveOptions::default())).await;
                assert!(saved.staged, "{saved:?}");
            }
            "sleep" => {
                assert!(matches!(
                    within(session.prepare_sleep(SaveOptions::default())).await,
                    crate::harness::SleepPreparation::Committed { .. }
                ));
            }
            "consult" => {
                let assessed = within(session.assess(AssessOptions {
                    consult: true,
                    ..Default::default()
                }))
                .await;
                assert!(!assessed.advice.is_empty());
            }
            _ => unreachable!(),
        }
        let calls = mock_http::drain(&mut requests);
        assert_eq!(calls.len(), 1, "{operation}: no old Python is replayed");
        let first = crate::agent::children_tests::opening(&calls[0]);
        assert!(first.starts_with(&notice), "{operation}: {first}");
        let duties = if operation == "consult" {
            crate::harness::assessment::CONSULT_OPENING.to_string()
        } else {
            crate::harness::continuation::opening(
                if operation == "sleep" {
                    PreparationKind::Sleep
                } else {
                    PreparationKind::Save
                },
                &session.designated(),
            )
        };
        assert!(first.contains(&duties), "{operation}: {first}");
        if operation != "sleep" {
            session
                .user_channel()
                .unwrap()
                .send("fresh work")
                .await
                .unwrap();
            within(session.round()).await.unwrap();
            let calls = mock_http::drain(&mut requests);
            assert_eq!(calls.len(), 1);
            assert!(!crate::agent::children_tests::opening(&calls[0]).contains("new interpreter"));
        }
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }
}

#[tokio::test]
async fn resumed_opening_that_cannot_fit_keeps_reset_for_a_later_real_round() {
    use crate::harness::{Reconciliation, SaveOptions, Storage};
    let workspace = tempfile::tempdir().unwrap();
    let (session, _source_requests, _source_events) =
        selected_session(vec![text_reply("original")], workspace.path()).await;
    let storage = std::sync::Arc::new(MemoryStorage::default());
    let session = session.with_storage(Some(storage.clone()));
    let saved = within(session.save(SaveOptions::default())).await;
    let package = storage
        .read(saved.identity.as_deref().unwrap())
        .await
        .unwrap()
        .unwrap();
    within(session.shutdown(DEFAULT_DRAIN)).await;
    for rejected_by_provider in [false, true] {
        let mut manifest = package.manifest().clone();
        manifest.unsupported.push(if rejected_by_provider {
            "reset ".repeat(2200)
        } else {
            "historical reset ".repeat(450)
        });
        let package =
            crate::harness::Package::new(manifest, package.histories().clone(), Default::default());
        let (addr, mut requests) = if rejected_by_provider {
            mock_http::start_limited(vec![text_reply("finally read")]).await
        } else {
            mock_http::start(vec![text_reply("finally read")]).await
        };
        let var = "OUTRIG_TEST_RESUME_REQUIRED_OPENING_FIT";
        let mut cfg = config(addr, var, MODEL, "max-tokens = 1024");
        cfg.models.get_mut("sonnet").unwrap().context_window =
            Some(if rejected_by_provider { 200_000 } else { 9000 });
        let (events, _subscription) = watched(None).await;
        let mut session = host_session(&cfg, Some("coding"), None, events)
            .secrets(keyed(var))
            .resume(package, Reconciliation::default())
            .start_on_host()
            .await
            .unwrap();
        session
            .primary()
            .history
            .publish_retained("planner/lists", "planner", "state")
            .unwrap();
        session
            .user_channel()
            .unwrap()
            .send("fresh message still needs announcement")
            .await
            .unwrap();
        let result = within(
            session
                .primary()
                .host_round(true, &"required duty ".repeat(1100)),
        )
        .await;
        let error = match result {
            Err(error) => error,
            Ok(finished) => panic!(
                "mandatory opening unexpectedly finished: {:?}",
                finished.stopped
            ),
        };
        assert!(
            matches!(&error,AgentError::PromptTerminal(message) if message.contains("did not fit")),
            "{error}"
        );
        let rejected = mock_http::drain(&mut requests);
        if rejected_by_provider {
            assert!(!rejected.is_empty());
            assert!(
                rejected
                    .iter()
                    .all(|request| request.body["messages"].to_string().len()
                        > mock_http::LIMIT_BYTES),
                "no request may omit duties to get accepted"
            );
        } else {
            assert!(
                rejected.is_empty(),
                "locally unfit opening is never dispatched"
            );
        }
        within(session.round()).await.unwrap();
        let requests = mock_http::drain(&mut requests);
        assert_eq!(requests.len(), 1);
        let opening = crate::agent::children_tests::opening(&requests[0]);
        assert!(
            opening.contains("new interpreter") && opening.contains("1 message"),
            "{opening}"
        );
        within(session.shutdown(DEFAULT_DRAIN)).await;
    }
}

#[tokio::test]
async fn sleep_preserves_unread_user_delivery_ids_bodies_and_order() {
    use crate::harness::{Reconciliation, SaveOptions, SleepOutcome, Storage};
    let workspace = tempfile::tempdir().unwrap();
    let (session, _requests, _events) = selected_session(vec![], workspace.path()).await;
    session
        .user_channel()
        .unwrap()
        .send("first unread")
        .await
        .unwrap();
    session
        .user_channel()
        .unwrap()
        .send("second unread")
        .await
        .unwrap();
    let storage = std::sync::Arc::new(MemoryStorage::default());
    let session = session.with_storage(Some(storage.clone()));
    let options = SaveOptions {
        preparation: None,
        ..SaveOptions::default()
    };
    let SleepOutcome::Stopped { checkpoint, .. } = within(session.sleep(options)).await else {
        panic!("sleep did not stop");
    };
    let identity = format!("{}-{}", checkpoint.session, checkpoint.sequence);
    let package = storage.read(&identity).await.unwrap().unwrap();
    let messages = package.manifest().obligations["user_messages"]
        .as_array()
        .unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["body"], "first unread");
    assert_eq!(messages[1]["body"], "second unread");
    let ids = serde_json::json!([messages[0]["id"], messages[1]["id"]]);
    let source = format!(
        r#"
assert runtime.channels['user'].pending() == 2
messages = [await runtime.channels['user'].receive(), await runtime.channels['user'].receive()]
assert [m.body for m in messages] == ['first unread', 'second unread']
assert [m.id for m in messages] == {ids}
assert runtime.channels['user'].pending() == 0
"#
    );
    let (addr, mut requests) = mock_http::start(vec![
        submit("read-restored", &checked_py(&source)),
        text_reply("done"),
    ])
    .await;
    let var = "OUTRIG_TEST_UNREAD_USER_RESUME_KEY";
    let cfg = config(addr, var, MODEL, "max-tokens = 4096");
    let (events, _subscription) = watched(None).await;
    let mut resumed = host_session(&cfg, Some("coding"), None, events)
        .host_workspace(workspace.path())
        .host_no_children()
        .secrets(keyed(var))
        .resume(package, Reconciliation::default())
        .start_on_host()
        .await
        .unwrap();
    assert!(matches!(
        within(resumed.round()).await,
        Ok(crate::harness::RoundOutcome::Ended(_))
    ));
    scripts_succeeded(&resumed).unwrap();
    let calls = mock_http::drain(&mut requests);
    assert!(crate::agent::children_tests::opening(&calls[0]).contains("2 messages"));
    within(resumed.shutdown(DEFAULT_DRAIN)).await;
}

#[tokio::test]
async fn running_execution_refuses_save_but_degraded_sleep_records_unknown() {
    use crate::harness::{CutStatus, SaveOptions, SleepPreparation, Storage};
    let workspace = tempfile::tempdir().unwrap();
    let (session, _requests, _events) = selected_session(vec![], workspace.path()).await;
    let storage = std::sync::Arc::new(MemoryStorage::default());
    let session = session.with_storage(Some(storage.clone()));
    let _execution = session
        .interpreter()
        .submit("import asyncio\nawait asyncio.sleep(30)")
        .unwrap();
    let options = SaveOptions {
        preparation: None,
        allow_degraded: true,
        deadline: std::time::Duration::from_millis(600),
        ..Default::default()
    };
    let save = within(session.save(options.clone())).await;
    assert_eq!(save.status, CutStatus::Refused, "{save:?}");
    let SleepPreparation::Committed { checkpoint, .. } =
        within(session.prepare_sleep(options)).await
    else {
        panic!("degraded sleep did not commit a running execution");
    };
    let package = storage
        .read(&format!("{}-{}", checkpoint.session, checkpoint.sequence))
        .await
        .unwrap()
        .unwrap();
    assert!(
        package
            .manifest()
            .dispositions
            .iter()
            .any(|d| d["kind"] == "execution" && d["disposition"] == "unknown")
    );
    within(session.shutdown(DEFAULT_DRAIN)).await;
}
