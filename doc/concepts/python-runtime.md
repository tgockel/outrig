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
session ends, and no later session restores those live values. A
[continuation](continuation.md) restores history and explicitly selected data, not the kernel.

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

### External channels

The built-in `user` channel is one external channel, not the only way a session's owner can
communicate. A Rust owner registers a `ChannelDefinition` and a `ChannelBackend` before startup.
A channel carries messages and obligations; unlike a [service](hosted-objects.md#services), it
is not an object whose methods execute host calls synchronously.

An owner-constructed root is given a channel through its `facilities=` mapping. It appears in
`runtime.channels` under its declared channel name and is also accessible through `outrig.bindings`
under its facilities mapping key. It is omitted from the descriptive `runtime.facilities` view. One
agent holds it at a time; children do not inherit it. The built-in user channel belongs to the
primary, and a `no_primary` session has none. The Rust owner pushes deliveries through
`Session::channel(name)`; a Python host program cannot register a backend of its own yet.

- **Plain:** `receive()` returns a delivery and `send(body)` sends a message in the other
  direction. Neither owes a reply. Receiving removes an item from the unread window; it does not
  prove the agent acted on it.
- **Inbound request:** `receive()` returns a request delivery. Its holder owes `reply(value)` or
  `fail(message)`, once. Unread and taken requests both count against the channel's bound.
- **Outbound request:** `request(body)` returns a handle immediately. Await it for the backend's
  answer, or use `runtime.wait` without cancelling it. `handle.cancel()` asks for withdrawal;
  cancelling an await only stops that wait. The backend can answer with a result it already
  recorded instead of claiming the request was withdrawn.

A plain channel's wake policy is `Wake` (interrupt `runtime.wait`, announce the arrival, and open
a round for a holder at rest), `Announce` (announce and open a round, but interrupt no wait), or
`Silent` (the holder polls). Inbound requests always announce and open a round; their policy
only decides whether to interrupt a wait. A model hears counts and channel names, not bodies,
until its Python receives them. A round ending is not task completion: a request can still be
owed or a background task still run. The owner's [stop and roster reads](../usage/embedding.md)
report idle and outstanding work independently of commentary and event delivery.

### Accepted, refused and uncertain

A plain `send` returns an item id only after the far end accepts it. **Accepted** means taken by
the backend, not read by a person or completed as an application task. A local refusal raises
`outrig.SendRefused` before dispatch; a backend that says it did not take the item raises
`outrig.SendNotAccepted`. A missing or ambiguous answer raises `outrig.SendUncertain`, carrying
`item`. OutRig asks the backend to resolve uncertainty once before reporting it; the agent can
ask again with `await channel.resolve(error.item)`. Resolution queries the existing item; it
never sends its body again. Resending while uncertain can duplicate an effect.

An outbound request similarly has a send outcome before its eventual reply. Its handle's
`sending`, `waiting`, or `uncertain` status is not the answer. Sending ends neither the execution
nor the round. A timeout on a backend call stops the wait, not necessarily the external work;
closing a session does not prove an accepted effect was undone. The
[continuation rules](continuation.md#open-work-at-the-cut) describe durable ids and outstanding
requests across a save, sleep and resume.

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

Dataclasses used by a submission or request channel are bound in the child under their class
names, even when imported under aliases. Those names must be valid Python identifiers, not
keywords, `runtime`, `asyncio`, or names beginning with `__`. Invalid names raise `TypeError`
naming the class before anything is sent. Decorated functions check them at declaration time;
methods on `outrig.Agent` subclasses check them when an instance is constructed.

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
ended with `content_filter` or `refusal`, or an HTTP 400 naming its content policy, sent once more
without the turn's results and refused again. Sent again, it would be refused the same way, so the
engine opens no round, the warning included, until the requests the child holds change -- one
arrives, or one ends. Its requests stay open meanwhile, for their senders to cancel or to wait on.
Taking a request in the refused round, or being given a submission for it, is no change.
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

### Keeping one child across calls

Use `@outrig.agent(persistent=True)` to keep one child per declaration per calling agent. Calls
still return handles immediately, but run in order on that child's submission queue, including
calls made through `asyncio.gather`. Each call rebinds the arguments; other variables and the
child's history remain. `validate=` and `model=` work as above. A failed or cancelled call does
not release the child or undo its changes.

```python
@outrig.agent(persistent=True)
async def city_fact(city: str) -> str:
    """Give one short, verified fact about the city bound as `city`."""

async with city_fact:
    facts = await asyncio.gather(*(city_fact(c) for c in ["Boston", "Chicago", "Seattle"]))
```

The first call launches the child; exiting `async with` releases it, including on an exception.
You can instead use `await city_fact.release()`. Release ends outstanding calls with
`AgentReleased`; the next call after release starts a fresh child. Repeated releases are safe,
and cancelling a release waiter does not stop release. Overlapping scopes share the child, not
independent leases: the first exit releases it for every scope.

An idle resident still counts against `children-max`. It is never evicted or replaced silently;
release it when done. Dropping the declaration does not release it, but closing its parent or
session always does. `requests-max` bounds unsettled calls on the child. `persistent` accepts
only a bool, not a pool size, and is not an option on agent-class methods.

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

Construction completes before attachment. `__init__` must call `super().__init__`; after it
returns, OutRig calls `__outrig_attach__`, checks the inputs and facilities, and composes the
instructions. A failing constructor or hook launches no child for that instance. A nested agent
already constructed is independent: a later outer failure does not release it automatically.

A successful construction launches its child in the background, whose first round is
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

An owner-constructed root is built in its own kernel from provisioned application code. Its
`self` is that local instance; the owner holds a Rust handle, never the object. A constructor
argument may be JSON data or a named session facility. `ConstructSpec::alias("task")` additionally
binds the constructor argument named `task` as a global: if stored as `self._task`, then
`task is self._task`. There is no automatic alias, and it adds no authority.
This differs from a Python host program's instance, which stays on the host.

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

A service is a host object called by value, JSON in and JSON out. An MCP service adds exact tool
names, structured MCP results and dispatch-state errors. Both are callable facilities, not message
channels. See [Hosted Objects -> Services](hosted-objects.md#services) and
[MCP services](mcp-servers.md#in-a-session-mcp-services).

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

`runtime.continuation.designate(paths=..., data=...)` selects files and copied data, not live
variables. Selection is session-wide; nothing is captured by scanning the workspace. See
[Continuation](continuation.md#selecting-state-for-recovery) for designation and preparation.

### Taking a selected-state cut

A cut pauses new work, checks writers and captures selected bytes alongside history. Staging is
not publication. See [Taking a selected-state cut](continuation.md#taking-a-selected-state-cut).

### Open work at the cut

Save and sleep give requests explicit dispositions; a resume does not replay them or revive local
child handles. See [Open work at the cut](continuation.md#open-work-at-the-cut).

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

The owner supplies storage. Save continues after the cut; sleep waits for durable publication
before closing. A failed sleep can leave the session paused. See
[Saving an owner-controlled session](continuation.md#saving-an-owner-controlled-session).

## Resuming a checkpoint

Resume creates fresh resources and opens on a reset-and-reconciliation notice, not a replay of
old Python. Read restored data through `runtime.continuation.restored`, and the full recovery
record through `runtime.continuation.manifest`. See
[Resuming a checkpoint](continuation.md#resuming-a-checkpoint), including `run-new --resume`.
