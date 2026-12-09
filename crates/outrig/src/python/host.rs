//! The host's half of the protocol `outrig/_interpreter.py` speaks.
//!
//! [`Interpreter::start`] execs the program inside a session's primary
//! container and waits for its `ready` greeting, so an interpreter that cannot
//! run there is a startup error rather than a hang on the first submission.
//! The interpreter starts with no kernel. Each is built when the host opens it
//! ([`Interpreter::open`]), the primary agent's too, which a session with one
//! opens as it starts.
//! Two tasks then own the transport between them: a writer, the only thing
//! that touches the exec's stdin, and a reader, the only thing that reads its
//! stdout and the one that correlates each reply to the request that asked for
//! it. They are separate because the interpreter answers some requests from
//! its reader thread -- a refusal, an opened agent's `ready` -- and a host that
//! stopped reading while it wrote could leave both sides blocked on full pipes.
//!
//! # Three outcomes, and two ways of not knowing
//!
//! An execution ends `ok`, `error`, or `unknown`, and nothing is ever rolled
//! back, so `unknown` is never retried here: re-running a submission whose
//! effects are unknown is how one `git push` becomes two. It comes in two kinds
//! that stay apart. [`Unknown::Exited`] means the interpreter is gone, so the
//! execution is over however it ended. [`Unknown::Unresolved`] means the caller
//! stopped waiting: the execution may still be running and it keeps its slot,
//! so a later submission is refused naming it, and a reply that arrives
//! afterwards becomes a [`Late`] record rather than rewriting what the caller
//! was told.
//!
//! # Stopping an execution
//!
//! Two requests reach a running execution, each the remedy for one failure.
//! [`Interpreter::cancel`] cancels its task through the agent's loop, which
//! ends one suspended on an await. [`Interpreter::interrupt`] raises SIGINT
//! on the interpreter's side without going through that loop, which ends one
//! that has stopped yielding. Neither is a completion: the execution keeps its
//! slot until its reply arrives, whatever its code does with the request.
//! Choosing between them is `recovery`'s, from [`Interpreter::inventory`],
//! answered on the loop, and [`Interpreter::cpu`], answered beside it.
//!
//! # Watching the slot
//!
//! An execution holds the slot from [`Interpreter::submit`] until its reply
//! arrives, and `recovery` watches it for all of that time -- a task started
//! with the slot, ended with it -- whether or not anything waits on the
//! execution. What the watch finds and does is kept in the [`Slot`], as
//! `recovery::Watched`, so it outlasts the call that was waiting: an
//! [`Execution`] reads it, and a submission refused behind an abandoned
//! execution carries the last verdict.
//!
//! # The user's channel
//!
//! The host is the other end of the agent's `user` channel.
//! [`Interpreter::post`] queues a message on it, and the interpreter answers
//! once it has been queued, with how many then wait -- or with why it was
//! refused, having queued nothing. [`Interpreter::pending`] asks for each
//! channel's counts: what waits, and everything ever delivered, which tells a
//! new arrival from an old one. Both are answered on the interpreter's reader
//! thread rather than the agent's loop, so they answer while the loop is not
//! turning. What the agent sends comes back unasked, in order, to whoever
//! [`Interpreter::subscribe`]d. Each message is acknowledged when the subscriber
//! receives it, and the interpreter lets an agent run only a window of messages
//! ahead of those acknowledgments, so what the host holds for the user is
//! bounded by the user keeping up rather than by the agent's pace.
//!
//! # The conversation
//!
//! [`Interpreter::push_turn`] mirrors each turn of the agent's conversation
//! into the interpreter as it is committed, where `runtime.history` reads it.
//! Nothing answers. What comes back unasked is a change to what the model is
//! sent: the ids of turns the agent promoted, or demoted again, handed to
//! whatever [`Interpreter::on_context`] registered in the order the agent made
//! them. A change's line is written before the result of the execution that
//! made it, so it has been handed over by the time that execution's outcome is
//! here.
//!
//! # Reading a file
//!
//! [`Interpreter::read_file`] asks the interpreter for the text of a regular
//! file in its container, up to a byte limit and never part of a character.
//! It is answered by a thread of the interpreter's own, so a read that stalls
//! on a mount that has stopped answering holds nothing else: the interpreter
//! still takes the next message. It is not one of the agent's executions, and
//! nothing of it is recorded as the agent's. The wait is bounded by
//! [`READY_TIMEOUT`], so such a read cannot hold a session's start either.
//!
//! # What owns what
//!
//! The [`Child`] here is the host-side `podman exec` client, not the
//! interpreter, which runs under conmon and outlives its client (see
//! [`Container::exec_stdio`]). Dropping every handle closes the interpreter's
//! stdin, which is what makes it exit on the ordinary path; otherwise it ends
//! when the container stops. A slot's watch holds a handle that does not count
//! ([`Interpreter::downgrade`]), or it would keep stdin open for as long as an
//! execution held the slot. The client runs in a process group of its own:
//! it exits on the SIGINT a terminal's Ctrl-C sends its group, and the
//! interpreter would see its stdin close with it.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt::{self, Write as _};
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::container::{Container, ExecOptions};
use crate::error::OutrigError;
use crate::events::Events;
use crate::harness::event::{self, ExecStatus, Payload, Refusal, Subject};
use crate::harness::{Closed, ClosedBy, ExecutionStatus};

use super::hosted::{Notice, Relay, Rpc};
use super::payload::{PACKAGE_MOUNT, PAYLOAD_MOUNT, PROGRAM};
use super::recovery::{self, Found, Timings, Verdict, Watched};

/// What the payload's `python3` is started with, ahead of the program's path in
/// OutRig's own package ([`PROGRAM`]), where that package is, and the vendored
/// RPyC when the session has bindings. `-I` isolates it: no `PYTHON*` variable
/// or other configuration the image carries reaches it, and neither the working
/// directory nor the environment pip installs into is on `sys.path` until the
/// program puts them there, after the standard library (`_open_imports`). That
/// environment is made under `HOME`, which the program still reads. `-I` also
/// implies `-P`, so the program's own directory is never on `sys.path`: the
/// package's modules import as `outrig`'s, never as top-level modules.
pub(super) const ARGS: [&str; 1] = ["-I"];

/// The primary agent's id: the kernel opened on the interpreter's main thread,
/// where an interrupt reaches it, and the agent every request here addresses.
pub(crate) const PRIMARY: &str = "primary";

/// The parent of a root child, as the protocol and the session's events name
/// it: the program on the host that owns the session, which has no kernel.
pub(crate) const OWNER: &str = "owner";

/// How long a started interpreter has to greet. CPython starts and compiles
/// the program in well under a second; this only has to be finite. A kernel
/// has as long to report ready, and a module of the application's as long to
/// import at start.
pub(crate) const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// The longest reply line read whole. The interpreter bounds everything it
/// sends: its largest reply -- an inventory of 200 names and types of up to
/// 1000 characters each, JSON-escaped -- stays under 5 MiB, and a call of a
/// service is refused before it is sent past `SERVICE_LINE_MAX`, this bound's
/// twin in `_interpreter.py`. A longer line is something executed code wrote to
/// the protocol descriptor.
const REPLY_LINE_MAX: usize = 16 << 20;

/// The reply buffer's capacity kept between lines, so one large reply does
/// not hold its allocation for the rest of the session.
const REPLY_BUFFER_KEPT: usize = 64 << 10;

/// The longest stderr line logged whole; the rest of a longer one is cut.
pub(super) const STDERR_LINE_MAX: usize = 4 << 10;

/// How many stderr lines are kept to explain an exit.
pub(super) const STDERR_TAIL_LINES: usize = 20;

/// How long, once its stdout has closed, the exec client has to exit and its
/// stderr to drain before the exit is described without them.
const EXIT_GRACE: Duration = Duration::from_secs(5);

/// Prefix of the lines the interpreter itself writes to stderr.
const DIAGNOSTIC: &str = "outrig-interpreter:";

/// The agent's channel the host is the other end of.
pub(crate) const USER: &str = "user";

/// The host's end of that channel, as the event log names it.
const USER_END: &str = "user";

/// The longest message posted to a channel, in bytes. `_interpreter.py` bounds
/// what the agent sends by the same `MESSAGE_MAX`, measured on the protocol line
/// a send becomes.
pub(crate) const MESSAGE_MAX: usize = 1 << 20;

/// Names one submission, for the life of the interpreter. Host-assigned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct ExecId(u64);

impl fmt::Display for ExecId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl ExecId {
    /// As an event names an execution.
    pub(crate) fn public(self) -> event::ExecId {
        event::ExecId::new(self.0)
    }

    /// As an event names a message, which is posted under a request's id.
    pub(crate) fn message(self) -> event::MessageId {
        event::MessageId::new(self.0)
    }
}

impl Background {
    /// As an event carries it.
    pub(crate) fn public(&self) -> event::Background {
        event::Background {
            id: self.id.map(ExecId::public),
            output: self.output.clone(),
            dropped: self.dropped,
        }
    }
}

/// What an execution that ran reported, already bounded by the interpreter.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub(crate) struct Report {
    /// What the execution wrote, and a trailing expression's echoed value.
    pub(crate) output: String,
    /// Bytes of output past the interpreter's bound.
    pub(crate) dropped: u64,
    /// What earlier executions wrote since the last result, by execution.
    pub(crate) background: Vec<Background>,
}

/// Output from an earlier execution, delivered with a later result.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Background {
    /// The execution that wrote it, or `None` for the construction of a root
    /// its session's owner constructed in the agent's kernel, which is none.
    pub(crate) id: Option<ExecId>,
    pub(crate) output: String,
    pub(crate) dropped: u64,
}

/// How a submission ended, as far as the host can say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Ran to completion.
    Ok(Report),
    /// Raised. Whatever it did before the traceback's last frame happened.
    Error { report: Report, traceback: String },
    /// Not run: `holder` has the agent's one slot. Not an outcome of an
    /// execution, since nothing ran, but it arrives the way one does.
    ///
    /// `checked` is what the host's latest check of `holder` found, when
    /// nothing is waiting for `holder` any more and a check has run. It is
    /// read at the refusal, so a refusal never waits on one.
    Refused {
        holder: ExecId,
        checked: Option<Verdict>,
    },
    /// The host cannot say, and must not retry.
    Unknown(Unknown),
}

/// The two ways of not knowing, which must not be collapsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unknown {
    /// The interpreter's output closed first: no reply can come, and the
    /// execution is over, however it ended. `cause` says what is known.
    Exited { id: ExecId, cause: Arc<str> },
    /// The caller stopped waiting. The execution may still be running and
    /// holds the slot until its reply arrives, as a [`Late`].
    Unresolved { id: ExecId },
}

/// A result nobody was waiting for when it arrived: an execution recorded
/// [`Unknown::Unresolved`], or one whose [`Execution`] was dropped. A new
/// observation of `id`, never a correction of what its caller was told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Late {
    pub(crate) id: ExecId,
    pub(crate) outcome: Outcome,
}

/// What the agent's namespace holds: names and type names, nothing evaluated.
///
/// Bounded, and says so: `total` counts every name held, and `more` those
/// sorted after the last of `globals`, so a listing cut short is never taken
/// for the whole.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Inventory {
    pub(crate) globals: Vec<(String, String)>,
    pub(crate) total: usize,
    pub(crate) more: usize,
}

/// One of the agent's channels, as the interpreter counts it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Counts {
    /// Messages waiting unread.
    pub(crate) pending: usize,
    /// Every message ever delivered to it, read or not.
    pub(crate) delivered: u64,
    /// Whether what it carries are requests, which owe a reply, rather than
    /// messages: a child's request channels', and an inbound request channel
    /// of the session's owner, which the interpreter says.
    #[serde(default)]
    pub(crate) requests: bool,
    /// Bounded IDs of restored outbound results, which have no old live handle to await.
    #[serde(default)]
    pub(crate) restored: Vec<u64>,
    #[serde(default)]
    pub(crate) restored_omitted: usize,
}

/// Each of the agent's channels, by name.
pub(crate) type Channels = BTreeMap<String, Counts>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum InterpreterError {
    /// `podman exec` itself could not be started.
    #[error(transparent)]
    Launch(#[from] OutrigError),
    #[error("the Python interpreter did not start: {0}")]
    Startup(String),
    /// The interpreter can no longer be reached; nothing was sent.
    #[error("the Python interpreter is gone: {0}")]
    Gone(Arc<str>),
    /// The kernel the host opened for `agent` was not built, or never said it
    /// was.
    #[error("agent {agent:?} did not open: {reason}")]
    Open { agent: String, reason: String },
    /// A message the channel did not take. Nothing was queued.
    #[error("not delivered: {0}")]
    Refused(String),
    /// The interpreter could not read a file it was asked for.
    #[error("the Python interpreter could not read the file: {0}")]
    Read(String),
    /// A module of the session's application code did not import as it started: `reason` says
    /// how -- a code and the end of its traceback, or the bound it ran past.
    #[error("the application's module `{module}` did not import {reason}")]
    Import { module: String, reason: String },
    /// The session was closed to new work. Nothing was sent.
    #[error(transparent)]
    Closed(#[from] Closed),
}

/// The background tasks still running in the agent's kernel, by name.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Tasks {
    /// The first of them, sorted.
    pub(crate) names: Vec<String>,
    /// How many there are past those named.
    pub(crate) more: usize,
    #[serde(default)]
    pub(crate) writers: Vec<String>,
    #[serde(default)]
    pub(crate) writers_more: usize,
}

pub(crate) struct TaskHold {
    interpreter: Interpreter,
    hold: ExecId,
}
impl TaskHold {
    pub(crate) fn agent(&self) -> &str {
        &self.interpreter.agent
    }
}
impl Drop for TaskHold {
    fn drop(&mut self) {
        self.interpreter
            .tell(json!({"t":"tasks.release", "hold":self.hold}));
    }
}

/// What an optional application hook returned, or why it could not return data.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ApplicationResult {
    pub(crate) data: Option<Value>,
    pub(crate) error: Option<String>,
    pub(crate) ran: bool,
}

/// What the interpreter read of a regular file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct FileText {
    /// The file's size in bytes, which is more than `text` holds when the
    /// read was cut short.
    pub(crate) size: usize,
    /// The file's text, up to the bytes asked for and never part of a
    /// character.
    pub(crate) text: String,
}

/// A handle on a session's interpreter, addressing one of its kernels: the
/// primary agent's, unless [`Interpreter::for_agent`] made it. Cheap to clone;
/// every clone drives the one interpreter.
#[derive(Clone)]
pub(crate) struct Interpreter {
    table: Arc<Mutex<Table>>,
    /// Whole protocol lines for the writer task. Queued rather than written by
    /// the caller, so a caller cancelled mid-write cannot tear a line.
    lines: Lines,
    /// The Python version the interpreter greeted with, as `sys.version`'s
    /// first word.
    version: Arc<str>,
    /// Where what this handle's agent does is recorded.
    events: Events,
    /// The kernel this handle addresses, as the protocol names it.
    agent: Arc<str>,
    process: Option<Arc<super::process_view::ProcessView>>,
    namespace_pid: Option<u32>,
    children_blocked: bool,
}

/// The writer's queue, held by a handle either strongly or weakly. A strong
/// one keeps the writer, and with it the interpreter's stdin, open for as long
/// as it lives. A weak one does not: what it sends fails once every strong one
/// is gone, which is what lets a task that runs as long as an execution holds
/// the slot hold a handle without keeping the interpreter alive.
#[derive(Clone)]
enum Lines {
    Open(mpsc::UnboundedSender<String>),
    Weak(mpsc::WeakUnboundedSender<String>),
}

impl Lines {
    /// Queue `line`, and say whether it was: not once the writer has stopped
    /// or, for a weak one, every strong handle is gone.
    fn send(&self, line: String) -> bool {
        match self {
            Lines::Open(lines) => lines.send(line).is_ok(),
            Lines::Weak(lines) => lines
                .upgrade()
                .is_some_and(|lines| lines.send(line).is_ok()),
        }
    }

    fn downgrade(&self) -> Self {
        match self {
            Lines::Open(lines) => Lines::Weak(lines.downgrade()),
            Lines::Weak(lines) => Lines::Weak(lines.clone()),
        }
    }
}

/// One submission's handle. Its id is fixed at submission, which is what a
/// later interrupt or cancellation targets.
pub(crate) struct Execution {
    id: ExecId,
    /// The kernel it was submitted to.
    agent: Arc<str>,
    /// Whether the source went to the interpreter, rather than being refused
    /// because the slot was taken.
    queued: bool,
    receiver: oneshot::Receiver<Outcome>,
    /// The outcome once [`Execution::outcome`] has returned it.
    settled: Option<Outcome>,
    table: Arc<Mutex<Table>>,
    /// What the host found and did about it, which stays readable once the
    /// slot is free. A refusal has no slot of its own, so its is never written.
    watched: watch::Receiver<Watched>,
}

/// The correlation state the reader task shares with every handle.
#[derive(Default)]
struct Table {
    /// Fence context events and their history mutations with the save cut.
    context_fence: Option<std::sync::Weak<crate::harness::lifecycle::Lifecycle>>,
    last_id: u64,
    /// Each kernel the host addresses, by agent: its outstanding execution,
    /// what it has not reported, and what takes its changes of context. Made
    /// on first use, or when the kernel is opened.
    kernels: HashMap<Arc<str>, KernelState>,
    /// Requests other than executions, by id, until answered.
    queries: HashMap<ExecId, Query>,
    /// Where the primary agent's messages to the user go, once someone
    /// subscribed, each under the id the event log knows it by.
    outbox: Option<mpsc::UnboundedSender<(ExecId, String)>>,
    /// Why nothing more can be sent, once that is so.
    ended: Option<Arc<str>>,
    /// Where what crosses the protocol is recorded, for what concerns the
    /// interpreter rather than one kernel.
    events: Events,
    /// The session's close, once admission has closed.
    closing: Option<Closing>,
    /// What to tell once the interpreter has exited.
    on_exit: Option<ExitHook>,
    /// Set once the interpreter has exited and everything it left is settled.
    gone: watch::Sender<bool>,
    /// How long each step of watching an execution takes.
    timings: Timings,
    /// Set once the session has started stopping the interpreter, so its exit
    /// is recorded as expected.
    stopping: bool,
    /// The interpreter's exit as far as it is known, once its output has
    /// closed without the session stopping it. The exit closes admission once
    /// its cause is known, and no other close comes first: an owner who closes
    /// on seeing the user's channel end, which ends here, would otherwise.
    exiting: Option<ClosedBy>,
    /// What carries hosted calls to the session's bindings, a relay for each endpoint serving
    /// some: the bindings process, the host program.
    relays: Vec<Relay>,
    /// Who waits for each kernel being opened: its `ready`, with the instance
    /// id a root child's kernel says, or why it was not built.
    opening: HashMap<String, oneshot::Sender<Result<Option<u64>, String>>>,
    /// Who waits for each kernel being ended: its `ended`.
    ending: HashMap<String, oneshot::Sender<()>>,
    /// Where the lines about child agents go, once the session listens.
    children: Option<ChildLines>,
    /// Where the lines about skills go, once the session serves any.
    skills: Option<SkillLines>,
    /// Where the lines about services go, once the session serves any.
    services: Option<ServiceLines>,
    /// Where the lines about MCP services go, once the session has any ready.
    mcp: Option<ServiceLines>,
    /// Where the lines about the session's channels go, once it declares any.
    channels: Option<ChannelLines>,
    continuation: Option<Arc<dyn Fn(Value) -> Value + Send + Sync>>,
    /// The writer's queue, held weakly, for the close's own line to the
    /// interpreter when no relay carries it.
    lines: Option<Lines>,
}

/// What hears the lines a kernel sends about child agents -- a spawn, a
/// release, what became of a request -- with the agent that sent each.
pub(crate) type ChildLines = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// What hears the lines the interpreter sends about skills -- a request for a
/// skill's listing or one of its files, a notice of an import -- from
/// whichever thread sent them, inside an execution or not.
pub(crate) type SkillLines = Arc<dyn Fn(Value) + Send + Sync>;

/// What hears the lines a kernel sends about services -- a call of a
/// service's method, a notice that its caller was interrupted -- each naming
/// a kernel the host opened.
pub(crate) type ServiceLines = Arc<dyn Fn(Value) + Send + Sync>;

/// What hears the lines the interpreter sends about the session's channels -- a kernel taking
/// one, an item its holder received, a send to the channel's backend -- on the reader task, so
/// what it records is recorded before any later line is read.
pub(crate) type ChannelLines = Arc<dyn Fn(Value) + Send + Sync>;

/// What the host holds for one kernel.
struct KernelState {
    /// Where what the kernel's agent does is recorded.
    events: Events,
    /// Its outstanding execution, answered or not. One at a time.
    slot: Option<Slot>,
    late: Vec<Late>,
    /// Where its promotions and demotions go, once something registered.
    on_context: Option<ContextChanged>,
    /// Each `runtime.wait` its code has been suspended in long enough for the
    /// interpreter to tell of, by the interpreter's id for it, until it ends.
    waits: BTreeMap<u64, OpenWait>,
}

impl KernelState {
    fn new(events: Events) -> Self {
        Self {
            events,
            slot: None,
            late: Vec::new(),
            on_context: None,
            waits: BTreeMap::new(),
        }
    }
}

/// What an exit is told.
type ExitHook = Arc<dyn Fn() + Send + Sync>;

/// A session's admission, closed: why, and each execution that was running
/// when it closed, with how it ended once it has.
struct Closing {
    by: ClosedBy,
    /// Each execution running at the close, and how it ended once it has.
    live: Vec<(ExecId, Option<ExecutionStatus>)>,
    /// True once every live execution has ended.
    drained: watch::Sender<bool>,
}

/// What a change to the agent's context is handed to.
type ContextChanged = Arc<dyn Fn(ContextChange) + Send + Sync>;

/// A change the agent made to what its model calls are sent, naming turns by
/// id. Nothing here checks that the ids are turns the conversation holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ContextChange {
    /// Send these turns until they are demoted.
    Promote(Vec<u64>),
    /// Stop sending these turns for having been promoted.
    Demote(Vec<u64>),
}

struct Slot {
    id: ExecId,
    waiter: oneshot::Sender<Outcome>,
    /// When it was sent, which its recorded duration counts from.
    submitted: Instant,
    /// What the host has found out and done about it. Dropped with the slot,
    /// which is how its watch learns the slot is free.
    watched: watch::Sender<Watched>,
}

impl Slot {
    /// Whether nothing is waiting for the outcome any more.
    fn abandoned(&self) -> bool {
        self.waiter.is_closed()
    }
}

/// Who is waiting for a request's answer.
enum Query {
    Inventory(oneshot::Sender<Inventory>),
    Cpu(oneshot::Sender<Option<f64>>),
    /// A posted message: how many then waited, or why it was refused.
    Post(oneshot::Sender<Result<usize, String>>),
    Pending(oneshot::Sender<Channels>),
    Tasks(oneshot::Sender<Tasks>),
    Assessment {
        agent: Arc<str>,
        waiter: oneshot::Sender<ApplicationResult>,
    },
    /// A file read: what the interpreter made of it, or why it could not.
    File(oneshot::Sender<Result<Option<FileText>, String>>),
    /// Bindings declared: every kernel has a stub of each.
    Bound(oneshot::Sender<()>),
    /// Restored data installed before any construction or round.
    Restored(oneshot::Sender<Result<(), String>>),
    CutSnapshot(oneshot::Sender<Result<Value, String>>),
    /// The application declared: the answer for each module imported at start, as it comes.
    Imported(mpsc::UnboundedSender<Imported>),
    /// A root constructed in its kernel: what its child is made of, or why it was not.
    Constructed(oneshot::Sender<Result<Value, ImportFailure>>),
    /// The session's channels declared, with each typed direction's schema text, or why they
    /// could not be.
    Declared(oneshot::Sender<Result<Value, ImportFailure>>),
    /// An item the session's owner pushed on one of its channels: how many then waited, or why
    /// it was refused.
    Posted(oneshot::Sender<Result<Posted, PostRefusal>>),
}

/// What the interpreter said of an item the session's owner pushed on a channel, queued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Posted {
    /// How many items then waited.
    pub(crate) pending: usize,
    /// For a request, the id the interpreter gave it: every request's, its delivery's too.
    pub(crate) request: Option<u64>,
}

/// Why the interpreter refused an item the session's owner pushed on a channel, nothing queued:
/// `code` is `full`, `contract`, `closed` or `unknown`, and `problems` what the contract found.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct PostRefusal {
    pub(crate) code: Option<String>,
    pub(crate) message: String,
    #[serde(default)]
    pub(crate) problems: Vec<String>,
}

/// One protocol line from the interpreter, which names the agent it concerns.
#[derive(Deserialize)]
struct Envelope {
    agent: String,
    #[serde(flatten)]
    reply: Reply,
}

/// The interpreter's first line: a `ready` naming no agent, since no kernel
/// exists until the host opens one.
#[derive(Deserialize)]
struct Greeting {
    agent: Option<String>,
    pid: Option<u32>,
    #[serde(flatten)]
    reply: Reply,
}

/// Unknown kinds are ignored, as the interpreter ignores kinds it does not
/// know.
#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum Reply {
    CutSnapshot {
        id: ExecId,
        snapshot: Option<Value>,
        error: Option<String>,
    },
    Restored {
        id: ExecId,
        error: Option<String>,
    },
    /// The interpreter's greeting, which names no agent, or an opened kernel's
    /// answer: built, or the error that kept it from being built.
    Ready {
        version: Option<String>,
        error: Option<String>,
        /// The instance id of a root child, as its kernel says it is built.
        instance: Option<u64>,
    },
    Result(WireResult),
    Inv {
        id: ExecId,
        #[serde(flatten)]
        inventory: Inventory,
    },
    Cpu {
        id: ExecId,
        seconds: Option<f64>,
    },
    /// The answer to a posted message, which carries one of the two.
    Msg {
        id: ExecId,
        pending: Option<usize>,
        error: Option<String>,
    },
    Pending {
        id: ExecId,
        channels: Channels,
    },
    Tasks {
        id: ExecId,
        #[serde(flatten)]
        tasks: Tasks,
    },
    /// The result of the optional application hook, or the exception it raised.
    Assessment {
        id: ExecId,
        #[serde(flatten)]
        result: ApplicationResult,
    },
    /// The answer to a file read: the file, when there was a regular file, or
    /// why there is none to give.
    File {
        id: ExecId,
        file: Option<FileText>,
        error: Option<String>,
    },
    /// A message the agent sent, which nothing asked for; its `send` waits
    /// under `id` for the id the host gives it.
    #[serde(rename = "send")]
    Sent {
        channel: String,
        body: String,
        #[serde(default)]
        id: Option<u64>,
    },
    /// Turns the agent promoted, which nothing asked for either.
    Promote {
        turns: Vec<u64>,
    },
    Demote {
        turns: Vec<u64>,
    },
    /// The agent's code took message `message` -- the id it was posted under
    /// -- from a channel. Sent only once the host has asked to observe, and
    /// only to say so.
    Took {
        exec: Option<ExecId>,
        channel: String,
        message: ExecId,
    },
    /// A part of an RPyC frame for a binding, a connection's close, or a
    /// cancel of requests in flight: the relay's.
    Rpc(Rpc),
    /// A hosted call the interpreter never sent: the relay records it.
    Hosted(Notice),
    /// Every kernel has a stub of each binding the host told of under `id`.
    Bound {
        id: ExecId,
    },
    /// A module of the application the host told of under `id` was imported at start, or
    /// failed to be.
    Imported {
        id: ExecId,
        module: String,
        error: Option<ImportFailure>,
    },
    /// The answer to a construction asked under `id`: what the root's child is
    /// made of, as a spawn line says it of an instance, or why it was not.
    Constructed {
        id: ExecId,
        declaration: Option<Value>,
        error: Option<ImportFailure>,
    },
    /// A `runtime.wait` the agent's code has been suspended in for a while:
    /// what it waits on, and for how long so far.
    Wait {
        wait: u64,
        exec: ExecId,
        on: Vec<event::Awaited>,
        more: u64,
        return_when: event::ReturnWhen,
        timeout: Option<f64>,
        elapsed: f64,
    },
    /// A wait the interpreter told of has ended: how, and after how long.
    Waited {
        wait: u64,
        exec: ExecId,
        how: event::WaitEnd,
        done: Vec<event::Awaited>,
        channels: Vec<String>,
        error: Option<String>,
        elapsed: f64,
    },
    /// A kernel the host asked to end has ended: its loop has stopped and its
    /// thread is done.
    Ended {},
    /// The session's channels declared under `id`, with the schema text of each typed
    /// direction, by channel; or why not.
    Declared {
        id: ExecId,
        schemas: Option<Value>,
        error: Option<ImportFailure>,
    },
    /// The answer to an item pushed on a channel under `id`, which carries one of the two, and,
    /// for a request, the request's id.
    Posted {
        id: ExecId,
        pending: Option<usize>,
        request: Option<u64>,
        error: Option<PostRefusal>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct WireResult {
    id: ExecId,
    #[serde(flatten)]
    status: Status,
    #[serde(flatten)]
    report: Report,
    /// The type of the exception an execution raised.
    #[serde(default)]
    raised: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Status {
    Ok,
    Error { error: String },
    Refused { holder: ExecId },
}

/// The line that tells the interpreter a session's bindings: each one's name,
/// description, and the qualified name of the type its factory returned, in
/// the session's order, and the package directories, as the interpreter sees
/// them, in the order they go on `sys.path`. Handled by the interpreter as a
/// whole, like `open`, rather than by any one kernel.
pub(crate) fn bindings_message(
    bindings: &[crate::harness::bindings::Brief],
    paths: impl IntoIterator<Item = String>,
) -> Value {
    let bindings: Vec<Value> = bindings
        .iter()
        .map(|b| json!({"name": b.name, "description": b.description, "type": b.type_name}))
        .collect();
    let paths: Vec<String> = paths.into_iter().collect();
    json!({"t": "bindings", "bindings": bindings, "paths": paths})
}

/// One module of the application's, as the interpreter answered for its import at start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Imported {
    pub(crate) module: String,
    /// Why it did not import, or `None` when it did.
    pub(crate) error: Option<ImportFailure>,
}

/// Why a module of the application's did not import at start, or why a root
/// its session's owner asked for was not constructed.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct ImportFailure {
    /// `import-failed`, `native-extension-unavailable` or `module-missing`;
    /// for a construction also `class-missing`, `not-an-agent-class`,
    /// `invalid-argument`, `raised`, or `closing` when the session closed
    /// first.
    pub(crate) code: String,
    pub(crate) message: String,
    /// The last 16 KiB of the traceback, or empty when there is none.
    pub(crate) traceback: String,
}

impl ImportFailure {
    /// What an event says of it: the message, then the traceback when there
    /// is one, its control characters but line breaks and tabs escaped.
    pub(crate) fn reason(&self) -> String {
        let Self {
            message, traceback, ..
        } = self;
        crate::harness::skills::printable(&match traceback.is_empty() {
            true => message.clone(),
            false => format!("{message}\n{traceback}"),
        })
    }

    /// The start's error for `module`, which failed so: its code, its message and the end of
    /// its traceback.
    pub(crate) fn into_import(self, module: String) -> InterpreterError {
        let Self {
            code,
            message,
            traceback,
        } = self;
        InterpreterError::Import {
            module,
            reason: format!("({code}): {message}\n{}", traceback.trim_end()),
        }
    }
}

impl Interpreter {
    /// Start the interpreter in `container` and wait for it to greet. It holds
    /// no kernel until [`Interpreter::open`] opens one.
    ///
    /// The container must have the payload's mounts, as every session's
    /// primary does, and its user bootstrapped. Without the payload, podman's
    /// own error is what the startup error carries.
    pub(crate) async fn start(
        container: &Container,
        events: Events,
        rpyc: Option<&str>,
        workdir: Option<&Path>,
    ) -> Result<Self, InterpreterError> {
        let python = format!("{PAYLOAD_MOUNT}/bin/python3");
        let program = format!("{PACKAGE_MOUNT}/{PROGRAM}");
        let argv: Vec<String> = [python.as_str()]
            .into_iter()
            .chain(ARGS)
            .chain([program.as_str(), PACKAGE_MOUNT])
            .chain(rpyc)
            .map(String::from)
            .collect();
        let mut options = ExecOptions::new();
        if let Some(dir) = workdir {
            options = options.with_workdir(dir);
        }
        let child = container.exec_stdio_in_own_group(&argv, &options).await?;
        let mut interpreter = Self::from_child(child, events).await?;
        interpreter.process = None; // the podman client is not the interpreter
        if let (Ok(init), Some(pid)) = (container.pinned().await, interpreter.namespace_pid) {
            interpreter.process = tokio::task::spawn_blocking(move || {
                super::process_view::container_process(init, pid)
            })
            .await
            .ok()
            .and_then(Result::ok)
            .map(Arc::new);
        }
        Ok(interpreter)
    }

    /// Drive the interpreter `child` runs, over its three piped streams,
    /// recording to `events` what crosses them.
    pub(super) async fn from_child(child: Child, events: Events) -> Result<Self, InterpreterError> {
        Self::from_child_policy(child, events, false).await
    }

    pub(super) async fn from_child_policy(
        mut child: Child,
        events: Events,
        children_blocked: bool,
    ) -> Result<Self, InterpreterError> {
        let child_pid = child.id();
        let pin = child_pid
            .and_then(|pid| crate::proc_pin::ProcPin::open(pid).ok())
            .map(Arc::new);
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(InterpreterError::Startup(
                "its stdio was not piped".to_string(),
            ));
        };
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let drain = tokio::spawn(drain_stderr(stderr, Arc::clone(&tail), events.clone()));
        let mut interpreter =
            Self::connect(stdout, stdin, exit_cause(child, drain, tail), events).await?;
        interpreter.children_blocked = children_blocked;
        if interpreter.namespace_pid == child_pid {
            interpreter.process = pin
                .and_then(|pin| super::process_view::ProcessView::startup(pin).ok())
                .map(Arc::new);
        }
        Ok(interpreter)
    }

    /// Wait for the greeting on `replies`, then start the reader and writer
    /// tasks. `ended` is awaited once `replies` closes, or the greeting fails,
    /// and says why.
    ///
    /// When `events` records, the interpreter is asked to say when an agent's
    /// code takes a message, which nothing else needs to know: asked before any
    /// kernel exists, so every kernel says so.
    pub(super) async fn connect<R, W, E>(
        replies: R,
        requests: W,
        ended: E,
        events: Events,
    ) -> Result<Self, InterpreterError>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
        E: Future<Output = String> + Send + 'static,
    {
        let mut replies = BufReader::new(replies);
        let (version, namespace_pid) = match greeting(&mut replies).await {
            Ok(version) => version,
            Err(problem) => {
                // Closing its stdin is what lets a live interpreter exit,
                // rather than waiting out `ended`'s grace.
                drop(requests);
                let cause = ended.await;
                return Err(InterpreterError::Startup(format!("{problem}; {cause}")));
            }
        };
        let (lines, queued) = mpsc::unbounded_channel();
        let table = Arc::new(Mutex::new(Table {
            events: events.clone(),
            lines: Some(Lines::Open(lines.clone()).downgrade()),
            ..Table::default()
        }));
        if events.is_on() {
            let _ = lines.send(format!("{}\n", json!({"t": "observe"})));
        }
        tokio::spawn(write_requests(requests, queued, Arc::clone(&table)));
        let lines = Lines::Open(lines);
        tokio::spawn(read_replies(
            replies,
            Arc::clone(&table),
            lines.downgrade(),
            ended,
        ));
        Ok(Self {
            table,
            lines,
            version: version.into(),
            events,
            agent: PRIMARY.into(),
            process: None,
            namespace_pid,
            children_blocked: false,
        })
    }

    /// A handle on this interpreter that does not keep it alive: dropping
    /// every other handle still closes its stdin, and what is sent through
    /// this one fails as [`InterpreterError::Gone`] from then on. For a task
    /// that runs as long as something else does, like a slot's watch.
    pub(crate) fn downgrade(&self) -> Self {
        Self {
            table: Arc::clone(&self.table),
            lines: self.lines.downgrade(),
            version: Arc::clone(&self.version),
            events: self.events.clone(),
            agent: Arc::clone(&self.agent),
            process: self.process.clone(),
            namespace_pid: self.namespace_pid,
            children_blocked: self.children_blocked,
        }
    }

    /// A handle on the same interpreter addressing `agent`'s kernel, whose
    /// events are that agent's.
    pub(crate) fn for_agent(&self, agent: &str) -> Self {
        Self {
            table: Arc::clone(&self.table),
            lines: self.lines.clone(),
            version: Arc::clone(&self.version),
            events: self.events.for_agent(agent),
            agent: agent.into(),
            process: self.process.clone(),
            namespace_pid: self.namespace_pid,
            children_blocked: self.children_blocked,
        }
    }

    /// How long each step of watching an execution takes.
    pub(crate) fn timings(&self) -> Timings {
        lock(&self.table).timings
    }

    /// Shorten the steps of watching an execution, for a test.
    #[cfg(test)]
    pub(crate) fn set_timings(&self, timings: Timings) {
        lock(&self.table).timings = timings;
    }

    /// The Python version the interpreter reported when it started, such as
    /// `3.13.15`.
    pub(crate) fn children_blocked(&self) -> bool {
        self.children_blocked
    }

    pub(crate) fn process_view(&self) -> Option<Arc<super::process_view::ProcessView>> {
        self.process.clone()
    }

    pub(crate) fn agent_name(&self) -> &str {
        &self.agent
    }

    pub(crate) fn version(&self) -> &str {
        &self.version
    }

    /// Where this handle's agent's events are recorded.
    pub(crate) fn events(&self) -> &Events {
        &self.events
    }

    /// Open a kernel for `agent` and wait until it is built: the primary
    /// agent's on the interpreter's main thread, where an interrupt reaches it,
    /// and any other on a thread of its own. The relay attached by then, when
    /// the session has bindings, carries its hosted calls.
    ///
    /// One the interpreter could not build fails with why, and one it never
    /// answers for fails once [`READY_TIMEOUT`] has passed.
    pub(crate) async fn open(&self, agent: &str) -> Result<(), InterpreterError> {
        self.opened(
            agent,
            json!({"t": "open", "agent": agent, "main": agent == PRIMARY}),
        )
        .await
        .map(|_| ())
    }

    /// [`Interpreter::open`] a child agent's kernel, on a thread of its own,
    /// with `child` saying what kind of child it is and where what its parent
    /// gave it waits in the interpreter. A root child's instance id, which the
    /// interpreter gives it as it is built.
    pub(crate) async fn open_child(
        &self,
        agent: &str,
        child: Value,
    ) -> Result<Option<u64>, InterpreterError> {
        self.opened(
            agent,
            json!({"t": "open", "agent": agent, "main": false, "child": child}),
        )
        .await
    }

    /// Send `open`, the line that opens `agent`'s kernel, and wait until it
    /// is built.
    async fn opened(&self, agent: &str, open: Value) -> Result<Option<u64>, InterpreterError> {
        let (waiter, receiver) = oneshot::channel();
        {
            let mut table = lock(&self.table);
            table.open()?;
            table.opening.insert(agent.to_string(), waiter);
            let events = self.events.for_agent(agent);
            table
                .kernels
                .entry(agent.into())
                .or_insert_with(|| KernelState::new(events));
            for relay in &table.relays {
                relay.opened(agent);
            }
            self.send(open)?;
        }
        let not_opened = |reason| InterpreterError::Open {
            agent: agent.to_string(),
            reason,
        };
        let Ok(answered) = tokio::time::timeout(READY_TIMEOUT, answer(&self.table, receiver)).await
        else {
            lock(&self.table).opening.remove(agent);
            return Err(not_opened(format!(
                "it did not report ready within {READY_TIMEOUT:?}"
            )));
        };
        answered?.map_err(not_opened)
    }

    /// Construct, in this handle's kernel -- a root's, opened with a construct
    /// record -- the agent class instance `construct` describes (its `class`,
    /// `args` and `aliases`), and wait for the answer: what the root's child is
    /// made of, or why it was not constructed. No bound: a construction runs
    /// the application's own code, which ends when it does, and the session's
    /// close answers one it comes to.
    pub(crate) async fn construct(
        &self,
        construct: &Value,
    ) -> Result<Result<Value, ImportFailure>, InterpreterError> {
        let line = json!({
            "t": "construct", "class": construct["class"], "args": construct["args"],
            "aliases": construct["aliases"],
        });
        let receiver = self.request(line, Query::Constructed, |_, _| {})?;
        answer(&self.table, receiver).await
    }

    /// Tell `agent`'s kernel to end -- its requests, its tasks, its loop, its
    /// thread -- and wait for it to say it has, at most `within`. Whether it
    /// did: one that did not is still running code that never yields, and is
    /// left to the session's end. A kernel that ended is forgotten here, and
    /// by the relay.
    pub(crate) async fn end(&self, agent: &str, within: Duration) -> bool {
        let (waiter, receiver) = oneshot::channel();
        {
            let mut table = lock(&self.table);
            if table.open().is_err() {
                return true;
            }
            let id = table.next_id();
            table.ending.insert(agent.to_string(), waiter);
            if self
                .send(json!({"t": "end", "agent": agent, "id": id}))
                .is_err()
            {
                return true;
            }
        }
        // A closed sender is an interpreter gone, with every kernel in it.
        tokio::time::timeout(within, receiver).await.is_ok()
    }

    /// Cancel and interrupt each execution still holding a kernel's slot that
    /// was live at the close: the terminating step, for every agent. An
    /// interrupt reaches only the primary's thread; another kernel's execution
    /// ends at the cancel, or not at all.
    pub(crate) fn stop_live(&self) {
        let live: Vec<(Arc<str>, ExecId)> = {
            let table = lock(&self.table);
            let Some(closing) = &table.closing else {
                return;
            };
            table
                .kernels
                .iter()
                .filter_map(|(agent, kernel)| Some((Arc::clone(agent), kernel.slot.as_ref()?.id)))
                .filter(|(_, id)| {
                    closing
                        .live
                        .iter()
                        .any(|(live, end)| live == id && end.is_none())
                })
                .collect()
        };
        for (agent, id) in live {
            let handle = self.for_agent(&agent);
            handle.cancel(id);
            handle.interrupt(id, false);
        }
    }

    /// Executions holding a kernel slot now, read under the same lock that changes them.
    pub(crate) fn occupied_slots(&self) -> Vec<(String, ExecId)> {
        self.execution_snapshot().1
    }

    /// Slots and the last allocated execution id, from one hold of the table lock.
    pub(crate) fn execution_snapshot(&self) -> (u64, Vec<(String, ExecId)>) {
        let table = lock(&self.table);
        let running = table
            .kernels
            .iter()
            .filter_map(|(agent, kernel)| Some((agent.to_string(), kernel.slot.as_ref()?.id)))
            .collect();
        (table.last_id, running)
    }

    /// Hand each line a kernel sends about child agents to `lines`, from now
    /// on.
    pub(crate) fn attach_children(&self, lines: ChildLines) {
        lock(&self.table).children = Some(lines);
    }

    /// Hand each line the interpreter sends about skills to `lines`, from now
    /// on. Until then each request is answered that the session serves none.
    pub(crate) fn attach_skills(&self, lines: SkillLines) {
        lock(&self.table).skills = Some(lines);
    }

    /// Hand each line a kernel sends about services to `lines`, from now on.
    /// Until then each call is answered that the session serves none.
    pub(crate) fn attach_services(&self, lines: ServiceLines) {
        lock(&self.table).services = Some(lines);
    }

    /// Hand each line a kernel sends about MCP services in particular -- a
    /// relist -- to `lines`, from now on. Until then each is answered that
    /// the session has none ready.
    pub(crate) fn attach_mcp(&self, lines: ServiceLines) {
        lock(&self.table).mcp = Some(lines);
    }

    /// An id from the interpreter's one counter, which no request, message or execution shares:
    /// an item an agent sends on an external channel is given one.
    pub(crate) fn mint(&self) -> ExecId {
        lock(&self.table).next_id()
    }

    /// Answer explicit recovery-selection calls in the same order as interpreter protocol lines.
    pub(crate) fn attach_continuation(&self, hook: Arc<dyn Fn(Value) -> Value + Send + Sync>) {
        lock(&self.table).continuation = Some(hook);
    }

    /// Hand each line about external channels to the session's channel registry.
    pub(crate) fn attach_channels(&self, lines: ChannelLines) {
        lock(&self.table).channels = Some(lines);
    }

    /// Declare the session's channels, `entries`, before any kernel opens, and wait for the
    /// interpreter to have made each, within `bound`: a typed contract imports the application's
    /// code, which the interpreter does on a thread of its own. The JSON Schema text of each
    /// typed direction, by channel and direction; or `Err` with why one could not be made.
    pub(crate) async fn declare_channels(
        &self,
        entries: Value,
        bound: Duration,
    ) -> Result<Value, InterpreterError> {
        let receiver = self.request(
            json!({"t": "channels", "channels": entries}),
            Query::Declared,
            |_, _| {},
        )?;
        let declared = match tokio::time::timeout(bound, answer(&self.table, receiver)).await {
            Ok(answered) => answered?,
            Err(_) => {
                return Err(InterpreterError::Import {
                    module: "the session's channels".to_string(),
                    reason: format!("were not declared within {bound:?}"),
                });
            }
        };
        declared.map_err(|failure| failure.into_import("the session's channels".to_string()))
    }

    /// Keep fresh host identities above saved delivery identities; never reuses an old request slot.
    pub(crate) fn reserve_ids_through(&self, id: u64) {
        let mut table = lock(&self.table);
        table.last_id = table.last_id.max(id);
    }

    /// Queue `line`, an item pushed on one of the session's channels, under an id of its own,
    /// which `before` is given under the lock the line is sent under, before it is sent: the
    /// item's delivery id, recorded before the holder's taking it can be heard. The future says
    /// how many items then waited, or why the interpreter refused it.
    pub(crate) fn post_item(
        &self,
        line: Value,
        before: &mut dyn FnMut(ExecId),
    ) -> Result<
        impl Future<Output = Result<Result<Posted, PostRefusal>, InterpreterError>> + Send + use<>,
        InterpreterError,
    > {
        let receiver = self.request(line, Query::Posted, |_, id| before(id))?;
        let table = Arc::clone(&self.table);
        Ok(async move { answer(&table, receiver).await })
    }

    /// Tell the interpreter the session's skills, before anything runs, as
    /// [`Interpreter::declare_bindings`] tells it the bindings.
    pub(crate) fn declare_skills(&self, message: &Value) {
        self.lines.send(format!("{message}\n"));
    }

    /// Read portable queue/result state while the cut holds every kernel loop.
    pub(crate) async fn cut_snapshot(&self) -> Result<Result<Value, String>, InterpreterError> {
        let receiver = self.request(
            json!({"t": "continuation.snapshot"}),
            Query::CutSnapshot,
            |_, _| {},
        )?;
        answer(&self.table, receiver).await
    }

    /// End a request before closing. Suspension runs on the protocol thread; decoding a
    /// backend's already-accepted typed reply requires the holder loop to remain running.
    pub(crate) async fn suspend_channel_request(
        &self,
        agent: &str,
        request: u64,
        outcome: &str,
        value: Value,
    ) -> Result<(), InterpreterError> {
        let receiver = self.request(
            json!({"t":"channel.suspend", "agent":agent, "request":request,
                "outcome":outcome, "value":value}),
            Query::Restored,
            |_, _| {},
        )?;
        answer(&self.table, receiver)
            .await?
            .map_err(InterpreterError::Refused)
    }

    /// Install decoded JSON recovery data and its full manifest before any kernel runs.
    pub(crate) async fn restore_continuation(
        &self,
        data: serde_json::Map<String, Value>,
        manifest: Value,
    ) -> Result<(), InterpreterError> {
        let receiver = self.request(
            json!({"t": "continuation.restore", "data": data, "manifest": manifest}),
            Query::Restored,
            |_, _| {},
        )?;
        tokio::time::timeout(Duration::from_secs(30), answer(&self.table, receiver))
            .await
            .map_err(|_| InterpreterError::Import {
                module: "restored continuation data".into(),
                reason: "was not installed within 30 seconds".into(),
            })??
            .map_err(InterpreterError::Refused)
    }

    /// Queue `line` for the kernel it names, as it is: one the session sends
    /// about child agents. Dropped once nothing more can be sent.
    pub(crate) fn tell(&self, line: Value) {
        if lock(&self.table).open().is_ok() {
            self.lines.send(format!("{line}\n"));
        }
    }

    /// Watermark for executions admitted before a host-opened preparation round starts.
    pub(crate) fn execution_watermark(&self) -> u64 {
        lock(&self.table).last_id
    }

    /// Submit `source` to run in the agent's namespace.
    ///
    /// While another execution is outstanding -- running, or recorded
    /// unresolved -- nothing is sent, and the outcome is already
    /// [`Outcome::Refused`] naming it. An unanswered execution may still be
    /// running, so its slot is not free.
    ///
    /// Taking the slot starts its watch (see [`recovery::watch`]), which runs
    /// until the slot is free again. Must be called within a runtime.
    #[cfg(test)]
    pub(crate) fn submit(&self, source: &str) -> Result<Execution, InterpreterError> {
        self.submit_call(source, None)
    }

    /// Submit with the provider tool-call id, when this came from a model.
    pub(crate) fn submit_call(
        &self,
        source: &str,
        call: Option<String>,
    ) -> Result<Execution, InterpreterError> {
        let (waiter, receiver) = oneshot::channel();
        let (told, watched) = watch::channel(Watched::default());
        let mut table = lock(&self.table);
        table.open()?;
        let id = table.next_id();
        // Decided under the lock the slot is claimed under, so an execution is
        // either running at the close or refused by it, never both.
        if let Some(closing) = &table.closing {
            let by = closing.by.clone();
            self.events.emit(Payload::ExecRefused {
                source: source.to_string(),
                call,
                execid: id.public(),
                holder: None,
                reason: Refusal::Closed,
            });
            return Err(Closed::from(by).into());
        }
        let timings = table.timings;
        let kernel = table.kernel(&self.agent, &self.events);
        let queued = match &kernel.slot {
            Some(slot) => {
                let holder = slot.id;
                // Read here, under the lock, rather than asked for: a
                // refusal behind an abandoned execution reports what the
                // watch last found and waits on nothing.
                let checked = slot
                    .abandoned()
                    .then(|| slot.watched.borrow().verdict)
                    .flatten();
                self.events.emit(Payload::ExecRefused {
                    source: source.to_string(),
                    call,
                    execid: id.public(),
                    holder: Some(holder.public()),
                    reason: Refusal::Held,
                });
                let _ = waiter.send(Outcome::Refused { holder, checked });
                false
            }
            None => {
                // Recorded before it is sent, so nothing the execution does
                // can be recorded ahead of it.
                self.events.emit_with(|| Payload::ExecSubmitted {
                    call,
                    execid: id.public(),
                    source: source.to_string(),
                });
                // Queued under the lock, so the wire order is the order the
                // slot was claimed in.
                self.send(json!({"t": "exec", "agent": &*self.agent, "id": id, "src": source}))?;
                kernel.slot = Some(Slot {
                    id,
                    waiter,
                    submitted: Instant::now(),
                    watched: told,
                });
                tokio::spawn(recovery::watch(
                    self.downgrade(),
                    id,
                    timings,
                    watched.clone(),
                ));
                true
            }
        };
        drop(table);
        Ok(Execution {
            id,
            agent: Arc::clone(&self.agent),
            queued,
            receiver,
            settled: None,
            table: Arc::clone(&self.table),
            watched,
        })
    }

    /// List what the agent's namespace holds. Answered on the agent's event
    /// loop, so it waits for as long as that loop is not turning -- which is
    /// what makes it the liveness probe.
    pub(crate) async fn inventory(&self) -> Result<Inventory, InterpreterError> {
        self.query("inv", Query::Inventory).await
    }

    /// The CPU time, in seconds, the thread running the agent's loop has used;
    /// `None` when the interpreter could not read its clock.
    ///
    /// Answered beside the loop rather than on it, so it answers while the
    /// loop is not turning. Two readings tell a loop spinning in Python from
    /// one blocked in a system call -- a healthy `subprocess.run`, say. No
    /// answer at all means nothing in the interpreter can run: native code is
    /// holding the GIL.
    pub(crate) async fn cpu(&self) -> Result<Option<f64>, InterpreterError> {
        self.query("cpu", Query::Cpu).await
    }

    /// Queue `body` on the agent's `channel`.
    ///
    /// It is queued for the interpreter when this returns, behind everything
    /// sent before it, so a later [`Interpreter::pending`] counts it. The
    /// future says whether the channel took it, and how many messages then
    /// waited; a refusal is [`InterpreterError::Refused`], and one past
    /// [`MESSAGE_MAX`] is refused here, without being sent.
    pub(crate) fn post(
        &self,
        channel: &str,
        body: &str,
    ) -> Result<
        impl Future<Output = Result<usize, InterpreterError>> + Send + 'static,
        InterpreterError,
    > {
        self.posting(channel, body, None)
    }

    /// [`Interpreter::post`] of a `/name` directive the user typed, naming
    /// `skill`, which `source` serves: the agent's delivery of it names the
    /// skill, and `skill.directive.received` follows its `message.sent`.
    pub(crate) fn post_directive(
        &self,
        channel: &str,
        body: &str,
        skill: &str,
        source: &str,
    ) -> Result<
        impl Future<Output = Result<usize, InterpreterError>> + Send + use<>,
        InterpreterError,
    > {
        self.posting(channel, body, Some((skill, source)))
    }

    /// Queue `body` on `channel`, as a directive naming `(skill, source)` when
    /// `directive` holds one.
    fn posting(
        &self,
        channel: &str,
        body: &str,
        directive: Option<(&str, &str)>,
    ) -> Result<
        impl Future<Output = Result<usize, InterpreterError>> + Send + use<>,
        InterpreterError,
    > {
        let lifecycle = lock(&self.table)
            .context_fence
            .as_ref()
            .and_then(std::sync::Weak::upgrade);
        let _admission = lifecycle
            .as_ref()
            .map(|lifecycle| lifecycle.cut_admission());
        if lifecycle
            .as_ref()
            .is_some_and(|lifecycle| lifecycle.paused())
        {
            return Err(InterpreterError::Refused(
                "the session is paused for a continuation cut; retry after it resumes".into(),
            ));
        }
        if body.len() > MESSAGE_MAX {
            return Err(InterpreterError::Refused(format!(
                "the message is {} bytes, past the {MESSAGE_MAX} a channel carries",
                body.len()
            )));
        }
        let mut line = json!({"t": "msg", "channel": channel, "body": body});
        if let Some((skill, _)) = directive {
            line["skill"] = json!(skill);
        }
        // Recorded before it is sent, so the agent's taking it -- which can
        // reach the host ahead of the answer to this -- is recorded after.
        let receiver = self.request(line, Query::Post, |_, id| {
            self.events.emit_with(|| Payload::MessageSent {
                message: id.message(),
                channel: channel.to_string(),
                from: USER_END.to_string(),
                to: self.events.end(),
                sender: Some(USER_END.to_string()),
                body: body.to_string(),
            });
            if let Some((skill, source)) = directive {
                self.events.emit_with(|| Payload::SkillDirectiveReceived {
                    skill: skill.to_string(),
                    source: source.to_string(),
                    message: id.message(),
                    channel: channel.to_string(),
                });
            }
        })?;
        let table = Arc::clone(&self.table);
        Ok(async move {
            answer(&table, receiver)
                .await?
                .map_err(InterpreterError::Refused)
        })
    }

    /// Each of the agent's channels: what waits unread, and what was ever
    /// delivered. A message posted before this is asked is counted.
    pub(crate) async fn pending(&self) -> Result<Channels, InterpreterError> {
        self.query("pending", Query::Pending).await
    }

    /// The tasks still running on the agent's event loop, other than the
    /// runtime's own. Answered on that loop, so it waits for as long as the
    /// loop is not turning.
    pub(crate) fn loop_agents(&self) -> Vec<String> {
        lock(&self.table)
            .kernels
            .keys()
            .map(|agent| agent.to_string())
            .collect()
    }

    pub(crate) async fn hold_tasks(
        &self,
        acquired: impl FnOnce(TaskHold),
    ) -> Result<Tasks, InterpreterError> {
        let hold = self.mint();
        acquired(TaskHold {
            interpreter: self.downgrade(),
            hold,
        });
        let receiver = self.request(json!({"t":"tasks", "hold":hold}), Query::Tasks, |_, _| {})?;
        answer(&self.table, receiver).await
    }

    pub(crate) async fn tasks(&self) -> Result<Tasks, InterpreterError> {
        self.query("tasks", Query::Tasks).await
    }

    /// Session-wide attributed writers, including descendants of agents whose kernels ended.
    pub(crate) async fn writers(&self) -> Result<Tasks, InterpreterError> {
        self.query("writers", Query::Tasks).await
    }

    /// The hook queries still registered for this agent, for tests of timeout and retirement.
    #[cfg(test)]
    pub(crate) fn pending_assessments(&self) -> usize {
        lock(&self.table)
            .queries
            .values()
            .filter(
                |query| matches!(query, Query::Assessment { agent, .. } if agent == &self.agent),
            )
            .count()
    }

    /// Run the optional application assessment hook on this agent's loop.
    /// `None` if this agent has no instance, or the base method returned none.
    pub(crate) async fn assess(&self) -> Result<ApplicationResult, InterpreterError> {
        let (waiter, receiver) = oneshot::channel();
        let id = self.ask(
            json!({"t": "assess"}),
            Query::Assessment {
                agent: Arc::clone(&self.agent),
                waiter,
            },
            |_, _| {},
        )?;
        // When the owner gives up waiting, the hook may keep running, but its reply no longer
        // owns a registration in the host's query table.
        let _registration = AssessmentRegistration {
            table: Arc::clone(&self.table),
            id,
        };
        answer(&self.table, receiver).await
    }

    /// The text of the regular file at `path` in the interpreter's container,
    /// as much of it as `max` bytes hold and never part of a character, and
    /// the file's whole size. `None` when `path` is not a regular file. A file
    /// that is not UTF-8 is an error, not an empty answer, and so is a read
    /// the interpreter does not answer within [`READY_TIMEOUT`].
    pub(crate) async fn read_file(
        &self,
        path: &Path,
        max: usize,
    ) -> Result<Option<FileText>, InterpreterError> {
        let receiver = self.request(
            json!({"t": "file", "path": &*path.to_string_lossy(), "max": max}),
            Query::File,
            |_, _| {},
        )?;
        let answered = tokio::time::timeout(READY_TIMEOUT, answer(&self.table, receiver))
            .await
            .map_err(|_| InterpreterError::Read(format!("no answer within {READY_TIMEOUT:?}")))??;
        answered.map_err(InterpreterError::Read)
    }

    /// The session's admission, without a way to send: what decides whether a
    /// submission runs, and what was running when it closed.
    pub(crate) fn gate(&self) -> Gate {
        Gate {
            table: Arc::clone(&self.table),
        }
    }

    /// What lists the waits every kernel's code is suspended in, without a
    /// way to send.
    pub(crate) fn waits(&self) -> Waits {
        Waits {
            table: Arc::clone(&self.table),
        }
    }

    /// Call `exited` once the interpreter has exited, before anything waiting
    /// on it hears. Replaces any earlier hook.
    pub(crate) fn on_exit(&self, exited: impl Fn() + Send + Sync + 'static) {
        lock(&self.table).on_exit = Some(Arc::new(exited));
    }

    /// Carry hosted calls through `relay`, built over [`Interpreter::relay_line`]: from now on
    /// the interpreter's `rpc` lines and its notices for a binding it holds go to it, for each
    /// kernel opened from now on, and the session's close reaches it with admission's.
    pub(crate) fn attach_relay(&self, relay: Relay) {
        lock(&self.table).relays.push(relay);
    }

    /// Tell the interpreter more bindings -- `message` is [`bindings_message`]'s -- now, and
    /// return what waits for it to say that every kernel has a stub of each, at most
    /// [`READY_TIMEOUT`]. The wait is apart from the send: a cut that holds the interpreter
    /// holds the answer too, and a caller can wait for it without stopping its other work.
    pub(crate) fn bind(
        &self,
        message: Value,
    ) -> impl Future<Output = Result<(), String>> + Send + 'static {
        let sent = self
            .request(message, Query::Bound, |_, _| {})
            .map_err(|e| e.to_string());
        let table = Arc::clone(&self.table);
        async move {
            match tokio::time::timeout(READY_TIMEOUT, answer(&table, sent?)).await {
                Ok(bound) => bound.map_err(|e| e.to_string()),
                Err(_) => Err(format!(
                    "the interpreter did not bind it within {READY_TIMEOUT:?}"
                )),
            }
        }
    }

    /// Tell the interpreter the session's application code, before any kernel opens: `paths`,
    /// its directories as the interpreter sees them, go on `sys.path` before the workspace, and
    /// `imports` are imported in order on a thread of its own. Handled by the interpreter as a
    /// whole, like `bindings`, rather than by any one kernel. Waits for its answer for each
    /// module, each within `bound`, calling `answered` with each; done at the first that did not
    /// import, or did not answer in time.
    pub(crate) async fn provision(
        &self,
        paths: &[String],
        imports: &[String],
        bound: Duration,
        mut answered: impl FnMut(&Imported),
    ) -> Result<(), InterpreterError> {
        let (sender, mut answers) = mpsc::unbounded_channel();
        let line = json!({"t": "application", "paths": paths, "imports": imports});
        let id = self.ask(line, Query::Imported(sender), |_, _| {})?;
        let imported = async {
            for module in imports {
                let imported = match tokio::time::timeout(bound, answers.recv()).await {
                    Ok(Some(imported)) => imported,
                    Ok(None) => return Err(InterpreterError::Gone(lock(&self.table).cause())),
                    Err(_) => {
                        let reason = format!("within {bound:?}");
                        return Err(InterpreterError::Import {
                            module: module.clone(),
                            reason,
                        });
                    }
                };
                answered(&imported);
                if let Some(failure) = imported.error {
                    return Err(failure.into_import(imported.module));
                }
            }
            Ok(())
        }
        .await;
        // Answers come one per module, so the query is kept until the last is in.
        lock(&self.table).queries.remove(&id);
        imported
    }

    /// Queue `line` as it is, for a test that speaks the protocol itself.
    #[cfg(test)]
    pub(crate) fn send_line(&self, line: Value) {
        self.lines.send(format!("{line}\n"));
    }

    /// What a relay sends the interpreter through: a line queued for the writer, which never
    /// waits, held weakly, so the relay does not keep the interpreter's stdin open.
    pub(crate) fn relay_line(&self) -> super::hosted::ToInterpreter {
        let lines = self.lines.downgrade();
        Arc::new(move |line: Value| {
            lines.send(format!("{line}\n"));
        })
    }

    /// Tell the interpreter the session's bindings, before anything runs: what
    /// `runtime.facilities` answers in every kernel, and the package directories
    /// that go on `sys.path`. `message` is [`bindings_message`]'s. Queued behind
    /// nothing but what the start already sent, so it arrives before the first
    /// execution.
    pub(crate) fn declare_bindings(&self, message: &Value) {
        self.lines.send(format!("{message}\n"));
    }

    /// Close the interpreter's stdin, which is its signal to exit, whatever
    /// else still holds a handle on it. Nothing more can be sent.
    pub(crate) fn hang_up(&self) {
        let mut table = lock(&self.table);
        table.stopping = true;
        if table.ended.is_none() {
            table.ended = Some("the host closed its input".into());
        }
        // The writer's sign to stop: every line it is given otherwise ends
        // with a newline.
        self.lines.send(String::new());
    }

    /// Wait until the interpreter has exited and everything it left was
    /// settled.
    pub(crate) fn gone(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut gone = lock(&self.table).gone.subscribe();
        async move {
            let _ = gone.wait_for(|gone| *gone).await;
        }
    }

    /// The session is about to stop the interpreter: its exit, when it
    /// comes, is the session's doing rather than a death.
    pub(crate) fn expect_exit(&self) {
        lock(&self.table).stopping = true;
    }

    /// Where the messages the agent sends to the user arrive, in the order
    /// it sent them. One subscriber at a time: subscribing again ends the
    /// previous one, as the interpreter exiting does. A message is held until
    /// received, and the agent is held back while a window of them are.
    pub(crate) fn subscribe(&self) -> Sent {
        let (outbox, receiver) = mpsc::unbounded_channel();
        let mut table = lock(&self.table);
        if table.ended.is_none() {
            table.outbox = Some(outbox);
        }
        Sent {
            receiver,
            interpreter: self.clone(),
        }
    }

    /// Tell the interpreter the user received `message`, which the agent sent
    /// on `channel`, which makes room for the agent to send another.
    fn received(&self, channel: &str, message: ExecId) {
        let mut table = lock(&self.table);
        self.events.emit(Payload::MessageReceived {
            execid: None,
            message: message.message(),
            channel: channel.to_string(),
            from: self.events.end(),
            to: USER_END.to_string(),
        });
        if table.open().is_ok() {
            acknowledge(&mut table, &self.lines, &self.agent, channel);
        }
    }

    /// Send a request of `kind` and wait for its answer, which `waiting`
    /// says how to deliver.
    async fn query<T>(
        &self,
        kind: &str,
        waiting: fn(oneshot::Sender<T>) -> Query,
    ) -> Result<T, InterpreterError> {
        let receiver = self.request(json!({"t": kind}), waiting, |_, _| {})?;
        answer(&self.table, receiver).await
    }

    /// Queue the request `fields`, addressed to this handle's kernel under an
    /// id of its own, and register `waiting` for its answer. `before` is
    /// called with the id under the lock the request is sent under, before it
    /// is sent.
    fn request<T>(
        &self,
        fields: Value,
        waiting: fn(oneshot::Sender<T>) -> Query,
        before: impl FnOnce(&mut Table, ExecId),
    ) -> Result<oneshot::Receiver<T>, InterpreterError> {
        let (waiter, receiver) = oneshot::channel();
        self.ask(fields, waiting(waiter), before)?;
        Ok(receiver)
    }

    /// [`Interpreter::request`], with `query` registered for its answers: its id.
    fn ask(
        &self,
        mut fields: Value,
        query: Query,
        before: impl FnOnce(&mut Table, ExecId),
    ) -> Result<ExecId, InterpreterError> {
        let mut table = lock(&self.table);
        table.open()?;
        let id = table.next_id();
        before(&mut table, id);
        fields["agent"] = json!(&*self.agent);
        fields["id"] = json!(id);
        self.send(fields)?;
        table.queries.insert(id, query);
        Ok(id)
    }

    /// Ask the interpreter to cancel execution `id`'s task, which raises
    /// `CancelledError` at the await it is suspended on. Sent only while `id`
    /// holds the slot.
    ///
    /// Delivered through the agent's loop, so it does nothing for an execution
    /// that has stopped yielding until it yields again. The execution may
    /// catch the cancellation, so this frees nothing: its reply does.
    pub(crate) fn cancel(&self, id: ExecId) {
        self.stop(
            id,
            None,
            json!({"t": "cancel", "agent": &*self.agent, "id": id}),
            Payload::ExecCancelSent {
                execid: id.public(),
            },
            |_| {},
        );
    }

    /// Ask the interpreter to raise `KeyboardInterrupt` in execution `id`,
    /// which ends one that has stopped yielding or is blocked in a call such
    /// as `waitpid`. Sent only while `id` holds the slot.
    ///
    /// It lands only in agent code: in `id`'s own; or, with `runaway`, in
    /// whatever agent code is keeping the loop from turning -- a task another
    /// execution left running, say; or, while `id` has not started, in
    /// whatever keeps it from starting, which is such a task too, since ending
    /// it is what lets `id` start. It does nothing to an execution suspended
    /// on an await, whose remedy is [`Interpreter::cancel`].
    pub(crate) fn interrupt(&self, id: ExecId, runaway: bool) {
        self.interrupting(id, runaway, None, |_| {});
    }

    /// [`Interpreter::interrupt`] of a runaway, as the host sends one on its
    /// own account rather than for the user: noted in `id`'s [`Watched`] as it
    /// is sent, so it is never noted for one that was not.
    ///
    /// Sent only if no interrupt has been sent for `id` since the count was
    /// `seen` (see [`Interpreter::interrupts`]), which is how a decision made on
    /// a check's findings is held to the thread those findings were of. Says
    /// whether it was sent.
    pub(crate) fn interrupt_runaway(&self, id: ExecId, seen: u32) -> bool {
        self.interrupting(id, true, Some(seen), |watched| watched.interrupted = true)
    }

    fn interrupting(
        &self,
        id: ExecId,
        runaway: bool,
        since: Option<u32>,
        noted: impl FnOnce(&mut Watched),
    ) -> bool {
        self.stop(
            id,
            since,
            json!({"t": "interrupt", "agent": &*self.agent, "id": id, "runaway": runaway}),
            Payload::ExecInterruptSent {
                execid: id.public(),
                runaway,
            },
            |watched| {
                watched.interrupts += 1;
                noted(watched);
            },
        )
    }

    /// Send `message` if `id` still holds the slot -- and, when `since` is
    /// given, if its interrupt count is still that -- recording `sent` if it
    /// was, and handing `noted` the slot's [`Watched`] under the same lock. Says
    /// whether it was sent. One that no longer holds the slot has replied, and
    /// there is nothing left to stop.
    fn stop(
        &self,
        id: ExecId,
        since: Option<u32>,
        message: Value,
        sent: Payload,
        noted: impl FnOnce(&mut Watched),
    ) -> bool {
        let table = lock(&self.table);
        if table.open().is_ok()
            && let Some(slot) = table.slot_of(&self.agent).filter(|slot| slot.id == id)
            && since.is_none_or(|seen| slot.watched.borrow().interrupts == seen)
        {
            self.events.emit(sent);
            let _ = self.send(message);
            slot.watched.send_modify(noted);
            return true;
        }
        false
    }

    /// How many interrupts have been sent for `id`, by anyone, or `None` once
    /// it no longer holds the slot. A check reads it before it begins, and
    /// [`Interpreter::found`] holds its verdict to it.
    pub(crate) fn interrupts(&self, id: ExecId) -> Option<u32> {
        let table = lock(&self.table);
        let slot = table.slot_of(&self.agent).filter(|slot| slot.id == id)?;
        let interrupts = slot.watched.borrow().interrupts;
        Some(interrupts)
    }

    /// Record what a check of `id`'s loop found, if `id` still holds the slot
    /// and the verdict still stands. Done under the lock the slot is taken
    /// under, so a check is never recorded for an execution that has completed.
    ///
    /// `seen` is the interrupt count the check began at. A verdict drawn from
    /// the thread's CPU clock -- spinning or blocked -- does not stand if an
    /// interrupt was sent while the check ran: the thread did one thing before
    /// it and may do another after, and the reading is an average of both. The
    /// one that was spinning and is now in a `finally:` that sleeps reads as
    /// spinning, and interrupting it again would skip the cleanup.
    pub(crate) fn found(&self, id: ExecId, seen: u32, verdict: Verdict) -> Found {
        let table = lock(&self.table);
        let Some(slot) = table.slot_of(&self.agent).filter(|slot| slot.id == id) else {
            return Found::Freed;
        };
        if matches!(verdict, Verdict::Blocked | Verdict::Spinning)
            && slot.watched.borrow().interrupts != seen
        {
            return Found::Stale;
        }
        if let Some(verdict) = verdict.failed() {
            self.events.emit(Payload::ExecProbeFailed {
                execid: id.public(),
                verdict,
            });
        }
        slot.watched
            .send_modify(|watched| watched.verdict = Some(verdict));
        Found::Recorded
    }

    /// Change what the host has noted of `id`'s execution, if `id` still holds
    /// the slot.
    pub(crate) fn note(&self, id: ExecId, update: impl FnOnce(&mut Watched)) {
        if let Some(slot) = lock(&self.table)
            .slot_of(&self.agent)
            .filter(|slot| slot.id == id)
        {
            slot.watched.send_modify(update);
        }
    }

    /// The execution holding the slot with nobody waiting for its outcome:
    /// one recorded [`Unknown::Unresolved`], or whose [`Execution`] was
    /// dropped.
    pub(crate) fn abandoned(&self) -> Option<ExecId> {
        lock(&self.table)
            .slot_of(&self.agent)
            .filter(|slot| slot.abandoned())
            .map(|slot| slot.id)
    }

    /// The execution holding this handle's kernel's slot, whether or not
    /// anyone waits for its outcome.
    pub(crate) fn holding(&self) -> Option<ExecId> {
        lock(&self.table).slot_of(&self.agent).map(|slot| slot.id)
    }

    /// Keep `late` to be reported with a later result, as a reply that arrived
    /// with nobody waiting for it is.
    pub(crate) fn keep_late(&self, late: Late) {
        lock(&self.table)
            .kernel(&self.agent, &self.events)
            .late
            .push(late);
    }

    /// Results that arrived after their callers stopped waiting, oldest first.
    /// Each is reported once.
    pub(crate) fn take_late(&self) -> Vec<Late> {
        lock(&self.table)
            .kernels
            .get_mut(&self.agent)
            .map(|kernel| std::mem::take(&mut kernel.late))
            .unwrap_or_default()
    }

    /// Mirror turn `id` of the agent's conversation into the interpreter, as
    /// `fields` plus its id. Nothing answers.
    pub(crate) fn push_turn(&self, id: u64, mut fields: Value) {
        let table = lock(&self.table);
        if table.open().is_ok() {
            fields["t"] = json!("turn");
            fields["agent"] = json!(&*self.agent);
            fields["id"] = json!(id);
            let _ = self.send(fields);
        }
    }

    /// Set the turns the agent's `runtime.context.promoted` holds to `turns`,
    /// for a conversation attached before its first round: the interpreter
    /// takes them as its own, and reports nothing back. Sent after the turns
    /// themselves, which it names. Nothing answers.
    pub(crate) fn set_promoted(&self, turns: &[u64]) {
        let table = lock(&self.table);
        if table.open().is_ok() {
            let _ = self.send(json!({
                "t": "promoted",
                "agent": &*self.agent,
                "id": 0,
                "turns": turns,
            }));
        }
    }

    /// Hand each promotion and demotion the agent makes to `changed`, in the
    /// order it made them. Called on the reader task, and never under this
    /// handle's lock, so `changed` may take locks of its own that are held
    /// around a [`Interpreter::push_turn`]. Registering again replaces it.
    pub(crate) fn fence_context(&self, lifecycle: &Arc<crate::harness::lifecycle::Lifecycle>) {
        lock(&self.table).context_fence = Some(Arc::downgrade(lifecycle));
    }

    pub(crate) fn on_context(&self, changed: impl Fn(ContextChange) + Send + Sync + 'static) {
        lock(&self.table)
            .kernel(&self.agent, &self.events)
            .on_context = Some(Arc::new(changed));
    }

    fn send(&self, message: Value) -> Result<(), InterpreterError> {
        // The writer records why it stopped before it lets go of the queue, and
        // `open` has checked since; only a runtime shutting down gets here, or
        // a [`downgrade`](Interpreter::downgrade)d handle whose every other
        // handle has been dropped.
        if self.lines.send(format!("{message}\n")) {
            Ok(())
        } else {
            Err(InterpreterError::Gone("its stdin closed".into()))
        }
    }
}

/// Whether a session's admission is open, from [`Gate::admission`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Admission {
    Open,
    /// Closed, `by` what closed it.
    Closed(ClosedBy),
    /// The interpreter's output closed unasked: nothing more is admitted, and
    /// its exit closes admission, with its event first, once its cause is
    /// known. Until then the exit is named by what is known of it.
    Exiting(ClosedBy),
}

/// A session's admission, from [`Interpreter::gate`]. Holds no way to send,
/// so keeping one does not keep the interpreter's input open.
#[derive(Clone)]
pub(crate) struct Gate {
    table: Arc<Mutex<Table>>,
}

/// A `runtime.wait` an agent's code is suspended in, as [`Waits::open`] lists
/// it: the agent, the execution the code belongs to, what it waits on, and
/// since when.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
#[warn(missing_docs)]
pub struct OpenWait {
    /// The agent whose code waits.
    pub agent: Subject,
    /// The execution the waiting code belongs to.
    pub execid: event::ExecId,
    /// The interpreter's id for the wait, which its events carry.
    pub wait: u64,
    /// What it waits on, at most as many as the interpreter lists.
    pub on: Vec<event::Awaited>,
    /// How many more than `on` lists.
    pub more: u64,
    /// When it returns, as asyncio names it.
    pub return_when: event::ReturnWhen,
    /// Its timeout, counted from `since`, if it has one.
    pub timeout: Option<Duration>,
    /// When the wait began.
    pub since: Instant,
}

/// What lists the waits the session's agents are suspended in, from
/// [`Session::waits`](crate::harness::Session::waits). Answered from what the
/// interpreter has said so far, so it never waits on the interpreter; a wait
/// appears once it has lasted a second, and goes when it ends, when its
/// execution completes, when its agent's kernel ends, or when the
/// interpreter exits. Holds no way to send, so keeping one does not keep the
/// interpreter's input open.
#[derive(Clone)]
#[warn(missing_docs)]
pub struct Waits {
    table: Arc<Mutex<Table>>,
}

#[warn(missing_docs)]
impl Waits {
    /// Every wait open as of the last line the interpreter sent, the
    /// primary's and each child's, in order of agent and then of wait.
    pub fn open(&self) -> Vec<OpenWait> {
        let table = lock(&self.table);
        let mut open: Vec<OpenWait> = table
            .kernels
            .values()
            .flat_map(|kernel| kernel.waits.values().cloned())
            .collect();
        open.sort_by(|a, b| {
            a.agent
                .as_str()
                .cmp(b.agent.as_str())
                .then(a.wait.cmp(&b.wait))
        });
        open
    }
}

/// `seconds`, as the interpreter sent it, as a duration; zero for a value
/// that is not one.
fn secs(seconds: f64) -> Duration {
    Duration::try_from_secs_f64(seconds).unwrap_or_default()
}

impl Gate {
    /// Close admission, `by` what closed it: every submission from now on is
    /// refused.
    /// Returns at once; whether this was the close. It is not when admission
    /// had closed, or when the interpreter's output has closed unasked: its
    /// exit is the close, made once its cause is known.
    pub(crate) fn close(&self, by: ClosedBy) -> bool {
        lock(&self.table).close(by)
    }

    /// Whether admission is open, and why not once it is not.
    pub(crate) fn admission(&self) -> Admission {
        let table = lock(&self.table);
        match (&table.closing, &table.exiting) {
            (Some(closing), _) => Admission::Closed(closing.by.clone()),
            (None, Some(exiting)) => Admission::Exiting(exiting.clone()),
            (None, None) => Admission::Open,
        }
    }

    /// Why admission closed, or is closing, once it is.
    pub(crate) fn closed(&self) -> Option<ClosedBy> {
        match self.admission() {
            Admission::Open => None,
            Admission::Closed(by) | Admission::Exiting(by) => Some(by),
        }
    }

    /// Wait until every execution live at the close has ended -- at once, if
    /// none was or admission is open.
    pub(crate) fn drained(&self) -> impl Future<Output = ()> + Send + 'static {
        let drained = lock(&self.table)
            .closing
            .as_ref()
            .map(|closing| closing.drained.subscribe());
        async move {
            if let Some(mut drained) = drained {
                let _ = drained.wait_for(|drained| *drained).await;
            }
        }
    }

    /// Each execution live at the close, and how it ended if it has.
    pub(crate) fn live_at_close(&self) -> Vec<(ExecId, Option<ExecutionStatus>)> {
        lock(&self.table)
            .closing
            .as_ref()
            .map(|closing| closing.live.clone())
            .unwrap_or_default()
    }
}

/// The messages the agent sends the user, from [`Interpreter::subscribe`].
pub(crate) struct Sent {
    receiver: mpsc::UnboundedReceiver<(ExecId, String)>,
    interpreter: Interpreter,
}

impl Sent {
    /// The next message the agent sent, acknowledged as received; `None` once
    /// the interpreter has exited and every one has been received.
    /// Cancel-safe.
    ///
    pub(crate) async fn recv(&mut self) -> Option<String> {
        let (id, body) = self.receiver.recv().await?;
        self.interpreter.received(USER, id);
        Some(body)
    }

    /// Every message waiting now, each acknowledged, without waiting for
    /// more. Those it makes room for, and any arriving meanwhile, are left.
    pub(crate) fn recv_waiting(&mut self) -> Vec<String> {
        let waiting = self.receiver.len();
        let taken: Vec<(ExecId, String)> = (0..waiting)
            .map_while(|_| self.receiver.try_recv().ok())
            .collect();
        taken
            .into_iter()
            .map(|(id, body)| {
                self.interpreter.received(USER, id);
                body
            })
            .collect()
    }
}

impl Execution {
    pub(crate) fn id(&self) -> ExecId {
        self.id
    }

    /// Whether the source was sent to run. `false` means the slot was taken,
    /// and the outcome is already [`Outcome::Refused`].
    pub(crate) fn queued(&self) -> bool {
        self.queued
    }

    /// What the host has found out and done about the execution, which
    /// outlives its slot: the last value stays readable once it is free.
    pub(crate) fn watched(&self) -> watch::Receiver<Watched> {
        self.watched.clone()
    }

    /// Wait for the outcome. Cancel-safe, and may be awaited again after a
    /// timeout gave up on it -- or after it returned, for the same outcome.
    pub(crate) async fn outcome(&mut self) -> Outcome {
        if let Some(outcome) = &self.settled {
            return outcome.clone();
        }
        let outcome = match (&mut self.receiver).await {
            Ok(outcome) => outcome,
            Err(_) => Outcome::Unknown(Unknown::Exited {
                id: self.id,
                cause: lock(&self.table).cause(),
            }),
        };
        self.settled = Some(outcome.clone());
        outcome
    }

    /// Stop waiting, recording the execution unresolved: it keeps its slot,
    /// and its reply, should one come, arrives as a [`Late`]. An outcome that
    /// had already arrived is returned instead.
    pub(crate) fn stop_waiting(mut self) -> Outcome {
        if let Some(outcome) = self.settled.take() {
            return outcome;
        }
        // Closed before the check, so a reply lands either here or in `late`
        // and never in a receiver about to be dropped.
        self.receiver.close();
        self.receiver
            .try_recv()
            .unwrap_or(Outcome::Unknown(Unknown::Unresolved { id: self.id }))
    }
}

impl Drop for Execution {
    /// A result that arrived but was never read is kept as a [`Late`], so a
    /// caller cancelled just as its reply landed does not lose it.
    fn drop(&mut self) {
        self.receiver.close();
        if let Ok(outcome @ (Outcome::Ok(_) | Outcome::Error { .. })) = self.receiver.try_recv()
            && let Some(kernel) = lock(&self.table).kernels.get_mut(&self.agent)
        {
            kernel.late.push(Late {
                id: self.id,
                outcome,
            });
        }
    }
}

impl Table {
    fn next_id(&mut self) -> ExecId {
        self.last_id += 1;
        ExecId(self.last_id)
    }

    /// What the host holds for `agent`'s kernel, made with `events` on first
    /// use.
    fn kernel(&mut self, agent: &Arc<str>, events: &Events) -> &mut KernelState {
        self.kernels
            .entry(Arc::clone(agent))
            .or_insert_with(|| KernelState::new(events.clone()))
    }

    /// `agent`'s outstanding execution, if it has one.
    fn slot_of(&self, agent: &str) -> Option<&Slot> {
        self.kernels.get(agent)?.slot.as_ref()
    }

    /// Whether anything more can be sent.
    fn open(&self) -> Result<(), InterpreterError> {
        match &self.ended {
            Some(cause) => Err(InterpreterError::Gone(Arc::clone(cause))),
            None => Ok(()),
        }
    }

    /// Why a waiter was let go unanswered. The reader records why before it
    /// lets any go, so the fallback is a reader that stopped without finishing:
    /// a panic, or a runtime shutting down.
    fn cause(&self) -> Arc<str> {
        self.ended
            .clone()
            .unwrap_or_else(|| "the host stopped reading its replies".into())
    }

    /// Record how `slot`'s execution ended in `events`, its agent's:
    /// `status`, what it reported, its traceback, and the type of what it
    /// raised.
    fn record_ended(
        events: &Events,
        slot: &Slot,
        status: ExecStatus,
        report: &Report,
        error: Option<&str>,
        raised: Option<&str>,
    ) {
        events.emit_with(|| Payload::ExecCompleted {
            execid: slot.id.public(),
            status,
            duration: slot.submitted.elapsed(),
            output: report.output.clone(),
            dropped: report.dropped,
            error: error.map(str::to_string),
            background: report.background.iter().map(Background::public).collect(),
        });
        if raised == Some("MemoryError") {
            events.emit(Payload::MemoryExhausted {
                execid: slot.id.public(),
            });
        }
    }

    /// Close admission, `by` what closed it, recording the execution holding
    /// each kernel's slot as live at the close. Whether this was the close:
    /// only the first one is, and none is while an exit already seen waits
    /// for its cause.
    fn close(&mut self, by: ClosedBy) -> bool {
        if self.closing.is_some() || self.exiting.is_some() {
            return false;
        }
        let mut live: Vec<_> = self
            .kernels
            .values()
            .filter_map(|kernel| kernel.slot.as_ref())
            .map(|slot| (slot.id, None))
            .collect();
        live.sort_by_key(|(id, _)| id.0);
        let drained = watch::channel(live.is_empty()).0;
        // Under this lock, so a hosted request and an execution are ordered against the one
        // close alike. Each relay tells the interpreter; without one, this does, so the work its
        // agents gave each other ends with the close too.
        let closing = Closed::from(by.clone()).to_string();
        for relay in &self.relays {
            relay.close(&closing);
        }
        if self.relays.is_empty()
            && let Some(lines) = &self.lines
        {
            lines.send(format!("{}\n", json!({"t": "close", "reason": closing})));
        }
        self.closing = Some(Closing { by, live, drained });
        true
    }

    /// Record that `id` ended as `end`, if it was live at the close.
    fn ended_live(&mut self, id: ExecId, end: ExecutionStatus) {
        let Some(closing) = &mut self.closing else {
            return;
        };
        for (live, ended) in &mut closing.live {
            if *live == id && ended.is_none() {
                *ended = Some(end);
            }
        }
        if closing.live.iter().all(|(_, ended)| ended.is_some()) {
            closing.drained.send_replace(true);
        }
    }

    /// Settle `agent`'s outstanding execution with its result. A result for
    /// any other id is not this execution's, whatever is running now.
    fn settle(&mut self, agent: &str, result: WireResult) {
        let Some(kernel) = self.kernels.get_mut(agent) else {
            tracing::warn!("ignored a result for agent {agent:?}, which the host never opened");
            return;
        };
        let Some(slot) = kernel.slot.take_if(|slot| slot.id == result.id) else {
            tracing::warn!(
                "ignored a result for execution {}, which is not outstanding",
                result.id
            );
            return;
        };
        // A wait its code was in is over with it, told of or not.
        kernel
            .waits
            .retain(|_, wait| wait.execid != slot.id.public());
        let events = kernel.events.clone();
        let (status, error) = match &result.status {
            Status::Ok => (ExecStatus::Ok, None),
            Status::Error { error } => (ExecStatus::Error, Some(error.as_str())),
            Status::Refused { .. } => (ExecStatus::Refused, None),
        };
        Self::record_ended(
            &events,
            &slot,
            status,
            &result.report,
            error,
            result.raised.as_deref(),
        );
        self.ended_live(
            slot.id,
            match status {
                ExecStatus::Ok => ExecutionStatus::Ok,
                ExecStatus::Error => ExecutionStatus::Error,
                // Refused by the interpreter, disagreeing about the slot: it
                // never ran, as far as anyone can say.
                _ => ExecutionStatus::Unknown,
            },
        );
        let outcome = match result.status {
            Status::Ok => Outcome::Ok(result.report),
            Status::Error { error } => Outcome::Error {
                report: result.report,
                traceback: error,
            },
            Status::Refused { holder } => {
                // The host claims the slot before it sends, so the two disagree.
                tracing::warn!(
                    "the interpreter refused execution {}: it says {holder} holds the slot",
                    result.id
                );
                Outcome::Refused {
                    holder,
                    checked: None,
                }
            }
        };
        if let Err(outcome) = slot.waiter.send(outcome)
            && let Some(kernel) = self.kernels.get_mut(agent)
        {
            kernel.late.push(Late {
                id: slot.id,
                outcome,
            });
        }
    }

    /// `agent`'s kernel has ended: forget it, settling an execution it left
    /// holding its slot as the interpreter's exit would.
    fn forget(&mut self, agent: &str) {
        let Some(kernel) = self.kernels.remove(agent) else {
            return;
        };
        if let Some(slot) = kernel.slot {
            Self::record_ended(
                &kernel.events,
                &slot,
                ExecStatus::Lost,
                &Report::default(),
                None,
                None,
            );
            self.ended_live(slot.id, ExecutionStatus::Unknown);
            let _ = slot.waiter.send(Outcome::Unknown(Unknown::Exited {
                id: slot.id,
                cause: "its agent's kernel ended".into(),
            }));
        }
        if let Some(waiter) = self.ending.remove(agent) {
            let _ = waiter.send(());
        }
        self.queries.retain(|_, query| {
            !matches!(query, Query::Assessment { agent: owner, .. } if owner.as_ref() == agent)
        });
    }
}

/// A timed-out or abandoned hook query releases only its host registration. The Python hook
/// may finish later, and its late answer is ignored without cancelling its permitted work.
struct AssessmentRegistration {
    table: Arc<Mutex<Table>>,
    id: ExecId,
}

impl Drop for AssessmentRegistration {
    fn drop(&mut self) {
        let mut table = lock(&self.table);
        if matches!(table.queries.get(&self.id), Some(Query::Assessment { .. })) {
            table.queries.remove(&self.id);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Queue the line telling `agent`'s kernel a message it sent on `channel` was
/// received.
fn acknowledge(table: &mut Table, lines: &Lines, agent: &str, channel: &str) {
    let id = table.next_id();
    let received = json!({"t": "received", "agent": agent, "id": id, "channel": channel});
    lines.send(format!("{received}\n"));
}

/// A request's answer, or why none can come.
async fn answer<T>(
    table: &Mutex<Table>,
    receiver: oneshot::Receiver<T>,
) -> Result<T, InterpreterError> {
    receiver
        .await
        .map_err(|_| InterpreterError::Gone(lock(table).cause()))
}

/// Read the interpreter's first line, which must be its own `ready`, naming no
/// agent, and return the version it names.
async fn greeting<R: AsyncBufRead + Unpin>(
    replies: &mut R,
) -> Result<(String, Option<u32>), String> {
    let mut line = Vec::new();
    let read =
        tokio::time::timeout(READY_TIMEOUT, next_line(replies, &mut line, REPLY_LINE_MAX)).await;
    match read {
        Err(_) => Err(format!("it did not report ready within {READY_TIMEOUT:?}")),
        Ok(Err(e)) => Err(format!("its greeting could not be read: {e}")),
        Ok(Ok(None)) => Err("its output closed before it reported ready".to_string()),
        Ok(Ok(Some(cut))) => match serde_json::from_slice(&line) {
            Ok(Greeting {
                agent: None,
                pid,
                reply:
                    Reply::Ready {
                        version: Some(version),
                        error: None,
                        ..
                    },
            }) if cut == 0 => Ok((version, pid)),
            _ => {
                line.truncate(200);
                Err(format!(
                    "it greeted with {:?} rather than its ready",
                    String::from_utf8_lossy(&line)
                ))
            }
        },
    }
}

/// Write each queued line to the interpreter's stdin until every handle is
/// gone, then close it -- which is the interpreter's signal to exit. A write
/// that fails is recorded as why nothing more can be sent.
async fn write_requests<W: AsyncWrite + Unpin>(
    mut requests: W,
    mut queued: mpsc::UnboundedReceiver<String>,
    table: Arc<Mutex<Table>>,
) {
    while let Some(line) = queued.recv().await {
        // [`Interpreter::hang_up`]'s sign: close its input now.
        if line.is_empty() {
            break;
        }
        let written = async {
            requests.write_all(line.as_bytes()).await?;
            requests.flush().await
        };
        if let Err(e) = written.await {
            tracing::warn!("writing to the Python interpreter failed: {e}");
            lock(&table)
                .ended
                .get_or_insert_with(|| format!("writing to its stdin failed: {e}").into());
            return;
        }
    }
    let _ = requests.shutdown().await;
}

/// Read and correlate replies until the interpreter's output closes, then
/// settle what is still outstanding as [`Unknown::Exited`].
///
/// `lines` is the writer's queue, held weakly so that the reader does not keep
/// the interpreter's stdin open once every handle is gone.
async fn read_replies<R, E>(mut replies: R, table: Arc<Mutex<Table>>, lines: Lines, ended: E)
where
    R: AsyncBufRead + Unpin,
    E: Future<Output = String>,
{
    let mut line = Vec::new();
    loop {
        match next_line(&mut replies, &mut line, REPLY_LINE_MAX).await {
            Ok(Some(0)) => dispatch(&table, &lines, &line),
            Ok(Some(cut)) => tracing::warn!(
                "ignored a line of more than {REPLY_LINE_MAX} bytes from the Python interpreter \
                 ({cut} bytes over)"
            ),
            Ok(None) => break,
            Err(e) => {
                tracing::warn!("reading from the Python interpreter failed: {e}");
                break;
            }
        }
        // Emptied first: `shrink_to` keeps at least the length, and a large
        // reply's buffer would otherwise be held while the reader waits.
        line.clear();
        line.shrink_to(REPLY_BUFFER_KEPT);
    }
    // Nothing new is sent from here on; the full account follows once the
    // client has exited. Nothing more will be sent to the user either, so
    // their receiver ends now rather than after the grace -- and so whether
    // the exit was asked for is decided now, before anyone can hear of it
    // and ask.
    let expected = {
        let mut table = lock(&table);
        let closed = "its output closed";
        table.ended = Some(closed.into());
        table.outbox = None;
        table.exiting = (!table.stopping).then(|| ClosedBy::InterpreterExited {
            cause: closed.to_string(),
        });
        table.stopping
    };
    let cause: Arc<str> = ended.await.into();
    // Recorded, and admission closed, before anyone waiting hears of it, so
    // whoever does finds both done.
    let (slots, exited) = {
        let mut table = lock(&table);
        table.ended = Some(Arc::clone(&cause));
        // A session's death is a close: what was running is live at it, and
        // nothing more is admitted.
        table.exiting = None;
        table.close(ClosedBy::InterpreterExited {
            cause: cause.to_string(),
        });
        let slots: Vec<Slot> = table
            .kernels
            .values_mut()
            .filter_map(|kernel| {
                kernel.waits.clear();
                let slot = kernel.slot.take()?;
                Table::record_ended(
                    &kernel.events,
                    &slot,
                    ExecStatus::Lost,
                    &Report::default(),
                    None,
                    None,
                );
                Some(slot)
            })
            .collect();
        // Whatever was live at an earlier close and had not ended is over now,
        // however it ended.
        if let Some(closing) = &mut table.closing {
            for (_, ended) in &mut closing.live {
                ended.get_or_insert(ExecutionStatus::Unknown);
            }
            closing.drained.send_replace(true);
        }
        table.events.emit(Payload::InterpreterExited {
            cause: cause.to_string(),
            expected,
        });
        (slots, table.on_exit.clone())
    };
    // Outside the lock, as a context change is handed over: whoever it is may
    // ask the interpreter something.
    if let Some(exited) = exited {
        exited();
    }
    let mut table = lock(&table);
    for slot in slots {
        // An exit is not a reply, so a caller no longer waiting gets no `Late`.
        let _ = slot.waiter.send(Outcome::Unknown(Unknown::Exited {
            id: slot.id,
            cause: Arc::clone(&cause),
        }));
    }
    // Dropping the waiters fails each query, and each kernel being opened, with
    // the cause just recorded; each being ended has ended with the rest.
    table.queries.clear();
    table.opening.clear();
    table.ending.clear();
    table.gone.send_replace(true);
}

fn dispatch(table: &Mutex<Table>, lines: &Lines, line: &[u8]) {
    let value: Value = match serde_json::from_slice(line) {
        Ok(value) => value,
        Err(e) => {
            tracing::warn!("ignored an unreadable line from the Python interpreter: {e}");
            return;
        }
    };
    if value["t"] == "continuation" {
        let (hook, opened, review_exec) = {
            let table = lock(table);
            (
                table.continuation.clone(),
                value["agent"]
                    .as_str()
                    .is_some_and(|id| table.kernels.contains_key(id)),
                value["exec"].as_u64().filter(|id| {
                    value["foreground"] == true
                        && value["agent"]
                            .as_str()
                            .and_then(|agent| table.kernels.get(agent))
                            .and_then(|kernel| kernel.slot.as_ref())
                            .is_some_and(|slot| slot.id.0 == *id)
                }),
            )
        };
        let mut value = value;
        value["review_exec"] = serde_json::json!(review_exec);
        let answer = match hook {
            Some(hook) if opened => hook(value),
            _ => serde_json::json!({"t": "continuation", "id": value["id"],
                "error": {"message": "continuation is unavailable for this kernel"}}),
        };
        if !answer.is_null() {
            lines.send(format!("{answer}\n"));
        }
        return;
    }
    // A line about child agents is the session's to read, whichever kernel
    // sent it.
    if let (Some(kind), Some(agent)) = (value["t"].as_str(), value["agent"].as_str())
        && kind.starts_with("agent.")
    {
        let agent = agent.to_string();
        // A callback can take the children's lock, whose holder may call tell() and need
        // the table. Drop this guard first, as for skill and channel callbacks below.
        let children = lock(table).children.clone();
        match children {
            Some(children) => children(&agent, value),
            None => tracing::warn!("ignored a {kind} line from agent {agent:?}: nothing reads it"),
        }
        return;
    }
    // A line about skills is the session's too, and one sent outside every
    // execution names no agent. A request is always answered, so no thread
    // waits on one for good.
    if let Some(kind) = value["t"].as_str()
        && kind.starts_with("skill.")
    {
        // Its own statement, so the table is not locked while the hook runs.
        let skills = lock(table).skills.clone();
        match skills {
            Some(skills) => skills(value),
            None => {
                if let Some(answer) = crate::harness::skills::unserved(&value) {
                    lines.send(format!("{answer}\n"));
                }
            }
        }
        return;
    }
    // A line about the session's channels is the session's: a kernel taking one, its holder's
    // receipt of an item, a send. Its own statement, so the table is not locked while the hook
    // runs. With no hook, nothing declared a channel, so no kernel has one to speak of.
    if let Some(kind) = value["t"].as_str()
        && kind.starts_with("channel.")
    {
        let channels = lock(table).channels.clone();
        match channels {
            Some(channels) => channels(value),
            None => tracing::warn!("ignored a {kind} line: the session declares no channel"),
        }
        return;
    }
    // A line about services, or about MCP services in particular, is the
    // session's, and names the kernel whose agent made the call: one the host
    // did not open is answered at once, as is any when nothing serves them,
    // since the thread that sent it waits for its answer with no bound of its
    // own.
    if let Some(kind) = value["t"].as_str()
        && (kind.starts_with("service.") || kind.starts_with("mcp."))
    {
        let mcp = kind.starts_with("mcp.");
        // Its own statement, so the table is not locked while the hook runs.
        let (hook, opened) = {
            let table = lock(table);
            let opened = value["agent"]
                .as_str()
                .is_some_and(|agent| table.kernels.contains_key(agent));
            let hook = match mcp {
                true => table.mcp.clone(),
                false => table.services.clone(),
            };
            (hook, opened)
        };
        match hook {
            Some(hook) if opened => hook(value),
            _ => {
                if !opened {
                    tracing::warn!(
                        "refused a {kind} line from agent {}, whose kernel the host did not open",
                        value["agent"]
                    );
                }
                if let Some(answer) = crate::harness::services::unserved(&value, opened) {
                    lines.send(format!("{answer}\n"));
                }
            }
        }
        return;
    }
    let Envelope { agent, reply } = match serde_json::from_value(value) {
        Ok(envelope) => envelope,
        Err(e) => {
            tracing::warn!("ignored an unreadable line from the Python interpreter: {e}");
            return;
        }
    };
    // Any agent the host opened may use a binding; the relays know which those are, and the
    // first answers for one none holds.
    if let Reply::Rpc(super::hosted::Rpc { binding, .. })
    | Reply::Hosted(super::hosted::Notice { binding, .. }) = &reply
    {
        let relays = lock(table).relays.clone();
        let Some(relay) = relays.iter().find(|r| r.holds(binding)).or(relays.first()) else {
            tracing::warn!(
                "ignored a hosted-call line from agent {agent:?}: the session has no bindings"
            );
            return;
        };
        match reply {
            Reply::Rpc(rpc) => relay.rpc(&agent, rpc),
            Reply::Hosted(notice) => relay.noticed(&agent, notice),
            _ => {}
        }
        return;
    }
    if let Reply::Ready {
        error, instance, ..
    } = reply
    {
        let mut table = lock(table);
        match table.opening.remove(&agent) {
            Some(waiter) => {
                // A kernel that was not built leaves nothing to hold.
                if error.is_some() {
                    table.kernels.remove(agent.as_str());
                }
                let _ = waiter.send(error.map_or(Ok(instance), Err));
            }
            None => tracing::warn!("ignored a ready from agent {agent:?}, which nothing opened"),
        }
        return;
    }
    if let Reply::Ended {} = reply {
        let children = {
            let mut table = lock(table);
            table.forget(&agent);
            for relay in &table.relays {
                relay.forget(&agent);
            }
            table.children.clone()
        };
        if let Some(children) = children {
            children(&agent, json!({"t": "agent.gone", "agent": agent}));
        }
        return;
    }
    let from = Subject::agent(&agent).to_string();
    match reply {
        Reply::Result(result) => lock(table).settle(&agent, result),
        Reply::Inv { id, inventory } => match lock(table).queries.remove(&id) {
            Some(Query::Inventory(waiter)) => {
                let _ = waiter.send(inventory);
            }
            _ => tracing::warn!("ignored inventory {id}, which nothing asked for"),
        },
        Reply::Cpu { id, seconds } => match lock(table).queries.remove(&id) {
            Some(Query::Cpu(waiter)) => {
                let _ = waiter.send(seconds);
            }
            _ => tracing::warn!("ignored CPU reading {id}, which nothing asked for"),
        },
        Reply::Bound { id } => match lock(table).queries.remove(&id) {
            Some(Query::Bound(waiter)) => {
                let _ = waiter.send(());
            }
            _ => tracing::warn!("ignored bindings bound under {id}, which nothing asked for"),
        },
        Reply::Msg { id, pending, error } => {
            let mut table = lock(table);
            match table.queries.remove(&id) {
                Some(Query::Post(waiter)) => {
                    let answer = match (pending, error) {
                        (_, Some(error)) => Err(error),
                        (Some(pending), None) => Ok(pending),
                        (None, None) => Err("the interpreter answered without saying".to_string()),
                    };
                    if let Err(reason) = &answer {
                        table
                            .events
                            .for_agent(&agent)
                            .emit(Payload::MessageRefused {
                                message: id.message(),
                                channel: USER.to_string(),
                                from: USER_END.to_string(),
                                to: from.clone(),
                                reason: reason.clone(),
                            });
                    }
                    let _ = waiter.send(answer);
                }
                _ => tracing::warn!("ignored the answer to message {id}, which nothing posted"),
            }
        }
        Reply::Pending { id, channels } => match lock(table).queries.remove(&id) {
            Some(Query::Pending(waiter)) => {
                let _ = waiter.send(channels);
            }
            _ => tracing::warn!("ignored pending counts {id}, which nothing asked for"),
        },
        Reply::Assessment { id, result } => match lock(table).queries.remove(&id) {
            Some(Query::Assessment { waiter, .. }) => {
                let _ = waiter.send(result);
            }
            _ => tracing::warn!("ignored application assessment {id}, which nothing asked for"),
        },
        Reply::Tasks { id, tasks } => match lock(table).queries.remove(&id) {
            Some(Query::Tasks(waiter)) => {
                let _ = waiter.send(tasks);
            }
            _ => tracing::warn!("ignored task listing {id}, which nothing asked for"),
        },
        Reply::Imported { id, module, error } => match lock(table).queries.get(&id) {
            Some(Query::Imported(answers)) => {
                let _ = answers.send(Imported { module, error });
            }
            _ => {
                tracing::warn!("ignored the import of {module} under {id}, which nothing asked for")
            }
        },
        Reply::Constructed {
            id,
            declaration,
            error,
        } => match lock(table).queries.remove(&id) {
            Some(Query::Constructed(waiter)) => {
                let answer = match (declaration, error) {
                    (_, Some(error)) => Err(error),
                    (Some(declaration), None) => Ok(declaration),
                    (None, None) => Err(ImportFailure {
                        code: "raised".to_string(),
                        message: "the interpreter answered without saying".to_string(),
                        traceback: String::new(),
                    }),
                };
                let _ = waiter.send(answer);
            }
            _ => tracing::warn!("ignored construction {id}, which nothing asked for"),
        },
        Reply::CutSnapshot {
            id,
            snapshot,
            error,
        } => match lock(table).queries.remove(&id) {
            Some(Query::CutSnapshot(waiter)) => {
                let _ = waiter.send(error.map_or_else(|| Ok(snapshot.unwrap_or_default()), Err));
            }
            _ => tracing::warn!("ignored cut snapshot under {id}, which nothing asked for"),
        },
        Reply::Restored { id, error } => match lock(table).queries.remove(&id) {
            Some(Query::Restored(waiter)) => {
                let _ = waiter.send(error.map_or(Ok(()), Err));
            }
            _ => tracing::warn!("ignored restored data under {id}, which nothing asked for"),
        },
        Reply::Declared { id, schemas, error } => match lock(table).queries.remove(&id) {
            Some(Query::Declared(waiter)) => {
                let _ = waiter.send(error.map_or_else(|| Ok(schemas.unwrap_or_default()), Err));
            }
            _ => tracing::warn!("ignored channels declared under {id}, which nothing asked for"),
        },
        Reply::Posted {
            id,
            pending,
            request,
            error,
        } => match lock(table).queries.remove(&id) {
            Some(Query::Posted(waiter)) => {
                let answer = match (pending, error) {
                    (_, Some(error)) => Err(error),
                    (Some(pending), None) => Ok(Posted { pending, request }),
                    (None, None) => Err(PostRefusal {
                        code: None,
                        message: "the interpreter answered without saying".to_string(),
                        problems: Vec::new(),
                    }),
                };
                let _ = waiter.send(answer);
            }
            _ => tracing::warn!("ignored the answer to item {id}, which nothing pushed"),
        },
        Reply::File { id, file, error } => match lock(table).queries.remove(&id) {
            Some(Query::File(waiter)) => {
                let _ = waiter.send(error.map_or(Ok(file), Err));
            }
            _ => tracing::warn!("ignored the answer about a file {id}, which nothing asked for"),
        },
        Reply::Sent {
            channel,
            body,
            id: ask,
        } => {
            let mut table = lock(table);
            let id = table.next_id();
            // The agent's `send` returns the id its `message.sent` carries.
            if let Some(ask) = ask {
                let sent = json!({"t": "sent", "agent": agent, "id": ask, "message": id.message()});
                lines.send(format!("{sent}\n"));
            }
            let events = table.events.for_agent(&agent);
            events.emit_with(|| Payload::MessageSent {
                message: id.message(),
                channel: channel.clone(),
                from: from.clone(),
                to: USER_END.to_string(),
                sender: None,
                body: body.clone(),
            });
            // Only the primary agent has a user on the other end.
            let held = channel == USER
                && agent == PRIMARY
                && table
                    .outbox
                    .as_ref()
                    .is_some_and(|outbox| outbox.send((id, body)).is_ok());
            if !held {
                events.emit(Payload::MessageRefused {
                    message: id.message(),
                    channel: channel.clone(),
                    from: from.clone(),
                    to: USER_END.to_string(),
                    reason: "nothing on the host reads this channel".to_string(),
                });
                tracing::warn!(
                    "dropped a message agent {agent:?} sent on {channel:?}: nothing on the host \
                     reads it"
                );
                // Acknowledged all the same: no receive is coming, and the
                // agent must not wait for one.
                acknowledge(&mut table, lines, &agent, &channel);
            }
        }
        Reply::Promote { turns } => context_changed(table, &agent, ContextChange::Promote(turns)),
        Reply::Demote { turns } => context_changed(table, &agent, ContextChange::Demote(turns)),
        Reply::Took {
            exec,
            channel,
            message,
        } => {
            lock(table)
                .events
                .for_agent(&agent)
                .emit(Payload::MessageReceived {
                    execid: exec.map(ExecId::public),
                    message: message.message(),
                    channel,
                    from: USER_END.to_string(),
                    to: from,
                });
        }
        Reply::Wait {
            wait,
            exec,
            on,
            more,
            return_when,
            timeout,
            elapsed,
        } => {
            let mut table = lock(table);
            let Some(kernel) = table.kernels.get_mut(agent.as_str()) else {
                tracing::warn!("ignored a wait from agent {agent:?}, which the host never opened");
                return;
            };
            let timeout = timeout.map(secs);
            let elapsed = secs(elapsed);
            kernel.waits.insert(
                wait,
                OpenWait {
                    agent: Subject::agent(&agent),
                    execid: exec.public(),
                    wait,
                    on: on.clone(),
                    more,
                    return_when,
                    timeout,
                    since: Instant::now()
                        .checked_sub(elapsed)
                        .unwrap_or_else(Instant::now),
                },
            );
            kernel.events.emit_with(|| Payload::ExecWaitStarted {
                execid: exec.public(),
                wait,
                on,
                more,
                return_when,
                timeout,
                elapsed,
            });
        }
        Reply::Waited {
            wait,
            exec,
            how,
            done,
            channels,
            error,
            elapsed,
        } => {
            let mut table = lock(table);
            let Some(kernel) = table.kernels.get_mut(agent.as_str()) else {
                tracing::warn!(
                    "ignored a wait's end from agent {agent:?}, which the host never opened"
                );
                return;
            };
            kernel.waits.remove(&wait);
            kernel.events.emit_with(|| Payload::ExecWaitEnded {
                execid: exec.public(),
                wait,
                how,
                done,
                channels,
                error,
                duration: secs(elapsed),
            });
        }
        Reply::Ready { .. } | Reply::Ended {} | Reply::Rpc(_) | Reply::Hosted(_) => {}
        Reply::Other => tracing::debug!(
            "ignored a message of a kind this host does not know: {}",
            String::from_utf8_lossy(line)
        ),
    }
}

/// Record `change`, which `agent` made, and hand it to whatever registered
/// for that agent's.
fn context_changed(table: &Mutex<Table>, agent: &str, change: ContextChange) {
    let fence = lock(table)
        .context_fence
        .as_ref()
        .and_then(std::sync::Weak::upgrade);
    let _admission = fence.as_ref().map(|lifecycle| lifecycle.cut_admission());
    // Taken out first: whoever it is may take a lock held around a push,
    // which takes this one.
    let changed = {
        let table = lock(table);
        table.events.for_agent(agent).emit(match &change {
            ContextChange::Promote(turns) => Payload::ContextPromoted {
                turns: turns.clone(),
            },
            ContextChange::Demote(turns) => Payload::ContextDemoted {
                turns: turns.clone(),
            },
        });
        table
            .kernels
            .get(agent)
            .and_then(|kernel| kernel.on_context.clone())
    };
    match changed {
        Some(changed) => changed(change),
        None => tracing::warn!("ignored {change:?}: nothing on the host takes one"),
    }
}

/// Log the interpreter's stderr line by line, keeping the last few to explain
/// an exit. Its own diagnostics are warnings. Everything else is output no
/// execution can be billed for -- `os.write(1, ...)` -- and is logged at
/// debug so an agent's stray output does not reach the terminal. Each line is
/// recorded as one or the other, too: output no agent can be billed for
/// should not vanish.
async fn drain_stderr<R: AsyncRead + Unpin>(
    stderr: R,
    tail: Arc<Mutex<VecDeque<String>>>,
    events: Events,
) {
    let mut stderr = BufReader::new(stderr);
    let mut line = Vec::new();
    while let Ok(Some(cut)) = next_line(&mut stderr, &mut line, STDERR_LINE_MAX).await {
        let mut text = String::from_utf8_lossy(&line).into_owned();
        if cut > 0 {
            let _ = write!(text, " [{cut} more bytes cut]");
        }
        match text.strip_prefix(DIAGNOSTIC) {
            Some(diagnostic) => {
                tracing::warn!("{text}");
                events.emit(Payload::InterpreterDiagnostic {
                    text: diagnostic.trim_start().to_string(),
                });
            }
            None => {
                tracing::debug!("python: {text}");
                events.emit_with(|| Payload::OutputUnattributed { text: text.clone() });
            }
        }
        let mut tail = lock(&tail);
        if tail.len() == STDERR_TAIL_LINES {
            tail.pop_front();
        }
        tail.push_back(text);
    }
}

/// Describe how the exec ended, once its stdout has closed: the client's exit
/// status, which `podman exec` takes from the interpreter, and the last of its
/// stderr.
async fn exit_cause(
    mut child: Child,
    drain: JoinHandle<()>,
    tail: Arc<Mutex<VecDeque<String>>>,
) -> String {
    // One deadline for both: the client's exit is what ends the drain.
    let deadline = tokio::time::Instant::now() + EXIT_GRACE;
    let status = match tokio::time::timeout_at(deadline, child.wait()).await {
        Ok(Ok(status)) => format!("its process exited ({status})"),
        Ok(Err(e)) => format!("its exit status could not be read: {e}"),
        Err(_) => {
            let _ = child.start_kill();
            format!("its output closed, but the exec client had not exited after {EXIT_GRACE:?}")
        }
    };
    let _ = tokio::time::timeout_at(deadline, drain).await;
    let mut tail = lock(&tail);
    if tail.is_empty() {
        status
    } else {
        format!("{status}; stderr:\n{}", tail.make_contiguous().join("\n"))
    }
}

/// Read one line into `line`, without its newline, keeping at most `max`
/// bytes and discarding the rest of a longer one. Returns how many bytes were
/// discarded, or `None` at end of stream. A final line without a newline
/// counts.
pub(crate) async fn next_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
    max: usize,
) -> std::io::Result<Option<usize>> {
    line.clear();
    let mut cut = 0;
    let mut read_any = false;
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok(read_any.then_some(cut));
        }
        read_any = true;
        let newline = buf.iter().position(|&b| b == b'\n');
        let chunk = &buf[..newline.unwrap_or(buf.len())];
        let keep = chunk.len().min(max - line.len());
        line.extend_from_slice(&chunk[..keep]);
        cut += chunk.len() - keep;
        let used = newline.map_or(buf.len(), |at| at + 1);
        reader.consume(used);
        if newline.is_some() {
            return Ok(Some(cut));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child callback may take the children's lock while another task holds it and calls
    /// Interpreter::tell. Keeping the table locked across the callback reverses that order.
    #[test]
    fn child_dispatch_releases_the_table_before_calling_the_hook() {
        let table = Arc::new(Mutex::new(Table::default()));
        let weak = Arc::downgrade(&table);
        let (called, calls) = std::sync::mpsc::channel();
        lock(&table).children = Some(Arc::new(move |agent, message| {
            let table = weak.upgrade().expect("the table still exists");
            assert!(
                table.try_lock().is_ok(),
                "child callbacks must not hold the interpreter table lock"
            );
            called
                .send((agent.to_string(), message))
                .expect("received below");
        }));
        let (sender, _receiver) = mpsc::unbounded_channel();
        let request = json!({"t": "agent.request", "agent": "other", "id": 1});
        dispatch(&table, &Lines::Open(sender), request.to_string().as_bytes());
        assert_eq!(
            calls.try_recv().expect("the hook ran"),
            ("other".to_string(), request)
        );
    }

    /// A line past the bound is cut, and the stream stays in step: the next
    /// line starts where the long one's newline was.
    #[tokio::test]
    async fn a_long_line_is_cut_and_the_next_is_whole() {
        let mut reader = BufReader::with_capacity(3, &b"abcdefgh\nxy\n\nlast"[..]);
        let mut line = Vec::new();
        let mut lines = Vec::new();
        while let Some(cut) = next_line(&mut reader, &mut line, 4).await.unwrap() {
            lines.push((String::from_utf8(line.clone()).unwrap(), cut));
        }
        assert_eq!(
            lines,
            [
                ("abcd".to_string(), 4),
                ("xy".to_string(), 0),
                (String::new(), 0),
                ("last".to_string(), 0),
            ]
        );
    }
}

#[cfg(test)]
mod context_fence_drop_tests {
    use super::*;
    use crate::harness::lifecycle::Lifecycle;
    use crate::python::testing::{Fake, within};

    #[tokio::test]
    async fn an_ended_session_drops_its_fence_and_interpreter_table() {
        let (interpreter, fake) = Fake::connected().await;
        let lifecycle = Lifecycle::starting(Events::off());
        lifecycle.attach(interpreter.gate());
        interpreter.fence_context(&lifecycle);
        let table = Arc::downgrade(&interpreter.table);
        let lifecycle_weak = Arc::downgrade(&lifecycle);
        // As a History callback does, retain history data from the table.
        let store = Arc::new(Mutex::new(vec!["retained turn".to_string()]));
        interpreter.on_context(move |_| {
            let _store = store.lock().unwrap();
        });
        drop(fake);
        within(interpreter.gone()).await;
        drop(interpreter);
        drop(lifecycle);
        assert!(
            lifecycle_weak.upgrade().is_none(),
            "the lifecycle is retained"
        );
        assert!(
            table.upgrade().is_none(),
            "the interpreter table is retained"
        );
    }
}

#[cfg(test)]
mod cut_protocol_tests {
    #[test]
    fn cut_snapshot_protocol() {
        let output = std::process::Command::new(super::super::testing::python())
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/src/python/cut_snapshot_test.py"
            ))
            .output()
            .expect("run cut protocol tests");
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
