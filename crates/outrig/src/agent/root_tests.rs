//! Roots the session's owner constructs, end to end: a Rust owner of a session with no primary
//! agent names a class of its application code, the arguments to construct it with and a
//! model; the class is constructed in a kernel of its own, where the instance is `self`, and
//! the owner holds a handle. Each root's rounds run against the routed mock provider, on the
//! host's interpreter, and are opened by its own runner, never by the owner.
//!
//! The mock routes each root by a marker its class's docstring carries. A root's first round is
//! its orienting round, which the mock answers with text unless a test says otherwise.

use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::json;

use super::children_tests::{
    Hold, Tree, Watch, child_runs, data, exec_outputs, held, kind, of_agent, opening, primary_runs,
    printed, serving, tree_built, tree_watched,
};
use super::instance_tests::{launching, ready_then};
use super::mock_http;
use super::mock_http::{RecordedRequest, Responder, scripted, submit, system_text, text_reply};
use super::{orientation, runner};
use crate::harness::event::RequestEnd;
use crate::harness::services_tests::Fixture;
use crate::harness::skills::DirectorySource;
use crate::harness::{
    ApplicationSpec, Argument, AssessOptions, ConstructSpec, Facility, Fact, RootError, RootHandle,
    Service, SessionBuilder, SessionError, Verdict,
};
use crate::python::testing::{Flag, pip_env, py, wheel_links, within};

/// The application's `review.agents`: the classes the tests construct.
const AGENTS: &str = r#"
import asyncio
import dataclasses
import time
import outrig


@dataclasses.dataclass(frozen=True)
class Task:
    title: str
    priority: int


@dataclasses.dataclass(frozen=True)
class Verdict:
    path: str
    ok: bool


class Planner(outrig.Agent):
    """ROLE root-planner."""

    def __init__(self):
        super().__init__()
        self.saved_runtime = outrig.runtime._kernel.runtime
        self.saved_plans = outrig.runtime.plans

    @outrig.agent
    async def inspect(self, question: str) -> str:
        """Inspect the plans retained by the constructor."""
        ...


class InitializingPlanner(Planner):
    """ROLE initializing-planner."""

    def __init__(self):
        super().__init__()
        loop = asyncio.get_running_loop()
        previous = loop.get_task_factory()
        loop.set_task_factory(asyncio.eager_task_factory)
        try:
            # Send the owning-kernel write before the constructor returns its manifest.
            self.created = asyncio.create_task(outrig.runtime.plans.create(
                "constructor intent", id="initial", items=["constructor item"]))
        finally:
            loop.set_task_factory(previous)


class Reviewer(outrig.Agent):
    """ROLE reviewer. You review the files your facilities reach."""

    def __init__(self, task, facilities=None, *, model=None):
        super().__init__(facilities=facilities, model=model)
        self._task = task
        print("constructing", type(self).__name__)

    def describe(self):
        return "a reviewer"

    def assess(self):
        return {"index": "stale"}

    @outrig.agent
    async def review(self, path: str) -> Verdict:
        """Review the file at `path`."""
        ...


# A reserved base method cannot be declared as a request channel.
try:
    class InvalidAssessment(outrig.Agent):
        """ROLE invalid assessment."""

        @outrig.agent
        async def assess(self, value: str) -> str:
            """The base method, not a request channel."""
            ...
except TypeError as exc:
    assert "cannot be named 'assess'" in str(exc), str(exc)
else:
    raise AssertionError("assess was accepted as a request channel")


class RestoredReviewer(Reviewer):
    """ROLE restored-reviewer. A fresh constructor reads restored JSON, not old objects."""

    def __init__(self, task, entered=None, release=None):
        super().__init__(task)
        assert outrig.runtime.continuation.restored['ticket'] == {'upload': 'u-42'}
        self.restored_ticket = outrig.runtime.continuation.restored['ticket']
        if entered is not None:
            from pathlib import Path
            Path(entered).write_text('entered')
            end = time.monotonic() + 10
            while not Path(release).exists():
                if time.monotonic() > end:
                    raise TimeoutError('resumed constructor was not released')
                time.sleep(0.005)


class AssessmentSlow(Reviewer):
    """ROLE assessment slow. The optional hook does not answer at once."""

    async def assess(self):
        await asyncio.sleep(1)
        return {"index": "late"}


class AssessmentRetry(Reviewer):
    """ROLE assessment retry. Encoding needs the interpreter's memory reserve."""

    def assess(self):
        import sys
        machine = sys.modules["__main__"]
        original = machine._refuse_long
        def once(*args, **kwargs):
            machine._refuse_long = original
            raise MemoryError("one attempted encoding")
        machine._refuse_long = once
        self.assess_calls = getattr(self, "assess_calls", 0) + 1
        return {"index": self.assess_calls}


class AssessmentLarge(Reviewer):
    """ROLE assessment large. The hook's JSON escaping crosses the reply limit."""

    def assess(self):
        return {"index": "€" * 3_000_000}


class AssessmentBrokenMessage(Reviewer):
    """ROLE assessment broken message. The hook's exception cannot be formatted."""

    def assess(self):
        class Broken(Exception):
            def __str__(self):
                raise RuntimeError("cannot format")
        raise Broken()


class AssessmentInvalid(Reviewer):
    """ROLE assessment invalid. The hook returns data outside the serializable subset."""

    def assess(self):
        return object()


class AssessmentRaising(Reviewer):
    """ROLE assessment raising. The optional hook raises."""

    def assess(self):
        raise ValueError("bad index")


class Holder(outrig.Agent):
    """ROLE holder. You hold a task, and no request reaches you."""

    def __init__(self, task):
        super().__init__()
        self.task = task

    def summary(self):
        return f"holding {self.task.title} at {self.task.priority}"


class Briefed(outrig.Agent):
    """ROLE briefed. You review the task you hold."""

    def __init__(self, task):
        super().__init__()
        self._task = task

    def __outrig_instructions__(self):
        return [outrig.Section(
            "Task", f"Review {self._task.title} at priority {self._task.priority}.")]


class Advised(Reviewer):
    """ROLE advised. You review the files your task names."""

    def __outrig_instructions__(self):
        return [outrig.Section("Task", f"Review {self._task.title}.")]


class Raising(outrig.Agent):
    """ROLE raising. You are never constructed."""

    def __init__(self):
        super().__init__()
        raise ValueError("no task today")

    @outrig.agent
    async def review(self, path: str) -> str:
        """Review it."""
        ...


class PreparationFailure(outrig.Agent):
    """ROLE preparation failure. A constructor that waits, then raises."""

    def __init__(self, entered, release):
        super().__init__()
        from pathlib import Path
        Path(entered).write_text('entered')
        end = time.monotonic() + 10
        while not Path(release).exists():
            if time.monotonic() > end:
                raise TimeoutError('test constructor was not released')
            time.sleep(0.005)
        raise ValueError('deliberate preparation constructor failure')


class Slow(outrig.Agent):
    """ROLE slow. Your constructor waits on the task."""

    def __init__(self, svc, secs=30):
        super().__init__()
        svc.sleep_honoring(secs=secs)

    @outrig.agent
    async def review(self, path: str) -> str:
        """Review it."""
        ...


class Big(outrig.Agent):
    """ROLE big. You answer with large numbers."""

    def __init__(self):
        super().__init__()

    @outrig.agent
    async def count(self, n: int) -> int:
        """Count past it."""
        ...


class Tally(outrig.Agent):
    """ROLE tally. You answer with tallies."""

    @outrig.agent
    async def tally(self, n: int) -> dict[str, list[int]]:
        """Tally it."""
        ...


class Nested(outrig.Agent):
    """ROLE nested. A constructor that failed made you."""

    @outrig.agent
    async def ping(self, x: str) -> str:
        """Answer it."""
        ...


class Nesting(outrig.Agent):
    """ROLE nesting. You are never constructed."""

    def __init__(self, entered):
        super().__init__()
        self.nested = Nested()
        # Force the case these tests exercise: the child's code has started before this
        # construction fails. Start the launch eagerly, rather than waiting for this synchronous
        # constructor to return to the loop. The already-scheduled start joins that same launch,
        # so it cannot send a second spawn. Only the fixture reaches into the attachment here.
        attached = self.nested._outrig
        launching = asyncio.Task(attached.launch(), loop=asyncio.get_running_loop(),
                                 eager_start=True)

        async def join_launch():
            await launching

        attached.launch = join_launch
        from pathlib import Path
        deadline = time.monotonic() + 15
        while not Path(entered).exists():
            if time.monotonic() > deadline:
                raise TimeoutError('the nested agent never entered its code')
            time.sleep(0.005)
        raise ValueError("after launching another")

    @outrig.agent
    async def review(self, path: str) -> str:
        """Review it."""
        ...
"#;

/// The application holding [`AGENTS`] as `review.agents`, imported at start, in a directory
/// kept while the test runs.
fn application() -> (tempfile::TempDir, ApplicationSpec) {
    let dir = tempfile::tempdir().expect("an application directory");
    let package = dir.path().join("review");
    std::fs::create_dir_all(&package).expect("the package's directory");
    std::fs::write(package.join("__init__.py"), "").expect("write __init__.py");
    std::fs::write(package.join("agents.py"), AGENTS).expect("write agents.py");
    let spec = ApplicationSpec::directory(dir.path()).imports(["review.agents"]);
    (dir, spec)
}

/// A session with no primary agent, holding the application, `top` among its configuration's
/// top-level keys, its model calls answered by `routes`, and built further by `build`.
async fn owned(
    var: &str,
    top: &str,
    routes: Vec<(&'static str, Responder)>,
    build: impl FnOnce(SessionBuilder) -> SessionBuilder,
) -> (Tree, tempfile::TempDir) {
    owned_watched(var, top, routes, Watch::Gathered, build).await
}

/// [`owned`], its events watched as `watch` says.
pub(super) async fn owned_watched(
    var: &str,
    top: &str,
    routes: Vec<(&'static str, Responder)>,
    watch: Watch,
    build: impl FnOnce(SessionBuilder) -> SessionBuilder,
) -> (Tree, tempfile::TempDir) {
    let (dir, spec) = application();
    let mock = mock_http::routed(routes, None).await;
    let tree = tree_watched(var, top, mock, watch, move |builder| {
        build(builder.no_primary().application(spec))
    })
    .await;
    (tree, dir)
}

/// A named no-primary builder retains session policy even though the root's model is agentless.
#[tokio::test]
async fn owner_root_limits_keep_the_builder_profile_and_spec_overrides() {
    let var = "OUTRIG_TEST_ROOT_PROFILE_LIMITS_KEY";
    let (dir, application) = application();
    let mock = mock_http::routed(vec![("ROLE reviewer", reviewing(REVIEWS))], None).await;
    let mut config = super::children_tests::config(
        mock.0,
        var,
        "model-request-limit = 40\nmodel-request-warnings = [3]\ntoken-budget = 1000",
    );
    let profile = config.agents.get_mut("coding").unwrap();
    profile.model_request_limit = Some(400);
    profile.model_request_warnings = Some(vec![20]);
    profile.token_budget = Some(10000);
    let tree = super::children_tests::tree_of(config, var, mock, Watch::Gathered, |builder| {
        builder.no_primary().application(application)
    })
    .await;
    assert!(tree.session.user_channel().is_none());
    assert_eq!(tree.session.ledger().budget(), Some(10000));
    for (spec, limit, warnings) in [
        (reviewer(), 400, vec![20]),
        (
            reviewer()
                .model_request_limit(std::num::NonZeroU32::new(7).unwrap())
                .model_request_warnings([std::num::NonZeroU32::new(1).unwrap()]),
            7,
            vec![1],
        ),
    ] {
        let root = within(tree.session.construct(spec)).await.unwrap();
        within(root.ready()).await.unwrap();
        let count = root.model_requests().unwrap();
        assert_eq!(count.limit, Some(limit));
        assert_eq!(count.warnings, warnings);
        within(root.release()).await;
    }
    let (report, _, _) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean);
    drop(dir);
}

/// A reply the tests decode with serde, as an embedder would.
#[derive(Debug, Deserialize, PartialEq)]
struct Reviewed {
    path: String,
    ok: bool,
}

/// What a root runs to answer one request on `review` well.
pub(super) const REVIEWS: &str =
    "d = await runtime.channels['review'].receive()\nawait d.reply(Verdict(path=d.body, ok=True))";

/// A root's rounds: its orienting round ends at once, and each later one runs `source`.
fn reviewing(source: &str) -> Responder {
    ready_then(serving(source))
}

/// A root's rounds: its orienting round ends at once, and every later model call is never
/// answered, so a request it was given stays open.
fn stalling() -> Responder {
    ready_then(Arc::new(|_: &RecordedRequest| {
        Box::pin(std::future::pending())
    }))
}

/// A `Reviewer`, its task a data argument.
pub(super) fn reviewer() -> ConstructSpec {
    ConstructSpec::new("review.agents:Reviewer", "fast")
        .arg("task", Argument::data(json!({"title": "t", "priority": 1})))
}

/// The root's agent id.
pub(super) fn agent_of(root: &RootHandle) -> String {
    root.agent().expect("a launched root").to_string()
}

/// What a root's launch failed with.
pub(super) async fn not_ready(root: &RootHandle) -> RootError {
    within(root.ready())
        .await
        .expect_err("the root is not ready")
}

/// With one declared channel, a request's reply crosses as JSON the owner decodes with serde,
/// and the root's rounds are opened by its runner: on its orienting round, and on the request.
/// The owner never opens one: `Session::round` is `NoPrimary` throughout. What the constructor
/// printed reaches the root with its first result, as its construction's.
#[tokio::test]
async fn a_request_on_a_roots_channel_is_answered_as_json() {
    let (mut tree, _app) = owned(
        "OUTRIG_TEST_ROOT_REQUEST_KEY",
        "",
        vec![("ROLE reviewer", reviewing(REVIEWS))],
        |builder| builder,
    )
    .await;
    assert!(matches!(
        tree.session.round().await,
        Err(SessionError::NoPrimary)
    ));
    let root = within(tree.session.construct(reviewer()))
        .await
        .expect("a session with no primary agent constructs");
    within(root.ready()).await.expect("ready");
    assert_eq!(
        tree.session.root(root.id().expect("an id")).map(|r| r.id()),
        Some(root.id())
    );
    let channels: Vec<&str> = root.channels().iter().map(|c| c.name.as_str()).collect();
    assert_eq!(channels, ["review"]);
    assert!(
        root.channels()[0].reply.contains("\"ok\""),
        "{:?}",
        root.channels()
    );
    let request = root.request("review", json!("src/main.py")).expect("sent");
    let reply = within(request.outcome()).await.expect("answered");
    let reviewed: Reviewed = serde_json::from_str(&reply).expect("decodes");
    assert_eq!(
        reviewed,
        Reviewed {
            path: "src/main.py".into(),
            ok: true,
        }
    );
    assert!(matches!(
        tree.session.round().await,
        Err(SessionError::NoPrimary)
    ));
    let child = agent_of(&root);
    let (report, events, requests) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    let started = kind(&events, "agent.instance.started", None);
    assert_eq!(started.len(), 1);
    let started = data(started[0]);
    assert_eq!(started["parent"], "owner");
    assert_eq!(started["module"], "review.agents");
    assert_eq!(started["qualname"], "Reviewer");
    assert_eq!(started["self"], true);
    assert_eq!(started["channels"][0]["name"], "review");
    // Its orienting round, then the request's.
    let opened = kind(&events, "round.started", Some(&format!("agent/{child}")));
    assert!(opened.len() >= 2);
    assert_eq!(data(opened[0])["requests"], json!([]));
    let sent = kind(
        &events,
        "agent.request.sent",
        Some(&format!("agent/{child}")),
    );
    assert_eq!(
        data(opened[1])["requests"],
        json!([data(sent[0])["request"]])
    );
    let made = of_agent(&requests, "ROLE reviewer");
    assert!(made.len() >= 2, "{made:?}");
    assert!(launching(made[0]));
    assert!(made[1..].iter().all(|request| !launching(request)));
    let completed = kind(&events, "exec.completed", Some(&format!("agent/{child}")));
    assert_eq!(completed.len(), 1, "one execution, the request's");
    assert_eq!(
        data(completed[0])["background"],
        json!([{"id": null, "output": "constructing Reviewer\n", "dropped": 0}])
    );
}

/// A root's instructions say first that the program that owns the session constructed it, then its
/// docstring and the sections its hook returned -- which its construct answer carried -- `self` as
/// that program's instance, what it does with no request channel or with one, and, ahead of what
/// every agent is told last, the session's skills. Its first round opens on the lead alone, with
/// the task's sentence when its class contributed a section, and announces nothing: no request
/// waits, and nothing is invented. A request body is never in the instructions. The start event
/// lists each section.
#[tokio::test]
async fn a_roots_instructions_carry_the_programs_line_its_sections_and_the_skills() {
    let skills = tempfile::tempdir().expect("a skills directory");
    std::fs::create_dir(skills.path().join("review")).expect("a skill");
    std::fs::write(
        skills.path().join("review/SKILL.md"),
        "---\nname: review\ndescription: Reviews a change.\n---\nSteps.\n",
    )
    .expect("its instructions");
    let source = skills.path().to_path_buf();
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_CONTRIBUTIONS_KEY",
        "",
        vec![
            ("ROLE briefed", stalling()),
            ("ROLE advised", reviewing(REVIEWS)),
            ("ROLE reviewer", reviewing(REVIEWS)),
        ],
        move |builder| builder.skill_source("test", DirectorySource::new(source)),
    )
    .await;
    let mut roots = Vec::new();
    for class in ["Briefed", "Advised", "Reviewer"] {
        let spec = ConstructSpec::new(format!("review.agents:{class}"), "fast").arg(
            "task",
            Argument::data_as(
                json!({"title": "the parser", "priority": 2}),
                "review.agents:Task",
            ),
        );
        let root = within(tree.session.construct(spec))
            .await
            .expect("constructed");
        within(root.ready()).await.expect("ready");
        roots.push(root);
    }
    // A request's body is a part of no root's instructions.
    let request = roots[1]
        .request("review", json!("src/secret-path.py"))
        .expect("sent");
    within(request.outcome()).await.expect("answered");
    let (report, events, requests) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");

    let told = |role: &str| {
        let made = of_agent(&requests, role);
        assert!(launching(made[0]), "{}", opening(made[0]));
        (system_text(&made[0].body), opening(made[0]))
    };
    let before = |text: &str, needles: &[&str]| {
        let at: Vec<usize> = needles
            .iter()
            .map(|needle| {
                text.find(needle)
                    .unwrap_or_else(|| panic!("{needle:?} in {text}"))
            })
            .collect();
        assert!(
            at.windows(2).all(|pair| pair[0] < pair[1]),
            "{at:?} in {text}"
        );
    };
    let line = "You are a root agent: the program that owns this session constructed you; no user \
                reaches you, and that program is who you answer.";
    let section = "## Task\n\nReview the parser at priority 2.";

    // No request channel: its one round, with the task's sentence in its lead.
    let (briefed, lead) = told("ROLE briefed");
    let recorded = |role: &str| {
        let child = agent_of(&roots[usize::from(role != "briefed")]);
        let events = kind(
            &events,
            "model.instructions",
            Some(&format!("agent/{child}")),
        );
        assert_eq!(events.len(), 1, "recorded once");
        data(events[0])["preamble"].clone()
    };
    assert_eq!(
        recorded("briefed"),
        json!(briefed),
        "the event holds what the model was sent"
    );
    before(
        &briefed,
        &[
            line,
            "ROLE briefed. You review the task you hold.",
            section,
            "`self` is the `Briefed` instance that program constructed in this interpreter for you",
            "Your class declares no request channel, so no request arrives",
            "These skills come with the session",
            "- `review`: Reviews a change.",
            "Your whole conversation is in",
        ],
    );
    assert!(!briefed.contains("another agent's code"), "{briefed}");
    assert!(!briefed.contains("`/name`"), "{briefed}");
    assert_eq!(
        lead,
        orientation::opening(&orientation::orienting(true, ""), 0),
        "nothing waits and nothing is invented"
    );

    // A channel and a section: told how to answer, the skills, and the same lead.
    let (advised, lead) = told("ROLE advised");
    before(
        &advised,
        &[
            line,
            "## Task\n\nReview the parser.",
            "`self` is the `Advised` instance that program constructed",
            "You answer requests, which arrive on these channels:",
            "These skills come with the session",
            "Your whole conversation is in",
        ],
    );
    assert!(!advised.contains("secret-path"), "{advised}");
    assert_eq!(
        lead,
        orientation::opening(&orientation::orienting(true, ""), 0)
    );

    // No section: no heading, and the lead without the task's sentence.
    let (reviewer, lead) = told("ROLE reviewer");
    assert!(
        reviewer.contains(line) && !reviewer.contains("## "),
        "{reviewer}"
    );
    assert_eq!(
        lead,
        orientation::opening(&orientation::orienting(false, ""), 0)
    );

    let started = kind(&events, "agent.instance.started", None);
    let by = |qualname: &str| {
        data(
            started
                .iter()
                .find(|event| data(event)["qualname"] == qualname)
                .unwrap_or_else(|| panic!("{qualname} started")),
        )
    };
    assert_eq!(
        by("Briefed")["contributions"],
        json!([{"title": "Task", "length": "Review the parser at priority 2.".len()}])
    );
    assert_eq!(by("Reviewer")["contributions"], json!([]));
}

/// A request already waiting as a root's first round opens is announced in its opening line, by
/// channel and count, after the lead, and its body is in no instructions: the round reads it in
/// code, and the next opens on nothing more. The runner is held until the request is made, since
/// the registry starts it before it answers the owner.
#[tokio::test]
async fn a_request_already_waiting_is_announced_after_the_roots_lead() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_WAITING_KEY",
        "",
        vec![("ROLE reviewer", reviewing(REVIEWS))],
        |builder| builder,
    )
    .await;
    let hold = Arc::new(tokio::sync::Notify::new());
    runner::HOLD.with(|slot| *slot.borrow_mut() = Some(Arc::clone(&hold)));
    let root = within(tree.session.construct(reviewer())).await;
    // Whatever happens, no later runner on this thread waits for a hold nobody lifts.
    runner::HOLD.with(|slot| slot.borrow_mut().take());
    let root = root.expect("constructed");
    let request = root
        .request("review", json!("src/secret-path.py"))
        .expect("sent");
    // It has an id once the registry has recorded it, which the runner's lead then counts.
    within(async {
        while request.id().is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await;
    hold.notify_one();
    within(root.ready()).await.expect("ready");
    within(request.outcome()).await.expect("answered");
    let (report, events, requests) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    let made = of_agent(&requests, "ROLE reviewer");
    assert!(launching(made[0]), "{}", opening(made[0]));
    let waiting = "1 request is waiting on runtime.channels[\"review\"]";
    assert_eq!(
        opening(made[0]),
        orientation::opening(&orientation::orienting(false, waiting), 0)
    );
    let told = system_text(&made[0].body);
    assert!(!told.contains("secret-path"), "{told}");
    // What the model was sent as its instructions is what the event records, once.
    let recorded = kind(
        &events,
        "model.instructions",
        Some(&format!("agent/{}", agent_of(&root))),
    );
    assert_eq!(recorded.len(), 1);
    assert_eq!(data(recorded[0])["preamble"], told);
}

/// The fixture library bound as `files`, where no approval is asked for.
const FILES: &str = r#"
[bindings.files]
description = "The fixture library."
requires    = ["outrig_fixture"]
factory     = "outrig_fixture:make"
"#;

/// Where the fixture library is installed for these tests, kept between runs.
fn packages() -> PathBuf {
    std::env::temp_dir().join(format!(
        "outrig-test-root-packages-{}",
        nix::unistd::getuid()
    ))
}

/// OR-A2-1: a root constructed with its task a service bound by name, a dict holding a binding,
/// `task` bound beside `self`, and an alias for its model. Its round's code calls the task as
/// itself -- the service's call attributed to the root -- and `task is self._task`; it sees the
/// binding it was given and no other.
#[tokio::test]
async fn a_root_is_given_a_service_a_binding_and_an_alias() {
    let approvals = tempfile::tempdir().expect("an approvals directory");
    let store = approvals.path().to_path_buf();
    let wheels =
        std::thread::scope(|scope| scope.spawn(wheel_links).join()).expect("the wheels build");
    let task = Fixture::task();
    let served = Arc::clone(&task) as Arc<dyn Service>;
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_FACILITIES_KEY",
        FILES,
        vec![(
            "ROLE reviewer",
            reviewing(&format!(
                "import outrig\nself._task.update_progress(note='x')\n\
                 print(task is self._task, self.describe(), list(outrig.bindings))\n{REVIEWS}"
            )),
        )],
        move |builder| {
            builder
                .serve("task", served)
                .binding_places(&packages(), pip_env(wheels), &store)
        },
    )
    .await;
    let spec = ConstructSpec::new("review.agents:Reviewer", "fast")
        .arg("task", Argument::Facility(Facility::service("task")))
        .arg(
            "facilities",
            Argument::Facilities([("files".to_string(), Facility::binding("files"))].into()),
        )
        .alias("task");
    let root = within(tree.session.construct(spec))
        .await
        .expect("constructed");
    within(root.ready()).await.expect("ready");
    let request = root.request("review", json!("a.py")).expect("sent");
    within(request.outcome()).await.expect("answered");
    let child = agent_of(&root);
    let (report, events, _) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    assert_eq!(
        exec_outputs(&events, &format!("agent/{child}")),
        ["True a reviewer ['files']\n"]
    );
    assert_eq!(
        task.seen(),
        [(
            "update_progress".to_string(),
            json!({"note": "x"}),
            child.clone()
        )]
    );
    let started = data(kind(&events, "agent.instance.started", None)[0]);
    assert_eq!(started["parent"], "owner");
    assert_eq!(started["self"], true);
    assert_eq!(started["facilities"][0]["name"], "files");
    assert_eq!(started["facilities"][0]["kind"], "binding");
    let spawned = data(kind(&events, "agent.spawned", None)[0]);
    assert_eq!(spawned["model"], "fast");
}

/// OR-A1-1: a class with a docstring, an `__init__` and ordinary methods, and no request
/// method, is constructed as a root, its data argument decoded into the application's own
/// dataclass, and reaches `ready()`; it has no channel, and a request of it is refused.
#[tokio::test]
async fn a_class_with_no_channel_is_constructed_as_a_root() {
    // No request reaches it, so its orienting round is its one round.
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_CHANNELLESS_KEY",
        "",
        vec![(
            "ROLE holder",
            serving("print(self.summary(), type(self.task).__name__)"),
        )],
        |builder| builder,
    )
    .await;
    let spec = ConstructSpec::new("review.agents:Holder", "sonnet").arg(
        "task",
        Argument::data_as(json!({"title": "t", "priority": 2}), "review.agents:Task"),
    );
    let root = within(tree.session.construct(spec))
        .await
        .expect("constructed");
    within(root.ready()).await.expect("ready");
    assert!(root.channels().is_empty());
    let refused = root.request("review", json!("x")).expect_err("no channel");
    assert!(refused.to_string().contains("none"), "{refused}");
    let child = agent_of(&root);
    let (report, events, _) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    assert_eq!(
        exec_outputs(&events, &format!("agent/{child}")),
        ["holding t at 2 Task\n"]
    );
    let started = data(kind(&events, "agent.instance.started", None)[0]);
    assert_eq!(started["channels"], json!([]));
}

/// OR-A1-1's other half: the same class constructed in an agent's kernel, as that agent's child,
/// is refused as it always was; and the session with a primary agent constructs no root.
#[tokio::test]
async fn a_class_with_no_channel_is_refused_as_a_kernels_child() {
    let (dir, spec) = application();
    let tree = tree_built(
        "OUTRIG_TEST_ROOT_CHILD_REFUSED_KEY",
        "",
        vec![(
            "",
            primary_runs(
                "import review.agents\n\
                 try:\n    review.agents.Holder(task=None)\n\
                 except TypeError as e:\n    print(e)",
            ),
        )],
        None,
        move |builder| builder.application(spec),
    )
    .await;
    let mut tree = tree;
    assert_eq!(
        super::agent_tests::round(&mut tree.session, "go").await,
        "done"
    );
    let refused = tree.session.construct(reviewer()).await;
    assert!(matches!(refused, Err(SessionError::Primary)), "{refused:?}");
    let (_, _, requests) = tree.end().await;
    drop(dir);
    assert_eq!(
        printed(&requests, "p1"),
        "review.agents.Holder declares no request channel -- no method marked @outrig.agent -- \
         so an instance of it would answer nothing\n"
    );
}

/// OR-A2-2: a constructor that raises fails `ready()` with the exception rendered and its
/// traceback, records `agent.construct.failed` and no `agent.instance.started`, calls no
/// model, and frees its place: with `children-max = 1`, a second root is constructed. The
/// session's shutdown is clean.
#[tokio::test]
async fn a_constructor_that_raises_spends_no_model_round() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_RAISES_KEY",
        "children-max = 1",
        vec![
            ("ROLE raising", ready_then(serving("print('never')"))),
            ("ROLE reviewer", reviewing(REVIEWS)),
        ],
        |builder| builder,
    )
    .await;
    let raising = ConstructSpec::new("review.agents:Raising", "sonnet");
    let root = within(tree.session.construct(raising))
        .await
        .expect("asked");
    assert_eq!(root.agent(), None);
    assert_eq!(root.id(), None);
    let RootError::Construct {
        code,
        message,
        traceback,
    } = not_ready(&root).await
    else {
        panic!("not a construction's failure");
    };
    assert_eq!(code, "raised");
    assert_eq!(message, "ValueError: no task today");
    assert!(
        traceback.contains("raise ValueError(\"no task today\")"),
        "{traceback}"
    );
    let second = within(tree.session.construct(reviewer()))
        .await
        .expect("asked");
    within(second.ready()).await.expect("the place was freed");
    let (report, events, requests) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    assert!(of_agent(&requests, "ROLE raising").is_empty());
    let failed = kind(&events, "agent.construct.failed", None);
    assert_eq!(failed.len(), 1);
    let failed = data(failed[0]);
    assert_eq!(failed["class"], "review.agents:Raising");
    assert_eq!(failed["module"], "review.agents");
    assert_eq!(failed["qualname"], "Raising");
    assert_eq!(failed["code"], "raised");
    assert!(
        failed["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("ValueError: no task today\nTraceback")),
        "{failed}"
    );
    let started: Vec<_> = kind(&events, "agent.instance.started", None)
        .into_iter()
        .map(|event| data(event)["qualname"].clone())
        .collect();
    assert_eq!(started, ["Reviewer"]);
}

/// OR-A2-2's last part: a release while the root is launching -- its orienting round held at
/// the provider -- releases it, and `ready()` then fails `Released`.
#[tokio::test]
async fn a_release_while_the_root_launches_releases_it() {
    let hold = Arc::new(Hold::default());
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_RELEASED_LAUNCHING_KEY",
        "",
        vec![(
            "ROLE reviewer",
            held(vec![text_reply("ready")], Arc::clone(&hold)),
        )],
        |builder| builder,
    )
    .await;
    let root = within(tree.session.construct(reviewer()))
        .await
        .expect("constructed");
    within(hold.arrived.notified()).await;
    within(root.release()).await;
    assert!(
        matches!(not_ready(&root).await, RootError::Released(_)),
        "released"
    );
    assert!(tree.session.root(root.id().expect("an id")).is_none());
    within(root.release()).await;
    let (report, events, _) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    let released = kind(&events, "agent.instance.released", None);
    assert_eq!(released.len(), 1);
    assert_eq!(data(released[0])["how"], "explicit");
}

/// OR-A2-5: a reply of the wrong shape is refused in the root's kernel, recorded as
/// `agent.request.invalid`, and repaired by the next execution, the earlier one not run again; a
/// request whose third reply is still wrong ends `Rejected`, with that reply and its problems.
#[tokio::test]
async fn a_wrong_reply_is_refused_in_the_kernel_and_repaired() {
    let script = scripted(vec![
        text_reply("ready"),
        submit(
            "a1",
            &py("d = await runtime.channels['review'].receive()\nawait d.reply({'path': d.body})"),
        ),
        submit("a2", "await d.reply(Verdict(path=d.body, ok=False))"),
        text_reply("ended"),
        submit(
            "b1",
            &py("d = await runtime.channels['review'].receive()\nawait d.reply({'path': 1})"),
        ),
        submit("b2", "await d.reply({})"),
        submit("b3", "await d.reply({'path': 'p', 'ok': 'no'})"),
        text_reply("ended"),
    ]);
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_REPAIRED_KEY",
        "",
        vec![("ROLE reviewer", script)],
        |builder| builder,
    )
    .await;
    let root = within(tree.session.construct(reviewer()))
        .await
        .expect("constructed");
    within(root.ready()).await.expect("ready");
    let first = root.request("review", json!("a.py")).expect("sent");
    let reply = within(first.outcome()).await.expect("repaired");
    assert_eq!(reply, r#"{"path": "a.py", "ok": false}"#);
    let second = root.request("review", json!("b.py")).expect("sent");
    let RootError::Rejected { last, problems, .. } =
        within(second.outcome()).await.expect_err("rejected")
    else {
        panic!("not rejected");
    };
    assert_eq!(last, r#"{"path": "p", "ok": "no"}"#);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].path, "$.ok");
    let (first_id, second_id) = (first.id().expect("an id"), second.id().expect("an id"));
    let child = agent_of(&root);
    let (report, events, _) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    let invalid = |id| {
        kind(&events, "agent.request.invalid", None)
            .into_iter()
            .filter(|event| data(event)["request"] == json!(id))
            .count()
    };
    assert_eq!(invalid(first_id), 1);
    assert_eq!(invalid(second_id), 3);
    let submitted: Vec<String> = kind(&events, "exec.submitted", Some(&format!("agent/{child}")))
        .into_iter()
        .map(|event| {
            data(event)["source"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(
        submitted
            .iter()
            .filter(|source| source.contains("{'path': d.body}"))
            .count(),
        1,
        "{submitted:?}"
    );
}

/// What the root's kernel refuses to construct fails `ready()` naming it, calls no model, and
/// records `agent.construct.failed`: a class or a module that is not there, a facility the
/// session does not give, data that does not decode into its class -- naming each problem's
/// path -- and an alias naming no argument.
#[tokio::test]
async fn what_cannot_be_constructed_is_refused_naming_it() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_REFUSALS_KEY",
        "",
        vec![("ROLE", reviewing(REVIEWS))],
        |builder| builder,
    )
    .await;
    let cases: [(ConstructSpec, &str, &[&str]); 6] = [
        (
            ConstructSpec::new("review.agents:Missing", "sonnet"),
            "class-missing",
            &["review.agents:Missing: module 'review.agents' has no 'Missing'"],
        ),
        (
            ConstructSpec::new("nowhere:Thing", "sonnet"),
            "module-missing",
            &["module 'nowhere' did not import"],
        ),
        (
            ConstructSpec::new("review.agents:Task", "sonnet"),
            "not-an-agent-class",
            &["review.agents:Task is not a subclass of outrig.Agent"],
        ),
        (
            ConstructSpec::new("review.agents:Reviewer", "sonnet")
                .arg("task", Argument::Facility(Facility::service("absent"))),
            "invalid-argument",
            &["facility 'task' names service 'absent', which the session does not serve"],
        ),
        (
            ConstructSpec::new("review.agents:Holder", "sonnet").arg(
                "task",
                Argument::data_as(json!({"title": 1}), "review.agents:Task"),
            ),
            "invalid-argument",
            &[
                "argument 'task' does not decode into review.agents:Task",
                "$.title",
                "$.priority",
            ],
        ),
        (
            reviewer().alias("missing"),
            "invalid-argument",
            &["alias 'missing' names no argument"],
        ),
    ];
    for (spec, code, says) in cases {
        let class = spec.class().to_string();
        let root = within(tree.session.construct(spec)).await.expect("asked");
        let RootError::Construct {
            code: got, message, ..
        } = not_ready(&root).await
        else {
            panic!("{class} not refused as a construction");
        };
        assert_eq!(got, code, "{class}: {message}");
        for said in says {
            assert!(message.contains(said), "{class}: {said:?} in {message}");
        }
    }
    let unknown = within(
        tree.session
            .construct(ConstructSpec::new("review.agents:Reviewer", "nope")),
    )
    .await
    .expect("asked");
    let RootError::Model(said) = not_ready(&unknown).await else {
        panic!("not refused for its model");
    };
    assert!(said.contains("sonnet"), "{said}");
    let (report, events, requests) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    assert!(requests.is_empty(), "no model was called: {requests:?}");
    assert_eq!(kind(&events, "agent.construct.failed", None).len(), 6);
    assert!(kind(&events, "agent.instance.started", None).is_empty());
}

/// Release and exit: a release ends the root and settles its open request `Released`, and the
/// root takes no request after; one alive at the session's exit is released by the close, and
/// the report lists its open request, which ends `Closed`; a construction after admission
/// closed is refused as closed.
#[tokio::test]
async fn a_root_ends_by_its_release_or_the_sessions_close() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_RELEASE_KEY",
        "",
        vec![("ROLE reviewer", stalling())],
        |builder| builder,
    )
    .await;
    let released = within(tree.session.construct(reviewer()))
        .await
        .expect("constructed");
    let kept = within(tree.session.construct(reviewer()))
        .await
        .expect("constructed");
    within(released.ready()).await.expect("ready");
    within(kept.ready()).await.expect("ready");
    let open = released.request("review", json!("a.py")).expect("sent");
    let left = kept.request("review", json!("b.py")).expect("sent");
    tree.seen("round.started", 4).await;
    let assessment = within(tree.session.assess(AssessOptions::default())).await;
    assert!(
        assessment
            .child_requests
            .iter()
            .any(|request| request.agent == agent_of(&kept)
                && request.channel.as_deref() == Some("review")
                && Some(request.id) == left.id().map(|id| id.get())
                && request.position == "unread"),
        "request not in registry assessment: {:?}",
        assessment.child_requests
    );
    within(released.release()).await;
    assert!(
        matches!(within(open.outcome()).await, Err(RootError::Released(_))),
        "released"
    );
    assert!(matches!(
        released.request("review", json!("c.py")),
        Err(RootError::Released(_))
    ));
    tree.session.close_admission();
    let late = within(tree.session.construct(reviewer()))
        .await
        .expect("asked");
    assert!(matches!(not_ready(&late).await, RootError::Closed(_)));
    let left_id = left.id();
    let (report, events, _) = tree.end().await;
    assert!(
        matches!(within(left.outcome()).await, Err(RootError::Closed(_))),
        "closed"
    );
    assert_eq!(
        report
            .requests
            .iter()
            .map(|request| (Some(request.request), request.outcome))
            .collect::<Vec<_>>(),
        [(left_id, RequestEnd::Closed)]
    );
    let how: Vec<_> = kind(&events, "agent.instance.released", None)
        .into_iter()
        .map(|event| data(event)["how"].clone())
        .collect();
    assert_eq!(how, ["explicit", "closing"]);
}

/// A request the owner cancels ends `Cancelled`, and the cancel says it ended it; a second
/// cancel, and one of a request that has ended, say it did not.
#[tokio::test]
async fn a_request_the_owner_cancels_ends_cancelled() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_CANCEL_KEY",
        "",
        vec![("ROLE reviewer", stalling())],
        |builder| builder,
    )
    .await;
    let root = within(tree.session.construct(reviewer()))
        .await
        .expect("constructed");
    within(root.ready()).await.expect("ready");
    let request = root.request("review", json!("a.py")).expect("sent");
    tree.seen("agent.request.sent", 1).await;
    assert!(
        within(request.cancel()).await,
        "the owner's cancel ended it"
    );
    assert!(matches!(
        within(request.outcome()).await,
        Err(RootError::Cancelled(_))
    ));
    assert!(!within(request.cancel()).await, "it had ended");
    let (report, events, _) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    let settled = kind(&events, "agent.request.ended", None);
    assert_eq!(data(settled[0])["outcome"], "cancelled");
}

/// A construction that fails after its constructor launched an agent of its own releases that
/// agent with it: its kernel ended and its place freed. The constructor waits for the child's
/// code to start before raising; with `children-max = 2`, two roots fit afterward only if the
/// child's place was given back.
#[tokio::test]
async fn a_failed_construction_releases_what_it_launched() {
    let entered = Flag::new();
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_NESTED_KEY",
        "children-max = 2",
        vec![
            (
                "ROLE nested",
                scripted(child_runs(
                    "n1",
                    &format!("open({}, 'w').close()", entered.py()),
                )),
            ),
            ("ROLE reviewer", reviewing(REVIEWS)),
        ],
        |builder| builder,
    )
    .await;
    let failed = within(
        tree.session.construct(
            ConstructSpec::new("review.agents:Nesting", "sonnet")
                .arg("entered", Argument::data(json!(entered.path()))),
        ),
    )
    .await
    .expect("asked");
    let RootError::Construct { code, message, .. } = not_ready(&failed).await else {
        panic!("not a construction's failure");
    };
    assert_eq!(
        (code.as_str(), message.as_str()),
        ("raised", "ValueError: after launching another")
    );
    let first = within(tree.session.construct(reviewer()))
        .await
        .expect("asked");
    let second = within(tree.session.construct(reviewer()))
        .await
        .expect("asked");
    within(first.ready()).await.expect("the first fits");
    within(second.ready())
        .await
        .expect("the second fits: the child's place was freed");
    let (report, events, _) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    let nested = kind(&events, "agent.instance.started", None)
        .into_iter()
        .find(|event| data(event)["qualname"] == "Nested")
        .map(|event| super::instance_tests::subject(event).to_string())
        .expect("the nested agent launched");
    let released: Vec<_> = kind(&events, "agent.released", None)
        .into_iter()
        .map(|event| data(event)["ended"].clone())
        .collect();
    let child = nested.strip_prefix("agent/").expect("an agent's subject");
    assert_eq!(released, [json!([child])]);
}

/// A construction the owner stops waiting for, its constructor still running, launches its root
/// all the same, which nothing could then reach: it is released, its place given back.
#[tokio::test]
async fn a_construction_nobody_waits_for_is_released() {
    let fixture = Fixture::new();
    let served = Arc::clone(&fixture) as Arc<dyn Service>;
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_DROPPED_KEY",
        "children-max = 1",
        vec![
            ("ROLE slow", reviewing(REVIEWS)),
            ("ROLE reviewer", reviewing(REVIEWS)),
        ],
        move |builder| builder.serve("svc", served),
    )
    .await;
    let spec = ConstructSpec::new("review.agents:Slow", "sonnet")
        .arg("svc", Argument::Facility(Facility::service("svc")))
        .arg("secs", Argument::data(json!(1)));
    let wait = std::time::Duration::from_millis(300);
    let dropped = tokio::time::timeout(wait, tree.session.construct(spec)).await;
    assert!(dropped.is_err(), "the construction outlasted the wait");
    tree.seen("agent.instance.released", 1).await;
    let next = within(tree.session.construct(reviewer()))
        .await
        .expect("asked");
    within(next.ready())
        .await
        .expect("its place was given back");
    let (report, events, _) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    let released = kind(&events, "agent.instance.released", None);
    assert_eq!(data(released[0])["how"], "explicit");
}

/// A construction whose answer has arrived, unread, when the owner stops waiting launched a root
/// nothing holds: it is released, its place given back. The construction is polled once, with a
/// waker that says when the answer lands, and dropped then, never polled again.
#[tokio::test]
async fn a_construction_answered_but_unread_is_released() {
    #[derive(Default)]
    struct Woken(tokio::sync::Notify);
    impl std::task::Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.notify_one();
        }
    }
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_UNREAD_KEY",
        "children-max = 1",
        vec![("ROLE reviewer", reviewing(REVIEWS))],
        |builder| builder,
    )
    .await;
    let woken = Arc::new(Woken::default());
    let waker = std::task::Waker::from(Arc::clone(&woken));
    let mut construct = Box::pin(tree.session.construct(reviewer()));
    let polled = construct
        .as_mut()
        .poll(&mut std::task::Context::from_waker(&waker));
    assert!(polled.is_pending(), "the construction waits for its answer");
    within(woken.0.notified()).await;
    drop(construct);
    tree.seen("agent.instance.released", 1).await;
    let next = within(tree.session.construct(reviewer()))
        .await
        .expect("asked");
    within(next.ready())
        .await
        .expect("its place was given back");
    let (report, events, _) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    let released = kind(&events, "agent.instance.released", None);
    assert_eq!(data(released[0])["how"], "explicit");
}

/// A release the owner stops waiting for, while the root is launching, runs to its end: the
/// root's readiness settles `Released` and the session holds it no more; a second release
/// waits for the first.
#[tokio::test]
async fn a_release_nobody_waits_for_finishes() {
    let hold = Arc::new(Hold::default());
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_RELEASE_DROPPED_KEY",
        "",
        vec![(
            "ROLE reviewer",
            held(vec![text_reply("ready")], Arc::clone(&hold)),
        )],
        |builder| builder,
    )
    .await;
    let root = within(tree.session.construct(reviewer()))
        .await
        .expect("constructed");
    within(hold.arrived.notified()).await;
    // The held round keeps the release waiting well past this.
    let wait = std::time::Duration::from_millis(300);
    assert!(tokio::time::timeout(wait, root.release()).await.is_err());
    assert!(
        matches!(not_ready(&root).await, RootError::Released(_)),
        "released"
    );
    within(root.release()).await;
    assert!(tree.session.root(root.id().expect("an id")).is_none());
    let (report, events, _) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    let released = kind(&events, "agent.instance.released", None);
    assert_eq!(released.len(), 1);
    assert_eq!(data(released[0])["how"], "explicit");
}

/// A reply too large for the line the owner is told on is refused as the root makes it, saying
/// to reply with less, whether or not it would be accepted: it counts no attempt, and the request
/// stays open for the next. An accepted reply reaches the owner as JSON text, an integer past 64
/// bits intact; a rejected one, as the last reply counted.
#[tokio::test]
async fn a_reply_reaches_the_owner_whole_or_not_at_all() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_REPLY_BOUNDS_KEY",
        "",
        vec![
            (
                "ROLE reviewer",
                reviewing(
                    r#"
                    d = await runtime.channels['review'].receive()
                    try:
                        await d.reply(Verdict(path='x' * (2 << 20), ok=True))
                    except ValueError as e:
                        print('refused:', 'reply with less' in str(e))
                    await d.reply(Verdict(path=d.body, ok=True))
                    "#,
                ),
            ),
            (
                "ROLE big",
                reviewing(
                    r#"
                    d = await runtime.channels['count'].receive()
                    if d.body >= 0:
                        await d.reply(2**64 + d.body)
                    else:
                        for reply in ('one', 'two', 'x' * (2 << 20), 'three'):
                            try:
                                await d.reply(reply)
                            except Exception as e:
                                print(len(reply), type(e).__name__, 'reply with less' in str(e))
                    "#,
                ),
            ),
        ],
        |builder| builder,
    )
    .await;
    let root = within(tree.session.construct(reviewer()))
        .await
        .expect("constructed");
    let reply = within(
        root.request("review", json!("a.py"))
            .expect("sent")
            .outcome(),
    )
    .await
    .expect("answered");
    let reviewed: Reviewed = serde_json::from_str(&reply).expect("decodes");
    assert_eq!(reviewed.path, "a.py");
    let big = within(
        tree.session
            .construct(ConstructSpec::new("review.agents:Big", "sonnet")),
    )
    .await
    .expect("constructed");
    let count = within(big.request("count", json!(1)).expect("sent").outcome())
        .await
        .expect("answered");
    assert_eq!(count, "18446744073709551617");
    let count: u128 = serde_json::from_str(&count).expect("a u128");
    assert_eq!(count, (1u128 << 64) + 1);
    let rejected = within(big.request("count", json!(-1)).expect("sent").outcome()).await;
    let Err(RootError::Rejected { last, problems, .. }) = rejected else {
        panic!("not rejected: {rejected:?}");
    };
    assert_eq!(last, "\"three\"", "the last reply counted");
    assert_eq!(problems.len(), 1, "{problems:?}");
    let child = agent_of(&root);
    let counter = agent_of(&big);
    let (report, events, _) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    assert_eq!(
        exec_outputs(&events, &format!("agent/{child}")),
        ["refused: True\n"]
    );
    let refused = format!("{} ValueError True", 2 << 20);
    assert_eq!(
        exec_outputs(&events, &format!("agent/{counter}")).last(),
        Some(
            &[
                "3 DecodeError False",
                "3 DecodeError False",
                &refused,
                "5 CompletionRejected False\n",
            ]
            .join("\n")
        ),
    );
}

/// What was wrong with a rejected reply reaches the owner bounded: a path quoting a long key is
/// shortened in its middle, so twenty problems under one key of 850,000 characters, in a reply
/// that fits its line, still fit the line the rejection is told on.
#[tokio::test]
async fn a_rejected_replys_problems_reach_the_owner_shortened() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_PROBLEMS_KEY",
        "",
        vec![(
            "ROLE tally",
            reviewing(
                r#"
                d = await runtime.channels['tally'].receive()
                for _ in range(3):
                    try:
                        await d.reply({'x' * 850000: ['bad'] * 20})
                    except Exception as e:
                        print(type(e).__name__)
                "#,
            ),
        )],
        |builder| builder,
    )
    .await;
    let root = within(
        tree.session
            .construct(ConstructSpec::new("review.agents:Tally", "sonnet")),
    )
    .await
    .expect("constructed");
    let rejected = within(root.request("tally", json!(1)).expect("sent").outcome()).await;
    let Err(RootError::Rejected { last, problems, .. }) = rejected else {
        panic!("not rejected: {rejected:?}");
    };
    assert!(
        last.starts_with("{\"xxx") && last.len() > 850_000,
        "the reply, whole"
    );
    assert_eq!(problems.len(), 20);
    for (i, problem) in problems.iter().enumerate() {
        assert!(
            problem.path.len() < 1_100,
            "{} characters",
            problem.path.len()
        );
        assert!(
            problem.path.starts_with("$['xxx"),
            "{}",
            &problem.path[..20]
        );
        assert!(problem.path.ends_with(&format!("xx'][{i}]")), "where it is");
    }
    let child = agent_of(&root);
    let (report, events, _) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    assert_eq!(
        exec_outputs(&events, &format!("agent/{child}")),
        ["DecodeError\nDecodeError\nCompletionRejected\n"]
    );
}

/// The close table's *Constructing* row: a construction the session's close comes to first --
/// its constructor waiting on a service -- is given up, its kernel ended, and recorded as
/// `closing`; `ready()` fails with the closing error.
#[tokio::test]
async fn a_construction_the_close_comes_to_is_given_up() {
    let fixture = Fixture::new();
    let served = Arc::clone(&fixture) as Arc<dyn Service>;
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_CONSTRUCTING_KEY",
        "",
        vec![("ROLE slow", reviewing(REVIEWS))],
        move |builder| builder.serve("svc", served),
    )
    .await;
    let spec = ConstructSpec::new("review.agents:Slow", "sonnet")
        .arg("svc", Argument::Facility(Facility::service("svc")));
    let closer = tree.session.closer();
    let watching = Arc::clone(&fixture);
    let (root, ()) = within(async {
        tokio::join!(tree.session.construct(spec), async move {
            while watching.seen().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            closer.close_admission();
        })
    })
    .await;
    let root = root.expect("asked");
    assert!(matches!(not_ready(&root).await, RootError::Closed(_)));
    let (report, events, requests) = tree.end().await;
    assert!(requests.is_empty(), "{requests:?}");
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    let failed = kind(&events, "agent.construct.failed", None);
    assert_eq!(failed.len(), 1);
    assert_eq!(data(failed[0])["code"], "closing");
}

/// The builder form: the root constructed as the session starts, its handle the session's; a
/// root that is not constructed fails the start; and `check()` refuses, before any container, a
/// model the configuration lacks and a key its secrets cannot give.
#[tokio::test]
async fn the_builder_constructs_the_root_as_the_session_starts() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_BUILDER_KEY",
        "",
        vec![("ROLE reviewer", reviewing(REVIEWS))],
        |builder| builder.construct(reviewer()),
    )
    .await;
    let root = tree.session.constructed().expect("the builder's root");
    within(root.ready()).await.expect("ready");
    assert!(
        tree.session.root(root.id().expect("an id")).is_some(),
        "reachable by its id"
    );
    let reply = within(
        root.request("review", json!("a.py"))
            .expect("sent")
            .outcome(),
    )
    .await
    .expect("answered");
    let reviewed: Reviewed = serde_json::from_str(&reply).expect("decodes");
    assert!(reviewed.ok);
    let (report, _, _) = tree.end().await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");

    let (_dir, spec) = application();
    let (addr, _requests, _) = super::mock_http::routed(vec![], None).await;
    let var = "OUTRIG_TEST_ROOT_BUILDER_CHECK_KEY";
    let cfg = || super::children_tests::config(addr, var, "");
    let builder = |spec: ConstructSpec| {
        SessionBuilder::new(cfg(), None, None)
            .no_primary()
            .secrets(super::agent_tests::keyed(var))
            .construct(spec)
    };
    let unknown = builder(ConstructSpec::new("review.agents:Reviewer", "nope")).check();
    assert!(
        matches!(&unknown, Err(SessionError::Resolve(e)) if e.to_string().contains("sonnet")),
        "{unknown:?}"
    );
    let keyless = SessionBuilder::new(cfg(), None, None)
        .no_primary()
        .secrets(|_: &str| None::<String>)
        .construct(reviewer())
        .check();
    assert!(
        matches!(&keyless, Err(SessionError::Resolve(e)) if e.to_string().contains(var)),
        "{keyless:?}"
    );
    let primary = SessionBuilder::new(cfg(), Some("coding"), None)
        .secrets(super::agent_tests::keyed(var))
        .construct(reviewer())
        .check();
    assert!(matches!(primary, Err(SessionError::Primary)), "{primary:?}");
    let failing = builder(ConstructSpec::new("review.agents:Raising", "sonnet"))
        .application(spec)
        .start_on_host()
        .await;
    let Err(SessionError::Construct { class, error }) = failing else {
        panic!("the start did not fail for its root");
    };
    assert_eq!(class, "review.agents:Raising");
    let RootError::Construct { code, message, .. } = *error else {
        panic!("not the construction's failure: {error}");
    };
    assert_eq!(
        (code.as_str(), message.as_str()),
        ("raised", "ValueError: no task today")
    );
}

/// OR-A2-3: two sessions in one process, with different keys and models, run a root each: each
/// root's model calls carry its own session's key and model, and an `[agents.<name>]` profile
/// named for the class, with a model and preamble of its own, changes nothing its root receives.
#[tokio::test]
async fn two_sessions_run_a_root_each_on_their_own_keys_and_models() {
    let haiku = r#"
[models.haiku]
provider   = "claude"
identifier = "claude-haiku-test"

[agents.Reviewer]
model    = "haiku"
preamble = "PROFILE PREAMBLE"
"#;
    let mut ends = Vec::new();
    for (var, key, model) in [
        ("OUTRIG_TEST_ROOT_TWO_A_KEY", "sk-a", "fast"),
        ("OUTRIG_TEST_ROOT_TWO_B_KEY", "sk-b", "haiku"),
    ] {
        let (tree, app) = owned(
            var,
            haiku,
            vec![("ROLE reviewer", reviewing(REVIEWS))],
            move |builder| {
                builder.secrets(move |name: &str| (name == var).then(|| key.to_string()))
            },
        )
        .await;
        let spec = ConstructSpec::new("review.agents:Reviewer", model)
            .arg("task", Argument::data(json!(null)));
        let root = within(tree.session.construct(spec))
            .await
            .expect("constructed");
        within(root.ready()).await.expect("ready");
        ends.push((tree, app, key, model));
    }
    for (tree, _app, key, model) in ends {
        let (report, _, requests) = tree.end().await;
        assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
        assert!(!requests.is_empty());
        let identifier = match model {
            "haiku" => "claude-haiku-test",
            _ => super::mock_http::MODEL,
        };
        for request in &requests {
            assert_eq!(request.header("x-api-key"), Some(key), "{key}");
            assert_eq!(request.body["model"], identifier, "{key}");
            assert!(!system_text(&request.body).contains("PROFILE PREAMBLE"));
        }
    }
}

#[cfg(feature = "e2e")]
mod e2e {
    use std::collections::BTreeMap;
    use std::path::Path;

    use super::*;
    use crate::config::{Config, MountAccess};
    use crate::python::testing::{ALPINE, PYTHON_ALPINE, pull};
    use crate::{LaunchSpec, MountSpec};

    /// OR-A2-3's images: two sessions in one process, each in its own container from its own
    /// image and with its own key, run a root each, and each root sees its own image alone.
    #[tokio::test]
    async fn two_roots_run_in_their_own_sessions_containers() {
        pull(ALPINE).await;
        pull(PYTHON_ALPINE).await;
        let mut ends = Vec::new();
        for (image, var, key, has_python) in [
            (ALPINE, "OUTRIG_TEST_ROOT_IMAGE_A_KEY", "sk-a", "False"),
            (
                PYTHON_ALPINE,
                "OUTRIG_TEST_ROOT_IMAGE_B_KEY",
                "sk-b",
                "True",
            ),
        ] {
            let logs = tempfile::tempdir().expect("a logs dir");
            let (dir, spec) = application();
            // Its orienting round, its one round, says whether its image has a Python of its own.
            let probe = serving("import os\nprint(os.path.exists('/usr/local/bin/python3'))");
            let (addr, requests, _) =
                super::super::mock_http::routed(vec![("ROLE reviewer", probe)], None).await;
            let session = SessionBuilder::new(
                super::super::children_tests::config(addr, var, ""),
                None,
                None,
            )
            .no_primary()
            .application(spec)
            .secrets(move |name: &str| (name == var).then(|| key.to_string()))
            .container(LaunchSpec::from_image(
                image,
                BTreeMap::new(),
                logs.path().to_path_buf(),
            ))
            .start()
            .await
            .unwrap_or_else(|e| panic!("{e}"));
            let root = within(session.construct(reviewer()))
                .await
                .expect("constructed");
            within(root.ready()).await.expect("ready");
            ends.push((session, requests, root, key, has_python, logs, dir));
        }
        for (session, mut requests, root, key, has_python, _logs, _dir) in ends {
            let child = agent_of(&root);
            let report = super::super::agent_tests::shut_down(session).await;
            assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
            let made = super::super::mock_http::drain(&mut requests);
            assert!(
                made.iter()
                    .all(|request| request.header("x-api-key") == Some(key))
            );
            // Its probe's line, then what its construction printed, which its first result
            // carries.
            let printed =
                super::super::agent_tests::tool_result(made.last().expect("a call"), "s0");
            assert_eq!(
                printed.lines().next(),
                Some(has_python),
                "{child} on its own image: {printed}"
            );
        }
    }

    /// A `ProjectReader` the application holds, whose one channel answers a question about the
    /// project under `root`.
    const READER: &str = r#"
import outrig


class ProjectReader(outrig.Agent):
    """You read the project under the directory `root` names, and answer questions about it from
    what its files say. Start with its README and its manifests."""

    def __init__(self, root):
        super().__init__(root=root)

    @outrig.agent
    async def explain(self, question: str) -> str:
        """Answer `question` about the project in a few sentences of plain text."""
        ...
"#;

    /// Against a real model, opted into with `OUTRIG_E2E_REAL_API=1` and
    /// `OUTRIG_E2E_GLOBAL_CONFIG` naming a global configuration whose providers and
    /// `default-model` it runs on, their keys in the environment: a Rust owner provisions an
    /// application whose root answers "What does this project do?" about this repository,
    /// mounted read-only so the model cannot change it, and the session's report is clean.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_constructed_root_answers_about_this_repository() {
        if std::env::var("OUTRIG_E2E_REAL_API").ok().as_deref() != Some("1") {
            eprintln!(
                "[outrig-e2e] skipping a_constructed_root_answers_about_this_repository (set \
                 OUTRIG_E2E_REAL_API=1 and OUTRIG_E2E_GLOBAL_CONFIG to enable)"
            );
            return;
        }
        let global = std::env::var("OUTRIG_E2E_GLOBAL_CONFIG").expect(
            "OUTRIG_E2E_REAL_API=1 set without OUTRIG_E2E_GLOBAL_CONFIG -- name the global \
             configuration that declares the model",
        );
        pull(ALPINE).await;
        let repository = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("this repository");
        let app = tempfile::tempdir().expect("an application directory");
        std::fs::create_dir_all(app.path().join("reader")).expect("the package");
        std::fs::write(app.path().join("reader/__init__.py"), "").expect("write");
        std::fs::write(app.path().join("reader/agents.py"), READER).expect("write");
        let logs = tempfile::tempdir().expect("a logs dir");
        let config =
            Config::load(app.path(), Some(Path::new(&global))).unwrap_or_else(|e| panic!("{e}"));
        let model = config.default_model.clone().expect("a default-model");
        let session = SessionBuilder::new(config, None, None)
            .no_primary()
            .application(ApplicationSpec::directory(app.path()).imports(["reader.agents"]))
            .container(
                LaunchSpec::from_image(ALPINE, BTreeMap::new(), logs.path().to_path_buf())
                    .with_mount(MountSpec::new(
                        &repository,
                        &repository,
                        MountAccess::ReadOnly,
                    )),
            )
            .construct(
                ConstructSpec::new("reader.agents:ProjectReader", model).arg(
                    "root",
                    Argument::data(json!(repository.to_str().expect("a UTF-8 path"))),
                ),
            )
            .start()
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let root = session.constructed().expect("the builder's root");
        let wait = std::time::Duration::from_secs(600);
        tokio::time::timeout(wait, root.ready())
            .await
            .expect("ready in time")
            .expect("ready");
        let request = root
            .request("explain", json!("What does this project do?"))
            .expect("sent");
        let answer = tokio::time::timeout(wait, request.outcome())
            .await
            .expect("answered in time")
            .expect("answered");
        let answer: String = serde_json::from_str(&answer).expect("a str");
        assert!(!answer.trim().is_empty(), "{answer}");
        let report = super::super::agent_tests::shut_down(session).await;
        assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    }
}

/// The conversation of `root`, once nothing of it runs: its round over, the closing turn of the
/// request it answered committed.
async fn exported(
    session: &crate::harness::Session,
    root: &RootHandle,
) -> crate::harness::history::Conversation {
    let agent = agent_of(root);
    within(async {
        loop {
            match session.export_history(&agent) {
                Ok(conversation) => return conversation,
                Err(SessionError::Busy(_)) => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Err(other) => panic!("{other}"),
            }
        }
    })
    .await
}

/// A root that answered a request is exported with its record -- launched by the owner, at
/// depth 1 -- and its conversation attached to a root the builder constructs: that root's
/// orienting round opens on the attached turns, numbered after their last round. Constructed on a
/// started session, through `Session::construct`, a root is attached to the same way.
#[tokio::test]
async fn a_roots_conversation_is_attached_to_the_root_its_spec_constructs() {
    let var = "OUTRIG_TEST_ROOT_ATTACH_KEY";
    let (tree, _app) = owned(
        var,
        "",
        vec![("ROLE reviewer", reviewing(REVIEWS))],
        |builder| builder,
    )
    .await;
    let root = within(tree.session.construct(reviewer()))
        .await
        .expect("constructed");
    within(root.ready()).await.expect("ready");
    let request = root.request("review", json!("src/main.py")).expect("sent");
    within(request.outcome()).await.expect("answered");
    let conversation = exported(&tree.session, &root).await;
    let written = serde_json::to_value(&conversation).expect("encodes");
    assert_eq!(written["agent"]["id"], agent_of(&root));
    assert_eq!(written["agent"]["parent"], "owner");
    assert_eq!(written["agent"]["depth"], 1);
    assert_eq!(written["agent"]["class"], "review.agents.Reviewer");
    let last = conversation.turns.last().expect("turns").round;
    assert_eq!(last, 2, "its orienting round, and the request's");
    let turns = conversation.turns.len();
    tree.end().await;

    let attached = conversation.clone();
    let (tree, _app) = owned(
        var,
        "",
        vec![("ROLE reviewer", reviewing(REVIEWS))],
        move |builder| builder.construct(reviewer().history(attached)),
    )
    .await;
    let built = tree.session.constructed().expect("the builder's root");
    within(built.ready()).await.expect("ready");
    let later = within(tree.session.construct(reviewer().history(conversation)))
        .await
        .expect("constructed");
    within(later.ready()).await.expect("ready");
    let ids = [agent_of(&built), agent_of(&later)];
    let (_, events, requests) = tree.end().await;
    let made = of_agent(&requests, "ROLE reviewer");
    for id in &ids {
        let subject = format!("agent/{id}");
        let opened = kind(&events, "round.started", Some(&subject));
        assert_eq!(data(opened[0])["round"], last + 1, "{id}");
        let imported = kind(&events, "history.imported", Some(&subject));
        assert_eq!(data(imported[0])["turns"], turns, "{id}");
    }
    // Each orienting round's first request carries the code the earlier root ran.
    let orienting: Vec<_> = made.iter().filter(|request| launching(request)).collect();
    assert_eq!(orienting.len(), 2);
    for request in orienting {
        assert!(
            request
                .body
                .to_string()
                .contains("runtime.channels['review'].receive()"),
            "{:#}",
            request.body
        );
    }
}

/// An export waits for nothing: refused while the root's round is open, naming the round, while
/// another root at rest exports.
#[tokio::test]
async fn an_export_is_refused_while_the_roots_round_runs_and_not_for_another_root() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_EXPORT_BUSY_KEY",
        "",
        vec![
            ("ROLE reviewer", stalling()),
            ("ROLE holder", reviewing("pass")),
        ],
        |builder| builder,
    )
    .await;
    let busy = within(tree.session.construct(reviewer()))
        .await
        .expect("constructed");
    within(busy.ready()).await.expect("ready");
    let idle = within(
        tree.session.construct(
            ConstructSpec::new("review.agents:Holder", "fast")
                .arg("task", Argument::data(json!({"title": "t", "priority": 1}))),
        ),
    )
    .await
    .expect("constructed");
    within(idle.ready()).await.expect("ready");
    let _open = busy.request("review", json!("src/main.py")).expect("sent");
    tree.seen("round.started", 3).await;
    match tree.session.export_history(&agent_of(&busy)) {
        Err(SessionError::Busy(why)) => assert!(why.contains("is in round 2"), "{why}"),
        other => panic!("refused while its round runs: {other:?}"),
    }
    let conversation = tree
        .session
        .export_history(&agent_of(&idle))
        .expect("the other root is at rest");
    assert_eq!(conversation.turns.len(), 1, "its orienting round's turn");
    // Admission closing stops the busy root's round where it waits on its model, and the root
    // exports once it has: its round is over however it ended.
    tree.session.close_admission();
    let conversation = exported(&tree.session, &busy).await;
    assert_eq!(conversation.turns.len(), 1, "its orienting round's turn");
    tree.end().await;
}

/// A requested hook runs on the instance's loop and returns data, a typed exception, or a
/// deadline; the base method contributes none for an instance without an override.
#[tokio::test]
async fn application_assessment_is_optional_bounded_and_preserves_errors() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_ASSESS_HOOK_KEY",
        "",
        vec![
            (
                "ROLE reviewer",
                ready_then(scripted(vec![text_reply("done")])),
            ),
            (
                "ROLE assessment slow",
                ready_then(scripted(vec![text_reply("done")])),
            ),
            (
                "ROLE assessment retry",
                ready_then(scripted(vec![text_reply("done")])),
            ),
            (
                "ROLE assessment large",
                ready_then(scripted(vec![text_reply("done")])),
            ),
            (
                "ROLE assessment broken message",
                ready_then(scripted(vec![text_reply("done")])),
            ),
            (
                "ROLE assessment invalid",
                ready_then(scripted(vec![text_reply("done")])),
            ),
            (
                "ROLE assessment raising",
                ready_then(scripted(vec![text_reply("done")])),
            ),
            (
                "ROLE holder",
                ready_then(scripted(vec![text_reply("done")])),
            ),
        ],
        |builder| builder,
    )
    .await;
    let cases = [
        ("Reviewer", "value"),
        ("AssessmentSlow", "timeout"),
        ("AssessmentRaising", "error"),
        ("AssessmentInvalid", "invalid"),
        ("AssessmentBrokenMessage", "broken"),
        ("AssessmentLarge", "large"),
        ("AssessmentRetry", "retry"),
        ("Holder", "none"),
    ];
    for (class, expected) in cases {
        let spec = if class == "Holder" {
            ConstructSpec::new("review.agents:Holder", "fast")
                .arg("task", Argument::data(json!({"title": "t", "priority": 1})))
        } else {
            ConstructSpec::new(format!("review.agents:{class}"), "fast")
                .arg("task", Argument::data(json!({"title": "t", "priority": 1})))
        };
        let root = within(tree.session.construct(spec))
            .await
            .expect("construct");
        within(root.ready()).await.expect("orienting round");
        let id = agent_of(&root);
        let assessed = within(tree.session.assess(AssessOptions {
            hook: true,
            consult: false,
            deadline: std::time::Duration::from_millis(if expected == "timeout" {
                100
            } else {
                3000
            }),
        }))
        .await;
        let application = assessed
            .loops
            .iter()
            .find(|row| row.agent == id)
            .and_then(|row| row.application.as_ref())
            .expect("hook result");
        assert_eq!(
            assessed
                .loops
                .iter()
                .find(|row| row.agent == id)
                .unwrap()
                .hook_ran,
            if expected == "timeout" {
                None
            } else {
                Some(true)
            },
            "{class}: {application:?}"
        );
        match expected {
            "value" => assert_eq!(*application, Fact::Present(Some(json!({"index": "stale"})))),
            "none" => assert_eq!(*application, Fact::Present(None)),
            "timeout" => assert_eq!(*application, Fact::TimedOut),
            "error" => assert!(
                matches!(application, Fact::Unavailable { why }
                if why.contains("ValueError: bad index")),
                "{application:?}"
            ),
            "retry" => assert_eq!(*application, Fact::Present(Some(json!({"index": 1})))),
            "large" => assert!(
                matches!(application, Fact::Unavailable { why }
                if why.contains("reply limit")),
                "{application:?}"
            ),
            "broken" => assert!(
                matches!(application, Fact::Unavailable { why }
                if why.contains("Broken") && why.contains("could not be read")),
                "{application:?}"
            ),
            "invalid" => assert!(
                matches!(application, Fact::Unavailable { why }
                if why.contains("TypeError") && why.contains("serializable subset")),
                "{application:?}"
            ),
            _ => unreachable!(),
        }
        if expected == "timeout" {
            let kernel = tree.session.interpreter().for_agent(&id);
            assert_eq!(
                kernel.pending_assessments(),
                0,
                "timed-out hook retained a query"
            );
        }
        within(root.release()).await;
        if expected == "timeout" {
            assert_eq!(
                tree.session
                    .interpreter()
                    .for_agent(&id)
                    .pending_assessments(),
                0,
                "released root retained a hook query"
            );
        }
    }
    let (_, events, _) = tree.end().await;
    assert!(
        kind(&events, "continuation.assessed", None)
            .iter()
            .any(|event| data(event)["hook"] == true),
        "no confirmed hook diagnostic"
    );
}

/// A session without a primary consults its roots, not local request children; the runner's
/// advisory round leaves the ordinary request baseline alone.
#[tokio::test]
async fn consulting_a_root_opens_one_advisory_round() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_CONSULT_KEY",
        "",
        vec![(
            "ROLE reviewer",
            ready_then(scripted(vec![text_reply("restore is cheap")])),
        )],
        |builder| builder,
    )
    .await;
    let root = within(tree.session.construct(reviewer()))
        .await
        .expect("root");
    within(root.ready()).await.expect("oriented");
    let options = AssessOptions {
        consult: true,
        ..Default::default()
    };
    let assessed = within(tree.session.assess(options)).await;
    assert_eq!(assessed.advice.len(), 1);
    assert_eq!(assessed.advice[0].agent, agent_of(&root));
    assert_eq!(
        assessed.advice[0].text,
        Fact::Present("restore is cheap".into())
    );
    let (_, events, requests) = tree.end().await;
    let assessed_events = kind(&events, "continuation.assessed", None);
    assert_eq!(assessed_events.len(), 1);
    assert_eq!(data(assessed_events[0])["consulted"], true);
    let root_calls = of_agent(&requests, "ROLE reviewer");
    assert_eq!(root_calls.len(), 2);
    assert_eq!(
        opening(root_calls[1]),
        format!("[outrig] {}.", crate::harness::assessment::CONSULT_OPENING)
    );
}

/// A consultation that misses the bound reports unavailable; its round is not aborted just
/// because the owner stopped waiting for advice.
#[tokio::test]
async fn consultation_deadline_does_not_cancel_the_roots_round() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_CONSULT_TIMEOUT_KEY",
        "",
        vec![("ROLE reviewer", stalling())],
        |builder| builder,
    )
    .await;
    let root = within(tree.session.construct(reviewer()))
        .await
        .expect("root");
    within(root.ready()).await.expect("oriented");
    let assessed = within(tree.session.assess(AssessOptions {
        deadline: std::time::Duration::from_millis(30),
        consult: true,
        hook: false,
    }))
    .await;
    assert!(
        matches!(&assessed.advice[0].text, Fact::Unavailable { why }
        if why.contains("deadline")),
        "{:?}",
        assessed.advice
    );
    tree.seen("round.started", 2).await;
    let (_, _, requests) = tree.end().await;
    assert_eq!(of_agent(&requests, "ROLE reviewer").len(), 2);
}

/// A consultation queued while a request round is ending is not its warning round: the
/// following ordinary warning still happens, and only that warning can trigger cancellation.
#[tokio::test]
async fn consultation_does_not_advance_a_request_warning_baseline() {
    host_round_preserves_request_warning(false).await;
}

#[tokio::test]
async fn preparation_does_not_advance_a_request_warning_baseline() {
    host_round_preserves_request_warning(true).await;
}

async fn host_round_preserves_request_warning(preparation: bool) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;
    let calls = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (ordered, started, proceed) = (
        Arc::clone(&calls),
        Arc::clone(&entered),
        Arc::clone(&release),
    );
    let responder: Responder = Arc::new(move |_| {
        let n = ordered.fetch_add(1, Ordering::SeqCst);
        let entered = Arc::clone(&started);
        let release = Arc::clone(&proceed);
        Box::pin(async move {
            match n {
                0 => submit("c1", &py("d = await runtime.channels['review'].receive()")),
                1 => {
                    entered.notify_one();
                    release.notified().await;
                    text_reply("taken")
                }
                2 => text_reply("advice"),
                _ => text_reply("unchanged"),
            }
        })
    });
    let (tree, _app) = owned(
        if preparation {
            "OUTRIG_TEST_ROOT_PREPARE_EXEMPT_KEY"
        } else {
            "OUTRIG_TEST_ROOT_CONSULT_EXEMPT_KEY"
        },
        "",
        vec![("ROLE reviewer", ready_then(responder))],
        |builder| builder,
    )
    .await;
    let root = within(tree.session.construct(reviewer()))
        .await
        .expect("root");
    within(root.ready()).await.expect("oriented");
    let request = root.request("review", json!("a.py")).expect("sent");
    within(entered.notified()).await;
    let options = AssessOptions {
        consult: true,
        ..Default::default()
    };
    let assessment = async {
        if preparation {
            let Fact::Present(result) = tree
                .session
                .prepare(crate::harness::PrepareOptions::default())
                .await
            else {
                panic!("preparation did not finish");
            };
            result.rounds[0].text.clone()
        } else {
            tree.session.assess(options).await.advice[0].text.clone()
        }
    };
    let freeing = async {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        release.notify_one();
    };
    let (assessment, ()) = within(async { tokio::join!(assessment, freeing) }).await;
    assert_eq!(assessment, Fact::Present("advice".into()));
    let Err(RootError::Cancelled(why)) = within(request.outcome()).await else {
        panic!("the request was not cancelled after the warning");
    };
    assert!(why.contains("without answering it"), "{why}");
    let (_, events, requests) = tree.end().await;
    let rounds = of_agent(&requests, "ROLE reviewer");
    assert_eq!(rounds.len(), 6, "{rounds:?}");
    let notice = if preparation {
        "a save is being taken"
    } else {
        "nothing is being saved"
    };
    assert!(opening(rounds[3]).contains(notice));
    assert!(
        opening(rounds[5]).contains("cancelled"),
        "{}",
        opening(rounds[5])
    );
    let ended = kind(&events, "agent.request.ended", None);
    assert_eq!(ended.len(), 1, "{ended:?}");
    let result = data(ended[0]);
    let counted = result["rounds"].as_array().expect("rounds");
    assert!(
        !counted.contains(&json!(3)),
        "advisory round was counted on the request: {counted:?}"
    );
    let cancelled = kind(&events, "agent.request.cancelled", None);
    assert_eq!(cancelled.len(), 1, "{cancelled:?}");
    let completed = kind(&events, "model.round.completed", None);
    assert!(
        completed
            .last()
            .is_some_and(|round| cancelled[0].id > round.id),
        "request ended before the warning round finished"
    );
}

/// Admission closing while the consultation's model call is open ends the owner's wait, not
/// the already-open round. Its answer cannot be mistaken for advice at the close.
#[tokio::test]
async fn consultation_in_progress_at_close_discards_its_advice() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_CONSULT_CLOSE_KEY",
        "",
        vec![("ROLE reviewer", stalling())],
        |builder| builder,
    )
    .await;
    let root = within(tree.session.construct(reviewer()))
        .await
        .expect("root");
    within(root.ready()).await.expect("oriented");
    let assessment = tree.session.assess(AssessOptions {
        deadline: std::time::Duration::from_secs(10),
        consult: true,
        hook: false,
    });
    let close = async {
        tree.seen("round.started", 2).await;
        tree.session.close_admission();
    };
    let (assessed, ()) = within(async { tokio::join!(assessment, close) }).await;
    assert!(
        matches!(&assessed.advice[0].text, Fact::Unavailable { why }
        if why.contains("closing")),
        "{:?}",
        assessed.advice
    );
    let (_, _, requests) = tree.end().await;
    assert_eq!(of_agent(&requests, "ROLE reviewer").len(), 2);
}

/// A session with no primary asks every root once, not just the first one or its local children.
#[tokio::test]
async fn consultation_reaches_each_root_without_a_primary() {
    let responder: Responder = Arc::new(|_| Box::pin(async { text_reply("advice") }));
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_CONSULT_ALL_KEY",
        "",
        vec![("ROLE reviewer", ready_then(responder))],
        |builder| builder,
    )
    .await;
    let first = within(tree.session.construct(reviewer()))
        .await
        .expect("first root");
    let second = within(tree.session.construct(reviewer()))
        .await
        .expect("second root");
    within(first.ready()).await.expect("first ready");
    within(second.ready()).await.expect("second ready");
    let assessed = within(tree.session.assess(AssessOptions {
        consult: true,
        ..Default::default()
    }))
    .await;
    assert_eq!(assessed.advice.len(), 2);
    assert_eq!(assessed.advice[0].agent, agent_of(&first));
    assert_eq!(assessed.advice[1].agent, agent_of(&second));
    assert!(
        assessed
            .advice
            .iter()
            .all(|advice| advice.text == Fact::Present("advice".into()))
    );
    let (_, _, requests) = tree.end().await;
    assert_eq!(of_agent(&requests, "ROLE reviewer").len(), 4);
}

/// Releasing a kernel while its hook is suspended forgets the host registration even if no
/// assessment reply can come from a cancelled Python coroutine.
#[tokio::test]
async fn a_released_root_forgets_its_unanswered_hook_query() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ASSESS_RELEASE_QUERY_KEY",
        "",
        vec![(
            "ROLE assessment slow",
            ready_then(scripted(vec![text_reply("done")])),
        )],
        |builder| builder,
    )
    .await;
    let spec = ConstructSpec::new("review.agents:AssessmentSlow", "fast")
        .arg("task", Argument::data(json!({"title": "t", "priority": 1})));
    let root = within(tree.session.construct(spec)).await.expect("root");
    within(root.ready()).await.expect("ready");
    let agent = agent_of(&root);
    let kernel = tree.session.interpreter().for_agent(&agent);
    let awaiting = tokio::spawn({
        let kernel = kernel.clone();
        async move { kernel.assess().await }
    });
    within(async {
        while kernel.pending_assessments() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await;
    within(root.release()).await;
    assert_eq!(kernel.pending_assessments(), 0);
    assert!(within(awaiting).await.expect("join").is_err());
    tree.end().await;
}

/// Each root contributes to the session-wide selection, attributed to its own kernel.
#[tokio::test]
async fn preparation_reaches_each_root_and_attributes_its_designation() {
    use crate::harness::PrepareOptions;
    let responder: Responder = Arc::new(|request| {
        let response = if super::children_tests::after_result(request) {
            text_reply("prepared")
        } else {
            submit(
                "designate",
                &py("runtime.continuation.designate(data={'ticket_' + str(id(self)): 'kept'})"),
            )
        };
        Box::pin(async move { response })
    });
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_PREPARE_ALL_KEY",
        "",
        vec![("ROLE reviewer", ready_then(responder))],
        |builder| builder,
    )
    .await;
    let first = within(tree.session.construct(reviewer())).await.unwrap();
    let second = within(tree.session.construct(reviewer())).await.unwrap();
    within(first.ready()).await.unwrap();
    within(second.ready()).await.unwrap();
    let Fact::Present(result) = within(tree.session.prepare(PrepareOptions::default())).await
    else {
        panic!("preparation unavailable");
    };
    assert_eq!(result.rounds.len(), 2);
    assert_eq!(result.designation.data.len(), 2);
    let ids: Vec<_> = result.rounds.iter().map(|row| row.agent.as_str()).collect();
    assert!(
        result
            .designation
            .data
            .iter()
            .all(|datum| ids.contains(&datum.agent.as_str()))
    );
    assert_ne!(
        result.designation.data[0].agent,
        result.designation.data[1].agent
    );
    assert_eq!(tree.session.designated(), result.designation);
    let (_, events, requests) = tree.end().await;
    assert_eq!(kind(&events, "continuation.designated", None).len(), 1);
    assert_eq!(of_agent(&requests, "ROLE reviewer").len(), 6);
}

/// Closing ends the owner's wait without claiming the agent completed preparation.
#[tokio::test]
async fn preparation_in_progress_at_close_is_unavailable() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_PREPARE_CLOSE_KEY",
        "",
        vec![("ROLE reviewer", stalling())],
        |builder| builder,
    )
    .await;
    let root = within(tree.session.construct(reviewer())).await.unwrap();
    within(root.ready()).await.unwrap();
    let preparation = tree
        .session
        .prepare(crate::harness::PrepareOptions::default());
    let close = async {
        tree.seen("round.started", 2).await;
        tree.session.close_admission();
    };
    let (prepared, ()) = within(async { tokio::join!(preparation, close) }).await;
    assert!(matches!(prepared, Fact::Unavailable { why } if why.contains("closing")));
    let (_, _, requests) = tree.end().await;
    assert_eq!(of_agent(&requests, "ROLE reviewer").len(), 2);
}

#[tokio::test]
async fn failed_root_launch_retires_queued_preparation_and_releases_the_gate() {
    use crate::harness::{AgentKind, PrepareOptions};
    use std::time::Duration;
    let flags = tempfile::tempdir().unwrap();
    let entered = flags.path().join("entered");
    let release = flags.path().join("release");
    let (tree, _app) = owned(
        "OUTRIG_TEST_PREPARE_FAILED_LAUNCH_KEY",
        "",
        vec![(
            "ROLE reviewer",
            ready_then(Arc::new(|_| Box::pin(async { text_reply("reviewed") }))),
        )],
        |builder| builder,
    )
    .await;
    let healthy = within(tree.session.construct(reviewer())).await.unwrap();
    within(healthy.ready()).await.unwrap();
    let spec = ConstructSpec::new("review.agents:PreparationFailure", "fast")
        .arg("entered", Argument::data(json!(entered)))
        .arg("release", Argument::data(json!(release)));
    let constructing = tree.session.construct(spec);
    let preparing = async {
        within(async {
            while !entered.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        let options = PrepareOptions {
            deadline: Duration::from_millis(100),
            ..Default::default()
        };
        assert!(matches!(
            within(tree.session.prepare(options)).await,
            Fact::TimedOut
        ));
        std::fs::write(&release, "release").unwrap();
        within(async {
            while tree.session.roster().agents.iter().any(|row| {
                matches!(&row.kind,
                AgentKind::Root { class } if class.ends_with("PreparationFailure"))
            }) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        let options = PrepareOptions {
            deadline: Duration::from_secs(2),
            ..Default::default()
        };
        let Fact::Present(reviewed) = within(tree.session.prepare(options)).await else {
            panic!("failed launch stranded the preparation gate");
        };
        assert_eq!(reviewed.rounds.len(), 1);
        assert_eq!(reviewed.rounds[0].text, Fact::Present("reviewed".into()));
        assert!(reviewed.designation.at.is_some());
    };
    let (failed, ()) = within(async { tokio::join!(constructing, preparing) }).await;
    let failed = failed.expect("the owner receives a handle before construction ends");
    let error = within(failed.ready())
        .await
        .expect_err("the gated constructor failed");
    assert!(
        error
            .to_string()
            .contains("deliberate preparation constructor failure"),
        "{error}"
    );
    tree.end().await;
}

#[tokio::test]
async fn stopped_root_preparation_is_not_a_completed_review() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_PREPARE_ROOT_STOP_KEY",
        "tool-call-max = 1",
        vec![(
            "ROLE reviewer",
            ready_then(Arc::new(|_| {
                Box::pin(async { submit("cap", &py("x = 1")) })
            })),
        )],
        |builder| builder,
    )
    .await;
    let root = within(tree.session.construct(reviewer())).await.unwrap();
    within(root.ready()).await.unwrap();
    for refresh in [true, false] {
        let options = crate::harness::PrepareOptions {
            refresh,
            ..Default::default()
        };
        let Fact::Present(prepared) = within(tree.session.prepare(options)).await else {
            panic!("preparation did not return its stopped result");
        };
        assert!(prepared.refreshed);
        assert!(prepared.designation.at.is_none());
        assert!(
            matches!(&prepared.rounds[0].text, Fact::Unavailable { why }
            if why.contains("tool-call iteration max")),
            "{:?}",
            prepared.rounds
        );
    }
    tree.end().await;
}

/// Root adoption rebuilds the runtime wrapper, not the kernel's plans cache or write lock.
#[tokio::test]
async fn a_roots_constructor_retains_the_same_plans_across_adoption() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_PLANS_ADOPTION",
        "",
        vec![(
            "ROLE root-planner",
            reviewing(&py(r#"
            import json
            d = await runtime.channels['inspect'].receive()
            saved = self.saved_plans
            lst = await saved.create("migration", id="migration", items=["scan"])
            result = {"same": saved is runtime.plans,
                      "retained_runtime": self.saved_runtime.plans is runtime.plans,
                      "revisions": [saved.view().revision, runtime.plans.view().revision],
                      "visible": [x.id for x in runtime.plans.view().lists]}
            if saved is runtime.plans:
                def add(plans, text):
                    async def write():
                        return (await plans["migration"].add(text)).revision
                    return asyncio.run(write())
                revisions = await asyncio.gather(asyncio.to_thread(add, saved, "patch"),
                    asyncio.to_thread(add, runtime.plans, "verify"))
                result["writes"] = sorted(revisions)
                result["final_revision"] = runtime.plans.view().revision
                result["items"] = sorted(item.text for item in lst.items)
                result["same_snapshot"] = saved.view() == runtime.plans.view()
            await d.reply(json.dumps(result))
        "#)),
        )],
        |builder| builder,
    )
    .await;
    let root = within(
        tree.session
            .construct(ConstructSpec::new("review.agents:Planner", "fast")),
    )
    .await
    .expect("root");
    within(root.ready()).await.expect("ready");
    let request = root.request("inspect", json!("plans")).expect("sent");
    let reply = within(request.outcome()).await.expect("answered");
    let text: String = serde_json::from_str(&reply).expect("string reply");
    let result: serde_json::Value = serde_json::from_str(&text).expect("plan facts");
    let host = tree.session.children().plan_record(&agent_of(&root));
    tree.end().await;
    assert_eq!(
        result,
        json!({
            "same": true, "retained_runtime": true, "revisions": [1, 1],
            "visible": ["migration"], "writes": [2, 3], "final_revision": 3,
            "items": ["patch", "scan", "verify"], "same_snapshot": true,
        })
    );
    assert_eq!(host["revision"], result["final_revision"]);
    assert_eq!(host["lists"][0]["items"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn constructor_plan_writes_are_published_before_the_first_model_call() {
    let (tree, _app) = owned(
        "OUTRIG_TEST_CONSTRUCTOR_PLAN_PUBLICATION",
        "",
        vec![(
            "ROLE initializing-planner",
            scripted(vec![
                submit(
                    "initialized",
                    &py(r#"
                created = await self.created
                assert created.id == 'initial'
                assert runtime.plans.view().revision == 1
                assert runtime.plans['initial'].items[0].text == 'constructor item'
            "#),
                ),
                text_reply("ready"),
            ]),
        )],
        |builder| builder,
    )
    .await;
    let root = within(tree.session.construct(ConstructSpec::new(
        "review.agents:InitializingPlanner",
        "fast",
    )))
    .await
    .expect("root");
    within(root.ready()).await.expect("ready");
    let host = tree.session.children().plan_record(&agent_of(&root));
    assert_eq!(host["revision"], 1);
    assert_eq!(host["lists"][0]["id"], "initial");
    let (_, _, requests) = tree.end().await;
    let requests = of_agent(&requests, "ROLE initializing-planner");
    let first = requests[0].body.to_string();
    assert!(first.contains("planner/lists"), "{first}");
    assert!(first.contains("constructor intent") && first.contains("constructor item"));
}

#[tokio::test]
async fn resumed_owner_root_reads_data_during_construction_and_opens_on_notice() {
    let var = "OUTRIG_TEST_ROOT_RESUME_NOTICE_KEY";
    let (tree, _app) = owned(var, "", vec![("ROLE reviewer", reviewing(REVIEWS))], |b| b).await;
    let root = within(tree.session.construct(reviewer())).await.unwrap();
    within(root.ready()).await.unwrap();
    let conversation = exported(&tree.session, &root).await;
    let previous_round = conversation.turns.last().unwrap().round;
    let previous_turns = conversation.turns.len();
    let previous_spent = conversation
        .continuation
        .model_requests
        .as_ref()
        .unwrap()
        .spent;
    tree.end().await;

    let source = format!(
        r#"
assert self.restored_ticket == {{'upload': 'u-42'}}
assert len(runtime.history.turns) == {previous_turns}
assert runtime.continuation.manifest['fixture'] == 'full manifest'
assert 'ticket' not in globals()
print('restored root checked')
"#
    );
    let storage = Arc::new(crate::harness::cut::MemoryStorage::default());
    let (mut tree, _app) = owned(
        var,
        "",
        vec![(
            "ROLE restored-reviewer",
            scripted(vec![
                submit("check", &py(&source)),
                text_reply("ready after resume"),
            ]),
        )],
        |b| b.storage(storage.clone()),
    )
    .await;
    let notice = "[outrig] RESUME FIXTURE: new interpreter; nothing ran again. Upload u-42 remains uncertain.";
    let outcome = crate::harness::ResumeOutcome {
        identity: "fixture".into(),
        checkpoint: None,
        restored: vec!["ticket".into()],
        omitted: vec![],
        kept: vec![],
        lost: vec![],
        changed: vec![],
        alias_fallback: None,
        notice: notice.into(),
        notice_omitted: 0,
    };
    within(
        tree.session.install_resume(
            outcome,
            json!({"ticket": {"upload": "u-42"}})
                .as_object()
                .unwrap()
                .clone(),
            json!({"fixture": "full manifest"}),
            Some(conversation),
            &mut Default::default(),
        ),
    )
    .await
    .unwrap();
    let options = || crate::harness::SaveOptions {
        preparation: None,
        ..Default::default()
    };
    let saved = within(tree.session.save(options())).await;
    assert_eq!(
        saved.status,
        crate::harness::CutStatus::Refused,
        "{saved:?}"
    );
    assert!(
        !saved.staged
            && saved
                .blockers
                .iter()
                .any(|b| b.contains("required resumed root"))
    );
    tree.session = match within(tree.session.sleep(options())).await {
        crate::harness::SleepOutcome::NotStaged { session, cut } => {
            assert_eq!(cut.status, crate::harness::CutStatus::Refused, "{cut:?}");
            assert!(
                cut.blockers
                    .iter()
                    .any(|b| b.contains("required resumed root"))
            );
            *session
        }
        _ => panic!("pending root sleep must refuse without staging"),
    };
    // Neither a resolution failure nor a constructor exception consumes the continuation.
    for spec in [
        ConstructSpec::new("review.agents:RestoredReviewer", "missing-model"),
        ConstructSpec::new("review.agents:Raising", "fast"),
    ] {
        let rejected = within(tree.session.construct(spec)).await.unwrap();
        assert!(rejected.id().is_none());
        assert!(within(rejected.ready()).await.is_err());
        let saved = within(tree.session.save(options())).await;
        assert!(
            !saved.staged
                && saved
                    .blockers
                    .iter()
                    .any(|b| b.contains("required resumed root")),
            "{saved:?}"
        );
        tree.session = match within(tree.session.sleep(options())).await {
            crate::harness::SleepOutcome::NotStaged { session, cut } => {
                assert!(
                    !cut.staged
                        && cut
                            .blockers
                            .iter()
                            .any(|b| b.contains("required resumed root"))
                );
                *session
            }
            _ => panic!("a rejected constructor must still block sleep"),
        };
    }
    let flags = tempfile::tempdir().unwrap();
    let entered = flags.path().join("entered");
    let release = flags.path().join("release");
    let constructing = tree.session.construct(
        ConstructSpec::new("review.agents:RestoredReviewer", "fast")
            .model_request_limit(std::num::NonZeroU32::new(50).unwrap())
            .arg("task", Argument::data(json!({"title": "t", "priority": 1})))
            .arg("entered", Argument::data(json!(entered)))
            .arg("release", Argument::data(json!(release))),
    );
    let cutting = async {
        while !entered.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let saved = within(tree.session.save(options())).await;
        assert!(
            !saved.staged
                && saved
                    .blockers
                    .iter()
                    .any(|b| b.contains("required resumed root")),
            "{saved:?}"
        );
        std::fs::write(&release, "release").unwrap();
    };
    let (root, ()) = within(async { tokio::join!(constructing, cutting) }).await;
    let root = root.unwrap();
    within(root.ready()).await.unwrap();
    assert!(
        tree.session
            .resumed()
            .unwrap()
            .notice
            .contains(&format!("{previous_spent} spent of 50"))
    );
    let history = exported(&tree.session, &root).await;
    assert_eq!(history.turns[previous_turns].round, previous_round + 1);
    assert!(
        serde_json::to_string(&history.turns[previous_turns])
            .unwrap()
            .contains("RESUME FIXTURE")
    );
    assert!(tree.session.pending_resume_cut_blocker().is_none());
    let saved = within(tree.session.save(options())).await;
    assert!(saved.staged, "{saved:?}");
    let mut publication = saved.publication.unwrap();
    within(publication.outcome()).await;
    let package =
        crate::harness::Storage::read(storage.as_ref(), saved.identity.as_deref().unwrap())
            .await
            .unwrap()
            .unwrap();
    assert_eq!(package.histories()[&agent_of(&root)].turns, history.turns);
    assert!(matches!(
        within(tree.session.prepare_sleep(options())).await,
        crate::harness::SleepPreparation::Committed { .. }
    ));
    let subject = format!("agent/{}", agent_of(&root));
    let (_, events, requests) = tree.end().await;
    let calls = of_agent(&requests, "ROLE restored-reviewer");
    assert!(opening(calls[0]).contains(notice), "{}", opening(calls[0]));
    assert!(!opening(calls[0]).contains("you have just been launched"));
    assert!(system_text(&calls[0].body).contains("first new round's opening"));
    assert!(
        exec_outputs(&events, &subject)
            .iter()
            .any(|text| text.contains("restored root checked"))
    );
}

#[tokio::test]
async fn cancelling_a_resumed_construction_closes_admission_instead_of_losing_the_notice() {
    let (mut tree, _app) = owned(
        "OUTRIG_TEST_CANCELLED_RESUME_CONSTRUCTION",
        "",
        vec![],
        |b| b.storage(Arc::new(crate::harness::cut::MemoryStorage::default())),
    )
    .await;
    let outcome = crate::harness::ResumeOutcome {
        identity: "cancel-fixture".into(),
        checkpoint: None,
        restored: vec![],
        omitted: vec![],
        kept: vec![],
        lost: vec![],
        changed: vec![],
        alias_fallback: None,
        notice: "[outrig] new interpreter; resume fixture".into(),
        notice_omitted: 0,
    };
    within(tree.session.install_resume(
        outcome,
        Default::default(),
        json!({}),
        None,
        &mut Default::default(),
    ))
    .await
    .unwrap();
    let flags = tempfile::tempdir().unwrap();
    let entered = flags.path().join("entered");
    let release = flags.path().join("release");
    let spec = ConstructSpec::new("review.agents:PreparationFailure", "fast")
        .arg("entered", Argument::data(json!(entered)))
        .arg("release", Argument::data(json!(release)));
    let mut constructing = Box::pin(tree.session.construct(spec));
    within(async {
        tokio::select! {
            result = &mut constructing => panic!("construction unexpectedly ended: {}", result.is_ok()),
            () = async {
                while !entered.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            } => {}
        }
    }).await;
    let cut = within(tree.session.save(crate::harness::SaveOptions {
        preparation: None,
        ..Default::default()
    }))
    .await;
    assert!(
        !cut.staged
            && cut
                .blockers
                .iter()
                .any(|b| b.contains("required resumed root")),
        "{cut:?}"
    );
    drop(constructing);
    std::fs::write(release, "release").unwrap();
    let refused = within(tree.session.construct(reviewer())).await.unwrap();
    assert!(refused.id().is_none());
    assert!(within(refused.ready()).await.is_err());
    let (_, _, calls) = tree.end().await;
    assert!(
        calls.is_empty(),
        "no root opens an unresumed round after cancellation"
    );
}

#[tokio::test]
async fn resumed_late_root_refreshes_live_binding_names_before_its_notice() {
    let var = "OUTRIG_TEST_LATE_ROOT_BINDING_REFRESH";
    let (tree, _app) = owned(var, "", vec![("ROLE reviewer", reviewing(REVIEWS))], |b| b).await;
    let root = within(tree.session.construct(reviewer())).await.unwrap();
    within(root.ready()).await.unwrap();
    let history = exported(&tree.session, &root).await;
    let root_id = agent_of(&root);
    tree.end().await;
    let manifest = crate::harness::Manifest {
        version: 1,
        identity: "late-binding-fixture".into(),
        sequence: 0,
        designation: Default::default(),
        files: vec![],
        unsupported: vec![],
        quiesced: vec![],
        mount_captures: Vec::new(),
        uncontrolled: vec![],
        obligations: json!({"bindings": ["live-repo", "still-missing"]}),
        dispositions: vec![],
        uncertainty: vec![],
    };
    let package =
        crate::harness::Package::new(manifest, [(root_id, history)].into(), Default::default());
    let (tree, _app) = owned(
        var,
        "",
        vec![("ROLE reviewer", scripted(vec![text_reply("continued")]))],
        |b| b.resume(package, crate::harness::Reconciliation::default()),
    )
    .await;
    assert!(
        tree.session
            .resumed()
            .unwrap()
            .lost
            .iter()
            .any(|name| name.contains("live-repo"))
    );
    // The same registry update Session::inject publishes after admitting a live binding.
    tree.session
        .children()
        .inject(crate::harness::bindings::Brief {
            name: "live-repo".into(),
            description: "fresh owner object".into(),
            type_name: "application.Repository".into(),
            serialize: false,
        });
    let root = within(tree.session.construct(reviewer())).await.unwrap();
    within(root.ready()).await.unwrap();
    let resumed = tree.session.resumed().unwrap();
    assert!(!resumed.lost.iter().any(|name| name.contains("live-repo")));
    assert!(
        resumed
            .lost
            .iter()
            .any(|name| name.contains("still-missing"))
    );
    let (_, _, requests) = tree.end().await;
    let calls = of_agent(&requests, "ROLE reviewer");
    let opening = opening(calls[0]);
    assert!(
        !opening
            .lines()
            .any(|line| line.starts_with("Lost name:") && line.contains("live-repo")),
        "{opening}"
    );
    assert!(opening.contains("still-missing"), "{opening}");
}

#[tokio::test]
async fn resumed_late_root_announces_fresh_inbox_even_when_first_reply_is_only_text() {
    use super::external_tests::{Backend, inbox};
    use crate::harness::Inbound;
    let backend = Arc::new(Backend::default());
    let (mut tree, _app) = owned(
        "OUTRIG_TEST_RESUME_ROOT_FRESH_INBOX",
        "",
        vec![(
            "ROLE reviewer",
            scripted(vec![text_reply("resumed"), text_reply("new message")]),
        )],
        |b| b.channel(inbox(), backend),
    )
    .await;
    let outcome = crate::harness::ResumeOutcome {
        identity: "fresh-inbox-fixture".into(),
        checkpoint: None,
        restored: vec![],
        omitted: vec![],
        kept: vec![],
        lost: vec![],
        changed: vec![],
        alias_fallback: None,
        notice: "[outrig] new interpreter; fresh-inbox reset".into(),
        notice_omitted: 0,
    };
    within(tree.session.install_resume(
        outcome,
        Default::default(),
        json!({}),
        None,
        &mut Default::default(),
    ))
    .await
    .unwrap();
    let channel = tree.session.channel("inbox").unwrap();
    within(channel.deliver(Inbound::message(
        "fresh-1",
        "owner",
        json!("first fresh message"),
    )))
    .await
    .unwrap();
    let root = within(tree.session.construct(reviewer().arg(
        "facilities",
        Argument::Facilities([("inbox".into(), Facility::channel("inbox"))].into()),
    )))
    .await
    .unwrap();
    within(root.ready()).await.unwrap();
    // A text-only first reply has not consumed the message. A new arrival opens another round.
    within(channel.deliver(Inbound::message(
        "fresh-2",
        "owner",
        json!("second fresh message"),
    )))
    .await
    .unwrap();
    tree.seen("model.round.completed", 2).await;
    let (_, events, requests) = tree.end().await;
    let calls = of_agent(&requests, "ROLE reviewer");
    assert_eq!(calls.len(), 2);
    assert!(opening(calls[0]).contains("fresh-inbox reset"));
    assert!(
        opening(calls[0]).contains("1 message is waiting on runtime.channels[\"inbox\"]"),
        "{}",
        opening(calls[0])
    );
    assert!(
        opening(calls[1]).contains("2 messages are waiting on runtime.channels[\"inbox\"]"),
        "{}",
        opening(calls[1])
    );
    assert!(!opening(calls[1]).contains("fresh-inbox reset"));
    assert!(kind(&events, "channel.consumed", None).is_empty());
}

/// An owner request whose root is at rest has a sleep disposition, not a close error.
/// Its old progress baseline is absent from the fresh root after resume.
#[tokio::test]
async fn a_root_request_is_suspended_before_sleep_close_and_not_warned_after_resume() {
    use super::mock_http::Style;
    use crate::harness::event::{Payload, SessionState};
    use crate::harness::{
        AgentState, CutStatus, Reconciliation, SaveOptions, SleepPreparation, Storage,
    };

    let storage = Arc::new(crate::harness::cut::MemoryStorage::default());
    let (tree, _app) = owned(
        "OUTRIG_TEST_ROOT_SLEEP_SUSPENSION",
        "",
        vec![(
            "ROLE reviewer",
            ready_then(scripted(vec![
                submit(
                    "take-for-sleep",
                    "d = await runtime.channels['review'].receive()",
                ),
                Style::Messages.empty("refusal"),
                Style::Messages.empty("refusal"),
            ])),
        )],
        |builder| builder.storage(storage.clone()),
    )
    .await;
    let root = within(tree.session.construct(reviewer())).await.unwrap();
    within(root.ready()).await.unwrap();
    let seq = root.status().seq;
    let request = root.request("review", json!("old.py")).unwrap();
    let stopped = within(root.next_stop(seq)).await;
    assert!(
        matches!(stopped.state, AgentState::Refused { .. }),
        "{stopped:?}"
    );
    let request_id = request.id().expect("the request was taken");
    let agent = agent_of(&root);
    let options = SaveOptions {
        preparation: None,
        ..Default::default()
    };

    // Save records the local handle's limitation, but does not settle it.
    let saved = within(tree.session.save(options.clone())).await;
    assert_eq!(saved.status, CutStatus::Staged, "{saved:?}");
    let saved_package = storage
        .read(saved.identity.as_deref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(
        saved_package
            .manifest()
            .dispositions
            .iter()
            .any(|record| record["kind"] == "request"
                && record["id"] == request_id.get()
                && record["disposition"] == "resident"
                && record["reattach"] == false)
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), request.outcome())
            .await
            .is_err()
    );

    let checkpoint = match within(tree.session.prepare_sleep(options)).await {
        SleepPreparation::Committed { checkpoint, .. } => checkpoint,
        SleepPreparation::NotStaged { cut } | SleepPreparation::Paused { cut, .. } => {
            panic!("sleep must commit: {cut:?}")
        }
    };
    assert!(matches!(
        within(request.outcome()).await,
        Err(RootError::Suspended(_))
    ));
    let package = storage
        .read(&format!("{}-{}", checkpoint.session, checkpoint.sequence))
        .await
        .unwrap()
        .unwrap();
    assert!(package.histories().contains_key(&agent));
    assert!(
        package
            .manifest()
            .dispositions
            .iter()
            .any(|record| record["kind"] == "request"
                && record["id"] == request_id.get()
                && record["disposition"] == "suspended")
    );
    let (report, events, _) = tree.end().await;
    let ended: Vec<_> = report
        .requests
        .iter()
        .filter(|record| record.request == request_id)
        .collect();
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].outcome, RequestEnd::Suspended);
    let settlements: Vec<_> = events
        .iter()
        .filter(|event| {
            matches!(event.payload,
        Payload::AgentRequestEnded { request, .. } if request == request_id)
        })
        .collect();
    assert_eq!(settlements.len(), 1, "close never overwrites suspension");
    assert!(matches!(
        settlements[0].payload,
        Payload::AgentRequestEnded {
            outcome: RequestEnd::Suspended,
            ..
        }
    ));
    let closing = events
        .iter()
        .find(|event| {
            matches!(
                event.payload,
                Payload::SessionState {
                    state: SessionState::Closing
                }
            )
        })
        .unwrap();
    assert!(settlements[0].id < closing.id);

    let (resumed, _app) = owned(
        "OUTRIG_TEST_ROOT_SLEEP_SUSPENSION_RESUME",
        "",
        vec![(
            "ROLE reviewer",
            scripted(vec![
                text_reply("resumed without old work"),
                submit("fresh-review", REVIEWS),
                text_reply("reviewed fresh work"),
            ]),
        )],
        |builder| builder.resume(package, Reconciliation::default()),
    )
    .await;
    let root = within(resumed.session.construct(reviewer())).await.unwrap();
    within(root.ready()).await.unwrap();
    let fresh_seq = root.status().seq;
    let fresh = root.request("review", json!("new.py")).unwrap();
    let reply = within(fresh.outcome()).await.unwrap();
    assert_eq!(
        serde_json::from_str::<Reviewed>(&reply).unwrap().path,
        "new.py"
    );
    super::stop_tests::reached(&root, fresh_seq, |state| {
        matches!(state, AgentState::Idle { .. })
    })
    .await;
    let (_, events, requests) = resumed.end().await;
    assert_eq!(
        kind(&events, "agent.request.sent", None).len(),
        1,
        "only the fresh request exists"
    );
    assert!(kind(&events, "agent.request.cancelled", None).is_empty());
    assert_eq!(
        of_agent(&requests, "ROLE reviewer").len(),
        3,
        "no old warning round opens"
    );
}

/// Kernel termination and runner/drop completion are separate barriers: the
/// retained History must not escape between them, even after residency ends.
#[tokio::test]
async fn released_root_export_waits_for_the_runner_to_commit_its_final_history() {
    let model = Arc::new(Hold::default());
    let (tree, _app) = owned(
        "OUTRIG_TEST_RELEASE_EXPORT_COMMIT",
        "",
        vec![(
            "ROLE reviewer",
            ready_then({
                let first = scripted(vec![submit(
                    "before-release",
                    &py("print('pending final history')"),
                )]);
                let pending = held(vec![text_reply("too late")], Arc::clone(&model));
                Arc::new(move |request: &RecordedRequest| {
                    if super::children_tests::after_result(request) {
                        pending(request)
                    } else {
                        first(request)
                    }
                })
            }),
        )],
        |builder| builder,
    )
    .await;
    let root = within(tree.session.construct(reviewer())).await.unwrap();
    within(root.ready()).await.unwrap();
    let _request = root.request("review", json!("file")).unwrap();
    within(model.arrived.notified()).await;

    // The provider keeps the round pending; the second barrier prevents the
    // release deadline from aborting it until all Busy assertions are made.
    let finish = Arc::new(tokio::sync::Notify::new());
    super::children::RELEASE_HOLD.with(|slot| *slot.borrow_mut() = Some(Arc::clone(&finish)));
    let releasing = root.clone();
    let release = tokio::spawn(async move { releasing.release().await });
    tree.seen("agent.stopped", 1).await;
    let agent = agent_of(&root);
    assert!(
        !tree
            .session
            .roster()
            .agents
            .iter()
            .any(|row| row.id == agent),
        "kernel is gone"
    );
    match tree.session.export_history(&agent) {
        Err(SessionError::Busy(why)) => assert!(why.contains("is in round 2"), "{why}"),
        other => panic!("runner still owns uncommitted history: {other:?}"),
    }
    assert!(matches!(
        tree.session.children().exportable_at_cut(&agent, true),
        Err(super::children::NotExportable::Busy(_))
    ));
    finish.notify_one();
    within(release).await.unwrap();
    let history = tree
        .session
        .export_history(&agent)
        .expect("runner finished");
    assert_eq!(
        history.turns.len(),
        2,
        "the interrupted round committed its tool turn"
    );
    assert!(
        serde_json::to_string(&history)
            .unwrap()
            .contains("pending final history")
    );
    assert!(
        tree.session
            .children()
            .exportable_at_cut(&agent, true)
            .is_ok(),
        "sleep exports after end_released has joined the runner"
    );
    model.go.notify_one();
    tree.end().await;
}
