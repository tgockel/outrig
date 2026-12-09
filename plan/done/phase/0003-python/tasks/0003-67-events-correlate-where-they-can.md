# 0003-67 -- Events correlate where they can

## Context

Every id a record carries is minted inside one session: `source` by the builder, `execid` and
`message` by the interpreter's one counter (`crates/outrig/src/python/host.rs:977`), `call_id` and
`attempt_id` by the ledger (`crates/outrig/src/agent/ledger.rs:234-240`), a hosted `request` by the
relay (`crates/outrig/src/python/hosted.rs:255-258`), a child's `request`, `invocation` and
`instance` by the interpreter, `round` and `turn` by each agent's history, and the subjects
`agent/c<N>` by the host in launch order (`crates/outrig/src/agent/children.rs:462`). `events.md`
says which events carry which (`plan/phase/0003-python/diagnostics.md`, "Identities"). Four
joins a reader wants are not carried:

- `exec.submitted` carries `execid` and `source` (`host.rs:1011-1014`), `exec.refused` neither
  source nor call (`:981-985`, `:1000-1004`), and the tool call's id is only in `turn.committed`;
  `scripts/render-session.py:447-456` joins by equal source text, first come first served.
  `plan/next/exec-events-name-their-tool-call.md` proposed the fix and is absorbed here. The id is
  in hand in the round hook's `ToolCall` arm (`crates/outrig/src/agent/round.rs:670-690`): rig
  0.40's `StepEvent::ToolCall` carries `tool_call_id`, the provider's, and `internal_call_id`,
  rig's (`rig-core-0.40.0/src/agent/hook.rs:516-525`), while `ToolDyn::call` receives only `args`
  (`rig-core-0.40.0/src/tool/mod.rs:292`; `crates/outrig/src/agent/tool.rs:207-218`). rig runs a
  turn's calls one at a time and in order (`round.rs:375-380`), and the hook and the tool share
  `Interrupts` (`tool.rs:61-67`; `round.rs:83`).
- `round.started` carries `round` alone (`crates/outrig/src/agent/mod.rs:155-157`, `:187-189`),
  though the runner holds the summary of requests it opens on
  (`crates/outrig/src/agent/runner.rs:100-134`) and the registry marks each open request with the
  round (`children.rs:1130-1148`), which is what `agent.request.received.round` and
  `agent.request.ended.rounds` carry.
- The interpreter's `took` line names a message's channel and id (`_interpreter.py:3654`;
  `host.rs:2269-2278`), not the execution whose code took it, though the kernel keeps the current
  execution in a context variable (`_interpreter.py:186`).
- `hosted.received.execid` and `.invocation` are "as the interpreter said: diagnostic context,
  which the agent's own code can change" (`events.md`; `hosted.rs:633-634`, `:696-712`), and
  nothing in `events.md` says, field by field, which ids the host minted and which it took on a
  kernel's word.

OR-OBS2 asks that "interleaved children/calls can be joined without ID collisions or guessed
causality", that session-local ids be qualified "separately from durable task/claim identity", and
that heuristics be labeled. Its phrase "round/attempt" conflates two things the record keeps apart
-- a provider attempt, `attempt_id`, and an answer attempt, `agent.request.*.attempt` (conflict
check, tension 7; validation, "Wording in the requirements to fix") -- and `model.retry.attempt`
is a third, a retry's ordinal. The governing shape makes one durable task span several sessions,
since a resume is a new session (`continuation.md`; `lifecycle.md`, "No restart in 0.3"), so a
reader that follows a task needs an identity no session mints. `diagnostics.md` ("Identities",
"Events correlate where they can") decides the joins, the labels, the task identity and the rule
every new event family follows; this task builds them. `0003-66` added the producer record this
task puts the task identity on. No recorded decision is reversed.

## Goal

Every record that can name the host-known id of what caused it does, `events.md` says of each id
whether the host minted it or the interpreter claimed it, an owner's durable task identity is
carried on the stream from its first record, and "attempt" means one thing per event.

## Deliverables

- **An execution names its tool call.** `exec.submitted` and `exec.refused` gain `call`, the
  provider's tool-call id as rig gives it, `null` when the provider gave none; `exec.refused`
  gains `source`. The round hook's `ToolCall` arm leaves the call's ids in `Interrupts`, which the
  tool's `call` reads as it submits and `Interpreter::submit` records; `events.md`'s note that a
  refused submission's source "is only in the turn that asked for it" is removed.
- **A child's round names what it opened on.** `round.started` gains `requests`: the ids of the
  requests the round opened on -- a request child's unread and taken ids, a work child's one
  submission -- `[]` for an orienting round, which opens on no request, and `null` for the
  primary, whose rounds open on messages the announcer counts and does not name.
- **A taken message names its execution.** The `took` line gains `exec` from the kernel's context
  variable, and `message.received` gains `execid`, `null` when the receive ran outside every
  execution; labeled a claim, as `hosted.received.execid` is.
- **Known against claimed.** `events.md` says for each id field whether the host minted it or the
  interpreter reported it, in a sentence per field and a summary table in "The envelope"; the
  renderer labels a join made on a claim ("as the agent's code reported") and a join by source
  text ("matched by source text, not by id"), and joins by `call` when it is there.
- **The durable task identity.** `SessionBuilder::task(id: impl Into<String>)`, an opaque string
  OutRig never parses, at most 256 bytes, refused at `check` and `start` past that;
  `session.producer` gains `task`, the string or `null`; `outrig.Session(task=...)` crosses in
  the owner protocol's
  `session.start` beside `workspace` and `mounts` (`crates/outrig/src/owner/mod.rs:19-21`) and
  `session.producer` mirrors it; the renderer shows it in the facts. Nothing else carries it:
  `source` stays `/outrig/session/<id>`, session-local.
- **The three meanings written down.** `events.md`'s "Integration audit" introduction defines a
  provider attempt (`attempt_id`), an answer attempt (`agent.request.replied.attempt`,
  `.invalid.attempt`, `.settled.attempts`, `.sent.attempts_max`) and a retry's ordinal
  (`model.retry.attempt`), and each event's entry uses one of the three words.
- **The rule for every new event family**, in a new `events.md` section "What every event
  carries": a subject, or none for the session's; one host-minted id of its own on every event of
  the family; the session-local ids of what caused it that the host holds, each said to be the
  host's or the interpreter's; a durable reference as an opaque string beside a session-local id,
  never in its place; bounded previews built from by-value data; one meaning of "attempt"; its
  fields classified for audience (`0003-68`); its rows in `events.md` and, where the thing can be
  running at the close, in `lifecycle.md`. The pages that define new families cite it
  (`diagnostics.md`, "Events correlate where they can").
- `render-session-test.py`: `every_event()` carries the new fields; the two-identical-submissions
  case; the labels.
- `crates/outrig/CHANGELOG.md`, `[Unreleased]`: the new fields, `SessionBuilder::task`,
  `Session(task=)`.
- No new resource can be running at the close, so no row is added to `lifecycle.md`'s close table.
- `crates/outrig/public-api.txt` regenerated.

## Acceptance

Mock-driven unless it says otherwise.

- A round in which the mock submits the same source twice: each `exec.submitted.call` equals the
  `id` of its tool call in the turn's `turn.committed`, the two differ, and the renderer links
  each call to its own execution (`events_tests.rs` asserts the ids match; the renderer's test
  asserts the links).
- A submission refused because another held the interpreter, and one refused at the close: each
  `exec.refused` carries `source` and `call`, and the renderer shows the source on its entry.
- A mock whose tool calls carry no id: `call` is `null`, and the renderer joins by source text with
  the label "matched by source text, not by id".
- A request child whose round opens on requests 7 unread and 9 taken: `round.started.requests` is
  `[7, 9]`; its orienting round's is `[]`; a work child's round opened on submission 12 has `[12]`;
  the primary's has `null`.
- A message the agent's code receives inside execution 4: `message.received.execid` is `4`; one
  received by a task running outside every execution: `null`.
- `SessionBuilder::task("job-42")` puts `"job-42"` in `session.producer.task`; without it the
  field is `null`; a 300-byte id fails `check()` and `start()` naming the bound; a host program's
  `outrig.Session(task="job-42")` yields it in the first `Event` and in `session.producer`, and
  the renderer's facts show it.
- `events.md` says of every id field whether the host minted it or the interpreter reported it,
  defines the three meanings of "attempt", and carries "What every event carries"; checked by
  reading, and `test_the_sweep_covers_every_event_there_is` passes with the fields planted.
- `crates/outrig/public-api.txt` regenerated; `cargo test --workspace`,
  `cargo clippy --all-targets`, `cargo fmt --check` pass; `uv run --script
  scripts/render-session-test.py` passes.

## Design forks

1. **Which tool-call id `call` carries -- Recommended: the provider's `tool_call_id` alone.** It
   is the `id` the turn's messages carry, which is the join a reader makes. The alternative adds
   rig's `internal_call_id`, which nothing else in the record holds.
2. **How the hook hands the id to the tool -- Recommended: a slot on `Interrupts`**, which the
   hook and the tool already share, set in the `ToolCall` arm and taken by `call`. The alternative
   is a new shared cell on `SubmitPython`, built and threaded for this alone.
3. **`round.started.requests` or a child-only event -- Recommended: the field.** `round.started`
   is already the round's opening record on every agent; a new `agent.round.opened` would split
   one fact across two kinds.
4. **`model.retry.attempt` -- Open; recommended: document, do not rename.** Renaming to `retry`
   changes a field the renderer, its fixture and `events.md` read, before the 0.3.0 release fixes
   the file's shape; documenting it as the third meaning costs one sentence. Renaming is the
   alternative while the shape may still change.
5. **`message.received.execid` -- Open; recommended: yes.** It is a claim the agent's code can
   change, like `hosted.received.execid`, and the label says so. The alternative leaves the join
   out, since the interpreter's `took` line is the one interpreter-side change here and
   `interpreter.py` is near its argument cap until `0003-39` lands.
6. **The task identity's bound -- Recommended: 256 bytes, refused at `check` and `start`.** The
   alternative cuts a longer id, which would make two tasks' ids equal.

## Dependencies

- **Hard: `0003-66`.** The producer record `task` is added to.
- **Hard: `0003-19`.** The stream, the ids, the renderer's inputs.
- **Hard: `0003-30`.** The request family, the runner's summary and the registry's round marks.
- **Soft: `0003-39`.** The `took` line's new field is interpreter code, which the argument cap
  bounds until the program is a file.

## See also

- `plan/phase/0003-python/diagnostics.md` -- "Identities", "Events correlate where they
  can".
- `plan/phase/0003-python/observability.md` -- "Open questions", the causal-parent question this
  answers narrowly; "Every model event ... carries two ids".
- `plan/phase/0003-python/agent-classes.md` -- "The child's rounds", "Only an invalid reply counts
  toward the attempt limit", "The orienting round".
- `plan/phase/0003-python/boundary-policy.md` -- "Events", previews built from by-value data.
- `plan/phase/0003-python/continuation.md` -- a resume is a new session for the same task.
- `crates/outrig/src/agent/round.rs`, `tool.rs`, `runner.rs`, `children.rs`;
  `crates/outrig/src/python/host.rs`, `hosted.rs`, `outrig/_interpreter.py`;
  `doc/reference/events.md`.

## Decisions

- Keep the provider's tool-call id alone in `call`, handed from the hook to the
  submitting tool through `Interrupts`. The current rig API is newer than the
  context's line references; the provider id remains the turn-message join key.
- Keep `model.retry.attempt` unchanged and document it as a retry ordinal, distinct
  from provider and answer attempts. Add `message.received.execid` as interpreter-
  reported context, not host-attested causality.
- A child's `round.started.requests` is the opening's snapshot, retained across
  retries. For work, use the submission actually assigned, not a potentially stale
  pre-assignment summary. Orienting and host-opened advisory child rounds have no
  request cause (`[]`); primary rounds carry `null`, including advisory rounds.
- Carry the owner's opaque durable task id only on `session.producer`; limit it to
  256 UTF-8 bytes and reject, never truncate. A resumed session still has its own
  session-local `source`.
- The receive correlation also crosses external plain channels' `channel.consumed`
  protocol, not only the built-in channel's `took` line. Both carry an optional
  execution claim, including explicit absence outside an execution's context.
- Reuse the public `AgentRequestId` type for round request ids. rig-issued local
  tool ids remain in turn history with `issued: true`; they are not provider ids,
  so execution `call` is still `null` and renderer matching is labeled heuristic.

## Acceptance coverage

- Tool-call joins: `agent::agent_tests::identical_submissions_name_their_own_tool_calls`
  compares both submissions with committed tool-call ids; renderer
  `test_identical_sources_join_by_call_not_submission_order` checks links even when
  identical sources are recorded in the opposite order.
- Refusals: `python::host_tests::refused_submissions_keep_their_source_and_provider_call`
  covers held and closed submissions; renderer
  `test_refusals_show_source_and_join_even_an_error_result` checks both entries.
- No provider id: `a_submission_without_a_provider_id_records_null_call` checks
  `null` plus rig's locally issued turn id; renderer
  `test_null_call_and_older_logs_label_source_fallback` checks the heuristic label.
- Round causes: `agent::runner::tests::a_round_names_the_requests_in_its_opening`
  checks unread 7, taken 9, orienting `[]`, and assigned work 12. Mock-backed
  `a_new_arrival_opens_a_round_naming_the_old_requests_too`,
  `a_parent_awaits_its_work_childs_typed_result`, and
  `a_request_on_a_roots_channel_is_answered_as_json` check emitted request,
  work, primary, and orienting round records.
- Receive context: `python::host_tests::a_take_names_its_execution_or_no_execution`
  checks execution 4 and an empty-context task; external-channel
  `an_external_receive_names_its_execution_or_no_execution` checks both paths too.
  Renderer `test_message_execution_join_is_labeled_as_a_claim` checks the label.
- Durable identity: `every_start_names_its_producer_before_starting`,
  `task_identity_is_bounded_at_check_and_start`, and
  `an_owner_task_identity_reaches_the_first_event` cover Rust and Python, omission,
  empty identity, exact ASCII/Unicode bounds, rejection, first event and accessor.
  Renderer `test_producer_task_is_an_escaped_fact` checks display and escaping.
- Catalog and schema: `each_event_has_exactly_its_data_fields` and renderer
  `test_the_sweep_covers_every_event_there_is` cover the new fields. Read through
  `events.md`'s identity provenance, three attempt meanings, and new-family rule;
  defining phase pages link to the rule. No new close-time resource was introduced.
- Reviewed reuse, quality and efficiency with an independent reviewer because this
  session does not provide `/simplify`. The review found and fixed external-channel
  receive context and clarified rig-local ids and interpreter-reported agent routing.

## Verification

- Full workspace tests passed with eight test threads and `CAP_DAC_READ_SEARCH`
  removed from the test subprocess's inherited/ambient capabilities. This
  container grants that permission bypass even to uid 1000; the unchanged CLI
  write-search-only-directory test requires directory reads actually to fail.
  No tests were excluded. The earlier highly parallel run's owner startup timing
  failure passed alone and in the final bounded-concurrency run.
- `cargo clippy --all-targets -- -D warnings`, `cargo fmt -- --check`, and the
  doc-style audit passed. The public API snapshots were regenerated with the
  pinned toolchain; the CLI snapshot is unchanged.
- All 126 renderer tests passed via `uv run --script scripts/render-session-test.py`.

## Review corrections

- Provider tool-call ids can repeat across model responses. The renderer now
  expires unmatched submissions at both `model.call` and `turn.committed`, checks
  source agreement even for an id match, and declines duplicate id candidates
  or ambiguous source-only matches. Regression tests cover a lost commit followed
  by id reuse (same and differing source), missing boundaries, and unmatched
  candidates at a surviving commit.
- Regenerated the Python reference from the existing source docstrings rather
  than maintaining its API signature and prose by hand. Added
  `scripts/python-api-reference.py` to the checks for these corrections.
- Correction verification: all 129 renderer tests, the generated Python reference
  check, doc-style audit, and `git diff --check` pass. No Rust or runtime source
  changed in these corrections.
