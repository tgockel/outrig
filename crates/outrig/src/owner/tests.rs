//! Host programs that own sessions, against the real payload: a program run as `outrig run-new`
//! runs it, whose sessions the engine starts on the host -- an interpreter with no container,
//! as `SessionBuilder::start_on_host` starts one -- or, in the e2e module, in containers.
//!
//! What a test does inside a session it reaches through the session's interpreter, which the
//! hooks here hand it by the program's number for the session: it opens a kernel there and runs
//! code in it, as an agent would.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use crate::harness::{Progress, Session, SessionBuilder};
use crate::python::host::Interpreter;
use crate::python::program::Adjust;

/// How a test starts a program and its sessions.
#[derive(Default)]
pub(crate) struct Testing {
    /// The program's working directory, which its script is found from.
    pub(crate) cwd: Option<PathBuf>,
    /// Adjustments to the program's command: its environment, its stdio.
    pub(crate) adjust: Option<Adjust>,
    /// The `outrig` package the program imports, in place of this build's.
    pub(crate) package: Option<PathBuf>,
    pub(crate) sessions: Sessions,
}

impl fmt::Debug for Testing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Testing").finish_non_exhaustive()
    }
}

/// What a test changes about the program's launch.
pub(crate) struct Launching {
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) adjust: Option<Adjust>,
    pub(crate) package: Option<PathBuf>,
}

impl Testing {
    pub(crate) fn split(self) -> (Launching, Sessions) {
        let Self {
            cwd,
            adjust,
            package,
            sessions,
        } = self;
        (
            Launching {
                cwd,
                adjust,
                package,
            },
            sessions,
        )
    }
}

/// How a test starts each session a program asks for.
#[derive(Default)]
pub(crate) struct Sessions {
    /// On the host, in place of a container.
    pub(crate) on_host: bool,
    pub(crate) no_children: bool,
    /// Where bindings install and remember approvals, in place of the user's own.
    pub(crate) places: Option<Places>,
    /// Why each session's shutdown is to say it is not proven stopped.
    pub(crate) fail_stop: Option<String>,
    /// Each started session's interpreter.
    pub(crate) live: Live,
    /// Told of each step of each session's start, with the program's number for the session.
    pub(crate) progress: Option<Arc<dyn Fn(u64, Progress) + Send + Sync>>,
    /// Told, with the program's number for the session, when a start that did not finish begins
    /// to wait for what it made to be stopped.
    pub(crate) settling: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    /// What each `${VAR}` its model calls need resolves to, in place of the environment.
    pub(crate) secrets: Option<Resolver>,
    /// What places each session's MCP servers, in place of containers.
    pub(crate) mcp: Option<Placer>,
}

/// What places a session's MCP servers.
pub(crate) type Placer = Arc<
    dyn Fn(&crate::harness::mcp::HostPlan) -> Arc<dyn crate::harness::mcp_placement::Placement>
        + Send
        + Sync,
>;

/// What a secret's name resolves to, if anything.
pub(crate) type Resolver = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Where a session's bindings install and remember approvals.
pub(crate) struct Places {
    pub(crate) packages: PathBuf,
    pub(crate) pip_env: Vec<(OsString, OsString)>,
    pub(crate) approvals: PathBuf,
}

impl Sessions {
    /// Whether sessions start on the host.
    pub(crate) fn on_host(&self) -> bool {
        self.on_host
    }

    /// `builder`, for the session the program numbered `handle`, whose id is `id` and whose log
    /// directory is `logs`, as this test starts it.
    pub(crate) fn adjust(
        &self,
        mut builder: SessionBuilder,
        handle: u64,
        id: &str,
        logs: &Path,
    ) -> SessionBuilder {
        if let Some(reason) = &self.fail_stop {
            builder = builder.fail_stop(reason.clone());
        }
        if let Some(places) = &self.places {
            builder =
                builder.binding_places(&places.packages, places.pip_env.clone(), &places.approvals);
        }
        if self.on_host {
            builder = builder.host_id(id).log_in(logs);
            if self.no_children {
                builder = builder.host_no_children();
            }
        }
        if let Some(progress) = &self.progress {
            let progress = Arc::clone(progress);
            builder = builder.progress(move |step| progress(handle, step));
        }
        if let Some(secrets) = &self.secrets {
            let secrets = Arc::clone(secrets);
            builder = builder.secrets(move |var: &str| secrets(var));
        }
        if let Some(place) = &self.mcp {
            let place = Arc::clone(place);
            builder = builder.mcp_placements(move |planned| place(planned));
        }
        builder
    }

    /// `session` started, as the program numbered `handle`.
    pub(crate) fn started(&self, handle: u64, session: &Session) {
        self.live
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(handle, session.interpreter().clone());
    }

    /// See [`Sessions::settling`].
    pub(crate) fn settling(&self, handle: u64) {
        if let Some(settling) = &self.settling {
            settling(handle);
        }
    }
}

/// Each started session's interpreter, by the program's number for the session.
#[derive(Clone, Default)]
pub(crate) struct Live(pub(crate) Arc<Mutex<BTreeMap<u64, Interpreter>>>);

impl fmt::Debug for Live {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Live")
    }
}

#[cfg(test)]
mod code {
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::ExitStatus;

    use super::super::{LeftOpen, ProgramExit, SessionEnd};
    use crate::harness::Stopped;

    fn exit(raw: i32, left_open: Vec<LeftOpen>) -> ProgramExit {
        ProgramExit {
            status: ExitStatus::from_raw(raw),
            left_open,
        }
    }

    /// The owner exits with the program's status, or 128 plus the number of the signal that
    /// ended it, as a shell reports one: `sys.exit(1)` and a death by a signal are never the same.
    #[test]
    fn the_code_is_the_programs_or_128_plus_its_signal() {
        let code = |raw| exit(raw, Vec::new()).code();
        assert_eq!(code(0), 0);
        assert_eq!(code(2 << 8), 2);
        assert_eq!(code(1 << 8), 1);
        assert_eq!(code(2), 130);
        assert_eq!(code(15), 143);
        assert_eq!(code(9 | 0x80), 137, "a core dump is still the signal's");
    }

    /// A session the engine stopped for the program that is not proven stopped outranks the
    /// program's own status with 3: something it started may still be running. One proven
    /// stopped leaves the program's status as it is.
    #[test]
    fn a_session_left_open_and_not_proven_stopped_exits_3() {
        let left = |stopped| LeftOpen {
            id: "20261020T000000-abcd".to_string(),
            end: SessionEnd::NotStarted(stopped),
        };
        let not_proven = Stopped::NotProven {
            reason: "the primary container: timed out".to_string(),
        };
        assert_eq!(exit(2 << 8, vec![left(Stopped::Proven)]).code(), 2);
        assert_eq!(exit(2 << 8, vec![left(not_proven.clone())]).code(), 3);
        assert_eq!(
            exit(9, vec![left(Stopped::Proven), left(not_proven)]).code(),
            3
        );
    }
}

/// A program and the sessions it asks for, on the host: a directory holding its scripts, which
/// is its working directory and where its streams are written, beside a session root and a
/// global configuration.
pub(crate) struct Bed {
    _root: tempfile::TempDir,
    /// The program's directory.
    pub(crate) dir: PathBuf,
    sessions: PathBuf,
    pub(crate) repo: PathBuf,
    global: PathBuf,
    packages: PathBuf,
    approvals: PathBuf,
}

/// How a program ended, and what it wrote.
pub(crate) struct Ran {
    pub(crate) exit: crate::harness::ProgramExit,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

impl Ran {
    /// Each line the program printed, as JSON.
    pub(crate) fn json(&self) -> Vec<serde_json::Value> {
        self.stdout
            .lines()
            .map(|line| {
                serde_json::from_str(line)
                    .unwrap_or_else(|e| panic!("{e}: {line:?}; stderr {}", self.stderr))
            })
            .collect()
    }
}

/// `[bindings.fx]`: the hosted-call fixture, installed from the test wheels.
const FIXTURE: &str = r#"
[bindings.fx]
description = "the fixture"
requires    = ["outrig_fixture"]
factory     = "outrig_fixture:make"
"#;

/// A binding whose factory raises, which fails a session's start once its bindings start.
const FAILING: &str = r#"
[bindings.fails]
description = "a factory that raises"
requires    = ["outrig_fixture"]
factory     = "outrig_fixture:make_failing"
"#;

/// What every program's scripts import to wait on, and raise, a flag in their directory.
const WAIT: &str = r#"
import asyncio, os, time

async def flag(name, timeout=30):
    deadline = time.monotonic() + timeout
    while not os.path.exists(name):
        if time.monotonic() > deadline:
            raise TimeoutError(f"{name} never appeared")
        await asyncio.sleep(0.01)

def raise_flag(name):
    open(name, "w").close()
"#;

impl Bed {
    pub(crate) fn new() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let path = |name: &str| {
            let dir = root.path().join(name);
            std::fs::create_dir_all(&dir).expect("a directory");
            dir
        };
        let (dir, sessions, repo, home, packages, approvals) = (
            path("program"),
            path("sessions"),
            path("repo"),
            path("home"),
            path("packages"),
            path("approvals"),
        );
        std::fs::write(dir.join("wait.py"), crate::python::testing::py(WAIT)).expect("wait.py");
        Self {
            global: home.join("config.toml"),
            _root: root,
            dir,
            sessions,
            repo,
            packages,
            approvals,
        }
    }

    /// Write `source`, dedented, as the script `name`.
    pub(crate) fn write(&self, name: &str, source: &str) {
        std::fs::write(self.dir.join(name), crate::python::testing::py(source)).expect("write");
    }

    /// The configuration: the bed's session root, `extra`, and the fixture binding when
    /// `fixture`, all in the global file, which needs no approval.
    pub(crate) fn config(&self, extra: &str, fixture: bool) -> crate::config::Config {
        let fixture = if fixture { FIXTURE } else { "" };
        std::fs::write(
            &self.global,
            format!(
                "session-root = {:?}\n{extra}\n{fixture}",
                self.sessions.to_str().expect("a UTF-8 path")
            ),
        )
        .expect("write the global config");
        crate::config::Config::load(&self.repo, Some(&self.global))
            .unwrap_or_else(|e| panic!("{e}"))
    }

    fn flag(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn raise(&self, name: &str) {
        std::fs::write(self.flag(name), b"").expect("raise the flag");
    }

    /// Wait, without holding the runtime, for the program to raise `name`.
    pub(crate) async fn raised(&self, name: &str) {
        let flag = self.flag(name);
        crate::python::testing::within(async {
            while !flag.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
    }

    /// The sessions the bed's programs start: on the host, the fixture's packages installed here.
    pub(crate) fn sessions(&self) -> Sessions {
        Sessions {
            on_host: true,
            ..self.in_containers()
        }
    }

    /// The sessions the bed's programs start in containers, the fixture's packages installed
    /// here.
    fn in_containers(&self) -> Sessions {
        Sessions {
            places: Some(Places {
                packages: self.packages.clone(),
                pip_env: crate::python::testing::pip_env(wheels()),
                approvals: self.approvals.clone(),
            }),
            ..Sessions::default()
        }
    }

    /// Start the script `name`, with `program` adjusting what the bed sets: its working directory
    /// the bed's, the test `HOME`, its stdout and stderr to files in the bed.
    pub(crate) async fn start(
        &self,
        name: &str,
        config: crate::config::Config,
        sessions: Sessions,
        program: impl FnOnce(crate::harness::HostProgram) -> crate::harness::HostProgram,
    ) -> crate::harness::RunningProgram {
        let dir = self.dir.clone();
        let adjust = move |cmd: &mut tokio::process::Command| {
            let file = |name: &str| std::fs::File::create(dir.join(name)).expect("a stream file");
            cmd.env("HOME", crate::python::testing::host_home())
                .env_remove("PYTHONUSERBASE")
                .stdin(std::process::Stdio::null())
                .stdout(file("stdout"))
                .stderr(file("stderr"));
        };
        let testing = Testing {
            cwd: Some(self.dir.clone()),
            adjust: Some(Box::new(adjust)),
            package: None,
            sessions,
        };
        let host = crate::harness::HostProgram::new(config, name)
            .repo_root(&self.repo)
            .testing(testing);
        crate::python::testing::within(program(host).start())
            .await
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Wait for `program` and every session it left open, and read what it wrote.
    pub(crate) async fn finish(&self, mut program: crate::harness::RunningProgram) -> Ran {
        let exit = tokio::time::timeout(std::time::Duration::from_secs(60), program.wait())
            .await
            .expect("the program and its sessions ended within a minute")
            .expect("wait");
        let read = |name: &str| std::fs::read_to_string(self.dir.join(name)).unwrap_or_default();
        Ran {
            exit,
            stdout: read("stdout"),
            stderr: read("stderr"),
        }
    }

    /// The session directories under the bed's session root.
    pub(crate) fn session_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(&self.sessions)
            .expect("read the session root")
            .map(|entry| entry.expect("an entry").path())
            .collect();
        dirs.sort();
        dirs
    }
}

/// The test wheels' directory, built off the test's runtime: building them unpacks the payload
/// on a runtime of its own, which cannot start inside another.
fn wheels() -> &'static Path {
    std::thread::scope(|scope| {
        scope
            .spawn(crate::python::testing::wheel_links)
            .join()
            .expect("the wheels build")
    })
}

/// The interpreter of the session `program` numbered `handle`.
pub(crate) fn interpreter(program: &crate::harness::RunningProgram, handle: u64) -> Interpreter {
    program
        .live
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&handle)
        .cloned()
        .unwrap_or_else(|| panic!("no session {handle} has started"))
}

/// Open kernel `agent` in `interpreter`, as an agent the session runs, and run `source` there,
/// returning once the source has raised the flag `done` in the bed.
async fn run_in(bed: &Bed, interpreter: &Interpreter, agent: &str, source: &str, done: &str) {
    crate::python::testing::within(interpreter.open(agent))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    exec_in(bed, interpreter, agent, 1, source, done);
    bed.raised(done).await;
}

/// Run `source` as execution `id` in `agent`'s open kernel, raising the flag `done` in the bed
/// once it has run; returns at once.
fn exec_in(bed: &Bed, interpreter: &Interpreter, agent: &str, id: u64, source: &str, done: &str) {
    let source = format!(
        "{}\nopen({:?}, 'w').close()",
        crate::python::testing::py(source),
        bed.flag(done).to_str().expect("a UTF-8 path")
    );
    interpreter
        .send_line(serde_json::json!({"t": "exec", "agent": agent, "id": id, "src": source}));
}

/// A session a program enters is one with no primary agent: construction asks for nothing, entry
/// returns the session and makes it the current one, and the session is starting, then idle,
/// then closing, then reported, with no agent of its own. An exit with nothing running is clean;
/// a body that raises still shuts the session down, its exception propagating with the report
/// set.
#[tokio::test]
async fn a_program_enters_a_session_with_no_primary_and_leaves_it_clean() {
    let bed = Bed::new();
    bed.write(
        "enters.py",
        r#"
        import asyncio, json, outrig, wait

        async def main():
            session = outrig.Session()
            wait.raise_flag("constructed")
            await wait.flag("go")
            records = session.events()
            async with session as entered:
                assert entered is session
                assert outrig.current_session() is session
                print(json.dumps({"id": session.id}), flush=True)
            seen = [record async for record in records]
            report = session.shutdown_report
            print(json.dumps({
                "verdict": report.verdict,
                "stopped": report.stopped.state,
                "executions": len(report.executions),
                "closed_by": report.closed_by.by,
                "states": [r.data["state"] for r in seen if r.type == "session.state"],
                "types": sorted({r.type for r in seen}),
            }))
            raising = outrig.Session()
            try:
                async with raising:
                    assert isinstance(raising.producer, outrig.Producer)
                    assert raising.producer == session.producer
                    try:
                        raising.producer.schema = 99
                    except AttributeError:
                        pass
                    else:
                        raise AssertionError("producer is mutable")
                    raise ValueError("the body")
            except ValueError as e:
                print(json.dumps({"raised": str(e), "verdict": raising.shutdown_report.verdict}))

        asyncio.run(main())
        "#,
    );
    let program = bed
        .start("enters.py", bed.config("", false), bed.sessions(), |p| p)
        .await;
    bed.raised("constructed").await;
    assert!(
        program.live.0.lock().unwrap().is_empty() && bed.session_dirs().is_empty(),
        "a session was started before entry"
    );
    bed.raise("go");
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert!(
        ran.exit.left_open().is_empty(),
        "{:?}",
        ran.exit.left_open()
    );
    let lines = ran.json();
    let id = lines[0]["id"].as_str().expect("an id");
    assert!(bed.sessions.join(id).join("logs").is_dir(), "{id}");
    assert_eq!(bed.session_dirs().len(), 2, "one directory a session");
    assert_eq!(lines[1]["verdict"], "clean", "{}", ran.stdout);
    assert_eq!(lines[1]["stopped"], "proven");
    assert_eq!(lines[1]["executions"], 0);
    assert_eq!(lines[1]["closed_by"], "owner");
    assert_eq!(
        lines[1]["states"],
        serde_json::json!(["starting", "idle", "closing", "reported"])
    );
    let types: Vec<&str> = lines[1]["types"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t.as_str().unwrap())
        .collect();
    assert!(
        !types.contains(&"agent.started") && !types.contains(&"agent.stopped"),
        "{types:?}"
    );
    assert!(types.contains(&"session.report"), "{types:?}");
    assert_eq!(
        lines[2],
        serde_json::json!({"raised": "the body", "verdict": "clean"})
    );
}

/// A stop the engine cannot prove raises `outrig.ShutdownException` in the task that entered the
/// session, once the report is set: the exception carries the report, is an `Exception` and no
/// `AgentError`, and keeps an exception the body raised as its `__context__`.
#[tokio::test]
async fn a_stop_not_proven_raises_in_the_programs_task() {
    let bed = Bed::new();
    bed.write(
        "unproven.py",
        r#"
        import asyncio, json, outrig

        async def main():
            plain = outrig.Session()
            try:
                async with plain:
                    pass
            except outrig.ShutdownException as e:
                print(json.dumps({
                    "same": e.report is plain.shutdown_report,
                    "verdict": e.report.verdict,
                    "reason": e.report.stopped.reason,
                    "message": str(e),
                    "exception": isinstance(e, Exception),
                    "agent_error": type(e).__mro__[1].__name__,
                    "task": asyncio.current_task().get_name(),
                }))
            raising = outrig.Session()
            try:
                async with raising:
                    raise ValueError("the body")
            except outrig.ShutdownException as e:
                print(json.dumps({
                    "context": type(e.__context__).__name__,
                    "said": str(e.__context__),
                    "set": raising.shutdown_report is e.report,
                }))

        asyncio.run(main(), debug=False)
        "#,
    );
    let sessions = Sessions {
        fail_stop: Some("a container stop the test failed".to_string()),
        ..bed.sessions()
    };
    let program = bed
        .start("unproven.py", bed.config("", false), sessions, |p| p)
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(
        ran.exit.code(),
        0,
        "the program caught both: {}",
        ran.stderr
    );
    let lines = ran.json();
    assert_eq!(lines[0]["same"], true, "{}", ran.stdout);
    assert_eq!(lines[0]["verdict"], "not_proven_stopped");
    assert_eq!(lines[0]["reason"], "a container stop the test failed");
    assert_eq!(
        lines[0]["message"],
        "the session is not proven stopped: a container stop the test failed"
    );
    assert_eq!(lines[0]["exception"], true);
    assert_eq!(
        lines[0]["agent_error"], "Exception",
        "a direct subclass of Exception"
    );
    assert_eq!(
        lines[1],
        serde_json::json!({"context": "ValueError", "said": "the body", "set": true})
    );
}

/// `outrig.current_session()` is the innermost session entered in the running context: set at
/// entry, seen by a task and a `to_thread` call started there, not by a `threading.Thread`, and
/// restored to the outer one at exit, a raising body's included. Outside every session it raises.
#[tokio::test]
async fn the_current_session_is_the_innermost_entered_here() {
    let bed = Bed::new();
    bed.write(
        "nested.py",
        r#"
        import asyncio, json, outrig, threading

        def current():
            try:
                return outrig.current_session()
            except RuntimeError as e:
                return str(e)

        async def main():
            seen = {"before": current()}
            async with outrig.Session() as outer:
                seen["entered"] = current() is outer
                async def look():
                    return current()
                seen["task"] = await asyncio.create_task(look()) is outer
                seen["to_thread"] = await asyncio.to_thread(current) is outer
                found = []
                thread = threading.Thread(target=lambda: found.append(current()))
                thread.start()
                thread.join()
                seen["thread"] = found[0]
                async with outrig.Session() as inner:
                    seen["inner"] = current() is inner
                seen["restored"] = current() is outer
                try:
                    async with outrig.Session():
                        raise ValueError
                except ValueError:
                    pass
                seen["after_raise"] = current() is outer
            seen["after"] = current()
            print(json.dumps(seen))

        asyncio.run(main())
        "#,
    );
    let program = bed
        .start("nested.py", bed.config("", false), bed.sessions(), |p| p)
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    let outside = "no outrig.Session is entered here: enter one with \
                   `async with outrig.Session()`, or pass the session where it is needed";
    assert_eq!(
        ran.json()[0],
        serde_json::json!({
            "before": outside,
            "entered": true,
            "task": true,
            "to_thread": true,
            "thread": outside,
            "inner": true,
            "restored": true,
            "after_raise": true,
            "after": outside,
        })
    );
}

/// A session's events start with its producer, then `starting` and `idle`. A reader that stops
/// while more events arrive than it holds -- here eight -- resumes to a `Missed` counting what it
/// lost, the records
/// after it numbered on from there; after the session's exit it reads what was held and the
/// iterator ends, at `reported`. One iterator a session: a second `events()` raises.
#[tokio::test]
async fn a_reader_that_falls_behind_resumes_to_what_it_missed() {
    let bed = Bed::new();
    bed.write(
        "behind.py",
        r#"
        import asyncio, json, outrig, outrig._host, wait

        outrig._host.EVENT_CAPACITY = 8

        async def main():
            session = outrig.Session()
            records = session.events()
            async with session:
                first = [await anext(records), await anext(records), await anext(records)]
                assert first[0].id == 1 and first[0].subject is None
                assert first[1].id == 2
                assert first[0].data == vars(session.producer)
                print(json.dumps([[r.type, r.data, r.id] for r in first]), flush=True)
                wait.raise_flag("reading-stopped")
                await wait.flag("calls-made")
            rest = [record async for record in records]
            gap = rest[0]
            print(json.dumps({
                "missed": gap.count if isinstance(gap, outrig.Missed) else None,
                "next": rest[1].id,
                "last": [rest[-1].type, rest[-1].data],
                "held": len(rest) - 1,
                "report_missed": list(session.shutdown_report.events.missed),
            }))
            try:
                session.events()
            except RuntimeError as e:
                print(json.dumps({"again": str(e)}))

        asyncio.run(main())
        "#,
    );
    let program = bed
        .start("behind.py", bed.config("", true), bed.sessions(), |p| p)
        .await;
    bed.raised("reading-stopped").await;
    let interpreter = interpreter(&program, 1);
    run_in(
        &bed,
        &interpreter,
        "a",
        "for _ in range(10):\n    fx.thread_name()",
        "a-done",
    )
    .await;
    bed.raise("calls-made");
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    let lines = ran.json();
    assert_eq!(lines[0][0][0], "session.producer", "{}", ran.stdout);
    assert_eq!(
        lines[0][0][1],
        serde_json::json!({
            "name": "outrig", "version": env!("CARGO_PKG_VERSION"),
            "schema": crate::harness::event::SCHEMA, "task": null,
        })
    );
    assert_eq!(lines[0][1][1], serde_json::json!({"state": "starting"}));
    assert_eq!(lines[0][2][1], serde_json::json!({"state": "idle"}));
    let last_read = lines[0][2][2].as_u64().unwrap();
    let missed = lines[1]["missed"].as_u64().expect("a Missed first");
    assert!(missed > 0, "{}", ran.stdout);
    assert_eq!(lines[1]["next"].as_u64().unwrap(), last_read + missed + 1);
    assert_eq!(
        lines[1]["last"],
        serde_json::json!(["session.state", {"state": "reported"}])
    );
    assert_eq!(lines[1]["held"], 8, "what was held was read");
    assert_eq!(
        lines[1]["report_missed"],
        serde_json::json!([missed]),
        "the report counts what this reader lost"
    );
    assert_eq!(
        lines[2]["again"],
        "a session's events are read through one iterator, already made"
    );
}

/// `close_admission()` returns once the gate is closed: a call a kernel makes of a binding
/// afterward is refused, admission closed, while one already running when it closed finishes.
/// The report lists both, with the binding's process group proven empty, whether or not the
/// program read the session's events.
#[tokio::test]
async fn close_admission_returns_once_later_calls_are_refused() {
    for reading in [true, false] {
        let bed = Bed::new();
        bed.write(
            "closes.py",
            r#"
            import asyncio, json, outrig, sys, wait

            async def main():
                session = outrig.Session()
                if sys.argv[1] == "read":
                    records = session.events()
                    async def drain():
                        return [r async for r in records]
                    reader = asyncio.create_task(drain())
                async with session:
                    wait.raise_flag("entered")
                    await wait.flag("calling")
                    await session.close_admission()
                    wait.raise_flag("closed")
                    await wait.flag("finished")
                report = session.shutdown_report
                print(json.dumps({
                    "verdict": report.verdict,
                    "hosted": [[c.agent, c.binding, c.outcome, c.reason] for c in report.hosted],
                    "bindings": [list(report.bindings.names), report.bindings.group_empty],
                }))

            asyncio.run(main())
            "#,
        );
        let argv = if reading { "read" } else { "ignore" };
        let program = bed
            .start("closes.py", bed.config("", true), bed.sessions(), |p| {
                p.args([argv])
            })
            .await;
        bed.raised("entered").await;
        let interpreter = interpreter(&program, 1);
        let (started, release) = (bed.flag("started"), bed.flag("release"));
        crate::python::testing::within(interpreter.open("a"))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        interpreter.send_line(serde_json::json!({
            "t": "exec", "agent": "a", "id": 1,
            "src": format!("fx.record(started={started:?}, until={release:?})"),
        }));
        bed.raised("started").await;
        bed.raise("calling");
        bed.raised("closed").await;
        run_in(
            &bed,
            &interpreter,
            "b",
            "try:\n    fx.thread_name()\nexcept Exception as e:\n    refused = type(e).__name__",
            "b-done",
        )
        .await;
        bed.raise("release");
        bed.raise("finished");
        let ran = bed.finish(program).await;
        assert_eq!(ran.exit.code(), 0, "{argv}: {}", ran.stderr);
        let report = &ran.json()[0];
        assert_eq!(report["verdict"], "clean", "{argv}: {report}");
        assert_eq!(
            report["hosted"],
            serde_json::json!([
                ["b", "fx", "refused", "admission_closed"],
                ["a", "fx", "returned", null],
            ]),
            "{argv}: in the order the outcomes came"
        );
        assert_eq!(
            report["bindings"],
            serde_json::json!([["fx"], true]),
            "{argv}"
        );
    }
}

/// What `program` left open, by session id: whether it was shut down, and its verdict.
fn left_open(exit: &crate::harness::ProgramExit) -> Vec<(String, String)> {
    exit.left_open()
        .iter()
        .map(|left| {
            let end = match &left.end {
                crate::harness::SessionEnd::ShutDown(report) => {
                    format!("shut down: {:?}", report.verdict())
                }
                crate::harness::SessionEnd::NotStarted(stopped) => {
                    format!("not started: {stopped:?}")
                }
            };
            (left.id.clone(), end)
        })
        .collect()
}

/// A program that ends with a session open -- returning, raising, or killed with `SIGKILL` --
/// leaves it to the engine: admission closed, the session shut down with the default drain,
/// its report the program's exit carries, the binding's group proven empty. The status is the
/// program's own, the report being proven stopped.
#[tokio::test]
async fn the_engine_shuts_down_what_a_program_left_open() {
    for (how, status) in [("return", 0), ("raise", 1), ("kill", 137)] {
        let bed = Bed::new();
        bed.write(
            "leaves.py",
            r#"
            import asyncio, json, os, outrig, sys, time, wait

            async def main():
                session = outrig.Session()
                await session.__aenter__()
                print(json.dumps({"id": session.id, "pid": os.getpid()}), flush=True)
                if sys.argv[1] == "raise":
                    raise RuntimeError("left with a session open")
                if sys.argv[1] == "kill":
                    wait.raise_flag("entered")
                    time.sleep(60)

            asyncio.run(main())
            "#,
        );
        let program = bed
            .start("leaves.py", bed.config("", true), bed.sessions(), |p| {
                p.args([how])
            })
            .await;
        if how == "kill" {
            bed.raised("entered").await;
            let pid: i32 = serde_json::from_str::<serde_json::Value>(
                std::fs::read_to_string(bed.flag("stdout"))
                    .unwrap()
                    .lines()
                    .next()
                    .unwrap(),
            )
            .unwrap()["pid"]
                .as_i64()
                .unwrap() as i32;
            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGKILL,
            )
            .expect("kill the program");
        }
        let started = std::time::Instant::now();
        let ran = bed.finish(program).await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "{how}: {:?}",
            started.elapsed()
        );
        assert_eq!(ran.exit.code(), status, "{how}: {}", ran.stderr);
        let id = ran.json()[0]["id"].as_str().unwrap().to_string();
        assert_eq!(
            left_open(&ran.exit),
            [(id, "shut down: Clean".to_string())],
            "{how}"
        );
        let crate::harness::SessionEnd::ShutDown(report) = &ran.exit.left_open()[0].end else {
            unreachable!()
        };
        let bindings = report.bindings.as_ref().expect("the fixture's process");
        assert!(bindings.group_empty, "{how}: {bindings:?}");
        assert_eq!(report.closed_by, crate::harness::ClosedBy::Owner, "{how}");
    }
}

/// Two sessions entered at once in one program each start, each runs a kernel the test opens,
/// and each stops with a report of its own; two entered one after the other do the same, the
/// second under a second `asyncio.run`.
#[tokio::test]
async fn sessions_run_side_by_side_and_one_after_another() {
    let bed = Bed::new();
    bed.write(
        "two.py",
        r#"
        import asyncio, json, outrig, wait

        async def held(name):
            async with outrig.Session() as session:
                wait.raise_flag(f"{name}-entered")
                await wait.flag("ran")
            return [session.id, session.shutdown_report.verdict,
                    [[c.agent, c.outcome] for c in session.shutdown_report.hosted]]

        async def side_by_side():
            return await asyncio.gather(held("one"), held("two"))

        async def once():
            async with outrig.Session() as session:
                pass
            return [session.id, session.shutdown_report.verdict]

        print(json.dumps(asyncio.run(side_by_side())), flush=True)
        print(json.dumps([asyncio.run(once()), asyncio.run(once())]))
        "#,
    );
    let program = bed
        .start("two.py", bed.config("", true), bed.sessions(), |p| p)
        .await;
    bed.raised("one-entered").await;
    bed.raised("two-entered").await;
    let (first, second) = (interpreter(&program, 1), interpreter(&program, 2));
    assert!(
        first.version() == second.version(),
        "two interpreters of the one payload"
    );
    run_in(&bed, &first, "a", "fx.thread_name()", "a-ran").await;
    run_in(&bed, &second, "b", "fx.thread_name()", "b-ran").await;
    bed.raise("ran");
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    let lines = ran.json();
    let ids: Vec<&str> = lines[0]
        .as_array()
        .unwrap()
        .iter()
        .chain(lines[1].as_array().unwrap())
        .map(|session| session[0].as_str().unwrap())
        .collect();
    let distinct: std::collections::BTreeSet<_> = ids.iter().collect();
    assert_eq!(distinct.len(), 4, "a session id each: {ids:?}");
    assert_eq!(lines[0][0][1], "clean");
    assert_eq!(lines[0][1][1], "clean");
    assert_eq!(lines[1][0][1], "clean");
    assert_eq!(lines[1][1][1], "clean");
    assert_eq!(bed.session_dirs().len(), 4);
}

/// `[events] mode = "record"` writes the session's events to `events.jsonl` in its directory
/// under the session root, readable by its owner alone, each line what the program read as a
/// record; `off` writes no such file, and the program's own stream runs all the same.
#[tokio::test]
async fn a_session_records_its_events_only_when_the_configuration_asks() {
    use std::os::unix::fs::PermissionsExt as _;

    for mode in ["record", "off"] {
        let bed = Bed::new();
        bed.write(
            "records.py",
            r#"
            import asyncio, json, outrig

            async def main():
                session = outrig.Session()
                records = session.events()
                async with session:
                    pass
                seen = [[r.id, r.type] async for r in records]
                print(json.dumps({"id": session.id, "seen": seen}))

            asyncio.run(main())
            "#,
        );
        let config = bed.config(&format!("[events]\nmode = {mode:?}\n"), false);
        let program = bed.start("records.py", config, bed.sessions(), |p| p).await;
        let ran = bed.finish(program).await;
        assert_eq!(ran.exit.code(), 0, "{mode}: {}", ran.stderr);
        let line = &ran.json()[0];
        let logs = bed.sessions.join(line["id"].as_str().unwrap()).join("logs");
        let log = logs.join("events.jsonl");
        let seen = line["seen"].as_array().unwrap();
        assert_eq!(seen.first().unwrap()[1], "session.producer");
        if mode == "off" {
            assert!(!log.exists(), "off wrote {}", log.display());
            assert!(logs.is_dir(), "the session's directory is there");
            continue;
        }
        let mode_bits = std::fs::metadata(&log).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_bits, 0o600, "owner-only");
        let recorded = crate::events::recorded(&logs);
        let recorded: Vec<serde_json::Value> = recorded
            .iter()
            .map(|record| {
                let kind = record["type"].as_str().unwrap();
                serde_json::json!([
                    record["id"].as_str().unwrap().parse::<u64>().unwrap(),
                    kind.strip_prefix("org.outrig.").unwrap()
                ])
            })
            .collect();
        assert_eq!(
            &recorded, seen,
            "the file and the program read the same records"
        );
        let source = format!("/outrig/session/{}", line["id"].as_str().unwrap());
        assert_eq!(crate::events::recorded(&logs)[0]["source"], source.as_str());
    }
}

/// What a program asks to mount is checked before anything starts. Making the session raises
/// `ValueError` for a host directory given twice, however spelled, and for a working directory in
/// none of its mounts. Entering it raises `RuntimeError`, naming the path, for a mount that does
/// not exist, is not a directory, or is `/`, for a working directory that is not a directory, and
/// for a live object injected before entry under a name the configuration declares a binding of;
/// and leaves no session behind.
#[tokio::test]
async fn paths_a_program_cannot_mount_fail_its_entry() {
    let bed = Bed::new();
    let shared = bed.dir.join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::write(shared.join("file"), "").unwrap();
    bed.write(
        "mounts.py",
        r#"
        import asyncio, json, outrig

        def made(**inputs):
            try:
                outrig.Session(**inputs)
                return "made"
            except ValueError as e:
                return str(e)

        async def entered(session):
            try:
                async with session:
                    return "entered"
            except RuntimeError as e:
                return str(e)

        async def main():
            configured = outrig.Session()
            configured.inject("fx", object())
            print(json.dumps([
                made(mounts=["shared", "shared"]),
                made(mounts=["shared", outrig.Mount("shared/../shared", "read-write")]),
                made(mounts=["shared"], cwd="."),
                made(cwd="shared"),
                await entered(outrig.Session(mounts=["missing"])),
                await entered(outrig.Session(mounts=["shared/file"])),
                await entered(outrig.Session(mounts=["/"])),
                await entered(outrig.Session(mounts=["shared"], cwd="shared/file")),
                await entered(configured),
                await entered(outrig.Session(mounts=["shared"], cwd="shared")),
            ]))

        asyncio.run(main())
        "#,
    );
    let program = bed
        .start("mounts.py", bed.config("", true), bed.sessions(), |p| p)
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    let said = &ran.json()[0];
    let (dir, shared) = (bed.dir.to_str().unwrap(), shared.to_str().unwrap());
    let expect = [
        format!("{shared} is mounted twice"),
        format!("{shared} is mounted twice"),
        format!("cwd {dir} is in none of the session's mounts"),
        format!("cwd {shared} is in none of the session's mounts"),
        format!("workspace mount host-path \"{dir}/missing\" does not exist"),
        format!("workspace mount host-path \"{shared}/file\" is not a directory"),
        "workspace mount container-path must not be /".to_string(),
        format!("the working directory {shared}/file is not a directory"),
        "the live object `fx` is named as a binding the configuration declares".to_string(),
        "entered".to_string(),
    ];
    assert_eq!(said.as_array().unwrap().len(), expect.len(), "{said}");
    for (said, expect) in said.as_array().unwrap().iter().zip(&expect) {
        assert!(
            said.as_str().unwrap().starts_with(expect.as_str()),
            "{said} is not {expect}"
        );
    }
    assert!(ran.exit.left_open().is_empty());
}

/// Application code a program gives its session, a directory or a wheel, is imported as the
/// session starts, and the session's events say so. Entry raises `RuntimeError` for an application
/// directory that does not exist or a file that is no wheel, before anything starts, and for a
/// module of it that does not import, naming the module and ending with its traceback, once what
/// the start made is proven stopped; making the session raises `TypeError` for what is not an
/// `outrig.Application`.
#[tokio::test]
async fn a_programs_session_imports_its_application() {
    use crate::python::zip::testing::{m, zip};

    let bed = Bed::new();
    let review = bed.dir.join("src/review");
    std::fs::create_dir_all(&review).unwrap();
    for (name, source) in [
        ("__init__.py", ""),
        ("agents.py", "AGENTS = True\n"),
        ("broken.py", "raise ValueError('the broken module')\n"),
    ] {
        std::fs::write(review.join(name), source).unwrap();
    }
    let wheel = zip(&[
        m("review/__init__.py", ""),
        m("review/agents.py", "AGENTS = True\n"),
        m(
            "review-1.0.dist-info/WHEEL",
            "Wheel-Version: 1.0\nTag: py3-none-any\n",
        ),
    ]);
    std::fs::write(bed.dir.join("review-1.0-py3-none-any.whl"), wheel).unwrap();
    std::fs::write(bed.dir.join("notes.txt"), "not a wheel\n").unwrap();
    bed.write(
        "application.py",
        r#"
        import asyncio, json, outrig

        async def watch(session, seen):
            async for item in session.events():
                if isinstance(item, outrig.Event) and item.type.startswith("application."):
                    seen.append([item.type, item.data.get("module"), item.data.get("code")])

        async def entered(application):
            try:
                async with outrig.Session(application=application):
                    return "entered"
            except RuntimeError as e:
                return str(e)

        def made(**inputs):
            try:
                outrig.Session(application=outrig.Application("src", **inputs))
                return "made"
            except TypeError as e:
                return str(e)

        async def main():
            seen = []
            session = outrig.Session(application=outrig.Application("src", imports=["review.agents"]))
            async with session:
                watcher = asyncio.create_task(watch(session, seen))
            await watcher
            try:
                outrig.Session(application="src")
            except TypeError as e:
                not_one = str(e)
            wheeled = []
            wheel = outrig.Application("review-1.0-py3-none-any.whl", imports=["review.agents"])
            session = outrig.Session(application=wheel)
            async with session:
                watcher = asyncio.create_task(watch(session, wheeled))
            await watcher
            print(json.dumps([
                seen,
                await entered(outrig.Application("missing", imports=["review.agents"])),
                await entered(outrig.Application("src", imports=["review.broken"])),
                not_one,
                made(imports="review.agents"),
                wheeled,
                await entered(outrig.Application("notes.txt", imports=["review.agents"])),
            ]))

        asyncio.run(main())
        "#,
    );
    let program = bed
        .start(
            "application.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    let said = &ran.json()[0];
    assert_eq!(
        said[0],
        serde_json::json!([
            ["application.provisioned", null, null],
            ["application.imported", "review.agents", null],
        ])
    );
    let dir = bed.dir.to_str().unwrap();
    assert_eq!(
        said[1],
        format!("the application {dir}/missing does not exist")
    );
    let broken = said[2].as_str().unwrap();
    assert!(
        broken
            .starts_with("the application's module `review.broken` did not import (import-failed)")
            && broken.ends_with("ValueError: the broken module")
            && !broken.contains("not proven stopped"),
        "{broken}"
    );
    assert!(
        said[3]
            .as_str()
            .unwrap()
            .starts_with("application takes an outrig.Application"),
        "{said}"
    );
    assert_eq!(said[4], "imports takes a list of strings, not one string");
    assert_eq!(said[5], said[0]);
    assert_eq!(
        said[6],
        format!(
            "the application {dir}/notes.txt is neither a directory nor a wheel, a file whose \
             name ends .whl"
        )
    );
    assert!(
        ran.exit.left_open().is_empty(),
        "{:?}",
        left_open(&ran.exit)
    );
}

/// Source-name validation is the session builder's, including for every session a program
/// enters; refusing one start does not end the program or hide the next start's error.
#[tokio::test]
async fn a_programs_sessions_reject_invalid_skill_source_names() {
    use crate::harness::DirectorySource;

    for (names, expected) in [
        (vec![""], "a skill source needs a name"),
        (vec!["same", "same"], "two skill sources are named \"same\""),
    ] {
        let bed = Bed::new();
        bed.write(
            "invalid_sources.py",
            r#"
            import asyncio, json, outrig
            async def main():
                for _ in range(2):
                    try:
                        async with outrig.Session():
                            raise AssertionError("invalid sources were accepted")
                    except RuntimeError as e:
                        print(json.dumps(str(e)))
            asyncio.run(main())
        "#,
        );
        let program = bed
            .start(
                "invalid_sources.py",
                bed.config("", false),
                bed.sessions(),
                |mut p| {
                    for name in names {
                        p = p.skill_source(name, DirectorySource::new(bed.repo.join("missing")));
                    }
                    p
                },
            )
            .await;
        let ran = bed.finish(program).await;
        assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
        let lines = ran.json();
        assert_eq!(lines.len(), 2);
        for line in lines {
            assert!(line.as_str().unwrap().contains(expected), "{line}");
        }
    }
}

/// A program whose `outrig` package speaks another version of the owner protocol is refused at
/// its greeting: the start fails saying so, and the script never runs.
#[tokio::test]
async fn a_program_speaking_another_protocol_is_refused_before_its_script_runs() {
    let bed = Bed::new();
    let package = bed.dir.join("package");
    let ours = crate::python::payload::package_dir()
        .await
        .expect("the package");
    std::fs::create_dir_all(package.join("outrig")).unwrap();
    for entry in std::fs::read_dir(ours.join("outrig")).unwrap() {
        let entry = entry.unwrap();
        if !entry.file_type().unwrap().is_file() {
            continue;
        }
        let text = std::fs::read_to_string(entry.path()).unwrap();
        let text = text.replace("\nPROTOCOL = 3\n", "\nPROTOCOL = 4\n");
        std::fs::write(package.join("outrig").join(entry.file_name()), text).unwrap();
    }
    bed.write("runs.py", "open('ran', 'w').close()");
    let testing = Testing {
        cwd: Some(bed.dir.clone()),
        package: Some(package),
        ..Testing::default()
    };
    let refused = crate::harness::HostProgram::new(bed.config("", false), "runs.py")
        .repo_root(&bed.repo)
        .testing(testing)
        .start()
        .await
        .expect_err("refused at the greeting");
    assert!(
        refused.to_string().contains(
            "it speaks version 4 of the owner protocol, and this engine speaks version 3"
        ),
        "{refused}"
    );
    assert!(!bed.flag("ran").exists(), "the script ran");
}

/// A progress hook that, when the session's start reaches `at`, raises the flag `reached` and
/// then holds the start until the flag `go-on` is raised: what lets a test end the program, or
/// give up on the entry, while the start is part way, with what it had made still held. The
/// hold is a blocking wait inside the start's poll, so it hands its worker's tasks to another
/// thread meanwhile, which needs a multi-threaded runtime.
fn holding_at(bed: &Bed, at: crate::harness::Step) -> Arc<dyn Fn(u64, Progress) + Send + Sync> {
    let (reached, go_on) = (bed.flag("reached"), bed.flag("go-on"));
    Arc::new(move |_, progress| {
        if progress == Progress::Started(at) {
            std::fs::write(&reached, b"").expect("raise the flag");
            tokio::task::block_in_place(|| {
                crate::python::testing::eventually(
                    || go_on.exists().then_some(()),
                    || "go-on".into(),
                );
            });
        }
    })
}

/// The pid a program printed on its first line.
fn printed_pid(bed: &Bed) -> nix::unistd::Pid {
    let first = std::fs::read_to_string(bed.flag("stdout")).expect("stdout");
    let line: serde_json::Value =
        serde_json::from_str(first.lines().next().expect("a first line")).expect("JSON");
    nix::unistd::Pid::from_raw(line["pid"].as_i64().expect("a pid") as i32)
}

/// A program killed while its session starts, with the session's bindings already up, has the
/// start interrupted where it stands: what it had made is stopped -- the bindings' process group
/// proven empty among it -- before the engine is done, and the session is reported as never
/// started, proven stopped. No session reaches the program, being gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_program_killed_while_its_session_starts_has_the_start_interrupted() {
    let bed = Bed::new();
    bed.write(
        "dies.py",
        r#"
        import asyncio, json, os, outrig

        async def main():
            print(json.dumps({"pid": os.getpid()}), flush=True)
            async with outrig.Session():
                print("entered", flush=True)

        asyncio.run(main())
        "#,
    );
    let sessions = Sessions {
        progress: Some(holding_at(&bed, crate::harness::Step::Python)),
        ..bed.sessions()
    };
    let program = bed
        .start("dies.py", bed.config("", true), sessions, |p| p)
        .await;
    bed.raised("reached").await;
    let pid = printed_pid(&bed);
    nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL).expect("kill the program");
    // Reaped by the engine, which has then seen it gone.
    crate::python::testing::eventually(
        || (!std::path::Path::new(&format!("/proc/{pid}")).exists()).then_some(()),
        || format!("the reap of {pid}"),
    );
    bed.raise("go-on");
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 137, "{}", ran.stderr);
    assert!(!ran.stdout.contains("entered"), "{}", ran.stdout);
    let left = left_open(&ran.exit);
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].1, "not started: Proven", "{left:?}");
    assert!(
        bed.sessions.join(&left[0].0).is_dir(),
        "the interrupted session keeps its directory"
    );
}

/// An entry the program gives up on -- cancelled at a `SIGINT` while the engine starts the
/// session -- has the start interrupted too: the cancellation reaches the program once the engine
/// has stopped what the start had made, which the program is told, so nothing is left for its
/// exit. The program's grace is held for that cleanup as for a shutdown it asked for: here the
/// start has handed over a cleanup that runs past the whole grace, and the program, which gave up
/// at the signal, is not stopped for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_entry_the_program_gives_up_on_interrupts_the_start() {
    use crate::process::Cmd;
    use crate::supervise::{CleanupGuard, Reissue};

    let bed = Bed::new();
    bed.write(
        "gives_up.py",
        r#"
        import asyncio, json, outrig, signal

        async def main():
            session = outrig.Session()
            entering = asyncio.create_task(session.__aenter__())
            asyncio.get_running_loop().add_signal_handler(signal.SIGINT, entering.cancel)
            try:
                await entering
                print(json.dumps({"entered": session.id}))
            except asyncio.CancelledError:
                print(json.dumps({"gave_up": session.id, "report": session.shutdown_report}))

        asyncio.run(main())
        "#,
    );
    let hold = holding_at(&bed, crate::harness::Step::Python);
    let sessions = Sessions {
        // A cleanup of three seconds, handed over before the hold as a step's guard would be.
        progress: Some(Arc::new(move |handle: u64, progress: Progress| {
            if progress == Progress::Started(crate::harness::Step::Python) {
                drop(CleanupGuard::arm(
                    Cmd::new("/bin/sleep").arg("3"),
                    Reissue::Once,
                ));
            }
            hold(handle, progress);
        })),
        ..bed.sessions()
    };
    let program = bed
        .start("gives_up.py", bed.config("", true), sessions, |p| {
            p.grace(std::time::Duration::from_secs(1))
        })
        .await;
    bed.raised("reached").await;
    let signalled = std::time::Instant::now();
    program.interrupt();
    // Long enough for the program's shutdown to be queued before the start goes on.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    bed.raise("go-on");
    let ran = bed.finish(program).await;
    assert_eq!(
        ran.exit.code(),
        0,
        "stopped while its entry was cleaned up: {}",
        ran.stderr
    );
    assert!(
        signalled.elapsed() >= std::time::Duration::from_secs(2),
        "the cleanup was not waited for: {:?}",
        signalled.elapsed()
    );
    assert_eq!(
        ran.json()[0],
        serde_json::json!({"gave_up": null, "report": null})
    );
    assert!(
        ran.exit.left_open().is_empty(),
        "{:?}",
        left_open(&ran.exit)
    );
}

/// A start that fails on its own has its cleanup awaited before the program is told, and a
/// program that gives up on the entry meanwhile -- at a `SIGINT`, while a cleanup that runs past
/// its whole grace is awaited -- has its grace held for that wait, as for any shutdown it asked
/// for.
#[tokio::test]
async fn a_failed_start_holds_the_grace_of_a_program_that_gives_up_on_it() {
    use crate::process::Cmd;
    use crate::supervise::{CleanupGuard, Reissue};

    let bed = Bed::new();
    bed.write(
        "fails.py",
        r#"
        import asyncio, json, outrig, signal

        async def main():
            session = outrig.Session()
            entering = asyncio.create_task(session.__aenter__())
            asyncio.get_running_loop().add_signal_handler(signal.SIGINT, entering.cancel)
            try:
                await entering
                print(json.dumps({"entered": session.id}))
            except asyncio.CancelledError:
                print(json.dumps({"gave_up": session.id}))

        asyncio.run(main())
        "#,
    );
    let settling = bed.flag("settling");
    let sessions = Sessions {
        // A cleanup of five seconds, handed over as the bindings start, as a step's guard is.
        progress: Some(Arc::new(|_: u64, progress: Progress| {
            if progress == Progress::Started(crate::harness::Step::Bindings) {
                drop(CleanupGuard::arm(
                    Cmd::new("/bin/sleep").arg("5"),
                    Reissue::Once,
                ));
            }
        })),
        settling: Some(Arc::new(move |_| {
            std::fs::write(&settling, b"").expect("raise the flag");
        })),
        ..bed.sessions()
    };
    let program = bed
        .start("fails.py", bed.config(FAILING, false), sessions, |p| {
            p.grace(std::time::Duration::from_secs(1))
        })
        .await;
    bed.raised("settling").await;
    let signalled = std::time::Instant::now();
    program.interrupt();
    let ran = bed.finish(program).await;
    assert_eq!(
        ran.exit.code(),
        0,
        "stopped while its failed start was cleaned up: {}",
        ran.stderr
    );
    assert!(
        signalled.elapsed() >= std::time::Duration::from_secs(2),
        "the cleanup was not waited for: {:?}",
        signalled.elapsed()
    );
    assert_eq!(ran.json()[0], serde_json::json!({"gave_up": null}));
    assert!(
        ran.exit.left_open().is_empty(),
        "{:?}",
        left_open(&ran.exit)
    );
}

/// R6's shape: a program that leaves its session when interrupted, and prints the report itself,
/// exits 0 after a forwarded `SIGINT`, leaving nothing for the engine.
#[tokio::test]
async fn a_program_that_leaves_its_session_on_sigint_exits_0() {
    let bed = Bed::new();
    bed.write(
        "r6.py",
        r#"
        import asyncio, json, outrig, signal, wait

        async def main():
            leave = asyncio.Event()
            asyncio.get_running_loop().add_signal_handler(signal.SIGINT, leave.set)
            async with outrig.Session() as session:
                wait.raise_flag("entered")
                await leave.wait()
            print(json.dumps({"verdict": session.shutdown_report.verdict}))

        asyncio.run(main())
        "#,
    );
    let program = bed
        .start("r6.py", bed.config("", false), bed.sessions(), |p| p)
        .await;
    bed.raised("entered").await;
    program.interrupt();
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json()[0], serde_json::json!({"verdict": "clean"}));
    assert!(ran.exit.left_open().is_empty());
}

/// The grace is the program's, not the engine's: while a shutdown the program asked for runs,
/// it does not count. Here the shutdown drains a call that takes longer than the whole grace, and
/// the program, which left its session at the signal, still exits 0 with the call `returned`.
#[tokio::test]
async fn the_grace_waits_for_a_shutdown_the_program_asked_for() {
    let bed = Bed::new();
    bed.write(
        "drains.py",
        r#"
        import asyncio, json, outrig, signal, wait

        async def main():
            leave = asyncio.Event()
            asyncio.get_running_loop().add_signal_handler(signal.SIGINT, leave.set)
            async with outrig.Session(grace=30) as session:
                wait.raise_flag("entered")
                await leave.wait()
            report = session.shutdown_report
            print(json.dumps({"verdict": report.verdict,
                              "hosted": [c.outcome for c in report.hosted]}))

        asyncio.run(main())
        "#,
    );
    let program = bed
        .start("drains.py", bed.config("", true), bed.sessions(), |p| {
            p.grace(std::time::Duration::from_secs(1))
        })
        .await;
    bed.raised("entered").await;
    let interpreter = interpreter(&program, 1);
    crate::python::testing::within(interpreter.open("a"))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let started = bed.flag("started");
    interpreter.send_line(serde_json::json!({
        "t": "exec", "agent": "a", "id": 1,
        "src": format!("fx.record(seconds=3, started={started:?})"),
    }));
    bed.raised("started").await;
    let signalled = std::time::Instant::now();
    program.interrupt();
    let ran = bed.finish(program).await;
    assert_eq!(
        ran.exit.code(),
        0,
        "killed during its own shutdown: {}",
        ran.stderr
    );
    assert!(signalled.elapsed() >= std::time::Duration::from_secs(2));
    assert_eq!(
        ran.json()[0],
        serde_json::json!({"verdict": "clean", "hosted": ["returned"]})
    );
}

/// A program that ignores the forwarded signal, holding a session, is stopped once the grace
/// passes: `SIGTERM`, which it ignores too, then `SIGKILL`. The engine then shuts its session
/// down, as for any program that ends with one open.
#[tokio::test]
async fn a_program_ignoring_signals_is_killed_after_the_grace_and_its_session_stopped() {
    let bed = Bed::new();
    bed.write(
        "stubborn.py",
        r#"
        import asyncio, outrig, signal, wait

        signal.signal(signal.SIGINT, signal.SIG_IGN)
        signal.signal(signal.SIGTERM, signal.SIG_IGN)

        async def main():
            async with outrig.Session():
                wait.raise_flag("entered")
                await asyncio.sleep(120)

        asyncio.run(main())
        "#,
    );
    let program = bed
        .start("stubborn.py", bed.config("", false), bed.sessions(), |p| {
            p.grace(std::time::Duration::from_secs(1))
        })
        .await;
    bed.raised("entered").await;
    let signalled = std::time::Instant::now();
    program.interrupt();
    let ran = bed.finish(program).await;
    let waited = signalled.elapsed();
    assert_eq!(ran.exit.code(), 137, "{}", ran.stderr);
    assert!(
        waited >= std::time::Duration::from_secs(6),
        "the grace, then five seconds after SIGTERM: {waited:?}"
    );
    let left = left_open(&ran.exit);
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].1, "shut down: Clean", "{left:?}");
}

/// A second signal ends the grace at once: a program that ignores `SIGINT` but not `SIGTERM` is
/// stopped at the second, well inside a minute's grace.
#[tokio::test]
async fn a_second_signal_ends_the_grace_at_once() {
    let bed = Bed::new();
    bed.write(
        "ignores.py",
        r#"
        import signal, time, wait

        signal.signal(signal.SIGINT, signal.SIG_IGN)
        wait.raise_flag("ready")
        time.sleep(120)
        "#,
    );
    let program = bed
        .start(
            "ignores.py",
            bed.config("", false),
            Sessions::default(),
            |p| p.grace(std::time::Duration::from_secs(60)),
        )
        .await;
    bed.raised("ready").await;
    program.interrupt();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let signalled = std::time::Instant::now();
    program.interrupt();
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 143, "{}", ran.stderr);
    assert!(
        signalled.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        signalled.elapsed()
    );
}

/// `outrig.Session` checks its inputs when it is made, which asks the engine for nothing: paths
/// are strings or path-likes, made absolute against the working directory with `..` kept, and
/// so is a working directory; access is one of two; a grace is a number of seconds from 0 to an
/// hour, the most the engine takes. A session is entered once, a failed entry counting. An entry
/// whose request is longer than the engine reads fails with `ValueError` before it is sent,
/// rather than wait for an answer that would never come, and ends the session's events, so a
/// reader already waiting on them is let go.
#[tokio::test]
async fn a_sessions_inputs_are_checked_when_it_is_made() {
    let bed = Bed::new();
    bed.write(
        "inputs.py",
        r#"
        import asyncio, json, outrig, outrig._host

        def refused(make):
            try:
                make()
                return None
            except (TypeError, ValueError) as e:
                return type(e).__name__

        async def drain(records):
            return [record async for record in records]

        async def main():
            out = {name: refused(make) for name, make in {
                "cwd": lambda: outrig.Session(cwd=3),
                "bytes": lambda: outrig.Session(cwd=b"/x"),
                "one_path": lambda: outrig.Session(mounts="/x"),
                "no_container_path": lambda: outrig.Mount("x", "/x"),
                "access": lambda: outrig.Mount("x", access="rw"),
                "grace_bool": lambda: outrig.Session(grace=True),
                "grace_negative": lambda: outrig.Session(grace=-1),
                "grace_nan": lambda: outrig.Session(grace=float("nan")),
                "grace_an_hour": lambda: outrig.Session(grace=3600),
                "grace_past_an_hour": lambda: outrig.Session(grace=3600.5),
            }.items()}
            mount = outrig.Mount("../up/m", "read-write")
            out["mount"] = [str(mount.host_path), mount.access]
            entered = outrig.Session()
            async with entered:
                pass
            failed = outrig.Session(mounts=["missing"])
            try:
                async with failed:
                    pass
            except RuntimeError:
                out["failed"] = failed.id
            for name, session in (("again", entered), ("failed_again", failed)):
                try:
                    async with session:
                        pass
                except RuntimeError as e:
                    out[name] = str(e)
            # The bound is 256 MiB, which a test does not build a line of: held to 1 MiB here, the
            # line below is over it, and the check is the same.
            outrig._host.LINE_MAX = 1 << 20
            too_long = outrig.Session(mounts=[f"/{'m' * 200}/{n}" for n in range(5000)])
            reading = asyncio.create_task(drain(too_long.events()))
            await asyncio.sleep(0)
            try:
                async with too_long:
                    pass
            except ValueError as e:
                out["too_long"] = str(e).split(" request of ")[0]
            out["too_long_events"] = await asyncio.wait_for(reading, 10)
            print(json.dumps(out))

        asyncio.run(main())
        "#,
    );
    let program = bed
        .start("inputs.py", bed.config("", false), bed.sessions(), |p| p)
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    let once = "an outrig.Session is entered once; make another to enter again";
    assert_eq!(
        ran.json()[0],
        serde_json::json!({
            "cwd": "TypeError",
            "bytes": "TypeError",
            "one_path": "TypeError",
            "no_container_path": "ValueError",
            "access": "ValueError",
            "grace_bool": "TypeError",
            "grace_negative": "ValueError",
            "grace_nan": "ValueError",
            "grace_an_hour": null,
            "grace_past_an_hour": "ValueError",
            "mount": [format!("{}/../up/m", bed.dir.display()), "read-write"],
            "failed": null,
            "again": once,
            "failed_again": once,
            "too_long": "a session.start",
            "too_long_events": [],
        })
    );
}

/// The JSON a kernel wrote to `name` in the bed.
fn written(bed: &Bed, name: &str) -> serde_json::Value {
    let text = std::fs::read_to_string(bed.flag(name)).expect("what the kernel wrote");
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

/// A live object a program injects is reached from every kernel, through `outrig.bindings`
/// always and as a global where the name is free: a kernel whose code had bound `notes` keeps
/// its value, one opened later has the global, a parameter shadows it, a module reaches it only
/// through `outrig.bindings`, and rebinding or deleting the global leaves the binding. A builtin's
/// name is bound and installed as no global. One injected before entry is installed at the start.
/// Each call runs on the program's one instance, evented with the binding's name, and the factory
/// binding beside them gets its own calls and stops as before. A name a binding cannot have, or
/// the session already binds, raises `ValueError`; a name that is not a str, or a `serialize`
/// that is not a bool, `TypeError`; and once admission closed, or the session ended,
/// `RuntimeError`. Describing the object runs none of its code.
#[tokio::test]
async fn a_live_object_reaches_every_kernel_where_its_name_is_free() {
    let bed = Bed::new();
    bed.write(
        "live.py",
        r#"
        import asyncio, json, os, outrig, wait

        class Notes:
            """Keeps the program's notes.

            The rest of this docstring is not what agents are told."""

            def __init__(self):
                self.reads = 0

            def read(self):
                self.reads += 1
                return f"read {self.reads}"

            def __repr__(self):
                open("repr-ran", "w").close()
                return "Notes()"

        class Quiet:
            pass

        def refused(call):
            try:
                call()
            except Exception as e:
                return [type(e).__name__, str(e)]

        async def main():
            notes, early = Notes(), Notes()
            session = outrig.Session()
            session.inject("early", early)
            records = session.events()
            async with session:
                wait.raise_flag("entered")
                await wait.flag("bound")
                out = {"returned": session.inject("notes", notes)}
                session.inject("print", Quiet())
                out["refused"] = {
                    "duplicate": refused(lambda: session.inject("notes", Notes())),
                    "configured": refused(lambda: session.inject("fx", Notes())),
                    "identifier": refused(lambda: session.inject("not-a-name", Notes())),
                    "keyword": refused(lambda: session.inject("class", Notes())),
                    "taken": refused(lambda: session.inject("runtime", Notes())),
                    "dunder": refused(lambda: session.inject("__notes__", Notes())),
                    "non_str": refused(lambda: session.inject(b"notes", Notes())),
                    "serialize": refused(lambda: session.inject("other", Notes(), serialize=1)),
                }
                wait.raise_flag("injected")
                await wait.flag("used")
                await session.close_admission()
                out["closed"] = refused(lambda: session.inject("late", Notes()))[0]
            out["ended"] = refused(lambda: session.inject("later", Notes()))[0]
            out["reads"] = [notes.reads, early.reads]
            seen = [r for r in [r async for r in records] if isinstance(r, outrig.Event)]
            out["injected"] = [r.data for r in seen if r.type == "binding.injected"]
            out["hosted"] = sorted({(r.type, r.data["binding"], r.data["agent"])
                                    for r in seen if r.type.startswith("hosted.")})
            report = session.shutdown_report
            out["bindings"] = [list(report.bindings.names), report.bindings.group_empty]
            out["repr_ran"] = os.path.exists("repr-ran")
            print(json.dumps(out))

        asyncio.run(main())
        "#,
    );
    let program = bed
        .start("live.py", bed.config("", true), bed.sessions(), |p| p)
        .await;
    bed.raised("entered").await;
    let interpreter = interpreter(&program, 1);
    run_in(&bed, &interpreter, "a", "notes = 1", "a-bound").await;
    bed.raise("bound");
    bed.raised("injected").await;
    let out = |name: &str| bed.flag(name).to_str().unwrap().to_string();
    exec_in(
        &bed,
        &interpreter,
        "a",
        2,
        &format!(
            r#"
            import builtins, json, outrig
            with open({:?}, "w") as f:
                json.dump({{
                    "global": notes,
                    "via": outrig.bindings["notes"].read(),
                    "early": outrig.bindings["early"].read(),
                    "print": print is builtins.print,
                    "listed": [[b.name, b.type] for b in runtime.bindings.values()],
                }}, f)
            "#,
            out("a.json")
        ),
        "a-used",
    );
    bed.raised("a-used").await;
    run_in(
        &bed,
        &interpreter,
        "b",
        &format!(
            r#"
            import builtins, json, outrig, types

            def shadow(notes):
                return notes

            helper = types.ModuleType("helper")
            exec("import outrig\ndef reach():\n    return ['notes' in globals(), "
                 "outrig.bindings['notes'].read()]", helper.__dict__)
            seen = {{
                "global": type(notes).__name__,
                "read": notes.read(),
                "param": shadow(5),
                "module": helper.reach(),
                "print": print is builtins.print,
                "print_binding": type(outrig.bindings["print"]).__name__,
                "factory": type(fx.thread_name()).__name__,
            }}
            del notes
            seen["after_del"] = outrig.bindings["notes"].read()
            notes = None
            seen["after_none"] = [outrig.bindings["notes"].read(), "notes" in runtime.bindings,
                                  sorted(outrig.bindings)]
            with open({:?}, "w") as f:
                json.dump(seen, f)
            "#,
            out("b.json")
        ),
        "b-used",
    )
    .await;
    bed.raise("used");
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    let notes = "__main__.Notes";
    assert_eq!(
        written(&bed, "a.json"),
        serde_json::json!({
            "global": 1,
            "via": "read 1",
            "early": "read 1",
            "print": true,
            "listed": [
                ["fx", "outrig_fixture.Root"],
                ["early", notes],
                ["notes", notes],
                ["print", "__main__.Quiet"],
            ],
        })
    );
    assert_eq!(
        written(&bed, "b.json"),
        serde_json::json!({
            "global": "HostedRoot",
            "read": "read 2",
            "param": 5,
            "module": [false, "read 3"],
            "print": true,
            "print_binding": "HostedRoot",
            "factory": "str",
            "after_del": "read 4",
            "after_none": ["read 5", true, ["early", "fx", "notes", "print"]],
        })
    );
    let out = &ran.json()[0];
    assert_eq!(out["returned"], serde_json::Value::Null);
    let refused = |case: &str| out["refused"][case][0].as_str().unwrap().to_string();
    for case in [
        "duplicate",
        "configured",
        "identifier",
        "keyword",
        "taken",
        "dunder",
    ] {
        assert_eq!(refused(case), "ValueError", "{case}: {out}");
    }
    for case in ["non_str", "serialize"] {
        assert_eq!(refused(case), "TypeError", "{case}: {out}");
    }
    assert_eq!(
        (&out["closed"], &out["ended"]),
        (
            &serde_json::json!("RuntimeError"),
            &serde_json::json!("RuntimeError")
        )
    );
    assert_eq!(
        out["reads"],
        serde_json::json!([5, 1]),
        "one instance: {out}"
    );
    assert_eq!(
        out["injected"],
        serde_json::json!([
            {"binding": "early", "type": notes},
            {"binding": "notes", "type": notes},
            {"binding": "print", "type": "__main__.Quiet"},
        ])
    );
    let hosted = out["hosted"].as_array().unwrap();
    for agent in ["a", "b"] {
        for kind in ["hosted.received", "hosted.dispatched", "hosted.ended"] {
            assert!(
                hosted.contains(&serde_json::json!([kind, "notes", agent])),
                "{kind} of notes by {agent}: {hosted:?}"
            );
        }
    }
    assert!(hosted.contains(&serde_json::json!(["hosted.ended", "fx", "b"])));
    assert_eq!(out["bindings"], serde_json::json!([["fx"], true]));
    assert_eq!(out["repr_ran"], false, "describing the object ran its repr");
}

/// An injection replaces nothing the program or agent code bound. A program that imported an
/// `rpyc` of its own, of another version, before its session serves its live objects with the
/// copy the build carries and keeps its own: the same module, and the same `sys.path`, after. A
/// kernel whose code binds the object's name while the injection binds it keeps its own value,
/// and `outrig.bindings` reaches the object: here the binding happens in a `builtins.__getattr__`
/// that the injection's check of the builtins calls, between that check and the binding, as
/// agent code on the kernel's own thread could.
#[tokio::test]
async fn an_injection_replaces_nothing_the_program_or_agent_code_bound() {
    let bed = Bed::new();
    bed.write(
        "rpyc.py",
        r#"
        """The program's own RPyC: another version, which the serving code was not written for."""
        __version__ = (5, 3, 1)
        "#,
    );
    bed.write(
        "own.py",
        r#"
        import asyncio, json, os, sys, outrig, wait

        sys.path.insert(0, os.path.dirname(__file__))
        import rpyc

        class Notes:
            def read(self):
                return "read"

        async def main():
            path = list(sys.path)
            async with outrig.Session() as session:
                wait.raise_flag("entered")
                await wait.flag("hooked")
                session.inject("notes", Notes())
                wait.raise_flag("injected")
                await wait.flag("used")
            import rpyc as again
            print(json.dumps({
                "theirs": again is rpyc and sys.modules["rpyc"] is rpyc,
                "version": list(rpyc.__version__),
                "loaded": sorted(name for name in sys.modules if name.startswith("rpyc.")),
                "path": sys.path == path,
            }))

        asyncio.run(main())
        "#,
    );
    let program = bed
        .start("own.py", bed.config("", false), bed.sessions(), |p| p)
        .await;
    bed.raised("entered").await;
    let interpreter = interpreter(&program, 1);
    run_in(
        &bed,
        &interpreter,
        "a",
        r#"
        import builtins

        def taking(name, kernel=globals()):
            if name == "notes":
                del builtins.__getattr__
                kernel["notes"] = "mine"
            raise AttributeError(name)

        builtins.__getattr__ = taking
        "#,
        "a-hooked",
    )
    .await;
    bed.raise("hooked");
    bed.raised("injected").await;
    let out = bed.flag("a.json");
    exec_in(
        &bed,
        &interpreter,
        "a",
        2,
        &format!(
            r#"
            import json, outrig
            with open({:?}, "w") as f:
                json.dump({{
                    "global": notes if type(notes) is str else type(notes).__name__,
                    "via": outrig.bindings["notes"].read(),
                }}, f)
            "#,
            out.to_str().unwrap()
        ),
        "a-used",
    );
    bed.raised("a-used").await;
    bed.raise("used");
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(
        written(&bed, "a.json"),
        serde_json::json!({"global": "mine", "via": "read"})
    );
    assert_eq!(
        ran.json()[0],
        serde_json::json!({"theirs": true, "version": [5, 3, 1], "loaded": [], "path": true})
    );
}

/// A session entered while another thread of the program is importing an `rpyc` of its own leaves
/// that import alone: it finishes, with the program's module in `sys.modules`, and the copy the
/// build carries is imported beside it. Here the import waits inside its module's body until the
/// session has entered, or for ten seconds.
#[tokio::test]
async fn a_session_entered_while_the_program_imports_rpyc_leaves_that_import_alone() {
    let bed = Bed::new();
    bed.write(
        "gate.py",
        r#"
        import threading

        inside = threading.Event()
        go = threading.Event()
        "#,
    );
    bed.write(
        "rpyc.py",
        r#"
        """The program's own RPyC, whose import waits inside its body for the program."""
        import gate

        gate.inside.set()
        gate.go.wait(10)
        __version__ = (5, 3, 1)
        "#,
    );
    bed.write(
        "own.py",
        r#"
        import asyncio, json, os, sys, threading, outrig

        sys.path.insert(0, os.path.dirname(__file__))
        import gate

        imported = []

        def importing():
            try:
                import rpyc
                imported.append(rpyc)
            except Exception as e:
                imported.append(repr(e))

        async def main():
            thread = threading.Thread(target=importing)
            thread.start()
            gate.inside.wait(30)
            async with outrig.Session():
                copy = "_outrig_rpyc" in sys.modules
                gate.go.set()
                thread.join(30)
            rpyc, = imported
            print(json.dumps({
                "imported": rpyc if type(rpyc) is str else list(rpyc.__version__),
                "kept": sys.modules.get("rpyc") is rpyc,
                "copy": copy,
            }))

        asyncio.run(main())
        "#,
    );
    let program = bed
        .start("own.py", bed.config("", false), bed.sessions(), |p| p)
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(
        ran.json()[0],
        serde_json::json!({"imported": [5, 3, 1], "kept": true, "copy": true})
    );
}

/// A live object's calls run in the program, on threads that serve the kernels' connections and
/// never on its event loop: two kernels' calls overlap, unless it was injected with `serialize`;
/// and a call that runs a coroutine on the program's loop with `run_coroutine_threadsafe` returns
/// to its caller while a renewal task on that loop keeps ticking.
#[tokio::test]
async fn a_live_objects_calls_run_off_the_programs_loop() {
    let bed = Bed::new();
    bed.write(
        "loop.py",
        r#"
        import asyncio, json, threading, time, outrig, wait

        class Spans:
            """Records when each call ran."""

            def __init__(self):
                self.spans = []

            def hold(self):
                start = time.monotonic()
                time.sleep(0.5)
                self.spans.append((start, time.monotonic()))

        def overlapped(spans):
            (_, first_end), (second_start, _) = sorted(spans)
            return second_start < first_end

        class Lease:
            """Reads the program's loop."""

            def __init__(self, loop):
                self.loop, self.ticks = loop, 0

            def fetch(self):
                async def later():
                    await asyncio.sleep(0.3)
                    return self.ticks
                before = self.ticks
                after = asyncio.run_coroutine_threadsafe(later(), self.loop).result()
                return [before, after, threading.current_thread() is threading.main_thread()]

        async def main():
            lease = Lease(asyncio.get_running_loop())

            async def renew():
                while True:
                    lease.ticks += 1
                    await asyncio.sleep(0.02)

            renewing = asyncio.create_task(renew())
            free, turns = Spans(), Spans()
            async with outrig.Session() as session:
                session.inject("free", free)
                session.inject("turns", turns, serialize=True)
                session.inject("lease", lease)
                wait.raise_flag("injected")
                await wait.flag("held")
            renewing.cancel()
            print(json.dumps({"free": overlapped(free.spans), "turns": overlapped(turns.spans)}))

        asyncio.run(main())
        "#,
    );
    let program = bed
        .start("loop.py", bed.config("", false), bed.sessions(), |p| p)
        .await;
    bed.raised("injected").await;
    let interpreter = interpreter(&program, 1);
    run_in(&bed, &interpreter, "a", "pass", "a-open").await;
    run_in(&bed, &interpreter, "b", "pass", "b-open").await;
    for (id, binding) in [(2, "free"), (3, "turns")] {
        for agent in ["a", "b"] {
            let done = format!("{agent}-{binding}");
            exec_in(
                &bed,
                &interpreter,
                agent,
                id,
                &format!("{binding}.hold()"),
                &done,
            );
        }
        bed.raised(&format!("a-{binding}")).await;
        bed.raised(&format!("b-{binding}")).await;
    }
    let fetched = bed.flag("fetched.json");
    let fetch = format!(
        "import json\nwith open({:?}, 'w') as f:\n    json.dump(list(lease.fetch()), f)",
        fetched.to_str().unwrap()
    );
    exec_in(&bed, &interpreter, "a", 4, &fetch, "a-fetched");
    bed.raised("a-fetched").await;
    bed.raise("held");
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(
        ran.json()[0],
        serde_json::json!({"free": true, "turns": false})
    );
    let fetched = written(&bed, "fetched.json");
    let (before, after) = (fetched[0].as_u64().unwrap(), fetched[1].as_u64().unwrap());
    assert!(after > before, "the loop stood still: {fetched}");
    assert_eq!(fetched[2], false, "served on the program's main thread");
}

/// A live call still running when the session terminates cannot be ended by anything the engine
/// owns: its `hosted.ended` and its row in the report read `unknown`, still running; the report
/// names the call and reads not proven stopped, so the exit raises `ShutdownException`; the
/// program survives to read it, and the call finishing later records nothing further.
#[tokio::test]
async fn a_live_call_still_running_at_shutdown_is_not_proven_stopped() {
    let bed = Bed::new();
    bed.write(
        "slow.py",
        r#"
        import asyncio, json, time, outrig, wait

        class Slow:
            """Takes its time."""

            def nap(self, seconds):
                open("napping", "w").close()
                time.sleep(seconds)
                open("woke", "w").close()
                return "rested"

        async def main():
            session = outrig.Session(grace=0.2)
            try:
                async with session:
                    session.inject("slow", Slow())
                    wait.raise_flag("injected")
                    await wait.flag("napping")
                    assessed = await session.assess()
                    open("assessed.json", "w").write(json.dumps(assessed["hosted"]))
            except outrig.ShutdownException as e:
                print(json.dumps({
                    "verdict": e.report.verdict,
                    "reason": e.report.stopped.reason,
                    "hosted": [[c.binding, c.outcome, c.reason] for c in e.report.hosted],
                    "id": session.id,
                }), flush=True)
            await wait.flag("woke")
            time.sleep(0.5)
            print(json.dumps("survived"))

        asyncio.run(main())
        "#,
    );
    let config = bed.config("[events]\nmode = \"record\"\n", false);
    let program = bed.start("slow.py", config, bed.sessions(), |p| p).await;
    bed.raised("injected").await;
    let interpreter = interpreter(&program, 1);
    run_in(&bed, &interpreter, "a", "pass", "a-open").await;
    exec_in(&bed, &interpreter, "a", 2, "slow.nap(4)", "a-napped");
    let ran = bed.finish(program).await;
    let assessed = written(&bed, "assessed.json");
    assert!(
        assessed
            .as_array()
            .is_some_and(|calls| calls.iter().any(|call| call["binding"] == "slow"
                && call["live"] == true
                && call["dispatched"] == true)),
        "live call not in assessment: {assessed}"
    );
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    let lines = ran.json();
    let report = &lines[0];
    assert_eq!(report["verdict"], "not_proven_stopped", "{report}");
    let reason = report["reason"].as_str().unwrap();
    assert!(
        reason.contains("to the binding `slow` is still running in the host program"),
        "{reason}"
    );
    assert_eq!(
        report["hosted"],
        serde_json::json!([["slow", "unknown", "still_running"]])
    );
    assert_eq!(lines[1], "survived");
    let logs = bed
        .sessions
        .join(report["id"].as_str().unwrap())
        .join("logs");
    let records = crate::events::recorded(&logs);
    let ended = crate::events::of_kind(&records, "hosted.ended");
    let call = ended.last().expect("the call's end");
    assert_eq!(
        (&call["outcome"], &call["reason"]),
        (
            &serde_json::json!("unknown"),
            &serde_json::json!("still_running")
        )
    );
    let of_call = ended.iter().filter(|end| end["request"] == call["request"]);
    assert_eq!(of_call.count(), 1, "the call ended twice: {ended:?}");
    assert!(ran.exit.left_open().is_empty());
}

/// A program killed while a live call runs takes the call with it, at once: the engine shuts its
/// session down, the call is `unknown`, killed, and the execution waiting on it is told why
/// rather than left to the drain -- whether the program is killed inside its block, or in its
/// exit's wait for what still runs, under a grace of ten minutes.
#[tokio::test]
async fn a_program_killed_during_a_live_call_takes_the_call_with_it() {
    for how in ["call", "drain"] {
        let bed = Bed::new();
        bed.write(
            "killed.py",
            r#"
            import asyncio, json, os, outrig, sys, time, wait

            class Slow:
                """Holds a call past the test."""

                def hold(self):
                    wait.raise_flag("held")
                    time.sleep(120)

            async def closing(session):
                async for event in session.events():
                    if getattr(event, "type", None) == "session.state" and \
                            event.data["state"] == "closing":
                        wait.raise_flag("kill")

            async def main():
                session = outrig.Session(grace=600)
                watching = asyncio.create_task(closing(session))
                async with session:
                    session.inject("slow", Slow())
                    print(json.dumps({"pid": os.getpid()}), flush=True)
                    wait.raise_flag("injected")
                    await wait.flag("held")
                    if sys.argv[1] == "call":
                        wait.raise_flag("kill")
                        await wait.flag("never", timeout=120)

            asyncio.run(main())
            "#,
        );
        let program = bed
            .start("killed.py", bed.config("", false), bed.sessions(), |p| {
                p.args([how])
            })
            .await;
        bed.raised("injected").await;
        let interpreter = interpreter(&program, 1);
        crate::python::testing::within(interpreter.open("a"))
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let mut execution = interpreter
            .for_agent("a")
            .submit("slow.hold()")
            .unwrap_or_else(|e| panic!("{e}"));
        bed.raised("kill").await;
        nix::sys::signal::kill(printed_pid(&bed), nix::sys::signal::Signal::SIGKILL)
            .expect("kill the program");
        let outcome = tokio::time::timeout(std::time::Duration::from_secs(4), execution.outcome())
            .await
            .unwrap_or_else(|_| panic!("{how}: the execution was left waiting on the call"));
        let crate::python::host::Outcome::Error { traceback, .. } = &outcome else {
            panic!("{how}: {outcome:?}");
        };
        assert!(
            traceback.contains("the host program serving it has ended"),
            "{how}: {traceback}"
        );
        let ran = bed.finish(program).await;
        assert_eq!(ran.exit.code(), 137, "{how}: {}", ran.stderr);
        let [left] = ran.exit.left_open() else {
            panic!("{how}: {:?}", left_open(&ran.exit));
        };
        let crate::harness::SessionEnd::ShutDown(report) = &left.end else {
            panic!("{how}: {:?}", left_open(&ran.exit));
        };
        assert_eq!(report.stopped, crate::harness::Stopped::Proven, "{how}");
        let hosted: Vec<_> = report
            .hosted
            .iter()
            .map(|call| (call.binding.as_str(), call.outcome, call.reason))
            .collect();
        assert_eq!(
            hosted,
            [(
                "slow",
                crate::harness::event::HostedOutcome::Unknown,
                Some(crate::harness::event::HostedReason::Killed)
            )],
            "{how}"
        );
    }
}

/// Sessions a program enters in real containers, with a live podman.
#[cfg(feature = "e2e")]
mod e2e {
    use super::*;
    use crate::python::testing::{ALPINE, pull};

    /// The bed's configuration, its sessions run in alpine: `top` among the top-level keys,
    /// `tables` after the image's.
    fn in_alpine(bed: &Bed, top: &str, tables: &str, fixture: bool) -> crate::config::Config {
        bed.config(
            &format!(
                "default-image = \"alpine\"\n{top}\n[images.alpine]\nimage-name = {ALPINE:?}\n\
                 {tables}\n"
            ),
            fixture,
        )
    }

    /// The containers podman holds, running or not, labeled for the session `id`.
    fn containers_of(id: &str) -> String {
        let out = std::process::Command::new("podman")
            .args(["ps", "-a", "--format", "{{.Names}}", "--filter"])
            .arg(format!("label=org.outrig.session={id}"))
            .output()
            .expect("podman ps");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// The id of the one session directory under the bed's session root.
    fn only_session(bed: &Bed) -> String {
        let dirs = bed.session_dirs();
        assert_eq!(dirs.len(), 1, "{dirs:?}");
        dirs[0].file_name().unwrap().to_string_lossy().into_owned()
    }

    /// A session in a container stops proven, and leaves no container behind once the program's
    /// exit says so -- nothing to wait for afterward.
    #[tokio::test]
    async fn a_session_in_a_container_stops_and_leaves_nothing() {
        pull(ALPINE).await;
        let bed = Bed::new();
        bed.write(
            "plain.py",
            r#"
            import asyncio, json, outrig

            async def main():
                async with outrig.Session() as session:
                    pass
                print(json.dumps([session.id, session.shutdown_report.verdict]))

            asyncio.run(main())
            "#,
        );
        let program = bed
            .start(
                "plain.py",
                in_alpine(&bed, "", "", false),
                bed.in_containers(),
                |p| p,
            )
            .await;
        let ran = bed.finish(program).await;
        assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
        let line = &ran.json()[0];
        assert_eq!(line[1], "clean");
        assert_eq!(containers_of(line[0].as_str().unwrap()), "");
    }

    /// An image that cannot be had fails the entry: the program's `RuntimeError` names it, the
    /// body and `__aexit__` never run, and no container is left for the session.
    #[tokio::test]
    async fn a_bad_image_fails_entry_and_leaves_no_container() {
        let bed = Bed::new();
        bed.write(
            "bad.py",
            r#"
            import asyncio, json, outrig

            class Watched(outrig.Session):
                async def __aexit__(self, *exc):
                    print(json.dumps({"aexit": True}), flush=True)
                    return await super().__aexit__(*exc)

            async def main():
                try:
                    async with Watched():
                        print(json.dumps({"body": True}), flush=True)
                except RuntimeError as e:
                    print(json.dumps({"refused": str(e)}))

            asyncio.run(main())
            "#,
        );
        let config = bed.config(
            "default-image = \"absent\"\n\n[images.absent]\n\
             image-name = \"localhost/outrig-test-absent:none\"\n",
            false,
        );
        let program = bed
            .start("bad.py", config, bed.in_containers(), |p| p)
            .await;
        let ran = bed.finish(program).await;
        assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
        let lines = ran.json();
        assert_eq!(lines.len(), 1, "only the refusal: {}", ran.stdout);
        let refused = lines[0]["refused"].as_str().expect("refused");
        assert!(refused.contains("outrig-test-absent"), "{refused}");
        assert_eq!(containers_of(&only_session(&bed)), "");
        assert!(ran.exit.left_open().is_empty());
    }

    /// A program killed while its session's container starts -- as podman creates it, and once
    /// it runs and the interpreter is starting in it -- has the start interrupted, and no
    /// container is left for the session the moment the program's exit is reported.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_program_killed_while_its_container_starts_leaves_no_container() {
        pull(ALPINE).await;
        for at in [
            crate::harness::Step::Container,
            crate::harness::Step::Python,
        ] {
            let bed = Bed::new();
            bed.write(
                "dies.py",
                r#"
                import asyncio, json, os, outrig

                async def main():
                    print(json.dumps({"pid": os.getpid()}), flush=True)
                    async with outrig.Session():
                        print("entered", flush=True)

                asyncio.run(main())
                "#,
            );
            let sessions = Sessions {
                progress: Some(holding_at(&bed, at)),
                ..bed.in_containers()
            };
            let program = bed
                .start("dies.py", in_alpine(&bed, "", "", false), sessions, |p| p)
                .await;
            bed.raised("reached").await;
            let pid = printed_pid(&bed);
            nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL)
                .expect("kill the program");
            crate::python::testing::eventually(
                || (!std::path::Path::new(&format!("/proc/{pid}")).exists()).then_some(()),
                || format!("the reap of {pid}"),
            );
            bed.raise("go-on");
            let ran = bed.finish(program).await;
            assert_eq!(ran.exit.code(), 137, "{at:?}: {}", ran.stderr);
            let left = left_open(&ran.exit);
            assert_eq!(left.len(), 1, "{at:?}: {left:?}");
            assert_eq!(left[0].1, "not started: Proven", "{at:?}: {left:?}");
            assert_eq!(containers_of(&left[0].0), "", "{at:?}");
        }
    }

    /// The program's code, run in kernel `agent` of the session it numbered `handle`, writing
    /// what `expression` evaluates to into `name` in the bed, which the session mounts at its host
    /// path; returns it.
    async fn evaluated(
        bed: &Bed,
        program: &crate::harness::RunningProgram,
        handle: u64,
        agent: &str,
        expression: &str,
        name: &str,
    ) -> String {
        let out = bed.flag(&format!("{name}.out"));
        run_in(
            bed,
            &interpreter(program, handle),
            agent,
            &format!(
                "import os\nwith open({out:?}, 'w') as f:\n    f.write(str({expression}))",
                out = out.to_str().unwrap()
            ),
            name,
        )
        .await;
        std::fs::read_to_string(out).expect("what the kernel wrote")
    }

    /// What a session mounts, and where its kernels work, are the program's: the configured
    /// `[workspace]` is not mounted, and with no `cwd` a kernel works in the image's directory;
    /// with one, beside a factory binding, it works there, at its host path in a mount.
    #[tokio::test]
    async fn the_mounts_and_the_working_directory_are_the_programs() {
        pull(ALPINE).await;
        let bed = Bed::new();
        let workspace = bed.dir.join("ws");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(workspace.join("marker"), "here").unwrap();
        bed.write(
            "workspaces.py",
            r#"
            import asyncio, os, outrig, sys, wait

            async def main():
                scratch = outrig.Mount(os.getcwd(), access="read-write")
                cwd = sys.argv[1] if len(sys.argv) > 1 else None
                async with outrig.Session(mounts=[scratch], cwd=cwd):
                    wait.raise_flag("entered")
                    await wait.flag("looked")

            asyncio.run(main())
            "#,
        );
        let configured = format!(
            "[workspace]\nhost-path = {:?}\n",
            workspace.to_str().unwrap()
        );
        let cases: [(&str, crate::config::Config, Vec<String>); 2] = [
            (
                "configured",
                in_alpine(&bed, "", &configured, false),
                vec![],
            ),
            (
                "the program's, beside a binding",
                in_alpine(&bed, "", "", true),
                vec![workspace.to_str().unwrap().to_string()],
            ),
        ];
        for (case, config, args) in cases {
            let _ = std::fs::remove_file(bed.flag("entered"));
            let _ = std::fs::remove_file(bed.flag("looked"));
            let program = bed
                .start("workspaces.py", config, bed.in_containers(), |p| {
                    p.args(args)
                })
                .await;
            bed.raised("entered").await;
            let cwd = evaluated(
                &bed,
                &program,
                1,
                "a",
                "os.getcwd()",
                &format!("{case}-cwd"),
            )
            .await;
            let found = evaluated(
                &bed,
                &program,
                1,
                "b",
                "[p for p in ('/workspace/marker', os.path.join(os.getcwd(), 'marker')) \
                 if os.path.exists(p)]",
                &format!("{case}-marker"),
            )
            .await;
            bed.raise("looked");
            let ran = bed.finish(program).await;
            assert_eq!(ran.exit.code(), 0, "{case}: {}", ran.stderr);
            match case {
                "configured" => {
                    assert_eq!(cwd, "/", "{case}: the image's own working directory");
                    assert_eq!(found, "[]", "{case}");
                }
                _ => {
                    assert_eq!(cwd, workspace.to_str().unwrap(), "{case}");
                    assert!(
                        found.contains(workspace.join("marker").to_str().unwrap()),
                        "{found}"
                    );
                }
            }
        }
    }

    /// Two sessions entered at once each run in a container of their own, each kernel the test
    /// opens runs in its own, and both stop proven, leaving no container: the engine's
    /// process-wide state -- the reaper, the supervisor's thread, the container cleanup -- serves
    /// both.
    #[tokio::test]
    async fn two_sessions_run_in_containers_at_once() {
        pull(ALPINE).await;
        let bed = Bed::new();
        bed.write(
            "two.py",
            r#"
            import asyncio, json, os, outrig, wait

            async def held(name):
                scratch = outrig.Mount(os.getcwd(), access="read-write")
                async with outrig.Session(mounts=[scratch]) as session:
                    wait.raise_flag(f"{name}-entered")
                    await wait.flag("ran")
                return [session.id, session.shutdown_report.verdict]

            async def main():
                print(json.dumps(await asyncio.gather(held("one"), held("two"))))

            asyncio.run(main())
            "#,
        );
        let program = bed
            .start(
                "two.py",
                in_alpine(&bed, "", "", false),
                bed.in_containers(),
                |p| p,
            )
            .await;
        bed.raised("one-entered").await;
        bed.raised("two-entered").await;
        let first = evaluated(&bed, &program, 1, "a", "os.uname().nodename", "first").await;
        let second = evaluated(&bed, &program, 2, "b", "os.uname().nodename", "second").await;
        assert_ne!(first, second, "one container each");
        bed.raise("ran");
        let ran = bed.finish(program).await;
        assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
        for session in ran.json()[0].as_array().unwrap() {
            assert_eq!(session[1], "clean");
            assert_eq!(containers_of(session[0].as_str().unwrap()), "");
        }
    }

    /// A live call still running at a container session's end: shut down while it runs, the
    /// session is not proven stopped -- the call runs on in the program -- yet its container is
    /// gone; the program killed while it runs, the call is `unknown`, `killed`, and no container
    /// is left either.
    #[tokio::test]
    async fn a_live_call_at_the_end_leaves_no_container() {
        pull(ALPINE).await;
        for how in ["shutdown", "kill"] {
            let bed = Bed::new();
            bed.write(
                "held.py",
                r#"
                import asyncio, json, os, outrig, sys, time, wait

                class Slow:
                    """Holds a call until the program lets it go."""

                    def hold(self):
                        wait.raise_flag("held")
                        deadline = time.monotonic() + 60
                        while not os.path.exists("release") and time.monotonic() < deadline:
                            time.sleep(0.01)

                async def main():
                    raised = None
                    scratch = outrig.Mount(os.getcwd(), access="read-write")
                    session = outrig.Session(mounts=[scratch], grace=0)
                    try:
                        async with session:
                            session.inject("slow", Slow())
                            print(json.dumps({"pid": os.getpid(), "id": session.id}), flush=True)
                            wait.raise_flag("injected")
                            await wait.flag("held")
                            if sys.argv[1] == "kill":
                                wait.raise_flag("kill")
                                await wait.flag("never", timeout=120)
                    except outrig.ShutdownException:
                        raised = True
                    report = session.shutdown_report
                    hosted = [[c.agent, c.binding, c.outcome, c.reason] for c in report.hosted]
                    wait.raise_flag("release")
                    print(json.dumps([raised, report.verdict, hosted]), flush=True)

                asyncio.run(main())
                "#,
            );
            let program = bed
                .start(
                    "held.py",
                    in_alpine(&bed, "", "", false),
                    bed.in_containers(),
                    |p| p.args([how]),
                )
                .await;
            bed.raised("injected").await;
            let interpreter = interpreter(&program, 1);
            run_in(&bed, &interpreter, "a", "pass", "a-open").await;
            exec_in(&bed, &interpreter, "a", 2, "slow.hold()", "a-done");
            if how == "kill" {
                bed.raised("kill").await;
                nix::sys::signal::kill(printed_pid(&bed), nix::sys::signal::Signal::SIGKILL)
                    .expect("kill the program");
            }
            let ran = bed.finish(program).await;
            let lines = ran.json();
            let id = lines[0]["id"].as_str().expect("the session's id");
            assert_eq!(containers_of(id), "", "{how}");
            if how == "kill" {
                assert_eq!(ran.exit.code(), 137, "{how}: {}", ran.stderr);
                let [left] = ran.exit.left_open() else {
                    panic!("{how}: {:?}", left_open(&ran.exit));
                };
                let crate::harness::SessionEnd::ShutDown(report) = &left.end else {
                    panic!("{how}: {:?}", left_open(&ran.exit));
                };
                let hosted = serde_json::to_value(&report.hosted).expect("JSON");
                assert_eq!(hosted[0]["outcome"], "unknown", "{how}: {hosted}");
                assert_eq!(hosted[0]["reason"], "killed", "{how}: {hosted}");
            } else {
                assert_eq!(ran.exit.code(), 0, "{how}: {}", ran.stderr);
                assert_eq!(
                    lines[1],
                    serde_json::json!([
                        true,
                        "not_proven_stopped",
                        [["a", "slow", "unknown", "still_running"]]
                    ]),
                    "{how}"
                );
            }
        }
    }
}

/// A program's sidecar that asks for the workspace starts seeing the session's working directory
/// at its host path, `ro` or `rw` as it asks; asking with no `cwd`, or for `rw` of a directory the
/// session mounts read-only, fails the entry. `McpPolicy` refuses a budget out of range.
#[tokio::test]
async fn a_programs_sidecar_sees_its_working_directory() {
    let bed = Bed::new();
    let shared = bed.dir.join("shared");
    std::fs::create_dir(&shared).unwrap();
    bed.write(
        "workspace.py",
        r#"
        import asyncio, json, outrig

        def sidecar(name, workspace):
            return outrig.McpSidecar(name, "mcp-image", command=["fs-server"], workspace=workspace)

        async def entered(session):
            try:
                async with session:
                    return {name: o.outcome for name, o in session.mcp.items()}
            except RuntimeError as e:
                return str(e)

        def policy(**inputs):
            try:
                outrig.McpPolicy(**inputs)
                return "made"
            except (TypeError, ValueError) as e:
                return str(e)

        async def main():
            rw = outrig.Mount("shared", "read-write")
            print(json.dumps([
                await entered(outrig.Session(
                    mounts=[rw], cwd="shared", mcp=[sidecar("rw", "rw"), sidecar("ro", "ro")],
                )),
                await entered(outrig.Session(mounts=[rw], mcp=[sidecar("rw", "rw")])),
                await entered(outrig.Session(
                    mounts=["shared"], cwd="shared", mcp=[sidecar("rw", "rw")],
                )),
                policy(connect_budget_secs=-1),
                policy(connect_budget_secs=0),
                policy(connect_budget_secs=True),
                policy(reconnect_max=-1),
                policy(connect_budget_secs=30, reconnect_max=0),
            ]))

        asyncio.run(main())
        "#,
    );
    let placed = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&placed);
    let mut sessions = bed.sessions();
    sessions.mcp = Some(Arc::new(move |planned: &crate::harness::mcp::HostPlan| {
        if let crate::harness::mcp::HostPlan::Sidecar(spec) = planned {
            seen.lock().unwrap().push((**spec).clone());
        }
        Arc::new(crate::harness::mcp_placement::fake::Fake::default())
    }));
    let program = bed
        .start("workspace.py", bed.config("", false), sessions, |p| p)
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    let said = &ran.json()[0];
    assert_eq!(said[0], serde_json::json!({"rw": "ready", "ro": "ready"}));
    let said: Vec<&str> = said.as_array().unwrap()[1..]
        .iter()
        .map(|said| said.as_str().unwrap())
        .collect();
    assert!(said[0].contains("has no `cwd`"), "{}", said[0]);
    assert!(said[1].contains("mounts read-only"), "{}", said[1]);
    for refused in &said[2..4] {
        assert!(refused.contains("from 1 to 3600 seconds"), "{refused}");
    }
    assert!(said[4].contains("a number of seconds"), "{}", said[4]);
    assert!(said[5].contains("a count from 0"), "{}", said[5]);
    assert_eq!(said[6], "made");
    let placed = placed.lock().unwrap();
    for (name, access) in [
        ("mcp-rw", crate::config::MountAccess::ReadWrite),
        ("mcp-ro", crate::config::MountAccess::ReadOnly),
    ] {
        let spec = placed
            .iter()
            .find(|spec| spec.name == name)
            .unwrap_or_else(|| panic!("{name} was placed"));
        assert_eq!(spec.workspace, crate::config::SidecarWorkspaceAccess::None);
        let mounts: Vec<_> = spec
            .mounts
            .iter()
            .map(|mount| (mount.host.clone(), mount.container.clone(), mount.access))
            .collect();
        assert_eq!(mounts, [(shared.clone(), shared.clone(), access)], "{name}");
    }
}

/// A program declares MCP servers as data, its session places them -- fake placements here --
/// and `session.mcp` holds one outcome each, as the engine answered: one ready, one refused its
/// credential. No value of a `${VAR}` reaches the program, in an outcome, an event or the report.
#[tokio::test]
async fn a_program_declares_mcp_servers_and_reads_their_outcomes() {
    let bed = Bed::new();
    bed.write(
        "mcp.py",
        r#"
        import asyncio, json, outrig

        TOKEN = {"TOKEN": "${OUTRIG_TEST_MCP_PROGRAM_TOKEN}"}

        DECLARED = [
            outrig.McpSidecar("gh", "mcp-image", command=["gh-server"], env=TOKEN),
            outrig.McpCommand("leaky", ["fs-server"], env=TOKEN),
        ]

        async def main():
            session = outrig.Session(
                mcp=(declared for declared in DECLARED),
                mcp_policy=outrig.McpPolicy(connect_budget_secs=30),
                mcp_identity={"X-Fence": "fence-1"},
            )

            def refused(name):
                try:
                    session.inject(name, object())
                except ValueError as e:
                    return str(e)

            print(json.dumps(refused("gh")), flush=True)
            records = session.events()
            async with session:
                outcomes = {
                    name: [o.outcome, o.tools, o.cause and o.cause.placement]
                    for name, o in session.mcp.items()
                }
                print(json.dumps(outcomes), flush=True)
                print(json.dumps(repr(session.mcp["leaky"].cause)), flush=True)
                print(json.dumps(refused("leaky")), flush=True)
            seen = [record async for record in records]
            print(json.dumps([[r.type, r.data] for r in seen]), flush=True)
            report = session.shutdown_report
            print(json.dumps([[m.service, m.how, m.proven] for m in report.mcp_services]))

        asyncio.run(main())
        "#,
    );
    let mut sessions = bed.sessions();
    sessions.secrets = Some(Arc::new(|var: &str| {
        (var == "OUTRIG_TEST_MCP_PROGRAM_TOKEN").then(|| "sk-program-7a1e".to_string())
    }));
    sessions.mcp = Some(Arc::new(|_| {
        Arc::new(crate::harness::mcp_placement::fake::Fake::default())
    }));
    let program = bed
        .start("mcp.py", bed.config("", false), sessions, |p| p)
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    let lines = ran.json();
    // Declared through a generator, and reserved before entry and after.
    assert_eq!(lines[0], "the session already binds 'gh'");
    assert_eq!(
        lines[1],
        serde_json::json!({
            "gh": ["ready", 3, null],
            "leaky": ["misconfigured", null, "command"],
        })
    );
    assert_eq!(lines[3], "the session already binds 'leaky'");
    assert!(
        lines[2]
            .as_str()
            .unwrap()
            .contains("${OUTRIG_TEST_MCP_PROGRAM_TOKEN}"),
        "{}",
        lines[2]
    );
    assert_eq!(
        lines[5],
        serde_json::json!([["gh", "stopped", true], ["leaky", "not_started", true]])
    );
    assert!(
        !ran.stdout.contains("sk-program") && !ran.stderr.contains("sk-program"),
        "a value reached the program: {}",
        ran.stdout
    );
    assert!(ran.stdout.contains("mcp.service.started"), "{}", ran.stdout);
}

/// A program declares a URL server as `outrig.McpUrl`, whose fields reach the engine: a header
/// naming the program's identity header, and `trust="only"` with no anchor, are misconfigured; one
/// with its anchor as PEM bytes and a resolved header is tried at its URL until the budget. Fields
/// of the wrong type or value are refused as the class is made.
#[tokio::test]
async fn a_program_declares_a_url_server() {
    let key = rcgen::KeyPair::generate().expect("a key");
    let pem = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()])
        .expect("params")
        .self_signed(&key)
        .expect("a certificate")
        .pem();
    let bed = Bed::new();
    bed.write(
        "mcp.py",
        &r#"
        import asyncio, json, outrig

        PEM = PEM_TEXT.encode()
        URL = "http://127.0.0.1:9/mcp"

        def refused(make):
            try:
                make()
            except (TypeError, ValueError) as e:
                return type(e).__name__

        print(json.dumps([
            refused(lambda: outrig.McpUrl("x", URL, trust="maybe")),
            refused(lambda: outrig.McpUrl("x", URL, trust_anchor=5)),
            refused(lambda: outrig.McpUrl("x", 5)),
            refused(lambda: outrig.McpUrl("x", URL, allow_stateless="no")),
        ]), flush=True)

        async def main():
            session = outrig.Session(
                mcp=[
                    outrig.McpUrl("fenced", URL, headers={"x-fence": "mine"}),
                    outrig.McpUrl("pinned", URL, trust="only"),
                    outrig.McpUrl(
                        "anchored",
                        URL,
                        headers={"X-Token": "${OUTRIG_TEST_MCP_PROGRAM_TOKEN}"},
                        trust_anchor=PEM,
                        trust="only",
                        allow_stateless=False,
                    ),
                ],
                mcp_policy=outrig.McpPolicy(connect_budget_secs=1),
                mcp_identity={"X-Fence": "fence-1"},
            )
            async with session:
                print(json.dumps({
                    name: [o.outcome, o.cause.placement, o.cause.message]
                    for name, o in session.mcp.items()
                }), flush=True)

        asyncio.run(main())
        "#
        // One line, so the source keeps its indentation for the dedent.
        .replace("PEM_TEXT", &format!("{pem:?}")),
    );
    let mut sessions = bed.sessions();
    sessions.secrets = Some(Arc::new(|var: &str| {
        (var == "OUTRIG_TEST_MCP_PROGRAM_TOKEN").then(|| "sk-program-7a1e".to_string())
    }));
    let program = bed
        .start("mcp.py", bed.config("", false), sessions, |p| p)
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    let lines = ran.json();
    assert_eq!(
        lines[0],
        serde_json::json!(["ValueError", "TypeError", "TypeError", "TypeError"])
    );
    let outcome = |name: &str| (lines[1][name][0].clone(), lines[1][name][1].clone());
    let message = |name: &str| lines[1][name][2].as_str().unwrap_or_default().to_string();
    assert_eq!(
        outcome("fenced"),
        (serde_json::json!("misconfigured"), serde_json::json!("url"))
    );
    assert!(
        message("fenced").contains("identity headers"),
        "{}",
        message("fenced")
    );
    assert_eq!(
        outcome("pinned"),
        (serde_json::json!("misconfigured"), serde_json::json!("url"))
    );
    assert!(
        message("pinned").contains("names none"),
        "{}",
        message("pinned")
    );
    assert_eq!(
        outcome("anchored"),
        (serde_json::json!("unavailable"), serde_json::json!("url"))
    );
    assert!(
        message("anchored").contains("Connection refused"),
        "{}",
        message("anchored")
    );
    assert!(
        !ran.stdout.contains("sk-program") && !ran.stderr.contains("sk-program"),
        "a value reached the program: {}",
        ran.stdout
    );
}

#[tokio::test]
async fn a_host_program_receives_and_answers_typed_questions() {
    let bed = Bed::new();
    bed.write(
        "questions.py",
        r#"
        import asyncio, outrig, json, wait
        async def main():
            async with outrig.Session() as session:
                wait.raise_flag('session-ready')
                questions = [await session.questions.receive() for _ in range(3)]
                assert len({q.id for q in questions}) == 3
                for n in (2, 1, 0):
                    q = questions[n]
                    assert q.asker == 'asker'
                    if n == 0:
                        assert q.body.context.description == 'longer background'
                        ref = q.body.context.references[0]
                        assert (ref.path, ref.line, ref.end_line) == ('src/parser.rs', 12, 18)
                        await q.answer(outrig.Answer(text='hello'))
                    elif n == 1:
                        try: await q.answer(outrig.Answer(choices=['missing']))
                        except RuntimeError: pass
                        else: raise AssertionError('invalid answer accepted')
                        assert not q.closed
                        await q.answer(outrig.Answer(choices=['b']))
                    else: await q.answer(outrig.Answer(choices=['b', 'a'], text='also'))
                await wait.flag('agent-done')
                print(json.dumps({'answered': [q.closed for q in questions]}))
        asyncio.run(main())
    "#,
    );
    let program = bed
        .start("questions.py", bed.config("", false), bed.sessions(), |p| p)
        .await;
    bed.raised("session-ready").await;
    let interpreter = interpreter(&program, 1);
    run_in(&bed, &interpreter, "asker", r#"
        import outrig
        hs = [runtime.ask(q) for q in [outrig.Question('free', context=outrig.QuestionContext(description='longer background', references=[outrig.QuestionReference('src/parser.rs', line=12, end_line=18)])), outrig.Question('single', choices=['a', 'b'], other=False), outrig.Question('multi', choices=['a', 'b'], multiple=True)]]
        answers = [await h for h in hs]
        assert answers[0].text == 'hello'
        assert answers[1].choices == ['b']
        assert answers[2].choices == ['a', 'b'] and answers[2].text == 'also'
    "#, "agent-done").await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(
        ran.json()[0]["answered"],
        serde_json::json!([true, true, true])
    );
}

/// The Python owner gets the same stamped, empty roster and loop list a Rust owner reads from a
/// new session without a primary; requesting the hook does not invent an application result.
#[tokio::test]
async fn python_owner_reads_advisory_assessment() {
    let bed = Bed::new();
    bed.write(
        "assesses.py",
        r#"
        import asyncio, json, outrig

        async def main():
            async with outrig.Session() as session:
                first = await session.assess()
                second = await session.assess(hook=True, deadline=0.25)
                print(json.dumps([first, second]), flush=True)

        asyncio.run(main())
        "#,
    );
    let program = bed
        .start("assesses.py", bed.config("", false), bed.sessions(), |p| p)
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    let read = &ran.json()[0];
    let rows = read.as_array().expect("assessments");
    for row in rows {
        assert_eq!(row["roster"]["agents"], serde_json::json!([]));
        assert_eq!(row["loops"], serde_json::json!([]));
        assert_eq!(row["slots"], serde_json::json!([]));
        assert_eq!(row["live_objects"], serde_json::json!([]));
        assert!(row["sequence"].as_u64().is_some());
        assert!(row["at"].as_f64().is_some());
    }
    assert!(rows[1]["sequence"].as_u64() > rows[0]["sequence"].as_u64());
}

/// An idle live object is still a known writer in a Python owner's assessment.
#[tokio::test]
async fn assessment_names_an_idle_live_object() {
    let bed = Bed::new();
    bed.write(
        "live-assess.py",
        r#"
        import asyncio, json, outrig
        async def main():
            session = outrig.Session()
            session.inject("store", object())
            async with session:
                print(json.dumps((await session.assess())["live_objects"]))
        asyncio.run(main())
        "#,
    );
    let program = bed
        .start(
            "live-assess.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json(), [serde_json::json!(["store"])]);
}

#[tokio::test]
async fn python_owner_stages_and_reads_immutable_packages() {
    let bed = Bed::new();
    bed.write(
        "storage.py",
        r#"
        import asyncio, json, outrig
        class Storage:
            def __init__(self): self.packages = {}
            def stage(self, identity, package):
                assert package.manifest['identity'] == identity
                try:
                    package.manifest['version'] = 9
                except TypeError: pass
                else: raise AssertionError('mutable manifest')
                try:
                    package.histories = {}
                except TypeError: pass
                else: raise AssertionError('mutable package')
                self.packages[identity] = package
            def read(self, identity): return self.packages.get(identity)
        async def main():
            store = Storage()
            async with outrig.Session(storage=store) as session:
                result = await session.save(prepare=False)
                assert result['status'] == 'staged', result
                package = await session.read_package(result['identity'])
                assert dict(package.manifest) == dict(store.packages[result['identity']].manifest)
                assert len(package.files) == 0
                assert len(package.histories) == 0
                assert await session.read_package('missing') is None
                print(json.dumps(result))
        asyncio.run(main())
    "#,
    );
    let program = bed
        .start("storage.py", bed.config("", false), bed.sessions(), |p| p)
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json()[0]["status"], "staged");
}

#[tokio::test]
async fn python_owner_receives_separate_staged_and_committed_outcomes() {
    let bed = Bed::new();
    bed.write(
        "publish.py",
        r#"
        import asyncio, json, outrig
        class Storage:
            def __init__(self):
                self.packages = {}
                self.latest = None
            def stage(self, identity, package): self.packages[identity] = package
            def read(self, identity): return self.packages.get(identity)
            def publish(self, checkpoint, package):
                assert package.manifest['identity'] in self.packages
                if self.latest and self.latest['sequence'] > checkpoint['sequence']:
                    return False
                self.latest = checkpoint
                return True
            def acknowledged(self, checkpoint): return self.latest == checkpoint
        async def main():
            async with outrig.Session(storage=Storage()) as session:
                first = await session.save(prepare=False)
                assert first['status'] == 'staged', first
                committed = await first.publication
                assert committed['status'] == 'committed', committed
                assert committed['checkpoint'] == first['checkpoint']
                second = await session.save(prepare=False)
                assert second['checkpoint']['sequence'] == first['checkpoint']['sequence'] + 1
                assert (await second.publication)['status'] == 'committed'
                print(json.dumps([first['checkpoint'], second['checkpoint']]))
        asyncio.run(main())
    "#,
    );
    let program = bed
        .start("publish.py", bed.config("", false), bed.sessions(), |p| p)
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json().len(), 1);
}

#[tokio::test]
async fn publication_future_survives_an_immediate_python_context_exit() {
    let bed = Bed::new();
    bed.write(
        "immediate-exit.py",
        r#"
        import asyncio, json, outrig
        class Storage:
            def __init__(self): self.packages = {}
            def stage(self, identity, package): self.packages[identity] = package
            def read(self, identity): return self.packages.get(identity)
            def publish(self, checkpoint, package): return True
            def acknowledged(self, checkpoint): return True
        async def main():
            async with outrig.Session(storage=Storage()) as session:
                saved = await session.save(prepare=False)
            outcome = await saved.publication
            assert outcome['status'] in ('committed', 'uncertain'), outcome
            assert outcome['checkpoint'] == saved['checkpoint']
            print(json.dumps(outcome['status']))
        asyncio.run(main())
    "#,
    );
    let program = bed
        .start(
            "immediate-exit.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert!(matches!(
        ran.json()[0].as_str(),
        Some("committed" | "uncertain")
    ));
}

#[tokio::test]
async fn python_owner_sleeps_only_after_publication_and_reports_stopping() {
    let bed = Bed::new();
    bed.write(
        "sleep.py",
        r#"
        import asyncio, json, outrig
        class Storage:
            def __init__(self): self.packages = {}
            def stage(self, identity, package): self.packages[identity] = package
            def read(self, identity): return self.packages.get(identity)
            def publish(self, checkpoint, package): return True
            def acknowledged(self, checkpoint): return True
        async def main():
            async with outrig.Session(storage=Storage()) as session:
                result = await session.sleep(prepare=False)
                assert result['state'] == 'committed', result
                assert result['publication']['status'] == 'committed'
                assert result['report'].stopped.state == 'proven'
                assert result['report'].continuation['checkpoint'] == result['checkpoint']
                print(json.dumps({'status': result['state'],
                                  'stop': result['report'].stopped.state}))
        asyncio.run(main())
    "#,
    );
    let program = bed
        .start("sleep.py", bed.config("", false), bed.sessions(), |p| p)
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(
        ran.json(),
        [serde_json::json!({"status": "committed", "stop": "proven"})]
    );
}

#[tokio::test]
async fn python_sleep_preserves_cancellation_through_committed_reply_and_shutdown() {
    let bed = Bed::new();
    bed.write(
        "cancel-sleep.py",
        r#"
        import asyncio, json, outrig, outrig._host as host
        class Storage:
            def __init__(self): self.packages = {}
            def stage(self, identity, package): self.packages[identity] = package
            def read(self, identity): return self.packages.get(identity)
            def publish(self, checkpoint, package): return True
            def acknowledged(self, checkpoint): return True
        async def one(window):
            session = outrig.Session(storage=Storage())
            original = host._connection.post
            loop = asyncio.get_running_loop()
            target = []
            def post(kind, **fields):
                reply = original(kind, **fields)
                if window == 'reply' and kind == 'session.sleep':
                    reply.add_done_callback(lambda _: loop.call_soon_threadsafe(target[0].cancel))
                if window == 'shutdown' and kind == 'session.shutdown':
                    loop.call_soon(target[0].cancel)
                return reply
            async with session:
                host._connection.post = post
                try:
                    task = asyncio.create_task(session.sleep(prepare=False))
                    target.append(task)
                    try: await task
                    except asyncio.CancelledError: pass
                    else: raise AssertionError(f'{window} did not propagate cancellation')
                    assert session.shutdown_report.stopped.state == 'proven'
                finally: host._connection.post = original
            return window
        async def main():
            assert [await one('reply'), await one('shutdown')] == ['reply', 'shutdown']
            async with outrig.Session(storage=Storage()) as session:
                try:
                    async with asyncio.timeout(0.05):
                        await session.sleep(prepare=False)
                except TimeoutError:
                    assert session.last_sleep_outcome['state'] == 'not_staged'
                else: raise AssertionError('the sleep ignored the timeout')
            print(json.dumps('cancellation propagated after cleanup'))
        asyncio.run(main())
    "#,
    );
    let program = bed
        .start(
            "cancel-sleep.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(
        ran.json(),
        [serde_json::json!("cancellation propagated after cleanup")]
    );
}

#[tokio::test]
async fn python_owner_can_continue_after_a_failed_sleep_and_retry_a_save() {
    let bed = Bed::new();
    bed.write(
        "retry-sleep.py",
        r#"
        import asyncio, json, outrig
        class Storage:
            def __init__(self): self.packages = {}; self.fixed = False
            def stage(self, identity, package): self.packages[identity] = package
            def read(self, identity): return self.packages.get(identity)
            def publish(self, checkpoint, package):
                if not self.fixed: return {'status': 'failed', 'cause': 'disk unavailable'}
                return True
            def acknowledged(self, checkpoint): return self.fixed
        async def main():
            store = Storage()
            async with outrig.Session(storage=store) as session:
                failed = await session.sleep(prepare=False)
                assert failed['state'] == 'paused', failed
                assert failed['publication']['status'] == 'failed', failed
                assert await session.continue_sleep() == []
                store.fixed = True
                saved = await session.save(prepare=False)
                assert (await saved.publication)['status'] == 'committed'
                print(json.dumps([failed['state'], saved['checkpoint']['sequence']]))
        asyncio.run(main())
    "#,
    );
    let program = bed
        .start(
            "retry-sleep.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json(), [serde_json::json!(["paused", 2])]);
}

/// A cut that stages and then cannot release -- its sidecar's thaw fails -- keeps `staged`
/// and its checkpoint, but was never handed to the adapter: the Python owner sees
/// `publishing` false and `.publication` `None`, rather than a future for a publication the
/// engine never started.
#[tokio::test]
async fn a_cut_staged_before_its_release_failed_has_no_publication() {
    let bed = Bed::new();
    let shared = bed.dir.join("shared");
    std::fs::create_dir(&shared).unwrap();
    bed.write(
        "unreleased.py",
        r#"
        import asyncio, json, outrig, wait
        class Storage:
            def __init__(self): self.packages = {}; self.published = []
            def stage(self, identity, package): self.packages[identity] = package
            def read(self, identity): return self.packages.get(identity)
            def publish(self, checkpoint, package):
                self.published.append(checkpoint)
                return True
            def acknowledged(self, checkpoint): return checkpoint in self.published
        async def main():
            store = Storage()
            writer = outrig.McpSidecar("writer", "mcp-image", command=["fs-server"], workspace="rw")
            async with outrig.Session(storage=store, mounts=[outrig.Mount("shared", "read-write")],
                                      cwd="shared", mcp=[writer]) as session:
                wait.raise_flag('entered')
                await wait.flag('selected')
                saved = await session.save(prepare=False)
                print(json.dumps([saved['status'], saved['staged'], saved['publishing'],
                                  saved['identity'] in store.packages, saved.publication is None,
                                  store.published]))
        asyncio.run(main())
    "#,
    );
    let fake = Arc::new(crate::harness::mcp_placement::fake::Fake::default());
    fake.fail_thaw("test thaw failure");
    let mut sessions = Sessions {
        no_children: true,
        ..bed.sessions()
    };
    let placed = Arc::clone(&fake);
    sessions.mcp = Some(Arc::new(move |_: &crate::harness::mcp::HostPlan| {
        Arc::clone(&placed) as Arc<dyn crate::harness::mcp_placement::Placement>
    }));
    let program = bed
        .start("unreleased.py", bed.config("", false), sessions, |p| p)
        .await;
    bed.raised("entered").await;
    let interpreter = interpreter(&program, 1);
    let file = shared.join("selected.txt");
    let worker = interpreter.for_agent(crate::python::host::PRIMARY);
    crate::python::testing::within(worker.open(crate::python::host::PRIMARY))
        .await
        .unwrap();
    let mut execution = worker
        .submit(&format!(
            "from pathlib import Path\nPath({file:?}).write_text('kept')\n\
             runtime.continuation.designate(paths=[{file:?}])"
        ))
        .unwrap();
    let outcome = crate::python::testing::within(execution.outcome()).await;
    assert!(
        matches!(outcome, crate::python::host::Outcome::Ok(_)),
        "{outcome:?}"
    );
    bed.raise("selected");
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(
        ran.json(),
        [serde_json::json!(["failed", true, false, true, true, []])]
    );
}

#[tokio::test]
async fn storage_ack_during_owner_shutdown_reaches_the_publication_waiter() {
    let bed = Bed::new();
    bed.write(
        "ack-during-shutdown.py",
        r#"
        import asyncio, json, outrig
        class Storage:
            def __init__(self):
                self.packages = {}
                self.entered, self.release = asyncio.Event(), asyncio.Event()
            def stage(self, identity, package): self.packages[identity] = package
            def read(self, identity): return self.packages.get(identity)
            async def publish(self, checkpoint, package):
                self.entered.set()
                await self.release.wait()
                return True
            def acknowledged(self, checkpoint): return self.release.is_set()
        async def main():
            store = Storage()
            async with outrig.Session(storage=store) as session:
                saved = await session.save(prepare=False)
                await store.entered.wait()
                async def finish():
                    await asyncio.sleep(0.2)
                    store.release.set()
                later = asyncio.create_task(finish())
            await later
            report = session.shutdown_report
            assert len(report.publications) == 1, report
            assert report.publications[0]['status'] == 'committed', report
            assert report.continuation['checkpoint'] == saved['checkpoint']
            print(json.dumps(report.publications[0]['status']))
        asyncio.run(main())
    "#,
    );
    let program = bed
        .start(
            "ack-during-shutdown.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json(), [serde_json::json!("committed")]);
}

#[tokio::test]
async fn owner_shutdown_bounds_a_save_publication_even_with_a_python_waiter() {
    let bed = Bed::new();
    bed.write(
        "close-save.py",
        r#"
        import asyncio, json, outrig
        class Storage:
            def __init__(self): self.packages = {}; self.entered = asyncio.Event()
            def stage(self, identity, package): self.packages[identity] = package
            def read(self, identity): return self.packages.get(identity)
            async def publish(self, checkpoint, package):
                self.entered.set()
                await asyncio.Event().wait()
            def acknowledged(self, checkpoint): return False
        async def main():
            store = Storage()
            async with outrig.Session(storage=store) as session:
                saved = await session.save(prepare=False, deadline=60)
                await store.entered.wait()
                assert saved['status'] == 'staged'
            report = session.shutdown_report
            assert len(report.publications) == 1, report
            assert report.publications[0]['status'] == 'uncertain', report
            assert report.verdict == 'stopped_with_unknown', report
            print(json.dumps(report.publications[0]['status']))
        asyncio.run(main())
    "#,
    );
    let program = bed
        .start(
            "close-save.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json(), [serde_json::json!("uncertain")]);
}

#[tokio::test]
async fn owner_close_interrupts_a_sleep_waiting_for_publication_acknowledgement() {
    let bed = Bed::new();
    bed.write(
        "close-sleep.py",
        r#"
        import asyncio, json, outrig
        class Storage:
            def __init__(self): self.packages = {}; self.entered = asyncio.Event()
            def stage(self, identity, package): self.packages[identity] = package
            def read(self, identity): return self.packages.get(identity)
            async def publish(self, checkpoint, package):
                self.entered.set()
                await asyncio.Event().wait()
            def acknowledged(self, checkpoint): return False
        async def main():
            store = Storage()
            async with outrig.Session(storage=store) as session:
                sleeping = asyncio.create_task(session.sleep(prepare=False, deadline=60))
                await store.entered.wait()
                await session.close_admission()
                result = await asyncio.wait_for(sleeping, 5)
                assert result['state'] == 'paused', result
                assert result['publication']['status'] == 'uncertain'
            assert len(session.shutdown_report.publications) == 1
            assert session.shutdown_report.publications[0]['status'] == 'uncertain'
            print(json.dumps({'stop': session.shutdown_report.stopped.state,
                              'last': session.shutdown_report.continuation}))
        asyncio.run(main())
    "#,
    );
    let program = bed
        .start(
            "close-sleep.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(
        ran.json(),
        [serde_json::json!({"stop": "proven", "last": null})]
    );
}

#[tokio::test]
async fn a_live_call_at_the_cut_is_named_without_cancelling_or_replaying_it() {
    let bed = Bed::new();
    bed.write(
        "save-live.py",
        r#"
        import asyncio, json, time, outrig, wait
        class Slow:
            def nap(self):
                open('napping', 'w').close()
                time.sleep(2)
                open('woke', 'w').close()
                return 'finished once'
        class Storage:
            def stage(self, identity, package):
                receipts = [r for r in package.manifest['uncertainty']
                            if r.get('binding') == 'slow' and r.get('live')]
                assert len(receipts) == 1, receipts
                receipt = receipts[0]
                assert receipt['disposition'] == 'uncertain', receipt
                assert receipt['execid'] is not None, receipt
                assert 'arguments' in receipt and 'invocation' in receipt, receipt
                assert 'nap' in (receipt.get('member') or receipt.get('target') or ''), receipt
            def read(self, identity): return None
        async def main():
            async with outrig.Session(storage=Storage()) as session:
                session.inject('slow', Slow())
                wait.raise_flag('injected')
                await wait.flag('napping')
                refused = await session.save(prepare=False, deadline=0.2)
                assert refused['status'] == 'refused', refused
                assert any('slow.nap' in why for why in refused['blockers']), refused
                degraded = await session.save(prepare=False, deadline=0.5, allow_degraded=True)
                assert degraded['status'] == 'degraded', degraded
                assert any('slow.nap' in why for why in degraded['blockers']), degraded
                await wait.flag('woke')
                print(json.dumps([refused, degraded]))
        asyncio.run(main())
    "#,
    );
    let program = bed
        .start("save-live.py", bed.config("", false), bed.sessions(), |p| p)
        .await;
    bed.raised("injected").await;
    let interpreter = interpreter(&program, 1);
    run_in(&bed, &interpreter, "a", "import asyncio\nheld_for_save = asyncio.create_task(asyncio.to_thread(lambda: slow.nap()))", "launched").await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json()[0][0]["status"], "refused");
    assert_eq!(ran.json()[0][1]["status"], "degraded");
}

#[tokio::test]
async fn python_storage_reads_back_fifty_five_mebibytes_of_binary_bytes() {
    let bed = Bed::new();
    let directory = bed.dir.to_str().unwrap();
    bed.write("binary-storage.py", &format!(r#"
        import asyncio, json, outrig, wait
        from outrig._host import _validate_storage_package
        class Storage:
            def __init__(self): self.packages = {{}}
            def stage(self, identity, package):
                contents = next(iter(package.files.values()))
                assert len(contents) == 55 * 1024 * 1024
                assert contents == b'\xff' * len(contents)
                # A too-small transport must be rejected before user storage is called.
                try: _validate_storage_package(package, limit=128)
                except ValueError: pass
                else: raise AssertionError('accepted an unreadable package')
                self.packages[identity] = package
            def read(self, identity): return self.packages.get(identity)
        async def main():
            store = Storage()
            async with outrig.Session(storage=store, mounts=[outrig.Mount({directory:?}, 'read-write')], cwd={directory:?}) as session:
                wait.raise_flag('entered')
                await wait.flag('selected')
                outcome = await session.save(prepare=False, deadline=60)
                assert outcome['status'] == 'staged', outcome
                package = await session.read_package(outcome['identity'])
                assert package.files == store.packages[outcome['identity']].files
                print(json.dumps(['round-trip', len(next(iter(package.files.values())))]))
        asyncio.run(main())
    "#));
    let program = bed
        .start(
            "binary-storage.py",
            bed.config("", false),
            Sessions {
                no_children: true,
                ..bed.sessions()
            },
            |p| p,
        )
        .await;
    bed.raised("entered").await;
    let interpreter = interpreter(&program, 1);
    let file = bed.dir.join("binary.bin");
    let worker = interpreter.for_agent(crate::python::host::PRIMARY);
    crate::python::testing::within(worker.open(crate::python::host::PRIMARY))
        .await
        .unwrap();
    let mut execution = worker.submit(&format!("from pathlib import Path\nPath({file:?}).write_bytes(b'\\xff' * (55 * 1024 * 1024))\nruntime.continuation.designate(paths=[{file:?}])")).unwrap();
    let outcome = crate::python::testing::within(execution.outcome()).await;
    assert!(
        matches!(outcome, crate::python::host::Outcome::Ok(_)),
        "{outcome:?}"
    );
    bed.raise("selected");
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(
        ran.json()[0],
        serde_json::json!(["round-trip", 55 * 1024 * 1024])
    );
}

/// An object injected while a selected-file save holds the interpreter binds once the cut
/// releases, and its wait never holds up the storage reply the save is waiting on.
#[tokio::test]
async fn an_injection_during_a_held_cut_does_not_hold_up_its_storage_reply() {
    let bed = Bed::new();
    let directory = bed.dir.to_str().unwrap();
    bed.write("inject-at-stage.py", &format!(r#"
        import asyncio, json, threading, outrig, wait
        class Notes:
            """Notes."""
        async def main():
            seen = threading.Event()
            injected = []
            async def watch(records):
                async for record in records:
                    if record.type == 'binding.injected':
                        seen.set()
            class Storage:
                def stage(self, identity, package):
                    # The cut holds the interpreter while this runs: the engine takes the
                    # injection now, and binds it once the cut releases.
                    injecting.start()
                    assert seen.wait(10), 'the injection never reached the engine'
                def read(self, identity): return None
            async with outrig.Session(storage=Storage(), mounts=[outrig.Mount({directory:?}, 'read-write')], cwd={directory:?}) as session:
                injecting = threading.Thread(target=lambda: injected.append(session.inject('notes', Notes())))
                watcher = asyncio.create_task(watch(session.events()))
                wait.raise_flag('entered')
                await wait.flag('selected')
                outcome = await session.save(prepare=False, deadline=5)
                await asyncio.to_thread(injecting.join, 10)
                watcher.cancel()
                print(json.dumps([outcome['status'], outcome['blockers'], injected]))
        asyncio.run(main())
    "#));
    let program = bed
        .start(
            "inject-at-stage.py",
            bed.config("", false),
            Sessions {
                no_children: true,
                ..bed.sessions()
            },
            |p| p,
        )
        .await;
    bed.raised("entered").await;
    let interpreter = interpreter(&program, 1);
    let file = bed.dir.join("selected.txt");
    let worker = interpreter.for_agent(crate::python::host::PRIMARY);
    crate::python::testing::within(worker.open(crate::python::host::PRIMARY))
        .await
        .unwrap();
    let mut execution = worker.submit(&format!("from pathlib import Path\nPath({file:?}).write_text('kept')\nruntime.continuation.designate(paths=[{file:?}])")).unwrap();
    let outcome = crate::python::testing::within(execution.outcome()).await;
    assert!(
        matches!(outcome, crate::python::host::Outcome::Ok(_)),
        "{outcome:?}"
    );
    bed.raise("selected");
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(
        ran.json()[0],
        serde_json::json!(["staged", [], [null]]),
        "the save waited on the injection's bind"
    );
}

#[tokio::test]
async fn python_storage_rejects_unreadable_packages_before_calling_stage() {
    let bed = Bed::new();
    bed.write(
        "limited-storage.py",
        r#"
        import asyncio, json, outrig
        import outrig._host as host
        validate = host._validate_storage_package
        host._validate_storage_package = lambda package: validate(package, limit=128)
        class Storage:
            called = False
            def stage(self, identity, package): self.called = True
            def read(self, identity): return None
        async def main():
            store = Storage()
            async with outrig.Session(storage=store) as session:
                outcome = await session.save(prepare=False)
                assert outcome['status'] == 'failed', outcome
                assert any('transport limit' in why for why in outcome['blockers']), outcome
                assert not store.called, 'storage was called before read-back validation'
                print(json.dumps(outcome['status']))
        asyncio.run(main())
    "#,
    );
    let program = bed
        .start(
            "limited-storage.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json()[0], "failed");
}

#[tokio::test]
async fn a_fresh_python_adapter_reads_a_json_persisted_package_mapping() {
    let bed = Bed::new();
    bed.write("persisted-package.py", r#"
        import asyncio, collections, json, pathlib, outrig
        class Store:
            def stage(self, identity, package):
                pathlib.Path('package.json').write_text(json.dumps(package.to_dict()))
            def read(self, identity): raise AssertionError('writer adapter read unexpectedly')
        class Reader:
            def stage(self, identity, package): raise AssertionError('reader adapter staged unexpectedly')
            def read(self, identity):
                return json.loads(pathlib.Path('package.json').read_text(), object_pairs_hook=collections.OrderedDict)
        async def main():
            async with outrig.Session(storage=Store()) as session:
                outcome = await session.save(prepare=False)
                assert outcome['staged'] is True, outcome
                identity = outcome['identity']
            async with outrig.Session(storage=Reader()) as fresh:
                package = await fresh.read_package(identity)
                assert package.manifest['identity'] == identity
                try: package.manifest['identity'] = 'changed'
                except TypeError: pass
                else: raise AssertionError('persisted mapping remained mutable')
                print(json.dumps(package.to_dict()['manifest']['version']))
        asyncio.run(main())
    "#);
    let program = bed
        .start(
            "persisted-package.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json()[0], 1);
}

#[tokio::test]
async fn self_cancelled_storage_callbacks_reply_promptly_for_stage_and_read() {
    let bed = Bed::new();
    bed.write("cancel-storage.py", r#"
        import asyncio, json, outrig
        class Store:
            async def stage(self, identity, package): raise asyncio.CancelledError()
            async def read(self, identity): raise asyncio.CancelledError()
        async def main():
            async with outrig.Session(storage=Store()) as session:
                outcome = await asyncio.wait_for(session.save(prepare=False, deadline=10), timeout=2)
                assert outcome['status'] == 'failed' and not outcome['staged'], outcome
                assert any('cancelled itself' in why for why in outcome['blockers']), outcome
                try: await asyncio.wait_for(session.read_package('missing'), timeout=2)
                except RuntimeError as error: assert 'cancelled itself' in str(error), str(error)
                else: raise AssertionError('read cancellation was not reported')
                print(json.dumps('replied promptly'))
        asyncio.run(main())
    "#);
    let program = bed
        .start(
            "cancel-storage.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json()[0], "replied promptly");
}

#[tokio::test]
async fn surrogate_and_unprintable_storage_errors_reply_without_waiting_for_deadlines() {
    let bed = Bed::new();
    bed.write("unsafe-storage-errors.py", r#"
        import asyncio, json, outrig
        class Unprintable(Exception):
            def __str__(self): raise UnicodeEncodeError('utf-8', '\udcff', 0, 1, 'surrogate')
        class Store:
            def __init__(self, error): self.error = error
            async def stage(self, identity, package): raise self.error
            async def read(self, identity): raise self.error
        async def main():
            for error in (FileNotFoundError(2, 'missing', 'bad-\udcff'), Unprintable()):
                async with outrig.Session(storage=Store(error)) as session:
                    outcome = await asyncio.wait_for(session.save(prepare=False, deadline=10), timeout=2)
                    assert outcome['status'] == 'failed' and not outcome['staged'], outcome
                    expected = 'bad-' if isinstance(error, FileNotFoundError) else 'could not be encoded'
                    assert any(expected in why for why in outcome['blockers']), outcome
                    try: await asyncio.wait_for(session.read_package('missing'), timeout=2)
                    except RuntimeError as reported: assert expected in str(reported), str(reported)
                    else: raise AssertionError('storage read failure was not reported')
            print(json.dumps('replied promptly'))
        asyncio.run(main())
    "#);
    let program = bed
        .start(
            "unsafe-storage-errors.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json()[0], "replied promptly");
}

#[tokio::test]
async fn python_resume_arguments_are_checked_before_entry() {
    let bed = Bed::new();
    bed.write(
        "resume-inputs.py",
        r#"
        import json, outrig
        for kwargs, expected in [
            ({'resume': 'not-a-checkpoint'}, TypeError),
            ({'resume': {'session': 'old', 'sequence': 1}}, ValueError),
            ({'reconciliation': {'facts': []}}, ValueError),
        ]:
            try: outrig.Session(**kwargs)
            except expected: pass
            else: raise AssertionError(kwargs)
        print(json.dumps('checked'))
    "#,
    );
    let program = bed
        .start(
            "resume-inputs.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json(), [serde_json::json!("checked")]);
}

#[tokio::test]
async fn python_resume_refuses_unknown_versions_and_missing_history() {
    let bed = Bed::new();
    bed.write(
        "resume-invalid.py",
        r#"
        import asyncio, json, outrig
        async def main():
            for version in (999, 1):
                package = {'manifest': {'version': version, 'identity': 'old-1', 'sequence': 0,
                    'designation': {'paths': [], 'data': [], 'at': None},
                    'files': [], 'unsupported': [], 'quiesced': [], 'uncontrolled': [],
                    'obligations': {}, 'dispositions': [], 'uncertainty': []},
                    'histories': {}, 'files': {}}
                try:
                    async with outrig.Session(resume=package):
                        raise AssertionError('invalid continuation entered')
                except RuntimeError as error:
                    assert ('999' if version == 999 else 'history') in str(error), str(error)
            print(json.dumps('refused'))
        asyncio.run(main())
    "#,
    );
    let program = bed
        .start(
            "resume-invalid.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json(), [serde_json::json!("refused")]);
}

/// The owner protocol preserves the task as given, including null and an empty identity;
/// the first Event and the entry accessor agree. Overlong identities fail at entry.
#[tokio::test]
async fn an_owner_task_identity_reaches_the_first_event() {
    let bed = Bed::new();
    bed.write(
        "task.py",
        r#"
        import asyncio, outrig

        async def main():
            for task in [None, "job-42", "", "é" * 128]:
                session = outrig.Session(task=task)
                records = session.events()
                async with session:
                    first = await anext(records)
                    assert first.type == "session.producer" and first.id == 1
                    assert first.data["task"] == task
                    assert session.producer.task == task
                    assert first.data == vars(session.producer)
            for task in ["x" * 300, "é" * 129]:
                try:
                    async with outrig.Session(task=task):
                        raise AssertionError("overlong task started")
                except RuntimeError as error:
                    assert "256 UTF-8 bytes" in str(error), str(error)
            for task in [42, True, ["job-42"]]:
                try:
                    outrig.Session(task=task)
                except TypeError as error:
                    assert "task takes a string or None" in str(error)
                else:
                    raise AssertionError("non-string task accepted")

        asyncio.run(main())
        "#,
    );
    let program = bed
        .start("task.py", bed.config("", false), bed.sessions(), |p| p)
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
}

#[tokio::test]
async fn host_program_events_default_to_embedder_and_can_request_operator() {
    for audience in [None, Some("operator")] {
        let bed = Bed::new();
        let options = audience.map_or(String::new(), |a| format!("audience={a:?}"));
        bed.write(
            "audience.py",
            &format!(
                r#"
            import asyncio, json, outrig, wait
            async def main():
                session = outrig.Session({options})
                records = session.events()
                async with session:
                    wait.raise_flag("started")
                    await wait.flag("called")
                print(json.dumps([{{"kind": r.type, "data": r.data}} async for r in records
                                  if isinstance(r, outrig.Event) and r.type.startswith("hosted.")]))
            asyncio.run(main())
        "#
            ),
        );
        let program = bed
            .start(
                "audience.py",
                bed.config("[events]\nmode = 'record'", true),
                bed.sessions(),
                |p| p,
            )
            .await;
        bed.raised("started").await;
        run_in(
            &bed,
            &interpreter(&program, 1),
            "a",
            r#"
            try:
                fx.raise_audience('https://user:TOKEN@host/repo', label='!')
            except Exception:
                pass
        "#,
            "executed",
        )
        .await;
        bed.raise("called");
        let ran = bed.finish(program).await;
        assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
        let rows = ran.json();
        let rows = rows[0].as_array().unwrap();
        let raised = &rows
            .iter()
            .find(|r| r["data"]["outcome"] == "raised")
            .unwrap()["data"];
        if audience.is_some() {
            assert!(
                raised["traceback"]
                    .as_str()
                    .unwrap()
                    .contains("https://user:TOKEN@host/repo")
            );
            assert!(raised.get("redacted").is_none());
        } else {
            assert_eq!(raised["traceback"], serde_json::Value::Null);
            assert_eq!(raised["redacted"], serde_json::json!(["traceback"]));
            for receipt in rows.iter().filter(|r| r["kind"] == "hosted.received") {
                assert_eq!(receipt["data"]["arguments"], serde_json::json!([]));
                assert_eq!(receipt["data"]["keywords"], serde_json::json!({}));
                assert_eq!(
                    receipt["data"]["redacted"],
                    serde_json::json!(["arguments", "keywords"])
                );
            }
        }
        let session_dir = std::fs::read_dir(&bed.sessions)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let records = crate::events::recorded(&session_dir.join("logs"));
        let raised = crate::events::of_kind(&records, "hosted.ended");
        assert!(raised.iter().any(|r| {
            r["traceback"]
                .as_str()
                .is_some_and(|s| s.contains("https://user:TOKEN@host/repo"))
        }));
        let received = crate::events::of_kind(&records, "hosted.received");
        assert!(received.iter().any(|r| {
            r["arguments"]
                .to_string()
                .contains("https://user:TOKEN@host/repo")
        }));
        assert!(
            received
                .iter()
                .any(|r| r["keywords"].to_string().contains("label"))
        );
        assert!(records.iter().all(|r| r["data"].get("redacted").is_none()));
    }
}

#[tokio::test]
async fn python_mount_capture_owns_bytes_records_guarantees_and_fails_closed() {
    let bed = Bed::new();
    let directory = bed.dir.to_str().unwrap();
    bed.write("mount-capture.py", &format!(r#"
        import asyncio, json, outrig, wait, time
        from pathlib import Path
        root = Path({directory:?})
        tree = root / 'selected'
        calls = 0
        mode = 'ok'
        async def capture(request):
            global calls
            calls += 1
            assert request.mount == str(root)
            assert request.host == str(root)
            assert request.paths == (str(tree),)
            assert request.deadline > time.monotonic()
            if mode == 'error': raise RuntimeError('snapshot unavailable')
            if mode == 'cancel': raise asyncio.CancelledError()
            if mode == 'invalid': return {{str(tree): b'not a directory', str(tree / 'file'): b'bad'}}
            if mode == 'extra': return {{str(tree): None, str(root / 'unselected'): b'extra'}}
            answer = {{str(tree): None, str(tree / 'empty'): None,
                       str(tree / 'file'): (tree / 'file').read_bytes()}}
            # The writer continues after its atomic snapshot point. Never reread these bytes.
            (tree / 'file').write_bytes(b'after snapshot')
            return answer
        class Store:
            def __init__(self): self.packages = {{}}
            def stage(self, identity, package): self.packages[identity] = package
            def read(self, identity): return self.packages.get(identity)
        async def main():
            global mode
            store = Store()
            guarantee = outrig.SnapshotGuarantee('test atomic snapshot', [
                outrig.SnapshotWriter('primary'), outrig.SnapshotWriter('external', 'owner writer')])
            adapter = outrig.MountCapture(root, guarantee, capture)
            async with outrig.Session(storage=store, mounts=[outrig.Mount(root, 'read-write')],
                                      cwd=root, mount_captures=[adapter]) as session:
                wait.raise_flag('entered')
                await wait.flag('selection-ready')
                saved = await session.save(prepare=False)
                assert saved['status'] == 'staged', saved
                assert calls == 1, calls
                package = await session.read_package(saved['identity'])
                assert package.files[str(tree / 'file')] == b'\x00\xffsnapshot'
                assert (tree / 'file').read_bytes() == b'after snapshot'
                record = package.manifest['mount_captures'][0]
                assert record['mount'] == str(root)
                assert record['guarantee']['writers'][0] == 'primary'
                assert not package.manifest['uncontrolled']
                assert not any('interpreter' in q for q in package.manifest['quiesced'])
                for mode in ('error', 'cancel', 'invalid', 'extra'):
                    failed = await session.save(prepare=False, allow_degraded=True)
                    assert not failed['staged'], (mode, failed)
                    assert len(store.packages) == 1, (mode, store.packages)
                mode = 'ok'
                saved = await session.save(prepare=False)
                assert saved['status'] == 'staged', saved
                print(json.dumps(['captured', calls]))
        asyncio.run(main())
    "#));
    let program = bed
        .start(
            "mount-capture.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    bed.raised("entered").await;
    let worker = interpreter(&program, 1).for_agent(crate::python::host::PRIMARY);
    crate::python::testing::within(worker.open(crate::python::host::PRIMARY))
        .await
        .unwrap();
    let tree = bed.dir.join("selected");
    let mut execution = worker.submit(&format!(
        "from pathlib import Path\ntree = Path({tree:?})\ntree.mkdir()\n(tree / 'empty').mkdir()\n(tree / 'file').write_bytes(b'\\x00\\xffsnapshot')\nruntime.continuation.designate(paths=[str(tree)])"
    )).unwrap();
    let outcome = crate::python::testing::within(execution.outcome()).await;
    assert!(
        matches!(outcome, crate::python::host::Outcome::Ok(_)),
        "{outcome:?}"
    );
    bed.raise("selection-ready");
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json()[0], serde_json::json!(["captured", 6]));
}

#[tokio::test]
async fn python_mount_capture_timeout_ignores_late_reply_and_refuses_overlapping_callbacks() {
    let bed = Bed::new();
    let directory = bed.dir.to_str().unwrap();
    bed.write(
        "mount-timeout.py",
        &format!(
            r#"
        import asyncio, json, outrig, wait
        from pathlib import Path
        root = Path({directory:?})
        class Store:
            def __init__(self): self.packages = {{}}
            def stage(self, identity, package): self.packages[identity] = package
            def read(self, identity): return self.packages.get(identity)
        async def main():
            store = Store()
            release = asyncio.Event()
            returned = asyncio.Event()
            started = asyncio.Event()
            async def capture(request):
                started.set()
                await release.wait()
                returned.set()
                return {{request.paths[0]: b'snapshot'}}
            adapter = outrig.MountCapture(root, outrig.SnapshotGuarantee('test snapshot',
                [outrig.SnapshotWriter('primary')]), capture)
            async with outrig.Session(storage=store, mounts=[outrig.Mount(root, 'read-write')],
                                      cwd=root, mount_captures=[adapter]) as session:
                wait.raise_flag('entered')
                await wait.flag('selection-ready')
                failed = await session.save(prepare=False, deadline=1)
                assert started.is_set(), failed
                assert not failed['staged'], failed
                overlap = await session.save(prepare=False)
                assert not overlap['staged'], overlap
                assert any('still running' in why for why in overlap['blockers']), overlap
                release.set()
                await returned.wait()
                assert not store.packages, store.packages
                saved = await session.save(prepare=False)
                assert saved['status'] == 'staged', saved
                assert len(store.packages) == 1
                print(json.dumps('late capture discarded'))
        asyncio.run(main())
    "#
        ),
    );
    let program = bed
        .start(
            "mount-timeout.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    bed.raised("entered").await;
    let worker = interpreter(&program, 1).for_agent(crate::python::host::PRIMARY);
    crate::python::testing::within(worker.open(crate::python::host::PRIMARY))
        .await
        .unwrap();
    let file = bed.dir.join("selected");
    std::fs::write(&file, b"live").unwrap();
    let mut execution = worker
        .submit(&format!("runtime.continuation.designate(paths=[{file:?}])"))
        .unwrap();
    assert!(matches!(
        crate::python::testing::within(execution.outcome()).await,
        crate::python::host::Outcome::Ok(_)
    ));
    bed.raise("selection-ready");
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json()[0], "late capture discarded");
}

#[tokio::test]
async fn python_mount_capture_transports_sixty_five_mebibytes_as_base64_off_the_owner_loop() {
    let bed = Bed::new();
    let directory = bed.dir.to_str().unwrap();
    bed.write(
        "large-capture.py",
        &format!(
            r#"
        import asyncio, json, outrig, wait, threading
        from pathlib import Path
        import outrig._host as host
        root = Path({directory:?})
        owner_thread = threading.get_ident()
        original_wire = host._snapshot_wire
        encoded = False
        def checked_wire(*args, **kwargs):
            global encoded
            assert threading.get_ident() != owner_thread, 'encoding ran on the owner loop'
            value = original_wire(*args, **kwargs)
            assert all(isinstance(v, str) for v in value.values()), 'byte arrays on the wire'
            encoded = True
            return value
        host._snapshot_wire = checked_wire
        def capture(request):
            assert threading.get_ident() != owner_thread
            return {{path: Path(path).read_bytes() for path in request.paths}}
        class Store:
            def __init__(self): self.packages = {{}}
            def stage(self, identity, package):
                contents = next(iter(package.files.values()))
                assert len(contents) == 65 * 1024 * 1024
                assert contents == b'\xff' * len(contents)
                self.packages[identity] = package
            def read(self, identity): return self.packages.get(identity)
        async def main():
            store = Store()
            adapter = outrig.MountCapture(root, outrig.SnapshotGuarantee('coherent test snapshot',
                [outrig.SnapshotWriter('primary')]), capture)
            async with outrig.Session(storage=store, mounts=[outrig.Mount(root, 'read-write')],
                                      cwd=root, mount_captures=[adapter]) as session:
                wait.raise_flag('entered')
                await wait.flag('selection-ready')
                saved = await session.save(prepare=False, deadline=60)
                assert saved['status'] == 'staged', saved
                assert encoded
                package = await session.read_package(saved['identity'])
                assert package.files == store.packages[saved['identity']].files
                print(json.dumps(['base64 round-trip', len(next(iter(package.files.values())))]))
        asyncio.run(main())
    "#
        ),
    );
    let program = bed
        .start(
            "large-capture.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    bed.raised("entered").await;
    let worker = interpreter(&program, 1).for_agent(crate::python::host::PRIMARY);
    crate::python::testing::within(worker.open(crate::python::host::PRIMARY))
        .await
        .unwrap();
    let file = bed.dir.join("binary.bin");
    let mut execution = worker.submit(&format!("from pathlib import Path\nPath({file:?}).write_bytes(b'\\xff' * (65 * 1024 * 1024))\nruntime.continuation.designate(paths=[{file:?}])")).unwrap();
    let outcome = crate::python::testing::within(execution.outcome()).await;
    assert!(
        matches!(outcome, crate::python::host::Outcome::Ok(_)),
        "{outcome:?}"
    );
    bed.raise("selection-ready");
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(
        ran.json()[0],
        serde_json::json!(["base64 round-trip", 65 * 1024 * 1024])
    );
}

#[tokio::test]
async fn python_mount_capture_base64_preflight_checks_exact_reply_size_and_byte_budget() {
    let bed = Bed::new();
    bed.write(
        "capture-limits.py",
        r#"
        import base64, json
        from outrig._host import _snapshot_wire
        snapshot = {'/empty': b'', '/dir': None, '/é"\\\nfile': b'\x00\xff'}
        wire = _snapshot_wire(snapshot, 2)
        assert wire['/empty'] == '' and wire['/dir'] is None
        assert base64.b64decode(wire['/é"\\\nfile'], validate=True) == b'\x00\xff'
        frame = {'t': 'mount_capture.reply', 'session': 2**64-1, 'call': 2**64-1, 'value': wire}
        size = len(json.dumps(frame, ensure_ascii=False, separators=(',', ':')).encode())
        assert _snapshot_wire(snapshot, 2, limit=size) == wire
        for args, kwargs, reason in [
            ((snapshot, 2), {'limit': size - 1}, 'transport limit'),
            ((snapshot, 1), {}, 'byte budget'),
            (({}, 0), {'limit': 1}, 'transport limit'),
            (({f'/{n}': None for n in range(10_001)}, 0), {}, 'entry bound'),
        ]:
            try: _snapshot_wire(*args, **kwargs)
            except ValueError as error: assert reason in str(error), str(error)
            else: raise AssertionError('accepted invalid snapshot')
        print(json.dumps('capture limits checked'))
    "#,
    );
    let program = bed
        .start(
            "capture-limits.py",
            bed.config("", false),
            bed.sessions(),
            |p| p,
        )
        .await;
    let ran = bed.finish(program).await;
    assert_eq!(ran.exit.code(), 0, "{}", ran.stderr);
    assert_eq!(ran.json()[0], "capture limits checked");
}
