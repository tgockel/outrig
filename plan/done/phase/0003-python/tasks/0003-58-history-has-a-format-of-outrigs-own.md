# 0003-58 -- History has a format of OutRig's own

## Context

The conversation store is Rust's and rig-typed. `History` (`crates/outrig/src/agent/history.rs`)
holds a `Store` of `Turn`s whose `messages` are rig `Message`s; `commit_in` appends a turn, emits
`turn.committed` with the messages as `rig_json`, and pushes a mirror into the interpreter
(`Interpreter::push_turn`, `crates/outrig/src/python/host.rs`). The mirror is a projection:
`mirror` keeps the prompt, the reply text, each call's source and result text and the incomplete
flag, and drops reasoning, tool-call ids and every other part, so `runtime.history.turns`
(`crates/outrig/src/python/outrig/_interpreter.py`, `History` and `Turn`) cannot stand in for the
store. Each model call's view is chosen from the store (`Store::view`) and recorded as a
`Manifest`, whose `left_out` names each reasoning part the call's provider cannot take, by the
per-wire rule `Wire::takes` applies (`crates/outrig/src/agent/budget.rs`): unsigned reasoning is
left out of a call to an Anthropic model, a Responses model takes only its own row's ciphertext,
and a Chat Completions model takes everything. Promotions reach the store from `Context.promote`
and `demote` through `Interpreter::on_context` and `Store::change`. Nothing exports a store and
nothing imports one: the only export is the `turn.committed` event, and the store ends with its
session (the code map, section 4). `History::new` is made in `Agent::assemble`
(`crates/outrig/src/agent/mod.rs`), before any turn, which is where an import seeds. Line
references are left out: the files moved between the task's writing and its running.

OR-SUS5 asks for "a native, identified/versioned resumable format with full canonical model
history, relevant context-selection state, logical Session/agent relationships", validated on
import; OR-SUS7 asks that "saves belong to OutRig, not provider request JSON, dependency blobs or a
provider conversation handle", that canonical visible and tool-execution content and "typed
opaque parts with provenance" are preserved, that a Chat Completions to Responses continuation
keeps compatible history "while explicitly omitting or refusing incompatible opaque
reasoning/signatures", and that nothing is invented, rewritten or promised portable; it names
#716 as what supplies Responses routing with client-supplied context.

**This task reverses a recorded decision.** `doc/reference/events.md`, `turn.committed`, says of
`messages`: "the turn's messages, in rig's own JSON form, which can change when OutRig upgrades
rig" -- and the upgrade to rig 0.45 did change it: every item is tagged by `type`, ids are
objects, and a model's turn carries `origin` and `stop`, so `scripts/render-session.py` reads
both shapes; `plan/next/history-export-and-import.md` says the store "is crate-private, holds rig
`Message`s, and ends with the session." The validation (reversal 5) found that this extends
`embedding.md`'s rule -- no rig type in the public surface, so "a rig release cannot force an
`outrig` major" -- to the persisted form, which the deferred export entry already asked for, and
that the per-candidate eligibility of reasoning parts in `budget.rs` is the precedent for typed
opaque parts. The adversarial review that fed the requirements (issue 1) named export and import
at a quiescent boundary the "simplest spike", and `embedding-contracts.md`, section 1, found that
exporting `runtime.history` would lose provider reasoning, signatures and message structure.
`continuation.md`, "The format", designs what this task builds and absorbs
`plan/next/history-export-and-import.md`, whose open questions are this task's forks.

Downstream, for the record: `0003-59` fills the selection field and depends on this task.

## Goal

An agent's conversation is exported from a session at a quiescent point for that agent, in a
versioned format of OutRig's own, with typed opaque parts carrying their provenance, and attached
to an agent the owner creates in a new session under the same turn ids, with what the agent's
model cannot take omitted and recorded rather than sent.

**Revised on review (the maintainer's call).** The unit is one agent, not the session: when a
session ends the owner need not want every running agent saved, and when one starts it need not
want every saved agent started again. So the export is per agent, and the import is attached
explicitly where the owner creates the agent; nothing is restored that the owner does not attach.
The task's first draft exported a whole session's stores and restored "the root's" by agent id,
which would have routed a conversation by launch order, since root ids are minted `c<n>` and an
owner cannot choose them.

## Deliverables

- **The format.** A versioned, identified document of OutRig's own, one per agent, with no rig
  type in it, in `outrig::harness::history`: a turn is a round number, an incomplete flag and
  ordered messages; a message is a role and ordered parts, and a reply also names its origin --
  the style, the model and provider rows, the model identifier and the call that produced it --
  with what the provider needs to take it back as its own; a part is text, a tool call (id, name,
  arguments), a tool result (the call's id, ordered content), or a typed opaque part with
  `provider`, `kind`, the provider's JSON, and its provenance -- the provider and model rows, the
  model identifier, the call id and the session that produced it. Beside the turns: the promoted
  ids, each call's manifest and the agent's usage totals (fork 4), and the agent as the registry
  knew it -- id, name, class, parent, depth, model -- recorded, never restored. `provider` is the
  `style` the producing model was called with -- its own `[models.<name>].style`, else its
  provider row's (#796) -- so a style added later needs no format change.
- **Additive, with continuation metadata.** Within one version a reader keeps a field it does not
  know and a writer may add one, so a later task extends the document without a new version. The
  document carries a continuation-metadata section with two fields: the agent's model-request
  counter and limit (`0003-50`, OR-A4-2), carried and restored here; and its alias selection state
  (`0003-59`, OR-A5-2), named here and left empty for `0003-59` to fill. `model-policy.md` owns
  what both fields mean.
- **Conversions both ways**, in Rust: store to format at export, format to store at attach. A part
  the store's type cannot hold is kept beside its turn and never sent (fork 2), and the manifest
  of a call that would have carried it records it as left out with a reason.
- **The compatibility rule**, per provider pair, and per model within one style: Anthropic signed
  or redacted reasoning goes back whole to the Anthropic model that wrote it and is omitted and
  recorded toward any other; Chat Completions `reasoning_content` goes whole to the model that
  wrote it and is omitted toward any other; Responses encrypted reasoning goes back only to the
  row that wrote it, in the session that wrote it, and an attached conversation's is omitted and
  recorded toward every provider, Responses included; text, tool calls and tool results always go
  whole. The per-model column is the finding below. The manifest's `left_out` gains the reason,
  and the omitted parts are counted for the resume notice `0003-64` composes. The rule covers a
  move an alias makes between providers in the middle of a session (OR-A5-3): the next call's
  `model.call` records each part omitted in `left_out` with its reason, visible and tool history
  go whole, and an export taken afterwards records the omissions in its manifests.
- **`Wire::takes` is provenance-aware.** The view's per-wire rule becomes the rule above, so one
  table decides an attach's count and every later call, and an alias whose members cross
  providers (`0003-59`) applies the same table; the per-wire rule as it stood is recorded in
  `potential/cost-aware-commentary-preamble.md`. Rig 0.45 sends a reply's reasoning to any model
  but the exact one that wrote it as plain text in the model's own turn, since OutRig never asks
  for `foreign_reasoning` (`rig-core-0.45.0/src/completion/history.rs:457-470`), so the rule also
  compares the model identifier: today a Chat Completions call takes every provider's reasoning,
  and a move between two Anthropic models sends one's thinking to the other, both as text.
- **Export, per agent, at its quiescent point.** `Session::export_history(agent)` reads that
  agent's store under the store's lock and returns its document; it refuses, naming what runs,
  while the agent's round is open or its execution holds the interpreter's slot. Another agent
  that runs does not refuse it. `0003-62` calls it, per agent saved, inside the cut.
- **Import, attached where the owner creates the agent.** `SessionBuilder::history(document)` for
  the primary; `ConstructSpec::history(document)` for an owner-constructed root (`0003-46`), in the
  builder form and in `Session::construct` alike; `outrig.Agent(..., history=document)` for a host
  program's root. Each refuses an unknown format or version by name and validates every turn,
  before anything starts; seeds the store before the agent's first round, so its first call
  finds the turns in place; mirrors each turn through `push_turn` under its original id; restores
  the promotions in the store and in `runtime.context.promoted`; and continues round numbering
  from the last imported round. A builder with no primary refuses `history`, naming the spec as
  where it goes. Import runs no source.
- **The Python owner.** `outrig.Session` gains `export_history(agent)`, answered over the owner
  connection as JSON and handed to the program as a dict, and `outrig.Agent(..., history=)` sends
  the document with the root's launch. The owner connection's line cap rises from 1 MiB to
  256 MiB on both sides, since a conversation of a thousand 16 KiB turns is about 16.7 MB.
- **`turn.committed`** and `model.call`'s `opening` carry the canonical form (fork 1).
- **Events**: `history.exported` (turns, the stream sequence) and `history.imported` (version,
  where it came from, turns, promotions, parts omitted and why), execution diagnostics, added to
  `doc/reference/events.md` with their category; the import's turns are not re-emitted as
  `turn.committed`.
- **`lifecycle.md`'s close table** gains a row: an export in progress at the close finishes under
  the store's lock, and one asked for after it is refused; nothing is left waiting.
- **`## Decisions` records the reversal**: the two sentences quoted above and what replaced each;
  that the store's in-memory type stays crate-private and what it is; the compatibility rule as
  built, with the Responses column's status against #716; that `turn.committed` changed; what
  travels beside the turns; that export and attach are per agent; and the continuation-metadata
  section's shape, with the counter carried here and the selection field left for `0003-59`.
- `crates/outrig/public-api.txt` regenerated.

## Acceptance

Each is a mock-driven test unless it says otherwise.

- **Round trip.** An agent whose mock providers produced text, tool calls and results, an
  Anthropic signed reasoning block, a redacted one, an OpenAI `reasoning_content` part, an
  incomplete turn and two promotions is exported; a new session attaches the document to its
  agent; `runtime.history.turns` has the same ids, rounds, prompts, texts, sources, results and
  incomplete flags; `runtime.context.promoted` is the same; and the next model call's `model.call`
  carries the turns the old session's would have.
- **An unknown version is refused with the version named**, before anything starts; a document
  whose turn fails validation is refused naming the turn and the field.
- **Opaque parts travel typed.** The exported document holds each reasoning part with its
  `provider`, `kind` and provenance; a part of a kind the importer does not know is kept opaque,
  never sent, recorded as left out, and exported again unchanged.
- **The compatibility rule.** Exported under an Anthropic mock and attached to an agent on a Chat
  Completions mock: the signed block is not on the wire, the first `model.call` names it in
  `left_out` with its reason, and `history.imported` counts it. Attached to an agent on the same
  Anthropic model: the block goes back whole. The `reasoning_content` part goes whole to the Chat
  Completions model that wrote it and is left out toward the Anthropic one. Responses reasoning
  attached to an agent on the row that wrote it is left out as from another session. Text, calls
  and results are on the wire in every pairing.
- **The quiescent point.** An export while the agent's round runs is refused naming the round;
  while its execution holds the slot, naming its `execid`. Another agent running does not refuse
  it. One between the agent's rounds succeeds.
- **Import runs no source.** No `exec.submitted` is recorded by an attach, and a turn whose source
  writes a file leaves the file unwritten in the new session's workspace.
- **Relationships are recorded.** A child's export names its parent and depth.
- **Additive.** A document with an unknown field in a known version attaches with the field kept
  and exported again unchanged; the continuation-metadata section exists with its two field
  names, the model-request counter and limit carried from `0003-50`'s state and restored into it,
  the selection field empty, and a document whose selection field holds values the task does not
  read attaches without error.
- **A mid-session move.** An alias whose first member is an Anthropic mock and whose second is a
  Chat Completions mock fails over mid-session: the next `model.call` names the signed reasoning
  omitted in `left_out` with its reason, visible and tool history are on the wire, and an export
  taken after records the omission.
- **Each attach point.** The primary's, through the builder. An owner-constructed root's, through
  the builder-form `ConstructSpec`: the root's orienting round opens on the attached history,
  numbered after its last round; and `Session::construct` with the same spec on a started session
  does the same. A builder with no primary refuses `history` at start.
- **The Python owner.** `export_history(agent)` in a host program returns the document Rust would,
  and `outrig.Agent(..., history=document)` launches a root whose `runtime.history.turns` matches,
  for a document over 1 MiB too.
- **`turn.committed`** carries the canonical form, with the renderer's test fixtures updated and
  a log written before still rendered.
- `crates/outrig/public-api.txt` regenerated; `cargo test --workspace`,
  `cargo clippy --all-targets`, `cargo fmt --check` pass.

## Design forks

1. **What `turn.committed` carries -- Taken: the canonical form, in place of rig's JSON.**
   One schema then serves the event log, the renderer and the export, and the reversed sentence
   is replaced rather than left half true. The alternative keeps rig's JSON on the event and adds
   the canonical form nowhere in the log, which leaves the renderer reading a form that can change
   with rig.
2. **The store's in-memory type -- Taken: it stays rig-typed**, with what rig cannot hold kept
   beside its turn and recorded in `left_out`. The alternative makes the store canonical and
   converts to rig at assembly, which is the larger change and is not needed for the export to be
   OutRig's.
3. **Whole or incremental encoding -- Taken: whole, one document per export.** `0003-12`
   measured about 16.7 MB of JSON per thousand 16 KiB turns (`history.md`, "The store"), which a
   save carries once. Incremental appends are the alternative, to be chosen on a measurement of
   save frequency times size, not now.
4. **What travels beside the turns -- Taken: the per-call manifests and the agent's usage
   totals, each optional.** Manifests are ids and are "the only precise answer to 'what did this
   decision have available'" (`history.md`, "Promotion"); usage comes from the ledger as totals of
   unique attempts, with no price. The alternative carries turns and promotions alone.
5. **Whether `Wire::takes` becomes provenance-aware -- Decided on review: yes, a deliverable
   above**, so one rule decides both an attach and every later call, and a chain whose members
   cross providers applies the same table; the mid-session move `model-policy.md` describes
   depends on it. The alternative, rejected, leaves the view's per-wire rule as it is and applies
   the pair rule at import alone, which lets a later failover send what the import would have
   omitted.
6. **Omit or refuse -- Decided: omit and record.** OR-SUS7 allows either; omission keeps the
   conversation usable and the record honest, and nothing asks for a strict attach yet, so the
   option that refuses is `plan/next/strict-history-attach.md`.
7. **Which stores an import restores -- Dissolved by the revision above**: the owner attaches
   each agent's document where it creates that agent, and nothing else is restored. `0003-65`
   decides what of a saved agent's children a resume does.

## Decisions

- **Per agent, attached where the owner creates the agent (the maintainer's call, on review).**
  The first draft exported a session's every store and restored "the root's" by agent id; root
  ids are minted `c<n>` in launch order and an owner cannot choose them, so that would have routed
  a conversation by launch order, and an owner need not want every running agent saved, nor every
  saved agent started again. So `Session::export_history(agent)` returns one agent's
  `Conversation`, refused only while that agent is busy, and the owner attaches each where it
  creates the agent: `SessionBuilder::history` (primary), `ConstructSpec::history` (a root, in the
  builder form and `Session::construct` alike), `outrig.Agent(..., history=)` (a host program's
  root). `outrig.Session(history=)` is not built, and fork 7 dissolved.
- **The reversal.** "the turn's messages, in rig's own JSON form, which can change when OutRig
  upgrades rig" (`events.md`, `turn.committed`) is replaced by `messages` in OutRig's own form,
  `harness::history::Message`, the form an exported conversation holds; a log written before
  holds rig's, which `render-session.py` still reads. The store "is crate-private, holds rig
  `Message`s, and ends with the session" (the absorbed `plan/next` entry) is replaced by: the
  store stays crate-private and rig-typed, and a conversation outlives its session as
  `harness::history::Conversation`.
- **The store's in-memory type (fork 2).** Still rig `Message`s. Each `Turn` gains `incomplete`,
  `issuer: Option<Issuer>` -- model row, provider row, `Wire`, identifier, `CallId`, and for an
  attached turn its session and `imported` -- and `beside: Option<history::Turn>`. No index side
  table: an attached turn whose round trip through rig's types is not exact (a field or a kind
  this OutRig does not know, content it does not send) keeps the form it came in beside it, which
  its export gives back verbatim. Inexactness is found by converting the turn back and comparing,
  rather than by listing cases. In a reply, a part rig cannot hold comes in as rig's
  `Opaque { item: {"type": "outrig.kept"}, replay: false }`, so part indices line up and each call
  names it left out, `unknown-kind`; outside a reply it is dropped from rig's form.
- **The format.** `format: "outrig.conversation"`, `version: 1`; `session`, `sequence`, `agent`
  (a record, never restored), `turns`, `promoted`, `calls`, `usage`, `continuation`; every struct
  keeps fields it does not know (`#[serde(flatten)] other`). A message is `{role, parts}`, a reply
  also `origin` and `stop`; parts are `text`, `tool_call` (`issued` for a rig-minted id),
  `tool_result` (`error`), `opaque` (`provider` -- the style --, `kind`, `text`, `data`,
  `replay`, `provenance`) and `unsupported`, for content OutRig never writes. Opaque kinds:
  `signed-reasoning`, `redacted-reasoning`, `reasoning`, `encrypted-reasoning`, `provider-item`.
  `Conversation::from_json` reads `format` and `version` before anything else, then each turn and
  each part on its own, so an error names the turn and the field; `check` validates ids, rounds,
  each round opening on the user's side, calls answered in their turn, parts by role, promotions.
- **A reply's provider items and origin travel as data.** Each part's `item` is its provider's
  own JSON, and a reply's `origin` carries, besides the style, rows, identifier and call, rig's
  wire name, provider descriptor, response ids and context fingerprint as plain strings: rig
  replays a signed block as thinking only for a reply whose origin names the target model. The
  event-log rebuild test, through all three adapters, reads every turn back from the log through
  the conversion and matches what each mock received.
- **The compatibility rule as built.** `Target::judge` replaces `Wire::takes` and returns a reason.
  Rig 0.45 sends a reply's reasoning to any model but the exact one that wrote it -- its origin's
  API, provider and model -- as plain text in the model's own turn, since OutRig never sets
  `foreign_reasoning` (`rig-core-0.45.0/src/completion/history.rs:457-470`, `:1180-1260`), so
  reasoning and a provider's items go only to their own model: `other-provider` across styles,
  `other-model` within one, `other-vendor` for the same model through another of rig's
  providers; then `unsigned` and `stale` for Anthropic, `other-row`,
  `other-session` and `unsigned` for Responses, `not-replayed`, `unknown-kind` and
  `unknown-origin`. The writer is read from the reply's rig `origin`, which is what rig compares,
  and the issuer's row and `imported`. Two behaviors change: a Chat Completions model no longer
  takes every provider's reasoning, and one Anthropic model of an alias is sent none of another's
  thinking; both were sent as text before.
- **The Responses column against #716.** #716 closed before this task, sending a row back its
  own ciphertext within a session, which stays. An attached conversation's encrypted reasoning is
  left out toward every model, the same-named row included, as `other-session` (the maintainer's
  call): a new session cannot verify the row still answers for the account that encrypted it, and
  a mismatch can make the provider refuse the whole call.
- **Fork 6: omit and record (the maintainer's call).** The strict option is
  `plan/next/strict-history-attach.md`.
- **`turn.committed` changed (fork 1)**, and so did `model.call`'s `opening`, boxed so
  `Payload`'s variants stay within clippy's size rule; `left_out` gains `reason`
  (`event::Omission`). `TooLarge`'s budget is boxed for the same reason, `Budget` having gained
  `identifier`.
- **What travels beside the turns (fork 4).** `calls`: each call's manifest as its `model.call`
  records it, kept in the store typed (`event::ModelCall`) and serialized only at export, an
  attached conversation's records, as JSON, ahead of this session's; the
  store's call counter goes on from an attached conversation's, so `call` numbers an agent's
  calls across its conversation (`events.md` says so). `usage`: the attempts and `Usage` summed
  over the agent's slot's unique attempts, added to what an attached conversation carried. A
  conversation's unknown fields, its continuation's, and its `selection` are carried to the next
  export (`Carried`).
- **The continuation-metadata section.** `continuation.model_requests` is `harness::ModelRequests`
  serialized (`spent`, `limit`, `warnings`, `warned`), now also `Deserialize`, restored by
  `RequestLimit::restore`; a root launch that names its own limit (`ConstructSpec::
  model_request_limit`, the program's `model_requests=`) starts its count afresh under it, as
  `model-policy.md`'s reset at resume does, whose notice is `0003-64`'s. `selection` is `null`,
  and a conversation holding one keeps it unread, for `0003-59`.
- **Export's quiescent point and its locks.** `Busy` while the agent is launching or a round of
  its is open, and while its kernel's slot is held (`Interpreter::holding`), naming the
  `execid`; `NoAgent` for an id the session does not hold, or released or wedged. The primary
  needs no lifecycle check: `Session::round` takes `&mut self`, and a dropped round's execution
  is the slot check's. The registry is read and released, then the slot, then the store under its
  own lock, so no lock is held across another; a round that opens between the check and the read
  leaves a consistent prefix of turns, which `0003-62`'s pause removes. `history.exported` and
  the conversation's `sequence` name the stream's latest event id.
- **One attach path for every root.** The conversation rides the owner's `agent.spawn` line as
  JSON -- `ConstructSpec`'s, or the program's -- and `Children::launch` reads, checks and prepares
  it before an id is minted, so a bad one fails the launch with nothing made. Only the owner's
  line may carry one; `outrig.Agent(history=)` in a kernel raises `TypeError`. The builder checks
  its own and a builder spec's in `check` and `start`, before the container starts, and refuses
  `history` on a builder with no primary (`ImportError::NoPrimary`). `Agent::attach` seeds the
  store right after the agent is built and before its runner or first round, judging
  `history.imported`'s `omitted` by the head's budget through the same `fit` every call uses.
  Promotions reach the interpreter on a new host-to-interpreter `promoted` line, which sets
  `Context._promoted` without writing back; a constructed root is seeded after `adopt`.
- **The export's refusals keep their kind.** Over the owner connection, `history.export` answers
  `{"kind", "message"}` -- `busy`, `released` -- which a program raises through `_host.py`'s
  `_ERRORS` as `RuntimeError` and `outrig.AgentReleased`, waiting for the instance's launch as
  its other owner requests do, and `outrig.SessionClosing` once the session is closing.
- **The owner connection's lines are 256 MiB (the maintainer's call)**, on both sides, about
  fifteen thousand 16 KiB turns. The test that checks a program refuses an over-long line before
  sending it lowers the Python module's bound in its own program.
- **`help(outrig.Agent)` stays within its bound**: the host paragraph's last sentence names
  `session=` and `history=` as the host's and `facilities=` as a kernel's, in place of the
  `NotImplementedError` clause.
- **Where the acceptance is tested.** Round trip: `attach_tests::
  a_conversation_exported_and_attached_reads_as_it_did` (signed and redacted thinking,
  `reasoning_content` through a mid-round failover, promotions, the next call's view, no source
  run again, unknown fields and the counter), `an_incomplete_turn_stays_incomplete` (over
  `every_cut`'s mid-batch round), and `history_tests::an_attached_conversation_is_the_conversation_it_was`
  (every kind, Responses' included). The rule: `each_model_is_sent_only_what_it_wrote_of_an_
  attached_conversation` over every pair of styles, and `budget`'s table. Busy during a round is
  a root's (`root_tests`), since a primary's round holds the session; a child's relationships are
  a root's record (`owner`, depth 1).
- **Follow-up**: `plan/next/context-bound-thinking-after-attach.md` -- an endpoint that refused
  `drop_block` compares rig's context fingerprint, which a new session's system prompt changes.
- **Review fixes.**
  - **The rule compares rig's provider name too (`other-vendor`).** An Anthropic candidate whose
    endpoint refused `drop_block` calls through a model on a dialect renamed
    `anthropic-unbound`, so rig does not ask. rig's own-model test compares the origin's
    provider name (`Origin::same_model`), so thinking written through either dialect is another
    model's to the other, and is sent as text. That held within a session before this task, for
    thinking written before the refusal. An attach widened it to a conversation written unbound
    and attached to an endpoint that asks.
    - `Budget` and `Target` carry `unbound`, set per attempt from the candidate.
    - The target's name is `Wire::vendor()` (rig's `anthropic` or `openai`, the clients
      `build.rs` uses), or `budget::UNBOUND`.
    - The writer's is the reply's `origin.provider`.
    - Every mock test through rig's real clients would fail if `Wire::vendor()` named another
      provider than those clients record.
  - **A reply of no parts is left out**, as before this task, by `fit`'s fast path as by
    `as_sent` and `ends`. An attached conversation can hold one, and rig refuses an empty
    message before sending.
  - **A child runner's round marker clears when the runner is gone.** A guard declared first in
    `runner::run` drops after the round's own drop record. A close or a release aborts a runner
    mid-round, and the registry's `round` stayed set, so the agent read busy to an export
    forever.
  - **`ResultContent`'s variants keep unknown fields**, as every other struct of the format
    does.
  - **The Python owner connection's reader joins a line's chunks once.** It no longer
    concatenates and rescans the whole prefix on each 64 KiB read, which made a re-exported
    256 MiB conversation quadratic.

## Dependencies

- **Hard: `0003-11`, `0003-12`.** The store, the view, the budget and `left_out`.
- **Hard: `0003-19`.** The session API the export and import join, and the event stream.
- **Hard: `0003-28`, `0003-29`.** Sessions with no primary agent, and the Python owner the
  export and import reach over the owner connection.
- **Hard: `0003-30`.** The children's registry, whose relationships the document carries.
- **Hard: `0003-50`.** The per-agent model-request counter and limit, which the
  continuation-metadata section carries; it lands before this task under the phase's numbering.
- **Hard: `0003-46`.** The owner-constructed root an import restores as the root, attached to its
  `ConstructSpec` by agent id.
- **Soft: `0003-35`.** A host-declared root child's store.

## See also

- `plan/phase/0003-python/continuation.md` -- "The format", "One continuation: a new
  session", "What a package holds, and what it never holds".
- `plan/phase/0003-python/history.md` -- the store, the view, promotion, and the unit of both.
- `plan/phase/0003-python/embedding.md` -- "Stable at 0.3.0, not before", "Not in this phase".
- `plan/next/history-export-and-import.md` -- absorbed by this task and `continuation.md`.
- `plan/phase/0003-python/potential/cost-aware-commentary-preamble.md` -- the per-wire rule as it
  stands.
- `crates/outrig/src/agent/history.rs`, `budget.rs`, `mod.rs`; `crates/outrig/src/python/host.rs`,
  `outrig/_interpreter.py`, `outrig/_host.py`; `crates/outrig/src/owner/mod.rs`.
