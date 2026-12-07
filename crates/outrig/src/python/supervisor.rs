//! The process holding a session's bindings, on the host: started, spoken to, and stopped with
//! everything it started.
//!
//! One process holds every binding of a session, each a library the operator chose, and a
//! library may start programs of its own -- GitPython runs `git` for nearly every call, and `git`
//! may run hooks. The property this module exists for is that the process stops, with everything
//! it started: at shutdown, and when the owner is killed with no chance to clean up. `Drop` does
//! not run on `SIGKILL`, so the tie is the operating system's (`lifecycle.md`), and four
//! mechanisms stack up:
//!
//! - **A process group of its own.** The process is started with `process_group(0)`, so it leads
//!   a group whose id is its pid. Every signal sent here goes to the group, which is what reaches
//!   the programs the libraries started and not only the process. The built-in host-exec plugin
//!   tracks separate per-call groups for signal cleanup. On hard stop, the owner freezes the
//!   binding group, discovers its descendant groups, and kills those before the binding. The
//!   binding publishes active group IDs in a host-only journal, so the hard stop also reaches
//!   commands whose leader has exited. Its own group keeps a terminal's Ctrl-C from reaching it.
//! - **A parent-death signal.** `PR_SET_PDEATHSIG` delivers `SIGHUP` to the process when its
//!   parent dies, and its handler stops its group. prctl(2) means the *thread* that created the
//!   process, so every such process is forked from one process-global thread started on first
//!   use: a tokio blocking-pool thread exits after an idle timeout, a current-thread runtime has
//!   no second thread at all, and either way a thread that quits early would signal a process
//!   whose owner is alive. The spawn runs under the async caller's runtime handle, so the child's
//!   pipes and exit are driven by the caller's runtime as usual: a [`Process`] lives on the
//!   runtime that started it, as an `Owned` does.
//! - **The signal starts blocked.** Between `prctl` and the handler Python installs, a death
//!   would end the process by the signal's default action with nothing to stop its group. The
//!   pre-exec hook blocks `SIGHUP` first; the mask survives `exec`, so the signal stays pending
//!   until `binding.py`'s `main` unblocks it with the handler in place.
//! - **A parent check.** A death between `fork` and `prctl` is never signaled: the child is
//!   already an orphan, reparented to init or a subreaper. The hook compares `getppid()` with the
//!   owner's pid captured before the spawn and exits with status 3 when they differ.
//!
//! The process also treats end of input on stdin like the signal: the owner's death closes the
//! pipe, so a process whose signal was somehow lost still stops its group. Nothing here does
//! anything for that beyond holding stdin open until the queue's last sender is dropped.
//!
//! [`Process::stop`] is the orderly path: `SIGTERM` to the group, a grace, `SIGKILL` to the
//! group, the process reaped, and a report of whether the group is proven empty.
//!
//! A host program (`program.rs`) is the other supervised child: [`supervise`] and
//! [`spawn_supervised`] start it with the same group, signal and check, and its bootstrap plays
//! `binding.py`'s part in unblocking the signal and acting on it.
//!
//! A dropped session or cancelled stop cannot wait for Python's signal handler: `Supervised`'s
//! hard stop freezes a host-exec binding before scanning `/proc` for its descendant groups.
//! The binding's atomically replaced group journal also reaches a command whose leader has exited.
//!
//! [`crate::process::Cmd::spawn_owned`] is not used: `Cmd` takes a `&'static str` program and
//! has no pre-exec hook, and the child is signaled as a group, which `process.rs` deliberately
//! never does for the children sharing the owner's group. This is the second exception to that
//! module's rule, beside `spawn_stdio`, and keeps its promise the same way: dropping a
//! [`Process`] sends `SIGKILL` to its group before the drop returns.
//!
//! # What `group_empty` proves
//!
//! Only `kill(-pgid, 0)` failing with `ESRCH` proves the group empty. Success proves nothing: a
//! zombie is still a member until its parent reaps it, so a program a library started and did
//! not wait for stays in the group until init reaps it after the process is gone -- milliseconds
//! on a host whose PID 1 reaps orphans, and never on one that does not, where the report says
//! not proven rather than guess. A descendant that called `setsid` left the group and is outside
//! everything here.

use std::collections::{BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fmt::{self, Write as _};
use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError, mpsc as std_mpsc};
use std::time::Duration;

use nix::errno::Errno;
use nix::sys::prctl::set_pdeathsig;
use nix::sys::signal::{SigSet, SigmaskHow, Signal, kill, sigprocmask};
use nix::unistd::{Pid, getpid, getppid};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::host::{STDERR_LINE_MAX, STDERR_TAIL_LINES, next_line};
use crate::error::{OutrigError, Result};
use crate::supervise::{Debt, Owed, owe};

/// The binding program as the selected Python's `-c` argument: `build.rs` stages its source compressed
/// behind a one-line bootstrap that runs it.
pub(crate) const PROGRAM: &str = include_str!(concat!(env!("OUT_DIR"), "/binding.bootstrap"));
/// The grace a session's shutdown gives the bindings' group between `SIGTERM` and `SIGKILL`: the
/// time `host.rs` gives the interpreter's exec client to exit. `lifecycle.md` counts it after
/// the drain deadline rather than against it, which is the caller's to do.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(5);
/// How long the process has to report ready, every factory included.
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest protocol line the process writes: one 512 KiB part of a frame, base64-encoded, in
/// its JSON line, stays under 1 MiB. A longer line is discarded with a warning, as `host.rs`
/// discards one from the interpreter.
const LINE_MAX: usize = 1 << 20;
/// How much of a line that is not a message a diagnostic quotes.
const QUOTED: usize = 200;
/// Lines queued from the process before its reader waits.
const QUEUE: usize = 64;
/// Lines queued for the process's stdin beyond the one being written: one, so what waits for a
/// slow process waits in the relay's queue (`python::hosted`), bounded in bytes, where a request
/// can still be refused.
const STDIN_QUEUE: usize = 1;
/// What the process prefixes its own diagnostics with on stderr.
const DIAGNOSTIC: &str = "outrig-binding:";
/// How often `stop` looks at the group during the grace, and after `SIGKILL`.
const GRACE_POLL: Duration = Duration::from_millis(20);
const KILL_POLL: Duration = Duration::from_millis(10);
/// How long after `SIGKILL` the group has to empty before `stop` gives up on proving it.
const KILL_WAIT: Duration = Duration::from_secs(2);
/// How long the group of a [`Supervised`] dropped unsettled has to empty before its cleanup
/// counts as failed.
const DROPPED_GROUP_WAIT: Duration = Duration::from_secs(10);
/// The signal the owner's death delivers to the process, which it catches.
const DEATH_SIGNAL: Signal = Signal::SIGHUP;

/// How to start the process that holds a session's bindings.
pub(crate) struct Spec<'a> {
    /// The checked, selected interpreter.
    pub(crate) python: &'a Path,
    /// The vendored RPyC's directory.
    pub(crate) rpyc_dir: &'a Path,
    /// The bindings' package directories, as [`super::install::install`] made them, in the order
    /// they go on the process's `sys.path`: where two hold different versions of one package,
    /// the first one's is imported.
    pub(crate) paths: Vec<&'a Path>,
    /// The bindings, in the order their factories are called.
    pub(crate) bindings: Vec<Factory>,
    /// The process's working directory; the owner's when `None`.
    pub(crate) cwd: Option<&'a Path>,
    /// Exactly the process's environment, or `None` to inherit the owner's -- the CLI's case, so
    /// the user's `ssh-agent`, credential helpers and `git` config reach the libraries. `-I` keeps
    /// `PYTHONPATH` and the other `PYTHON*` variables from changing the process's own interpreter
    /// either way; the programs it starts receive the environment as it is.
    pub(crate) env: Option<&'a [(OsString, OsString)]>,
    /// A test's view into the window between fork and exec; see [`Probe`].
    #[cfg(test)]
    pub(crate) probe: Option<Probe>,
}

/// One binding the process holds. Everything here crosses on the process's stdin, never its
/// command line, which any user on the host can read.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Factory {
    /// The binding's name, which the process serves it under.
    pub(crate) name: String,
    /// The factory, as `module:callable`.
    pub(crate) factory: String,
    /// The factory's positional arguments, a JSON array, and its keyword arguments, a JSON
    /// object.
    pub(crate) args: Value,
    pub(crate) kwargs: Value,
    /// One call at a time across the binding's connections.
    pub(crate) serialize: bool,
}

/// Test only: the child appends `forked <pid>` to the file at `path`, sleeps `delay` before the
/// parent-death signal is set -- so a test can kill the owner inside that window -- and then
/// appends `parent-ok` or `parent-changed`, whichever the check found.
#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct Probe {
    pub(crate) delay: Duration,
    pub(crate) path: std::path::PathBuf,
}

/// How [`Process::stop`] ended.
#[derive(Debug)]
pub(crate) struct Stopped {
    /// The process's own exit status, when it could be reaped.
    #[cfg_attr(not(test), expect(dead_code, reason = "a test reads it"))]
    pub(crate) status: Option<ExitStatus>,
    /// Whether the group is proven empty: `kill(-pgid, 0)` found no process in it. Only that
    /// answer proves anything; a killed member is a zombie until its parent reaps it, so on a
    /// host whose PID 1 does not reap orphans the proof can fail with nothing running. A
    /// descendant that left the group with `setsid` is outside what it proves either way.
    pub(crate) group_empty: bool,
    /// Whether `SIGKILL` was needed.
    pub(crate) killed: bool,
    /// What was still in the group when the proof failed.
    pub(crate) survivors: Vec<Member>,
}

/// One process of a group, as `/proc/<pid>/stat` describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Member {
    pub(crate) pid: Pid,
    /// The command name, up to 15 characters.
    pub(crate) comm: String,
    /// The state letter: `Z` for a zombie, `D` for an uninterruptible sleep.
    pub(crate) state: char,
}

impl fmt::Display for Member {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} {}", self.pid, self.comm, self.state)
    }
}

/// The running process that holds a session's bindings: the queue to its stdin, and the lines it
/// writes, by kind.
#[derive(Debug)]
pub(crate) struct Process {
    child: Supervised,
    /// `None` once [`Process::close_stdin`] was called.
    stdin: Option<mpsc::Sender<Value>>,
    rpc: Option<mpsc::Receiver<Value>>,
    events: Option<mpsc::Receiver<Value>>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    /// The qualified name of the type of what each binding's factory returned, by binding: the
    /// ready line's object.
    types: Value,
    /// Startup context supplied only by bundled plugins, never arbitrary object hooks.
    descriptions: Value,
}

/// Start the process holding the bindings `spec` describes, and wait for every factory to
/// return.
///
/// The error for a factory that raises names its binding, the factory, and the exception's type
/// and message; for a process that exits, or says anything but `ready`, before then, it names the
/// bindings and carries the last of its stderr. Either way nothing of its group is left running.
pub(crate) async fn start(spec: Spec<'_>) -> Result<Process> {
    let mut cmd = Command::new(spec.python);
    cmd.args(["-I", "-c", PROGRAM])
        .arg(super::payload::package_dir().await?)
        .arg(spec.rpyc_dir);
    if let Some(cwd) = spec.cwd {
        cmd.current_dir(cwd);
    }
    if let Some(env) = spec.env {
        cmd.env_clear().envs(env.iter().map(|(k, v)| (k, v)));
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let host_exec = spec
        .bindings
        .iter()
        .any(|binding| binding.factory == "outrig.plugins.host_exec:make");
    let journal = if host_exec {
        let dir = tempfile::tempdir().map_err(|e| {
            OutrigError::Configuration(format!("cannot create host-exec group journal: {e}"))
        })?;
        let path = dir.path().join("groups");
        std::fs::write(&path, b"").map_err(|e| {
            OutrigError::Configuration(format!("cannot initialize host-exec group journal: {e}"))
        })?;
        cmd.env("OUTRIG_HOST_EXEC_GROUPS", path);
        Some(dir)
    } else {
        None
    };
    supervise(
        &mut cmd,
        Supervision {
            #[cfg(test)]
            probe: spec.probe.clone(),
        },
    );

    // What did not start, when something stops the process: every binding, or the one whose
    // factory raised.
    let names: Vec<String> = spec
        .bindings
        .iter()
        .map(|binding| format!("`{}`", binding.name))
        .collect();
    let mut who = match names.as_slice() {
        [one] => format!("the binding {one}"),
        _ => format!("the bindings {}", names.join(", ")),
    };
    let mut child = spawn_supervised(cmd).await.map_err(|e| {
        OutrigError::Configuration(format!(
            "{who} did not start: cannot run {}: {e}",
            spec.python.display()
        ))
    })?;
    // Before sending the factories: even a cancelled start must hard-stop host-exec groups.
    child.host_exec_groups = journal;
    let stdin = child.stdio().stdin.take().expect("stdin is piped");
    let mut stdout = BufReader::new(child.stdio().stdout.take().expect("stdout is piped"));
    let stderr = child.stdio().stderr.take().expect("stderr is piped");

    let tail = Arc::new(Mutex::new(VecDeque::new()));
    let drain = tokio::spawn(drain_stderr(stderr, Arc::clone(&tail)));
    let (stdin_tx, stdin_rx) = mpsc::channel(STDIN_QUEUE);
    let (rpc_tx, rpc_rx) = mpsc::channel(QUEUE);
    let (events_tx, events_rx) = mpsc::channel(QUEUE);
    // The bindings go first, ahead of anything else the owner sends; the queue is empty, so this
    // cannot wait.
    let paths: Vec<_> = spec.paths.iter().map(|dir| dir.to_string_lossy()).collect();
    let _ = stdin_tx.try_send(json!({"t": "start", "paths": paths, "bindings": spec.bindings}));
    tokio::spawn(write_lines(stdin, stdin_rx));
    // The handle exists before anything waits, so a `start` dropped while a factory runs --
    // under a timeout, say -- takes the whole group with it rather than the process alone.
    let mut process = Process {
        child,
        stdin: Some(stdin_tx),
        rpc: Some(rpc_rx),
        events: Some(events_rx),
        stderr: tail,
        types: Value::Null,
        descriptions: Value::Null,
    };

    // The first line is the greeting, read here; the rest are the router's.
    let mut line = Vec::new();
    let first = tokio::time::timeout(READY_TIMEOUT, next_line(&mut stdout, &mut line, LINE_MAX));
    let why = match first.await {
        Err(_) => Some(format!("it did not report ready within {READY_TIMEOUT:?}")),
        Ok(Err(_)) | Ok(Ok(None)) => Some("its output closed before it reported ready".into()),
        Ok(Ok(Some(_))) => match serde_json::from_slice::<Value>(&line) {
            Ok(message) if message["t"] == "ready" => {
                process.types = message["types"].clone();
                process.descriptions = message["descriptions"].clone();
                None
            }
            Ok(message) if message["t"] == "failed" => {
                let name = message["binding"].as_str().unwrap_or_default();
                let factory = spec
                    .bindings
                    .iter()
                    .find(|binding| binding.name == name)
                    .map_or("", |binding| binding.factory.as_str());
                who = format!("the binding `{name}`");
                Some(format!(
                    "its factory `{factory}` raised {}",
                    message["error"]
                        .as_str()
                        .unwrap_or("an exception it could not describe")
                ))
            }
            Ok(message) => Some(format!("it said {} before ready", message["t"])),
            Err(_) => Some(format!(
                "its first line was not a protocol message: {:?}",
                quoted(&line)
            )),
        },
    };
    if let Some(why) = why {
        return Err(failed_start(process, drain, &who, why).await);
    }
    tokio::spawn(route(stdout, rpc_tx, events_tx));
    Ok(process)
}

/// Kill the group of a process that never became ready, reap it, and say what happened, with
/// the last of its stderr; `what` names what did not start.
async fn failed_start(
    mut process: Process,
    drain: JoinHandle<()>,
    what: &str,
    why: String,
) -> OutrigError {
    process.child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(1), drain).await;
    let mut message = format!("{what} did not start: {why}");
    let stderr = process.stderr();
    if !stderr.is_empty() {
        let _ = write!(message, "; its stderr:\n{stderr}");
    }
    OutrigError::Configuration(message)
}

impl Process {
    /// The process's pid, which is also its process group's id.
    pub(crate) fn pid(&self) -> Pid {
        self.child.pid()
    }

    /// Additional startup context for a bundled plugin, or empty for other bindings.
    pub(crate) fn description(&self, binding: &str) -> &str {
        self.descriptions[binding].as_str().unwrap_or_default()
    }

    /// The qualified name of the type of the object `binding`'s factory returned, such as
    /// `git.repo.base.Repo`; empty for a binding the process does not hold.
    pub(crate) fn type_name(&self, binding: &str) -> &str {
        self.types[binding].as_str().unwrap_or_default()
    }

    /// A sender into the stdin queue, for a std thread's `blocking_send`. Panics once
    /// [`Process::close_stdin`] was called.
    pub(crate) fn sender(&self) -> mpsc::Sender<Value> {
        self.stdin.clone().expect("the process's stdin is open")
    }

    /// The process's `rpc` lines, taken once.
    pub(crate) fn take_rpc(&mut self) -> mpsc::Receiver<Value> {
        self.rpc.take().expect("the rpc lines are taken once")
    }

    /// The process's `event` lines, taken once.
    pub(crate) fn take_events(&mut self) -> mpsc::Receiver<Value> {
        self.events.take().expect("the event lines are taken once")
    }

    /// The last lines of the process's stderr.
    pub(crate) fn stderr(&self) -> String {
        tail_text(&self.stderr)
    }

    /// Drop the stdin queue, so stdin closes -- as the owner's death closes it -- once every
    /// [`Process::sender`] clone is dropped too.
    #[cfg(test)]
    pub(crate) fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// Stop the process and everything it started: see [`Supervised::stop`].
    pub(crate) async fn stop(mut self, grace: Duration) -> Stopped {
        self.child.stop(grace).await
    }
}

/// `child`'s exit status, if it can be reaped by `deadline`.
async fn reap_by(child: &mut Child, deadline: Instant) -> Option<ExitStatus> {
    tokio::time::timeout_at(deadline, child.wait())
        .await
        .ok()?
        .ok()
}

/// Every process whose group is `pgid`, by pid.
pub(crate) fn group_members(pgid: Pid) -> Vec<Member> {
    // The `/proc` listing may be unreadable, and an entry may vanish while it is read: either is
    // left out.
    let mut members: Vec<Member> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let pid: i32 = entry.file_name().to_str()?.parse().ok()?;
            // `pid (comm) state ppid pgrp ...`; comm may itself hold parentheses and spaces.
            let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
            let open = stat.find('(')?;
            let close = stat.rfind(')')?;
            let mut fields = stat[close + 1..].split_whitespace();
            let state = fields.next()?.chars().next()?;
            let pgrp: i32 = fields.nth(1)?.parse().ok()?;
            (pgrp == pgid.as_raw()).then(|| Member {
                pid: Pid::from_raw(pid),
                comm: stat[open + 1..close].to_string(),
                state,
            })
        })
        .collect();
    members.sort_by_key(|member| member.pid);
    members
}

/// Process identity from procfs: state and start ticks, which change on PID reuse.
fn process_identity(pid: Pid) -> Option<(char, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let start: u64 = fields.nth(18)?.parse().ok()?; // field 22, after state (field 3)
    Some((state, start))
}

/// Only a live binding may trust its journal's numeric PGIDs directly: its direct leaders
/// remain unreaped until removal is published. After binding death, refuse to signal a PGID
/// without the original leader's start ticks -- that number may already name another group.
fn journal_group_ids(path: &Path, binding: Pid, binding_running: bool) -> BTreeSet<Pid> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeSet::new();
    };
    text.lines()
        .filter_map(|line| {
            let (number, start) = line.split_once(' ')?;
            let pgid: i32 = number.parse().ok()?;
            let start: u64 = start.parse().ok()?;
            (pgid > 0 && pgid != binding.as_raw()).then_some((Pid::from_raw(pgid), start))
        })
        .filter_map(|(pgid, start)| {
            if binding_running || process_identity(pgid).is_some_and(|(_, ticks)| ticks == start) {
                Some(pgid)
            } else if group_empty(group(pgid)) {
                None
            } else {
                tracing::warn!(target: "outrig::harness", "host-exec group {pgid} has no provable original leader; refusing to signal a possibly reused PGID");
                None
            }
        })
        .collect()
}

#[cfg(test)]
mod host_exec_journal_tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    #[test]
    fn dead_binding_does_not_signal_a_reused_group_number() {
        let mut foreign = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = Pid::from_raw(foreign.id() as i32);
        let (_, start) = process_identity(pgid).unwrap();
        let journal = tempfile::tempdir().unwrap();
        let path = journal.path().join("groups");
        // A previous occupant of this numeric PGID has gone: the current leader has a
        // different birth tick. The dead binding cannot prove ownership of this group.
        std::fs::write(&path, format!("{pgid} {}\n", start - 1)).unwrap();
        assert!(journal_group_ids(&path, Pid::from_raw(1), false).is_empty());
        assert_eq!(
            journal_group_ids(&path, Pid::from_raw(1), true),
            BTreeSet::from([pgid])
        );
        assert!(foreign.try_wait().unwrap().is_none());
        foreign.kill().unwrap();
        foreign.wait().unwrap();
    }
}

/// Process groups of descendants of a frozen binding, including a command's own children.
/// Unlike the normal group inventory, this is only for the hard-stop fallback of host-exec.
fn detached_child_groups(binding: Pid) -> BTreeSet<Pid> {
    let entries: Vec<_> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let pid: i32 = entry.file_name().to_str()?.parse().ok()?;
            let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
            let (_, rest) = stat.rsplit_once(')')?;
            let mut fields = rest.split_whitespace();
            let _state = fields.next()?;
            let ppid: i32 = fields.next()?.parse().ok()?;
            let pgrp: i32 = fields.next()?.parse().ok()?;
            Some((pid, ppid, pgrp))
        })
        .collect();
    let mut children = BTreeSet::from([binding.as_raw()]);
    loop {
        let before = children.len();
        for (pid, ppid, _) in &entries {
            if children.contains(ppid) {
                children.insert(*pid);
            }
        }
        if children.len() == before {
            break;
        }
    }
    entries
        .into_iter()
        .filter(|(pid, _, pgrp)| {
            children.contains(pid)
                && *pgrp != binding.as_raw()
                && *pgrp != nix::unistd::getpgrp().as_raw()
        })
        .map(|(_, _, pgrp)| Pid::from_raw(pgrp))
        .collect()
}

/// The id `kill` takes to signal `pid`'s whole group.
fn group(pid: Pid) -> Pid {
    Pid::from_raw(-pid.as_raw())
}

/// Whether nothing is left in `group`; see the module doc for what else `kill` could say.
fn group_empty(group: Pid) -> bool {
    kill(group, None) == Err(Errno::ESRCH)
}

/// What [`supervise`] arms a child with beyond the defaults: nothing, outside tests.
#[derive(Default)]
pub(crate) struct Supervision {
    /// A test's view into the window between fork and exec; see [`Probe`].
    #[cfg(test)]
    pub(crate) probe: Option<Probe>,
}

/// Make `cmd` start as a supervised child: the leader of a process group of its own, with the
/// parent-death signal set and blocked, and the parent check, all between fork and exec (the
/// module doc says why each). Its program unblocks the signal once its handler is in place.
/// Spawn it with [`spawn_supervised`], so the signal is tied to the one thread that lives as
/// long as this process.
pub(crate) fn supervise(cmd: &mut Command, supervision: Supervision) {
    cmd.process_group(0).kill_on_drop(true);
    let owner = getpid();
    #[cfg(test)]
    let probe = supervision.probe.as_ref().map(|probe| {
        let path = std::ffi::CString::new(probe.path.as_os_str().as_encoded_bytes())
            .expect("a probe path without NUL");
        let delay = nix::libc::timespec {
            tv_sec: probe.delay.as_secs() as nix::libc::time_t,
            tv_nsec: nix::libc::c_long::from(probe.delay.subsec_nanos()),
        };
        (path, delay)
    });
    #[cfg(not(test))]
    let Supervision {} = supervision;
    // SAFETY: the hook runs in the child between fork and exec, a copy of a multi-threaded
    // process with every other thread gone mid-step, so everything it calls is
    // async-signal-safe -- open, write, close, nanosleep, sigprocmask, prctl, getppid and
    // _exit -- and it allocates nothing and takes no lock.
    unsafe {
        cmd.pre_exec(move || {
            #[cfg(test)]
            if let Some((path, delay)) = &probe {
                note(path, b"forked ", Some(getpid()));
                nix::libc::nanosleep(delay, std::ptr::null_mut());
            }
            let mut blocked = SigSet::empty();
            blocked.add(DEATH_SIGNAL);
            sigprocmask(SigmaskHow::SIG_BLOCK, Some(&blocked), None)?;
            set_pdeathsig(DEATH_SIGNAL)?;
            if getppid() != owner {
                #[cfg(test)]
                if let Some((path, _)) = &probe {
                    note(path, b"parent-changed", None);
                }
                nix::libc::_exit(3);
            }
            #[cfg(test)]
            if let Some((path, _)) = &probe {
                note(path, b"parent-ok", None);
            }
            Ok(())
        })
    };
}

/// A supervised child, and the group it leads: what [`spawn_supervised`] returns. The group is
/// this handle's to end until it is settled: dropped before then -- not stopped, stopped part way,
/// or its start dropped before anything held it -- the whole group dies, what the child started
/// included, where `kill_on_drop` would end the leader alone.
#[derive(Debug)]
pub(crate) struct Supervised {
    child: Child,
    /// Its pid, which is also its process group's id: kept past the reap, since the group can
    /// outlive its leader, and only `kill(-pgid, 0)` proves it gone.
    pid: Pid,
    /// Whether the group is no longer this handle's to kill: [`Supervised::stop`] proved it empty,
    /// or reaped the child after its last `SIGKILL`; [`Supervised::kill`] reaped the child; or
    /// [`Supervised::wait`] saw the child exit on its own, which leaves the rest of its group
    /// running by design. Not merely the leader reaped: a stop cancelled after its polling reaped
    /// the leader leaves the group's survivors, which still hold its id, to the drop.
    settled: bool,
    /// Host-exec groups outside ours; the host-only journal is atomically replaced by the binding.
    /// The directory also cleans up a temporary file left by a hard stop mid-write.
    host_exec_groups: Option<tempfile::TempDir>,
}

impl Supervised {
    fn new(child: Child) -> Self {
        let pid = Pid::from_raw(child.id().expect("a child not yet waited on") as i32);
        Self {
            child,
            pid,
            settled: false,
            host_exec_groups: None,
        }
    }

    /// Its pid, which is also its process group's id.
    pub(crate) fn pid(&self) -> Pid {
        self.pid
    }

    /// Whether it has been reaped: tokio forgets the id of a child it has seen exit.
    fn reaped(&self) -> bool {
        self.child.id().is_none()
    }

    /// The child, for its piped stdio.
    pub(crate) fn stdio(&mut self) -> &mut Child {
        &mut self.child
    }

    /// Send `signal` to its group, unless the child has been reaped: an owner's signal is for a
    /// group whose leader still anchors its id.
    pub(crate) fn signal(&self, signal: Signal) {
        if !self.reaped() {
            let _ = kill(group(self.pid), signal);
        }
    }

    /// Wait for it to exit, and reap it. Cancel-safe. The rest of its group is not waited for,
    /// and is no longer this handle's to end.
    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        self.settled = true;
        Ok(status)
    }

    /// `SIGKILL` to its group, and the child reaped if it can be within [`KILL_WAIT`].
    pub(crate) async fn kill(&mut self) {
        self.hard_kill();
        self.settled = reap_by(&mut self.child, Instant::now() + KILL_WAIT)
            .await
            .is_some();
    }

    fn journal_groups(&self, binding_running: bool) -> BTreeSet<Pid> {
        self.host_exec_groups
            .as_ref()
            .map_or_else(BTreeSet::new, |journal| {
                journal_group_ids(&journal.path().join("groups"), self.pid, binding_running)
            })
    }

    fn hard_kill(&self) {
        if self.host_exec_groups.is_some() {
            if !self.reaped() {
                // Freeze the binding before reading its atomic group journal. The /proc scan
                // also covers commands still parented here before their entry is published.
                let _ = kill(group(self.pid), Signal::SIGSTOP);
            }
            let mut groups = detached_child_groups(self.pid);
            let binding_running =
                process_identity(self.pid).is_some_and(|(state, _)| state != 'Z' && state != 'X');
            groups.extend(self.journal_groups(binding_running));
            for pgid in groups {
                let _ = kill(group(pgid), Signal::SIGKILL);
            }
        }
        let _ = kill(group(self.pid), Signal::SIGKILL);
    }

    /// The binding can exit before its isolated calls. Stop those even when its own group has
    /// already disappeared, without changing the binding group's orderly-stop outcome.
    fn stop_host_exec_groups(&self) {
        for pgid in self.journal_groups(false) {
            let _ = kill(group(pgid), Signal::SIGKILL);
        }
    }

    /// Stop it and everything it started: `SIGTERM` to its group, `grace` for the group to leave,
    /// `SIGKILL` to the group if it has not, the child reaped, and the report.
    pub(crate) async fn stop(&mut self, grace: Duration) -> Stopped {
        let group = group(self.pid);
        let _ = kill(group, Signal::SIGTERM);
        let deadline = Instant::now() + grace;
        let mut status = None;
        loop {
            if status.is_none() {
                status = self.child.try_wait().ok().flatten();
            }
            // Only once the process itself is reaped can the group be empty.
            if status.is_some() && group_empty(group) {
                self.stop_host_exec_groups();
                self.settled = true;
                return Stopped {
                    status,
                    group_empty: true,
                    killed: false,
                    survivors: Vec::new(),
                };
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(GRACE_POLL).await;
        }
        // Before the reap: an unreaped process keeps the group's id from being reused.
        self.hard_kill();
        let deadline = Instant::now() + KILL_WAIT;
        if status.is_none() {
            // Bounded: a thread stuck in uninterruptible I/O -- a request to a hung FUSE
            // daemon, say -- outlasts `SIGKILL`, and the process is then left to `kill_on_drop`
            // and tokio's orphan queue, its group not proven empty.
            status = reap_by(&mut self.child, deadline).await;
        }
        self.settled = status.is_some();
        while !group_empty(group) {
            if Instant::now() >= deadline {
                return Stopped {
                    status,
                    group_empty: false,
                    killed: true,
                    survivors: group_members(self.pid),
                };
            }
            tokio::time::sleep(KILL_POLL).await;
        }
        Stopped {
            status,
            group_empty: true,
            killed: true,
            survivors: Vec::new(),
        }
    }
}

impl Drop for Supervised {
    fn drop(&mut self) {
        // Unsettled, the group dies now -- with its leader reaped or not: survivors hold its id.
        // The process itself is then killed once more and reaped by `kill_on_drop` and tokio's
        // orphan queue; the group is what only this knows about, and it is cleanup owed to
        // whoever dropped this until `kill` proves it empty.
        if !self.settled {
            self.hard_kill();
            let (pid, killed) = (self.pid, std::time::Instant::now());
            owe(move || {
                if group_empty(group(pid)) {
                    Some(Ok(()))
                } else if killed.elapsed() < DROPPED_GROUP_WAIT {
                    None
                } else {
                    let left: Vec<String> =
                        group_members(pid).iter().map(Member::to_string).collect();
                    Some(Err(format!(
                        "the process group {pid} was not proven empty within \
                         {DROPPED_GROUP_WAIT:?}; it still holds {}",
                        left.join(", ")
                    )))
                }
            });
        }
    }
}

/// A spawn to run on the parent thread.
type Job = Box<dyn FnOnce() + Send>;

/// The one thread that parents every supervised child -- each bindings process, and a host
/// program -- started on first use. As with `supervise.rs`'s reaper, only a successful start is
/// remembered, so a thread that could not be started is tried again by the next caller rather
/// than failing every one.
fn parent_thread() -> io::Result<std_mpsc::Sender<Job>> {
    static PARENT: Mutex<Option<std_mpsc::Sender<Job>>> = Mutex::new(None);

    let mut started = PARENT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(tx) = started.as_ref() {
        return Ok(tx.clone());
    }
    let (tx, rx) = std_mpsc::channel::<Job>();
    std::thread::Builder::new()
        .name("outrig-parent".to_string())
        .spawn(move || {
            for job in rx {
                // The thread's end would signal every process it started, so a panic in one
                // spawn is contained to that spawn, whose requester sees its reply dropped.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            }
        })?;
    *started = Some(tx.clone());
    Ok(tx)
}

/// Spawn `cmd`, which [`supervise`] armed, from the parent thread, under the calling runtime.
pub(crate) async fn spawn_supervised(mut cmd: Command) -> io::Result<Supervised> {
    let handle = Handle::current();
    // The job may drop the child on the requester's behalf, so it runs under the requester's
    // owner, and is owed to that owner until it has run.
    let owner = Owed::current();
    let owed = Debt::new();
    let (tx, rx) = oneshot::channel();
    let job: Job = Box::new(move || {
        let _runtime = handle.enter();
        let _owner = owner.as_ref().map(Owed::enter);
        // A reply nobody reads -- the requester's start dropped meanwhile -- drops the
        // `Supervised` value, which ends the group.
        let _ = tx.send(cmd.spawn().map(Supervised::new));
        drop(owed);
    });
    parent_thread()?
        .send(job)
        .map_err(|_| io::Error::other("the thread that starts supervised children is gone"))?;
    rx.await.map_err(|_| {
        io::Error::other("the thread that starts supervised children dropped the spawn")
    })?
}

/// Append `text`, then `pid` in decimal when given, then a newline to the probe file at `path`,
/// with nothing but `open`, `write` and `close`: this runs in the pre-exec hook.
#[cfg(test)]
fn note(path: &std::ffi::CStr, text: &[u8], pid: Option<Pid>) {
    use nix::libc;
    let mut buf = [0u8; 64];
    buf[..text.len()].copy_from_slice(text);
    let mut len = text.len();
    if let Some(pid) = pid {
        let mut digits = [0u8; 10];
        let mut rest = pid.as_raw().unsigned_abs();
        let mut count = 0;
        loop {
            digits[count] = b'0' + (rest % 10) as u8;
            count += 1;
            rest /= 10;
            if rest == 0 {
                break;
            }
        }
        for digit in digits[..count].iter().rev() {
            buf[len] = *digit;
            len += 1;
        }
    }
    buf[len] = b'\n';
    len += 1;
    // SAFETY: `path` is NUL-terminated, `buf[..len]` is initialized, every call is
    // async-signal-safe, and the descriptor is this call's own.
    unsafe {
        let fd = libc::open(
            path.as_ptr(),
            libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        );
        if fd >= 0 {
            libc::write(fd, buf.as_ptr().cast(), len);
            libc::close(fd);
        }
    }
}

/// Write each queued message as one line to the process's stdin, which closes with the queue --
/// the process reads that as the owner's end.
async fn write_lines(mut stdin: ChildStdin, mut queue: mpsc::Receiver<Value>) {
    while let Some(message) = queue.recv().await {
        let mut line = message.to_string();
        line.push('\n');
        let written = async {
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await
        };
        if let Err(e) = written.await {
            tracing::warn!("writing to the bindings process failed: {e}");
            return;
        }
    }
}

/// Hand each stdout line to the channel for its kind. A line nobody reads any more is dropped,
/// so the process is never held on a pipe with no reader.
async fn route(
    mut stdout: BufReader<ChildStdout>,
    rpc: mpsc::Sender<Value>,
    events: mpsc::Sender<Value>,
) {
    let mut line = Vec::new();
    loop {
        match next_line(&mut stdout, &mut line, LINE_MAX).await {
            Ok(Some(0)) => {}
            Ok(Some(cut)) => {
                tracing::warn!(
                    "ignored a line of more than {LINE_MAX} bytes from the bindings process ({cut} over)"
                );
                continue;
            }
            Ok(None) => return,
            Err(e) => {
                tracing::warn!("reading from the bindings process failed: {e}");
                return;
            }
        }
        let Ok(Value::Object(message)) = serde_json::from_slice::<Value>(&line) else {
            tracing::warn!(
                "ignored a line from the bindings process that is not a protocol message: {:?}",
                quoted(&line)
            );
            continue;
        };
        match message.get("t").and_then(Value::as_str) {
            Some("rpc") => drop(rpc.send(Value::Object(message)).await),
            Some("event") => drop(events.send(Value::Object(message)).await),
            kind => tracing::warn!("ignored a line of kind {kind:?} from the bindings process"),
        }
    }
}

/// Log the process's stderr line by line, its own diagnostics as warnings and the rest -- the
/// library's output -- at debug, keeping the last few to explain an exit.
async fn drain_stderr(stderr: ChildStderr, tail: Arc<Mutex<VecDeque<String>>>) {
    let mut stderr = BufReader::new(stderr);
    let mut line = Vec::new();
    while let Ok(Some(cut)) = next_line(&mut stderr, &mut line, STDERR_LINE_MAX).await {
        let mut text = String::from_utf8_lossy(&line).into_owned();
        if cut > 0 {
            let _ = write!(text, " [{cut} more bytes cut]");
        }
        if text.starts_with(DIAGNOSTIC) {
            tracing::warn!("{text}");
        } else {
            tracing::debug!("binding: {text}");
        }
        let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
        if tail.len() == STDERR_TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(text);
    }
}

fn tail_text(tail: &Mutex<VecDeque<String>>) -> String {
    let mut tail = tail.lock().unwrap_or_else(PoisonError::into_inner);
    tail.make_contiguous().join("\n")
}

/// The start of `line`, as a diagnostic quotes it.
pub(crate) fn quoted(line: &[u8]) -> String {
    String::from_utf8_lossy(&line[..line.len().min(QUOTED)]).into_owned()
}
