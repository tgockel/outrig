//! The interpreter's observable contract, driven directly over its NDJSON
//! protocol against the payload this build embedded.
//!
//! No podman: the container adds a filesystem and namespaces, not different
//! Python semantics, so everything worth pinning is reachable by running the
//! unpacked interpreter on the host. The payload comes from
//! [`payload::host_dir`], which unpacks it into the user's cache as a
//! session's first launch would; a build that could not embed it fails here,
//! as it fails every launch.
//!
//! Nothing waits on a sleep or a wall-clock threshold. Where a test needs two
//! things to overlap, a flag file or an `asyncio.Event` gates one on the other.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ExitStatus};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nix::sys::resource::{RLIM_INFINITY, Resource, getrlimit};
use nix::sys::signal::{Signal, killpg};
use nix::sys::sysinfo::sysinfo;
use nix::unistd::Pid;
use serde_json::{Value, json};

use super::host::PRIMARY;
use super::payload;
use super::testing::{
    Flag, PIP_PROBE, Start, capture, eventually, interpreter_command, package, py,
};

/// How long any one reply may take. Generous for a loaded CI runner; nothing
/// here comes close.
const TIMEOUT: Duration = Duration::from_secs(20);

// The program's bounds, restated so that changing one changes a test.
const OUTPUT_MAX: usize = 16 * 1024;
const BG_MAX: usize = 2 * 1024;
const REPR_MAX: usize = 1000;
const INVENTORY_MAX: usize = 200;
const HELP_MAX: usize = 8 * 1024;
const QUEUE_MAX: usize = 256;
const MESSAGE_MAX: usize = 1 << 20;
const SEND_WINDOW: usize = 16;

pub(super) struct Interpreter {
    child: Child,
    stdin: Option<ChildStdin>,
    replies: Receiver<Result<Value, String>>,
    stderr: Arc<Mutex<String>>,
    ready: Value,
    /// The `wait` and `waited` lines read while looking for something else:
    /// nothing asks for them, and a wait that crosses a second writes them
    /// whenever it does, so [`Interpreter::recv`] holds them for
    /// [`Interpreter::notice`] rather than failing on them.
    notices: VecDeque<Value>,
}

impl Interpreter {
    pub(super) fn start() -> Self {
        Self::spawn(&Start::default())
    }

    /// The interpreter with no kernel open, as a session with no primary
    /// agent starts it.
    fn start_without_kernel() -> Self {
        Self::spawn_opening(&Start::default(), false)
    }

    /// The interpreter under a memory ceiling of `bytes`: a soft `RLIMIT_DATA`
    /// already in place when it starts, which it keeps rather than raising to
    /// its own. Far quicker to reach than half the machine.
    fn start_with_ceiling(bytes: u64) -> Self {
        Self::spawn(&Start {
            ceiling: Some(bytes),
            ..Start::default()
        })
    }

    fn spawn(start: &Start) -> Self {
        Self::spawn_opening(start, true)
    }

    /// The interpreter per `start`, greeted, with the primary agent's kernel
    /// opened onto the main thread when `primary` asks for it.
    fn spawn_opening(start: &Start, primary: bool) -> Self {
        let mut child = interpreter_command(start)
            .spawn()
            .expect("the interpreter starts");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = capture(child.stderr.take().expect("stderr is piped"));

        let (tx, replies) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                // Anything on stdout that is not a message is a protocol
                // failure, never something to skip.
                let reply = match line {
                    Ok(line) => match serde_json::from_str::<Value>(&line) {
                        Ok(message) if message.is_object() => Ok(message),
                        _ => Err(format!("not a protocol message: {line:?}")),
                    },
                    Err(e) => Err(format!("stdout: {e}")),
                };
                if tx.send(reply).is_err() {
                    return;
                }
            }
        });
        let mut interpreter = Self {
            child,
            stdin,
            replies,
            stderr,
            ready: Value::Null,
            notices: VecDeque::new(),
        };
        // The greeting names no agent, so it is read as `recv` reads nothing else.
        interpreter.ready = interpreter.recv_unnamed();
        assert_eq!(interpreter.ready["t"], "ready", "{}", interpreter.ready);
        assert!(
            interpreter.ready.get("agent").is_none(),
            "the greeting names an agent: {}",
            interpreter.ready
        );
        if primary {
            interpreter.open_on_main(PRIMARY);
        }
        interpreter
    }

    fn send_raw(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        stdin.write_all(bytes).expect("the interpreter takes it");
        stdin.flush().expect("it goes out");
    }

    fn send(&mut self, message: Value) {
        self.send_raw(format!("{message}\n").as_bytes());
    }

    /// The next message other than a wait's notice, whatever it is. Every
    /// message names an agent.
    fn recv(&mut self) -> Value {
        loop {
            let message = self.recv_unnamed();
            assert!(
                message["agent"].is_string(),
                "a message without an agent id: {message}"
            );
            if is_notice(&message) {
                self.notices.push_back(message);
                continue;
            }
            return message;
        }
    }

    /// The next `wait` or `waited` line: one held back by [`Interpreter::recv`],
    /// or the next message, which must be one.
    fn notice(&mut self) -> Value {
        if let Some(notice) = self.notices.pop_front() {
            return notice;
        }
        let message = self.recv_unnamed();
        assert!(
            is_notice(&message),
            "expected a wait's notice, got: {message}"
        );
        message
    }

    /// The next message, which need not name an agent: the greeting.
    fn recv_unnamed(&mut self) -> Value {
        match self.replies.recv_timeout(TIMEOUT) {
            Ok(Ok(message)) => message,
            Ok(Err(bad)) => panic!("{bad}"),
            Err(RecvTimeoutError::Timeout) => {
                panic!("quiet for {TIMEOUT:?}; stderr: {}", self.stderr())
            }
            Err(RecvTimeoutError::Disconnected) => {
                panic!("the interpreter exited; stderr: {}", self.stderr())
            }
        }
    }

    /// Submit `source` and return its result, which must be the very next
    /// message: anything arriving first would mean the protocol is out of step.
    fn exec_in(&mut self, agent: &str, id: u64, source: &str) -> Value {
        self.send(json!({"t": "exec", "agent": agent, "id": id, "src": source}));
        let result = self.recv();
        assert!(
            result["t"] == "result" && result["agent"] == agent && result["id"] == id,
            "expected the result of {agent}/{id}, got: {result}"
        );
        result
    }

    pub(super) fn exec(&mut self, id: u64, source: &str) -> Value {
        self.exec_in(PRIMARY, id, source)
    }

    /// Run `source`, asserting it did not raise, and return what it printed.
    fn output_in(&mut self, agent: &str, id: u64, source: &str) -> String {
        let result = self.exec_in(agent, id, source);
        assert_eq!(result["status"], "ok", "unexpected raise: {result}");
        text(&result["output"])
    }

    pub(super) fn output(&mut self, id: u64, source: &str) -> String {
        self.output_in(PRIMARY, id, source)
    }

    /// Send `request`, and return its answer, which must be the very next
    /// message: of the same kind, for the same agent and id.
    fn ask(&mut self, request: Value) -> Value {
        self.send(request.clone());
        let answer = self.recv();
        assert!(
            ["t", "agent", "id"]
                .iter()
                .all(|key| answer[key] == request[key]),
            "expected the answer to {request}, got: {answer}"
        );
        answer
    }

    /// An inventory's whole reply, from past the name `after` when given.
    fn inventory_page(&mut self, id: u64, after: Option<&str>) -> Value {
        let mut request = json!({"t": "inv", "agent": PRIMARY, "id": id});
        if let Some(after) = after {
            request["after"] = json!(after);
        }
        self.ask(request)
    }

    fn inventory(&mut self, id: u64) -> Vec<(String, String)> {
        self.inventory_page(id, None)["globals"]
            .as_array()
            .expect("globals")
            .iter()
            .map(|row| (text(&row[0]), text(&row[1])))
            .collect()
    }

    /// Open a kernel for `agent` on a thread of its own, as every agent but
    /// the primary is opened.
    fn open(&mut self, agent: &str) {
        self.opened(json!({"t": "open", "agent": agent}));
    }

    /// Open a kernel for `agent` onto the main thread, as the host opens the
    /// primary agent's.
    fn open_on_main(&mut self, agent: &str) {
        self.opened(json!({"t": "open", "agent": agent, "main": true}));
    }

    /// Send `open`, whose answer must be its kernel's `ready`.
    fn opened(&mut self, open: Value) {
        self.send(open.clone());
        let ready = self.recv();
        assert!(
            ready["t"] == "ready" && ready["agent"] == open["agent"] && ready["error"].is_null(),
            "got: {ready}"
        );
    }

    fn stderr(&self) -> String {
        self.stderr.lock().expect("stderr lock").clone()
    }

    fn await_stderr(&self, needle: &str) {
        eventually(
            || self.stderr().contains(needle).then_some(()),
            || format!("{needle:?} on stderr: {}", self.stderr()),
        );
    }

    fn exit_status(&mut self) -> ExitStatus {
        let child = &mut self.child;
        eventually(
            || child.try_wait().expect("try_wait"),
            || "the interpreter to exit".into(),
        )
    }
}

impl Drop for Interpreter {
    fn drop(&mut self) {
        if let Ok(pid) = i32::try_from(self.child.id()) {
            let _ = killpg(Pid::from_raw(pid), Signal::SIGKILL);
        }
        let _ = self.child.wait();
    }
}

fn text(value: &Value) -> String {
    value
        .as_str()
        .unwrap_or_else(|| panic!("not text: {value}"))
        .to_string()
}

/// The output `result` reports as background billed to execution `id`, or
/// nothing: background is grouped by execution, so there is one entry at most.
fn background_text(result: &Value, id: u64) -> String {
    result["background"]
        .as_array()
        .unwrap_or_else(|| panic!("no background: {result}"))
        .iter()
        .find(|entry| entry["id"] == id)
        .map(|entry| text(&entry["output"]))
        .unwrap_or_default()
}

/// Everything `result` reports as background, which must all be billed to
/// execution `id`: the text kept and the count of bytes dropped.
fn billed_only_to(result: &Value, id: u64) -> (String, usize) {
    let (mut kept, mut dropped) = (String::new(), 0);
    for entry in result["background"].as_array().expect("background") {
        assert_eq!(entry["id"], id, "billed to someone else: {result}");
        kept.push_str(&text(&entry["output"]));
        dropped += usize::try_from(entry["dropped"].as_u64().expect("a count")).expect("fits");
    }
    (kept, dropped)
}

/// Binds `wait_then_write(count, byte)`, which starts a child that writes
/// `count` copies of `byte` once `flag` exists and returns it at once, and
/// `write(count, byte)`, which runs a child that writes them now.
fn bind_children(k: &mut Interpreter, id: u64, flag: &Flag) {
    let source = py(&format!(
        r#"
        import subprocess, sys
        FLAG = {flag}
        _CHILD = """
        import os, sys, time
        flag, count, byte = sys.argv[1], int(sys.argv[2]), sys.argv[3]
        deadline = time.monotonic() + {timeout}
        while not os.path.exists(flag):
            if time.monotonic() > deadline:
                sys.exit('the flag never appeared')
            time.sleep(0.01)
        sys.stdout.write(byte * count)
        """
        def wait_then_write(count, byte):
            return subprocess.Popen([sys.executable, '-c', _CHILD, FLAG, str(count), byte])
        def write(count, byte):
            code = f'import sys; sys.stdout.write({{byte!r}} * {{count}})'
            subprocess.run([sys.executable, '-c', code], check=True)
        "#,
        flag = flag.py(),
        timeout = TIMEOUT.as_secs(),
    ));
    assert_eq!(k.output(id, &source), "");
}

// ---------------------------------------------------------------------------- the protocol

#[test]
fn the_greeting_names_the_payload_version_and_no_agent() {
    let k = Interpreter::start_without_kernel();
    assert!(k.ready.get("agent").is_none(), "{}", k.ready);
    let version = text(&k.ready["version"]);
    assert!(
        payload::PAYLOAD.starts_with(&format!("cpython-{version}+")),
        "{version} is not {}",
        payload::PAYLOAD
    );
}

/// The interpreter builds no kernel of its own: until the host opens one,
/// there is no agent to run anything in, the primary included. A kernel opened
/// onto the main thread runs there, and any other on a thread of its own.
#[test]
fn a_kernel_exists_only_once_the_host_opens_it() {
    let mut k = Interpreter::start_without_kernel();
    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 1, "src": "1"}));
    k.await_stderr("no agent 'primary'");
    let thread = "import threading\n\
                  t = threading.current_thread()\n\
                  print(t.name, t is threading.main_thread())";
    k.open("child");
    assert_eq!(k.output_in("child", 2, thread), "kernel-child False\n");
    k.open_on_main(PRIMARY);
    assert_eq!(k.output(3, thread), "MainThread True\n");
}

/// A SIGINT that arrives while no kernel is on the main thread -- one a
/// session with no primary agent never opens -- finds no agent code there to
/// interrupt, and the interpreter goes on serving the kernels opened after it.
#[test]
fn a_sigint_with_no_kernel_on_the_main_thread_changes_nothing() {
    let mut k = Interpreter::start_without_kernel();
    k.open("child");
    let pid = Pid::from_raw(k.child.id() as i32);
    nix::sys::signal::kill(pid, Signal::SIGINT).expect("the signal is sent");
    // Linux hands a process's signal to its main thread first, which runs the
    // handler at once: one that raised would have ended `main`, and with it
    // the process, before this wakes.
    let main_alive = "import threading, time\n\
                      time.sleep(0.2)\n\
                      print(threading.main_thread().is_alive())";
    assert_eq!(k.output_in("child", 1, main_alive), "True\n");
    k.open("later");
    assert_eq!(k.output_in("later", 2, "print('served')"), "served\n");
}

#[test]
fn globals_outlive_the_execution_that_bound_them() {
    let mut k = Interpreter::start();
    assert_eq!(k.output(1, "x = 41"), "");
    assert_eq!(k.output(2, "x + 1"), "42\n");
    assert_eq!(k.output(3, "x"), "41\n");
}

#[test]
fn top_level_await_completes_and_reports_once() {
    let mut k = Interpreter::start();
    let out = k.output(1, "await asyncio.sleep(0)\n'awaited'");
    assert_eq!(out, "'awaited'\n");
    // A second report of 1 would arrive before this result and fail it.
    assert_eq!(k.output(2, "'next'"), "'next'\n");
}

#[test]
fn a_trailing_expression_echoes_and_none_does_not() {
    let mut k = Interpreter::start();
    assert_eq!(k.output(1, "[1, 2, 3]"), "[1, 2, 3]\n");
    assert_eq!(k.output(2, "y = 5"), "");
    assert_eq!(k.output(3, "print('shown')"), "shown\n");
    assert_eq!(k.output(4, "None"), "");
}

#[test]
fn a_trailing_expression_past_the_recursion_limit_still_echoes() {
    let mut k = Interpreter::start();
    let source = format!("{}42", "lambda: ".repeat(1100));
    let output = k.output(1, &source);
    assert!(output.starts_with("<function <lambda> at "), "{output}");
    assert!(output.ends_with(">\n"), "{output}");
}

#[test]
fn an_echoed_value_is_bounded() {
    let mut k = Interpreter::start();
    let expected = format!("'{}... [5002 chars]\n", "x".repeat(REPR_MAX - 1));
    assert_eq!(k.output(1, "'x' * 5000"), expected);
}

#[test]
fn a_raise_is_a_result_not_a_transport_failure() {
    let mut k = Interpreter::start();
    let result = k.exec(1, "print('before')\n1 / 0");
    assert_eq!(result["status"], "error");
    assert_eq!(result["output"], "before\n", "output survives a raise");
    let error = text(&result["error"]);
    assert!(error.contains("ZeroDivisionError"), "{error}");
    assert!(error.contains("<execution>"), "the frame is named: {error}");
    // The interpreter's own frames are not the model's business.
    assert!(!error.contains("<string>"), "{error}");
    assert_eq!(k.output(2, "'alive'"), "'alive'\n");
}

#[test]
fn a_syntax_error_is_reported_the_same_way() {
    let mut k = Interpreter::start();
    let result = k.exec(1, "def (");
    assert_eq!(result["status"], "error");
    let error = text(&result["error"]);
    assert!(error.contains("SyntaxError"), "{error}");
    assert!(error.contains("<execution>"), "{error}");
    assert!(!error.contains("<string>"), "{error}");
}

#[test]
fn a_lone_surrogate_still_reaches_the_host() {
    // `json.dumps` would pass these through as escapes a strict parser
    // rejects, and the whole result would be lost.
    let mut k = Interpreter::start();
    let result = k.exec(1, "print(chr(0xdc80))\nraise ValueError(chr(0xd800))");
    assert_eq!(result["status"], "error");
    assert_eq!(result["output"], "\\udc80\n");
    assert!(
        text(&result["error"]).contains("ValueError: \\ud800"),
        "{result}"
    );
}

#[test]
fn external_channels_refuse_unrepresentable_keys_without_stranding_calls() {
    let mut k = Interpreter::start();
    // Install JSON endpoints on the primary kernel, as a declared channel would be attached.
    k.output(
        1,
        &py(r#"
        import __main__
        from outrig import schema
        kernel = __main__._kernels['primary']
        from dataclasses import dataclass
        @dataclass
        class Payload:
            contents: dict[str, int]
        for name, kind, contract in [('data', __main__._External, schema._JSON),
                                     ('ask', __main__._Outbound, schema._JSON),
                                     ('typed', __main__._External, Payload)]:
            endpoint = kind(name, contract, contract, 3, 'wake', '')
            endpoint._kernel = kernel
            endpoint._claimant = 'primary'
            kernel.channels[name] = endpoint
        "#),
    );
    for (id, source) in [
        (2, "await runtime.channels['data'].send({chr(0xd800): 1})"),
        (
            3,
            "await runtime.channels['data'].send({'outer': [{chr(0xdc00): 1}]})",
        ),
        (
            4,
            "runtime.channels['ask'].request({'outer': {chr(0xd800): 1}})",
        ),
        (
            9,
            "await runtime.channels['typed'].send(Payload({chr(0xd800): 1}))",
        ),
    ] {
        let result = k.exec(id, source);
        assert_eq!(result["status"], "error", "{result}");
        assert!(
            text(&result["error"]).contains("unrepresentable Unicode in channel key"),
            "{result}"
        );
    }
    assert_eq!(
        k.pending_in(PRIMARY, 5)["data"],
        json!({"pending": 0, "delivered": 0})
    );
    assert_eq!(k.output(6, "runtime.channels['ask'].pending()"), "0\n");
    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 7,
                  "src": "print(await runtime.channels['data'].send({'ok': 1}))"}));
    let sent = k.recv();
    assert_eq!(sent["t"], "channel.send", "{sent}");
    assert_eq!(sent["body"], json!({"ok": 1}));
    k.send(
        json!({"t": "channel.sent", "agent": PRIMARY, "id": sent["id"],
                  "outcome": "accepted", "item": 42}),
    );
    assert_eq!(k.recv()["output"], "42\n");
    // A valid request still creates a live waiter and receives its reply.
    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 8,
                  "src": "h = runtime.channels['ask'].request({'ok': 1}); print(h.status.state)"}));
    let request = k.recv();
    assert_eq!(request["t"], "channel.request", "{request}");
    assert_eq!(request["body"], json!({"ok": 1}));
    assert_eq!(k.recv()["output"], "sending\n");
    k.send(
        json!({"t": "channel.requested", "agent": PRIMARY, "id": request["id"],
                  "state": "waiting"}),
    );
    k.send(
        json!({"t": "channel.settle", "agent": PRIMARY, "id": request["id"],
                  "outcome": "replied", "value": {"answer": 2}}),
    );
    assert_eq!(k.recv()["t"], "channel.ended");
    assert_eq!(k.output(10, "(await h)['answer']"), "2\n");
}

#[test]
fn external_request_reply_refuses_unrepresentable_keys_and_can_retry() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
        import __main__
        from outrig import schema
        kernel = __main__._kernels['primary']
        endpoint = __main__._Inbound('answer', schema._JSON, schema._JSON, 3, 'wake', '')
        endpoint._kernel = kernel
        endpoint._claimant = 'primary'
        kernel.channels['answer'] = endpoint
        endpoint._attach()
        "#),
    );
    // Queue an inbound request as the host would; no reply has yet left the interpreter.
    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 2,
                  "src": "pending, request = endpoint._ask({'question': 1}, 'owner', 'item', 'ref', None); print(pending)"}));
    assert_eq!(k.recv()["t"], "agent.request");
    assert_eq!(k.recv()["output"], "1\n");
    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 3, "src": py(r#"
        delivery = await runtime.channels['answer'].receive()
        try:
            await delivery.reply({'nested': [{chr(0xd800): 1}]})
        except ValueError as e:
            print(str(e))
        "#)}));
    assert_eq!(k.recv()["t"], "agent.received");
    let refused = k.recv();
    let refused = text(&refused["output"]);
    assert!(
        refused.contains("unrepresentable Unicode in channel key"),
        "{refused}"
    );
    // The refused reply did not settle the request or consume an attempt.
    assert_eq!(k.output(4, "print(delivery._work.attempts)"), "0\n");
    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 5,
                  "src": "await delivery.reply({'ok': 1})"}));
    // The request can still be answered; the host receives the valid JSON reply.
    let mut ended = false;
    for _ in 0..4 {
        let line = k.recv();
        if line["t"] == "agent.ended" {
            assert_eq!(line["json"], "{\"ok\": 1}");
            ended = true;
        }
        if line["t"] == "result" {
            break;
        }
    }
    assert!(ended);
}

#[test]
fn output_is_bounded_and_counts_what_it_dropped() {
    let mut k = Interpreter::start();
    let result = k.exec(1, "print('a' * 500000)");
    assert_eq!(result["status"], "ok");
    assert_eq!(text(&result["output"]), "a".repeat(OUTPUT_MAX));
    assert_eq!(result["dropped"], 500_001 - OUTPUT_MAX);
    // Past the budget, a loop of prints is counted without being piped, and
    // the count is still exact.
    let result = k.exec(2, "for _ in range(100000):\n    print('x' * 9)");
    let lines = "xxxxxxxxx\n".repeat(OUTPUT_MAX / 10 + 1);
    assert_eq!(text(&result["output"]), lines[..OUTPUT_MAX]);
    assert_eq!(result["dropped"], 1_000_000 - OUTPUT_MAX);
    // The budget is per execution, so one flood does not mute the rest.
    let after = k.exec(3, "print('after')");
    assert_eq!(after["output"], "after\n");
    assert_eq!(after["dropped"], 0);
}

#[test]
fn a_second_submission_while_one_runs_is_refused() {
    let mut k = Interpreter::start();
    let flag = Flag::new();
    let first = json!({"t": "exec", "agent": PRIMARY, "id": 1,
                       "src": format!("{}\n'released'", flag.awaited())});
    let second = json!({"t": "exec", "agent": PRIMARY, "id": 2, "src": "'second'"});
    // One write, so the second arrives before the first can have started.
    k.send_raw(format!("{first}\n{second}\n").as_bytes());

    let refused = k.recv();
    assert!(refused["t"] == "result" && refused["id"] == 2, "{refused}");
    assert_eq!(refused["status"], "refused");
    assert_eq!(refused["holder"], 1, "the refusal names who holds the slot");

    flag.raise();
    let released = k.recv();
    assert!(
        released["id"] == 1 && released["status"] == "ok",
        "{released}"
    );
    assert_eq!(released["output"], "'released'\n");
    assert_eq!(k.output(3, "'third'"), "'third'\n");
}

#[test]
fn a_submission_is_refused_while_the_body_holds_its_loop() {
    // Synchronous code holds its kernel's loop, so a check queued there would
    // run only once the body ended -- and find the slot free.
    let mut k = Interpreter::start();
    let flag = Flag::new();
    let source = format!(
        "import os\nos.write(2, b'BLOCKING\\n')\n{}\n'released'",
        flag.blocked()
    );
    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 1, "src": source}));
    k.await_stderr("BLOCKING");
    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 2, "src": "'second'"}));

    // Refused while 1 still blocks: the flag goes up only afterwards.
    let refused = k.recv();
    assert!(refused["t"] == "result" && refused["id"] == 2, "{refused}");
    assert_eq!(refused["status"], "refused");
    assert_eq!(refused["holder"], 1);

    flag.raise();
    let released = k.recv();
    assert!(
        released["id"] == 1 && released["output"] == "'released'\n",
        "{released}"
    );
    assert_eq!(k.output(3, "'third'"), "'third'\n");
}

#[test]
fn messages_the_interpreter_cannot_route_are_ignored() {
    let mut k = Interpreter::start();
    k.send_raw(b"not json\n[1]\nnull\n\"x\"\n\n");
    k.send_raw(&vec![b'['; 100_000]);
    k.send_raw(b"\n");
    for message in [
        json!({"t": "bogus", "agent": PRIMARY}),
        json!({"t": "exec", "agent": "nobody", "id": 1, "src": "1"}),
        json!({"t": "exec", "agent": PRIMARY, "id": "2", "src": "2"}),
        json!({"t": "exec", "agent": PRIMARY, "id": 3}),
        json!({"t": "exec", "id": 4, "src": "4"}),
    ] {
        k.send(message);
    }
    // None of them was answered: the next message is this result.
    assert_eq!(k.output(5, "'still in sync'"), "'still in sync'\n");
    // Each was reported where the host logs diagnostics.
    for needle in [
        "not an object: list",
        "unknown message type 'bogus'",
        "no agent 'nobody'",
        "has no integer id",
        "has no source",
    ] {
        k.await_stderr(needle);
    }
}

/// The program runs from OutRig's package, by its path: the package's directory
/// is on `sys.path`, ahead of the workspace, and the program's own directory is
/// not on it at all. Imported as a module of the package, the program refuses.
#[test]
fn the_program_runs_from_the_package_and_will_not_be_imported() {
    let mut k = Interpreter::start();
    let paths = format!(
        "import os, sys\nlib = {:?}\n\
         print(sys.path.index(lib) < sys.path.index(os.getcwd()), lib + '/outrig' in sys.path)",
        package().to_str().expect("a UTF-8 package path"),
    );
    assert_eq!(k.output(1, &paths), "True False\n");
    let refused = error_of(&k.exec(2, "import outrig._interpreter"));
    assert!(
        refused.ends_with(
            "ImportError: outrig._interpreter is OutRig's interpreter program, run by path, not \
             a module\n"
        ),
        "{refused}"
    );
}

/// A failure in the program's own code names the program's file, where the
/// package holds it. The answer to this spawn names no child, as no host's
/// does: the reader hands it to the spawn waiting on it, which fails reading
/// it.
#[test]
fn a_failure_in_the_programs_own_code_names_its_file() {
    let mut k = Interpreter::start();
    k.submit(1, "await runtime.spawn('x', prompt='p')");
    let asked = k.recv();
    assert_eq!(asked["t"], "agent.spawn", "{asked}");
    k.send(json!({"t": "spawned", "agent": PRIMARY, "id": asked["id"]}));
    let error = error_of(&k.result_of(1));
    let program = package().join(payload::PROGRAM);
    assert!(
        error.contains(&format!("File \"{}\", line", program.display()))
            && error.ends_with("KeyError: 'child'\n"),
        "{error}"
    );
}

/// A child `multiprocessing` starts by `spawn` or `forkserver` runs none of the
/// program: with no `__file__` in `__main__`, it does not run the program again
/// as `__mp_main__`, where the program's guard would end it.
#[test]
fn a_spawn_or_forkserver_child_runs_none_of_the_program() {
    let mut k = Interpreter::start();
    let source = py(r#"
        import multiprocessing, os
        for method in ('spawn', 'forkserver'):
            child = multiprocessing.get_context(method).Process(target=os.getpid)
            child.start()
            child.join()
            print(method, child.exitcode)
        "#);
    assert_eq!(k.output(1, &source), "spawn 0\nforkserver 0\n");
}

/// An `open` the interpreter cannot carry out is answered with why, so a host
/// waiting for the kernel need not wait out its bound; and reported, as every
/// message the interpreter ignores is. Nothing is opened.
#[test]
fn an_open_that_fails_is_answered_with_why() {
    let mut k = Interpreter::start();
    for (open, why) in [
        (
            json!({"t": "open", "agent": PRIMARY}),
            "agent 'primary' is already open",
        ),
        (
            json!({"t": "open", "agent": "a.b"}),
            "'a.b' cannot name an agent",
        ),
        (json!({"t": "open", "agent": ""}), "'' cannot name an agent"),
        (
            json!({"t": "open", "agent": "second", "main": true}),
            "agent 'primary' already has the main thread",
        ),
    ] {
        k.send(open.clone());
        let answer = k.recv();
        assert!(
            answer["t"] == "ready"
                && answer["agent"] == open["agent"]
                && answer["version"].is_null()
                && text(&answer["error"]) == why,
            "{open} was answered with {answer}"
        );
        k.await_stderr(why);
    }
    // The refused main kernel was never built, and the name is free.
    k.open("second");
    assert_eq!(
        k.output_in(
            "second",
            1,
            "import threading; print(threading.current_thread().name)"
        ),
        "kernel-second\n"
    );
}

// ---------------------------------------------------------------------------- the session module

#[test]
fn dataclasses_and_type_hints_resolve_in_each_kernel() {
    // Both resolve a string annotation through `sys.modules[cls.__module__]`,
    // which a bare dict of globals does not satisfy. The same class names in
    // two kernels resolve to their own.
    let mut k = Interpreter::start();
    k.open("sub");
    let source = py(r#"
        import sys, typing
        from dataclasses import dataclass, fields
        class Price:
            pass
        @dataclass
        class Row:
            symbol: 'str'
            price: 'Price'
        ([f.name for f in fields(Row)], typing.get_type_hints(Row)['price'] is Price,
         Row.__module__, sys.modules[__name__].__dict__ is globals())
        "#);
    assert_eq!(
        k.output(1, &source),
        "(['symbol', 'price'], True, 'outrig_session_primary', True)\n"
    );
    assert_eq!(
        k.output_in("sub", 1, &source),
        "(['symbol', 'price'], True, 'outrig_session_sub', True)\n"
    );
}

#[test]
fn the_inventory_lists_the_models_names_and_not_the_kernels() {
    let mut k = Interpreter::start();
    k.output(1, "import json\nweights = {'a': 1}\ncount = 7");
    let rows = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(n, t)| (n.to_string(), t.to_string()))
            .collect()
    };
    // `asyncio`, `runtime`, and `__outrig_echo__` are bound at boot and are not listed.
    assert_eq!(
        k.inventory(2),
        rows(&[("count", "int"), ("json", "module"), ("weights", "dict")])
    );
    // Hidden by identity, so a boot name the model rebinds is its own again.
    k.output(3, "asyncio = 'rebound'");
    assert_eq!(k.inventory(4)[0], ("asyncio".into(), "str".into()));
}

#[test]
fn the_inventory_is_bounded_and_survives_what_the_model_binds() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
            for i in range(250):
                globals()[f'v{i:03}'] = i
            globals()[1] = 'not a name'
            long_one = type('L' * 2000, (), {})()
            "#),
    );
    let rows = k.inventory(2);
    assert_eq!(rows.len(), INVENTORY_MAX);
    let (_, long_type) = rows
        .iter()
        .find(|(name, _)| name == "long_one")
        .expect("long_one is listed");
    assert_eq!(*long_type, "L".repeat(REPR_MAX));
}

// ---------------------------------------------------------------------------- descriptors

#[test]
fn generated_code_cannot_forge_a_protocol_message() {
    // stdout belongs to the protocol, and nothing the program writes reaches
    // it -- from `print`, from a raw write to fd 1, or from a child.
    let mut k = Interpreter::start();
    let result = k.exec(
        1,
        &py(r##"
            import os, subprocess, sys
            FORGED = '{"t": "result", "agent": "primary", "id": 99, "status": "ok", "output": "", "dropped": 0, "error": null, "background": []}'
            print(FORGED)
            os.write(1, FORGED.replace('99', '98').encode() + b'\n')
            subprocess.run([sys.executable, '-c', 'import sys; print(sys.argv[1])',
                            FORGED.replace('99', '97')])
            "##),
    );
    assert_eq!(result["status"], "ok", "{result}");
    let output = text(&result["output"]);
    assert!(output.contains("\"id\": 99"), "{output}");
    assert!(output.contains("\"id\": 97"), "{output}");
    assert!(!output.contains("\"id\": 98"), "{output}");
    k.await_stderr("\"id\": 98");
    assert_eq!(k.output(2, "'still in sync'"), "'still in sync'\n");
}

#[test]
fn what_no_execution_wrote_goes_to_stderr_and_no_result() {
    // A raw descriptor write names no writer. A thread started with `_thread`,
    // beneath `threading`, and a pool's initializer, which runs on a worker
    // outside every item, begin with no execution in their context. All land
    // on the stream the host records as diagnostics, never in some result --
    // while the pools' items are the execution's.
    let mut k = Interpreter::start();
    let out = k.output(
        1,
        &py(r#"
            import _thread, concurrent.futures, multiprocessing.pool, os
            os.write(1, b'RAW-ONE\n')
            os.write(2, b'RAW-TWO\n')
            done = _thread.allocate_lock()
            done.acquire()
            def bare():
                print('FROM-A-BARE-THREAD')
                done.release()
            _thread.start_new_thread(bare, ())
            done.acquire()
            executor = concurrent.futures.ThreadPoolExecutor(
                1, initializer=print, initargs=('FROM-AN-EXECUTOR-INITIALIZER',))
            executor.submit(print, 'FROM-AN-EXECUTOR-ITEM').result()
            pool = multiprocessing.pool.ThreadPool(
                1, initializer=print, initargs=('FROM-A-POOL-INITIALIZER',))
            pool.apply(print, ('FROM-A-POOL-ITEM',))
            'done'
            "#),
    );
    assert_eq!(out, "FROM-AN-EXECUTOR-ITEM\nFROM-A-POOL-ITEM\n'done'\n");
    for needle in [
        "RAW-ONE",
        "RAW-TWO",
        "FROM-A-BARE-THREAD",
        "FROM-AN-EXECUTOR-INITIALIZER",
        "FROM-A-POOL-INITIALIZER",
    ] {
        k.await_stderr(needle);
    }
}

#[test]
fn a_child_process_writes_into_its_execution() {
    let mut k = Interpreter::start();
    let out = k.output(
        1,
        &py(r#"
            import subprocess, sys
            subprocess.run([sys.executable, '-c',
                            'import sys; print("child out", flush=True); '
                            'print("child err", file=sys.stderr, flush=True)'])
            kept = subprocess.run([sys.executable, '-c', 'print("kept apart")'],
                                  capture_output=True, text=True).stdout
            subprocess.run([sys.executable, '-c', 'import sys; print("merged", file=sys.stderr)'],
                           stderr=subprocess.STDOUT)
            subprocess.Popen([sys.executable, '-c', 'print("positional")'], -1, None, None, None).wait()
            kept
            "#),
    );
    assert_eq!(
        out,
        "child out\nchild err\nmerged\npositional\n'kept apart\\n'\n"
    );
}

/// `os.system`'s output belongs to its execution, as any child's does.
#[test]
fn os_system_writes_into_its_execution() {
    let mut k = Interpreter::start();
    let out = k.output(
        1,
        &py(r#"
            import os
            os.system('echo from-system; echo from-system-err >&2')
            "#),
    );
    assert_eq!(out, "from-system\nfrom-system-err\n0\n");
}

#[test]
fn python_and_child_output_keep_their_order() {
    // Python's writes go through the execution's pipe while it runs, so they
    // queue behind a child's rather than overtaking them.
    let mut k = Interpreter::start();
    let out = k.output(
        1,
        &py(r#"
            import subprocess, sys
            print('a')
            subprocess.run([sys.executable, '-c', 'print("b")'])
            print('c', file=sys.stderr)
            subprocess.run([sys.executable, '-c', 'print("d")'], stdout=sys.stdout)
            await asyncio.to_thread(print, 'e')
            sys.stdout.buffer.write(b'f\n')
            None
            "#),
    );
    assert_eq!(out, "a\nb\nc\nd\ne\nf\n");
}

#[test]
fn a_child_started_while_warning_does_not_deadlock() {
    // `Popen.__init__` warns through `sys.stderr` while the execution's
    // descriptor is held for the spawn.
    let mut k = Interpreter::start();
    let out = k.output(
        1,
        &py(r#"
            import os, subprocess, sys
            p = subprocess.Popen([sys.executable, '-c', 'pass'], stdout=subprocess.PIPE, bufsize=1)
            p.communicate()
            r, w = os.pipe()
            subprocess.Popen([sys.executable, '-c', 'pass'], pass_fds=[r], close_fds=False).wait()
            os.close(r)
            os.close(w)
            p.returncode
            "#),
    );
    assert!(out.contains("line buffering"), "{out}");
    assert!(out.contains("pass_fds overriding close_fds"), "{out}");
    assert!(out.ends_with("0\n"), "{out}");
}

#[test]
fn a_forked_child_can_fork_again() {
    // A child closes the protocol descriptors it inherited, so the next file
    // it opens takes one of their numbers. A grandchild inherits that file,
    // and must not close it again.
    let mut k = Interpreter::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("forks");
    let out = k.output(
        1,
        &py(&format!(
            r#"
            import multiprocessing
            fork = multiprocessing.get_context('fork')
            PATH = {path:?}
            def grandchild():
                held.write('grandchild\n')
            def child():
                global held
                held = open(PATH, 'a', buffering=1)
                held.write('child\n')
                p = fork.Process(target=grandchild)
                p.start()
                p.join()
                held.write(f'grandchild exited {{p.exitcode}}\n')
            c = fork.Process(target=child)
            c.start()
            c.join()
            (c.exitcode, open(PATH).read())
            "#,
            path = path.to_str().expect("a UTF-8 temp path"),
        )),
    );
    assert_eq!(out, "(0, 'child\\ngrandchild\\ngrandchild exited 0\\n')\n");
}

#[test]
fn stdin_is_not_the_protocol() {
    let mut k = Interpreter::start();
    let result = k.exec(1, "input()");
    assert_eq!(result["status"], "error");
    assert!(text(&result["error"]).contains("EOFError"), "{result}");
    let out = k.output(
        2,
        &py(r#"
            import subprocess, sys
            subprocess.run([sys.executable, '-c', 'import sys; print(repr(sys.stdin.read()))'])
            None
            "#),
    );
    assert_eq!(out, "''\n");
    // Neither read a line meant for the reader.
    assert_eq!(k.output(3, "'still in sync'"), "'still in sync'\n");
}

// ---------------------------------------------------------------------------- agents

#[test]
fn two_agents_keep_separate_namespaces() {
    let mut k = Interpreter::start();
    k.open("sub");
    assert_eq!(k.output(1, "x = 'primary'"), "");
    let missing = k.exec_in("sub", 1, "x");
    assert_eq!(missing["status"], "error");
    assert!(text(&missing["error"]).contains("NameError"), "{missing}");

    assert_eq!(k.output_in("sub", 2, "y = 'sub'"), "");
    let missing = k.exec(2, "y");
    assert!(text(&missing["error"]).contains("NameError"), "{missing}");

    // The primary holds the main thread, the only one a signal handler runs on.
    let on_main = "import threading\nthreading.current_thread() is threading.main_thread()";
    assert_eq!(k.output(3, on_main), "True\n");
    assert_eq!(k.output_in("sub", 3, on_main), "False\n");
}

/// `import outrig` works in the first kernel and in one opened later, and in
/// each `outrig.runtime` is that kernel's own runtime.
#[test]
fn outrig_imports_in_every_kernel_as_that_kernels_runtime() {
    let mut k = Interpreter::start();
    k.open("sub");
    let probe = |agent: &str| {
        format!(
            "import outrig, __main__\n\
             mine = __main__._kernels[{agent:?}].runtime\n\
             print(outrig.runtime.history is runtime.history is mine.history, \
             outrig.runtime.channels is runtime.channels, \
             outrig.runtime.history is __main__._kernels['primary'].runtime.history, \
             type(outrig.runtime) is type(runtime), outrig.runtime)"
        )
    };
    assert_eq!(
        k.output(1, &probe("primary")),
        "True True True False <runtime: channels 'user'>\n"
    );
    assert_eq!(
        k.output_in("sub", 1, &probe("sub")),
        "True True False False <runtime: channels 'user'>\n"
    );
}

/// `outrig.config`, `outrig.Session` and the rest of a host program's names are
/// absent in a kernel, so `hasattr` answers, and reading one says where it
/// exists. No kernel holds the view, or owns a session.
#[test]
fn a_host_programs_names_are_absent_in_a_kernel() {
    let mut k = Interpreter::start();
    let probe = "import outrig\n\
                 names = ('config', 'Session', 'Mount', 'Event', 'Missed', 'ShutdownReport',\n\
                          'ShutdownException', 'current_session')\n\
                 print([name for name in names if hasattr(outrig, name)])\n\
                 try:\n    outrig.Session\n\
                 except AttributeError as e:\n    print(e)";
    assert_eq!(
        k.output(1, probe),
        "[]\noutrig.Session exists only in a program `outrig run-new` runs on the host, \
         and this Python is not one\n"
    );
}

/// A module in the workspace, imported once, reaches the runtime of whichever
/// kernel calls it -- through `outrig.runtime`, and through the name a
/// top-level `from outrig import runtime` bound when the first kernel
/// imported it.
#[test]
fn a_module_imported_once_reaches_each_callers_runtime() {
    let workspace = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        workspace.path().join("shared.py"),
        py(r#"
        import outrig
        from outrig import runtime

        def runtimes():
            return outrig.runtime.history, runtime.history
        "#),
    )
    .expect("write");
    let mut k = Interpreter::spawn(&Start {
        dir: Some(workspace.path()),
        ..Start::default()
    });
    k.open("sub");
    let probe = "import shared\n\
                 shared.importers = getattr(shared, 'importers', []) + [runtime]\n\
                 print([h is runtime.history for h in shared.runtimes()], len(shared.importers))";
    assert_eq!(k.output(1, probe), "[True, True] 1\n");
    assert_eq!(
        k.output_in("sub", 1, probe),
        "[True, True] 2\n",
        "one module, imported once"
    );
}

/// `outrig.runtime` follows the execution into a `to_thread` worker and a
/// `threading.Thread`. Where no execution's context reaches -- a context of
/// its own, a thread `_thread` starts -- it raises, saying how to carry one.
#[test]
fn outrig_runtime_follows_the_execution_into_threads_and_says_where_it_cannot() {
    let mut k = Interpreter::start();
    let out = k.output(
        1,
        &py(r#"
        import _thread, contextvars, threading, outrig
        def mine():
            return outrig.runtime.history is runtime.history
        print('to_thread', await asyncio.to_thread(mine))
        seen = []
        thread = threading.Thread(target=lambda: seen.append(mine()))
        thread.start()
        thread.join()
        print('Thread', seen)
        def outside(fn):
            try:
                return fn()
            except Exception as e:
                return f'{type(e).__name__}: {e}'
        print(outside(lambda: contextvars.Context().run(mine)))
        print(outside(lambda: contextvars.Context().run(lambda: outrig.bindings['fx'])))
        print(contextvars.Context().run(repr, outrig.runtime))
        done = threading.Event()
        started = []
        _thread.start_new_thread(lambda: (started.append(outside(mine)), done.set()), ())
        done.wait(10)
        print('start_new_thread', started[0].split(':')[0])
        "#),
    );
    let outside = |name: &str| {
        format!(
            "RuntimeError: outrig.{name} is the calling execution's, and this code runs outside \
             every execution: in a thread started with _thread.start_new_thread, say, or a \
             pool's initializer, or a context of its own. Carry the execution's context to it -- \
             start the thread with threading.Thread, hand the work to asyncio.to_thread, or run \
             it through contextvars.copy_context().run(...) called inside the execution"
        )
    };
    assert_eq!(
        out,
        format!(
            "to_thread True\n\
             Thread [True]\n\
             {}\n\
             {}\n\
             <outrig.runtime, outside every execution>\n\
             start_new_thread RuntimeError\n",
            outside("runtime"),
            outside("bindings"),
        )
    );
}

#[test]
fn deep_recursion_off_the_main_thread_raises_rather_than_crashing() {
    // musl's default thread stack overflows before CPython's recursion limit
    // is reached, which kills the process -- every agent with it.
    let mut k = Interpreter::start();
    k.open("sub");
    let deep = k.exec_in("sub", 1, "import json\njson.loads('[' * 100000)");
    assert!(text(&deep["error"]).contains("RecursionError"), "{deep}");
    let nested = "x = []\nfor _ in range(100000):\n    x = [x]\nlen(repr(x))";
    let deep = k.exec_in("sub", 2, nested);
    assert!(text(&deep["error"]).contains("RecursionError"), "{deep}");
    assert_eq!(k.output(1, "'primary unharmed'"), "'primary unharmed'\n");
}

#[test]
fn a_child_interpreter_inherits_safe_thread_stacks() {
    let mut k = Interpreter::start();
    let script = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        script.path(),
        r#"
import json
import threading

def recurse():
    for operation in (lambda: json.loads('[' * 100000), nested_repr):
        try:
            operation()
        except RecursionError:
            print('RecursionError')
        else:
            raise AssertionError('recursion did not raise')

def nested_repr():
    x = []
    for _ in range(100000):
        x = [x]
    repr(x)

assert threading.stack_size() == 0  # use the binary's default
thread = threading.Thread(target=recurse)
thread.start()
thread.join()
"#,
    )
    .unwrap();
    let result = k.exec(1, &format!(
        "import subprocess, sys\nr = subprocess.run([sys.executable, {:?}], capture_output=True, text=True)\nprint(r.returncode)\nprint(r.stdout, end='')\nprint(r.stderr, end='')",
        script.path().to_str().unwrap()
    ));
    assert_eq!(
        result["output"], "0\nRecursionError\nRecursionError\n",
        "{result}"
    );
}

#[test]
fn agents_run_at_the_same_time() {
    // The primary can finish only once the sub-agent has run, so this passes
    // only if one agent's running execution does not hold the other's slot.
    let mut k = Interpreter::start();
    k.open("sub");
    let flag = Flag::new();
    let waits = format!("{}\n'primary saw it'", flag.awaited());
    k.submit(1, &waits);
    let raises = format!("open({}, 'w').close()\n'sub raised it'", flag.py());
    k.submit_in("sub", 1, &raises);

    // Either may report first.
    let results = [k.recv(), k.recv()];
    assert_eq!(result_from(&results, "sub")["output"], "'sub raised it'\n");
    assert_eq!(
        result_from(&results, PRIMARY)["output"],
        "'primary saw it'\n"
    );
}

/// The one of `results` from `agent`.
fn result_from<'a>(results: &'a [Value], agent: &str) -> &'a Value {
    let result = results.iter().find(|m| m["agent"] == agent);
    result.unwrap_or_else(|| panic!("no result from {agent}: {results:?}"))
}

// ---------------------------------------------------------------------------- attribution

#[test]
fn a_background_task_is_billed_to_the_execution_that_started_it() {
    let mut k = Interpreter::start();
    let started = k.exec(
        1,
        &py(r#"
            release = asyncio.Event()
            async def noisy():
                await release.wait()
                print('N' * 5000)
            chatter = asyncio.ensure_future(noisy())
            "#),
    );
    assert_eq!(started["output"], "");

    // The task prints while 2 holds the slot, and 2 then fills its own budget
    // exactly. Had one byte of the noise been billed to 2, 2 would have
    // dropped something.
    let result = k.exec(
        2,
        &format!(
            "release.set()\nawait chatter\nprint('B' * {})",
            OUTPUT_MAX - 1
        ),
    );
    let own = format!("{}\n", "B".repeat(OUTPUT_MAX - 1));
    assert_eq!(text(&result["output"]), own, "{result}");
    assert_eq!(result["dropped"], 0);
    // Reported beside it, billed to 1, and bounded on its own: the newest
    // `BG_MAX` bytes, and a count of the rest.
    assert_eq!(
        result["background"],
        json!([{"id": 1, "output": format!("{}\n", "N".repeat(BG_MAX - 1)),
                "dropped": 5001 - BG_MAX}])
    );
}

#[test]
fn exceptions_asyncio_catches_are_billed_to_their_execution() {
    // asyncio reports a task's unretrieved exception from wherever the task is
    // collected, and a failing callback from its loop, with no execution in
    // context either way -- but the traceback is often the whole story.
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
            async def boom():
                await asyncio.sleep(0)
                raise ValueError('lost in the background')
            asyncio.ensure_future(boom())
            asyncio.get_running_loop().call_soon(lambda: 1 / 0)
            None
            "#),
    );
    let result = k.exec(2, "import gc\ngc.collect()\nawait asyncio.sleep(0)\nNone");
    assert_eq!(result["output"], "", "{result}");
    let billed = background_text(&result, 1);
    assert!(billed.contains("lost in the background"), "{result}");
    assert!(billed.contains("Exception in callback"), "{result}");
    assert!(billed.contains("ZeroDivisionError"), "{result}");
}

#[test]
fn an_exit_raised_in_a_background_task_ends_only_that_task() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
            async def leave():
                await asyncio.sleep(0)
                raise SystemExit(3)
            leaving = asyncio.ensure_future(leave())
            "#),
    );
    k.await_stderr("SystemExit escaped its event loop");
    assert_eq!(
        k.output(2, "type(leaving.exception()).__name__"),
        "'SystemExit'\n"
    );
}

#[test]
fn a_thread_is_billed_to_the_execution_that_started_it() {
    // Everything the thread causes is the execution's: its prints, a child it
    // runs, and the report of an exception it did not catch. What it writes
    // once the execution has reported is that execution's background.
    let mut k = Interpreter::start();
    let out = k.output(
        1,
        &py(r#"
            import subprocess, sys, threading
            def work():
                print('FROM-A-THREAD')
                subprocess.run([sys.executable, '-c', 'print("FROM-ITS-CHILD")'])
                raise ValueError('the thread failed')
            t = threading.Thread(target=work)
            t.start()
            t.join()
            go = threading.Event()
            def later():
                go.wait()
                print('LATE-THREAD')
            late = threading.Thread(target=later)
            late.start()
            "#),
    );
    assert!(out.starts_with("FROM-A-THREAD\nFROM-ITS-CHILD\n"), "{out}");
    assert!(out.contains("ValueError: the thread failed"), "{out}");

    let result = k.exec(2, "go.set()\nlate.join()\nprint('MINE')");
    assert_eq!(result["output"], "MINE\n", "{result}");
    assert_eq!(
        result["background"],
        json!([{"id": 1, "output": "LATE-THREAD\n", "dropped": 0}])
    );
}

#[test]
fn pool_items_are_billed_to_the_execution_that_submitted_them() {
    // Each pool's worker is started for 1 and serves 2 as well. An item, or a
    // callback, is billed to the execution that submitted it, whichever
    // worker runs it and however late -- and two items of one `map`, running
    // at the same time on two workers, each in a copy of its own.
    let mut k = Interpreter::start();
    let out = k.output(
        1,
        &py(r#"
            import concurrent.futures, multiprocessing.pool, threading
            loop = asyncio.get_running_loop()
            executor = concurrent.futures.ThreadPoolExecutor(1)
            pool = multiprocessing.pool.ThreadPool(1)
            executor.submit(print, 'EXECUTOR-1').result()
            await loop.run_in_executor(None, print, 'DEFAULT-1')
            pool.apply(print, ('POOL-1',))
            go = threading.Event()
            def later():
                go.wait()
                print('EXECUTOR-LATE-1')
            executor.submit(later)
            None
            "#),
    );
    assert_eq!(out, "EXECUTOR-1\nDEFAULT-1\nPOOL-1\n");

    // The late item holds the executor's one worker until 2 releases it, so it
    // writes while 2 runs, before 2's own item.
    let result = k.exec(
        2,
        &py(r#"
            go.set()
            executor.submit(print, 'EXECUTOR-2').result()
            await loop.run_in_executor(None, print, 'DEFAULT-2')
            await asyncio.to_thread(print, 'TO-THREAD-2')
            pool.map(print, ['MAP-2'])
            pool.apply_async(int, callback=lambda _: print('CALLBACK-2')).wait()
            list(pool.imap(print, ['IMAP-2']))
            None
            "#),
    );
    assert_eq!(
        text(&result["output"]),
        "EXECUTOR-2\nDEFAULT-2\nTO-THREAD-2\nMAP-2\nCALLBACK-2\nIMAP-2\n",
        "{result}"
    );
    assert_eq!(result["dropped"], 0);
    assert_eq!(
        result["background"],
        json!([{"id": 1, "output": "EXECUTOR-LATE-1\n", "dropped": 0}])
    );

    // The barrier holds each item until the other is running too. Its timeout
    // is a hang guard, never waited out when both items are running. Each line
    // is one write: `print` makes two, and two threads' can interleave.
    let guard = TIMEOUT.as_secs() / 2;
    let out = k.output(
        3,
        &py(&format!(
            r#"
            import sys
            wide = multiprocessing.pool.ThreadPool(2)
            meet = threading.Barrier(2, timeout={guard})
            def together(text):
                meet.wait()
                sys.stdout.write(text + '\n')
            wide.map(together, ['WIDE-3A', 'WIDE-3B'], chunksize=1)
            None
            "#
        )),
    );
    let mut lines: Vec<&str> = out.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["WIDE-3A", "WIDE-3B"], "{out}");
}

#[test]
fn a_callback_is_billed_to_the_execution_that_added_it() {
    // A callback runs on whichever thread finishes the work: a pool's own
    // worker, inside work 1 submitted, or a process pool's manager thread,
    // which 1 started. Each of these is 2's, and so is the report of one that
    // raises, which `Future` would log once the callback's context had been
    // left for 1's. `shutdown()` waits for the callbacks: a worker runs them
    // inside `set_result`, and the manager thread finishes every item first.
    let mut k = Interpreter::start();
    let out = k.output(
        1,
        &py(r#"
            import concurrent.futures, multiprocessing, threading
            fork = multiprocessing.get_context('fork')
            executor = concurrent.futures.ThreadPoolExecutor(1)
            processes = concurrent.futures.ProcessPoolExecutor(1, mp_context=fork)
            pool = fork.Pool(1)
            go = threading.Event()
            pending = executor.submit(go.wait)
            processes.submit(abs, -1).result()
            pool.apply(abs, (-1,))
            None
            "#),
    );
    assert_eq!(out, "");

    let result = k.exec(
        2,
        &py(r#"
            pending.add_done_callback(lambda _: print('EXECUTOR-DONE-2'))
            pending.add_done_callback(lambda _: 1 / 0)
            go.set()
            executor.shutdown()
            processes.submit(abs, -1).add_done_callback(lambda _: print('PROCESSES-DONE-2'))
            processes.shutdown()
            pool.apply_async(abs, (-1,), callback=lambda _: print('POOL-CALLBACK-2')).wait()
            None
            "#),
    );
    assert_eq!(result["status"], "ok", "{result}");
    let out = text(&result["output"]);
    assert!(
        out.starts_with("EXECUTOR-DONE-2\nexception calling callback for <Future"),
        "{out}"
    );
    assert!(out.contains("ZeroDivisionError"), "{out}");
    assert!(
        out.ends_with("PROCESSES-DONE-2\nPOOL-CALLBACK-2\n"),
        "{out}"
    );
    assert_eq!(result["background"], json!([]));
}

/// A future or a result keeps its callbacks for as long as it is kept, so a
/// callback lets go of the context it was added in once it has run, and a
/// result's pair once the result has settled -- whether it ran one of them,
/// neither, or settled at once as a `map` of nothing does -- and keeps nothing
/// of its execution. The workers are joined first: a result is available
/// before the worker that produced it has let go of its item.
#[test]
fn a_callback_that_has_run_holds_no_context() {
    let mut k = Interpreter::start();
    let out = k.output(
        1,
        &py(r#"
            import concurrent.futures, contextvars, gc, multiprocessing.pool, threading, weakref
            class Marker:
                pass
            marker = contextvars.ContextVar('marker')
            executor = concurrent.futures.ThreadPoolExecutor(1)
            pool = multiprocessing.pool.ThreadPool(1)
            def register():
                held = Marker()
                marker.set(held)
                go = threading.Event()
                future = executor.submit(go.wait)
                future.add_done_callback(lambda _: None)
                go.set()
                future.result()
                ran = pool.apply_async(
                    abs, (-1,), callback=lambda _: None, error_callback=lambda _: None)
                unused = pool.apply_async(abs, (-1,), error_callback=lambda _: None)
                empty = pool.map_async(
                    abs, [], callback=lambda _: None, error_callback=lambda _: None)
                for result in (ran, unused, empty):
                    result.wait()
                return weakref.ref(held), future, ran, unused, empty
            kept = contextvars.copy_context().run(register)
            executor.shutdown()
            pool.close()
            pool.join()
            gc.collect()
            print('marker released:', kept[0]() is None)
            "#),
    );
    assert_eq!(out, "marker released: True\n");
}

/// `start` can raise before a thread exists -- the system refused one -- or
/// after one does, interrupted while waiting for it to come up. A thread that
/// never runs never takes its context off, so `start` does; one that runs is
/// billed as any other.
#[test]
fn a_thread_that_never_started_holds_no_execution() {
    let mut k = Interpreter::start();
    let out = k.output(
        1,
        &py(r#"
            import threading
            real = threading._start_joinable_thread
            def refuse(*args, **kwargs):
                raise RuntimeError("can't start new thread")
            threading._start_joinable_thread = refuse
            refused = threading.Thread(target=print, args=('NEVER',))
            try:
                refused.start()
            except RuntimeError as e:
                print('refused:', e)
            finally:
                threading._start_joinable_thread = real
            print('context kept:', '_outrig_context' in refused.__dict__)

            class Interrupted(threading.Event):
                waits = 0
                def wait(self, timeout=None):
                    self.waits += 1
                    if self.waits == 1:
                        raise RuntimeError('interrupted while waiting')
                    return super().wait(timeout)
            late = threading.Thread(target=print, args=('LATE-BUT-MINE',))
            late._started = Interrupted()
            try:
                late.start()
            except RuntimeError as e:
                raised = e
            threading.Event.wait(late._started)
            late.join()
            print('start raised:', raised)
            "#),
    );
    assert_eq!(
        out,
        "refused: can't start new thread\ncontext kept: False\nLATE-BUT-MINE\n\
         start raised: interrupted while waiting\n"
    );
}

#[test]
fn a_child_is_billed_to_its_execution_not_the_one_running_when_it_writes() {
    let mut k = Interpreter::start();
    let flag = Flag::new();
    bind_children(&mut k, 1, &flag);

    // 2 starts a child and returns before the child writes a byte.
    let started = k.exec(2, "a_child = wait_then_write(20000, 'a')");
    assert_eq!(started["output"], "");

    // 3 releases it, waits for all 20000 bytes to be written, then fills its
    // own budget exactly. None of 2's bytes may be in 3's output or in its
    // count of what it dropped.
    let result = k.exec(
        3,
        &format!("open(FLAG, 'w').close()\na_child.wait()\nwrite({OUTPUT_MAX}, 'b')"),
    );
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(text(&result["output"]), "b".repeat(OUTPUT_MAX));
    assert_eq!(result["dropped"], 0);

    // Every one of 2's bytes is accounted to 2, as kept output or as a count,
    // across as many results as the drain takes to deliver them.
    let (mut kept, mut dropped, mut id, mut next) = (String::new(), 0, 3, result);
    eventually(
        || {
            let (more, more_dropped) = billed_only_to(&next, 2);
            kept.push_str(&more);
            dropped += more_dropped;
            if kept.len() + dropped >= 20000 {
                return Some(());
            }
            id += 1;
            next = k.exec(id, "None");
            assert_eq!(next["output"], "");
            None
        },
        || "all of 2's bytes billed to 2".into(),
    );
    assert_eq!(kept.len() + dropped, 20000);
    assert!(kept.chars().all(|c| c == 'a'), "{kept}");
}

#[test]
fn a_child_started_after_its_execution_reported_is_still_billed_to_it() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
            import sys
            go = asyncio.Event()
            async def later():
                await go.wait()
                child = await asyncio.create_subprocess_exec(
                    sys.executable, '-c', 'print("LATE-CHILD")')
                await child.wait()
            task = asyncio.ensure_future(later())
            "#),
    );
    let result = k.exec(2, "go.set()\nawait task\n'done'");
    assert_eq!(result["output"], "'done'\n");

    let (mut id, mut next) = (2, result);
    eventually(
        || {
            if background_text(&next, 1).contains("LATE-CHILD") {
                return Some(());
            }
            id += 1;
            next = k.exec(id, "None");
            None
        },
        || "the late child's output, billed to 1".into(),
    );
}

#[test]
fn a_fork_is_billed_to_its_execution_before_and_after_it_reported() {
    // The fork copies the interpreter, and with it the execution the forking
    // context names -- after it has reported, one whose pipe is closed. What
    // the child writes has to reach this process either way.
    let mut k = Interpreter::start();
    let during = k.output(
        1,
        &py(r#"
            import multiprocessing
            fork = multiprocessing.get_context('fork')
            during = fork.Process(target=print, args=('IN-THE-BODY',))
            during.start()
            during.join()
            go = asyncio.Event()
            def fails():
                print('FROM-THE-FORK')
                raise ValueError('the fork failed')
            async def later():
                await go.wait()
                p = fork.Process(target=fails)
                p.start()
                p.join()
                return p.exitcode
            task = asyncio.ensure_future(later())
            "#),
    );
    assert_eq!(during, "IN-THE-BODY\n");
    let result = k.exec(2, "go.set()\nawait task");
    assert_eq!(result["output"], "1\n", "{result}");

    let (mut billed, mut id, mut next) = (String::new(), 2, result);
    eventually(
        || {
            billed.push_str(&background_text(&next, 1));
            if billed.contains("FROM-THE-FORK") && billed.contains("the fork failed") {
                return Some(());
            }
            id += 1;
            next = k.exec(id, "None");
            None
        },
        || "the fork's output, billed to 1".into(),
    );
}

#[test]
fn empty_background_writes_leave_nothing_behind() {
    // Zero bytes count nothing against the backlog's bound, so they must not
    // take a place in it either.
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
            import sys
            go = asyncio.Event()
            async def quiet():
                await go.wait()
                for _ in range(1000):
                    print('', end='')
                    sys.stdout.buffer.write(b'')
                print('real', end='')
            task = asyncio.ensure_future(quiet())
            "#),
    );
    let held = "go.set()\nawait task\nimport __main__\nlen(__main__._kernels['primary']._bg)";
    let result = k.exec(2, held);
    assert_eq!(result["output"], "1\n", "{result}");
    assert_eq!(background_text(&result, 1), "real");
}

#[test]
fn a_result_does_not_wait_for_a_descendant_holding_its_pipe() {
    let mut k = Interpreter::start();
    let started = k.exec(
        1,
        &py(r#"
            import subprocess, sys
            holder = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])
            "#),
    );
    assert_eq!(started["status"], "ok");
    // The child outlived the result it would otherwise have held up.
    assert_eq!(k.output(2, "holder.poll() is None"), "True\n");
    k.output(3, "holder.kill()\nholder.wait()");
    assert!(!k.stderr().contains("did not settle"), "{}", k.stderr());
}

#[test]
fn closing_stdin_ends_the_interpreter_even_mid_execution() {
    // A loop that never yields cannot be what keeps a dead session alive.
    let mut k = Interpreter::start();
    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 1,
                  "src": "import os\nos.write(2, b'SPINNING\\n')\nwhile True: pass"}));
    k.await_stderr("SPINNING");
    k.stdin.take();
    assert!(k.exit_status().success());
}

// ---------------------------------------------------------------------------- interrupts

impl Interpreter {
    /// Submit `source` to `agent` without waiting for its result.
    fn submit_in(&mut self, agent: &str, id: u64, source: &str) {
        self.send(json!({"t": "exec", "agent": agent, "id": id, "src": source}));
    }

    /// Submit `source` to the primary without waiting for its result.
    fn submit(&mut self, id: u64, source: &str) {
        self.submit_in(PRIMARY, id, source);
    }

    fn cancel(&mut self, id: u64) {
        self.send(json!({"t": "cancel", "agent": PRIMARY, "id": id}));
    }

    fn interrupt(&mut self, id: u64, runaway: bool) {
        self.send(json!({"t": "interrupt", "agent": PRIMARY, "id": id, "runaway": runaway}));
    }

    /// The CPU time the primary's loop thread has used. Answered on the
    /// reader thread, so it answers while the loop is not turning.
    fn cpu(&mut self, id: u64) -> f64 {
        self.send(json!({"t": "cpu", "agent": PRIMARY, "id": id}));
        let reply = self.recv();
        assert!(reply["t"] == "cpu" && reply["id"] == id, "got: {reply}");
        reply["seconds"].as_f64().expect("seconds")
    }

    /// The next message, which must be execution `id`'s result.
    fn result_of(&mut self, id: u64) -> Value {
        let result = self.recv();
        assert!(
            result["t"] == "result" && result["id"] == id,
            "expected the result of {id}, got: {result}"
        );
        result
    }

    /// An inventory round trip. Answered on the loop, so it proves the loop
    /// turns and that nothing it had queued before -- a result included --
    /// is still to come.
    fn loop_turns(&mut self, id: u64) {
        self.inventory(id);
    }

    /// stderr up to a line execution `id` writes. The main thread writes both
    /// that line and any "escaped its event loop" diagnostic, so whatever the
    /// main thread wrote before running `id` is in what this returns.
    fn stderr_through(&mut self, id: u64) -> String {
        let marker = format!("THROUGH {id}");
        self.output(id, &format!("import os\nos.write(2, b'{marker}\\n')\nNone"));
        self.await_stderr(&marker);
        self.stderr()
    }

    fn ticks(&self) -> usize {
        self.stderr().matches("tick\n").count()
    }

    /// Wait until the spinning body has ticked twice more, so any signal
    /// already sent has been handled: the handler runs at the next bytecode
    /// boundary, and ticking is past several.
    fn still_spinning(&self) {
        let seen = self.ticks();
        eventually(
            || (self.ticks() >= seen + 2).then_some(()),
            || format!("two more ticks after {seen}; stderr: {}", self.stderr()),
        );
    }
}

/// A body that never yields. It says so once, then ticks on stderr now and
/// then, so a test can tell it is still spinning.
fn spinning(label: &str) -> String {
    py(&format!(
        r#"
        import os
        os.write(2, b'{label}\n')
        i = 0
        while True:
            i += 1
            if i % 200000 == 0:
                os.write(2, b'tick\n')
        "#
    ))
}

/// The interpreter's own marker on a `KeyboardInterrupt` it raised.
const INTERRUPTED: &str = "KeyboardInterrupt: interrupted by outrig";

fn error_of(result: &Value) -> String {
    assert_eq!(result["status"], "error", "{result}");
    text(&result["error"])
}

#[test]
fn a_wedge_is_interrupted_and_the_interpreter_carries_on() {
    let mut k = Interpreter::start();
    // The prototype's evidence was 5 of 5; this is ten in a row, one process.
    for round in 0..10 {
        let id = 1 + 2 * round;
        let label = format!("SPINNING {round}");
        k.submit(id, &spinning(&label));
        k.await_stderr(&label);
        k.interrupt(id, false);
        let error = error_of(&k.result_of(id));
        assert!(error.contains(INTERRUPTED), "{error}");
        assert!(error.contains("File \"<execution>\""), "{error}");
        assert!(
            !error.contains("_on_sigint"),
            "the handler's frame: {error}"
        );
        assert_eq!(k.output(id + 1, "1 + 1"), "2\n");
    }
}

#[test]
fn a_sigint_nobody_armed_changes_nothing() {
    let mut k = Interpreter::start();
    k.output(1, "kept = 41");
    let pid = Pid::from_raw(i32::try_from(k.child.id()).expect("a pid"));

    // Idle: a raw signal, and requests naming an execution that holds nothing.
    nix::sys::signal::kill(pid, Signal::SIGINT).expect("signal it");
    k.interrupt(1, false);
    k.interrupt(1, true);
    k.cancel(1);
    k.interrupt(7, true);
    k.cancel(7);
    k.loop_turns(2);
    assert_eq!(k.output(3, "kept + 1"), "42\n");

    // Spinning: agent code sending itself SIGINT is not an interrupt either.
    k.submit(4, &spinning("SPINNING"));
    k.await_stderr("SPINNING");
    nix::sys::signal::kill(pid, Signal::SIGINT).expect("signal it");
    k.still_spinning();
    k.interrupt(4, false);
    assert!(error_of(&k.result_of(4)).contains(INTERRUPTED));

    let stderr = k.stderr_through(5);
    assert!(!stderr.contains("escaped its event loop"), "{stderr}");
    assert_eq!(k.output(6, "kept"), "41\n");
}

#[test]
fn an_await_that_never_resolves_is_cancelled() {
    let mut k = Interpreter::start();
    k.submit(1, "await asyncio.get_running_loop().create_future()");
    k.loop_turns(2);
    k.cancel(1);
    let error = error_of(&k.result_of(1));
    assert!(error.contains("CancelledError"), "{error}");
    assert!(error.contains("File \"<execution>\""), "{error}");
    assert_eq!(k.output(3, "1 + 1"), "2\n");
}

/// The wrong remedy for a suspended execution is a signal: the main thread is
/// in the loop, not in agent code, and a `KeyboardInterrupt` there would land
/// in the loop's own bookkeeping. The handler declines, and the cancel that
/// is the right remedy still works.
#[test]
fn an_interrupt_leaves_a_suspended_execution_to_its_cancel() {
    let mut k = Interpreter::start();
    k.submit(1, "await asyncio.get_running_loop().create_future()");
    k.loop_turns(2);
    k.interrupt(1, false);
    k.interrupt(1, true);
    // Still holding its slot, and nothing reported: the next message is this.
    k.loop_turns(3);
    k.submit(4, "4");
    let refused = k.result_of(4);
    assert_eq!(refused["status"], "refused", "{refused}");
    assert_eq!(refused["holder"], 1);

    k.cancel(1);
    assert!(error_of(&k.result_of(1)).contains("CancelledError"));
    let stderr = k.stderr_through(5);
    assert!(!stderr.contains("escaped its event loop"), "{stderr}");
}

#[test]
fn a_late_cancel_or_interrupt_does_not_reach_the_next_execution() {
    let mut k = Interpreter::start();
    assert_eq!(k.output(1, "'first'"), "'first'\n");
    let (blocking, awaiting) = (Flag::new(), Flag::new());
    let source = format!(
        "import os\nos.write(2, b'BLOCKING\\n')\n{}\n{}\n'second'",
        blocking.blocked(),
        awaiting.awaited()
    );
    k.submit(2, &source);

    // 2 in synchronous agent code, where an interrupt for it would land.
    k.await_stderr("BLOCKING");
    k.interrupt(1, false);
    k.interrupt(1, true);
    k.cancel(1);
    blocking.raise();

    // 2 suspended, where a cancel for it would land.
    k.loop_turns(3);
    k.cancel(1);
    k.interrupt(1, false);
    k.loop_turns(4);
    awaiting.raise();
    assert_eq!(text(&k.result_of(2)["output"]), "'second'\n");
}

/// A coroutine cancelled before its first step never enters its own `try`, so
/// a cancel delivered then would leave an execution that never reports.
#[test]
fn a_cancel_before_the_first_step_is_reported_rather_than_lost() {
    let mut k = Interpreter::start();
    let hold = Flag::new();
    let source = format!(
        "async def hold():\n    import os\n    os.write(2, b'HOLDING\\n')\n{}\nheld = asyncio.create_task(hold())",
        indent(&hold.blocked())
    );
    k.output(1, &source);
    k.await_stderr("HOLDING");

    // Admitted, and queued behind the task holding the loop; then cancelled.
    k.submit(2, "import os\nos.write(2, b'RAN\\n')");
    k.cancel(2);
    // The reader thread handles lines in order, so once it answers, the cancel
    // is queued on the loop behind the start and ahead of anything the
    // released loop schedules.
    k.cpu(3);
    hold.raise();

    let error = error_of(&k.result_of(2));
    assert!(error.contains("stopped before it started"), "{error}");
    let stderr = k.stderr_through(4);
    assert!(!stderr.contains("RAN"), "its body ran: {stderr}");
}

#[test]
fn an_execution_that_catches_its_cancel_keeps_the_slot_until_it_replies() {
    let mut k = Interpreter::start();
    let flag = Flag::new();
    let source = format!(
        "import os\ntry:\n    await asyncio.get_running_loop().create_future()\n\
         except asyncio.CancelledError:\n    os.write(2, b'CAUGHT\\n')\n{}\n'finished anyway'",
        flag.awaited()
    );
    k.submit(1, &source);
    k.loop_turns(2);
    k.cancel(1);
    k.await_stderr("CAUGHT");

    k.submit(3, "3");
    let refused = k.result_of(3);
    assert_eq!(refused["status"], "refused", "{refused}");
    assert_eq!(refused["holder"], 1);

    flag.raise();
    assert_eq!(text(&k.result_of(1)["output"]), "'finished anyway'\n");
    assert_eq!(k.output(4, "4"), "4\n");
}

/// A task an execution left running wedges the loop after that execution has
/// reported. The next submission is admitted but cannot start; interrupting
/// it ends the task that holds the loop, and the submission then runs. The
/// task's death is billed to the execution that started it, once.
#[test]
fn a_background_wedge_is_interrupted_for_the_submission_it_blocks() {
    let mut k = Interpreter::start();
    let source = format!(
        "async def spin():\n    await asyncio.sleep(0)\n{}\nspinner = asyncio.create_task(spin())",
        indent(&spinning("SPINNING"))
    );
    k.output(1, &source);
    k.await_stderr("SPINNING");

    k.submit(2, "'next'");
    k.interrupt(2, false);
    let result = k.result_of(2);
    assert_eq!(text(&result["output"]), "'next'\n", "{result}");
    let billed = background_text(&result, 1);
    assert!(billed.contains("outrig interrupted a task"), "{result}");
    assert!(billed.contains(INTERRUPTED), "{result}");
    assert!(billed.contains("in spin"), "{result}");

    // Not retrieved here: that is the interpreter's to have done, or asyncio
    // reports the same death again when the task is collected.
    assert_eq!(k.output(3, "spinner.done()"), "True\n");
    let collected = k.exec(4, "del spinner\nimport gc\ngc.collect()\nNone");
    assert_eq!(
        collected["background"],
        json!([]),
        "reported twice: {collected}"
    );
}

/// The same wedge while another execution is suspended. An interrupt scoped to
/// that execution does not touch the task, which is not its code; one the host
/// has judged a runaway does. The suspended execution keeps waiting through
/// both, and its own cancel still ends it.
#[test]
fn a_background_wedge_beside_a_suspended_execution() {
    let mut k = Interpreter::start();
    let source = format!(
        "go = asyncio.Event()\nasync def spin():\n    await go.wait()\n{}\n\
         spinner = asyncio.create_task(spin())",
        indent(&spinning("SPINNING"))
    );
    k.output(1, &source);
    k.submit(
        2,
        "go.set()\nawait asyncio.get_running_loop().create_future()",
    );
    k.await_stderr("SPINNING");

    k.interrupt(2, false);
    k.still_spinning();

    k.interrupt(2, true);
    k.loop_turns(3);
    k.cancel(2);
    let result = k.result_of(2);
    assert!(error_of(&result).contains("CancelledError"), "{result}");
    let billed = background_text(&result, 1);
    assert!(billed.contains(INTERRUPTED), "not billed to 1: {result}");
    assert_eq!(background_text(&result, 2), "", "{result}");
}

#[test]
fn the_cpu_clock_tells_a_spinning_loop_from_a_blocked_one() {
    let mut k = Interpreter::start();
    let flag = Flag::new();
    // A rate needs a window of wall time; the bounds are loose on purpose.
    let window = Duration::from_millis(500);
    let share = |k: &mut Interpreter, first: u64| {
        let before = k.cpu(first);
        let started = Instant::now();
        std::thread::sleep(window);
        let used = k.cpu(first + 1) - before;
        used / started.elapsed().as_secs_f64()
    };

    // The path is the shell's `$1`, not part of its program: a temporary directory may hold
    // a space.
    let blocked = format!(
        "import os, subprocess\nos.write(2, b'WAITING\\n')\n\
         subprocess.run(['sh', '-c', 'while [ ! -e \"$1\" ]; do sleep 0.01; done', 'sh', {path}])\n\
         'done'",
        path = flag.py()
    );
    k.submit(1, &blocked);
    k.await_stderr("WAITING");
    let idle = share(&mut k, 100);
    assert!(idle < 0.05, "blocked in waitpid, yet {idle:.3} of a CPU");
    flag.raise();
    assert_eq!(text(&k.result_of(1)["output"]), "'done'\n");

    k.submit(2, &spinning("SPINNING"));
    k.await_stderr("SPINNING");
    let busy = share(&mut k, 200);
    assert!(busy > 0.2, "spinning, yet {busy:.3} of a CPU");
    k.interrupt(2, true);
    assert!(error_of(&k.result_of(2)).contains(INTERRUPTED));
}

// ---------------------------------------------------------------------------- reading a file

impl Interpreter {
    /// The answer to asking the primary for as much of the file at `path` as
    /// `max` bytes hold.
    fn file(&mut self, id: u64, path: &Path, max: usize) -> Value {
        self.ask(json!({"t": "file", "agent": PRIMARY, "id": id, "path": path, "max": max}))
    }
}

#[test]
fn a_regular_file_is_read_with_its_size() {
    let mut k = Interpreter::start();
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("AGENTS.md");
    std::fs::write(&path, "hello\n").expect("the file");
    let reply = k.file(1, &path, 100);
    assert_eq!(
        reply["file"],
        json!({"size": 6, "text": "hello\n"}),
        "{reply}"
    );
    assert_eq!(reply["error"], Value::Null, "{reply}");
}

/// The limit is in bytes, and what it cuts through a character is held back,
/// so the text is always whole characters and the size is still the file's.
#[test]
fn a_file_past_the_limit_is_cut_before_a_character_it_would_split() {
    let mut k = Interpreter::start();
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("AGENTS.md");
    std::fs::write(&path, "a\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}").expect("the file");
    // `a`, one two-byte character, and the first byte of the next.
    let reply = k.file(1, &path, 4);
    assert_eq!(
        reply["file"],
        json!({"size": 11, "text": "a\u{e9}"}),
        "{reply}"
    );
    let reply = k.file(2, &path, 0);
    assert_eq!(reply["file"], json!({"size": 11, "text": ""}), "{reply}");
}

/// A name that is not a regular file is answered with no file, and is not an
/// error: the host asks for places a file may be, and most are empty. A pipe in
/// particular is not opened for reading, which would wait for a writer.
#[test]
fn a_name_that_is_not_a_regular_file_has_no_file() {
    let mut k = Interpreter::start();
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("file");
    std::fs::write(&file, "x").expect("the file");
    let fifo = dir.path().join("fifo");
    nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).expect("mkfifo");
    for (id, path) in [
        (1, dir.path().join("missing")),
        (2, dir.path().to_path_buf()),
        (3, file.join("below-a-file")),
        (4, fifo),
    ] {
        let reply = k.file(id, &path, 100);
        assert_eq!(
            (&reply["file"], &reply["error"]),
            (&Value::Null, &Value::Null),
            "{}: {reply}",
            path.display()
        );
    }
}

/// A file that is not UTF-8 is an error that says so, which is not the same
/// answer as no file.
#[test]
fn a_file_that_is_not_utf8_is_an_error() {
    let mut k = Interpreter::start();
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("AGENTS.md");
    std::fs::write(&path, [0xff, 0xfe, b'\n']).expect("the file");
    let reply = k.file(1, &path, 100);
    let error = reply["error"].as_str().unwrap_or_default();
    assert!(error.starts_with("UnicodeDecodeError"), "{reply}");
    assert_eq!(reply["file"], Value::Null, "{reply}");
}

/// A read that stalls -- on a mount that has stopped answering -- holds nothing
/// else: the interpreter still takes the next message, and answers the read
/// when it comes. The read here waits on a gate, as one waits on the kernel.
#[test]
fn a_file_read_that_stalls_does_not_hold_the_reader() {
    let mut k = Interpreter::start();
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("AGENTS.md");
    std::fs::write(&path, "hello\n").expect("the file");
    let held = k.exec(
        1,
        &py(r#"
            import __main__, threading
            gate = threading.Event()
            real = __main__._read_file
            __main__._read_file = lambda *args: (gate.wait(), real(*args))[1]
            "#),
    );
    assert_eq!(held["status"], "ok", "{held}");

    k.send(json!({"t": "file", "agent": PRIMARY, "id": 2, "path": &path, "max": 100}));
    // Answered, with the read still waiting: the next message would otherwise
    // be this one's.
    k.cpu(3);

    k.submit(4, "gate.set()");
    let mut answers = [k.recv(), k.recv()];
    answers.sort_by_key(|answer| answer["t"].as_str().unwrap_or_default().to_string());
    let [file, result] = &answers;
    assert!(file["t"] == "file" && file["id"] == 2, "got: {file}");
    assert_eq!(
        file["file"],
        json!({"size": 6, "text": "hello\n"}),
        "{file}"
    );
    assert!(
        result["t"] == "result" && result["id"] == 4,
        "got: {result}"
    );
}

/// The host is answered even by a request it malformed, so it is never left
/// waiting on one.
#[test]
fn a_file_request_without_a_limit_is_answered_with_the_reason() {
    let mut k = Interpreter::start();
    let reply = k.ask(json!({"t": "file", "agent": PRIMARY, "id": 1, "path": "/etc/hostname"}));
    let error = reply["error"].as_str().unwrap_or_default();
    assert!(error.contains("needs a path and a byte limit"), "{reply}");
}

/// A synchronous `subprocess.run` blocks the main thread in `waitpid`. The
/// signal is aimed at that thread, so it breaks the wait; `run` then kills
/// the child it started. What that child started is another matter.
#[test]
fn an_interrupt_ends_a_blocking_run_but_not_what_it_started() {
    let mut k = Interpreter::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let pidfile = dir.path().join("grandchild");
    let source = format!(
        "import subprocess\n\
         subprocess.run(['sh', '-c', 'sleep 60 & echo $! > \"$1\"; wait', 'sh', {path:?}])",
        path = pidfile.to_str().expect("a UTF-8 temp path")
    );
    k.submit(1, &source);
    let grandchild: u32 = eventually(
        || std::fs::read_to_string(&pidfile).ok()?.trim().parse().ok(),
        || "the grandchild's pid".into(),
    );

    k.interrupt(1, false);
    let error = error_of(&k.result_of(1));
    assert!(error.contains(INTERRUPTED), "{error}");
    let alive = Path::new(&format!("/proc/{grandchild}")).exists()
        && !crate::process::process_tests::is_zombie(grandchild);
    assert!(alive, "the grandchild {grandchild} is gone");
    assert_eq!(k.output(2, "2"), "2\n");
}

/// An interrupt sent while `os.system` waits ends the execution. The file only
/// exists once the shell is running, which is after libc's `system()` would
/// have set SIGINT to ignored: an interrupt that landed before the call would
/// prove nothing.
#[test]
fn an_interrupt_ends_os_system() {
    let mut k = Interpreter::start();
    let started = Flag::new();
    let source = format!(
        "import os, shlex\n\
         os.system('echo up > ' + shlex.quote({path}) + '; sleep 60')",
        path = started.py()
    );
    k.submit(1, &source);
    started.wait();

    k.interrupt(1, false);
    let error = error_of(&k.result_of(1));
    assert!(error.contains(INTERRUPTED), "{error}");
    assert_eq!(k.output(2, "2"), "2\n");
}

/// `os.system` returns the wait status: the exit code in the high byte, or
/// the number of the signal that ended the shell.
#[test]
fn os_system_returns_the_wait_status() {
    let mut k = Interpreter::start();
    let out = k.output(
        1,
        &py(r#"
            import os, pathlib
            [os.system('exit 3'), os.system(b'exit 4'), os.system(pathlib.PurePath('exit 5')),
             os.system('kill -9 $$')]
            "#),
    );
    assert_eq!(out, "[768, 1024, 1280, 9]\n");
}

/// A pool pickles its function by reference, to the module it names. The
/// replacement must be found where it is, not under the builtin's `posix`.
#[test]
fn os_system_can_be_given_to_a_process_pool() {
    let mut k = Interpreter::start();
    let out = k.output(
        1,
        &py(r#"
            import multiprocessing, os
            with multiprocessing.get_context('fork').Pool(1) as pool:
                statuses = pool.map(os.system, ['exit 3'])
            statuses
            "#),
    );
    assert_eq!(out, "[768]\n");
}

/// What agent code marks inheritable reaches the shell, as it does through
/// libc's `system()`; `subprocess` would close it.
#[test]
fn os_system_passes_on_an_inheritable_descriptor() {
    let mut k = Interpreter::start();
    let out = k.output(
        1,
        &py(r#"
            import os, tempfile
            fd, path = tempfile.mkstemp()
            os.set_inheritable(fd, True)
            status = os.system(f'echo kept > /proc/self/fd/{fd}')
            os.close(fd)
            kept = open(path).read()
            os.unlink(path)
            [status, kept]
            "#),
    );
    assert_eq!(out, "[0, 'kept\\n']\n");
}

/// Agent code that pumps the loop by hand puts the loop's own machinery nearer
/// the signal than its own frames. The interrupt declines there, where an
/// exception could lose a callback -- a `_start`, and with it a slot.
#[test]
fn an_interrupt_declines_inside_a_loop_agent_code_pumps_by_hand() {
    let mut k = Interpreter::start();
    let source = "import os\nloop = asyncio.get_running_loop()\nos.write(2, b'PUMPING\\n')\n\
                  loop._run_once()\n'pumped'";
    k.submit(1, source);
    k.await_stderr("PUMPING");
    // The main thread is the process's leader, so its wait channel is the
    // process's: blocked in the pumped loop's `select`.
    let wchan = format!("/proc/{}/wchan", k.child.id());
    eventually(
        || {
            std::fs::read_to_string(&wchan)
                .ok()
                .filter(|at| at.contains("poll"))
        },
        || format!("the main thread to block in the pumped select ({wchan})"),
    );
    k.interrupt(1, true);
    // The inventory is what the pumped loop runs next; had the interrupt
    // landed, the result would have come first, as an error.
    k.loop_turns(2);
    assert_eq!(text(&k.result_of(1)["output"]), "'pumped'\n");
}

/// A coroutine an imported module defines has no frame compiled from a
/// submission, so the walk out from a spin in it reaches the loop's own
/// dispatch first. Scheduled as a task -- with `create_task` or `gather` -- it
/// is still agent code, and the interrupt still lands; awaited directly it was
/// always found through the awaiting submission.
#[test]
fn an_interrupt_reaches_a_spin_in_imported_code() {
    let mut k = Interpreter::start();
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("spinmod.py"),
        py(r#"
            import os
            async def spin(label):
                os.write(2, label.encode() + b'\n')
                while True:
                    pass
            "#),
    )
    .expect("write the module");
    k.output(
        1,
        &format!(
            "import sys\nsys.path.insert(0, {:?})\nimport spinmod\n\
             spinner = asyncio.create_task(spinmod.spin('TASK'))",
            dir.path().display().to_string()
        ),
    );
    k.await_stderr("TASK");
    k.submit(2, "'next'");
    k.interrupt(2, false);
    let result = k.result_of(2);
    assert_eq!(text(&result["output"]), "'next'\n", "{result}");
    assert!(
        background_text(&result, 1).contains(INTERRUPTED),
        "{result}"
    );

    for (id, how) in [
        (3, "await asyncio.gather(spinmod.spin('GATHER'))"),
        (4, "await spinmod.spin('DIRECT')"),
    ] {
        let label = how.split('\'').nth(1).expect("a label");
        k.submit(id, how);
        k.await_stderr(label);
        k.interrupt(id, false);
        let error = error_of(&k.result_of(id));
        assert!(error.contains(INTERRUPTED), "{how}: {error}");
    }
    assert_eq!(k.output(5, "5"), "5\n");
}

/// `traceback` reads an exception's `__notes__` guarding against `Exception`
/// alone, so anything else raised there would otherwise leave the wrapper and
/// end the execution without a reply.
#[test]
fn a_failure_that_cannot_be_formatted_is_still_reported() {
    let mut k = Interpreter::start();
    let source = py(r#"
        class Loud(Exception):
            @property
            def __notes__(self):
                raise SystemExit('not now')
        raise Loud()
        "#);
    let error = error_of(&k.exec(1, &source));
    assert!(
        error.contains("Loud: its traceback could not be formatted"),
        "{error}"
    );
    assert_eq!(k.output(2, "2"), "2\n");
}

/// Formatting a failure leaves out the frames of a hosted call by replacing an exception's
/// traceback, which a class may refuse: a frozen dataclass's `__setattr__` raises, and a
/// read-only property has no setter. An exception with no such frame is not changed, so one that
/// refuses is reported as it is, alone or as the cause of another, and so is the report of the
/// exception it was raised from.
#[test]
fn a_failure_whose_class_refuses_a_traceback_is_still_reported() {
    let mut k = Interpreter::start();
    let source = py(r#"
        import dataclasses
        @dataclasses.dataclass(frozen=True)
        class Frozen(Exception):
            reason: str
        class ReadOnly(Exception):
            @property
            def __traceback__(self):
                return None
        try:
            raise Frozen('inner')
        except Frozen as inner:
            try:
                raise ReadOnly('middle') from inner
            except ReadOnly as middle:
                raise ValueError('outer') from middle
        "#);
    let error = error_of(&k.exec(1, &source));
    assert!(!error.contains("could not be formatted"), "{error}");
    for shown in [
        "Frozen",
        "ReadOnly: middle",
        "ValueError: outer",
        "File \"<execution>\"",
    ] {
        assert!(error.contains(shown), "{shown} missing from {error}");
    }
    assert_eq!(k.output(2, "2"), "2\n");
}

/// An exception's type is named from the type itself, never through its
/// metaclass: one whose metaclass refuses `__name__` would otherwise escape
/// the wrapper while naming what was raised, and the execution would end with
/// no reply -- leaving the host's slot held for good.
#[test]
fn a_failure_whose_type_hides_its_name_is_still_reported() {
    let mut k = Interpreter::start();
    let source = py(r#"
        class Meta(type):
            def __getattribute__(cls, name):
                if name == '__name__':
                    raise RuntimeError('no name')
                return super().__getattribute__(name)
        class Hostile(Exception, metaclass=Meta):
            pass
        raise Hostile()
        "#);
    let result = k.exec(1, &source);
    assert_eq!(result["status"], "error", "{result}");
    assert_eq!(result["raised"], "Hostile", "{result}");
    assert_eq!(k.output(2, "2"), "2\n");
}

/// What names an exception's type is copied to a plain `str` before it is
/// sent: a type's `__name__` can be a `str` subclass, and one whose `encode`
/// raises would otherwise end the reply that carries it, leaving the host's
/// slot held for good.
#[test]
fn a_failure_whose_type_name_cannot_be_encoded_is_still_reported() {
    let mut k = Interpreter::start();
    let source = py(r#"
        class BadName(str):
            def encode(self, *args, **kwargs):
                raise RuntimeError('no encoding')
        class Hostile(Exception):
            pass
        Hostile.__name__ = BadName('Hostile')
        raise Hostile()
        "#);
    let result = k.exec(1, &source);
    assert_eq!(result["status"], "error", "{result}");
    assert_eq!(result["raised"], "Hostile", "{result}");
    assert_eq!(k.output(2, "2"), "2\n");
}

#[test]
fn only_the_primary_can_be_interrupted() {
    let mut k = Interpreter::start();
    k.open("helper");
    k.send(json!({"t": "interrupt", "agent": "helper", "id": 1}));
    k.await_stderr("agent 'helper' cannot be interrupted: it is not on the main thread");
    k.send(json!({"t": "cpu", "agent": "helper", "id": 2}));
    let reply = k.recv();
    assert!(reply["t"] == "cpu" && reply["seconds"].is_f64(), "{reply}");
}

/// `source` indented one level, to sit in a function body.
fn indent(source: &str) -> String {
    source
        .lines()
        .map(|line| format!("    {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------- memory

/// A ceiling a test can reach in a second or two.
const CEILING: u64 = 256 << 20;

/// Ordinary work that needs tens of mebibytes: a million-element list.
const ORDINARY: &str = "len(list(range(10**6)))";

/// Python that grows global `name` until memory runs out, a mebibyte at a
/// time.
fn grown_coarsely(name: &str) -> String {
    format!("{name} = []\nwhile True:\n    {name}.append(bytearray(1 << 20))")
}

/// The same, a small string at a time: the growth that leaves the least room
/// behind it, and the one that stopped the interpreter from reporting at all
/// until it held memory back for itself.
fn grown_finely(name: &str) -> String {
    format!("{name} = []\nwhile True:\n    {name}.append(str(len({name})) * 3)")
}

/// The error of a result that ran out of memory. Its traceback is not checked:
/// an allocation that took the last of the room can leave CPython none to
/// build one with.
fn out_of_memory(result: &Value) -> String {
    let error = error_of(result);
    assert!(error.contains("MemoryError"), "{error}");
    error
}

/// The ceiling the interpreter sets itself on this machine, by its rule
/// restated: half the smaller of the cgroup's limit and the machine's memory,
/// and never above a soft limit already in place.
fn derived_ceiling() -> u64 {
    let cgroup = [
        "/sys/fs/cgroup/memory.max",
        "/sys/fs/cgroup/memory/memory.limit_in_bytes",
    ]
    .into_iter()
    .filter_map(|path| std::fs::read_to_string(path).ok()?.trim().parse().ok());
    let total = sysinfo().expect("sysinfo").ram_total();
    let half = cgroup.chain([total]).min().expect("a size") / 2;
    let (soft, _) = getrlimit(Resource::RLIMIT_DATA).expect("RLIMIT_DATA");
    half.min(soft)
}

/// A limit as the Python below prints it.
fn limit(value: u64) -> String {
    if value == RLIM_INFINITY {
        "unlimited".into()
    } else {
        value.to_string()
    }
}

#[test]
fn an_outsized_allocation_is_an_error_result_and_the_next_submission_runs() {
    let mut k = Interpreter::start();
    let error = out_of_memory(&k.exec(1, "x = [0] * 10**12"));
    assert!(error.contains("File \"<execution>\""), "{error}");
    assert_eq!(k.output(2, "1 + 1"), "2\n");
}

#[test]
fn a_gradual_allocation_raises_at_the_ceiling_and_recovers_once_released() {
    for (grown, traced) in [(grown_coarsely("x"), true), (grown_finely("x"), false)] {
        let mut k = Interpreter::start_with_ceiling(CEILING);
        let error = out_of_memory(&k.exec(1, &grown));
        assert!(!traced || error.contains("File \"<execution>\""), "{error}");
        // `x` still holds everything the ceiling allowed, and this still runs.
        assert_eq!(k.output(2, "x = None\n'released'"), "'released'\n");
        assert_eq!(k.output(3, ORDINARY), "1000000\n");
    }
}

#[test]
fn running_out_again_before_releasing_is_still_reported() {
    // What a model plausibly does next: try again, or try something else,
    // before letting go of what the first attempt still holds.
    let mut k = Interpreter::start_with_ceiling(CEILING);
    out_of_memory(&k.exec(1, &grown_finely("x")));
    // With `x` still held, `y` gets whatever is left.
    out_of_memory(&k.exec(2, &grown_finely("y")));
    // The first attempt again, which lets go of `x` only to fill the room once more: what bricked
    // a reserve taken back only once there was room to spare.
    out_of_memory(&k.exec(3, &grown_finely("x")));
    assert_eq!(k.output(4, "x = y = None\n'released'"), "'released'\n");
    assert_eq!(k.output(5, ORDINARY), "1000000\n");
}

#[test]
fn output_written_at_the_ceiling_is_drained_and_counted_once() {
    // The drain once read into a buffer it allocated per read. At the ceiling that failed and
    // ended the drain, leaving every writer -- the body among them -- blocked on a full pipe, and
    // the result never came. Then, running out part-way through a read, it counted the whole read
    // dropped while keeping some of it.
    let mut k = Interpreter::start_with_ceiling(CEILING);
    // Enough, at the last, to fill the pipe several times over.
    let writes = [(7, 2341), (16, 1024), (64, 256), (1000, 16), (4096, 64)];
    for (id, (size, count)) in (1..).zip(writes) {
        let pin_then_write = py(&format!(
            r#"
            import sys
            out = b'y' * {size}
            x = []
            for size in (1 << 20, 1 << 16, 1 << 12):
                try:
                    while True:
                        x.append(bytearray(size))
                except MemoryError:
                    pass
            for _ in range({count}):
                sys.stdout.buffer.write(out)
            x = None
            "#
        ));
        let result = k.exec(id, &pin_then_write);
        assert_eq!(result["status"], "ok", "{result}");
        let kept = text(&result["output"]).len();
        let dropped = result["dropped"].as_u64().expect("a count");
        let dropped = usize::try_from(dropped).expect("fits");
        assert_eq!(kept + dropped, size * count, "{result}");
    }
    assert_eq!(k.output(10, ORDINARY), "1000000\n");
}

#[test]
fn an_execution_awaiting_at_the_ceiling_is_still_woken() {
    // asyncio drops a callback it has no memory to schedule. When that was a task's wakeup, the
    // task never ran again -- not even to take a cancel -- and its execution never reported. The
    // host's probe while it waits is what used the last of the room.
    let mut k = Interpreter::start_with_ceiling(CEILING);
    let pin_then_await = py(r#"
        import os
        x = []
        for size in (1 << 20, 1 << 16, 1 << 12):
            try:
                while True:
                    x.append(bytearray(size))
            except MemoryError:
                pass
        os.write(2, b'PINNED\n')
        await asyncio.sleep(1)
        x = None
        'woke'
        "#);
    k.submit(1, &pin_then_await);
    k.await_stderr("PINNED");
    k.loop_turns(50);
    let woke = k.result_of(1);
    assert_eq!(woke["output"], "'woke'\n", "{woke}");
    assert_eq!(k.output(2, ORDINARY), "1000000\n");
}

#[test]
fn a_sibling_fails_while_the_ceiling_is_pinned_and_recovers_after() {
    // The ceiling is the process's, not an agent's. This is the limit of it,
    // pinned so that it cannot quietly be forgotten.
    let mut k = Interpreter::start_with_ceiling(CEILING);
    k.open("sub");
    let gate = py(r#"
        import sys, threading, types
        gate = types.ModuleType('gate')
        gate.pinned, gate.release = threading.Event(), threading.Event()
        sys.modules['gate'] = gate
        "#);
    assert_eq!(k.output(1, &gate), "");

    // Started before the ceiling is pinned, so it already has what an
    // execution needs to run.
    let wait_then_work = py(&format!(
        r#"
        import gate
        assert gate.pinned.wait({timeout}), 'never pinned'
        {ORDINARY}
        "#,
        timeout = TIMEOUT.as_secs(),
    ));
    k.submit_in("sub", 1, &wait_then_work);
    // All but two mebibytes, held until the sub-agent says to let go.
    let pin = py(&format!(
        r#"
        import gate
        held = []
        try:
            while True:
                held.append(bytearray(1 << 20))
        except MemoryError:
            pass
        del held[-2:]
        gate.pinned.set()
        assert gate.release.wait({timeout}), 'never released'
        del held
        'released'
        "#,
        timeout = TIMEOUT.as_secs(),
    ));
    k.submit(1, &pin);

    let failed = k.recv();
    assert!(failed["agent"] == "sub" && failed["id"] == 1, "{failed}");
    out_of_memory(&failed);

    // Still pinned; the reserve is what lets this one start.
    k.submit_in("sub", 2, "import gate\ngate.release.set()");
    let results = [k.recv(), k.recv()];
    assert_eq!(result_from(&results, "sub")["status"], "ok", "{results:?}");
    assert_eq!(result_from(&results, PRIMARY)["output"], "'released'\n");

    assert_eq!(k.output_in("sub", 3, ORDINARY), "1000000\n");
}

#[test]
fn an_execd_child_inherits_the_ceiling_and_can_lift_its_own() {
    let (_, hard) = getrlimit(Resource::RLIMIT_DATA).expect("RLIMIT_DATA");
    let (space_soft, space_hard) = getrlimit(Resource::RLIMIT_AS).expect("RLIMIT_AS");
    let report = py(r#"
        import subprocess, sys
        CHILD = """
        import resource
        def show(which):
            return ' '.join('unlimited' if v == resource.RLIM_INFINITY else str(v)
                            for v in resource.getrlimit(which))
        print(show(resource.RLIMIT_DATA), show(resource.RLIMIT_AS))
        resource.setrlimit(resource.RLIMIT_DATA, (resource.getrlimit(resource.RLIMIT_DATA)[1],) * 2)
        print(show(resource.RLIMIT_DATA))
        """
        child = subprocess.run([sys.executable, '-c', CHILD], check=True)
        "#);
    for (mut k, ceiling) in [
        (Interpreter::start_with_ceiling(CEILING), CEILING),
        (Interpreter::start(), derived_ceiling()),
    ] {
        // The soft limit is the ceiling; the hard one and the address space
        // are as the interpreter found them. Lifting its own is up to the
        // child, and needs no privilege.
        let expected = format!(
            "{} {} {} {}\n{} {}\n",
            limit(ceiling),
            limit(hard),
            limit(space_soft),
            limit(space_hard),
            limit(hard),
            limit(hard),
        );
        assert_eq!(k.output(1, &report), expected);
    }
}

#[test]
fn a_real_build_runs_under_the_ceiling() {
    // What the ceiling reaches besides Python: a toolchain whose threads and
    // allocators reserve far more than they use. Under an inherited
    // 512 MiB, `cargo build` of this fails.
    let dir = tempfile::tempdir().expect("tempdir");
    let manifest = "[package]\nname = \"hello\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
                    [workspace]\n";
    std::fs::write(dir.path().join("Cargo.toml"), manifest).expect("write Cargo.toml");
    std::fs::create_dir(dir.path().join("src")).expect("create src");
    std::fs::write(
        dir.path().join("src/main.rs"),
        "fn main() {\n    println!(\"hello\");\n}\n",
    )
    .expect("write main.rs");
    let build = py(&format!(
        r#"
        import os, subprocess
        build = subprocess.run(
            [{cargo:?}, 'build', '--offline', '--quiet'],
            cwd={dir:?},
            env={{**os.environ, 'CARGO_TARGET_DIR': os.path.join({dir:?}, 'target')}},
            capture_output=True,
            text=True,
        )
        print(build.returncode)
        if build.returncode:
            print(build.stderr[-4000:])
        "#,
        cargo = env!("CARGO"),
        dir = dir.path().to_str().expect("a UTF-8 temp path"),
    ));
    let mut k = Interpreter::start();
    assert_eq!(k.output(1, &build), "0\n");
}

// ---------------------------------------------------------------------------- channels

impl Interpreter {
    /// Post `body` on `agent`'s user channel as request `id`, and return the
    /// answer.
    fn post_to(&mut self, agent: &str, id: u64, body: Value) -> Value {
        self.ask(json!({"t": "msg", "agent": agent, "id": id, "channel": "user", "body": body}))
    }

    fn post(&mut self, id: u64, body: Value) -> Value {
        self.post_to(PRIMARY, id, body)
    }

    /// What `agent` has waiting, and has ever had delivered, by channel.
    fn pending_in(&mut self, agent: &str, id: u64) -> Value {
        self.ask(json!({"t": "pending", "agent": agent, "id": id}))["channels"].take()
    }

    /// The next line, a send, answered as the host answers it -- with `message`, the id it gives
    /// the message -- and returned without the ask id its `send` waits under.
    fn sent(&mut self, message: u64) -> Value {
        let mut line = self.recv();
        assert_eq!(line["t"], "send", "{line}");
        let ask = line
            .as_object_mut()
            .and_then(|fields| fields.remove("id"))
            .unwrap_or_else(|| panic!("a send waits under an id: {line}"));
        self.send(json!({"t": "sent", "agent": line["agent"], "id": ask, "message": message}));
        line
    }
}

/// A posted message is counted from the moment it is answered, stays counted
/// however often the count is asked for, and leaves the count only when code
/// receives it -- in the order it was sent, and never twice.
#[test]
fn a_message_waits_until_code_receives_it_once_and_in_order() {
    let mut k = Interpreter::start();
    assert_eq!(
        k.post(1, json!("first")),
        json!({"t": "msg", "agent": PRIMARY, "id": 1, "pending": 1})
    );
    assert_eq!(k.post(2, json!("second"))["pending"], 2);
    let two = json!({"user": {"pending": 2, "delivered": 2}});
    assert_eq!(k.pending_in(PRIMARY, 3), two);
    assert_eq!(k.output(4, "runtime.channels['user'].pending()"), "2\n");
    assert_eq!(k.pending_in(PRIMARY, 5), two, "counting took nothing");

    let read = py(r#"
        d = await runtime.channels['user'].receive()
        print(d.id, d.body, d.sender, d.received_at.tzinfo, runtime.channels['user'].pending())
        "#);
    assert_eq!(
        k.output(6, &read),
        "1 first user UTC 1\n",
        "named by the id it was posted under"
    );
    assert_eq!(k.output(7, &read), "2 second user UTC 0\n");
    // Received, but still counted as delivered: that is how a new message is
    // told from one the model has heard of.
    assert_eq!(
        k.pending_in(PRIMARY, 8),
        json!({"user": {"pending": 0, "delivered": 2}})
    );
}

/// A directive's delivery names the skill the host resolved it to, and every
/// other's names none; a skill named by anything but a string is refused,
/// queuing nothing.
#[test]
fn a_directive_is_delivered_naming_its_skill() {
    let mut k = Interpreter::start();
    let directive = json!({"t": "msg", "agent": PRIMARY, "id": 1, "channel": "user",
                           "body": "/review-diff a.py", "skill": "review-diff"});
    assert_eq!(k.ask(directive)["pending"], 1);
    assert_eq!(k.post(2, json!("plain"))["pending"], 2);
    let refused = k.ask(
        json!({"t": "msg", "agent": PRIMARY, "id": 3, "channel": "user",
                               "body": "/x", "skill": 5}),
    );
    assert!(
        refused["error"]
            .as_str()
            .is_some_and(|e| e.contains("not int")),
        "{refused}"
    );
    let read = py(r#"
        for _ in range(2):
            d = await runtime.channels['user'].receive()
            print(d.id, repr(d.skill), d.body)
        print(runtime.channels['user'].pending())
        "#);
    assert_eq!(
        k.output(4, &read),
        "1 'review-diff' /review-diff a.py\n2 None plain\n0\n"
    );
}

/// A receive with nothing queued waits for the next message rather than
/// failing. One that is cancelled while it waits takes nothing with it: the
/// message goes to the next receive.
#[test]
fn a_receive_waits_and_a_cancelled_one_takes_nothing() {
    let mut k = Interpreter::start();
    k.output(
        1,
        py(r#"
        ch = runtime.channels['user']
        gone = asyncio.create_task(ch.receive())
        await asyncio.sleep(0)
        gone.cancel()
        waiting = asyncio.create_task(ch.receive())
        await asyncio.sleep(0)
        "#)
        .as_str(),
    );
    assert_eq!(k.post(2, json!("hello"))["pending"], 1);
    assert_eq!(
        k.output(3, "(await waiting).body, gone.cancelled(), ch.pending()"),
        "('hello', True, 0)\n"
    );
}

/// What the agent sends reaches the host as text, one line per message, in
/// the order it was sent and ahead of the result of the code that sent it, and
/// each `send` returns the id the host gave its message.
#[test]
fn sends_reach_the_host_in_order_ahead_of_the_result() {
    let mut k = Interpreter::start();
    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 1, "src":
        "ids = [await runtime.channels['user'].send(w) for w in ['one', 'two', 'three']]\n\
         print(ids)"}));
    for (n, word) in ["one", "two", "three"].into_iter().enumerate() {
        assert_eq!(
            k.sent(100 + n as u64),
            json!({"t": "send", "agent": PRIMARY, "channel": "user", "body": word})
        );
    }
    let result = k.recv();
    assert!(
        result["t"] == "result" && result["status"] == "ok",
        "{result}"
    );
    assert_eq!(result["output"], "[100, 101, 102]\n", "{result}");
}

/// The user channel carries text both ways. A message of any other type is
/// refused, whichever way it goes, and nothing is queued or sent.
#[test]
fn the_user_channel_carries_text_both_ways() {
    let mut k = Interpreter::start();
    let refused = k.post(1, json!(42));
    assert_eq!(
        refused["error"], "channel 'user' receives str, not int",
        "{refused}"
    );
    assert!(refused.get("pending").is_none(), "{refused}");
    k.send(json!({"t": "msg", "agent": PRIMARY, "id": 2, "channel": "nope", "body": "x"}));
    assert_eq!(k.recv()["error"], "agent 'primary' has no channel 'nope'");

    let result = k.exec(3, "await runtime.channels['user'].send(42)");
    assert_eq!(result["status"], "error", "{result}");
    assert!(
        text(&result["error"]).ends_with("TypeError: channel 'user' sends str, not int\n"),
        "{result}"
    );
    assert_eq!(
        k.pending_in(PRIMARY, 4),
        json!({"user": {"pending": 0, "delivered": 0}}),
        "a refused message was never delivered"
    );
    // The contract is there to read, as a peer reads it.
    assert_eq!(
        k.output(
            5,
            "runtime.channels['user'].receives, runtime.channels['user'].sends"
        ),
        "((<class 'str'>,), (<class 'str'>,))\n"
    );
}

/// A channel holds a bounded number of unread messages, and the one past the
/// bound is refused saying so, not dropped. Reading one makes room.
#[test]
fn a_full_channel_refuses_rather_than_dropping() {
    let mut k = Interpreter::start();
    for id in 1..=QUEUE_MAX as u64 {
        assert_eq!(k.post(id, json!(format!("m{id}")))["pending"], id);
    }
    let refused = k.post(1000, json!("one too many"));
    assert_eq!(
        refused["error"],
        format!("channel 'user' already holds {QUEUE_MAX} unread messages")
    );
    assert_eq!(
        k.output(1001, "(await runtime.channels['user'].receive()).body"),
        "'m1'\n"
    );
    assert_eq!(
        k.post(1002, json!("now there is room"))["pending"],
        QUEUE_MAX
    );
}

/// The agent runs ahead of the user by `SEND_WINDOW` messages and no further:
/// past that, a send waits in the agent's own code until the host says one was
/// received. A fast producer is held back there, under the interpreter's
/// memory ceiling, rather than piling up in the host's memory.
#[test]
fn a_send_waits_once_the_user_is_a_window_behind() {
    let mut k = Interpreter::start();
    let total = SEND_WINDOW + 2;
    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 1, "src":
        format!("for i in range({total}):\n    await runtime.channels['user'].send(str(i))")}));
    for n in 0..SEND_WINDOW {
        assert_eq!(k.sent(n as u64)["body"], n.to_string());
    }
    // The next send waits, and the loop, not waiting, answers first.
    k.inventory(2);
    for n in SEND_WINDOW..total {
        k.send(json!({"t": "received", "agent": PRIMARY, "id": 100 + n, "channel": "user"}));
        assert_eq!(k.sent(n as u64)["body"], n.to_string());
    }
    let result = k.recv();
    assert!(
        result["t"] == "result" && result["status"] == "ok",
        "{result}"
    );
}

/// Python defining `CopyFailsOnce`, a list whose next `copy()` runs out of
/// memory, and making it the user endpoint's list of waiting sends.
const SENDERS_COPY_FAILS_ONCE: &str = r#"
ch = runtime.channels['user']
class CopyFailsOnce(list):
    failed = False
    def copy(self):
        if not CopyFailsOnce.failed:
            CopyFailsOnce.failed = True
            raise MemoryError
        return list(self)
ch._senders = CopyFailsOnce()
"#;

/// Running out of memory while taking in an acknowledgment, before it counts,
/// is retried rather than swallowed: the room it makes is not lost, and the
/// send waiting for that room goes out.
#[test]
fn memory_running_out_before_an_acknowledgment_counts_loses_no_room() {
    let mut k = Interpreter::start();
    let source = format!(
        "{SENDERS_COPY_FAILS_ONCE}\nfor i in range({}):\n    await ch.send(str(i))",
        SEND_WINDOW + 1
    );
    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 1, "src": source}));
    for n in 0..SEND_WINDOW {
        assert_eq!(k.sent(n as u64)["body"], n.to_string());
    }
    k.inventory(2);
    k.send(json!({"t": "received", "agent": PRIMARY, "id": 3, "channel": "user"}));
    assert_eq!(k.sent(99)["body"], SEND_WINDOW.to_string());
    let result = k.recv();
    assert!(
        result["t"] == "result" && result["status"] == "ok",
        "{result}"
    );
}

/// A send that fails to go out gives its room back, even if memory runs out
/// while it does, and raises what it failed with.
#[test]
fn a_send_that_fails_gives_its_room_back() {
    let mut k = Interpreter::start();
    let source = format!(
        "{SENDERS_COPY_FAILS_ONCE}\n{}",
        py(r#"
        import __main__
        real = __main__._write_line
        def broken(line):
            __main__._write_line = real
            raise OSError('the pipe broke')
        __main__._write_line = broken
        try:
            await ch.send('lost')
        except OSError as e:
            print(e)
        print(ch._unreceived)
        "#)
    );
    assert_eq!(k.output(1, &source), "the pipe broke\n0\n");
}

/// A message the agent sends is bounded as it is sent: one past the bound
/// raises in the code that sent it, and nothing reaches the host.
#[test]
fn a_send_past_the_bound_raises_and_sends_nothing() {
    let mut k = Interpreter::start();
    let result = k.exec(
        1,
        &format!("await runtime.channels['user'].send('x' * {MESSAGE_MAX})"),
    );
    assert_eq!(result["status"], "error", "{result}");
    assert!(
        text(&result["error"]).contains(&format!("past the {MESSAGE_MAX} a channel carries")),
        "{result}"
    );
}

/// A contract is checked when the channel is made, not when a message first
/// crosses it: a type outside the serializable subset is refused then, named,
/// with the field it sits in when it is nested in a dataclass.
#[test]
fn a_contract_outside_the_serializable_subset_is_refused_at_construction() {
    let mut k = Interpreter::start();
    let refusals = k.output(
        1,
        &py(r#"
        import __main__
        from dataclasses import dataclass
        from typing import Optional

        @dataclass
        class Tagged:
            name: str
            tags: set[int]

        @dataclass
        class Outer:
            inner: Tagged

        @dataclass
        class Unresolvable:
            thing: 'NoSuchType'

        for contract in (bytes, list, dict[int, str], tuple[str, int], Tagged, Outer, Unresolvable,
                         str | bytes):
            try:
                __main__.Endpoint('primary', 'x', receives=contract, sends=str)
                print('accepted', contract)
            except TypeError as e:
                print(e)
        "#),
    );
    let lines: Vec<&str> = refusals.lines().collect();
    let refused = |named: &str| format!("channel 'x' cannot receive {named}, which is outside");
    assert!(lines[0].starts_with(&refused("bytes")), "{refusals}");
    assert!(lines[1].starts_with(&refused("list")), "{refusals}");
    assert!(
        lines[2].starts_with(&refused("dict[int, str]")),
        "{refusals}"
    );
    assert!(
        lines[3].starts_with(&refused("tuple[str, int]")),
        "{refusals}"
    );
    assert!(
        lines[4].starts_with(&refused("set[int] (field 'tags' of Tagged)")),
        "{refusals}"
    );
    assert!(
        lines[5].starts_with(&refused("set[int] (field 'tags' of Tagged)")),
        "nested one dataclass down: {refusals}"
    );
    assert!(
        lines[6].starts_with(
            "channel 'x' cannot receive Unresolvable, whose field types cannot be \
                              resolved: NameError"
        ),
        "{refusals}"
    );
    assert!(lines[7].starts_with(&refused("bytes")), "{refusals}");
    assert_eq!(lines.len(), 8, "{refusals}");

    let accepted = k.output(
        2,
        &py(r#"
        from typing import Optional

        @dataclass
        class Node:
            value: float
            children: list['Node']
            parent: Optional['Node'] = None

        @dataclass
        class Row:
            name: str
            scores: dict[str, float]
            node: Node | None

        for contract in (str, list[int], dict[str, float], Row | None, (int, bool), ()):
            print(__main__.Endpoint('primary', 'x', receives=contract, sends=contract))
        "#),
    );
    assert_eq!(
        accepted,
        "<endpoint 'x': receives str, sends str, 0 pending>\n\
         <endpoint 'x': receives list[int], sends list[int], 0 pending>\n\
         <endpoint 'x': receives dict[str, float], sends dict[str, float], 0 pending>\n\
         <endpoint 'x': receives Row | None, sends Row | None, 0 pending>\n\
         <endpoint 'x': receives int | bool, sends int | bool, 0 pending>\n\
         <endpoint 'x': receives nothing, sends nothing, 0 pending>\n"
    );
}

/// A channel contract takes what `outrig.schema` takes: a dataclass with a
/// `Literal` field and an `Annotated` one is accepted, a message that conforms
/// reaches the host as JSON under the fields' keys, and one whose `Literal`
/// field holds another value is refused when it is sent, naming where.
#[test]
fn a_contract_takes_literal_and_annotated_fields() {
    let mut k = Interpreter::start();
    let made = k.output(
        1,
        &py(r#"
        import __main__
        from dataclasses import dataclass
        from typing import Annotated, Literal, Optional
        from outrig.schema import alias, doc

        @dataclass(frozen=True)
        class Verdict:
            status: Literal['approve', 'reject']
            next_step: Annotated[Optional[str], alias('next-step'), doc('What comes next.')]

        typed = __main__.Endpoint('primary', 'typed', receives=Verdict, sends=Verdict)
        __main__._kernels['primary'].channels['typed'] = typed
        print(typed)
        "#),
    );
    assert_eq!(
        made,
        "<endpoint 'typed': receives Verdict, sends Verdict, 0 pending>\n"
    );

    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 2, "src":
        "await runtime.channels['typed'].send(Verdict('approve', None))"}));
    assert_eq!(
        k.sent(1),
        json!({"t": "send", "agent": PRIMARY, "channel": "typed",
               "body": {"status": "approve", "next-step": null}})
    );
    let result = k.recv();
    assert!(
        result["t"] == "result" && result["status"] == "ok",
        "{result}"
    );

    let result = k.exec(
        3,
        "await runtime.channels['typed'].send(Verdict('maybe', 'x'))",
    );
    assert_eq!(result["status"], "error", "{result}");
    assert!(
        text(&result["error"]).ends_with(
            "TypeError: channel 'typed' cannot send this Verdict:\n  \
             $.status: expected Literal['approve', 'reject'], not 'maybe'\n"
        ),
        "{result}"
    );
    let result = k.exec(4, "await runtime.channels['typed'].send('approve')");
    assert!(
        text(&result["error"]).ends_with("TypeError: channel 'typed' sends Verdict, not str\n"),
        "{result}"
    );
}

/// Every agent has a user channel of its own: a message to one is not counted
/// by another.
#[test]
fn each_agent_has_its_own_user_channel() {
    let mut k = Interpreter::start();
    k.open("helper");
    assert_eq!(
        k.post_to("helper", 1, json!("for the helper"))["pending"],
        1
    );
    assert_eq!(
        k.pending_in(PRIMARY, 2),
        json!({"user": {"pending": 0, "delivered": 0}})
    );
    assert_eq!(
        k.output_in(
            "helper",
            3,
            "(await runtime.channels['user'].receive()).body"
        ),
        "'for the helper'\n"
    );
}

/// A receive whose loop has closed cannot be woken. The message is still
/// queued exactly once and the host still told so, and the next receive takes
/// it.
#[test]
fn a_receive_that_cannot_be_woken_costs_nothing() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
        import threading
        ch = runtime.channels['user']
        def orphan():
            loop = asyncio.new_event_loop()
            loop.create_task(ch.receive())
            loop.run_until_complete(asyncio.sleep(0.01))
            loop.close()
        thread = threading.Thread(target=orphan)
        thread.start()
        thread.join()
        "#),
    );
    assert_eq!(k.post(2, json!("still here"))["pending"], 1);
    k.await_stderr("a waiting receive or send could not be woken");
    assert_eq!(
        k.output(3, "(await ch.receive()).body, ch.pending()"),
        "('still here', 0)\n"
    );
}

/// A message is queued once, whatever fails after it is. Memory running out
/// once it is queued -- here, while reporting a receive that could not be
/// woken -- is not `_handle`'s to retry, which would queue the message again.
#[test]
fn memory_running_out_after_a_message_is_queued_does_not_queue_it_twice() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
        import contextlib, threading
        ch = runtime.channels['user']
        def orphan():
            loop = asyncio.new_event_loop()
            loop.create_task(ch.receive())
            loop.run_until_complete(asyncio.sleep(0.01))
            loop.close()
        thread = threading.Thread(target=orphan)
        thread.start()
        thread.join()
        # Building a `suppress` is an allocation; the reader's next one fails.
        real_suppress = contextlib.suppress
        def once_on_the_reader(*exceptions):
            if threading.current_thread().name != 'reader':
                return real_suppress(*exceptions)
            contextlib.suppress = real_suppress
            raise MemoryError
        contextlib.suppress = once_on_the_reader
        "#),
    );
    assert_eq!(k.post(2, json!("once"))["pending"], 1);
    assert_eq!(
        k.pending_in(PRIMARY, 3),
        json!({"user": {"pending": 1, "delivered": 1}})
    );
}

/// An interrupt never lands inside a protocol line, which agent code writes
/// when it sends: a line cut short would swallow the next.
#[test]
fn a_send_is_machinery_an_interrupt_does_not_land_in() {
    let mut k = Interpreter::start();
    assert_eq!(
        k.output(
            1,
            "import __main__\n__main__._write_line.__code__ in __main__._MACHINERY"
        ),
        "True\n"
    );
}

// ---------------------------------------------------------------------------- waiting

/// Whether `message` is a wait's notice: a `wait`, or a `waited`.
fn is_notice(message: &Value) -> bool {
    message["t"] == "wait" || message["t"] == "waited"
}

/// Python that writes `PARKED <id>` on stderr once the loop turns again. Put
/// just before an `await`, it is written once that await has suspended.
fn parked(id: u64) -> String {
    format!("import os\nasyncio.get_running_loop().call_soon(os.write, 2, b'PARKED {id}\\n')")
}

impl Interpreter {
    /// Submit `source` as execution `id`, and return once it has written
    /// [`parked`]`(id)`: suspended in the await that follows it.
    fn park(&mut self, id: u64, source: &str) {
        self.submit(id, source);
        self.await_stderr(&format!("PARKED {id}\n"));
    }

    /// Post `body` on the primary's channel `channel` as request `id`, while
    /// execution `waiting` is parked on a wait the post ends, and return the
    /// post's answer and that execution's result. The reader thread answers
    /// the post and the loop reports the result, so either can come first.
    fn post_waking(&mut self, id: u64, channel: &str, body: Value, waiting: u64) -> (Value, Value) {
        self.send(
            json!({"t": "msg", "agent": PRIMARY, "id": id, "channel": channel, "body": body}),
        );
        let (first, second) = (self.recv(), self.recv());
        let (answer, result) = if first["t"] == "msg" {
            (first, second)
        } else {
            (second, first)
        };
        assert!(
            answer["t"] == "msg" && answer["id"] == id,
            "expected the answer to {id}, got: {answer}"
        );
        assert!(
            result["t"] == "result" && result["id"] == waiting,
            "expected the result of {waiting}, got: {result}"
        );
        (answer, result)
    }
}

/// `runtime.wait` is spelled exactly as `asyncio.wait` is, so nothing in the
/// signature says it also watches the channels: the preamble has to.
#[test]
fn a_wait_has_asyncios_signature() {
    let mut k = Interpreter::start();
    assert_eq!(
        k.output(
            1,
            "import inspect\ninspect.signature(runtime.wait) == inspect.signature(asyncio.wait)"
        ),
        "True\n"
    );
}

/// Two operations and `FIRST_COMPLETED`: the wait returns once the first has
/// finished and not before, with the other in `pending`, where it goes on
/// running.
#[test]
fn first_completed_returns_the_first_and_leaves_the_other_running() {
    let mut k = Interpreter::start();
    let flag = Flag::new();
    let source = format!(
        "async def released():\n{}\nfirst = asyncio.create_task(released(), name='first')\n\
         second = asyncio.create_task(asyncio.Event().wait(), name='second')\n{}\n\
         done, pending = await runtime.wait({{first, second}}, \
         return_when=asyncio.FIRST_COMPLETED)\n\
         [t.get_name() for t in done], [t.get_name() for t in pending]",
        indent(&flag.awaited()),
        parked(1),
    );
    k.park(1, &source);
    // Still waiting: the loop answers, and nothing was reported before it.
    k.loop_turns(2);
    flag.raise();
    let result = k.result_of(1);
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(text(&result["output"]), "(['first'], ['second'])\n");
    assert_eq!(
        k.output(
            3,
            "second.done(), second.cancelled(), runtime.channels['user']._receivers"
        ),
        "(False, False, [])\n"
    );
}

/// `ALL_COMPLETED` is the default, and `FIRST_EXCEPTION` returns at the first
/// failure, as asyncio's do.
#[test]
fn all_completed_is_the_default_and_first_exception_returns_at_a_failure() {
    let mut k = Interpreter::start();
    let output = k.output(
        1,
        &py(r#"
            async def fails():
                raise ValueError('boom')
            a = asyncio.create_task(asyncio.sleep(0), name='a')
            b = asyncio.create_task(asyncio.sleep(0), name='b')
            done, pending = await runtime.wait([a, b])
            print(sorted(t.get_name() for t in done), pending)
            failed = asyncio.create_task(fails(), name='failed')
            slow = asyncio.create_task(asyncio.Event().wait(), name='slow')
            done, pending = await runtime.wait({failed, slow}, return_when=asyncio.FIRST_EXCEPTION)
            print([t.get_name() for t in done], [t.get_name() for t in pending])
            "#),
    );
    assert_eq!(output, "['a', 'b'] set()\n['failed'] ['slow']\n");
}

/// A timeout returns what is done and what is not. It raises nothing and
/// cancels nothing: what is pending goes on running.
#[test]
fn a_timeout_returns_without_raising_or_cancelling() {
    let mut k = Interpreter::start();
    let output = k.output(
        1,
        &py(r#"
            quick = asyncio.create_task(asyncio.sleep(0), name='quick')
            slow = asyncio.create_task(asyncio.Event().wait(), name='slow')
            done, pending = await runtime.wait({quick, slow}, timeout=0.05)
            print([t.get_name() for t in done], [t.get_name() for t in pending])
            done, pending = await runtime.wait({slow}, timeout=0)
            print(done, [t.get_name() for t in pending], slow.cancelled())
            "#),
    );
    assert_eq!(output, "['quick'] ['slow']\nset() ['slow'] False\n");
    assert_eq!(
        k.output(2, "slow.done(), runtime.channels['user']._receivers"),
        "(False, [])\n"
    );
}

/// A task that failed is a completed task: it comes back in `done`, its
/// exception there to read, rather than raised out of the wait.
#[test]
fn a_failed_task_comes_back_done_rather_than_raised() {
    let mut k = Interpreter::start();
    let result = k.exec(
        1,
        &py(r#"
            async def fails():
                raise ValueError('boom')
            failed = asyncio.create_task(fails(), name='failed')
            done, pending = await runtime.wait({failed})
            done == {failed}, pending, failed.exception()
            "#),
    );
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(
        text(&result["output"]),
        "(True, set(), ValueError('boom'))\n"
    );
}

/// A message arriving ends a wait on something that will never finish. It
/// raises, naming the channel, and takes nothing: the message still waits to
/// be received, and the operation is still running.
#[test]
fn a_message_ends_a_wait_naming_its_channel_and_takes_nothing() {
    let mut k = Interpreter::start();
    k.output(
        1,
        "op = asyncio.create_task(asyncio.Event().wait(), name='op')",
    );
    k.park(2, &format!("{}\nawait runtime.wait({{op}})", parked(2)));
    let (answer, result) = k.post_waking(3, "user", json!("hello"), 2);
    assert_eq!(answer["pending"], 1, "{answer}");
    let error = error_of(&result);
    assert!(
        error.ends_with(
            "MessageAvailable: input is waiting on runtime.channels[\"user\"]; it has not been \
             read, and the wait cancelled nothing\n"
        ),
        "{error}"
    );
    assert_eq!(
        k.output(
            4,
            "ch = runtime.channels['user']\nop.done(), op.cancelled(), ch.pending(), ch._receivers"
        ),
        "(False, False, 1, [])\n"
    );
    assert_eq!(k.output(5, "(await ch.receive()).body"), "'hello'\n");
}

/// `MessageAvailable` is a `BaseException`, so the `except Exception:` an agent
/// wraps around its work does not swallow a redirection.
#[test]
fn except_exception_does_not_catch_message_available() {
    let mut k = Interpreter::start();
    assert_eq!(k.post(1, json!("stop"))["pending"], 1);
    let result = k.exec(
        2,
        &py(r#"
            op = asyncio.create_task(asyncio.Event().wait())
            try:
                await runtime.wait({op})
            except Exception:
                print('swallowed')
            "#),
    );
    assert!(
        error_of(&result).contains("\nMessageAvailable: input is waiting"),
        "{result}"
    );
    assert_eq!(result["output"], "", "{result}");
}

/// Input wins: a message queued before the wait makes it raise even though the
/// task it waits on has already finished. Code that names the exception
/// catches it, the message stays queued, and the result stays in the task.
#[test]
fn input_wins_over_a_finished_task() {
    let mut k = Interpreter::start();
    assert_eq!(k.post(1, json!("stop"))["pending"], 1);
    let source = py(r#"
        finished = asyncio.create_task(asyncio.sleep(0, 'result'))
        await finished
        try:
            await runtime.wait({finished})
        except runtime.MessageAvailable as e:
            print(e.channels, finished.result(), runtime.channels['user'].pending())
        "#);
    assert_eq!(k.output(2, &source), "('user',) result 1\n");
}

/// Input also wins when it arrives with the completion that would have ended
/// the wait: both land before the wait next looks, and it raises rather than
/// returning.
#[test]
fn input_wins_when_it_arrives_with_a_completion() {
    let mut k = Interpreter::start();
    let source = py(r#"
        op = asyncio.get_running_loop().create_future()
        def both():
            op.set_result('result')
            runtime.channels['user']._deliver('now', 'user', 0)
        asyncio.get_running_loop().call_soon(both)
        try:
            await runtime.wait({op})
        except runtime.MessageAvailable as e:
            print(e.channels, op.result())
        "#);
    assert_eq!(k.output(1, &source), "('user',) result\n");
}

/// A message a receive already waiting takes first does not end the wait:
/// woken, the wait finds nothing unread and goes on waiting, and returns when
/// its operation does.
#[test]
fn a_message_another_receive_takes_does_not_end_the_wait() {
    let mut k = Interpreter::start();
    let flag = Flag::new();
    k.output(
        1,
        &format!(
            "async def released():\n{}\nop = asyncio.create_task(released())\n\
             reader = asyncio.create_task(runtime.channels['user'].receive())\n\
             await asyncio.sleep(0)",
            indent(&flag.awaited())
        ),
    );
    k.park(
        2,
        &format!(
            "{}\ndone, pending = await runtime.wait({{op}})\nlen(done), (await reader).body",
            parked(2)
        ),
    );
    assert_eq!(k.post(3, json!("for the reader"))["pending"], 1);
    flag.raise();
    let result = k.result_of(2);
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(text(&result["output"]), "(1, 'for the reader')\n");
}

/// Every channel the agent has is watched, not the user's alone: one added to
/// the kernel is watched with no change to the wait, and a message on it
/// raises naming it. So a wake the host adds later takes the same path.
#[test]
fn a_wait_watches_every_channel_the_agent_has() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
            import __main__
            __main__._kernels['primary'].channels['control'] = __main__.Endpoint(
                'primary', 'control', receives=str, sends=str)
            op = asyncio.create_task(asyncio.Event().wait())
            "#),
    );
    k.park(2, &format!("{}\nawait runtime.wait({{op}})", parked(2)));
    let (answer, result) = k.post_waking(3, "control", json!("check in"), 2);
    assert_eq!(answer["pending"], 1, "{answer}");
    assert!(
        error_of(&result)
            .contains("MessageAvailable: input is waiting on runtime.channels[\"control\"];"),
        "{result}"
    );
}

/// Cancelling an execution reaches a task it awaits directly, and not one it
/// waits on through `runtime.wait`, as `execution-and-rounds.md` measured. A
/// Ctrl-C that stops a wait leaves the work it was waiting on running.
#[test]
fn a_cancelled_wait_leaves_its_operation_running_where_a_bare_await_does_not() {
    let mut k = Interpreter::start();
    k.output(
        1,
        "waited = asyncio.create_task(asyncio.Event().wait())\n\
         awaited = asyncio.create_task(asyncio.Event().wait())",
    );
    for (id, how) in [(2, "await runtime.wait({waited})"), (3, "await awaited")] {
        k.park(id, &format!("{}\n{how}", parked(id)));
        k.cancel(id);
        let error = error_of(&k.result_of(id));
        assert!(error.contains("CancelledError"), "{error}");
    }
    assert_eq!(
        k.output(
            4,
            "waited.cancelled(), awaited.cancelled(), runtime.channels['user']._receivers"
        ),
        "(False, True, [])\n"
    );
}

/// What asyncio refuses, the wait refuses in asyncio's words: a coroutine,
/// inside `fs` or as it; a lone future; nothing to wait on, an iterator that
/// turns out empty included; and a `return_when` asyncio lacks.
#[test]
fn a_wait_refuses_what_asyncio_refuses() {
    let mut k = Interpreter::start();
    let refusals = k.output(
        1,
        &py(r#"
            async def job():
                pass
            coro = job()
            future = asyncio.get_running_loop().create_future()
            for refused in (
                lambda: runtime.wait([coro]),
                lambda: runtime.wait(coro),
                lambda: runtime.wait(future),
                lambda: runtime.wait([]),
                lambda: runtime.wait(iter(())),
                lambda: runtime.wait([future], return_when='SOMETIMES'),
            ):
                try:
                    await refused()
                except (TypeError, ValueError) as e:
                    print(type(e).__name__, e)
            coro.close()
            "#),
    );
    assert_eq!(
        refusals,
        "TypeError Passing coroutines is forbidden, use tasks explicitly.\n\
         TypeError expect a list of futures, not coroutine\n\
         TypeError expect a list of futures, not Future\n\
         ValueError Set of Tasks/Futures is empty.\n\
         ValueError Set of Tasks/Futures is empty.\n\
         ValueError Invalid return_when value: SOMETIMES\n"
    );
}

/// A wait registers with each future once, however they finish: `N` futures
/// finishing one loop turn apart cost it `N` callbacks, as they cost
/// `asyncio.wait`, rather than a pass over every future still pending each
/// time one finishes.
#[test]
fn a_wait_registers_with_each_future_once() {
    let mut k = Interpreter::start();
    let source = py(r#"
        class Counted(asyncio.Future):
            registered = 0
            def add_done_callback(self, fn, *, context=None):
                Counted.registered += 1
                super().add_done_callback(fn, context=context)
        loop = asyncio.get_running_loop()
        futures = [Counted(loop=loop) for _ in range(100)]
        async def finish_one_per_turn():
            for f in futures:
                f.set_result(None)
                await asyncio.sleep(0)
        finishing = asyncio.create_task(finish_one_per_turn())
        done, pending = await runtime.wait(futures)
        len(done), len(pending), Counted.registered
        "#);
    assert_eq!(k.output(1, &source), "(100, 0, 100)\n");
}

/// Thread calls are captured before their frames disappear, for named tasks too.
#[test]
fn a_threaded_wait_records_the_call_at_both_ends() {
    let mut k = Interpreter::start();
    let result = k.exec(
        1,
        &py(r#"
        import time
        tasks = {asyncio.create_task(asyncio.to_thread(time.sleep, 1.5)),
                 asyncio.create_task(asyncio.to_thread(time.sleep, 1.5), name='nap')}
        await asyncio.sleep(0)  # both to_thread frames are suspended inside the worker wait
        await runtime.wait(tasks)
        "#),
    );
    assert_eq!(result["status"], "ok", "{result}");
    let started = k.notice();
    assert_eq!(started["on"].as_array().unwrap().len(), 2);
    for entry in started["on"].as_array().unwrap() {
        assert_eq!(entry["code"], "to_thread");
        assert_eq!(entry["call"], "time.sleep(1.5)");
    }
    assert!(
        started["on"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "nap")
    );
    assert_eq!(k.notice()["done"], started["on"]);
}

/// A failed description leaves call null and the wait proceeds, including its
/// other tasks' descriptions, without depending on a hostile exception's text.
#[test]
fn an_unreadable_thread_call_does_not_fail_the_wait() {
    let mut k = Interpreter::start();
    let result = k.exec(
        1,
        &py(r#"
        import __main__ as m, time
        def bad():
            time.sleep(1.5)
        real = m._thread_call_parts
        def describe(func, *args, **kwargs):
            if func is bad:
                raise RuntimeError('unreadable')
            return real(func, *args, **kwargs)
        m._thread_call_parts = describe
        try:
            await runtime.wait({
                asyncio.create_task(asyncio.to_thread(bad), name='bad'),
                asyncio.create_task(asyncio.to_thread(time.sleep, 1.5), name='nap')})
        finally:
            m._thread_call_parts = real
        "#),
    );
    assert_eq!(result["status"], "ok", "{result}");
    let started = k.notice();
    assert_eq!(started["on"][0]["name"], "bad");
    assert!(started["on"][0]["call"].is_null());
    assert_eq!(started["on"][1]["call"], "time.sleep(1.5)");
    assert_eq!(k.notice()["done"], started["on"]);
}

/// Only exact builtins are formatted. No object, subclass or metaclass hook runs;
/// partials and bound methods are read without inspecting their receivers.
#[test]
fn thread_call_descriptions_are_inert_bounded_and_best_effort() {
    let mut k = Interpreter::start();
    let said = k.output(
        1,
        &py(r#"
        import __main__ as m, functools, subprocess, time
        calls = []
        def hook(*args):
            calls.append('called')
            raise AssertionError('description ran agent code')
        class Meta(type):
            __getattribute__ = hook
            __eq__ = hook
            __hash__ = hook
        class Hostile(metaclass=Meta):
            __repr__ = hook
            __getattr__ = hook
            __getattribute__ = hook
            __hash__ = hook
            __eq__ = hook
            __call__ = hook
            @property
            def field(self):
                return hook()
        class Text(str):
            __repr__ = hook
            __str__ = hook
            __format__ = hook
            __hash__ = hook
        class Service:
            def f(self, x):
                pass
        def runlog(*args, **kwargs):
            pass
        def describe(fn, *args, **kwargs):
            t = asyncio.create_task(asyncio.to_thread(fn, *args, **kwargs))
            try:
                return m._thread_calls([t], globals()).get(id(t))
            finally:
                t.cancel()
        obj = Hostile()
        assert describe(time.sleep, 3) == 'time.sleep(3)'
        assert describe(subprocess.run, ['cargo', 'fmt'], check=True) == \
            "subprocess.run(['cargo', 'fmt'], check=True)"
        assert describe(runlog, [None, b'x', 1, 2.5, False], k={'a': (2,)}) == \
            "runlog([None, b'x', 1, 2.5, False], k={'a': (2,)})"
        assert describe(Service().f, 1) == 'Service.f(1)'
        assert describe(functools.partial(runlog, 'first', flag=False), 'second', flag=True) == \
            "runlog('first', 'second', flag=True)"
        assert describe(lambda: None) == '<lambda>()'
        assert describe(obj, obj, Text('x'), [obj], {1: obj}) == \
            '<Hostile>(<Hostile>, <Text>, [<Hostile>], {1: <Hostile>})'
        # A proxy's attribute trap is not consulted either, as callable or argument.
        class Proxy:
            __getattribute__ = hook
            __repr__ = hook
        assert describe(Proxy(), Proxy()) == '<Proxy>(<Proxy>)'
        # Formatting stops at the bound even for huge, nested or cyclic inputs.
        assert len(describe(runlog, 'é' * 10000)) == 200
        assert len(describe(runlog, list(range(10000)))) == 200
        cycle = []; cycle.append(cycle)
        assert describe(runlog, cycle) == 'runlog([...])'
        t = asyncio.create_task(asyncio.to_thread(time.sleep, 0))
        await t
        assert m._thread_calls([t], globals()) == {}
        await asyncio.sleep(0)
        print(calls)
        "#),
    );
    assert_eq!(said, "[]\n");
}

/// A wait that lasts past a second is told of: what it waits on -- a task by
/// its name and its coroutine -- with `return_when`, the timeout, and the
/// execution; and how it ended, with what was done by then.
#[test]
fn a_long_wait_is_told_of_and_its_end_says_what_was_done() {
    let mut k = Interpreter::start();
    let result = k.exec(
        1,
        &py(r#"
            async def ci_run():
                await asyncio.sleep(1.5)
            t = asyncio.create_task(ci_run(), name='ci_run')
            done, pending = await runtime.wait({t}, timeout=30)
            print([x.get_name() for x in done], pending)
            "#),
    );
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(text(&result["output"]), "['ci_run'] set()\n");
    let started = k.notice();
    assert_eq!(started["t"], "wait", "{started}");
    assert_eq!(started["agent"], PRIMARY);
    assert_eq!(started["exec"], 1);
    assert_eq!(
        started["on"],
        json!([{"kind": "task", "name": "ci_run", "code": "ci_run", "call": null}])
    );
    assert_eq!(started["more"], 0);
    assert_eq!(started["return_when"], "ALL_COMPLETED");
    assert_eq!(started["timeout"], 30);
    let elapsed = started["elapsed"].as_f64().expect("elapsed");
    assert!((1.0..1.5).contains(&elapsed), "{started}");
    let ended = k.notice();
    assert_eq!(ended["t"], "waited", "{ended}");
    assert_eq!(ended["agent"], PRIMARY);
    assert_eq!(ended["wait"], started["wait"]);
    assert_eq!(ended["exec"], 1);
    assert_eq!(ended["how"], "returned");
    assert_eq!(ended["done"], started["on"]);
    assert_eq!(ended["channels"], json!([]));
    assert!(ended["error"].is_null(), "{ended}");
    let elapsed = ended["elapsed"].as_f64().expect("elapsed");
    assert!((1.5..3.0).contains(&elapsed), "{ended}");
}

/// How a told-of wait ended is said: a message arriving names its channel, a
/// cancel names the exception, and a timeout passing says so.
#[test]
fn a_told_of_waits_end_says_how_it_ended() {
    let mut k = Interpreter::start();
    k.output(
        1,
        "op = asyncio.create_task(asyncio.Event().wait(), name='op')",
    );
    k.park(2, &format!("{}\nawait runtime.wait({{op}})", parked(2)));
    assert_eq!(k.notice()["t"], "wait");
    let (_, result) = k.post_waking(3, "user", json!("hello"), 2);
    assert!(error_of(&result).contains("MessageAvailable"));
    let ended = k.notice();
    assert_eq!(ended["how"], "message", "{ended}");
    assert_eq!(ended["channels"], json!(["user"]));
    assert_eq!(ended["done"], json!([]));
    k.output(4, "(await runtime.channels['user'].receive()).body");

    k.park(5, &format!("{}\nawait runtime.wait({{op}})", parked(5)));
    assert_eq!(k.notice()["t"], "wait");
    k.cancel(5);
    assert!(error_of(&k.result_of(5)).contains("CancelledError"));
    let ended = k.notice();
    assert_eq!(ended["how"], "raised", "{ended}");
    assert_eq!(ended["error"], "CancelledError");

    assert_eq!(
        k.output(
            6,
            "done, pending = await runtime.wait({op}, timeout=1.5)\nlen(done), len(pending)"
        ),
        "(0, 1)\n"
    );
    assert_eq!(k.notice()["t"], "wait");
    let ended = k.notice();
    assert_eq!(ended["how"], "timeout", "{ended}");
    assert_eq!(ended["done"], json!([]));
}

/// A wait that ends within the second -- returning, timing out, or raising
/// `MessageAvailable` before it suspends -- is not told of, so a loop of short
/// timed waits writes nothing.
#[test]
fn a_short_wait_is_not_told_of() {
    let mut k = Interpreter::start();
    assert_eq!(
        k.output(
            1,
            &py(r#"
            quick = asyncio.create_task(asyncio.sleep(0.1), name='quick')
            done, pending = await runtime.wait({quick})
            slow = asyncio.create_task(asyncio.Event().wait(), name='slow')
            for _ in range(3):
                done, pending = await runtime.wait({slow}, timeout=0.2)
            print(len(done), len(pending))
            "#),
        ),
        "0 1\n"
    );
    k.post(2, json!("hi"));
    assert!(error_of(&k.exec(3, "await runtime.wait({slow})")).contains("MessageAvailable"));
    k.loop_turns(4);
    assert!(k.notices.is_empty(), "{:?}", k.notices);
}

/// Describing what a wait is on runs none of the agent's code: a future whose
/// type defines `__repr__`, `__str__` and a property, and whose qualified
/// name is a `str` subclass with its own truth, order and encoding, and a
/// task whose `get_name` is overridden, are read from their types and
/// fields, and listed in order of their names.
#[test]
fn describing_a_wait_runs_no_agent_code() {
    let mut k = Interpreter::start();
    let result = k.exec(
        1,
        &py(r#"
            import os
            def ran(what):
                os.write(2, f'RAN {what}\n'.encode())
            class Hooked(str):
                def __bool__(self):
                    ran('bool')
                    return True
                def __str__(self):
                    ran('str')
                    return 'hooked'
                def __format__(self, spec):
                    ran('format')
                    return 'hooked'
                def __lt__(self, other):
                    ran('lt')
                    return False
                def __eq__(self, other):
                    ran('eq')
                    return False
                __hash__ = str.__hash__
                def encode(self, *args, **kwargs):
                    ran('encode')
                    return b'hooked'
            class Loud(asyncio.Future):
                __qualname__ = Hooked('Loud')
                def __repr__(self):
                    ran('repr')
                    return 'loud'
                def __str__(self):
                    ran('str')
                    return 'loud'
                @property
                def name(self):
                    ran('name')
                    return 'loud'
            class Renamed(asyncio.Task):
                def get_name(self):
                    ran('get_name')
                    return 'renamed'
            loop = asyncio.get_running_loop()
            f = Loud(loop=loop)
            async def job():
                await asyncio.sleep(1.5)
            t = Renamed(job(), loop=loop, name='job')
            done, pending = await runtime.wait({f, t}, return_when=asyncio.FIRST_COMPLETED)
            print(len(done), len(pending))
            "#),
    );
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(text(&result["output"]), "1 1\n");
    let started = k.notice();
    assert_eq!(
        started["on"],
        json!([
            {"kind": "future", "type": "Loud"},
            {"kind": "task", "name": "job", "code": "job", "call": null},
        ]),
        "{started}"
    );
    assert_eq!(started["return_when"], "FIRST_COMPLETED");
    let ended = k.notice();
    assert_eq!(
        ended["done"],
        json!([{"kind": "task", "name": "job", "code": "job", "call": null}])
    );
    assert!(!k.stderr().contains("RAN"), "{}", k.stderr());
}

/// A typed call in a wait is named by its declaration's module and qualified
/// name, each read as a plain `str`: a `str` subclass left in the function's
/// `__qualname__` -- which the declaration keeps as it was, and the call's
/// own declaring and launching format -- is never formatted once the wait is
/// suspended, so none of its code runs when the wait is described.
#[test]
fn describing_a_waited_call_runs_no_agent_code() {
    let mut k = Interpreter::start();
    let (result, _asked) = k.calling(
        1,
        &py(r#"
            import os, outrig
            from dataclasses import dataclass
            armed = False
            def ran(what):
                if armed:
                    os.write(2, f'RAN {what}\n'.encode())
            def arm():
                global armed
                armed = True
            class Hooked(str):
                def __format__(self, spec):
                    ran('format')
                    return 'hooked'
                def __str__(self):
                    ran('str')
                    return 'hooked'
            @dataclass
            class Total:
                total: int
            async def add(xs: list[int]) -> Total:
                "ROLE adder: add up `xs`"
            add.__qualname__ = Hooked('add')
            add = outrig.agent(add)
            h = add([1, 2])
            "#),
    );
    assert_eq!(result["status"], "ok", "{result}");
    k.park(
        2,
        &format!(
            "{}\nasyncio.get_running_loop().call_later(0.5, arm)\nawait runtime.wait({{h}})",
            parked(2)
        ),
    );
    let started = k.notice();
    assert_eq!(started["t"], "wait", "{started}");
    assert_eq!(started["on"][0]["kind"], "call");
    assert_eq!(
        started["on"][0]["function"],
        format!("{PRIMARY_MODULE}.add"),
        "{started}"
    );
    k.cancel(2);
    assert!(error_of(&k.result_of(2)).contains("CancelledError"));
    assert_eq!(k.notice()["how"], "raised");
    assert!(!k.stderr().contains("RAN"), "{}", k.stderr());
}

/// Describing a wait hashes none of its futures: a handle's view is found by
/// identity, and the futures done at the end are listed, not gathered in a
/// set. A future whose `__hash__` and `__eq__` would run code, armed once
/// the wait is suspended, is never called from either notice.
#[test]
fn describing_a_wait_hashes_no_future() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
            import os
            armed = False
            def ran(what):
                if armed:
                    os.write(2, f'RAN {what}\n'.encode())
            def arm():
                global armed
                armed = True
            class Hashed(asyncio.Future):
                def __hash__(self):
                    ran('hash')
                    return id(self)
                def __eq__(self, other):
                    ran('eq')
                    return self is other
            f = Hashed(loop=asyncio.get_running_loop())
            "#),
    );
    k.park(
        2,
        &format!(
            "{}\nasyncio.get_running_loop().call_later(0.5, arm)\nawait runtime.wait({{f}})",
            parked(2)
        ),
    );
    let started = k.notice();
    assert_eq!(started["on"], json!([{"kind": "future", "type": "Hashed"}]));
    k.cancel(2);
    assert!(error_of(&k.result_of(2)).contains("CancelledError"));
    assert_eq!(k.notice()["how"], "raised");
    assert!(!k.stderr().contains("RAN"), "{}", k.stderr());
}

/// A told-of wait ends as it ended whatever its futures do: one whose type
/// overrides `done` to raise neither replaces the cancel or the message that
/// ended the wait nor loses the notice of its end, which reads completion
/// through `asyncio.Future`'s own method.
#[test]
fn a_told_of_waits_end_is_not_changed_by_its_futures() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
            class Broken(asyncio.Future):
                def done(self):
                    raise RuntimeError('broken done')
            b = Broken(loop=asyncio.get_running_loop())
            "#),
    );
    k.park(2, &format!("{}\nawait runtime.wait({{b}})", parked(2)));
    assert_eq!(k.notice()["t"], "wait");
    k.cancel(2);
    assert!(error_of(&k.result_of(2)).contains("CancelledError"));
    let ended = k.notice();
    assert_eq!(ended["how"], "raised", "{ended}");
    assert_eq!(ended["error"], "CancelledError");
    assert_eq!(ended["done"], json!([]));

    k.park(3, &format!("{}\nawait runtime.wait({{b}})", parked(3)));
    assert_eq!(k.notice()["t"], "wait");
    let (_, result) = k.post_waking(4, "user", json!("hello"), 3);
    assert!(error_of(&result).contains("MessageAvailable"), "{result}");
    let ended = k.notice();
    assert_eq!(ended["how"], "message", "{ended}");
    assert_eq!(ended["channels"], json!(["user"]));
    assert!(!k.stderr().contains("broken done"), "{}", k.stderr());
}

/// A wait whose futures completed before its timeout returned for that
/// reason, even when its code is resumed only after the deadline passed: the
/// timeout is how it ended only when the timeout woke it.
#[test]
fn a_completion_before_the_deadline_is_not_a_timeout() {
    let mut k = Interpreter::start();
    assert_eq!(
        k.output(
            1,
            &py(r#"
            import time
            async def job():
                await asyncio.sleep(1.4)
                # Done at 1.7 s, the timer at 1.5 s due but not yet run.
                time.sleep(0.3)
            t = asyncio.create_task(job(), name='job')
            done, pending = await runtime.wait({t}, timeout=1.5)
            print(len(done), len(pending))
            "#),
        ),
        "1 0\n"
    );
    assert_eq!(k.notice()["t"], "wait");
    let ended = k.notice();
    assert_eq!(ended["how"], "returned", "{ended}");
    assert_eq!(
        ended["done"],
        json!([{"kind": "task", "name": "job", "code": "job", "call": null}])
    );
}

// ---------------------------------------------------------------------------- history

impl Interpreter {
    /// Push turn `id`, with one call per `(source, result)`, as the host
    /// commits one. Nothing answers.
    fn push_turn(&mut self, id: u64, round: u64, calls: &[(&str, &str)]) {
        let calls: Vec<Value> = calls
            .iter()
            .map(|(source, result)| json!({"source": source, "result": result}))
            .collect();
        self.send(json!({
            "t": "turn", "agent": PRIMARY, "id": id,
            "round": round, "prompt": (id == 0).then_some("go"), "text": format!("turn {id}"),
            "calls": calls,
        }));
    }
}

/// What the host pushes is held as ordinary Python data: frozen, readable with
/// any expression, and printed small.
#[test]
fn turns_the_host_pushes_read_as_python_data() {
    let mut k = Interpreter::start();
    k.push_turn(0, 1, &[("x = 1", "(no output)"), ("print(x)", "1\n")]);
    k.push_turn(1, 1, &[]);
    let scan = py(r#"
        [(t.id, t.round, t.prompt, t.text, [(c.source, c.result) for c in t.calls])
         for t in runtime.history.turns]
        "#);
    assert_eq!(
        k.output(1, &scan),
        "[(0, 1, 'go', 'turn 0', [('x = 1', '(no output)'), ('print(x)', '1\\n')]), \
         (1, 1, None, 'turn 1', [])]\n"
    );
    assert_eq!(
        k.output(2, "runtime.history, runtime.history.turns[0]"),
        "(<history: 2 turns over 1 rounds>, <turn 0, round 1: 2 calls, 6 characters of text>)\n"
    );
    let result = k.exec(3, "runtime.history.turns[0].text = 'rewritten'");
    assert!(
        text(&result["error"]).contains("FrozenInstanceError"),
        "{result}"
    );
}

/// A turn is held once, and only after the last one held: a repeat or one
/// arriving out of order is dropped, and a turn whose line never arrived
/// leaves a gap rather than stopping the ones after it.
#[test]
fn a_turn_is_held_once_and_a_lost_one_leaves_a_gap() {
    let mut k = Interpreter::start();
    for id in [0, 0, 2, 1, 3] {
        k.push_turn(id, 1, &[]);
    }
    k.send(json!({"t": "turn", "agent": PRIMARY, "id": 4, "round": 1, "calls": "no"}));
    k.await_stderr("turn 4 for 'primary' is not a turn");
    assert_eq!(
        k.output(1, "[t.id for t in runtime.history.turns]"),
        "[0, 2, 3]\n"
    );
}

/// `turns` is a snapshot: a turn committed while a scan runs is not added to
/// what the scan is reading.
#[test]
fn a_scan_sees_the_turns_there_when_it_began() {
    let mut k = Interpreter::start();
    k.push_turn(0, 1, &[]);
    k.output(1, "seen = runtime.history.turns");
    k.push_turn(1, 1, &[]);
    assert_eq!(
        k.output(2, "len(seen), len(runtime.history.turns)"),
        "(1, 2)\n"
    );
}

/// Memory running out after a turn is held is `_handle`'s to retry, which
/// runs the whole route again; the turn is still held once.
#[test]
fn memory_running_out_after_a_turn_is_held_does_not_hold_it_twice() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
        import threading
        history = runtime.history
        real_add = type(history)._add
        calls = []
        def held_then_out_of_memory(turn):
            calls.append(threading.current_thread().name)
            real_add(history, turn)
            if len(calls) == 1:
                raise MemoryError
        history._add = held_then_out_of_memory
        "#),
    );
    k.push_turn(0, 1, &[]);
    assert_eq!(
        k.output(2, "[t.id for t in runtime.history.turns], calls"),
        "([0], ['reader', 'reader'])\n",
        "tried twice, held once"
    );
}

/// A promotion goes to the host as the ids of the turns it names, however
/// they were named, ahead of the result of the code that made it.
#[test]
fn a_promotion_reaches_the_host_as_ids_ahead_of_the_result() {
    let mut k = Interpreter::start();
    k.push_turn(0, 1, &[]);
    k.push_turn(1, 1, &[]);
    k.submit(
        1,
        "turns = runtime.history.turns\nruntime.context.promote(turns[1], 0, [turns[1]])",
    );
    assert_eq!(
        k.recv(),
        json!({"t": "promote", "agent": PRIMARY, "turns": [0, 1]})
    );
    let result = k.result_of(1);
    assert!(
        result["status"] == "ok" && text(&result["output"]).is_empty(),
        "{result}"
    );
    assert_eq!(
        k.output(2, "runtime.context.promoted, runtime.context"),
        "((0, 1), <context: 2 turns promoted>)\n"
    );
}

/// A promotion names turns that are there, by a turn or its id, or it is
/// refused whole and nothing is sent: the next message is the result.
#[test]
fn a_promotion_of_anything_but_a_turn_that_is_there_is_refused() {
    let mut k = Interpreter::start();
    k.push_turn(0, 1, &[]);
    for (id, (source, error)) in [
        (
            "runtime.context.promote(0, 7)",
            "ValueError: no finished turn has id 7",
        ),
        (
            "runtime.context.promote(True)",
            "TypeError: a turn or a turn's id, not bool",
        ),
        (
            "runtime.context.promote('0')",
            "TypeError: a turn or a turn's id, not str",
        ),
        (
            "runtime.context.promote(0.5)",
            "TypeError: a turn or a turn's id, not float",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let result = k.exec(id as u64 + 1, source);
        assert!(
            result["status"] == "error" && text(&result["error"]).ends_with(&format!("{error}\n")),
            "{source}: {result}"
        );
    }
    assert_eq!(k.output(9, "runtime.context.promoted"), "()\n");
}

/// A demotion goes to the host the way a promotion does, ahead of the
/// result, and `promoted` stops listing the turn. Every turn named is sent,
/// promoted here or not, since the host may hold a promotion this side never
/// recorded.
#[test]
fn a_demotion_reaches_the_host_ahead_of_the_result_and_promoted_reflects_it() {
    let mut k = Interpreter::start();
    k.push_turn(0, 1, &[]);
    k.push_turn(1, 1, &[]);
    k.submit(1, "runtime.context.promote(0, 1)");
    assert_eq!(
        k.recv(),
        json!({"t": "promote", "agent": PRIMARY, "turns": [0, 1]})
    );
    k.result_of(1);
    k.submit(2, "runtime.context.demote(runtime.history.turns[1], 0)");
    assert_eq!(
        k.recv(),
        json!({"t": "demote", "agent": PRIMARY, "turns": [0, 1]})
    );
    k.result_of(2);
    assert_eq!(k.output(3, "runtime.context.promoted"), "()\n");
    k.submit(4, "runtime.context.demote(1)");
    assert_eq!(
        k.recv(),
        json!({"t": "demote", "agent": PRIMARY, "turns": [1]}),
        "demoting what is not promoted is still said, and changes nothing"
    );
    k.result_of(4);
    for (id, (source, error)) in [
        (
            "runtime.context.demote(7)",
            "ValueError: no finished turn has id 7",
        ),
        (
            "runtime.context.demote(False)",
            "TypeError: a turn or a turn's id, not bool",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let result = k.exec(id as u64 + 5, source);
        assert!(
            result["status"] == "error" && text(&result["error"]).ends_with(&format!("{error}\n")),
            "{source}: {result}"
        );
    }
}

/// A promotion and a demotion of one turn made at once, from two threads,
/// leave the host and `promoted` agreeing: each change is told and recorded as
/// one step, so whichever reaches the host last is what `promoted` says. The
/// demotion here is held up just after its line is written, which is where the
/// two once crossed.
#[test]
fn a_promotion_racing_a_demotion_leaves_the_host_and_promoted_agreeing() {
    let mut k = Interpreter::start();
    k.push_turn(0, 1, &[]);
    k.submit(
        1,
        &py(r#"
        import threading, time
        context = runtime.context
        names = type(context).promote.__globals__
        write = names["_write_line"]
        def slow_after_a_demotion(line):
            write(line)
            if b'"demote"' in line:
                time.sleep(0.3)
        names["_write_line"] = slow_after_a_demotion
        try:
            demoting = threading.Thread(target=context.demote, args=(0,))
            demoting.start()
            time.sleep(0.1)
            context.promote(0)
            demoting.join()
        finally:
            names["_write_line"] = write
        print(context.promoted)
        "#),
    );
    assert_eq!(
        k.recv(),
        json!({"t": "demote", "agent": PRIMARY, "turns": [0]})
    );
    assert_eq!(
        k.recv(),
        json!({"t": "promote", "agent": PRIMARY, "turns": [0]})
    );
    let result = k.result_of(1);
    assert_eq!(
        text(&result["output"]),
        "(0,)\n",
        "the host holds the promotion, so `promoted` must too: {result}"
    );
}

/// A turn the round ended during reads as incomplete, and says so when
/// printed; a turn whose mark is not a bool is not a turn.
#[test]
fn an_incomplete_turn_reads_as_incomplete() {
    let mut k = Interpreter::start();
    k.send(json!({
        "t": "turn", "agent": PRIMARY, "id": 0, "round": 1, "prompt": "go", "text": "",
        "calls": [{"source": "x", "result": "[outrig: not run]"}], "incomplete": true,
    }));
    k.push_turn(1, 1, &[]);
    k.send(json!({
        "t": "turn", "agent": PRIMARY, "id": 2, "round": 1, "prompt": null, "text": "",
        "calls": [], "incomplete": "yes",
    }));
    k.await_stderr("turn 2 for 'primary' is not a turn");
    assert_eq!(
        k.output(
            1,
            "[t.incomplete for t in runtime.history.turns], runtime.history.turns[0]"
        ),
        "([True, False], <turn 0, round 1: 1 calls, 0 characters of text, incomplete>)\n"
    );
}

/// The measurement gate for keeping the whole conversation in the
/// interpreter: what a long session of full-size results costs it, measured
/// against its memory ceiling. The host's side is
/// `the_host_record_and_the_transport_of_a_long_session_are_measured`.
#[test]
fn a_long_sessions_mirror_is_measured_against_the_ceiling() {
    const TURNS: u64 = 1_000;
    const RESULT: usize = 16 << 10;
    let mut k = Interpreter::start();
    k.output(1, "import tracemalloc; tracemalloc.start()");
    let result = "r".repeat(RESULT);
    for id in 0..TURNS {
        k.push_turn(id, id / 10 + 1, &[("print(x)", &result)]);
    }
    let measured = k.output(
        2,
        &py(r#"
        import resource, sys
        current, peak = tracemalloc.get_traced_memory()
        tracemalloc.stop()
        def size(t):
            parts = (t, t.calls, t.text, t.prompt, *t.calls)
            return sum(map(sys.getsizeof, parts)) + sum(
                sys.getsizeof(c.source) + sys.getsizeof(c.result) for c in t.calls
            )
        turns = runtime.history.turns
        walked = sum(map(size, turns)) + sys.getsizeof(turns)
        ceiling = resource.getrlimit(resource.RLIMIT_DATA)[0]
        print(len(turns), current, peak, walked, runtime.history._held, ceiling)
        "#),
    );
    let numbers: Vec<u64> = measured
        .split_whitespace()
        .map(|n| n.parse().unwrap_or(u64::MAX))
        .collect();
    let [turns, current, peak, walked, held, ceiling] = numbers[..] else {
        panic!("six numbers: {measured}");
    };
    let payload = TURNS * RESULT as u64;
    eprintln!(
        "{TURNS} turns of {RESULT} bytes: payload {payload}, traced {current} (peak {peak}), \
         walked {walked}, counted {held}, ceiling {ceiling}"
    );
    assert_eq!(turns, TURNS);
    assert!(walked < payload * 11 / 10, "walked {walked}");
    assert!(current < payload * 125 / 100, "traced {current}");
    assert!(
        peak - current < 8 * RESULT as u64,
        "a turn at a time is in flight: peak {peak}, current {current}"
    );
    assert!(
        held >= payload && held < walked,
        "the count is of the text: {held}"
    );
}

/// Past an eighth of the ceiling, the mirror says so on stderr, once, and
/// keeps every turn.
#[test]
fn a_mirror_past_an_eighth_of_the_ceiling_is_reported_once() {
    const RESULT: usize = 256 << 10;
    let mut k = Interpreter::start_with_ceiling(256 << 20);
    let result = "r".repeat(RESULT);
    // 33 MiB of results, past an eighth of 256 MiB, then as much again.
    for id in 0..264 {
        k.push_turn(id, 1, &[("print(x)", &result)]);
    }
    k.await_stderr("past an eighth of the interpreter's 256 MiB memory ceiling");
    assert_eq!(k.output(1, "len(runtime.history.turns)"), "264\n");
    assert_eq!(
        k.stderr().matches("past an eighth").count(),
        1,
        "{}",
        k.stderr()
    );
}

// ---------------------------------------------------------------------------- what the agent can ask

/// The echo renders inside the execution that asked, so a `__repr__` that
/// never returns wedges that execution alone, and the interrupt ends it. The
/// inventory renders outside any, so it names the value without calling it.
#[test]
fn a_looping_repr_wedges_only_its_execution_and_the_inventory_still_answers() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
            import os
            class Loop:
                def __repr__(self):
                    os.write(2, b'IN REPR\n')
                    while True:
                        pass
            x = Loop()
            "#),
    );
    k.submit(2, "x");
    k.await_stderr("IN REPR");
    k.interrupt(2, false);
    let error = error_of(&k.result_of(2));
    assert!(error.contains(INTERRUPTED), "{error}");
    let held = k.inventory(3);
    assert!(held.contains(&("x".into(), "Loop".into())), "{held:?}");
    assert_eq!(k.output(5, "runtime.names()['x']"), "'Loop'\n");
}

/// A listing past the cap says how many names there are and how many it
/// left out, and the next page starts after its last name.
#[test]
fn an_over_cap_inventory_counts_what_it_left_out_and_offers_the_rest() {
    let mut k = Interpreter::start();
    k.output(1, "globals().update({f'v{i:03}': i for i in range(250)})");
    let first = k.inventory_page(2, None);
    let rows = first["globals"].as_array().expect("globals");
    assert_eq!(rows.len(), INVENTORY_MAX);
    assert_eq!((&first["total"], &first["more"]), (&json!(250), &json!(50)));
    let last = text(&rows[INVENTORY_MAX - 1][0]);
    assert_eq!(last, "v199");

    let rest = k.inventory_page(3, Some(&last));
    let rows = rest["globals"].as_array().expect("globals");
    assert_eq!((rows.len(), text(&rows[0][0])), (50, "v200".to_string()));
    assert_eq!((&rest["total"], &rest["more"]), (&json!(250), &json!(0)));

    // The agent's own listing is a value, so it is whole; the runtime's
    // names are not in it.
    assert_eq!(
        k.output(
            4,
            "names = runtime.names()\nlen(names), names['v249'], 'asyncio' in names, 'runtime' in names"
        ),
        "(250, 'int', False, False)\n"
    );
}

#[test]
fn help_describes_a_runtime_object_within_its_bound() {
    let mut k = Interpreter::start();
    let wait = k.output(1, "help(runtime.wait)");
    assert!(
        wait.contains("async wait(fs, *, timeout=None, return_when='ALL_COMPLETED')")
            && wait.contains("Wait for the futures in `fs` as `asyncio.wait` does"),
        "{wait}"
    );
    let python = k.output(2, "help(runtime.python)");
    assert!(
        python.contains("Compiled code never loads") && python.contains("image_python"),
        "{python}"
    );
    let history = k.output(8, "help(runtime.history)");
    assert!(
        history.contains("Your whole conversation, a turn at a time")
            && history.contains("costs no context"),
        "{history}"
    );
    let context = k.output(9, "help(runtime.context)");
    assert!(
        context.contains("promote(self, *turns)") && context.contains("in its place"),
        "{context}"
    );
    let runtime = k.output(10, "help(runtime)");
    assert!(
        !runtime.contains("[help cut at") && runtime.contains("runtime.context.promote(turn)"),
        "{runtime}"
    );

    // All of asyncio is some 225 KB; the answer is cut at a line, and says
    // how to ask for less.
    let result = k.exec(3, "help(asyncio)");
    assert_eq!(result["dropped"], 0, "{result}");
    let asyncio = text(&result["output"]);
    let (kept, marker) = asyncio
        .rsplit_once("[help cut at ")
        .unwrap_or_else(|| panic!("no cut marker: {asyncio}"));
    assert!(
        kept.chars().count() <= HELP_MAX && kept.ends_with('\n'),
        "{kept}"
    );
    assert!(marker.contains("help(x.name)"), "{marker}");

    // No interactive utility to read /dev/null: a guide, and back.
    assert!(
        k.output(4, "help()").starts_with("help(x) describes x"),
        "{}",
        k.stderr()
    );
    assert!(k.output(5, "help('for')").contains("The \"for\" statement"));

    // A module search writes its matches to the answer, after its heading and within the bound.
    let dir = tempfile::tempdir().expect("tempdir");
    let synopsis = format!("outrigsearchprobe {}", "x".repeat(2 * HELP_MAX));
    std::fs::write(
        dir.path().join("outrig_search_probe.py"),
        format!("\"\"\"{synopsis}\"\"\"\n"),
    )
    .expect("write");
    k.output(6, &format!("import sys\nsys.path.append({:?})", dir.path()));
    let search = k.output(7, "help('modules outrigsearchprobe')");
    let (kept, marker) = search
        .rsplit_once("[help cut at ")
        .unwrap_or_else(|| panic!("no cut marker: {search}"));
    assert!(
        kept.chars().count() <= HELP_MAX
            && kept.starts_with("\nHere is a list of modules")
            && kept.contains("outrig_search_probe - outrigsearchprobe xxx"),
        "{kept}"
    );
    assert!(marker.contains("help(x.name)"), "{marker}");
}

/// Each failure whose reason is this interpreter says so, and what else is
/// wrong with an import is left as Python put it.
#[test]
fn a_failed_import_says_why_when_the_reason_is_this_interpreter() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Carries this interpreter's suffix on every architecture, so it is found
    // and then cannot be loaded.
    std::fs::write(dir.path().join("native.abi3.so"), b"not really").expect("write");
    // Built for glibc, so it is not even found.
    std::fs::write(
        dir.path()
            .join("glibc_only.cpython-313-x86_64-linux-gnu.so"),
        b"",
    )
    .expect("write");
    let package = dir.path().join("purepkg");
    std::fs::create_dir(&package).expect("mkdir");
    std::fs::write(package.join("__init__.py"), b"").expect("write");
    std::fs::write(
        package.join("_speedups.cpython-313-x86_64-linux-gnu.so"),
        b"",
    )
    .expect("write");

    let mut k = Interpreter::start();
    k.output(1, &format!("import sys\nsys.path.append({:?})", dir.path()));
    let explained = [
        ("import native", "cannot import 'native': "),
        ("import glibc_only", "cannot import 'glibc_only': "),
        (
            "import purepkg._speedups",
            "cannot import 'purepkg._speedups': ",
        ),
    ];
    for (id, (source, head)) in (2..).zip(explained) {
        let error = error_of(&k.exec(id, source));
        let line = error.lines().last().expect("an exception line");
        assert!(
            line.contains(head)
                && line.contains(
                    ".so is compiled code, and this interpreter cannot load compiled code"
                )
                && line.contains("through subprocess, or as a service."),
            "{error}"
        );
    }
    let absent = error_of(&k.exec(5, "import numpy_outrig_absent"));
    assert!(
        absent.lines().last().is_some_and(|line| line.starts_with(
            "ModuleNotFoundError: No module named 'numpy_outrig_absent'. If a pure-Python \
             package provides it, `pip install` that package"
        )),
        "{absent}"
    );
    // Explained through a cause, as the traceback shows it.
    let chained = error_of(&k.exec(
        6,
        "try:\n    import numpy_outrig_absent\nexcept ImportError as e:\n    raise RuntimeError('needs it') from e",
    ));
    assert!(chained.contains("`pip install` that package"), "{chained}");

    // Left alone: a submodule a pure package lacks, a platform's missing
    // standard module, and what code that catches the error sees itself.
    let missing = error_of(&k.exec(7, "import purepkg.missing"));
    assert!(
        missing.ends_with("ModuleNotFoundError: No module named 'purepkg.missing'\n"),
        "{missing}"
    );
    let winreg = error_of(&k.exec(8, "import winreg"));
    assert!(
        winreg.ends_with("ModuleNotFoundError: No module named 'winreg'\n"),
        "{winreg}"
    );
    assert_eq!(
        k.output(
            9,
            "try:\n    import other_outrig_absent\nexcept ImportError as e:\n    print(e)"
        ),
        "No module named 'other_outrig_absent'\n"
    );

    // A task nobody awaited is reported by asyncio's handler, and explained there too.
    k.output(
        10,
        &py(r#"
            async def needs():
                await asyncio.sleep(0)
                import background_outrig_absent
            asyncio.ensure_future(needs())
            None
            "#),
    );
    let result = k.exec(11, "import gc\ngc.collect()\nawait asyncio.sleep(0)\nNone");
    let billed = background_text(&result, 10);
    assert!(billed.contains("`pip install` that package"), "{result}");
}

/// Explaining a failed import reads a namespace package's path as importlib last computed it.
/// Iterating it would compute it again once its parent's path had changed, through every path
/// hook and finder the agent installed, outside the execution that installed them.
#[test]
fn explaining_a_failed_import_runs_no_finder_the_agent_installed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (hooked, namespace, later) = (
        dir.path().join("hooked"),
        dir.path().join("namespace"),
        dir.path().join("later"),
    );
    for path in [&hooked, &namespace.join("nspkg"), &later] {
        std::fs::create_dir_all(path).expect("mkdir");
    }
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(&format!(
            r#"
            import sys
            HOOKED, NAMESPACE, LATER = {hooked:?}, {namespace:?}, {later:?}
            calls, armed = [], [False]
            class Finder:
                def find_spec(self, name, target=None):
                    if armed[0]:
                        calls.append(name)
                    return None
            def hook(path):
                if path == HOOKED:
                    return Finder()
                raise ImportError(path)
            sys.path_hooks.insert(0, hook)
            sys.path += [HOOKED, NAMESPACE]
            import nspkg
            "#
        )),
    );
    let failed = error_of(&k.exec(
        2,
        &py(r#"
            try:
                import nspkg.missing
            finally:
                armed[0] = True
                sys.path.append(LATER)
            "#),
    ));
    assert!(
        failed.ends_with("ModuleNotFoundError: No module named 'nspkg.missing'\n"),
        "{failed}"
    );
    assert_eq!(k.output(3, "calls"), "[]\n");
}

/// The case an agent reaches for first: a module of the project's own. The
/// workspace follows the standard library, so a file named like a standard
/// module does not replace it.
#[test]
fn a_pure_python_module_in_the_workspace_imports() {
    let workspace = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        workspace.path().join("wsmod.py"),
        b"X = 'from the workspace'\n",
    )
    .expect("write");
    std::fs::write(workspace.path().join("colorsys.py"), b"SHADOWED = True\n").expect("write");
    let mut k = Interpreter::spawn(&Start {
        dir: Some(workspace.path()),
        ..Start::default()
    });
    assert_eq!(
        k.output(1, "import wsmod\nwsmod.X"),
        "'from the workspace'\n"
    );
    assert_eq!(
        k.output(2, "import colorsys\nhasattr(colorsys, 'rgb_to_hsv')"),
        "True\n"
    );
    assert_eq!(
        k.output(3, "print(runtime.python.workspace)"),
        format!("{}\n", workspace.path().display())
    );
}

/// `pip` on `PATH` is the interpreter's own, and what it installs imports in
/// the running interpreter, without a restart. It installs into an environment
/// of the interpreter's under `HOME`, never into the payload, which is writable
/// on the host; `sys.executable -m pip` installs there too, and a console
/// script it installs runs from `PATH`.
#[test]
fn pip_installs_a_pure_package_that_imports_at_once() {
    let home = tempfile::tempdir().expect("tempdir");
    let wheels = tempfile::tempdir().expect("tempdir");
    // pip runs in the workspace, and a project's own files are not pip's: one named `pip.py`
    // would run in its place, and one named `types.py` would stop it starting.
    let workspace = tempfile::tempdir().expect("tempdir");
    std::fs::write(workspace.path().join("pip.py"), b"print('not pip')\n").expect("write");
    std::fs::write(workspace.path().join("types.py"), b"X = 42\n").expect("write");
    let mut k = Interpreter::spawn(&Start {
        dir: Some(workspace.path()),
        home: Some(home.path()),
        ..Start::default()
    });
    k.output(1, PIP_PROBE);
    // A variable an image sets for its own Python, which would stop this one's pip starting. Its
    // own Python still gets it.
    k.output(
        4,
        "os.environ['PYTHONHOME'] = '/nonexistent'\n\
         subprocess.run(['sh', '-c', 'test \"$PYTHONHOME\" = /nonexistent'], check=True)\n\
         None",
    );
    let installed = format!(
        "pip('install', '--no-index', wheel({wheels:?}, 'outrig_probe', 'outrig-probe'))\n\
         import outrig_probe, shutil, sys\n\
         (outrig_probe.ANSWER, \
          outrig_probe.__file__.startswith({home:?} + '/.local/share/outrig/python3.'), \
          shutil.which('pip') == os.path.expanduser('~/.local/share/outrig/bin/pip'), \
          sys.executable.endswith('/bin/outrig-python'))",
        wheels = wheels.path(),
        home = home.path(),
    );
    assert_eq!(k.output(2, &installed), "(42, True, True, True)\n");
    // The scripts pip installs, `sys.executable`, and a `multiprocessing` child spawned from it
    // run the environment's interpreter, which honors the image's variables as any Python would;
    // and `python -m` puts the working directory first, so pip runs clear of the planted files,
    // as it would anywhere. The child imports the probe to unpickle its target, which only the
    // environment's `site-packages` holds, so exiting clean is the proof; what it prints goes to
    // the interpreter's own stdout, not the execution's.
    let through = format!(
        "del os.environ['PYTHONHOME']\n\
         pip('install', '--no-index', wheel({wheels:?}, 'outrig_exec'), python=sys.executable, \
             cwd={wheels:?})\n\
         import multiprocessing, outrig_exec\n\
         child = multiprocessing.get_context('spawn').Process(target=outrig_probe.main)\n\
         child.start()\n\
         child.join()\n\
         (subprocess.run(['outrig-probe'], capture_output=True, text=True).stdout, \
          os.path.dirname(outrig_exec.__file__) == os.path.dirname(outrig_probe.__file__), \
          child.exitcode)",
        wheels = wheels.path(),
    );
    assert_eq!(k.output(5, &through), "('42\\n', True, 0)\n");
    // `--target` is not in the way either.
    let target = format!(
        "import sys\n\
         pip('install', '--no-index', '--target', {target:?}, wheel({wheels:?}, 'outrig_target'))\n\
         sys.path.append({target:?})\n\
         import outrig_target\n\
         outrig_target.ANSWER",
        target = wheels.path().join("target"),
        wheels = wheels.path(),
    );
    assert_eq!(k.output(3, &target), "42\n");
    // Interpreters under one `HOME` share the environment.
    let mut other = Interpreter::spawn(&Start {
        home: Some(home.path()),
        ..Start::default()
    });
    assert_eq!(
        other.output(1, "import outrig_probe\noutrig_probe.ANSWER"),
        "42\n"
    );
}

/// pip offers this interpreter only the bare platform tag, so a package whose
/// wheels are all compiled goes to its source distribution. Whether that builds
/// to something usable is not known until it is built -- MarkupSafe's does, as
/// pure Python -- so nothing is refused. When the build fails, or a package has
/// nothing to build, pip says why last: the package has compiled parts, and
/// this interpreter cannot load them. Only the `pip` command says so:
/// `sys.executable -m pip` is the same pip, unwrapped.
#[test]
fn pip_says_why_a_package_with_compiled_parts_failed_and_builds_one_that_is_pure() {
    let home = tempfile::tempdir().expect("tempdir");
    let index = tempfile::tempdir().expect("tempdir");
    let mut k = Interpreter::spawn(&Start {
        home: Some(home.path()),
        ..Start::default()
    });
    k.output(1, PIP_PROBE);
    let setup = format!(
        "import importlib.util, sys\n\
         index = {index:?}\n\
         # What numpy is without a compiler: compiled wheels for other platforms, and a source\n\
         # distribution whose build fails, either reading its metadata or building the wheel.\n\
         project(index, 'ext', tag=COMPILED, build='fails')\n\
         project(index, 'extlate', tag=COMPILED, build='late')\n\
         # What MarkupSafe is: the same listing, and a source distribution that builds pure.\n\
         project(index, 'extpure', tag=COMPILED, build='pure')\n\
         # What torch is: compiled wheels and nothing else.\n\
         project(index, 'extonly', tag=COMPILED)\n\
         # The same, on a page that also links a file pip cannot use for a reason of its own, as an\n\
         # index does: an egg, an old macOS archive, and a source distribution for no Python there\n\
         # is. pip takes only archives from a directory, so each is a link on a page to reach it.\n\
         project(index, 'extegg', tag=COMPILED)\n\
         project(index, 'extmac', tag=COMPILED)\n\
         project(index, 'extreq', tag=COMPILED)\n\
         # Source distributions that build pure, in a directory pip does not read, so that only the\n\
         # page's link to each, which says whether it is yanked, reaches pip. extyank has 1.0, yanked.\n\
         # extmix has 1.0, yanked, and 2.0rc1, which is not. extpre has 2.0rc1 and nothing else.\n\
         project(index, 'extyank', tag=COMPILED)\n\
         project(index, 'extmix', tag=COMPILED)\n\
         project(index, 'extpre', tag=COMPILED)\n\
         # One source seen twice: the directory holds extdup's source distribution as a file, and a\n\
         # page in it links the same file as yanked. pip reads the page's link first.\n\
         project(index, 'extdup', tag=COMPILED, build='pure')\n\
         linked = os.path.join(index, 'linked')\n\
         os.makedirs(linked)\n\
         project(linked, 'extyank', build='pure')\n\
         project(linked, 'extmix', build='pure')\n\
         project(linked, 'extmix', build='pure', version='2.0rc1')\n\
         project(linked, 'extpre', build='pure', version='2.0rc1')\n\
         open(os.path.join(index, 'links.html'), 'w').write(\
             '<a href=\"extegg-1.0.egg\">extegg-1.0.egg</a>'\
             '<a href=\"macosx10/extmac-1.0.zip\">extmac-1.0.zip</a>'\
             '<a href=\"extreq-1.0.tar.gz\" data-requires-python=\"&lt;3\">extreq-1.0.tar.gz</a>'\
             '<a href=\"linked/extyank-1.0.tar.gz\" data-yanked=\"withdrawn\">extyank-1.0.tar.gz</a>'\
             '<a href=\"linked/extmix-1.0.tar.gz\" data-yanked=\"withdrawn\">extmix-1.0.tar.gz</a>'\
             '<a href=\"linked/extmix-2.0rc1.tar.gz\">extmix-2.0rc1.tar.gz</a>'\
             '<a href=\"linked/extpre-2.0rc1.tar.gz\">extpre-2.0rc1.tar.gz</a>'\
             '<a href=\"extdup-1.0.tar.gz\" data-yanked=\"withdrawn\">extdup-1.0.tar.gz</a>')\n\
         # A wheel for Python 2 does not fit either, and is not compiled.\n\
         project(index, 'py2only', tag='py2-none-any', build='fails')\n\
         project(index, 'buildable', build='pure')\n\
         # Versions: 1.0 is pure and 2.0 compiled only, so 2.0 is the one that is not there to use.\n\
         wheel(index, 'mixed')\n\
         wheel(index, 'mixed', tag=COMPILED, version='2.0')\n\
         # A hash that does not match, which pip finds before it builds anything.\n\
         open(os.path.join(index, 'bad.txt'), 'w').write('ext==1.0 --hash=sha256:' + '0' * 64)\n\
         # Pins in a constraints file, which ask for the same versions as the command line does.\n\
         open(os.path.join(index, 'pin-extonly.txt'), 'w').write('extonly==2.0\\n')\n\
         open(os.path.join(index, 'pin-mixed.txt'), 'w').write('mixed==2.0\\n')\n\
         def said(*args, python=None):\n\
         \x20   run = pip('install', '--no-index', '--find-links', index, *args, python=python, \
                          check=False)\n\
         \x20   return run.returncode, run.stdout + run.stderr\n\
         None",
        index = index.path(),
    );
    k.output(2, &setup);
    // A failed build ends with the note, after pip's own error, naming the package and the
    // reason first, and the image's own Python as the route.
    let failed = "out = {}\n\
                  for name in ('ext', 'extlate'):\n\
                  \x20   code, text = said(name)\n\
                  \x20   last = text.rstrip().rsplit('\\n', 1)[-1]\n\
                  \x20   out[name] = (code != 0, text.index('error:') < text.index(f'note: {name} 1.0'), \
                                     last.startswith(f'note: {name} 1.0 has compiled parts, and \
                                                       this interpreter cannot load compiled \
                                                       code: '), \
                                     'Code that needs a compiled package can run with' in last, \
                                     importlib.util.find_spec(name))\n\
                  out";
    assert_eq!(
        k.output(3, failed),
        "{'ext': (True, True, True, True, None), 'extlate': (True, True, True, True, None)}\n"
    );
    // A package with nothing to build gets the reason on pip's own error.
    let only = "code, text = said('extonly')\n\
                (code != 0, 'No matching distribution found for extonly' in text, \
                 'extonly has compiled parts, and this interpreter cannot load compiled code' \
                 in text)";
    assert_eq!(k.output(4, only), "(True, True, True)\n");
    // `--only-binary` leaves the source distribution out, so it never counts as one pip could use.
    // That does not make it unpublished, and pip can build it without the flag, which works for a
    // source that builds pure: the note names the flag, says nothing about what is published, and
    // leaves out the image's Python, which may not be needed. Compiled wheels and nothing else are
    // still all that is published, with or without the flag. So are they when the other file is
    // one pip would not take with the flag off either -- an egg, a macOS archive, a source for
    // another Python -- since the flag left out nothing that would have built: there is nothing to
    // blame on it, and the answer is the same either way.
    let binary = "out = {}\n\
                  for name in ('extpure', 'ext', 'extonly'):\n\
                  \x20   code, text = said(name, '--only-binary=:all:')\n\
                  \x20   out[name] = (code != 0, '--only-binary' in text, \
                                     'published only as wheels' in text, \
                                     'Code that needs a compiled package can run with' in text)\n\
                  for name in ('extegg', 'extmac', 'extreq'):\n\
                  \x20   out[name] = [(code != 0, '--only-binary' in text, \
                                      'published only as wheels' in text) \
                                     for code, text in (said(name), \
                                                        said(name, '--only-binary=:all:'))]\n\
                  out";
    assert_eq!(
        k.output(8, binary),
        "{'extpure': (True, True, False, False), 'ext': (True, True, False, False), \
         'extonly': (True, False, True, True), \
         'extegg': [(True, False, True), (True, False, True)], \
         'extmac': [(True, False, True), (True, False, True)], \
         'extreq': [(True, False, True), (True, False, True)]}\n"
    );
    // A source is what the flag left out only where pip would have taken it without the flag, and
    // pip takes fewer than it finds. Which releases fit is its release policy: a release candidate
    // is passed over while a final release fits, whether or not that final is yanked, and taken
    // with `--pre`, or when it is all there is. Then a yanked release is passed over unless the
    // requirement pins a version and every release left is yanked. So the project whose final is
    // yanked is a source left out when pinned, or with `--pre`, which takes the candidate, and is
    // nothing the flag cost when asked for as it stands. Each note is checked against what pip
    // does without the flag, last and in an order in which a build that installs the project
    // does not make the next run answer "already satisfied".
    let policy = "out = {}\n\
                  for key, args in (('yanked', ('extyank',)), ('yanked pinned', ('extyank==1.0',)), \
                                    ('mixed', ('extmix',)), ('mixed --pre', ('extmix', '--pre')), \
                                    ('mixed pinned', ('extmix==1.0',)), ('pre only', ('extpre',))):\n\
                  \x20   code, text = said(*args, '--only-binary=:all:')\n\
                  \x20   out[key] = (code != 0, '--only-binary' in text, \
                                    'published only as wheels' in text)\n\
                  out['retry'] = {'yanked': said('extyank')[0] != 0, \
                                  'mixed': said('extmix')[0] != 0, \
                                  'yanked pinned': said('extyank==1.0')[0] == 0, \
                                  'mixed --pre': said('extmix', '--pre')[0] == 0, \
                                  'mixed pinned': said('extmix==1.0')[0] == 0, \
                                  'pre only': said('extpre')[0] == 0}\n\
                  out";
    assert_eq!(
        k.output(9, policy),
        "{'yanked': (True, False, True), 'yanked pinned': (True, True, False), \
         'mixed': (True, False, True), 'mixed --pre': (True, True, False), \
         'mixed pinned': (True, True, False), 'pre only': (True, True, False), \
         'retry': {'yanked': True, 'mixed': True, 'yanked pinned': True, 'mixed --pre': True, \
         'mixed pinned': True, 'pre only': True}}\n"
    );
    // A release pip sees twice, as a file in the directory and as a link on a page in it that marks
    // the same file yanked, is one it takes: it passes over the sighting that is yanked for the
    // one that is not. So its source is one the flag left out, and the note names the flag and
    // leaves out the image's Python, as it does for a source pip sees once. The last of these
    // is pip without the flag, which builds and installs it.
    let duplicated = "code, text = said('extdup', '--only-binary=:all:')\n\
                      (code != 0, '--only-binary' in text, 'published only as wheels' in text, \
                       'Code that needs a compiled package can run with' in text, \
                       said('extdup')[0])";
    assert_eq!(k.output(10, duplicated), "(True, True, False, False, 0)\n");
    // A wheel for another Python is not compiled, and a build that works needs no note.
    let pure = "code, text = said('py2only')\n\
                code2, text2 = said('extpure')\n\
                code3, text3 = said('buildable')\n\
                import extpure, buildable\n\
                (code != 0, 'compiled parts' not in text, \
                 (code2, 'compiled parts' in text2), (code3, 'compiled parts' in text3), \
                 extpure.ANSWER, buildable.ANSWER)";
    assert_eq!(
        k.output(5, pure),
        "(True, True, (0, False), (0, False), 42, 42)\n"
    );
    // The note is for a build that failed, and for versions that are not there to use. A hash that
    // does not match is found before any build, a version that does not exist is not compiled,
    // and a project with a pure 1.0 and a compiled 2.0 is missing 2.0 for that reason. A pin in a
    // constraints file is the same version asked for as one on the command line, so it gets the
    // same answer: none for a 2.0 that is not published at all, and the reason for one that is
    // published only compiled, though the requirement's own specifier is met by the pure 1.0.
    let versions = "code, text = said('-r', os.path.join(index, 'bad.txt'))\n\
                    code2, text2 = said('extonly==2.0')\n\
                    code3, text3 = said('mixed==2.0')\n\
                    code4, text4 = said('extonly', '-c', os.path.join(index, 'pin-extonly.txt'))\n\
                    code5, text5 = said('mixed', '-c', os.path.join(index, 'pin-mixed.txt'))\n\
                    (code != 0, 'DO NOT MATCH THE HASHES' in text, 'compiled parts' in text, \
                     (code2 != 0, 'compiled parts' in text2), \
                     (code3 != 0, 'mixed has compiled parts' in text3), \
                     (code4 != 0, 'compiled parts' in text4), \
                     (code5 != 0, 'mixed has compiled parts' in text5))";
    assert_eq!(
        k.output(7, versions),
        "(True, True, False, (True, False), (True, True), (True, False), (True, True))\n"
    );
    // The same pip run as `sys.executable -m pip` fails the same way, with no note.
    let unwrapped = "code, text = said('ext', python=sys.executable)\n\
                     (code != 0, 'the build failed' in text, 'compiled parts' in text)";
    assert_eq!(k.output(6, unwrapped), "(True, True, False)\n");
}

/// The guard stands down when a seam it wraps is gone from pip, as one may be
/// after a pip upgrade: pip then runs as it would have, minus the note. Here a
/// copy of the payload's pip lacks `Factory.get_installation_error`, which only
/// a failed resolution calls, so installs that resolve still run.
#[test]
fn the_pip_guard_stands_down_when_a_seam_it_wraps_is_gone() {
    let home = tempfile::tempdir().expect("tempdir");
    let work = tempfile::tempdir().expect("tempdir");
    let mut k = Interpreter::spawn(&Start {
        home: Some(home.path()),
        ..Start::default()
    });
    k.output(1, PIP_PROBE);
    let setup = format!(
        "import shutil, sys, sysconfig\n\
         work = {work:?}\n\
         index = os.path.join(work, 'index')\n\
         os.makedirs(index)\n\
         project(index, 'ext', tag=COMPILED, build='fails')\n\
         project(index, 'buildable', build='pure')\n\
         shutil.copytree(os.path.join(sysconfig.get_path('purelib'), 'pip'), os.path.join(work, 'pip'))\n\
         factory = os.path.join(work, 'pip/_internal/resolution/resolvelib/factory.py')\n\
         text = open(factory).read()\n\
         assert 'def get_installation_error' in text\n\
         open(factory, 'w').write(text.replace('def get_installation_error', 'def renamed_error'))\n\
         guard = os.path.expanduser('~/.local/share/outrig/pip-guard.py')\n\
         def said(name):\n\
         \x20   run = subprocess.run([sys.executable, '-I', '-c', \"import sys; \
                                      sys.path.insert(0, sys.argv[1]); guard = sys.argv[2]; \
                                      sys.argv[1:3] = []; \
                                      exec(compile(open(guard).read(), guard, 'exec'))\", \
                                     work, guard, '--isolated', '--disable-pip-version-check', \
                                     '--no-cache-dir', 'install', '--no-index', \
                                     '--find-links', index, name], \
                                    capture_output=True, text=True)\n\
         \x20   return run.returncode, run.stdout + run.stderr\n\
         None",
        work = work.path(),
    );
    k.output(2, &setup);
    let check = "code, text = said('buildable')\n\
                 code2, text2 = said('ext')\n\
                 import buildable\n\
                 (code, buildable.ANSWER, code2 != 0, 'the build failed' in text2, \
                  'compiled parts' in text2)";
    assert_eq!(k.output(3, check), "(0, 42, True, True, False)\n");
}

/// What another Python installs for the container user -- the image's own,
/// with `python3 -m pip install --user` -- is not this interpreter's: the user
/// site is off `sys.path`, and a module put there does not import. Nor does
/// this interpreter's `pip install --user` put anything there: it is refused.
/// And pip run as `sys.executable -m pip` does not see the user site either,
/// so a dependency found only there is unmet, rather than counted as met for
/// a package this interpreter then cannot import.
#[test]
fn the_user_site_is_not_read() {
    let home = tempfile::tempdir().expect("tempdir");
    let wheels = tempfile::tempdir().expect("tempdir");
    let mut k = Interpreter::spawn(&Start {
        home: Some(home.path()),
        ..Start::default()
    });
    k.output(1, PIP_PROBE);
    let planted = "import importlib.util, site, sys\n\
                   user_site = site.getusersitepackages()\n\
                   os.makedirs(user_site)\n\
                   open(os.path.join(user_site, 'outrig_user.py'), 'w').write('ANSWER = 42\\n')\n\
                   (user_site.startswith(os.path.expanduser('~/.local/lib/python3.')), \
                    user_site in sys.path, importlib.util.find_spec('outrig_user'))";
    assert_eq!(k.output(2, planted), "(True, False, None)\n");
    let failed = error_of(&k.exec(3, "import outrig_user"));
    assert!(
        failed.contains("ModuleNotFoundError: No module named 'outrig_user'"),
        "{failed}"
    );
    let refused = format!(
        "try:\n\
         \x20   pip('install', '--no-index', '--user', wheel({wheels:?}, 'outrig_refused'))\n\
         except RuntimeError as e:\n\
         \x20   refused = \"Can not perform a '--user' install\" in str(e)\n\
         (refused, sorted(os.listdir(user_site)))",
        wheels = wheels.path(),
    );
    assert_eq!(k.output(4, &refused), "(True, ['outrig_user.py'])\n");
    let unmet = format!(
        "import zipfile\n\
         zipfile.ZipFile(wheel({wheels:?}, 'outrig_dep')).extractall(user_site)\n\
         try:\n\
         \x20   pip('install', '--no-index', wheel({wheels:?}, 'outrig_top', requires='outrig_dep'), \
                 python=sys.executable, cwd={wheels:?})\n\
         except RuntimeError as e:\n\
         \x20   unmet = 'No matching distribution found for outrig' in str(e)\n\
         child = subprocess.run([sys.executable, '-c', 'import site, sys; \
                                 print(site.ENABLE_USER_SITE, site.getusersitepackages() in sys.path)'], \
                                capture_output=True, text=True)\n\
         (unmet, importlib.util.find_spec('outrig_top'), child.stdout)",
        wheels = wheels.path(),
    );
    assert_eq!(k.output(5, &unmet), "(True, None, 'False False\\n')\n");
}

/// Bounding what the model sees of a value does not bound the value: it
/// stays whole in Python, and a later execution reads any part of it exactly.
#[test]
fn a_value_larger_than_the_context_stays_whole_and_only_its_observation_is_cut() {
    let mut k = Interpreter::start();
    let size = (8 << 20) + 3;
    k.output(1, "big = 'x' * (8 << 20) + 'END'");
    let echo = k.output(2, "big");
    assert!(
        echo.len() < REPR_MAX + 64 && echo.ends_with(&format!("... [{} chars]\n", size + 2)),
        "{echo}"
    );
    let printed = k.exec(3, "print(big)");
    assert_eq!(text(&printed["output"]).len(), OUTPUT_MAX);
    assert_eq!(printed["dropped"], size + 1 - OUTPUT_MAX, "{printed}");
    assert_eq!(
        k.output(4, "len(big), big[-3:], big[4_000_000:4_000_003]"),
        format!("({size}, 'END', 'xxx')\n")
    );
}

// ---------------------------------------------------------------------------- child agents
//
// The interpreter's half of child agents, with the test standing where the host stands: it
// answers a spawn by opening the child's kernel, ends one, and reads the notices that tell it what
// became of each request. The host's own half -- limits, rounds, the record -- is the agent's
// tests'.

impl Interpreter {
    /// Submit `source` to `agent`, and return its result with every message that came first.
    fn exec_collecting(&mut self, agent: &str, id: u64, source: &str) -> (Value, Vec<Value>) {
        self.send(json!({"t": "exec", "agent": agent, "id": id, "src": source}));
        let mut before = Vec::new();
        loop {
            let message = self.recv();
            if message["t"] == "result" && message["agent"] == agent && message["id"] == id {
                return (message, before);
            }
            before.push(message);
        }
    }

    /// Run `source` in `agent`, which must not raise, and return what it printed and the
    /// notices it sent.
    fn noted(&mut self, agent: &str, id: u64, source: &str) -> (String, Vec<Value>) {
        let (result, notices) = self.exec_collecting(agent, id, source);
        assert_eq!(result["status"], "ok", "unexpected raise: {result}");
        (text(&result["output"]), notices)
    }

    /// Run `spawn` in the primary -- code that awaits `runtime.spawn` -- and answer it as the
    /// host does, by opening its kernel as `child`. Returns the spawn as the host was asked it.
    fn spawn_as(&mut self, id: u64, spawn: &str, child: &str) -> Value {
        self.spawn_from(PRIMARY, id, spawn, child)
    }

    /// [`Interpreter::spawn_as`], the spawn run in `parent`.
    fn spawn_from(&mut self, parent: &str, id: u64, spawn: &str, child: &str) -> Value {
        self.send(json!({"t": "exec", "agent": parent, "id": id, "src": spawn}));
        let asked = self.recv();
        assert_eq!(asked["t"], "agent.spawn", "{asked}");
        self.opened(json!({
            "t": "open", "agent": child, "main": false,
            "child": {"kind": asked["kind"], "spawn": asked["id"], "requests_max": 4},
        }));
        self.send(json!({
            "t": "spawned", "agent": parent, "id": asked["id"], "child": child, "requests_max": 4,
        }));
        let result = self.recv();
        assert!(
            result["t"] == "result" && result["status"] == "ok",
            "the spawn did not return: {result}"
        );
        asked
    }
}

/// The notice of kind `kind` among `notices`.
fn notice<'a>(notices: &'a [Value], kind: &str) -> &'a Value {
    notices
        .iter()
        .find(|n| n["t"] == kind)
        .unwrap_or_else(|| panic!("no {kind} among {notices:?}"))
}

const THING: &str = "from dataclasses import dataclass\n\
                     @dataclass\n\
                     class Thing:\n    n: int\n";

/// A child's kernel has its parent's inputs, as copies, its own namespace, and no user channel; a
/// spawn the host refused raises the error it named, and an input that is not data is refused
/// before anything is asked.
#[test]
fn a_child_kernel_holds_its_inputs_and_no_user_channel() {
    let mut k = Interpreter::start();
    k.output(1, &format!("{THING}rows = [Thing(1), Thing(2)]"));
    let asked = k.spawn_as(
        2,
        "child = await runtime.spawn('w', prompt='p', inputs={'n': 3, 'rows': rows})",
        "c1",
    );
    assert_eq!(asked["kind"], "work");
    assert_eq!(
        asked["manifest"],
        json!([
            {"name": "n", "type": "int", "preview": "3"},
            {"name": "rows", "type": "list[Thing]", "preview": "[{\"n\": 1}, {\"n\": 2}]"},
        ])
    );
    k.output(3, "rows[0].n = 99");
    assert_eq!(
        k.output_in(
            "c1",
            4,
            "print(sorted(runtime.channels), n, [r.n for r in rows], 'rows' in dir())"
        ),
        "['progress'] 3 [1, 2] True\n",
        "a copy, and no user channel"
    );
    assert_eq!(
        k.output(
            5,
            "print(child.id, child.name, child.kind, child.status, dict(child.channels))"
        ),
        "c1 w work idle {}\n"
    );
    let error = k.exec(6, "runtime.complete");
    assert!(
        text(&error["error"]).contains("this agent is no child"),
        "{error}"
    );

    let (result, asked) = k.exec_collecting(
        PRIMARY,
        7,
        "await runtime.spawn('x', prompt='p', inputs={'f': open})",
    );
    assert!(asked.is_empty(), "nothing asked: {asked:?}");
    assert!(
        text(&result["error"]).contains("TypeError: f is a builtin_function_or_method"),
        "{result}"
    );

    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 8,
                  "src": "await runtime.spawn('y', prompt='p')"}));
    let asked = k.recv();
    k.send(json!({"t": "spawned", "agent": PRIMARY, "id": asked["id"],
                  "error": {"kind": "limit", "message": "children-max (1) reached"}}));
    let refused = k.recv();
    assert!(
        text(&refused["error"]).contains("outrig._agents.AgentLimitReached: children-max (1)"),
        "{refused}"
    );
}

/// Each kind of agent's `help(runtime)` is whole, and names the channels that agent has: the
/// primary's user channel, a work child's `complete` and `progress`, a request child's channels.
/// None sends the reader to a class name no kernel binds.
#[test]
fn help_on_a_runtime_names_the_channels_that_agent_has() {
    let mut k = Interpreter::start();
    k.spawn_as(1, "w = await runtime.spawn('w', prompt='p')", "c1");
    k.spawn_as(
        2,
        "r = await runtime.spawn('r', prompt='p', requests={'fizz': (str, int)})",
        "c2",
    );

    let primary = k.output(3, "help(runtime)");
    let work = k.output_in("c1", 4, "help(runtime)");
    let request = k.output_in("c2", 5, "help(runtime)");
    for (who, said) in [
        ("primary", &primary),
        ("work", &work),
        ("request", &request),
    ] {
        // Whole: cut at nothing, and carrying the part every agent is told.
        assert!(
            !said.contains("[help cut at") && said.contains("runtime.context.promote(turn)"),
            "{who}: {said}"
        );
        // Nothing sends the reader to a class, which no kernel binds under any name.
        assert!(!said.contains("help(Runtime)"), "{who}: {said}");
    }
    assert!(
        primary.contains("is how")
            && primary.contains("the user reaches you and you reach them")
            && !primary.contains("await runtime.complete(value)"),
        "{primary}"
    );
    assert!(
        work.contains("await runtime.complete(value)")
            && work.contains("await runtime.fail(message)")
            && work.contains("runtime.channels[\"progress\"]")
            && !work.contains("the user reaches you and you reach them"),
        "{work}"
    );
    assert!(
        request.contains("await d.reply(value)")
            && request.contains("no `runtime.complete`")
            && !request.contains("runtime.fail")
            && !request.contains("runtime.channels[\"progress\"]"),
        "{request}"
    );
    assert!(!primary.contains("runtime.fail"), "{primary}");
}

/// A request crosses to the child as a copy of its body; a reply that fails its check raises in
/// the child with its path and counts an attempt; one that passes settles the handle with a copy;
/// and a reply after that is refused, as the host is told at each step.
#[test]
fn a_request_is_received_answered_and_settles_its_handle_once() {
    let mut k = Interpreter::start();
    k.output(1, &format!("{THING}import outrig"));
    let asked = k.spawn_as(
        2,
        "child = await runtime.spawn('r', prompt='p', \
         requests={'fizz': outrig.Request(str, Thing, doc='counts')})",
        "c1",
    );
    assert_eq!(asked["kind"], "request");
    assert_eq!(asked["channels"][0]["name"], "fizz");
    assert_eq!(asked["channels"][0]["doc"], "counts");
    assert_eq!(asked["channels"][0]["reply_type"], "Thing");
    assert_eq!(
        k.output_in("c1", 3, "print(sorted(runtime.channels), Thing.__name__)"),
        "['fizz'] Thing\n",
        "the reply type is bound by its name"
    );

    let (said, notices) = k.noted(
        PRIMARY,
        4,
        "h = child.channels['fizz'].request('hello')\n\
         print(h.status, child.channels['fizz'].pending())",
    );
    assert_eq!(said, "waiting (child idle) 1\n");
    let sent = notice(&notices, "agent.request");
    assert_eq!(sent["child"], "c1");
    assert_eq!(sent["channel"], "fizz");
    let request = sent["request"].clone();

    let (said, notices) = k.noted(
        "c1",
        5,
        "d = await runtime.channels['fizz'].receive()\nprint(d.id, d.body, d.sender)",
    );
    assert_eq!(said, format!("{request} hello primary\n"));
    assert_eq!(notice(&notices, "agent.received")["request"], request);

    let (wrong, notices) = k.exec_collecting("c1", 6, "await d.reply({'n': 'five'})");
    assert!(
        text(&wrong["error"]).contains("attempt 1 of 3") && text(&wrong["error"]).contains("$.n"),
        "{wrong}"
    );
    assert_eq!(notice(&notices, "agent.answered")["attempt"], 1);
    assert_eq!(
        k.output(7, "print(h.done(), h.status)"),
        "False received (child idle)\n"
    );

    let (_, notices) = k.noted("c1", 8, "await d.reply(Thing(n=len(d.body)))");
    let ended = notice(&notices, "agent.ended");
    assert_eq!(
        (&ended["request"], &ended["outcome"]),
        (&request, &json!("accepted"))
    );
    assert_eq!(
        k.output(
            9,
            "r = await h\nprint(r, type(r) is Thing, h.status, await h is r)"
        ),
        "Thing(n=5) True accepted (child idle) True\n"
    );

    let (late, notices) = k.exec_collecting("c1", 10, "await d.reply(Thing(n=1))");
    assert!(
        text(&late["error"]).contains("RequestEnded")
            && text(&late["error"]).contains("already ended"),
        "{late}"
    );
    assert_eq!(notice(&notices, "agent.refused")["ended"], "accepted");
    let (send, _) = k.exec_collecting("c1", 11, "await runtime.channels['fizz'].send(Thing(1))");
    assert!(text(&send["error"]).contains("TypeError"), "{send}");
    let (complete, _) = k.exec_collecting("c1", 12, "await runtime.complete(Thing(1))");
    assert!(
        text(&complete["error"]).contains("d.reply(value)"),
        "{complete}"
    );
    let (submit, notices) = k.exec_collecting(PRIMARY, 13, "child.submit({}, result=Thing)");
    assert!(
        text(&submit["error"]).contains("TypeError")
            && text(&submit["error"]).contains("takes no submissions"),
        "{submit}"
    );
    assert!(notices.is_empty(), "nothing sent: {notices:?}");
}

/// Every error a child's work ends with is an `outrig.AgentError`, so one `except` around
/// `await h` catches each, and lets the caller's own errors through.
#[test]
fn every_failure_of_a_wait_is_an_agent_error() {
    let mut k = Interpreter::start();
    let hierarchy = py(r#"
        import outrig
        errors = (outrig.CompletionRejected, outrig.AgentReleased, outrig.AgentRequestFailed,
                  outrig.AgentLimitReached, outrig.BudgetExhausted, outrig.SessionClosing,
                  outrig.RequestCancelled, outrig.RequestEnded)
        print(all(issubclass(e, outrig.AgentError) for e in errors), issubclass(TypeError, outrig.AgentError))
        "#);
    assert_eq!(k.output(1, &hierarchy), "True False\n");
    k.spawn_as(
        2,
        "child = await runtime.spawn('r', prompt='p', requests={'fizz': (str, int)})",
        "c1",
    );
    let caught = py(r#"
        h = child.channels['fizz'].request('a')
        h.cancel()
        try:
            await h
        except outrig.AgentError as e:
            print('caught', type(e).__name__)
        try:
            try:
                len(5)
            except outrig.AgentError:
                print('caught a TypeError')
        except TypeError:
            print('passed through')
        "#);
    let (said, _) = k.noted(PRIMARY, 3, &caught);
    assert_eq!(said, "caught RequestCancelled\npassed through\n");
}

/// A spawn or a submission whose line to the host would be longer than one may be raises
/// `ValueError` where it is made, sending nothing and keeping nothing: the host would drop the
/// line unread, and the spawn would wait for an answer, or the submission for a round, for good.
#[test]
fn a_line_too_long_for_the_host_is_refused_where_it_is_made() {
    let mut k = Interpreter::start();
    let (spawn, notices) = k.exec_collecting(
        PRIMARY,
        1,
        "await runtime.spawn('big', prompt='x' * (1 << 20))",
    );
    assert!(
        text(&spawn["error"]).contains("ValueError: this spawn is")
            && text(&spawn["error"]).contains("shorten the prompt"),
        "{spawn}"
    );
    assert!(notices.is_empty(), "nothing sent: {notices:?}");
    assert_eq!(
        k.output(2, "import __main__\nprint(len(__main__._spawning))"),
        "0\n"
    );

    k.spawn_as(3, "child = await runtime.spawn('w', prompt='p')", "c1");
    let (submit, notices) = k.exec_collecting(
        PRIMARY,
        4,
        "child.submit({'x' * 200 + str(n): n for n in range(6000)}, result=int)",
    );
    assert!(
        text(&submit["error"]).contains("ValueError: this submission is"),
        "{submit}"
    );
    assert!(notices.is_empty(), "nothing sent: {notices:?}");
    assert_eq!(
        k.output(5, "print(child._child.unsettled, len(child._child.queue))"),
        "0 0\n",
        "nothing taken, nothing queued"
    );
}

/// Cancelled before the child receives it, a request never reaches it; after, the child's reply
/// raises `RequestCancelled`. Either way the handle settles cancelled at once.
#[test]
fn a_cancelled_request_never_reaches_the_child_or_refuses_its_reply() {
    let mut k = Interpreter::start();
    k.output(1, "import outrig");
    k.spawn_as(
        2,
        "child = await runtime.spawn('r', prompt='p', requests={'fizz': (str, int)})",
        "c1",
    );
    let (said, notices) = k.noted(
        PRIMARY,
        3,
        "early = child.channels['fizz'].request('a')\n\
         print(early.cancel(), child.channels['fizz'].pending(), early.status)",
    );
    assert_eq!(said, "True 0 failed: cancelled (child idle)\n");
    let ended = notice(&notices, "agent.ended");
    assert_eq!(
        (&ended["outcome"], &ended["received"]),
        (&json!("cancelled"), &json!(false))
    );
    let (raised, _) = k.exec_collecting(PRIMARY, 4, "await early");
    assert!(
        text(&raised["error"]).contains("RequestCancelled"),
        "{raised}"
    );

    k.noted(PRIMARY, 5, "late = child.channels['fizz'].request('b')");
    k.noted("c1", 6, "d = await runtime.channels['fizz'].receive()");
    let (said, notices) = k.noted(PRIMARY, 7, "print(late.cancel())");
    assert_eq!(said, "True\n");
    assert_eq!(notice(&notices, "agent.ended")["received"], true);
    let (refused, _) = k.exec_collecting("c1", 8, "await d.reply(1)");
    assert!(
        text(&refused["error"]).contains("RequestCancelled"),
        "{refused}"
    );
    assert_eq!(
        k.output_in("c1", 9, "print(runtime.channels['fizz'].pending())"),
        "0\n"
    );
}

/// A request the host ends before its child reads it, because the child's model fails for good, is
/// not kept for the child: a parent that goes on sending leaves nothing queued, on a request
/// child's channel or in a work child's queue.
#[test]
fn a_request_the_host_ends_unread_is_not_kept_for_the_child() {
    let mut k = Interpreter::start();
    k.output(1, "import outrig");
    k.spawn_as(
        2,
        "child = await runtime.spawn('r', prompt='p', requests={'fizz': (str, int)})",
        "c1",
    );
    k.spawn_as(3, "work = await runtime.spawn('w', prompt='p')", "c2");
    let (_, notices) = k.noted(
        PRIMARY,
        4,
        "asked = child.channels['fizz'].request('a')\nsubmitted = work.submit({}, result=int)",
    );
    let sent: Vec<&Value> = notices
        .iter()
        .filter(|n| n["t"] == "agent.request")
        .collect();
    assert_eq!(sent.len(), 2, "{notices:?}");
    for request in sent {
        k.send(json!({
            "t": "settle", "agent": request["child"], "id": request["request"],
            "outcome": "failed", "message": "the model fails",
        }));
        k.until("agent.ended", Vec::new());
    }
    assert_eq!(
        k.output(
            5,
            "print(asked.status.state, submitted.status.state, child.channels['fizz'].pending(), \
             len(work._child.queue), child._child.unsettled, work._child.unsettled)"
        ),
        "failed failed 0 0 0 0\n"
    );
}

/// The host's word can come between a request's being told of and its being queued, since the
/// host hears of it first. A request that ended by then is not queued after.
#[test]
fn a_request_the_host_ended_before_it_was_queued_is_not_queued() {
    let mut k = Interpreter::start();
    k.output(1, "import outrig");
    k.spawn_as(
        2,
        "child = await runtime.spawn('r', prompt='p', requests={'fizz': (str, int)})",
        "c1",
    );
    // The host answers from its own thread; here, as the notice goes out, which is as soon as it
    // can.
    let (said, _) = k.noted(
        PRIMARY,
        3,
        "import __main__\n\
         real = __main__._notify\n\
         def host_settles_first(line):\n    \
             real(line)\n    \
             if line.get('t') == 'agent.request':\n        \
                 __main__._works[line['request']].end(\n            \
                     'failed', error=outrig.AgentRequestFailed('the model fails'))\n\
         __main__._notify = host_settles_first\n\
         try:\n    \
             h = child.channels['fizz'].request('a')\n\
         finally:\n    \
             __main__._notify = real\n\
         print(h.status.state, child.channels['fizz'].pending(), child._child.unsettled)",
    );
    assert_eq!(said, "failed 0 0\n");
}

/// A cancel the host gives a `cause` raises `RequestCancelled` with an `AgentRequestFailed` as its
/// `__cause__`, as `raise ... from` makes it, so a traceback shows both, and the host hears the
/// cause in the end; one it gives none has no `__cause__`. A host that sends a rejection, which it
/// no longer makes, ends nothing.
#[test]
fn a_host_cancel_with_a_cause_raises_it_chained() {
    let mut k = Interpreter::start();
    k.output(1, "import outrig");
    k.spawn_as(2, "work = await runtime.spawn('w', prompt='p')", "c1");
    let (_, notices) = k.noted(
        PRIMARY,
        3,
        "chained = work.submit({}, result=int)\nplain = work.submit({}, result=int)",
    );
    let sent: Vec<&Value> = notices
        .iter()
        .filter(|n| n["t"] == "agent.request")
        .collect();
    assert_eq!(sent.len(), 2, "{notices:?}");
    k.send(json!({
        "t": "settle", "agent": "c1", "id": sent[0]["request"],
        "outcome": "rejected", "message": "ended without completing", "cause": null,
    }));
    let mut ended = Vec::new();
    for (request, cause) in sent
        .iter()
        .zip([json!("finish reason content_filter"), Value::Null])
    {
        k.send(json!({
            "t": "settle", "agent": request["child"], "id": request["request"],
            "outcome": "cancelled", "cause": cause,
            "message": format!(
                "submission {} was cancelled: the child ended its rounds without completing it",
                request["request"]
            ),
        }));
        ended.push(k.until("agent.ended", Vec::new()).1);
    }
    assert_eq!(
        ended[0]["request"], sent[0]["request"],
        "the rejection ended nothing"
    );
    assert_eq!(ended[0]["outcome"], "cancelled");
    assert_eq!(ended[0]["received"], false, "never given to the child");
    assert_eq!(ended[0]["cause"], "finish reason content_filter");
    assert!(ended[1]["cause"].is_null(), "{}", ended[1]);
    let said = k.output(
        4,
        "import traceback\n\
         for h in (chained, plain):\n    \
             try:\n        \
                 await h\n    \
             except outrig.RequestCancelled as e:\n        \
                 shown = ''.join(traceback.format_exception(e))\n        \
                 print(e, '|', type(e.__cause__).__name__, e.__cause__, '|', \
                       'direct cause' in shown, '|', h.status)",
    );
    let lines: Vec<&str> = said.lines().collect();
    assert_eq!(lines.len(), 2, "{said}");
    assert!(
        lines[0].ends_with(
            "was cancelled: the child ended its rounds without completing it | \
             AgentRequestFailed finish reason content_filter | True | failed: cancelled (child \
             idle)"
        ),
        "{said}"
    );
    assert!(
        lines[1].ends_with(
            "without completing it | NoneType None | False | failed: cancelled (child idle)"
        ),
        "{said}"
    );
}

/// The host's cancel of a request takes one still unread out of the child's queue before it ends
/// it, as `h.cancel()` does: `received` is false, `pending()` is 0, and the child never takes it.
/// One the child took ends `received`, and the child's answer to it after raises
/// `RequestCancelled` carrying why. Each sender's exception says the host's why, and a sender's
/// own cancel, as before, says it was its sender's.
#[test]
fn a_host_cancel_withdraws_an_unread_request_and_refuses_a_late_answer() {
    let mut k = Interpreter::start();
    k.output(1, &format!("{THING}import outrig"));
    k.spawn_as(
        2,
        "child = await runtime.spawn('r', prompt='p', requests={'fizz': (str, Thing)})",
        "c1",
    );
    let (_, notices) = k.noted(
        PRIMARY,
        3,
        "taken = child.channels['fizz'].request('a')\n\
         unread = child.channels['fizz'].request('b')\n\
         mine = child.channels['fizz'].request('c')",
    );
    let ids: Vec<Value> = notices
        .iter()
        .filter(|n| n["t"] == "agent.request")
        .map(|n| n["request"].clone())
        .collect();
    assert_eq!(ids.len(), 3, "{notices:?}");
    k.noted("c1", 4, "d = await runtime.channels['fizz'].receive()");
    let mut ended = Vec::new();
    for (id, without) in ids.iter().zip(["answering", "reading"]) {
        k.send(json!({
            "t": "settle", "agent": "c1", "id": id, "outcome": "cancelled", "cause": null,
            "message": format!(
                "request {id} was cancelled: the child ended its rounds without {without} it"
            ),
        }));
        ended.push(k.until("agent.ended", Vec::new()).1);
    }
    assert_eq!(
        [&ended[0]["received"], &ended[1]["received"]],
        [&json!(true), &json!(false)]
    );
    assert!(
        ended
            .iter()
            .all(|end| end["outcome"] == "cancelled" && end["message"].is_string()),
        "{ended:?}"
    );
    let (said, _) = k.noted(
        PRIMARY,
        5,
        "mine.cancel()\n\
         print(child.channels['fizz'].pending())\n\
         for h in (taken, unread, mine):\n    \
             try:\n        \
                 await h\n    \
             except outrig.RequestCancelled as e:\n        \
                 print(e, '|', h.status.state, h.status.reason)",
    );
    assert_eq!(
        said,
        format!(
            "0\n\
             request {} was cancelled: the child ended its rounds without answering it | failed \
             cancelled\n\
             request {} was cancelled: the child ended its rounds without reading it | failed \
             cancelled\n\
             request {} on child 'r' (c1)'s channel 'fizz' was cancelled by its sender | failed \
             cancelled\n",
            ids[0], ids[1], ids[2]
        )
    );
    let (late, notices) = k.exec_collecting("c1", 6, "await d.reply(Thing(n=1))");
    assert!(
        text(&late["error"]).contains(&format!(
            "RequestCancelled: request {} was cancelled: the child ended its rounds without \
             answering it; it takes no answer",
            ids[0]
        )),
        "{late}"
    );
    assert_eq!(notice(&notices, "agent.refused")["ended"], "cancelled");
    let (late, _) = k.exec_collecting("c1", 7, "await d.fail('too late')");
    assert!(text(&late["error"]).contains("RequestCancelled"), "{late}");
    let (none, notices) = k.exec_collecting(
        "c1",
        8,
        "await asyncio.wait_for(runtime.channels['fizz'].receive(), 0.2)",
    );
    assert!(text(&none["error"]).contains("TimeoutError"), "{none}");
    assert!(
        notices.iter().all(|n| n["t"] != "agent.received"),
        "the cancelled requests were never taken: {notices:?}"
    );
}

/// A work child ends a submission it cannot complete with `runtime.fail(message)`: its sender's
/// handle raises `AgentRequestFailed` carrying the message, and a second end raises. A work child
/// given nothing yet has nothing to fail; the primary and a request child have no
/// `runtime.fail`, each told what it has instead.
#[test]
fn runtime_fail_ends_a_submission_and_only_a_work_child_has_it() {
    let mut k = Interpreter::start();
    k.output(1, "import outrig");
    k.spawn_as(2, "work = await runtime.spawn('w', prompt='p')", "c1");
    let (early, _) = k.exec_collecting("c1", 3, "await runtime.fail('nothing yet')");
    assert!(text(&early["error"]).contains("nothing to fail"), "{early}");
    let (_, notices) = k.noted(PRIMARY, 4, "h = work.submit({}, result=int)");
    let request = notice(&notices, "agent.request")["request"].clone();
    k.send(json!({"t": "assign", "agent": "c1", "id": 60}));
    let (_, assigned) = k.until("agent.assigned", Vec::new());
    assert_eq!(assigned["request"], request);
    let (_, notices) = k.noted("c1", 5, "await runtime.fail('no such file')");
    let ended = notice(&notices, "agent.ended");
    assert_eq!(
        (&ended["outcome"], &ended["message"]),
        (&json!("failed"), &json!("no such file"))
    );
    assert_eq!(
        k.output(
            6,
            "try:\n    await h\n\
             except outrig.AgentRequestFailed as e:\n    print(e.message, h.status)"
        ),
        "no such file failed: failed (child idle)\n"
    );
    let (again, _) = k.exec_collecting("c1", 7, "await runtime.fail('again')");
    assert!(text(&again["error"]).contains("RequestEnded"), "{again}");

    let primary = k.exec(8, "runtime.fail");
    assert!(
        text(&primary["error"]).contains("runtime.fail is a work child's")
            && text(&primary["error"]).contains("this agent is no child"),
        "{primary}"
    );
    k.spawn_as(
        9,
        "r = await runtime.spawn('r', prompt='p', requests={'fizz': (str, int)})",
        "c2",
    );
    let (request_child, _) = k.exec_collecting("c2", 10, "runtime.fail");
    assert!(
        text(&request_child["error"]).contains("has no runtime.fail")
            && text(&request_child["error"]).contains("await d.fail(message)"),
        "{request_child}"
    );
}

/// A submission waits until the host gives it to the work child between rounds; its inputs are
/// then bound, and the child completes it with the JSON form of its result, which the handle
/// gives back as an instance. Progress arrives on the handle and settles nothing.
#[test]
fn a_submission_is_assigned_completed_and_reports_progress() {
    let mut k = Interpreter::start();
    k.output(
        1,
        "from dataclasses import dataclass\n\
         @dataclass\n\
         class Total:\n    total: int\n",
    );
    k.spawn_as(2, "child = await runtime.spawn('w', prompt='p')", "c1");
    let (_, notices) = k.noted(
        PRIMARY,
        3,
        "h = child.submit({'xs': [1, 2]}, result=Total)\nprint(h.status)",
    );
    let sent = notice(&notices, "agent.request");
    assert_eq!(sent["channel"], Value::Null);
    assert_eq!(sent["manifest"][0]["type"], "list[int]");
    assert_eq!(sent["result"]["type"], "Total");
    let request = sent["request"].clone();

    k.send(json!({"t": "assign", "agent": "c1", "id": 50}));
    let received = k.recv();
    assert_eq!(
        (&received["t"], &received["request"]),
        (&json!("agent.received"), &request)
    );
    let assigned = k.recv();
    assert_eq!(
        (&assigned["t"], &assigned["request"]),
        (&json!("agent.assigned"), &request)
    );
    assert_eq!(k.output(4, "print(h.status)"), "running (child idle)\n");
    k.noted(
        "c1",
        5,
        "await runtime.channels['progress'].send('half way')",
    );
    assert_eq!(
        k.output(
            6,
            "d = await h.progress.receive()\nprint(d.body, d.sender, h.done())"
        ),
        "half way c1 False\n"
    );
    let (_, notices) = k.noted("c1", 7, "await runtime.complete({'total': sum(xs)})");
    assert_eq!(notice(&notices, "agent.ended")["outcome"], "accepted");
    assert_eq!(k.output(8, "print(await h)"), "Total(total=3)\n");

    k.send(json!({"t": "assign", "agent": "c1", "id": 51}));
    let assigned = k.recv();
    assert_eq!(
        (&assigned["t"], &assigned["request"]),
        (&json!("agent.assigned"), &Value::Null)
    );
}

/// Class names are checked before a submission or spawn is sent, even when a type is known
/// only by an alias or nested in another result type.
fn refuses_invalid_class_bindings(k: &mut Interpreter, action: &str) {
    let source = py(r#"
        import dataclasses, outrig
        for name in ('runtime', 'asyncio', 'class', '__result__', '__hidden', 'not-a-name'):
            Alias = dataclasses.make_dataclass('Result', [('value', int)])
            Alias.__name__ = Alias.__qualname__ = name
            Wrapper = dataclasses.make_dataclass('Wrapper', [('inner', Alias)])
            for Result in (Alias, list[Alias], Wrapper):
                try:
                    ACTION
                except TypeError as e:
                    message = str(e)
                    assert f'class {name}:' in message, message
                    assert f'{name!r} cannot name a variable in the child' in message, message
                else:
                    raise AssertionError(f'accepted {name}: {Result}')
        print('refused')
    "#)
    .replace("ACTION", action);
    let (output, notices) = k.noted(PRIMARY, 10, &source);
    assert_eq!(output, "refused\n");
    assert!(notices.is_empty(), "validation sent messages: {notices:?}");
}

#[test]
fn a_submission_refuses_invalid_class_bindings() {
    let mut k = Interpreter::start();
    k.spawn_as(1, "child = await runtime.spawn('w', prompt='p')", "c1");
    refuses_invalid_class_bindings(&mut k, "child.submit({}, result=Result)");
}

#[test]
fn request_channels_refuse_invalid_class_bindings() {
    let mut k = Interpreter::start();
    refuses_invalid_class_bindings(
        &mut k,
        "await runtime.spawn('r', prompt='p', requests={'query': (str, Result)})",
    );
    refuses_invalid_class_bindings(
        &mut k,
        "await runtime.spawn('r', prompt='p', requests={'query': (Result, str)})",
    );
}

#[test]
fn a_declaration_refuses_invalid_class_bindings() {
    let mut k = Interpreter::start();
    refuses_invalid_class_bindings(
        &mut k,
        "@outrig.agent\n            async def f() -> Result:\n                \"Return a result.\"",
    );
}

/// Ending a child's kernel ends every request it holds `AgentReleased`, cancels its background
/// tasks, and removes it, which it says; the session's close ends every open request with the
/// closing error.
#[test]
fn an_ended_kernel_releases_its_requests_and_is_gone() {
    let mut k = Interpreter::start();
    k.spawn_as(
        1,
        "child = await runtime.spawn('r', prompt='p', requests={'fizz': (str, int)})",
        "c1",
    );
    k.output_in(
        "c1",
        2,
        "import asyncio\nforever = asyncio.create_task(asyncio.sleep(3600), name='forever')",
    );
    k.noted(PRIMARY, 3, "h = child.channels['fizz'].request('a')");
    k.send(json!({"t": "end", "agent": "c1", "id": 52}));
    let ended = k.recv();
    assert_eq!(
        (&ended["t"], &ended["outcome"]),
        (&json!("agent.ended"), &json!("released"))
    );
    let gone = k.recv();
    assert_eq!(
        (&gone["t"], &gone["agent"]),
        (&json!("ended"), &json!("c1"))
    );
    let (raised, _) = k.exec_collecting(PRIMARY, 4, "await h");
    assert!(text(&raised["error"]).contains("AgentReleased"), "{raised}");
    assert_eq!(
        k.output(5, "import __main__\nprint('c1' in __main__._kernels)"),
        "False\n"
    );

    k.spawn_as(
        6,
        "other = await runtime.spawn('r', prompt='p', requests={'fizz': (str, int)})",
        "c2",
    );
    k.noted(PRIMARY, 7, "h2 = other.channels['fizz'].request('b')");
    k.send(json!({"t": "close", "reason": "the owner closed it"}));
    let closed = k.recv();
    assert_eq!(closed["outcome"], "closed", "{closed}");
    let (raised, _) = k.exec_collecting(PRIMARY, 8, "await h2");
    assert!(
        text(&raised["error"]).contains("SessionClosing")
            && text(&raised["error"]).contains("owner"),
        "{raised}"
    );
}

// ---------------------------------------------------------------------------- declared functions
//
// `@outrig.agent`, the interpreter's half: a call of a declared function launches a child, gives
// it the call's arguments as a submission, and releases it once that has ended, with the test
// standing where the host stands. The checks a declaration itself makes need no host at all.

/// The module a submission's declarations belong to: the primary's kernel module.
const PRIMARY_MODULE: &str = "outrig_session_primary";

/// A result type, and a declared function whose body would raise if it ever ran, with braces in
/// its docstring.
const ADD: &str = r#"
from dataclasses import dataclass
import inspect, outrig
@dataclass
class Total:
    total: int

@outrig.agent
async def add(xs: list[int], scale: int = 1) -> Total:
    """ROLE adder: add up `xs`, then scale by `scale`; {scale} and {} stay braces."""
    raise AssertionError("the body ran")
"#;

/// A result whose `doc()` text is large is in the spawn once, as the schema: the signature and
/// the result's type name it without that text, so the call is launched, not refused for size.
#[test]
fn a_calls_documentation_is_sent_once() {
    let mut k = Interpreter::start();
    k.output(
        1,
        r#"
import outrig
from typing import Annotated

@outrig.agent
async def big(n: int) -> Annotated[str, outrig.schema.doc("x" * 400_000)]:
    """ROLE big."""
"#,
    );
    let (_, asked, _, request) = k.called(2, "big(1)", "c1");
    assert_eq!(asked["call"]["signature"], "big(n: int) -> str");
    assert_eq!(asked["call"]["result"]["type"], "str");
    assert_eq!(request["result"]["type"], "str");
    let schema = asked["call"]["result"]["schema"].as_str().expect("schema");
    assert!(
        schema.contains("xxxx"),
        "the documentation is in the schema"
    );
}

/// `bytes` as the digest a declaration carries.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Interpreter {
    /// Read messages until one of kind `kind`, looking in `pending` first. Returns what came
    /// before it, in order, and then it.
    fn until(&mut self, kind: &str, pending: Vec<Value>) -> (Vec<Value>, Value) {
        let mut before = Vec::new();
        let mut pending = pending.into_iter();
        loop {
            let message = match pending.next() {
                Some(message) => message,
                None => self.recv(),
            };
            if message["t"] == kind {
                before.extend(pending);
                return (before, message);
            }
            before.push(message);
        }
    }

    /// Run `source` in the primary, which calls one declared function, and return its result
    /// and the spawn the call asked for, in whichever order they came.
    fn calling(&mut self, id: u64, source: &str) -> (Value, Value) {
        self.send(json!({"t": "exec", "agent": PRIMARY, "id": id, "src": source}));
        let (mut result, mut asked) = (None, None);
        while result.is_none() || asked.is_none() {
            let message = self.recv();
            if message["t"] == "result" && message["id"] == id {
                result = Some(message);
            } else if message["t"] == "agent.spawn" {
                asked = Some(message);
            } else {
                panic!("unexpected before the spawn was asked: {message}");
            }
        }
        (result.expect("result"), asked.expect("spawn"))
    }

    /// Answer `asked`, a spawn, as the host does, opening `child`'s kernel for it, and return
    /// the `agent.call` notice the call sends once it has its child.
    fn launched(&mut self, asked: &Value, child: &str) -> Value {
        self.opened(json!({
            "t": "open", "agent": child, "main": false,
            "child": {"kind": asked["kind"], "spawn": asked["id"], "requests_max": 4},
        }));
        self.send(json!({
            "t": "spawned", "agent": PRIMARY, "id": asked["id"], "child": child, "requests_max": 4,
        }));
        let call = self.recv();
        assert_eq!(call["t"], "agent.call", "{call}");
        assert_eq!(call["child"], child, "{call}");
        call
    }

    /// `calling` and `launched` in one, for a call that goes on to its submission: the exec's
    /// output, the spawn as asked, the `agent.call` notice, and the `agent.request` notice.
    fn called(&mut self, id: u64, source: &str, child: &str) -> (String, Value, Value, Value) {
        let (result, asked) = self.calling(id, source);
        assert_eq!(result["status"], "ok", "unexpected raise: {result}");
        let call = self.launched(&asked, child);
        let request = self.recv();
        assert_eq!(request["t"], "agent.request", "{request}");
        assert_eq!(
            request["request"], call["request"],
            "one id names the call and its request"
        );
        (text(&result["output"]), asked, call, request)
    }

    /// Give `child` the submission waiting for it, as the host does between rounds, and return
    /// the request's id.
    fn assigned(&mut self, child: &str, id: u64) -> Value {
        self.send(json!({"t": "assign", "agent": child, "id": id}));
        let received = self.recv();
        assert_eq!(received["t"], "agent.received", "{received}");
        let assigned = self.recv();
        assert_eq!(assigned["t"], "agent.assigned", "{assigned}");
        assigned["request"].clone()
    }

    /// Answer the release of `child` that `ask` asks for, as the host does: end its kernel, say
    /// it is released, and answer. Returns the `agent.call.ended` notice that follows.
    fn release_answered(&mut self, child: &str, ask: &Value) -> Value {
        assert_eq!(ask["children"], json!([child]), "{ask}");
        self.send(json!({"t": "end", "agent": child, "id": 900}));
        let (_, ended) = self.until("ended", Vec::new());
        assert_eq!(ended["agent"], child, "{ended}");
        self.send(json!({
            "t": "child", "agent": PRIMARY, "id": 0, "child": child, "state": "released",
        }));
        self.send(json!({"t": "released", "agent": PRIMARY, "id": ask["id"], "error": null}));
        let (rest, settled) = self.until("agent.call.ended", Vec::new());
        assert!(
            rest.is_empty(),
            "between the release and the call's end: {rest:?}"
        );
        assert_eq!(settled["child"], child, "{settled}");
        settled
    }

    /// Wait for the primary to ask for `child`'s release -- `pending` holds messages read
    /// already -- and answer it. Returns what came before the ask, and the call's end.
    fn released(&mut self, child: &str, pending: Vec<Value>) -> (Vec<Value>, Value) {
        let (before, ask) = self.until("agent.release", pending);
        let settled = self.release_answered(child, &ask);
        (before, settled)
    }
}

/// A declaration is read, not run: its wrapper is no coroutine function, keeps the signature, and
/// says in `help()` that a call returns a handle and the body never runs; a declaration that is
/// wrong is refused with `TypeError` naming it.
#[test]
fn a_declaration_is_read_and_a_wrong_one_is_refused() {
    let mut k = Interpreter::start();
    assert_eq!(
        k.output(
            1,
            &format!(
                "{ADD}\nprint(inspect.iscoroutinefunction(add), inspect.signature(add), \
                 add.__module__, add.__qualname__)"
            ),
        ),
        format!(
            "False (xs: list[int], scale: int = 1) -> {PRIMARY_MODULE}.Total {PRIMARY_MODULE} add\n"
        )
    );
    let help = k.output(2, "help(add)");
    assert!(
        help.contains("add(xs: list[int], scale: int = 1)")
            && help.contains("{scale} and {} stay braces")
            && help.contains("returns its handle at once")
            && help.contains("body is never run"),
        "{help}"
    );
    let refused = py(r#"
        cases = {}
        def case(name):
            def keep(make):
                try:
                    make()
                except TypeError as e:
                    cases[name] = str(e)
                else:
                    cases[name] = 'accepted'
            return keep
        @case('no docstring')
        def _():
            @outrig.agent
            async def f(x: int) -> int: ...
        @case('unannotated')
        def _():
            @outrig.agent
            async def f(x) -> int:
                "d"
        @case('star')
        def _():
            @outrig.agent
            async def f(**kw: int) -> int:
                "d"
        @case('no return')
        def _():
            @outrig.agent
            async def f(x: int):
                "d"
        @case('outside')
        def _():
            @outrig.agent
            async def f(x: int) -> set:
                "d"
        @case('unresolved')
        def _():
            @outrig.agent
            async def f(x: 'Nowhere') -> int:
                "d"
        @case('default')
        def _():
            @outrig.agent
            async def f(x: int = 'one') -> int:
                "d"
        @case('reserved')
        def _():
            @outrig.agent
            async def f(runtime: int) -> int:
                "d"
        @case('validator')
        def _():
            def check(result, other): return []
            @outrig.agent(validate=check)
            async def f(x: int) -> int:
                "d"
        @case('model')
        def _():
            @outrig.agent(model=3)
            async def f(x: int) -> int:
                "d"
        @case('not async')
        def _():
            @outrig.agent
            def f(x: int) -> int:
                "d"
        @case('class named like an input')
        def _():
            @outrig.agent
            async def f(Total: int) -> Total:
                "d"
        for name, said in cases.items():
            print(f'{name}: {said}')
        "#);
    let said = k.output(3, &refused);
    for (case, expect) in [
        ("no docstring", "has no docstring"),
        ("unannotated", "parameter 'x' has no type annotation"),
        ("star", "takes **kw"),
        ("no return", "has no return annotation"),
        ("outside", "the result cannot be set"),
        ("unresolved", "cannot be resolved: NameError"),
        ("default", "the default of parameter 'x'"),
        ("reserved", "parameter 'runtime' cannot name a variable"),
        (
            "validator",
            "validate cannot be called as validate(result, x=...)",
        ),
        ("model", "model names a configured model"),
        ("not async", "declares an `async def` function"),
        (
            "class named like an input",
            "would be bound in the child under 'Total'",
        ),
    ] {
        let line = said
            .lines()
            .find(|line| line.starts_with(&format!("{case}: ")))
            .unwrap_or_else(|| panic!("no line for {case:?} in {said}"));
        assert!(line.contains(expect), "{case}: {line}");
        assert!(line.contains(".f"), "{case} names the function: {line}");
    }
}

/// A call returns its handle before the child exists, with the request's id already; the spawn
/// carries the docstring as written, the submission the arguments with the default applied; the
/// start notice names the declaration and digests the submission that declared it; the body
/// never runs; and the call settles accepted once the child is released, which the call asks.
#[test]
fn a_call_launches_a_child_gives_it_the_inputs_and_releases_it() {
    let mut k = Interpreter::start();
    k.output(1, ADD);
    let (said, asked, call, request) = k.called(
        2,
        "h = add([1, 2, 3])\nprint(h.id, h.status, h.done())",
        "c1",
    );
    assert_eq!(
        said,
        format!("{} queued (child idle) False\n", call["request"])
    );
    assert_eq!(asked["name"], "add");
    assert_eq!(asked["kind"], "work");
    assert_eq!(asked["model"], Value::Null);
    assert_eq!(
        asked["prompt"],
        "ROLE adder: add up `xs`, then scale by `scale`; {scale} and {} stay braces.",
        "the docstring as written, with no argument in it"
    );
    assert_eq!(
        asked["manifest"],
        json!([]),
        "the arguments travel with the submission"
    );
    assert_eq!(call["module"], PRIMARY_MODULE);
    assert_eq!(call["qualname"], "add");
    assert_eq!(call["digest"], sha256_hex(ADD.as_bytes()));
    assert_eq!(
        request["manifest"],
        json!([
            {"name": "xs", "type": "list[int]", "preview": "[1, 2, 3]"},
            {"name": "scale", "type": "int", "preview": "1"},
        ])
    );
    assert_eq!(request["result"]["type"], "Total");
    assert_eq!(
        request["result"]["schema"],
        Value::Null,
        "the schema is in the instructions, not the opening"
    );
    assert_eq!(
        asked["call"]["signature"],
        "add(xs: list[int], scale: int) -> Total"
    );
    assert_eq!(asked["call"]["result"]["type"], "Total");
    assert!(
        asked["call"]["result"]["schema"]
            .as_str()
            .is_some_and(|schema| schema.contains("\"total\"")),
        "{asked}"
    );
    assert_eq!(request["attempts"], 3);
    assert_eq!(k.output(3, "print(h.status)"), "queued (child idle)\n");

    assert_eq!(k.assigned("c1", 50), call["request"]);
    assert_eq!(k.output(4, "print(h.status)"), "running (child idle)\n");
    assert_eq!(
        k.output_in("c1", 5, "print(xs, scale, Total.__name__)"),
        "[1, 2, 3] 1 Total\n"
    );
    let (completed, pending) = k.exec_collecting(
        "c1",
        6,
        "await runtime.complete(Total(total=sum(xs) * scale))",
    );
    assert_eq!(completed["status"], "ok", "{completed}");
    let (before, settled) = k.released("c1", pending);
    let kinds: Vec<&str> = before.iter().filter_map(|m| m["t"].as_str()).collect();
    assert_eq!(kinds, ["agent.answered", "agent.ended"], "{before:?}");
    assert_eq!(settled["outcome"], "accepted");
    assert_eq!(settled["request"], call["request"]);
    assert_eq!(
        k.output(
            7,
            "r = await h\nprint(r, type(r) is Total, h.status, h.done(), h.result() is r, await h is r)"
        ),
        "Total(total=6) True accepted (child released) True True True\n"
    );
}

/// A call nobody awaits runs all the same, and its child is released when it settles; one
/// whose argument is of the wrong type, or missing, is refused before anything is sent; and a
/// body of `pass`, `...` or a `raise` is declared and ignored alike.
#[test]
fn an_unawaited_call_runs_and_a_wrong_argument_sends_nothing() {
    let mut k = Interpreter::start();
    k.output(1, ADD);
    for (id, source) in [(2, "add('x')"), (3, "add()"), (4, "add([1], scale='two')")] {
        let (result, notices) = k.exec_collecting(PRIMARY, id, source);
        assert!(text(&result["error"]).contains("TypeError"), "{result}");
        assert!(notices.is_empty(), "nothing sent: {notices:?}");
    }
    let (result, _) = k.exec_collecting(PRIMARY, 5, "add('x')");
    assert!(
        text(&result["error"]).contains("xs: expected list[int], not str"),
        "{result}"
    );

    let bodies = py(r#"
        @outrig.agent
        async def dots(n: int) -> int:
            "ROLE dots"
            ...
        @outrig.agent
        async def passes(n: int) -> int:
            "ROLE passes"
            pass
        @outrig.agent
        async def raises(n: int) -> int:
            "ROLE raises"
            raise AssertionError("ran")
        "#);
    k.output(6, &bodies);
    let (_, _, call, _) = k.called(7, "dots(1)", "c1");
    assert_eq!(call["qualname"], "dots");
    let (_, _, call, _) = k.called(8, "passes(1)", "c2");
    assert_eq!(call["qualname"], "passes");
    let (_, _, call, _) = k.called(9, "raises(1)", "c3");
    assert_eq!(call["qualname"], "raises");

    let (_, _, call, _) = k.called(10, "add([4, 5])", "c4");
    assert_eq!(k.assigned("c4", 51), call["request"]);
    let (_, pending) = k.exec_collecting("c4", 11, "await runtime.complete({'total': 9})");
    let (_, settled) = k.released("c4", pending);
    assert_eq!(settled["outcome"], "accepted");
    assert_eq!(settled["request"], call["request"]);
    assert_eq!(
        k.output(
            12,
            "import __main__\nprint(len(__main__._launching), 'c4' in __main__._kernels)"
        ),
        "3 False\n",
        "the unawaited call is done with; the three whose children wait are not"
    );
}

/// `h.cancel()` before the child exists ends the call at once and releases the child the host
/// launches anyway; after the child has the submission, it cancels that, the child's completion
/// is refused, and the child is released all the same.
#[test]
fn cancelling_a_call_releases_its_child() {
    let mut k = Interpreter::start();
    k.output(1, ADD);
    let (result, notices) = k.exec_collecting(
        PRIMARY,
        2,
        "first = add([1])\nprint(first.cancel(), first.status)\ntry:\n    await first\n\
         except outrig.RequestCancelled as e:\n    print('cancelled:', e)",
    );
    let said = text(&result["output"]);
    assert!(
        said.starts_with("True failed: cancelled (child released)\ncancelled: call ")
            && said.ends_with(" of outrig_session_primary.add was cancelled\n"),
        "{said}"
    );
    assert!(
        notices.is_empty(),
        "cancelled before its task ran: {notices:?}"
    );
    let (_, asked) = k.calling(3, "early = add([1])");
    let (said, notices) = k.noted(PRIMARY, 9, "print(early.cancel(), early.status)");
    assert_eq!(said, "True failed: cancelled (child released)\n");
    assert!(
        notices.is_empty(),
        "the spawn is still pending: {notices:?}"
    );
    let call = k.launched(&asked, "c1");
    let (before, settled) = k.released("c1", Vec::new());
    assert!(before.is_empty(), "no submission was made: {before:?}");
    assert_eq!(settled["outcome"], "cancelled");
    assert_eq!(settled["request"], call["request"]);
    let (raised, _) = k.exec_collecting(PRIMARY, 8, "await early");
    assert!(
        text(&raised["error"]).contains("RequestCancelled"),
        "{raised}"
    );

    let (_, _, call, _) = k.called(4, "late = add([2])", "c2");
    k.assigned("c2", 52);
    let (said, pending) = k.noted(PRIMARY, 5, "print(late.cancel(), late.status, late.done())");
    assert_eq!(said, "True failed: cancelled (child idle) True\n");
    let (before, ask) = k.until("agent.release", pending);
    let ended = before
        .iter()
        .find(|m| m["t"] == "agent.ended")
        .unwrap_or_else(|| panic!("no agent.ended among {before:?}"));
    assert_eq!(
        (&ended["outcome"], &ended["received"]),
        (&json!("cancelled"), &json!(true))
    );
    let (refused, _) = k.exec_collecting("c2", 6, "await runtime.complete(Total(total=2))");
    assert!(
        text(&refused["error"]).contains("RequestCancelled"),
        "{refused}"
    );
    let settled = k.release_answered("c2", &ask);
    assert_eq!(settled["outcome"], "cancelled");
    assert_eq!(settled["request"], call["request"]);
    let (raised, _) = k.exec_collecting(PRIMARY, 7, "await late");
    assert!(
        text(&raised["error"]).contains("RequestCancelled"),
        "{raised}"
    );
}

/// `validate=` runs in the caller on each answer with the declared shape, once per answer, with
/// the call's arguments by name; its problems reach the child as decoding problems do and count
/// an attempt; one that raises ends the call with that exception and counts none.
#[test]
fn a_validator_checks_each_answer_and_one_that_raises_ends_the_call() {
    let mut k = Interpreter::start();
    let declared = py(r#"
        checks = []
        def policy(result, xs, scale):
            checks.append(result.total)
            return [] if result.total == sum(xs) * scale else [f"total {result.total} is not the sum"]
        @outrig.agent(validate=policy)
        async def checked(xs: list[int], scale: int = 1) -> Total:
            "ROLE checked"
        def broken(result, xs):
            raise ValueError("policy bug")
        @outrig.agent(validate=broken)
        async def unchecked(xs: list[int]) -> Total:
            "ROLE broken"
        "#);
    k.output(1, &format!("{ADD}\n{declared}"));
    let (_, _, call, _) = k.called(2, "h = checked([1, 2], scale=2)", "c1");
    k.assigned("c1", 50);
    let (wrong, notices) = k.exec_collecting("c1", 3, "await runtime.complete(Total(total=5))");
    let error = text(&wrong["error"]);
    assert!(
        error.contains("DecodeError")
            && error.contains("attempt 1 of 3")
            && error.contains("$: total 5 is not the sum"),
        "{wrong}"
    );
    let answered = notices
        .iter()
        .find(|m| m["t"] == "agent.answered")
        .unwrap_or_else(|| panic!("no agent.answered among {notices:?}"));
    assert_eq!(answered["attempt"], 1);
    assert_eq!(answered["problems"], json!(["$: total 5 is not the sum"]));
    assert_eq!(k.output(4, "print(checks, h.done())"), "[5] False\n");
    let (_, pending) = k.exec_collecting("c1", 5, "await runtime.complete(Total(total=6))");
    let (before, settled) = k.released("c1", pending);
    let answered = before
        .iter()
        .find(|m| m["t"] == "agent.answered")
        .unwrap_or_else(|| panic!("no agent.answered among {before:?}"));
    assert_eq!(answered["attempt"], 2);
    assert_eq!(settled["outcome"], "accepted");
    assert_eq!(settled["request"], call["request"]);
    assert_eq!(
        k.output(6, "print(await h, checks)"),
        "Total(total=6) [5, 6]\n"
    );

    let (_, _, call, _) = k.called(7, "g = unchecked([3])", "c2");
    k.assigned("c2", 51);
    let (raised, notices) = k.exec_collecting("c2", 8, "await runtime.complete(Total(total=3))");
    let error = text(&raised["error"]);
    assert!(
        error.contains("RuntimeError")
            && error.contains("the validator raised ValueError: policy bug"),
        "{raised}"
    );
    assert!(
        notices.iter().all(|m| m["t"] != "agent.answered"),
        "no answer was counted: {notices:?}"
    );
    let (before, settled) = k.released("c2", notices);
    let ended = before
        .iter()
        .find(|m| m["t"] == "agent.ended")
        .unwrap_or_else(|| panic!("no agent.ended among {before:?}"));
    assert_eq!(ended["outcome"], "failed");
    assert!(
        text(&ended["message"]).contains("the validator raised ValueError: policy bug"),
        "{ended}"
    );
    assert_eq!(settled["outcome"], "failed");
    assert_eq!(settled["request"], call["request"]);
    let (raised, _) = k.exec_collecting(PRIMARY, 9, "await g");
    assert!(
        text(&raised["error"]).contains("ValueError: policy bug"),
        "{raised}"
    );
    assert_eq!(
        k.output(10, "print(g.status)"),
        "failed: failed (child released)\n"
    );
}

/// A spawn the host refuses settles the call with the refusal and no child: a limit as
/// `AgentLimitReached`, an unknown model as `ValueError` naming the configured ones; and the
/// close ends a call still launching with the closing error.
#[test]
fn a_refused_launch_settles_the_call_and_the_close_ends_one_launching() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &format!(
            "{ADD}\n@outrig.agent(model='nope')\nasync def fast(n: int) -> int:\n    'ROLE fast'\n"
        ),
    );
    let (_, asked) = k.calling(2, "h = add([1])");
    k.send(json!({"t": "spawned", "agent": PRIMARY, "id": asked["id"],
                  "error": {"kind": "limit", "message": "children-max (64) reached"}}));
    let (raised, notices) = k.exec_collecting(PRIMARY, 3, "await h");
    assert!(
        text(&raised["error"]).contains("AgentLimitReached: children-max (64)"),
        "{raised}"
    );
    assert!(notices.is_empty(), "no call began: {notices:?}");
    assert_eq!(
        k.output(4, "print(h.status)"),
        "failed: limit (child released)\n"
    );

    let (_, asked) = k.calling(5, "m = fast(1)");
    assert_eq!(asked["model"], "nope");
    k.send(json!({"t": "spawned", "agent": PRIMARY, "id": asked["id"],
                  "error": {"kind": "model", "message": "unknown model 'nope'; configured: sonnet, fast"}}));
    let (raised, _) = k.exec_collecting(PRIMARY, 6, "await m");
    assert!(
        text(&raised["error"])
            .contains("ValueError: unknown model 'nope'; configured: sonnet, fast"),
        "{raised}"
    );

    let (_, asked) = k.calling(7, "c = add([2])");
    k.send(json!({"t": "close", "reason": "the owner closed it"}));
    let (raised, _) = k.exec_collecting(PRIMARY, 8, "await c");
    assert!(
        text(&raised["error"]).contains("SessionClosing")
            && text(&raised["error"]).contains("owner"),
        "{raised}"
    );
    k.send(json!({"t": "spawned", "agent": PRIMARY, "id": asked["id"],
                  "error": {"kind": "closed", "message": "the session is closing"}}));
    assert_eq!(
        k.output(9, "print(c.status)"),
        "failed: closed (child released)\n"
    );
}

/// A call copies its arguments as it is made: one the caller changes afterward reaches the
/// child, and the validator, as it was at the call.
#[test]
fn an_argument_changed_after_the_call_goes_as_it_was() {
    let mut k = Interpreter::start();
    let declared = py(r#"
        seen = []
        def policy(result, xs, scale):
            seen.append(list(xs))
            return []
        @outrig.agent(validate=policy)
        async def checked(xs: list[int], scale: int = 1) -> Total:
            "ROLE checked"
        "#);
    k.output(1, &format!("{ADD}\n{declared}"));
    let (_, _, call, request) = k.called(2, "xs = [1]\nh = checked(xs)\nxs.append('oops')", "c1");
    assert_eq!(request["manifest"][0]["preview"], "[1]");
    assert_eq!(k.assigned("c1", 50), call["request"]);
    assert_eq!(k.output_in("c1", 3, "print(xs)"), "[1]\n");
    let (_, pending) = k.exec_collecting("c1", 4, "await runtime.complete(Total(total=1))");
    let (_, settled) = k.released("c1", pending);
    assert_eq!(settled["outcome"], "accepted");
    assert_eq!(
        k.output(5, "print(await h, seen, xs)"),
        "Total(total=1) [[1]] [1, 'oops']\n"
    );
}

/// A submission is queued on its child and told to the host in one step against the assign that
/// gives the child its next: an assign that lands as one is made takes it only once the host has
/// heard of it, so what the child says of it names a request the host knows.
#[test]
fn a_submission_is_told_of_before_the_child_can_take_it() {
    let mut k = Interpreter::start();
    k.spawn_as(1, "child = await runtime.spawn('w', prompt='p')", "c1");
    let (said, notices) = k.noted(
        PRIMARY,
        2,
        &py(r#"
            import threading, time, __main__ as m
            real = m._notify
            taker = threading.Thread(target=m._assign, args=(m._kernels['c1'], 77, {}))
            def notify(message):
                if message['t'] == 'agent.request':
                    taker.start()  # an assign arriving as the submission is made
                    time.sleep(0.2)
                real(message)
            m._notify = notify
            try:
                h = child.submit({'x': 2}, result=int)
                taker.join(5)
            finally:
                m._notify = real
            print(taker.is_alive(), h.status)
            "#),
    );
    assert_eq!(said, "False running (child idle)\n");
    let kinds: Vec<&str> = notices.iter().filter_map(|m| m["t"].as_str()).collect();
    assert_eq!(
        kinds,
        ["agent.request", "agent.received", "agent.assigned"],
        "{notices:?}"
    );
    assert_eq!(notices[2]["id"], 77);
    assert_eq!(notices[1]["request"], notices[0]["request"]);
}

/// A validator ends the call with whatever it raised, a `BaseException` and one whose message
/// cannot be read included; and the problems one returns reach the child bounded as the
/// decoder's are: `PROBLEMS_MAX` of them, each cut, and the rest counted.
#[test]
fn a_validator_that_raises_anything_ends_the_call_and_its_problems_are_bounded() {
    let mut k = Interpreter::start();
    let declared = py(r#"
        class Loud(Exception):
            def __str__(self):
                raise ValueError("unspeakable")
        def loud(result, xs):
            raise Loud()
        @outrig.agent(validate=loud)
        async def shouted(xs: list[int]) -> Total:
            "ROLE loud"
        class Halt(BaseException):
            pass
        def halting(result, xs):
            raise Halt("stop")
        @outrig.agent(validate=halting)
        async def halted(xs: list[int]) -> Total:
            "ROLE halt"
        def many(result, xs):
            return [f"problem {i} " + "x" * (2000 if i == 0 else 10) for i in range(25)]
        @outrig.agent(validate=many)
        async def flooded(xs: list[int]) -> Total:
            "ROLE many"
        "#);
    k.output(1, &format!("{ADD}\n{declared}"));
    for (id, source, child, raised) in [
        (
            2,
            "h = shouted([1])",
            "c1",
            "Loud: <a message that could not be read>",
        ),
        (5, "h = halted([1])", "c2", "Halt: stop"),
    ] {
        let (_, _, call, _) = k.called(id, source, child);
        k.assigned(child, id + 50);
        let (refused, notices) =
            k.exec_collecting(child, id + 1, "await runtime.complete(Total(total=1))");
        let error = text(&refused["error"]);
        assert!(
            error.contains("RuntimeError")
                && error.contains(&format!("the validator raised {raised}")),
            "{refused}"
        );
        assert!(
            notices.iter().all(|m| m["t"] != "agent.answered"),
            "no answer was counted: {notices:?}"
        );
        let (_, settled) = k.released(child, notices);
        assert_eq!(settled["outcome"], "failed");
        assert_eq!(settled["request"], call["request"]);
        assert_eq!(
            k.output(
                id + 2,
                "try:\n    await h\nexcept BaseException as e:\n    print(type(e).__name__, h.status)",
            ),
            format!(
                "{} failed: failed (child released)\n",
                raised.split(':').next().expect("a type")
            )
        );
    }

    k.called(8, "h = flooded([1])", "c3");
    k.assigned("c3", 58);
    let (wrong, notices) = k.exec_collecting("c3", 9, "await runtime.complete(Total(total=1))");
    let error = text(&wrong["error"]);
    assert!(
        error.contains("DecodeError") && error.contains("$: ... and 5 more"),
        "{wrong}"
    );
    let answered = notice(&notices, "agent.answered");
    let problems = answered["problems"].as_array().expect("problems");
    assert_eq!(problems.len(), 21);
    let first = text(&problems[0]);
    assert!(
        first.starts_with("$: problem 0 xxx") && first.ends_with("... [986 more characters]"),
        "{first}"
    );
    assert_eq!(problems[20], "$: ... and 5 more");
    assert!(serde_json::to_string(answered).expect("json").len() < 32 * 1024);
}

/// A function declared in a submission is digested from that submission wherever the
/// declaration runs: one a factory makes in a later execution carries the factory's source, and
/// one the agent's own `exec` compiled has none to digest.
#[test]
fn a_declaration_is_digested_from_the_source_that_declared_it() {
    let mut k = Interpreter::start();
    let factory = py(r#"
        import outrig
        def make():
            @outrig.agent
            async def made(n: int) -> int:
                "ROLE made"
            return made
        "#);
    k.output(1, &factory);
    k.output(2, "g = make()");
    assert_eq!(
        k.output(
            3,
            &format!(
                "print(g.__outrig_agent__.digest == {:?})",
                sha256_hex(factory.as_bytes())
            )
        ),
        "True\n"
    );
    assert_eq!(
        k.output(
            4,
            "exec(\"@outrig.agent\\nasync def e(n: int) -> int:\\n    'ROLE e'\\n\", globals())\n\
             print(e.__outrig_agent__.digest)",
        ),
        "None\n"
    );
}

// `outrig.Agent`, the interpreter's half: a class is checked as it is made, with no host at all,
// and an instance holds what is asked of it until its child exists, with the test standing where
// the host stands.

/// What every agent class case begins with.
const AGENT_CLASS_HEADER: &str = "import outrig\nfrom dataclasses import dataclass\n";

/// A request method's base, which a case restates or replaces.
const MARKED_BASE: &str = "class B(outrig.Agent):\n    'doc'\n    @outrig.agent\n    \
                           async def f(self, x: int) -> int:\n        'd'\n";

/// Each rule an agent class is checked by: the class, and what the `TypeError` its creation
/// raises says, the member it names among it.
const AGENT_CLASS_CASES: &[(&str, &str)] = &[
    (
        "class A(outrig.Agent):\n    @outrig.agent\n    async def f(self, x: int) -> int:\n        \
         'd'\n",
        "A has no docstring",
    ),
    (
        "class A(outrig.Agent):\n    'doc'\n    @outrig.agent\n    async def f(self, x: int) -> int: \
         ...\n",
        "A.f has no docstring",
    ),
    (
        "class A(outrig.Agent):\n    'doc'\n    @outrig.agent(model='fast')\n    \
         async def f(self, x: int) -> int:\n        'd'\n",
        "A.f: a request method takes no model=; an instance's child runs on one model, which the \
         constructor's model= names: A(model=...)",
    ),
    (
        "class A(outrig.Agent):\n    'doc'\n    @outrig.agent(validate=lambda result: [])\n    \
         async def f(self, x: int) -> int:\n        'd'\n",
        "A.f: a request method takes no validate=",
    ),
    (
        "class A(outrig.Agent):\n    'doc'\n    @outrig.agent\n    async def f(self, x) -> int:\n        \
         'd'\n",
        "A.f: parameter 'x' has no type annotation",
    ),
    (
        "class A(outrig.Agent):\n    'doc'\n    @outrig.agent\n    async def f(self, x: set) -> int:\n        \
         'd'\n",
        "A.f: parameter 'x' cannot be set",
    ),
    (
        "class A(outrig.Agent):\n    'doc'\n    @outrig.agent\n    async def f(self, x: int):\n        \
         'd'\n",
        "A.f has no return annotation",
    ),
    (
        "class A(outrig.Agent):\n    'doc'\n    @outrig.agent\n    \
         async def f(self, *xs: int) -> int:\n        'd'\n",
        "A.f takes *xs",
    ),
    (
        "class A(outrig.Agent):\n    'doc'\n    @outrig.agent\n    \
         async def f(self, **kw: int) -> int:\n        'd'\n",
        "A.f takes **kw",
    ),
    (
        "class A(outrig.Agent):\n    'doc'\n    @outrig.agent\n    async def user(self) -> int:\n        \
         'd'\n",
        "A.user: a request channel cannot be named 'user', which is the user channel's",
    ),
    (
        "class A(outrig.Agent):\n    'doc'\n    @outrig.agent\n    async def release(self) -> int:\n        \
         'd'\n",
        "A.release: a request channel cannot be named 'release', which is a member of \
         outrig.Agent",
    ),
    (
        "{base}class A(B):\n    'doc'\n    @outrig.agent\n    async def f(self, x: str) -> int:\n        \
         'd'\n",
        "A.f restates a base class's request channel with another signature",
    ),
    (
        "{base}class A(B):\n    'doc'\n    def f(self):\n        pass\n",
        "A.f replaces request channel 'f' with an ordinary member",
    ),
    (
        "class B(outrig.Agent):\n    'doc'\n    def f(self):\n        pass\n\
         class A(B):\n    'doc'\n    @outrig.agent\n    async def f(self, x: int) -> int:\n        \
         'd'\n",
        "A.f would make a base class's ordinary member a request channel",
    ),
    (
        "@dataclass\nclass Thing:\n    n: int\n\
         def other():\n    @dataclass\n    class Thing:\n        m: int\n    return Thing\n\
         class A(outrig.Agent):\n    'doc'\n    @outrig.agent\n    async def f(self) -> Thing:\n        \
         'd'\n    @outrig.agent\n    async def g(self) -> other():\n        'd'\n",
        "A.g use two classes named 'Thing', Thing and other.<locals>.Thing",
    ),
    (
        "class A:\n    'doc'\n    @outrig.agent\n    async def f(self, x: int) -> int:\n        'd'\n",
        "A.f: @outrig.agent on a method marks a request channel of an outrig.Agent subclass, \
         and A is not one",
    ),
    (
        "class A(outrig.Agent):\n    'doc'\n    AFMessage = 1\n    @outrig.agent\n    \
         async def f(self, x: int, y: int) -> int:\n        'd'\n",
        "A.f: its request is the dataclass AFMessage, a name A already gives a member of its own",
    ),
    (
        "class A(outrig.Agent):\n    'doc'\n    @outrig.agent\n    async def g(self, x: int) -> int:\n        \
         'd'\n    @staticmethod\n    @outrig.agent\n    async def f(self, x: int) -> int:\n        \
         'd'\n",
        "A.f: a request channel is a method of the instance, which @staticmethod would make it \
         not; remove @staticmethod",
    ),
    (
        "class A(outrig.Agent):\n    'doc'\n    @classmethod\n    @outrig.agent\n    \
         async def f(self, x: int) -> int:\n        'd'\n    @outrig.agent\n    \
         async def g(self, x: int) -> int:\n        'd'\n",
        "A.f: a request channel is a method of the instance, which @classmethod would make it \
         not; remove @classmethod",
    ),
];

/// An agent class is checked as it is made, by its marks and signatures alone: each rule's
/// violation raises `TypeError` naming the class and the member, alike for a class declared in a
/// submission and in a module; and what is not marked, whatever its body, is left alone.
#[test]
fn an_agent_class_is_checked_as_it_is_made() {
    let mut k = Interpreter::start();
    let source = |case: &str| {
        format!(
            "{AGENT_CLASS_HEADER}{}",
            case.replace("{base}", MARKED_BASE)
        )
    };
    for (n, (case, said)) in AGENT_CLASS_CASES.iter().enumerate() {
        let result = k.exec(n as u64 + 1, &source(case));
        let error = text(&result["error"]);
        assert!(
            error.contains(&format!("TypeError: {PRIMARY_MODULE}.")) && error.contains(said),
            "case {n}, in a submission: {error}"
        );
    }
    let dir = tempfile::tempdir().expect("tempdir");
    for (n, (case, _)) in AGENT_CLASS_CASES.iter().enumerate() {
        std::fs::write(dir.path().join(format!("case_{n}.py")), source(case)).expect("write");
    }
    let imported = k.output(
        100,
        &py(&format!(
            r#"
            import importlib, sys
            sys.path.insert(0, {dir:?})
            for n in range({count}):
                try:
                    importlib.import_module(f'case_{{n}}')
                    print(n, 'accepted')
                except TypeError as e:
                    print(n, e)
            "#,
            dir = dir.path().to_str().expect("a UTF-8 path"),
            count = AGENT_CLASS_CASES.len(),
        )),
    );
    for (n, (_, said)) in AGENT_CLASS_CASES.iter().enumerate() {
        let line = imported
            .lines()
            .find(|line| line.starts_with(&format!("{n} ")))
            .unwrap_or_else(|| panic!("no line for case {n} in {imported}"));
        assert!(
            line.contains(&format!("case_{n}.")) && line.contains(said),
            "case {n}, in a module: {line}"
        );
    }
    let left_alone = py(r#"
        import outrig
        class Plain(outrig.Agent):
            "doc"
            _x: int
            limit = 3
            def bar(self) -> int:
                return self._x
            async def plain(self):
                "unmarked, so an ordinary coroutine method"
                raise AssertionError("never run here")
            @property
            def size(self):
                return 1
            @outrig.agent
            async def f(self, x: int) -> int:
                "marked, and never run"
                raise AssertionError("never run")
            @outrig.agent
            async def g(self, x: int, tags: list[str] = []) -> int:
                "a default a message could share, made afresh for each"
        first, second = Plain.PlainGMessage(1), Plain.PlainGMessage(2)
        print(sorted(Plain._outrig_channels), Plain.limit, first.tags == [],
              first.tags is not second.tags)
        class Skipped(Plain):
            "doc"
            def __init__(self):
                pass
        try:
            Skipped()
        except TypeError as e:
            print('skipped:', 'did not call super().__init__(**inputs, model=...)' in str(e))
        "#);
    assert_eq!(
        k.output(200, &left_alone),
        "['f', 'g'] 3 True True\nskipped: True\n"
    );
}

/// A private class's generated request type must still be safe to bind in its child.
#[test]
fn a_private_agent_class_uses_a_child_safe_generated_request_name() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
        import outrig
        class __Worker(outrig.Agent):
            "Add numbers."
            @outrig.agent
            async def query(self, x: int, y: int) -> int:
                "Add x and y."
    "#),
    );
    let (_, notices) = k.noted(PRIMARY, 2, "worker = __Worker()\nh = worker.query(1, 2)");
    let (_, asked) = k.until("agent.spawn", notices);
    assert_eq!(
        asked["channels"][0]["request_type"],
        "Agent__WorkerQueryMessage"
    );
    k.instance_launched(&asked, "c1");
    k.until("agent.request", Vec::new());
    k.noted(
        "c1",
        3,
        &py(r#"
        d = await runtime.channels['query'].receive()
        assert type(d.body) is Agent__WorkerQueryMessage
        await d.reply(d.body.x + d.body.y)
    "#),
    );
    assert_eq!(k.output(4, "await h"), "3\n");
}

/// Making a generated name safe must not overwrite a member or another bound class.
#[test]
fn a_private_agent_class_checks_generated_request_name_collisions() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
        import outrig
        from dataclasses import dataclass
        @dataclass
        class Agent__WorkerQueryMessage:
            value: int
    "#),
    );
    for (i, (member, reply, expected)) in [
        (
            "Agent__WorkerQueryMessage = 1",
            "int",
            "already gives a member",
        ),
        ("", "Agent__WorkerQueryMessage", "use two classes named"),
    ]
    .iter()
    .enumerate()
    {
        let source = format!(
            "class __Worker(outrig.Agent):\n    'Add numbers.'\n    {member}\n    \
             @outrig.agent\n    async def query(self, x: int, y: int) -> {reply}:\n        'Add.'"
        );
        let (result, notices) = k.exec_collecting(PRIMARY, i as u64 + 2, &source);
        let error = text(&result["error"]);
        assert!(
            error.contains("TypeError:")
                && error.contains(expected)
                && error.contains("Agent__WorkerQueryMessage"),
            "{error}"
        );
        assert!(notices.is_empty(), "nothing sent: {notices:?}");
    }
}

/// Unlike a decorated function, a method's class binding names are checked at construction.
#[test]
fn an_agent_method_refuses_unsafe_user_types_when_constructed() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
        import dataclasses, outrig
        Alias = dataclasses.make_dataclass('runtime', [('value', int)])
        class Worker(outrig.Agent):
            "Return a result."
            @outrig.agent
            async def query(self, x: int, y: int) -> Alias:
                "Return x and y."
    "#),
    );
    let (result, notices) = k.exec_collecting(PRIMARY, 2, "Worker()");
    assert!(
        text(&result["error"])
            .contains("TypeError: class runtime: 'runtime' cannot name a variable in the child"),
        "{result}"
    );
    assert!(notices.is_empty(), "nothing sent: {notices:?}");
}

/// An agent class is digested from the source that declared it: its module's file, a subclass's
/// whose body is a docstring alone too; a submission's, through a function its body defined --
/// none when it defined none, whatever it binds from an earlier submission -- and never a base
/// class's.
#[test]
fn an_agent_class_is_digested_from_the_source_that_declared_it() {
    let mut k = Interpreter::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let module = format!("{AGENT_CLASS_HEADER}{MARKED_BASE}class A(B):\n    'doc'\n");
    std::fs::write(dir.path().join("digested.py"), &module).expect("write");
    k.output(1, "def helper(self):\n    pass\n");
    let declared = py(&format!(
        r#"
        import sys
        sys.path.insert(0, {dir:?})
        import digested
        class Own(digested.B):
            "doc"
            def g(self):
                pass
        class Bound(digested.B):
            "doc"
            h = helper
        class Bare(digested.B):
            "doc"
        for cls in (digested.B, digested.A, Own, Bound, Bare):
            print(cls._outrig_digest)
        "#,
        dir = dir.path().to_str().expect("a UTF-8 path"),
    ));
    let (file, submission) = (
        sha256_hex(module.as_bytes()),
        sha256_hex(declared.as_bytes()),
    );
    assert_eq!(
        k.output(2, &declared),
        format!("{file}\n{file}\n{submission}\nNone\nNone\n")
    );
}

/// The agent class the instance tests below construct.
const FOO_AGENT: &str = r#"
import outrig
from dataclasses import dataclass
@dataclass
class Thing:
    n: int
class FooAgent(outrig.Agent):
    """ROLE foo. {message} and {} stay braces."""
    @outrig.agent
    async def fizz(self, message: str) -> Thing:
        """Count it."""
        ...
    @outrig.agent
    async def buzz(self, foo: int, bar: str = 'x') -> Thing:
        """Take foo."""
        ...
"#;

/// An instance's constructor checks its inputs and returns before the host is asked anything;
/// what is asked of it before its child exists is held, up to the session's `requests-max`, and
/// sent in order once the spawn is answered. The spawn names the class, its docstring as written,
/// each channel's docstring and the generated message type; `ready()` waits for the host's word;
/// and a release ends the child, naming the requests it ended. An empty receive raises in the
/// first round, queued requests are still taken, and after the host's word an empty receive waits.
#[test]
fn an_instance_holds_what_is_asked_of_it_until_its_child_exists() {
    let mut k = Interpreter::start();
    k.send(json!({"t": "limits", "requests_max": 2}));
    let class = py(FOO_AGENT);
    k.output(1, &class);
    let (refused, notices) = k.exec_collecting(PRIMARY, 2, "FooAgent(x=open)");
    assert!(
        text(&refused["error"]).contains("TypeError: x is a builtin_function_or_method"),
        "{refused}"
    );
    assert!(notices.is_empty(), "nothing asked: {notices:?}");

    let (said, notices) = k.noted(
        PRIMARY,
        3,
        &py(r#"
            foo = FooAgent(seed=5)
            h1 = foo.fizz('a')
            h2 = foo.buzz(1)
            try:
                foo.fizz('c')
            except outrig.AgentLimitReached as e:
                print('held limit', 'requests-max' in str(e))
            print(h1.id < h2.id, h1.status, h2.done())
            "#),
    );
    assert_eq!(said, "held limit True\nTrue waiting (child idle) False\n");
    let (before, asked) = k.until("agent.spawn", notices);
    assert!(before.is_empty(), "nothing before the spawn: {before:?}");
    assert!(
        asked["name"]
            .as_str()
            .is_some_and(|name| name.starts_with("FooAgent-")),
        "{asked}"
    );
    assert_eq!(asked["prompt"], "ROLE foo. {message} and {} stay braces.");
    assert_eq!(asked["kind"], "request");
    assert_eq!(
        asked["contributions"],
        json!([]),
        "a class with no hook sends none"
    );
    assert_eq!(
        asked["manifest"],
        json!([{"name": "seed", "type": "int", "preview": "5"}])
    );
    assert_eq!(asked["channels"][0]["doc"], "Count it.");
    assert_eq!(asked["channels"][1]["request_type"], "FooAgentBuzzMessage");
    let instance = asked["instance"].clone();
    assert_eq!(instance["module"], PRIMARY_MODULE);
    assert_eq!(instance["qualname"], "FooAgent");
    assert_eq!(instance["digest"], sha256_hex(class.as_bytes()));

    k.opened(json!({
        "t": "open", "agent": "c1", "main": false,
        "child": {"kind": "request", "spawn": asked["id"], "requests_max": 2},
    }));
    let (empty, _) = k.exec_collecting("c1", 30, "await runtime.channels['fizz'].receive()");
    let error = text(&empty["error"]);
    assert!(
        error.contains("RuntimeError:") && error.contains("first round"),
        "{empty}"
    );
    assert!(
        error.contains("replying without calling `submit_python`"),
        "{empty}"
    );
    k.send(json!({
        "t": "spawned", "agent": PRIMARY, "id": asked["id"], "child": "c1", "requests_max": 2,
    }));
    let sent: Vec<Value> = (0..2).map(|_| k.recv()).collect();
    assert!(
        sent.iter()
            .all(|n| n["t"] == "agent.request" && n["child"] == "c1"),
        "{sent:?}"
    );
    assert_eq!(
        (&sent[0]["channel"], &sent[1]["channel"]),
        (&json!("fizz"), &json!("buzz")),
        "in the order they were made"
    );

    let (said, _) = k.noted(
        "c1",
        4,
        &py(r#"
            d1 = await runtime.channels['fizz'].receive()
            d2 = await runtime.channels['buzz'].receive()
            print(d1.body, type(d2.body).__name__, d2.body.foo, d2.body.bar, seed)
            try:
                d2.body.foo = 2
            except Exception as e:
                print(type(e).__name__)
            "#),
    );
    assert_eq!(said, "a FooAgentBuzzMessage 1 x 5\nFrozenInstanceError\n");

    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 5,
                  "src": "await foo.ready()\nprint('ready')"}));
    k.send(json!({"t": "oriented", "agent": "c1", "id": instance["id"], "self": true}));
    k.send(json!({"t": "oriented", "agent": PRIMARY, "id": instance["id"], "error": null}));
    let ready = k.recv();
    assert_eq!(
        (&ready["id"], &ready["output"]),
        (&json!(5), &json!("ready\n")),
        "{ready}"
    );

    let (said, _) = k.noted(
        "c1",
        31,
        &py(r#"
        waiting = asyncio.create_task(runtime.channels['fizz'].receive())
        await asyncio.sleep(0)
        print(waiting.done())
        waiting.cancel()
        try:
            await waiting
        except asyncio.CancelledError:
            print("cancelled")
        "#),
    );
    assert_eq!(
        said, "False\ncancelled\n",
        "an empty receive waits after orientation"
    );

    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 6,
                  "src": "await foo.release()\nprint('released')"}));
    let (_, ask) = k.until("agent.release", Vec::new());
    assert_eq!(ask["children"], json!(["c1"]));
    k.send(json!({"t": "end", "agent": "c1", "id": 900}));
    let (ended, _) = k.until("ended", Vec::new());
    assert_eq!(
        ended.iter().filter(|n| n["t"] == "agent.ended").count(),
        2,
        "both requests end with the child: {ended:?}"
    );
    k.send(json!({"t": "released", "agent": PRIMARY, "id": ask["id"], "error": null}));
    let (_, released) = k.until("agent.instance.released", Vec::new());
    assert_eq!(
        (&released["how"], &released["child"]),
        (&json!("explicit"), &json!("c1"))
    );
    let (_, result) = k.until("result", Vec::new());
    assert_eq!(result["output"], "released\n", "{result}");
    let (late, notices) = k.exec_collecting(PRIMARY, 7, "foo.fizz('late')");
    assert!(text(&late["error"]).contains("AgentReleased"), "{late}");
    assert!(notices.is_empty(), "nothing sent: {notices:?}");
}

/// An instance's `__outrig_instructions__` runs once, in its constructor call, after `__init__` and
/// the checks attachment makes and before the host is asked anything: it reads `self` and the
/// mapping as classified, and a request method called in it raises, the instance not yet being
/// attached. Its sections go on the spawn line as `{title, text}`, in order, braces and non-ASCII
/// text intact. Every bound is accepted at its limit and refused one past it, naming the section;
/// so are a return that is not an iterable of `Section`, a field that is not a `str` and a hook
/// that raises, and each asks the host nothing. What `for` reads as an iterable is one, a class
/// with only `__getitem__` included.
#[test]
fn an_instances_sections_are_checked_in_its_constructor_and_sent_on_its_spawn() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
            import outrig
            class Probe:
                pass
            class Indexed:
                def __getitem__(self, i):
                    return [outrig.Section('A', 'a'), outrig.Section('B', 'b')][i]
            class Briefed(outrig.Agent):
                """ROLE briefed."""
                def __init__(self, what):
                    super().__init__(facilities={'probe': Probe()})
                    self.what, self.calls = what, 0
                def __outrig_instructions__(self):
                    self.calls += 1
                    what = self.what
                    if what == 'ok':
                        try:
                            self.ask('early')
                        except TypeError as e:
                            early = 'not attached yet' in str(e)
                        return [outrig.Section('Task', 'Review {x} and {} caf\u00e9'),
                                outrig.Section('Facilities', ', '.join(self.facilities)),
                                outrig.Section('Early', str(early))]
                    if what == 'edge':
                        return [outrig.Section('t' * 64, 'a' * 16384),
                                outrig.Section('b', 'b' * 16319)]
                    if what == 'over':
                        return [outrig.Section('t' * 64, 'a' * 16384),
                                outrig.Section('b', 'b' * 16320)]
                    if what == 'wide':
                        return [outrig.Section('Wide', '\u00e9' * 8193)]
                    if what == 'indexed':
                        return Indexed()
                    if what == 'str':
                        return 'abc'
                    if what == 'none':
                        return None
                    if what == 'tuple':
                        return [('Task', 'x')]
                    if what == 'field':
                        return [outrig.Section('Task', 3)]
                    if what == 'title':
                        return [outrig.Section('t' * 65, 'x')]
                    if what == 'empty':
                        return [outrig.Section('', 'x')]
                    raise RuntimeError('the hook raised')
                @outrig.agent
                async def ask(self, question: str) -> str:
                    """Ask it."""
            "#),
    );
    let (said, notices) = k.noted(
        PRIMARY,
        2,
        &py(r#"
            for what, said in [
                    ('over', "section 2, 'b', brings the sections to 32769 bytes"),
                    ('wide', "section 1, 'Wide', has 16386 bytes of text"), ('str', 'not str'),
                    ('none', 'not NoneType'), ('tuple', 'item 1 is tuple'),
                    ('field', 'title and text are each a str'),
                    ('title', 'has a title of 65 characters'),
                    ('empty', 'has a title of 0 characters'), ('raises', 'the hook raised')]:
                try:
                    Briefed(what)
                except (TypeError, ValueError, RuntimeError) as e:
                    print(what, type(e).__name__, said in str(e))
            "#),
    );
    assert_eq!(
        said,
        "over ValueError True\nwide ValueError True\nstr TypeError True\nnone TypeError True\n\
         tuple TypeError True\nfield TypeError True\ntitle ValueError True\n\
         empty ValueError True\nraises RuntimeError True\n"
    );
    assert!(notices.is_empty(), "nothing asked: {notices:?}");

    let (said, notices) = k.noted(PRIMARY, 3, "ok = Briefed('ok'); print(ok.calls)");
    assert_eq!(said, "1\n", "the hook runs once");
    let (before, asked) = k.until("agent.spawn", notices);
    assert!(before.is_empty(), "nothing before the spawn: {before:?}");
    assert_eq!(
        asked["contributions"],
        json!([
            {"title": "Task", "text": "Review {x} and {} caf\u{e9}"},
            {"title": "Facilities", "text": "probe"},
            {"title": "Early", "text": "True"},
        ])
    );

    let (_, notices) = k.noted(PRIMARY, 4, "edge = Briefed('edge')");
    let (_, asked) = k.until("agent.spawn", notices);
    let sections = asked["contributions"].as_array().expect("sections");
    assert_eq!(
        sections
            .iter()
            .map(|section| (text(&section["title"]).len(), text(&section["text"]).len()))
            .collect::<Vec<_>>(),
        [(64, 16384), (1, 16319)],
        "a title of 64 characters, a text of 16 KiB and 32 KiB in all are accepted"
    );

    let (_, notices) = k.noted(PRIMARY, 5, "indexed = Briefed('indexed')");
    let (_, asked) = k.until("agent.spawn", notices);
    assert_eq!(
        asked["contributions"],
        json!([{"title": "A", "text": "a"}, {"title": "B", "text": "b"}]),
        "an iterable with only __getitem__ is read as `for` reads it"
    );
}

/// What the session's owner constructs, as the interpreter sees it: a root's kernel, opened with
/// a construct record, constructs the class it is told to on its own loop -- the arguments made
/// from what the owner described -- and answers with what the host makes its child of; the
/// instance is that kernel's `self`, and an alias the argument itself. An argument that is
/// neither data nor a facility is refused naming it, and a constructor that names a model other
/// than the owner's is refused naming both.
#[test]
fn a_root_is_constructed_in_its_own_kernel() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
            import outrig
            class Thing(outrig.Agent):
                """ROLE thing."""
                def __init__(self, note, *, model=None):
                    super().__init__(model=model)
                    self.note = note
                @outrig.agent
                async def ask(self, question: str) -> str:
                    """Answer it."""
                    ...
            "#),
    );
    let class = format!("{PRIMARY_MODULE}:Thing");
    let construct = |agent: &str, id: u64, args: Value, aliases: Value| {
        json!({"t": "construct", "agent": agent, "id": id, "class": class, "args": args,
               "aliases": aliases})
    };
    let open = |agent: &str| {
        json!({"t": "open", "agent": agent, "main": false,
               "child": {"kind": "request", "construct": "Thing", "model": "m",
                         "requests_max": 2}})
    };

    k.opened(open("c1"));
    k.send(construct(
        "c1",
        2,
        json!([{"name": "note", "mystery": 1}]),
        json!([]),
    ));
    let refused = k.recv();
    assert_eq!(refused["t"], "constructed", "{refused}");
    assert_eq!(refused["id"], 2);
    assert_eq!(
        refused["error"],
        json!({"code": "invalid-argument", "traceback": "",
               "message": "argument 'note' is neither data nor a facility"})
    );

    k.opened(open("c2"));
    k.send(construct(
        "c2",
        3,
        json!([{"name": "note", "data": "\"hi\"", "type": null},
               {"name": "model", "data": "\"other\"", "type": null}]),
        json!([]),
    ));
    let refused = k.recv();
    assert_eq!(refused["error"]["code"], "raised", "{refused}");
    assert!(
        text(&refused["error"]["message"]).contains("cannot run on model='other'"),
        "{refused}"
    );

    k.opened(open("c3"));
    k.send(construct(
        "c3",
        4,
        json!([{"name": "note", "data": "\"hi\"", "type": null}]),
        json!(["note"]),
    ));
    let answer = k.recv();
    assert_eq!(answer["t"], "constructed", "{answer}");
    let declared = &answer["declaration"];
    assert_eq!(declared["prompt"], "ROLE thing.");
    assert_eq!(declared["contributions"], json!([]));
    assert_eq!(declared["channels"][0]["name"], "ask");
    assert_eq!(declared["instance"]["qualname"], "Thing");
    assert_eq!(declared["instance"]["self"], true);
    assert_eq!(declared["instance"]["aliases"], json!(["note"]));
    assert_eq!(
        k.output_in(
            "c3",
            5,
            "print(self.note, note is self.note, type(self).__name__)"
        ),
        "hi True Thing\n"
    );
    let inventory = k.ask(json!({"t": "inv", "agent": "c3", "id": 6}));
    let names: Vec<String> = inventory["globals"]
        .as_array()
        .expect("globals")
        .iter()
        .map(|row| text(&row[0]))
        .collect();
    assert!(
        !names.iter().any(|name| name == "self" || name == "note"),
        "hidden as bound at boot: {names:?}"
    );
}

/// A root's sections are on its construct answer, as `{title, text}`, from the hook run in its own
/// kernel after `__init__`; a hook that raises, or returns a section past its bound, fails the
/// construction as a constructor does -- `raised`, naming what is wrong -- and the answer carries
/// no declaration.
#[test]
fn a_roots_sections_are_on_its_construct_answer() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &py(r#"
            import outrig
            class Task(outrig.Agent):
                """ROLE task."""
                def __init__(self, title, big=False, *, model=None):
                    super().__init__(model=model)
                    self.title, self.big = title, big
                def __outrig_instructions__(self):
                    if self.big:
                        return [outrig.Section('Big', 'x' * (16 * 1024 + 1))]
                    return [outrig.Section('Task', f'Review {self.title}.')]
            "#),
    );
    let class = format!("{PRIMARY_MODULE}:Task");
    let construct = |agent: &str, id: u64, big: bool| {
        json!({"t": "construct", "agent": agent, "id": id, "class": class,
               "args": [{"name": "title", "data": "\"the parser\"", "type": null},
                        {"name": "big", "data": if big { "true" } else { "false" },
                         "type": null}],
               "aliases": []})
    };
    let open = |agent: &str| {
        json!({"t": "open", "agent": agent, "main": false,
               "child": {"kind": "request", "construct": "Task", "model": "m",
                         "requests_max": 2}})
    };
    k.opened(open("c1"));
    k.send(construct("c1", 2, false));
    let answer = k.recv();
    assert_eq!(
        answer["declaration"]["contributions"],
        json!([{"title": "Task", "text": "Review the parser."}]),
        "{answer}"
    );
    k.opened(open("c2"));
    k.send(construct("c2", 3, true));
    let refused = k.recv();
    assert_eq!(refused["error"]["code"], "raised", "{refused}");
    assert!(
        text(&refused["error"]["message"]).contains("has 16385 bytes of text"),
        "{refused}"
    );
    assert!(refused.get("declaration").is_none(), "{refused}");
}

/// The host's word that an instance cannot be ready raises at `ready()`, as the error it names;
/// and the session's close ends an instance still launching -- its `ready()` and what it holds
/// raise the closing error -- and says it was released by the close once its child is known.
#[test]
fn ready_raises_what_the_host_says_and_the_close_ends_a_launching_instance() {
    let mut k = Interpreter::start();
    k.output(1, &py(FOO_AGENT));
    let (_, notices) = k.noted(PRIMARY, 2, "a = FooAgent()");
    let (_, asked) = k.until("agent.spawn", notices);
    k.opened(json!({
        "t": "open", "agent": "c1", "main": false,
        "child": {"kind": "request", "spawn": asked["id"], "requests_max": 4},
    }));
    k.send(json!({
        "t": "spawned", "agent": PRIMARY, "id": asked["id"], "child": "c1", "requests_max": 4,
    }));
    k.send(
        json!({"t": "oriented", "agent": PRIMARY, "id": asked["instance"]["id"],
                  "error": {"kind": "budget", "message": "the budget is spent"}}),
    );
    let said = k.output(
        3,
        &py(r#"
            for _ in range(2):
                try:
                    await a.ready()
                except outrig.BudgetExhausted as e:
                    print(e)
            "#),
    );
    assert_eq!(said, "the budget is spent\nthe budget is spent\n");

    let (_, notices) = k.noted(PRIMARY, 4, "b = FooAgent()\nh = b.fizz('x')");
    let (_, asked) = k.until("agent.spawn", notices);
    k.send(json!({"t": "close", "reason": "the owner closed it"}));
    // `a`, whose child exists, is released by the close at once.
    let (_, released) = k.until("agent.instance.released", Vec::new());
    assert_eq!(
        (&released["how"], &released["child"]),
        (&json!("closing"), &json!("c1"))
    );
    let said = k.output(
        5,
        &py(r#"
            for wait in (b.ready(), h):
                try:
                    await wait
                except outrig.SessionClosing as e:
                    print('closed', 'the owner closed it' in str(e))
            "#),
    );
    assert_eq!(said, "closed True\nclosed True\n");
    k.opened(json!({
        "t": "open", "agent": "c2", "main": false,
        "child": {"kind": "request", "spawn": asked["id"], "requests_max": 4},
    }));
    k.send(json!({
        "t": "spawned", "agent": PRIMARY, "id": asked["id"], "child": "c2", "requests_max": 4,
    }));
    let (before, released) = k.until("agent.instance.released", Vec::new());
    assert!(
        before.iter().all(|n| n["t"] != "agent.request"),
        "what it held was never sent: {before:?}"
    );
    assert_eq!(
        (&released["how"], &released["child"]),
        (&json!("closing"), &json!("c2"))
    );
}

/// An agent class's metaclass is an `abc.ABCMeta`: a subclass that leaves an abstract method out
/// raises `TypeError` at the call, before its `__init__` runs; one that implements it constructs;
/// a class whose metaclass is unrelated cannot be mixed in; and a request channel may still take
/// a name `abc.ABCMeta` gives a class, such as `register`. `facilities=` is in the constructor's
/// signature and takes a dict, and `help(outrig.Agent)` says the construction's sequence.
/// What is refused asks the host nothing.
#[test]
fn an_agent_class_is_constructed_then_attached() {
    let mut k = Interpreter::start();
    let (said, notices) = k.noted(
        PRIMARY,
        1,
        &py(r#"
            import abc, inspect, pydoc
            import outrig
            class Base(outrig.Agent):
                "doc"
                @abc.abstractmethod
                def prepare(self): ...
                @outrig.agent
                async def register(self, name: str) -> int:
                    "a name abc.ABCMeta gives a method of its own"
            class Left(Base):
                "doc"
                def __init__(self):
                    print('never')
                    super().__init__()
            try:
                Left()
            except TypeError as e:
                print('abstract:', 'prepare' in str(e))
            class Other(type):
                pass
            class Mixin(metaclass=Other):
                pass
            try:
                class Mixed(Mixin, outrig.Agent):
                    "doc"
            except TypeError as e:
                print('mixed:', 'metaclass conflict' in str(e))
            class Done(Base):
                "doc"
                def prepare(self):
                    pass
            try:
                Done(facilities=[])
            except TypeError as e:
                print('facilities:', 'a dict' in str(e))
            print('facilities' in inspect.signature(outrig.Agent.__init__).parameters)
            told = pydoc.render_doc(outrig.Agent, renderer=pydoc.plaintext)
            print(all(part in told for part in ('`__init__` to its end', '__outrig_attach__',
                                                'rolls nothing back', 'abc.ABCMeta')))
            "#),
    );
    assert_eq!(
        said,
        "abstract: True\nmixed: True\nfacilities: True\nTrue\nTrue\n"
    );
    assert!(notices.is_empty(), "nothing asked: {notices:?}");
    let (_, notices) = k.noted(PRIMARY, 2, "done = Done()");
    let (_, asked) = k.until("agent.spawn", notices);
    assert_eq!(asked["instance"]["qualname"], "Done");
    assert_eq!(asked["channels"][0]["name"], "register");
}

/// Only the session's owner attaches a conversation, to a root it constructs: agent code's
/// `history=` is refused, a dict as an agent's kernel attaches none and anything else as no
/// conversation, and nothing refused asks the host anything.
#[test]
fn agent_code_attaches_no_conversation() {
    let mut k = Interpreter::start();
    let (said, notices) = k.noted(
        PRIMARY,
        1,
        &py(r#"
            import outrig
            class Plain(outrig.Agent):
                "doc"
                @outrig.agent
                async def fizz(self, message: str) -> int:
                    "doc"
            for history in ({"format": "outrig.conversation"}, "a conversation"):
                try:
                    Plain(history=history)
                except TypeError as e:
                    print(str(e).split(",")[0])
            "#),
    );
    assert_eq!(
        said,
        "Plain(history=...) attaches a conversation\nhistory is a conversation \
         Session.export_history returned\n"
    );
    assert!(notices.is_empty(), "nothing asked: {notices:?}");
}

/// `self` is the instance in its child, and no other name the child binds may take it: an input
/// named `self` never reaches the constructor's inputs, since `self=` is its first parameter's; a
/// facility keyed `self` is refused naming the key; and so is a class the child would bind under
/// `self`, an input's class or a channel's type. Nothing refused asks the host anything.
#[test]
fn self_names_the_instance_alone_in_its_child() {
    let mut k = Interpreter::start();
    let (said, notices) = k.noted(
        PRIMARY,
        1,
        &py(r#"
            import dataclasses
            import outrig
            Odd = dataclasses.make_dataclass('self', [('n', int)])
            class Plain(outrig.Agent):
                "doc"
                @outrig.agent
                async def fizz(self, message: str) -> int:
                    "doc"
            class Typed(outrig.Agent):
                "doc"
                @outrig.agent
                async def fizz(self, message: str) -> Odd:
                    "doc"
            for make in (lambda: Plain(self=1), lambda: Plain(facilities={'self': 1}),
                         lambda: Plain(odd=Odd(1)), lambda: Typed()):
                try:
                    make()
                except (TypeError, ValueError) as e:
                    print(type(e).__name__, "'self'" in str(e))
            "#),
    );
    assert_eq!(
        said,
        "TypeError True\nValueError True\nTypeError True\nTypeError True\n"
    );
    assert!(notices.is_empty(), "nothing asked: {notices:?}");
}

/// `help(outrig.Agent)` says what the instance is in its child -- `self`, the same object, shared
/// between two threads, ended only as it is released -- within the bound `help()` answers in.
#[test]
fn help_on_an_agent_class_says_what_self_is() {
    let mut k = Interpreter::start();
    let told = k.output(1, "import outrig\nhelp(outrig.Agent)");
    assert!(!told.contains("[help cut at"), "{told}");
    for said in [
        "the instance is `self`: the same object, not a copy",
        "an ordinary method runs in whichever agent calls it",
        "one attribute read or write is atomic",
        "keep per-agent state on `self`",
        "nothing collects an instance while its child lives",
        "where it is `self` and needs no marked method",
    ] {
        assert!(told.contains(said), "{said:?} in {told}");
    }
}

impl Interpreter {
    /// Answer `asked`, an agent class instance's spawn, as the host does: open its child's
    /// kernel as `child`, then say the spawn launched it.
    fn instance_launched(&mut self, asked: &Value, child: &str) {
        self.opened(json!({
            "t": "open", "agent": child, "main": false,
            "child": {"kind": "request", "spawn": asked["id"], "requests_max": 4},
        }));
        self.send(json!({
            "t": "spawned", "agent": asked["agent"], "id": asked["id"], "child": child,
            "requests_max": 4,
        }));
    }
}

/// A child that made agent class instances, its kernel ended with its subtree's, holds nothing
/// that keeps its kernel once its parent lets go of it: each instance it made goes with it, one
/// made as the kernel ended included, with what that one held.
#[test]
fn a_released_child_that_made_an_instance_is_reclaimed() {
    let mut k = Interpreter::start();
    k.output(1, &py(FOO_AGENT));
    let (_, notices) = k.noted(
        PRIMARY,
        2,
        "import __main__, gc, weakref\nouter = FooAgent()",
    );
    let asked = k.until("agent.spawn", notices).1;
    k.instance_launched(&asked, "c1");
    let (_, notices) = k.noted("c1", 3, &format!("{}\ninner = FooAgent()", py(FOO_AGENT)));
    let asked = k.until("agent.spawn", notices).1;
    k.instance_launched(&asked, "c2");
    k.output(4, "kernel = weakref.ref(__main__._kernels['c1'])");
    k.output_in("c1", 5, "await inner._outrig.task");

    // c1's code still runs as its kernel ends, and makes one more instance then, asking it
    // something: that launch never runs. The request on `inner` says when to end it.
    let late = py(r#"
        import __main__, time
        inner.fizz('now')
        deadline = time.monotonic() + 30
        while not __main__._kernels['c1'].ended and time.monotonic() < deadline:
            time.sleep(0.01)
        late = FooAgent()
        h = late.fizz('late')
        "#);
    k.send(json!({"t": "exec", "agent": "c1", "id": 6, "src": late}));
    k.until("agent.request", Vec::new());
    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 7, "src": "await outer.release()"}));
    let ask = k.until("agent.release", Vec::new()).1;
    for child in ["c2", "c1"] {
        k.send(json!({"t": "end", "agent": child, "id": 900}));
        k.until("ended", Vec::new());
    }
    k.send(json!({"t": "released", "agent": PRIMARY, "id": ask["id"], "error": null}));
    k.until("result", Vec::new());

    // c1's thread may still be returning from the loop it served; and the late launch, never
    // run, warns as it is collected.
    let (said, _) = k.noted(
        PRIMARY,
        8,
        &py(r#"
            import warnings
            warnings.simplefilter('ignore', RuntimeWarning)
            del outer
            for _ in range(200):
                _ = gc.collect()
                if kernel() is None:
                    break
                await asyncio.sleep(0.01)
            print(kernel() is None, __main__._instances, len(__main__._works))
            "#),
    );
    assert_eq!(said, "True {} 0\n");
}

/// An instance a child's task holds as the child is released, released by the cleanup the task's
/// cancellation runs, releases nothing and is recorded neither collected nor released: its child
/// ended with the subtree, as the parent's release says.
#[test]
fn an_instance_released_as_its_kernel_ends_records_nothing() {
    let mut k = Interpreter::start();
    k.output(1, &py(FOO_AGENT));
    let (_, notices) = k.noted(PRIMARY, 2, "outer = FooAgent()");
    let asked = k.until("agent.spawn", notices).1;
    k.instance_launched(&asked, "c1");
    // The cleanup its cancellation runs releases it: the release begins while c1's kernel is
    // ending.
    let hold = py(r#"
        async def hold():
            global launched
            inner = FooAgent()
            launched = inner._outrig
            try:
                await asyncio.Event().wait()
            finally:
                await inner.release()
        held = asyncio.ensure_future(hold())
        await asyncio.sleep(0)
        "#);
    let (_, notices) = k.noted("c1", 3, &format!("{}\n{hold}", py(FOO_AGENT)));
    let asked = k.until("agent.spawn", notices).1;
    k.instance_launched(&asked, "c2");
    k.output_in(
        "c1",
        4,
        "while launched.child is None:\n    await asyncio.sleep(0.01)",
    );

    k.send(json!({"t": "exec", "agent": PRIMARY, "id": 5, "src": "await outer.release()"}));
    let ask = k.until("agent.release", Vec::new()).1;
    k.send(json!({"t": "end", "agent": "c2", "id": 900}));
    k.send(json!({"t": "end", "agent": "c1", "id": 901}));
    // Read to c1's end, refusing a release it asks for as the host would: c2 has ended.
    let mut said = Vec::new();
    loop {
        let message = k.recv();
        if message["t"] == "agent.release" && message["agent"] == "c1" {
            k.send(json!({"t": "released", "agent": "c1", "id": message["id"],
                          "error": "c2 was released already"}));
        }
        let ended = message["t"] == "ended" && message["agent"] == "c1";
        said.push(message);
        if ended {
            break;
        }
    }
    assert!(
        said.iter()
            .all(|n| n["child"] != "c2" || !text(&n["t"]).starts_with("agent.instance.")),
        "{said:?}"
    );
    assert!(
        said.iter()
            .all(|n| n["t"] != "agent.release" || n["agent"] != "c1"),
        "{said:?}"
    );
    k.send(json!({"t": "released", "agent": PRIMARY, "id": ask["id"], "error": null}));
    let (_, result) = k.until("result", Vec::new());
    assert_eq!(result["status"], "ok", "{result}");
}

/// A launch that fails after the host opened the child's kernel -- which it ends, then answers
/// the spawn with why -- ends what the instance held, made before or after that end, with the
/// spawn's error, as `ready()` and each later call raise it; and none of it, never sent, is said
/// to have ended.
#[test]
fn a_launch_failing_after_its_kernel_opened_ends_what_was_held_with_its_error() {
    let mut k = Interpreter::start();
    k.output(1, &py(FOO_AGENT));
    let (_, notices) = k.noted(PRIMARY, 2, "foo = FooAgent()\nh1 = foo.fizz('a')");
    let asked = k.until("agent.spawn", notices).1;
    k.opened(json!({
        "t": "open", "agent": "c1", "main": false,
        "child": {"kind": "request", "spawn": asked["id"], "requests_max": 4},
    }));
    k.send(json!({"t": "end", "agent": "c1", "id": 900}));
    let (before, _) = k.until("ended", Vec::new());
    assert!(before.is_empty(), "{before:?}");
    let (said, notices) = k.noted(
        PRIMARY,
        3,
        "h2 = foo.fizz('b')\nprint(h1.done(), h2.done())",
    );
    assert_eq!((said.as_str(), notices.len()), ("False False\n", 0));

    k.send(json!({
        "t": "spawned", "agent": PRIMARY, "id": asked["id"],
        "error": {"kind": "other", "message": "the child could not be made"},
    }));
    let (said, notices) = k.noted(
        PRIMARY,
        4,
        &py(r#"
            for wait in (foo.ready(), h1, h2):
                try:
                    await wait
                except RuntimeError as e:
                    print(type(e).__name__, e)
            try:
                foo.fizz('c')
            except RuntimeError as e:
                print(type(e).__name__, e)
            "#),
    );
    assert_eq!(said, "RuntimeError the child could not be made\n".repeat(4));
    assert!(notices.is_empty(), "nothing held was told of: {notices:?}");
}

/// The session's close releases each instance once: one whose child exists at once, one whose
/// launch the close meets once its child exists, and one whose launch is refused not at all. None
/// is ever recorded collected, dropped or not: the child that exists holds its instance as
/// `self`, and an instance whose launch is still to answer is the runtime's to hold.
#[test]
fn the_close_releases_each_instance_once_its_child_exists() {
    let mut k = Interpreter::start();
    k.output(1, &py(FOO_AGENT));
    let mut asked = Vec::new();
    for (n, name) in [(2, "a"), (3, "b"), (4, "c")] {
        let (_, notices) = k.noted(PRIMARY, n, &format!("{name} = FooAgent()"));
        asked.push(k.until("agent.spawn", notices).1);
    }
    // What the interpreter says of instance `n`'s release by the close, its child `child`.
    let closed = |n: usize, child: &str| {
        let instance = &asked[n]["instance"]["id"];
        json!({"t": "agent.instance.released", "agent": PRIMARY, "instance": instance,
               "child": child, "how": "closing"})
    };
    k.instance_launched(&asked[0], "c1");
    k.output(5, "import gc\nawait a._outrig.task");
    k.send(json!({"t": "close", "reason": "the owner closed it"}));
    let (_, said) = k.until("agent.instance.released", Vec::new());
    assert_eq!(said, closed(0, "c1"));
    let (_, notices) = k.noted(PRIMARY, 6, "del a\ngc.collect()\nawait asyncio.sleep(0)");
    assert!(notices.is_empty(), "never collected: {notices:?}");

    let drop = "releases = [b._outrig.released, c._outrig.released]\ndel b, c\ngc.collect()";
    let (_, notices) = k.noted(PRIMARY, 7, &format!("{drop}\nawait asyncio.sleep(0)"));
    assert!(notices.is_empty(), "{notices:?}");
    k.instance_launched(&asked[1], "c2");
    let (_, notices) = k.noted(PRIMARY, 8, "await asyncio.wrap_future(releases[0])");
    assert_eq!(notices, [closed(1, "c2")]);
    k.send(json!({
        "t": "spawned", "agent": PRIMARY, "id": asked[2]["id"],
        "error": {"kind": "closed", "message": "the session is closing"},
    }));
    let (_, notices) = k.noted(PRIMARY, 9, "await asyncio.wrap_future(releases[1])");
    assert!(notices.is_empty(), "{notices:?}");
}

#[test]
fn a_submission_nesting_functions_past_the_recursion_limit_still_runs() {
    // Recording the source against every code object compiled walks the whole nest, which can
    // be deeper than the recursion limit.
    let mut k = Interpreter::start();
    let depth = 1100;
    let source = format!("f = {}42", "lambda: ".repeat(depth));
    assert_eq!(k.output(1, &source), "");
    assert_eq!(
        k.output(
            2,
            &py(&format!(
                r#"
                import types, __main__ as m
                g = f
                for _ in range({depth}):
                    g = g()
                codes = [f.__code__]
                while inner := [c for c in codes[-1].co_consts if type(c) is types.CodeType]:
                    codes.append(inner[0])
                print(g, len(codes), all(m._submitted_source(c) == {source:?} for c in codes))
                "#
            ))
        ),
        format!("42 {depth} True\n")
    );
}

// ---------------------------------------------------------------------------- skills

impl Interpreter {
    /// Tell the interpreter the session serves the skills `names`, each with code.
    fn skills(&mut self, names: &[&str]) {
        let skills: Vec<Value> = names
            .iter()
            .map(|name| json!({"name": name, "description": "d", "source": "test", "executable": true}))
            .collect();
        self.send(json!({"t": "skills", "skills": skills}));
    }

    /// The next message, which must be about skills and of `kind`.
    fn skill_line(&mut self, kind: &str) -> Value {
        let line = self.recv_unnamed();
        assert_eq!(line["t"], kind, "{line}");
        line
    }

    /// Answer `request`, a skill's load, with a package that holds nothing but its metadata.
    fn loaded(&mut self, request: &Value, digest: &str) {
        self.send(json!({
            "t": "skill",
            "id": request["id"],
            "ok": {
                "source": "test",
                "digest": digest,
                "files": ["SKILL.md"],
                "requires_python": null,
                "dependencies": [],
            },
        }));
    }
}

/// An interrupt ends a primary or child's import waiting on the host for a skill's listing.
/// The late answer is dropped, and importing again asks again and succeeds.
#[test]
fn an_interrupt_ends_an_import_waiting_on_the_host() {
    for agent in [PRIMARY, "child"] {
        let mut k = Interpreter::start();
        if agent != PRIMARY {
            k.open(agent);
        }
        k.skills(&["held"]);
        k.submit_in(agent, 1, "import outrig_skills.held");
        let first = k.skill_line("skill.load");
        assert_eq!(
            (&first["skill"], &first["agent"]),
            (&json!("held"), &json!(agent))
        );
        let interrupted = Instant::now();
        k.send(json!({"t": "interrupt", "agent": agent, "id": 1, "runaway": false}));
        let notice = k.skill_line("skill.imported");
        assert_eq!(notice["error"]["code"], "import-failed", "{notice}");
        let result = k.recv();
        assert_eq!(result["raised"], "KeyboardInterrupt", "{result}");
        assert!(interrupted.elapsed() < Duration::from_secs(1), "{result}");

        k.loaded(&first, "late");
        k.submit_in(
            agent,
            2,
            "import outrig_skills.held\nprint(outrig_skills.held.__outrig_skill__.digest)",
        );
        let second = k.skill_line("skill.load");
        assert_ne!(second["id"], first["id"]);
        k.loaded(&second, "fresh");
        assert!(k.skill_line("skill.imported")["error"].is_null());
        let result = k.recv();
        assert_eq!(
            (&result["agent"], &result["id"], &result["output"]),
            (&json!(agent), &json!(2), &json!("fresh\n")),
            "{result}"
        );
    }
}

/// Once a host request is returning its answer, a waker must not claim an interrupt that the
/// request will never check. Exercise the cleanup boundary on both kernel kinds without sleeps.
#[test]
fn a_returning_host_request_is_retired_before_its_last_interrupt_check() {
    for agent in [PRIMARY, "child"] {
        let mut k = Interpreter::start();
        if agent != PRIMARY {
            k.open(agent);
        }
        k.skills(&["held"]);
        k.submit_in(
            agent,
            1,
            &py(r#"
                import __main__ as m, threading
                execution = m._CURRENT.get()
                kernel = execution.kernel
                wakes = []
                original = m._answers
                class Answers(dict):
                    def pop(self, key, default=None):
                        if threading.current_thread() is kernel.thread:
                            wakes.append(kernel._wake_ask(execution.id, False))
                        return super().pop(key, default)
                m._answers = Answers(original)
                try:
                    import outrig_skills.held
                    print(wakes)
                finally:
                    m._answers = original
            "#),
        );
        let request = k.skill_line("skill.load");
        k.loaded(&request, "fresh");
        assert!(k.skill_line("skill.imported")["error"].is_null());
        let result = k.recv();
        assert_eq!(result["status"], "ok", "{result}");
        assert_eq!(result["output"], "[False]\n", "{result}");
    }
}

/// GC in request retirement can run a cyclic object's finalizer that imports another skill.
/// Reentry must complete, and the nested wait must still admit reader-thread interrupts.
#[test]
fn a_host_request_finalizer_can_reenter_during_retirement() {
    for agent in [PRIMARY, "child"] {
        for interrupted in [false, true] {
            let mut k = Interpreter::start();
            if agent != PRIMARY {
                k.open(agent);
            }
            k.skills(&["held", "nested"]);
            k.submit_in(
                agent,
                1,
                &py(r#"
                    import __main__ as m, gc
                    original = m._asking
                    enabled = gc.isenabled()
                    gc.disable()
                    events = []
                    class Cycle:
                        def __del__(self):
                            try:
                                import outrig_skills.nested
                                events.append('nested loaded')
                            except BaseException as e:
                                events.append(type(e).__name__)
                    cycle = Cycle()
                    cycle.self = cycle
                    del cycle
                    class Asking(dict):
                        retired = False
                        def pop(self, key, default=None):
                            if not self.retired:
                                self.retired = True
                                gc.collect()
                            return super().pop(key, default)
                    m._asking = Asking(original)
                    try:
                        import outrig_skills.held
                        print(events)
                    finally:
                        m._asking = original
                        if enabled:
                            gc.enable()
                "#),
            );
            let held = k.skill_line("skill.load");
            assert_eq!(held["skill"], "held", "{held}");
            k.loaded(&held, "held");
            let nested = k.skill_line("skill.load");
            assert_eq!(nested["skill"], "nested", "{nested}");
            if interrupted {
                k.send(json!({"t": "interrupt", "agent": agent, "id": 1, "runaway": false}));
            } else {
                k.loaded(&nested, "nested");
            }
            let notice = k.skill_line("skill.imported");
            assert_eq!(notice["skill"], "nested", "{notice}");
            assert_eq!(notice["error"].is_null(), !interrupted, "{notice}");
            let notice = k.skill_line("skill.imported");
            assert_eq!(notice["skill"], "held", "{notice}");
            assert!(notice["error"].is_null(), "{notice}");
            let result = k.recv();
            assert_eq!(result["status"], "ok", "{result}");
            let expected = if interrupted {
                "['KeyboardInterrupt']\n"
            } else {
                "['nested loaded']\n"
            };
            assert_eq!(result["output"], expected, "{result}");
            if interrupted {
                k.loaded(&nested, "late");
                k.submit_in(agent, 2, "import outrig_skills.nested");
                let retry = k.skill_line("skill.load");
                assert_ne!(retry["id"], nested["id"]);
                k.loaded(&retry, "fresh");
                assert!(k.skill_line("skill.imported")["error"].is_null());
                assert_eq!(k.recv()["status"], "ok");
            }
        }
    }
}

/// Delivery after the answer arrives but before retirement still raises instead of returning
/// the answer. Cover the other side of the retirement boundary on both kernel kinds.
#[test]
fn an_answered_host_request_raises_an_interrupt_delivered_before_retirement() {
    for agent in [PRIMARY, "child"] {
        let mut k = Interpreter::start();
        if agent != PRIMARY {
            k.open(agent);
        }
        k.skills(&["held"]);
        k.submit_in(
            agent,
            1,
            &py(r#"
                import __main__ as m
                execution = m._CURRENT.get()
                wakes = []
                original = m.queue.SimpleQueue
                class Queue(original):
                    def get(self, *args, **kwargs):
                        answer = super().get(*args, **kwargs)
                        wakes.append(execution.kernel._wake_ask(execution.id, False))
                        return answer
                m.queue.SimpleQueue = Queue
                try:
                    import outrig_skills.held
                except KeyboardInterrupt:
                    print(wakes)
                    raise
                finally:
                    m.queue.SimpleQueue = original
            "#),
        );
        let request = k.skill_line("skill.load");
        k.loaded(&request, "fresh");
        let notice = k.skill_line("skill.imported");
        assert_eq!(notice["error"]["code"], "import-failed", "{notice}");
        let result = k.recv();
        assert_eq!(result["raised"], "KeyboardInterrupt", "{result}");
        assert_eq!(result["output"], "[True]\n", "{result}");
    }
}

/// A signal can run on the primary while it holds the request lock. Its handler must leave
/// the interrupt without acquiring that lock again; the wait raises it after retiring.
#[test]
fn a_host_request_signal_handler_does_not_take_the_request_lock() {
    let mut k = Interpreter::start();
    k.skills(&["held"]);
    k.submit(
        1,
        &py(r#"
            import __main__ as m, signal, sys
            execution = m._CURRENT.get()
            kernel = execution.kernel
            original = m._write_line
            signalled = []
            def write(line):
                original(line)
                if not signalled:
                    signalled.append(True)
                    with m._asking_lock:
                        kernel._interrupting = (execution.id, False)
                        m._on_sigint(signal.SIGINT, sys._getframe(1))
            m._write_line = write
            try:
                import outrig_skills.held
            finally:
                m._write_line = original
        "#),
    );
    let request = k.skill_line("skill.load");
    let notice = k.skill_line("skill.imported");
    assert_eq!(notice["error"]["code"], "import-failed", "{notice}");
    let result = k.recv();
    assert_eq!(result["raised"], "KeyboardInterrupt", "{result}");
    k.loaded(&request, "late");
    assert_eq!(k.output(2, "2"), "2\n");
}

/// A request made by a background task is not a suspended execution's to interrupt, unless
/// the host judged it a runaway. When interrupted, its death is billed to its own execution.
#[test]
fn a_skill_request_interrupt_respects_execution_ownership() {
    for agent in [PRIMARY, "child"] {
        for runaway in [false, true] {
            let mut k = Interpreter::start();
            if agent != PRIMARY {
                k.open(agent);
            }
            k.skills(&["held"]);
            k.output_in(
                agent,
                1,
                &py(r#"
                    go = asyncio.Event()
                    async def load():
                        await go.wait()
                        import outrig_skills.held
                    loader = asyncio.create_task(load())
                "#),
            );
            k.submit_in(
                agent,
                2,
                "go.set()\nawait asyncio.get_running_loop().create_future()",
            );
            let request = k.skill_line("skill.load");
            k.send(json!({"t": "interrupt", "agent": agent, "id": 2, "runaway": runaway}));
            if !runaway {
                k.loaded(&request, "d");
            }
            let notice = k.skill_line("skill.imported");
            if runaway {
                assert_eq!(notice["error"]["code"], "import-failed", "{notice}");
                k.loaded(&request, "late");
            } else {
                assert!(notice["error"].is_null(), "{notice}");
            }
            k.send(json!({"t": "cancel", "agent": agent, "id": 2}));
            let result = k.recv();
            assert_eq!(result["raised"], "CancelledError", "{result}");
            let billed = background_text(&result, 1);
            if runaway {
                assert!(billed.contains("outrig interrupted a task"), "{result}");
                assert!(billed.contains(INTERRUPTED), "{result}");
            } else {
                assert_eq!(billed, "", "{result}");
            }
            assert_eq!(k.output_in(agent, 3, "loader.done()"), "True\n");
        }
    }
}

/// A kernel waiting on the host for a skill holds only that skill's import: another imports what
/// it likes meanwhile.
#[test]
fn a_kernel_imports_while_another_waits_on_the_host_for_a_skill() {
    let mut k = Interpreter::start();
    k.open("b");
    k.skills(&["held"]);
    k.submit(1, "import outrig_skills.held\nprint('held')");
    let load = k.skill_line("skill.load");
    let other = k.exec_in("b", 1, "import graphlib\nprint(graphlib.__name__)");
    assert_eq!(other["output"], "graphlib\n", "{other}");
    k.loaded(&load, "d");
    k.skill_line("skill.imported");
    assert_eq!(k.recv()["output"], "held\n");
}

/// A forked process cannot reach the host, so its import of a skill fails at once rather than
/// waiting for an answer that cannot come.
#[test]
fn a_forked_process_cannot_fetch_a_skill() {
    let mut k = Interpreter::start();
    k.skills(&["held"]);
    let out = k.output(
        1,
        &py(r#"
            import os, outrig
            r, w = os.pipe()
            pid = os.fork()
            if pid == 0:
                os.close(r)
                try:
                    import outrig_skills.held
                    os.write(w, b"imported")
                except outrig.skills.SkillError as e:
                    os.write(w, e.code.encode())
                os._exit(0)
            os.close(w)
            os.waitpid(pid, 0)
            print(os.read(r, 100).decode())
            "#),
    );
    assert_eq!(out, "source-error\n");
}

// ---------------------------------------------------------------------------- facilities

/// What the facilities tests give an agent: a task, plain Python, whose counter shows a call on it
/// ran where it was made, and whose `repr` would leave a file behind; and an open socket.
const GIVEN: &str = r#"
import os, socket, tempfile
import outrig, __main__
class Task:
    """The task at hand.

    More than its first line."""
    def __init__(self):
        self.updates = []
        self.path = os.path.join(tempfile.mkdtemp(), 'repr')
    def update_progress(self, text):
        self.updates.append(text)
        return len(self.updates)
    def __repr__(self):
        open(self.path, 'w').close()
        return 'Task()'
task = Task()
sock = socket.socket()
"#;

/// What cannot be a facility is refused as the instance is attached, naming its key, and nothing
/// launches: a generator, a coroutine, a key a child's variable cannot take -- `runtime`, `self`,
/// `outrig` -- and one an input or a class bound in the child already takes. The mapping is a
/// read-only attribute `help()` names, and a request method cannot take its name.
#[test]
fn what_cannot_be_a_facility_is_refused_naming_its_key() {
    let mut k = Interpreter::start();
    k.output(1, &py(FOO_AGENT));
    k.output(2, &py(GIVEN));
    let (said, notices) = k.noted(
        PRIMARY,
        3,
        &py(r#"
            import pydoc
            async def co():
                pass
            coroutine = co()
            for given, inputs in [
                ({'gen': (x for x in ())}, {}),
                ({'co': coroutine}, {}),
                ({'runtime': 1}, {}),
                ({'self': 1}, {}),
                ({'outrig': 1}, {}),
                ({'n': 1}, {'n': 2}),
                ({'Thing': 1}, {}),
            ]:
                try:
                    FooAgent(facilities=given, **inputs)
                except (TypeError, ValueError) as e:
                    print(type(e).__name__, repr(next(iter(given))) in str(e))
            coroutine.close()
            try:
                class Named(outrig.Agent):
                    "doc"
                    @outrig.agent
                    async def facilities(self) -> int:
                        "a channel named like the mapping"
            except TypeError as e:
                print('a member of outrig.Agent' in str(e))
            try:
                FooAgent.facilities.fset
                print(FooAgent.facilities.fset)
            except AttributeError as e:
                print(e)
            told = pydoc.render_doc(FooAgent, renderer=pydoc.plaintext)
            print('facilities' in told and 'outrig.Facility' in told)
            "#),
    );
    assert_eq!(
        said,
        "TypeError True\nTypeError True\nValueError True\nValueError True\nValueError True\n\
         ValueError True\nTypeError True\nTrue\nNone\nTrue\n"
    );
    assert!(notices.is_empty(), "nothing launched: {notices:?}");
}

/// A child given plain objects sees them and nothing else: each is the object itself, bound as
/// a global and reached through `outrig.bindings`, listed by `runtime.facilities` with its type and
/// its class's docstring's first line, read without running the object's `repr`; a call on it is
/// plain Python, which crosses nothing. The spawn names each, and `help(runtime)` says the view is
/// the mapping. A dict-less instance where the view is the session's has none, and a child given
/// an empty mapping sees nothing.
#[test]
fn a_child_given_objects_sees_them_and_nothing_else() {
    let mut k = Interpreter::start();
    k.output(1, &py(FOO_AGENT));
    k.output(2, &py(GIVEN));
    let (_, notices) = k.noted(
        PRIMARY,
        3,
        "r = FooAgent(facilities={'task': task, 'sock': sock})",
    );
    let (_, asked) = k.until("agent.spawn", notices);
    let given = asked["facilities"].as_array().expect("a manifest");
    assert_eq!(given.len(), 2, "{given:?}");
    assert_eq!(
        (&given[0]["name"], &given[0]["kind"], &given[0]["target"]),
        (&json!("task"), &json!("object"), &Value::Null)
    );
    assert!(
        given[0]["type"]
            .as_str()
            .is_some_and(|t| t.ends_with(".Task")),
        "{given:?}"
    );
    assert_eq!(given[0]["description"], "The task at hand.");
    assert_eq!(
        (&given[1]["name"], &given[1]["kind"], &given[1]["type"]),
        (&json!("sock"), &json!("object"), &json!("socket.socket"))
    );
    k.instance_launched(&asked, "c1");
    // Nothing comes before each result: a call on the task crossed nothing.
    let said = k.output_in(
        "c1",
        4,
        &py(r#"
            import __main__, outrig, pydoc
            mine = runtime._kernel.facilities
            assert runtime.facilities == runtime.bindings
            print(task is mine['task'], outrig.bindings['task'] is task, list(outrig.bindings))
            print(task.update_progress('x'), task.updates)
            print([(b.name, b.kind, b.type.rpartition('.')[2], b.description)
                   for b in runtime.facilities.values()])
            try:
                outrig.bindings['other']
            except KeyError as e:
                print('KeyError', e)
            told = pydoc.render_doc(runtime, renderer=pydoc.plaintext)
            assert 'runtime.facilities' in told and 'Compatibility alias' in told
            print('the facilities you were given' in told, '[help cut at' in told)
            "#),
    );
    assert_eq!(
        said,
        "True True ['task', 'sock']\n1 ['x']\n\
         [('task', 'object', 'Task', 'The task at hand.'), \
         ('sock', 'object', 'socket', 'A subclass of _socket.socket adding the makefile() method.')]\n\
         KeyError 'other'\nTrue False\n"
    );
    let said = k.output(
        5,
        &py(r#"
            import __main__, pydoc
            print(r.facilities['task'] is task, r.facilities is __main__._kernels['c1'].facilities)
            print(runtime._kernel.facilities, dict(runtime.facilities), task.updates)
            told = pydoc.render_doc(runtime, renderer=pydoc.plaintext)
            print('the facilities you were given' in told)
            print(os.path.exists(task.path))
            "#),
    );
    assert_eq!(said, "True True\nNone {} ['x']\nFalse\nFalse\n");

    let (_, notices) = k.noted(
        PRIMARY,
        6,
        "plain = FooAgent()\nempty = FooAgent(facilities={})",
    );
    let (rest, plain) = k.until("agent.spawn", notices);
    assert!(plain["facilities"].is_null(), "the session's view: {plain}");
    let (_, empty) = k.until("agent.spawn", rest);
    assert_eq!(empty["facilities"], json!([]), "{empty}");
    k.instance_launched(&empty, "c2");
    assert_eq!(
        k.output_in(
            "c2",
            7,
            "import outrig\nprint(list(outrig.bindings), dict(runtime.facilities), 'task' in globals())"
        ),
        "[] {} False\n"
    );
}

/// The mapping is the agent's to change, and read as it stands: an entry added is listed at the
/// next read and reached through `outrig.bindings`, but is no global, and one that cannot be a
/// facility raises at the read, naming it. A child made without a mapping -- by `runtime.spawn`,
/// or an instance constructed with no `facilities=` -- gets a copy of its maker's, which changes
/// apart from it.
#[test]
fn a_mapping_is_read_as_it_stands_and_a_dictless_child_inherits_it() {
    let mut k = Interpreter::start();
    k.output(1, &py(FOO_AGENT));
    k.output(2, &py(GIVEN));
    let (_, notices) = k.noted(PRIMARY, 3, "r = FooAgent(facilities={'task': task})");
    let (_, asked) = k.until("agent.spawn", notices);
    k.instance_launched(&asked, "c1");
    let said = k.output_in(
        "c1",
        4,
        &py(r#"
            import outrig
            mine = runtime._kernel.facilities
            mine['extra'] = 5
            assert runtime.facilities == runtime.bindings
            try:
                runtime.facilities['bad'] = None
            except TypeError:
                pass
            else:
                raise AssertionError('the listing must be read-only')
            for name in ('facilities', 'bindings'):
                try:
                    setattr(runtime, name, {})
                except AttributeError:
                    pass
                else:
                    raise AssertionError('the property must be read-only')
            print(list(runtime.facilities), outrig.bindings['extra'], 'extra' in globals())
            async def co():
                pass
            mine['co'] = coroutine = co()
            try:
                runtime.facilities
            except TypeError as e:
                print("'co'" in str(e))
            del mine['co']
            coroutine.close()
            "#),
    );
    assert_eq!(said, "['task', 'extra'] 5 False\nTrue\n");

    let asked = k.spawn_from("c1", 5, "g = await runtime.spawn('g', prompt='p')", "g");
    let names: Vec<&Value> = asked["facilities"]
        .as_array()
        .expect("a manifest")
        .iter()
        .map(|f| &f["name"])
        .collect();
    assert_eq!(names, [&json!("task"), &json!("extra")]);
    let said = k.output_in(
        "g",
        6,
        &py(r#"
            import __main__, outrig
            parents = __main__._kernels['c1'].facilities
            print(task is parents['task'], list(outrig.bindings), extra)
            runtime._kernel.facilities['more'] = 1
            print('more' in parents, runtime._kernel.facilities is parents)
            "#),
    );
    assert_eq!(said, "True ['task', 'extra'] 5\nFalse False\n");

    k.output_in("c1", 7, &py(FOO_AGENT));
    let (_, notices) = k.noted("c1", 8, "h = FooAgent()");
    let (_, asked) = k.until("agent.spawn", notices);
    assert_eq!(asked["facilities"][0]["name"], "task", "{asked}");
    assert_eq!(
        k.output_in(
            "c1",
            9,
            "print(list(h.facilities), h.facilities is runtime._kernel.facilities)"
        ),
        "['task', 'extra'] False\n"
    );
}

/// A directory holding the application package `review`: `agents` records the thread it was
/// imported on, `broken` raises, `loud` raises what cannot be formatted, and `fast` imports
/// `native`, which is compiled code in the workspace.
fn application() -> tempfile::TempDir {
    let app = tempfile::tempdir().expect("tempdir");
    let review = app.path().join("review");
    std::fs::create_dir(&review).expect("the package's directory");
    for (name, source) in [
        ("__init__.py", ""),
        (
            "agents.py",
            "import threading\nTHREAD = threading.current_thread().name\n",
        ),
        ("broken.py", "raise ValueError('the broken module')\n"),
        (
            "loud.py",
            "class Loud(Exception):\n\
             \x20   @property\n\
             \x20   def __notes__(self):\n\
             \x20       raise SystemExit('not now')\n\
             raise Loud()\n",
        ),
        ("fast.py", "import native\n"),
    ] {
        std::fs::write(review.join(name), source).expect("write");
    }
    app
}

/// The interpreter working in `workspace`, with no kernel, told the application in `app` and to
/// import `imports` under id 1.
fn told_application(workspace: &Path, app: &Path, imports: &[&str]) -> Interpreter {
    let mut k = Interpreter::spawn_opening(
        &Start {
            dir: Some(workspace),
            ..Start::default()
        },
        false,
    );
    k.send(json!({
        "t": "application", "agent": PRIMARY, "id": 1, "paths": [app], "imports": imports,
    }));
    k
}

/// The application goes on `sys.path` before the workspace, so a workspace module named like one
/// of its packages does not take that package's place.
#[test]
fn the_application_comes_before_the_workspace_on_sys_path() {
    let (workspace, app) = (tempfile::tempdir().expect("tempdir"), application());
    std::fs::write(workspace.path().join("review.py"), "SHADOW = True\n").expect("write");
    let mut k = told_application(workspace.path(), app.path(), &[]);
    k.open_on_main(PRIMARY);
    assert_eq!(
        k.output(
            1,
            &format!(
                "import review, sys\n\
                 print(review.__file__)\n\
                 print(sys.path.index({app:?}) < sys.path.index({workspace:?}))\n\
                 print(sys.path.index({app:?}) > sys.path.index({lib:?}))",
                app = app.path(),
                workspace = workspace.path(),
                lib = package(),
            )
        ),
        format!(
            "{}\nTrue\nTrue\n",
            app.path().join("review/__init__.py").display()
        )
    );
}

/// Each module imported at start is answered as it imports, on a thread of the interpreter's
/// own, and the first that does not import ends them: a module that raises carries its
/// traceback, and one that is nowhere is missing.
#[test]
fn each_module_imported_at_start_is_answered_until_one_fails() {
    let (workspace, app) = (tempfile::tempdir().expect("tempdir"), application());
    let mut k = told_application(
        workspace.path(),
        app.path(),
        &["review.agents", "review.broken", "review.agents"],
    );
    let imported = k.recv();
    assert_eq!(
        imported,
        json!({"t": "imported", "agent": PRIMARY, "id": 1, "module": "review.agents", "error": null})
    );
    let failed = k.recv();
    assert_eq!(failed["module"], "review.broken", "{failed}");
    assert_eq!(failed["error"]["code"], "import-failed", "{failed}");
    assert_eq!(
        failed["error"]["message"], "ValueError was raised",
        "{failed}"
    );
    let traceback = text(&failed["error"]["traceback"]);
    assert!(
        traceback.contains("review/broken.py\", line 1")
            && traceback
                .trim_end()
                .ends_with("ValueError: the broken module"),
        "{traceback}"
    );
    // Nothing more is answered: the next message is the kernel's `ready`.
    k.open_on_main(PRIMARY);
    assert_eq!(
        k.output(1, "import review.agents\nprint(review.agents.THREAD)"),
        "application\n"
    );

    let mut k = told_application(workspace.path(), app.path(), &["review.absent"]);
    let missing = k.recv();
    assert_eq!(missing["error"]["code"], "module-missing", "{missing}");
    assert!(
        text(&missing["error"]["message"]).contains("'review.absent'"),
        "{missing}"
    );
}

/// A module imported at start that reaches compiled code says so, as an execution's import does,
/// and so does one that is compiled code itself, built for a platform whose suffix this
/// interpreter does not look for, rather than being called missing.
#[test]
fn a_module_reaching_compiled_code_is_said_to() {
    let (workspace, app) = (tempfile::tempdir().expect("tempdir"), application());
    let foreign = "glibc_only.cpython-313-x86_64-linux-gnu.so";
    for file in ["native.abi3.so", foreign] {
        std::fs::write(workspace.path().join(file), b"not really").expect("write");
    }
    for (module, file) in [("review.fast", "native.abi3.so"), ("glibc_only", foreign)] {
        let mut k = told_application(workspace.path(), app.path(), &[module]);
        let failed = k.recv();
        assert_eq!(
            failed["error"]["code"], "native-extension-unavailable",
            "{failed}"
        );
        assert!(text(&failed["error"]["message"]).contains(file), "{failed}");
    }
}

/// A module whose failure cannot be formatted is still answered for, as an execution's failure
/// is still reported: `traceback` guards its read of `__notes__` against `Exception` alone.
#[test]
fn a_module_whose_failure_cannot_be_formatted_is_still_answered_for() {
    let (workspace, app) = (tempfile::tempdir().expect("tempdir"), application());
    let mut k = told_application(workspace.path(), app.path(), &["review.loud"]);
    let failed = k.recv();
    assert_eq!(failed["error"]["code"], "import-failed", "{failed}");
    assert_eq!(
        text(&failed["error"]["traceback"]),
        "Loud: its traceback could not be formatted (SystemExit while formatting it)\n"
    );
}

/// Both child kinds ask their parent, not the user; each question form retains its contract.
#[test]
fn child_questions_are_explicit_answers_with_attribution() {
    let mut k = Interpreter::start();
    k.spawn_as(1, "w = await runtime.spawn('w', prompt='p')", "c1");
    k.spawn_as(
        2,
        "r = await runtime.spawn('r', prompt='p', requests={'inbox': (str, str)})",
        "c2",
    );
    for (n, child) in ["c1", "c2"].iter().enumerate() {
        let id = 10 + n as u64 * 10;
        let (said, notices) = k.noted(
            child,
            id,
            r#"
import outrig
hs = [runtime.ask(outrig.Question('free')),
      runtime.ask(outrig.Question('single', choices=['a', 'b'], other=False)),
      runtime.ask(outrig.Question('multi', choices=['a', 'b'], multiple=True))]
print(len(hs))
"#,
        );
        assert_eq!(said, "3\n");
        assert_eq!(
            notices.iter().filter(|n| n["t"] == "agent.request").count(),
            3
        );
        let (said, notices) = k.noted(
            PRIMARY,
            id + 1,
            r#"
import outrig
print(runtime.questions.pending())
ds = [await runtime.questions.receive() for _ in range(3)]
print([d.sender for d in ds], ds[0].chain)
try: await ds[1].answer(choices=['missing'])
except ValueError: print('invalid stays open')
await ds[0].answer(text='hello')
await ds[1].answer(outrig.Answer(choices=['b'], by='forged'))
await ds[2].answer(choices=['b', 'a'])
"#,
        );
        assert!(said.contains("invalid stays open"), "{said}");
        assert!(said.contains(&format!("('{child}',)")), "{said}");
        assert_eq!(
            notices.iter().filter(|n| n["t"] == "agent.ended").count(),
            3
        );
        let (said, _) = k.noted(
            child,
            id + 2,
            r#"
for h in hs:
    a = await h
    print(a.choices, a.text, a.by, a.chain)
"#,
        );
        assert_eq!(
            said,
            format!(
                "[] hello primary ['{child}']\n['b'] None primary ['{child}']\n['a', 'b'] None primary ['{child}']\n"
            )
        );
    }
}

#[test]
fn question_names_cross_unobserved_child_and_forwarded_requests() {
    let mut k = Interpreter::start();
    k.output(
        1,
        "import __main__ as engine; import outrig; engine._observing = False",
    );
    k.spawn_as(2, "w = await runtime.spawn('w', prompt='p')", "c1");
    k.spawn_as(3, "r = await runtime.spawn('r', prompt='p', requests={'q': (outrig.Question, outrig.Answer)})", "c2");
    let (_, notices) = k.noted(
        "c1",
        4,
        "import outrig; h = runtime.ask(outrig.Question('pick', name='Target branch / 🦀'))",
    );
    let asked = notice(&notices, "agent.request");
    assert_eq!(asked["question_name"], "Target branch / 🦀");
    assert!(asked["body"].is_null());
    let (_, notices) = k.noted(PRIMARY, 5,
        "d = await runtime.questions.receive(); relay = asyncio.create_task(d.forward(r.channels['q'])); await asyncio.sleep(0)");
    assert_eq!(
        notice(&notices, "agent.question.forwarded")["question_name"],
        "Target branch / 🦀"
    );
}

#[test]
fn child_questions_forward_decline_cancel_and_close() {
    let mut k = Interpreter::start();
    k.output(1, "import outrig");
    k.spawn_as(2, "w = await runtime.spawn('w', prompt='p')", "c1");
    k.spawn_as(3, "r = await runtime.spawn('r', prompt='p', requests={'q': (outrig.Question, outrig.Answer)})", "c2");
    k.noted(
        "c1",
        4,
        "import outrig; h = runtime.ask(outrig.Question('pick', choices=['a']))",
    );
    let (_, notices) = k.noted(PRIMARY, 5, "d = await runtime.questions.receive(); relay = asyncio.create_task(d.forward(r.channels['q'])); await asyncio.sleep(0)");
    let hop = notice(&notices, "agent.question.forwarded");
    assert_eq!(hop["target"], "c2");
    assert_eq!(hop["chain"], json!(["c1", "primary"]));
    k.noted("c2", 6, "import outrig; d = await runtime.channels['q'].receive(); await d.reply(outrig.Answer(choices=['a'], by='c2'))");
    k.noted(PRIMARY, 7, "await relay");
    assert_eq!(
        k.noted("c1", 8, "a = await h; print(a.choices, a.by, a.chain)")
            .0,
        "['a'] c2 ['c1', 'primary']\n"
    );
    k.noted("c1", 9, "h = runtime.ask(outrig.Question('decline'))");
    k.noted(
        PRIMARY,
        10,
        "d = await runtime.questions.receive(); await d.decline()",
    );
    assert_eq!(
        k.noted(
            "c1",
            11,
            "try: await h\nexcept outrig.AgentRequestFailed as e: print(e)"
        )
        .0,
        "not relevant\n"
    );
    k.noted("c1", 12, "h = runtime.ask(outrig.Question('cancel'))");
    k.noted(PRIMARY, 13, "d = await runtime.questions.receive(); relay = asyncio.create_task(d.forward(r.channels['q'])); await asyncio.sleep(0)");
    k.noted("c1", 14, "h.cancel()");
    k.noted(PRIMARY, 15, "await relay");
    assert_eq!(
        k.noted("c2", 16, "print(runtime.channels['q'].pending())")
            .0,
        "0\n"
    );
    k.noted("c1", 20, "h = runtime.ask(outrig.Question('failure'))");
    k.noted(PRIMARY, 21, "d = await runtime.questions.receive(); relay = asyncio.create_task(d.forward(r.channels['q'])); await asyncio.sleep(0)");
    k.noted(
        "c2",
        22,
        "d = await runtime.channels['q'].receive(); await d.fail('not my field')",
    );
    k.noted(PRIMARY, 23, "await relay");
    assert_eq!(
        k.noted(
            "c1",
            24,
            "try: await h\nexcept outrig.AgentRequestFailed as e: print(e)"
        )
        .0,
        "not my field\n"
    );
    k.noted("c1", 25, "hs = [runtime.ask(outrig.Question(str(n))) for n in range(32)]\ntry: runtime.ask(outrig.Question('too many'))\nexcept outrig.AgentLimitReached: print('bounded')");
    k.noted("c1", 26, "for h in hs: h.cancel()");
    assert_eq!(
        k.noted(PRIMARY, 27, "print(runtime.questions.pending())").0,
        "0\n"
    );
    k.spawn_from("c1", 30, "g = await runtime.spawn('g', prompt='p')", "c3");
    k.noted(
        "c3",
        31,
        "import outrig; h = runtime.ask(outrig.Question('many hops'))",
    );
    k.noted("c1", 32, "d = await runtime.questions.receive(); relay = asyncio.create_task(d.escalate()); await asyncio.sleep(0)");
    k.noted(PRIMARY, 33, "d = await runtime.questions.receive(); relay = asyncio.create_task(d.forward(r.channels['q'])); await asyncio.sleep(0)");
    k.noted("c3", 34, "h.cancel()");
    k.noted("c1", 35, "await relay");
    k.noted(PRIMARY, 36, "await relay");
    assert_eq!(
        k.noted("c2", 37, "print(runtime.channels['q'].pending())")
            .0,
        "0\n"
    );
    assert_eq!(
        k.noted(
            "c3",
            38,
            "try: await h\nexcept outrig.RequestCancelled: print('withdrawn')"
        )
        .0,
        "withdrawn\n"
    );
    k.noted("c1", 17, "h = runtime.ask(outrig.Question('close'))");
    k.send(json!({"t": "end", "agent": "c1", "id": 18}));
    // The released asker's inbox entry is withdrawn even though its parent never received it.
    k.until("ended", Vec::new());
    assert_eq!(
        k.noted(PRIMARY, 19, "print(runtime.questions.pending())").0,
        "0\n"
    );
}

#[test]
fn child_question_settlements_are_bounded_before_they_commit() {
    for observing in [false, true] {
        let mut k = Interpreter::start();
        k.noted(
            PRIMARY,
            1,
            &format!(
                "import __main__ as engine; import outrig; engine._observing = {}",
                if observing { "True" } else { "False" }
            ),
        );
        k.spawn_as(2, "w = await runtime.spawn('w', prompt='p')", "c1");
        k.spawn_as(3, "expert = await runtime.spawn('e', prompt='p', requests={'q': (outrig.Question, outrig.Answer)})", "c2");
        k.noted(
            "c1",
            4,
            "import outrig; h = runtime.ask(outrig.Question('large answer'))",
        );
        let (said, notices) = k.noted(
            PRIMARY,
            5,
            r#"
d = await runtime.questions.receive()
for text in ['x' * (17 << 20), '\x00' * (1 << 20), 'é' * (1 << 20)]:
    try: await d.answer(text=text)
    except ValueError: print('too big')
print(d._work.state)
await d.answer(text='small answer')
"#,
        );
        assert_eq!(said, "too big\ntoo big\ntoo big\nreceived\n");
        assert_eq!(
            notices.iter().filter(|n| n["t"] == "agent.ended").count(),
            1
        );
        assert_eq!(
            k.noted("c1", 6, "print((await h).text)").0,
            "small answer\n"
        );
        k.noted(
            "c1",
            7,
            "h = runtime.ask(outrig.Question('delegated large answer'))",
        );
        k.noted(PRIMARY, 8, "d = await runtime.questions.receive(); relay = asyncio.create_task(d.forward(expert.channels['q'])); await asyncio.sleep(0)");
        k.noted("c2", 9, "import outrig; d = await runtime.channels['q'].receive(); await d.reply(outrig.Answer(text='x' * (17 << 20)))");
        k.noted(PRIMARY, 10, "await relay");
        assert_eq!(k.noted("c1", 11, "try: await h\nexcept outrig.AgentRequestFailed as e: print('question settlement' in str(e), h.status.reason)").0, "True failed\n");
    }
}

/// Release wins in the precise gap after construction but before registration. No new
/// request or terminal notice may then create a host-side obligation for a dead asker.
#[test]
fn child_question_registration_is_atomic_with_asker_release() {
    let mut k = Interpreter::start();
    k.spawn_as(1, "w = await runtime.spawn('w', prompt='p')", "c1");
    let (said, notices) = k.noted(
        PRIMARY,
        2,
        r#"
import __main__ as engine, threading, outrig
original = engine._ChildQuestion.__init__
def release_after_construction(work, route, sender, body, chain):
    original(work, route, sender, body, chain)
    releasing = threading.Thread(target=sender.end)
    releasing.start()
    releasing.join()
engine._ChildQuestion.__init__ = release_after_construction
try:
    h = engine._kernels['c1']._parent_questions.request(outrig.Question('too late'))
finally:
    engine._ChildQuestion.__init__ = original
print(runtime.questions.pending(), h.status.reason, h.id in engine._works)
try: h.result()
except outrig.AgentReleased: print('asker ended')
"#,
    );
    assert_eq!(said, "0 closed False\nasker ended\n");
    assert!(
        notices
            .iter()
            .all(|n| n["t"] != "agent.request" && n["t"] != "agent.ended"),
        "{notices:?}"
    );
}

#[test]
fn child_question_relays_preserve_cancellation_and_release() {
    let mut k = Interpreter::start();
    k.noted(PRIMARY, 1, "import outrig");
    k.spawn_as(2, "p = await runtime.spawn('p', prompt='p')", "c1");
    k.spawn_from("c1", 3, "g = await runtime.spawn('g', prompt='p')", "c2");
    k.spawn_as(4, "e = await runtime.spawn('e', prompt='p', requests={'q': (outrig.Question, outrig.Answer)})", "c3");
    for (i, reason, error) in [
        (0, "cancelled", "RequestCancelled"),
        (1, "released", "AgentReleased"),
    ] {
        let id = 10 + i * 10;
        k.noted(
            "c2",
            id,
            "import outrig; h = runtime.ask(outrig.Question('two relays'))",
        );
        k.noted("c1", id+1, "d = await runtime.questions.receive(); relay = asyncio.create_task(d.escalate()); await asyncio.sleep(0)");
        let (_, notices) = k.noted(PRIMARY, id+2, "d = await runtime.questions.receive(); relay = asyncio.create_task(d.forward(e.channels['q'])); await asyncio.sleep(0)");
        if reason == "cancelled" {
            let hop = notice(&notices, "agent.question.forwarded")["hop"].clone();
            k.send(json!({"t":"settle", "agent":"c3", "id":hop, "outcome":"cancelled", "message":"owner cancelled"}));
            k.until("agent.ended", Vec::new());
        } else {
            k.send(json!({"t":"end", "agent":"c3", "id":99}));
            k.until("ended", Vec::new());
        }
        k.noted(PRIMARY, id + 3, "await relay");
        k.noted("c1", id + 4, "await relay");
        assert_eq!(
            k.noted(
                "c2",
                id + 5,
                &format!("try: await h\nexcept outrig.{error}: print(h.status.reason)")
            )
            .0,
            format!("{reason}\n")
        );
    }
}

/// Forced provider/budget/limit/cancellation outcomes cannot ask the host to retry a smaller
/// diagnostic. Only their wire previews are bounded; the handle keeps its full typed error.
#[test]
fn child_question_forced_ends_bound_diagnostics_without_rejecting_settlement() {
    for observing in [false, true] {
        let mut k = Interpreter::start();
        k.noted(
            PRIMARY,
            1,
            &format!(
                "import __main__ as engine; import outrig; engine._observing = {}",
                if observing { "True" } else { "False" }
            ),
        );
        k.spawn_as(2, "w = await runtime.spawn('w', prompt='p')", "c1");
        k.noted(
            "c1",
            3,
            "import outrig; h = runtime.ask(outrig.Question('bounded preview'))",
        );
        let (said, notices) = k.noted(
            PRIMARY,
            4,
            r#"
d = await runtime.questions.receive()
preview = engine._agents.cut('diagnostic' * (1 << 17))
engine._settle_work(engine._kernels['primary'], d.id,
    {'outcome': 'failed', 'message': preview, 'cause': 'short cause'})
print(d._work.notice['message'] == preview)
"#,
        );
        assert_eq!(said, "True\n");
        assert_eq!(
            notices.iter().filter(|n| n["t"] == "agent.ended").count(),
            1
        );
        k.noted(
            "c1",
            5,
            "try: await h\nexcept outrig.AgentRequestFailed: pass",
        );
        for (i, (reason, error)) in [
            ("failed", "AgentRequestFailed"),
            ("cancelled", "RequestCancelled"),
            ("budget", "BudgetExhausted"),
            ("limit", "AgentLimitReached"),
        ]
        .iter()
        .enumerate()
        {
            let id = 10 + i as u64 * 10;
            k.noted(
                "c1",
                id,
                "import outrig; h = runtime.ask(outrig.Question('forced end'))",
            );
            // Exercise both already-received and still-unread questions. The latter must
            // leave the inbox even when the diagnostic needs truncation.
            let take = if i % 2 == 0 {
                "d = await runtime.questions.receive(); qid = d.id"
            } else {
                "qid = next(iter(runtime.questions._queue)).id"
            };
            let (said, notices) = k.noted(
                PRIMARY,
                id + 1,
                &format!(
                    r#"
{take}
message = '\x00' * (200 << 10)
cause = 'é"\n\\' * (200 << 10)
body = {{'outcome': '{reason}', 'message': message, 'cause': cause}}
engine._settle_work(engine._kernels['primary'], qid, body)
print(runtime.questions.pending(), qid in engine._works)
# A repeated host settlement must not reopen it or produce another terminal event.
engine._settle_work(engine._kernels['primary'], qid, body)
"#
                ),
            );
            assert_eq!(said, "0 False\n");
            let ends: Vec<_> = notices.iter().filter(|n| n["t"] == "agent.ended").collect();
            assert_eq!(ends.len(), 1, "{notices:?}");
            let terminal = ends[0];
            assert_eq!(terminal["outcome"], *reason);
            assert_eq!(terminal["received"], i % 2 == 0);
            assert!(
                terminal["message"]
                    .as_str()
                    .unwrap()
                    .contains("more characters")
            );
            assert!(
                terminal["cause"]
                    .as_str()
                    .unwrap()
                    .contains("more characters")
            );
            assert!(serde_json::to_vec(terminal).unwrap().len() < 16 * 1024);
            let (said, _) = k.noted(
                "c1",
                id + 2,
                &format!(
                    r#"
try:
    await h
except outrig.{error} as e:
    print(h.status.reason, len(str(e)), len(e.__cause__.message))
"#
                ),
            );
            // Limit errors add the endpoint description, but must retain the full diagnostic.
            let words: Vec<_> = said.split_whitespace().collect();
            assert_eq!(words[0], *reason);
            assert!(words[1].parse::<usize>().unwrap() >= 200 << 10, "{said}");
            assert_eq!(words[2].parse::<usize>().unwrap(), 4 * (200 << 10));
        }
    }
}

/// Plans read only acknowledged replies, and preflight failures never send a host request.
#[test]
fn plans_help_preflight_and_refused_host_writes() {
    let mut k = Interpreter::start();
    let help = k.output(1, "help(runtime.plans)");
    for text in [
        "create",
        "view",
        "512 KiB",
        "blocked",
        "in_progress",
        "host",
        "inert",
    ] {
        assert!(help.contains(text), "{text}: {help}");
    }
    assert!(!help.contains("[help cut at"), "{help}");
    let output = k.output(
        2,
        &py(r#"
        import outrig
        assert runtime.plans.view().revision == 0
        async def refused(operation):
            before = runtime.plans.view()
            try:
                await operation()
                raise AssertionError("expected refusal")
            except (ValueError, TypeError):
                assert runtime.plans.view() == before
        for item in [outrig.Item("x" * 513), outrig.Item("x", status="done"),
                     outrig.Item("x", status="blocked"), outrig.Item("x", status="cancelled"),
                     outrig.Item("x", description="é" * 513),
                     outrig.Item("x", reason="x" * 1025),
                     outrig.Item("x", criteria=["x" * 600, "x" * 425]),
                     outrig.Item("x", expected=["x"] * 9),
                     outrig.Item("x", expected=["x" * 513]),
                     outrig.Item("x", reported=[outrig.ReportedOutput("x", expected=0)]),
                     outrig.Item("x", id="mine")]:
            await refused(lambda: runtime.plans.create("invalid", items=[item]))
        await refused(lambda: runtime.plans.create("x", id=""))
        await refused(lambda: runtime.plans.create("x", id="é" * 257))
        await refused(lambda: runtime.plans.create("x" * 513))
        await refused(lambda: runtime.plans.create("x", items=["x"] * 65))
        await refused(lambda: runtime.plans.create("x", items=[outrig.Item("x" * 512,
            description="x" * 1024, reason="x" * 1024, criteria=["x" * 1024])] * 64))
        _CURRENT = runtime.plans._check_owner.__globals__["_CURRENT"]
        import types
        token = _CURRENT.set(types.SimpleNamespace(kernel=object()))
        try:
            try:
                await runtime.plans.create("wrong owner")
                assert False
            except TypeError as error:
                assert "owning agent" in str(error)
        finally:
            _CURRENT.reset(token)
        runtime._kernel.ended = True
        try:
            try:
                await runtime.plans.create("released")
                assert False
            except RuntimeError as error:
                assert "released" in str(error)
        finally:
            runtime._kernel.ended = False
        print("preflight ok")
    "#),
    );
    assert_eq!(output, "preflight ok\n");
    k.send(json!({"t":"exec", "agent":PRIMARY, "id":3,
        "src":"await refused(lambda: runtime.plans.create('host refusal'))"}));
    let request = k.recv();
    assert_eq!(request["t"], "agent.plan");
    k.send(
        json!({"t":"plan.written", "agent":PRIMARY, "id":request["id"], "error":"host refused"}),
    );
    let result = k.recv();
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(
        k.output(
            4,
            "print(runtime.plans.view().revision, runtime.plans.view().lists)"
        ),
        "0 ()\n"
    );
    k.open("c99");
    assert_eq!(
        k.output_in(
            "c99",
            5,
            "print(runtime.plans.view().revision, runtime.plans.view().lists)"
        ),
        "0 ()\n"
    );
}

/// The restore is a protocol operation, not source execution, and precedes kernel creation.
#[test]
fn continuation_restored_data_is_read_only_and_available_to_new_kernels() {
    let mut interpreter = Interpreter::start_without_kernel();
    interpreter.send(json!({
        "t": "continuation.restore", "agent": PRIMARY, "id": 1,
        "data": {"ticket": {"upload": "u-42"}, "answer": 42},
        "manifest": {"format": "fixture", "uncertainty": ["u-42"]},
    }));
    assert_eq!(
        interpreter.recv(),
        json!({"t": "restored", "agent": PRIMARY, "id": 1})
    );
    interpreter.open_on_main(PRIMARY);
    interpreter.output(
        2,
        &py(r#"
assert runtime.continuation.restored['ticket'] == {'upload': 'u-42'}
assert runtime.continuation.manifest['uncertainty'] == ['u-42']
assert 'ticket' not in globals()
assert 'answer' not in globals()
try:
    runtime.continuation.restored['answer'] = 0
except TypeError:
    pass
else:
    raise AssertionError('mapping was writable')
try:
    runtime.continuation.restored = {}
except AttributeError:
    pass
else:
    raise AssertionError('property was writable')
view = runtime.continuation.restored
runtime.continuation._settled('request-42', {'answer': 'yes'})
assert view['request-42'] == {'answer': 'yes'}
runtime.continuation.restored['ticket']['upload'] = 'local only'
"#),
    );
    interpreter.open("later");
    interpreter.output_in(
        "later",
        3,
        &py(r#"
assert runtime.continuation.restored['ticket']['upload'] == 'u-42'
assert runtime.continuation.manifest['format'] == 'fixture'
"#),
    );
}

#[test]
fn continuation_restored_data_is_empty_without_a_resume() {
    let mut interpreter = Interpreter::start();
    interpreter.output(
        1,
        &py(r#"
assert dict(runtime.continuation.restored) == {}
assert runtime.continuation.manifest is None
"#),
    );
}

/// A close before the late holder attaches has the same result as an ordinary close.
/// The constructor and registration hooks force both sides of the installation boundary;
/// no timing assumption is needed to let the reader thread win.
#[test]
fn restored_outbound_close_is_atomic_with_attachment() {
    let mut k = Interpreter::start();
    let (said, notices) = k.noted(
        PRIMARY,
        1,
        r#"
import __main__ as engine, threading, outrig
from outrig import schema
kernel = engine._kernels['primary']
next_id = 90000
for state in ('waiting', 'uncertain', 'uncertain_withdrawal'):
    for boundary in ('before', 'constructed', 'installed'):
        next_id += 1
        endpoint = engine._Outbound('saved', schema._JSON, schema._JSON, 3, 'wake', '')
        endpoint._kernel, endpoint._claimant = kernel, kernel.agent
        kernel.externals['saved'] = endpoint
        endpoint._restored_descriptor = {'outstanding': [
            {'request': next_id, 'state': state}]}
        def close():
            endpoint._close('original close')
        def close_on_reader():
            reader = threading.Thread(target=close)
            reader.start()
            reader.join(5)
            assert not reader.is_alive(), 'close deadlocked with attachment'
        original_init = engine._Sent.__init__
        if boundary == 'before':
            close_on_reader()
        elif boundary == 'constructed':
            def construct(work, *args, **kwargs):
                original_init(work, *args, **kwargs)
                close_on_reader()
            engine._Sent.__init__ = construct
        else:
            class CloseAfterInstallation:
                def __init__(self):
                    self.lock = threading.Lock()
                    self.once = True
                def __enter__(self):
                    self.lock.acquire()
                def __exit__(self, *exc):
                    once, self.once = self.once, False
                    self.lock.release()
                    if once:
                        close_on_reader()
            endpoint._lock = CloseAfterInstallation()
        try:
            endpoint._attach()
        finally:
            engine._Sent.__init__ = original_init
        handle = endpoint._restored_handles[str(next_id)]
        assert handle.status.reason == 'cancelled', (state, boundary, handle.status)
        assert not endpoint._open and next_id not in engine._works, (state, boundary)
        assert endpoint._counts()['restored'] == [next_id]
        result = runtime.continuation.restored[str(next_id)]
        assert result['outcome'] == 'cancelled' and 'original close' in result['error']
        try:
            await handle
        except outrig.RequestCancelled as error:
            assert 'original close' in str(error)
        else:
            assert False, 'closed restored handle returned a reply'
        # Reattachment and another close do not replay or settle anything twice.
        endpoint._close('later reason')
        endpoint._attach()
        assert endpoint._restored_handles[str(next_id)] is handle
        print(state, boundary, handle.status.reason)
"#,
    );
    assert_eq!(said.lines().count(), 9, "{said}");
    let ends: Vec<_> = notices
        .iter()
        .filter(|n| n["t"] == "channel.ended")
        .collect();
    assert_eq!(ends.len(), 9, "{notices:?}");
    for ended in ends {
        assert_eq!(ended["outcome"], "cancelled");
        assert_eq!(ended["by"], "peer");
        assert_eq!(ended["received"], true);
        assert_eq!(
            ended["message"],
            "the channel's far end closed it: original close"
        );
    }
    assert!(
        notices.iter().all(|n| n["t"] != "channel.request"
            && n["t"] != "channel.withdraw"
            && n["t"] != "channel.resolve"),
        "{notices:?}"
    );
}

/// Local result/readiness must precede the host's terminal notice. An observation in that
/// gap may overtake the terminal, but consumes readiness exactly once and retains the result.
#[test]
fn restored_outbound_result_publication_precedes_terminal() {
    let mut k = Interpreter::start();
    let (said, notices) = k.noted(
        PRIMARY,
        1,
        r#"
import __main__ as engine, outrig
from outrig import schema
kernel = engine._kernels['primary']
endpoint = engine._Outbound('saved', schema._JSON, schema._JSON, 3, 'wake', '')
endpoint._kernel, endpoint._claimant = kernel, kernel.agent
kernel.externals['saved'] = endpoint
endpoint._restored_descriptor = {'outstanding': [
    {'request': 91000 + i, 'state': 'waiting'} for i in range(3)]}
endpoint._attach()
original_notify = engine._notify
original_publish = engine._Continuation._settled
terminals = set()
def notify(message):
    if message['t'] == 'channel.ended':
        request = message['request']
        assert str(request) in runtime.continuation.restored
        assert request in endpoint._question_unread
        assert not endpoint._restored_handles[str(request)]._work.future.done()
        # Force the observer to win exactly before the terminal is sent, without a sleep.
        result = runtime.continuation.restored[str(request)]
        assert request not in endpoint._question_unread
        assert runtime.continuation.restored[str(request)] == result
        sent = original_notify(message)
        assert sent
        terminals.add(request)
        return sent
    return original_notify(message)
def publish(continuation, key, value):
    assert int(key) not in terminals, 'terminal exposed before local result'
    assert int(key) in endpoint._question_unread, 'result exposed before observation enabled'
    return original_publish(continuation, key, value)
engine._notify = notify
engine._Continuation._settled = publish
try:
    endpoint._restored_handles['91000']._work.end(None, value={'reply': 'accepted'})
    endpoint._restored_handles['91001']._work.end('failed', error=outrig.AgentRequestFailed('no'))
    endpoint._close('closed')
finally:
    engine._notify = original_notify
    engine._Continuation._settled = original_publish
assert not endpoint._open
for request in range(91000, 91003):
    result = runtime.continuation.restored[str(request)]
    assert request not in endpoint._question_unread
    # Repeated reads retain the data without a second observation.
    assert runtime.continuation.restored[str(request)] == result
assert not endpoint._question_unread
print('readiness, result, observation, terminal')
"#,
    );
    assert_eq!(said, "readiness, result, observation, terminal\n");
    let lifecycle: Vec<_> = notices
        .iter()
        .filter(|n| n["t"] == "channel.ended" || n["t"] == "channel.observed")
        .map(|n| (n["t"].as_str().unwrap(), n["request"].as_u64().unwrap()))
        .collect();
    assert_eq!(
        lifecycle,
        vec![
            ("channel.observed", 91000),
            ("channel.ended", 91000),
            ("channel.observed", 91001),
            ("channel.ended", 91001),
            ("channel.observed", 91002),
            ("channel.ended", 91002),
        ]
    );
}

#[test]
fn restored_outbound_closed_before_any_kernel_opens() {
    let mut k = Interpreter::start_without_kernel();
    k.send(
        json!({"t": "channels", "agent": PRIMARY, "id": 1, "channels": [{
            "name": "saved", "kind": "request", "direction": "outbound",
            "receives": "json", "sends": "json", "bound": 3, "wake": "wake",
            "restored": {"outstanding": [{"request": 92000, "state": "waiting"}]}
        }]}),
    );
    let declared = k.recv();
    assert_eq!(declared["t"], "declared", "{declared}");
    assert!(declared["error"].is_null(), "{declared}");
    // Reader-thread order guarantees close is recorded before it starts opening the holder.
    k.send(json!({"t": "channel.close", "channel": "saved", "reason": "before holder"}));
    k.send(json!({"t": "open", "agent": PRIMARY, "main": true}));
    assert_eq!(k.recv()["t"], "channel.attached");
    let ended = k.recv();
    assert_eq!(ended["t"], "channel.ended", "{ended}");
    assert_eq!(ended["request"], 92000);
    assert_eq!(ended["outcome"], "cancelled");
    assert_eq!(ended["by"], "peer");
    assert_eq!(
        ended["message"],
        "the channel's far end closed it: before holder"
    );
    assert_eq!(k.recv()["t"], "channel.ready");
    assert_eq!(k.recv()["t"], "ready");
    let (said, notices) = k.noted(
        PRIMARY,
        2,
        r#"
import __main__ as engine, outrig
endpoint = runtime.channels['saved']
handle = endpoint._restored_handles['92000']
assert not endpoint._open and 92000 not in engine._works
try:
    await handle
except outrig.RequestCancelled:
    print(runtime.continuation.restored['92000']['outcome'])
else:
    assert False, 'late attachment reopened a closed request'
assert not endpoint._question_unread
"#,
    );
    assert_eq!(said, "cancelled\n");
    assert_eq!(
        notices
            .iter()
            .filter(|n| n["t"] == "channel.observed")
            .count(),
        1
    );
    assert!(notices.iter().all(|n| n["t"] != "channel.request"));
}

/// A restored result is disposed with its holder, not transferred to a successor. The
/// publication hook also covers a settlement racing release after it marked ended.
#[test]
fn restored_outbound_release_does_not_reopen_or_transfer_results() {
    let mut k = Interpreter::start();
    k.open("successor");
    let (said, notices) = k.noted(
        PRIMARY,
        1,
        r#"
import __main__ as engine, outrig
from outrig import schema
kernel = engine._kernels['primary']
successor = engine._kernels['successor']
for request, scenario in enumerate(('accepted_unread', 'waiting', 'publishing'), 93000):
    endpoint = engine._Outbound('saved', schema._JSON, schema._JSON, 3, 'wake', '')
    endpoint._kernel, endpoint._claimant = kernel, kernel.agent
    kernel.externals['saved'] = endpoint
    endpoint._restored_descriptor = {'outstanding': [{'request': request, 'state': 'waiting'}]}
    endpoint._attach()
    handle = endpoint._restored_handles[str(request)]
    work = handle._work
    if scenario == 'accepted_unread':
        work.end(None, value={'answer': scenario})
        assert request in endpoint._question_unread
    elif scenario == 'publishing':
        original_settled = engine._RequestChannel.settled
        def release_before_publication(channel, ending):
            original_settled(channel, ending)
            assert channel is endpoint and ending is work
            endpoint._drop('holder released while publishing')
        engine._RequestChannel.settled = release_before_publication
        try:
            work.end(None, value={'answer': scenario})
        finally:
            engine._RequestChannel.settled = original_settled
    endpoint._drop('holder released')
    assert not endpoint._open and request not in engine._works
    assert not endpoint._question_unread and not endpoint._restored_handles
    assert not endpoint._restored_descriptor['outstanding']
    assert endpoint.pending() == 0 and endpoint._counts()['pending'] == 0
    assert 'restored' not in endpoint._counts()
    if scenario == 'waiting':
        try:
            await handle
        except outrig.AgentReleased:
            assert handle.status.reason == 'released'
        else:
            assert False, 'release did not end the old handle'
    else:
        assert (await handle)['answer'] == scenario
    endpoint._released()
    endpoint._kernel, endpoint._claimant = successor, successor.agent
    successor.externals['saved'] = endpoint
    endpoint._attach()
    endpoint._attach()
    assert not endpoint._open and not endpoint._restored_handles
    assert not endpoint._question_unread and endpoint._counts()['pending'] == 0
    assert str(request) not in successor.runtime.continuation.restored
    print(scenario, 'disposed')
# Non-restored question endpoints keep their ordinary release semantics.
questions = engine._Outbound('__questions', schema._JSON, schema._JSON, 3, 'wake', '')
questions._kernel, questions._claimant = kernel, kernel.agent
ordinary = engine._Sent(questions, kernel)
questions._open[ordinary.id] = ordinary
engine._works[ordinary.id] = ordinary
questions._drop('ordinary holder released')
assert ordinary.reason == 'released'
assert questions._question_unread == {ordinary.id}
assert questions._counts()['delivered'] == 1
print('ordinary question unchanged')
"#,
    );
    assert_eq!(
        said,
        "accepted_unread disposed\nwaiting disposed\npublishing disposed\nordinary question unchanged\n"
    );
    let ends: Vec<_> = notices
        .iter()
        .filter(|n| n["t"] == "channel.ended")
        .collect();
    assert_eq!(ends.len(), 4, "{notices:?}");
    assert_eq!(ends[0]["outcome"], "accepted");
    assert_eq!(ends[1]["outcome"], "released");
    assert_eq!(ends[2]["outcome"], "accepted");
    assert_eq!(ends[3]["outcome"], "released");
    assert!(
        notices.iter().all(|n| n["t"] != "channel.request"
            && n["t"] != "channel.withdraw"
            && n["t"] != "channel.resolve"),
        "{notices:?}"
    );
}

#[test]
fn restored_outbound_released_result_ids_are_not_reused() {
    // Either namespace may hold the largest disposed ID.
    for (request, item) in [(1_000_020, 1_000_010), (1_000_010, 1_000_020)] {
        let mut k = Interpreter::start_without_kernel();
        k.send(
            json!({"t": "channels", "agent": PRIMARY, "id": 1, "channels": [{
                "name": "saved", "kind": "request", "direction": "outbound",
                "receives": "json", "sends": "json", "bound": 3, "wake": "wake",
                "restored": {"released_results": [{
                    "request": request, "item": item, "agent": "old-holder",
                    "outcome": "accepted", "reference": null, "disposition": "released_unobserved"
                }]}
            }]}),
        );
        let declared = k.recv();
        assert_eq!(declared["t"], "declared", "{declared}");
        assert!(declared["error"].is_null(), "{declared}");
        k.send(json!({"t": "open", "agent": PRIMARY, "main": true}));
        assert_eq!(k.recv()["t"], "channel.attached");
        assert_eq!(k.recv()["t"], "ready");
        assert_eq!(
            k.output(
                2,
                r#"
import __main__ as engine
endpoint = runtime.channels['saved']
assert not endpoint._restored_handles and not endpoint._open
assert not endpoint._question_unread and endpoint._counts()['pending'] == 0
print(next(engine._ids) > 1000020)
"#
            ),
            "True\n"
        );
    }
}

/// Release must flush the actual accepted terminal even after end() has left _open. Gate
/// the publisher at both sides of value publication while another thread ends its holder.
#[test]
fn restored_outbound_release_flushes_actual_terminal_before_detach() {
    let mut k = Interpreter::start();
    k.open("holder_entry");
    k.open("holder_before");
    k.open("holder_after");
    k.open("holder_retry");
    k.open("holder_uncertain");
    k.open("successor");
    let (said, notices) = k.noted(
        PRIMARY,
        1,
        r#"
import __main__ as engine, threading
from outrig import schema
successor = engine._kernels['successor']
for request, boundary in enumerate(('entry', 'before', 'after', 'retry', 'uncertain'), 94000):
    holder = engine._kernels['holder_' + boundary]
    endpoint = engine._Outbound('saved', schema._JSON, schema._JSON, 3, 'wake', '')
    endpoint._kernel, endpoint._claimant = holder, holder.agent
    holder.externals['saved'] = endpoint
    endpoint._restored_descriptor = {'outstanding': [{'request': request, 'state': 'waiting'}]}
    endpoint._attach()
    work = endpoint._restored_handles[str(request)]._work
    reached, resume = threading.Event(), threading.Event()
    failures, lifecycle, failed_notices = [], [], []
    original_outbound_settled = engine._Outbound.settled
    original_settled = engine._RequestChannel.settled
    original_tell = engine._Sent.tell
    original_unclaim, original_notify = engine._unclaim, engine._notify
    def gate():
        reached.set()
        assert resume.wait(5), 'publisher never resumed'
    def outbound_settled(channel, ending):
        if ending is work and boundary == 'entry':
            gate()
        return original_outbound_settled(channel, ending)
    def settled(channel, ending):
        original_settled(channel, ending)
        if ending is work and boundary == 'before':
            gate()
    def tell(ending):
        if ending is work and boundary == 'after':
            gate()
        result = original_tell(ending)
        if ending is work and boundary in ('retry', 'uncertain'):
            assert not work._terminal_done and engine._works.get(request) is work
            gate()
        return result
    def notify(message):
        if (message['t'] == 'channel.ended' and message['request'] == request
                and boundary in ('retry', 'uncertain') and not failed_notices):
            failed_notices.append(message.copy())
            return False if boundary == 'retry' else None
        sent = original_notify(message)
        if message['t'] in ('channel.ended', 'channel.detached', 'channel.attached'):
            assert sent
            lifecycle.append(message.copy())
        return sent
    def unclaim(endpoints):
        # Kernel.end must have flushed Accepted before relinquishing ownership, not only
        # before the later detached notice happens to be written.
        assert len(lifecycle) == 1, lifecycle
        assert lifecycle[0]['t'] == 'channel.ended'
        assert lifecycle[0]['outcome'] == 'accepted'
        assert lifecycle[0]['request'] == request
        assert endpoint._claimant == holder.agent
        assert not endpoint._open and not endpoint._restored_handles
        assert not endpoint._question_unread
        original_unclaim(endpoints)
    def publish():
        try:
            assert work.end(None, value={'answer': boundary})
        except BaseException as error:
            failures.append(error)
    engine._Outbound.settled = outbound_settled
    engine._RequestChannel.settled, engine._Sent.tell = settled, tell
    engine._unclaim, engine._notify = unclaim, notify
    publisher = threading.Thread(target=publish)
    publisher.start()
    try:
        assert reached.wait(5), 'publisher never reached boundary'
        assert work.state == 'accepted'
        assert (request in endpoint._open) == (boundary == 'entry')
        assert (str(request) in holder.runtime.continuation.restored) == (
            boundary not in ('entry', 'before'))
        holder.end()
        holder.thread.join(5)
        assert not holder.thread.is_alive()
        assert endpoint._kernel is None and endpoint._claimant is None
        assert not endpoint._restored_handles and not endpoint._question_unread
        assert not endpoint._restored_descriptor['outstanding']
        assert [(m['t'], m.get('outcome')) for m in lifecycle] == [
            ('channel.ended', 'accepted'), ('channel.detached', None)]
        # Attach the successor while the original publisher is still paused.
        endpoint._kernel, endpoint._claimant = successor, successor.agent
        successor.externals['saved'] = endpoint
        engine._notify(endpoint._said())
        endpoint._attach()
        assert not endpoint._open and not endpoint._restored_handles
        assert not endpoint._question_unread
        resume.set()
        publisher.join(5)
        assert not publisher.is_alive() and not failures, failures
        assert work.state == 'accepted' and work.value == {'answer': boundary}
        assert not endpoint._open and request not in engine._works
        assert not endpoint._restored_handles and not endpoint._question_unread
        assert endpoint._counts()['pending'] == 0
        assert str(request) not in successor.runtime.continuation.restored
        assert [m['t'] for m in lifecycle] == [
            'channel.ended', 'channel.detached', 'channel.attached'], lifecycle
        assert len(failed_notices) == (boundary in ('retry', 'uncertain'))
        print(boundary, 'accepted before unclaim and detach')
    finally:
        resume.set()
        publisher.join(5)
        engine._Outbound.settled = original_outbound_settled
        engine._RequestChannel.settled, engine._Sent.tell = original_settled, original_tell
        engine._unclaim, engine._notify = original_unclaim, original_notify
"#,
    );
    assert_eq!(
        said,
        "entry accepted before unclaim and detach\nbefore accepted before unclaim and detach\nafter accepted before unclaim and detach\nretry accepted before unclaim and detach\nuncertain accepted before unclaim and detach\n"
    );
    let lifecycle: Vec<_> = notices
        .iter()
        .filter(|n| {
            matches!(
                n["t"].as_str(),
                Some("channel.ended" | "channel.detached" | "channel.attached")
            )
        })
        .map(|n| {
            (
                n["t"].as_str().unwrap(),
                n["agent"].as_str().unwrap(),
                n["outcome"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        lifecycle,
        vec![
            ("channel.ended", "holder_entry", Some("accepted")),
            ("channel.detached", "holder_entry", None),
            ("channel.attached", "successor", None),
            ("channel.ended", "holder_before", Some("accepted")),
            ("channel.detached", "holder_before", None),
            ("channel.attached", "successor", None),
            ("channel.ended", "holder_after", Some("accepted")),
            ("channel.detached", "holder_after", None),
            ("channel.attached", "successor", None),
            ("channel.ended", "holder_retry", Some("accepted")),
            ("channel.detached", "holder_retry", None),
            ("channel.attached", "successor", None),
            ("channel.ended", "holder_uncertain", Some("accepted")),
            ("channel.detached", "holder_uncertain", None),
            ("channel.attached", "successor", None),
        ]
    );
    assert!(
        notices.iter().all(|n| n["t"] != "channel.request"
            && n["t"] != "channel.withdraw"
            && n["t"] != "channel.resolve"),
        "{notices:?}"
    );
}

/// A saved receipt is only a redelivery identity, not a bodyless request of the new holder.
/// Closing before or after restoring that identity creates no work or terminal notice.
#[test]
fn restored_inbound_receipts_close_without_fabricating_bodyless_work() {
    let mut k = Interpreter::start();
    let (said, notices) = k.noted(
        PRIMARY,
        1,
        r#"
import __main__ as engine, threading
from outrig import schema
for request, boundary in enumerate(('before', 'after'), 95000):
    endpoint = engine._Inbound('saved', schema._JSON, schema._JSON, 3, 'wake', '')
    item = 'durable-' + boundary
    endpoint._restored_descriptor = {'received': [{
        'request': request, 'item': item, 'reference': 'backend-' + boundary}]}
    def close_on_reader():
        reader = threading.Thread(target=lambda: endpoint._close('first close'))
        reader.start()
        reader.join(5)
        assert not reader.is_alive(), 'close deadlocked with receipt restoration'
    original_init = engine._Asked.__init__
    def no_bodyless_work(*args, **kwargs):
        raise AssertionError('a receipt must not fabricate request work')
    engine._Asked.__init__ = no_bodyless_work
    try:
        if boundary == 'before':
            close_on_reader()
        endpoint._restore_received()
        endpoint._attach()
        if boundary == 'after':
            close_on_reader()
        endpoint._close('later close')
        endpoint._restore_received()
        endpoint._attach()
        assert endpoint.awaiting_redelivery == (item,)
        assert endpoint._awaiting_redelivery[item]['delivery']['id'] == request
        assert endpoint._awaiting_redelivery[item]['reference'] == 'backend-' + boundary
        assert not endpoint._restored_handles and not endpoint._open
        assert request not in engine._works
        assert not endpoint._queue and endpoint.pending() == 0
        try:
            endpoint._ask({'body': 'arrives after close'}, 'backend', item, None, None,
                          work_id=request)
        except engine._Refused as error:
            assert error.code == 'closed'
        else:
            raise AssertionError('closed endpoint accepted redelivery')
    finally:
        engine._Asked.__init__ = original_init
    print(boundary, 'closed without inventing work')
"#,
    );
    assert_eq!(
        said,
        "before closed without inventing work\nafter closed without inventing work\n"
    );
    assert!(
        notices.iter().all(|notice| !matches!(
            notice["t"].as_str(),
            Some("agent.ended" | "agent.request" | "agent.received" | "channel.request")
        )),
        "{notices:?}"
    );
}

#[test]
fn persistent_function_options_and_introspection_are_checked() {
    let mut k = Interpreter::start();
    let source = py(r#"
        import inspect, outrig
        for option in (1, 2, None, 'yes'):
            try:
                outrig.agent(persistent=option)
            except TypeError:
                print('not a bool')
        try:
            class A(outrig.Agent):
                'An agent'
                @outrig.agent(persistent=True)
                async def f(self, n: int) -> int:
                    'A method'
        except TypeError as e:
            print('not agent-class methods' in str(e))
        @outrig.agent(persistent=True)
        async def f(n: int = 3) -> int:
            'A function'
        print(inspect.signature(f), inspect.iscoroutinefunction(f), f.__name__)
        print('resident child' in f.__doc__, 'body is never run' in f.__doc__)
        await f.release()
        async with f as same:
            print(same is f)
    "#);
    assert_eq!(
        k.output(1, &source),
        "not a bool\nnot a bool\nnot a bool\nnot a bool\nTrue\n(n: int = 3) -> int False f\nTrue True\nTrue\n"
    );
}

/// Release includes a launch still waiting on the host. Cancelling a release waiter never
/// abandons the release, and admission stays closed until that release is acknowledged.
#[test]
fn persistent_release_during_launch_is_shared_and_shielded() {
    let mut k = Interpreter::start();
    k.output(
        1,
        &ADD.replace("@outrig.agent", "@outrig.agent(persistent=True)"),
    );
    let (_, asked) = k.calling(2, "h = add([1])");
    let (said, notices) = k.noted(
        PRIMARY,
        3,
        &py(r#"
        releasing = asyncio.create_task(add.release())
        await asyncio.sleep(0)
        releasing.cancel()
        try:
            await releasing
        except asyncio.CancelledError:
            print('wait cancelled')
        try:
            await add([2])
        except outrig.AgentReleased:
            print('admission closed')
    "#),
    );
    assert_eq!(said, "wait cancelled\nadmission closed\n");
    assert!(
        notices.is_empty(),
        "still waiting on the spawn: {notices:?}"
    );
    k.opened(json!({
        "t": "open", "agent": "c1", "main": false,
        "child": {"kind": "work", "spawn": asked["id"], "requests_max": 4},
    }));
    k.send(json!({
        "t": "spawned", "agent": PRIMARY, "id": asked["id"], "child": "c1", "requests_max": 4,
    }));
    let (before, release) = k.until("agent.release", Vec::new());
    assert!(
        before.iter().all(|line| line["t"] != "agent.request"),
        "{before:?}"
    );
    assert_eq!(release["children"], json!(["c1"]));
    k.send(json!({"t": "end", "agent": "c1", "id": 900}));
    k.until("ended", Vec::new());
    k.send(json!({"t": "child", "agent": PRIMARY, "id": 0, "child": "c1", "state": "released"}));
    k.send(json!({"t": "released", "agent": PRIMARY, "id": release["id"], "error": null}));
    let (said, notices) = k.noted(
        PRIMARY,
        4,
        &py(r#"
        await add.release()
        try:
            await h
        except outrig.AgentReleased:
            print('released')
        print(len(__import__('__main__')._kernels['primary'].resident_functions))
    "#),
    );
    assert_eq!(said, "released\n0\n");
    assert!(
        notices
            .iter()
            .all(|line| line["t"] != "agent.spawn" && line["t"] != "agent.request")
    );
    let (_, fresh) = k.calling(5, "new = add([3])");
    assert_eq!(fresh["name"], "add");
}
