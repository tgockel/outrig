//! An alias whose `selection` is `sticky`, end to end: three members, each served by a mock of
//! its own, and what the wire, the events and the reads say as calls move between them.

use std::net::SocketAddr;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

use super::agent_tests::{dropped_round, host_session, keyed, load, post, round, shut_down};
use super::children_tests::{TOTAL, Watch, of_agent, primary, printed, tree_of};
use super::mock_http::{
    self, RecordedRequest, Responder, Style, failure, scripted, submit, text_reply,
};
use crate::events;
use crate::harness::{FailureClass, Session};
use crate::python::testing::{py, within};

/// Models `a`, `b` and `c`, each served by its own provider at the mock of the same place in
/// `mocks`, and the alias `smart` over them in that order, with `keys` on its row, which the
/// session runs. The head's provider sets each call's retry budget: `budget` seconds.
fn members(var: &str, mocks: [SocketAddr; 3], keys: &str, budget: u64) -> crate::config::Config {
    members_in(var, mocks, &["a", "b", "c"], keys, budget)
}

/// [`members`], with `smart` over `order`.
fn members_in(
    var: &str,
    mocks: [SocketAddr; 3],
    order: &[&str],
    keys: &str,
    budget: u64,
) -> crate::config::Config {
    let mut toml = String::from("default-model = \"smart\"\n");
    for (name, addr) in ["a", "b", "c"].into_iter().zip(mocks) {
        toml.push_str(&format!(
            r#"
[providers.p{name}]
style                = "{style}"
base-url             = "http://{addr}"
api-key              = "${{{var}}}"
request-timeout-secs = 10
retry-budget-secs    = {budget}

[models.{name}]
provider   = "p{name}"
identifier = "{model}"
"#,
            style = Style::Messages.name(),
            model = mock_http::MODEL,
        ));
    }
    toml.push_str(&format!(
        "\n[models.smart]\nalias = {}\n{keys}\n",
        serde_json::to_string(order).expect("names")
    ));
    load(&toml)
}

/// A session on [`members`], recording into `dir`.
async fn session(var: &str, cfg: &crate::config::Config, dir: &std::path::Path) -> Session {
    host_session(cfg, None, None, events::opened(dir).await)
        .secrets(keyed(var))
        .start_on_host()
        .await
        .unwrap_or_else(|e| panic!("{e}"))
}

/// Three mocks answering each script in order, the last repeating.
async fn three(
    scripts: [Vec<mock_http::CannedResponse>; 3],
) -> ([SocketAddr; 3], [UnboundedReceiver<RecordedRequest>; 3]) {
    let [a, b, c] = scripts;
    let (a, a_rx) = mock_http::start(a).await;
    let (b, b_rx) = mock_http::start(b).await;
    let (c, c_rx) = mock_http::start(c).await;
    ([a, b, c], [a_rx, b_rx, c_rx])
}

/// How many requests each mock received.
fn counts(requests: &mut [UnboundedReceiver<RecordedRequest>; 3]) -> [usize; 3] {
    requests
        .each_mut()
        .map(|requests| mock_http::drain(requests).len())
}

/// The member the session's primary agent's next call starts at, as the roster reads it.
fn member(agent: &Session) -> Option<String> {
    agent.roster().agents[0].member.clone()
}

const STICKY: &str = "selection = \"sticky\"";

/// Under `sticky`, a member that answers `500` past its retries moves the call to the next,
/// which answers it and is where every call starts from then on: the one it left is sent nothing
/// more, the move is recorded once with its class, and the reads name the member. With
/// `selection` unset -- `head` -- every call starts at `a` again, and the pin never moves.
#[tokio::test]
async fn a_sticky_alias_moves_on_a_server_error_and_stays() {
    let var = "OUTRIG_TEST_SELECTION_OUTAGE";
    for keys in [STICKY, ""] {
        let (mocks, mut requests) = three([
            vec![failure(500)],
            vec![text_reply("one"), text_reply("two")],
            vec![text_reply("never")],
        ])
        .await;
        let dir = tempfile::tempdir().expect("a log dir");
        let mut agent = session(var, &members(var, mocks, keys, 0), dir.path()).await;
        assert_eq!(agent.model(), Some("a"));
        assert_eq!(member(&agent).as_deref(), Some("a"));
        assert_eq!(round(&mut agent, "go").await, "one");
        assert_eq!(round(&mut agent, "again").await, "two");
        let sticky = keys == STICKY;
        let now = if sticky { "b" } else { "a" };
        assert_eq!(agent.model(), Some(now), "{keys}");
        assert_eq!(member(&agent).as_deref(), Some(now), "{keys}");
        shut_down(agent).await;

        assert_eq!(
            counts(&mut requests),
            if sticky { [1, 2, 0] } else { [2, 2, 0] },
            "{keys}"
        );
        let records = events::recorded(dir.path());
        let failovers = events::of_kind(&records, "model.failover");
        assert!(
            failovers
                .iter()
                .all(|failover| failover["class"] == "outage"),
            "{failovers:#?}"
        );
        let moved = events::of_kind(&records, "model.selection.moved");
        if sticky {
            assert_eq!(
                moved,
                [&json!({
                    "alias": "smart",
                    "from": "a",
                    "to": "b",
                    "class": "outage",
                    "call_id": 1,
                })]
            );
        } else {
            assert!(moved.is_empty(), "{keys}: {moved:#?}");
        }
    }
}

/// A `429` that names a wait is waited out and sent again to the same member within the retry
/// budget, before any move; once the budget is spent, that is a strike, and with the default
/// one strike the call moves on and stays where it was answered.
#[tokio::test]
async fn a_rate_limit_is_retried_in_place_then_moves() {
    let var = "OUTRIG_TEST_SELECTION_RATE_LIMIT";
    // `a` asks for a wait its retry budget cannot hold, so its outage moves the first call at once.
    let (mocks, mut requests) = three([
        vec![failure(500).header("Retry-After", 5)],
        vec![text_reply("one"), failure(429).header("Retry-After", 1)],
        vec![text_reply("two"), text_reply("three")],
    ])
    .await;
    let dir = tempfile::tempdir().expect("a log dir");
    let mut agent = session(var, &members(var, mocks, STICKY, 2), dir.path()).await;
    assert_eq!(round(&mut agent, "go").await, "one");
    assert_eq!(counts(&mut requests), [1, 1, 0]);
    assert_eq!(round(&mut agent, "again").await, "two");
    assert_eq!(agent.model(), Some("c"));
    assert_eq!(round(&mut agent, "more").await, "three");
    let [_, from_b, from_c] = counts(&mut requests);
    assert_eq!(from_b, 2, "b was sent the second call twice");
    assert_eq!(from_c, 2, "and c both calls after");
    shut_down(agent).await;

    let records = events::recorded(dir.path());
    let kinds: Vec<String> = events::kinds(&records)
        .into_iter()
        .zip(&records)
        .filter(|(kind, record)| {
            let data = &record["data"];
            let about_b = data["model"] == "b" || data["from"] == "b";
            about_b
                && matches!(
                    kind.as_str(),
                    "model.retry" | "model.failover" | "model.selection.moved"
                )
        })
        .map(|(kind, _)| kind)
        .collect();
    assert_eq!(
        kinds,
        ["model.retry", "model.failover", "model.selection.moved"],
        "b's retry comes before the move"
    );
    let retry = events::of_kind(&records, "model.retry")
        .into_iter()
        .find(|retry| retry["model"] == "b")
        .expect("b's retry");
    assert_eq!(retry["error"], "HTTP 429 Too Many Requests");
    let moved = events::of_kind(&records, "model.selection.moved");
    assert_eq!(moved.len(), 2, "{moved:#?}");
    assert_eq!(
        (&moved[1]["from"], &moved[1]["to"], &moved[1]["class"]),
        (&json!("b"), &json!("c"), &json!("rate-limited"))
    );
}

/// A refused key, and a reply the provider ended for its content, end the call on the member
/// the agent's calls start at: no other member is sent it, the pin stays, the round fails, and
/// the class is the agent's to read.
#[tokio::test]
async fn a_refused_key_or_content_stays_on_its_member() {
    let var = "OUTRIG_TEST_SELECTION_STAYS";
    for (refusal, class) in [
        (failure(401), FailureClass::Authentication),
        (
            Style::Messages.empty("refusal"),
            FailureClass::ContentPolicy,
        ),
    ] {
        let (mocks, mut requests) = three([
            vec![failure(500)],
            vec![text_reply("one"), refusal],
            vec![text_reply("never")],
        ])
        .await;
        let dir = tempfile::tempdir().expect("a log dir");
        let mut agent = session(var, &members(var, mocks, STICKY, 0), dir.path()).await;
        assert_eq!(round(&mut agent, "go").await, "one");
        post(&agent, "again").await;
        let failed = within(agent.round()).await;
        assert!(failed.is_err(), "{class}: {failed:?}");
        assert_eq!(agent.model(), Some("b"), "{class}");
        assert_eq!(agent.primary().slot().class(), Some(class));
        shut_down(agent).await;
        assert_eq!(counts(&mut requests)[2], 0, "{class}: c is sent nothing");
        let records = events::recorded(dir.path());
        assert_eq!(
            events::of_kind(&records, "model.failover").len(),
            1,
            "{class}: only a's outage moved a call"
        );
    }
}

/// A call dropped while it has moved to the next member -- as a session's close drops the
/// round in flight -- records the request in flight cancelled, and leaves the agent's calls
/// starting where they did: only an answer moves them.
#[tokio::test]
async fn a_call_dropped_as_it_moves_leaves_the_pin() {
    let var = "OUTRIG_TEST_SELECTION_DROPPED";
    let (a, _a_requests) = mock_http::start(vec![failure(500)]).await;
    let never: Responder = Arc::new(|_| Box::pin(std::future::pending()));
    let (b, mut b_requests, _) = mock_http::routed(vec![("", never)], None).await;
    let (c, _c_requests) = mock_http::start(vec![text_reply("never")]).await;
    let dir = tempfile::tempdir().expect("a log dir");
    let mut agent = session(var, &members(var, [a, b, c], STICKY, 0), dir.path()).await;
    dropped_round(&mut agent, "go", b_requests.recv()).await;
    assert_eq!(agent.model(), Some("a"));
    assert_eq!(member(&agent).as_deref(), Some("a"));
    shut_down(agent).await;

    let records = events::recorded(dir.path());
    let to_b: Vec<&Value> = events::of_kind(&records, "model.attempt")
        .into_iter()
        .filter(|attempt| attempt["model"] == "b")
        .collect();
    assert_eq!(to_b.len(), 1, "{to_b:#?}");
    assert_eq!(to_b[0]["error"], "cancelled");
    assert!(events::of_kind(&records, "model.selection.moved").is_empty());
}

/// A conversation exported with its agent's calls starting at `b` is attached to new sessions:
/// on the alias reordered, its first call goes to `b`, wherever `b` stands; on the alias without
/// `b`, to the head, saying it fell back; on the alias under `head`, or on a model named
/// directly, the saved member is not applied, and the event says so. Each export after carries
/// the selection as its session left it: its own on a sticky alias, the saved one kept
/// otherwise.
#[tokio::test]
async fn a_selection_is_restored_by_name() {
    let var = "OUTRIG_TEST_SELECTION_RESTORE";
    let (mocks, _requests) = three([
        vec![failure(500)],
        vec![text_reply("one")],
        vec![text_reply("never")],
    ])
    .await;
    let dir = tempfile::tempdir().expect("a log dir");
    let mut first = session(var, &members(var, mocks, STICKY, 0), dir.path()).await;
    assert_eq!(round(&mut first, "go").await, "one");
    let conversation = first.export_history("primary").expect("between rounds");
    shut_down(first).await;
    let saved = json!({
        "alias": "smart",
        "member": "b",
        "order": ["a", "b", "c"],
        "policy": "sticky",
    });
    assert_eq!(
        serde_json::to_value(&conversation.continuation.selection).expect("encodes"),
        saved
    );

    // The order, the keys on the alias, the model the session names, the requests each mock
    // gets, the event, and what the export after carries.
    type Case<'a> = (
        &'a [&'a str],
        &'a str,
        Option<&'a str>,
        [usize; 3],
        Value,
        Value,
    );
    let cases: [Case; 4] = [
        (
            &["c", "b", "a"],
            STICKY,
            None,
            [0, 1, 0],
            json!({
                "alias": "smart", "member": "b", "requested": "b",
                "order": ["c", "b", "a"], "fallback": false, "policy": "sticky",
            }),
            json!({
                "alias": "smart", "member": "b", "order": ["c", "b", "a"], "policy": "sticky",
            }),
        ),
        (
            &["a", "c"],
            STICKY,
            None,
            [1, 0, 0],
            json!({
                "alias": "smart", "member": "a", "requested": "b",
                "order": ["a", "c"], "fallback": true, "policy": "sticky",
            }),
            json!({"alias": "smart", "member": "a", "order": ["a", "c"], "policy": "sticky"}),
        ),
        (
            &["c", "b", "a"],
            "",
            None,
            [0, 0, 1],
            json!({
                "alias": "smart", "member": null, "requested": "b",
                "order": ["c", "b", "a"], "fallback": false, "policy": "head",
            }),
            saved.clone(),
        ),
        (
            &["a", "b", "c"],
            STICKY,
            Some("c"),
            [0, 0, 1],
            json!({
                "alias": null, "member": null, "requested": "b",
                "order": ["c"], "fallback": false, "policy": null,
            }),
            saved.clone(),
        ),
    ];
    for (order, keys, model, sent, restored, exported) in cases {
        let (mocks, mut requests) = three([
            vec![text_reply("from a")],
            vec![text_reply("from b")],
            vec![text_reply("from c")],
        ])
        .await;
        let cfg = members_in(var, mocks, order, keys, 0);
        let dir = tempfile::tempdir().expect("a log dir");
        let mut again = host_session(&cfg, None, model, events::opened(dir.path()).await)
            .secrets(keyed(var))
            .history(conversation.clone())
            .start_on_host()
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        round(&mut again, "again").await;
        let written = again.export_history("primary").expect("between rounds");
        shut_down(again).await;
        assert_eq!(counts(&mut requests), sent, "{order:?} {keys:?} {model:?}");
        let records = events::recorded(dir.path());
        assert_eq!(
            events::of_kind(&records, "model.selection.restored"),
            [&restored],
            "{order:?} {keys:?} {model:?}"
        );
        assert_eq!(
            serde_json::to_value(&written.continuation.selection).expect("encodes"),
            exported,
            "{order:?} {keys:?} {model:?}"
        );
    }
}

/// A child launched on its parent's sticky alias starts where its parent's calls start, so it
/// does not pay the failure its parent already paid; one launched on another alias starts at
/// that alias's head; and a move of the child's own moves nothing of its parent's.
#[tokio::test]
async fn a_child_starts_where_its_parents_calls_start() {
    const VAR: &str = "OUTRIG_TEST_SELECTION_CHILD";
    let mock = mock_http::routed(
        vec![
            (
                "ROLE same",
                scripted(vec![
                    failure(500),
                    submit("c1", "await runtime.complete(Total(total=1))"),
                ]),
            ),
            (
                "ROLE other",
                scripted(vec![submit("c2", "await runtime.complete(Total(total=2))")]),
            ),
            (
                "",
                scripted(vec![
                    failure(500),
                    submit(
                        "p1",
                        &format!(
                            "{TOTAL}\n{}",
                            py(r#"
                            same = await runtime.spawn('s', prompt='ROLE same')
                            print((await same.submit({}, result=Total)).total)
                            other = await runtime.spawn('o', prompt='ROLE other', model='other')
                            print((await other.submit({}, result=Total)).total)
                            "#)
                        ),
                    ),
                    text_reply("done"),
                ]),
            ),
        ],
        None,
    )
    .await;
    let addr = mock.0;
    let cfg = load(&format!(
        r#"
default-model = "smart"

[providers.p]
style                = "messages"
base-url             = "http://{addr}"
api-key              = "${{{VAR}}}"
request-timeout-secs = 10
retry-budget-secs    = 0

[models.a]
provider   = "p"
identifier = "id-a"

[models.b]
provider   = "p"
identifier = "id-b"

[models.c]
provider   = "p"
identifier = "id-c"

[models.smart]
alias     = ["a", "b", "c"]
selection = "sticky"

[models.other]
alias     = ["c", "a"]
selection = "sticky"

[agents.coding]
preamble = "You write Python."
"#
    ));
    let mut tree = tree_of(cfg, VAR, mock, Watch::Gathered, |builder| builder).await;
    assert_eq!(round(&mut tree.session, "go").await, "done");
    assert_eq!(
        tree.session.model(),
        Some("b"),
        "the child's move is its own"
    );
    let (_, _, requests) = tree.end().await;
    assert_eq!(printed(&requests, "p1"), "1\n2\n");
    let identifiers = |requests: Vec<&RecordedRequest>| -> Vec<String> {
        requests
            .iter()
            .map(|request| request.body["model"].as_str().expect("a model").to_string())
            .collect()
    };
    let of = |role: &str| identifiers(of_agent(&requests, role));
    assert_eq!(identifiers(primary(&requests)), ["id-a", "id-b", "id-b"]);
    assert_eq!(of("ROLE same"), ["id-b", "id-c"], "started at its parent's");
    assert_eq!(of("ROLE other"), ["id-c"], "started at its own head");
}
