"""The host's half of `outrig`: a program's connection to the engine that runs it,
`outrig.config()`, and the sessions the program owns, `outrig.Session`. The bootstrap `outrig
run-new <script.py>` starts installs it before the program runs; nothing else imports it, and no
kernel ever does.

The connection is two pipes the engine passed down, one each way, each line one JSON object. They
are the program's alone: close-on-exec from here on, so no program this one starts inherits them,
and closed in a forked child. A thread of its own reads the engine's lines, so the program's
main thread, and the event loop it may run there, never serves the connection. The program's
first line is a greeting naming the protocol's version, and the script runs only once the engine
has answered with the same version. Each request, the greeting first, carries an id, and its one
reply the same id; a session's events come unasked, with none.

The engine's death ends the program and everything it started, as the bindings process ends with
its owner (`supervisor.rs`). Two things say the engine is gone: the parent-death signal, SIGHUP,
which the engine left blocked until the handler below is in place, and the end of the connection,
which the reading thread sees.

An `outrig.Agent` subclass constructed here is a root child of a session the program owns
("agent classes", below), and an object the program injects into one is served from here, by the
serving module the bindings process uses ("live objects", below).
"""

import asyncio
import base64
from collections.abc import Mapping
import builtins
import collections
import concurrent.futures
import contextlib
import contextvars
import copy
import dataclasses
import datetime
import importlib.machinery
import importlib.util
import inspect
import itertools
import json
import keyword
import os
import pathlib
import queue
import re
import select
import signal
import sys
import threading
import time
import types
import weakref
from collections.abc import Mapping

import outrig

from . import _agents, _serve, schema

# The signal the engine's death delivers: `PR_SET_PDEATHSIG`, set between fork and exec and
# blocked until `install` has put the handler in place, so a death in between is pending rather
# than lost.
DEATH_SIGNAL = signal.SIGHUP
# How long the programs this one started have to leave on SIGTERM before SIGKILL, once the engine
# is gone and nobody else will send it.
DEATH_GRACE = 1.0
# The version of the protocol over the connection, which the greeting names; the engine refuses
# any other.
PROTOCOL = 3
# How many pushes of a session's events this program holds for a reader that falls behind before
# it drops the oldest. The engine holds as many for this program, and drops past it too, counted.
EVENT_CAPACITY = 4096
# The longest line the engine reads, in bytes, its newline aside: it discards a longer one
# unanswered, having no id to answer it by. A request's body, an instance's inputs, and a
# conversation attached to it are in one: 256 MiB, about fifteen thousand turns of 16 KiB results.
LINE_MAX = 1 << 28
# The longest grace the engine takes for a session's shutdown, in seconds: an hour.
GRACE_MAX = 3600
_dying = threading.Lock()  # taken by the one call to `_die` that runs
# The connection to the engine, or `None` in a process this program forked.
_connection = None


def _diag(text):
    """One line on stderr, written on a thread of its own. Stderr is the program's, a pipe OutRig
    neither owns nor drains, so a full one may never take the line; nothing here waits for it,
    least of all the way the program ends with the engine."""
    data = f"outrig-program: {text}\n".encode("utf-8", "backslashreplace")

    def write():
        with contextlib.suppress(OSError):
            _write_all(2, data)

    # No new thread once the interpreter is shutting down: the line is dropped.
    with contextlib.suppress(RuntimeError):
        threading.Thread(target=write, name="outrig-diagnostic", daemon=True).start()


def _die(reason):
    """End this program and everything it started: SIGTERM to its process group, a grace, then
    SIGKILL to the group, itself included. Once, and on the main thread, where the signal handler
    runs. `killpg` cannot fail here: the program leads its own group, and may signal itself."""
    if not _dying.acquire(blocking=False):
        return
    _diag(f"{reason}; stopping the program and its process group")
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    os.killpg(os.getpgrp(), signal.SIGTERM)
    time.sleep(DEATH_GRACE)
    os.killpg(os.getpgrp(), signal.SIGKILL)
    os._exit(1)


def _lost():
    """The connection ended, so the engine is gone: have the main thread run `_die` through the
    signal it would have received, and kill the group from here if it cannot -- native code
    holding the main thread, or a handler of the program's own in place of `_die`."""
    os.kill(os.getpid(), DEATH_SIGNAL)
    time.sleep(DEATH_GRACE + 1.0)
    _diag("the engine is gone and the program did not stop; killing its process group")
    os.killpg(os.getpgrp(), signal.SIGKILL)


def _write_all(fd, data):
    """Write every byte of `data`, even to a pipe something has made non-blocking."""
    view = memoryview(data)
    while view:
        try:
            written = os.write(fd, view)
        except BlockingIOError:
            poller = select.poll()
            poller.register(fd, select.POLLOUT)
            poller.poll()
            continue
        view = view[written:]


class _Connection:
    """Requests to the engine, each answered by one reply with its id, notices it does not answer,
    and what it says of the program's sessions unasked -- their events, and what becomes of their
    agent class instances; all read on a thread of its own."""

    def __init__(self, fd_in, fd_out):
        self.fds = (fd_in, fd_out)
        self._send = threading.Lock()
        self._ids = itertools.count()  # from 0, the greeting's
        # id -> the `concurrent.futures.Future` its caller waits on. Callers add entries and the
        # reading thread pops them with no lock: each is one dict operation, atomic under the GIL.
        self._waiting = {}
        # A session's handle -> the `_Events` its pushes go to, from its entry to its
        # `events.end`, under the same rule.
        self.events = {}
        self.questions = {}
        # Why requests can no longer be answered, once they cannot.
        self._broken = None
        threading.Thread(target=self._read, name="outrig-engine", daemon=True).start()

    def post(self, kind, /, **fields):
        """Send a `kind` request, and return the `concurrent.futures.Future` the reading thread
        settles with the engine's reply, which names the same kind, or with `RuntimeError` when
        the engine refused the request or the connection broke. A coroutine awaits it through
        `asyncio.wrap_future`."""
        ident = next(self._ids)
        reply = self._waiting[ident] = concurrent.futures.Future()
        reply._outrig_id = ident
        try:
            self.tell(kind, id=ident, **fields)
        except BaseException:
            self._waiting.pop(ident, None)
            raise
        return reply

    def tell(self, kind, /, **fields):
        """Send a `kind` line: a notice, which the engine does not answer, unless it carries the
        `id` a request does. Raises `RuntimeError` once the connection is broken."""
        if self._broken is not None:
            raise RuntimeError(self._broken)
        # Encoded before it is sent, so a line the engine could not read is refused here rather
        # than sent to go unanswered: a str UTF-8 cannot hold -- a path that is not UTF-8, which
        # Python holds as lone surrogates -- raises `UnicodeEncodeError`, and a float JSON has no
        # form for, or a line longer than the engine reads, `ValueError`.
        line = json.dumps({"t": kind, **fields}, ensure_ascii=False, allow_nan=False,
                          separators=(",", ":") if kind in ("storage.reply", "mount_capture.reply") else None).encode()
        if len(line) > LINE_MAX:
            raise ValueError(
                f"a {kind} request of {len(line)} bytes is longer than the {LINE_MAX} the engine "
                "reads"
            )
        self.write(line + b"\n")

    def write(self, data):
        """Write `data`, whole lines already encoded. Raises `RuntimeError` once the connection
        is broken."""
        if self._broken is not None:
            raise RuntimeError(self._broken)
        try:
            with self._send:
                _write_all(self.fds[1], data)
        except OSError as e:
            raise RuntimeError(f"the connection to the engine is broken: {e}") from None

    def request(self, kind, **fields):
        """Send a `kind` request and return the engine's reply, which names the same kind."""
        return self.post(kind, **fields).result()

    def _read(self):
        # The chunks of a line not yet ended, joined once it ends: a line of many reads -- a
        # conversation exported whole -- is copied and searched once, not once per read.
        pending = []
        while True:
            try:
                chunk = os.read(self.fds[0], 1 << 16)
            except OSError as e:
                # The program closed or replaced the descriptor: the engine is not gone, so
                # nothing is killed, but nothing more can be answered.
                self._break(f"the connection to the engine is broken: {e}")
                return
            if not chunk:
                self._break("the engine that runs this program is gone")
                _lost()
                return
            start = 0
            end = chunk.find(b"\n")
            while end >= 0:
                pending.append(chunk[start:end])
                self._deliver(b"".join(pending))
                pending.clear()
                start = end + 1
                end = chunk.find(b"\n", start)
            if start < len(chunk):
                pending.append(chunk[start:])

    def _deliver(self, line):
        try:
            message = json.loads(line)
            if message["t"] in ("rpc", "published", "control"):
                # A live object's serving, whose `id` is no request's: handed to a thread of its
                # own, since handling it may write, and this one must never wait on a write.
                _served.put(message)
                return
            if "id" not in message:
                # A push, for one session: an event, `events.end` their last, or what became of
                # one of its agent class instances or their requests.
                handle = message["session"]
                if message["t"] == "events.end":
                    _storage_sessions.pop(handle, None)
                    self.events.pop(handle).push(message)
                    questions = self.questions.pop(handle, None)
                    if questions is not None: questions.push(message)
                elif message["t"].startswith("question."):
                    self.questions[handle].push(message)
                elif message["t"] in ("event", "missed"):
                    self.events[handle].push(message)
                else:
                    _pushed(message)
                return
            reply = self._waiting.pop(message["id"])
        except (ValueError, KeyError, TypeError) as e:
            _diag(f"ignored a line from the engine ({e!r}): {line[:200]!r}")
            return
        # A future a coroutine stopped waiting for is cancelled, and takes nothing.
        with contextlib.suppress(concurrent.futures.InvalidStateError):
            if message.get("t") == "error":
                why = message.get("error", "the engine refused the request")
                reply.set_exception(RuntimeError(why))
            else:
                reply.set_result(message)

    def _break(self, why):
        self._broken = why
        while self._waiting:
            _, reply = self._waiting.popitem()
            with contextlib.suppress(concurrent.futures.InvalidStateError):
                reply.set_exception(RuntimeError(why))
        # Nor will any more of a session's events come, nor of its agent class instances.
        for events in list(self.events.values()):
            events.push({"t": "events.end"})
        for questions in list(self.questions.values()):
            questions.push({"t": "events.end"})
        _closed(list(_roots.values()), terminated=True)


def _forget():
    """In a child this program forked: the connection is the program's alone, and so is the
    handler that ends the program's group."""
    global _connection
    if _connection is not None:
        for fd in _connection.fds:
            with contextlib.suppress(OSError):
                os.close(fd)
        _connection = None
    with contextlib.suppress(ValueError):
        signal.signal(DEATH_SIGNAL, signal.SIG_DFL)


def install(fd_in, fd_out):
    """Connect `outrig` to the engine over `fd_in` and `fd_out`, end the program with the engine,
    and bind each name `outrig._HOST_ONLY` lists. Main thread, before the program runs. An
    engine that does not answer the greeting with this protocol's version ends the program with
    status 1, and says why itself."""
    global _connection
    for fd in (fd_in, fd_out):
        os.set_inheritable(fd, False)
    signal.signal(DEATH_SIGNAL, lambda *_: _die("the engine that runs this program is gone"))
    # Started while the signal is still blocked, so the reading thread inherits it blocked and the
    # signal goes to the main thread, where the handler runs.
    _connection = _Connection(fd_in, fd_out)
    # Greeted while the signal is still blocked too, so a greeting that fails -- refused, or the
    # connection ending first -- ends the program here, quietly: the end of the connection has the
    # reading thread send the signal, and `_die` would print a line of its own.
    try:
        hello = _connection.request("hello", protocol=PROTOCOL)
    except RuntimeError:
        hello = {}
    if hello.get("protocol") != PROTOCOL:
        os._exit(1)
    signal.pthread_sigmask(signal.SIG_UNBLOCK, {DEATH_SIGNAL})
    os.register_at_fork(after_in_child=_forget)
    for name in outrig._HOST_ONLY:
        setattr(outrig, name, globals()[name])
    _agents._launch = _Root


# ------------------------------------------------------------------------------- the configuration


@dataclasses.dataclass(frozen=True)
class Model:
    """A concrete model the configuration declares: a `[models.<name>]` row with a provider.

    `style` is the API OutRig calls it with: the row's `style`, or its provider's where the row
    sets none. `identifier` is what OutRig sends the provider: the row's `identifier`, or its name
    where the configuration leaves that out. `context_window` and `max_tokens` are the row's
    `context-window` and `max-tokens`, or `None` where it declares none. Each is a number the
    configuration states, not the model's capacity: OutRig does not ask the provider.
    """

    name: str
    provider: str
    style: str
    identifier: str
    context_window: int | None
    max_tokens: int | None


@dataclasses.dataclass(frozen=True)
class Alias:
    """A `[models.<name>]` row with `alias`: the concrete models it stands for, in the order a
    call tries them, an alias of aliases flattened."""

    name: str
    candidates: tuple[str, ...]


@dataclasses.dataclass(frozen=True)
class Provider:
    """A `[providers.<name>]` table: its `style` -- `"chat-completions"`, `"responses"` or
    `"messages"`, the default for the models on it -- and its `base-url`. Its key is not here,
    nor the variable that holds it."""

    name: str
    style: str
    base_url: str


@dataclasses.dataclass(frozen=True)
class Events:
    """The `[events]` table: `mode` is `"off"` or `"record"`."""

    mode: str


@dataclasses.dataclass(frozen=True)
class Config:
    """The configuration `outrig run-new` loaded before this program started: see
    `help(outrig.config)`."""

    models: Mapping[str, Model]
    aliases: Mapping[str, Alias]
    providers: Mapping[str, Provider]
    default_model: str | None
    workspace: pathlib.Path | None
    mounts: tuple["Mount", ...]
    events: Events


def config():
    """The configuration `outrig run-new` loaded before this program started, as a frozen,
    read-only view.

    `outrig run-new` reads it once, from the directory it was invoked in -- with `--config` and the
    global file as for every command -- and never again: not from the script's directory, nor
    from a workspace a session later names. It is what a session this program starts is built
    from.

    - `models`: each concrete model by name, a `Model`: its provider, the style OutRig calls it
      with, the identifier OutRig sends that provider, and its declared `context_window` and
      `max_tokens`.
    - `aliases`: each alias by name, an `Alias`: the concrete models it stands for, in the order
      a call tries them.
    - `providers`: each provider by name, a `Provider`: its `style`, the default for its models,
      and its `base_url`.
    - `default_model`: the model or alias `default-model` names, or `None`.
    - `workspace`: the configured `[workspace] host-path`, resolved to an absolute path on this
      host, or `None` where the configuration names none.
    - `mounts`: each configured `[[workspace.mounts]]` entry, a `Mount` of its host path. The
      workspace and these are the interactive session's: a session this program starts mounts
      them only where the program passes them to it.
    - `events`: the `[events]` table, whose `mode` is `"off"` or `"record"`.

    A declared window is a number the configuration states, not the model's capacity: OutRig
    does not ask the provider. No API key, no `${VAR}` value and no other secret is in the view;
    the engine resolves those itself when a session calls a model.

    Every call asks the engine, and returns a new value.
    """
    if _connection is None:
        raise RuntimeError(
            "outrig.config() answers in the program `outrig run-new` started, not in a process it "
            "forked"
        )
    view = _connection.request("config")["config"]
    workspace = view["workspace"]
    return Config(
        models=types.MappingProxyType(
            {name: Model(name=name, **row) for name, row in view["models"].items()}
        ),
        aliases=types.MappingProxyType(
            {
                name: Alias(name=name, candidates=tuple(row["candidates"]))
                for name, row in view["aliases"].items()
            }
        ),
        providers=types.MappingProxyType(
            {name: Provider(name=name, **row) for name, row in view["providers"].items()}
        ),
        default_model=view["default_model"],
        workspace=None if workspace is None else pathlib.Path(workspace),
        mounts=tuple(Mount(**row) for row in view["mounts"]),
        events=Events(**view["events"]),
    )


# ---------------------------------------------------------------------------------------- sessions

# Each session's handle on the connection, which the program chooses.
_handles = itertools.count(1)
_storage_sessions = weakref.WeakValueDictionary()
# The session whose `async with` block the code reading it runs in.
_current = contextvars.ContextVar("outrig.current_session", default=None)


@dataclasses.dataclass(frozen=True)
class Mount:
    """A directory a session's container sees, at its path on this host, so a path means the
    same file on both sides: one a live object returns names the file agent code opens.

    `host_path` is the directory, a str or path made absolute against the working directory when
    the `Mount` is made. `access` is `"read-only"`, the default, or `"read-write"`.
    """

    host_path: str
    access: str = "read-only"

    def __post_init__(self):
        object.__setattr__(self, "host_path", str(pathlib.Path(self.host_path).absolute()))
        if self.access not in ("read-only", "read-write"):
            raise ValueError(f"access is 'read-only' or 'read-write', not {self.access!r}")


def _mounts(mounts):
    """`mounts`, each a `Mount` or a path, as `Mount`s; `TypeError` for one path given alone."""
    if isinstance(mounts, str):
        raise TypeError("mounts takes Mount entries or paths, not one path")
    return tuple(m if isinstance(m, Mount) else Mount(m) for m in mounts)


def _strings(name, value):
    """`value`, a list of strings, as a tuple; `TypeError` naming `name` otherwise."""
    if isinstance(value, str):
        raise TypeError(f"{name} takes a list of strings, not one string")
    value = tuple(value)
    if not all(isinstance(item, str) for item in value):
        raise TypeError(f"{name} takes strings, not {value!r}")
    return value


def _string_map(name, value):
    """`value`, a mapping of strings to strings, as a dict; `TypeError` naming `name` otherwise."""
    if not isinstance(value, Mapping) or not all(
        isinstance(key, str) and isinstance(item, str) for key, item in value.items()
    ):
        raise TypeError(f"{name} takes a mapping of strings to strings, not {value!r}")
    return dict(value)


@dataclasses.dataclass(frozen=True)
class Application:
    """A session's application code: the package holding this program's agent classes and what
    they import, which the session's interpreter imports from in every kernel.

    `path` is a directory whose top-level entries are packages and modules, as a project's `src/`
    is, or a pure-Python wheel, a file whose name ends `.whl`: a str or path made absolute against
    the working directory when the `Application` is made. A wheel's files are laid out as an
    installer lays them out, its `.dist-info` with them; the `Requires-Dist` in its metadata is
    not read. `requires` names the distributions it imports beyond the standard library and
    `outrig`, as a binding's `requires` does: a name, extras, a version specifier and markers,
    never a path or a URL. `imports` names the modules imported as the session starts, in order.

    Entry reads the directory or the wheel with no Python run, refuses it if anything in it is
    compiled or a link, or if the wheel's tags are not pure Python's, and copies it whole to a
    directory named for its digest, which the container mounts read-only: the session runs that
    copy, whatever happens to `path` meanwhile. The copy goes on
    `sys.path` after the `outrig` package and before the working directory, so no file there takes
    the place of one of its modules, and its `requires` -- pure-Python wheels only -- is installed
    and placed beside it. Each module of `imports` is then imported, and one that raises, is not
    found, reaches compiled code or takes more than 30 seconds fails entry, naming it and ending
    with the end of its traceback. A module not named imports when something first imports it.
    """

    path: str
    requires: tuple = ()
    imports: tuple = ()

    def __post_init__(self):
        object.__setattr__(self, "path", str(pathlib.Path(self.path).absolute()))
        for name in ("requires", "imports"):
            object.__setattr__(self, name, _strings(name, getattr(self, name)))


@dataclasses.dataclass(frozen=True)
class Producer:
    """Who publishes a session's records: the program's `name`, its `version`, and the event
    payload `schema` version (not the CloudEvents envelope version). Available at entry as
    `session.producer`, whether or not the program reads `session.events()`. `task` is the
    owner's opaque durable task identity from `Session(task=...)`, or `None`."""

    name: str
    version: str
    schema: int
    task: str | None = None


@dataclasses.dataclass(frozen=True)
class Event:
    """One record of a session's events, as `events.jsonl` records it.

    `id` is its place in the session's sequence, from 1; `type` its type after `org.outrig.`,
    such as `session.state`; `subject` the agent it belongs to, or `None` for one about the
    session; `time` when it was published, an aware `datetime` in UTC; and `data` its payload, as
    decoded JSON. The event log's reference says what each type means.
    """

    id: int
    type: str
    subject: str | None
    time: datetime.datetime
    data: dict


@dataclasses.dataclass(frozen=True)
class Missed:
    """`count` records of a session's events lost between the item before this one and the item
    after it, because they were not read in time: see `help(outrig.Session.events)`."""

    count: int


@dataclasses.dataclass(frozen=True)
class ClosedBy:
    """What closed a session's admission: `by` is `"owner"` -- the program, or the shutdown --
    or `"interpreter_exited"`, with the exit's `cause`."""

    by: str
    cause: str | None = None


@dataclasses.dataclass(frozen=True)
class Stopped:
    """Whether what a session started is proven stopped: `state` is `"proven"`, or `"not_proven"`
    with the `reason`."""

    state: str
    reason: str | None = None


@dataclasses.dataclass(frozen=True)
class ExecutionOutcome:
    """An execution running when a session's admission closed, and how it ended: its `id`, and its
    `status`, `"ok"` or `"error"` when its result arrived, `"unknown"` when none did -- what it
    did may or may not have happened."""

    id: int
    status: str


@dataclasses.dataclass(frozen=True)
class HostedCall:
    """A hosted request whose outcome came after a session's admission closed: its `request` id,
    the `agent` that made it, its `binding`, its `outcome` -- `"returned"`, `"raised"`,
    `"refused"`, `"cancelled"` or `"unknown"` -- and the `reason` for one of the last three, such
    as `"admission_closed"` or `"killed"`, or `None`."""

    request: int
    agent: str
    binding: str
    outcome: str
    reason: str | None


@dataclasses.dataclass(frozen=True)
class ServiceCall:
    """A call of a service's method whose outcome came after a session's admission closed: its
    `call` id, the `service`, the `method` by its exact name, the `agent` that made it, its
    `outcome` -- `"returned"`, `"raised"`, `"refused"`, `"cancelled"` or `"unknown"` -- the
    service's `category` for a `"raised"` one, and the `reason` for one of the last three, such as
    `"admission_closed"` or `"closed"`; each `None` where there is none."""

    call: int
    service: str
    method: str
    agent: str
    outcome: str
    category: str | None
    reason: str | None


@dataclasses.dataclass(frozen=True)
class RequestOutcome:
    """A request open at close or ended at a sleep cut: its `request` id, the `child` it was made
    of, the `channel` it was sent on -- `None` for a submission -- and its `outcome`: `"closed"`,
    `"suspended"` at a sleep cut, whatever ended it first, or `"terminated"` when the interpreter
    died before anything did."""

    request: int
    child: str
    channel: str | None
    outcome: str


@dataclasses.dataclass(frozen=True)
class BindingStop:
    """How the process holding a session's bindings stopped: SIGTERM to its process group, a
    grace, and SIGKILL if anything was left. `names` are its bindings; `group_empty` whether its
    group is proven empty; `killed` whether SIGKILL was needed; `survivors` what was left in the
    group when it could not be proven empty, each `<pid> <command> <state>`; and `exited` how the
    process ended, when it ended while the session ran, or `None`."""

    names: tuple[str, ...]
    group_empty: bool
    killed: bool
    survivors: tuple[str, ...]
    exited: str | None


@dataclasses.dataclass(frozen=True)
class LogLoss:
    """Records a session's `events.jsonl`, at `path`, did not get: how many (`records`), why the
    first was lost (`first`), and why the file may hold a partial record when the writer could
    not prove its rollback (`integrity`), or `None`."""

    path: str
    records: int
    first: str
    integrity: str | None


@dataclasses.dataclass(frozen=True)
class EventDelivery:
    """How a session's events reached their subscribers: `last_sequence`, the id of the last one
    published; `missed`, how many each subscription lost, in the order they were made -- the
    first is `Session.events()`'s, the engine's drops and this program's together -- and `log`, a
    `LogLoss` when `events.jsonl` missed any, or `None`."""

    last_sequence: int
    missed: tuple[int, ...]
    log: LogLoss | None


@dataclasses.dataclass(frozen=True)
class McpServiceStop:
    """One MCP service at a session's close: the `service`, its `placement`, how its start ended
    (`outcome`), `how` it was stopped -- `"stopped"`, its container stopped; `"with_primary"`, it
    ended with the session's container; `"disconnected"`, the HTTP session to a URL server ended,
    the server not the session's to stop; or `"not_started"` -- and whether that is `proven`."""

    service: str
    placement: str
    outcome: str
    how: str
    proven: bool


@dataclasses.dataclass(frozen=True)
class McpUncertainCall:
    """A call of an MCP service's tool that ended may have dispatched at any point in a session:
    its request was handed to the server and no answer was read, so the server may have done what
    it asked. Its `call` id, the `service`, the `tool` by its exact name, the `agent` that made it,
    the `failure` that cut it off -- `"transport"`, `"timeout"`, `"canceled"`, `"other"` -- and the
    `reason` it was told to stop, such as `"deadline"` or `"closed"`; each `None` where there is
    none. Nothing called it again."""

    call: int
    service: str
    tool: str
    agent: str
    failure: str | None
    reason: str | None


@dataclasses.dataclass(frozen=True)
class ShutdownReport:
    """What a session's shutdown found: `session.shutdown_report` after the exit.

    `verdict` is what it adds up to:

    - `"clean"`: everything the session started is stopped, and every outcome is known.
    - `"stopped_with_unknown"`: everything is stopped, and some execution, hosted call or service
      call was cut off, or an MCP call may have reached its server unanswered. Its outcome is
      unknown, never failed: its effect may stand.
    - `"not_proven_stopped"`: something could not be confirmed stopped, and may still be acting;
      the exit raised `ShutdownException`. Do not reuse what the session ran on.

    `closed_by`, a `ClosedBy`, is what closed admission; `stopped`, a `Stopped`, whether
    everything is proven stopped; `executions`, each execution running when admission closed;
    `hosted`, each hosted call whose outcome came after admission closed; `services`, each
    `ServiceCall` whose outcome came after it; `mcp_services`, each `McpServiceStop`, every MCP
    service and how it was stopped; `mcp_uncertain`, each `McpUncertainCall`, every MCP call that
    may have reached its server unanswered during the session; `requests`, each
    `RequestOutcome`, a request made of a child agent that was open then; `bindings`, a
    `BindingStop`, how the process holding the bindings stopped, or `None` for a session with
    none; `continuation`, the last acknowledged checkpoint and what a forced stop after it
    could lose, or `None` when no save committed; `publications`, the outcomes of uploads
    in flight at close; and `events`, an `EventDelivery`, how the
    session's events were delivered. It never depends on `Session.events()` having been read.
    """

    verdict: str
    closed_by: ClosedBy
    stopped: Stopped
    executions: tuple[ExecutionOutcome, ...]
    hosted: tuple[HostedCall, ...]
    services: tuple[ServiceCall, ...]
    requests: tuple[RequestOutcome, ...]
    bindings: BindingStop | None
    events: EventDelivery
    mcp_services: tuple[McpServiceStop, ...] = ()
    mcp_uncertain: tuple[McpUncertainCall, ...] = ()
    continuation: Mapping | None = None
    publications: tuple[Mapping, ...] = ()


def _report(raw, lost):
    """The `ShutdownReport` the engine's JSON `raw` describes, with the `lost` records this program
    dropped added to what its subscription missed."""
    bindings, events = raw["bindings"], raw["events"]
    if bindings is not None:
        names, survivors = tuple(bindings.pop("names")), tuple(bindings.pop("survivors"))
        bindings = BindingStop(names=names, survivors=survivors, **bindings)
    missed = list(events["missed"])
    missed[0] += lost
    return ShutdownReport(
        verdict=raw["verdict"],
        closed_by=ClosedBy(**raw["closed_by"]),
        stopped=Stopped(**raw["stopped"]),
        executions=tuple(
            ExecutionOutcome(id=row["execid"], status=row["status"]) for row in raw["executions"]
        ),
        hosted=tuple(HostedCall(**row) for row in raw["hosted"]),
        services=tuple(ServiceCall(**row) for row in raw["services"]),
        mcp_services=tuple(McpServiceStop(**row) for row in raw.get("mcp_services", ())),
        mcp_uncertain=tuple(McpUncertainCall(**row) for row in raw.get("mcp_uncertain", ())),
        requests=tuple(RequestOutcome(**row) for row in raw["requests"]),
        continuation=raw.get("continuation"),
        publications=tuple(raw.get("publications", ())),
        bindings=bindings,
        events=EventDelivery(
            last_sequence=events["last_sequence"],
            missed=tuple(missed),
            log=None if events["log"] is None else LogLoss(**events["log"]),
        ),
    )


class ShutdownException(Exception):
    """A session's exit could not prove that everything the session started stopped: something
    it started may still be acting. Raised in the task that left the session's `async with`
    block, with the block's own exception, if any, as its `__context__`.

    `report` is the session's `ShutdownReport`, also its `shutdown_report`; `report.stopped`
    says what could not be confirmed stopped. Not an `outrig.AgentError`: it is about the
    session, not about an agent's work.
    """

    def __init__(self, report):
        super().__init__(f"the session is not proven stopped: {report.stopped.reason}")
        self.report = report


class _Events:
    """One session's events as the engine pushes them, held for `Session.events()`: at most
    `EVENT_CAPACITY` pushes, the oldest dropped and counted as more arrive, so the reading thread
    never waits for the program's reader."""

    def __init__(self):
        self.lock = threading.Lock()
        self.held = collections.deque()  # `event` and `missed` pushes, oldest first
        self.gap = 0  # records lost before the front of `held`, not yet reported
        self.lost = 0  # `event` pushes dropped here, in all
        self.ended = False  # `events.end` came
        self.waiter = None  # the future a reader awaits while nothing is held

    def push(self, message):
        """Take one push, on the reading thread."""
        with self.lock:
            if message["t"] == "events.end":
                self.ended = True
            else:
                if len(self.held) == EVENT_CAPACITY:
                    oldest = self.held.popleft()
                    if oldest["t"] == "missed":
                        self.gap += oldest["count"]
                    else:
                        self.gap += 1
                        self.lost += 1
                self.held.append(message)
            waiter, self.waiter = self.waiter, None
        if waiter is not None:
            # A loop that has closed has no reader left to wake.
            with contextlib.suppress(RuntimeError):
                waiter.get_loop().call_soon_threadsafe(_wake, waiter)

    def __aiter__(self):
        return self

    async def __anext__(self):
        while True:
            with self.lock:
                # The engine's own counts at the front join the gap, which one `Missed` reports.
                while self.held and self.held[0]["t"] == "missed":
                    self.gap += self.held.popleft()["count"]
                if self.gap:
                    gap, self.gap = self.gap, 0
                    return Missed(gap)
                if self.held:
                    record = self.held.popleft()["record"]
                    break
                if self.ended:
                    raise StopAsyncIteration
                self.waiter = waiter = asyncio.get_running_loop().create_future()
            await waiter
        return Event(
            id=int(record["id"]),
            type=record["type"].removeprefix("org.outrig."),
            subject=record.get("subject"),
            time=datetime.datetime.fromisoformat(record["time"]),
            data=record["data"],
        )


def _wake(waiter):
    if not waiter.done():
        waiter.set_result(None)


async def _settled(reply):
    """Wait until `reply`, a request's future, is settled, through any cancellation of the task
    meanwhile. Return the cancellation that came, or `None`, for the caller to raise once it has
    read the reply."""
    waiting = asyncio.wrap_future(reply)
    cancelled = None
    while not waiting.done():
        try:
            await asyncio.wait([waiting])
        except asyncio.CancelledError as e:
            cancelled = e
    # Read here, so a refusal the caller reads from `reply` is not also logged as never read.
    waiting.exception()
    return cancelled


def _mcp_common(declaration):
    """Check what every MCP declaration has -- its `name`, `image` or `url` where it has one,
    `env` or `headers`, `call_timeout_secs` and `description` -- and make its `env` or `headers` a
    plain dict."""
    for field in ("name", "image", "url"):
        value = getattr(declaration, field, "")
        if not isinstance(value, str):
            raise TypeError(f"{field} takes a string, not {value!r}")
    for field in ("env", "headers"):
        if hasattr(declaration, field):
            object.__setattr__(
                declaration, field, _string_map(field, getattr(declaration, field))
            )
    timeout = declaration.call_timeout_secs
    if timeout is not None and (isinstance(timeout, bool) or not isinstance(timeout, int)):
        raise TypeError(
            f"call_timeout_secs takes None or a whole number of seconds, not {timeout!r}"
        )
    if declaration.description is not None and not isinstance(declaration.description, str):
        raise TypeError(f"description takes None or a string, not {declaration.description!r}")


@dataclasses.dataclass(frozen=True)
class McpCommand:
    """An MCP server a session places in its container, beside the interpreter, as the session's
    user: `command` exec'd there, bound as `name` -- a Python identifier nothing else in the
    session takes -- for agent code to reach as `outrig.bindings[name]`, its tools its methods.

    `env` sets the server's environment: each value a literal, or `"${VAR}"`, which the engine
    resolves. A server here may hold no credential -- its environment would be readable from
    agent Python -- so one with a `"${VAR}"` value does not start, and `session.mcp` says why:
    place it in an `McpSidecar`. `call_timeout_secs` bounds each of its calls in place of the
    session's ten minutes; `description` is what agents are told it is, in place of the first line
    of the server's own `instructions`.
    """

    name: str
    command: tuple
    env: Mapping = dataclasses.field(default_factory=dict)
    call_timeout_secs: int | None = None
    description: str | None = None

    _placement = "command"

    def __post_init__(self):
        object.__setattr__(self, "command", _strings("command", self.command))
        _mcp_common(self)


@dataclasses.dataclass(frozen=True)
class McpSidecar:
    """An MCP server a session places in a container of its own, of `image`, bound as `name`:
    `command` exec'd there, or, with no `command`, the image's entrypoint handed `args`.

    `env` is as for `McpCommand`, and a `"${VAR}"` value is allowed here: the container holds it,
    not the interpreter's. `workspace` is how much of the session's working directory, its `cwd`,
    it sees -- `"none"`, the default, `"ro"` or `"rw"` -- at its path on this host, and `mounts`
    the directories it sees besides, each a `Mount` or a path, at its path on this host. It never
    sees more of the working directory than the session's mounts grant there, or anywhere inside
    it -- a read-only mount inside a `"rw"` working directory stays read-only: one that asks for it
    in a session with no `cwd`, or for `"rw"` where the session mounts it read-only, fails the
    entry. `call_timeout_secs` and `description` are as for `McpCommand`.
    """

    name: str
    image: str
    command: tuple | None = None
    args: tuple = ()
    env: Mapping = dataclasses.field(default_factory=dict)
    workspace: str = "none"
    mounts: tuple = ()
    call_timeout_secs: int | None = None
    description: str | None = None

    _placement = "sidecar"

    def __post_init__(self):
        if self.command is not None:
            object.__setattr__(self, "command", _strings("command", self.command))
        object.__setattr__(self, "args", _strings("args", self.args))
        if self.workspace not in ("none", "ro", "rw"):
            raise ValueError(f"workspace is 'none', 'ro' or 'rw', not {self.workspace!r}")
        object.__setattr__(self, "mounts", _mounts(self.mounts))
        _mcp_common(self)


@dataclasses.dataclass(frozen=True)
class McpPrimaryView:
    """An MCP server a session places as `image`'s entrypoint, handed `args`, in a container that
    sees the session container's whole filesystem, bound as `name`. As in an `McpCommand`, it may
    hold no credential; `env`, `call_timeout_secs` and `description` are as there."""

    name: str
    image: str
    args: tuple = ()
    env: Mapping = dataclasses.field(default_factory=dict)
    call_timeout_secs: int | None = None
    description: str | None = None

    _placement = "primary_view"

    def __post_init__(self):
        object.__setattr__(self, "args", _strings("args", self.args))
        _mcp_common(self)


@dataclasses.dataclass(frozen=True)
class McpUrl:
    """An MCP server a session dials at `url`, over streamable HTTP from this host, bound as
    `name`: no container of the session's runs it, and it sees no file of the session's.

    `headers` sets what each request carries: each value a literal, or `"${VAR}"`, which the
    engine resolves; no value reaches this program or the agent. Each request also carries the
    session's `mcp_identity` headers, which `headers` may not name. `trust_anchor` is a
    certificate authority, PEM, its client trusts -- a path on this host, or the PEM as `bytes` --
    beside the system's roots, or, with `trust="only"`, in their place. `allow_stateless` takes a
    server that issues no session, as by default. A URL with a user name or password in it, a
    scheme other than `http` or `https`, or a header HTTP or the protocol sets itself -- in
    `headers` or `mcp_identity` -- does not start, and `session.mcp` says why.
    `call_timeout_secs` and `description` are as for `McpCommand`.
    """

    name: str
    url: str
    headers: Mapping = dataclasses.field(default_factory=dict)
    trust_anchor: str | os.PathLike | bytes | None = None
    trust: str = "with-system-roots"
    allow_stateless: bool = True
    call_timeout_secs: int | None = None
    description: str | None = None

    _placement = "url"

    def __post_init__(self):
        anchor = self.trust_anchor
        if anchor is not None and not isinstance(anchor, bytes):
            if not isinstance(anchor, (str, os.PathLike)):
                raise TypeError(
                    f"trust_anchor takes None, a path or the PEM as bytes, not {anchor!r}"
                )
            object.__setattr__(self, "trust_anchor", str(pathlib.Path(anchor).absolute()))
        if self.trust not in ("with-system-roots", "only"):
            raise ValueError(f"trust is 'with-system-roots' or 'only', not {self.trust!r}")
        if not isinstance(self.allow_stateless, bool):
            raise TypeError(f"allow_stateless takes a bool, not {self.allow_stateless!r}")
        _mcp_common(self)


def _mcp_declared(declaration):
    """What the engine is sent of an MCP declaration: its fields, and its placement -- a trust
    anchor tagged as a path or as the PEM."""
    declared = {"placement": declaration._placement, **dataclasses.asdict(declaration)}
    anchor = declared.get("trust_anchor")
    if isinstance(anchor, bytes):
        declared["trust_anchor"] = {"pem": anchor.decode("ascii")}
    elif anchor is not None:
        declared["trust_anchor"] = {"path": anchor}
    return declared


@dataclasses.dataclass(frozen=True)
class McpPolicy:
    """How a session's MCP servers start: `connect_budget_secs`, how long each has to start --
    every attempt and every wait between them -- before it is `"unavailable"`, from 1 to 3600
    seconds as the configuration's `mcp-connect-budget-secs` is, that or two minutes when `None`;
    and `reconnect_max`, how many times one is connected again after its transport fails, three
    when `None`. Raises `TypeError` for a value of another type, and `ValueError` for one out of
    range."""

    connect_budget_secs: float | None = None
    reconnect_max: int | None = None

    def __post_init__(self):
        budget = self.connect_budget_secs
        if budget is not None:
            if isinstance(budget, bool) or not isinstance(budget, (int, float)):
                raise TypeError(
                    f"connect_budget_secs takes None or a number of seconds, not {budget!r}"
                )
            if not 1 <= budget <= _MCP_CONNECT_BUDGET_MAX:
                raise ValueError(
                    f"connect_budget_secs takes from 1 to {_MCP_CONNECT_BUDGET_MAX} seconds, "
                    f"not {budget!r}"
                )
        reconnects = self.reconnect_max
        if reconnects is not None:
            if isinstance(reconnects, bool) or not isinstance(reconnects, int):
                raise TypeError(f"reconnect_max takes None or an int, not {reconnects!r}")
            if not 0 <= reconnects < 2**32:
                raise ValueError(f"reconnect_max takes a count from 0, not {reconnects!r}")


# The most `connect_budget_secs` may be: the configuration's `mcp-connect-budget-secs`'s.
_MCP_CONNECT_BUDGET_MAX = 3600


@dataclasses.dataclass(frozen=True)
class McpCause:
    """Why an MCP service did not start, holding no value a `"${VAR}"` resolved to: the
    `service`, the `server`'s own name where it differs, its `placement` -- `"command"`,
    `"sidecar"`, `"primary_view"` or `"url"` -- who it was `declared_in`, the `command` run with
    its environment as declared, how its transport ended (`exit`), the end of what it wrote to
    stderr (`stderr_tail`), what went wrong (`message`), the `kind` of failure -- `"transport"`,
    `"protocol"`, `"timeout"`, `"canceled"` or `"other"` -- and how many `attempts` were made; each
    `None` where there is none."""

    service: str
    server: str | None
    placement: str
    declared_in: str
    command: str | None
    exit: str | None
    stderr_tail: str | None
    message: str
    kind: str | None
    attempts: int


@dataclasses.dataclass(frozen=True)
class McpOutcome:
    """How a declared MCP service's start ended: `session.mcp[name]` after entry. `outcome` is
    `"ready"` -- started and bound, with `tools` tools in its first listing, generation `listing`,
    after `attempts` attempts, and in `undecoded` each tool its server listed that did not decode,
    left out, as `(name, reason)` -- or `"unavailable"`, `"refused"`, `"misconfigured"`,
    `"unclassified"` or, for a repository's `url` entry nobody approved, `"unapproved"`, with the
    `McpCause` in `cause`. The session starts with the ready ones; what the others mean is this
    program's to decide."""

    service: str
    outcome: str
    tools: int | None = None
    listing: int | None = None
    attempts: int | None = None
    undecoded: tuple[tuple[str | None, str], ...] = ()
    cause: McpCause | None = None


def _mcp_outcome(row):
    """The `McpOutcome` the engine's `row` describes."""
    row = dict(row)
    outcome = row.pop("outcome")
    if outcome == "ready":
        row["undecoded"] = tuple(
            (each.get("name"), each.get("reason")) for each in row.get("undecoded", ())
        )
        return McpOutcome(outcome=outcome, **row)
    return McpOutcome(service=row["service"], outcome=outcome, cause=McpCause(**row))


class SaveResult(dict):
    """The staged cut, with a future for durable publication rather than cleanup."""
    def __init__(self, values, publication):
        super().__init__(values)
        self.publication = publication


def _resume_request(resume, reconciliation, storage):
    """Copy a source and newer records to JSON values; never retain a live proxy."""
    if resume is None:
        if reconciliation is not None:
            raise ValueError("reconciliation requires resume")
        return None
    if isinstance(resume, _Package):
        source = {"package": resume._wire()}
    elif isinstance(resume, Mapping):
        if "manifest" in resume:
            source = {"package": _Package(resume)._wire()}
        else:
            if storage is None:
                raise ValueError("resuming a checkpoint requires storage")
            source = {"checkpoint": dict(resume)}
    else:
        raise TypeError("resume takes a checkpoint mapping or a saved package")
    if reconciliation is None:
        reconciliation = {"facts": []}
    if not isinstance(reconciliation, Mapping):
        raise TypeError("reconciliation takes a mapping with sourced facts")
    # JSON is the authority boundary. Reject NaN and non-values now, before entry starts.
    return json.loads(json.dumps({"source": source, "reconciliation": dict(reconciliation)},
                                ensure_ascii=False, allow_nan=False))


@dataclasses.dataclass(frozen=True)
class SnapshotWriter:
    """A writer covered by a mount's snapshot guarantee, not a claim it was stopped.

    `kind` is `primary` (interpreter tasks, threads and descendants), `bindings` (the hosted
    process and descendants), or `service`, `mcp_service`, `live_object`, `external` with an
    exact registered `name`. `external` records an owner-known writer for audit. Coverage never
    settles unfinished calls or external effects. No wildcard or prefix matching is performed.
    """

    kind: str
    name: str | None = None

    def __post_init__(self):
        if self.kind in ("primary", "bindings"):
            if self.name is not None:
                raise ValueError(f"{self.kind} has no name")
        elif self.kind in ("service", "mcp_service", "live_object", "external"):
            if not isinstance(self.name, str) or not self.name.strip():
                raise ValueError(f"{self.kind} requires a nonempty name")
        else:
            raise ValueError(f"unknown snapshot writer kind {self.kind!r}")

    def _wire(self):
        return self.kind if self.name is None else {self.kind: self.name}


@dataclasses.dataclass(frozen=True)
class SnapshotGuarantee:
    """The owner's explicit promise for one mount, recorded in the saved manifest.

    Each capture must return a complete, coherent snapshot of the requested trees, taken during
    that invocation and including writes completed before it began, even while `writers` run.
    This is stronger than crash consistency or two equal reads. `description` names the mechanism
    and scope; `writers` contains `SnapshotWriter` entries. OutRig validates paths and bounds, not
    the truth of this trusted owner assertion. The guarantee is mount-local, not a transaction
    across mounts, and never suppresses unfinished calls or uncertain effects.
    """

    description: str
    writers: tuple[SnapshotWriter, ...] = ()

    def __post_init__(self):
        if not isinstance(self.description, str) or not self.description.strip():
            raise ValueError("a snapshot guarantee needs a nonempty description")
        writers = tuple(self.writers)
        if any(not isinstance(writer, SnapshotWriter) for writer in writers):
            raise TypeError("writers must contain SnapshotWriter entries")
        object.__setattr__(self, "writers", writers)

    def _wire(self):
        return {"description": self.description, "writers": [writer._wire() for writer in self.writers]}


@dataclasses.dataclass(frozen=True)
class MountCaptureRequest:
    """One mount-local capture, after admission pauses and known calls drain.

    `mount` is the exact container destination; `host` is its pinned host source. `paths` lists
    selected absolute container paths. Return a mapping of paths to `bytes` for regular files
    or `None` for directories, including every selected root and all its descendants. Do not
    return undesignated paths, symlinks or special files. `max_bytes` bounds total file bytes;
    the engine also limits the package to 10,000 entries and absolute path depth 128.
    `deadline` is a local `time.monotonic()` deadline. A late answer cannot publish a save.
    """

    mount: str
    host: str
    paths: tuple[str, ...]
    max_bytes: int
    deadline: float


@dataclasses.dataclass(frozen=True)
class MountCapture:
    """Register an owner capture callback for one exact container mount destination.

    Pass entries in `Session(mount_captures=[...])`. `mount` must be a declared mount destination;
    nested mounts need their own registrations. `guarantee` is a `SnapshotGuarantee` and
    `capture(request)` returns the mapping described by `MountCaptureRequest`, once per cut.
    Synchronous callbacks run in a worker thread; an awaitable result is awaited on the owner's
    loop. The callback must not depend on an agent or a service held by the cut.

    Errors, invalid output and timeouts fail closed, even for a degraded save. Timeout abandons
    the answer, not the callback: it may finish later and must clean up its resources. Another
    capture on this mount is refused until it ends. Supply new registrations on resume; saved
    guarantees do not confer coverage on a later cut.
    """

    mount: str
    guarantee: SnapshotGuarantee
    capture: object

    def __post_init__(self):
        mount = os.fspath(self.mount)
        if not isinstance(mount, str) or not os.path.isabs(mount) or os.path.normpath(mount) != mount:
            raise ValueError("capture mount must be a normalized absolute container path")
        if not isinstance(self.guarantee, SnapshotGuarantee):
            raise TypeError("guarantee must be a SnapshotGuarantee")
        if not callable(self.capture):
            raise TypeError("capture must be callable")
        object.__setattr__(self, "mount", mount)


class Session:
    """A session this program owns, with no primary agent: a container, the interpreter in it,
    and the configuration's bindings, which the engine that runs this program starts and stops.

        async with outrig.Session(mounts=["./repo"], cwd="./repo") as session:
            ...
        print(session.shutdown_report.verdict)

    Making one checks its inputs and starts nothing:

    - `mounts`: the directories its container sees, each at its path on this host: a `Mount`, or
      a path, which is `Mount(path)`, read-only. The configuration's `[workspace]` and
      `[[workspace.mounts]]` are not mounted: `outrig.config()` shows them, for a program that
      passes them here. A directory given twice raises `ValueError`.
    - `cwd`: the interpreter's working directory, where agent code runs and what its imports
      find: a directory in one of `mounts`, or `ValueError`. `None` leaves the image's.
    - `grace`: how many seconds the exit lets what is still running -- hosted calls, executions --
      finish before it stops what is left, at most an hour, or `None` for the engine's default,
      five. It bounds that wait only: interrupting kernels and stopping the bindings and the
      container after it take bounded times of their own.
    - `application`: an `Application`, the code this program's agent classes are in, which every
      kernel of the session imports from; or `None`.
    `session.questions` receives questions asked by its root agents: `async for q in
    session.questions` (or `await session.questions.receive()`) yields an OpenQuestion with
    `id`, `asker`, `body` (a Question), and `closed`. Run this receiver concurrently with
    the agents. Answers have no timeout. Withdrawal marks the object closed; session end
    closes the iterator. This endpoint is independent of the lossy events subscription.

    - `mcp`: the MCP servers it places and binds, each an `McpCommand`, an `McpSidecar`, an
      `McpPrimaryView` or an `McpUrl`; `mcp_policy`, an `McpPolicy`, how they start; and
      `mcp_identity`, a
      mapping of header names to values carried unread on every request to a URL server this
      program declares. Each starts with the session, beside its interpreter, and one that does
      not start does not fail entry: `session.mcp` says how each start ended.

    - `resume`: a saved package (or its persisted mapping), or a checkpoint mapping with
      `storage` supplied to read it. Starts a fresh interpreter, restores designated state and
      history, and opens on a reset notice. Nothing is re-executed; old variables and authority
      are gone. Differing workspace files are kept and reported, as are application code changes.
    - `reconciliation`: a JSON mapping `{"facts": [...]}` of authoritative newer owner records.
      Each fact carries `source` and `kind`: `request_answered` (`channel`, `request_id`,
      `answer`), `message_consumed` (`channel`, `item_id`), `effect` (`ticket`, `outcome`,
      optional `detail`), or `note` (`text`). Requires `resume`. `session.resumed` holds the
      engine's resume outcome after entry, or `None` for an ordinary start.

    `task` is an optional opaque string joining sessions of the same durable task. OutRig
    never parses it; entry refuses more than 256 UTF-8 bytes without truncation. It is carried
    on the first `session.producer` event and the `producer.task` accessor; session-local ids
    and the event source still belong to this session alone.

    `audience="embedder"` (the default) makes `events()` withhold operator fields,
    naming them in `event.data["redacted"]`. `audience="operator"` includes host tracebacks
    and boundary argument previews. `outrig run-new` runs a trusted host program: the
    operator projection is its own to ask for. This is field redaction, never content scrubbing.

    Relative paths are made absolute against the working directory now. A mount that does not
    exist, is not a directory, or is `/`, a `cwd` that is not a directory, and an application
    whose path is not a directory, fail entry.

    `async with` starts it in the image `default-image` names, with the configured factory
    bindings -- a repository's own only where its exact declaration was approved in that
    repository before, as a session asks nobody -- and records its events in its session
    directory under `[events] mode = "record"`. Inside the block it is `current_session()`, in
    the tasks created there too. A session is entered once. A start that fails raises
    `RuntimeError` with the engine's reason, once what it had started is stopped, and the block
    does not run; one asking for more mounts than the engine reads in a request raises
    `ValueError` before anything starts.

    An `outrig.Agent` constructed inside the block is a child of the session (see
    `help(outrig.Agent)`): enter its `async with` inside this one, since leaving this block
    releases it, and its requests still open end with `outrig.SessionClosing`.

    Leaving the block, however it ends, closes admission, shuts the session down and sets
    `shutdown_report`, a `ShutdownReport`. When the engine could not prove that everything the
    session started stopped, leaving raises `ShutdownException`, with the block's own exception,
    if any, as its `__context__`; otherwise the block's exception propagates.

    A cancellation never leaves the session running. One while entry waits has the engine stop
    the start, and what it had made, before it propagates; had the start just finished, the
    session is shut down and `shutdown_report` set. One while the exit waits is raised once the
    shutdown is done.

    `inject` gives its agents an object this program holds.

    `mount_captures` contains `MountCapture` registrations for exact container mount destinations.
    Each supplies a callback and an explicit `SnapshotGuarantee`; see those types for the capture
    contract. Captured writer coverage does not settle calls or confer authority on resume.

    `id` is the engine's id for the session once entered, which names its container and its
    directory under the session root, and `None` before.
    """

    def __init__(
        self,
        *,
        mounts=(),
        cwd=None,
        grace=None,
        application=None,
        mcp=(),
        mcp_policy=None,
        mcp_identity=None,
        storage=None,
        mount_captures=(),
        resume=None,
        reconciliation=None,
        task=None,
        audience="embedder",
    ):
        if grace is not None:
            if isinstance(grace, bool) or not isinstance(grace, (int, float)):
                raise TypeError(f"grace takes None or a number of seconds, not {grace!r}")
            if not 0 <= grace <= GRACE_MAX:
                raise ValueError(f"grace takes from 0 to {GRACE_MAX} seconds, not {grace!r}")
        if task is not None and not isinstance(task, str):
            raise TypeError(f"task takes a string or None, not {task!r}")
        if audience not in ("embedder", "operator"):
            raise ValueError("audience must be 'embedder' or 'operator'")
        self._audience = audience
        self._task = task
        self._mounts = [dataclasses.asdict(mount) for mount in _mounts(mounts)]
        hosts = [os.path.normpath(mount["host_path"]) for mount in self._mounts]
        for host in hosts:
            if hosts.count(host) > 1:
                raise ValueError(f"{host} is mounted twice")
        self._cwd = None if cwd is None else str(pathlib.Path(cwd).absolute())
        if self._cwd is not None and not any(
            os.path.commonpath([os.path.normpath(self._cwd), host]) == host for host in hosts
        ):
            raise ValueError(f"cwd {self._cwd} is in none of the session's mounts")
        self._grace = grace
        if storage is not None and not all(callable(getattr(storage, method, None)) for method in ("stage", "read")):
            raise TypeError("storage must provide stage(identity, package) and read(identity)")
        self._storage = storage
        self._mount_captures = {}
        self._capturing_mounts = set()
        for adapter in mount_captures:
            if not isinstance(adapter, MountCapture):
                raise TypeError("mount_captures must contain MountCapture entries")
            if adapter.mount in self._mount_captures:
                raise ValueError(f"duplicate capture adapter for {adapter.mount}")
            self._mount_captures[adapter.mount] = adapter
        self._resume = _resume_request(resume, reconciliation, storage)
        if application is not None and not isinstance(application, Application):
            raise TypeError(f"application takes an outrig.Application or None, not {application!r}")
        self._application = None if application is None else dataclasses.asdict(application)
        declarations = (McpCommand, McpSidecar, McpPrimaryView, McpUrl)
        # Read once: an iterator gives its declarations only once.
        mcp = list(mcp)
        for declaration in mcp:
            if not isinstance(declaration, declarations):
                raise TypeError(
                    "mcp takes McpCommand, McpSidecar, McpPrimaryView and McpUrl entries, not "
                    f"{declaration!r}"
                )
        self._mcp = [_mcp_declared(declaration) for declaration in mcp]
        # The MCP services declared here, which no live object may be named as.
        self._mcp_names = frozenset(declaration.name for declaration in mcp)
        if mcp_policy is not None and not isinstance(mcp_policy, McpPolicy):
            raise TypeError(f"mcp_policy takes an outrig.McpPolicy or None, not {mcp_policy!r}")
        self._mcp_policy = None if mcp_policy is None else dataclasses.asdict(mcp_policy)
        self._mcp_identity = _string_map(
            "mcp_identity", {} if mcp_identity is None else mcp_identity
        )
        # How each MCP service's start ended, by name: said at entry.
        self.mcp = types.MappingProxyType({})
        # Each live object injected, by name: what it is, and whether its calls take turns. Under
        # `_lock`, with entry, so an injection from another thread is never lost or doubled.
        self._live = {}
        self._lock = threading.Lock()
        # The configuration's bindings and the session's MCP services, the configuration's among
        # them, which no live object may be named as; said at entry.
        self._configured = frozenset()
        # What serves this session's live objects from entry on, when RPyC is there to.
        self._server = None
        self._handle = next(_handles)
        self._events = _Events()
        self.questions = _Questions(self)
        self._entered = False
        self._reading = False
        # How many requests an agent class instance may hold unsettled, which entry says.
        self._requests_max = float("inf")
        self.id = None
        self.producer = None
        self.shutdown_report = None
        self.resumed = None

    async def __aenter__(self):
        with self._lock:
            if self._entered:
                raise RuntimeError(
                    "an outrig.Session is entered once; make another to enter again"
                )
            self._entered = True
            live = [_described(name, *live) for name, live in self._live.items()]
        try:
            if _connection is None:
                raise RuntimeError(
                    "a session starts in the program `outrig run-new` started, not a fork"
                )
            self._storage_loop = asyncio.get_running_loop()
            _storage_sessions[self._handle] = self
            _connection.events[self._handle] = self._events
            _connection.questions[self._handle] = self.questions
            start = _connection.post(
                "session.start",
                session=self._handle,
                task=self._task,
                audience=self._audience,
                mounts=self._mounts,
                cwd=self._cwd,
                application=self._application,
                live=live,
                mcp=self._mcp,
                mcp_policy=self._mcp_policy,
                mcp_identity=self._mcp_identity,
                storage=self._storage is not None,
                mount_captures=[{"mount": a.mount, "guarantee": a.guarantee._wire()}
                                for a in self._mount_captures.values()],
                resume=self._resume,
            )
        except BaseException:
            # Nothing was sent, so nothing but this ends the session's events.
            if _connection is not None:
                _connection.events.pop(self._handle, None)
            self._events.push({"t": "events.end"})
            raise
        try:
            answer = await asyncio.wrap_future(start)
        except asyncio.CancelledError:
            # Never left running: stopped, while it starts or after, before this propagates.
            stop = _connection.post("session.shutdown", session=self._handle, grace=self._grace)
            await _settled(stop)
            if stop.exception() is None and "report" in stop.result():
                self.shutdown_report = _report(stop.result()["report"], self._events.lost)
            raise
        self._requests_max = answer["session"]["requests_max"]
        with self._lock:
            mcp = answer["session"].get("mcp", ())
            self._configured = frozenset(answer["session"]["bindings"]).union(
                row["service"] for row in mcp
            )
            if answer["session"]["rpyc"] is not None:
                # Before anything can call what was injected before entry: no agent exists yet.
                self._server = _server(self._handle, answer["session"]["rpyc"])
                for name, (obj, serialize) in self._live.items():
                    self._server.hosted[name] = _serve.Hosted(obj, serialize)
            self.id = answer["session"]["id"]
            self.producer = Producer(**answer["session"]["producer"])
            self.resumed = answer["session"].get("resumed")
            self.mcp = types.MappingProxyType({row["service"]: _mcp_outcome(row) for row in mcp})
        self._token = _current.set(self)
        return self

    async def __aexit__(self, kind, error, traceback):
        # Left in another context than the one entered, the block leaves that context its own.
        with contextlib.suppress(ValueError):
            _current.reset(self._token)
        cancelled = None
        try:
            if self.shutdown_report is None:
                stop = _connection.post("session.shutdown", session=self._handle, grace=self._grace)
                cancelled = await _settled(stop)
                self.shutdown_report = _report(stop.result()["report"], self._events.lost)
        finally:
            # A live call still running finishes, and its reply goes nowhere.
            server = _servers.pop(self._handle, None)
            if server is not None:
                server.end("the session has ended")
        # Whatever of its agent class instances nothing ended, nothing will now.
        _closed([root for root in list(_roots.values()) if root.session is self], terminated=True)
        if self.shutdown_report.verdict == "not_proven_stopped":
            raise ShutdownException(self.shutdown_report)
        if cancelled is not None:
            raise cancelled

    async def close_admission(self):
        """Close the session to new work, and return once the engine has closed it: from then on,
        a call an agent makes of a binding is refused, admission closed, and so is an execution.
        What is already running is left to finish, or to the exit to stop. After the exit, it
        returns at once."""
        if self.shutdown_report is None:
            await asyncio.wrap_future(_connection.post("admission.close", session=self._handle))

    async def reset_model_requests(self, agent, limit=None):
        """Set the model-request count of `agent`, an `outrig.Agent` this program constructed in
        the session, to zero, keeping its limit, or replacing it with `limit`, an int of at least
        1. An agent at its limit goes on: what is sent to it from now on opens its rounds again,
        on what it kept. Its model is told once. What warrants a reset is this program's to
        decide; only the session's owner can lift a limit, never an agent's code. Raises
        `outrig.AgentReleased` for an agent released, and `outrig.SessionClosing` once the session
        is closing."""
        await self._model_requests(agent, True, _agents.model_request_count(limit, "limit", True))

    async def raise_model_request_limit(self, agent, limit):
        """Replace the model-request limit of `agent` with `limit`, an int of at least 1, keeping
        its count: otherwise as `reset_model_requests`. A limit at or below the count leaves the
        agent at its limit."""
        await self._model_requests(agent, False, _agents.model_request_count(limit, "limit"))

    async def _model_requests(self, agent, reset, limit):
        await self._root(agent).model_requests(reset, limit)

    def _root(self, agent):
        """What this program keeps of `agent`, an `outrig.Agent` it constructed in this session."""
        root = _agents._runs(agent) if isinstance(agent, _agents.Agent) else None
        if not isinstance(root, _Root) or root.session is not self:
            raise TypeError(f"{agent!r} is no outrig.Agent this program constructed in this session")
        return root

    async def assess(self, *, deadline=2.0, hook=False, consult=False):
        """Read a stamped, non-mutating assessment from the host. `hook=True` also invokes the
        optional `outrig.Agent.assess` method in each agent's kernel. `deadline` is a number of
        seconds between 0 and 60, shared by every part of the assessment.
        A root constructed in the host program has no `self` in its child kernel and returns no
        application context; a root constructed in its kernel can implement the hook.
        Neither this read nor the hook prepares or saves the session. `consult=True` asks
        the primary (or each root when none exists) for model advice, at the cost of a round.
        """
        if not isinstance(deadline, (int, float)) or isinstance(deadline, bool):
            raise TypeError("deadline must be a number of seconds")
        if not isinstance(hook, bool) or not isinstance(consult, bool):
            raise TypeError("hook and consult must be booleans")
        answer = await asyncio.wrap_future(_connection.post(
            "session.assess", session=self._handle,
            deadline=deadline, hook=hook, consult=consult,
        ))
        return answer["assessment"]

    async def save(self, *, deadline=30.0, prepare=True, allow_degraded=False):
        """Stage an immutable cut and continue while it is published. The returned
        SaveResult has a `.publication` future resolving to committed, refused, failed
        or uncertain when its `publishing` is true, and `None` when the cut was never
        handed to the adapter: one that staged and then failed keeps `staged` and its
        checkpoint for recovery. Staging and publication are not resource-stop proof.
        """
        if type(prepare) is not bool or type(allow_degraded) is not bool:
            raise TypeError("prepare and allow_degraded must be booleans")
        if isinstance(deadline, bool) or not isinstance(deadline, (int, float)):
            raise TypeError("deadline must be seconds in 0..60")
        future = _connection.post("session.save", session=self._handle,
            deadline=deadline, prepare=prepare, allow_degraded=allow_degraded)
        try:
            answer = await asyncio.shield(asyncio.wrap_future(future))
        except asyncio.CancelledError:
            _connection.tell("session.save.cancel", session=self._handle, call=future._outrig_id)
            # Wait for the engine's cancellation outcome so the hold does not outlive its owner.
            await _settled(future)
            self.last_save_outcome = future.result().get("outcome") if future.exception() is None else None
            raise
        self.last_save_outcome = answer["outcome"]
        # Post before the caller can close the context: the owner must see this
        # subscription before a subsequent shutdown request on the same connection.
        subscription = (_connection.post("session.publication", session=self._handle,
                        checkpoint=answer["outcome"]["checkpoint"])
                        if answer["outcome"]["publishing"] else None)
        publication = (asyncio.create_task(self._publication(subscription))
                       if subscription is not None else None)
        return SaveResult(answer["outcome"], publication)

    async def sleep(self, *, deadline=30.0, prepare=True, allow_degraded=False):
        """Keep a selected-state cut paused until the adapter acknowledges it, then
        stop and return its checkpoint, publication outcome, and shutdown report.
        Failure leaves the session paused for `continue_sleep()`, another `save()`,
        or a forced stop at context exit. Cancellation undoes no preparation effects.
        """
        if type(prepare) is not bool or type(allow_degraded) is not bool:
            raise TypeError("prepare and allow_degraded must be booleans")
        if isinstance(deadline, bool) or not isinstance(deadline, (int, float)):
            raise TypeError("deadline must be seconds in 0..60")
        future = _connection.post("session.sleep", session=self._handle,
            deadline=deadline, prepare=prepare, allow_degraded=allow_degraded)
        cancelled = None
        try:
            answer = await asyncio.shield(asyncio.wrap_future(future))
        except asyncio.CancelledError as error:
            cancelled = error
            _connection.tell("session.save.cancel", session=self._handle, call=future._outrig_id)
            await _settled(future)
            if future.exception() is not None:
                self.last_sleep_outcome = None
                raise cancelled
            answer = future.result()
        outcome = answer["outcome"]
        self.last_sleep_outcome = outcome
        if outcome["state"] == "committed":
            stop = _connection.post("session.shutdown", session=self._handle, grace=self._grace)
            interrupted = await _settled(stop)
            self.shutdown_report = _report(stop.result()["report"], self._events.lost)
            outcome["report"] = self.shutdown_report
            cancelled = cancelled or interrupted
        if cancelled is not None:
            raise cancelled
        return outcome

    async def continue_sleep(self):
        """Explicitly release a failed sleep's pause, without undoing its effects."""
        answer = await asyncio.wrap_future(_connection.post(
            "session.sleep.continue", session=self._handle))
        return answer["failures"]

    async def _publication(self, subscription):
        answer = await asyncio.wrap_future(subscription)
        return answer["outcome"]

    async def read_package(self, identity):
        """Read back a staged package through the storage adapter. A returned package exposes
        `to_dict()` for JSON persistence. An adapter may return that reconstructed mapping
        from `read(identity)`; it need not keep the original package object alive.
        """
        answer = await asyncio.wrap_future(_connection.post("storage.read", session=self._handle, identity=identity))
        return None if answer["package"] is None else _Package(answer["package"])

    async def export_history(self, agent):
        """The conversation of `agent`, an `outrig.Agent` this program constructed in this session,
        as a dict in OutRig's own format: every turn under its id, the turns it promoted, what each
        of its model calls was sent, what its model requests used, and its count of them. Keep it
        as JSON, and give it as `history=` to an agent constructed in a later session: that agent
        goes on from it. Waits for the agent's launch, and is taken while nothing of it runs:
        raises `RuntimeError`, naming what runs, while a round of its is open or its code is
        running; `outrig.AgentReleased` for an agent released; and `outrig.SessionClosing` once
        the session is closing."""
        return await self._root(agent).export_history()

    def inject(self, name, obj, *, serialize=False):
        """Give every agent of the session `obj`, an object this program holds, as the binding
        `name`: in every kernel, now and made later, `outrig.bindings[name]` is a proxy of it,
        and so is the global `name` wherever that name is free -- one agent code bound, or a
        builtin's, is left as it is. Agents use it as its library documents; each operation on it
        runs here, on a thread serving that agent's connection, never on this program's event
        loop, and is evented as a factory binding's is. A method that needs the loop uses
        `asyncio.run_coroutine_threadsafe` itself: an `async def` method is not awaited for it.
        With `serialize`, its calls run one at a time, as a library that is not thread-safe
        needs.

        Before entry, it is installed as the session starts; after, this returns once every agent
        can reach it. Agents are told its type's qualified name and the first line of its class's
        docstring; nothing of `obj` itself is run to describe it. The object stays this
        program's, and so does a call on it: one still running when the session ends is left to
        finish here, its reply going nowhere, and the exit raises `ShutdownException`, the report
        reading not proven stopped.

        Raises `TypeError` for a `name` that is not a str or a `serialize` that is not a bool;
        `ValueError` for a name a binding cannot have -- not an identifier, a keyword, `runtime`,
        `asyncio`, `outrig` or a dunder -- or one the session already binds, an MCP service's
        among them; and `RuntimeError` while the session starts, and once it takes no more: its
        admission closed, or it ended. A name injected before entry that the configuration
        declares a binding or an MCP server of fails the entry."""
        if not isinstance(name, str):
            raise TypeError(f"a binding is named by a str, not {type(name).__qualname__}")
        if not isinstance(serialize, bool):
            raise TypeError(f"serialize takes a bool, not {type(serialize).__qualname__}")
        if (not _BINDING_NAME.fullmatch(name) or keyword.iskeyword(name)
                or name in ("runtime", "asyncio", "outrig")
                or len(name) > 4 and name.startswith("__") and name.endswith("__")):
            raise ValueError(f"{name!r} cannot name a binding: it is a global in every kernel")
        with self._lock:
            if name in self._live or name in self._configured or name in self._mcp_names:
                raise ValueError(f"the session already binds {name!r}")
            if self.shutdown_report is not None or self._entered and self.id is None:
                raise RuntimeError("the session takes no live object: it has ended, or is starting")
            if self._entered and self._server is None:
                raise RuntimeError("the session takes no live object: this build carries no RPyC")
            self._live[name] = (obj, serialize)
            if not self._entered:
                return
            server = self._server
            server.hosted[name] = _serve.Hosted(obj, serialize)
        try:
            _connection.request("inject", session=self._handle,
                                **_described(name, obj, serialize))
        except BaseException:
            with self._lock:
                del self._live[name], server.hosted[name]
            raise

    def events(self):
        """The session's events, as an async iterator, in the order the session published them.
        Once per session: a second call raises `RuntimeError`. Uses the `audience` given to
        `Session`: embedder by default, with withheld fields named in `data["redacted"]`;
        operator keeps host evidence. Neither projection scrubs content within a field.

        Each item is an `Event`, or a `Missed` where records were lost. The stream is lossy and
        never slows the session. The engine drops records this program does not take in time,
        and this program holds at most 4096 for a reader that falls behind, dropping the oldest
        as more arrive; either way, the records lost are counted, in one `Missed(count)` placed
        where they would have come, so the next record's `id` is the last one's plus `count` plus
        one. The engine subscribes as the session is built, so records arrive from entry on, the
        first a `session.producer`, then `session.state` of `starting`, whether or not anything
        reads them.

        Iteration ends once the session has stopped, or its entry failed, and every record held
        has been read; after the exit, it yields what is held and ends. `shutdown_report` never
        depends on it, and its `events.missed[0]` counts what this stream lost.
        """
        if self._reading:
            raise RuntimeError("a session's events are read through one iterator, already made")
        self._reading = True
        return self._events


# ------------------------------------------------------------------------------------ live objects
#
# A live object is served from here, by the serving module the bindings process is built from,
# over the engine's connection: a `Server` per session, which the engine's lines about it reach
# through one thread, and whose connections each have a thread of their own.

# An ASCII identifier, as the configuration's rule for a binding's name asks; `inject` refuses
# the keywords, the kernel's own names and the dunders beside it.
_BINDING_NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
# Each session's server of its live objects, by its handle, from its entry until its exit.
_servers = {}
# The engine's lines about live objects, for `_serve_lines`.
_served = queue.SimpleQueue()
# RPyC's connection class, every request intercepted, once a session has served.
_Binding = None
# Held while `_Binding` is made, so two sessions entered at once on two threads make it once.
_binding_lock = threading.Lock()
# The name RPyC's copy is imported under: `rpyc` is the program's own.
_RPYC = "_outrig_rpyc"


def _described(name, obj, serialize):
    """What the engine is told of `obj`, injected as `name`: the qualified name of its type and
    the first line of that class's own docstring, read from the class's slots, so nothing of
    `obj`'s own runs."""
    kind, doc = _serve.type_brief(obj)
    return {"name": name, "type": kind, "doc": doc, "serialize": serialize}


def _server(handle, rpyc_dir):
    """The server of session `handle`'s live objects, built over RPyC's copy in `rpyc_dir`."""
    global _Binding
    with _binding_lock:
        if _Binding is None:
            _Binding = _serve.connection_class(_rpyc(rpyc_dir))
            threading.Thread(target=_serve_lines, name="outrig-serve", daemon=True).start()
    server = _servers[handle] = _serve.Server(_Binding, _connection.write, _diag, session=handle)
    return server


def _rpyc(directory):
    """RPyC's copy in `directory`, the one the interception was written against, imported as
    `_RPYC` whatever the program imports as `rpyc`. No module leaves `sys.modules`, one another
    thread is importing included, and `sys.path` stays as it was; `sys.meta_path` gains a finder
    of `_RPYC`'s modules alone.

    The copy's modules import each other as `rpyc.*`, as they load and later in their functions.
    Each runs with a builtins namespace of its own, whose `__import__` imports those names as
    `_RPYC`'s and any other as usual."""
    names = dict(vars(builtins))

    def import_(name, globals=None, locals=None, fromlist=(), level=0):
        if not level and name.split(".")[0] == "rpyc":
            name = _RPYC + name[len("rpyc") :]
        return builtins.__import__(name, globals, locals, fromlist, level)

    names["__import__"] = import_

    class Loader(importlib.machinery.SourceFileLoader):
        def exec_module(self, module):
            module.__builtins__ = names
            super().exec_module(module)

    class Finder:
        """Finds `_RPYC` and the modules below it in `directory`. First on `sys.meta_path`, since
        the path's finder would also find a submodule, through its package's `__path__`, and run
        it with the interpreter's own builtins."""

        @staticmethod
        def find_spec(name, path=None, target=None):
            parts = name.split(".")
            if parts[0] != _RPYC:
                return None
            base = os.path.join(directory, "rpyc", *parts[1:])
            for location in (os.path.join(base, "__init__.py"), base + ".py"):
                if os.path.isfile(location):
                    return importlib.util.spec_from_file_location(
                        name, location, loader=Loader(name, location)
                    )
            return None

    sys.meta_path.insert(0, Finder)
    return importlib.import_module(_RPYC)


def _serve_lines():
    """Hand each of the engine's lines about live objects to its session's server, in order."""
    while True:
        message = _served.get()
        server = _servers.get(message.get("session"))
        if server is None:
            continue
        try:
            _serve.handle(server, message)
        except Exception as e:
            _diag(f"ignored a line about live objects ({e!r})")


def current_session():
    """The `Session` whose `async with` block the caller runs in, the innermost where blocks
    nest: in this task, and in a task or a `to_thread` call started inside the block, which copy
    the context; not in a `threading.Thread`, which starts with an empty one. A task that outlives
    the block still sees the session. Outside every session's block, raises `RuntimeError`."""
    session = _current.get()
    if session is None:
        raise RuntimeError(
            "no outrig.Session is entered here: enter one with `async with outrig.Session()`, "
            "or pass the session where it is needed"
        )
    return session


# ----------------------------------------------------------------------------------- agent classes
#
# An `outrig.Agent` subclass constructed here is a root child of a session: its parent is this
# program, which the engine names `owner`. The program speaks for the instance as a kernel's code
# speaks for its own -- a spawn, a release, what became of the instance -- and its requests reach
# the child's kernel through the engine, each numbered here: its body in JSON, decoded there into
# the classes the child made again from their descriptions, and each reply back in JSON, decoded
# here into the program's own, which the program's verdict accepts or sends back with what is
# wrong. What becomes of each comes unasked, on the connection's thread, and is handled on the
# loop the instance was constructed on, since handling it may run the program's code.

_numbers = itertools.count(1)  # each instance's and each request's, for the program's life
# How long `cancel()` waits for the child's kernel to say how a request it sent ended, in seconds.
CANCEL_WAIT = 10
_roots = {}  # each instance not yet released, by its number
_asks = {}  # each request not yet ended, by its number
# What a launch, `ready()` or a request ends with, by the engine's name for how it ended.
_ERRORS = {
    "model": ValueError,
    "limit": _agents.AgentLimitReached,
    "released": _agents.AgentReleased,
    "closed": _agents.SessionClosing,
    "suspended": _agents.SessionSuspended,
    "terminated": _agents.SessionClosing,
    "budget": _agents.BudgetExhausted,
    "failed": _agents.AgentRequestFailed,
    "cancelled": _agents.RequestCancelled,
    "busy": RuntimeError,
}
# A request's status when it ends with a launch's error, by the error's class.
_REASONS = {
    _agents.AgentLimitReached: "limit",
    _agents.SessionClosing: "closed",
    _agents.SessionSuspended: "suspended",
    _agents.AgentReleased: "released",
}


class _Root:
    """What the program keeps of an agent class instance it constructed, whose child is a root
    child of a session: its launch, the requests made before its child exists, and those open.
    Nothing here holds the instance, so that collecting it releases the child."""

    def __init__(self, agent, inputs, model, session, facilities, model_requests, history):
        cls = type(agent)
        if facilities is not None:
            raise NotImplementedError(
                f"{cls.__qualname__}(facilities=...) is taken in an agent's kernel; a program on "
                "the host cannot give an agent facilities yet, so leave it out"
            )
        if session is None:
            session = current_session()
        elif type(session) is not Session:
            raise TypeError(f"session= takes an outrig.Session, not {type(session).__qualname__}")
        try:
            self.loop = asyncio.get_running_loop()
        except RuntimeError:
            raise RuntimeError(
                f"{cls.__qualname__}() is constructed on the running event loop its requests' "
                "handles belong to, and none runs here"
            ) from None
        self.methods = {
            name: send.__outrig_channel__ for name, send in cls._outrig_channels.items()
        }
        manifest, found, classes = [], set(), {}
        for name, value in inputs.items():
            if not _agents.variable_name(name):
                raise ValueError(f"{cls.__qualname__}(): input {name!r} cannot name a variable in "
                                 "the child")
            encoded, shape, used = _agents.walk(value, name)
            manifest.append({"name": name, "type": shape, "preview": _agents.preview(encoded)})
            found |= used
        bound = list(dict.fromkeys(c for method in self.methods.values() for c in method.classes))
        _agents.one_name_each(bound, inputs)
        _agents.one_name_each(bound + sorted(found, key=schema._type_qualname))
        for c in found:
            _agents.described(c, classes)
        channels = {
            name: {"request": _agents.described(m.request_type, classes),
                   "reply": _agents.described(m.reply_type, classes), "doc": m.doc}
            for name, m in self.methods.items()
        }
        self.id, self.session, self.child = next(_numbers), session, None
        self.name = f"{cls.__name__[:48]}-{self.id}"
        line = {
            "session": session._handle, "name": self.name, "prompt": inspect.cleandoc(cls.__doc__),
            "model": model, "kind": "request", "manifest": manifest,
            "model_requests": model_requests, "history": history,
            "channels": [
                {"name": name, "doc": m.doc, "request_type": schema._describe(m.request_type),
                 "reply_type": schema._describe(m.reply_type), "request": m.request.text(),
                 "reply": m.reply.text()}
                for name, m in self.methods.items()
            ],
            # Asked last of the checks, and before anything is registered: what the hook raises is
            # the constructor call's, and launches nothing.
            "contributions": _agents.contributions(agent),
            "instance": {"id": self.id, "module": cls.__module__, "qualname": cls.__qualname__,
                         "digest": cls._outrig_digest},
            # As text, so the engine, which parses a line into JSON values that sort an object's
            # keys and hold an integer past 64 bits as a float, changes none of it.
            "root": json.dumps({
                "name": self.name, "classes": classes, "channels": channels,
                "inputs": {name: _agents.tagged(value) for name, value in inputs.items()},
            }, allow_nan=False),
        }
        self.instance = None  # the session's id for the instance, which its launch answers
        self.life = "idle"  # what the engine last said the child is doing
        self.held = []  # the requests made before the child exists; `None` once the launch answers
        self.open = {}  # each request not yet ended, by its number
        self.requests_max = session._requests_max
        self.error = None  # what each call raises, once one must
        self.closed = False  # the session's close released the child
        self.oriented = self.loop.create_future()  # `ready()`'s: `None`, or the error, as a value
        self.releasing = None
        self.finalizer = weakref.finalize(agent, _collected, self)
        _roots[self.id] = self
        self.launching = self.loop.create_task(self.launch(line))

    def __str__(self):
        return f"child {self.name!r}" + ("" if self.child is None else f" ({self.child})")

    async def launch(self, line):
        """Have the engine launch the child, then send it what was asked of it meanwhile, in order;
        or end that as the launch did."""
        error = None
        try:
            answer = await asyncio.wrap_future(_connection.post("agent.spawn", **line))
        except RuntimeError as e:  # refused: the session is not running, or the connection broke
            error = _agents.SessionClosing(str(e))
        except Exception as e:  # not sent: longer than the engine reads, say
            error = e
        else:
            refused = answer.get("error")
            if refused is not None:
                error = _ERRORS.get(refused["kind"], RuntimeError)(refused["message"])
            else:
                self.child, self.requests_max = answer["child"], answer["requests_max"]
                self.instance = answer["instance"]
        self.error = self.error or error
        held, self.held = self.held, None
        for request in held:
            if self.error is None:
                self.send(request)
            else:
                request.end(_REASONS.get(type(self.error), "failed"), copy.copy(self.error))
        if self.error is not None:
            self.settle(self.error)
        if self.child is None:
            # Nothing to release, so nothing to say of a collection.
            self.finalizer.detach()
            _roots.pop(self.id, None)

    def settle(self, error):
        """Settle `ready()`, once: ready, or raising `error`."""
        if not self.oriented.done():
            self.oriented.set_result(error)

    async def ready(self):
        # Kept as a value and raised as a copy, as a kernel's instance does: one raised would hold
        # the frames that awaited it, the instance's among them, for as long as this lives.
        error = await asyncio.shield(self.oriented)
        if error is not None:
            raise copy.copy(error)

    def request(self, agent, name, message):
        """Send `message` on channel `name` as `agent`'s request, which holds `agent` until it ends
        -- held itself until the child exists -- and return its handle."""
        if self.error is None and self.session.shutdown_report is not None:
            self.error = _agents.SessionClosing(f"the session of {self} has ended")
        if self.error is not None:
            raise copy.copy(self.error)
        if len(self.open) >= self.requests_max:
            raise _agents.AgentLimitReached(
                f"{self} already holds {self.requests_max} unsettled requests, its requests-max, "
                "so nothing was sent; cancel one, or wait for an answer"
            )
        request = _Request(self, agent, name, self.methods[name].request.encode(message))
        if self.held is None:
            self.send(request)
        else:
            self.held.append(request)
        return _agents.Handle(request)

    def send(self, request):
        """Send `request` to the child's kernel, unless it was cancelled first; or end it with why
        it could not go."""
        with request.sending:
            with request.lock:
                if request.state in _agents._ENDED:
                    return
                request.sent = True
            try:
                # As text, so the engine, which sorts a JSON object's keys, keeps a dict's order.
                _connection.tell("ask", session=self.session._handle, agent=self.child,
                                 ask=request.ask, channel=request.channel,
                                 body=json.dumps(request.body, allow_nan=False))
            except (RuntimeError, ValueError) as e:
                request.end("failed", e)

    def tell(self, kind, **fields):
        """Tell the engine `kind` about the child, if it can still hear it."""
        with contextlib.suppress(RuntimeError, ValueError):
            _connection.tell(kind, session=self.session._handle, **fields)

    def dropped(self, request):
        """The handle of `request` was collected while it was open: said now, or once it is
        sent."""
        request.dropped = True
        if request.id is not None:
            self.said_dropped(request)

    def said_dropped(self, request):
        if request.state not in _agents._ENDED:
            self.tell("agent.instance.handle.collected", instance=self.instance, child=self.child,
                      request=request.id)

    def pushed(self, message):
        """What the engine says of the instance: the child's orienting round has ended, or cannot
        be had; or the child is doing something else."""
        if message["t"] == "oriented":
            error = message["error"]
            if error is None:
                self.settle(None)
                return
            text = error["message"]
            if error["kind"] == "limit":
                text = f"{self}: {text}"
            self.settle(_ERRORS.get(error["kind"], RuntimeError)(text))
        else:
            self.life = message["state"]

    def close(self):
        """The session closed, which released the child: `ready()`, and each call from now on,
        raise the closing error."""
        self.closed = True
        self.error = self.error or _agents.SessionClosing(f"the session closed with {self} open")
        self.settle(self.error)

    def collected(self):
        if self.releasing is None:
            self.releasing = self.loop.create_task(self._release("collected"))

    async def release(self, how):
        if self.releasing is None:
            self.releasing = self.loop.create_task(self._release(how))
        await asyncio.shield(self.releasing)

    async def model_requests(self, reset, limit):
        """Reset the child's model-request count, or raise its limit, as the program that owns its
        session, once its launch has answered: `Session.reset_model_requests`'s."""
        await asyncio.wait([self.launching])
        if self.child is None or self.closed:
            raise copy.copy(self.error or _agents.AgentReleased(f"{self} was released"))
        try:
            answer = await asyncio.wrap_future(_connection.post(
                "agent.model_requests", session=self.session._handle, child=self.child,
                reset=reset, limit=limit))
        except RuntimeError as e:  # the session is not running, or the connection broke
            raise _agents.SessionClosing(str(e)) from None
        error = answer.get("error")
        if error is not None:
            raise _ERRORS.get(error.get("kind"), ValueError)(error.get("message"))

    async def export_history(self):
        """The child's conversation, as the program that owns its session, once its launch has
        answered: `Session.export_history`'s."""
        await asyncio.wait([self.launching])
        if self.child is None or self.closed:
            raise copy.copy(self.error or _agents.AgentReleased(f"{self} was released"))
        try:
            answer = await asyncio.wrap_future(_connection.post(
                "history.export", session=self.session._handle, agent=self.child))
        except RuntimeError as e:  # the session is not running, or the connection broke
            raise _agents.SessionClosing(str(e)) from None
        error = answer.get("error")
        if error is not None:
            raise _ERRORS.get(error.get("kind"), ValueError)(error.get("message"))
        return answer["history"]

    async def _release(self, how):
        """Release the child `how` -- `explicit`, `async_with` or `collected` -- once its launch has
        answered, and say so: unless it never came to exist, or the session's close released it."""
        if how != "collected":
            self.finalizer.detach()
        self.error = self.error or _agents.AgentReleased(f"{self} was released")
        self.settle(self.error)
        await asyncio.wait([self.launching])
        if self.child is not None and not self.closed:
            # The engine records the release, and a collection, as it makes it.
            with contextlib.suppress(RuntimeError):
                await asyncio.wrap_future(_connection.post(
                    "agent.release", session=self.session._handle, children=[self.child],
                    how=how))
        _roots.pop(self.id, None)


def _sendable(text):
    """`text`, cut, as a line can carry it: a lone surrogate, which UTF-8 cannot hold, escaped."""
    return _agents.cut(text.encode("utf-8", "backslashreplace").decode("utf-8"))


def _collected(root):
    """An agent class instance was collected, on whatever thread dropped it: released from its
    loop."""
    with contextlib.suppress(RuntimeError):
        root.loop.call_soon_threadsafe(root.collected)


def _closed(roots, terminated):
    """The session of each of `roots` closed, which released its child. `terminated`, the
    interpreter died first, so nothing else ends the requests still open: they end here, on
    whatever thread heard so -- a `cancel()` the loop is in may be waiting for them -- and the rest
    on each instance's loop."""
    for root in roots:
        if terminated:
            for request in list(root.open.values()):
                request.end("terminated", _agents.SessionClosing(
                    f"the session's interpreter ended before {request} was answered"))
        with contextlib.suppress(RuntimeError):
            root.loop.call_soon_threadsafe(root.close)


class _Request:
    """One request the program made of an agent class instance's child: what its handle reads,
    and what the engine says of it. `ask` names it to the engine; `id` is the session's for it,
    once the child's kernel has it. That kernel decides how it ends, under the lock that orders
    this program's verdicts, a cancel, the release and the close; only one never sent ends here."""

    def __init__(self, root, agent, channel, body):
        self.root, self.instance, self.channel, self.body = root, agent, channel, body
        self.ask, self.id, self.loop = next(_numbers), None, root.loop
        self.lock = threading.Lock()
        self.state, self.final = "waiting", None
        self.value = self.error = self.progress = None
        self.decoded = {}  # each reply this program found nothing wrong with, by its number
        # Whether it was sent, its handle was collected, a cancel of it was sent, and that cancel
        # ended it; and the lock that keeps a cancel's line from going before the request's.
        self.sent = self.dropped = self.withdrawn = self.cancelled = False
        self.sending = threading.Lock()
        self.has_ended = threading.Event()
        self.future = root.loop.create_future()
        root.open[self.ask] = _asks[self.ask] = self

    def __str__(self):
        return f"request {self.id} on {self.root}'s channel {self.channel!r}"

    def status(self):
        with self.lock:
            return self.final or _agents.Status(self.state, None, self.root.life)

    def pushed(self, message):
        """What the engine says of the request, on the instance's loop: the child's kernel has it,
        the child took it, or the child replied."""
        kind = message["t"]
        if kind == "agent.request":
            self.id = message["request"]
            if self.dropped:
                self.root.said_dropped(self)
        elif kind == "agent.received":
            with self.lock:
                if self.state == "waiting":
                    self.state = "received"
        else:
            self.judge(json.loads(message["value"]), message["reply"])

    def told_ended(self, message):
        """How the child's kernel ended the request, on the connection's thread: nothing of the
        program's runs in this."""
        outcome = message["outcome"]
        text = message.get("error") or f"{self} ended {outcome}"
        # This program's cancel, and not the host's, which says why.
        self.cancelled = outcome == "cancelled" and message.get("message") is None
        if outcome == "accepted":
            with self.lock:
                value = self.decoded.get(message["reply"])
            self.end(None, value=value)
        elif outcome == "rejected":
            last = message["last"]
            problems = tuple(schema.Problem(*problem) for problem in last["problems"])
            value = json.loads(last["value"])
            self.end("rejected", _agents.CompletionRejected(text, value, problems))
        else:
            self.end(outcome, _ERRORS.get(outcome, RuntimeError)(text))

    def judge(self, value, reply):
        """Decode `value`, the child's reply numbered `reply`, into the type this program declared,
        and give the child's kernel the verdict: what is wrong with it, or nothing, which accepts
        it. Here, on the instance's loop, since decoding runs the program's dataclasses."""
        try:
            decoded, problems = self.root.methods[self.channel].reply.decode(value), ()
        except Exception as e:
            decoded, problems = None, getattr(e, "problems", None)
            problems = problems or (schema.Problem("$", f"{type(e).__name__}: {e}"),)
        with self.lock:
            if self.state in _agents._ENDED:
                return  # the child's kernel ended it, which its reply hears
            if not problems:
                self.decoded[reply] = decoded
        self.root.tell("verdict", agent=self.root.child, ask=self.ask, reply=reply,
                       problems=[[_sendable(p.path), _sendable(p.message)] for p in problems])

    def cancel(self):
        """Cancel the request; whether this ended it, as a kernel's handle says. One not yet sent
        ends here. One sent ends in the child's kernel, which may have ended it otherwise first:
        this waits for its word, `CANCEL_WAIT` seconds at most, and says no without it."""
        with self.sending:
            if self.end("cancelled", _agents.RequestCancelled(f"{self} was cancelled"),
                        unsent=True):
                return True
            with self.lock:
                if self.state in _agents._ENDED:
                    return False
                first, self.withdrawn = not self.withdrawn, True
            if first:
                self.root.tell("withdraw", agent=self.root.child, ask=self.ask)
        self.has_ended.wait(CANCEL_WAIT)
        # Only its first cancel asked to.
        return first and self.cancelled

    def end(self, reason, error=None, value=None, unsent=False):
        """End the request: accepted with `value` when `reason` is `None`, failed with `error`
        otherwise; with `unsent`, only if it was never sent. Whether this ended it: one that had
        ended stays as it ended. Any thread."""
        with self.lock:
            if self.state in _agents._ENDED or unsent and self.sent:
                return False
            self.state = "accepted" if reason is None else "failed"
            self.value, self.error = value, error
            self.final = _agents.Status(self.state, reason, self.root.life)
        self.root.open.pop(self.ask, None)
        _asks.pop(self.ask, None)
        self.has_ended.set()
        with contextlib.suppress(RuntimeError):
            self.loop.call_soon_threadsafe(self._settle)
        return True

    def _settle(self):
        # On the loop: letting go of the instance may collect it, which runs the program's code.
        self.instance = None
        if self.error is None:
            self.future.set_result(self.value)
        else:
            self.future.set_exception(self.error)
            self.future.exception()


def _pushed(message):
    """What the engine says of an agent class instance or of one of its requests, on the
    connection's thread. A request's end is taken here, where a `cancel()` the loop is in waits for
    it; the rest is handed to the loop the instance was constructed on, since handling it may run
    the program's code."""
    if message["t"] in ("storage.call", "mount_capture.call"):
        session = _storage_sessions.get(message["session"])
        if session is not None:
            callback = _storage_call if message["t"] == "storage.call" else _mount_capture_call
            asyncio.run_coroutine_threadsafe(callback(session, message), session._storage_loop)
        return
    if "ask" in message:
        request = _asks.get(message["ask"])
        if request is not None and message["t"] == "agent.ended":
            request.told_ended(message)
        elif request is not None:
            with contextlib.suppress(RuntimeError):
                request.loop.call_soon_threadsafe(request.pushed, message)
    elif "instance" in message:
        root = _roots.get(message["instance"])
        if root is not None:
            with contextlib.suppress(RuntimeError):
                root.loop.call_soon_threadsafe(root.pushed, message)
    else:  # the session closed
        handle = message["session"]
        _closed([root for root in list(_roots.values()) if root.session._handle == handle],
                message["terminated"])


class OpenQuestion:
    """One question asked of a Session owner. Invalid answers leave it open.

    `id`, `asker`, `chain`, and `body` identify the question; `closed` marks withdrawal or
    settlement. `answer(Answer(...))`, `decline(reason)`, or `cancel()` settles it.
    A late answer raises RuntimeError. There is no automatic timeout. Cancellation after
    sending a settlement waits for its receipt, updates closed on success, then propagates.
    """
    def __init__(self, session, message):
        from ._questions import Question
        self._session = session
        self.id = message["request"]
        self.asker = message["asker"]
        self.chain = list(message.get("chain", []))
        self.body = schema.declare(Question).decode(message["body"])
        self.closed = False

    async def _settle(self, outcome, **fields):
        receipt = _connection.post(
            "question.settle", session=self._session._handle, request=self.id,
            outcome=outcome, **fields)
        cancelled = await _settled(receipt)
        if receipt.exception() is None:
            self.closed = True
            with self._session.questions.lock:
                self._session.questions.open.pop(self.id, None)
                self._session.questions.pending.pop(self.id, None)
        if cancelled is not None:
            raise cancelled
        receipt.result()

    async def answer(self, answer):
        """Answer explicitly. Invalid answers raise and leave the question open."""
        from ._questions import Answer
        if type(answer) is not Answer:
            raise TypeError("answer takes an outrig.Answer")
        await self._settle("answer", answer=dataclasses.asdict(answer))

    async def decline(self, reason="not relevant"):
        """Decline with a reason; the preset is 'not relevant'."""
        if type(reason) is not str:
            raise TypeError("decline reason must be str")
        await self._settle("decline", reason=reason)

    async def cancel(self):
        """End the question cancelled by the owner."""
        await self._settle("cancel")


class _Questions:
    """Reliable question endpoint, independent of the lossy event subscription."""
    def __init__(self, session):
        self.session = session
        self.lock = threading.Lock()
        self.pending = collections.OrderedDict()
        self.open = {}
        self.ended = False
        self.waiter = None

    def push(self, message):
        with self.lock:
            if message["t"] == "events.end":
                self.ended = True
                for q in self.open.values(): q.closed = True
                self.open.clear()
                self.pending.clear()
            elif message["t"] == "question.asked":
                q = OpenQuestion(self.session, message)
                self.open[q.id] = q
                self.pending[q.id] = q
            else:
                q = self.open.pop(message["request"], None)
                self.pending.pop(message["request"], None)
                if q is not None: q.closed = True
            waiter, self.waiter = self.waiter, None
        if waiter is not None:
            with contextlib.suppress(RuntimeError):
                waiter.get_loop().call_soon_threadsafe(_wake, waiter)

    def __aiter__(self):
        return self

    async def receive(self):
        return await self.__anext__()

    async def __anext__(self):
        while True:
            with self.lock:
                while self.pending:
                    _, q = self.pending.popitem(last=False)
                    if not q.closed: return q
                if self.ended: raise StopAsyncIteration
                if self.waiter is not None and not self.waiter.done():
                    raise RuntimeError("only one question receiver may wait at once")
                self.waiter = waiter = asyncio.get_running_loop().create_future()
            await waiter


def _freeze_package(value):
    if isinstance(value, Mapping):
        return types.MappingProxyType({key: _freeze_package(item) for key, item in value.items()})
    if isinstance(value, (list, tuple)):
        return tuple(_freeze_package(item) for item in value)
    return value


class _Package:
    """An immutable package received from the engine; copied values, never a live remote object."""
    __slots__ = ("_value",)

    def __init__(self, value):
        if not isinstance(value, Mapping) or set(value) != {"manifest", "histories", "files"}:
            raise TypeError("a package mapping must contain manifest, histories, and files")
        if any(not isinstance(value[key], Mapping) for key in ("manifest", "histories", "files")):
            raise TypeError("package manifest, histories, and files must be mappings")
        object.__setattr__(self, "_value", _freeze_package({**value,
            "files": {path: (base64.b64decode(data, validate=True) if isinstance(data, str) else bytes(data))
                      for path, data in value["files"].items()}}))

    def __setattr__(self, name, value):
        raise TypeError("a staged package is immutable")

    @property
    def manifest(self):
        return self._value["manifest"]

    @property
    def histories(self):
        return self._value["histories"]

    @property
    def files(self):
        return self._value["files"]

    def to_dict(self):
        """Return an independent JSON-compatible mapping for persistence. An adapter's read
        method may return such a mapping; the engine validates and decodes it on read-back.
        """
        return self._wire()

    def _wire(self):
        def thaw(value):
            if isinstance(value, types.MappingProxyType):
                return {key: thaw(item) for key, item in value.items()}
            if type(value) is bytes:
                return base64.b64encode(value).decode("ascii")
            if type(value) is tuple:
                return [thaw(item) for item in value]
            return value
        return thaw(self._value)


async def _mount_capture_call(session, message):
    mount = message["request"]["mount"]
    entered = False
    try:
        if mount in session._capturing_mounts:
            raise RuntimeError(f"previous capture for {mount} is still running")
        session._capturing_mounts.add(mount)
        entered = True
        wire = message["request"]
        request = MountCaptureRequest(mount, wire["host"], tuple(wire["paths"]),
                                      wire["max_bytes"], time.monotonic() + wire["timeout"])
        callback = session._mount_captures[mount].capture
        value = await asyncio.to_thread(callback, request)
        if inspect.isawaitable(value):
            value = await value
        # Encoding and sending a large snapshot must not monopolize the owner's loop.
        await asyncio.to_thread(_send_mount_snapshot, session, message, value, request.max_bytes)
    except asyncio.CancelledError:
        _storage_error_reply(session, message, "the capture callback cancelled itself")
    except Exception as error:
        _storage_error_reply(session, message, error)
    finally:
        if entered:
            session._capturing_mounts.discard(mount)


def _send_mount_snapshot(session, message, snapshot, max_bytes):
    value = _snapshot_wire(snapshot, max_bytes)
    _connection.tell("mount_capture.reply", session=session._handle, call=message["call"], value=value)


def _snapshot_wire(snapshot, max_bytes, limit=LINE_MAX):
    if not isinstance(snapshot, Mapping):
        raise TypeError("capture must return a mapping of paths to bytes or None")
    if len(snapshot) > 10_000:
        raise ValueError("adapter snapshot exceeds capture entry bound")
    # Count the exact compact reply encoding with worst-case routing ids before allocating
    # base64 strings. The connection also checks the actual line before sending any bytes.
    envelope = {"t": "mount_capture.reply", "session": 2**64-1, "call": 2**64-1, "value": {}}
    size = len(json.dumps(envelope, ensure_ascii=False, separators=(",", ":")).encode())
    if size > limit:
        raise ValueError("adapter snapshot exceeds the owner reply transport limit")
    result = {}
    remaining = max_bytes
    for path, value in snapshot.items():
        path = os.fspath(path)
        if not isinstance(path, str):
            raise TypeError("snapshot paths must be strings")
        if path in result:
            raise ValueError(f"duplicate snapshot path {path}")
        if value is not None:
            if not isinstance(value, bytes):
                raise TypeError("snapshot entries must be bytes or None")
            remaining -= len(value)
            if remaining < 0:
                raise ValueError("adapter snapshot exceeds capture byte budget")
            value_size = 2 + 4 * ((len(value) + 2) // 3)
        else:
            value_size = 4  # null denotes a directory; an empty string is an empty file.
        size += len(json.dumps(path, ensure_ascii=False).encode()) + 1 + value_size + bool(result)
        if size > limit:
            raise ValueError("adapter snapshot exceeds the owner reply transport limit")
        result[path] = None if value is None else base64.b64encode(value).decode("ascii")
    return result



def _storage_error_reply(session, message, error):
    kind = "mount_capture.reply" if message["t"] == "mount_capture.call" else "storage.reply"
    fallback = "the owner callback failed (its error could not be encoded)"
    try:
        text = str(error).encode("utf-8", "backslashreplace").decode("utf-8")
        text = text[:65536]
        _connection.tell(kind, session=session._handle, call=message["call"], error=text)
    except Exception:
        _connection.tell(kind, session=session._handle, call=message["call"], error=fallback)


async def _storage_call(session, message):
    try:
        if session._storage is None:
            raise RuntimeError("no storage adapter was supplied")
        method = message["method"]
        identity = message["identity"]
        if method in ("stage", "publish"):
            package = _Package(message["package"])
            _validate_storage_package(package)
            args = (identity, package) if method == "stage" else (message["checkpoint"], package)
        elif method == "acknowledged":
            args = (message["checkpoint"],)
        else:
            args = (identity,)
        # A synchronous owner adapter must not block the program's event loop or protocol reader.
        value = await asyncio.to_thread(getattr(session._storage, method), *args)
        if inspect.isawaitable(value):
            value = await value
        if method == "read" and value is not None:
            if isinstance(value, Mapping):
                value = _Package(value)
            if not isinstance(value, _Package):
                raise TypeError("read must return a staged package, its persisted mapping, or None")
            _validate_storage_package(value)
            value = value._wire()
        elif method == "publish":
            if type(value) is not bool and not (isinstance(value, Mapping)
                    and value.get("status") == "failed" and type(value.get("cause")) is str):
                raise TypeError("publish must return a bool or {'status': 'failed', 'cause': str}")
        elif method == "acknowledged":
            if type(value) is not bool:
                raise TypeError("acknowledged must return a bool")
        else:
            value = None
        _connection.tell("storage.reply", session=session._handle, call=message["call"], value=value)
    except asyncio.CancelledError:
        _storage_error_reply(session, message, "the storage callback cancelled itself")
    except Exception as error:
        _storage_error_reply(session, message, error)


def _validate_storage_package(package, limit=LINE_MAX):
    """Reject before owner staging if the same values cannot return in a read reply.
    Use worst-case routing ids and exactly the encoding `storage.reply` sends.
    """
    reply = {"t": "storage.reply", "session": 2**64-1, "call": 2**64-1, "value": package._wire()}
    encoded = json.dumps(reply, ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode()
    if len(encoded) > limit:
        raise ValueError("package exceeds the owner storage read-back transport limit")
