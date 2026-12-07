# 0003-64 -- A session resumes and reconciles

## Context

A session starts in one call from the builder: `start` resolves the model, starts the bindings,
launches the container, starts the interpreter and builds the primary (`crates/outrig/src/
harness/builder.rs:377-457`; `:679-693`, `assemble`), and the primary's first round opens on the
announcer's line (`crates/outrig/src/agent/orientation.rs:433-445`, `opening`) where an agent
class's child opens on `ORIENTING` (`:358-362`). `0003-58` imports a history on the builder;
`0003-43` provisions application code before construction and records its identity; `0003-42`
binds facilities by name; `0003-62`'s manifest lists the designated set, the restore obligations
and the uncertain operations; `0003-63` gives a checkpoint its identity. A host program starts a
session with `session.start` over the owner connection (`crates/outrig/src/owner/mod.rs:12-28`;
`crates/outrig/src/owner/session.rs:116-122`), and `run-new` takes its arguments in `RunNewArgs`
(`crates/outrig-cli/src/cli/run_new.rs:83-106`). Nothing resumes anything: the code map (section
4) finds no restore code in the crate.

OR-SUS6 asks that a resume "re-provisions supported application code, resources and facility
associations with fresh authority, imports history/data, and integrates [the owner's] current
application records"; that "no saved proxy or token revives an obsolete claim"; that "the world
may be ahead of saved history after a crash" and nothing is rolled back; that a
"reset/reconciliation notice" states "restored versus omitted state, lost names/handles, changed
services, outstanding obligations and uncertain effects"; that missing required data prevents a
faithful resume or gives an explicitly accepted degradation, "summary restart ... not silently
equivalent"; and that durable identities "reconcile authoritative newer facts rather than repost
questions or replay unknown actions". Its acceptance: an older save predates an answered question
and an uncertain upload; the owner's records settle the question, the model receives the upload's
uncertainty and the preserved ticket, runtime resources are fresh, the task identity is unchanged,
and the CLI follows the same mechanism.

The validation found that resume is "a new session plus import plus the reset notice
`lifecycle.md` already prescribes" (constraint 7; `lifecycle.md`, "No restart in 0.3"), which
`continuation.md`, "One continuation: a new session", absorbs from
`plan/next/interpreter-restart-with-a-reset-notice.md` as this page's rule. The adversarial
review (issue 1) requires that "the model must never be shown a replay or a silently missing
result", and names restart-from-prompt a degraded fallback that needs an explicit decision.
`continuation.md`, "Resume", designs what this task builds.

## Goal

A new session built from a package re-provisions application code, rebinds facilities by name
with fresh authority, restores designated files and data, imports history, and opens its first
round with a notice that says what came back, what did not, and what the owner's records say
happened since.

## Deliverables

- **`SessionBuilder::resume(package, reconciliation)`** (the spelling is this task's), which reads a
  package from the storage adapter by checkpoint identity or takes one given, refuses an unknown
  format version by name, validates the manifest, and makes the start run five steps in this order:
  application code re-provisioned from the owner's current supply through `application-code.md`,
  with its saved and current identities compared and reported per fork 3; facilities, channels and MCP services the manifest names bound
  by name through `facilities.md` from what the owner supplies again, with fresh authority -- a name
  the owner does not supply again is a lost name; designated files written into the owner-supplied
  workspace from the host side before the interpreter starts, a present-and-different path handled
  per fork 2, and designated data made available to the agent per fork 4; history imported as
  `0003-58` does, before the agent is built, attached through the root's `ConstructSpec::history`
  when the root is owner-constructed (`0003-46`); and each external channel's registry seeded from the
  manifest before the first round (`0003-53`, `0003-65`) -- the consumed and acknowledged
  watermarks, each unread item id as awaiting redelivery under its saved delivery id, the
  received-and-unanswered inbound request ids and the outstanding outbound request ids with their
  backend references -- so the first push of an id awaiting redelivery is queued under its saved
  delivery id and a later one is a repeat, a push of an item consumed before the save is a repeat,
  `pending()` counts the window alone, the notice names the ids awaiting redelivery, and a `settle`
  for a suspended request is accepted and delivered. No proxy, client, token or socket from the
  package is used for anything.
- **The reconciliation the owner supplies**: a public value, `#[non_exhaustive]`, holding the
  facts the owner's records know that the save does not -- requests answered since, by durable
  id and with the answer where the owner has it; messages consumed since, by id; effects it knows
  completed or failed, by the ticket the agent designated; and free notes -- plus a per-fact
  source. In Rust it is a value; a host program sends it as JSON in `session.start`'s new
  `resume` field, and the engine receives it.
- **The notice**, the first round's opening (fork 1), written by the host as `ORIENTING` is and
  so a turn of history, in this order: this is a new interpreter and nothing was run again; the
  declared state restored, by path and name; the declared state omitted or unsupported, with the
  reason, and that undesignated state was never promised; the names lost -- every facility,
  channel and service not supplied again, and every variable of the old namespace; the services
  whose identity changed; the obligations outstanding -- each disposition the manifest holds,
  each uncertain operation with its ticket where one was designated; and the owner's
  reconciliation, fact by fact, as authoritative newer facts -- a question answered is stated
  with its answer and never reposted, an action uncertain is stated as uncertain and never
  replayed. The notice is bounded as a round's opening is, and a notice that would exceed the
  bound says how many entries it left out and that the manifest holds them. Draft of its first
  lines, for the task to tune:

  > [outrig] you are continuing in a new interpreter from a save taken at <time>; nothing you ran
  > before has been run again, and every variable you held is gone. Restored: `index.json`, the
  > datum `ticket`. Omitted: `scratch/` (not under a mount). Lost names: `upload_task`, `repo`
  > (binding not supplied again). Outstanding: upload `u-42` was in flight at the save and its
  > outcome is unknown; do not resend it without checking. Since the save, the owner reports:
  > question 42 was answered "yes".

- **Two lines read from `0003-58`'s continuation-metadata section**, both tasks landing before
  this one: the agent's spent model-request count, and the limit the owner set at resume through
  `0003-50`'s operation, or the saved one when it set none (OR-A4-2); and the alias member
  restored by name, or the fallback to the head when the member is no longer present
  (`0003-59`, OR-A5-2), which the owner is also told through the resume's outcome.
- **A summary restart is a different operation.** Nothing here starts a session from the prompt
  alone and calls it a resume; an owner that wants that starts a session as it always could.
- **A resume that fails ends as a start failure** -- a missing required part, application code
  that cannot be provisioned, a file that cannot be written -- with what it had made stopped as `0003-29` stops an
  interrupted start, and no retry loop.
- **The Python owner**: `outrig.Session(resume=checkpoint_or_package, reconciliation=...)`, sent
  with `session.start`; the package the program holds is a Python object and JSON crosses the
  connection.
- **The CLI**: `run-new --resume <checkpoint directory>` reads the CLI's directory adapter
  (`0003-63`), builds the session through `resume` with an empty reconciliation, and shows the
  notice as the first round's opening; a directory that is not a checkpoint fails before anything
  starts, naming it.
- **Events**: `continuation.resumed` with the checkpoint identity, what was restored, omitted and
  lost, by count and name; and the notice as a bounded record. Added to `doc/reference/events.md`.
- **`lifecycle.md`'s close table** gains a row: a resume's restoration interrupted by the owner's
  abandonment of the start is cleaned up as any interrupted start is, and the workspace is left
  with whatever had been written, which the start's error names.
- **`## Decisions` records** the file-conflict policy, the code-mismatch policy, the notice's
  placement, and the restored data's surface.
- `crates/outrig/public-api.txt` regenerated.

## Acceptance

Each is a mock-driven test unless it says otherwise.

- **The round trip.** Session A, against a mock model, writes `index.json`, designates it with a
  datum `ticket`, saves through `0003-63`'s test adapter, and is shut down; session B resumes
  from the checkpoint: `runtime.history.turns` matches A's; `index.json` is in B's workspace with
  A's bytes before B's first execution; the datum is reachable per fork 4; and B's first round
  opens on the notice.
- **The notice says what came back and what did not.** With one designated path outside every
  mount, one binding not supplied again, one service supplied under another identity, one hosted
  call recorded uncertain with its ticket, and a reconciliation saying request 42 was answered
  "yes": the notice lists the file restored, the path omitted with its reason, the binding as a
  lost name, the service as changed, the upload as uncertain with its ticket and no instruction to
  resend, and the answer to request 42, in that order; no turn of A's is re-executed, and no
  `exec.submitted` precedes the first round.
- **Fresh authority.** A fixture binding whose factory counts constructions is at count one in
  B; no object of A's is reachable; a proxy the package would hold is not in the package.
- **The metadata lines.** A session saved with 7 of 20 model requests spent and its alias pinned on
  `b`: resumed with no new limit, the notice says 7 spent of 20; resumed with the owner's limit of
  50, it says 7 spent of 50 and the fourth request after the first three goes out; resumed with the
  alias reordered, the first call goes to `b` and the notice says so; resumed with `b` removed, the
  first call goes to the head and the notice and the outcome name the fallback.
- **The world ahead.** A workspace that already holds `index.json` with other content is handled
  as fork 2 decides, and the notice says which; nothing is rolled back.
- **Code identity.** A package naming application code whose identity the owner's supply does
  not match is handled as fork 3 decides, and the notice or the refusal names the difference.
- **Missing required data** -- a package without its history part -- fails the start naming the
  part, and nothing is left running.
- **The Python owner.** A host program resumes with `outrig.Session(resume=...)` and reads the
  same `runtime.history.turns` through its root agent's rounds against a mock model.
- **The CLI.** `run-new --resume <dir>` against a mock model opens on the notice; a directory that
  is not a checkpoint fails before any container starts.
- **Gated e2e, real containers, no model**: `run-new` saves through `/save` and a second
  `run-new --resume` restores the designated file into a fresh workspace, which is the phase's
  exit criterion for the CLI.
- **Seeded positions.** A session saved with two items unread on `inbox`, one consumed and
  unacknowledged, and one outbound request outstanding: after the resume and before any push,
  `pending()` reads 0, the channel handle lists the two unread ids as awaiting redelivery, and the
  notice names them; the first push of each is queued under its saved delivery id and `pending()`
  then reads 2, a second push of either is a repeat that queues nothing, a push of the consumed item
  is a repeat, a push of a new item is queued, and `settle` for the outstanding request is accepted
  and delivered (`0003-65`'s fixture).
- `crates/outrig/public-api.txt` regenerated; `cargo test --workspace`,
  `cargo clippy --all-targets`, `cargo fmt --check` pass.

## Design forks

1. **Where the notice goes -- Recommended: the first round's opening**, which costs context once
   and is a turn of history the model can read back; with one sentence in the preamble saying the
   session was resumed and that the first round's opening holds the notice. The alternatives are
   a user-channel message, which the model's code reads only if it chooses to, and a preamble
   section, which costs every call.
2. **A designated path that exists with other content -- Decided: kept as it is and
   reported, with `overwrite` in the options to replace it.** After a crash the workspace may be
   ahead of the save, and a resume that silently replaced newer bytes would roll the world back.
   The alternative overwrites by default and reports what it replaced.
3. **A code identity that differs -- Decided: use the owner's current application code and
   report the difference.** The owner supplies trusted application code again; an identity change
   alone does not refuse resume or require an `allow_changed` override. Bug fixes and feature
   additions are expected. Record the saved and current identities in the notice and outcome.
   Package-format/history validation and actual provisioning/import/construction failures still
   fail the start; an identity comparison is not a compatibility test.
4. **Where restored data lives -- Recommended: `runtime.continuation.restored`, a read-only
   mapping by name**, beside `0003-61`'s API, named in the notice. The alternative binds each
   datum as a variable, which would collide with names the application code or the imports take.
5. **The CLI's spelling -- Recommended: `run-new --resume <path>`**, one flag on the command that
   has the session directory already. The alternative, `outrig resume`, duplicates `run-new`'s
   setup.

## Dependencies

- **Hard: `0003-42`, `0003-43`.** Facilities bound by name, and application code provisioned by
  identity.
- **Hard: `0003-58`.** The import on the builder.
- **Hard: `0003-62`, `0003-63`.** The package, its manifest, the adapter's `read` and the
  checkpoint identity to choose by.
- **Hard: `0003-19`, `0003-29`.** The builder's start and the Python owner's `session.start`.
- **Soft: `0003-46`.** The owner-constructed root re-provisioned as the root agent.
- **Soft: `0003-51`, `0003-54`.** External channels and MCP services bound again by name; without
  them the names are reported lost.
- **Soft: `0003-60`, `0003-61`.** The standing designation and `runtime.continuation`, which the
  restored data joins.
- **Soft: `0003-50`, `0003-59`.** The model-request limit set at resume and the alias member
  restored by name; without either, its notice line is absent.

## See also

- `plan/phase/0003-python/continuation.md` -- "Resume", "One continuation: a new session".
- `plan/phase/0003-python/application-code.md` and `facilities.md` -- what is provisioned
  and bound again.
- `plan/phase/0003-python/lifecycle.md` -- "The interpreter's death ends the session", "Rejected
  alternatives".
- `plan/next/interpreter-restart-with-a-reset-notice.md` -- absorbed by `continuation.md`; the
  notice's rule.
- `crates/outrig/src/harness/builder.rs`; `crates/outrig/src/agent/orientation.rs`;
  `crates/outrig/src/owner/session.rs`; `crates/outrig-cli/src/cli/run_new.rs`.

## Decisions

- File conflicts keep the current workspace bytes by default and are reported in the first-round
  notice. The resumed model can investigate the difference rather than losing newer work to an
  automatic rollback. Explicit overwrite remains an owner option.
- Application code is supplied again by the trusted owner. Use that current code even when its
  identity differs from the checkpoint, and report both identities in the notice and resume
  outcome. Identity drift alone is not a start failure and needs no `allow_changed` override.
  This permits ordinary bug fixes and feature additions; it is not a promise that arbitrary
  versions are compatible. Invalid package/history formats and actual startup failures remain
  errors, independently of the code-identity comparison.

- The reset/reconciliation notice is the first round's opening, not a pending user message or a
  full repeated preamble. A short preamble pointer remains. The opening is bounded to 16 KiB;
  omitted entries are counted and the complete records remain in `runtime.continuation.manifest`.
- Restored designated data lives in the read-only `runtime.continuation.restored` mapping. Names
  are not injected as globals; nested JSON values are local data, not revived application objects.
- Restore paths map only through the current owner's mounts. Captured host paths are provenance,
  not authority; descriptor-relative writes refuse symlink traversal and replace entries rather
  than truncating potentially hardlinked inodes. Current selections carry forward with a fresh
  review required, not a stale approval of the workspace state.

- Service identity comparison uses an owner's `ServiceDescription.extras["identity"]` when given,
  otherwise a fingerprint of the described interface. It cannot identify a changed remote
  implementation that supplies the same interface and no identity.
- Unresolved built-in question descriptors are explicitly unsupported until their per-request
  contracts can travel with the open-work cut. Reconciliation that establishes an answer removes
  that obligation before restore; ordinary external outbound requests are seeded and settle
  without reposting. A synthetic unresolved built-in question must fail, never hang silently.

- Reconciliation is applied once before seeding and notice generation. Facts about IDs absent at
  the save get suppression-only local receipts, not fabricated saved deliveries or new queue items.
- Later saves retain unresolved receipts and sourced facts. Current facts follow inherited records
  and supersede older claims about the same ticket. Sourced answers remain in the notice/manifest,
  not in the designated-data namespace, where backend IDs from different channels could collide.
- Owner-root history is claimed only after successful construction. A failed attempt can retry;
  abandoning an in-flight resumed construction closes admission rather than silently permitting
  an ordinary root to start without the checkpoint. Multiple saved owner roots are refused rather
  than choosing the wrong history implicitly.

- The owner accepted marking this task complete with the native-container verification gap
  recorded: the gated e2e target compiles, but this environment denies the preceding save/capture
  step. That test still needs a successful run in an environment that permits the capture.

## Verification map

- Round trip, no replay, first opening and fresh namespace:
  `agent::resume_tests::checkpoint_round_trip_preserves_history_bytes_and_data_without_replay`.
- Ordered notice, omitted/lost/changed state, ticket uncertainty and sourced answers:
  `harness::resume::tests::ordered_notice_names_loss_changed_code_uncertainty_and_authoritative_answer`;
  bounded notice and omitted-count tests in the same module.
- Fresh authority: `agent::resume_acceptance_tests` checks both a new application factory and a
  genuine owner-supplied binding factory, each constructed once with a new token and no old claim.
- Actual model budgets and sticky alias selection/fallback: the two corresponding
  `agent::resume_acceptance_tests` cases make real requests to mock endpoints and inspect metadata.
- File conflicts, unmapped paths, safe replacement, symlinks, malicious paths, directory digests,
  payload bounds and partial writes: `harness::restore_files::tests`. Read-only nested mounts have
  a separate builder regression. Missing selected file/history parts are rejected before startup;
  `failure_after_file_restore_names_remaining_writes_and_stops_interpreter` checks later failure.
- Python owner: `a_python_owner_resumes_packages_and_checkpoints_with_newer_facts` exercises all
  three source representations through the owner connection. Root tests cover failed construction
  retry, cancellation, restored data during construction and late live-binding name refresh.
- CLI: `resume_` unit/integration tests check directory validation, preflight and terminal-safe
  notices. The gated `resume_restores_a_designated_file_into_a_fresh_workspace` test compiles;
  its attempted real-container run is blocked at the preceding save by `Permission denied
  (os error 13)` in this nested-container environment, before resume is reached.
- Registry positions and subsequent saves: `harness::channels::restore_tests` covers saved
  delivery IDs, zero initial pending items, repeats, watermarks, received requests, outbound
  settlement, result observation, and newer facts absent from the checkpoint. Unresolved built-in
  questions are explicitly refused; reconciled answers remove that unsupported obligation.
- `/simplify` is not installed in this session. An independent reuse/quality/efficiency review
  found and prompted fixes for missing selected files, read-only mount authority, startup write
  reporting, carried unresolved records and result-name collisions; no broad refactor was needed.

- Verification exposed a pre-existing race in the request-cancellation test: its parent waited
  for a result file to exist, then could read it before the child's buffered write was flushed.
  The fixture now publishes the completed file by rename; its cancellation assertions are
  unchanged. Both isolated reruns had passed before this synchronization fix.

### Initial check results (incomplete)

- `RUST_MIN_STACK=16777216 cargo test --workspace -- --test-threads=4
  --skip config_lock_supports_write_search_only_directory`: passed, including CLI integration tests
  and doctests. The excluded permissions assertion fails identically on the unchanged base commit
  `fd3bf323`; the detached comparison worktree was removed. The ordinary unfiltered run exposed
  that same failure, not a resume regression.
- The startup error-reporting wrappers now box their inner futures rather than embedding a second
  large startup frame. A size regression guards both wrappers. After this final adjustment,
  `cargo test -p outrig --lib resume -- --test-threads=2` passed all 33 tests on the default stack,
  and `cargo test -p outrig --lib harness::channels:: -- --test-threads=2` passed all 13.
- `cargo clippy --all-targets -- -D warnings`, `cargo fmt -- --check`, and
  `python3 scripts/audit-doc-style.py`: passed. The audit reported Width, Links and Spelling OK.
- Public API snapshots were regenerated with the pinned toolchain; the snapshot gate reported both
  crates OK. The gated CLI e2e target compiled, but the attempted real-container execution remains
  blocked at the existing save/capture step as described above; no safety check was weakened.

## Review corrections

The initial implementation was rejected in review after the preceding checks. In particular, the
Python-reference comparison and exhaustive renderer catalog sweep were not included in that initial
verification. The task was reopened while the following corrections were made:

- Prefix watermarks remain behind saved unread gaps; sparse receipt states retain later consumption
  and acknowledgement through actual save/resume cycles, independently of delivery IDs.
- A settled restored result that has not been observed blocks cuts instead of disappearing from a
  new checkpoint. Observing it permits a cut; the already-settled request is never reopened.
- Restored settlements return retryable not-ready until the fresh holder confirms handle
  installation, rather than routing a reply to the old nonexistent kernel.
- Required pending root history refuses save/sleep before preparation or pause, and is checked again
  under the cut fence. Rejected constructors retain that obligation; successful construction hands
  it to the ordinary live-history cut path.
- Reset openings preserve their caller's duties and announcements rather than replacing them.
- Legacy unfinished-call diagnostics become persistent historical uncertainty. Other old writer
  observations retain provenance separately and are not presented as current writers.
- Checkpoint JSON ancestry is flat, nearest parent first. Legacy nested metadata remains readable;
  opaque package obligations are not normalized, so their original digests remain valid.
- The Python reference is regenerated from the SDK, and the renderer's exhaustive event fixture
  now covers `continuation.resumed`, including hostile strings in the notice and lists.

The opening fix also protects the reset and caller duties from retained-state shaping at both
opening creation and the later publication freeze. If the protected opening cannot fit before any
model turn is accepted, the operation fails without acknowledging its reset or unseen duties; a
provider's rejected HTTP attempt does not count as acceptance. Acceptance is recorded by the
round hook when Rig accepts a model turn, not inferred from request-budget or HTTP-attempt counts.

### Regression coverage added during review

- `session_channel_saved_unread_gap_survives_two_real_checkpoints`: actual save/resume across a
  missing old payload and a newer consumed/acknowledged delivery, followed by another resume.
- `session_channel_unobserved_reply_refuses_save_and_sleep_before_staging`: actual save/sleep
  refusal, zero staging calls, then observation and successful save without reopening the request.
- `restored_outgoing_retries_until_late_root_installs_handles`: deterministic refusal both before
  construction and between attachment and handle installation, then successful settlement.
- Root regressions cover pending/rejected construction, concurrent cut/construction, and a fresh
  inbox announcement on a text-only first reply.
- `resumed_primary_keeps_prepare_save_sleep_and_consult_opening_duties`: real operation rounds,
  a long reset and retained state. History tests cover early and late retained publication.
- `resumed_opening_that_cannot_fit_keeps_reset_for_a_later_real_round`: locally unfit and provider-
  rejected contexts, followed by a later successful round that still carries reset and duties.
- `degraded_call_uncertainty_survives_a_fresh_save_without_model_rounds`: a controlled real service
  call in a degraded save, then immediate re-save and another resume. Legacy hosted-call diagnostics
  and old writer observations have a separate carryforward/provenance regression.
- Flat-lineage tests exercise 160 actual serialized resume/save generations and 161 directory
  adapter generations, with ordinary serde readers and legacy payload digest checks.
- Python-reference comparison and all renderer tests now run explicitly, including the exhaustive
  catalog sweep and hostile resumed-outcome strings.

### Final review verification

- `cargo test --workspace -- --test-threads=4
  --skip config_lock_supports_write_search_only_directory`: passed on default thread stacks,
  including 2,754 library tests, CLI integration tests and doctests. Only the unchanged CLI
  permissions assertion already reproduced on `fd3bf323` was excluded.
- `cargo clippy --all-targets -- -D warnings`: passed.
- `cargo clippy --all-targets --features outrig/e2e,outrig-cli/e2e -- -D warnings`: passed,
  including compilation of gated e2e code. The earlier real-container save/capture permission
  limitation is unchanged; this does not claim a successful native-container e2e run.
- `cargo fmt --all -- --check`, `cargo check -p outrig --no-default-features --locked`, and
  strict rustdoc for both crates (`-- -D warnings`): passed.
- `python3 scripts/python-api-reference.py` and `python3 scripts/audit-doc-style.py`: passed
  after regenerating the Python page. Width, Links and Spelling are OK.
- `uv run --script scripts/render-session-test.py`: all 115 tests passed with managed Python,
  and all 115 passed again on Python 3.12. The exhaustive catalog comparison passed explicitly.
- Public API snapshots were regenerated and `python3 scripts/check-public-api.py` passed for
  both crates.
- Independent static review found the retained-opening truncation and rejected-attempt accounting
  gaps during correction. Both were fixed and regression-tested; its final pass found no further
  concrete defect in these changes. This is not a claim of formal proof.

An unrelated pre-existing cleanup-test release-file race observed during full-suite runs is filed
in `plan/next/cleanup-test-release-file-race.md`, without changing its implementation here.

## Restored-channel lifecycle and cost review

A subsequent review found that release and close transitions still stranded restored results,
that observation could precede terminal bookkeeping, and that receipt updates/restoration rescanned
lifetime history. These corrections keep the task open for re-review:

- Restored requests have explicit observation states: awaiting, observed early, unread, observed,
  or released. Only a known request's current holder may supply an early observation; unknown,
  nonowner and stale-holder notifications do not allocate or clear obligations.
- Releasing a holder records a payload-free `released_unobserved` disposition for its unobserved
  restored requests/results before clearing their blockers under cut admission. Accepted request
  outcomes stay accepted; pending work retains the existing withdrawal/notification debts until
  that accounting permits a cut. A late terminal/observation cannot recreate unread state.
- Release dispositions retain request/item IDs, the original holder, backend reference and local
  outcome in channel descriptors. Later saves preserve them and reserve their IDs on restore;
  replacement holders do not inherit old handles or phantom readiness. Local release does not
  claim the remote effect was undone.
- Attachment applies an already-recorded channel close to restored work and coordinates with
  concurrent close under the endpoint lock. Result/unread state is published atomically before
  terminal notification; Rust retains authorized early observations, so neither thread ordering
  strands a cut blocker or wakes a holder before its value exists.
- Ordered receipt indexes maintain prefixes incrementally. Complete receipt vectors are created
  for explicit snapshots/cuts, not every consume/ack. Sparse acknowledgement membership is indexed
  once during restore rather than scanned for every receipt.

The separately reported pre-existing model-limit test race is recorded in
`plan/next/model-limit-test-execution-fence.md`; production model-request accounting is unchanged.

- Release flushes actual terminal notices from all holder-owned restored handles, including an
  accepted result already removed from the open-work table but not yet reported to the host.
  Detach cannot replace that accepted outcome with a synthetic release. Cleanup also removes
  ended restored entries from endpoint capacity before a successor can attach.
- A new attachment retiring an old holder before its delayed detachment disposes of old restored
  observation authority under the same cut fence. Stale attachment/detachment/observation cannot
  reclaim it. Releasing the last required owner root still requires a replacement before a
  resumable checkpoint can be cut; the release fix does not create empty-history checkpoints.
- Reconciliation and snapshot receipt membership are indexed too, avoiding another lifetime-history
  scan per fact. Advancing a legacy prefix preserves a receipt carried only by that prefix slot,
  rather than forgetting its stable ID or fabricating a new suppression receipt.

### Lifecycle/cost regression coverage

- `restored_result_lifecycle_observation_orders_and_authority` covers both observation/end orders,
  duplicate notices, unknown IDs, nonowners and stale owners.
- `restored_result_lifecycle_detach_retains_withdrawal_debt_and_rejects_late_notices` covers both
  detach/attach orders with a gated backend withdrawal; a release record never erases that debt.
- `restored_result_lifecycle_root_release_survives_save_sleep_and_storage_resume` exercises actual
  owner-root releases of both waiting and accepted-unread requests, replacement roots, save/sleep,
  storage round trips, preserved terminal outcomes, and reserved IDs. It also rejects a cut without
  a replacement required root instead of writing an empty-history continuation.
- `restored_result_lifecycle_release_flushes_accepted_terminal_before_detach` bridges gated Python
  publication to the real Rust registry, preserving Accepted with no extra withdrawal when release
  races both removal from open work and publication of the restored value.
- Python restored-request tests cover close before attachment, installation-boundary close,
  release before/after value publication, terminal flush/retry, and successor capacity/readiness.
  The analogous inbound received-reservation close path is covered too.
- Large receipt tests process 100,000 normal receipts, 100,000 saved unread gaps plus 100,000 sparse
  acknowledgements, and large repeated reconciliation/snapshot sets. They exercise real bookkeeping
  paths without timing thresholds or full-history snapshots inside consume/ack loops.
- Legacy prefix tests retain the original receipt ID when a newer fact advances a prefix that was
  the receipt's only saved representation. Inconsistent identities are refused before facts can
  hide them, and failed reconciliation leaves its input unchanged.

### Final lifecycle/cost verification

- `cargo test --workspace -- --test-threads=4
  --skip config_lock_supports_write_search_only_directory`: passed on default stacks, including
  2,776 library tests (11 ignored), CLI integration tests and doctests. Only the already-confirmed
  unchanged CLI permissions assertion was excluded; the model-limit test was not excluded.
- All 26 channel-restoration tests passed, including the 100,000-receipt/indexed-reconciliation
  cases and actual release/save/sleep/storage-resume regressions. The restored-state filter passed
  all 24 tests, including Python close, publication, release and ID-reservation boundaries.
- Clippy with `-D warnings`, both ordinarily and with `outrig/e2e,outrig-cli/e2e`, passed.
  Formatting, no-default-features checking and strict rustdoc for both crates passed.
- The Python-reference comparison, doc-style audit and public API gates passed. All 115 renderer
  tests passed on managed-default Python and Python 3.12.
- Static review identified an additional accepted-terminal/release race during this correction.
  A deterministic real-interpreter/host-registry regression reproduced it, then passed after
  release flushed the actual terminal before detachment. These checks do not claim a successful
  native-container e2e run; the previously recorded save/capture permission limitation remains.

## Resolved-reference review correction

A later review found that release dispositions still read the checkpoint seed's backend reference
rather than the one learned by resolving a restored uncertain send. The restored-result metadata
now stores its current item/reference independently of that immutable seed:

- Accepted send resolutions update live and retained references independently of effect-state
  transitions. A withdrawing, doubtful, ending or already-terminal request is not reopened.
- Terminal removal retains the live reference before dropping the outgoing entry. A resolution
  that finishes after release updates the existing release disposition; resolving debt retires
  atomically with that update under the cut fence.
- The ordinary send-answer path updates the same retained metadata, and an authoritative `None`
  reference does not fall back to the checkpoint's obsolete value.

Regression coverage includes actual owner-root resolution, waiting or accepted-unread release,
save/resume and another save, with both absent and obsolete initial tickets. A gated backend also
resolves after waiting-release or accepted-result removal, proving that its new ticket survives
without changing the terminal outcome. Direct state tests cover Waiting, Withdrawing, Doubtful and
Ending, and reference clearing. The pre-existing model-limit test/counter behavior is unchanged.

### Resolved-reference verification

- Four focused reference regressions passed on default stacks, including the real owner-root
  storage round trips, gated late resolutions, intervening effect states and reference clearing.
- `cargo test --workspace -- --test-threads=4
  --skip config_lock_supports_write_search_only_directory`: passed, including 2,780 library tests
  (11 ignored), CLI integration tests and doctests. The unchanged CLI permissions assertion is the
  only exclusion; the model-limit test was not excluded or changed.
- Clippy with `-D warnings` passed both with ordinary features and with
  `outrig/e2e,outrig-cli/e2e`. Formatting, Python-reference comparison, doc-style audit and public
  API gates passed. All 115 renderer tests passed on Python 3.12.
- Independent review identified the additional withdrawal/ending-state reference race during
  implementation; the accepted-reference update is now independent of those effect transitions,
  with a regression proving they are not reopened. Its final static pass found no further
  production issue in the inspected reference paths.
- Native-container e2e execution remains subject to the previously recorded capture permission
  limitation. This verification does not claim that environment-dependent run passed.
