# 0003-61 -- The agent designates what survives

## Context

Nothing in the runtime lets an agent say what of its own state must survive a session, and nothing
captures any of it. The workspace is a host directory mounted into the container: with bindings,
the container path becomes the host path so a path names one file on both sides
(`crates/outrig/src/harness/builder.rs:723-771`, `same_paths`), and otherwise `spec.workspace.host`
is where the container's `/workspace` is. A host-opened round with a fixed opening exists --
`Agent::opened` (`crates/outrig/src/agent/runner.rs:166-170`), the orienting round's `ORIENTING`
(`crates/outrig/src/agent/orientation.rs:358-362`), `0003-37`'s warning round -- and `0003-60`
makes such a round exempt from `0003-37`'s count. `runtime` is the object agent code acts through
(`crates/outrig/src/python/outrig/_interpreter.py:3840`, `Runtime`), and the serializable subset is
what a channel contract may carry, checked by `outrig.schema` (`messages.md`, "Contracts").

OR-SUS2 asks that, for a sleep, the model is told the interpreter will restart and given a
bounded opportunity "to identify/designate and prepare important files or supported state,
possibly none"; that for a save-only checkpoint preparation "concerns possible recovery from that
save, while the current interpreter continues", without "falsely announc[ing] an imminent
restart"; that OutRig "never infer[s] unselected files or automatically capture[s] dirty/untracked
files or the whole workspace from scans/Git status"; that the notice and the preparation are
preserved in history; that omitted or unsupported selections are reported; and that "facility
associations, channels and application-code identity are not files the LLM must rediscover". Its
open choices are the designation API and whether periodic saves reuse or refresh the selection.
The planning's authoritative correction (`decisions.md`, section 8;
`preservation-correction-summary.md`) puts the choice with the agent and leaves the API open.

The validation found that the designate-and-prepare notice is a host-opened round like `0003-37`'s
warning round, which must be exempt from its count (the conflict check's tension 2), and that a
save-only cut needs the agent's cooperation in this round or a brief execution barrier for the
designated set, since the agent's own tasks, `to_thread` workers and subprocesses outlive rounds
(tension 6). `continuation.md`, "Designation", designs what this task builds; `0003-62` consumes
the standing designation at the cut.

## Goal

Before a sleep or a save, the agent is told which it is and designates the files and data that
must survive, or none, through a runtime API whose result is recorded, and nothing is captured
that it did not designate.

## Deliverables

- **The runtime API** (the spelling is fork 1), reachable from any execution of any agent: a call
  that designates paths and data, one that withdraws, and one that reads back the standing
  designation. A path is a container path under a mounted directory -- the workspace or a mount
  -- naming a regular file or a directory, recorded with the host path the cut will read; a datum
  is a value in the serializable subset under a name, checked by `outrig.schema` as a channel
  contract is. A path outside every mount, a path that is neither a file nor a directory under
  one, a datum outside the subset, and a reference to a live object, a hosted proxy or a facility
  are refused at the call with the reason, and nothing is recorded for them. The designation is
  the session's, each entry attributed to the agent that made it, and stands until withdrawn or
  the session ends; `help()` on the namespace says what it is for and what it refuses.
- **The preparation round**, opened by the host on the primary, or on each root agent of a
  session with none, as `0003-60`'s consultation round is, exempt from `0003-37`'s count and
  moving no baseline. Its fixed opening states which operation this is; what is designated so far,
  by path and name; that OutRig carries the facilities, channels, services and application code
  without designation; that an undesignated file is not promised to survive and that nothing is
  inferred from the workspace; and that the agent's own tasks, threads and subprocesses that write
  to what it designates must finish or stop before the round ends. The sleep opening says the
  interpreter will restart and that every name in the namespace will be gone; the save opening
  says the save is a point a later session may continue from while this interpreter runs on, and
  never that a restart is imminent. Drafts, for the task to tune:

  > [outrig] this session will be put to sleep: the interpreter will restart in a new session,
  > every variable you hold will be gone, and your conversation will be restored. Designate the
  > files and data that must survive -- or none -- with `runtime.continuation.designate(...)`;
  > so far you have designated nothing. Prepare them now: write what is in memory that matters
  > to a file and designate it, and finish or stop any task, thread or subprocess still writing
  > to what you designate. Files you do not designate are not promised to survive; nothing is
  > inferred from the workspace. Your bindings, channels, services and application code come
  > back without designation.

  > [outrig] a save is being taken: a later session may continue from it, and this interpreter
  > runs on afterwards. Check what you have designated for recovery -- so far `index.json` and
  > the datum `ticket` -- and change it with `runtime.continuation.designate(...)` or
  > `.withdraw(...)` if what matters has changed; finish or stop any task still writing to what
  > you designate. Nothing restarts now.

- **Recording.** The round, the designation calls it makes and whatever the agent ran to prepare
  are turns of history as any round's are, so the resumed model reads its own preparation. When
  the round ends, the host reads the standing designation and emits `continuation.designated`
  with each path and host path, each datum's name and type, each entry's agent, and every refusal
  the round's executions met; `0003-62`'s manifest lists what was designated, what was captured,
  and what was refused or unsupported.
- **Reuse or refresh** for a periodic save, per fork 2, exposed as an option on the operation
  `0003-62` builds.
- **The orientation** gains one sentence in `rest()` (`crates/outrig/src/agent/orientation.rs:
  111`) naming the API and that it exists for saves and sleeps, costed as every preamble sentence
  is; nothing more, since the round carries the instruction when it matters.
- **Events**: `continuation.designated`, execution diagnostics, added to `doc/reference/events.md`.
- **`lifecycle.md`'s close table** gains a row: a preparation round running at the close runs on
  as any round does; the standing designation ends with the session, since no cut was taken.
- **`## Decisions` records** the API's spelling, the reuse-or-refresh choice, what "supported
  data" means, and which agents the round reaches.
- `crates/outrig/public-api.txt` regenerated, for the event.

## Acceptance

Each is a mock-driven test unless it says otherwise.

- **The maintainer's example.** The mock agent writes `index.json` under the workspace and
  designates it with a datum `ticket = {"upload": "u-42"}`; the read-back lists both with the
  file's host path; a second dirty file the agent wrote and did not designate is not in the
  designation; `continuation.designated` names the two entries and the agent that made them.
- **Explicitly none.** A round in which the agent designates nothing ends with an empty
  designation and an event saying so.
- **Refusals.** A path outside every mount, a path to a socket, a datum holding a set, and a
  proxy to a fixture binding are each refused at the call with a message naming the reason, and
  none is recorded; the round's result carries the refusal, and the event counts it.
- **Two openings.** The sleep round's opening says the interpreter will restart and names the
  standing designation; the save round's opening says the interpreter runs on and never says
  "restart"; both name the API and the undesignated-files rule. Asserted on the text.
- **The round is exempt.** A request child that took a request and would be warned next is
  given a preparation round: it opens, ends, and is followed by the warning and the cancel as
  without it; no attempt is counted.
- **Recorded in history.** The exported history (`0003-58`) of a session that ran a sleep round
  holds the opening as the round's prompt and the designation call in a turn's source.
- **Reuse or refresh**, as fork 2 decides, with a test per branch of the option.
- **Attribution.** A child that designates a datum has the entry attributed to its agent id, and
  the primary's read-back lists it as the session's.
- `crates/outrig/public-api.txt` regenerated; `cargo test --workspace`,
  `cargo clippy --all-targets`, `cargo fmt --check` pass.

## Design forks

1. **The API's namespace and spelling -- Decided: `runtime.continuation` with
   `designate(paths=(), data={})`, `withdraw(paths=(), data=())` and `designated()`.** A namespace
   keeps the three names together under one `help()` and leaves `runtime`'s top level as it is;
   the alternative, `runtime.preserve(...)`, reads as a promise the runtime does not make.
2. **Periodic saves refresh by default -- Decided with the maintainer:** open a preparation
   round before each save unless the owner explicitly requests reuse of a standing selection.
   The first save asks even with reuse requested; an explicitly empty selection can be reused.
   A sleep always prepares. File selection names paths for new bytes at the later cut, but
   data is a copy at designation time and can go stale without a review/update.
3. **Supported data -- Decided: the serializable subset, checked by `outrig.schema`**, since
   it is the one shape every side of this system already decodes. The alternative, opaque JSON
   text, moves the check to the agent and loses the type.
4. **Whether a local child may designate -- Decided: yes, attributed**, since a child that
   built an index should be able to say so without its parent's help. The alternative confines
   the API to root agents and asks parents to relay.
5. **Which agents the round reaches -- Decided: the primary, or each root agent of a session
   with none**, as `0003-60`'s fork 5 has it; a child is ended or refuses the cut (`0003-65`).

## Dependencies

- **Hard: `0003-39`.** The API is interpreter code.
- **Hard: `0003-60`.** The host-opened round with a fixed opening and its exemption from
  `0003-37`'s count.
- **Hard: `0003-26`.** `outrig.schema`, which checks a datum.
- **Hard: `0003-34`, `0003-37`.** Agent classes, and the rule the round is exempt from.
- **Soft: `0003-35`, `0003-46`.** Root agents the round reaches.
- **Soft: `0003-42`.** Facility references, which the opening says come back without designation.

## See also

- `plan/phase/0003-python/continuation.md` -- "Designation", "What a package holds, and
  what it never holds".
- `plan/phase/0003-python/messages.md` -- "Contracts", the serializable subset.
- `plan/phase/0003-python/agent-classes.md` -- "The child's rounds".
- `plan/todo/0003-37-a-request-is-worked-on-or-cancelled.md` -- the warning round's shape.
- `crates/outrig/src/agent/orientation.rs`, `runner.rs`; `crates/outrig/src/harness/builder.rs`
  (`same_paths`); `crates/outrig/src/python/outrig/_interpreter.py` (`Runtime`).

## Decisions

- The API is `runtime.continuation.designate(paths=(), data=None)`,
  `withdraw(paths=(), data=())`, and `designated()`. It selects recovery state; it does not
  promise capture. Paths select files/directories for the later cut; data is copied as JSON at
  the call, not retained as live Python references. Data uses the existing serializable-subset
  walker, including schema-checked dataclasses, with its descriptive type retained.
- The maintainer chose a preparation round before every save by default. An owner may explicitly
  reuse the standing selection for cheaper frequent saves; a sleep always prepares. Reuse reads
  new file bytes at the later cut, but reuses copied datum values until the agent updates them.
- The selection is session-wide and shared: any agent, including a local child, may designate,
  replace, or withdraw an entry. A replacement is attributed to its latest designator. This does
  not add a new parent/child permission model beside the shared workspace. Datum names and
  normalized container paths are session-wide keys.
- Preparation reaches the primary, or every owner-constructed root when there is no primary.
  It reuses the advisory round's exemption, preserving request baselines and attempt counts.

- Each API call is atomic: an unsupported entry leaves every earlier selection unchanged, and
  its refusal is retained for the preparation result. The standing selection is bounded to
  1 MiB of encoded JSON, including metadata, across calls; there is no workspace scan. Host
  mappings come from the finalized launch specification after `same_paths`, with the longest
  mount prefix winning; the host checks file kind and rejects symlink escapes. The later cut
  must revalidate, since selection is not a filesystem snapshot.
- `Session::prepare(PrepareOptions)` exposes preparation without pretending to implement save
  or sleep. It returns `Fact<Preparation>`; a deadline or close ends the owner's wait, not a
  queued/running round. Preparations serialize, and completion emits `continuation.designated`
  even if the owner stopped waiting. The event logs datum names/types/agents, not their values.
  The later capture operation must refuse a cut while preparation is still running or failed.
- A successfully completed review with no API calls counts as selecting none when no entries
  existed; read-back alone does not. An empty `designate()` does not clear prior entries, and
  withdrawal works even after a file is deleted. Releasing a child leaves its selection intact.
- The orientation adds only the API's existence and purpose (one sentence, nine words), costed
  with the rest of the system prompt by the existing model-request estimation path; the round
  and namespace help carry signatures, refusal rules and preparation instructions.

- Symlinks resolve on the container side so an absolute container symlink does not accidentally
  resolve against the host's root. Both requested and resolved container paths must be in a
  declared mount; the selected key keeps the requested path, while read-back records the mapped
  target the cut will read. Directory descendants are not scanned during designation.

## Acceptance evidence

- Maintainer's example and exported history:
  `designation_selects_only_explicit_files_and_copied_data_and_records_history` checks the
  selected host mapping, copied upload ticket, excluded dirty file, attributed event, first
  prompt, tool-call source, and assessment read-back.
- Explicitly none: `designation_a_text_only_none_is_recorded_and_can_be_reused` checks a
  text-only round's empty event and selection. `designation_save_refreshes_by_default_and_sleep_never_reuses`
  also covers an empty API call, first-save preparation, explicit reuse, default refresh and
  mandatory sleep preparation.
- Refusals: `designation_refusals_are_atomic_and_reported_by_the_round` checks an unmounted
  file, socket, set and live Python object, including event/result refusal counts;
  `continuation_refuses_hosted_proxies_and_facility_references` uses the real fixture binding
  and a facility reference. `designation_data_updates_and_withdrawal_are_shared_and_schema_checked`
  checks valid/invalid dataclasses, copied values, replacement, symlinks and deleted-file
  withdrawal. Host registry unit tests cover nested mounts, mapped targets, escapes and size.
- Both notices: `designation_openings_distinguish_sleep_and_save_and_name_existing_state`
  asserts operation-specific text, standing names, API, writers and undesignated-file rule.
- Exemption: `preparation_does_not_advance_a_request_warning_baseline` checks the warning and
  cancellation sequence and the request's recorded attempt rounds, sharing the original
  consultation test's assertions.
- Attribution: `a_childs_continuation_designation_is_shared_and_attributed` checks a local
  child's entry in the primary's read-back after release, then shared withdrawal;
  `preparation_reaches_each_root_and_attributes_its_designation` checks both root recipients.
- Bounds and close: `designation_timeout_is_not_completed_preparation_and_the_round_records_its_late_result`
  and `preparation_in_progress_at_close_is_unavailable` check missing results rather than
  false preparation success. The existing whole-runtime-help test guards discovery size.
- Review for reuse, quality and efficiency was performed directly because this session has no
  `/simplify` skill. Preparation reuses the consultation runner's exemption and conversation
  gate; schema validation reuses the agent-input walker. No workspace enumeration or new
  parent/child permission system was introduced. Queued host rounds are settled when their
  recipient is released or admission closes.

## Verification environment

- The unwrapped workspace run exposed an actual regression in `help(runtime)` length for a work
  child. The runtime overview was shortened, preserving its discovery links, and the existing
  whole-help test passes on the final code.
- This container's PID 1 does not reap orphans. A process-cleanup test fails with a leftover
  `sleep Z` on the untouched baseline `726026e8` as well, and passes under a temporary Linux
  subreaper wrapper. The final workspace verification uses that wrapper outside the checkout;
  no reaper workaround is part of the implementation.
- The no-conntrack listener-refusal test is excluded from that final run, as documented by the
  environment. The ordinary command was also run, so this limitation was observed rather than
  silently hidden. Container e2e tests were not enabled.

- The CLI's `the_launch_leaves_mcp_servers_to_the_session` also fails unchanged on the detached
  baseline: despite its comment, it invokes `podman image exists` and this container has no
  `podman`. It is the only other test excluded from final workspace verification. No fake
  container engine was used to make it appear exercised.
- `cargo clippy --all-targets -- -D warnings`, `cargo fmt -- --check`, both public-API snapshot
  gates, the doc-style audit and the renderer's 107 tests pass. Cargo emits existing manifest
  unused-dependency notices separately from rustc/clippy warnings.

- Final workspace run passed with eight test threads under the temporary subreaper, excluding
  only the no-conntrack test and the baseline-confirmed missing-podman CLI test. It includes
  2,328 passing library unit tests, 776 passing CLI unit tests, the integration suites and
  doctests; the existing ignored tests remain ignored. All acceptance tests listed above ran.

## Review corrections

The maintainer's review rejected the initial implementation. The following corrections supersede
its unqualified serializable-subset and refusal-retention descriptions above:

- Supported copied integers are exactly `-2**63` through `2**64 - 1`, the exact integer range
  Rust's JSON representation supports. Validate the walker's JSON form, including dataclass
  encodings, before transmission. Larger integers, nesting beyond 64 levels including metadata,
  and surrogate code points anywhere in values, keys, names or paths are refused atomically;
  nothing is rounded or sanitized into a different selection.
- Continuation requests have shallow envelopes containing JSON payload text. The host parses that
  text inside the error-producing continuation handler. A malformed, excessively nested or
  unrepresentable payload is answered and recorded, not silently dropped by protocol dispatch.
- Refusal windows use monotonic sequence numbers rather than vector indexes. The host retains at
  most 64 details with at most 1 KiB of UTF-8 reason text each, including calls outside preparation.
  Reasons keep both context and cause without retaining a large allocation's capacity. Results
  and events expose `refusals_omitted`; the total is retained plus omitted. Obsolete details are
  retired at window boundaries and overflow does not invalidate an active window.
- Host-round replies preserve the stop reason. Preparation reports any stopped round as
  unavailable, including a preflight budget/request-limit stop with no model call, and stamps
  review time only after natural completion. The advisory assessment retains its prior behavior.
- Failed root launch removes that root's queued host-round senders before the node disappears.
  A timed-out preparation therefore finishes and releases its mutex after construction fails,
  rather than blocking every subsequent preparation until the session closes.
- Finalized container destinations use `fold_container_path`. Relative and parent-containing
  host sources resolve with filesystem semantics before launch, not `lexical`; both launch and
  selection use the identical result. Existing unambiguous absolute aliases retain their spelling
  so bindings' same-path convention is preserved.
- Resolve an agent's original path spelling before lexical normalization. If normalization would
  change its symlink target, refuse the whole call and ask for the resolved path, for designation
  and withdrawal alike. Never silently select a hidden file with the same normalized name.
- Embedded Python assertions now have a mandatory end-of-script marker checked in tool results,
  not tool-call source, in addition to Rust state assertions. A deliberate `assert False` test
  proves that a canned model text reply cannot make a failed execution pass.

Regression coverage:

- `designation_transport_refuses_lossy_numbers_unicode_and_excessive_depth` checks boundary
  integers and exact read-back, out-of-range integers (including dataclasses), depth and Unicode.
- `designation_malformed_inner_json_is_answered_and_does_not_strand_preparation` bypasses local
  validation to exercise host refusals, then verifies another preparation can finish.
- `refusal_retention_is_bounded_and_sequence_windows_survive_eviction` checks host allocation
  bounds before/during/after windows; `designation_refusal_overflow_is_explicit_in_result_and_event`
  checks the overflow counts on the real interpreter path.
- `failed_root_launch_retires_queued_preparation_and_releases_the_gate` gates a constructor's
  failure while preparation is queued, then successfully prepares a healthy root.
- `stopped_primary_preparation_is_not_reviewed_or_reused` covers spent token and request budgets;
  `stopped_root_preparation_is_not_a_completed_review` covers a root's tool-call stop.
- `selection_mounts_use_the_exact_normalized_launch_sources_and_destinations` checks folded
  top-level/nested destinations, a hidden unrelated file, leading-parent relative sources and
  symlink/parent host resolution. `normalizing_mount_sources_preserves_absolute_aliases_for_bindings`
  guards the existing binding convention.
- `designation_symlink_parent_spellings_are_refused_without_selecting_the_wrong_file` checks
  original agent path semantics with both candidate files present.
- `designation_script_guard_rejects_a_mock_reply_after_python_assertion_failure` proves the
  strengthened script-result guard detects a Python assertion failure.

The pre-existing surrogate-key failure on external channels is recorded separately in
`plan/next/refuse-unrepresentable-channel-keys.md`; continuation does not change that shared
sanitizer incidentally.

Review verification passed: 2,339 library unit tests and 776 CLI unit tests, plus integration
suites and doctests, using the same temporary subreaper and two baseline-confirmed environment
exclusions recorded above. All 11 new regression tests ran. Strict clippy, fmt, doc-style audit,
public-API snapshots and all 107 renderer tests also pass on the corrected code.

## Second review corrections

A further review found that mutation timestamps still bypassed the first review, large selections
were copied into openings without a bound, and a changed mount-source pathname could refer to a
different directory from the one actually bound. The corrections are:

- `Designation::reviewed_at` is separate from `at`. Only a naturally completed preparation of the
  current selection grants reuse. Proactive designation is not a review; changing entries or
  copied data clears eligibility, while unchanged/no-op API calls preserve it. A fresh review
  clears eligibility until completion, so a stopped refresh cannot leave an older review current.
  File-content changes alone do not change the selected set; the later cut reads new bytes.
- The opening summarizes selection counts and at most three escaped name previews in at most
  512 UTF-8 bytes, and names `runtime.continuation.designated()` for the complete selection.
  It never builds an unbounded full-list string and clips no preparation/writer instructions.
- Mount source descriptors are pinned before `Outrig::launch`, then carried into `Session` rather
  than reopened after launch. An `O_PATH` descriptor keeps the original device/inode alive;
  lookups verify that the source pathname still identifies it. The interpreter supplies actual
  container root/file identities, checked against the pinned root and mapped file, including
  the case where a file is hard-linked under a different directory. Changed/retargeted sources
  are refused instead of silently becoming new bindings. Late interpreter handles hold only
  weak callback references, so they cannot retain source descriptors after the session ends.
- Read-back remains a record of the standing choice, not permanent proof that its host path still
  works. Capture must revalidate against pinned mappings; it is still a later task. Withdrawal
  can remove stale choices even if a source has changed.

Regressions added:

- `proactive_designation_does_not_skip_the_first_save_review` and
  `a_stopped_rounds_designation_does_not_qualify_for_reuse` require the first real review despite
  an existing mutation timestamp. `a_failed_refresh_revokes_reuse_until_another_review_completes`
  also guards an interrupted refresh after an earlier successful review.
- `only_a_completed_review_of_the_current_selection_permits_reuse` distinguishes changes from
  no-op mutations and verifies that withdrawing entries revokes review eligibility.
- `large_selections_keep_save_and_sleep_preparation_within_a_small_model_window` uses 350 paths
  plus a long Unicode/control-character datum name with a 7,000-token model window. Both rounds
  actually run, and guarded Python assertions read back the entire selection.
- `preparation_summary_bounds_paths_and_escaped_long_names` bounds both a single long name and
  a large path list without removing the full-list discovery instruction.
- `replaced_mount_sources_are_refused_without_changing_the_standing_selection` and
  `retargeted_mount_source_symlinks_are_not_recaptured_as_new_bindings` verify refusal after
  rename/replacement or alias retargeting, preserving the old selection until withdrawn.
- `container_root_and_file_observations_must_match_the_pinned_host_mapping` rejects incorrect
  roots even with a hard-linked file, and rejects incorrect file identities under a valid root.
- `interpreter_callbacks_do_not_retain_source_pins_after_the_session_ends` verifies descriptor
  ownership is not extended by a dead interpreter handle.

Second-review verification passed: 2,349 library unit tests and 776 CLI unit tests, all integration
suites and doctests, with the same temporary subreaper and two baseline-confirmed environment
exclusions. All ten additional regressions ran. Strict clippy, fmt, doc-style audit, API snapshots
and all 107 renderer tests pass. No real-container test was claimed in this container.

## Revision coverage correction

The next review identified that natural completion still certified whichever selection happened
to exist at round end. A concurrent child's replacement after the preparer's last read was not
actually covered by that review. The implementation now uses revision-specific coverage:

- Each actual change to selected entries/data advances `Designation::revision`; no-ops and review
  timestamps do not. Openings identify the exact revision of their bounded summary. A review
  window captures that opening snapshot and participant set atomically under the selection lock.
- Each participant's scope starts under its conversation gate, with an interpreter execution-ID
  watermark, and freezes when its round ends. Only a live foreground execution admitted after
  that watermark can observe a later revision for this review. Queued rounds, older executions,
  background tasks, nonparticipating children and later ordinary rounds cannot extend coverage.
- Successful API replies carry an exact snapshot revision. When a reply is eligible to count,
  the runtime acknowledges receiving it; the host matches the execution, call and returned
  revision. One pending acknowledgment per participant bounds interrupted calls. A delayed ack
  does not observe whatever newer revision is current, and missing/mismatched acks grant nothing.
- Completion, coverage comparison and the eligible timestamp update share the mutation lock.
  Every participant must finish naturally, and at least one must cover the final revision.
  Otherwise the result retains `reviewed_at: null` despite normal reply text, and another
  explicit-reuse operation opens a review. Mutations after completion still revoke eligibility.
- Reuse returns the already-reviewed snapshot at its decision point, not a later re-read falsely
  certified by that decision. Results/events expose the revision. A future cut must still match
  the current revision after establishing its barrier; a preparation result is not a lease.
- Starting another window cannot be affected by an old scope guard or ack. Generation IDs and
  execution watermarks keep cancellation and late completion from certifying a new window.

Regressions include the gated real-interpreter child mutation after the primary's last read,
a positive primary reread, equivalent same-agent background-task cases, and state-machine tests
for multiple roots, queued/older/later executions, stopped/dropped scopes, reply acknowledgment
races, stale review guards and malformed observation controls. The pre-existing channel issue
remains a separate follow-up.

Revision-coverage verification passed: 2,361 library unit tests and 776 CLI unit tests, integration
suites and doctests, with the same temporary subreaper and two baseline-confirmed environment
exclusions. The 12 additional regressions include both the rejected concurrent-child timeline
and successful rereads. Strict clippy, fmt, documentation audit, API snapshots and all 107
renderer tests pass. No container e2e result is claimed.
