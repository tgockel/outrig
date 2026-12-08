# Lifecycle

How a session ends, and what its owner can rely on when it stops one. The owner is the Rust
program holding the session through the API in `embedding.md` -- `run-new`, an embedder, or the
engine acting for a host program that `outrig run-new <script.py>` supervises (`0003-29`), whose
agents are a third party: model-driven work in the container that is not the program's own code.
This page is the sequence that runs when the owner stops, what it does to each thing still
running at that moment, and the report the owner reads afterwards.

**Decided in planning (2026-09-30).** The owner stops a session with two calls,
`close_admission()` and `shutdown(deadline)`, and neither needs anything from the agent. `0003-19`
builds both for what exists today -- executions, the interpreter, the container -- and every later
task that adds something that can still be running at close adds its row to the close table below
and tests it. Nothing here resumes a session: a session that stops stays stopped, and nothing it
ran is run again.

## Three things end separately

| what               | ends when                                       | does not mean             |
|--------------------|-------------------------------------------------|---------------------------|
| a round            | the model yields, or a limit stops it           | Python stopped; work done |
| an execution       | it has an outcome: `ok`, `error`, or `unknown`  | the round is over         |
| an embedder's task | the embedder says so, after the shutdown report | an execution succeeded    |
| a host program     | its process exits                               | its sessions stopped      |

A round ending means only that the model yielded, by itself or because a limit stopped it. Python
it started may still be running -- a background task the agent kept a reference to keeps going
after the round (`execution-and-rounds.md`) -- and an embedder's task is not finished because a
round was. An embedder that took a reply as completion would release its task while its agent's
code still ran. The shutdown report is the first point at which the owner knows that nothing the
session started is still running, so that is where an embedder decides its task is done. A host
program's exit ends its process and nothing else: the engine shuts down the sessions it left open
and prints their reports, since the program can no longer read them (`0003-29`).

## Admission

**Admission** is the gate for all new work: a boundary request -- a hosted call
(`hosted-objects.md`) -- on its way to its target, an execution, and a child's launch. While it is
open, new work starts. Once it closes, a boundary request the owner has not forwarded to its
binding is refused, a submission is refused rather than run, and a child launch fails at once.

The owner's single `close_admission()` is one state change in Rust, and it returns at once. That
change closes Rust's gate and stops the relay forwarding to every binding, together, so no request
is admitted by one and not the other. The bindings learn of the close afterward:

- **Rust's gate**, one per session, decides executions and child launches.
- **The relay** orders boundary requests against the close. A request never passes through Rust's
  gate, and the relay is the last point the owner holds it. A request the relay had not forwarded
  when it stopped -- one in its queue, or one that arrives later -- is refused in Rust and reaches
  no binding. One it had forwarded belongs to the drain: the owner cannot take it back, its binding
  may read it and invoke its target after `close_admission()` has returned, the drain waits for it,
  and its outcome is the one the binding reports (`0003-22`).
- **Each serving process's closed flag** -- the bindings process's, and a live object's serving
  module's in the host program (`0003-36`) -- is installed asynchronously. The relay enqueues a
  control line behind the frames it had forwarded, without waiting -- a binding that has stopped
  reading, with a full pipe, does not delay the close -- and the binding sets its flag when it reads
  the line. From then on it refuses a request, with admission closed as the reason, and cancels
  one it had read but not started, waiting for the serialize lock. Until the binding observes the
  flag a forwarded request may start, and then it drains; so the cancellation of a waiting call is
  relative to the binding observing its flag, not to the close returning. The flag only makes a
  refusal faster than running the call would be, and nothing the owner relies on depends on when a
  binding reads the line.

A call waiting at the close for a free connection -- every connection in its kernel's pool for the
binding has a call in flight (`0003-17`) -- has not been sent. It is woken with the closing error
and recorded `cancelled`; the host never saw it, so the interpreter reports it.

The agent sees a refused call as an exception raised in its own code. The exception reports the
refusal; it does not enforce it. Agent code can catch any exception, so enforcement is the gate's,
the relay's and the flag's: a call refused there never reaches its target, whatever the code does
next.

**Closing admission is the owner's act, not a request.** `close_admission()` is not a boundary
request, and nothing the agent can reach decides it. It changes the session's state and returns at
once. So the owner can always stop without the agent's cooperation: nothing the agent does -- a
hosted call that never returns, an execution that never yields -- can delay the close.

The continuation tasks appended on 2026-10-28 add a pause beside this gate, with a path back to
idle, for the cut a save or a sleep takes; the close stays one-way, and `0003-62` records the change
(`continuation.md`, "The pause and the cut").

There is no agent-side counterpart. Agent code cannot end its own session through any OutRig API;
`embedding.md` describes how an embedder whose agent should be able to say it is done builds that
from a hosted client, and why neither side then waits on the other.

## Closing a session

`shutdown(deadline)` closes admission if the owner has not, then runs four steps:

```text
closing      admission closed: Rust's gate shut and the relay's forwarding stopped, in one
               step; a control line enqueued to each binding
             hosted calls the relay had not forwarded refused in Rust; a call waiting for
               a free connection woken with the closing error
             child work and unanswered requests cancelled, and every waiter on them
               settled with a documented error; a result or reply already validated
               stays settled; an agent instance still launching never becomes ready
draining     forwarded hosted calls and running executions continue, until they finish
               or the deadline passes; a binding that reads its control line refuses what
               it reads after it and cancels what it had read but not started
terminating  every kernel interrupted
             the bindings process's group sent SIGTERM, then SIGKILL
             a live call still running in a host program left to it, sealed `unknown`
             the container stopped
reported     the ShutdownReport returned to the owner
```

For a host program the same sequence is R6's cooperative-then-forced shutdown: closing and
draining are the cooperative window, bounded by the drain deadline the program chose, and
terminating is the forced step for everything the engine owns. What the engine does not own is
the program's own threads: a live object's call still running at terminating is sealed `unknown`
with the reason that it was still running, the report reads not proven stopped, and the program's
session exit raises `ShutdownException` (`0003-36`). The program itself is signaled only through
R6's escalation of one that does not respond ("The host program", below).

The session's state, as its events report it (`embedding.md`), is *closing* from
`close_admission()` through terminating, and *reported* once the report exists.

**Closing** settles everything the owner still holds. A call the relay had not forwarded is refused
there and never reaches its binding, and one waiting for a free connection is woken with the closing
error. A call the relay had forwarded is its binding's to finish: the binding refuses it if it reads
it after its flag, cancels it if it was still waiting for the serialize lock when the binding
observed the flag, and otherwise runs it -- so a forwarded call can start after `close_admission()`
has returned, and the drain waits for it. A child's work is cancelled: its round makes no further
model call, and a request it had not answered is cancelled with it. Every caller waiting on
something cancelled or refused here is woken with an error that says the session is closing, so
nothing is left waiting. A request open at a sleep's cut has ended `suspended` before this close
reaches it, so the close settles nothing it should have recorded (`0003-65`; `continuation.md`,
"Open work at the cut"). Its handle or late `reply`/`fail` raises `outrig.SessionSuspended`, an
`AgentError` distinct from `SessionClosing`, and the late answer is refused and evented.
`ShutdownReport.requests` retains the `suspended` end even though it preceded admission closing.
Eligible idle or limit-reached children are released at the cut, before the close; busy local
children or children holding requests refuse the cut instead. Other child histories are records,
not reconstructed agents on resume.

A sleep's dispositions are irreversible even if staging or publication fails or is cancelled.
Releasing its pause with `continue_sleep()` does not revive handles or released children. The
owner must reconcile effects already applied; neither an unacknowledged checkpoint nor a later
ordinary close rolls them back. Open built-in owner questions (`__questions`) refuse the cut,
since their answer contracts cannot be reattached by durable id.

A child's waiters are all settled alike: an `await` on its handle, a `runtime.wait` or
`asyncio.wait` over it, and a second await of the same handle each raise the same documented
error, whose name is `0003-30`'s. No partial or unvalidated result is returned as a success. A
child whose result was validated before the close stays settled with it, because a settled result
does not change (`work.md`).

**Draining** gives what is already running time to finish: hosted calls the relay had forwarded
-- running, or still to be read by their binding -- and executions already running. Neither is
interrupted before the deadline, because a call allowed to
return has a known outcome and a call cut off does not. Background tasks are not waited for as
such: a hosted call one of them is making drains like any other, and the task itself is
interrupted with its kernel. The drain ends when nothing it waits for is left, or at the deadline.
The deadline is the owner's argument to `shutdown`; its default is `0003-19`'s design fork.

**Terminating** stops what is left, starting with the step agent code can respond to. Kernels are
interrupted first, so code still running can run its `finally` blocks and an execution can end with
`error` rather than `unknown`, and given a second, which hosted calls drain through too: a call
whose callback the interrupt answers ends then. Then the bindings process's group gets SIGTERM, and
SIGKILL after a grace period, which ends a call still running on the host and every program it
started -- a git process, a hook, a credential helper. A program that left the group -- a child the
library forked that called `setsid` -- outlives it and can hold the process's output open, so the
shutdown waits five seconds for that output to close and then takes the process as gone: a call it
was serving is `unknown`, and nothing the process writes later is recorded. Last the container is
stopped, which ends the interpreter and whatever an interrupt could not reach: native code holding
the GIL, which `runtime-protection.md` names as the case no interrupt can end, and processes the
agent started in the container.

`shutdown` returns a bounded time after the deadline. SIGKILL cannot be caught or ignored, and a
container stop is an engine call with its own grace and its own time limit. A process that still
does not exit -- one in uninterruptible sleep, say -- is what makes a report say the session is not
proven stopped.

## The close table

What closing does to each resource: one row per resource, each added by the task that introduces
the resource and covered by that task's tests, and written as a list because the rows are too wide
for a table. For each state the resource can be in at close: the outcome, whether the target --
the host object a call was aimed at -- was invoked, and what is then known about effects outside
the session.

**A reversible continuation cut** (`0003-62`)

- *Pause in progress.* Superseded by the terminal close. Held boundary requests are refused
  with the closing reason. No releasing control line is sent; the closing line wakes serving
  requests with the closing reason. No path returns from `closing` to `idle`.
- *Barrier or capture in progress.* Abandoned; the operation reports `failed`, naming the close.
  Completed preparation turns, file writes, and designations remain; nothing is rolled back.
- *Package staged.* Kept: closing discards no package already handed to storage. Staging alone
  does not establish publication or durable acknowledgement.

**Checkpoint publication and sleep** (`0003-63`)

- *A save publishes when admission closes.* The immutable staged package survives; publication
  is awaited only until the drain deadline. Without an answer by then the publication is
  `uncertain`, not `committed`; `session.report.publications` carries its identity, and a
  proven stop has verdict `stopped_with_unknown`. The owner can query the adapter by identity.
- *A sleep waits for acknowledgement when the owner forces a stop.* The close is terminal,
  not a successful sleep. The staged package survives, and the shutdown report's
  `continuation` names the last acknowledged save and what a resume from it would not know.
- *A sleep's publication fails or is uncertain.* The session remains paused with writer holds;
  its owner explicitly continues for another save or stops, without calling this a rollback.

**Executions** (`0003-19`)

- *Running.* Outcome: continues until the drain ends, then its kernel is interrupted, and the
  container stop ends whatever the interrupt could not; `ok` or `error` if its result arrived,
  `unknown` if not. Invoked: not a boundary request. Effects: what it did stands; each hosted call
  it made has a row of its own.
- *Submitted after the close.* Outcome: refused. Invoked: no. Effects: none.

**The interpreter and the container** (`0003-19`)

- *Running.* Outcome: every kernel is interrupted, then the container is stopped, which ends the
  interpreter with it; a failed stop makes the report say not proven stopped. Invoked: not a
  boundary request. Effects: what the session's processes wrote to the workspace stands.

**The bindings process** (`0003-20`)

- *Idle, or serving a call.* Outcome: after the drain the process group gets SIGTERM, then SIGKILL
  after a grace period; the bindings count as stopped once the process has been reaped and no
  process is left in its group. One not reaped soon after SIGKILL -- a thread stuck in I/O that
  SIGKILL cannot interrupt -- is not proven stopped, and the shutdown goes on to the container.
  Invoked: not itself a call; a call it was serving is a row below. Effects: whatever its calls
  did stands.

**Hosted calls and callbacks** (`0003-22`)

- *Waiting for a free connection* -- in the container, because every connection in its kernel's
  pool for the binding has a call in flight (`0003-17`). Its calling thread waits on the pool's
  condition variable, where the interpreter's reader thread can wake it. It was never sent, so
  the host has no record of it and the interpreter reports it. Outcome: woken with the closing error
  and recorded `cancelled`, with the close as the reason. Invoked: no. Effects: none possible.
- *Queued in the relay, or made after the close* -- not forwarded when the relay stopped, so refused
  in Rust and never seen by its binding; once the close has reached the interpreter, a call made
  after it is refused there, before it is sent. Outcome: `refused`, the reason admission closed; the
  caller gets the closing error, an `outrig.Closed`. Invoked: no. Effects: none possible.
  Bookkeeping -- fetching a root, listing a proxy's methods, releasing a reference -- is not
  refused: a call the binding was forwarded may need it to finish.
- *Forwarded, not yet read by its binding* -- in the pipe ahead of the control line, which cannot
  overtake it, so its binding reads it before its flag and runs it, after the close has
  returned: it is then a running call, below. The owner cannot take it back, so it belongs to the
  drain. Outcome: `returned` or `raised`; `unknown` when the binding's group is killed before it
  reports. Invoked: as the outcome says, and `unknown` leaves it open. Effects: as for a running
  call. After the close the relay forwards only bookkeeping and replies to callbacks, so the flag
  decides only a frame whose label claimed bookkeeping and whose request is not: the binding
  refuses it, admission closed, its target not invoked. A frame its connection's close leaves
  unread ends `cancelled`, `disconnected`, its target not invoked.
- *Waiting for the serialize lock* -- read before the binding observed its flag, in a binding
  declared `serialize = true`, behind the call the binding is running (`hosted-objects.md`,
  `0003-17`). A binding without that setting invokes a request's target on its connection's
  thread as soon as it reads it, so it has no such state. Outcome: `cancelled`, with the close as
  the reason, if it is still waiting when the binding observes its flag. The binding reads its
  control line on its own schedule, so a waiter the lock reaches first starts and is then a
  running call. Invoked: no, when cancelled. Effects: none, when cancelled.
- *Running* -- its target invoked. Outcome: it drains; `returned`, or `raised` with the
  exception's type, if it returns in time, and `unknown` if its binding's group is killed first.
  Invoked: yes. Effects: known only if it returned or raised. A call cut off may have finished its
  effect somewhere the session cannot see, so it is `unknown`, never reported as having failed.
- *Making a callback* -- the running call has called back into agent code in the container
  (`hosted-objects.md`); the callback runs on the thread that made the call -- the kernel's own,
  or a `to_thread` worker -- and a coroutine function is never one, refused before the call is
  sent (`0003-23`). Outcome: the callback is part of a call allowed to finish, so it runs during
  the drain. At terminating, the interrupt lands in a callback looping on the primary's thread,
  which answers the outer call with it, so that call ends `raised` within the interrupt's grace;
  nothing interrupts a callback looping on a worker or on a child's kernel, so its outer call ends
  with its binding, `unknown`, and the container stop ends the callback. Invoked: yes, the outer
  call's target. Effects: as for a running call.

**Advisory assessments** (`0003-60`)

- *Reading facts when admission closes.* Facts already read remain; each loop query, hook or
  process-group probe still waiting returns `Unavailable`, with the close as its reason, without
  waiting for the blocked authority. Invoked: the optional hook may have run before the close;
  no model call is made by a facts-only read. Effects: facts-only reads prepare and save nothing.
- *Consultation round in progress at the close.* The owner stops waiting for its advice, which
  is discarded; the model round already opened runs on as any round does, and its next submission
  is refused after admission closes. Invoked: the model was asked once. Effects: whatever code it
  already ran stands, but the consultation neither prepares nor saves anything by itself.

**Recovery preparation** (`0003-61`)

- *Preparation round in progress at the close.* It runs on as any round does; its next
  submission is refused after admission closes. Invoked: the model was asked to prepare, and
  whatever code it already ran stands in history. Effects: no cut was taken, so nothing was
  captured by preparation; the standing selection ends with the session.

**Child work** (`0003-30`)

- *Running.* Outcome: cancelled -- the child's round makes no further model call, and a completion
  the child submitted but that was not yet accepted is not accepted now; every waiter is settled
  with the documented error, and nothing partial is returned as a success. Invoked: the child's
  own hosted calls have rows of their own. Effects: whatever those calls did stands.
- *Settled with a validated result before the close.* Outcome: stays settled with it. Invoked and
  effects: as for its calls.
- *A request waiting, or received but unanswered.* Outcome: cancelled -- the child's round makes
  no further model call, and a reply that arrives after the close is refused; the waiter is
  settled with the closing error, and a reply validated before the close stays settled, as a work
  item's result does. Invoked: the child's own hosted calls have rows of their own. Effects:
  whatever those calls did stands.

**Agent instances** (`0003-34`)

- *Launching* -- the instance was constructed and its child is not yet ready (`agent-classes.md`).
  Outcome: it never becomes ready; `ready()` and the first handle raise the closing error, and a
  request sent before readiness is a waiting request (**Child work**, above). Invoked: not a
  boundary request. Effects: what its orienting round did stands; its hosted calls have rows of
  their own.
- *Idle* -- ready, with no request waiting or unanswered. Outcome: released; its kernel ends with
  the interpreter at terminating. Invoked: not a boundary request. Effects: what its earlier
  rounds did stands; each hosted call they made has a row of its own.
- *Collected during the close* -- an instance without a kernel-side `self`, one a host program
  constructed (`0003-35`), whose last reference was dropped after admission closed, so its
  finalizer scheduled a release. Outcome: nothing further; the close has already done what the
  release would, and the collection is still recorded as `agent.instance.collected` when the
  finalizer's notice reaches the host. Invoked: no. Effects: none beyond the rows above. An
  instance whose child has it as `self` is never collected while the child lives (`0003-45`), so
  this row is never its.

**Live-object calls** (`0003-36`)

- *Running in the host program.* Outcome: it drains like a factory binding's call, `returned` or
  `raised` if it returns in time; one still running at terminating cannot be ended -- nothing the
  engine owns runs it -- so its record is sealed `unknown`, still running, `stopped` is not proven
  with a reason naming the binding and the call, and the program's session exit raises
  `ShutdownException`; an outcome the program writes afterward is discarded. If the program is
  gone, the call died with it and is `unknown`, killed. Invoked: yes. Effects: known only if it
  returned or raised.
- *Held, queued, or waiting for the serialize turn.* As a factory binding's rows above: refused or
  `cancelled`, never invoked, through the same relay and the same flag in the serving module.

**Service calls** (`0003-44`)

- *Made after the close.* Outcome: `refused`, admission closed, answered at once; the caller gets
  an `outrig.ServiceError` with that category. Invoked: no. Effects: none.
- *Received, not yet dispatched* -- its arguments being checked. Outcome: `cancelled`, with the
  reason, if an interrupt or the close's terminate reached it first; otherwise it is dispatched,
  and a row below. Invoked: no, when cancelled. Effects: none, when cancelled.
- *Running* -- its service's `call` invoked, on a task of its own. Outcome: it drains to the
  deadline; `returned` or `raised` if `call` finishes in time. At terminating, before the kernels
  are interrupted, its cancellation token is triggered, reason `closed`, and the service policy's
  grace given: a `call` that honors it ends `raised` with the category `cancelled`, or `returned`
  if it finished anyway; one still running is aborted at its next await point and reported
  `unknown`, reason `closed`. A `call` blocking a thread is abandoned without waiting on the
  thread, which runs on in the embedder's process. Invoked: yes. Effects: known only if it
  returned or raised; an `unknown` one's effects are open, and nothing calls it again.
- *Its result larger than the policy's bound.* Outcome: `refused`, result too large, after the
  service returned. Invoked: yes. Effects: whatever the service did stands.

A service has no process of its own to stop: it is the embedder's object, dropped with the
session.

**MCP services** (`0003-54`)

- *Ready, in a sidecar or a primary view.* Outcome: after the drain, its transport is closed
  (`McpClient::shutdown`, which says nothing about the server) and its container detached from the
  interceptor and stopped, before the session's container; a stop that fails makes the report not
  proven stopped. Invoked: not a call; a call it was serving is a **Service calls** row. Effects:
  what its tools did stands, and a write its container was making is cut off by the stop, which
  `mcp_services` says was proven or not.
- *Ready, in the primary.* Outcome: its transport is closed, and the server ends with the
  session's container. Invoked: not a call. Effects: as for a sidecar.
- *Paused, by a quiesce.* Outcome: its container is thawed, then as ready. Invoked: no. Effects:
  as for ready.
- *Stopped, by a quiesce.* Outcome: nothing more; its earlier stop is what `mcp_services` reports.
  Invoked: no. Effects: as its stop left them.
- *Not started* -- `unavailable`, `refused`, `misconfigured` or `unclassified`. Outcome: nothing
  to stop; `mcp_services` lists it, `not_started`. Invoked: no. Effects: none.

A call of one waiting on a cut's hold at the close is refused, admission closed, never dispatched.

**MCP calls** (`0003-56`), as the **Service calls** rows, each with its `state`:

- *Made after the close, or waiting on a cut's hold.* Outcome: `refused`, admission closed;
  `not_dispatched`. Invoked: no. Effects: none.
- *Waiting for its service to be connected again.* Outcome: no reconnect is made once admission
  closes: `refused`, admission closed, `not_dispatched`; one the terminate reaches first is
  `cancelled`, `closed`. Invoked: no. Effects: none.
- *Running.* Outcome: it drains to its deadline; `returned` or `raised` if its server answers in
  time, `response_received`. At terminating its server is sent `notifications/cancelled` and the
  call ends at once, without the grace: `unknown`, reason `closed`, `may_have_dispatched`, failure
  `canceled`, listed in `services` and in `mcp_uncertain`. Invoked: yes. Effects: open -- the
  notice asks the server to stop and proves nothing, and nothing calls it again.
- *Ended may have dispatched earlier in the session.* Outcome: as it ended; `mcp_uncertain` lists
  it, and the verdict is `stopped_with_unknown`. Effects: open.

**Root agents** (`0003-35`, `0003-46`)

- *Constructing* (`0003-46`): the owner asked, and the root's kernel has not answered. Outcome: the
  interpreter's close answers the construction `closing`, as it ends each launch -- one that ended
  after it could never start its root, since a launch the close meets is refused -- and the host
  ends its kernel, which cancels what of it awaits; a constructor blocked in a call of its own runs
  on until that call is refused by the close or ends with the container. `ready()` fails with the
  closing error, and `agent.construct.failed` is recorded with `code` `closing`. Invoked: not a
  boundary request; its hosted and service calls are, under their own rows. Effects: what `__init__`
  did in the container stands.
- *Launching, idle, working, or collected.* As the agent-instance rows above; the owner is the
  parent, and the program's handles settle with the closing error, as a Rust owner's
  `RootHandle` and `RequestHandle` do.

- *An idle local child released at the sleep cut.* Outcome: already released before `closing`,
  holding no open request for close to settle. Invoked: no new boundary request. Effects: its
  history travels as a record only. A limit-reached child follows the same rule; its old `limit`
  ends and spent-count record are preserved, with no `suspended` replacement or warning round.

**Agents at their model-request limit** (`0003-50`)

- *Idle at its limit, holding nothing* -- a child whose limit ended what it held, or the primary
  agent whose round its limit stopped. Outcome: as an idle agent; a child is released and its
  kernel ends with the interpreter at terminating, and the report lists none of its requests,
  since it holds none. Invoked: not a boundary request. Effects: what its rounds did stands.
- *Stopped at its limit with Python still running* -- a task its code left running, which the
  stop did not end. Outcome: as an execution running (**Executions**, above): it runs until the
  drain ends, then its kernel is interrupted and the container stop ends what is left. Invoked
  and effects: as for that execution and its calls.
- *A reset or a raise in flight at the close* -- the owner's, through `Session` or a root's
  handle, or a host program's `outrig.Session`. Outcome: refused, since admission has closed:
  the Rust owner's call returns the closed error and a host program's await raises
  `SessionClosing`; the count and the limit are as they were. Invoked: no. Effects: none.

**External channels** (`0003-51`)

- *An item unread in the window* -- pushed by the owner, its holder's code not yet having received
  it, or the channel held by no agent. Outcome: left where it is, never consumed: the report's
  `channels` lists it unread by the owner's item id, and the backend is never told of it.
  Invoked: no. Effects: the backend still holds it, and delivers it again as it chooses.
- *An item received, its notice not acknowledged* -- the backend's `consumed` refused or not yet
  answered. Outcome: told again through the drain, a growing pause between tries; one still not
  acknowledged when the drain ends is listed `unacknowledged`. Invoked: yes, perhaps more than
  once, which the backend takes as idempotent per item. Effects: the backend may or may not have
  recorded the position.
- *A send not yet handed to the backend* -- waiting for one of its channel's eight calls, or made
  after the close. Outcome: `refused`, and the holder's `send` raises `SessionClosing`; it is
  listed in the report's `sends`. Invoked: no. Effects: none.
- *A send the backend holds.* Outcome: it drains: the backend's answer, if it comes within the
  channel's call timeout and the drain -- `accepted`, `not_accepted`, or `uncertain` -- and
  `uncertain` when either runs out first, its call dropped. Listed in the report's `sends`; an
  `uncertain` one makes the verdict `stopped_with_unknown`. Invoked: yes. Effects: an
  `uncertain` item may have been taken, which only the backend can say.
- *A push during or after the close.* Outcome: refused `closed`, the session closing; nothing is
  queued. Invoked: no. Effects: none.

A backend has no process of its own to stop: it is the embedder's object, dropped with the
session.

**Requests on external channels** (`0003-52`)

- *A request ended at a sleep cut.* Outcome: `suspended`, applied and evented before `closing`;
  the report retains that end. An inbound backend's `settled` or an outbound backend's `withdrawn`
  was told `suspended` under the durable id, not cancelled. If the outbound backend had already
  recorded a reply or failure, that outcome won instead. Invoked: the cut's backend notification,
  not another close settlement. Effects: the backend still owns an outstanding request; resume
  reattaches its identity, never the old handle or proxy. The old handle or delivery raises
  `SessionSuspended`; a late answer is refused with `ended: suspended` and changes nothing.

The following rows describe ordinary close for positions not already ended at a sleep cut.

- *An inbound request waiting unread, or received and unanswered.* Outcome: ended `closed` as the
  interpreter's close ends every request: an unread one leaves the window, and a received one's
  `reply` or `fail` then raises `outrig.RequestEnded`; the backend's `settled` is told `closed`
  within the drain, and the request is listed in the report's `requests` as its holder's and in
  its channel's `requests`, `acknowledged` once the backend answered. Invoked: yes, `settled`.
  Effects: the backend's record of the request moves to closed.
- *An inbound request waiting on a channel no agent holds.* Outcome: ended `closed` the same way,
  told the backend the same way, and listed in its channel's `requests` alone: it was never an
  agent's. Invoked: yes, `settled`. Effects: as above.
- *An outbound request outstanding* -- its send unanswered, waiting for the backend's settlement,
  or `uncertain`. Outcome: its handle raises `outrig.SessionClosing`, and the backend's
  `withdrawn` is called with `released` within the drain -- for one whose send was still
  unanswered, once the send is answered and only if the backend took it; for one its code
  cancelled already, not at all, that withdrawal standing for this one -- listed in its channel's
  `requests`, `acknowledged` once the backend answered the withdrawal. Invoked: yes, `withdrawn`,
  once per request. Effects: what a withdrawal does at the request's peer is the backend's; the
  handle has ended and its answer changes nothing.
- *A settlement notice the backend has not acknowledged.* Outcome: told again through the drain,
  in order with the channel's consumed notices, a growing pause between tries; still
  unacknowledged when the drain ends, its request is listed with `acknowledged` false. Invoked:
  yes, perhaps more than once, which the backend takes as idempotent per request. Effects: the
  backend may or may not have recorded the end.
- *An owner's settle of an outbound request, or cancel of an inbound one, during or after the
  close.* Outcome: the request has ended `closed`, or ends so before the settle reaches it: the
  settle is answered that it had ended, `channel.request.refused` is recorded, and nothing
  changes. Invoked: no. Effects: none.

**Uncertain sends on external channels** (`0003-53`)

- *A message whose send was uncertain* -- the backend's `send` answered uncertain or ran past
  its bound, and its `resolve_send`, asked once then, could not tell either, so the holder's
  `send` raised `outrig.SendUncertain`. Outcome: its `resolve_send` is asked once more, within the
  drain, by the item id, unless the holder's own question answered first; the report's channel
  lists it in `uncertain` with what was answered -- `accepted` with its reference,
  `not_accepted`, or still `uncertain` with its id -- and nothing is sent again. The verdict is
  left as it is: the holder was told. Invoked: yes, `resolve_send`, at most once. Effects: none;
  the backend's record is read, not changed.
- *A send that answers uncertain during the drain.* Outcome: its `resolve_send` is asked once,
  as for any uncertain send, and its outcome is that answer, listed in the report's `sends` -- one
  still `uncertain` making the verdict `stopped_with_unknown`, as `0003-51`'s row has it.
  Invoked: yes, `send` and `resolve_send`. Effects: as that row's.
- *A resolution the holder's code asked for, unanswered.* Outcome: the drain waits for it within
  the channel's call timeout; its answer settles what it names as it would mid-session. For a
  message uncertain when admission closed, an answer of `accepted` or `not_accepted` settles its
  row in the report, whether it comes before the drain asks or after the drain's answer.
  Invoked: yes. Effects: none.

**The host program** (`0003-29`)

- *Alive, with the session open.* Outcome: the program's session exit runs this sequence and
  reads the report; `ShutdownException` is raised in its task when stop is not proven.
- *Exited, or killed, with the session open.* Outcome: the engine observes the exit, closes
  admission, runs this sequence with the default drain, and prints the report, since nothing is
  left to read it; the exit status is the program's unless a report is not proven stopped.
  Invoked: not a boundary request. Effects: whatever its sessions' calls did stands.
- *Exited, or killed, while a session starts.* Outcome: the start is interrupted where it stands.
  What it had made -- the container, the bindings process, the interpreter's client -- is removed
  by the cleanup each step arms before it creates anything, and the engine waits for that
  cleanup to finish before it reports the session as never started, proven stopped or not. An
  entry the program gives up on, cancelling its `__aenter__`, interrupts the start the same way.
  Invoked: nothing of the session ran. Effects: none beyond what the start made.
- *Alive and not responding after a forwarded signal.* Outcome: the cooperative grace passes --
  `[host] grace-secs`, five seconds by default, not counting time the engine spends on a
  shutdown the program asked for -- then SIGTERM to its process group, the bindings process's
  five-second grace, then SIGKILL, then the rows above. A further signal moves to the next step at
  once. Cleanup covers the program's group, each session's bindings group and each container --
  what the engine started -- and no unrelated process.

**History export** (`0003-58`)

- *In progress at the close.* An export reads one agent's store under the lock the store commits
  under and returns without waiting on anything, so one the close comes to finishes as it would
  have, and its owner holds a whole conversation. Outcome: the conversation, or the refusal it
  would have met. Invoked: not a boundary request. Effects: none; nothing runs.
- *Asked for after the close.* A Rust owner's export of an agent still in the registry is
  answered as at any other time; a host program's, over the owner connection once the session is
  shutting down, is refused, the session not running, as every other request then is. Nothing is
  left waiting.

**A call moving between an alias's members** (`0003-59`)

- *Moving from one member to the next at the close.* The round in flight is dropped as any round
  is, and the request sent to the member the call moved to records itself `cancelled` as the
  request drops (`Pending`'s drop). Where the agent's calls start -- a sticky alias's member --
  is as it was before the call: only an answer moves it. Outcome: the round ends with the close.
  Invoked: the provider may have received the request, and its answer is not read. Effects: none
  in the session; nothing waits.

A release closes one child's subtree the same way while the rest of the session runs on
("Releasing a child", below).

## The report

`shutdown` returns a `ShutdownReport`, and the owner reads it before deciding anything about its
own task. It holds:

- that admission closed;
- whether owned execution is proven stopped: the bindings process reaped with its group empty,
  and the container stopped, which takes the interpreter and its kernels with it;
- an outcome for each execution, each hosted call, each call of a service, each child work item
  and each request on a child's request channel that was live at the close or ended `suspended`
  at the sleep cut. The hosted calls and the service calls are read last, once the container has
  stopped, and none is recorded after
  them, so `session.report` lists every such outcome the stream holds from after the close;
- event delivery: the last sequence the stream published, and how many events each subscriber
  missed (`observability.md`). The stream never waits on a subscriber, so a stalled one cannot
  delay shutdown; the report says what it missed instead.

A session with no primary agent (`0003-28`) reports the same way. The executions the report lists
are the primary's, so it lists none, and it publishes no `agent.stopped`; everything else is as
above.

An execution's outcome is `ok`, `error` or `unknown` (`execution-and-rounds.md`). A hosted call's
is one of five, the same outcomes its events record:

- `returned` -- its target returned;
- `raised` -- its target raised, and the exception's type is recorded;
- `refused` -- never invoked, with the reason: admission closed, or interception refusing the
  request;
- `cancelled` -- never invoked, because it was interrupted, or the session closed, while it was
  waiting for a free connection or for the serialize lock;
- `unknown` -- forwarded, with no reply: its binding was killed at shutdown, its binding process
  died, or, for a live object, its call was still running in the host program when the report was
  sealed (`0003-36`); whether its target was invoked, or finished, is open.

A service call's is one of the same five (`services.md`): `returned`; `raised`, with the
service's category; `refused`, never invoked -- admission closed, an unknown method, arguments its
schema refused -- or, once invoked, a result too large; `cancelled`, never invoked, because an
interrupt or the close reached it before its dispatch; and `unknown`, invoked and abandoned after
its grace, with the reason `deadline`, `interrupted` or `closed`. An `unknown` service call makes
the verdict stopped with unknown, as an `unknown` hosted call does.

An interrupted call that the binding had already invoked is none of these: it runs on, and its
reply records `returned` or `raised` with the note that the caller had been interrupted.
"Interrupted" is a reason attached to `cancelled`, or that note; it is not an outcome of its own.

Read together, those fields say one of three things:

- **Stopped, every outcome known.** The embedder can treat the stop as clean.
- **Stopped, some outcomes unknown.** Nothing the session started is running, and some call was
  cut off. The embedder can finish its task and must treat that call's outcome as unknown: an
  `unknown` push may be on the remote.
- **Not proven stopped.** A process could not be confirmed to have exited, or the container stop
  failed. The embedder must not call the stop clean or reuse what the session ran on, because
  something the session started may still be acting.

Three rules hold for every report:

- **No false clean report.** The report says stopped only when it has seen each process exit. A
  timeout, a failed stop, or a group that is not empty is reported as what it is, and never
  counted as stopped.
- **No rollback.** A completed effect stands -- a push that returned, a file an execution wrote --
  and the report lists the push as `returned`. Shutdown undoes nothing; this is the "no rollback,
  ever" of `execution-and-rounds.md`, applied to a whole session.
- **A local stop says nothing about the remote outcome.** Killing the local process that was
  pushing does not mean the remote refused the push. Such a call is `unknown`, never reported as
  having failed: the session knows that it stopped waiting, and nothing more.

A host program reads the same report as `session.shutdown_report`, a mirror of the Rust type, and
reads the third verdict as an exception: `ShutdownException` in its own task, with the report
attached (`0003-29`). A program that is gone reads nothing, and the engine prints the report for
whoever is watching stderr.

## Releasing a child

A child is released explicitly, through `work.md`'s release; for a decorated call's fresh child,
once that call's result settles (`typed-agents.md`); and for an agent class's instance
(`agent-classes.md`), through `await foo.release()`, at the exit of `async with FooAgent() as
foo:`, or with the subtree of the agent that constructed it. An instance a kernel constructed is
its child's `self`, so nothing collects it while the child lives, and those are the only ways it
ends besides the session's close (`0003-45`). An instance a host program constructed stays in the
program, and is also released by the runtime when it is collected unreleased: a backstop, since a
finalizer cannot await and runs on whatever thread dropped the last reference, so it schedules the
release on the program's event loop, and `agent.instance.collected` is recorded.
Whichever path releases a child, releasing it closes its subtree -- the child and every agent it
launched -- the way a session close does, while the rest of the session runs on:

- its work is cancelled, and every waiter on it settled with a documented error, as at close; a
  result validated before the release stays settled with it;
- its outstanding requests -- waiting, or received and unanswered -- settle with `AgentReleased`,
  and a reply in flight at the release is refused; a reply validated before the release stays
  settled;
- its own children are released, so each closes its own subtree the same way;
- its running execution is interrupted, which returns the call its round waits on, and the round
  stops before its next model call, its turn kept whole. A round still in a model call after two
  seconds is dropped;
- its forwarded hosted calls finish, or are reported `unknown`. A release kills no binding, since
  the bindings process serves every kernel in the session, and nothing stops a call on the host: a
  call whose wait an interrupt or a release ended runs on, and its reply records its outcome; one
  still running when the session's shutdown kills its binding is `unknown`.

An execution that never yields cannot be interrupted on a child's thread, and runs until the
session ends (`typed-agents.md`). What becomes of the released child's kernel, and of a background
task still running in it, is `0003-30`'s, which builds the release and tests each item above.

## Descendants, and the owner's abrupt death

`Drop` does not run when the owner is killed with SIGKILL, and a process's children outlive it by
default. So what a session starts on the host is tied to the owner by the operating system rather
than by Rust. `0003-18` proved the arrangement and built its supervisor
(`crates/outrig/src/python/supervisor.rs`); `0003-20` connects it to the session:

- **The bindings process runs in its own process group**, so one signal to the group reaches it
  and everything its libraries started -- a git process, a hook, a credential helper.
- **The owner sets a parent-death signal on the process**, `SIGHUP`, between fork and exec, and
  starts it from one thread that lives as long as the owner. Linux sends that signal when the
  *thread* that started the process exits, not when the whole owner does, so a process started
  from a pool thread would be signaled as soon as that thread exited. The signal stays blocked
  until the binding program has installed its handler, so a death in between is pending rather
  than lost; and after setting it the child checks that its parent is still the owner, and exits
  if not, since the signal is never sent to a process whose parent was already gone.
- **The process kills its own group when the signal arrives**: SIGTERM to the group, a second,
  SIGKILL to the group, itself included. The parent-death setting is cleared in a forked child,
  so nothing the process starts inherits it; it acts for all of them by killing the group it
  leads. End of input on its stdin -- the owner's death closes the pipe -- does the same, as a
  second detector. SIGTERM keeps its default disposition in the process, so while the owner lives
  only the owner's own stop decides when the group ends.
- **A host program is a supervised child too** (`0003-27`): its own process group, the
  parent-death signal, and SIGINT and SIGTERM forwarded to it; the engine's death ends it as it
  ends the bindings process, and its sessions' containers remain, as below.
- **Containers keep the existing cleanup** (`crates/outrig/src/container/mod.rs`): an explicit stop
  on the normal path, a detached `podman rm -f` from `Drop` when the future that was to run the
  stop is dropped, and a sweep when a panic ends the process -- `with_panic_sweep` around `main`,
  or the panic hook in a `panic = "abort"` build (#349). Each removes by the container's
  `org.outrig.attempt` label, never by its session's, so one session's stop or drop reaches no
  other's container in the same process. The detached removal is a process of its own,
  which finishes even if the owner exits first, and an owner that drops a start part way can wait
  for it: `supervise` tracks each removal a drop hands over, and a supervised process group a drop
  kills until it is proven empty (`0003-29`).
- **The interpreter ends with the owner.** Its `podman exec` client runs in a process group of its
  own (`runtime-protection.md`), and when the owner dies the interpreter reads end of input and
  exits -- unless native code holding the GIL keeps its reader thread from running, in which case
  it runs until the container is removed.

Abrupt death is tested with `kill -9` of the owner during a slow hosted call that started a
grandchild: afterwards, nothing remains in the binding's group (`0003-18`).

What this does not cover, stated rather than implied:

- **A descendant that leaves the group.** A program that moves itself to a new process group or
  session is reached by neither the group kill nor the parent-death signal. A cgroup would still
  include it; none is used in this phase.
- **A group proven empty needs a reaping PID 1.** Only `kill(-pgid, 0)` answering that no process
  exists proves the group empty, and a killed member stays in its group as a zombie until its
  parent reaps it. The binding is reaped by the owner, its children by init once the binding is
  gone -- milliseconds under systemd -- so on a host whose PID 1 does not reap orphans the proof
  fails with nothing running, and the report says not proven stopped rather than guess.
- **The container after the owner's death.** None of the container cleanup runs after SIGKILL, and
  the container is podman's rather than a child of the owner, so it keeps running -- with the
  workspace mounted and whatever the agent started in it -- until someone removes it.
  `outrig clean` reports a running stray rather than removing it. Since #469 the container is
  labeled `org.outrig.session=<sid>` and named `outrig-<sid>`, so `run-new`'s is found as `run`'s
  is; the id is the `LaunchSpec`'s, minted when the caller names none, and `0003-19`'s builder
  takes it with the rest of the spec.

## The interpreter's death ends the session

A session has one interpreter, and in 0.3 its death ends the session, whatever the cause: an
`os._exit` in agent code, a kill from outside, the Linux OOM killer. Every kernel ends with it --
the main agent's and each child's -- and so does every Python-side waiter, so nothing is left in
Python to settle. The session accounts for what was live instead, and treats the death as a
close: admission closes, and what was waiting is settled as it would be at close.

- An execution that was running is `unknown`: a confirmed exit means it is over, however it ended
  (`execution-and-rounds.md`).
- Child work and outstanding requests are reported terminated.
- A hosted call already running keeps running on the host, because its binding does not know the
  caller died, until it returns or `shutdown` kills the group. No caller is left to receive what
  it returns. Its outcome is `returned` or `raised` if it returns, and `unknown` if the group is
  killed first.

The owner still calls `shutdown`, which stops the bindings and the container and returns the
report. `run-new` already ends when the interpreter exits, with status 1 (`0003-08`); the session
API reports the death as an event, not as a state of its own, and the session then passes through
*closing* to *reported* (`embedding.md`).

**No restart in 0.3.** If a later phase continues a session past its interpreter's death, it follows
one rule, recorded in `continuation.md`, "One continuation: a new session": a fresh interpreter, a
notice telling the model its Python state was reset, and no replay of source that already ran.
Replaying source to rebuild a namespace would repeat its effects -- the push, the write -- which
`execution-and-rounds.md` rules out for a single lost result and which is no safer for a whole
session. A fresh interpreter inherits no pending handles and no proxies, only the notice. The
continuation appended on 2026-10-28 builds what this rule governs, as a new session from a save and
never a restart; `continuation.md` carries the rule for the notice that the `plan/next/` entry on
interpreter restart recorded, and that entry is folded into it.

## Five different acts

Closing uses several kinds of stopping, and they are not interchangeable.
`execution-and-rounds.md` names four of them for a single execution; a session adds a fifth,
interrupting an execution.

- **Cancel a wait.** Stop watching; the operation continues. Cancelling the code that awaits a
  child's handle leaves the child working, because the handle shields its result (`work.md`).
- **Cancel work.** Ask the operation to stop. It may refuse, or may already have acted. `cancel()`
  on an asyncio task is one, `h.cancel()` on a child's work item or request another, and closing
  cancels every child's work.
- **Interrupt an execution.** Raise `CancelledError` or `KeyboardInterrupt` in agent Python,
  through the interrupter (`runtime-protection.md`). A hosted call the execution is blocked in
  raises there; one not yet invoked is `cancelled`, and one already invoked runs on in
  its binding, its reply recording `returned` or `raised` with the note that the caller was
  interrupted. Terminating interrupts every kernel.
- **Kill a process.** Send a signal, which a process may handle or ignore unless it is SIGKILL --
  to a subprocess, or to a binding's whole group at terminating.
- **Cancel an accepted remote operation.** Usually impossible, and the effect may already exist. A
  push the remote has taken cannot be withdrawn; closing never claims to, and reports such a call
  `unknown`.

A cancelled wait never cancels work, and none of the five replays anything.

## A worked example

The agent's code is running a workflow in execution E12, in round R5. The session has one binding,
`repo`, a GitPython `Repo` -- the phase's example of a hosted library. Earlier in E12 the code
started a push as a background task,
`asyncio.create_task(asyncio.to_thread(repo.remotes.origin.push), name="push")` -- call C40, in the
bindings process. It also started a child to review a section, work item W3, and now awaits both in
`asyncio.gather(push, review)`. Then the operator stops the session.

```text
t0      the owner drops the round it was driving, calls close_admission(), which
        returns at once, and calls shutdown(30 s)
        closing:
          W3   cancelled: the child's round makes no further model call; W3 settles
               with the documented error, and E12's gather raises it
        draining begins
t0+4s   C40 returns: outcome returned, its result recorded
        E12 has already ended with error, from the gather; nothing is left running,
        so the drain ends
        terminating: kernels interrupted, none of them running; the repo binding's
        group sent SIGTERM, its process reaped and the group empty; container stopped
        reported: admission closed; owned execution proven stopped; E12 error;
        C40 returned; W3 cancelled, every waiter settled; no subscriber missed an
        event
```

Three variants:

- **C40 not back by the deadline.** Terminating kills the binding's group, and C40 is `unknown`,
  because the remote may already hold the pushed refs. The report reads stopped, with an unknown
  outcome: the embedder can finish its task and must treat that outcome as unknown.
- **The group not confirmed empty.** A process in it outlasted SIGKILL -- in uninterruptible sleep,
  say. The report reads not proven stopped, and the embedder must not call the stop clean.
- **The interpreter died instead.** E12 is `unknown`, W3 is terminated, and C40 runs on in its
  binding: `returned` if it returns, `unknown` if `shutdown` kills the group first. No fresh
  interpreter starts in 0.3.

What did not happen matters as much: nothing reconnected, nothing retried C40, no source was
replayed, no waiter was left waiting, and the completed push was not undone.

## Rejected alternatives

**Rejected: stopping calls by raising an exception in Python.** The obvious mechanism, since an
exception is how the agent learns that a call was refused. Rejected as the mechanism because agent
code can catch any exception, and because an exception in the container does not stop a call
already running on the host. The exception informs the agent; the gate enforces.

**Rejected: starting calls the owner still holds during the drain.** A call queued in the relay, or
waiting for a connection at the close, could be started and given the drain like any other. Rejected
because once the owner has decided to stop, a call that has not left it is an effect the session can
still avoid, and the agent will not get to act on its result. A call the relay had already forwarded
is outside this rule: the owner cannot take it back, so it belongs to the drain, and its binding
refuses or cancels it only once it observes its flag ("Admission").

**Rejected: leaving a cancelled child's waiters waiting.** Cheapest, since nothing has to be
settled. Rejected because the code awaiting the child would wait out the whole drain and then be
interrupted, ending with an interrupt instead of an error saying the work was cancelled. A stop
would look like a hang.

**Rejected: a durable call ledger, for exactly-once across crashes.** It would let a restarted
owner learn which calls completed. Rejected as outside this design: the embedder's own records --
a receipt, a version number -- are authoritative for its effects, and OutRig reports `unknown`
rather than claim more than it saw.

**Rejected: reattaching to proxies after the owner restarts.** A reference is usable exactly while
its session runs. The only continuation is a fresh interpreter with a reset notice
(`continuation.md`, "One continuation: a new session"). `0003-65` narrows this for a request on an
external channel, reattached by its durable id through the channel's backend and never by a proxy
(`continuation.md`, "Open work at the cut").

## Open questions

- ~~The default drain deadline.~~ Settled by `0003-19`: five seconds, `harness::DEFAULT_DRAIN`,
  which `run-new` passes; `shutdown` takes the deadline as its argument, and nothing else changes
  it.
- Whether anything but the owner's argument may change the grace between SIGTERM and SIGKILL for
  a binding's group. `0003-18` made it 5 s, counted after the drain deadline rather than against
  it, which `0003-19` and `0003-22` do the counting for.
- ~~The `[host]` key for a host program's cooperative grace, its default, and whether the grace
  between SIGTERM and SIGKILL for the program's group is the bindings process's 5 s.~~ Settled by
  `0003-29`: `[host] grace-secs`, five seconds by default and an hour at most, which `outrig run
  --grace` overrides; it does not count a shutdown the program asked for, and the termination
  grace is the bindings process's five seconds.
- ~~Whether a round still being driven at the close ends at once.~~ Settled by `0003-19`: it runs
  on, each submission refused with the closing reason as its result, until the model yields or
  the owner drops it.
- ~~Whether a callback a draining call makes into the container should be refused after the
  close rather than run.~~ Settled by `0003-22`: it runs, as the row above has it. A callback a
  draining call made ran and its call returned; and callbacks that never return left `shutdown`
  bounded -- as `0003-23` has them, a function looping on the primary's thread, whose outer call
  ends `raised`, answered by the interrupt, and one looping on a worker, whose outer call ends
  `unknown`, its binding killed. Nothing showed a reason to refuse one.

## Unverified

- The parent-death signal's semantics were run by `0003-18`'s tests: a process started from a
  tokio pool thread was signaled when that thread exited and a binding started from the
  supervisor's thread was not; an owner killed between the fork and the setting of the signal
  left a child that found its parent changed and exited; and a signal blocked before exec and
  sent before the handler existed was delivered when the handler's installer unblocked it. Still
  read rather than run: that the setting is cleared in a forked child, which the group kill makes
  moot.
- That a group kill reaches everything a binding starts holds only for descendants that stay in
  the group. Which programs a hosted library starts that leave it was not surveyed.
- The time `shutdown` takes after the deadline was not measured. The container stop is the largest
  known part: about two seconds, because the primary's `sleep` is PID 1 and discards SIGTERM, so
  podman waits out the grace the stop passes (#255). Since `0003-29` the primary's own stop
  timeout is the same two seconds, so a removal that names none -- a cleanup's `podman rm -f` --
  no longer waits out podman's default of ten.
- The rows for executions, the interpreter and the container run, in `0003-19`'s tests; the rest
  of the close table has not, and neither has a release. Each row's behavior is acceptance for the
  task that adds it; a release's is `0003-30`'s, an instance's release is `0003-34`'s, the
  finalizer path for a host program's instance `0003-35`'s, and an instance that is its child's
  `self` living until it is released `0003-45`'s. The host-program rows run in `0003-29`'s tests,
  in containers and on the host; the live-call rows are `0003-36`'s.

### Resume restoration at an interrupted start

- **Owner abandons a resume during restoration:** the start is abandoned and its resources are
  cleaned up as for any interrupted start. Workspace writes already completed remain; restoration
  errors name the paths written. No cleanup claims to roll back workspace or external effects.
