# Continuation

A continuation is an explicit recovery point, not a saved Python process. A session can **save**
while it keeps working, or **sleep** after its storage adapter acknowledges a checkpoint. A
**resume** starts another session with new resources and the saved conversation. It never reruns
old submissions to reconstruct variables or repeats an external action to find out whether it
happened.

This page describes `outrig run-new`, Rust-owned sessions and Python host programs. For the Rust
owner's lifecycle, see [Embedding OutRig](../usage/embedding.md); for terminal commands, see
[CLI](../reference/cli.md#outrig-run-new).

## What survives

- **Conversation:** committed turns, context promotions, model-request accounting and sticky
  alias selection. Provider-specific parts remain recorded, even when the current model cannot
  use them. Only the selected root's conversation becomes a live agent again; other agents'
  histories are records, not a reconstructed tree.
- **Selected state:** explicitly designated file and directory bytes, and JSON data copied at
  designation time. A file is read at the cut, not at designation. There is no Git-status or
  workspace scan to guess which files matter.
- **Obligations:** supported channel positions, unread built-in user messages, uncollected
  accepted results and known uncertain effects. External backends keep their own message bodies
  and redeliver by durable id. A saved ticket is evidence to reconcile, not an instruction to
  submit an operation again.
- **Not live state:** variables, `self`, tasks, threads, subprocesses, sockets, clients, proxies
  and local child handles. The owner supplies application code, mounts and facilities again.
  Their saved descriptions identify what changed; they do not grant the new session anything.

A checkpoint can contain message bodies the model never printed and selected files containing
sensitive data. The owner must protect storage and decide who may read it; this is separate from
[event audience projection](../reference/events.md#audiences).

## Pause, save, sleep and close

A pause is a reversible hold beside the terminal close. It stops new rounds and holds boundary
requests while existing work drains. `close_admission()` is one-way: no continuation operation
reopens a closed session. Preparation asks the agent to finish writers; it does not prove that
writers stopped. The cut establishes its own holds and checks before capturing bytes.

A save stages an immutable package, releases its pause, and publishes asynchronously. Staging is
not durable publication. A sleep holds the pause until publication is acknowledged, then closes
and reports resource cleanup separately. If publication fails or is uncertain, the owner retains
an explicitly paused session, not a claim that it slept successfully. Continuing after failure
releases the pause; it does not undo file changes, suspended requests or released children.

A clean cut refuses known unproven writers. Explicit degradation can preserve named uncertainty,
not erase it, and does not waive unsafe paths, busy local requests or unfinished channel
bookkeeping. A remote side effect can precede its acknowledgement or finish after the cut. That
is why **the world may be ahead of the save**: on resume the owner supplies newer facts, and the
agent checks them before acting. Neither an event nor a round's closing text proves publication,
remote completion or rollback.

## Per-mount capture adapters

By default, a cut reads designated files from their pinned host mounts and requires writer holds
or explicit degradation. An owner can instead supply a capture adapter for an exact **container
mount destination**. A nested mount needs its own adapter; a registration for its parent does not
cover it. Unselected mounts do not invoke adapters or contribute guarantees to the package.

Rust owners use `SessionBuilder::mount_capture(mount, guarantee, Arc<dyn MountCapture>)`. The
adapter receives a `MountCaptureRequest` and returns a map of absolute container paths to
`SnapshotEntry::File(Vec<u8>)` or `SnapshotEntry::Directory`. Python owners use:

```python
async def capture(request):
    # Use your storage system's coherent snapshot operation here, not a live tree copy.
    # Return all requested trees, including directory entries and empty directories.
    return await snapshot_backend.capture(request.paths, deadline=request.deadline)

adapter = outrig.MountCapture(
    "/data",
    outrig.SnapshotGuarantee(
        "Coherent volume snapshot including all previously completed writes",
        [outrig.SnapshotWriter("mcp_service", "indexer")],
    ),
    capture,
)
# Pass mount_captures=[adapter] when creating the Session that mounts /data.
```

Python callbacks return a mapping of absolute container paths to `bytes` for regular files or
`None` for directories. Synchronous callbacks run in a worker thread; awaitable results run on the
owner's loop. In both APIs the adapter runs **once per selected mount per cut**, after admission
pauses and known calls drain. It must not need an agent or service that the cut holds.

`SnapshotGuarantee` is an explicit, trusted owner assertion: each invocation returns one complete,
coherent snapshot of the requested trees, taken during that invocation and including writes
completed before it began, even while its named writers run. Crash consistency, a cached earlier
snapshot, and two equal reads are not sufficient. This is a mount-local guarantee, not an atomic
transaction across multiple mounts. OutRig validates the output, not the snapshot mechanism.

Coverage names `primary` (interpreter tasks, native threads and descendants), `bindings` (the
hosted process and descendants), or an exact `service`, `mcp_service`, or `live_object` name.
`external` names an owner-known writer for audit; it does not suppress an engine-observed writer
with a different identity. In Rust these are `SnapshotWriter` variants. Because host aliases can
hide filesystem overlap, a writer is exempt from its ordinary hold only when **every selected
mount** has an adapter guaranteeing coverage of that writer. A mount still read directly or a
missing guarantee keeps the existing refusal/degradation behavior. Shared MCP placements may
still be held for another uncovered service.

The engine computes digests and original host mappings from the returned owned bytes. It checks
selected-root presence, directory structure, mount identities, the container view, and the normal
aggregate byte, entry and depth bounds. Planning only routes mount mappings; it does not open live
roots before writer holds. An adapter's selected roots are checked before its invocation. Afterward,
the engine rechecks the mounted source and the original container view, not the live roots: a
covered writer may have deleted them or replaced them with symlinks after the snapshot. Replacing
the mounted source or changing the container's mount view still refuses the cut.

It never follows a snapshot staging path. Directly captured mounts retain their two-read barrier;
adapter snapshots are not reread from the live backing store. Validation indexes selected roots
and checks cancellation and the deadline between entries and file-hash chunks. Python callback
file bytes travel as base64, with decoded-byte and reply-size limits; encoding and decoding run
off the owner loops. Callbacks still return `bytes` and `None`, not encoded strings.
Adapter errors, invalid output and timeouts refuse capture without falling back to live reads,
even with `allow_degraded`. Dropping a Rust callback future abandons it; the implementation must
clean up its resources. A Python callback may finish after timeout, but its late answer cannot
stage a package, and another capture on that mount is refused until it finishes.

The manifest's `mount_captures` records the successful mounts and their declared guarantees,
separately from `quiesced` and `uncontrolled`. Old packages omit this optional field. Coverage
never settles unfinished calls, uncertain effects, requests or channel bookkeeping. On resume the
owner supplies adapters afresh: a saved guarantee is historical evidence, not authority for a
later cut. Restoration still writes ordinary selected files; adapters do not add device or
external-effect restoration.

## Formats and compatibility

The package manifest currently has version **1**. Its conversations use OutRig's own
`outrig.conversation` format, version **1**, independent of the model-provider library. Unknown
conversation fields within that version are retained and written back; unsupported versions and
invalid packages are refused. Text, tool calls and results can be sent to the current model;
provider-specific opaque parts are sent only to the model that wrote them. Omitted parts stay in
history and are named in `model.call.left_out`, rather than being silently discarded.

A current application with a different identity is allowed and reported, not assumed compatible
or rejected merely for differing. The owner still has to supply code that can construct the
root. Format compatibility is not application compatibility, and neither restores a Python heap.
The detailed [resume rules](#resuming-a-checkpoint) describe file conflicts, lineage encoding and
backend reconciliation. Event schema versions are separate; see the
[producer record](../reference/events.md#versions-and-the-producer-record).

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
selected state before the round ends. Descriptions of facilities, channels, services and application
code are
carried by OutRig without selection; their live implementations must be supplied again. The
preparation and its API calls remain in conversation
history. These rounds do not consume request-warning attempts.

When preparation is enabled (the API default), saves ask for a fresh review. An owner can set
`PrepareOptions::refresh = false` to reuse a completed review; the first preparation still asks
even after proactive designation, and sleep preparation always asks. Separately, an owner can
bypass preparation entirely with `SaveOptions::preparation = None` or Python `prepare=False`;
the CLI `/save` and `/sleep` use that path with the standing selection. Reusing the list does not
reuse old file bytes, but it does reuse copied data values until
updated. Preparation alone is not proof that writers have stopped or that any selected bytes have
been captured.

A stopped preparation round is not a completed review, even if it produced some reply text or made
no model request at all. Budget, request-limit and tool-call stops are reported as unavailable. They
do not mark an otherwise absent selection as reviewed, so explicit reuse cannot silently skip a
later review that never happened.

Selection mutation time (`at`) is separate from completed review time (`reviewed_at`). Preparation
cannot reuse a review
just because an agent proactively designated state. Explicit reuse is eligible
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
`runtime.continuation.manifest` holds the saved manifest and the resume/reconciliation records,
including entries omitted from the bounded notice. The saved root's history is imported; other
agents' histories are records, not recreated live agents. The manifest's `obligations.root_id`
selects the history to restore before ambiguity is checked. For example, after one root is released
and a replacement is the sole resident root, a save can retain both histories and select the
replacement. The released root's history remains a record. Multiple eligible owner roots are refused
only when no selected `root_id` disambiguates them; a selected id with no eligible history also
fails.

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
