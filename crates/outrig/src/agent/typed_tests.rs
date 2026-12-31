//! Declared functions end to end: `@outrig.agent` in an agent's code, using a fresh child per
//! call or an explicitly resident child, whose rounds run against the mock provider on the
//! host's interpreter. The interpreter's own half -- the declaration's checks,
//! the handle before the child exists, the notices -- is `interpreter_tests`'.
//!
//! The mock routes each agent by a marker its system prompt carries, which for
//! a call's child is in the declaration's docstring, the child's prompt.

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};

use super::agent_tests::round;
use super::children_tests::{
    Tree, child_runs, data, kind, of_agent, opening, position, primary, primary_waits, printed,
    serving, tree,
};
use super::mock_http::{scripted, system_text, text_reply};
use crate::python::testing::{Flag, py};

const REVIEW: &str = include_str!("../python/review_fixture.py");
const EXAMPLE: &str = include_str!("../python/review_fixture.json");

/// The maintainer's declaration, in a module of its own beside the fixture,
/// with the mock's marker opening its docstring.
const REVIEW_SKILL: &str = r#"import outrig
from review_fixture import ReviewResult


@outrig.agent
async def analyze_code(section: str) -> ReviewResult:
    """ROLE reviewer. Review one section of a unified diff for correctness and safety.

    The section is available to you as the variable `section`. Report each
    problem you find under a short problem-forward kebab-case id; {section}
    and {} here are braces, not placeholders.
    """
    ...
"#;

/// A module declaring `add`, whose digest a test watches change.
const WORK: &str = r#"import outrig
from dataclasses import dataclass


@dataclass
class Total:
    total: int


@outrig.agent
async def add(xs: list[int]) -> Total:
    "ROLE adder: add them up"
    ...
"#;

/// `bytes` as the digest a declaration carries.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `path` as a Python string literal.
fn literal(path: &Path) -> String {
    format!("{:?}", path.to_str().expect("a UTF-8 temp path"))
}

/// Shut `tree` down and check the one call it ran: `agent.call.started` under
/// the child's subject names the declaration, `agent.call.ended` follows
/// the child's release with the outcome, and the two share the submission's
/// id. Returns the events and requests.
async fn one_call(
    tree: Tree,
    child: &str,
    module: &str,
    qualname: &str,
    outcome: &str,
) -> (
    Vec<Arc<crate::harness::event::Event>>,
    Vec<super::mock_http::RecordedRequest>,
) {
    let (_, events, requests) = tree.end().await;
    let subject = format!("agent/{child}");
    let started = kind(&events, "agent.call.started", Some(&subject));
    assert_eq!(started.len(), 1, "one start for {child}");
    let started = data(started[0]);
    assert_eq!(started["parent"], "agent/primary");
    assert_eq!(started["module"], module);
    assert_eq!(started["qualname"], qualname);
    let settled = kind(&events, "agent.call.ended", Some(&subject));
    assert_eq!(settled.len(), 1, "one end for {child}");
    let settled = data(settled[0]);
    assert_eq!(settled["outcome"], outcome);
    assert_eq!(settled["request"], started["request"]);
    let sent = data(kind(&events, "agent.request.sent", Some(&subject))[0]);
    assert_eq!(
        sent["request"], started["request"],
        "the call's id is its submission's"
    );
    let released = position(&events, "agent.released", |event| {
        data(event)["ended"]
            .as_array()
            .is_some_and(|ended| ended.iter().any(|id| id == child))
    });
    let ended = position(&events, "agent.call.ended", |event| {
        event.subject.as_ref().map(|s| s.as_str()) == Some(subject.as_str())
    });
    assert!(
        released.first() < ended.first(),
        "the call settles once its child is released: {released:?} before {ended:?}"
    );
    (events, requests)
}

/// The maintainer's `analyze_code` from `typed-agents.md`, declared in a
/// module beside `ReviewResult`: a call returns a handle at once with the
/// submission's id, and awaiting it gives a `ReviewResult` equal to the
/// example completion decoded, from a child that completed with that JSON.
/// The docstring reaches the child as written, braces and all, and the
/// argument's text is only in the submission's manifest; the start event
/// names the module, the function and the file's digest, and the settled
/// event carries the child's usage.
#[tokio::test]
async fn the_maintainers_analyze_code_returns_a_review_result() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("review_fixture.py"), REVIEW).expect("write");
    std::fs::write(dir.path().join("review_fixture.json"), EXAMPLE).expect("write");
    std::fs::write(dir.path().join("review_skill.py"), REVIEW_SKILL).expect("write");
    let example = literal(&dir.path().join("review_fixture.json"));
    let mut tree = tree(
        "OUTRIG_TEST_TYPED_REVIEW",
        "",
        vec![
            (
                "ROLE reviewer",
                scripted(child_runs(
                    "c1",
                    &format!("import json\nawait runtime.complete(json.load(open({example})))"),
                )),
            ),
            (
                "",
                primary_waits(&format!(
                    r#"
                    import json, sys
                    sys.path.insert(0, {dir})
                    import review_skill
                    from review_fixture import ReviewResult
                    section = "diff --git a/src/net/retry.py b/src/net/retry.py\n+while True: {{retry}} and {{}}\n"
                    h = review_skill.analyze_code(section)
                    print(h.status, h.done())
                    result = await h
                    expected = outrig.schema.declare(ReviewResult).decode(json.load(open({example})))
                    print(type(result) is ReviewResult, result == expected,
                          result.notes['unbounded-retry-loop'].severity, h.status, h.done())
                    "#,
                    dir = literal(dir.path()),
                )),
            ),
        ],
    )
    .await;
    assert_eq!(round(&mut tree.session, "go").await, "done");
    let (events, requests) = one_call(tree, "c1", "review_skill", "analyze_code", "accepted").await;
    assert_eq!(
        printed(&requests, "p1"),
        "queued (child idle) False\nTrue True high accepted (child released) True\n"
    );
    let child = of_agent(&requests, "ROLE reviewer");
    let system = system_text(&child[0].body);
    assert!(
        system.contains(
            "    ROLE reviewer. Review one section of a unified diff for correctness and safety.\n\n\
             \x20   The section is available to you as the variable `section`. Report each\n\
             \x20   problem you find under a short problem-forward kebab-case id; {section}\n\
             \x20   and {} here are braces, not placeholders."
        ),
        "the docstring as written: {system}"
    );
    assert!(
        !system.contains("retry.py"),
        "no argument text in the instructions: {system}"
    );
    let opened = opening(child[0]);
    assert!(
        opened.contains("`section` (str): \"diff --git a/src/net/retry.py")
            && !opened.contains("pre-existing-issues"),
        "the manifest alone opens the submission: {opened}"
    );
    assert!(
        system.contains("pre-existing-issues") && system.contains("a `ReviewResult`"),
        "the result's schema is in the instructions: {system}"
    );
    let started = data(kind(&events, "agent.call.started", None)[0]);
    assert_eq!(started["digest"], sha256_hex(REVIEW_SKILL.as_bytes()));
    let settled = data(kind(&events, "agent.call.ended", None)[0]);
    assert!(
        settled["usage"]["input_tokens"]
            .as_u64()
            .is_some_and(|n| n >= 12),
        "the child's usage: {settled}"
    );
    let spawned = data(kind(&events, "agent.spawned", None)[0]);
    assert_eq!(spawned["name"], "analyze_code");
    assert_eq!(spawned["inputs"], json!([]));
}

/// The digest is of the source that declared the function: after the module's
/// file changes and is imported again, a call's start event carries another.
#[tokio::test]
async fn the_digest_follows_the_source_that_declared_the_function() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("work.py");
    std::fs::write(&path, WORK).expect("write");
    let changed = format!("{WORK}\n# changed since\n");
    let mut tree = tree(
        "OUTRIG_TEST_TYPED_DIGEST",
        "",
        vec![
            (
                "ROLE adder",
                serving("await runtime.complete(Total(total=sum(xs)))"),
            ),
            (
                "",
                primary_waits(&format!(
                    r#"
                    import importlib, sys
                    sys.path.insert(0, {dir})
                    import work
                    print((await work.add([1, 2])).total)
                    with open({path}, 'w') as f:
                        f.write({changed:?})
                    work = importlib.reload(work)
                    print((await work.add([3])).total)
                    "#,
                    dir = literal(dir.path()),
                    path = literal(&path),
                )),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (_, events, requests) = tree.end().await;
    assert_eq!(printed(&requests, "p1"), "3\n3\n");
    let digests: Vec<Value> = kind(&events, "agent.call.started", None)
        .into_iter()
        .map(|event| data(event)["digest"].clone())
        .collect();
    assert_eq!(
        digests,
        [
            json!(sha256_hex(WORK.as_bytes())),
            json!(sha256_hex(changed.as_bytes()))
        ]
    );
    for event in kind(&events, "agent.call.started", None) {
        assert_eq!(data(event)["module"], "work");
    }
}

/// A `gather` of three calls makes three children, each released as its call
/// settles, and a call whose child launched a child of its own leaves neither:
/// afterward the parent holds no child and no call.
#[tokio::test]
async fn a_gather_of_three_calls_makes_three_children_each_gone_once_settled() {
    let mut tree = tree(
        "OUTRIG_TEST_TYPED_GATHER",
        "",
        vec![
            (
                "ROLE leaf",
                serving("await runtime.complete(Total(total=n))"),
            ),
            (
                "ROLE nested",
                serving(
                    r#"
                    leaf = await runtime.spawn('leaf', prompt='ROLE leaf: answer n')
                    below = await leaf.submit({'n': n}, result=Total)
                    await runtime.complete(Total(total=below.total + 10))
                    "#,
                ),
            ),
            (
                "ROLE adder",
                serving("await runtime.complete(Total(total=sum(xs)))"),
            ),
            (
                "",
                primary_waits(
                    r#"
                    import __main__
                    @outrig.agent
                    async def add(xs: list[int]) -> Total:
                        "ROLE adder: add them up"
                    @outrig.agent
                    async def nested(n: int) -> Total:
                        "ROLE nested: ask a leaf for n"
                    totals = await asyncio.gather(add([1]), add([2, 3]), add([4, 5, 6]))
                    print([t.total for t in totals])
                    print((await nested(1)).total)
                    print(len(__main__._launching), sorted(c for c in __main__._kernels if c != 'primary'))
                    "#,
                ),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (_, events, requests) = tree.end().await;
    assert_eq!(printed(&requests, "p1"), "[1, 5, 15]\n11\n0 []\n");
    assert_eq!(
        kind(&events, "agent.spawned", None).len(),
        5,
        "three, the nested one, its leaf"
    );
    assert_eq!(kind(&events, "agent.call.started", None).len(), 4);
    assert_eq!(kind(&events, "agent.call.ended", None).len(), 4);
    let releases = kind(&events, "agent.released", Some("agent/primary"));
    assert_eq!(releases.len(), 4, "one release per call");
    let ended: Vec<usize> = releases
        .iter()
        .map(|event| data(event)["ended"].as_array().map_or(0, Vec::len))
        .collect();
    assert_eq!(
        ended.iter().sum::<usize>(),
        5,
        "the nested call's release ended its leaf too: {ended:?}"
    );
    for n in 1..=5 {
        assert_eq!(
            kind(&events, "agent.stopped", Some(&format!("agent/c{n}"))).len(),
            1,
            "c{n} is gone"
        );
    }
}

/// A call releases its child as its submission is accepted, while the round
/// that completed it is still running: whichever ends first, the call's
/// execution or the release, the round ends rather than being dropped. Five
/// calls, since the two race. Each child records its round as completed,
/// stopped on the accepted submission, with the call that completed it
/// committed as it returned, and sends no model call after the answer.
#[tokio::test]
async fn a_typed_calls_round_ends_when_its_submission_is_accepted() {
    let mut tree = tree(
        "OUTRIG_TEST_TYPED_ROUND_ENDS",
        "",
        vec![
            (
                "ROLE adder",
                serving("await runtime.complete(Total(total=sum(xs)))"),
            ),
            (
                "",
                primary_waits(
                    r#"
                    @outrig.agent
                    async def add(xs: list[int]) -> Total:
                        "ROLE adder: add them up"
                    totals = await asyncio.gather(*[add([n]) for n in range(5)])
                    print([t.total for t in totals])
                    "#,
                ),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (_, events, requests) = tree.end().await;
    assert_eq!(printed(&requests, "p1"), "[0, 1, 2, 3, 4]\n");
    assert_eq!(
        of_agent(&requests, "ROLE adder").len(),
        5,
        "one model call per child: none to speak after completing"
    );
    for n in 1..=5 {
        let subject = format!("agent/c{n}");
        let subject = subject.as_str();
        let rounds = kind(&events, "model.round.completed", Some(subject));
        assert_eq!(rounds.len(), 1, "{subject}");
        let stopped = data(rounds[0])["stopped"].clone();
        assert_eq!(
            stopped["kind"], "accepted",
            "{subject} stopped on {stopped}"
        );
        assert!(
            kind(&events, "model.round.dropped", Some(subject)).is_empty(),
            "{subject}'s round was not dropped"
        );
        for turn in kind(&events, "turn.committed", Some(subject)) {
            let turn = data(turn);
            assert_eq!(turn["incomplete"], false, "{subject}: {turn}");
            assert!(
                !turn["messages"].to_string().contains("had not returned"),
                "{subject}: {turn}"
            );
        }
        let settled = position(&events, "agent.request.ended", |event| {
            event.subject.as_ref().map(|s| s.as_str()) == Some(subject)
        });
        let calls = position(&events, "model.call", |event| {
            event.subject.as_ref().map(|s| s.as_str()) == Some(subject)
        });
        assert!(
            calls.iter().all(|call| *call < settled[0]),
            "{subject} made a model call after its answer: {calls:?} after {settled:?}"
        );
    }
}

/// A child that ends its submission's round, the round asking for the result and the warning
/// round without completing has the call cancelled, saying so: the mock gets no fourth call, no
/// answer was counted, and the child is released.
#[tokio::test]
async fn a_child_that_never_completes_has_the_call_cancelled() {
    let mut tree = tree(
        "OUTRIG_TEST_TYPED_ONE_SHOT",
        "",
        vec![
            (
                "ROLE stubborn",
                scripted(vec![
                    text_reply("I will not complete it"),
                    text_reply("Still not"),
                ]),
            ),
            (
                "",
                primary_waits(
                    r#"
                    @outrig.agent
                    async def stubborn(n: int) -> Total:
                        "ROLE stubborn: never completes"
                    h = stubborn(1)
                    try:
                        await h
                    except outrig.AgentError as e:
                        print(type(e).__name__, 'without completing it' in str(e), h.status)
                    "#,
                ),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (events, requests) = one_call(
        tree,
        "c1",
        "outrig_session_primary",
        "stubborn",
        "cancelled",
    )
    .await;
    assert_eq!(
        printed(&requests, "p1"),
        "RequestCancelled True failed: cancelled (child released)\n"
    );
    let child = of_agent(&requests, "ROLE stubborn");
    assert_eq!(child.len(), 3, "no fourth call");
    let warning = opening(child[2]);
    assert!(
        warning.contains("your last two rounds ended without completing it")
            && warning.contains("`await runtime.fail(message)`"),
        "{warning}"
    );
    assert!(kind(&events, "agent.request.invalid", None).is_empty());
    assert_eq!(
        data(kind(&events, "agent.request.ended", None)[0])["outcome"],
        "cancelled"
    );
}

/// A call's child that cannot complete it says so with `runtime.fail`: the call fails with
/// `AgentRequestFailed` carrying its message, at once, and the child is released.
#[tokio::test]
async fn a_child_that_cannot_complete_fails_the_call_saying_why() {
    let mut tree = tree(
        "OUTRIG_TEST_TYPED_FAIL",
        "",
        vec![
            (
                "ROLE unable",
                scripted(child_runs(
                    "c1",
                    "await runtime.fail('there is no such country')",
                )),
            ),
            (
                "",
                primary_waits(
                    r#"
                    @outrig.agent
                    async def unable(n: int) -> Total:
                        "ROLE unable: cannot do it"
                    h = unable(1)
                    try:
                        await h
                    except outrig.AgentRequestFailed as e:
                        print(e.message, h.status)
                    "#,
                ),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (_, requests) = one_call(tree, "c1", "outrig_session_primary", "unable", "failed").await;
    assert_eq!(
        printed(&requests, "p1"),
        "there is no such country failed: failed (child released)\n"
    );
    let system = system_text(&of_agent(&requests, "ROLE unable")[0].body);
    assert!(
        system.contains("A call you cannot complete you end with `await runtime.fail(message)`"),
        "{system}"
    );
}

/// With the session at `children-max`, a call's handle settles
/// `AgentLimitReached` at once with no spawn for it; releasing a child lets
/// the next call run.
#[tokio::test]
async fn a_call_past_children_max_fails_at_once_and_a_release_makes_room() {
    let mut tree = tree(
        "OUTRIG_TEST_TYPED_LIMIT",
        "children-max = 1",
        vec![
            (
                "ROLE adder",
                serving("await runtime.complete(Total(total=sum(xs)))"),
            ),
            (
                "",
                primary_waits(
                    r#"
                    @outrig.agent
                    async def add(xs: list[int]) -> Total:
                        "ROLE adder: add them up"
                    holder = await runtime.spawn('holder', prompt='ROLE holder: wait')
                    h = add([1])
                    try:
                        await h
                    except outrig.AgentLimitReached as e:
                        print('limit', h.status, 'children-max' in str(e))
                    await runtime.release([holder])
                    print((await add([1, 2])).total)
                    "#,
                ),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (_, events, requests) = tree.end().await;
    assert_eq!(
        printed(&requests, "p1"),
        "limit failed: limit (child released) True\n3\n"
    );
    assert_eq!(
        kind(&events, "agent.spawned", None).len(),
        2,
        "the holder and the second call's"
    );
    assert_eq!(
        kind(&events, "agent.call.started", None).len(),
        1,
        "the refused call began nothing"
    );
}

/// `model=` names a configured model or alias, which the child's calls go to;
/// an unknown name fails the call with the configured names listed.
#[tokio::test]
async fn model_names_a_configured_model_and_an_unknown_one_fails_the_call() {
    let mut tree = tree(
        "OUTRIG_TEST_TYPED_MODEL",
        "[models.haiku]\nprovider = \"claude\"\nidentifier = \"mock-haiku\"\n\n\
         [models.quick]\nalias = [\"haiku\"]\n",
        vec![
            (
                "ROLE quick",
                serving("await runtime.complete(Total(total=n))"),
            ),
            (
                "",
                primary_waits(
                    r#"
                    @outrig.agent(model='quick')
                    async def quick(n: int) -> Total:
                        "ROLE quick: answer with n"
                    @outrig.agent(model='nope')
                    async def nowhere(n: int) -> Total:
                        "ROLE nowhere"
                    print((await quick(7)).total)
                    h = nowhere(1)
                    try:
                        await h
                    except ValueError as e:
                        print(e)
                    print(h.status)
                    "#,
                ),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (_, events, requests) = tree.end().await;
    let said = printed(&requests, "p1");
    assert!(
        said.starts_with("7\n")
            && said.contains("\"nope\"")
            && said.contains("Configured models: fast, haiku, quick, sonnet")
            && said.ends_with("failed: failed (child released)\n"),
        "{said}"
    );
    assert!(
        of_agent(&requests, "ROLE quick")
            .iter()
            .all(|request| request.body["model"] == "mock-haiku")
    );
    let spawned = kind(&events, "agent.spawned", None);
    assert_eq!(spawned.len(), 1);
    assert_eq!(data(spawned[0])["model"], "quick");
}

/// A waiter cancelled while it awaits a call's handle leaves the work to
/// settle, and a new await gives the result; `h.cancel()` cancels the call,
/// whose handle reads cancelled at once, and releases its child.
#[tokio::test]
async fn a_cancelled_waiter_leaves_the_call_running_and_cancel_releases_the_child() {
    let flag = Flag::new();
    let started = Flag::new();
    let mut tree = tree(
        "OUTRIG_TEST_TYPED_CANCEL",
        "",
        vec![
            (
                "ROLE patient",
                scripted(child_runs(
                    "c1",
                    &format!(
                        r#"
                        import os
                        while not os.path.exists({flag}):
                            await asyncio.sleep(0.01)
                        await runtime.complete(Total(total=sum(xs)))
                        "#,
                        flag = flag.py()
                    ),
                )),
            ),
            (
                "ROLE sleeper",
                scripted(child_runs(
                    "s1",
                    &format!(
                        "open({started}, 'w').close()\nawait asyncio.sleep(3600)",
                        started = started.py()
                    ),
                )),
            ),
            (
                "",
                primary_waits(&format!(
                    r#"
                    @outrig.agent
                    async def patient(xs: list[int]) -> Total:
                        "ROLE patient: wait, then add"
                    @outrig.agent
                    async def sleeper(n: int) -> Total:
                        "ROLE sleeper: never answers"
                    h = patient([1, 2])
                    await until(lambda: h.status.state == 'running')
                    waiter = asyncio.ensure_future(asyncio.wait({{h.future}}))
                    await asyncio.sleep(0.05)
                    waiter.cancel()
                    try:
                        await asyncio.wait_for(h, 0.05)
                    except asyncio.TimeoutError:
                        print('gave up', h.done(), h.status)
                    open({flag}, 'w').close()
                    print((await h).total, h.status)
                    s = sleeper(1)
                    await until(lambda: os.path.exists({started}))
                    print(s.cancel(), s.done(), s.status)
                    try:
                        await s
                    except outrig.RequestCancelled:
                        print('cancelled', s.status)
                    "#,
                    flag = flag.py(),
                    started = started.py(),
                )),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (_, events, requests) = tree.end().await;
    assert_eq!(
        printed(&requests, "p1"),
        "gave up False running (child running)\n\
         3 accepted (child released)\n\
         True True failed: cancelled (child running)\n\
         cancelled failed: cancelled (child running)\n",
        "a status is fixed as the call ends"
    );
    let cancelled = kind(&events, "agent.request.cancelled", Some("agent/c2"));
    assert_eq!(cancelled.len(), 1);
    assert_eq!(data(cancelled[0])["received"], true);
    let settled: Vec<Value> = kind(&events, "agent.call.ended", None)
        .into_iter()
        .map(|event| data(event)["outcome"].clone())
        .collect();
    assert_eq!(settled, ["accepted", "cancelled"]);
    assert_eq!(
        kind(&events, "agent.released", Some("agent/primary")).len(),
        2
    );
}

/// A call nobody awaits still runs: after the round that made it has ended,
/// its child completes, the call settles, and the child is released, with
/// no await anywhere.
#[tokio::test]
async fn a_call_never_awaited_still_runs_and_releases_its_child() {
    let mut tree = tree(
        "OUTRIG_TEST_TYPED_UNAWAITED",
        "",
        vec![
            (
                "ROLE adder",
                serving("await runtime.complete(Total(total=sum(xs)))"),
            ),
            (
                "",
                primary_waits(
                    r#"
                    @outrig.agent
                    async def add(xs: list[int]) -> Total:
                        "ROLE adder: add them up"
                    add([1, 2, 3])
                    print('sent')
                    "#,
                ),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    tree.seen("agent.call.ended", 1).await;
    let (events, requests) =
        one_call(tree, "c1", "outrig_session_primary", "add", "accepted").await;
    assert_eq!(printed(&requests, "p1"), "sent\n");
    assert_eq!(kind(&events, "agent.spawned", None).len(), 1);
    assert_eq!(
        data(kind(&events, "agent.request.ended", None)[0])["outcome"],
        "accepted"
    );
    assert_eq!(
        kind(&events, "agent.released", Some("agent/primary")).len(),
        1
    );
    assert_eq!(kind(&events, "agent.stopped", Some("agent/c1")).len(), 1);
}

/// `validate=` runs once per answer: one that rejects the first completion is
/// called twice, the second completion is accepted, and the child's execution
/// before the first attempt ran once.
#[tokio::test]
async fn the_validator_runs_once_per_attempt() {
    let mut tree = tree(
        "OUTRIG_TEST_TYPED_VALIDATE",
        "",
        vec![
            (
                "ROLE checked",
                scripted(child_runs(
                    "c1",
                    &py(r#"
                        n = sum(xs)
                        try:
                            await runtime.complete(Total(total=n + 1))
                        except ValueError as e:
                            print('rejected:', '$: total 4 is not the sum of [1, 2]' in str(e))
                        await runtime.complete(Total(total=n))
                        "#),
                )),
            ),
            (
                "",
                primary_waits(
                    r#"
                    checks = []
                    def policy(result, xs):
                        checks.append(result.total)
                        return [] if result.total == sum(xs) else [f'total {result.total} is not the sum of {xs}']
                    @outrig.agent(validate=policy)
                    async def checked(xs: list[int]) -> Total:
                        "ROLE checked: add them up"
                    print((await checked([1, 2])).total, checks)
                    "#,
                ),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (events, requests) =
        one_call(tree, "c1", "outrig_session_primary", "checked", "accepted").await;
    assert_eq!(printed(&requests, "p1"), "3 [4, 3]\n");
    let invalid = kind(&events, "agent.request.invalid", None);
    assert_eq!(invalid.len(), 1);
    assert_eq!(
        data(invalid[0])["problems"],
        json!(["$: total 4 is not the sum of [1, 2]"])
    );
    assert_eq!(kind(&events, "agent.request.replied", None).len(), 2);
    assert_eq!(
        kind(&events, "exec.submitted", Some("agent/c1")).len(),
        1,
        "the child's one execution ran once"
    );
    let outputs: Vec<String> = kind(&events, "exec.completed", Some("agent/c1"))
        .into_iter()
        .map(|event| {
            data(event)["output"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(outputs, ["rejected: True\n"]);
    assert!(
        primary(&requests).len() >= 2,
        "the primary's call and the result after"
    );
}

/// A persistent child's new opening may share a user message with the previous tool result.
/// Do not mistake that merged message for a trailing call of the previous round.
fn persistent_serving(source: &str) -> super::mock_http::Responder {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let next = Arc::new(AtomicUsize::new(0));
    let source = py(source);
    Arc::new(move |request| {
        let response = if super::children_tests::after_result(request)
            && !opening(request).contains("[outrig]")
        {
            text_reply("ended")
        } else {
            let id = next.fetch_add(1, Ordering::SeqCst);
            super::mock_http::submit(&format!("resident-{id}"), &source)
        };
        Box::pin(async move { response })
    })
}

/// A declaration owns one resident per calling agent, not one per call. Its normal submission
/// queue serializes even gather; the namespace and all five history rounds survive until release.
#[tokio::test]
async fn five_persistent_calls_share_one_child_and_keep_their_history() {
    let mut tree = tree(
        "OUTRIG_TEST_PERSISTENT_FIVE",
        "children-max = 1",
        vec![
            (
                "ROLE resident",
                persistent_serving("seen = globals().get('seen', []) + [n]\nawait runtime.complete(seen)"),
            ),
            (
                "",
                primary_waits(
                    r#"
                @outrig.agent(persistent=True, model="fast")
                async def remember(n: int) -> list[int]:
                    "ROLE resident: remember the arguments in order"
                await remember.release()
                async with remember as same:
                    print(same is remember)
                    print(await asyncio.gather(*(remember(n) for n in range(5))))
                    import __main__
                    await until(lambda: len({t.round for t in __main__._kernels['c1'].history.turns}) == 5)
                    print(sorted({t.round for t in __main__._kernels['c1'].history.turns}))
                await remember.release()
            "#,
                ),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (_, events, requests) = tree.end().await;
    assert_eq!(
        printed(&requests, "p1"),
        "True\n[[0], [0, 1], [0, 1, 2], [0, 1, 2, 3], [0, 1, 2, 3, 4]]\n[1, 2, 3, 4, 5]\n"
    );
    assert_eq!(kind(&events, "agent.spawned", None).len(), 1);
    assert_eq!(
        kind(&events, "agent.request.sent", Some("agent/c1")).len(),
        5
    );
    assert_eq!(
        kind(&events, "agent.call.started", Some("agent/c1")).len(),
        5
    );
    assert_eq!(kind(&events, "agent.call.ended", Some("agent/c1")).len(), 5);
    assert_eq!(kind(&events, "agent.released", None).len(), 1);
    let child = of_agent(&requests, "ROLE resident");
    assert_eq!(child.len(), 5, "one model request per accepted submission");
    for request in child {
        let prompt = system_text(&request.body);
        assert!(
            prompt.contains("keeping your namespace and history"),
            "{prompt}"
        );
        assert!(prompt.contains("rebinding every argument"), "{prompt}");
        assert_eq!(prompt.matches("ROLE resident").count(), 1);
    }
}

/// Releasing frees capacity and the next call explicitly starts a fresh context. An idle
/// resident is never evicted to accommodate another declaration.
#[tokio::test]
async fn persistent_release_frees_capacity_and_the_next_call_starts_fresh() {
    let mut tree = tree(
        "OUTRIG_TEST_PERSISTENT_RELEASE",
        "children-max = 1",
        vec![
            (
                "ROLE resident",
                persistent_serving(
                    "count = globals().get('count', 0) + 1\nawait runtime.complete(count)",
                ),
            ),
            (
                "",
                primary_waits(
                    r#"
                @outrig.agent(persistent=True)
                async def count() -> int:
                    "ROLE resident: count calls"
                @outrig.agent
                async def other() -> int:
                    "ROLE resident: another declaration"
                print(await count())
                try:
                    await other()
                except outrig.AgentLimitReached:
                    print('resident kept')
                print(await count())
                await asyncio.gather(count.release(), count.release())
                print(await other())
                print(await count())
                await count.release()
            "#,
                ),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (_, events, requests) = tree.end().await;
    assert_eq!(printed(&requests, "p1"), "1\nresident kept\n2\n1\n1\n");
    assert_eq!(kind(&events, "agent.spawned", None).len(), 3);
    assert_eq!(kind(&events, "agent.released", None).len(), 3);
    let ended = kind(&events, "agent.call.ended", Some("agent/c1"));
    assert_eq!(ended.len(), 2);
    assert_eq!(
        data(ended[0])["usage"],
        data(ended[1])["usage"],
        "each call reports its own spend, not the cumulative resident total"
    );
}

/// Request-local failures, including the caller's validator, do not dispose of the resident.
#[tokio::test]
async fn persistent_calls_survive_rejection_failure_and_validator_exceptions() {
    let mut tree = tree(
        "OUTRIG_TEST_PERSISTENT_FAILURES",
        "",
        vec![
            (
                "ROLE resident",
                persistent_serving(
                    r#"
                import outrig
                count = globals().get('count', 0) + 1
                if n == 0:
                    await runtime.fail('cannot do it')
                elif n == 1:
                    for _ in range(3):
                        try:
                            await runtime.complete('wrong type')
                        except outrig.schema.DecodeError:
                            pass
                else:
                    await runtime.complete(count)
            "#,
                ),
            ),
            (
                "",
                primary_waits(
                    r#"
                def check(result, *, n):
                    if n == 2:
                        raise ValueError('validator broke')
                    return []
                @outrig.agent(persistent=True, validate=check)
                async def count(n: int) -> int:
                    "ROLE resident: count calls"
                for n in range(4):
                    try:
                        print(await count(n))
                    except Exception as e:
                        print(type(e).__name__)
                await count.release()
            "#,
                ),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (_, events, requests) = tree.end().await;
    assert_eq!(
        printed(&requests, "p1"),
        "AgentRequestFailed\nCompletionRejected\nValueError\n4\n"
    );
    assert_eq!(kind(&events, "agent.spawned", None).len(), 1);
    assert_eq!(
        kind(&events, "agent.request.sent", Some("agent/c1")).len(),
        4
    );
    assert_eq!(kind(&events, "agent.released", None).len(), 1);
}

/// Cancelling one queued or running submission leaves its neighbors and the resident intact.
/// A cancelled waiter is only a waiter; requests-max still bounds admission on the shared child.
#[tokio::test]
async fn persistent_cancellation_and_request_limits_do_not_replace_the_child() {
    let started = Flag::new();
    let resume = Flag::new();
    let mut tree = tree(
        "OUTRIG_TEST_PERSISTENT_CANCEL",
        "requests-max = 2",
        vec![
            (
                "ROLE resident",
                persistent_serving(&format!(
                    r#"
                import os
                if n == 0:
                    open({started}, 'w').close()
                    while not os.path.exists({resume}):
                        await asyncio.sleep(0.01)
                await runtime.complete(n)
            "#,
                    started = started.py(),
                    resume = resume.py()
                )),
            ),
            (
                "",
                primary_waits(&format!(
                    r#"
                @outrig.agent(persistent=True)
                async def f(n: int) -> int:
                    "ROLE resident: answer n"
                early = f(-1)
                early.cancel()
                try:
                    await early
                except outrig.RequestCancelled:
                    print('before launch')
                running = f(0)
                await until(lambda: os.path.exists({started}))
                queued = f(1)
                try:
                    await f(2)
                except outrig.AgentLimitReached:
                    print('queue full')
                waiter = asyncio.ensure_future(running)
                await asyncio.sleep(0)
                waiter.cancel()
                try:
                    await waiter
                except asyncio.CancelledError:
                    print('waiter only', running.done())
                queued.cancel()
                running.cancel()
                open({resume}, 'w').close()
                for h in (running, queued):
                    try:
                        await h
                    except outrig.RequestCancelled:
                        print('cancelled')
                print(await f(3))
                await f.release()
            "#,
                    started = started.py(),
                    resume = resume.py()
                )),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (_, events, requests) = tree.end().await;
    assert_eq!(
        printed(&requests, "p1"),
        "before launch\nqueue full\nwaiter only False\ncancelled\ncancelled\n3\n"
    );
    assert_eq!(kind(&events, "agent.spawned", None).len(), 1);
    assert_eq!(
        kind(&events, "agent.request.sent", Some("agent/c1")).len(),
        3
    );
    assert_eq!(kind(&events, "agent.released", None).len(), 1);
}

/// An unawaited handle still runs. No explicit release is necessary for session close to end
/// the resident kernel; one declaration's failures do not interfere with that backstop.
#[tokio::test]
async fn a_persistent_child_is_closed_with_its_session() {
    let mut tree = tree(
        "OUTRIG_TEST_PERSISTENT_CLOSE",
        "",
        vec![
            (
                "ROLE resident",
                persistent_serving("await runtime.complete(n)"),
            ),
            (
                "",
                primary_waits(
                    r#"
                @outrig.agent(persistent=True)
                async def f(n: int) -> int:
                    "ROLE resident: answer n"
                h = f(7)
                await until(h.done)
                print(h.result())
            "#,
                ),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (report, events, requests) = tree.end().await;
    assert_eq!(printed(&requests, "p1"), "7\n");
    assert_eq!(kind(&events, "agent.spawned", None).len(), 1);
    // The session shutdown report is exercised by Tree::end; there was no per-call release.
    assert!(
        kind(&events, "agent.released", None).is_empty(),
        "{report:?}"
    );
}

/// Python's import cache shares the declaration object, but each calling kernel has its own
/// child, queue and release. Releasing one parent's function never releases the other's.
#[tokio::test]
async fn a_shared_persistent_declaration_has_one_child_per_calling_kernel() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("resident_skill.py"),
        r#"
import outrig
@outrig.agent(persistent=True)
async def count() -> int:
    "ROLE resident: count calls"
"#,
    )
    .expect("write module");
    let mut tree = tree(
        "OUTRIG_TEST_PERSISTENT_KERNELS",
        "",
        vec![
            (
                "ROLE resident",
                persistent_serving(
                    "count = globals().get('count', 0) + 1\nawait runtime.complete(count)",
                ),
            ),
            (
                "ROLE caller",
                persistent_serving(&format!(
                    r#"
                import sys
                sys.path.insert(0, {dir})
                from resident_skill import count
                async with count:
                    values = [await count(), await count()]
                await runtime.complete(values)
            "#,
                    dir = literal(dir.path())
                )),
            ),
            (
                "",
                primary_waits(
                    r#"
                @outrig.agent
                async def caller() -> list[int]:
                    "ROLE caller: use the shared declaration"
                print(await asyncio.gather(caller(), caller()))
            "#,
                ),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (_, events, requests) = tree.end().await;
    assert_eq!(printed(&requests, "p1"), "[[1, 2], [1, 2]]\n");
    assert_eq!(kind(&events, "agent.spawned", None).len(), 4);
    assert_eq!(kind(&events, "agent.released", None).len(), 4);
}

/// The explicit API and the decorator share the same queue. Completion ends the current round
/// before any later input is assigned, with no trailing model request against the old bindings.
#[tokio::test]
async fn queued_explicit_submissions_make_one_model_request_each() {
    let mut tree = tree(
        "OUTRIG_TEST_QUEUED_WORK_ROUNDS",
        "",
        vec![
            (
                "ROLE queued",
                persistent_serving("await runtime.complete(n)"),
            ),
            (
                "",
                primary_waits(
                    r#"
                child = await runtime.spawn('queued', prompt='ROLE queued: answer n')
                hs = [child.submit({'n': n}, result=int) for n in range(5)]
                print(await asyncio.gather(*hs))
                await runtime.release([child])
            "#,
                ),
            ),
        ],
    )
    .await;
    round(&mut tree.session, "go").await;
    let (_, events, requests) = tree.end().await;
    assert_eq!(printed(&requests, "p1"), "[0, 1, 2, 3, 4]\n");
    assert_eq!(of_agent(&requests, "ROLE queued").len(), 5);
    let sent = kind(&events, "agent.request.sent", Some("agent/c1"));
    let rounds = kind(&events, "model.round.completed", Some("agent/c1"));
    assert_eq!(rounds.len(), 5);
    for (sent, round) in sent.iter().zip(rounds) {
        assert_eq!(
            data(round)["stopped"],
            json!({"kind": "accepted", "submission": data(sent)["request"]})
        );
    }
}

/// Cancellation can settle the handle before the provider returns usage. The event must wait
/// for that already-sent attempt, both with a resident and with the default release-on-settlement.
#[tokio::test]
async fn cancelled_typed_calls_include_in_flight_model_usage() {
    use std::sync::atomic::{AtomicBool, Ordering};
    for persistent in [false, true] {
        let arrived = Flag::new();
        let resume = Flag::new();
        let first = Arc::new(AtomicBool::new(true));
        let rest = persistent_serving("await runtime.complete(n)");
        let arrived_file = arrived.path().to_path_buf();
        let resume_file = resume.path().to_path_buf();
        let responder: super::mock_http::Responder = Arc::new(move |request| {
            if first.swap(false, Ordering::SeqCst) {
                std::fs::write(&arrived_file, "").expect("provider arrived");
                let resume = resume_file.clone();
                Box::pin(async move {
                    crate::python::testing::until("release the provider reply", || resume.exists())
                        .await;
                    text_reply("the cancelled request's late answer")
                })
            } else {
                rest(request)
            }
        });
        let mut tree = tree(
            "OUTRIG_TEST_CANCELLED_TYPED_USAGE",
            "",
            vec![
                ("ROLE late", responder),
                (
                    "",
                    primary_waits(&format!(
                        r#"
                    @outrig.agent(persistent={persistent})
                    async def f(n: int) -> int:
                        'ROLE late: answer n'
                    h = f(1)
                    await until(lambda: os.path.exists({arrived}))
                    print(h.cancel())
                    try:
                        await h
                    except outrig.RequestCancelled:
                        print('cancelled')
                    print(await f(2))
                    if {persistent}:
                        await f.release()
                "#,
                        persistent = if persistent { "True" } else { "False" },
                        arrived = arrived.py(),
                    )),
                ),
            ],
        )
        .await;
        let seen = Arc::clone(&tree.events);
        tokio::join!(round(&mut tree.session, "go"), async {
            crate::python::testing::until("the host recorded cancellation", || {
                kind(&seen.lock().expect("events"), "agent.request.ended", None)
                    .iter()
                    .any(|event| data(event)["outcome"] == "cancelled")
            })
            .await;
            resume.raise();
        });
        let (_, events, requests) = tree.end().await;
        assert_eq!(printed(&requests, "p1"), "True\ncancelled\n2\n");
        let ended = kind(&events, "agent.call.ended", None);
        assert_eq!(ended.len(), 2);
        for event in ended {
            assert_eq!(
                data(event)["usage"]["total_tokens"],
                19,
                "persistent={persistent}: {:?}",
                data(event)
            );
        }
        let cancelled = position(&events, "agent.request.ended", |event| {
            data(event)["outcome"] == "cancelled"
        })[0];
        let billed = position(&events, "model.attempt", |event| {
            event
                .subject
                .as_ref()
                .is_some_and(|s| s.as_str() == "agent/c1")
        })[0];
        let reported = position(&events, "agent.call.ended", |event| {
            data(event)["outcome"] == "cancelled"
        })[0];
        assert!(
            cancelled < billed && billed < reported,
            "the cancelled attempt's usage arrives later"
        );
    }
}
