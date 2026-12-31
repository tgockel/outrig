# Event Log Reference

`outrig run-new` can record what its agent did: every model call and what it was sent, every piece
of Python the model submitted and how it ended, every message on the agent's channel, and what
OutRig did along the way. The record is one file, `<session_dir>/logs/events.jsonl`, one event per
line, in the order the events happened. It is written only when the config asks for it:

```toml
[events]
mode = "record"          # off (default) | record
```

See [Config](config.md#events) for where the key can live, and
[Sessions](../usage/sessions.md#the-event-log) for how the file fits beside the session's other
logs. `outrig run` reads the key and records nothing, and with `record` set it says so at
startup. To read a recording as a page rather than as JSON, see
[Reading it in a browser](../usage/sessions.md#reading-it-in-a-browser).

The file is one reader of the session's events. A program that runs a session itself, through the
`outrig` library's `harness` module, receives audience-projected events as values, in the same
order, through
subscriptions of its own, and a [host program](../usage/host-programs.md) reads them from
`session.events()`; the key decides only whether `outrig run-new` writes the file. Each event's
`data` below is the operator payload; an embedder receives the projection described below. A
subscription never slows
the session: one that falls behind loses the oldest events it holds, past 4,096 by default, and is
told how many -- a `Received::Missed(n)` in Rust, an `outrig.Missed` in a host program -- where
they would have come. A kind filter can also leave gaps in ids, but excluded kinds are not missed.

The events use `outrig run-new`'s words: a **round** is the agent's work on what was waiting when
it began, and a **turn** is one model call and the Python it submitted; see
[Vocabulary](../concepts/python-runtime.md#vocabulary).

The file is created readable and writable by its owner only (mode `0600`), and an empty file
already there is narrowed to that. It holds message bodies the model may never have printed, which
is a different sensitivity from a connection log.

A file that already holds a recording is refused, and left as it is: the session does not start. Its
events would share their `source` and `id`s with the new recording's, and a reader that takes those
as an event's identity, as CloudEvents says to, would drop one recording's as repeats of the
other's. Each recording gets a log of its own, so start a fresh session to record again.

## Versions and the producer record

CloudEvents' `specversion` versions the envelope, not OutRig's payloads. Every session opens
with `session.producer`: `name` is `"outrig"`, `version` is the publishing crate's version, and
`schema` is the payload schema version, currently **1** (`harness::event::SCHEMA`). Additive
changes -- a kind, a field, or a variant of an enum a field holds -- keep that number. Removing
or renaming a field, or changing its meaning, increments it.

A reader keeps every record, even one whose type it does not know. It shows the kind as recorded
and the `data` as data, bounded with the omitted size stated, and a notice that it does not
interpret that event type. A schema greater than the reader knows gets a notice too: even known
fields may have changed meaning. A file without a producer record is read with a note: older
OutRig versions wrote no producer record, so its producer and payload versions are unknown.
Missing evidence alone cannot establish whether an agent started.

The renderer shows the producer facts and its own supported schema version. It bounds unknown
`data` to 4 KiB of its JSON text in UTF-8, before HTML escaping, and says how many bytes were
omitted. Each timeline row names its contributing records' ids for lookup in
`events.jsonl`, including grouped output whose ids need not be consecutive.

An owner may set a durable task identity with `SessionBuilder::task(id)` or
`outrig.Session(task=...)`. `session.producer.task` is that opaque string, or `null` when none was
given. OutRig never parses or truncates it; `check` and `start` refuse more than 256 UTF-8 bytes.
A host program sends it in `session.start` beside `workspace` and `mounts`. Only the producer
record carries it: a resumed task has a new session `source`, and readers join sessions by `task`,
not by session-local agent or execution ids. The CLI supplies no task identity.

`Session::producer()` returns the same producer facts, including `task`, as a `harness::Producer`.
A host program reads them at entry as `session.producer`, a frozen `outrig.Producer` dataclass,
even if it never reads `events()` or its subscription loses the first event to lag.

## Audiences

Every payload field has a `harness::event::Classification` in the catalog, readable through
`Payload::classifications()`. An exhaustive match requires a decision when a field or kind is
added. The classes are:

- **Agent**: text the kernel may be told, including refusal reasons, exception type names and
  OutRig's diagnostics. This is a classification, not a subscription audience.
- **Embedder**: session data an owning program may receive: ids, outcomes, counts, model text and
  source, the bodies on channels it supplied, and previews of messages between agents.
- **Operator**: host-side evidence. This includes `hosted.received.arguments` and `keywords`,
  `hosted.ended.traceback`, `binding.refused.declared_in`, `application.provisioned.path`,
  `service.call.received.arguments`, `service.call.ended.body`, `skill.discovered.diagnostics`,
  `continuation.designated.paths`, `continuation.cut.staged.paths`, and
  `session.report.bindings.survivors`. The path lists include host paths; skill-source failures
  can include host-library diagnostics. Nested classifications refine their containing field.

A subscription declares `Audience::Embedder` or `Audience::Operator` before the session starts.
`SessionBuilder::subscribe()` and `subscribe_with_capacity(capacity)` take the embedder view.
`subscribe_as(audience)` chooses a view at the default capacity. `subscribe_with(options)` takes
`SubscriptionOptions`: `capacity`, `audience` and `kinds`. Start with
`SubscriptionOptions::default()`
and set the fields to change. `kinds: None` takes all kinds; `Some(vec!["exec.submitted".into()])`
takes only that kind, with no `org.outrig.` prefix. An empty list takes none, and unknown names
match nothing. Filtering happens before queueing: `Missed(n)` counts only requested kinds that
were dropped. The file continues to take every kind.

A host program chooses `outrig.Session(audience="embedder")` (the default) or
`audience="operator"`; its `Session.events()` yields that projection. The owner protocol carries
this choice in `session.start`. `outrig run-new` runs a trusted host program: the operator view is
its own to ask for. The CLI's terminal and `events.jsonl` always take the operator view.

Projection happens before delivery, under the stream's publication lock. Same-audience queues
share one `Arc<Event>`; different audiences receive distinct events with the same id, timestamp
and subject. In the embedder view, operator fields take their absent form (`None`, an empty list
or an empty map). `Event::redacted` names them, including when the original was already absent;
`bindings.survivors` uses a dotted name. Other fields and the payload's typed shape stay intact.
An operator event has an empty `redacted`. JSON records put nonempty `redacted` inside `data`,
never on the CloudEvents envelope, and omit it when empty. Projection reads only owned values;
it invokes no hosted object, `repr` or property. A shutdown report returned directly to the owner
is not an event subscription and is unchanged.

**The limit:** redaction is by field, never by content. A hosted library that echoes its environment
into an exception's arguments puts that text in operator fields, in the operator's file, and in
the one-line exception rendering the agent reads. An embedder never receives the withheld field,
but model text, execution output or channel bodies can repeat the same text. No view is promised
secret-free. MCP presenter events are Rust-built from fields OutRig knows: a secret OutRig injects
is never placed in one; content a server returns is not promised secret-free. Escaping is not
redaction, and selecting an audience is not isolation from trusted code on the host.

The renderer shows `redacted` on a record that carries it, including a file an embedder wrote.
Its facts identify embedder evidence from the first record with nonempty `redacted`. Without such
a record it says operator / unspecified: an operator file, an older file, and an embedder file
with no withheld fields cannot be distinguished by that absence alone.

## The envelope

Each line is a [CloudEvents](https://cloudevents.io/) 1.0 event in its JSON form. Wrapped here
for reading; in the file it is one line:

```json
{"specversion": "1.0",
 "id": "41",
 "source": "/outrig/session/20260921T103000-a1b2",
 "type": "org.outrig.exec.completed",
 "subject": "agent/primary",
 "time": "2026-09-21T10:30:07.412Z",
 "datacontenttype": "application/json",
 "data": {"execid": 7, "status": "error", "duration": 1.83, "output": "building...\n",
          "dropped": 0, "error": "Traceback (most recent call last):\n...", "background": []}}
```

The first record is `session.producer`, with id `"1"` and no subject.
The top level carries the standard context attributes and nothing else. CloudEvents attribute
names are lower-case letters and digits only, so everything OutRig-specific is inside `data`.

| Attribute         | Value                                                                 |
|-------------------|-----------------------------------------------------------------------|
| `specversion`     | `"1.0"`.                                                              |
| `id`              | A decimal string counting from `"1"`: its place in the session.       |
| `source`          | `/outrig/session/<id>`, the id `session.json` and `outrig ls` show.   |
| `type`            | `org.outrig.` and the event's name, as listed below.                  |
| `subject`         | The agent it concerns: `agent/primary`, or a child's; else absent.    |
| `time`            | When the session published it: RFC 3339, UTC, to the millisecond.     |
| `datacontenttype` | `"application/json"`.                                                 |
| `data`            | The event's fields, listed below.                                     |

`source` and `id` together are unique, as CloudEvents requires. Every event the session publishes
is numbered, so a jump in `id` is events the file did not get (see
[Durability and loss](#durability-and-loss)). The session id in `source` is the
session's own: the one `session.json` and `outrig ls` show, which its containers are named for and
`network.jsonl` records as `outrig.session_id`.

The interpreter belongs to the session rather than to one agent, so events about it --
`output.unattributed`, `interpreter.diagnostic`, and `interpreter.exited` -- carry no `subject`,
and neither do the session's own, `session.producer`, `session.state` and `session.report`,
those of its bindings,
`binding.refused`, `binding.injected` and `binding.exited`, those of its application code,
`application.provisioned` and `application.imported`, what its skill sources hold,
`skill.discovered`, its services, `service.bound` and `service.described`, or the placement of
its MCP services, `mcp.service.*`. A request to a binding is the agent's that made it, and so is
a call of a service's method and the import of a skill, which code outside every execution makes
for no agent.

A child agent, which an agent's code launches with `runtime.spawn`, is named `c1`, `c2`, and so on
in launch order, and its events carry its own subject, `agent/c1`: its `agent.started`,
`model.instructions`, rounds, executions, and model calls, as the main agent's carry
`agent/primary`. `agent.spawned` and each event about a request made of a child carry the child's
subject; `agent.released` carries the subject of the agent that released it. A program on the host
(`outrig run-new <script.py>`) launches children too, the instances of the agent classes it
constructs: their parent is the program, named by the subject `owner` beside the agents', and
`agent.released` for one it released carries `owner`.

The child's `name` -- the label its launch gave it, which repeats between children -- is in
`agent.spawned` alone, the first event under its subject, with its parent and kind. A tool that
labels a child by name joins that event to the rest by subject, and falls back to the bare id when
it was lost. The ids can skip: a launch refused after its id was taken, an unknown `model` say,
does not give the number back.

### Identity and provenance

Qualify every session-local id by envelope `source`, and agent-local round/turn ids by `subject`
too. The host mints envelope `id` in publication order, `source` once at session creation, and
agent `subject` in launch order. The owner supplies `task`; it is not a host-minted session id.
A provider's tool-call id is recorded by the host, not minted by OutRig. An interpreter-reported
id is diagnostic context, not proof of causality: agent code can change what its kernel reports.
The renderer labels such joins "as the agent's code reported". For older records or a null
execution `call`, its source-text fallback says "matched by source text, not by id".
Execution joins are scoped to one model response: a new `model.call` or a committed turn expires
unmatched candidates. Reused provider ids are not round-wide identities; ambiguous candidates or
an id whose source disagrees are left unlinked rather than guessed in an incomplete log.

| Identity                      | Authority / origin                                    |
|-------------------------------|-------------------------------------------------------|
| Envelope `id`, `source`       | Host, session-local.                                  |
| Envelope `subject`            | Host's agent registry.                                |
| `task`                        | Owner, opaque and durable across sessions.            |
| Execution and message ids     | Host interpreter controller's counter.                |
| Model `call_id`, `attempt_id` | Host ledger.                                          |
| Execution `call`              | Provider, observed by host in the tool-call hook.     |
| Hosted `request`              | Host relay.                                           |
| Service `call`                | Host service dispatcher.                              |
| Child `request`, `instance`   | Kernel/owner protocol, registered by host.            |
| `invocation`, wait ids        | Interpreter reports.                                  |
| `round`, `turn`               | Host history, local to each agent.                    |
| Received `execid` context     | Interpreter claim, not host-observed causality.       |

These rules apply to repeated fields in terminal events, aggregates, and `session.report`, not
just to a family's first event:

- **Execution and message identity.** `exec.*.execid`, `memory.exhausted.execid`,
  `inventory.observed.execid`, and `tool.result.truncated.execid` name executions allocated by
  the host's interpreter controller. `exec.refused.holder` is the host-known holder's execution
  id. `exec.submitted.call` and `exec.refused.call` are the provider's tool-call id as the host
  observed it, or `null` when none was given. `message.*.message` is allocated by that same host
  counter, also used for control requests; gaps mean nothing. `skill.directive.received.message`
  and `channel.consumed.delivery` repeat that host-known message id.
- **Interpreter context.** `message.received.execid` is the interpreter's claimed execution,
  or `null` outside every execution. `hosted.received.execid` and
  `service.call.received.execid` are interpreter claims. `hosted.received.invocation` and
  `service.call.received.invocation` are interpreter claims. `service.call.ended.execid` repeats
  the received claim. `exec.wait.*.execid` is reported by the interpreter, not independently
  observed by the host. `exec.wait.*.wait` is allocated by the interpreter and reported to the
  host. Each `on`/`done` entry's `id` and `child` are interpreter-reported context; its task
  `call` is descriptive text, not an id. `exec.completed.background[].id` is the interpreter's
  attribution of later output, not proof that execution wrote it.
- **Model and history.** `call_id` is minted by the host ledger for a logical model call.
  `attempt_id` is minted by that ledger for each provider request; neither is a tool-call id.
  `round` and `rounds` refer to the host history's round numbers. Model call `index` is the
  host's ordinal within the round, not a globally unique call id. `turn`, `turns` when listing
  ids, `promoted`, and the turn ids in model view manifests refer to the host history's turns;
  `context.promoted.turns` and `context.demoted.turns` are the ids agent code asked to change.
  `history.exported.sequence` is the host's event sequence. `history.imported.from.session`
  and `.agent` are provenance supplied by the imported conversation, not minted this session.
  A turn's tool-call `id` and tool-result `call` preserve provider ids when supplied; `issued`
  marks a rig-local id when no provider id exists. Execution `call` stays `null` in that case.
  Its `origin.call_id` and `origin.session` are host-recorded provenance of the originating
  call; `origin.response_id` is provider-supplied, not host-minted.
- **Children and skills.** `agent.request.*.request`, `agent.call.*.request`, and request ids
  in `round.started.requests`, `agent.released.requests`, `agent.instance.released.requests`,
  and `model.limit.reached.requests` are kernel-allocated (or owner-protocol-allocated) handles
  registered by the host. `agent.instance.*.instance` is likewise supplied by the interpreter
  or owner protocol, not minted by the host registry. `skill.invocation.*.invocation` is
  interpreter-allocated. `agent.call.*.invocation` is interpreter-claimed enclosing context.
  `skill.invocation.started.call` is the interpreter-reported parser request id.
  `skill.imported.agent` is an interpreter claim. Agent `parent`, `child`, `released`, `ended`,
  and report `agent` fields otherwise name host-registered agents; `owner` names the program.
  Child launch parentage is checked by the host, not inferred from text.
- **Hosted and service calls.** `hosted.*.request` is minted by the host relay.
  `hosted.received.parent` and `hosted.callback.parent` are callback parent ids reported by the
  host-side binding, not interpreter claims. `service.call.*.call` is minted by the host
  dispatcher. Their `agent` fields name host-registered kernels selected by interpreter-reported
  routing context; membership and connection tracking do not attest which kernel sent a line.
  Hosted argument previews' object reference numbers are assigned by the host-side binding,
  not supplied as proof of identity by the interpreter.
  Service `generation` and MCP `listing` are host-assigned description revisions; the caller
  reports which revision it used. `service`, `binding`, `channel`, and MCP service names are
  owner declarations, not generated causal ids.
- **External channels.** `channel.consumed.item` is the owner's item id. Outbound
  `channel.item.*.item` and `channel.request.sent.item` are host-allocated delivery ids.
  `channel.request.*.request` and `channel.item.resolved.request` are registered request-handle
  ids from the interpreter or owner protocol. `reference` is opaque backend-supplied durable
  context, never a replacement for the local item id. Message `sender` and inbound request
  `sender` are backend claims; `from` and `to` name the host-known channel ends.
- **Questions.** `question` and `hop` are assigned by the host question registry, using an
  optional caller name with collision suffixes. `request` and `hop_request` map to registered
  transport handles. `target`, `chain`, and answer `by` are routing/answer context reported
  through the question protocol, not fresh identities.
- **Plans and continuation.** `plan.changed.list_id` is registered by the host plan store,
  using the caller's name or a generated one. List item `id`, `revision`, and `plan_revision`
  are assigned by that store. `continuation.designated.revision` is
  the host selection revision; its `agent` fields record the designating kernel.
  `continuation.assessed.sequence` is the host event sequence at the read. Package `identity`
  and `checkpoint` carry the host's session and cut/event sequences, content digest, and parent
  checkpoint. A resumed checkpoint's identity comes from the owner-supplied package, not the
  new session. `continuation.disposition.id` is the host's string rendering of the identified
  resource, whose original authority is unchanged. Report ids repeat these same identities.

The stream is diagnostic, not the control plane. Read request handles, the owner's stop and
roster snapshots, storage acknowledgements and the direct shutdown report for decisions; see
[Embedding OutRig](../usage/embedding.md#what-the-event-stream-cannot-establish). In particular,
a filtered, redacted or lost event is not evidence that an effect never happened.

## What every event carries

Every new event family follows this rule, rather than inventing a parallel diagnostic stream:

- A subject naming the agent concerned, or no subject for the session or a shared process.
- One id of its own, minted on the host, carried on every event of the family for exact joins.
- The session-local ids of what caused it that the host holds. Each field's reference says
  whether it is host-known or an interpreter claim; missing evidence is not guessed causality.
- A durable reference, when needed, as an opaque string beside a session-local id, never in
  its place. The owner's task identity remains on `session.producer` alone.
- Bounded previews built from by-value data, never by running agent or host object code.
- One stated meaning of "attempt", not a provider attempt mixed with an answer attempt or a
  retry ordinal.
- Each field's audience classification in the catalog and its [projection](#audiences) before
  delivery; HTML escaping is not redaction.
- Its rows in this reference, and in the lifecycle close table when the resource can still be
  running at close. Adding correlation fields alone adds no close-time resource.

## Three categories

Recording is a decision with consequences: even text the model saw has a different audience and
a longer life once it is in a file. So each event belongs to one of three categories, and each
category says what it may hold.

- **Model view** -- what a model call was presented, or what a model produced, exactly as the
  model saw it. A tool result is recorded as cut to `tool-result-max`, with the same marker. This
  is the category that reconstructs a call.
- **Execution diagnostics** -- the runtime's own state, kept for debugging and never shown to the
  model: outcomes, timings, what the host did to an execution. Held to the interpreter's bounds:
  16 KiB of output and of traceback per execution, 4 KiB per line of stderr, 200 names in an
  inventory, and names and types only, never values. An execution's full output is never
  recorded.
- **Integration audit** -- what crossed to a provider, across a channel, between agents, or to a
  binding. Provider calls are recorded as their token counts, never their bodies, which are model
  view. Channel messages are recorded with their bodies, at most 1 MiB each as a channel carries
  them. What one agent gave another -- a child's inputs, a request, an answer -- is recorded as a
  preview of its JSON form, cut to 1,024 characters; a child's progress, and the message it fails
  a request with, are cut the same.
  A message the user types can hold a secret; this category is why the file is its owner's alone.
  A request to a binding is recorded with a preview of each argument, built from what crossed by
  value and cut to 200 characters, 16 items of a container, and 3 levels deep; an object of the
  host's is named by its type and a reference number, never by its `repr`, which would run its
  code. A call of a service is recorded by what the host holds of it -- names, ids, outcome,
  category, sizes, durations -- and never from the service's own state; its arguments and its
  result are previewed only when the session's service policy records bodies, which it does not
  by default, as their JSON cut to 1,024 characters.

## Model view

- `model.instructions` -- once, as an agent starts: what every call is sent besides the
  conversation.
  - `model`: the `[models.<name>]` row every call is tried against first. For an alias, that is
    the first of its models this build can reach.
  - `preamble`: the system prompt: OutRig's orientation, the agent's configured preamble, then
    the repository's instructions for agents when the agent loaded any. For a child, the prompt
    its parent wrote, or the docstring of its class for an agent class's instance, then the
    sections that class contributed, each under its title, the inputs and facilities it was
    given, and its channels, with what every agent is told last; composed once, as it started.
  - `tools`: each tool's `name`, `description`, and `parameters` schema.
  - `max_tokens`: that model's reply ceiling, after its published ceiling filled it in or
    lowered it; `null` when none is sent. A call that moves to another of an alias's models
    carries that model's ceiling instead, which its `model.call` records.
- `turn.committed` -- a turn, as it joins the conversation. A turn is one model call and the tool
  results it asked for, so it joins once those results are in: after the executions it ran, and
  before the next call.
  - `turn`: its id, from 0, in commit order.
  - `round`: its round.
  - `incomplete`: `true` for a turn the round ended while its calls ran, whose missing results
    are OutRig's note saying so.
  - `messages`: the turn's messages, in OutRig's own form, the one an exported conversation holds
    (see [Conversations](#conversations)): each a `role` -- `user`, `assistant` or `system` --
    and its `parts`, each tagged by `type`. The first turn of a round begins with the round's
    opening. A log written before OutRig 0.3 holds rig's own JSON here instead, each message's
    items in `content`.
- `model.text` -- what a model said in a reply, as the call returns: its text parts joined. A reply
  with no text, only tool calls or reasoning, records none.
  - `text`: the text.
- `model.call` -- a model call, as it is made: its manifest.
  - `call`: the agent's manifests counted from 0, those of a conversation attached to it
    included, so an agent whose conversation was attached goes on from its count.
  - `call_id`: the model call it was assembled for, from 1, which names the call in every model
    event: a call that goes to more than one model is assembled for each under the same `call_id`.
  - `round`: its round.
  - `budget`: what it was held to: `model`; in tokens, `window`, `reserve`, `overhead`, and
    `max_tokens`, the reply ceiling the call carried, or `null`; `window_source`, where `window`
    came from: `configured`, the model row's `context-window`; `provider`, what the model's
    provider reported when the session asked; `assumed`, 128,000 tokens, which neither said; or
    `rejected`, a window lowered below a request the model's provider rejected as over its input
    limit, which every later call to that model is held to; `estimate_scale`, what `estimate`
    was multiplied by to be held to the window; and `role_alternation`, `relaxed` or `strict`,
    as the model's provider row says.
  - `estimate`: the whole request's estimated tokens, before `estimate_scale`. The scale is `1.0`
    until the model's provider has reported what a request cost. From then on it is the ratio of
    the input tokens that model's latest answered call reported -- `usage.input_tokens` on its
    `model.attempt`, which counts the cache's -- to that call's `estimate`,
    and never less than `1.0` or more than `3.0`. Each model of an alias has its own. A call
    whose prompt the scale would refuse, though the estimate alone admits it, is held to a lower
    `reserve` -- and `max_tokens` with it, never below 1,024 -- and, if that is not enough, to a
    smaller `estimate_scale`, so the call is made and its answer corrects the scale.
  - `carried`: the turns it sent, oldest first, each as `{turn, why}`; `why` is `latest`,
    `round`, `promoted`, `first`, or `recent`.
  - `evicted`: the turns chosen but left out for size, the same way.
  - `withheld`: the turns chosen, and fitting, but left out so that the user's and the model's
    turns alternate, the same way. Empty unless `role_alternation` is `strict`.
  - `opening`: the round's opening message, in the form `turn.committed`'s `messages` are, on a
    round's first call, before any turn holds it; otherwise `null`.
  - `adjacent`: where one role follows itself in what was sent, each as `{turn, role}`; `turn` is
    `null` where the repeat is the round's opening. For a `"strict"` provider, only where the
    turn the call answers opens on the model's reply and nothing before it ends on the user's
    side, which no withholding could clear.
  - `left_out`: the parts of carried turns the call's model cannot take, which it was not sent,
    each as `{turn, message, part, reason}`, counted from 0 within the turn's `messages` and the
    message's `parts`. A model is sent the reasoning, and a provider's own items, of the model
    that wrote them alone -- to any other, its provider library would send reasoning as the
    model's own words -- and then only in the form its wire reads. `reason` is one of:
    - `other-provider`, written by a model called in another provider style;
    - `other-model`, written by another model of the same style;
    - `other-vendor`, written by the same model through another provider, as the provider
      library names it: Anthropic's API asked to drop stale thinking, and the same API called
      without asking once an endpoint refused that, are two;
    - `unsigned`, reasoning no signature, or ciphertext, of the model's provider vouches for;
    - `stale`, Anthropic thinking a change to what came before it made stale, which its API
      refuses;
    - `other-row`, Responses reasoning another `[models.<name>]` row wrote, whose ciphertext is
      bound to that row's account;
    - `other-session`, Responses reasoning an attached conversation brought from an earlier
      session, whose account this one cannot verify;
    - `not-replayed`, a provider's item it does not take back;
    - `unknown-kind`, a part of an attached conversation this OutRig does not know, or content
      it does not send;
    - `unknown-origin`, reasoning whose writer is not known.
  - `refused`: the carried turns whose results a provider refused a call for, each as `{turn,
    notice}`: every tool result of the turn was sent as `notice`, which says why and where the
    results are, in place of what it holds. See `model.withheld`.
  - `cut`: on the call that cut the view, the room it was cut down to, in estimated tokens: the
    turn the call answers and half the call's room besides, or the whole room when that is less.
    What was chosen did not fit, so it was chosen again in that, and each later call of the round
    is sent what it kept and every turn committed since, until that does not fit either. `null`
    on any other call.
- `exec.submitted` -- Python the model submitted, as it goes to run: `execid`, minted by the
  host; `source`; and `call`, the provider's tool-call id observed by the host, or `null` when
  the provider gave none. It joins to the tool-call `id` in `turn.committed`.

What a call sent rebuilds from the file alone: the `messages` of each turn in its `carried`, in
order, less each part its `left_out` names and any message all of whose parts it names, with each
tool result of a turn its `refused` names holding that entry's `notice`, then its `opening`, with
`model.instructions` for the system prompt and the tool. A promotion is a request rather than
proof of what was sent; the call's `carried` is the answer. The turns themselves keep everything
each model wrote, and every result.

A call is assembled for the window of each of an alias's models it goes to, the first one's
included, and recorded as a `model.call` of its own, whose `budget` names that model. One that
moves is recorded again right after the `model.failover` that moved it. A model whose window
cannot hold the call's latest turn is passed over, with the reason in the `model.failover` that
moves the call on, and no `model.call` is recorded for it, since nothing was sent. A retry resends
the same call, and records no new `model.call`. A call sent again to the same model without the
results it was refused for is assembled again, and recorded right after its `model.withheld`. A
call a model rejected as over its provider's input limit -- a `400` or `413` whose body says so,
recorded as the failed `model.attempt` -- is sent again to it, held to a window below the request
rejected: the limit the body names when it does, otherwise a quarter below the request. The reserve
is at most a quarter of that window and `max_tokens` comes down to the reserve, since a provider
may count the reply's ceiling against its limit. The call is assembled again for that window, cut
where it has to be, and recorded as a `model.call` whose `window_source` is `rejected`, at most
three times for one call before the rejection ends it.

## Execution diagnostics

- `session.producer` -- the first event, with no subject: `name`, `version`, `schema`, and the
  owner-supplied opaque `task` (or `null`), as
  [Versions and the producer record](#versions-and-the-producer-record) defines them. It precedes
  `session.state` of `starting`, including in sessions with no primary agent.
- `session.state` -- what the session is doing, as it changes: `state`, which is `starting` while
  the container and the interpreter come up, `idle` between rounds, `round_running` while a round
  calls its model, `executing` while a submission it made runs, `pausing` while a reversible cut
  drains rounds and operations, `paused` while the cut is held, and `closing` from when the session
  is closed to new work until its shutdown report exists, and `reported` once it does. The first
  state is `starting`, after the producer record, and the last event is `reported`. Once `closing`,
  no state follows
  but `reported`, even while a round that was running at the close runs on. The interpreter
  exiting is `interpreter.exited` rather than a state; the session is then `closing`. A session
  with no primary agent runs no round; outside a save it is `idle` until `closing`, and never
  `round_running` or `executing`.
- `session.report` -- what the session's shutdown found, just before `reported`:
  - `closed_by`: what closed the session to new work: `{"by": "owner"}`, or
    `{"by": "interpreter_exited", "cause": ...}`.
  - `publications`: adapter outcomes for saves still publishing when admission closed. The drain
    deadline bounds each; a missing answer is `uncertain` with the checkpoint identity to query,
    not a failed save, and its immutable staged package is retained. An `uncertain` publication
    makes the report's verdict `stopped_with_unknown` when stopping itself was proven.
  - `continuation`: `null` without a committed save; otherwise the last acknowledged `checkpoint`,
    `turns_since`, `turns_unknown`, `changed_paths`, `unverified_paths` (including paths beyond
    the stop's verification budget), and `open_work` at close. A forced stop can discard those
    changes when resuming from the checkpoint.
  - `plans`: each agent with lists, released agents included, as `{agent, lists}`; each list
    has `id`, its last `revision`, and `counts` for all five declared item statuses.
  - `stopped`: `{"state": "proven"}` once the container is stopped, or
    `{"state": "not_proven", "reason": ...}` when something could not be confirmed stopped.
  - `executions`: each execution running at the close, as `{execid, status}`; `status` is `ok`
    or `error` if its result arrived, and `unknown` if it was cut off.
  - `hosted`: each request to a binding that ended after the close, in the order they ended --
    those of a host program's live objects after the bindings process's -- as `{request, agent,
    binding, outcome, reason}`, from its `hosted.ended`. One `unknown` makes the verdict
    `stopped_with_unknown`, as an execution's does; one `still_running` makes `stopped`
    `not_proven`, its reason naming the call.
  - `services`: each call of a service's method that ended after the close, in the order they
    ended, as `{call, service, method, agent, outcome, category, reason}`, from its
    `service.call.ended`. One `unknown` makes the verdict `stopped_with_unknown`.
  - `bindings`: how the process holding the session's bindings stopped, as `{names,
    group_empty, killed, survivors, exited}`, or `null` when the session had none: the bindings
    it held, whether no process is left in its process group, whether `SIGKILL` was needed after
    the grace, what was still in the group when it could not be proven empty, each as
    `<pid> <command> <state>`, and how the process ended when it ended before the stop, as its
    `binding.exited` says, or `null`. A group not proven empty makes `stopped` `not_proven`. A
    host program's live objects are served by the program, not this process, and are not in it.
  - `requests`: each request open at close or ended at a sleep cut, as `{request, child, channel,
    outcome}`: `channel` is `null` for a submission, and `outcome` is how it ended -- `suspended`
    at the cut, `closed` by the close, whatever ended it first, or `terminated` when the interpreter
    died first.
  - `channels`: each external channel the session declared, as `{channel, holder, unread, sends,
    unacknowledged, requests, uncertain}`: the agent holding it at the close, or `null`; the items
    left unread in its window, by the owner's item id, none of them consumed by the close; each send
    whose outcome came after the close, as `{item, agent, outcome, reason}`, from its
    `channel.item.outcome` or `uncertain` when the drain ended first; each item received whose
    consumed notice the backend had not acknowledged; each request on it that ended after
    the close, or that nothing ended, as `{request, direction, item, end, acknowledged}`:
    `direction`, `inbound` or `outbound`; `item`, the owner's id for an inbound one, else
    `null`; `end`, how it ended -- `closed` by the close, or `terminated` when the interpreter
    died first; and `acknowledged`, whether its backend answered what it was told of the end --
    an inbound request's settlement notice, an outbound one's withdrawal; and each message whose
    send was uncertain at the close, as `{item, agent, outcome, reason, reference}`, in the order
    sent: `outcome` is the first answer since the close that says whether its backend took it --
    to the agent's own question still running, or to the one the drain asks of each item no
    answer has settled, `channel.item.resolved` -- `accepted`, with its `reference`,
    `not_accepted`, or still `uncertain`. One send in `sends` ended `uncertain` makes the verdict
    `stopped_with_unknown`; one in `uncertain` does not, its sender having been told.
  - `mcp_services`: each MCP service the session declared, in the order declared, as `{service,
    placement, outcome, how, proven}`: `placement` and `outcome` as its `mcp.service.started` or
    `mcp.service.failed` say; `how`, `stopped` -- its transport closed and its container stopped
    -- `with_primary`, its transport closed, its server ending with the session's container,
    `disconnected`, a URL server's HTTP session ended, the server not the session's to stop, or
    `not_started`; and `proven`, whether that stop is. One not proven makes `stopped`
    `not_proven`.
  - `mcp_uncertain`: each call of an MCP service's tool that ended `may_have_dispatched` at any
    point in the session -- its request handed to the server and no answer read -- in the order
    they ended, as `{call, service, tool, agent, failure, reason}`: `failure` as its
    `service.call.ended` says, and `reason`, why it was told to stop, or `null`. One makes the
    verdict `stopped_with_unknown`, whether or not its agent was told: its server may have done
    what it asked.
  - `verdict`: `clean`, `stopped_with_unknown`, or `not_proven_stopped`.
- `channel.attached` -- an external channel the session's owner declared was attached to the
  subject's kernel, which holds it from then on as `runtime.channels[channel]`: `channel`;
  `kind`, `plain` or `request`; `direction`, a request channel's -- `inbound`, the backend
  requests and the subject replies, or `outbound`, the subject requests -- else `null`;
  `receives` and `sends`, what crosses it each way as the subject sees it -- `str`, `JSON`, a
  type's `module:Name`, or `nothing`; `bound`, how many items its window holds unread, or for a
  request channel how many requests may be open on it; and `wake`, what an arrival does --
  `wake`, `announce` or `silent`. The primary takes every channel no dict names as its kernel is
  built; any other agent those its facility dict names.
- `binding.refused` -- a binding a repository's config declared did not start, and the session
  runs without it: `binding`, its name; `declared_in`, the config file, or `null`; and
  `reason`, which says whether the operator did not approve the declaration, nobody could be
  asked, or the session had no approver, and how to approve it.
- `binding.injected` -- a host program served a live object to the session's agents
  (`session.inject`): `binding`, its name, and `type`, the qualified name of the object's type. It
  is published as the engine takes the object, before any agent can reach it; the object stays in
  the program, which serves each request made of it.
- `binding.exited` -- the process holding the session's bindings ended while the session ran:
  `bindings`, the names it held, and `cause`, such as `it was killed by SIGKILL`. The session goes
  on without them: each request the process was running ends `unknown`, and a later one raises an
  error saying how the process ended.
- `application.provisioned` -- the session's application code was copied to its snapshot and
  mounted, before any kernel opened:
  - `path`: the directory or the wheel file its owner gave, as given, or `null` for bytes.
  - `digest`: the first 16 hex digits of a BLAKE3 digest of its files' paths and contents, the
    same for a directory and for an archive holding the same files. A wheel's covers its
    `.dist-info` too.
  - `label`: what its owner calls it, which nothing compares, or `null`.
  - `mount`: where the interpreter imports it from, `/outrig/app/<digest>` in a container.
  - `requires`: the requirement set its owner declared, sorted.
  - `packages`: where the interpreter imports that set from, or `null` when it is empty.
  - `imports`: the modules imported next, in order, each answered by an `application.imported`.
- `application.imported` -- a module of the application's was imported as the session started:
  `module`; and `code` and `reason`, both `null` when it imported. Otherwise the session does not
  start: `code` is `import-failed` for a module that raised, `module-missing` for one that is
  nowhere to import from, and `native-extension-unavailable` for one whose import reached
  compiled code, and `reason` is what was raised followed by the last 16 KiB of its traceback.
  A module whose import did not end within 30 seconds has no event; the start's error names it.
- `agent.construct.failed` -- a root the session's owner asked for was not constructed in its
  kernel, which was ended: no child started and no model was called. `class`, as the owner named
  it, and its `module` and `qualname`; `code`, which is `module-missing`, `import-failed` or
  `native-extension-unavailable` for a module that did not import, `class-missing` for a name
  the module lacks, `not-an-agent-class`, `invalid-argument` for an argument that could not be
  made -- a facility the session does not give, data its class refuses, an alias naming no
  argument -- `raised` for a constructor, `__outrig_attach__` or `__outrig_instructions__` that
  raised or that returned what is not sections or a section past its bound, or `closing` when the
  session closed first; and `reason`, what was wrong followed by the last 16 KiB of its
  traceback when there is one.
- `skill.discovered` -- what the session's skill sources hold, published once as it starts when it
  was given any source, read from each skill's metadata with no Python run:
  - `skills`: each skill served, as `{name, source, description, digest, executable}`; `digest`
    is of its files then, and `executable` says it has a `skill.py`.
  - `diagnostics`: each as `{skill, source, code, message}`, `skill` `null` for a source that
    could not be listed. `code` is `shadowed` for a copy an earlier source's serves in its place,
    `unknown-key` for a warning about one still served, and otherwise why the skill was left
    out: `metadata-invalid`, `duplicate-metadata-block`, or `source-error`. `message` escapes
    each control character but a line break or a tab, as `\u{1b}`.
- `skill.imported` -- a skill's package was imported in the interpreter: `skill`, `source`,
  `agent`, whose code imported it, or `null` outside every execution; `digest`, of its files then,
  or `null` when the host gave none; `reload`, true when `outrig.skills.reload` imported it again;
  and `code` and `reason`, `null` unless the import failed, such as `unsatisfied-dependency` with
  each requirement it lacks. `reason` escapes control characters as a diagnostic's `message` does.
- `skill.directive.received` -- a `/name` the user typed reached the subject on its user channel,
  or an item naming a skill was pushed on an external channel it holds: `skill`, the skill it
  names; `source`, the source serving it; `message`, the id its `message.sent` gives the message
  that carried it; and `channel`, the channel it arrived on. Nothing of the skill has run: the
  agent's code invokes it, or does not.
- `skill.invocation.started` -- the subject's code called a skill's entry through
  `outrig.skills.invoke`.
  - `invocation`: its id, which the calls made inside it carry: `agent.call.started`,
    `agent.call.ended`, and `hosted.received`.
  - `skill`, `source`, and `digest`, of the skill's files when its package was imported.
  - `params`: the parameters the entry is called with, as the JSON of its `<Skill>Params`, cut to
    1,024 characters; `null` when the session's events are not observed.
  - `by`: `parser` when a child read them from what the user typed, in the typed call `call`, or
    `caller` when the code that invoked the skill gave them, `call` then `null`.
  - `bindings`: the bindings the entry's parameters were filled from.

  A parse that gives no parameters -- its answers refused, or a question for the user instead --
  starts no invocation. Its typed call's `agent.call.ended` carries the invocation's id, with
  the outcome `rejected`, or `accepted` and the question as its `value`.
- `skill.invocation.finished` -- the entry ended: `invocation`; `outcome`, `returned`, `raised`, or
  `cancelled`; `duration`, seconds from the call; `result`, the qualified name of the type of what
  it returned, and `exception`, of what it raised, each `null` otherwise; and `usage`, what the
  attempts sent in the invocation's context used -- its parser, submissions to fresh or resident
  children, and descendants launched under those submissions -- or `null` when none reported any.
  A nested invocation's attempts count toward both it and its enclosing invocations, once each.
  An attempt already in flight when the entry ends delays this event until its usage settles;
  attempts sent after the entry ended are not added retroactively to this report.
- `agent.started` -- `model`, `python` (the interpreter's version), `container`, `tool_call_max`,
  and `tool_result_max`. A child's is recorded as it is launched.
- `agent.stopped` -- no fields. The agent stopped: recorded as its session's shutdown stops the
  container, before `session.report`, or for a child as its kernel ends after its release. A
  session with no primary agent records neither this nor `agent.started` for one.
- `agent.released` -- an agent's code released children: `released`, the ids it named; `ended`,
  those and every child below them, each ended or found wedged; and `requests`, the requests that
  ended `released` with them.
- `agent.wedged` -- no fields. The subject, a released child, did not stop within two seconds:
  its code holds its thread and never yields, so the thread runs until the session ends, and the
  child counts against `children-max` until then.
- `model.limit.warned` -- the subject's model is warned that its model-request limit
  approaches: `threshold`, the lowest of its warning thresholds the count remaining fell to;
  `remaining`; `spent`, its count of model requests; and `limit`. The warning is in the next tool
  result its model reads, after any delivery announcement, or in its next round's opening.
- `model.limit.reached` -- the subject reached its model-request limit, so no model
  request is made until its count is reset or its limit raised: `spent`, `limit`, `round`, the
  latest round it opened or `null`, and `requests`, the requests it held, each ended `limit`,
  empty for the main agent. Once per arrival at the limit; a request sent while it stays there
  ends `limit` too, recorded only by its `agent.request.ended`.
- `model.limit.reset` -- the session's owner reset the subject's count, or raised its limit:
  `spent_before`, `limit_before`, `spent_after`, `limit_after`, a limit `null` for none. Its
  model is told once, as a warning is. Only the owner can: no agent's code lifts a limit.
- `continuation.designated` -- preparation ended, or the owner explicitly reused the standing
  selection. `revision` identifies the selected entries/data snapshot; capture must still match it
  against the current standing version. `operation` is `save` or `sleep`; `paths` lists each
  container `path`, `host_path` and latest designator `agent`. `data` lists each datum's `name`,
  `type` and `agent`, not its value. `at` is the latest selection/review time in Unix seconds, or
  null if none has been made. `reviewed_at` is the eligible completed-review time, or null before
  review or after the selection changes or a refreshed review fails or ends without covering
  concurrent changes. `refusals` lists up to 64 retained `agent`/`reason` details from calls refused
  while preparation was queued or running, with each reason bounded to 1 KiB of UTF-8 text.
  `refusals_omitted` counts additional refusals whose details did not fit. Their sum is the total
  refused-call count; overflow is never reported as zero refusals. Empty `paths` and `data`
  explicitly report an empty selection. `refreshed` distinguishes model preparation from explicit
  save reuse. This is not proof of capture. The preparation rounds have their normal round/turn
  events; a round that outlives the owner's wait still records this result when it ends.
- `continuation.disposition` -- one item at the cut: `kind`, the kind of work or state; `id`, its
  logical identity as a string; and `disposition`, what was preserved, ended, or recorded uncertain.
  It carries no request body or result value. A sleep records these dispositions and terminal
  `suspended` request ends before `session.state` becomes `closing`. This diagnostic is not proof
  of staging or publication: suspension and child release are irreversible even if either fails.
- `continuation.cut.staged` -- an immutable package was staged: `identity`, designated `paths`,
  copied datum identities in `data`, and the unproven `writers` explicitly accepted by the owner.
  This is not publication or an acknowledgement of durable storage. Execution diagnostic.
- `continuation.cut.refused` -- no cut staging was confirmed: `blockers` names running rounds,
  executions, calls, open work, uncontrolled writers, cancellation, close, or storage failure.
  Completed preparation, suspension, and child-release effects are not rolled back. This is not
  emitted after confirmed
  staging: a later release failure keeps the staged identity and `staged: true` in the returned
  failed/cancelled outcome. Execution diagnostic.
- `continuation.cut.degraded` -- the owner explicitly accepted unproven `writers` in a staged
  package. Absence of byte changes is not proof of writer quiescence. Execution diagnostic.
- `continuation.assessed` -- the owner read an advisory assessment. `sequence` is the latest
  published event at the read, before this diagnostic; `consulted` says whether an agent was
  selected for a model consultation, and `hook` whether any hook was confirmed to have run. A
  timed-out hook may have run, and its `application` fact reports the uncertainty. No save or
  preparation follows from
  this event.
- `history.exported` -- the session's owner exported the subject's conversation
  ([Conversations](#conversations)): `turns`, how many it holds; and `sequence`, the id of the
  latest event published before it, which the conversation names as where it was taken.
- `history.imported` -- a conversation the owner attached to the subject seeded its store,
  before its first round: `version`, the conversation's format version; `from`, the `session`
  and the `agent` it was exported from, as it says, each `null` when it does not; `turns`, how
  many it holds; `promoted`, the ids of those it holds promoted; and `omitted`, its parts the
  subject's first model cannot be sent, counted by reason as `{reason, count}`, the reasons
  `model.call`'s `left_out` gives. Its turns are not recorded again as `turn.committed`, since
  this session did not commit them, and no source of them runs.
- `round.started` -- `round`, assigned by the host history; and `requests`, the host's
  registered request ids the round opened on: a request child's unread and taken ids, or a work
  child's one submission. An orienting round has `[]`; the primary has `null`, since its
  announcer counts messages rather than naming them. A round is numbered as its first turn
  commits, so a round that fails or is interrupted before committing one leaves its number to the
  next. Each agent counts its own.
- `agent.round.retry` -- a child's round failed and its runner is waiting before deciding
  again: `round`, the failed round; `delay`, seconds to wait; `error`, the last model
  request's failure without the provider's response body; `attempt_id`, that request or
  `null` when none was recorded; and `after_work`, whether the round ran code. Published
  on the child before the wait, after `model.round.failed`. With `after_work: false` the
  runner reopens with the same opening. Its number stays the same only if no turn committed:
  an invalid tool call can commit a turn without running code, advancing the next round's
  number and remaining in its history. With `true` its work stands and the runner decides
  from what the child holds after the wait, which may open no round. This is not
  `model.retry`, which retries a request within a model call. No retry event is emitted
  for a terminal failure, a content-policy refusal, or the last of the repeated failures
  that exhaust the runner's retries. Closing or releasing the child may prevent another round.
- `exec.completed` -- how an execution ended, when its result arrived.
  - `execid`, and `status`: `ok`, `error`, `lost` when the interpreter exited first, or
    `refused` when the interpreter refused it.
  - `duration`: seconds from submission.
  - `output` and `dropped`: what it printed, bounded, and the bytes past the bound.
  - `error`: the traceback, or `null`.
  - `background`: output earlier executions wrote since, each as `{id, output, dropped}`; `id`
    is `null` for what a root's construction wrote, which ran in its kernel and is no execution.
- `exec.refused` -- a submission not run: host-minted `execid`, host-known `holder`, `reason`,
  `source`, and `call`, the provider's tool-call id observed by the host, or `null`. With `reason`
  `held`, the execution `holder` held the interpreter; with `closed`, the session had been closed
  to new work, and `holder` is `null`. It has no `exec.submitted` and no `exec.completed`; its
  source is recorded here even if the turn never commits.
- `memory.exhausted` -- an execution raised `MemoryError`, beside its `exec.completed`: `execid`.
  The traceback is that event's `error`.
- `exec.cancel.sent` -- `execid`. A cancel sent, which Ctrl-C does: the first on code a call waits
  on, and one at the prompt on code left holding the interpreter.
- `exec.interrupt.sent` -- `execid` and `runaway`. An interrupt sent: by a Ctrl-C on code blocked
  in a call, or at the prompt on code left holding the interpreter, or on code keeping a CPU busy,
  which OutRig found on its own or a Ctrl-C's check found. `runaway` is true for the last, whose
  interrupt reaches whatever agent code holds the event loop.
- `exec.probe.failed` -- a liveness check the event loop did not answer: `execid`, and `verdict`,
  which is `blocked`, `spinning`, or `starved`.
- `exec.abandoned` -- OutRig stopped waiting for an execution, which keeps the interpreter until
  it ends: `execid`, and `why`, which is `user` or `runaway`.
- `inventory.observed` -- what the agent's namespace held when a liveness check was answered: the
  check OutRig makes of an execution each 30 seconds it runs, or the one a first Ctrl-C makes of
  it. `execid`; `names`, each `{name, type}`; `total`; and `more`, those past the 200 listed.
- `exec.wait.started` -- a `runtime.wait` the agent's code has been suspended in for a second,
  which a shorter wait never records. Described from types and fields alone: none of the agent's
  code runs for it.
  - `execid`, and `wait`, the interpreter's id for the wait, which its end carries too.
  - `on`: what it waits on, at most 50 entries, and `more`, those past them. Each entry is one of
    `{kind: "task", name, code, call}`, a task by its name and its coroutine's qualified name
    (`code`, or `null` when it has none); `{kind: "submission", id, child, name}` or
    `{kind: "request", id, channel, child, name}`, a handle's submission to, or request on a
    channel of, the child `child`, whose spawn name is `name`, both `null` until the child
    exists; `{kind: "call", id, function, child, name}`, a typed call of the `@outrig.agent`
    function `function`, by its qualified name, with its child once it exists;
    `{kind: "skill", id, skill}`, a skill's invocation; or `{kind: "future", type}`, any other
    future, by its type's qualified name. A task nobody named, still called `Task-7`, whose only
    work is `asyncio.ensure_future` of a handle or a skill's invocation is listed as that handle
    or invocation, as it is when the code gives `runtime.wait` the handle itself; a task with a
    name of its own, given before or while the wait runs, is listed by it.
  - A task's `call` is the call an `asyncio.to_thread` task runs, such as `time.sleep(3)`,
    read before the wait while its coroutine still has a frame and kept for its end too. It is
    at most 200 characters, with builtin values rendered without calling agent code; other
    objects read as their type in angle brackets. It is `null` for other tasks or when the call
    cannot be read, and absent in older logs. The terminal and session page name an unnamed
    task by its call (at most 40 characters), then its code; a named task keeps its name. The
    session page's detail includes the whole call even for a named task.
  - `return_when`: asyncio's `FIRST_COMPLETED`, `FIRST_EXCEPTION`, or `ALL_COMPLETED`.
  - `timeout`: seconds, or `null`; and `elapsed`, how many seconds the wait had lasted when it
    was recorded, from which the timeout counts.
- `exec.wait.ended` -- that wait ended.
  - `execid` and `wait`.
  - `how`: `returned` once its futures satisfied `return_when`; `timeout` once its timeout
    passed; `message` once one arrived and `MessageAvailable` was raised; or `raised` when
    another exception ended it, a cancel or an interrupt.
  - `done`: what was done by then, as `on` lists them; `channels`, those a message waited on;
    and `error`, the exception's name for `raised`, else `null`.
  - `duration`: seconds since the wait began.
- `tool.result.truncated` -- a result cut to `tool-result-max`: `execid`; `size`, the bytes
  before the cut; `max`; and `kept`.
- `context.promoted`, `context.demoted` -- `turns`, the ids the agent's code named.
- `output.unattributed` -- `text`: a line no execution can be billed for, such as
  `os.write(1, ...)` or a child process started outside one.
- `interpreter.diagnostic` -- `text`: a line the interpreter wrote about itself.
- `interpreter.exited` -- `cause`: why the interpreter's output closed, and `expected`: `true`
  when the session's shutdown stopped it, recorded after `closing` and before the report. When
  `false`, the interpreter died, which ends the session: unless it was closing already, `closing`
  follows, and the report's `closed_by` names the exit -- however soon its owner closed after the
  output ended.

## Integration audit

"Attempt" has three distinct meanings here. A **provider attempt** is one request sent to a
model provider, named by the host ledger's `attempt_id`. An **answer attempt** is one answer to
a child's request: `agent.request.replied.attempt` and `.invalid.attempt` count it;
`agent.request.ended.attempts` totals them, and `.sent.attempts_max` bounds invalid answers.
A **retry ordinal**, `model.retry.attempt`, counts the failed try from 1 within that call's
retry sequence, not a provider-attempt id or an answer attempt. MCP startup retry ordinals are
likewise local to that server's startup, not ledger attempts.

- `continuation.storage` -- an owner adapter call ended: package `identity`, `method` (`stage`,
  `read` or `publish`), and `outcome`. A successful stage is not publication.
- `continuation.resumed` -- `outcome` identifies the checkpoint and lists `restored`, `omitted`,
  `kept` conflicting paths, `lost` names and `changed` identities. Each list's length is its count.
  `notice` is the bounded first-round opening; `notice_omitted` counts entries left out of it.
  `alias_fallback` names a saved alias member replaced by the head. No saved execution is replayed.
  `step_durations` records consecutive elapsed times (`{secs, nanos}`) for loading the package,
  preparing the workspace, restoring files and designations, starting the fresh session,
  reconciling its state and channels, and installing the continuation in the interpreter
  (`load`, `prepare_workspace`, `restore_workspace`, `start_session`, `reconcile`, `install`).
  An owner-constructed root can emit an updated outcome when its model choice and freshly injected
  facilities become known; this is the same checkpoint and interpreter, not another restore.
- `continuation.published` -- `checkpoint` identifies the staged package by session, cut sequence,
  stream sequence, digest and parent checkpoint; `acknowledged` says whether the adapter confirmed
  durable publication. The returned outcome and the adapter's acknowledgement query, not this lossy
  event, are authoritative. An older checkpoint cannot replace a newer one on the same lineage.
- `plan.changed` -- one accepted agent-owned TODO write, with the
  agent as subject. `list_id` and `revision` identify the list and its new revision;
  `plan_revision` is the agent-wide accepted-write counter. `list` is the whole list after the
  write, including items, reasons, criteria and expected/reported outputs, bounded to 64 KiB
  serialized UTF-8. Refused writes publish nothing. Payloads are built only with a subscriber.
  The text is the model's own declaration, not verified progress: item text, descriptions,
  reasons, criteria and outputs are **embedder** field class for audience projection. A reader
  that loses events recovers one list at its next change, or every list with `Session::plans()`.


Every model call the loop decides to make has a `call_id`, and every request actually sent for
it -- a retry, a move to another of an alias's models -- an `attempt_id` of its own. Both count
from 1 within the session. Tokens are as the provider reported them: `input_tokens`,
`output_tokens`, `total_tokens`, `cached_input_tokens`, `cache_creation_input_tokens`, and
`reasoning_tokens` -- except that `input_tokens` counts every input token on every provider,
the cache's included. Anthropic reports what its cache read and wrote apart from its
`input_tokens`; rig adds them in, as OpenAI's own count does, so `cached_input_tokens` is a part
of `input_tokens` on both. `total_tokens` is the provider's, or the sum of the input and output it
reported when it gave none. Where a provider reported nothing, the usage is `null`, never zeros.

- `model.attempt` -- one request a provider was sent, and how it ended. Every provider attempt is
  recorded once, failed ones included.
  - `call_id` and `attempt_id`.
  - `model`: the `[models.<name>]` row it was sent for; `identifier`: the model the request named
    on the wire; `max_tokens`: the reply ceiling it carried, or `null`.
  - `error`: why it failed -- an HTTP status, a connection error, an unusable response, or
    `cancelled` for one whose round was dropped -- or `null` when it answered. A reply with
    nothing in it that the provider ended with `stop` or `end_turn` is an answer: the model had
    nothing to add.
  - `finish_reason`: the provider's own reason the model stopped, such as `stop`, `end_turn`,
    `tool_calls`, or `length`, or `null` when its response named none or no response came back.
    For an HTTP 400 that refused the request on content policy, the code it gave, such as
    `cyber_policy`.
  - `usage`: what the provider reported it used, or `null`. A request that failed before a
    response came back reports none. An unusable response -- a `200` OutRig could not make a
    completion of -- carries the usage its body reported beside its `error`, because the provider
    bills it; it is `null` when the body reported none.
- `model.round.completed` -- the model yielded control: it finished a round, or OutRig stopped
  it. Not a claim that the round's work succeeded.
  - `round`, and `stopped`: why OutRig ended it, or `null`: an object whose `kind` is
    `tool_call_max` (with `max`), `token_budget` (`budget`), `no_room` (`reason`, each model tried
    and why its window had no room for the call), or `model_request_limit` (`spent` and `limit`,
    the agent's count and its limit). A child's round also ends before a model call that could
    only speak after its work is done: `accepted` (`submission`), this round's submission was
    accepted, even with more work queued; or `released`. Queued submissions start new rounds with
    their own inputs. Acceptance takes precedence when a typed call releases its child as the
    answer is accepted. A round the limit stopped is completed, not failed: no request was sent
    past the limit, and every result of its last turn is kept.
  - `usage`: the round's tokens: the sum over its attempts, or `null` when none reported any.
  - `calls`: each call's `{index, model, call_id, attempt_id, usage}`, `index` counted from 0.
    `model` is the `[models.<name>]` row that answered it, which for an alias is not always the
    first, and `attempt_id` the request that answered.
  - `attempts`: every request the round sent, failed ones included.
  - `input_tokens_max`: the largest `input_tokens` any call reported, or `null`, cached input
    counted on every provider.
  - `descendants`: the requests sent while it ran for the child agents its code launched, and
    theirs below them; `total`: its own usage and theirs, each attempt once, or `null` when none
    reported any.
- `model.round.failed` -- a round ended by an error: `round`, `error`, and `calls`, `usage`,
  `attempts`, `descendants`, and `total` so far.
- `model.round.dropped` -- a round ended while a model call was in flight: by a Ctrl-C, by a
  release that the call outlasted, or by the session's end: `round`, and `calls`, `usage`,
  `attempts`, `descendants`, and `total` so far. A release gives a child's round two seconds to
  end on its own, which it does before its next model call, so only a round still in a call
  after that is dropped.
- `model.round.usage` -- requests a round's descendants sent after it ended, such as a child still
  working in a background task: `round`, `attempts`, and `usage`, their sum. Its subject is the
  agent whose round it was, and what it adds belongs to that round's `total`. One that lands as
  the round ends can come before the round's own event.

The `model.round.*` events say what each round did, for diagnosis. An owner acting on why the
root it constructed is at rest -- idle, waiting to try a failed call again and until when, at
its model-request limit, refused, failed for good, released -- reads it from the root's handle
(`RootHandle::status` in `outrig::harness`), which the session keeps whether or not anything
subscribes, so a dropped event changes nothing it reads; `Session::roster` reads every agent of
the session from the same record, and `Session::model_requests` each agent's count. The wait
between a child's failed rounds is in that read and has no event of its own.

- `model.retry` -- a model call that failed and will be made again, after a wait.
  - `model`: the `[models.<name>]` row being retried.
  - `attempt`: the retry ordinal of the try that failed, counted from 1 within this call.
  - `delay`: seconds until the next.
  - `error`: why, without the provider's response body: an HTTP status, a connection error, or
    an unusable response.
  - `call_id`, and `attempt_id`: the request that failed.
- `model.failover` -- a model call that moved to the next of an alias's models, once the one
  before had failed past its retries, or could not take the call: `from` and `to`, each a
  `[models.<name>]` row; `error`, why `from` was given up; `class`, what kind of failure that was
  -- `rate-limited`, `outage`, `authentication`, `content-policy`, `context-window` or `other`;
  `call_id`; and `attempt_id`, the last request `from` was sent, or `null` when it was passed over
  without one. On an alias whose `selection` is `sticky`, only an `outage`, a `context-window`,
  and a `rate-limited` past the alias's `strikes` move a call on.
- `model.selection.moved` -- the member of a sticky alias an agent's calls start at moved: a call
  left the member it started at for a failure that moves it, and another member answered, which
  every later call of the agent starts at. `alias`; `from`, the member left; `to`, the member
  that answered; `class`, as `model.failover`'s; and `call_id`. Once per move. A call passed over
  for its size moves nothing.
- `model.selection.restored` -- an agent attached to a conversation whose continuation metadata
  saved which member of an alias its calls started at. `alias`, the alias the agent runs on now,
  or `null` for a model named directly; `member`, the member its calls start at, or `null` when
  the saved one was not applied; `requested`, the member saved; `order`, the agent's models now;
  `fallback`, whether no member is named `requested`, so its calls start at the head; and
  `policy`, the alias's `selection` now -- `sticky` or `head` -- or `null` for a model named
  directly. Only a sticky alias applies it: under `head`, or on a model named directly, it is
  kept, and the agent's next export carries it unchanged.
- `model.withheld` -- a model refused a call for what it carried, ending a reply with a
  finish reason of `content_filter` or `refusal`, or answering with an HTTP 400 whose
  content-policy code stands as the `finish_reason`, and the call is sent to that
  model once more, without retries, with a notice in place of each result of the turn it answers:
  the one thing it carried that no earlier call had. `model`, the `[models.<name>]` row;
  `call_id`; `turn`, the turn whose results are left out; and `finish_reason`. If that call is
  answered, every later call is sent the notice in their place too, and its `model.call` names the
  turn in `refused`; `runtime.history` keeps the results whole. If it is refused as well, nothing
  stays left out, and the call moves to the next of an alias's models or fails. A round's first
  call answers its opening, which holds no results, so it is never sent again so.
- `model.usage.replaced` -- a usage report that arrived after its attempt's event, taken: it
  replaces that attempt's `null` usage, once. `call_id`, `attempt_id`, and `usage`. Not currently
  published: model calls are non-streaming, and no provider billing callback is connected.
- `model.usage.refused` -- a usage report that changed nothing: `call_id` (`null` for an attempt
  the session has no record of), `attempt_id`, `usage`, and `reason`: `unknown`, `reported` when
  the attempt's own event carried its usage, or `replaced` when an earlier report already had.
  Not currently published, for the same reason as `model.usage.replaced`.
- `agent.spawned` -- a child agent was launched; the subject is the child's. `name`, what the
  spawn called it; `parent`, the subject of the agent that launched it, or `owner` for the
  program's; `kind`, `work` or `request`; `model`, the `[models.<name>]` row as the spawn named
  it, or as its parent runs -- `default-model` for the program's; `depth`, the main agent's and
  the program's children's being 1; `inputs`, each `{name, type, preview}`; `facilities`, what
  it was given to act through as the spawn found it, each `{name, kind, target, type}` --
  `kind` `binding`, `service`, `channel` or `object`, `target` the binding's, the service's or
  the channel's own name, or `null` for an object, `type` the qualified name of the object's type
  -- a service's is the class generated for it, `outrig.services.<name>`, and a channel's is
  `channel` -- or `null` when it sees the session's
  bindings and services; and
  `channels`, a request child's, each `{name, request, reply}`, its types as text. A change to
  an agent's facilities after its launch is not evented: nothing crosses when a dict changes.
- `agent.request.sent` -- a request was made of the subject, a child: `request`; `channel`, or
  `null` for a submission; `sender`, the subject of the agent that made it, or `owner` for the
  program's; `body`, a preview of what was sent, a submission's inputs by name; and
  `attempts_max`, the answer-attempt bound: how many answers that fail their check it takes before
  it ends rejected. A request the session's owner pushed on an inbound request channel is a
  request of the channel's
  holder, the subject, recorded as it becomes the holder's -- as it arrives, or as the holder
  takes a channel it waited on -- with `sender` the identity the owner's backend gave; its
  `agent.request.*` events follow as any request's do, and its backend is told each end.
- `agent.request.received` -- the child took it: its code received it, or a submission was given
  to it as a round began. `request`, and `round`, the child's round then, or `null`.
- `agent.request.replied` -- the child answered it: `request`; `attempt`, the answer attempt
  counted from 1; and `value`, a preview of the answer.
- `agent.request.invalid` -- that answer failed its check: `request`, answer `attempt`, and
  `problems`, each with its path.
- `agent.request.progress` -- a work child reported progress on the submission: `request` and
  `body`, its text, cut to 1,024 characters. Progress settles nothing.
- `agent.request.failed` -- `request`, and `message`, why, cut to 1,024 characters: the child's
  code failed it, or its model failed in a way that does not recover.
- `agent.request.cancelled` -- it was cancelled: `request`; `received`, whether the child had
  taken it; `by`, who cancelled it -- `sender`, the agent or program that made it; `owner`, the
  session's owner, for a request its backend made on an inbound request channel; `host`, when the
  engine cancelled it because the child ended its rounds without answering it after a warning, or
  could make no further round; or `peer`, for a request on a channel its owner closed -- and
  `reason`, `null` for a sender's or the owner's cancel, else the text its sender's
  `RequestCancelled` carries.
- `agent.request.ended` -- how it ended: `request`; `outcome`, which is `accepted`, `rejected`,
  `failed`, `cancelled`, `released`, `budget`, `limit` -- the child's model-request limit was
  reached first -- `closed`, `suspended` at a sleep cut, or `terminated`; `attempts`, the answer
  attempts it took; `rounds`, the child's rounds it was open during; and `cause`, `null`, or, for a
  submission the engine cancelled after a round of the child failed on a model call once its code
  had run, the text of that failure: the sender's `RequestCancelled` carries it as its
  `__cause__`, an `AgentRequestFailed`. A `suspended` end precedes admission closing and remains
  `suspended` in `ShutdownReport.requests`; close does not replace it with `closed`. Kernel and
  host-program handles raise `outrig.SessionSuspended`, an `AgentError`, not `SessionClosing`.
- `agent.request.refused` -- an answer to a request that had already ended, refused: `request`,
  and `ended`, how it had ended. This includes a late `reply` or `fail` after suspension: the
  event names `suspended`, and the delivery raises `outrig.SessionSuspended`.
- `agent.call.started` -- a call of a function declared with `@outrig.agent` launched the
  subject, a child, to do its work: `request`, the id of the submission the call gives it, which
  is the id the call's handle carries; `parent`, the subject of the agent whose code called;
  `module` and `qualname`, the declaration's `__module__` and `__qualname__`; and `digest`, a
  SHA-256 of the source that declared it -- its module's file, or the submission's source for a
  function declared in one -- or `null` when none could be read; and `invocation`, the skill
  invocation the call was made inside, or `null`. The parse `outrig.skills.invoke` makes is such a
  call, declared in the skill's entry module as `parse_params`. A call whose launch was refused,
  by a limit say, has no child and records neither event; its handle raises the refusal.
- `agent.call.ended` -- the call ended: `request`; `outcome`, as `agent.request.ended` says it;
  `usage`, the sum over attempts sent for this submission, or `null` when none reported any;
  `invocation`, as on `agent.call.started`; and `value`, a preview of the accepted result, cut to
  1,024 characters, or `null` when it was not accepted or the session's events are not observed.
  If the call ended with an attempt in flight, this event waits for that attempt to settle.
  A persistent function leaves its child resident, and this event does not count earlier calls'
  usage. For a nonpersistent function it follows `agent.released`, except at session close, which
  ends every call `closed` and tears its children down afterward.
- `agent.instance.started` -- an instance of an agent class, a subclass of `outrig.Agent`, launched
  the subject, a child, to answer its requests: `instance`, the instance's id, which its other
  events carry; `parent`, the subject of the agent whose code constructed it, or `owner` for one the
  program or the session's owner constructed; `module` and `qualname`, the class's `__module__`
  and `__qualname__`; `digest`, a SHA-256 of the source that declared the class -- its module's
  file, or the submission's source for a class declared in one, read through a function its body
  defines -- or `null` when none could be read, as for a class a submission declared with no
  function in its body; `inputs`, each `{name, type, preview}`; `facilities`, as `agent.spawned`
  carries them;
  `channels`, one per request method, each `{name, request, reply}`, empty for a root whose class
  has none; `contributions`, the sections its class's `__outrig_instructions__` returned, in the
  order the child's instructions carry them, each `{title, length}` with `length` the bytes of its
  text, empty for a class that defines none; and `self`, `true` when the child has the instance as
  its `self`, as every instance an agent's code constructs is and every root the session's owner
  constructs in its own kernel, and `false` for one a program constructed, which stays in the
  program. An instance whose launch was refused, by a limit say, has no child and records none of
  these events; its `ready()` and its requests raise the refusal. Nor does one whose construction
  raised -- its class's `__init__`, `__outrig_attach__` or `__outrig_instructions__`, which run
  before the launch, the last with its sections checked against their bounds -- whose exception is
  the constructor call's, in its execution's traceback; or, for a root its owner asked for, in
  `agent.construct.failed`.
- `agent.instance.ready` -- the child has had the round it gets as it launches, in which it reads
  its instructions and prepares: `instance`, and `error`, `null`, or why it cannot have that round
  -- the token budget spent, the child's model-request limit already reached, or a model that
  cannot answer. A round the limit stops part way has ended, and is had. A request sent before
  this may already
  be among the child's other events.
- `agent.instance.released` -- the instance was released, and its child, the subject, with it:
  `instance`; `how`, which is `explicit`, `async_with`, `collected` when an instance a program
  constructed was collected unreleased, or `closing` when the session's close released it;
  `requests`, the requests on the child that the release or the close ended; and `usage`, the sum
  over every model request the child made, or `null` when none reported any. An instance a child
  made ends with that child: the `agent.released` that ends it lists the instance's child in
  `ended`, and the instance records nothing after it, `agent.instance.released` included, even
  when the cleanup of the child's cancelled code drops or releases it.
- `agent.instance.collected` -- an instance a program constructed was collected unreleased:
  `instance`. Its `agent.instance.released` follows, unless the session's close had released it
  already. An instance an agent's code constructed is never collected while its child lives, since
  the child has it as `self`, and records no such event: it ends only as it is released.
- `agent.instance.handle.collected` -- the handle of a request made of the instance was collected
  before the request ended: `instance`, and `request`. The request runs on, and nothing reads its
  answer.
- `message.sent` -- a message put on a channel: `message`, an id OutRig gives it; `channel`;
  `from` and `to`, `user`, `backend` -- an external channel's far end -- or the subject of the
  agent at the other end: `agent/primary`, or another agent's, whose send on the user channel
  nothing on the host reads, so a `message.refused` follows it; `to` is `none` for an item pushed
  on an external channel no agent holds yet, and the event is then the session's; `sender`, who
  the far end says sent it -- `user` on the user channel, the backend's own identity for an item
  its owner pushed -- or `null` for a message an agent sent; and `body`, which on an external
  channel is the item as JSON text. An item pushed on an external channel is given its delivery
  id here; one an agent sends there, the item id its backend is given. An agent's `send` returns
  the id, on the user channel as on an external one.
- `message.refused` -- a message the other end did not take: `message`, `channel`, `from`, `to`,
  and `reason`. On an external channel, an item the window refused: full, outside its contract
  with the problems, or the channel closed.
- `message.received` -- the other end took a message: `message`, the id its `message.sent` gave,
  then `channel`, `from`, `to`, and `execid`, the interpreter's claimed execution, or `null`
  when the receive ran outside every execution. This context can be changed by agent code,
  not verified by the host. For a message to the agent, that is its code receiving it,
  which can be well after it arrived; on an external channel it is the item's consumption, which
  its backend is then told of, and never its queueing.
- `channel.consumed` -- an external channel's backend acknowledged that the subject's code
  received an item: `channel`; `item`, the owner's id for it; `delivery`, the id its
  `message.sent` gave. A notice the backend refuses is told again, with a growing pause, until
  it is acknowledged or the session's drain ends. The subject is the agent that received the
  item, whichever agent holds the channel by the time the backend acknowledges it.
- `channel.closed` -- the session's owner closed an external channel, its far end's peer gone:
  `channel`, and `reason`. The holder's `send` and `receive` raise `outrig.ChannelClosed` from
  then on, `receive` once what waited is read, and a `runtime.wait` says so once. The subject is
  the holder, or the session's when no agent holds it.
- `channel.item.outcome` -- what became of an item the subject sent on an external channel:
  `channel`; `item`, the id its `message.sent` gave, which its backend was given; `outcome`;
  `reason`, for any outcome but `accepted`, else `null`; and `reference`, the backend's own
  reference for an item it accepted, when it gave one, else `null`. `outcome` is:
  - `accepted` -- the backend took it durably: on its way, not yet processed. The holder's
    `send` returned the item's id.
  - `refused` -- it was never given to the backend: the channel was closed, or closed while
    the send waited for one of its backend's eight calls; the session was closing; the subject
    gave the channel up while the send waited; or the channel is not the subject's. `send`
    raised.
  - `not_accepted` -- the backend said it did not take it, so sending it again is safe. `send`
    raised `outrig.SendNotAccepted`.
  - `uncertain` -- the backend may have taken it: it said it could not tell, did not answer
    within the channel's call timeout, or the session's drain ended first. Unless the drain had
    ended, the backend is then asked once, by the item id, what became of it, and
    `channel.item.resolved` follows: `send` does what that answer says -- returns, raises
    `outrig.SendNotAccepted`, or raises `outrig.SendUncertain`, carrying the item id.
- `channel.item.resolved` -- an operation on an item the subject sent on an external channel,
  whose outcome OutRig could not tell, was resolved by asking its backend: `channel`; `item`, the
  id its `message.sent` gave; `request`, an outbound request's id, else `null`; `operation`,
  `send` -- whether the backend took the item -- or `withdrawal` -- what became of a request's
  withdrawal its backend did not answer; `answer`, what the backend said: `accepted`,
  `not_accepted`, `withdrawn`, `replied`, `failed`, or `uncertain` when it still could not tell or
  did not answer within the call timeout; `reason`, for
  a failure or an answer still uncertain, else `null`; and `reference`, the backend's own for an
  item it accepted, else `null`. OutRig asks once as a send answers uncertain, before the
  subject's code is told; again each time that code asks with `resolve`; and once in the drain
  for a message still uncertain at the close. It never sends the item again. An outbound request
  whose send is resolved `accepted` moves to `waiting`, and `not_accepted` ends it; one whose
  withdrawal is resolved settles as the answer says.
### Questions to the owner

Question events carry the asker's `subject` and an assigned `question` string, not a request-handle
number. It uses the question's optional `name`, disambiguated with a suffix on collision, or a
random fallback such as `q-7k3f`. The same id names the question through settlement and late
refusals. Each delegated hop has its own assigned id. The underlying outbound request channel also
records its normal transport events. `request` on an asking event and `hop_request` on a hop
event map the assigned IDs to numeric transport handles, not question numbers. These explicit
links work even when a target holds a forwarded request and publishes it after the hop event.

- `agent.question.asked` -- a question was asked: `question`; `request`, its transport handle;
  `body`, its bounded JSON text,
  including `text`, `choices` (labels and descriptions), `multiple`, `other`, and optional
  `context` (longer `description` and file `references`, each with `path`, `line`, `end_line`,
  and `description`), and optional `name`, the preferred display ID. Context is inert data within
  the same question-size bound. `chain` lists the originating asker and intermediary agents. The
  subject is the immediate asker.
- `agent.question.escalated` -- a parent asked its own answerer: `question`, the original id;
  `hop`, the new question id; `hop_request`, its transport handle; `target`, the parent's agent id
  or `user`; `chain`, the originating asker followed by intermediaries including this event's
  subject.
- `agent.question.forwarded` -- a parent asked a request child: `question`, `hop`, `hop_request`,
  `target` (the request child's id), and `chain`, with the same meaning as on escalation. The hop
  is an ordinary request on the target's `Question`/`Answer` channel.
- `agent.question.answered` -- it ended with an explicit answer: `question`; `answer`, with
  `choices`, `text`, `by`, and `chain`, or null when observation is disabled.
- `agent.question.declined` -- it failed at the answerer: `question`; `reason`.
- `agent.question.cancelled` -- it was withdrawn: `question`; `reason`, `cancelled`, `closed`,
  or `released`. A session close ends every open question `closed`.
- `agent.question.refused` -- an invalid or late answer changed nothing: `question`; `reason`.
  An invalid answer leaves the question open. A late answer never changes its prior outcome.

The session renderer shows the question at its asking position, choices, asker, settlement,
answer or decline reason, and elapsed open time. An unsettled question is marked still open
when the record ended. Hop events link the original question to each delegated request and show
its asker chain and target; the final answer appears at the originating child's question.
Question text is untrusted data, not executable markup.

- `channel.request.sent` -- the subject asked an outbound request channel's far end: `channel`;
  `request`, its handle's `id`, by which the owner settles it; `item`, the id its send was
  given, which its backend was given beside `request`; and `body`, the request as JSON text. Its
  send's outcome is the `channel.item.outcome` of `item`, and the `channel.item.resolved` that
  follows an uncertain one: `accepted` moves its handle from `sending` to `waiting`, `uncertain`
  leaves it `uncertain`, and any other ends it.
- `channel.request.ended` -- an outbound request the subject made ended, once: `channel`,
  `request`, `outcome`, and `reason`, why, or `null`. `outcome` is `accepted` for a reply --
  the owner's, or what its backend had recorded when asked to withdraw it -- `failed` for a
  failure, a reply that did not fit the channel's type, naming each problem, or a send not
  accepted or refused; `cancelled` by the owner, by its withdrawal, or by the channel's close;
  `released` with its holder; `closed` by the session's close; or `suspended` at a sleep cut,
  before close. The suspension preserves the backend's durable request, not the old handle.
- `channel.request.refused` -- the session's owner settled an outbound request that had already
  ended: `channel`, `request`, and `ended`, how it had ended. Nothing changed, and the owner's
  settle was answered so.
- `channel.settled` -- an external channel's backend acknowledged a notice that a request on it
  ended, or that an answer to one that had ended was refused: `channel`, `request`, `item`, the
  owner's id for an inbound request, else `null`, and `refused`, `true` for a refused answer's
  notice and `false` for the end's. Every end of an inbound request is told, and
  an outbound request's end the backend did not give itself -- a reply that did not fit, the
  channel's close -- once its send is answered, and only if the backend took it. Told in order
  with the channel's consumed notices, and again, with a growing pause, until acknowledged or the
  session's drain ends; the subject is the agent the request was of, or the session's when it was
  none's.
- `hosted.received` -- a request agent code made of a binding's object, as it arrived, before
  anything is decided about it. `request`, an id OutRig gives it, which the request's other events
  carry; `agent`; `binding`; `execid`, the execution that made it, or `null`; `invocation`, the
  skill invocation it was made inside, or `null` -- each as the interpreter said, diagnostic
  context the agent's own code can change; `operation`, what it
  asks of its target; `member`, the attribute it names, or `null`; `target`, the qualified name of
  its target's type on the host, or `null`; `arguments`, a preview of each positional argument,
  and `keywords`, one per keyword argument, by name; `parent`, the request a callback made it
  under, or `null`; and `by`: `binding` when what serves the binding received it -- the bindings
  process, or for a live object the host program -- or, for one it never received, `relay` --
  refused, or lost with that process or its connection, on its way there -- or `interpreter`,
  never sent. `operation` is `getattr`, `setattr`, `delattr`, `call`,
  `callattr`, `repr`, `str`, `cmp`, `hash`, `dir`, `instancecheck`, `buffiter`, `oldslicing` or
  `ctxexit`, each recorded every time; `ping`, `close`, `getroot`, `inspect`, `pickle` or `del`,
  bookkeeping, recorded only when refused; or `unknown`, a request type outside the protocol. A
  method call is two requests, a `getattr` and a `call`; a `for` loop is a `callattr` of
  `__iter__`, then one of `__next__` per item, the last of which raises `StopIteration`.
- `hosted.dispatched` -- `request`, `agent`, `binding`: the request's target is about to run,
  published before it does. A request whose target never runs has none.
- `hosted.ended` -- how a request ended: `request`, `agent`, `binding`; `outcome`; `reason`, for
  an outcome that has one, else `null`; `detail`, what refused it, or `null`; `exception`, the
  qualified name of what a `raised` call raised, and `traceback`, the host's traceback text, its
  last 16 KiB, which agent code does not get; `interrupted`, `true` when the caller was
  interrupted while the target ran; and `duration`, seconds from its receipt. `outcome` is:
  - `returned` or `raised` -- the target ran.
  - `refused` -- the target never ran: `interception`, the bindings process's checks refused it;
    `admission_closed`, the session was closed to new work; `queue_full`, the bindings process
    was not taking calls and the queue to it had no room, or the agent already had 1,024 requests
    in flight; or `exited`, the process, or the host program serving a live object, had ended.
  - `cancelled` -- the target never ran: `interrupted`, its caller was interrupted first;
    `closed`, the session closed while it waited for its binding's turn or a free connection, or
    ended before the host program started a live object's call; or `disconnected`, its
    connection closed before the bindings process read it.
  - `unknown` -- no reply came: `killed`, the bindings process was killed at shutdown, or the
    host program serving a live object ended; `exited`, the bindings process ended on its own; or
    `still_running`, a live object's call was still running in the host program when the session
    ended, and runs on there, which leaves the session not proven stopped. Whether the target ran
    is open.

  That a target never ran is read from `refused` or `cancelled` alone: a missing
  `hosted.dispatched` may be one a gap lost.
- `hosted.callback` -- a binding's library called a callable agent code passed it: `parent`, the
  request it was passed to; `agent`; `binding`.
- `service.bound` -- a service the owner bound, as the session started: `service`, the name agents
  reach it by; `kind`, `rust` for one an owner wrote, `mcp` for an MCP server the session placed;
  `methods`, how many it describes;
  `generation`, 1; and `unchecked`, the methods whose argument schema did not compile, by exact
  name, each called with its arguments unchecked.
- `service.described` -- a service's description changed while the session ran: `service`;
  `generation`, the new one's; `changes`, `{added, removed, changed}`, each a list of methods by
  exact name; and `unchecked`, as `service.bound` has it. A call made from a method the new
  description lacks is refused `unknown_method`.
- `service.call.received` -- a call agent code made of a service's method, as it arrived, before
  anything is decided about it. `call`, an id the host gives it, which the call's other events
  carry, and the service its `CallContext`; `service`; `kind`; `method`, by its exact name;
  `generation`, the description the caller's method came from; `agent`; `execid` and
  `invocation`, as the interpreter said them, diagnostic context the agent's own code can change;
  `deadline`, seconds the service has to answer it, from its receipt; and `arguments`, a preview,
  or `null` unless the session's service policy records bodies. A call of an MCP service's tool
  adds `tool`, its exact name, and `listing`, the listing it came from: the same as `method` and
  `generation`, in MCP's words.
- `service.call.dispatched` -- `call`, `service`, `method`, `agent`: the service is about to be
  called, published before it is. A call whose service is never called has none.
- `service.call.cancel.sent` -- a dispatched call was told to stop, its cancellation token
  triggered: `call`, `service`, `agent`, and `reason`: `deadline`, its deadline passed;
  `interrupted`, its caller was interrupted; `closed`, the session's drain ended with it
  running; or `stopped`, its service was stopped. The first of these holds. The call has its
  grace to end before it is abandoned; an MCP service's call sends its server
  `notifications/cancelled` and ends at once.
- `service.call.ended` -- how a call ended: `call`, `service`, `kind`, `method`, `agent`,
  `execid`; `outcome`; `category`, the service's own, for a `raised` call, else `null`; `reason`,
  for an outcome that has one, else `null`; `detail`, the first failing JSON path of arguments
  refused as invalid, or what a result too large to hand over measured, else `null`; `bytes`, the
  size of the result the service returned, as JSON, or `null`; `duration`, seconds from its
  receipt; and `body`, a preview of the result, or `null` unless the session's service policy
  records bodies. A call of an MCP service's tool adds `tool` and `listing`, as on
  `service.call.received`; `state`, where in the call it ended, which says whether its server
  saw it -- `not_dispatched`, nothing reached the server (`refused` or `cancelled`);
  `may_have_dispatched`, the request was handed to the transport and no answer was read
  (`unknown`); `response_received`, the server answered (`returned`, or `raised` for an error it
  answered) -- and `null` only for a call whose service panicked; `failure`, what failed, for a
  call that may have dispatched or one the server answered with an error -- `transport`,
  `protocol`, `timeout`, `canceled` or `other` -- else `null`; and, of a result, `is_error`, the
  server's own flag, `blocks`, how many content blocks of each kind it held (`{"text": 2,
  "image": 1}`), and `structured`, whether it held structured content, each `null` without one.
  `outcome` is:
  - `returned` -- the service was called and returned its result. With the reason
    `result_too_large`, the result was larger as JSON than the policy lets one be, and its caller
    was not given it: `detail` says how large. What the call did is done.
  - `raised` -- the service was called and returned an error, whose `category` is
    `invalid_arguments`, `not_found`, `refused`, `unavailable`, `failed`, `cancelled` or `other`.
    An MCP server's error is `invalid_arguments` for the protocol's invalid-params code,
    `not_found` for method-not-found, and `failed` otherwise.
  - `refused` -- the service was never called: `admission_closed`, the session was closed to new
    work; `unknown_method`, its description, as it stands, has no method of that name;
    `invalid_arguments`, the arguments did not match the method's schema; `paused` or `stopped`,
    its service is; or `unavailable`, an MCP service whose transport failed could not be
    connected again, or may not be.
  - `cancelled` -- the service was never called: `interrupted`, `closed`, `deadline` or
    `stopped` reached the call before its dispatch, or before an MCP service it waited on to be
    connected again was.
  - `unknown` -- the service may have done the work: it said so -- the category `unknown`, or an
    MCP call that may have dispatched -- or it was told to stop and still running when its grace
    ended, and was abandoned. `reason`, when it was told to stop: `deadline`, `interrupted`,
    `closed` or `stopped`. What it did is open, and nothing calls it again.

  That a service was never called is read from `outcome` -- `refused` or `cancelled` -- and, for
  an MCP call, from `state`, never from a missing `service.call.dispatched` across a gap: an MCP
  call is dispatched to its service before that service sends anything, so one refused because
  its server could not be connected again, or because the listing it was connected again with
  no longer takes it, has a `service.call.dispatched` and is `not_dispatched` all the same. The
  family follows the rule for a new one: the agent as subject, one id the host mints, the
  interpreter's ids said to be its claims, previews of by-value data only, and no "attempt". A
  call of an MCP service's tool is a call of this family, `kind` `mcp` and `method` the tool's
  exact name; a call in flight when its service is stopped is told to stop, `stopped`, and ends
  `unknown` with that reason.
- `mcp.service.started` -- an MCP server the session placed started, as the session started: its
  container placed, its `initialize` answered and its tools listed. `service`, the name agents
  reach it by; `server`, its own name in the configuration where that differs -- `my-fs`, bound
  as `my_fs` -- else `null`; `placement`, `command` (exec'd in the session's container),
  `sidecar`, `primary_view` (a sidecar that sees the session container's filesystem) or `url` (a
  streamable-HTTP server the host dials); `declared_in`, `owner`, `config` or `image_label`;
  `tools`, how many its listing holds; `listing`, 1; `undecoded`, each tool its server listed
  that did not decode -- one whose `inputSchema` is not an object, say -- as `{name, reason}`,
  left out of the listing rather than costing the server the rest; `attempts`; `duration`,
  seconds its start took; and `detail`, what its owner should know of how it was reached -- that
  a URL server's headers went to a host that is not loopback over plain `http`, in the clear --
  else `null`. Its `service.bound` follows.
- `mcp.service.retry` -- an attempt to start a server failed in a way that may pass -- its
  transport failed, its handshake did not answer within its bound, or a URL server answered 408,
  429 or a 5xx -- and it is tried again:
  `service`; `attempt`, the one that failed, from 1; `delay`, seconds until the next; and
  `cause`, `{kind, message}`: `kind`, `transport`, `protocol`, `timeout`, `canceled` or `other`,
  or `null`.
- `mcp.service.failed` -- a server did not start, and the session starts without it: `service`;
  `outcome`: `unavailable`, a failure that may pass, every attempt the connect budget allowed;
  `refused`, it answered `initialize` with an error, or a URL server answered 401 or 403;
  `misconfigured`, it cannot start as declared -- a binary not there, a credential where agent
  code could read it, a `${VAR}` with no value, a URL server's certificate its client does not
  trust; `unclassified`, any other failure, named so; or `unapproved`, a repository's URL entry
  nobody approved, nothing connected; `cause`, `{service, server, placement,
  declared_in, command, exit, stderr_tail, message, kind, attempts}`, where `command` shows its
  environment as declared, each `${VAR}` as the reference, and `exit` and `stderr_tail` are how
  its transport ended and what it wrote, when one ran; `attempts`, 0 for a declaration that could
  not start as written; and `duration`.
- `mcp.service.paused` -- a service's new calls were held, by `McpServices::quiesce`, and its
  container frozen when `proven`: `service`; `how`, `refuse` (a call made meanwhile is refused,
  `paused`) or `hold` (it waits for the resume, the cut's deadline at most); `proven`; and
  `calls`, the calls of its container's services still running when the wait ran out, which left
  it unfrozen. One per service its container hosts.
- `mcp.service.resumed` -- a paused service was thawed, its held calls let go on: `service`,
  `proven`.
- `mcp.service.stopped` -- a service's transport was closed and what it ran in stopped, by a
  quiesce or the session's close: `service`; `how`, `stopped`, `with_primary` or
  `disconnected`; and `proven`, whether its container is proven stopped -- always, for a URL
  server, which runs in none of the session's. A service that never started has none.
- `mcp.service.relisted` -- an agent listed a service's tools again: `service`; `agent`, whose
  code asked; `listing`, the generation it is described at now, the next one when anything
  changed; and `undecoded`, as `mcp.service.started` has it. When the listing changed, its
  `service.described` follows. A relist that failed has none.
- `mcp.service.list.changed` -- a service's server said its tool listing changed: `service`.
  Nothing is relisted for it; agent code reads the service as stale until a relist.
- `mcp.service.disconnected` -- a service's transport failed under a call, or a URL server's event
  stream broke, or did not open, past resuming, so no change to its listing would be heard:
  `service`, and `cause`, `{kind, message}`, as a retry's. The call keeps its state,
  `may_have_dispatched`, and nothing of it is sent again; the next call, or `reconnect()` in agent
  code, connects the service again. The server the old transport spoke to may run on until its
  container stops.
- `mcp.service.reconnected` -- a service whose transport failed was connected again, as it was
  placed at the start and with the values resolved then, and its tools listed: `service`;
  `attempts`, within the connect budget, each failed one an `mcp.service.retry`; `listing`, the
  generation it is described at now; and `undecoded`, as `mcp.service.started` has it. When the
  listing changed, its `service.described` follows. A reconnect that fails has none: the call
  that asked for it is refused `unavailable`.

**Totals.** What a session spent is the sum of its `model.attempt` usage, each `attempt_id`
counted once, with a `model.usage.replaced` taking the place of its attempt's `null` and a
`model.usage.refused` changing nothing. Those two events are defined for late usage reports but
are not currently published: usage is recorded only in the response that ends an attempt, or
as `null` when none was reported. A round's `usage` already includes the calls beneath it,
so adding a round's total to its `calls` counts each attempt twice; a round's members are its
`attempts`. A round's `total` holds its descendants' attempts beside its own, so adding the totals
of a round and of its child's round counts the child's attempts twice; summing `usage` over every
agent's rounds counts each once.

## Conversations

An agent's conversation in OutRig's own form: what `turn.committed` and `model.call` carry of
it, and what `Session::export_history` -- `await session.export_history(agent)` in a host
program -- returns and an owner attaches to an agent of a later session
(`SessionBuilder::history`, `ConstructSpec::history`, or `outrig.Agent(..., history=...)`). No
type of the provider library OutRig is built on appears in it, so upgrading that library changes
none of it. Within one version a reader keeps every field it does not know, at any depth, and
writes it back unchanged, so a later OutRig adds fields without a new version.

A conversation is an object:

- `format`: `outrig.conversation`; `version`: `1`. Attaching a conversation of another format or
  version is refused, naming it, before anything starts.
- `session`: the session that exported it; `sequence`: the id of the latest event it had
  published then.
- `agent`: the agent it was, recorded and never restored: `id`, `name`, `class`, `parent` --
  another agent's id, or `owner` -- `depth`, and `model`.
- `turns`: every turn, oldest first, each `{id, round, incomplete, messages}`, as
  `turn.committed` records it; turn `n` is the `n`th.
- `promoted`: the ids of the turns the agent promoted.
- `calls`: what each of its model calls was sent, as `model.call` records it.
- `usage`: what its model requests used, over every session it ran in: `attempts`, and `usage`,
  as `model.round.completed`'s is.
- `continuation`: what a later session restores besides the turns: `model_requests`, the
  agent's count of model requests as the owner reads it -- `spent`, `limit`, `warnings`,
  `warned` -- which the agent it is attached to goes on from, unless the owner gives that agent
  a limit of its own; and `selection`, `null`, kept as it is when a conversation holds one.

A message is `{role, parts}`; a model's reply also has `origin` -- `provider`, the style its model
was called with (`messages`, `chat-completions` or `responses`); `identifier`, `model`,
`provider_row`, `call_id` and `session`, which model, rows and call wrote it; and what its
provider needs to take it back as its own: `api`, `vendor`, `response_model`, `response_id`,
`context` -- and `stop`, how it ended, where that was recorded. Each part is tagged by `type`:

- `text`: `text`, and for a model's, `item`, its provider's own.
- `tool_call`: `id`, with `issued` when OutRig's provider library issued it; `name`;
  `arguments`; `invalid_arguments`, the model's text when it sent no JSON object; `item`.
- `tool_result`: `call`, the id it answers, with `issued`; `name`; `error`, when the call failed
  or never ran; and `content`, each `{type: text, text}` or `{type: json, value}`.
- `opaque`: what a provider gave that only it reads: `provider`, the style of the model that
  made it; `kind` -- `signed-reasoning`, `redacted-reasoning`, `reasoning` (unsigned, such as
  `reasoning_content`), `encrypted-reasoning`, or `provider-item` -- `text`, the reasoning
  where the provider showed it; `data`, the provider's own item; `replay`, for a
  `provider-item`, whether its provider takes it back; and `provenance`, which model, rows,
  call and session made it. An agent a conversation is attached to is sent one only by the model
  that wrote it, as `model.call`'s `left_out` says; a part of a kind this OutRig does not know is
  kept and never sent.
- `unsupported`: content OutRig never writes to a conversation, named by `what` and not carried.

## Durability and loss

The file is written by one of the session's subscribers, and nothing in the session waits for it.
The writer takes the next event only once the file has room for it, so when the disk falls
behind, events wait in its subscription -- up to 4,096 -- and the oldest past that are dropped and
counted. The agent never slows down for the record, and the record shows each loss as a jump in
`id`. Shutdown waits at most two seconds for the file, and everything it did not get -- dropped
while it was behind, left unread, or failed to write -- is reported as a warning, by count, with
why the first was lost. Every event the file did get is in it by the time the session's shutdown
returns; `outrig` does not `fsync` per event, so a host that loses power mid-session can lose the
tail the kernel had not written.
