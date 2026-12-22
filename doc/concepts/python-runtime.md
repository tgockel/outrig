# Python Runtime

> Preview. This page describes the agents of `outrig run-new` and of the sessions a
> [host program](../usage/host-programs.md) owns, which act by writing Python. `outrig run` and
> `outrig run-legacy` start the other system, an agent that calls the tools of MCP servers (see
> [MCP Servers](mcp-servers.md)). A later release makes `outrig run` this one.

In a `run-new` session the model has one tool, `submit_python`. It sends Python source to an
interpreter inside the session's container and reads back what the code printed and how it
ended. Everything the agent does is Python it writes: it reads and edits files with `pathlib`,
runs commands with `subprocess`, receives and answers your messages, launches other agents, and
calls objects that programs on the host hold for it. The interpreter is OutRig's own static
CPython, mounted read-only at `/outrig/python`, so the image needs no Python of its own.
[Reference -> CLI](../reference/cli.md#outrig-run-new) describes the interactive session -- what
you type, what is printed, how it ends; this page describes what the agent's Python is.

The embedded interpreter is built for OutRig's target architecture. Before starting Python,
session launch inspects the image the primary actually started from and warns if its architecture
differs. This does not refuse an emulated image: native static Python can run beside emulated
image programs, but they may report different machines. OutRig does not change the image's platform.

```mermaid
flowchart LR
    api(["model provider"])

    subgraph host["host"]
        direction TB
        owner["owner<br/>(outrig run-new, or a host program)"]
        loops["agent loops<br/>(model calls)"]
        bindings["bindings process"]
        owner --> loops
    end

    subgraph container["session container"]
        subgraph interpreter["interpreter: one process"]
            primary["kernel: primary"]
            child["kernel: c1"]
        end
    end

    loops <-- "requests, replies" --> api
    loops -- "submit_python" --> primary
    loops -- "submit_python" --> child
    primary -- "binding calls" --> bindings
    primary -- "service calls" --> owner
```

## Vocabulary

The two systems use one word differently, so the words are fixed here, and every page that uses
them says which system it describes.

- A **round** is one prompt or message, the agent working on it, and the agent giving control
  back. In `outrig run`, the same thing is called a turn.
- A **turn** is one model call and the tool calls it asked for, with their results; in
  `run-new`, the Python it submitted. A round contains turns.
- An **execution** is one submission: a piece of Python run in an agent's kernel, with one
  result.
- The **interpreter** is the process: one per session, inside its container, holding every
  agent's kernel and one memory ceiling.
- A **kernel** is one agent's environment inside the interpreter: its names, its event loop, its
  channels, and the slot its executions run in, one at a time. Kernels are threads of the
  interpreter, not processes.
- The **owner** is the program holding the session: `outrig run-new`, a Rust program that embeds
  OutRig, or the engine acting for a host program.
- A **binding** is an object a process on the host holds for the agents, reached under a name.
  [Hosted Objects](hosted-objects.md) describes them.
- A **service** is an object a Rust program that embeds OutRig serves by name, whose methods are
  calls to the host made by value; see [Services](#services).
- A **facility** is an object an agent is given to act through: a binding, a service, or a plain
  Python object. An agent class's constructor takes them in its `facilities=` dict; see
  [Facilities](#facilities).

## Executions

Each submission is one execution: the source runs in the agent's kernel, compiled as `<execution>`,
with top-level `await` allowed. The model reads back what the code printed, the `repr` of a trailing
expression, and a traceback if one was raised, along with what code still running from earlier
executions has printed since. What it reads is bounded: an execution's own output is cut to 16 KiB,
the earlier executions' to its last 2 KiB, an echoed value to 1,000 characters, and the whole result
to [`tool-result-max`](../reference/config.md#top-level). `help(x)` is cut at 8 KiB, and
`runtime.names()` lists what the agent has bound with each value's type, without calling `repr()` or
anything else the agent wrote.

An execution ends one of three ways:

- `ok` -- the code ran to its end.
- `error` -- it raised, or did not compile.
- `unknown` -- no result arrived: the interpreter exited, or the caller stopped waiting for it,
  as a second Ctrl-C does. What the code did may or may not have happened.

Nothing is rolled back, and a lost result is never retried automatically: an execution with an
`unknown` result may have written the file or sent the request it was about. A kernel runs one
execution at a time, and a second submission while one runs is refused, naming the one that
holds the kernel.

Two protections apply to every execution. Code that keeps its event loop from turning while a
CPU stays busy, such as `while True: pass`, is interrupted after about half a minute, and the
model reads the traceback; code waiting on a subprocess, a sleep, or a read is left to finish.
And the interpreter lowers its own memory ceiling to half of what the container can see, so code
that allocates past it gets a `MemoryError` the model reads, not a killed process. The ceiling is
the whole interpreter's, every agent's together, and each program the code starts inherits it.

## Rounds

A round opens when something waits for the agent -- in `outrig run-new`, a message you sent --
and ends when the model gives control back: it replies without calling its tool, or a limit stops
it, such as [`tool-call-max`](../reference/config.md#top-level) tool calls in the round. A round
that ends does not mean the work did. Tasks the agent's code started keep running after the round
ends, and `outrig run-new` closes the round with a line that names them,
`(still running: ci_run)`.

Waiting costs no model calls. An execution that waits ten minutes on a build makes no model call
while it waits: the model is called again only once the execution returns. So a round can last
as long as the work does.

Each model call is sent part of the conversation: the session's first two rounds, the six before
the current one, and the current one, held to the model's context window. The agent's Python
holds all of it, turn by turn, in `runtime.history.turns`, where reading it costs no context.
`runtime.context.promote(turn)` sends a turn again, in its place, until
`runtime.context.demote(turn)`. [Reference -> CLI](../reference/cli.md#outrig-run-new) gives the
rules for what is left out when a call does not fit.

## Names persist

The names an execution binds stay bound in the agent's kernel for every later execution and
round: a parsed file, an open connection, a task still running. The conversation is not the only
thing that carries state from one message to the next; the agent's variables do.

They are the kernel's: a child agent starts with none of its parent's names. And they last as
long as the interpreter. If it exits -- Python that calls `os._exit`, say -- the
session ends, and no later session restores them.

## Channels, and waiting

You reach the agent through a channel, not through its prompt. In `outrig run-new`, each line you
type is a message on the agent's `user` channel, `runtime.channels["user"]`. The model is told
how many messages wait there, never what they say. Its code reads one with
`await runtime.channels["user"].receive()`, which returns a `Delivery` whose `body` is the
message, and answers with `await runtime.channels["user"].send(text)`. Only what the agent sends
on the channel is printed for you; the model's own text is commentary.

`await runtime.wait(fs, timeout=None, return_when=asyncio.ALL_COMPLETED)` is Python's
`asyncio.wait` that also watches the agent's channels. It returns `(done, pending)` when
`return_when` is met or the timeout passes; a timeout cancels nothing. While a message waits
unread on any of the agent's channels, it raises `runtime.MessageAvailable` instead, and leaves
the message queued and the operations running. So a message typed while the agent's code waits
ends the wait and not the work: the model reads the message in the same round, decides what to
do, and can wait on the same tasks again.

A bare `await` does not watch channels. A message sent while code awaits directly waits until
that code finishes, and Ctrl-C is how to stop it sooner. That is why the agent is told to run
long work as a task, `asyncio.create_task(build(), name="build")`, and wait on it with
`runtime.wait` and a `timeout=`. A call to a binding holds the kernel's event loop in the same
way until the host answers; see [Hosted Objects](hosted-objects.md#a-call-blocks-its-caller).

## Child agents

An agent's code can launch other agents. Each child is a kernel of its own in the same
interpreter, with its own names, conversation and model calls, and the bindings its parent
sees: the session's, unless an agent above it was given [facilities](#facilities). Its id is
`c1`, `c2`, and so on in launch order, and its events carry the subject `agent/c1`. A child has
no user channel: only the code that launched it gives it work, and what it writes reaches you
only through that code.

### Spawning a child

`await runtime.spawn(name, prompt=..., model=None, inputs=None, requests=None,
model_requests=None)` launches one and returns its `Child`. `prompt` is the first part of the
child's instructions; `model` names a configured model or alias, else the child runs on its
parent's; `inputs`, a dict, is bound in the child's namespace as variables; `model_requests` is
its own model-request limit (see [Limits](#limits)). Inputs must be data -- `None`, str, int,
bool, float, lists and str-keyed dicts of these, or dataclass instances -- and the child gets a
copy. An object a binding holds cannot be an input: the child reaches the bindings it sees by
name, and an agent class takes one in its constructor's `facilities=` dict.

There are two kinds of child:

- A **work child** takes submissions. `child.submit(inputs, result=T)` gives it one, and the child
  answers with `await runtime.complete(value)`, a value of type `T`, or ends it unanswered with
  `await runtime.fail(message)`. It works on one submission at a time; later ones queue.
- A **request child** answers requests on named channels. Launched with
  `requests={"review": outrig.Request(Diff, Verdict, doc="...")}`, it is sent one with
  `child.channels["review"].request(diff)`; its code takes it with
  `d = await runtime.channels["review"].receive()` and answers with `await d.reply(verdict)`, or
  ends it with `await d.fail(message)`.

Each submission and request returns a handle at once, the work already sent. `await handle`
gives the answer, an instance of the declared type, or raises an `outrig.AgentError` saying why
there is none:

- `CompletionRejected` -- the answers failed their check past the attempt limit.
- `AgentRequestFailed` -- the child ended the work with `fail(message)`.
- `RequestCancelled` -- the sender cancelled it with `handle.cancel()`, or the engine did, as
  below.
- `AgentReleased` -- the child, or an agent above it, was released first.
- `AgentLimitReached` -- a limit refused the work at once, or the child is at its model-request
  limit (see [Limits](#limits)).
- `BudgetExhausted` -- the session's `token-budget` was spent.
- `SessionClosing` -- the session closed to new work.
- `SessionSuspended` -- a sleep cut ended the request before the session closed.

A typed call and an agent class's request (both below) can also fail on the caller's side, and
their handles then raise what is not an `outrig.AgentError`: a typed call whose `validate=`
function raised raises that exception, and a model that is not configured, or work too long to
send, raises `ValueError`. `except outrig.AgentError` lets those through.

`handle.done()`, `handle.result()` and `handle.status` read it without waiting, and
`runtime.wait` takes handles, so an agent can wait for whichever of a build and a review finishes
first. Cancelling the code that awaits a handle cancels the wait, never the work;
`handle.cancel()` cancels the work.

### Completion and repair

An answer is decoded strictly into its declared type, which is declared with `outrig.schema`: an
unknown key, a missing field, or `null` where the type has no `None` is a problem, reported with
its JSON path. A `validate=` function, where the work declares one, checks the decoded answer as
well. An answer with problems raises in the child, at its `complete` or `reply`, listing each
problem, and counts one attempt; the child corrects the answer and sends it again, without running
the work that produced it again. Past the attempt limit, three by default, the work ends
`CompletionRejected`, carrying the last answer and its problems.

### A request is worked on or cancelled

The engine opens a child's rounds; nothing else does. When a round ends, it compares what the
child holds -- requests waiting unread, and those it took and has not answered -- with what the
round opened on:

- Nothing held: the child is idle. This is the only way a child becomes idle.
- Something changed -- a reply, a `fail`, a receive, a new arrival, a cancel: another round opens
  on what is held now. Its opening names each request the child took and has not answered.
- Nothing changed, the first time: a warning round. It names what is outstanding, says that ending
  a round is not waiting, and gives the ways out: answer, `fail(message)`, or `runtime.wait`.
- Nothing changed after the warning: the engine cancels every request the child holds. Each
  sender's handle raises `RequestCancelled`, saying the child ended its rounds without answering
  it, and `agent.request.cancelled` records the engine's `reason`.

So a request sent to a child is either being worked on or cancelled, and its sender is told which.
A child at its model-request limit is neither: what it holds ends `AgentLimitReached` before the
comparison, so it holds nothing, and no warning round is spent on it.
One round is the exception: one the provider would not answer for what it carried -- a reply it
ended with `content_filter` or `refusal`, sent once more without the turn's results and refused
again. Sent again, it would be refused the same way, so the engine opens no round, the warning
included, until the requests the child holds change -- one arrives, or one ends. Its requests stay
open meanwhile, for their senders to cancel or to wait on. Taking a request in the refused round,
or being given a submission for it, is no change.
A child's closing text is never delivered to the sender: only `reply`, `complete` and `fail`
answer.

### Releasing a child

`await runtime.release([child])` releases children, all of a list or none of it. A release ends
what the child holds: its open requests end `AgentReleased`, its own children are released the
same way, its tasks are cancelled and its kernel is removed. A child whose code never yields cannot
be stopped; it is reported `wedged` and stays, holding its place under `children-max`, until the
session ends.

### What a child spends

A child's model calls are its own, recorded under its subject, and they are added to the agent
that launched it. Each round's events carry `descendants`, the attempts and tokens of the children
the round launched, and `total`, the round's own with theirs; what a child spends after its
parent's round ended is published as `model.round.usage`. A call of an `@outrig.agent` function
records its child's whole spend on `agent.call.ended`, and a skill invocation records the
spend of every child made inside it on `skill.invocation.finished`. The
[event log](../reference/events.md) lists the fields.

### Limits

Six settings bound a session's agents, each at the top level of the configuration or under
`[agents.<name>]` (see [Config -> Top level](../reference/config.md#top-level)):

- `children-max` (default 64) -- children resident at once: launching, working, idle, or wedged.
  A launch past it raises `AgentLimitReached` at once rather than waiting.
- `model-concurrency-max` (default 8) -- model requests in flight across the session, every
  agent's together. A request past it waits its turn; a parent waiting on a child holds none.
- `requests-max` (default 256) -- requests one child holds unsettled. A `submit()` or `request()`
  past it raises `AgentLimitReached` at once.
- `token-budget` (unset by default) -- tokens every model call of the session spends in all, the
  main agent's included. Once spent, no model call is made, and open work ends `BudgetExhausted`.
- `model-request-limit` (unset by default) -- model requests each agent makes, its own count from
  zero, a request counted once a provider answers it, however many retries it took. At it, the
  agent's round ends before its next request, and a child ends what it holds, and what is sent to
  it, `AgentLimitReached`: its `status` reads `limit-reached`. It stays resident, with its names
  and history, until the session's owner resets its count or raises its limit; no agent's code
  can, its parent's included. `model-request-warnings`, counts remaining, warn its model once
  each as it nears the limit. `runtime.spawn(..., model_requests=n)`, or `(n, warnings)`, and the
  same on an agent class's constructor, give one child its own.
- `subagent-depth-max` (default 3) -- how deep agents nest. The main agent is at depth 1, and an
  agent at the limit cannot spawn.

None of them bounds the CPU or memory a child's code uses once it is running. `outrig run`'s
`subagent-width-max` does not apply here: it bounds `run`'s subagents, a different system (see
[Subagents](subagents.md)).

## Typed agent work: `@outrig.agent`

`@outrig.agent` declares an `async def` as work for a child agent. Its parameters are the inputs,
its docstring the child's instructions, and its return annotation the type of the result:

```python
import asyncio
from dataclasses import dataclass
import outrig

@dataclass
class Finding:
    file: str
    problem: str

@outrig.agent
async def review(path: str) -> list[Finding]:
    """Review the file at `path` for error handling that loses the error."""

findings = await asyncio.gather(*(review(p) for p in ["src/a.py", "src/b.py"]))
```

The body is never run. Each call checks its arguments, launches a fresh work child, gives it the
arguments as its submission, and returns the handle at once; awaiting it gives the result,
decoded and checked as above. The child is released once the call settles, awaited or not.
`asyncio.gather` over calls runs them in parallel, within the session's limits.
`@outrig.agent(validate=check, model="fast")` adds a validator, called with the decoded result
and the arguments, and names the child's model. A declaration missing a docstring or an
annotation raises `TypeError` when it is made, naming it.

## Agent classes: `outrig.Agent`

A subclass of `outrig.Agent` declares a long-lived child instead. Its docstring is the first part
of the child's instructions, and each `async def` it marks `@outrig.agent` is a request channel of
that name, whose parameters make the request and whose return annotation is the reply's type:

```python
class Reviewer(outrig.Agent):
    """You review changes to the repository in your working directory."""

    @outrig.agent
    async def review(self, path: str) -> list[Finding]:
        """Review the file at `path`."""

async with Reviewer() as reviewer:
    first = await reviewer.review("src/a.py")
    second = await reviewer.review("src/b.py")
```

Constructing one returns at once and launches its child in the background, whose first round is
for getting ready: reading the repository, importing modules, and binding helpers. Ending that
round by replying without calling `submit_python` signals readiness. `await reviewer.ready()`
waits for that end, and `async with` waits on entry before its body can send a request. An empty
request-channel `receive()` raises `RuntimeError` in that round rather than waiting for an owner
that may be waiting for readiness; a request already queued can be received as usual. A call of
a marked method sends a request and returns its handle. The child keeps its names and its
conversation from one request to the next, so the second review can use what the first one read.
`await reviewer.release()`, or leaving `async with`, ends it. A host program declares and drives
agent classes the same way, its replies decoded into its own classes: see
[Host programs -> Agent classes](../usage/host-programs.md#agent-classes).

### The instance is the child's `self`

In the child's kernel the instance is `self`: the object the parent constructed, not a copy.

```python
class Reviewer(outrig.Agent):
    """You review the change your task describes."""

    def __init__(self, task):
        super().__init__()
        self._task = task                    # the child reads it as self._task

    def describe(self) -> str:               # ordinary: runs where it is called
        return f"review of {self._task.title}"

    @outrig.agent
    async def review(self, path: str) -> list[Finding]:
        """Review the file at `path`."""
```

`self._task` in the child's code is the task object the parent's `__init__` stored, and
`self.describe()` runs in the child when the child calls it, as `reviewer.describe()` runs in the
parent. A request method is the parent's to call: on `self`, in the child, it raises `TypeError`
and sends nothing. Two instances of one class have their own attributes, kernels and
conversations, and one module, the object in `sys.modules`: a module's globals are shared by every
agent that imports it, and per-agent state belongs on `self`.

The parent and the child read and write `self` from two threads. One attribute read or write is
atomic; a compound update, such as `self.count += 1`, is not. A change the parent makes while the
child works reaches the child only when its code next reads the attribute: a request is how the
parent asks it for something.

The child's kernel holds `self`, so an instance is never collected while its child lives. It ends
as it is released: by `release()` or `async with`, by the release of the agent that constructed
it, or by the session's close. A program's instance is different: it stays in the program, its
child has no `self`, and one the program drops unreleased is released as it is collected.

### Facilities

An agent class's constructor takes, beside its data, a dict of the objects its child acts through:

```python
reviewer = Reviewer(facilities={"files": repo})
```

The instance keeps a copy as `reviewer.facilities`, and the child's view follows that mapping. Its
instructions list each entry by name and kind; each is a global of its name where the name is
free; `outrig.bindings[name]` reaches each; and `runtime.facilities` lists the mapping as it stands,
read anew each time. No other binding is listed or reached by name: `outrig.bindings["repo"]`
raises `KeyError` in the child above, though the session binds `repo`. A name follows an input's
rules, and is not `outrig`, `self`, an input's name or a class bound in the child.

`runtime.facilities` is a read-only mapping of descriptions, not the objects themselves. Each
record has `name`, `kind` (`binding`, `service`, or `object`), `description`, and `type`; reading
it calls no facility. Channels are listed separately in `runtime.channels`.
`runtime.bindings` remains a compatibility alias; new code should use `runtime.facilities`.
`outrig.bindings[name]`, which resolves a facility to its object, is unchanged.

- **A binding** -- its global, or `outrig.facility(name)` -- becomes a reference to that binding,
  `outrig.Facility`, which resolves in each kernel to that kernel's own proxy. So a child's calls
  go over its own connections and its `hosted.*` events name it, and a reference passed on
  through several constructors is one binding with a caller at each level.
- **A service** -- its global, or `outrig.facility(name)` -- becomes a reference to that service,
  which resolves in each kernel to that kernel's own object of it, so a child's calls are
  attributed to the child. A child given none finds no service: not in its instructions,
  `runtime.facilities`, its globals or `outrig.bindings`.
- **A plain object** is the object itself, shared by the agents given it. A call on it is
  ordinary Python in the calling agent: it crosses nothing, and is not evented.
- **Refused**, naming the entry: a proxy of an object a binding returned (`repo.index`, say),
  which belongs to one agent's connection -- give the binding, or a narrower binding of its own;
  and a coroutine or generator, which one agent can consume once.

A child made without `facilities=` -- by `runtime.spawn`, a typed call, or a constructor given
none -- sees what its parent sees: a copy of its parent's mapping as it stands at the launch, or,
under the main agent, every binding and service. A child given `{}` sees none. The mapping is
the agent's to change; an entry added later is listed and reached through `outrig.bindings[name]`,
but is no global, and its instructions, composed once, are not redone. The view is what an agent
is told, not what it may do: agents in one session are not isolated from each other, and every
kernel can reach every binding and service, as
[`SECURITY.md`](https://github.com/tgockel/outrig/blob/trunk/SECURITY.md) says under "Known
boundaries". A host program cannot give facilities yet; its `facilities=` raises
`NotImplementedError`.

### Instructions

OutRig composes a child's instructions from parts, each its own and none formatted into another.
In order: how an agent acts and what it is; the class's docstring, as written, braces and all; the
sections the class contributes; the inputs; `self`; the facilities it was given; the channels it
answers on and how to answer; and what every agent is told last -- its history, its working
directory, the interpreter and the rule for a binding. They are composed once, as the child
launches, and recorded once, as `model.instructions`.

A class contributes sections by defining `__outrig_instructions__`, which returns
`outrig.Section`s, each a title and a text:

```python
class Reviewer(outrig.Agent):
    """You review the change your task describes."""

    def __init__(self, task):
        super().__init__()
        self._task = task

    def __outrig_instructions__(self):
        return [outrig.Section("Task", f"Review {self._task.title}.")]
```

OutRig calls it once, as the constructor call finishes: after `__init__`, `__outrig_attach__` and
the checks attachment makes, so it reads `self` and `self.facilities` as the child will. It should
call no model and make no hosted call, and it cannot send a request. Each text goes in the
instructions as returned, under its title, in the order returned. OutRig reads nothing of the
instance that the hook does not return -- no attribute, no property, no `repr` -- so what an
application wants its agent told, it returns. A title is 1 to 64 characters, a text at most 16 KiB
and every title and text together at most 32 KiB, as UTF-8. A hook that raises, a return that is
not an iterable of sections and a section past a bound each fail the constructor call, naming
the section, with nothing launched. The start event, `agent.instance.started`, lists each title
and the length of its text.

An agent's work is in its instructions and its channels, and a round opens on a line that says
what waits, by channel and count, never what it says: the agent reads each request in code. The
child's first round, which opens as it launches, is for getting ready. A root the session's
owner constructs is told that the program that owns the session constructed it and that no user
reaches it, that its `self` is the instance that program constructed, and the session's skills,
which no other child is told; when its class contributed sections, its first round is also where
its task begins.

## Services

A Rust program that embeds OutRig can serve the agents objects of its own, written in Rust, with
`SessionBuilder::serve(name, service)`. A **service** describes its methods -- each by an exact
name, with a JSON Schema for its arguments -- and answers a call of one by value: JSON in, JSON
out. Nothing of it is in the container, and no process runs for it. Each kernel gets an object of
a class made from the description, a subclass of `outrig.Service`, one method per described one,
its signature and docstring rendered from the schema:

```python
issue = tracker.file_issue("Flaky test", labels=["ci"])   # {"id": 42, "url": "..."}
help(tracker)                                              # its methods, from the schema
```

The object is the global of the service's name where that name is free, and
`outrig.bindings[name]` always; `runtime.facilities` lists it with `kind` `service`, and the agent's
instructions name it beside the bindings.

- **Names.** `tracker.call("file-issue", {"title": "..."})` calls a method by its exact name,
  `tracker.method(name)` gives one, and `tracker.methods` lists them. A method's attribute is its
  name with `-` as `_`, and a trailing `_` for a keyword or a name the class already uses; two
  names that would meet one attribute leave it to neither, and reading it says so. A schema that
  sets `additionalProperties` takes any other argument by name too, as `**arguments`.
- **Checked on the host.** The host checks a call's arguments against the method's schema before
  the service sees them, and refuses those that do not match, naming the first failing JSON path.
  A schema the checker cannot compile leaves its method unchecked, and `service.bound` says so.
- **A call blocks its caller**, as a binding's does: the kernel's event loop waits with it, and
  `await asyncio.to_thread(tracker.file_issue, "...")` keeps it turning.
- **A deadline.** A call has ten minutes, unless the owner's `ServicePolicy` or the service sets
  another; `timeout=` on `call` shortens it, and one past it raises `ValueError`. At the deadline,
  on Ctrl-C, or when the session's drain ends, the service is told to stop. One still running a
  grace later -- five seconds -- is abandoned, and its outcome is unknown: what it did may stand,
  and nothing calls it again.
- **What a call raises.** A call that returns no result raises `outrig.ServiceError`: `outcome`
  is `refused` (never made), `returned` with the category `result_too_large` (made, and its
  result larger than the policy lets one be -- 64 MiB by default, or the configuration's
  `service-result-max-bytes`), `raised` (the service said it failed, with its `category`),
  `cancelled` or `unknown`, and `category`, `reason`, `path` and `message` say the rest. A call
  whose line would be longer than the host reads, 16 MiB, raises `ValueError` and sends nothing.

A method that starts long work should return at once, with a ticket: the call returns a value,
the owner delivers the completion on a channel -- the user channel, say -- and the agent waits
for it with `runtime.wait`, holding no call meanwhile. A call that waits inside the service holds
its caller's thread, and at the close the session's drain.

An MCP server the session places is a service of its own kind: an `outrig.McpService`, a method
per tool by the tool's exact name, whose calls return an `outrig.McpResult` -- the server's
content blocks in order, its structured content, its `_meta` -- rather than JSON data, and raise
`outrig.ToolError` for a result the server marks as an error. `tool(name)`, `tools`, `relist()`
and `stale` are what an MCP server has and a Rust service does not; see
[MCP Servers](mcp-servers.md#in-a-session-mcp-services).

Each call is recorded as `service.call.*` events, with the agent that made it, and one that ended
after the close is in `session.report`'s `services`. Its arguments and result are not recorded
unless the owner's policy says to. Binding a service is a grant, as binding a library is: every
method it describes is callable by every agent of the session, and a service that should do less
describes less.

## Skills

A skill is a directory holding a `SKILL.md` -- a name and description in its frontmatter, then
instructions -- and, optionally, a `skill.py`. A `run-new` session serves the skills of two
directories, in order: the repository's `.agents/skills`, then `~/.agents/skills`. The first that
holds a name serves it; a later copy is reported as shadowed as the session starts, as is each
skill left out and why. A host program's session serves none.

The main agent is told each skill's name and description, up to 50 of them or 12 KiB; a child is
told none. Its code reads a skill's instructions with `outrig.skills.read(name)`, lists every
skill with `outrig.skills.catalog()`, and imports a skill's code as the package
`outrig_skills.<name>`. A skill's files are read from the host as the code imports or opens them:
nothing is mounted for them, and a skill's own modules shadow nothing on `sys.path`. Importing
one checks the `requires-python` and `dependencies` its `skill.py` declares and installs nothing.

A line `/name text` you type reaches the agent as a directive naming the skill, which asks it to
run it, and the agent's code does so with `outrig.skills.invoke`:

- `outrig.skills.invoke(name, text)` reads `text` into the skill's parameters with a typed agent
  call on the calling agent's model, then calls the skill's entry function, `main` unless the
  skill names another. The parameter class, `outrig.skills.params(name)`, is derived from the
  entry's signature, one field per parameter. The child that reads the text may find it does not
  say what the entry needs: awaiting then raises `SkillNeedsClarification`, whose `question` the
  agent puts to you, and nothing is called.
- `outrig.skills.invoke(name, params=...)` takes an instance of that class and asks no model.

Either way the invocation is a handle to await, and a parameter the skill binds to one of the
session's bindings gets that binding. `skill.invocation.started` records the parameters and where
they came from: `by` is `parser`, with the typed call that read them, or `caller`.
`skill.invocation.finished` records how the entry ended and the spend of every child made inside
the invocation -- its parser, the typed calls its code made, and every agent below them -- which
the totals of the round the invocation ran in count as well. A skill grants nothing: its code runs
with the authority of the agent that invokes it, which is why a repository's skills need no
approval and a repository's bindings do.

## Application code

A session's owner -- a Rust program embedding OutRig, through `SessionBuilder::application`, or a
host program, through `outrig.Session(application=outrig.Application(...))` -- may give it
application code: the package its agent classes are in, and what they import. It is a directory
whose top-level entries are packages and modules, as a project's `src/` is, or, from Rust, the
bytes of a tar of one; or a pure-Python wheel (`py3-none-any`), a file or, from Rust, its bytes.
A wheel is laid out as an installer lays one out, its `.dist-info` with it, so
`importlib.metadata` finds it. One whose tags name an ABI or a platform fails the start. The
`Requires-Dist` in its metadata is not read: what the code requires is declared beside it, as for
a directory.

As the session starts, OutRig reads the code on the host, with no Python run and no link followed,
skipping names that begin `.` and `__pycache__`. A compiled extension module (`.so`, `.pyd`) in it
fails the start before anything is copied, since the interpreter loads no compiled code. The rest
is copied whole to a directory named for the digest of its files' paths and contents, which the
container mounts read-only at `/outrig/app/<digest>`. Every kernel imports from that snapshot, so
an edit made to the original while the session runs changes nothing until the next session, and
the digest says which code the session ran. The interpreter puts it on `sys.path` after OutRig's
own package and before the workspace, so no file in the workspace takes the place of one of its
modules. Its `requires`, written as a binding's are, is installed as a binding's is, pure-Python
wheels only, and placed beside it. Neither the agent nor its `pip` installs anything of it.

The modules the owner names are imported as the session starts, before any kernel opens, on a
thread of the interpreter's own, outside every execution: what they print goes to the session's
`output.unattributed`. One that raises, is nowhere to import from, reaches compiled code, or takes
more than 30 seconds to import fails the start, naming the module and ending with the end of its
traceback, and no model is called. `application.provisioned` and `application.imported` record
each step (see [Events](../reference/events.md)). A module the owner does not name imports when
something first imports it.

## See also

- [Reference -> CLI](../reference/cli.md#outrig-run-new) -- `outrig run-new`'s interactive
  session: what you type, what is printed, how it ends.
- [Hosted Objects](hosted-objects.md) -- objects on the host the agents' Python uses; a
  [service](#services) is the Rust counterpart.
- [Host programs](../usage/host-programs.md) -- a Python program on the host that owns sessions.
- [Python API](../reference/python.md) -- the `outrig` package a host program imports.
- [Event Log](../reference/events.md) -- what a session records.


## Questions to the session owner

For a decision rather than a plain message, a primary agent uses:

```python
h = runtime.ask(outrig.Question(
    "Which branch?", name="target-branch",
    choices=["main", outrig.Choice("release", "the affected version")],
    multiple=False, other=True,
))
answer = await h
print(answer.choices, answer.text, answer.by)
```

`Question(text, choices=[], multiple=False, other=True, context=None, name=None)` is data.
Strings in `choices` become
`Choice(label, description="")`. No choices means free-form text; otherwise `multiple=False`
allows one choice, and `multiple=True` allows zero or more. With choices, `other=False` forbids
text. An `Answer(choices=[], text=None, by="application", chain=[])` names choices by label;
OutRig returns them in the question's order, not the order the answerer selected them.

Give `name` a short, descriptive kebab-case name. This is advice, not a spelling restriction:
spaces, Unicode, and punctuation are accepted, but control characters are not. OutRig trims
surrounding whitespace and uses the name as the display ID, adding `-2`, `-3`, etc. on collisions
across live sessions in one process. Omitted or blank names get a random ID such as `q-7k3f`.
Assigned IDs remain reserved until the session ends, including after a question settles, so late
answers cannot name a new question. Each delegated hop receives its own assigned ID. Names are
identification metadata: they remain in events even when observation of question bodies is disabled.

Keep `text` short; optional context carries longer background and references:

```python
q = outrig.Question(
    "Extend the parser or replace it?", choices=["extend", "replace"],
    context=outrig.QuestionContext(
        description="The existing parser handles the old format. Extending it would ...",
        references=[outrig.QuestionReference(
            path="src/parser.rs", line=120, end_line=165,
            description="Current parsing logic",
        )],
    ),
)
```

`QuestionContext(description="", references=[])` can hold prose, file references, or both.
Strings in `references` become `QuestionReference(path)`. File positions are optional one-based
line numbers; an inclusive `end_line` requires a `line` and cannot precede it. Paths and
explanations are untrusted display data: OutRig does not read a referenced file, interpret markup,
or grant access to a host path. All context counts toward the same total question-size limit.

`ask` returns a request handle immediately: await it, pass it to `runtime.wait`, inspect `status`,
or call `cancel()`. Several questions can remain open independently. There is no answer timeout;
cancel a question you give up on. A decline raises `outrig.AgentRequestFailed` with its reason,
separately from cancellation and session close. Ordinary user-channel messages never answer a
question. A settlement can open a round, without putting the answer in the model's history:
code must still read the handle to see it.

The per-asker open-question limit is 32, separate from `requests-max`. The question-size limit is
65,536 UTF-8 JSON bytes and the choice-count limit is 32. Empty text, empty or duplicate labels,
and these limits are refused at `ask`. The reserved outbound channel `__questions` has the fixed
`outrig.Question`/`outrig.Answer` contract; it cannot be declared or granted as a facility. Child
questions go to `runtime.questions` on their parent. Roots constructed by a host program ask
that program.

A parent receives `d = await runtime.questions.receive()`: its `sender` is the immediate
child and its `chain` identifies the originating asker and intermediaries. It can
`await d.answer(Answer(...))` (or `answer(choices=..., text=...)`), `await d.decline(reason)`,
`await d.escalate()` to its own answerer, or `await d.forward(expert.channels['questions'])`
to a request child's `Question`/`Answer` channel. Delegation preserves the question and context,
passes back the outcome, and propagates cancellation through every hop. A parent waiting on a
child's result should use `runtime.wait`: a question wakes it with `MessageAvailable`, whereas a
bare await could deadlock. See
[Questions from children](../reference/python.md#questions-from-children) for lifecycle and delivery
details.

A host program receives questions independently of its lossy event subscription:

```python
async def answer_questions(session):
    async for question in session.questions:  # or await session.questions.receive()
        print(question.id, question.asker, question.body.text)
        await question.answer(outrig.Answer(text="main"))
        # Or: await question.decline("not relevant")
        # Or: await question.cancel()
```

Each open question has `id`, `asker`, `chain`, `body` (a `Question`), and `closed`. Invalid answers
raise
at the owner and leave the question open. Late answers raise and are recorded as refused.
Withdrawal and session close mark it closed; the iterator ends when the session ends. There is
one question receiver per session. Run the receiver concurrently with the program's agents.

A Rust embedder gives `SessionBuilder::question_backend` a `ChannelBackend`. Its `send` receives
an outbound request with id, JSON body, and sender; settle it through
`session.channel(QUESTION_CHANNEL).unwrap().settle(id, Settle::Reply(answer_json))`, or use
`Settle::Fail(reason)` to decline and `Settle::Cancel(reason)` to cancel. `QuestionBackend::new()`
provides an in-memory backend and a receiver of `QuestionNotice` values, including withdrawals.
Invalid answers return `SettleError::InvalidAnswer` without ending the question. Without a
backend, questions fail with "this application does not take questions" instead of waiting.

`outrig.skills.SkillNeedsClarification` remains the skill parser's synchronous exception, not a
`Question`: the agent can relay its `question` using `runtime.ask(outrig.Question(e.question))`.


Question handles work with `runtime.wait` both before and after settlement, and their `future`
views work with standard `asyncio.wait`. Readiness waits, including `FIRST_EXCEPTION`, do not
consume the settlement notice. Only awaiting the handle or its `future`, or calling `result()`
on either, acknowledges the answer or decline. Inspecting `future.exception()` is non-observing,
since waiters also call it internally; use await/result to acknowledge a decline after inspection.
Cancelling a waiter does not cancel the question. The reserved endpoint's `request` method returns
the same question-aware handle as `runtime.ask`.

Custom question backends retain the outbound request channel's recovery interface. Only the
request's own asker can resolve its send or withdrawal. Replies returned during withdrawal or
withdrawal recovery undergo the same validation and choice ordering as explicit owner answers.
An invalid withdrawal reply is refused and leaves the handle uncertain, not completed; its asker
can resolve the withdrawal again or its owner can explicitly settle it with a valid answer.

## Selecting state for recovery

An agent can say which files and data matter for a later recovery:

```python
runtime.continuation.designate(
    paths=["/workspace/index.json"],
    data={"ticket": {"upload": "u-42"}},
)
selection = runtime.continuation.designated()
runtime.continuation.withdraw(data=["ticket"])
```

This selects state; it does not save it. Capture, storage, sleep and resume use the session
operations described below. The selection is shared by all agents in the session and lasts until
withdrawn or the
session ends. Any agent can replace or withdraw an entry; each entry names its latest designator.
Releasing a child does not remove what it selected.

Paths must be absolute container paths under the workspace or a declared directory mount, naming a
regular file or directory. Read-back includes the host path a later capture must revalidate and
read. A directory selects its contents for that later capture. Paths outside mounts, symlink
escapes, sockets and other special files are refused. Spellings such as `link/../state` are also
refused when lexical normalization would change their symlink target; use the resolved path instead.
Nothing is inferred from Git status or a workspace scan, and files not selected are not promised to
survive.

Data is copied when designated, not when a later save occurs. Mutating the original Python value
does not update the copy: designate it again to do that. Supported values are the same serializable
subset used for agent inputs, including schema-checked dataclasses, recorded in JSON form with a
descriptive type. Integers must fit the exact range `-2**63` through `2**64 - 1`; larger integers
are refused, never rounded. The selection's JSON nesting is limited to 64 levels, including
metadata. Surrogate code points in strings, names, keys and paths are refused, never replaced. Live
objects, hosted proxies and facility references are not data. The standing selection is limited to 1
MiB as encoded JSON. An invalid call raises `ValueError` with its reason, records the refusal and
leaves the previous selection unchanged. Diagnostics retain at most 64 refusal details, with at most
1 KiB of UTF-8 reason text per entry. Preparation results and `continuation.designated` report
`refusals_omitted` for refused calls whose details did not fit; the total is that count plus the
retained entries. Earlier windows' details are retired before another review. Read-back is a fresh
copy; changing it does not change the selection. An empty `designate()` records an explicitly empty
selection on a new session; it does not clear existing entries.

The host can open a preparation round on the primary, or every root when there is no primary. For
sleep, its notice says the interpreter will be replaced and every variable lost. For a save-only
checkpoint, it says this interpreter continues running. Both ask the agent to review its selected
files and copied values and finish or stop its own tasks, threads and subprocesses writing to
selected state before the round ends. Facilities, channels, services and application code are
carried by OutRig without selection. The preparation and its API calls remain in conversation
history. These rounds do not consume request-warning attempts.

Saves ask for a fresh review by default; an owner can explicitly reuse the last selection for
frequent checkpoints. The first save still asks even after proactive designation, and sleep always
asks. Reusing the list does not reuse old file bytes, but it does reuse copied data values until
updated. Preparation alone is not proof that writers have stopped or that any selected bytes have
been captured.

A stopped preparation round is not a completed review, even if it produced some reply text or made
no model request at all. Budget, request-limit and tool-call stops are reported as unavailable. They
do not mark an otherwise absent selection as reviewed, so explicit reuse cannot silently skip a
later review that never happened.

Selection mutation time (`at`) is separate from completed review time (`reviewed_at`). A first save
cannot skip review just because an agent proactively designated state. Explicit reuse is eligible
only after a natural preparation completion, and changes to the selected entries or copied data
revoke eligibility. Changing a selected file's contents does not change the selected set; a later
cut reads new bytes. No-op API calls do not revoke an otherwise valid review. Starting a fresh
review revokes reuse until it completes, so a stopped refresh cannot leave an older review looking
current.

The preparation opening contains a summary of at most 512 UTF-8 bytes: counts and at most three
escaped name previews, with omission counts when needed. It directs the agent to
`runtime.continuation.designated()` for the complete selection. Large lists and long names do not
grow the opening without bound; read the full list in Python and print only needed portions.

Mounted source identities are pinned before launch. Selection verifies that the host source name
still names that object, and that container root/file identities match the pinned host mapping. A
renamed-and-replaced source or retargeted source symlink is refused, not accepted as a new binding.
Read-back records the standing choice, not permanent proof that its host path is still valid; a
capture must revalidate mappings again. Withdrawal can remove stale choices even when their mount
sources have changed.

Every change to the selected entries or copied data advances `revision`. A preparation round opens
on an identified revision summary. Later revisions qualify for reuse only if a participating agent
receives that revision's complete snapshot in its foreground review code, through `designated()` or
a successful designation/withdrawal call. A child or background task cannot certify its own
concurrent change merely by returning a snapshot. Reread `runtime.continuation.designated()` in the
foreground after background preparation finishes.

The runtime acknowledges the exact revision it received; the host does not substitute a newer
revision when that acknowledgment arrives. Reads while a review is queued, reads from older
executions and reads after a participant's review ended do not extend that review. Every participant
must finish naturally, and at least one must cover the final revision. Otherwise `reviewed_at`
remains null even if the model replied normally, and explicit reuse opens another review. A result
is a snapshot, not a lease: later mutation invalidates it, and a capture must match the current
revision after establishing its cut.

### Taking a selected-state cut

A Rust owner supplies `SessionBuilder::storage(Arc<dyn Storage>)` and calls
`Session::save(SaveOptions)`. A Python owner passes `storage=` to `outrig.Session`:

```python
class Storage:
    def __init__(self):
        self.packages = {}

    def stage(self, identity, package):
        self.packages[identity] = package

    def read(self, identity):
        return self.packages.get(identity)

async with outrig.Session(storage=Storage()) as session:
    result = await session.save(prepare=False)
    if result["identity"] is not None:
        package = await session.read_package(result["identity"])
```

Adapters can persist `package.to_dict()` as JSON and return the reconstructed mapping from
`read(identity)`, including from a fresh adapter in a later session. Read-back validates and
decodes that mapping; keeping the original Python package object alive is not required.

The example is history-only until an agent designates files or data. `prepare=False` explicitly
uses the standing designation without a review; the default asks for preparation first. Adapter
methods receive Python values, not live remote proxies, and may return awaitables. Synchronous
methods run on worker threads, not on the protocol reader or the owner's event loop.

A staged cut is not proof of publication or durable acknowledgement, and does not itself sleep or
resume a session. Its cut outcome is `staged`, `degraded`, `refused`, `failed`, or `cancelled`;
publication has its own outcome, described below. No outcome claims rollback. The package identity
resolves a staging attempt even if storage's answer is lost. `read_package` reads through the same
adapter; it does not infer persistence from the event stream.

The reversible pause holds new rounds at their boundary. A running round finishes with its
submissions admitted. Child runners re-read their work after release; an owner-driven `round()`
asked for during the pause answers paused. Hosted relays hold new boundary requests within their
existing bounds while bookkeeping and replies continue. Serving processes acknowledge the hold
and hold requests read after it. Requests already admitted before that pause, even if still
unsent, must settle or be named as unfinished; only admissions during this pause are deferred
past its cut. Release forwards held work in order. The terminal
`close_admission()` still refuses new work; it supersedes a pause and never returns to idle.

After rounds finish, the save drains executions and calls, quiesces relevant MCP placements, and
reads only designated files from the host mount twice. Even a history-only cut holds the primary
interpreter loops while reading portable state such as unread user messages and uncollected
results; omitting files does not permit those queues to race the snapshot. Before reading, a
host-controlled
execution hold freezes the owned primary container's cgroup, descendants included, and keeps
it held through capture and storage staging. Descendant quiescence is established by host
containment, never by absence from Python's process records. This is independent of Python task
enumeration; a negative Python task report
alone never authorizes concurrent interpreter execution during file capture. Each loop's
inventory callback parks that loop without yielding until host release, closing the
inventory-to-stop interval against timer-driven task creation. Held snapshots use bootstrap-pinned
task accessors; replacing the public `asyncio.all_tasks` does not change them. Writable MCP
host-mount
declarations are
conservatively treated as potential overlap: different path spellings alone do not disprove
symlink, bind-mount, or hard-link aliases. A cut retains exclusive placement control through
capture and staging, including when the owner had already paused that placement; concurrent
owner resume waits for release, and the cut does not undo the owner's pre-existing pause. New
request admission shares a fence
with the final open-work check and cut-sequence choice. Service flight admission and completion,
child-request terminal events, backend notice acknowledgements, and plain-send flight removal,
outcome publication, Python result handoff, and outbound request terminal transitions use the
same fence. Owner
requests awaiting interpreter
announcement are open work too; newly admitted requests are strictly after the chosen sequence. The
default barrier is 250 ms; Rust options
can choose 10 ms through one second. A changed path names an uncontrolled writer. Unchanged bytes
with a known loop task, active attributed thread, or subprocess still do not prove quiescence.
Held task inventory uses a native live-Task object census independent of asyncio registry
membership, not a saved Python `all_tasks` function or the contents of its sets. Removing a
retained task from those sets does not hide it. Registry identity checks remain conservative;
frozen GC generations, unsupported task layouts, or census limits make inventory unproven and
refuse a clean selected-file cut. Restoring registries does not replace finishing pending writers.
The held reader binds its collector and primitive references during bootstrap, checks those
bootstrap identities, and does not dynamically resolve an agent-replaced `__main__` census.
These checks hold against ordinary code. The census runs in the agent's interpreter, so code that
rewrites its machinery -- a function's defaults, closure, globals or code -- can still hide a task.
That is deliberate evasion, which the threat model excludes; the cgroup or thread hold and the
bytes read from the host mount do not depend on the interpreter's report.
An exited `Popen` parent does not prove that reparented or detached descendants stopped. Until
OutRig can establish descendant absence, it conservatively retains bounded ancestry uncertainty
for the rest of the session, even if the originating agent's kernel ends. A file save in that
session requires explicit degradation; a history-only save does not. Loop and writer inventories
are separate so surviving descendants are not hidden by an empty agent roster. Native threads
are also observed through host kernel handles pinned before agent code runs. Live threads that
cannot be verified as startup-owned are conservatively uncontrolled, including idle worker pools
and secondary kernels; file saves may require explicit degradation while those threads remain.
Direct CPython 3.13 `fork_exec` and its stock aliases are intercepted even where no audit event is
emitted. Observation starts at the native creation boundary, not Popen's argument-validation work.
A failed native spawn clears only that attempt's observations; once a PID was returned,
a later Popen launch/exec failure still retains ancestry uncertainty.
A writable MCP command's inability to freeze independently is superseded only after this same
primary-container hold is proven. Host interpreter thread holds do not cover such commands,
and failed primary holds retain their command-specific uncertainty.

Bindings, owner services, and live objects can have background writers even with no RPC in flight.
Such uncertainty refuses a clean save; `allow_degraded=True` explicitly accepts it with the writers
named. Supported external requests receive the dispositions below rather than refusing the cut.
Busy local children and their open requests still refuse. Pending backend withdrawals, resolutions,
settlement notices, send acknowledgements, and push reservations remain blockers even after a
request is logically settled. Built-in owner questions (`__questions`) also refuse while open:
their answer contracts cannot be resumed. Degradation does not waive these blockers.

Calls unfinished at the drain deadline, including live-object calls in the host program, and MCP
calls already reported possibly dispatched refuse a clean cut. With `allow_degraded=True`, the
manifest records them `uncertain`, with receipt fields identifying the binding or service,
operation/member, bounded argument previews, execution and invocation where available. This is
not cancellation or rollback: a call may still take effect. Neither the cut nor resume replays it.

Directory selections that span another container mount are refused; designate mount-local
paths separately. Capture reads the effective mount table and root through host-held `/proc`
process handles, not through Python `open` or an agent-reported inventory. Each captured path's
kernel-visible identity must match the selected host object, including when a new mount replaces
the selection itself. Namespace/root changes or an unverifiable view refuse capture. Hidden
parent-host files cannot substitute for the container view.

The package contains a versioned manifest, each saved agent's exported conversation, explicitly
copied data, and selected file bytes. The manifest records the cut's stream sequence, paths,
BLAKE3 digests, quiesced and uncontrolled writers, and restore obligations. Rust exposes borrow-only
accessors; Python exposes read-only mappings, tuples, and immutable bytes. There is no writable
staging path. A package remains unchanged when the live workspace changes. Serialized file bytes
use base64 rather than integer arrays; readers still accept earlier arrays. The Python adapter
checks both transport directions before invoking owner storage. A package that cannot fit a
bounded read-back reply is refused rather than successfully staged and then unreadable. Capture has
an explicit
byte budget (256 MiB by default), entry/depth bounds, and refuses unsupported files or unsafe path
resolution instead of following replacement symlinks. Empty directories are recorded too.

One deadline, at most sixty seconds, bounds preparation, drain, barrier, capture, and adapter
staging. Cancellation releases the hold without undoing history, file changes, or designations.
Python cancellation retains the engine's response as `session.last_save_outcome` before propagating
`CancelledError`. Cancellation includes only a bounded suffix of newly committed turns, current
designations, and bounded Python audit file-write attempts. No pre-save boundary turn is copied.
Turn diagnostics have a global 16-turn/64 KiB JSON budget; oversized or excess turns are reported
in `turns_omitted`, with `null` when a busy store prevented counting them. Size eligibility is
cached at commit time, and diagnostics never wait for a busy conversation store. Attempts are not
success claims; the result explicitly marks effects incomplete for native/subprocess writes,
already-open descriptors, and later work. It never scans unrelated files. A preparation round
already running may finish later, as `prepare` documents.
Abandoned capture workers retain serialization until their current filesystem call exits, and
check cancellation between directory entries and bounded file chunks. Cancelled release retains
the round and hosted gates until pause/unpause cleanup finishes, even past the operation's
original deadline. A pending pause cannot race newly admitted work. Failed release leaves
admission held; the owner must close that unproven session rather than drive more rounds. A cut
lease
retains its completed thaw result across cancelled awaits, so cleanup observes a failed thaw
rather than mistaking an empty lease slot for success.
An adapter callback that raises `CancelledError` sends an explicit error reply rather than
leaving the engine waiting for the save/read deadline.
A confirmed stage remains explicit as `staged=True` in the outcome even if later release fails;
that failure does not emit `continuation.cut.refused`.

Cut blocker checks read live reservation counts and live request/call/notice tables per channel.
They do not snapshot retained delivery history or scan acknowledged item IDs under the admission
fence. Queued unread plain messages are still allowed; unresolved push reservations are not.

Closing during capture fails the operation; a package already handed to storage is not discarded.

### Open work at the cut

A save records supported positions without ending requests or releasing children. A sleep applies
terminal dispositions before closing admission; `continuation.disposition` records each item,
and `agent.request.ended` records `suspended` rather than `closed`. These ends also appear in
`ShutdownReport.requests`. Waiting on the old handle, including a host program's `handle.future`,
raises `outrig.SessionSuspended`, an `AgentError` distinct from `SessionClosing`. A late `reply`
or `fail` raises the same exception and records the refusal. An end never changes on a later close.

- An inbound external request owed a reply ends `suspended`; the backend's `settled` receives
  that end under its durable id. Its descriptor retains the channel and id. On resume, the
  backend redelivers it under that same id and a new delivery can answer it.
- An outbound external request waiting for its backend ends `suspended`; `withdrawn` is told
  `suspended` under its durable id. If the backend instead returns a reply or failure it already
  recorded, that outcome wins; an accepted result not collected is preserved, not suspended.
  Outstanding requests retain their channel, reference and state for registry reattachment.
  Resume never reposts them; a later owner settlement arrives by the saved id.
- External unread messages carry ids and positions, not bodies. The backend redelivers them.
  The primary's unread `user` messages instead carry their bodies and delivery ids, since the
  host authored them. Resume queues them in order, so `pending()` and `receive()` see them again.
- A local child must be idle with no unread or taken request. A busy child or open request refuses
  the cut with its ids. Eligible children are released at sleep and left resident at save.
  Limit-reached children with nothing open are eligible too: their requests already ended `limit`,
  never `suspended`. Their records retain spent count, limit and the request the limit ended.
  A root request the owner holds can end `suspended`, but its local handle is not reattached.
- Accepted results not collected by their handles are copied within the message bound. Resume
  exposes their JSON values under `runtime.continuation.restored[request_id]`; it does not restore
  their futures or recreate application objects. Request ids are string keys in that mapping.
  Dropping an unawaited handle does not discard its serialized result. Each value and the aggregate
  snapshot must fit the message bound; a cut refuses rather than truncating obligations. Collect
  results or read queued messages to make room.

Only the selected root's history is resumed. Other child histories travel as records, not live
agents or a reconstructed tree. Local request bodies never reached the host, so their bounded
event previews cannot reconstruct that tree. The manifest and reset notice name this limitation,
released children, preserved results, outstanding obligations and uncertain effects. Executions
still running at a sleep are recorded `unknown`; a save still refuses running executions.

Suspension and child release are irreversible cut effects, not storage transactions. Staging or
publication can fail after some effects occurred; cancellation does not undo them either.
`continue_sleep()` releases the pause but does not revive ended handles or released children.
The owner must reconcile those effects even when no recoverable checkpoint was acknowledged.

## Agent TODO lists

`runtime.plans` records the owning agent's intent, not verified progress. A child starts with no
lists; the host retains each agent's records after release. For the full model, operations, and
bounds, use `help(runtime.plans)` or the [Python reference](../reference/python.md#agent-plans).

```python
import outrig

migration = await runtime.plans.create("migration", id="migration", items=["scan", "patch"])
scan, patch = migration.items
await migration.update(scan.id, status="completed")
await migration.update(patch.id, status="blocked", reason="needs the staging token")
report = await migration.add(outrig.Item(
    "write the report",
    expected=[outrig.ExpectedOutput("review findings", "reports/findings.md")],
))
await migration.update(report.id, status="completed", reported=[
    outrig.ReportedOutput("reports/findings.md", expected=0),
])
current = runtime.plans.view()
await migration.archive()
assert runtime.plans["migration"].state == "archived"
```

A list has its own revision. `view()` returns immutable active-list snapshots and an agent-wide
write revision, not the roster sequence. Reads use the last host-acknowledged copy without a host
call. All writes are awaited, validated on both sides, and refused atomically with `ValueError`.
Concurrent writes from the same kernel are serialized. Previously read snapshots do not change.
`create` returns a live list handle; `add` and `update` return immutable items with their assigned
ids and revision; `remove` and `archive` return the resulting immutable list snapshot.

Items are identified only by id, never by text. Statuses are `pending`, `in_progress`, `completed`,
`blocked`, and `cancelled`; the last two need a reason. Any transition is allowed, including
reopening an item, and more than one item can be in progress. Finishing every item does not archive
its list. Archival is permanent and read-only; list ids and removed item ids are never reused.
There is no whole-list replacement.

Criteria and outputs are inert text. An expected output describes a deliverable and optionally its
location; a reported output names a location and optionally a note and the zero-based expected
output index it answers. OutRig never opens or verifies a location or checks a criterion.
Completing an item settles no request.

Every model call carries a projection of the agent's active lists, even after their creation
turns leave the history window. The host publishes it with each accepted write under retained
key `planner/lists`; there is no refresh call. It labels the lists as the agent's own record at
a revision, not instructions, subordinate to the user and the agent's instructions. A child
carries only its own lists. No active lists means no block; archiving the last active list sends
an ending notice. If a later history selection exposes an older projection without that notice,
OutRig carries the same ending again so archived intent cannot become current.

The projection targets 2 KiB of UTF-8 text. List ids and titles and every `in_progress` or
`blocked` item's id, text, reason, and expected outputs stay whole. Optional detail is removed
in a fixed order: oldest completed items, oldest cancelled items, pending expected outputs,
then pending items from the tail. Each list retains completed/cancelled counts. An omission
line counts removed detail and points to `runtime.plans.view()` for the full record, including
descriptions, criteria, and reported outputs.

The target is soft: mandatory declarations can exceed it and the ordinary retained-block caps.
Projection size never refuses a plan write. If the resulting prompt fits no model candidate,
the round ends with a prompt-overflow diagnostic naming `planner/lists`; mandatory intent is not
silently dropped to make a model call fit.

A parent reads `child.plans`, or `reviewer.plans` on an agent-class instance, synchronously.
It reads the immutable copy last acknowledged to the child's kernel in the shared interpreter,
not the host's latest record: no host request, child message or child round. This deliberately
reveals intended work before any reply says so. The snapshot has `agent`, `lifecycle`, `revision`
(the agent-wide write counter), and `lists`, including archived lists. It survives release with
that last revision and lifecycle `released`; open items stay open. Before an instance launches,
its snapshot is empty and its agent id is `None`. The lifecycle is what the host last told the
interpreter, read separately from the acknowledged declarations.

The Rust owner reads `Session::plans()` for every agent with lists, released agents included,
or `Session::plan(agent)` for one known agent (empty if it has no lists, `None` if unknown).
These copy the host's record under the roster's lock, with no interpreter request or event
subscription. A primary's lifecycle is absent, as in the roster. These are not an atomic read
of the roster and the plans together. A Python host program has no plan read yet.

Every accepted write publishes `plan.changed` with the entire bounded list, its revision and the
agent-wide counter. A refused write publishes nothing. A subscriber that missed events can
rebuild its lists from `Session::plans()`. The shutdown report's `plans` has each agent's lists,
last revisions, and item counts by declared status; lifecycle never rewrites those statuses.

## Saving an owner-controlled session

A host program that owns `outrig.Session(storage=adapter)` provides `stage(identity, package)`,
`read(identity)`, `publish(checkpoint, package)`, and `acknowledged(checkpoint)`. `publish` returns
`True` only for durable acknowledgement, `False` for refusal, or `{"status": "failed", "cause":
"..."}` for definite failure; an exception or lost answer is uncertain until the owner queries
by checkpoint identity. The adapter enforces monotonic publication along a session's checkpoint
sequence and resumed lineage; the owner fences sibling sessions. A staged package remains
recoverable after refusal, failure, or uncertainty.

`await session.save(prepare=False)` stages the standing designation and returns a mapping with
`status`, `checkpoint`, `staged` and `publishing`, plus a `.publication` future for the adapter's
later answer when `publishing` is true. A cut that staged and then failed to release keeps
`staged=True` and its checkpoint for recovery, but was never handed to the adapter: its
`publishing` is false and `.publication` is `None`.
The pause releases before publication, so the owner can continue driving rounds. Three saves
asked for during one staging operation share its checkpoint; at most two packages may be staged
or publishing at once. `prepare=True` asks the agent for a designation round first.

`await session.sleep(...)` uses the same cut but holds its pause through publication. On durable
acknowledgement it closes admission, stops resources and returns `checkpoint`, `publication`, and
`report` separately. If publication fails or its answer is lost, it returns `state="paused"`;
`continue_sleep()` releases the pause without rolling back preparation, suspension or child
release, `save()` releases and retries, and exiting the context forces a stop. The report's
`continuation` names the last committed checkpoint, changed or unverified designated paths and work
a resume would not know,
or `None` without an acknowledged save. Its `publications` list names uploads pending at
close and what was known by the drain deadline. The event stream is diagnostic, never a
substitute for the adapter's acknowledgment.

## Resuming a checkpoint

`SessionBuilder::resume(source, reconciliation)` starts a new session from a package or a
checkpoint identity. An identity is read through the owner's storage adapter and verified against
its digest. This is not interpreter restart or source replay: old variables, tasks, clients,
sockets and proxies do not survive. A prompt-only restart remains an ordinary new session, not a
resume.

The owner supplies application code, facilities, channels, services and workspace mounts again.
OutRig provisions those resources afresh. Current application code is trusted even when its
identity differs from the saved one; the notice reports both identities. A changed identity alone
is not a compatibility error. Invalid package/history formats, missing required history or code,
and actual provisioning or construction failures still fail the start.

A service can declare its durable identity in `ServiceDescription.extras["identity"]`. Without
one, the saved association fingerprints its described interface, not its process or credentials;
identical interfaces do not prove identical remote implementations.

Only explicitly designated files and directories are restored, through the current owner's
mounts, before the interpreter starts. Saved host paths confer no authority. Existing identical
files are left alone; differing files keep their current bytes and are named in the notice.
`ResumeOptions::overwrite` explicitly permits replacing designated files. Neither choice rolls
back undesignated files or external effects. Restoration errors name paths already written;
completed writes are not undone.

Copied data is available in the read-only `runtime.continuation.restored` mapping, by designated
name; accepted results not collected are available by request id. Neither is injected as globals.
Nested values are ordinary JSON data, not recreated application objects.
`runtime.continuation.manifest` holds the saved manifest and the resume/reconciliation
records, including entries omitted from the bounded notice. The saved root's history is imported;
other agents' histories are records, not recreated live agents.

The first round opens on a reset-and-reconciliation notice, which becomes part of its history.
It names restored and omitted state, conflicts, lost bindings and changed services, outstanding
obligations and uncertain effects. Every old variable and live handle is gone; undesignated state
was never promised. The notice is bounded to 16 KiB and counts entries left out. A short preamble
pointer directs later calls to that first opening rather than repeating it.

`Reconciliation` carries the owner's authoritative newer facts, each naming its source:
answered requests (including the answer when known), consumed messages, effects identified by
saved tickets, and notes. Facts are information and registry reconciliation, never instructions to
repost requests or replay actions. An uncertain upload remains uncertain until the owner's records
settle it. External channel positions await backend redelivery under saved delivery IDs; only
actual queued arrivals count toward `pending()`. A restored outstanding request can receive a
settlement without sending the request again.

The model-request spent count continues from the save, with the saved limit unless the owner
supplies a new one. Sticky alias selection is restored by member name, not index; when the member
is unavailable the head is selected and the fallback is reported. `Session::resumed()` exposes
the restoration outcome to Rust owners. For a root constructed after session entry, its notice and
outcome are finalized with the owner's model and facilities; the runtime manifest's initial resume
record remains a snapshot of startup.

A saved unread delivery is a gap in the channel's consumed and acknowledged prefixes, even when
newer deliveries are received first. Sparse per-item receipts preserve that newer progress without
claiming the gap was consumed. A later save/resume keeps both the gap and those receipts.
Receipt history is retained for deduplication independently of the unread-window bound. Prefix
bookkeeping uses ordered indexes; complete receipt vectors are built for snapshots and cuts, not
for every consumption or acknowledgment.

A restored outbound request cannot be settled until its fresh holder has installed the restored
handles. Earlier attempts receive a retryable not-ready refusal; no reply is accepted and dropped.
After settlement, save and sleep refuse a cut while the restored result is unobserved. Reading
`runtime.continuation.restored[request_id]` observes it; designate the value if it must survive
another
save. This refusal does not reopen the already-settled request. Releasing its holder instead records
an explicit `released_unobserved` disposition, preserving the known terminal outcome and backend
reference, and removes the released kernel's observation obligation. Replacement roots receive no
old handles or phantom unread results. Release does not prove that a remote effect was undone; query
the backend reference rather than resending an operation. A no-primary resume likewise refuses
save and sleep until the required saved root is successfully constructed, including after a rejected
constructor. After releasing its last root, construct a replacement before saving or sleeping.
It never stages an empty history in place of the required conversation.

The reset notice accompanies the current round's duties: fresh message announcements, preparation,
sleep and consultation instructions are not replaced by it. If required instructions cannot fit,
the round fails explicitly rather than treating an uninstructed reply as completed preparation.

Degraded checkpoints made by earlier code can record unfinished calls only in the `uncontrolled`
list. A resume carries these into historical uncertainty for subsequent saves, with their original
checkpoint and diagnostic. Other old writer observations are kept separately; they do not assert
that those writers exist in the new interpreter. No ticket association is invented for a legacy
record that did not name one.

Checkpoint JSON writes `resumed_from` as `null` or a nearest-parent-first array of scalar checkpoint
identities, rather than recursively nesting checkpoints. Package readers also accept the previous
nested form and preserve embedded package representations for digest verification. Older readers
that only accept nested
ancestry cannot read newly written nonempty ancestry. The Rust linked representation is unchanged.

The Python owner accepts `outrig.Session(resume=checkpoint_or_package, reconciliation=...)`.
The CLI uses the same builder with `outrig run-new --resume <checkpoint-directory>` and empty
reconciliation. An invalid checkpoint directory fails preflight before a container starts.
