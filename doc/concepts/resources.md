# Dynamic read-only resources

TODO: Incomplete

This is the design for [issue #293](https://github.com/tgockel/outrig/issues/293). Configuration
declarations, admission/catalog contracts, and an explicitly launched library service are
implemented. Ordinary launch integration and resource commands are not yet available. Nonempty
resources are refused at
launch, including in `run-new` and the library, until lifecycle integration lands. The
implementation is
split into GitHub sub-issues; the parent
closes only when their combined acceptance tests pass. Static
[workspace mounts](workspace.md) keep their existing behavior.

## Contract and limits

A resource is a named, read-only filesystem whose mount exists before a container starts. Its
**sources** can be added and revoked while that container runs. A session has one host-side daemon,
with one filesystem per resource name and any number of read-only binds of each filesystem. No
source change creates a kernel mount or requires a container-side action.

The first backend is a custom Rust FUSE service. It runs on the host, in the local rootless Podman
user's mount namespace. Neither `/dev/fuse` nor additional capabilities are passed to a sandbox.
The daemon serves files; it never executes their contents. There is no external `fuse-overlayfs`
dependency in the finished feature. The opt-in backend proof pins `fuser` 0.23.0 and uses its
fd-only session, not its mount-owning API; see the [local proof
record](#local-custom-backend-proof).

The first supported target is local, rootless Linux Podman with `--userns=keep-id`. Resource
launches against remote Podman, a VM, or rootful Podman fail before container creation with a
specific unsupported-backend error. This restriction applies only when resources are declared.
Supporting those backends later requires an explicit ownership and mount-visibility test, not a
fallback to a plain bind of the sources.

Resources work in `outrig run-new`, in the sessions of a host program it runs, and in sessions a
Rust caller starts with `SessionBuilder` or `Outrig`. `outrig run`, `outrig run-legacy` and
`outrig mcp`, with or without `--attach`, do not support them. Each refuses a configuration that
declares a resource before it builds an image or starts a container, and names the file that
declares it. This includes a resource in the global configuration, which stops those commands in
every repository. A `[resource-policy]` on its own declares no resource and stops nothing.

With no resources declared there is no daemon, socket, FUSE probe, recovery entry, resource audit
file, or new prerequisite. Existing launch, cleanup, and configuration behavior is unchanged.

## Configuration and visibility

Resource declaration (currently refused at launch):

```toml
[[workspace.resources]]
name = "context"
container-path = "/resources/context"
sources = ["../briefs"]

[sidecars.reader]
image = "reader-image"
resources = ["context"]
```

**Global, operator-only** policy (does not itself declare a resource):

```toml
[resource-policy]
agent-roots = ["/srv/reference", "/home/me/shared-with-agents"]
```

- `name` is a unique session-local identifier: ASCII letters, digits, `_` and `-`, beginning with a
  letter, at most 64 characters. It is never a path. `sources` defaults to an empty list.
- `container-path` is required. Apply the static-mount absolute-path, non-root, field-separator,
  normalization, duplicate, and runtime-reserved-path checks. Additionally reject ancestor or
  descendant overlaps involving a resource, including overlaps with the workspace or a static
  mount, avoiding nested shadowing and ambiguous ownership of the virtual path.
- Global and repository resource declarations concatenate in that order, like extra mounts.
  Duplicate names or normalized destinations are errors, not overrides. Each source retains its
  declaring file's provenance; relative paths resolve there, not against the process's current
  directory. Hand-built specs take an explicit resolution base.
- `resource-policy` is rejected in repository config and image labels, before merge. An omitted
  `agent-roots` grants no agent additions. Policy comes from the global config or an explicit
  trusted library caller. Roots must be absolute directories; resource declarations cannot expand
  them.
- Configured initial sources follow the existing repository-declared read-only mount guards,
  including provenance and pin/recheck rules. Global seeds and human additions are explicit
  operator grants; they need not be under `agent-roots`. All sources obey the filesystem and
  protected-state restrictions below. Do not inherit the current CLI-only guard gap in library
  launches for this new surface.
- Every declared resource is mounted in the primary. An ordinary sidecar sees only names in its
  `resources` list, at the declared destinations. Unknown or repeated references are errors. The
  list defaults empty and does not itself start a sidecar. A sidecar that starts late, or is
  created again when its server reconnects, binds the existing filesystem and immediately sees its
  current sources.
- A `view = "primary"` sidecar already uses the primary's mount namespace and sees its resources.
  It must not declare a second resource list; rejecting that combination avoids suggesting the
  list can restrict the inherited view. Resource declarations are not imported from image labels.
- Slots and destinations cannot be added or changed mid-session. Only the sources of a declared
  slot change.
- A host program's session does not mount the configured `[[workspace.resources]]`, as it does not
  mount `[workspace]` or `[[workspace.mounts]]`. The program passes its own, as
  `outrig.Session(resources=[outrig.Resource(name, container_path, sources=())])`, and
  `outrig.config()` shows it the configured ones. `[resource-policy]` does apply to its session. In
  version one the program has no call that changes sources: an operator uses `outrig resource`, and
  agents use `runtime.resources`.

`Workspace` and the launch/sidecar specs gain additive fields and constructors where appropriate.
Keep private backend/protocol types out of the public API and update its snapshots with the tasks
that change it. A parser landing ahead of the runtime must explicitly refuse resource launches;
accepting a declaration and silently ignoring it is not a valid intermediate implementation.

The library knows a session's `log_dir`, not a session directory. A Rust caller that declares
resources also names the directory their mountpoints go in. `run-new` and host-program sessions use
`<session_dir>/resources`.

### Library contracts available before the runtime

`config::ResourceConfig::resolve(base)` produces a `resources::ResourceSpec` with absolute seed
paths and provenance. The base must be absolute; a declaration read from a file uses that file's
parent instead. The resolved value does not open a source or grant access.

`resources::SourceAdmission` pins operator allowlist roots and protected session, log and runtime
directories. Admission uses Linux `openat2`; unavailable kernel support fails closed. Protected
path checks also require `/proc/self/fd`, `/proc/self/fdinfo` and `/proc/self/mountinfo`. They
compare filesystem-relative locations, including bind aliases, and refuse replaced protected paths
or a changing mount namespace. Mounted descendants of protected directories are excluded too,
including their aliases outside those directories. `check_visible_tree` checks static/workspace
trees and nested directory or regular-file mount aliases. The runtime must call it again for late
sidecars and bind the checked object. No CLI-only source guard is needed.
Source lookups never rejoin an original source pathname.

`SourceCatalog` is a serialized, engine-free catalog, not a daemon or durable controller. It keeps
up to 4096 grants including revoked IDs, assigns increasing IDs/generations and revisions, refuses
duplicate pinned directories within a slot, and checks stale generations and directory revisions.
`select_entry` defines file shadowing, directory union and unsupported-entry refusals. A serving
backend must check a grant at every read admission and invalidate cached inodes before acknowledging
revocation; a `RemovalResult` from the catalog alone does not acknowledge a client request.

The private control decoder accepts only view, add and remove shapes, with no requester field. A
frame is at most 16384 bytes, an addition path at most 4096 bytes, and a name at most 64 bytes. The
future transport must enforce the frame bound before allocation, derive authority from its channel,
and implement the audit and invalidation boundaries below. The daemon wire format remains private.

### Explicit service seam

`ResourceManager` owns serialized control and the mandatory resource audit. It is not wired into
ordinary launches. `ResourceLauncher` requires absolute, trusted paths to Podman and an executable
that dispatches `__resource-daemon NONCE` to `run_resource_daemon` before starting other threads.
The CLI supplies that private entry point; it is not a container service or a human command.

The caller creates protected state and empty mountpoint directories, then calls `prepare` with a
`ResourceServiceConfig` and its matching `SourceAdmission`. Preparation authenticates the helper
and pins its process directory, pidfd, and user/mount namespaces, but authorizes no mounts.
`identity()` includes the boot ID, process start time, namespace identities, and mountpoints. Retain
that identity and journal cleanup ownership before calling `start`. `start` authorizes all mounts,
probes them inside those namespaces, and admits/audits seeds. Do not start consumers until it
succeeds. A partial start still belongs to that cleanup owner.

The private transport is an inherited `SOCK_SEQPACKET` socket on stdin, with version, random session
nonce, and monotonic request sequence on every packet. `SCM_RIGHTS` transfers the admitted
directory;
serving never replaces it with a pathname lookup. Protection checks may need to verify a local
`O_PATH` alias of the same object when the transferred descriptor's original mount ID is outside
the daemon's mount namespace. An unavailable or mismatched alias fails closed; it is never used as
replacement source authority.

Typed human and agent entry points derive authority from their adapter, not JSON arguments. Agent
identity is explicitly claimed. Agent views redact all host paths. A source view's `active` is
unknown after a lost reply, rather than implying either application or refusal. Mutation failures
carry `NotApplied` or `PossiblyApplied`; neither the caller nor controller replays an uncertain add.
Subscribe to `subscribe_failures()` for owner notification independently of general event delivery.
An audit failure freezes both addition and removal. The controller compensates an unrecorded add
with revocation, disconnecting fail-closed if that revocation cannot be confirmed. Recorded grants
continue serving when compensation succeeds. A failed removal's effect is never undone.

Control methods are blocking and serialized by `&mut self`; an embedder runs them on its dedicated
resource-control worker. There is no unbounded controller request queue. The audit has one dedicated
writer, one queued record, and a five-second persistence budget. Both file and parent directory are
synced before acknowledgment. A timeout permanently disables that writer even if its blocked I/O
later finishes. Admission/protection checks use host filesystem syscalls; do not run these blocking
calls on an async executor thread.

Numeric service limits (OS descriptor/memory limits can refuse earlier):

- 32 slots per daemon; 4096 lifetime grants, including tombstones, across the session.
- 16384 bytes per private packet, one descriptor per packet; source paths are at most 4096 bytes.
- 30 seconds for bootstrap/control/reply operations. An active-operation watchdog exits a stalled
  daemon; an idle channel is not a failure. The bootstrap lease is armed before admission or
  mounting, and authorization is checked again immediately before each mount. The early monitor
  drops its own capabilities; the mount thread drops its authority before starting serving workers.
  A failed controller operation terminates the pinned daemon even if the manager is retained. If
  exit cannot be confirmed within one second, the failure explicitly retains cleanup ownership.
  Supervisor disconnect exits without unmounting.
  A transferred supervisor pidfd also detects death when a forked helper retains a channel copy.
- One FUSE worker per slot, 16384 live lookup records and 4096 open handles across the daemon.
  Forgotten records are reclaimed; identities are never reused. Open handles retain pinned objects.
  Retained nodes share a 65536-layer-reference budget, including forgotten nodes held by open
  handles.
- 1 MiB per read. A directory snapshot admits at most 8192 distinct names and 1 MiB of charged name
  storage, including per-entry overhead; committed directory handles share a 16 MiB budget. At most
  one additional snapshot per slot is being constructed. Overflow is an error, never truncation.
- 32768 bytes per audit line, including JSON escaping and its newline. Oversized refusals retain
  bounded UTF-8 prefixes and name shortened fields in `truncated_fields`, rather than disabling a
  healthy writer. Diagnostics are shortened before requested paths or attribution. Requester
  identities are bounded to 256 bytes; diagnostics start with a 4096-character limit.
- Three seconds for a namespace filesystem probe, including child reaping. A failed probe is not
  retried, avoiding accumulation of stuck helpers. The probe child closes inherited capabilities
  before filesystem I/O and uses no shell or container executable.

`shutdown` stops serving and records that mounts remain. Neither it, a dropped manager, nor a dead
supervisor unmounts anything. The owner must stop consumers, verify exact mount ownership, unmount
in the owning namespace, and retain recovery evidence on uncertainty. Session/recovery integration
and human/agent command adapters remain separate work; these seams alone do not enable launches.

The gated `resource_service_e2e` test uses the real service and two keep-id binds, including live
edits, a sparse large file, negative lookups, fixed ownership/modes, an old descriptor, and a
private
mapping faulted before revocation. It retains an owner record and audit under its printed temporary
directory. A failed test retains evidence instead of recursively deleting a possibly live mount.
Run it with `cargo test -p outrig-cli --features e2e --test resource_service_e2e -- --nocapture` on
a
supported rootless Linux host. `OUTRIG_TEST_PODMAN` selects an absolute Podman executable and
`OUTRIG_RESOURCE_TEST_IMAGE` selects a trusted image containing Python 3.

The deterministic pending-page regression is a gated, ignored library test with a test-only read
pause. Build it using `cargo test -p outrig --features e2e --lib --no-run`, then use the printed
test
executable:

```sh
podman unshare /absolute/path/to/test-binary --ignored --nocapture \
  --exact resources::filesystem::tests::pending_page_read_does_not_deadlock_revocation
```

It starts a real private-mapping page fault, pauses its admitted read, verifies that invalidation
waits without holding the catalog lock, then releases the read and requires revocation to finish.
The pause is absent from production builds. Two separate tests close only the supervisor channel,
or end its pidfd lease while retaining the channel. Both require serving to stop while the mount
stays. Run those on the host, not inside `podman unshare`:

```sh
OUTRIG_RESOURCE_DAEMON_EXE=/absolute/path/to/outrig \
  /absolute/path/to/test-binary --ignored --nocapture --test-threads=1 \
  resources::manager::tests::supervisor_
```

## Source catalog and filesystem semantics

Each successful addition creates a session-unique source ID, a pinned directory handle, and a
monotonic catalog revision. The same pinned source directory cannot be added twice to the same
slot. Seed order is configuration order; later additions have higher priority. Re-adding a revoked
source creates a new ID, never resurrecting an old grant or inode.

Sources form a read-only union. Lookup selects the highest-priority entry of a given name. If that
entry is a directory, lower directories at that name merge until a non-directory layer cuts off
further merging; a higher-priority file hides the entire lower subtree. Directory names are returned
once, in bytewise order. Removing a source can reveal a lower layer. There are no overlay
whiteouts, copy-up, or writable layers. A file handle opened from the old layer must never silently
switch to the newly visible one.

An addition publishes the whole source, or none of it, at one catalog revision. A removal revokes
one source ID atomically. Concurrent operations are serialized by the controller. Directory
iteration carries a revision; if the catalog changes during iteration, return a stale-iteration
error and let the caller reopen it rather than mix offsets from different catalogs. Host edits
within a source are live, not snapshots: newly opened files and fresh directory listings see the
current tree. A retained nonroot directory pins each contributing directory object. Replacing
one of its saved paths makes that handle stale; traversal also uses the pins so a temporary
replacement and restoration cannot redirect it. Fresh root lookups still see the current tree.
Reading a file while its owner changes it has ordinary live-file semantics.

Only regular files and directories are served. Symlinks and special files are not traversed or
listed; direct lookup of one is refused. There is no xattr, device, socket, FIFO, executable-mode,
or write interface. An unsupported higher-layer entry is a refusal, not a reason to reveal the
lower-layer entry at that name. Files report mode `0444`, directories `0555`; set-ID and sticky bits
are never copied from a source. Mounts use `ro`, `nosuid`, `nodev`, and `noexec` as defense in
depth.

Ownership is policy-pinned, not copied from each source file. Files and directories appear owned
by the session's runtime UID/GID inside every keep-id container. In the Podman user namespace those
IDs may be `0:0`; the backend must translate from the host session IDs and test the final container
result. A source owned by another mapped UID must not change the served ownership.

### Descriptor-based admission

An agent addition supplies an absolute directory path, not an arbitrary daemon command or mount
option. Select a matching pinned `agent-roots` directory, then open the requested directory relative
to its handle with kernel-enforced beneath/no-symlink resolution. Reject parent traversal, magic
links, and mount crossings beneath that root. Use `openat2` or an equivalently proved descriptor
walk; a string-prefix or canonicalize-then-open check is insufficient.

Resolve and pin trusted initial roots at startup, recording their identities. Perform source
traversal relative to pinned descriptors, never by joining the original pathname again. Subsequent
lookups beneath each source also refuse symlinks and mount crossings. Operators can authorize a
separate filesystem by granting its root explicitly. The daemon runs with the invoking user's
host authority, drops namespace capabilities, and sets no-new-privileges after setting up its
mounts; namespace-root status must not become permission to read otherwise inaccessible backing
files. The supervisor performs later unmounts through its separate namespace helper.

A grant is to a pinned directory object, not to whatever later occupies its pathname. Renaming or
replacing the original pathname does not redirect it; revocation ends that grant. An already-open
regular file remains the object admitted at open, subject to source revocation. Hard links already
present in an authorized tree are that tree's contents; the allowlist is not a guarantee about
where else the host has linked an inode. Tests must distinguish this intentional descriptor
semantics from accidental path escapes.

### Revocation and caching

`rm` is revocation, not "hide from the next directory listing but keep serving open handles".
After it acknowledges, newly admitted reads through old handles fail with `ESTALE`; new lookups no
longer find that source. Inodes and handles carry their source generation and are never reused
within a session. Previously copied bytes cannot be recalled. Reads admitted before the revocation
boundary may complete, and the API says so rather than promising retrospective erasure.

Use zero entry/attribute/negative lookup TTLs and direct I/O, so that reads bypass the page cache.
Direct I/O does not cover `mmap`. The kernel refuses a shared mapping of a direct-I/O file unless
the daemon negotiates `FUSE_DIRECT_IO_ALLOW_MMAP`, which it must not. It still allows a private
mapping, which does use the page cache, so pages already read through one would stay readable after
a revocation. Revoking a source therefore takes three steps, in this order:

1. Mark the source revoked, so the daemon refuses every new request for it.
2. Invalidate each inode it has handed out for that source (`FUSE_NOTIFY_INVAL_INODE`), which
   unmaps and drops the cached pages. The kernel takes each page's lock to do this, and a page read
   in progress holds that lock until the daemon answers it. Send the invalidations outside request
   handling, holding no lock a pending read needs.
3. Acknowledge the `rm`.

A later access through an old mapping asks the daemon again, is refused, and raises `SIGBUS`. Pages
a process has written to in a private mapping are its own copies and stay.

The first backend proof must verify this on a real kernel, including open handles, private
mappings, negative lookups, and directory caches. If the proposed FUSE mode cannot enforce the
contract, revise the design before exposing `rm`; cache invalidation is not an optional performance
follow-up. Resource filesystems are for reference data, not workloads that require shared mappings,
executable files, or filesystem-specific metadata.

## Host process and control boundary

The library owns a `ResourceManager` and its private protocol. The CLI launches its own executable
in an internal daemon mode through `podman unshare`; no new separately installed binary is needed.
An embedder explicitly supplies a compatible daemon executable/launcher. Do not discover an
executable through an agent-controlled working directory or accept it from a tool call. No resource
launch means no helper lookup. Both sides check a protocol version and session nonce before use.

The daemon process owns all resource filesystems for one session. The supervisor owns policy,
requester attribution, the audit sink, and the human-control endpoint. Its private inherited
channel to the daemon carries bounded, versioned messages and pinned source handles where needed.
The controller, not the caller, creates source IDs, revisions, and requester records. Bootstrap,
requests, shutdown, and probe replies have finite budgets and bounded frame sizes. A lost reply
means an uncertain operation, never permission to blindly repeat an addition.

Bound the catalog (including revoked-ID bookkeeping), concurrent requests, live inode/handle
records, and merged-directory buffering. Reclaim forgotten inode records without reusing their
identities. A limit produces an explicit, audited refusal or a filesystem error, not unbounded
allocation, silent truncation, or eviction of a live grant. The service task must document and test
its numeric limits; there is no requirement to copy a whole source tree into memory.

The daemon runs in Podman's existing rootless mount namespace, not in a newly unshared mount
namespace and not in a sandbox. It mounts each filesystem at
`<session_dir>/resources/<name>` before any container that binds it starts. Bind the same mount
read-only into all consumers. Do not relabel backing source trees with `:Z` or `:z`. The backend
proof must establish any SELinux mount-label requirements; disabling SELinux is not an automatic
fallback.

Under `podman unshare` the daemon is uid 0 of Podman's user namespace, so it can call `mount(2)`
itself. `fusermount3` and `user_allow_other` in `/etc/fuse.conf` should then not be needed; the
proof confirms it. The daemon must not hold its mounts in a session type that unmounts when
dropped, as `fuser`'s background session does.

`allow_other`, if needed, belongs to this host-side FUSE mount only. Without it the kernel admits
only a process whose real, effective and saved uid and gid all equal the mount owner's. The final
keep-id
user matches, but the OCI runtime may use different credentials while preparing its bind. The local
proof found that crun refused even the keep-id consumer's startup without `allow_other`. An
entrypoint
sidecar also keeps its image's own `USER` and may not match, so the proof tests both.

The supervisor cannot check the mount from where it runs. In the host's mount namespace
`<session_dir>/resources/<name>` is the empty directory underneath, so a `statfs` or a read there
succeeds whatever state the daemon is in. With `allow_other` the kernel also refuses a caller
outside the mount's user namespace. Readiness and health probes therefore run in a forked child
that joins the daemon's user and mount namespaces, as `crates/outrig/src/nsfork.rs` does for
containers.

### Protected state

The control socket and recovery registry live in a user-owned, mode-0700 host runtime directory,
outside every container-visible mount. Use an ordinary pathname Unix socket, never an abstract
socket. Check peer credentials for human requests. The daemon channel is not exposed there or in
the sandbox; it is an inherited capability of the supervisor.

Resource-enabled sessions require the session directory, its resource mountpoint parents, and its
logs to be outside every other container-visible host tree. Refuse an overlapping `--session-dir`
with a diagnostic before creating mounts. In particular, mode 0700 is not isolation from an agent
running as the same host UID through a workspace bind. Check aliases and path replacement, not
just lexical ancestry. Refuse sources that would expose the session directory or the runtime
registry, including a later human addition. Recheck the rule for late-started sidecars too.

The only deliberately exposed paths are the resource filesystem roots themselves. Recovery and
control records must not be accepted from the writable checkout, the FUSE tree, or an untrusted
`session.json`. The registry uses no-follow, owner-checked operations under its pinned parent.

### Human and agent operations

Proposed human CLI:

```sh
outrig resource ls [SESSION]
outrig resource add SESSION context /absolute/path/to/extra-docs
outrig resource rm SESSION context SOURCE_ID
```

`SESSION` is an exact session ID or an unambiguous part of one, as for other commands. It is looked
up in the recovery registry rather than the session store: a session a host program or a Rust
caller started has no `session.json`, and every session with resources has a registry entry. `ls`
with no session lists the live sessions that have resources.

`ls SESSION` returns slot names, destinations, source IDs, priorities, revision, and health. Human
output includes source paths; provide `--json` for scripts. The CLI talks to the running supervisor,
never edits a manifest to apply changes, and never starts or remounts a daemon on demand. A stale
session, protocol mismatch, absent slot, repeated addition, or already-revoked ID gets a distinct
result. `rm` of an already-revoked ID reports no change. An unknown ID is an error.

Agents use `runtime.resources`, which follows `runtime.plans`: `runtime.resources.view()`,
`await runtime.resources.add(name, path)` and `await runtime.resources.remove(source_id)`. The
controller on the host answers them; do not run an agent-facing filesystem daemon inside a
container. A session with no resources has no `runtime.resources`, and its model requests are the
same as without this feature. With no allowed roots, agents can view sources but cannot add them.

Agent additions must pass `agent-roots` admission. Agents may remove only agent-added grants in
their session, not seeds or human additions. This is a session-level grant class, not a promise of
per-agent isolation between children sharing the same filesystem.

The host decides a request's class by the channel it arrived on. All of a session's agents share
one interpreter and its protocol pipe, and their code can name any agent there, or `owner`. So
every request from the interpreter is an agent's, whatever sender it names, and the audit records
the agent ID as claimed, not verified. Never trust a requester field from call arguments. Human
requests cannot be synthesized through the agent adapter.

Agent lists expose source IDs and priorities but redact host paths the agent has not supplied.
Allowed roots and source paths are not automatically added to prompts, and an agent is not told when
someone else changes a source: it finds out from the directory or from `view()`.

## Audit and failure semantics

Write `<session_dir>/logs/resources.jsonl`, or `<log_dir>/resources.jsonl` for a Rust caller,
through one serialized writer. Each record includes a schema version, sequence, timestamp, session
identity, request ID, requester class/identity, slot, source ID when known, requested path and
admitted identity when available, operation, revision, and outcome/reason. Seeds, additions,
removals/revocations, and refused requests are recorded. Lifecycle failures and cleanup outcomes
are recorded when the audit sink is still available.

An accepted mutation has a durable intent record before publication and a durable outcome before
success is acknowledged. The daemon reports the revision at which it applied it. The intent gives
a crashed or disconnected request an honest "outcome unknown" state; an intent alone is not proof
of application. No state is replayed from audit records on restart. Read-only `ls` is not a
mutation, but an unauthorized control request is still a refusal to record.

If the intent cannot be persisted, do not apply the mutation. If the outcome cannot be persisted
after application, revoke an addition and let a removal stand, and tell the requester that the
effect may have occurred and the audit is incomplete. A denied request whose audit cannot be
written is still denied. After any of these the session accepts no further additions or removals.
It keeps running and its remaining sources keep serving, as the network audit keeps a session
running when it loses records. Report the failure at once and again at shutdown. While seeding,
before any container exists, an audit failure fails the launch instead.

Do not silently drop resource records into the general best-effort event subscriber path, and do
not make this feature depend on the deferred generic mandatory-audit-subscriber work. The log is an
operational record, not tamper-proof storage against the host user.

## Session lifecycle and recovery

The library's manager supplies one state machine to `Outrig`, to `SessionBuilder`, which `run-new`
uses, and to host-program sessions:

1. Validate declarations, host policy, protected paths, and backend support. Claim a private
   resource-owner lease and create a recovery entry before the first possible mount.
2. Start the daemon, pin its identity and namespace, mount every slot, and verify readiness through
   the filesystem, from inside its namespaces, not just a listening socket. Admit and audit seeds.
   A failure unwinds all prior work; no container is started against an unready or empty substitute
   directory.
3. Bind ready resources into the primary and declared sidecars. Keep one resource owner across
   all launch paths, late sidecars, and failure-retained containers.
4. Arm a daemon-exit/control-channel watcher before returning a running session. Unexpected daemon
   exit or loss of its channel ends the session with a resource diagnostic. A `SessionBuilder`
   session closes admission with a `ClosedBy` cause of its own, beside `InterpreterExited`.
   `Outrig` has no loop of its own, so it gives its owner something to await. FUSE mounts do not
   generate Podman death events. A bounded health probe additionally detects a daemon whose
   filesystem workers no longer answer.
5. On orderly stop, close resource mutation admission and disarm expected-exit notifications. Stop
   work, MCP servers and containers in their existing order, abandoned sidecars included, and
   detach each container's network interceptor where that order already does. Only after the last
   consumer's stop is confirmed, unmount in the owning namespace, stop/reap the daemon, and remove
   its registry entry. Finalize the session record and release its claim last.

Failure to confirm a container stop or unmount is a cleanup failure, not a clean shutdown. Preserve
recovery metadata, report the outstanding ownership, and record the session's failed/incomplete
cleanup outcome before releasing its liveness claim. Do not detach a mount from underneath a live
consumer just to make teardown appear complete. Shutdown budgets bound waits, not claims of
success. Field order must reflect ownership order, but is not sufficient: today's container
`Drop` starts detached removals. A resource-aware cleanup owner must sequence completion of those
removals before unmounting, or leave the recovery entry for the sweep.

The daemon watches an inherited supervisor-lifetime channel. On supervisor loss it stops serving
new reads and mutations and exits; it does not keep authorizing resources indefinitely. Mounts and
containers may survive and need recovery. Do not enable FUSE auto-unmount or run an unmounting
destructor on supervisor loss while consumers may still be alive. Killing a `podman unshare` wrapper
is not a reliable simulation of killing the daemon; tests target the daemon's recorded process
identity.

### Recoverable mounts, not Drop-only cleanup

Choose an explicit recovery sweep. A private registry entry records a random instance token, the
session ID, canonical session directory, resource names/mountpoints, mount identities and
filesystem names, namespace identity, daemon identity, and consumer selectors. Record intent before
mounting so a crash between mount and ready is discoverable. A PID or a pathname alone never
authorizes cleanup. Use a unique FUSE filesystem name containing the instance token and slot name.

`outrig clean` uses the registry alongside its current session/container sweeps, honoring its
session filter, age policy, and confirmation. Before unmounting, take the owner lease, recheck that
no consumer is running or paused, and verify the exact mount identity, filesystem type/name, and
namespace. If a check is unavailable, contradictory, or ambiguous, keep and report the entry. A live
session, a reused PID, a replaced path, or an unrelated mount must not be disturbed. Clean does not
start killing running containers to recover resources.

Unmount through the owning namespace with `umount2(2)`, so that `fusermount3` does not become a
host prerequisite. A dead daemon's process no longer leads to its namespace, so the sweep enters
Podman's through `podman unshare` and first compares its identity with the recorded one. A proven
dead/disconnected mount with no consumers may use a narrowly scoped lazy detach as a reported
recovery action, not as ordinary success. A vanished namespace means its mounts are gone, not
permission to unmount a same-named path elsewhere. Only remove directories and registry entries
after absence is confirmed. A live orphan daemon is stopped through its verified identity before
final removal; stale PID text must never cause a signal to an unrelated process.

Wire the same recovery primitive into session discard/removal and the panic sweep. Session deletion
must not recursively walk a live FUSE mount, lose the only recovery record, or remove logs before
cleanup is resolved. The panic sweep first removes its own label-scoped consumers, then attempts
bounded resource cleanup; if it cannot prove safety it leaves the registry for `clean`. Hard-kill
recovery must work even if the session record is missing or unreadable. An external actor racing
Podman starts is not made atomic by a preflight query: document that limit and refuse any unsafe or
busy unmount rather than claiming the query alone is a lock on container state.

### Other session features

- A `run-new` resource path is a **container-private virtual path**, like runtime payload paths,
  not a backing host path. Keep managed resource mounts separate from ordinary user mounts so
  bindings' same-path lowering does not rewrite or reject them. Update that contract's docs and
  tests: passing `/resources/context/file` to an arbitrary host binding does not translate it.
  Read it in the container and pass data when a host API needs the contents.
- Children using the same container share its resources. Separately launched sessions own separate
  catalogs and daemons even when configured with the same names and paths.
- Version one does not checkpoint live grants or FUSE state. Saving a session with resources, or
  putting one to sleep, is refused before anything is quiesced, and the session keeps running. No
  checkpoint therefore holds a grant, and a resumed session has none to restore: it starts with the
  sources its current configuration seeds. `[continuation]` saves on a cadence that would be refused
  every time, so a session with resources leaves the cadence off and says so once as it starts. This
  does not change continuation for sessions with no resources. Preserving resources across a save is
  follow-up work, not replaying old host authorization from a checkpoint.

## Preliminary spike: observations, not backend acceptance

An exploratory probe on 2026-12-22 used local rootless Podman 5.8.10, crun 1.28,
`fuse-overlayfs` reporting `1.13-dev`, libfuse/fusermount3 3.16.2, and kernel 7.0.0-43-generic.
The environment was a Fedora 43 container with `/dev/fuse` exposed; SELinux was disabled there.
`user_allow_other` was commented out in `/etc/fuse.conf`. The test image was Alpine 3.23.

Two temporary lower directories contained distinct text files. The union was mounted read-only
with `fuse-overlayfs -f -o lowerdir=<a>:<b>,ro <merged>`. The test container used
`--userns=keep-id --network=none --cap-drop=ALL --security-opt=no-new-privileges` and a read-only
bind from `<merged>` to `/resources/context`.

Observed:

- Mounting in the supervisor's namespace after Podman's rootless namespace already existed let
  the supervisor read both files, but `podman unshare` and the container saw the underlying empty
  directory. Container creation succeeded; a successful bind command alone proves too little.
- Running the union mount under `podman unshare` made the served files readable inside the keep-id
  container, owned there by UID/GID 1000. A write failed with `Read-only file system`. Mountinfo
  showed `user_id=0,group_id=0,default_permissions,allow_other`, although `allow_other` had not been
  requested on the command line. No host configuration was changed.
- Creating a new file in a lower tree did not make it readable in the live container during the
  probe. Removing a previously read file made a new open fail, while directory listing still
  returned the old name. This does not establish a portable cache timeout or a revocation contract.
- Terminating the outer `podman unshare` process did not terminate its FUSE child: reads continued.
  The probe did **not** demonstrate daemon-death detection or `ENOTCONN` recovery.
- The temporary container was removed, the union unmounted in its owning namespace, and no probe
  FUSE process remained. No repository implementation or host FUSE configuration was changed.

This was an ad hoc Podman container, not a complete OutRig session. It proves a promising placement,
not the final backend. In particular it does not prove that `allow_other` is unnecessary, that a
host-mounted filesystem can be used on every host, or that a custom daemon avoids a host FUSE
prerequisite. Nor does it cover Ubuntu 24.04, which ships Podman 4.9.3 and restricts unprivileged
user namespaces through AppArmor (`kernel.apparmor_restrict_unprivileged_userns=1`). Do not reset
Podman's shared namespace or change mount propagation to make a test pass: existing containers may
belong to the operator.

The first sub-issue turns this into a reproducible, cleanup-safe gate using the proposed custom
backend and a real OutRig session. Cover an already-running Podman namespace, the no-`allow_other`
and `allow_other` cases with effective mount options recorded, ownership, cache/revocation behavior,
an AppArmor host as above, and enforced SELinux where available. Record exactly when
`/etc/fuse.conf` needs `user_allow_other`, if it does. Never edit that file automatically. Stop and
revise this design if the proposed namespace, security, or revocation contract cannot be met.

## Local custom-backend proof

On 2026-12-23, the opt-in [proof runner](../../scripts/resource-proof/README.md) ran a custom daemon
through OutRig's internal, feature-gated entry point and a real `SessionBuilder` session. This is
**local evidence, not final acceptance of #1172**. Ordinary launches still have no resource backend.

The host was a Fedora 44 container, kernel `7.0.0-48-generic`, local rootless Podman 5.8.11 and crun
1.30. The test image was `docker.io/library/python:3.13-alpine`, image ID
`1acc583eae14dc672aeab2274861c1283ed5a631556b4417169588d4328a7f7a`. The entrypoint MCP sidecar used
the
same base with `USER 1234:1234`. AppArmor reported `runc (unconfined)`, with
`kernel.apparmor_restrict_unprivileged_userns=0`; Podman reported SELinux disabled.

The chosen crate is exactly `fuser` 0.23.0. Unlike its mount-owning session API, `Session::from_fd`
holds no mount to unmount on drop. The daemon performs `mount(2)` itself, drops all capabilities,
sets no-new-privileges, and serves the fd. `fuse3` 0.10.0 was considered but its `MountHandle` drops
by scheduling unmount and has no public fd-only session constructor. The pin and a repeat of this
proof on upgrades address fuser's rapid 0.x churn; they do not remove its maintenance risk. No
leaked mount-owning handle is used to suppress a destructor.

Reproduction commands, fixture construction, fault injection and recovery are in the runner's
README. The core commands after building the fixture images were:

```sh
cargo build -p outrig-cli --features resource-proof
python3 scripts/resource-proof/probe.py --run \
  --outrig "$PWD/target/debug/outrig" --output /tmp/outrig-resource-proof-run
python3 scripts/resource-proof/faults.py --run \
  --outrig "$PWD/target/debug/outrig" --output /tmp/outrig-resource-proof-faults
```

`state.json` records versions, image identities, namespace IDs, actual daemon PID/start time,
capability sets, UID/GID maps, container inspections, effective mountinfo and results. Each run
creates fresh names and retains its evidence outside the consumers. Observed:

- Podman's namespace existed before either mount. Both mounts succeeded there, without changing
  `/etc/fuse.conf`, namespace propagation, or sandbox security. `user_allow_other` was commented
  out.
  The daemon had `PATH=/nonexistent` and used no mount helper. `fusermount3` was installed on this
  host, so this is evidence for the helper-free syscall path, not a run on a host without the
  binary.
- Both effective mounts had `ro,nosuid,nodev,noexec,relatime` and FUSE options
  `ro,user_id=0,group_id=0,default_permissions`. The second mode additionally had `allow_other`.
  Without it, the daemon-namespace probe read successfully, but crun refused the keep-id session's
  bind setup with `cannot stat self/fd/...: Permission denied`. Neither consumer's access is claimed
  proved in that mode. **This runtime needs `allow_other` even before testing the sidecar's user.**
- With `allow_other`, the keep-id session read successfully as UID/GID 1000:1000 and the entrypoint
  sidecar as 1234:1234. A file owned by mapped 1:1 still reported policy-pinned 1000:1000 in the
  primary. Writes failed with `EROFS`; no device or capability was added to either launch.
- All daemon effective, permitted, inheritable, bounding and ambient capability sets were zero.
  Reading a mode-000 backing file failed with `EACCES`. No-new-privileges was set.
- An old direct-I/O descriptor saw a later host edit. An earlier negative lookup did not hide an
  added entry, and fresh directory iterations reflected addition and revocation. Entry and
  attribute TTLs were zero; ENOENT replies did not retain negative entries.
- Shared `mmap` failed with `ENODEV`. A private mapping was made and read before revocation. After
  marking the source revoked and synchronously invalidating its inodes outside the catalog lock,
  the mapping was accessed before any further descriptor read or lookup. That child died of
  `SIGBUS`, verified with `waitpid`, not inferred from a wrapper exit status. The old descriptor
  subsequently failed with `ESTALE`.
- A supervisor helper joined the actual daemon's pinned user namespace, then its mount namespace.
  Its health read returned `ok` while live and `ENOTCONN` when dead. Host `statvfs` and directory
  listing succeeded on the empty underlying directory in both states and could not tell them apart.
- Both SIGKILL of the actual daemon via pidfd and EOF on its private supervisor-lifetime channel
  left a dead mount while Podman still reported the primary running. Cleanup stopped the session
  and sidecar before unmounting in the owning namespace. The Podman wrapper's PID was not treated
  as the daemon's identity.
- Thirty-three injected failures/cancellations (an exception, SIGTERM and SIGKILL at eleven stages)
  left their cases clean, including a start interrupted before readiness. The session creator
  requires a version/nonce-checked grant sent only after its identity is durably journaled. The
  spawn-to-journal test holds the unrecorded creator stopped across supervisor death and successful
  recovery; resuming it consumes EOF without starting a session. Version-1 journals predate this
  barrier and are refused by recovery. The runner never unmounts merely because a daemon object
  was dropped.

### Outstanding prerequisites and supported-host boundary

The local proof does not close the following gates:

- **AppArmor:** run it on Ubuntu 24.04 / Podman 4.9.3 with unprivileged-user-namespace restrictions
  enforced. The Fedora container's unconfined result is not a substitute. Do not disable AppArmor
  or change its sysctl to make it pass.
- **SELinux:** enforcement and mount-label requirements remain untested. Treat enforced SELinux
  as an unaccepted backend prerequisite until the proof passes with a documented labeling policy;
  never fall back to disabling enforcement or relabeling source trees.
- **Helper absence:** the code path needs neither `fusermount3` nor `user_allow_other`, but a host
  with the helper physically absent has not been exercised here. Record that distinction when
  claiming a supported host configuration.

The runner requires host Python 3.12+ for namespace and pidfd primitives; that is a test dependency,
not a new runtime prerequisite for no-resource sessions. The internal daemon entry point is compiled
only with `outrig-cli/resource-proof`. Library embedders must still explicitly supply a trusted,
compatible host launcher; the proof uses the same OutRig executable, protocol version 1 and a
per-session nonce over inherited private pipes. This experiment introduces no public resource API
or production launcher discovery. The service and recovery work must not assume a wider supported
host set than these results establish.

## Implementation boundaries and parent acceptance

The GitHub sub-issues are intentionally separate from `plan/todo/`:

1. **Backend proof and daemon launch contract.** Prove namespace placement, credentials, caching,
   process identity, prerequisites, and reproducible cleanup before building a production service.
2. **Declarations and source admission.** Define config, provenance, allowlists, protected paths,
   source identities, union/revocation rules, and pure policy tests. Can proceed alongside the
   proof.
3. **Audited FUSE service.** Implement the private daemon, source catalog, control protocol,
   revocation, and required audit semantics using the first two results.
4. **Recovery ownership and sweep.** Implement protected registry/leases, identity-checked unmount,
   and clean/discard/panic integration before the service is wired into ordinary launches.
5. **`run-new` and library integration.** Give the library's launches one manager, bind before
   start, end sessions on daemon death, and order explicit and implicit teardown correctly.
6. **Human resource controls.** Implement `outrig resource add/rm/ls` against the live controller.
7. **Agent resource controls.** Expose the constrained `runtime.resources` to `run-new` agents, with
   trusted attribution, redaction, and denial auditing.
8. **Host programs.** Let a program declare resources for its own sessions with
   `outrig.Session(resources=...)`.

The service depends on proof and admission; recovery depends on the service; the integration uses
both. The last three depend on the integration and not on each other. Every sub-issue owns its
tests, API snapshots, and documentation for the surface it changes.

Since the last three can finish in any order, none of them owns the closing step. The parent does:
when all eight are done, check these cases together, and only then remove `TODO: Incomplete`.

- A real rootless keep-id `run-new` session reads a declared resource and cannot write it. A second
  consumer and a late sidecar share the same filesystem without extra daemons or mounts per bind.
- Host and permitted agent additions appear without a restart or container-side refresh. Removal
  invalidates open handles, private mappings, and negative/directory caches according to the
  documented contract.
- Killing the actual daemon ends an idle or busy session with a clear resource diagnostic,
  including a session with no sidecars.
- Ordered stop unmounts after all consumers stop. Startup cancellation, panic, supervisor `SIGKILL`,
  and a lost session record leave either no mount or an identity-checked, recoverable registry
  entry. After a `SIGKILL` of a real session, `outrig clean` reclaims its mount once its containers
  have stopped. A running or unrelated session is not affected by recovery.
- Outside-root requests, symlink/mount escapes, protected-state exposure, and agent removal of an
  operator grant are refused and audited. An audit failure stops further changes, permits none
  silently, and does not end the session.
- Source ownership cannot change the IDs reported inside keep-id containers. Namespace, FUSE,
  AppArmor and SELinux prerequisites and unsupported combinations have actionable diagnostics.
- A host program's session has the resources the program passed and not the configured ones, and
  `outrig resource` finds that session.
- `outrig run` and `outrig mcp` refuse a configuration that declares a resource, and name its file.
- No-resource sessions retain their existing behavior and prerequisites. The public docs, CLI help,
  self-documentation copies, config schemas, and public API snapshots agree with what shipped.

Resources in `outrig run` and `outrig mcp`, changing sources from a host program's own code,
read-write resources, automatic remount after daemon death, shared mappings, executable resources,
symlink support, dynamic slot creation, live grant checkpointing, remote/VM/rootful backends, and
`virtiofs` are out of scope. None is a reason to give the sandbox `/dev/fuse` or `CAP_SYS_ADMIN`.
