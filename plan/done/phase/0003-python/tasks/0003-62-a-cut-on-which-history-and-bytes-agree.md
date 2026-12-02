# 0003-62 -- A cut on which history and bytes agree

## Context

Three mechanisms order new work against the one-way close, and each has a hold the pause can
reuse. Rust's gate refuses a submission while `Table.closing` is set (`crates/outrig/src/python/
host.rs:971-987`, `submit`; `:494-500`, `Closing`; `:1763-1788`, `Table::close`), and a child's
runner opens no round once the session is closed (`crates/outrig/src/agent/runner.rs:74-76`). The
relay stops forwarding boundary requests when it closes, refuses what it holds and sends the
bindings process a control line behind the frames already forwarded
(`crates/outrig/src/python/hosted.rs:471-501`, `close`; `:592-662`, `first`); the bindings
process sets its flag when it reads that line (`crates/outrig/src/python/binding.py:292-304`,
`_control`; `:1738-1740`), and a live object's serving module takes the same line (`0003-36`).
The session's state moves `idle` to `closing` to `reported` with no way back
(`crates/outrig/src/harness/lifecycle.rs:1-10`, `:85-95`; `crates/outrig/src/harness/event.rs:
1022-1035`, `SessionState`). `shutdown` drains executions and forwarded calls until a deadline
(`crates/outrig/src/harness/session.rs:396-435`), and the bindings' stop lists what is left in the
process group (`crates/outrig/src/harness/report.rs:84-99`, `BindingStop::survivors`). The
workspace is a host directory (`crates/outrig/src/harness/builder.rs:723-771`, `same_paths`), so
its files are readable from the host without the interpreter. The builder takes owner-supplied
objects as traits -- `Secrets`, `Approver`, `SkillSource` (`builder.rs:187-191`, `:251-254`,
`:278-285`) -- and a host program reaches the engine over the owner protocol
(`crates/outrig/src/owner/mod.rs:12-28`). `0003-58` exports history at a quiescent boundary,
`0003-61` leaves a standing designation, `0003-53` gives an external channel's cut descriptors, and
`0003-54` places MCP services with the control `mcp-presenter.md` defines.

OR-SUS3 asks that one high-level request has OutRig "coordinate preparation, execution admission,
delivery mutation, interacting children and operations, selected-state capture, packaging and
storage" as internal phases; that "history and selected bytes must agree on the cut"; that
managed servers and background processes able to change selected state "require proven quiescence
or a sufficient explicit snapshot guarantee, even with no active RPC", since "a Python barrier
alone is insufficient"; that uncontrolled writers "require refusal or explicit degradation, not a
clean capture claim"; that "unrelated dirty files do not expand the selected set"; and that
"external operation uncertainty is recorded, not resolved by optimistic cancellation or replay".
`outrig-mcp-needs.md`, section 10.1 as corrected in 10.4, says the same of MCP writers for the
selected set.

**This task reverses a recorded decision, in part.** `lifecycle.md`, "Admission", says: "Once it
closes, a boundary request the owner has not forwarded to its binding is refused, a submission is
refused rather than run, and a child launch fails at once"; and the session's states run `idle`
to `closing` to `reported` with nothing returning from `closing` (`embedding.md`, "What the
embedder drives"). What this task adds beside them is a gate that holds new work while a cut is
established and reopens when the operation was a save or was abandoned. What it leaves as it is:
`close_admission()` (`session.rs:299-301`) stays one-way, the close stays the first step of a
shutdown, and "admission" keeps the design's meaning, the terminal close. The validation
(reversal 4, first part; the wording fix) found the gate additive -- "a session state between
`idle` and `closing` with a path back to `idle`, beside the one-way close", reusing the relay's
forwarding stop and the serving processes' flags -- and found that the requirements use
"admission" for both gates where the design's word means only the close (the conflict check's
tension 3). It also found that the agent's own tasks, `to_thread` workers and subprocesses are
writers the design lets outlive rounds, so a save-only cut needs the agent's cooperation in the
preparation round or a brief execution barrier (tension 6), and that a running hosted or
live-object call cannot be stopped (constraint 5), so a cut names it and refuses or degrades. The
adversarial review's issue 8 is the corollary: a facility the agent waits on returns promptly.
`continuation.md`, "The pause and the cut", designs what this task builds.

This task is two branches' worth. The first half is the pause: the hold and release in the gate,
the relay, the serving processes' control lines, the child runners and `Session::round`, with
the new states and their events. The second half is the drain, the writer quiescence, the barrier,
the capture, the manifest and the storage adapter. The seam is between the pause and the
drain-capture-package half: the first half is complete and testable on its own, with a save that
pauses and releases and captures nothing yet, and the maintainer may split the task there when it
is picked up, keeping this number for the first half.

## Goal

One owner call holds new work, drains and quiesces what can change the designated set, captures
history and designated bytes at one point, and hands an immutable package to a storage adapter, or
refuses or degrades naming the writer it could not control.

## Deliverables

- **The pause.** `Session::save(options)` (the spelling is this task's; `0003-63` finishes its
  outcomes and adds `sleep`) runs `0003-61`'s preparation round when the options ask for it, then
  moves the session into the pause -- `pausing` while running rounds end and the drain runs and
  `paused` while the cut is held, or one state (fork 1) -- published as every state is, with a path
  back to `idle`. The gate sits at the round boundary (fork 2): a round already running when the
  pause begins runs to its end with its submissions admitted, and no round opens while paused -- no
  child runner opens one, and `Session::round` answers that the session is paused. The pause is
  established when every running round has ended or the deadline passes; a round still running then
  makes the cut refuse naming it, or degrade under the options' policy. While paused the relay stops
  forwarding boundary requests and holds what arrives, within its bounds, forwarding bookkeeping as
  after the close; the bindings process and each live object's serving module are sent a control
  line that holds a request read after it rather than refusing it. A child launch and a request to a
  child queue as they do. Release forwards what was held, in order, sends the releasing control
  line, lets runners open rounds, and publishes `idle`. The pause is bounded by the operation's
  deadline.
- **`close_admission()` is unchanged**, and no path leads from `closing` back to `idle`; a close
  during a pause supersedes it, as the close rows below say.
- **The drain.** Running executions and forwarded hosted and MCP calls are given until the
  deadline. What still runs then is named -- an execution by `execid`, a hosted call by binding
  and member, an MCP call by service and tool, a live-object call by binding and member -- and the
  cut is refused, or degraded under the options' policy (fork 6).
- **Writers that can touch the designated set**, as `continuation.md` lists them: the bindings
  process, held, with every process left in its group listed and named as a possible writer; each
  MCP placement, paused or stopped through `mcp-presenter.md`'s control with its outcome
  reported, and one that cannot be controlled and can write under a designated path's mount named
  as uncontrolled; a live object's call running at the deadline named; and the agent's own tasks,
  threads and subprocesses, which the preparation round told it to finish, checked by a **brief
  execution barrier**: with no round open and none opening, each designated path's size and
  digest is read from the host mount, the barrier's interval passes (fork 3), and each is read
  again; a difference names an uncontrolled writer by path, and the loop's tasks and the
  interpreter's known subprocesses are listed beside it. No difference with a writer listed is
  `degraded` naming the writers, since nothing proved they were done, and refused under the clean
  policy; no difference and nothing listed is clean. A writer that cannot reach any designated
  path imposes nothing, and no undesignated file is read.
- **Capture and packaging.** After the barrier: `0003-58`'s export of each saved agent's store; each
  designated file read from the host mount into a staging directory OutRig owns (fork 4); each
  designated datum encoded; the manifest written -- the format version, the checkpoint identity
  `0003-63` finishes, the stream sequence of the cut, the designated set with each entry's digest
  and host path, the entries refused or unsupported, the writers quiesced and the writers named
  as uncontrolled, the restore obligations (`application-code.md`'s identity, each facility,
  channel and MCP service by name), and empty disposition and uncertainty lists for `0003-65` to
  fill. The package is then handed to the storage adapter as staged and is immutable from that
  point; a save releases the pause and returns.
- **Open work refuses the cut**, until `0003-65`: a request open on any child, a child that is not
  idle, or an external request owed a reply makes the cut refuse naming it. A save with no
  designation and no open work is a history-only save (fork 7).
- **The storage adapter's interface** (fork 5): a trait on the builder with a method that takes
  a staged package under its identity and a method that reads one back by identity; `0003-63`
  adds publication and acknowledgement. For a host program, a Python object passed to
  `outrig.Session(...)` whose methods the engine calls over the owner connection as requests the
  program answers, JSON crossing both ways and the package a Python object in the program. OutRig
  builds the test adapter its acceptance needs and no other; the CLI's is `0003-63`'s.
- **Cancellation.** An owner that abandons the operation before staging releases the pause and
  gets an outcome listing observed preparation effects: committed turns (including the boundary
  turn), current designations, and observed file-write attempts. This is explicitly incomplete
  for native/subprocess writes and writes through already-open descriptors; unrelated files are
  never scanned. The outcome claims no rollback. This observation contract was clarified by the
  maintainer when the task was picked up.
- **Events**: `session.state` gains the pause; `continuation.cut.staged` with the identity, the
  designated set and the writers listed; `continuation.cut.refused` and `continuation.cut.degraded`
  naming the blocker, or the writers listed and unproven; the adapter's calls as integration audit,
  with the identity and the outcome. Each added to `doc/reference/events.md` with its category.
- **`lifecycle.md`'s close table** gains rows: a pause in progress at the close is superseded --
  held submissions and requests are refused with the closing reason as the close refuses them, the
  releasing control line is not sent and the closing one is; a staged package at the close is
  kept, since the close discards nothing; a barrier or a capture in progress at the close is
  abandoned and the operation reports `failed`, the close as the reason.
- **`## Decisions` records the reversal**: the sentences quoted above and what was added beside
  each; that `close_admission()` is untouched; the state names; that the gate sits at the round
  boundary, and how each of the three mechanisms holds and releases; the barrier's interval; and the
  adapter's shape.
- `crates/outrig/public-api.txt` regenerated.

## Acceptance

Each is a mock-driven test unless it says otherwise.

- **The pause gates at the round boundary, and releases in order.** A save begins while a mock
  model's round runs: the round's next submission runs and its result reaches the model, the round
  ends, and the pause is established then; no round opens until the release, and one with a changed
  summary opens after it; a round that outlasts the deadline makes the save refuse naming it. A
  boundary request a loop task makes during the pause is forwarded after it, in the order made; the
  bindings fixture reads the holding line, holds a request read after it, and runs it after the
  releasing line; `round()` answers paused during and drives a round after; `session.state` reads
  `idle`, the pause's states, `idle`.
- **`close_admission()` during a pause** closes: held submissions and requests are refused with
  the closing reason, the session moves to `closing` and never back, and the operation reports
  `failed` naming the close.
- **The drain.** An execution that ends within the deadline is in the exported history; one that
  does not makes a save refuse naming its `execid`; a hosted call on the slow fixture binding
  still running at the deadline refuses naming the binding and member, or degrades under the
  policy with the call listed; `0003-36`'s live-object fixture does the same.
- **History and bytes agree.** The agent writes `index.json` in an execution, designates it, and
  the round ends; the save's exported history's last turn holds the write, and the captured bytes
  are the written bytes, with the digest in the manifest.
- **Unrelated dirty files are not captured.** A second file the agent wrote and did not
  designate is absent from the package and from the manifest.
- **An unproven writer degrades.** A loop task alive at the barrier with no difference in the
  designated set: the cut is `degraded` naming the task under the degraded policy and refused naming
  it under the clean one; with no task and no subprocess listed, the cut is clean.
- **A sidecar writer.** A test MCP placement (`0003-54`'s fixture) appending to a designated file
  with no call in flight: with the placement controllable, it is paused, the barrier passes, the
  package holds the bytes as of the pause, and the writer resumes after staging; with the
  placement marked uncontrollable, the cut refuses naming the service, or degrades under the
  policy with the service listed. A subprocess the agent started that keeps writing a designated
  file is found by the barrier: the cut refuses naming the path and lists the subprocess.
- **The bindings group.** With a fixture library that leaves a child process running, the cut
  lists the process beside the bindings process and degrades or refuses per policy.
- **Immutable once staged.** The test adapter's attempt to write into the staged package fails,
  and the manifest's digest matches the package after the session has run on.
- **Open work refuses.** A child holding a taken request, a running child, and an external
  request owed a reply (`0003-52`'s fixture) each make the cut refuse naming them.
- **Cancellation.** A save abandoned during preparation reopens. Its outcome lists committed
  preparation turns, the observed write attempt for the preparation file, and the current
  designation; it explicitly marks the effects incomplete and nothing is undone.
- **The adapters.** The test adapter receives a staged package under an identity and reads it
  back equal; a host program's Python adapter receives the same calls over the owner connection
  in a mock-model test, and the program-side object sees Python values.
- **Gated e2e, a real container, no model**: a session whose primary writes a file, designates it
  and is saved has the file's bytes in the package, read from the host mount.
- `crates/outrig/public-api.txt` regenerated; `cargo test --workspace`,
  `cargo clippy --all-targets`, `cargo fmt --check` pass.

## Design forks

1. **The pause's states -- Recommended: two, `pausing` for the drain and `paused` for the held
   cut**, so a monitor can tell a long drain from a held barrier. The alternative is one state.
2. **Where the gate sits -- Recommended: the round boundary.** A round running when the pause begins
   runs to its end and no round opens after it, so no submission is ever held or refused during a
   save: a held submission would hold the round open while the export refuses on a running round and
   the barrier waits for none to be open, and a refusal would reach the model as a result it acts
   on, teaching it something false in a session that continues. The alternative gates each
   submission, held until the release or refused with a reason, which is the close's shape and the
   deadlock's.
3. **The barrier's interval -- Open; recommended: a few hundred milliseconds, under a
   `[continuation]` key with a ceiling.** Longer catches slower writers and holds the session
   longer; the measurement that decides it is the writer the test suite can build.
4. **Where staging lives -- Recommended: a directory beside the session's log directory, owned
   by OutRig, handed to the adapter by path.** Bytes in memory are the alternative, and a
   designated directory can be large.
5. **The adapter's shape -- Recommended: a trait with `stage(identity, package)` and
   `read(identity)`, which `0003-63` extends with `publish` and `acknowledged`.** The alternative,
   one method that both stages and publishes, cannot tell staged from committed.
6. **Refuse or degrade by default -- Recommended: refuse, with `allow_degraded` in the options.**
   A clean claim is never made either way; refusal makes the owner choose degradation knowingly.
7. **A history-only save -- Recommended: allowed**, since a conversation is worth saving on its
   own and `0003-58`'s export is exactly that; the alternative requires a designation.

## Dependencies

- **Hard: `0003-53`, `0003-54`.** An external channel's cut descriptors; MCP placements and the
  control that pauses or stops one.
- **Hard: `0003-58`, `0003-61`.** The export the cut calls, and the designation it captures.
- **Hard: `0003-19`, `0003-22`.** The session API and its states; the relay.
- **Hard: `0003-29`.** The owner connection the host program's adapter is called over.
- **Soft: `0003-36`.** The live object's serving module takes the control lines where `0003-36` has
  landed; the bindings process's control line needs nothing of it, so the Rust path does not wait on
  it.
- **Hard: `0003-30`.** The children's registry the open-work refusal reads.
- **Soft: `0003-56`.** An MCP call's dispatch states, which name a call still in flight.
- **Soft: `0003-51`, `0003-52`.** External channels whose requests refuse the cut until the
  dispositions task that follows lands.

## See also

- `plan/phase/0003-python/continuation.md` -- "The pause and the cut", "What a package
  holds, and what it never holds", "Constraints carried from the validation".
- `plan/phase/0003-python/lifecycle.md` -- "Admission", "Closing a session", "The close table".
- `plan/phase/0003-python/execution-and-rounds.md` -- "No rollback, ever", "One at a time".
- `plan/phase/0003-python/hosted-objects.md` -- "Live objects", "Lifetime".
- `plan/next/cancel-a-running-hosted-call.md` -- why a running call is named, not stopped.
- `crates/outrig/src/python/host.rs`, `hosted.rs`, `binding.py`; `crates/outrig/src/harness/
  lifecycle.rs`, `session.rs`, `builder.rs`, `report.rs`; `crates/outrig/src/agent/runner.rs`.


## Decisions

- Add `pausing` and `paused` beside the terminal close, not a reopening of admission.
  The earlier lifecycle sentence, "Once it closes, a boundary request the owner has not
  forwarded to its binding is refused, a submission is refused rather than run, and a
  child launch fails at once", continues to describe the close. The reversible hold
  is separate. Likewise the embedding progression `idle -> closing -> reported` is
  extended beside it, not by an edge from `closing` back to `idle`.
  `close_admission()` remains one-way and unchanged.
- Gate model rounds, not submissions. Existing rounds retain submission admission;
  waiting child runners must re-read their summary after release. The relay holds
  boundary frames within its existing bounds and continues bookkeeping and replies.
  Serving modules acknowledge a holding control line; frames read after it wait for
  release, while close wakes them with the closing reason.
- The execution barrier defaults to 250 ms, configurable per save and clamped to
  10 ms through one second, inside the operation's shared deadline. No designated
  bytes are inferred from dirty workspace files.
- Choose fork 4's in-memory alternative: immutable owned package allocations with
  borrow-only accessors in Rust and read-only mappings/bytes in the host program.
  This avoids presenting same-user writable filesystem permissions as immutability.
  A save has an explicit byte budget (256 MiB by default); larger selected sets
  refuse rather than silently omitting bytes. The storage trait remains `stage`
  and `read`, with publication deliberately deferred.
- Resolve selected paths from pinned mount descriptors with Linux `openat2`, beneath
  the selected mount and without following symlinks. An unsupported kernel refuses
  instead of falling back to a path lookup vulnerable to ancestor replacement.

- Maintainer clarification: cancellation reports observed effects, not an exact filesystem
  inventory. Record write attempts without reading unrelated files; explicitly mark native,
  subprocess, already-open-descriptor and late effects as potentially incomplete.
- Cancellation observations use Python audit mutation intent, a bounded 1,024-entry host
  window, and committed store turns including the boundary turn. An attempt is never
  described as successful merely because the audit event preceded it.
- Owner services and live objects have no declared write-scope/quiescence contract. For
  selected files their background work is conservatively unproven, even when idle; MCP
  placements use their explicit write scopes and pause control instead.
- The reuse/quality/efficiency review was performed directly because this session has no
  installed `/simplify` skill. It consolidated the mock storage adapter, kept capture in a
  private session submodule, reused MCP control and the existing relay bounds, stopped retaining
  the first barrier read's file bytes, and preserved owner-established MCP holds on release.
- A cancelled placement-control future is not assumed cancelled externally. The round and
  relay pause releases immediately on refusal/cancellation; a cleanup task retains the save
  serialization guard while it attempts outstanding MCP resumes. Normal release reports
  resume failures rather than declaring the continuing session fully restored.


## Acceptance coverage

- Round-boundary hold and release: `save_waits_for_the_running_round_admits_its_next_submission_and_reopens`,
  `save_deadline_names_the_running_round_and_execution_and_releases`,
  `round_answers_paused_and_drives_new_work_after_release`,
  `pause_keeps_existing_rounds_and_releases_waiting_children`,
  `the_pause_releases_multiple_boundary_frames_in_fifo_order`, and
  `serving_module_holds_a_request_read_after_the_control_line`.
- Terminal close: `close_supersedes_a_held_cut_and_never_publishes_idle_after_closing` and
  `close_refuses_a_request_held_by_the_pause_and_release_does_not_reopen`.
- Drain: the running-round/deadline tests above,
  `save_names_a_forwarded_hosted_call_that_did_not_drain`, and
  `a_live_call_at_the_cut_is_named_without_cancelling_or_replaying_it`.
- Matching history/bytes, excluded dirty files, digests, and immutable allocations:
  `save_captures_matching_history_and_only_selected_bytes_immutably`.
- Unproven writers under both policies:
  `save_names_background_tasks_and_subprocesses_under_both_policies`.
- Sidecar and subprocess writers:
  `save_quiesces_a_sidecar_writer_without_an_active_rpc_and_resumes_it` (also preserves an
  owner's existing pause), and `save_barrier_names_a_path_changed_by_a_known_subprocess`.
- Bindings group: `save_lists_the_bindings_process_and_its_idle_background_child`.
- Open work: `save_refuses_and_names_a_running_child_and_its_taken_request` and
  `save_refuses_an_external_request_without_silently_disposing_it`.
- Cancellation observations and no rollback:
  `cancelled_save_reports_observed_preparation_effects_without_rollback` and
  `write_attempt_observations_are_bounded_and_never_designate_the_paths`.
- Storage adapters: `python_owner_stages_and_reads_immutable_packages`,
  `a_python_storage_adapter_receives_mock_model_history_and_copied_data`, and the Rust
  adapter/read-back assertions in the matching-history test.
- Gated container/no-model capture:
  `a_real_container_cut_reads_designated_bytes_from_the_host_mount_without_a_model`.
  It is feature-compiled here; running it requires podman, which is absent in this container.
- Safe path resolution, byte budgets, directories, and symlink replacement:
  `capture_only_selected_trees_and_refuses_symlink_replacement_and_limits` and
  `descriptor_resolution_cannot_escape_or_follow_symlinks`.
- Relay release is linearized under the lifecycle lock with the terminal close, so a
  published close cannot race its callbacks with a releasing control line. The cut's
  sequence is chosen under the selection lock against the exact designation captured.


## Verification

- The unfiltered `cargo test --workspace` run passed the library (2,514 tests, 11 ignored),
  library integration tests, and 829 CLI unit tests, but failed the existing CLI test
  `cli::run_new::tests::the_launch_leaves_mcp_servers_to_the_session`: podman is absent.
  The exact same failure was reproduced at original HEAD `6a7e860d` in a detached worktree
  outside the checkout; that worktree was removed afterward. The follow-up is
  `plan/next/cli-launch-lowering-requires-podman.md`.
- `cargo clippy --all-targets -- -D warnings`, `cargo fmt -- --check`, the doc-style audit,
  `git diff --check`, public-API regeneration and the public dependency-boundary integration
  test pass. The cancellation handle is OutRig-owned rather than exposing an executor token.
- `cargo check -p outrig --tests --features e2e` passes. The gated container test is not run:
  this environment has no podman.
- Write-attempt telemetry is enabled only for active save windows, including queued saves,
  rather than every ordinary execution. Identity-counted windows prevent overlapping owners
  from disabling one another's observation and avoid perturbing ordinary request scheduling.
- Explicit changed-summary coverage: `a_child_reads_the_changed_request_summary_only_after_save_releases`
  queues a request while storage holds the cut, asserts it is not answered while paused, and
  checks in the event stream that the child's subsequent model calls follow `idle` release.
- The complete workspace run with only the independently reproduced podman-dependent CLI
  baseline test excluded passes, including CLI integration tests and doctests. No task tests
  or known network tests were excluded.
- Final scoped-observer implementation: the workspace run with the single podman baseline
  exception passed 4,342 tests (11 ignored). The explicit changed-child-summary acceptance
  test was then added and passed separately; the final all-target clippy, formatting, doc audit,
  and whitespace checks pass. The scheduling-sensitive handle-notice follow-up is recorded in
  `plan/next/request-handle-collection-loop-handoff.md` rather than changing request semantics
  during this task.
- Maintainer confirmation: stage the completed full task with the independently reproduced
  podman-dependent CLI baseline exception documented above; committing remains the maintainer's.

- Post-implementation review: compare each captured entry in full at the barrier, including
  its file/directory kind and host mapping, not just its digest and byte length. An empty file
  and an empty directory both have the empty-byte digest and size zero. The deterministic
  `barrier_detects_empty_file_directory_swaps_with_identical_digests` regression captures real
  entries and checks both swap directions and unchanged-entry controls.
- Review correction verification: the new regression, 17 save-related tests, and both capture
  tests pass; all-target clippy with warnings denied, formatting, and whitespace checks pass.


### Additional review corrections

- Writable MCP host-mount declarations are conservatively treated as potential overlap. Lexical
  prefix disjointness is not proof against absolute symlinks, bind mounts, hard links, or mount
  source retargeting. This may pause an unrelated writable placement rather than make an
  unsupported clean claim; `Nothing` still imposes no writer requirement.
- Each quiesced placement now has a retained cut lease holding its control mutex through
  capture and storage staging. Owner resume, sibling controls, and reconnect cannot thaw it
  during that interval. The lease covers owner-prepaused placements too, restoring only pauses
  acquired by the cut, and survives cancellation until external control cleanup completes.
- Reaping a `Popen` parent cannot prove descendant absence. Keep bounded, session-wide ancestry
  uncertainty after exit, PID reuse, and originating-kernel retirement. Without a future lineage
  or snapshot guarantee, file saves require explicit degradation after such process activity;
  do not silently clear the writer. The global inventory is independent of the agent roster.
- File bytes serialize as base64 strings, with legacy integer arrays accepted on read. Rust
  bounds outgoing package size, and Python validates an exact worst-case compact read-back
  envelope before invoking owner storage. Oversized packages fail before owner staging, not
  after reporting a successful stage that cannot be read back.
- Regenerate the committed Python reference and add all four continuation event kinds to the
  renderer's exhaustive fixture. Verification runs both actual CI entry points, not only the
  width/link/spelling audit.

- Additional-review regressions pass: aliased writable mounts; owner resume during fresh and
  owner-existing cut pauses, on both completion and cancellation; an exited parent with a
  detached delayed-writing descendant; writer ancestry after the final kernel retires; base64
  and legacy-array decoding; transport preflight refusal before owner staging; and a real
  55 MiB `0xff` file saved and read back through the Python adapter.
- The revised implementation passes the workspace test suite with only the previously
  documented podman-dependent CLI test excluded. All-target clippy with warnings denied,
  formatting, the generated Python reference check, the width/link/spelling audit, all 107
  render-session tests, both public-API snapshots, and e2e-feature compilation pass.


### Mount-view, process-creation, persistence, and cancellation review

- Refuse ancestor selections spanning nested declared mounts or effective mounts read from the
  interpreter namespace's mount table. Do not walk hidden files in the parent's host directory;
  callers can designate mount-local roots/files separately. Failure to establish the effective
  mount table refuses capture rather than assuming a flat view.
- Track conservative ancestry for direct fork/forkpty and posix_spawn creation paths, including
  audit-supported low-level fork/exec paths. Ancestry stores metadata only, not `Popen` objects,
  preserving normal child reaping and PIPE descriptor finalization without a writer query.
- A Python storage adapter can persist `package.to_dict()` as JSON; a fresh adapter may return
  the reconstructed mapping. The mapping is decoded/validated rather than requiring the
  original private package object to remain alive.
- Blocking capture owns a clone of the save serialization guard until its filesystem operation
  exits. Cancelling the awaiting future sets a cooperative stop flag; directory traversal and
  64 KiB file reads check it between operations. Repeated abandoned saves cannot overlap
  capture workers while an uninterruptible read remains active.
- Cancelled release retains round and hosted gates until lease cleanup finishes or the original
  deadline expires. A lease's state slot remains locked through external thaw, so a cancelled
  release cannot mistake a detached, still-running thaw for completed cleanup.
- `SaveOutcome.staged` records storage confirmation independently of overall outcome. A later
  release error, cancellation, or close keeps that confirmation and identity and never emits
  `continuation.cut.refused`. Close/release linearization also determines the outcome instead
  of relying solely on an asynchronous close notification.
- Regression coverage: ancestor/nested and runtime-injected mount boundaries; direct fork and
  posix_spawn delayed writes; discarded Popen weak references, reaping, and closed PIPEs; fresh
  JSON adapter read-back; worker-held capture serialization and cooperative chunk cancellation;
  delayed-thaw cancellation before cleanup and at the original deadline; and post-stage thaw
  failure/close preserving the package without a refused event. PID metadata is restricted to
  integers so the ancestry observer itself cannot retain an arbitrary process object.
- Host traversal also uses `RESOLVE_NO_XDEV`, refusing host submount crossings (including
  same-filesystem bind mounts) rather than assuming that recursive host and container views
  coincide. This complements the effective container mount-boundary probe.
- The delayed-thaw cleanup rule supersedes the earlier immediate-reopen-on-cancellation
  decision: gates now remain held until cleanup completes or the original deadline expires.
- Final review verification passes on the revised source: workspace tests (only the previously
  documented podman-dependent CLI baseline excluded), all-target clippy with warnings denied,
  formatting/whitespace, generated Python reference, doc-style audit, all 107 renderer tests,
  both public-API snapshots, and e2e-feature compilation. Real-container execution remains
  unavailable without podman. Persistence is additionally tested with a fresh session/adapter
  returning an OrderedDict JSON reconstruction and immutable decoded metadata.


### Host-trusted observation and bounded cancellation review

- Replace the Python mount report with host-side kernel observation through an actual
  interpreter `/proc` pin established before agent code can run. Container startup resolves
  the pre-agent greeting PID against the container PID namespace; inability to verify that
  identity refuses file capture. Namespace roots, mount tables, and per-path device/inode/type
  identity are read outside agent-mutable Python. Equality with a mountpoint is not an exemption:
  replacing a previously designated file must still match its selected host object.
- Pin startup native threads and inspect later task membership/liveness through host kernel
  handles. Unverifiable live threads are uncontrolled, including secondary kernels and idle
  worker pools. Pinned task handles do not trust names or recycled TIDs; unreadable/truncated
  inventories fail closed. These conservative cases can require explicit file-save degradation.
- File cuts additionally hold interpreter execution with identity-safe pidfd signalling,
  verifying stopped native threads before reads and retaining the hold through staging. This
  is stronger than a Python-only barrier: patched task enumeration cannot authorize an
  in-process writer to execute during capture. This supersedes the earlier Python-only
  barrier assumption; round admission and `close_admission()` retain their existing semantics.
- Intercept `_posixsubprocess.fork_exec` and the stock subprocess alias directly, not only
  audit events absent on shipped Python 3.13. No public `__wrapped__` bypass is installed.
- Stage/read callbacks raising `asyncio.CancelledError` receive explicit error acknowledgements,
  rather than leaving engine requests pending until their deadlines.
- Cancellation diagnostics export only new, non-imported turns. Eligibility/size bounds are
  computed at commit, not after cancellation; a global 16-turn/64 KiB JSON budget and nonblocking
  store access bound copying and report known/unknown omission counts. This supersedes the
  earlier boundary-turn inclusion decision and avoids cloning retained history, call manifests,
  and carried metadata before discarding the prefix.
- Review regression coverage passes for patched Python `open`, mismatched kernel-visible file
  identity (including a mountpoint selection), escaped kernel mountpoint parsing, raw native
  threads, CPython 3.13 `spawnv_passfds`/fork_exec, a hidden Python task held through staging,
  self-cancelling stage/read callbacks, prior-history exclusion, large-new-turn omission, and
  busy-store diagnostics. Native signalling uses pidfds, not a check-then-kill PID race.
- Final revised-source verification: workspace tests pass with only the previously documented
  podman-dependent CLI baseline excluded (library: 2,545 passed, 11 ignored). All-target clippy
  with warnings denied, formatting/whitespace, generated Python reference, doc-style audit,
  all 107 renderer tests, API snapshots, and e2e compilation pass. Real-container execution
  remains unavailable in this environment without podman.


### Descendant containment and request-boundary review

- Python process-creation wrappers are diagnostic only, not evidence of descendant absence.
  File cuts freeze the owned primary container cgroup through capture and staging, including
  children created with recovered native callables. Immutable-ID freezer commands and retained
  execution leases finish/undo external control even when the owner abandons its await.
- Uncontained host-mode interpreters never claim a clean file cut from negative Python
  inventories. Clean host-test fixtures install an inherited kernel seccomp policy before exec
  that denies fork/vfork, process clone, alternate ABIs, and clone3 (ENOSYS preserves pthread's
  clone-thread fallback). Filter storage is allocated in the parent, not after fork. Unconfined
  fixtures remain explicitly unproven even if restored native fork_exec evades every recorder.
- Share a request-admission fence across owner asks, interpreter child-request registration,
  and external-channel reservations/sends. The final open-work check and cut sequence choice
  occur under that fence. Owner asks stay open before Python announces them; channel pushing
  reservations and backend flights are visible in one state read. Later admissions/events are
  strictly after the chosen sequence, with no undisposed request included inside it.
- Deterministic regression coverage includes the recovered-native-call bypass, kernel process
  denial despite wrapper restoration, owner asks awaiting announcement, and request publication
  blocked between the final check and sequence. A gated real-container test holds an unrecorded
  descendant while storage stages and verifies that it runs only after cgroup release.
- Final verification passes on this revision: workspace tests with only the previously
  documented podman-dependent CLI baseline excluded, all-target clippy with warnings denied,
  formatting/whitespace, generated Python reference and style audit, all 107 renderer tests,
  API snapshots, and e2e-feature compilation. The new real-container descendant-freeze test
  is compiled but cannot run here without podman. No request/capture regression is excluded.


### Final-decision, control-release, and terminal-close review

- Re-inventory native threads only after the owned execution stop is established as well as
  before it; a timer starting a raw worker during stop acquisition cannot disappear from the
  final uncontrolled-writer set.
- A timed-out owner await does not reopen admission while pause/unpause is pending. Cleanup
  retains gates until control resolves. Failed restoration latches the pause closed and the
  owner must close that unproven session. This supersedes the earlier original-deadline
  reopening rule; operation-result deadlines remain bounded, not external control effects.
- Service flight admission/end publication share the request-cut fence. The final decision
  checks in-flight calls, refusing clean staging or explicitly naming them under degradation.
  Child terminal transitions, their events, and backend-notice acknowledgements are fenced
  through publication too. Early request ends use the already-held fence without re-locking.
- Pending backend notices block a cut even after request positions have ended; backend
  acknowledgements/dispositions cannot be silently dropped.
- Terminal MCP close bounds its wait for a cut-owned host lock by the close/drain deadline.
  A missed deadline reports unproven stop and defers safe cleanup; stop reporting never waits
  again on that same unresolved lock.
- A repeated selected path is recognized before entry/depth-budget rejection, so a directory
  plus an already-contained file is legal at exactly 10,000 distinct entries.
- All seven targeted regressions pass, including a deterministic post-inventory native-thread
  start, pause/unpause completion beyond the abandoned wait, failed-release admission latch,
  a service dispatch after the initial drain, fenced terminal request publication, retrying
  settlement notices, bounded terminal MCP close, and 10,000 distinct entries plus a duplicate.
- Revised-source verification passes: workspace tests with only the previously documented
  podman-dependent CLI baseline excluded, all-target clippy with warnings denied, formatting,
  generated Python reference/style checks, all 107 renderer tests, API snapshots, and e2e
  compilation. Real-container execution remains unavailable without podman.


### Atomic loop inventory, denied launch, and backend-operation review

- File-cut task inventory and a reader-releasable loop park execute in one loop callback,
  without yielding to timers/tasks. Park leases register before requests are sent and are
  retained through execution/MCP restoration; releases are queued before reopening admission.
  This closes the interval between task inventory and native/container stop rather than
  guessing from another earlier sample. All host-known kernels, not just roster entries,
  participate. Held snapshots use bootstrap-pinned task accessors and fail closed on error.
- Track a Popen launch scope's native pre-PID EPERM denial separately from possible creation.
  Remove only observations for that proven failed attempt; nested/successful launches and
  failures after a PID was returned retain uncertainty. Rejected attempts no longer poison
  subsequent clean file cuts under the kernel no-children policy.
- Channel cut blockers include withdrawing and resolving backend operations even if an owner
  settlement already removed their request from outstanding/flights.
- External terminal-line forwarding and child event publication now share a single cut fence.
  Guarded child helpers avoid recursive acquisition for forwarded/early terminal lines.
- Regressions cover timer-to-task creation during the former inventory/stop gap, public task
  accessor replacement, denied Popen followed by a clean cut, a backend withdrawal surviving
  owner settlement, and refusal forwarding/publication around a chosen sequence.
- Revised-source verification passes: the four review regressions plus held-inventory and
  timer/native-boundary cases, the broader save suite, workspace tests (only the previously
  documented podman-dependent CLI baseline excluded), all-target clippy with warnings denied,
  formatting, generated Python reference/style checks, all 107 renderer tests, API snapshots,
  and e2e compilation. Real-container execution remains unavailable without podman.


### Accepted plain-send completion and precreation-validation review

- A channel finish owns the cut fence from flight removal through ChannelItemOutcome and the
  Python result handoff. Already-fenced synchronous send refusals use the guarded helper, not
  recursive mutex acquisition. An accepted backend send cannot disappear from cut work before
  its outcome belongs to the chosen prefix.
- Observe native fork_exec/posix_spawn boundaries instead of Popen's Python argument validation
  and stream setup. Popen() and invalid-bufsize TypeError paths create no observations at all.
  Native OSError before a child PID/application launch clears only that boundary's own attempt
  (including its matching audit); successful calls and later Popen exec failures retain their
  ancestry. Nested/different launch observations are not discarded; multiple matching audits
  remain conservative because they can include a nested saved-native launch.
- Focused regressions cover accepted-plain completion around the cut fence, invalid Popen
  arguments followed by clean file staging, posix_spawn/posix_spawnp ENOENT, successful native
  launches, failed post-fork Popen exec, kernel EPERM, and existing descendant-lifetime policy.
- Revised-source verification passes: focused completion/validation/native-outcome regressions,
  workspace tests (only the previously documented podman-dependent CLI baseline excluded),
  all-target clippy with warnings denied, formatting, generated Python reference/style checks,
  all 107 renderer tests, API snapshots, and e2e compilation. Real-container execution remains
  unavailable without podman.


### Outbound termination, launch validation, storage errors, and thaw results

- Outbound request termination owns the cut fence through removal, terminal publication,
  question updates, and backend handoff. A terminal request cannot disappear from blockers
  before its ChannelRequestEnded event belongs to the prefix.
- Native TypeError/ValueError validation failures clear tentative observations like native
  OSError failures, preserving the nested-audit conservative case. Observe fork/forkpty at
  their native wrapper boundary, not in the pre-fork hook; denied calls also close the
  execution descriptor whose parent after-fork hook will not run. BaseProcess.start itself
  performs validation/setup only: native routes record real creation, not rejected starts.
- Storage callback errors are converted to bounded, UTF-8-safe text before storage.reply.
  An unprintable/unencodable error takes a constant ASCII fallback. Stage and read return
  callback errors promptly, including surrogate-escaped filenames, not timeout later.
- CutLease shared state stores both its host lock and completed release Result. Cancellation
  of an await does not lose a later thaw failure. All release attempts observe the same
  result; incomplete/panicked control defaults to unproven. Cleanup cannot reopen admission
  merely because an earlier task emptied its host-lock slot.
- Targeted regressions cover fenced outbound termination; malformed native APIs and denied
  forks followed by clean saves; rejected/repeated multiprocessing start without losing real
  ancestry; surrogate/unprintable storage errors in stage/read; and cancellation during a
  thaw that fails, with round admission remaining held afterward.
- Preserve the useful multiprocessing creation label only after start returns successfully;
  native evidence still covers partial launches. Keep the default CPython fork warning from
  becoming new __main__ framework output merely because the call is now wrapped; explicit
  agent warning filters still override that default. Billing/fork/pool compatibility tests
  cover the unchanged output behavior.
- Final revised-source verification passes: all five targeted regressions, fork/billing/pool
  compatibility, workspace tests (only the previously documented podman-dependent CLI baseline
  excluded), all-target clippy with warnings denied, formatting, generated Python reference
  and doc-style checks, all 110 renderer tests, API snapshots, and e2e compilation. Real-container
  execution remains unavailable without podman.


### Audit rejection and consumed-receipt review

- Identify an agent audit hook's actual pre-syscall rejection by the propagated exception
  object and the active native-launch scope. Clear that attempt for arbitrary rejection
  exception classes, not arbitrary failures after a syscall. Nested successful launches keep
  their own observations; multiple matching saved-native audits remain conservative. Preserve
  opt-in hook tracing and original hook registration/error propagation.
- Plain-message consumption owns the cut fence from position/watermark change and notice
  queuing through MessageReceived publication. An existing notice worker's acknowledgement
  cannot overtake that receipt or make a cut observe acknowledgement without its receipt.
- Regressions cover an audit-rejected RuntimeError fork followed by clean file staging, a
  rejecting hook that first launches a real nested child, and consumed position/receipt/ack
  ordering around a selected cut sequence with an already-running notice worker.
- Revised-source verification passes: audit-rejection/nested-launch and consumed-receipt
  regressions, workspace tests (only the previously documented podman-dependent CLI baseline
  excluded), all-target clippy with warnings denied, formatting, generated Python reference
  and doc-style checks, all 110 renderer tests, API snapshots, and e2e compilation. Real-container
  execution remains unavailable without podman.


### Unsettled plain inbound push review

- Every Taken::Pushing reservation blocks a clean cut, regardless of channel kind. A
  successful plain queue entry remains allowed unread; it is not misclassified as an open
  request. Request unread/received/outstanding rules remain unchanged.
- Interpreter post-answer processing also owns the cut fence through reservation transition
  and any MessageRefused publication, so a late refusal cannot clear the blocker before its
  recorded answer belongs to the prefix.
- Regression coverage stages no package while a plain push is reserved, permits a clean
  history-only save after the actual queued post answer, and removes a refused reservation
  through actual posted() handling. A deterministic fence test keeps that refused push
  reserved until MessageRefused can be published in the same post-cut interval.
- Verification passes: reserved/queued/refused plain-post regressions, workspace tests (only
  the previously documented podman-dependent CLI baseline excluded), all-target clippy with
  warnings denied, formatting, generated Python reference/doc-style checks, all 110 renderer
  tests, API snapshots, and e2e compilation. Real-container execution remains unavailable
  without podman.


### Rebound asyncio registry review

- A saved Python asyncio.all_tasks function is not a stable inventory: on the shipped 3.13
  interpreter it resolves the mutable scheduled/eager registry names at call time. Held
  inventory instead snapshots the bootstrap-captured registry backing sets with the saved
  native set.copy operation and uses pinned task accessors to select this loop's tasks.
- Verify scheduled/eager alias identities in both asyncio.tasks and _asyncio, the asyncio.tasks
  module identity, and WeakSet backing-set identity. Changed/unsupported layouts fail closed
  through the existing incomplete-task-inventory outcome, never a clean absence claim.
- Regression retains a pending selected-file writer and rebinds the scheduled registry, eager
  registry, C-module alias, or WeakSet backing set. Every mutation refuses clean staging before
  the delayed write; restoring the original identity and finishing the writer permits staging.
  The earlier patched-public-all_tasks regression still passes.
- Verification passes: all registry-rebinding/restoration cases, the patched-public-function
  regression, workspace tests (only the previously documented podman-dependent CLI baseline
  excluded), all-target clippy with warnings denied, formatting, generated Python reference
  and doc-style checks, all 110 renderer tests, API snapshots, and e2e compilation. Real-container
  execution remains unavailable without podman.


### In-place task-registry removal review

- Registry identities alone do not establish membership completeness: discard/clear can leave
  a retained pending Task runnable but absent. Held inventory now uses the bootstrap-captured
  native gc.get_objects census of live Task objects, independent of asyncio set membership.
  Exact type ids and the saved native subclass enumerator cover direct C Task constructors
  and subclasses without consulting arbitrary objects' __class__ or metaclass hooks.
- Frozen GC generations are not enumerated and therefore refuse clean inventory, including
  a post-census visibility check. Unsupported Task implementations, changed registry layouts,
  and object/type bounds also remain unproven rather than certifying absence. Ordinary
  advisory task listing remains unchanged; the stronger census is used while the cut is held.
- Regression retains a runnable selected-file writer while discarding it, clearing the
  registry, clearing its backing set, constructing a raw Task, rebinding public gc.get_objects,
  or freezing GC generations. Every case refuses before the write. Finishing the writer and
  restoring normal GC visibility permits a clean save; prior rebinding/function-patch cases
  still pass.
- Verification passes: all in-place-removal/raw-constructor/GC-visibility cases, prior
  registry-rebinding and public-function patch regressions, workspace tests (only the previously
  documented podman-dependent CLI baseline excluded), all-target clippy with warnings denied,
  formatting, generated Python reference/doc-style checks, all 110 renderer tests, API snapshots,
  and e2e compilation. Real-container execution remains unavailable without podman.


### Collector integrity, primary commands, hosted admission epochs, and bounded channel checks

- The held task reader captures its collector at bootstrap with private copied function globals
  and pinned name/done/coroutine operations. It verifies bootstrap census binding identities
  rather than following an agent replacement of a main-module helper. Regression replaces
  the census, collector helper, and done predicate after discarding a retained writer; all
  refuse, restoring the bindings still names the pending writer, and finishing it permits a cut.
- Keep the command-specific inability to freeze independently pending until the same primary
  container cgroup is proven held. Only that proven hold supersedes this uncertainty; a host
  interpreter-only hold does not, and primary-control/acquisition failure retains command
  diagnostics. Other uncertainties are untouched. Coverage includes policy/failure assertions,
  an actual host-mode MCP command save, and a gated no-model primary-command writer capture
  that checks frozen staging and post-release resumption (compiled here; podman required to run).
- Record the pause generation when a relay admits a deferred call. Cut draining and the final
  cut check include all older admissions, even unsent frames; only unsent calls admitted during
  this exact pause are intentionally deferred. History-only save and relay regressions prove
  refusal of the old queue, acceptance of new deferred work, and correct handling at a later pause.
- Channel item mutations maintain a live push-reservation count, including early receipts and
  failed posts. Cut checks inspect only live fields, not snapshots or the lifetime item map;
  manifest obligations read channel names without building snapshots. A 100,000-ID regression
  checks bounded repeated cut reads and reservation/receipt/post/ack transitions.
- Verification passes: collector-replacement, hosted admission-epoch/history-only, primary
  command proof/host-only exclusion, and large-history channel regressions; workspace tests
  (only the previously documented podman-dependent CLI baseline excluded); all-target clippy
  with warnings denied; formatting; generated Python reference/doc-style checks; all 110
  renderer tests; API snapshots; and e2e compilation. The new primary-MCP-command cgroup fixture
  is feature-compiled, not executed: podman is unavailable in this environment.


### Empty live relay and in-process inventory review

- A save pauses every attached relay, an empty live relay included. It used to skip a relay that
  served nothing, so an object the owner injected after the save chose its relays could be called
  by a loop task and dispatched during a history-only cut, outside the drain and the final check.
  Paused, the relay defers that call past the cut and forwards it on release. The host program's
  serving module exists from session entry whenever RPyC does, so it acknowledges the pause.
  Regression: `history_only_cut_holds_a_call_to_an_object_injected_during_the_pause`.
- The held task census stays the interpreter's own report, and no further in-process hardening is
  added. Everything that produces and carries it -- the census, its closure and copied globals,
  `Kernel.tasks` and its defaults, the `_tasks` handler, `_send`, the loop -- is Python that agent
  code can rewrite. A hidden writer also need not be a task: a patched message handler can write
  when the release line arrives. Nothing that inspects a running interpreter can prove it will not
  write after release; only discarding its state could, and a save keeps the session running.
- Per `security.md`, "The threat model", the model is not assumed hostile, and capture and
  attribution hold against ordinary code. The cut's host-held facts (the frozen primary cgroup or
  held native threads, bytes read from the host mount, the host's thread inventory) hold against
  any code; the loop-task listing holds against ordinary code, and rewriting the interpreter's
  machinery to hide a task is deliberate evasion outside the model. A steered model gains nothing
  by it, since it writes the designated bytes itself before the cut. `security.md`,
  `continuation.md`, `doc/concepts/python-runtime.md` and the comment at the collector's install
  say so. The earlier registry, census and collector hardening stays, but is not claimed as a
  boundary.
- Rejected by the maintainer: treating every live interpreter as an unproven writer of
  designated files. It would hold against hostile code, but it contradicts this task's acceptance
  ("with no task and no subprocess listed, the cut is clean") and would make every file save
  degraded.
- Verification: the new regression fails before the relay fix (the call reaches the program with
  no pause line) and passes after it; the owner Python storage tests, whose sessions hold an empty
  live relay, pass while waiting on the program's pause acknowledgement. The workspace run outside
  the sandbox (only the previously documented podman-dependent CLI baseline excluded) passes,
  apart from two `run_program` tests that compare stderr and fail only because the shell set
  `RUST_LOG=debug`; both pass with it unset. All-target clippy with warnings denied, formatting,
  generated Python reference/doc-style checks, API snapshots, and e2e compilation pass.

### Injection during a held cut and ambiguous sidecar freeze review

- An owner's `session.inject` during a selected-file save stalled the save. The owner command
  loop awaited the bind inline, and the bind waits for the interpreter, which the cut holds; the
  same loop carries the storage reply the save waits for, so a working adapter missed the
  deadline. `Session::inject` now admits the name and sends the bind at the call, in the
  program's order, so the duplicate-name check and the relay's binding are not raced. Only the
  wait for every kernel is a future, which the loop spawns beside saves and assessments. The
  bind completes once the cut releases. Regression:
  `an_injection_during_a_held_cut_does_not_hold_up_its_storage_reply`.
- A sidecar freeze that errors may still have taken: `podman pause` can fail after pausing. That
  host state was `Held`, whose resume thawed nothing yet reported a proven resume. A cut lease
  retained for cleanup released through it, so the save reopened rounds beside a sidecar that
  may be frozen; the owner's own resume had the same flaw before this task. A failed freeze is
  now `Unsure`. Its resume, the cut lease's release and the close's stop read whether the
  container is paused (`podman container inspect --format {{.State.Paused}}`, bounded as a pause
  is). One read as paused, or that cannot be read, is thawed. The resume succeeds only when the
  container is read unpaused or the thaw succeeds; otherwise it fails, the services' calls stay
  held, and a save's cleanup keeps admission paused as it does for any unproven release. A later
  owner resume can retry it.
- No stop fallback: a sidecar is stopped only by the owner's quiesce or the session's close,
  never to settle a save's release.
- Verification: each regression fails without its fix and passes with it. The cut test covers
  a provable thaw (rounds reopen, the sidecar is thawed) and an unprovable one (the save fails
  with its staged identity, rounds stay paused). The owner's resume is covered by
  `a_resume_after_a_failed_freeze_resumes_only_what_it_proves_thawed`.
