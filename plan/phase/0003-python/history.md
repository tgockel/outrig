# History

Today a conversation is one thing: a `Vec<Message>` that is simultaneously the record of what
happened and the payload sent to the provider. Those are different jobs, and this page separates
them. The **store** is everything that happened, held in Python where the agent can read it. The
**view** is the subset that goes over the API. The agent scans the store with ordinary code and
promotes what it wants into the view.

The economics are the point. Scanning the store costs no context, because it happens in Python
and only the result of the expression is observed. So an agent can look at everything it has ever
done and pay only for what it decides to keep -- which is the same trick the rest of this phase
rests on, applied to the conversation itself.

## A round contains turns

The vocabulary is introduced here because this is where the distinction does work. It holds
across the phase.

A **round** is one prompt or message, the agent working, and yielding control back --
`execution-and-rounds.md` owns the lifecycle. A **turn** is
one model call and the tool results it requested -- what rig already means by `max_turns` and
`ModelTurnFinished`. A round contains many turns.

This concedes "turn" to the inner meaning rather than competing with rig for it, and promotes the
word the repo already uses for the outer one. It makes `max_turns = tool_call_max + 2` readable:
a round permits at most that many turns.

Only the new loop and these documents adopt it. `outrig-cli` uses "turn" across twelve code files
and `doc/` across eight, and editing those is what `crate-split-tradeoffs.md` rules out. The
legacy loop keeps its own vocabulary because it is a different system.

## Why this is newly safe

Pruning a conversation used to destroy the agent, because history *was* the state. This phase
already changed that -- `README.md` puts it as "the conversation history is no longer the only
thing carrying state" -- and `messages.md` makes it sharper still: a round can end with an
operation still running under a name, and a later execution awaits it again. So at the moment an
agent yields, the work is in a name and the state is in the namespace. History is the only thing
that does not have to survive.

The honest limit is that an agent's *intent* is in history and is not in the namespace unless the
agent put it there. Pruning is safe exactly to the degree state has been externalized. The
variable inventory is how a pruned agent re-orients, and binding what matters to a name is the
habit the whole design rewards.

**"Nothing is lost" is a statement about storage.** The store keeps every turn, so no turn has to
be summarized to survive. Decision-making is a different question, and the design makes an
assumption about it: the first N and the last M turns, plus what the model promotes, are enough
to decide well. That is an unverified hypothesis, not a property of large models: a large context
window does not stop a fixed first-and-recent selector from leaving out an instruction given in a
middle round while token space remains, because the selector cuts by position and not by room.
The model's ability to promote what it deems critical is what makes the assumption workable: a
constraint it recognizes as one stays in the view wherever the window moves. A source-linked
active-intent record -- the current goal, explicit constraints, and decisions still open, each
pointing at the turn it came from -- is `potential/active-intent-record.md`, whose evaluation is
what tests the hypothesis, against disciplined promotion, possibly in 0.3.1; a versioned
selection strategy at the existing seam is `potential/history-selection-seam.md`.

Two things follow for the design. First, user input is data the agent's code reads, not text that
enters the model's history by itself: a message is announced by count, the agent's code receives
it, and only what that execution observed enters the turn (`messages.md`). So the agent can
record a shorter form of a long message, and what the model sees later is separated from what
the user typed; `potential/input-rewritten-into-history.md` holds tooling for that. Second, the
history and view structures and their methods are substitutable: an addition such as the intent
record adds a field or a method and changes no existing one, so it breaks no API. `0003-19`'s
public surface owns that requirement (`embedding.md`).

## The store

The full history, mirrored into the interpreter as ordinary Python data as the host authors it. Not
a proxy: the agent writes expressions, not queries. Its persisted form, which outlives the session,
is `continuation.md`'s ("The format"; `0003-58`), which reverses the rule that the store ends with
the session and folds in the export entry that was in `plan/next/`.

```python
# None of this reaches the model. It is Python, over Python data.
failed = [t for t in runtime.history.turns if t.failed]
costly = sorted(runtime.history.turns, key=lambda t: t.tokens)[-5:]

# Only what is promoted is paid for.
runtime.context.promote(failed[-2:])
```

The shapes above are illustrative; the signatures are not settled here.

Holding it whole is the simple choice rather than the clever one. The cost is interpreter memory
proportional to the session, under the same memory ceiling as everything else
(`agent-placement.md`). If that becomes a problem the fallback is known -- mirror each turn's
shape and fetch bodies on demand -- and it is a change to one side of the protocol rather than to
the idea.

Treat that as a measurement gate rather than a worry. Bounding observations per execution does not
bound a session: sixteen kilobytes a thousand times is sixteen megabytes, and the ceiling is shared
with every co-hosted agent, so history growth is a way for one agent's long session to degrade its
siblings. Measure the host record, the transport, and the Python mirror separately, and decide the
response before the growth is real rather than after.

`0003-12` measured it. A thousand turns, each a 16 KiB result -- the most one execution's output
can be -- are 16.4 MB of text: the host's store holds 16.7 MB of it as JSON, the transport carries
16.5 MB in lines no longer than one turn, and the mirror holds 16.9 MB as `tracemalloc` counts
it. So each side costs about what it carries and no side multiplies it. Only the mirror is under
the ceiling: in a 4 GiB container the ceiling is 2 GiB, and the mirror reaches an eighth of it
after about fifteen thousand such turns. The response is decided: past an eighth of the ceiling
the interpreter says so once on stderr, which the host logs as a warning, and keeps everything.
What comes after the warning is the fallback above, `plan/next/history-bodies-on-demand.md`.

## The view

What the provider actually receives. By default a window: the first few rounds and the most
recent few, with everything between reachable in the store and promotable into the view.

**The unit of both the window and a promotion is a turn.** `doc/usage/run.md:298` requires
protocol-valid history -- an assistant message carrying a tool call must be followed by its
result, and OutRig already synthesizes a placeholder when the tool-call cap fires mid-sequence. A
turn is exactly the span that keeps that pairing intact. Cutting by message would mean writing
repair logic and keeping it correct across providers whose role-alternation rules differ; cutting
by round is coarse enough that one tool-heavy round is most of a budget. A turn is the unit that
is safe without repair.

For a provider that requires the user's and the model's turns to alternate, the turn stays the
unit: `[providers.<name>].role-alternation = "strict"` has the view withhold the turns that would
put one role after itself, rather than cut inside one or synthesize a repair. A promotion that
would follow the model's own reply is withheld; a round that ended on tool results is withheld
whole once the next round opens, since each of its turns ends on results; the turn a call
answers is never withheld, and an earlier round's closing reply yields to it instead. The
manifest names each turn withheld (#472).

A provider that refuses a call for what it carried -- an empty reply ending in `content_filter`
or `refusal` -- would refuse every later call too, since the view keeps the first rounds and a
failed round changes nothing. So the turn stays, and only its results go: the call is sent once
more with a notice in place of each result of the turn it answers, the one thing no earlier call
carried, saying why and that the results are whole in `runtime.history`. Once that is answered,
every later call carries the notice in their place, and the manifest names the turn in `refused`
(#722).

### The budget

Counting retained rounds is not a budget. A first-and-recent window plus a few promotions can
still exceed the context window, and a single turn -- fifty tool calls and their results -- can
exceed it alone. So the view is assembled against a size estimate rather than a count:

- a conservative token estimate for the assembled request, the provider's limit, and a reserve for
  the completion;
- a priority order when it does not fit -- the current turn and the protocol data it requires are
  not ordinary eviction candidates;
- deduplication, since a promoted turn may already be inside the recent window;
- an explicit, actionable failure when one intact turn cannot fit at all.

Post-call usage reporting is good calibration and cannot admit the first oversized request safely,
so the estimate has to happen before the call.

`0003-12` built it, and its `## Decisions` record why each part is as it is:

- The limit is `[models.<name>].context-window`, the model's whole window in tokens. A row that
  names none is held to an assumed 128,000 with a warning, and never to a window inferred from its
  identifier. Each candidate has its own.
- A call's room is the window, less the reply's ceiling -- at most a quarter of an assumed window
  -- and less the system prompt and tool definition. Tokens are estimated from each message's JSON,
  a token per three ASCII bytes and one per other character, and counted once per turn.
- The view is chosen as before, then filled in the order it is kept longest: the turn that opens
  each first round and the round in progress, oldest first, since the agent read what the user
  asked there; the rest of the round in progress, newest first; promotions, newest first; the rest
  of the window, the first rounds with the recent ones, newest first. A turn that does not fit is
  passed over, and smaller ones still go. Filling the first rounds oldest first, as this did until
  #667, kept a long first round's reading and dropped its result, all of round 2, and every recent
  round; inside a round, the round's own oldest-first eviction dropped the user's request first.
- That fill runs only when what is chosen no longer fits, and then in half the room beside the turn
  the call answers: a cut. Each later call of the round is sent what the cut kept and every turn
  committed since, until that no longer fits and the view is cut again; while everything chosen
  fits, it goes whole, and a round's calls only add to it. A provider's prompt cache matches only a
  request that begins as an earlier one did. Filling afresh on every call, as this did until #666,
  changed the front of nearly every request once the view was full -- each new turn evicted the
  round's oldest, and a small turn came back whenever a few hundred tokens came free -- and in one
  session that left 13.64M of the 13.93M input tokens of its last 131 calls uncached. So a turn a
  cut leaves out stays out until the next cut, however much room comes free. A round's first call, a
  promotion or a demotion, and a model whose window the cut does not fit choose afresh. One cut
  serves every model of an alias, so a call that moves to another is sent what the one before it
  was, and a smaller window's cut is what the next call is sent. Half is fixed: no setting says
  whether a provider caches, and a cut costs one that does not only the context it leaves out.
- On the `anthropic` style, a cut changes what came before each turn it keeps, as a round's
  window moving on or a promotion does, and Anthropic's newer models refuse a thinking block
  sent back after that. So a call leaves out the thinking of the first turn whose earlier context
  changed, and of every turn after it, and the store records each so it stays out: a block put
  back would break those produced while it was gone. Thinking before the change, and of every
  turn produced since, still goes. Each call also asks for `prefix_mismatch_behavior:
  "drop_block"`, under the `thinking-binding-controls-2026-08-01` beta, as a backstop for a
  change the store does not see; an endpoint that refuses that is sent the call again without
  it, and every later one goes without (#750). The API's drop alone, as this was in #666, held
  for one request: the stale blocks went out again with every call, and each took every block
  after it, so nothing the model thought after a cut came back to it.
- The turn a call answers is never left out. When it alone does not fit, the call is not made, and
  the round ends naming the turn; the next round is an ordinary one that leaves it out.

What this fixes is worth stating precisely, because an earlier draft of this page overstated it.
There is no token accounting anywhere in the tree today, so a session that outgrows its window
sends an oversized request, takes a 400, and -- because `PromptError::CompletionError` carries no
history -- has nothing appended and is told "history unchanged, send the prompt again." Every
later round fails identically and the only escape is `/reset`. A budget does not make overflow
impossible; it makes it **recoverable and legible**: the loop reports which turn would not fit
and what it dropped, instead of resending the same doomed request forever.

## Promotion

The store is host-authoritative and append-only, with a stable id per turn. The Python mirror is
for reading: editing a local object must not rewrite the authoritative past, and a promotion names
a canonical id rather than submitting content. An agent cannot promote a turn it invented, and a
mutated copy promotes as whatever the original said. Immutable-feeling objects are a reasonable
API choice for making that obvious; they are not a security boundary, and nothing here treats a
Python attribute as one.

The semantics that have to be decided rather than discovered, because the implementation will
answer them accidentally otherwise:

- **Lifetime.** A promotion persists until removed -- `runtime.context.demote(turn)`, since
  `0003-12`. The underlying `RequestPatch` is per-turn and non-sticky, so something has to
  remember; that is an implementation detail and the model-facing promise should not leak it.
- **Idempotence.** Promoting the same turn twice is the same as once.
- **Order.** Promoted turns appear in their original chronological position, not in promotion
  order. A conversation that jumps backward reads as corruption to a provider and to a human.
- **Timing.** A promotion during an execution affects the next model call in the same round.
- **Stability.** A scan sees a stable prefix; turns appended while it runs do not shift what it
  already looked at.
- **Completeness.** An in-flight turn becomes promotable when it commits, and not before.

**Record the view that was actually sent.** The promotion event in `observability.md` says what
the agent asked for, which is not the same as what the provider saw: the window moves, duplicates
collapse, the budget evicts, and a retry or a failover to a smaller model reassembles everything.
So each model call records an ordered manifest of the canonical ids it actually carried, plus the
selection metadata. Content need not be duplicated when it can be reconstructed from the records.
That manifest is the only precise answer to "what did this decision have available", which is what
both a human and any future diagnostic agent will want first.

## What the store holds

Exactly what the model saw: an execution clipped to 16 KiB is stored as 16 KiB with the same
marker, matching `observability.md`.

Large output is not this subsystem's problem, and making it one would be a mistake. The agent
already has better tools: redirect to a file under `/workspace` and read it back, or stream it and
filter as it arrives.

```python
proc = await asyncio.create_subprocess_exec(
    "cargo", "build", stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.STDOUT
)
errors = [line async for line in proc.stdout if b"error" in line]
```

That is the idiom worth teaching, and it composes with everything else here: what the agent binds
to a name survives pruning by construction, while what it merely printed does not.

## The mechanism exists

`RequestPatch.history` in rig 0.40 is documented for this exact purpose -- "Replace the prior chat
history sent to the provider this turn only ... The enabling primitive for context-window
compaction / summarization middleware." OutRig already uses it: `subagent/injection.rs` patches
history mid-round to fold in a parent's steer, applied from `OutrigPromptHook` on
`StepEvent::CompletionCall`. It appends; a view returns a shorter list through the same call.

Three constraints come from that precedent, each of which has already caught someone:

**The patch is per-turn and non-sticky.** `injection.rs` documents this in its module header,
having been bitten by it: a steer applied once vanishes from the next model call. The view has to
be re-applied on every turn and folded back at round end.

**`extend_history_with_new_suffix` compares by prefix.** It decides whether rig returned the whole
history or only the new part by testing equality against the live history. Mutating the store
while rig holds a stale snapshot silently fails that test and takes the branch that concatenates
the entire pre-prune history back on.

**The hook is already the seam.** `OutrigPromptHook` is `Clone` with its state behind `Arc`, and
the loop already clones it before handing it to rig so the original stays interrogable. A
store-backed view uses the same seam.

## History stops being owned by whoever runs the round

Today it is moved rather than borrowed:

```rust
let mut h = std::mem::take(&mut *history.borrow_mut());
let result = agent.run_turn(&line, &mut h).await;
*history.borrow_mut() = h;
```

Two things follow, and they are the two complaints that started this. Nothing can touch history
mid-round, because during the await it is a local inside a future. And an interrupt loses all of
it: cancellation drops that future, the write-back never runs, and the cell keeps the empty vector
`mem::take` left -- the "SIGINT silently empties conversation history" defect `outrig run`
carried until 0.2.1 fixed it.

The store owns the history; a round borrows a view of it. That is the same change in both cases.

Ownership settles when history is written, too. A turn commits when it is complete; a round that
dies partway leaves the turns that finished and an explicitly incomplete one, rather than all or
nothing. Two rules follow and neither is optional: an executed effect is never erased because a
later model call failed, and a placeholder standing in for a missing tool result never implies the
call did not happen. An unknown outcome stays unknown. Repairing history is not a reason to re-run
anything that was already accepted.

Worth sequencing with this: #197 (partial turn history on a failed model call) proposed
accumulating history in the hook so OutRig holds its own copy, and warned the fix is only right
"if the hook's copy becomes *the* copy rather than a second one." A store makes that true by
construction.

## Rejected alternatives

**Rejected: summarizing what gets dropped.** The standard answer, and the most forgiving of an
agent that never thinks about its context. It costs a model call at exactly the moment the design
was trying to save time, and it introduces a failure that is hard to see -- a confident summary
that dropped the one constraint the user cared about. The store makes it unnecessary as storage:
nothing is lost, so nothing has to be compressed to survive. Whether the view is enough to decide
on is the assumption "Why this is newly safe" states, and the intent record filed there is the
alternative to evaluate if disciplined promotion is not enough.

**Rejected: cutting by message, with synthesized repair.** The finest control, and it makes every
provider's validity rules OutRig's problem. A turn gives most of the benefit with none of that.

**Rejected: a proxy store the host answers queries against.** Bounded memory and one copy, which
is genuinely attractive. It is not "scanning with Python" -- every new kind of question becomes a
new protocol message, and the query vocabulary becomes a surface to design and maintain forever.

## Open questions

- How the model learns the window exists. An agent that cannot see the middle will not know to go
  looking for it, and whatever tells it costs context on every round. A line in the preamble, a
  marker where the cut is, and a count are all candidates and none is obviously right. `0003-11`
  took the preamble line and the count, in a round's opening line, and its `## Decisions` say
  why not the marker.
- Whether the default window is configurable, and in what unit. Rounds read well and a tool-heavy
  round is not a predictable size. `0003-11` fixed it at the first two rounds and the six before
  the current one, with no setting. `0003-12` left it so: the budget is in tokens and bounds what
  the window chooses, so the window's unit no longer has to be the one that keeps a call small.
- What the user gets beyond `/reset` -- a way to see what the model is currently being sent would
  answer a question that is currently unanswerable.
- Whether a promotion is visible to the model as an event in its own context, or silently changes
  what it sees between rounds. It is silent so far; the per-call manifest records what each call
  carried and why, for a human to read.
- Which turn holds the user's request. The budget keeps the turn that opens a round, which holds
  the request only when the agent reads its messages on the round's first call. Keeping the turn
  whose code received the message would be exact, but the store would have to learn which turn
  that was (#667).

## Unverified

- That a turn is a safe cut on every provider. It follows from tool-call pairing, which is
  universal, but role-alternation rules are not: a Bedrock-backed Claude reached over an
  OpenAI-compatible gateway is already known to be strict about consecutive roles. Tool-call ids,
  provider reasoning metadata, empty content, and gateway rewriting are all candidates to break it
  too. A promotion makes one such case certain: a turn that is not its round's first opens on an
  assistant message, so it follows another assistant message. Anthropic's API merges the pair and
  OpenAI's accepts it; a strict gateway may not. `0003-12` exercised a shortened history against
  both adapters, through rig's own conversions and a mock of each: every cut the view makes keeps
  each call beside its result, and the same-role pairs are where the manifest says. The supported
  subset is published in `doc/reference/cli.md`, and a refused call that carried a pair says so
  and names `role-alternation = "strict"`, which has the view alternate by construction (#472).
  That pass also opens every view on the user's side, on the belief that a strict gateway
  requires that too. Both are exercised against a mock that refuses as Bedrock's Claude does; no
  live strict gateway was tried.
- `RequestPatch.history` was read from rig 0.40's documentation and from `injection.rs`'s use of
  it, not exercised with a shorter list than rig supplied. `0003-11` sent one on every model
  call, and `0003-12` asserts the result on the wire through both adapters, against mocks. A live
  endpoint is still unexercised.
- The token estimate. It was first an uncalibrated rule that over-counts code and prose; a
  session on Claude Opus 5 then reported 8-13% more input tokens than it estimated, so a call
  could exceed a real `context-window` (#668). Each candidate's estimate is now scaled by the
  ratio of the input tokens its latest answered call was reported at to what the rule estimated,
  never below the rule and at most 3x. A provider's refusal of a request as too long is still not
  parsed.


## Retained producer state

Each agent's host-side history also owns a retained-block registry. This is not a turn selector
or a memory store: a host producer publishes already-rendered text under a reserved key, replaces
it with a newer revision, or removes it. Nothing runs, reads a file, or fetches data during call
assembly. Children start with their own empty registries. No interpreter API is exposed here.

The round hook freezes accepted revisions after committing the turns a call answers. All of
that call's candidates, retries, and resends use that snapshot; later publications wait for the
next call. A view carries the current revision of every accepted block. If its selected turns
already carry that revision, nothing is appended. Otherwise the view appends a labeled text
part after the prompt's other parts: the opening on a first call, the latest results afterward.
Cuts, strict-role withholding, and smaller candidate windows can each require a fresh instance.
For a tool-results prompt, the text goes at the end of the last result's content. OpenAI would
send a neighboring top-level text part as a separate user message after the tool messages;
a strict gateway would read that as two user-side messages in a row. Nesting the text in the
result adds no wire role on any provider. For an opening, the instance extends the existing
text part: Responses would also split neighboring text parts into separate user messages.
When a provider refuses original tool results, the view replaces those results with notices
before applying retained overlays. Refusal resends and later withheld views therefore carry
the accepted state in full, and reconstruction applies the same order at the original indices.

An instance remains at that exact message position with its turn. A newer publication appends
a new instance; it does not rewrite earlier context. Within an uncut round each request therefore
begins as the previous one did, including with Anthropic thinking and moving prompt caching.
Instances identify their producer, key, and revision, say earlier revisions are superseded, and
say the content is reported state, not instructions. Labels and content use JSON string escaping
plus escaped bracket delimiters; no content is evaluated. Removing a key publishes one ending
line. History keeps a delivered ending as a corrective tombstone. If a later selection exposes
an older revision without the ending's carrier, it appends that same ending revision again.
When no older state is visible and no ending awaits its first delivery, nothing is appended.
Earlier instances and request prefixes remain unchanged.

Ordinary-producer caps include labels and escaping: 256 estimated tokens per block, 512 total, at
most four keys, and at most 64 bytes each for key and producer. An over-cap publication is refused
whole and leaves the earlier revision intact. These fixed caps, without a planner block, leave room
for the bounded opening within `Budget::new`'s 1,024-token minimum usable room, after system/tool
overhead and reply reserve. Only when retained state is active, an oversized opening announcement is
shortened to at most 512 estimated tokens, including an explicit notice to inspect channels and
session state for details. Agents with no blocks keep their existing openings unchanged. This bound
also applies when a producer publishes between opening assembly and the round hook's snapshot,
before any request has carried that opening. Without oversized mandatory plan detail, the next round
can therefore recover even if many channels or a very long channel name made its announcement large.

A view reserves appended instances before admitting optional turns; carried instances count
against their turns. If a prompt plus instances fits no candidate, the round ends `NoRoom`:
its reason names each accepted key and estimate. Nothing trims or drops retained state to fit.
Without oversized mandatory plan detail, the next round leaves out the oversized results and
can carry the blocks beside its opening.

### Planner producer (#1110)

The first producer is the owning agent's active TODO lists under `planner/lists`. The session
accepts a validated candidate write and publishes its pure, deterministic projection while holding
the session tree lock, before emitting `plan.changed` or acknowledging the write. An owning-kernel
task may write while a root's constructor runs, before its history exists. The node stages the
latest rendered projection with the accepted record; history installation publishes it under the
same lock, before the first model call. No valid initialization write is refused merely because that
destination is not installed yet. No projection is rendered during call assembly. Children publish
only into their own histories. A writer with no active lists removes the key; a never-declaring
agent changes no request bytes.

The projection labels the agent's own record at its plan revision, not instructions; user and agent
instructions take precedence. List ids/titles and active/blocked item ids, text, reasons, and
expected outputs are mandatory. Completed/cancelled totals remain per list. Optional detail is
removed oldest-completed first, then oldest-cancelled, pending expected-output sets from the tail,
then pending items from the tail. Private agent-wide accepted-write order defines item recency
across lists; public item revisions remain list-local. List id and declared order break ties within
one write. Removed items and archived lists release their private ordering records. Omission counts
name `runtime.plans.view()` for full detail.

**Size decision:** the owner chose a **soft** 2 KiB projection target. Existing planner bounds
permit mandatory declarations far larger than 2 KiB, so a hard target, whole mandatory items,
and writes never refused for projection size cannot all hold. List headings and mandatory item
detail therefore remain whole above the target. The planner uses a reserved registry slot,
outside ordinary-producer count and token caps; ordinary producers keep their existing limits.
The planner's source remains bounded by eight active, 64 KiB serialized lists. Serialized labels
and escaping are counted normally in the history budget, and existing `NoRoom` diagnostics name
`planner/lists` if no candidate fits. Unlike ordinary retained state alone, a large mandatory
plan is not guaranteed to leave recovery room in the minimum supported context window. This
explicit tradeoff supersedes the issue's incompatible hard-cap acceptance criterion.

Each `model.call` manifest lists every carried instance, including superseded ones, with its
key, producer, revision, turn, message index, rendered text, estimate, and whether this assembly
appended it. Turn records keep their original messages; the manifest overlays the instances,
so the event log reconstructs even requests made before a turn gained a later instance. Exports
keep the same instances in each turn's `retained` metadata. Attachment renders them into ordinary
history, preserving their positions, and starts the registry empty: producers publish again.
The publication counter continues after imported revisions so a new publication cannot look
older than the attached state. Python's turn mirror keeps the original transcript; instances
are host-owned overlays, recorded in manifests and exported turn metadata.
Imported instances remain inert overlays beside the original messages, not text baked into the
base transcript. Later manifests name them when their turns are carried, and their estimates
are recomputed locally and counted once. This lets a re-export reconstruct both the original
calls and calls made after attachment without activating any imported producer.

A pending opening's instances survive candidates and resends of that call. If a failed or
dropped first request leaves the opening uncommitted, a replacement round retires those
instances before choosing its view; committed turns keep theirs. The abandoned call's manifest
still holds its own rendered opening, so its request remains reconstructible.

The registry is session-local and is not kept across sleep and resume.
