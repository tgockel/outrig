//! A session's bindings, end to end on the host: declared in config files or given through
//! `bind`, approved, installed from local wheels, started before the interpreter, described to
//! it, and stopped with the session. The e2e module at the end runs them beside a container.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};

use super::event::{
    Event, HostedOutcome, HostedReason, Operation, Payload, Received, Subscription,
};
use super::{
    Approval, ApprovalRequest, DEFAULT_DRAIN, HostedCall, Session, SessionBuilder, SessionError,
    ShutdownReport, Stopped, Verdict,
};
use crate::agent::mock_http::MODEL;
use crate::config::{Binding, Config, ConfigValidationError, FactoryValue};
use crate::error::OutrigError;
use crate::python::host::Outcome;
use crate::python::testing::{Flag, group_gone, pip_env, wait_group_gone, wheel_links, within};

/// The native policy can run a compatible interpreter, without exporting even pure sets.
#[tokio::test]
async fn operator_python_keeps_requirement_directories_host_only() {
    let bed = Bed::new();
    bed.write(FIXTURE, "");
    let mut cfg = bed.load();
    cfg.host
        .set_python(crate::python::payload::host_python().await.unwrap());
    let session = start(bed.builder(cfg)).await;
    assert!(session.bindings().package_dirs().is_empty());
    assert!(
        session.bindings().briefs()[0]
            .description
            .contains("GenericException")
    );
    let out = output(
        &session,
        r#"
from rpyc.core.vinegar import GenericException
import importlib.util
assert importlib.util.find_spec("outrig_fixture") is None
try:
    fx.raise_fixture()
except GenericException as error:
    print(error.args, error.status)
"#,
    )
    .await;
    assert_eq!(out, "('fixture failed',) 3\n");
    stop(session).await;
}

/// Opt-in acceptance with a real dynamic CPython 3.12 or 3.13 venv and PyPI access.
/// Run with OUTRIG_TEST_HOST_PYTHON=/absolute/venv/bin/python cargo test -p outrig
/// pygithub_runs_on_operator_python -- --ignored
#[tokio::test]
#[ignore = "requires OUTRIG_TEST_HOST_PYTHON and PyPI access"]
async fn pygithub_runs_on_operator_python() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for (status, body) in [
            ("200 OK", r#"{"id":1,"full_name":"owner/repo"}"#),
            (
                "404 Not Found",
                r#"{"message":"fixture missing repository"}"#,
            ),
        ] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let mut part = [0; 1024];
                let n = stream.read(&mut part).await.unwrap();
                assert!(n > 0 && request.len() + n <= 8192, "a bounded HTTP request");
                request.extend_from_slice(&part[..n]);
            }
            stream.write_all(format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
            ).as_bytes()).await.unwrap();
        }
    });
    let bed = Bed::new();
    bed.write(
        &format!(
            r#"
[bindings.github]
description = "GitHub client"
requires = ["PyGithub==2.10.0"]
factory = "github:Github"
kwargs = {{ base_url = {base_url:?} }}
"#
        ),
        "",
    );
    let mut cfg = bed.load();
    cfg.host.set_python(
        std::env::var_os("OUTRIG_TEST_HOST_PYTHON").expect("a CPython 3.12 or 3.13 venv"),
    );
    // The API fixture is local even when the operator uses an HTTP proxy for PyPI.
    let env = std::env::vars_os()
        .filter(|(key, _)| key != "NO_PROXY" && key != "no_proxy" && key != VAR)
        .chain([
            ("NO_PROXY".into(), "127.0.0.1,localhost".into()),
            ("no_proxy".into(), "127.0.0.1,localhost".into()),
        ]);
    let builder = SessionBuilder::new(cfg, Some("coding"), None)
        .secrets(|var: &str| (var == VAR).then(|| "sk-test".to_string()))
        .repo_root(&bed.repo)
        .bindings_env(env)
        .binding_places(&bed.packages, Vec::new(), &bed.approvals);
    let session = start(builder).await;
    assert!(session.bindings().package_dirs().is_empty());
    // Local HTTP success and failure exercise PyGithub without a token or GitHub calls.
    let out = output(
        &session,
        r#"
from rpyc.core.vinegar import GenericException
import importlib.util
assert importlib.util.find_spec("github") is None
print(github.get_repo("owner/repo", lazy=False).full_name)
try:
    github.get_repo("owner/missing", lazy=False)
except GenericException as error:
    print("library error caught", error.status)
"#,
    )
    .await;
    assert_eq!(out, "owner/repo\nlibrary error caught 404\n");
    within(server).await.unwrap();
    stop(session).await;
}

/// A real unsupported interpreter must fail before pip or a factory runs.
#[tokio::test]
#[ignore = "requires OUTRIG_TEST_UNSUPPORTED_HOST_PYTHON outside the supported range"]
async fn unsupported_operator_python_fails_before_installing_or_starting_bindings() {
    let python =
        std::env::var_os("OUTRIG_TEST_UNSUPPORTED_HOST_PYTHON").expect("an unsupported Python");
    let version = std::process::Command::new(&python)
        .args([
            "-I",
            "-c",
            "import sys; print('.'.join(str(n) for n in sys.version_info[:3]))",
        ])
        .output()
        .unwrap();
    assert!(version.status.success());
    let version = String::from_utf8(version.stdout).unwrap();
    let bed = Bed::new();
    bed.write(&bed.recorder("never", 1, "must not start"), "");
    let mut cfg = bed.load();
    cfg.host.set_python(python);
    let error = failed(bed.builder(cfg).start_on_host().await);
    assert!(
        error.contains(version.trim()) && error.contains("requires CPython >=3.12,<3.14"),
        "{error}"
    );
    assert!(!bed.record("never").exists());
    assert_eq!(std::fs::read_dir(&bed.packages).unwrap().count(), 0);
}

/// Run with an isolated PATH without mutating the parallel test runner's environment.
#[test]
fn host_python_names_and_relative_paths_use_the_launch_directory() {
    let bin = tempfile::tempdir().unwrap();
    let python = crate::python::testing::python();
    let selected = bin.path().join("python3");
    std::os::unix::fs::symlink(python, &selected).unwrap();
    let venv_bin = bin.path().join(".venv/bin");
    std::fs::create_dir_all(&venv_bin).unwrap();
    std::os::unix::fs::symlink(python, venv_bin.join("python")).unwrap();
    let path = std::env::join_paths(std::iter::once(PathBuf::from(".")).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "harness::bindings_tests::path_python_helper",
            "--ignored",
            "--nocapture",
        ])
        .current_dir(bin.path())
        .env("PATH", path)
        .env("OUTRIG_TEST_PATH_PYTHON", &selected)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
#[ignore = "isolated-PATH helper, invoked by host_python_names_and_relative_paths_use_the_launch_directory"]
async fn path_python_helper() {
    let selected = std::env::var_os("OUTRIG_TEST_PATH_PYTHON").expect("the isolated-PATH parent");
    let bed = Bed::new();
    let script = bed.repo.join("which.py");
    let out = bed.repo.join("which.out");
    std::fs::write(&script, "import sys; print(sys.executable)").unwrap();
    let stdout = std::fs::File::create(&out).unwrap();
    let mut program = crate::harness::HostProgram::new(Config::default(), &script)
        .python("python3")
        .testing(crate::owner::tests::Testing {
            adjust: Some(Box::new(move |cmd| {
                cmd.stdout(stdout);
            })),
            ..Default::default()
        })
        .start()
        .await
        .unwrap();
    assert_eq!(within(program.wait()).await.unwrap().code(), 0);
    assert_eq!(
        std::fs::read_to_string(out).unwrap().trim(),
        selected.to_str().unwrap()
    );

    bed.write(&format!("{FIXTURE}\n[host]\npython = 'python3'\n"), "");
    let cfg = bed.load();
    assert_eq!(cfg.host.python(), Some(Path::new("python3")));
    let launch = std::env::current_dir().unwrap();
    assert_ne!(launch, bed.repo);
    for relative in [false, true] {
        let mut cfg = cfg.clone();
        let expected = if relative {
            // A Rust caller sets this after loading configuration. The session directory has
            // no .venv: only the invocation directory's interpreter is a valid choice.
            cfg.host.set_python(".venv/bin/python");
            launch.join(".venv/bin/python")
        } else {
            launch.join("python3")
        };
        let chosen = crate::python::host_python::select(cfg.host.python(), &bed.repo)
            .await
            .unwrap();
        assert_eq!(chosen.path, expected);
        // A different daemon PATH must not change the interpreter chosen for probe/pip.
        let session = start(bed.builder(cfg).bindings_env([("PATH", "/missing")])).await;
        let value = output(
            &session,
            r#"
from rpyc.core.vinegar import GenericException
try:
    fx.raise_fixture()
except GenericException as error:
    print(error.status)
"#,
        )
        .await;
        assert_eq!(value, "3\n");
        stop(session).await;
    }
}

const VAR: &str = "OUTRIG_TEST_BINDINGS_KEY";

/// A repository and a global config beside it, with a provider, a model and a `coding` agent,
/// and the directories a session's packages and approvals go in.
struct Bed {
    _root: tempfile::TempDir,
    repo: PathBuf,
    global: PathBuf,
    packages: PathBuf,
    approvals: PathBuf,
    records: PathBuf,
}

impl Bed {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let path = |name: &str| {
            let dir = root.path().join(name);
            std::fs::create_dir_all(&dir).expect("a directory");
            dir
        };
        let (repo, home, packages, approvals, records) = (
            path("repo"),
            path("home"),
            path("packages"),
            path("approvals"),
            path("records"),
        );
        std::fs::create_dir_all(repo.join(".agents/outrig")).expect("the repo config's directory");
        Self {
            global: home.join("config.toml"),
            _root: root,
            repo,
            packages,
            approvals,
            records,
        }
    }

    /// Write the global config, holding `global`'s bindings, and the repository's, holding
    /// `repo`'s.
    fn write(&self, global: &str, repo: &str) {
        std::fs::write(
            &self.global,
            format!(
                r#"
default-model = "sonnet"

[providers.claude]
style    = "messages"
base-url = "http://127.0.0.1:9"
api-key  = "${{{VAR}}}"

[models.sonnet]
provider   = "claude"
identifier = "{MODEL}"

[agents.coding]

{global}
"#
            ),
        )
        .expect("write the global config");
        std::fs::write(self.repo.join(".agents/outrig/config.toml"), repo)
            .expect("write the repo config");
    }

    fn load(&self) -> Config {
        Config::load(&self.repo, Some(&self.global)).unwrap_or_else(|e| panic!("{e}"))
    }

    /// Where the recorder named `name` writes.
    fn record(&self, name: &str) -> PathBuf {
        self.records.join(format!("{name}.json"))
    }

    /// What the recorder named `name` wrote.
    fn recorded(&self, name: &str) -> Value {
        let text = std::fs::read_to_string(self.record(name))
            .unwrap_or_else(|e| panic!("the binding {name} recorded nothing: {e}"));
        serde_json::from_str(&text).expect("a record")
    }

    /// A session over `cfg` in this repository, with its packages and approvals here.
    fn builder(&self, cfg: Config) -> SessionBuilder {
        SessionBuilder::new(cfg, Some("coding"), None)
            .secrets(|var: &str| (var == VAR).then(|| "sk-test".to_string()))
            .repo_root(&self.repo)
            .binding_places(&self.packages, pip_env(wheels()), &self.approvals)
    }

    /// `[bindings.<name>]`, a recorder of `verfix` `version` called with `{ path = "." }` and
    /// writing here, described as `description`.
    fn recorder(&self, name: &str, version: u8, description: &str) -> String {
        format!(
            r#"
[bindings.{name}]
description = "{description}"
requires    = ["recorder", "verfix=={version}.0"]
factory     = "recorder:make"
args        = [{{ path = "." }}]
kwargs      = {{ out = {out:?} }}
"#,
            out = self.record(name).to_str().expect("a UTF-8 path"),
        )
    }

    /// A recorder like [`Bed::recorder`]'s, for `bind`.
    fn bound(&self, name: &str, version: u8) -> Binding {
        let mut binding = Binding::new("recorder:make", format!("{name}, given through bind"));
        binding.requires = vec!["recorder".into(), format!("verfix=={version}.0")];
        binding.args = vec![FactoryValue::path(".")];
        binding.kwargs.insert(
            "out".into(),
            FactoryValue::String(self.record(name).to_str().expect("UTF-8").into()),
        );
        binding
    }
}

/// The test wheels' directory, built off the test's runtime: building them unpacks the payload
/// on a runtime of its own, which cannot start inside another.
pub(super) fn wheels() -> &'static Path {
    std::thread::scope(|scope| scope.spawn(wheel_links).join().expect("the wheels build"))
}

/// An approver that answers `answer` and counts the requests it is shown.
fn counting(answer: Approval) -> (impl Fn(&ApprovalRequest) -> Approval, Arc<AtomicUsize>) {
    let asked = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&asked);
    let approver = move |_: &ApprovalRequest| {
        counter.fetch_add(1, Ordering::SeqCst);
        answer
    };
    (approver, asked)
}

pub(super) async fn start(builder: SessionBuilder) -> Session {
    within(builder.start_on_host())
        .await
        .unwrap_or_else(|e| panic!("the session did not start: {e}"))
}

pub(super) async fn stop(session: Session) -> ShutdownReport {
    within(session.shutdown(DEFAULT_DRAIN)).await
}

/// What `source` printed, run in `session`'s primary kernel.
pub(super) async fn output(session: &Session, source: &str) -> String {
    let mut execution = session
        .interpreter()
        .submit(source)
        .unwrap_or_else(|e| panic!("{e}"));
    match within(execution.outcome()).await {
        Outcome::Ok(report) => report.output,
        other => panic!("{source:?} did not run: {other:?}"),
    }
}

/// The bindings' names, as `runtime.bindings` lists them.
async fn listed(session: &Session) -> String {
    output(session, "print(list(runtime.bindings))").await
}

/// Each `binding.refused` the subscription holds, as (binding, reason).
fn refusals(events: &mut Subscription) -> Vec<(String, String)> {
    let mut refused = Vec::new();
    while let Ok(received) = events.try_recv() {
        if let Received::Event(event) = received
            && let Payload::BindingRefused {
                binding, reason, ..
            } = &event.payload
        {
            refused.push((binding.clone(), reason.clone()));
        }
    }
    refused
}

/// The process `pid` a recorder wrote down, which leads its binding's group.
fn pid_of(pid: &Value) -> Pid {
    Pid::from_raw(pid.as_i64().expect("a pid") as i32)
}

/// `[bindings.fx]`: the hosted-call fixture, installed from the test wheels.
const FIXTURE: &str = r#"
[bindings.fx]
description = "the fixture"
requires    = ["outrig_fixture"]
factory     = "outrig_fixture:make"
"#;

/// A session holding [`FIXTURE`], its events subscribed to, and the bindings process's pid.
async fn with_fixture(bed: &Bed) -> (Session, Subscription, Pid) {
    bed.write(FIXTURE, "");
    let mut builder = bed.builder(bed.load());
    let events = builder.subscribe_as(crate::harness::event::Audience::Operator);
    let session = start(builder).await;
    let pid = session.bindings().pid().expect("the bindings process");
    (session, events, pid)
}

/// Wait, without holding the runtime, until `flag` is raised.
async fn raised(flag: &Flag) {
    within(async {
        while !flag.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

/// The events the subscription holds.
pub(super) fn taken(events: &mut Subscription) -> Vec<Arc<Event>> {
    let mut held = Vec::new();
    while let Ok(received) = events.try_recv() {
        if let Received::Event(event) = received {
            held.push(event);
        }
    }
    held
}

/// The hosted calls -- `call` requests -- the report holds, with their outcomes and reasons.
fn calls_of(report: &ShutdownReport, events: &[Arc<Event>]) -> Vec<HostedCall> {
    let calls: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.payload {
            Payload::HostedReceived {
                request,
                operation: super::event::Operation::Call,
                ..
            } => Some(*request),
            _ => None,
        })
        .collect();
    report
        .hosted
        .iter()
        .filter(|call| calls.contains(&call.request))
        .cloned()
        .collect()
}

/// The text of a session that failed to start.
fn failed(result: Result<Session, SessionError>) -> String {
    match result {
        Ok(_) => panic!("the session started"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn a_name_the_interpreter_holds_is_refused_by_validation() {
    for (name, taken) in [
        ("runtime", true),
        ("asyncio", true),
        ("outrig", true),
        ("__builtins__", true),
        ("class", false),
        ("2x", false),
        ("re-po", false),
    ] {
        let toml = format!("[bindings.{name:?}]\ndescription = \"d\"\nfactory = \"m:f\"\n");
        let err = Config::load_from_str(&toml)
            .expect("parses")
            .validate(None)
            .expect_err(name);
        let OutrigError::ConfigValidation(err) = err else {
            panic!("{err}");
        };
        match err {
            ConfigValidationError::BindingNameTaken { .. } if taken => {}
            ConfigValidationError::BindingName { .. } if !taken => {}
            other => panic!("{name}: {other}"),
        }
        assert!(err_text(&toml).contains(name), "{}", err_text(&toml));
    }
}

fn err_text(toml: &str) -> String {
    Config::load_from_str(toml)
        .expect("parses")
        .validate(None)
        .expect_err("refused")
        .to_string()
}

#[tokio::test]
async fn a_name_bind_cannot_use_fails_the_start() {
    let bed = Bed::new();
    bed.write(&bed.recorder("repo", 1, "global"), "");
    let cfg = bed.load();
    for name in ["runtime", "asyncio", "outrig"] {
        let text = failed(
            bed.builder(cfg.clone())
                .bind(name, bed.bound(name, 1))
                .start_on_host()
                .await,
        );
        assert!(text.contains(&format!("{name:?}")), "{text}");
    }
    let builder = bed.builder(cfg.clone()).bind("repo", bed.bound("repo", 2));
    let text = builder.check().expect_err("a repeated name").to_string();
    assert!(
        text.contains("`repo` given through `bind` is declared in"),
        "{text}"
    );
    let text = failed(builder.start_on_host().await);
    assert!(text.contains("`repo` given through `bind`"), "{text}");
    assert!(!bed.record("repo").exists(), "nothing started");
}

#[tokio::test]
async fn a_repo_binding_replacing_a_global_one_is_no_collision_and_is_asked_about() {
    let bed = Bed::new();
    bed.write(
        &bed.recorder("repo", 1, "the global one"),
        &bed.recorder("repo", 2, "the repository's own"),
    );
    let (approver, asked) = counting(Approval::Refuse);
    let seen = Arc::new(std::sync::Mutex::new(String::new()));
    let shown = Arc::clone(&seen);
    let mut builder = bed
        .builder(bed.load())
        .approver(move |request: &ApprovalRequest| {
            *shown.lock().unwrap() = request.declaration.clone();
            approver(request)
        });
    let mut events = builder.subscribe();
    let session = start(builder).await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert!(
        seen.lock().unwrap().contains("the repository's own"),
        "{}",
        seen.lock().unwrap()
    );
    assert_eq!(listed(&session).await, "[]\n");
    assert!(
        !bed.record("repo").exists(),
        "no binding named repo started"
    );
    let refused = refusals(&mut events);
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0].0, "repo");
    stop(session).await;
}

#[tokio::test]
async fn an_unapproved_repo_binding_does_not_start_and_says_why() {
    let bed = Bed::new();
    bed.write("", &bed.recorder("rec", 1, "the repository's"));
    for (answer, why) in [
        (
            Some(Approval::Refuse),
            "the operator did not approve its declaration",
        ),
        (
            Some(Approval::CannotAsk),
            "nobody could be asked to approve its declaration",
        ),
        (None, "the session has no approver"),
    ] {
        let mut builder = bed.builder(bed.load());
        if let Some(answer) = answer {
            builder = builder.approver(move |_: &ApprovalRequest| answer);
        }
        let mut events = builder.subscribe();
        let session = start(builder).await;
        assert_eq!(listed(&session).await, "[]\n");
        let refused = refusals(&mut events);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert_eq!(refused[0].0, "rec");
        assert!(refused[0].1.contains(why), "{}", refused[0].1);
        assert!(
            refused[0]
                .1
                .contains("move [bindings.rec] to the global config"),
            "{}",
            refused[0].1
        );
        assert!(!bed.record("rec").exists());
        stop(session).await;
    }
}

#[tokio::test]
async fn an_approval_is_remembered_and_an_edit_asks_again() {
    let bed = Bed::new();
    bed.write("", &bed.recorder("rec", 1, "first"));
    let (approver, asked) = counting(Approval::Approve);
    let approver = Arc::new(approver);
    let approve = || {
        let approver = Arc::clone(&approver);
        move |request: &ApprovalRequest| approver(request)
    };

    let session = start(bed.builder(bed.load()).approver(approve())).await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(listed(&session).await, "['rec']\n");
    stop(session).await;

    let session = start(bed.builder(bed.load()).approver(approve())).await;
    assert_eq!(
        asked.load(Ordering::SeqCst),
        1,
        "approved, so not asked again"
    );
    assert_eq!(listed(&session).await, "['rec']\n");
    stop(session).await;

    // Remembered, so a session with nobody to ask -- a host program's -- starts it too.
    let session = start(bed.builder(bed.load())).await;
    assert_eq!(listed(&session).await, "['rec']\n");
    stop(session).await;

    bed.write("", &bed.recorder("rec", 1, "edited"));
    let session = start(bed.builder(bed.load()).approver(approve())).await;
    assert_eq!(asked.load(Ordering::SeqCst), 2, "an edit asks again");
    stop(session).await;

    // The same declaration in the global config asks nothing, and starts.
    bed.write(&bed.recorder("rec", 1, "the operator's"), "");
    let (never, asked) = counting(Approval::Refuse);
    let session = start(bed.builder(bed.load()).approver(never)).await;
    assert_eq!(asked.load(Ordering::SeqCst), 0);
    assert_eq!(listed(&session).await, "['rec']\n");
    stop(session).await;
}

#[tokio::test]
async fn a_relative_path_reaches_the_factory_as_the_repository_root() {
    let bed = Bed::new();
    bed.write(
        &bed.recorder("operator", 1, "global"),
        &bed.recorder("repo", 1, "repo"),
    );
    let session = start(
        bed.builder(bed.load())
            .approver(|_: &ApprovalRequest| Approval::Approve)
            .bind("given", bed.bound("given", 1)),
    )
    .await;
    let root = bed.repo.to_str().expect("UTF-8");
    for name in ["operator", "repo", "given"] {
        let record = bed.recorded(name);
        assert_eq!(record["args"], serde_json::json!([root]), "{name}");
        // A binding starts in the workspace's host directory, here the repository.
        assert_eq!(
            Path::new(record["cwd"].as_str().expect("a cwd")),
            bed.repo.canonicalize().expect("the repo"),
            "{name}"
        );
    }
    stop(session).await;
}

#[tokio::test]
async fn a_relative_repository_root_is_made_absolute_before_anything_keys_on_it() {
    let bed = Bed::new();
    bed.write("", &bed.recorder("repo", 1, "repo"));
    // The bed's repository, named relative to the test's directory.
    let cwd = std::env::current_dir().expect("the current directory");
    let relative: PathBuf = cwd
        .components()
        .skip(1)
        .map(|_| Path::new(".."))
        .collect::<PathBuf>()
        .join(bed.repo.strip_prefix("/").expect("an absolute repo"));
    let absolute = cwd.join(&relative);
    let shown = Arc::new(std::sync::Mutex::new(Vec::new()));
    let approver = {
        let shown = Arc::clone(&shown);
        move |request: &ApprovalRequest| {
            shown
                .lock()
                .expect("unpoisoned")
                .push(request.repo_root.clone());
            Approval::Approve
        }
    };
    let session = start(
        bed.builder(bed.load())
            .repo_root(&relative)
            .approver(approver),
    )
    .await;
    assert_eq!(
        *shown.lock().expect("unpoisoned"),
        std::slice::from_ref(&absolute)
    );
    let record = bed.recorded("repo");
    assert_eq!(
        record["args"],
        serde_json::json!([absolute.to_str().expect("UTF-8")])
    );
    stop(session).await;
}

#[tokio::test]
async fn a_binding_inherits_no_variable_the_config_names() {
    let secret = "OUTRIG_TEST_BINDING_SECRET";
    let bed = Bed::new();
    bed.write(&bed.recorder("rec", 1, "d"), "");
    // The config names the variable as a provider's key, as `${VAR}`.
    let text = std::fs::read_to_string(&bed.global)
        .expect("the global config")
        .replace(&format!("${{{VAR}}}"), &format!("${{{secret}}}"));
    std::fs::write(&bed.global, text).expect("rewrite it");
    let builder = |bed: &Bed| {
        SessionBuilder::new(bed.load(), Some("coding"), None)
            .secrets(move |var: &str| (var == secret).then(|| "sk-test".to_string()))
            .repo_root(&bed.repo)
            .binding_places(&bed.packages, pip_env(wheels()), &bed.approvals)
    };
    // SAFETY: edition 2024 marks `set_var` unsafe for its races with other threads reading the
    // environment; this variable is this test's alone, as the agent tests' keys are theirs.
    unsafe { std::env::set_var(secret, "sk-must-not-reach-a-binding") };
    let session = start(builder(&bed)).await;
    let env = &bed.recorded("rec")["env"];
    assert!(env.get(secret).is_none(), "{env}");
    assert!(env.get("PATH").is_some(), "the rest is inherited: {env}");
    stop(session).await;

    // An environment the owner gives is the whole of it, less what CPython sets for its own
    // locale.
    let session = start(builder(&bed).bindings_env([("ONLY", "this")])).await;
    unsafe { std::env::remove_var(secret) };
    let exact = &bed.recorded("rec")["env"];
    assert_eq!(exact["ONLY"], "this", "{exact}");
    assert!(
        exact.get("PATH").is_none() && exact.get(secret).is_none(),
        "{exact}"
    );
    stop(session).await;
}

#[tokio::test]
async fn a_factory_that_raises_fails_the_start_and_leaves_no_binding_running() {
    let bed = Bed::new();
    let failing = r#"
[bindings.zzz]
description = "fails"
requires    = ["recorder"]
factory     = "recorder:failing"
"#;
    bed.write(
        &format!("{}{failing}", bed.recorder("aaa", 1, "starts")),
        "",
    );
    let text = failed(bed.builder(bed.load()).start_on_host().await);
    assert!(text.contains("the binding `zzz` did not start"), "{text}");
    assert!(
        text.contains("ValueError: the recorder was told to fail"),
        "{text}"
    );
    wait_group_gone(pid_of(&bed.recorded("aaa")["pid"]), Duration::from_secs(10));
}

#[tokio::test]
async fn runtime_facilities_answers_without_asking_the_binding() {
    let bed = Bed::new();
    bed.write(&bed.recorder("rec", 1, "Records what it is given."), "");
    let session = start(bed.builder(bed.load())).await;
    let pid = session.bindings().pid().expect("the bindings run");
    kill(pid, Signal::SIGSTOP).expect("stop the binding");
    let said = output(
        &session,
        "assert runtime.facilities == runtime.bindings\n\
         b = runtime.facilities['rec']\n\
         print(list(runtime.facilities), b.name, b.description, b.type)",
    )
    .await;
    kill(pid, Signal::SIGCONT).expect("continue the binding");
    assert_eq!(
        said,
        "['rec'] rec Records what it is given. recorder.Recorded\n"
    );
    stop(session).await;
}

#[tokio::test]
async fn the_binding_order_decides_the_version_the_interpreter_imports() {
    let bed = Bed::new();
    bed.write(
        &bed.recorder("z", 1, "global"),
        &format!(
            "{}{}",
            bed.recorder("b", 3, "repo"),
            bed.recorder("a", 2, "repo")
        ),
    );
    let session = start(
        bed.builder(bed.load())
            .approver(|_: &ApprovalRequest| Approval::Approve)
            .bind("c", bed.bound("c", 4)),
    )
    .await;
    assert_eq!(listed(&session).await, "['z', 'a', 'b', 'c']\n");
    // One process holds every binding, and its `sys.path` has the same order: each imports the
    // global binding's version.
    for name in ["z", "a", "b", "c"] {
        assert_eq!(bed.recorded(name)["verfix"], "1.0", "{name}");
    }
    let packages = bed.packages.to_str().expect("UTF-8");
    let said = output(
        &session,
        &format!(
            "import sys, verfix\nprint(verfix.VERSION)\n\
             print(len([p for p in sys.path if p.startswith({packages:?})]))"
        ),
    )
    .await;
    assert_eq!(said, "1.0\n4\n", "the global binding's version comes first");
    stop(session).await;
}

#[tokio::test]
async fn a_binding_whose_process_died_is_stopped_with_its_group() {
    let bed = Bed::new();
    bed.write(
        &format!(
            r#"
[bindings.spawner]
description = "starts a sleep"
requires    = ["recorder"]
factory     = "recorder:spawning"
kwargs      = {{ out = {:?} }}
"#,
            bed.record("spawner").to_str().expect("UTF-8")
        ),
        "",
    );
    let mut builder = bed.builder(bed.load());
    let mut events = builder.subscribe();
    let session = start(builder).await;
    let record = bed.recorded("spawner");
    let (pid, child) = (pid_of(&record["pid"]), pid_of(&record["child"]));
    // The binding alone dies; what it started lives on in its group.
    kill(pid, Signal::SIGKILL).expect("kill the binding");
    assert!(!group_gone(pid), "the sleep is still in the group");
    // The stream records the exit, and how the process ended.
    let exited = within(async {
        loop {
            match events.recv().await {
                Some(Received::Event(event)) => {
                    if let Payload::BindingExited { cause, .. } = &event.payload {
                        return cause.clone();
                    }
                }
                Some(Received::Missed(_)) => {}
                None => panic!("the stream ended before the exit"),
            }
        }
    })
    .await;
    assert!(exited.contains("SIGKILL"), "{exited}");
    let report = stop(session).await;
    assert_eq!(report.stopped, Stopped::Proven, "{report:?}");
    let stop_of = report
        .bindings
        .as_ref()
        .expect("the bindings process stopped");
    assert_eq!(stop_of.names, ["spawner"]);
    assert!(stop_of.group_empty, "{report:?}");
    assert!(
        stop_of
            .exited
            .as_deref()
            .is_some_and(|cause| cause.contains("SIGKILL")),
        "{report:?}"
    );
    assert!(group_gone(pid), "nothing is left of the group");
    assert_eq!(kill(child, None), Err(Errno::ESRCH), "the sleep is gone");
}

/// Agent code in a session reaches its binding through the binding's name, and each request is
/// recorded in the session's stream.
#[tokio::test]
async fn agent_code_reaches_its_binding_by_name() {
    let bed = Bed::new();
    let (session, mut events, _) = with_fixture(&bed).await;
    assert_eq!(output(&session, "print(fx.public)").await, "public value\n");
    let report = stop(session).await;
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
    let kinds: Vec<&str> = taken(&mut events)
        .iter()
        .map(|event| event.kind())
        .filter(|kind| kind.starts_with("hosted."))
        .collect();
    assert_eq!(
        kinds,
        ["hosted.received", "hosted.dispatched", "hosted.ended"]
    );
}

/// An event naming a request: its kind, the agent it names, and how the request ended when it is
/// its end.
type Named = (&'static str, String, Option<HostedOutcome>);

/// Each `call` request `events` hold: the agent that made it, and each event naming its id, in
/// order.
fn calls_by_agent(events: &[Arc<Event>]) -> Vec<(String, Vec<Named>)> {
    events
        .iter()
        .filter_map(|event| match &event.payload {
            Payload::HostedReceived {
                request,
                agent,
                operation: Operation::Call,
                ..
            } => Some((*request, agent.clone())),
            _ => None,
        })
        .map(|(id, agent)| {
            let named = events.iter().filter_map(|event| match &event.payload {
                Payload::HostedReceived { request, agent, .. }
                | Payload::HostedDispatched { request, agent, .. }
                    if *request == id =>
                {
                    Some((event.kind(), agent.clone(), None))
                }
                Payload::HostedEnded {
                    request,
                    agent,
                    outcome,
                    ..
                } if *request == id => Some((event.kind(), agent.clone(), Some(*outcome))),
                _ => None,
            });
            (agent, named.collect())
        })
        .collect()
}

/// A session with no primary agent serves each kernel the host opens alike: a kernel reaches the
/// fixture through the production relay, every event of its call names that kernel and shares
/// the call's id, and a second kernel does the same beside it. The report then has the bindings'
/// group empty, and no execution.
#[tokio::test]
async fn kernels_a_session_with_no_primary_opens_reach_its_bindings() {
    let bed = Bed::new();
    bed.write(FIXTURE, "");
    let mut builder = bed.builder(bed.load()).no_primary();
    let mut events = builder.subscribe();
    let session = start(builder).await;
    let interpreter = session.interpreter();
    for agent in ["a", "b"] {
        within(interpreter.open(agent))
            .await
            .unwrap_or_else(|e| panic!("{agent}: {e}"));
    }
    for agent in ["a", "b"] {
        // The host drives no kernel's work but the primary's, so the test speaks for it.
        interpreter.send_line(json!({
            "t": "exec", "agent": agent, "id": 1, "src": "fx.thread_name()",
        }));
    }
    let mut seen = Vec::new();
    within(async {
        loop {
            seen.extend(taken(&mut events));
            let ended = calls_by_agent(&seen)
                .iter()
                .filter(|(_, named)| {
                    named
                        .last()
                        .is_some_and(|(kind, ..)| *kind == "hosted.ended")
                })
                .count();
            if ended == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let report = stop(session).await;
    seen.extend(taken(&mut events));

    let mut calls = calls_by_agent(&seen);
    calls.sort_by(|(left, _), (right, _)| left.cmp(right));
    let named = |agent: &str| {
        let agent = agent.to_string();
        vec![
            ("hosted.received", agent.clone(), None),
            ("hosted.dispatched", agent.clone(), None),
            ("hosted.ended", agent, Some(HostedOutcome::Returned)),
        ]
    };
    assert_eq!(
        calls,
        [("a".to_string(), named("a")), ("b".to_string(), named("b"))]
    );
    for event in &seen {
        // Kernels also attach their built-in owner question route before executing.
        if let Payload::ChannelAttached { channel, .. } = &event.payload {
            assert_eq!(channel, crate::harness::QUESTION_CHANNEL);
            assert!(matches!(
                event.subject.as_ref().map(|s| s.as_str()),
                Some("agent/a" | "agent/b")
            ));
            continue;
        }
        let agent = match &event.payload {
            Payload::HostedReceived { agent, .. }
            | Payload::HostedDispatched { agent, .. }
            | Payload::HostedEnded { agent, .. }
            | Payload::HostedCallback { agent, .. } => Some(agent),
            _ => None,
        };
        let subject = event.subject.as_ref().map(|subject| subject.as_str());
        assert_eq!(
            subject,
            agent.map(|agent| format!("agent/{agent}")).as_deref(),
            "{event:?}"
        );
    }
    assert_eq!(report.stopped, Stopped::Proven, "{report:?}");
    assert!(report.executions.is_empty(), "{report:?}");
    assert!(
        report
            .bindings
            .as_ref()
            .is_some_and(|stop| stop.group_empty),
        "{report:?}"
    );
}

/// Shutdown during a slow hosted call kills the bindings process once the drain's deadline has
/// passed: the call is `unknown`, its binding killed at shutdown, in the report and in its
/// outcome event, and nothing is left of the process's group.
#[tokio::test]
async fn shutdown_during_a_slow_call_kills_it_and_reports_it_unknown() {
    let bed = Bed::new();
    let (session, mut events, pid) = with_fixture(&bed).await;
    let started = Flag::new();
    let _slow = session
        .interpreter()
        .submit(&format!("fx.record(60, 'slow', started={})", started.py()))
        .unwrap_or_else(|e| panic!("{e}"));
    raised(&started).await;
    let assessment = within(session.assess(super::AssessOptions {
        deadline: Duration::from_millis(250),
        hook: false,
        consult: false,
    }))
    .await;
    assert!(
        assessment
            .hosted
            .iter()
            .any(|call| call.binding == "fx" && call.operation == Operation::Call && !call.live),
        "hosted call not visible: {:?}",
        assessment.hosted
    );
    assert!(
        assessment.slots.iter().any(|(agent, _)| agent == "primary"),
        "the hosted execution should hold its kernel: {:?}",
        assessment.slots
    );
    assert!(
        matches!(&assessment.bindings_group, super::Fact::Present(Some(members))
        if members.iter().any(|member| member.contains(&pid.as_raw().to_string()))),
        "bindings process absent from its group: {:?}",
        assessment.bindings_group
    );
    let report = within(session.shutdown(Duration::from_millis(300))).await;
    let events = taken(&mut events);
    let calls = calls_of(&report, &events);
    assert_eq!(calls.len(), 1, "{report:?}");
    assert_eq!(
        (calls[0].outcome, calls[0].reason),
        (HostedOutcome::Unknown, Some(HostedReason::Killed))
    );
    assert!(
        events.iter().any(|event| matches!(&event.payload,
            Payload::HostedEnded { request, outcome: HostedOutcome::Unknown,
                reason: Some(HostedReason::Killed), .. } if *request == calls[0].request)),
        "no outcome event"
    );
    assert_eq!(report.verdict(), Verdict::StoppedWithUnknown, "{report:?}");
    assert!(
        group_gone(pid),
        "something of the bindings process's group is left"
    );
}

/// The helper `fx.escape` forked, killed with the test.
struct Escaped(Pid);

impl Drop for Escaped {
    fn drop(&mut self) {
        let _ = kill(self.0, Signal::SIGKILL);
    }
}

/// A helper the binding's library forked into a session of its own holds the bindings process's
/// output open past the stop. The shutdown waits for the relay a bounded time and then takes the
/// process as gone: the call in flight is `unknown`, its binding killed, in the report and in its
/// outcome event, and nothing hosted is recorded after the report.
#[tokio::test]
async fn an_output_held_past_the_stop_leaves_the_call_unknown() {
    let bed = Bed::new();
    let (session, mut events, _) = with_fixture(&bed).await;
    let pidfile = bed.records.join("escaped");
    let _call = session
        .interpreter()
        .submit(&format!(
            "fx.escape({:?}, 60)",
            pidfile.to_str().expect("a UTF-8 path")
        ))
        .unwrap_or_else(|e| panic!("{e}"));
    let escaped = within(async {
        loop {
            if let Ok(pid) = std::fs::read_to_string(&pidfile) {
                return Escaped(Pid::from_raw(pid.parse().expect("a pid")));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let report = within(session.shutdown(Duration::from_millis(300))).await;
    assert!(
        kill(escaped.0, None).is_ok(),
        "the helper did not outlive the stop"
    );
    let events = taken(&mut events);
    let calls = calls_of(&report, &events);
    assert_eq!(calls.len(), 1, "{report:?}");
    assert_eq!(
        (calls[0].outcome, calls[0].reason),
        (HostedOutcome::Unknown, Some(HostedReason::Killed))
    );
    assert!(
        events.iter().any(|event| matches!(&event.payload,
            Payload::HostedEnded { request, outcome: HostedOutcome::Unknown,
                reason: Some(HostedReason::Killed), .. } if *request == calls[0].request)),
        "no outcome event"
    );
    assert_eq!(report.verdict(), Verdict::StoppedWithUnknown, "{report:?}");
    let reported = events
        .iter()
        .position(|event| matches!(event.payload, Payload::SessionReport { .. }))
        .expect("the report");
    assert!(
        !events[reported..]
            .iter()
            .any(|event| event.kind().starts_with("hosted.")),
        "a hosted event after the report"
    );
}

/// A call draining at the close calls back into the agent's code: the callback runs during the
/// drain, and the call ends `returned`.
#[tokio::test]
async fn a_draining_calls_callback_runs() {
    let bed = Bed::new();
    let (session, mut events, _) = with_fixture(&bed).await;
    let (started, called) = (Flag::new(), Flag::new());
    let _call = session
        .interpreter()
        .submit(&format!(
            "def back():\n    open({}, 'w').close()\n    return 'back'\n\
             print(fx.call_after(1, back, started={}))",
            called.py(),
            started.py()
        ))
        .unwrap_or_else(|e| panic!("{e}"));
    raised(&started).await;
    let report = stop(session).await;
    assert!(called.exists(), "the callback did not run");
    let events = taken(&mut events);
    let calls = calls_of(&report, &events);
    assert_eq!(calls.len(), 1, "{report:?}");
    assert_eq!(calls[0].outcome, HostedOutcome::Returned);
    assert!(
        events.iter().any(|event| matches!(&event.payload,
            Payload::HostedCallback { parent, .. } if *parent == calls[0].request)),
        "no callback event under the call"
    );
    assert_eq!(report.verdict(), Verdict::Clean, "{report:?}");
}

/// Callbacks that never return -- a function looping on the primary's thread, in a call made
/// there, and one looping on a worker, in a call made with `asyncio.to_thread` -- made by calls
/// draining at the close leave shutdown bounded. The interrupt the shutdown sends lands in the one
/// on the primary's thread, which answers its call with it, so that call ends `raised`; nothing
/// interrupts a worker, so the other call ends `unknown`, its binding killed. Nothing is left of
/// the bindings process's group.
#[tokio::test]
async fn a_callback_that_never_returns_leaves_shutdown_bounded() {
    let bed = Bed::new();
    let (session, mut events, pid) = with_fixture(&bed).await;
    let (a, b) = (Flag::new(), Flag::new());
    let _calls = session
        .interpreter()
        .submit(&format!(
            "import asyncio, os, time\n\
             def spin():\n\
             \x20   while True:\n\
             \x20       time.sleep(0.01)\n\
             worker = asyncio.create_task(asyncio.to_thread(\n\
             \x20   lambda: fx.call_after(0.2, spin, started={worker})))\n\
             while not os.path.exists({worker}):\n\
             \x20   await asyncio.sleep(0.01)\n\
             fx.call_after(0.2, spin, started={primary})",
            worker = a.py(),
            primary = b.py()
        ))
        .unwrap_or_else(|e| panic!("{e}"));
    raised(&a).await;
    raised(&b).await;
    // Both callbacks are running.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let deadline = Duration::from_secs(1);
    let begun = Instant::now();
    let report = within(session.shutdown(deadline)).await;
    // The terminating step's own limits: the interrupt's grace, the bindings' grace and the
    // group's kill, and the interpreter's exit.
    let bound = deadline + Duration::from_secs(20);
    assert!(
        begun.elapsed() < bound,
        "shutdown took {:?}",
        begun.elapsed()
    );
    let events = taken(&mut events);
    let calls = calls_of(&report, &events);
    assert_eq!(calls.len(), 2, "{report:?}");
    // Which call was passed which callback, by the flag each was given.
    let passed = |flag: &Flag| {
        let path = flag.path().to_str().expect("a UTF-8 path");
        events
            .iter()
            .find_map(|event| match &event.payload {
                Payload::HostedReceived {
                    request, keywords, ..
                } if keywords.get("started").is_some_and(|it| it.contains(path)) => Some(*request),
                _ => None,
            })
            .and_then(|request| calls.iter().find(|call| call.request == request))
            .map(|call| (call.outcome, call.reason))
    };
    assert_eq!(
        passed(&a),
        Some((HostedOutcome::Unknown, Some(HostedReason::Killed))),
        "{report:?}"
    );
    assert_eq!(
        passed(&b),
        Some((HostedOutcome::Raised, None)),
        "{report:?}"
    );
    assert!(
        group_gone(pid),
        "something of the bindings process's group is left"
    );
}

#[cfg(feature = "e2e")]
mod e2e {
    use std::collections::BTreeMap;

    use super::*;
    use crate::python::testing::{ALPINE, pull};
    use crate::{LaunchSpec, WorkspaceSpec};

    /// A session of `bed`'s config in an Alpine container whose workspace is the repository,
    /// declared at `/workspace` -- which a binding moves to its host path.
    async fn in_a_container(bed: &Bed, builder: SessionBuilder) -> Session {
        pull(ALPINE).await;
        let logs = bed.records.join("logs");
        std::fs::create_dir_all(&logs).expect("a log directory");
        let spec = LaunchSpec::from_image(ALPINE, BTreeMap::new(), logs)
            .with_workspace(WorkspaceSpec::new(bed.repo.clone(), "/workspace"));
        tokio::time::timeout(
            std::time::Duration::from_secs(120),
            builder.container(spec).start(),
        )
        .await
        .expect("the session starts in time")
        .unwrap_or_else(|e| panic!("the session did not start: {e}"))
    }

    #[tokio::test]
    async fn the_requirement_imports_in_the_container_from_its_read_only_directory() {
        let bed = Bed::new();
        bed.write(&bed.recorder("rec", 2, "d"), "");
        let session = in_a_container(&bed, bed.builder(bed.load())).await;
        let said = output(
            &session,
            "import os, recorder, verfix\n\
             print(verfix.VERSION, verfix.__file__.startswith('/outrig/bindings/'))\n\
             try:\n\
             \x20   open(os.path.join(os.path.dirname(verfix.__file__), 'x'), 'w')\n\
             except OSError as e:\n\
             \x20   print('read-only:', type(e).__name__)",
        )
        .await;
        assert_eq!(said, "2.0 True\nread-only: OSError\n");
        stop(session).await;
    }

    #[tokio::test]
    async fn the_binding_order_decides_the_version_the_container_imports() {
        let bed = Bed::new();
        bed.write(
            &bed.recorder("z", 1, "global"),
            &format!(
                "{}{}",
                bed.recorder("b", 3, "repo"),
                bed.recorder("a", 2, "repo")
            ),
        );
        let session = in_a_container(
            &bed,
            bed.builder(bed.load())
                .approver(|_: &ApprovalRequest| Approval::Approve)
                .bind("c", bed.bound("c", 4)),
        )
        .await;
        let said = output(
            &session,
            "import os, sys, verfix\n\
             dirs = [p for p in sys.path if p.startswith('/outrig/bindings/')]\n\
             print([open(os.path.join(p, 'verfix.py')).read().strip() for p in dirs])\n\
             print(verfix.VERSION)",
        )
        .await;
        assert_eq!(
            said,
            "[\"VERSION = '1.0'\", \"VERSION = '2.0'\", \"VERSION = '3.0'\", \
             \"VERSION = '4.0'\"]\n1.0\n"
        );
        // One process holds every binding, and imports what the container imports: the first
        // binding's version.
        for name in ["z", "a", "b", "c"] {
            assert_eq!(bed.recorded(name)["verfix"], "1.0", "{name}");
        }
        stop(session).await;
    }

    #[tokio::test]
    async fn a_path_names_one_file_in_the_container_and_on_the_host() {
        let bed = Bed::new();
        bed.write(&bed.recorder("rec", 1, "d"), "");
        let session = in_a_container(&bed, bed.builder(bed.load())).await;
        let said = output(
            &session,
            "import os\nopen('written.txt', 'w').write('from the container')\nprint(os.getcwd())",
        )
        .await;
        assert_eq!(said.trim_end(), bed.repo.to_str().expect("UTF-8"));
        assert_eq!(
            std::fs::read_to_string(bed.repo.join("written.txt")).expect("on the host"),
            "from the container"
        );
        // The binding runs in the same directory.
        assert_eq!(
            Path::new(bed.recorded("rec")["cwd"].as_str().expect("a cwd")),
            bed.repo.canonicalize().expect("the repo")
        );
        stop(session).await;
    }

    #[tokio::test]
    async fn nothing_a_binding_started_outlives_the_shutdown() {
        let bed = Bed::new();
        bed.write(
            &format!(
                "[bindings.spawner]\ndescription = \"starts a sleep\"\nrequires = [\"recorder\"]\n\
                 factory = \"recorder:spawning\"\nkwargs = {{ out = {:?} }}\n",
                bed.record("spawner").to_str().expect("UTF-8")
            ),
            "",
        );
        let session = in_a_container(&bed, bed.builder(bed.load())).await;
        let record = bed.recorded("spawner");
        let (pid, child) = (pid_of(&record["pid"]), pid_of(&record["child"]));
        let report = stop(session).await;
        assert_eq!(report.stopped, Stopped::Proven, "{report:?}");
        assert!(
            report
                .bindings
                .as_ref()
                .is_some_and(|stop| stop.group_empty),
            "{report:?}"
        );
        assert!(group_gone(pid));
        assert_eq!(kill(child, None), Err(Errno::ESRCH));
    }
}

#[tokio::test]
async fn a_plugin_is_an_ordinary_approved_binding_with_a_complete_recipe() {
    let bed = Bed::new();
    // A repo switch replaces the global switch, including its approval provenance.
    bed.write("[plugins.fixture]", "[plugins.fixture]");
    let cfg = bed.load();
    let source = cfg.plugins["fixture"]
        .config_source()
        .unwrap()
        .config_path();
    assert_eq!(source, bed.repo.join(".agents/outrig/config.toml"));
    let (never, asked) = counting(Approval::Refuse);
    let session = start(bed.builder(cfg.clone()).approver(never)).await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    assert_eq!(listed(&session).await, "[]\n");
    assert!(
        session.bindings().pid().is_none(),
        "refused: no factory process starts"
    );
    stop(session).await;

    let (approve, asked) = counting(Approval::Approve);
    let approve = Arc::new(approve);
    for _ in 0..2 {
        let approve = Arc::clone(&approve);
        let source = source.clone();
        let session = start(
            bed.builder(cfg.clone())
                .approver(move |request: &ApprovalRequest| {
                    assert_eq!(request.declared_in.as_ref(), Some(&source));
                    assert!(request.declaration.contains("[bindings.fixture]"));
                    assert!(request.declaration.contains("outrig.plugins.fixture:make"));
                    assert!(
                        request
                            .declaration
                            .contains("OutRig's test-only plugin object")
                    );
                    approve(request)
                }),
        )
        .await;
        assert_eq!(
            asked.load(Ordering::SeqCst),
            1,
            "unchanged recipe asks once"
        );
        assert_eq!(
            output(
                &session,
                "print(fixture.echo('hello')); print(runtime.bindings['fixture'].description)"
            )
            .await,
            "hello\nOutRig's test-only plugin object\n"
        );
        stop(session).await;
    }

    // Simulate a new release changing the registry recipe, not the config switch.
    // The ordinary approval store must distinguish the complete lowered declaration.
    let mut recipe = crate::config::plugin_bindings(&cfg)
        .unwrap()
        .remove("fixture")
        .unwrap();
    recipe.description.push_str(" (new release)");
    let request = super::approval::request("fixture", &recipe, &bed.repo);
    let approver: Arc<dyn super::Approver> = approve;
    super::approval::ask(
        &request,
        Some(&super::approval::Store::at(&bed.approvals)),
        Some(&approver),
    )
    .await
    .unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 2, "new recipe asks again");

    // A global switch keeps operator authority, and the public recipe works through bind.
    bed.write("[plugins.fixture]", "");
    let session = start(bed.builder(bed.load())).await;
    assert_eq!(listed(&session).await, "['fixture']\n");
    stop(session).await;
    bed.write("", "");
    let session = start(
        bed.builder(bed.load())
            .bind("fixture", crate::plugins::binding("fixture").unwrap()),
    )
    .await;
    assert_eq!(
        output(&session, "print(fixture.echo('embedder'))").await,
        "embedder\n"
    );
    stop(session).await;
}

#[tokio::test]
async fn host_exec_plugin_runs_on_host_and_uses_ordinary_approval() {
    let bed = Bed::new();
    bed.write("", "[plugins.host-exec]\nallow = ['git']");
    let cfg = bed.load();
    let (approve, asked) = counting(Approval::Approve);
    let mut builder = bed.builder(cfg);
    let mut events = builder.subscribe_as(crate::harness::event::Audience::Operator);
    let session = start(builder.approver(move |request: &ApprovalRequest| {
        assert!(request.declaration.contains("[bindings.host_exec]"));
        assert!(request.declaration.contains("git"));
        approve(request)
    }))
    .await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    let out = output(
        &session,
        r#"
import os
assert host_exec.run(["git", "--version"]).stdout.startswith("git version")
assert host_exec.run(["git", "hash-object", "--stdin"], input="private-957").returncode == 0
try:
    host_exec.run(["ls"])
except PermissionError as e:
    assert "ls" in str(e) and "git" in str(e)
else:
    raise AssertionError("unlisted program ran")
print(runtime.bindings["host_exec"].description)
"#,
    )
    .await;
    assert!(out.contains("Allowed programs: [\"git\"]"), "{out}");
    let mut input_seen = false;
    while let Ok(received) = events.try_recv() {
        if let Received::Event(event) = received {
            if matches!(
                &event.payload,
                Payload::HostedReceived { .. }
                    | Payload::HostedDispatched { .. }
                    | Payload::HostedEnded { .. }
            ) {
                let debug = format!("{:?}", event.payload);
                assert!(
                    !debug.contains("private-957"),
                    "secret in hosted event: {debug}"
                );
            }
            if let Payload::HostedReceived { keywords, .. } = &event.payload {
                input_seen |= keywords
                    .get("input")
                    .is_some_and(|value| value == "[redacted]");
            }
        }
    }
    assert!(input_seen, "stdin call did not produce a redacted receipt");
    stop(session).await;

    // The approved recipe includes the allowlist, not just the plugin's name.
    let (approve, asked_again) = counting(Approval::Approve);
    let session = start(bed.builder(bed.load()).approver(approve)).await;
    assert_eq!(asked_again.load(Ordering::SeqCst), 0);
    stop(session).await;
    bed.write("", "[plugins.host-exec]\nallow = ['git', 'cat']");
    let (approve, asked_changed) = counting(Approval::Approve);
    let session = start(bed.builder(bed.load()).approver(approve)).await;
    assert_eq!(asked_changed.load(Ordering::SeqCst), 1);
    stop(session).await;
}

#[tokio::test]
async fn host_exec_defaults_to_selected_host_workspace_not_repository_root() {
    let bed = Bed::new();
    let workspace = bed.repo.join("selected");
    std::fs::create_dir(&workspace).unwrap();
    bed.write(
        "[plugins.host-exec]\nallow = ['git']",
        "[workspace]\nhost-path = 'selected'",
    );
    let session = start(bed.builder(bed.load()).host_workspace(&workspace)).await;
    let out = output(
        &session,
        r#"
assert host_exec.run(["git", "init", "-q"]).returncode == 0
print(host_exec.run(["git", "rev-parse", "--show-toplevel"]).stdout.strip())
"#,
    )
    .await;
    assert_eq!(out.trim(), workspace.to_str().unwrap());
    stop(session).await;
}

#[tokio::test]
async fn host_exec_stops_isolated_command_groups_on_shutdown_and_parent_death_signal() {
    for termination in [None, Some(Signal::SIGHUP), Some(Signal::SIGKILL)] {
        let bed = Bed::new();
        bed.write("[plugins.host-exec]\nallow = ['python3']", "");
        let session = start(bed.builder(bed.load())).await;
        let pidfile = bed.records.join("host-exec-child");
        let _call = session
            .interpreter()
            .submit(&format!(
                "host_exec.run(['python3', '-c', {:?}], timeout=120)",
                format!(
                    "import os, time; open({:?}, 'w').write(str(os.getpid())); time.sleep(60)",
                    pidfile.to_str().unwrap()
                )
            ))
            .unwrap();
        let child = within(async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(&pidfile)
                    && let Ok(pid) = pid.trim().parse()
                {
                    return Pid::from_raw(pid);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(kill(child, None).is_ok());
        if let Some(signal) = termination {
            // SIGHUP enters Python's cleanup path; SIGKILL cannot. The latter reaches
            // the Rust stop's already-exited binding fast path instead.
            kill(session.bindings().pid().unwrap(), Some(signal)).unwrap();
            if signal == Signal::SIGHUP {
                wait_group_gone(child, Duration::from_secs(10));
            }
        }
        let _report = within(session.shutdown(Duration::from_millis(300))).await;
        wait_group_gone(child, Duration::from_secs(10));
    }
}

#[tokio::test]
async fn dropping_a_session_kills_host_exec_command_and_its_descendants() {
    for (leader_exits, cancel_shutdown) in [(false, false), (true, false), (false, true)] {
        let bed = Bed::new();
        bed.write("[plugins.host-exec]\nallow = ['python3']", "");
        let session = start(bed.builder(bed.load())).await;
        let pidfile = bed.records.join("host-exec-drop");
        let script = format!(
            "import os, subprocess, time; child = subprocess.Popen(['sleep', '60']); \
             open({:?}, 'w').write(str(os.getpid()) + ' ' + str(child.pid)); {}",
            pidfile.to_str().unwrap(),
            if leader_exits {
                "os._exit(0)"
            } else {
                "time.sleep(60)"
            },
        );
        let _call = session
            .interpreter()
            .submit(&format!(
                "host_exec.run(['python3', '-c', {script:?}], timeout=120)"
            ))
            .unwrap();
        let (command, descendant) = within(async {
            loop {
                if let Ok(pids) = std::fs::read_to_string(&pidfile) {
                    let parsed = pids
                        .split_whitespace()
                        .map(str::parse::<i32>)
                        .collect::<Result<Vec<_>, _>>();
                    if let Ok(pids) = parsed
                        && let [command, descendant] = pids.as_slice()
                    {
                        return (Pid::from_raw(*command), Pid::from_raw(*descendant));
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(kill(descendant, None).is_ok());
        if cancel_shutdown {
            let mut shutdown = Box::pin(session.shutdown(Duration::from_secs(5)));
            assert!(
                tokio::time::timeout(Duration::from_millis(1), &mut shutdown)
                    .await
                    .is_err(),
                "shutdown should still be in progress"
            );
            drop(shutdown);
        } else {
            // The Python signal hook cannot run: only Rust's hard-stop can find these groups.
            kill(session.bindings().pid().unwrap(), Some(Signal::SIGSTOP)).unwrap();
            drop(session);
        }
        wait_group_gone(command, Duration::from_secs(10));
        assert_ne!(kill(descendant, None), Ok(()));
    }
}

#[tokio::test]
async fn host_exec_does_not_adopt_or_retain_descendant_zombies() {
    let bed = Bed::new();
    bed.write("[plugins.host-exec]\nallow = ['python3']", "");
    let session = start(bed.builder(bed.load())).await;
    let binding = session.bindings().pid().unwrap();
    output(
        &session,
        r#"
import subprocess
for _ in range(25):
    result = host_exec.run(["python3", "-c",
        "import subprocess; subprocess.Popen(['sleep', '0.02'], "
        "stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)"])
    assert result.returncode == 0, result.stderr
try:
    host_exec.run(["python3", "-c",
        "import subprocess, time; subprocess.Popen(['sleep', '60'], "
        "stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); time.sleep(60)"], timeout=0.1)
except TimeoutError:
    pass
else:
    raise AssertionError("timeout did not fire")
"#,
    )
    .await;
    // A helper that changes process groups must not become a binding-owned zombie.
    // The binding is not a subreaper; other libraries retain ownership of their own children.
    tokio::time::sleep(Duration::from_millis(200)).await;
    within(async {
        loop {
            let tasks = std::fs::read_dir(format!("/proc/{binding}/task")).unwrap();
            let mut zombies = Vec::new();
            for task in tasks.flatten() {
                let children =
                    std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
                for pid in children.split_whitespace() {
                    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                        && stat
                            .rsplit_once(')')
                            .is_some_and(|(_, rest)| rest.split_whitespace().next() == Some("Z"))
                    {
                        zombies.push(pid.to_owned());
                    }
                }
            }
            if zombies.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    assert_eq!(
        output(
            &session,
            "print(host_exec.run(['python3', '-c', 'print(7)']).stdout)"
        )
        .await,
        "7\n\n"
    );
    stop(session).await;
}

#[tokio::test]
async fn host_exec_signed_commit_uses_a_key_only_in_the_host_environment() {
    use std::process::{Command, Stdio};
    if Command::new("gpg").arg("--version").output().is_err() {
        return;
    }
    let bed = Bed::new();
    let key_home = tempfile::tempdir().unwrap();
    assert!(!key_home.path().starts_with(&bed.repo));
    let generated = Command::new("gpg")
        .env("GNUPGHOME", key_home.path())
        .args([
            "--batch",
            "--pinentry-mode",
            "loopback",
            "--passphrase",
            "",
            "--quick-generate-key",
            "Signer <signer@example.org>",
            "default",
            "default",
            "0",
        ])
        .stdout(Stdio::null())
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    bed.write("[plugins.host-exec]\nallow = ['git']", "");
    let env = std::env::vars_os()
        .filter(|(name, _)| name != "GNUPGHOME")
        .chain([(
            "GNUPGHOME".into(),
            key_home.path().as_os_str().to_os_string(),
        )]);
    let session = start(bed.builder(bed.load()).bindings_env(env)).await;
    let out = output(
        &session,
        r#"
assert host_exec.run(["git", "init", "-q"]).returncode == 0
for name, value in (("user.name", "Signer"), ("user.email", "signer@example.org"),
                    ("commit.gpgsign", "true")):
    assert host_exec.run(["git", "config", name, value]).returncode == 0
blob = host_exec.run(["git", "hash-object", "-w", "--stdin"], input="signed from agent code")
assert blob.returncode == 0, blob.stderr
assert host_exec.run(["git", "update-index", "--add", "--cacheinfo",
                      "100644," + blob.stdout.strip() + ",signed-file"]).returncode == 0
committed = host_exec.run(["git", "commit", "-m", "signed"])
assert committed.returncode == 0, committed.stderr
verified = host_exec.run(["git", "verify-commit", "HEAD"])
assert verified.returncode == 0, verified.stderr
assert len(host_exec.run(["git", "rev-parse", "HEAD"]).stdout.strip()) == 40
print("verified")
"#,
    )
    .await;
    assert_eq!(out, "verified\n");
    stop(session).await;
}

#[tokio::test]
async fn host_exec_missing_allowed_program_fails_at_session_start() {
    let bed = Bed::new();
    bed.write(
        "[plugins.host-exec]\nallow = ['not-a-real-host-exec-command-957']",
        "",
    );
    let error = failed(within(bed.builder(bed.load()).start_on_host()).await);
    assert!(error.contains("does not resolve"), "{error}");
    assert!(
        error.contains("not-a-real-host-exec-command-957"),
        "{error}"
    );
}

#[test]
fn a_global_unknown_plugin_is_not_silently_dropped() {
    let bed = Bed::new();
    for text in ["[plugins.nope]", "[plugins.fixture]\noption = true"] {
        bed.write(text, "");
        let error = Config::load(&bed.repo, Some(&bed.global))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(if text.contains("nope") {
                "nope"
            } else {
                "option"
            }),
            "{error}"
        );
    }
}

#[tokio::test]
async fn plugins_take_their_sources_place_among_bindings() {
    let bed = Bed::new();
    bed.write(
        "[bindings.zzz]\ndescription = 'operator'\nfactory = 'outrig.plugins.fixture:make'",
        "[plugins.fixture]\n[bindings.aaa]\ndescription = 'repo'\nfactory = 'outrig.plugins.fixture:make'",
    );
    let session = start(
        bed.builder(bed.load())
            .approver(|_: &ApprovalRequest| Approval::Approve),
    )
    .await;
    assert_eq!(listed(&session).await, "['zzz', 'aaa', 'fixture']\n");
    stop(session).await;
}

/// This intentionally uses the real index and install.rs, not a fixture wheel with the same
/// name. It proves the pinned transitive closure passes the static interpreter's wheel rule.
#[tokio::test]
#[ignore = "downloads the pinned GitHub client and dependencies from the Python index"]
async fn github_real_client_lists_and_files_issues_without_exporting_credentials() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::Command;
    use std::thread;

    use serde_json::{Value, json};

    const TOKEN: &str = "host-only-test-secret-936";
    let bed = Bed::new();
    bed.write("[plugins.github]", "");
    for args in [
        vec!["init"],
        vec![
            "remote",
            "add",
            "origin",
            "git@github.com:owner/project.git",
        ],
    ] {
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&bed.repo)
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let host = format!("http://{}/github-api", listener.local_addr().unwrap());
    // Three issue calls and two slash-bearing routes; invalid routes must send no request.
    let server = thread::spawn(move || {
        let mut seen = Vec::new();
        for stream in listener.incoming().take(5).map(Result::unwrap) {
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(20)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut length = 0;
            let mut authorization = String::new();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    if key.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                    if key.eq_ignore_ascii_case("authorization") {
                        authorization = value.trim().to_string();
                    }
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            assert_eq!(authorization, format!("token {TOKEN}"));
            let (status, response) = if request.starts_with("GET ") {
                ("200 OK", json!([{"number": 7, "title": "existing"}]))
            } else if seen.len() == 1 {
                (
                    "201 Created",
                    json!({"number": 8, "title": "new issue", "echo": TOKEN}),
                )
            } else {
                (
                    "422 Unprocessable Entity",
                    json!({"message": format!("echo {TOKEN}")}),
                )
            };
            seen.push((request, body));
            let response = response.to_string();
            write!(reader.get_mut(), "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
        }
        seen
    });
    let env = std::env::vars_os()
        .filter(|(key, _)| {
            ![
                VAR,
                "GH_TOKEN",
                "GITHUB_TOKEN",
                "GH_HOST",
                "GITHUB_JWT_TOKEN",
            ]
            .iter()
            .any(|name| key == *name)
        })
        .chain([
            ("GH_TOKEN".into(), TOKEN.into()),
            ("GITHUB_TOKEN".into(), "not-this-token".into()),
            ("GITHUB_JWT_TOKEN".into(), "not-this-jwt".into()),
            ("GH_HOST".into(), host.into()),
            ("NO_PROXY".into(), "127.0.0.1,localhost".into()),
            ("no_proxy".into(), "127.0.0.1,localhost".into()),
        ]);
    let mut builder = SessionBuilder::new(bed.load(), Some("coding"), None)
        .secrets(|var: &str| (var == VAR).then(|| "sk-test".to_string()))
        .repo_root(&bed.repo)
        .bindings_env(env)
        .binding_places(&bed.packages, Vec::new(), &bed.approvals);
    let mut events = builder.subscribe();
    let session = start(builder).await;
    assert!(
        session.bindings().briefs()[0]
            .description
            .contains("owner/project"),
        "{:?}",
        session.bindings().briefs()
    );
    // These are the directories a real container mounts. No credential is written there.
    let mut dirs: Vec<_> = session
        .bindings()
        .package_dirs()
        .iter()
        .map(|p| p.to_path_buf())
        .collect();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let bytes = std::fs::read(path).unwrap();
                assert!(!bytes.windows(TOKEN.len()).any(|w| w == TOKEN.as_bytes()));
            }
        }
    }
    let out = output(&session, r#"
import os
assert not any(v.startswith('host-only-test-') for v in os.environ.values())
assert github.repository == 'owner/project'
assert 'owner/project' in github.__doc__
assert 'owner/project' in str(runtime.facilities)
for invoke in (
    lambda: github.repos.get(owner='..', repo='../collector'),
    lambda: github.repos.get(owner='owner', repo='../collector'),
    lambda: github.repos.get_content('src/../collector'),
    lambda: github.git.get_ref('heads/../collector'),
    lambda: github.users.get_by_username('..'),
):
    try:
        invoke()
    except ValueError:
        pass
    else:
        raise AssertionError('accepted a dot segment in a route')
print([(i['number'], i['title']) for i in github.issues.list_for_repo()])
created = github.issues.create(title='new issue', body='from agent')
print(created['number'], created['echo'])
try:
    github.issues.create(title='rejected')
except RuntimeError as error:
    assert not hasattr(error, 'request') and not hasattr(error, 'response')
    print(str(error))
else:
    raise AssertionError('expected an HTTP error')
for obj in (github, github.issues, github.issues.create):
    for name in ('token', 'headers', 'transport', 'client', '_operation', '_token', '__dict__', '__self__'):
        try:
            getattr(obj, name)
        except AttributeError:
            pass
        else:
            raise AssertionError('exported ' + name)
for kw in ('raw_', 'headers_', 'stream'):
    try:
        github.issues.list_for_repo(**{kw: True})
    except TypeError:
        pass
    else:
        raise AssertionError('accepted ' + kw)
github.repos.get_content('src/module/file.py')
github.git.get_ref('heads/feature/x')
print('boundary ok')
"#).await;
    assert!(
        out.contains("existing") && out.contains("8 [redacted]") && out.contains("boundary ok"),
        "{out}"
    );
    assert!(!out.contains(TOKEN), "{out}");
    stop(session).await;
    for event in taken(&mut events) {
        let rendered = serde_json::to_string(&event.payload).unwrap();
        assert!(!rendered.contains(TOKEN), "{rendered}");
    }
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(
        requests[0]
            .0
            .starts_with("GET /github-api/repos/owner/project/issues")
    );
    assert!(
        requests[1]
            .0
            .starts_with("POST /github-api/repos/owner/project/issues")
    );
    assert!(
        requests[3]
            .0
            .starts_with("GET /github-api/repos/owner/project/contents/src/module/file.py")
    );
    assert!(
        requests[4]
            .0
            .starts_with("GET /github-api/repos/owner/project/git/ref/heads/feature/x")
    );
    let body: Value = serde_json::from_slice(&requests[1].1).unwrap();
    assert_eq!(body["title"], "new issue");
    assert_eq!(body["body"], "from agent");
}

#[tokio::test]
async fn save_names_a_forwarded_hosted_call_that_did_not_drain() {
    use super::{CutStatus, SaveOptions};
    let bed = Bed::new();
    let (session, _events, _) = with_fixture(&bed).await;
    let session = session.with_storage(Some(Arc::new(super::cut::MemoryStorage::default())));
    let started = Flag::new();
    output(&session, &format!("import asyncio\nheld_for_save = asyncio.create_task(asyncio.to_thread(lambda: fx.record(3, 'save-slow', started={})))", started.py())).await;
    raised(&started).await;
    let mut options = SaveOptions {
        preparation: None,
        deadline: Duration::from_millis(150),
        barrier: Duration::from_millis(10),
        ..Default::default()
    };
    let refused = within(session.save(options.clone())).await;
    assert_eq!(refused.status, CutStatus::Refused, "{refused:?}");
    assert!(
        refused.blockers.iter().any(|why| why.contains("fx.record")),
        "{refused:?}"
    );
    options.allow_degraded = true;
    options.deadline = Duration::from_millis(400);
    let degraded = within(session.save(options)).await;
    assert_eq!(degraded.status, CutStatus::Degraded, "{degraded:?}");
    assert!(
        degraded
            .blockers
            .iter()
            .any(|why| why.contains("fx.record")),
        "{degraded:?}"
    );
    stop(session).await;
}

#[tokio::test]
async fn save_lists_the_bindings_process_and_its_idle_background_child() {
    use super::{CutStatus, SaveOptions};
    let bed = Bed::new();
    bed.write(
        &FIXTURE.replace("outrig_fixture:make", "outrig_fixture:make_stubborn_child"),
        "",
    );
    let file = bed.repo.join("selected");
    std::fs::write(&file, "state").unwrap();
    let session = start(
        bed.builder(bed.load())
            .host_workspace(&bed.repo)
            .storage(Arc::new(super::cut::MemoryStorage::default())),
    )
    .await;
    output(
        &session,
        &format!("runtime.continuation.designate(paths=[{file:?}])"),
    )
    .await;
    let mut options = SaveOptions {
        preparation: None,
        barrier: Duration::from_millis(10),
        ..Default::default()
    };
    let refused = within(session.save(options.clone())).await;
    assert_eq!(refused.status, CutStatus::Refused, "{refused:?}");
    assert!(
        refused
            .blockers
            .iter()
            .any(|why| why.contains("bindings process")),
        "{refused:?}"
    );
    assert!(
        refused
            .blockers
            .iter()
            .any(|why| why.contains("bindings subprocess")),
        "{refused:?}"
    );
    options.allow_degraded = true;
    let degraded = within(session.save(options)).await;
    assert_eq!(degraded.status, CutStatus::Degraded, "{degraded:?}");
    stop(session).await;
}
