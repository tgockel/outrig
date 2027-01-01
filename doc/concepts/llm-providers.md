# Providers, Models, and Agents

outrig delegates LLM calls to the [Rig](https://crates.io/crates/rig-core) crate, but configures
the LLM stack in three layers so the same providers and models can be reused across many repos
without copy-pasting:

- **Provider** -- where to talk to (`base-url`, `api-key`), and the wire format its models
  speak unless one names its own.
- **Model** -- either a named identifier living on one provider (e.g. `gpt-4o-mini` on
  `openai`), or an **alias** naming one or more other models.
- **Agent** -- a runnable unit: model + system preamble (+ optional default image).

Most users keep providers and models in the **global** config (`~/.outrig/config.toml`) since
those depend on the user's accounts and preferences. Agents typically live in the **repo** config
because their preambles and image choices are project-specific.

```mermaid
flowchart LR
    user[("user / API key")]
    subgraph global["~/.outrig/config.toml"]
        prov["[providers.openai]<br/>base-url<br/>api-key"]
        m1["[models.fast]<br/>identifier=gpt-4o-mini"]
        m2["[models.smart]<br/>identifier=gpt-4o"]
        al["[models.cheap]<br/>alias=[fast, smart]"]
    end
    subgraph repo[".agents/outrig/config.toml"]
        a1["[agents.coding]<br/>preamble"]
        a2["[agents.review]<br/>preamble"]
        cont["[images.coding]"]
    end
    user --> prov
    m1 --> prov
    m2 --> prov
    al -. "1st" .-> m1
    al -. "2nd" .-> m2
    a1 --> m1
    a2 --> m2
    a1 -. "image" .-> cont
```

The configuration serves both agent loops, `outrig run` and `outrig run-new`, and this page says
which one it means where they behave differently. It uses `run-new`'s words: a **round** is one
prompt and the agent's work on it, which `outrig run` calls a turn, and a **turn** is one model
call and the tool calls it asked for (see [Vocabulary](python-runtime.md#vocabulary)).

## `[providers.<name>]`

A provider is an endpoint + API key + the wire format its models speak by default.

```toml
[providers.openai]
style    = "responses"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"
```

`style` is the protocol each model on the provider is called with, unless the model sets its own
(see [A model's own `style`](#a-models-own-style) below). v0 wires `"chat-completions"` for any
endpoint that speaks OpenAI's Chat Completions API -- a model served on your own machine
included, see [Local models](#local-models) -- `"responses"` for OpenAI's Responses API (see
[Responses](#responses-style--responses) below), and `"messages"` for Anthropic's native
Messages API (see [Native Anthropic](#native-anthropic-style--messages) below). `openai`, the
0.2.x name of `"chat-completions"`, and `anthropic`, the earlier name of `"messages"`, are still
read as their replacements, each with a warning. `base-url` is the HTTPS
endpoint. `api-key` **must** be the `${ENV_VAR}` form -- outrig resolves it at run time,
never reads a key from disk. See
[Reference -> Config](../reference/config.md#api-key-syntax) for the exact rules.

Choose `responses` for OpenAI, Azure OpenAI and xAI, `chat-completions` for local servers and most
gateways, and `messages` for Claude (set it on the model if a gateway serves several models).

You can declare as many providers as you want in your global config -- one per account, one
per local Ollama install, one per OpenAI-compatible aggregator. Names you pick (e.g. `openai`,
`local-ollama`, `work-account`) become labels you reference from models, in either file. A
repo config may not declare a provider, since every provider carries an `api-key`; see
[Where things live](#where-things-live-global-vs-repo) below.

## `[models.<name>]`

A model entry does one of two things: it picks a specific identifier on a specific provider, or
it aliases one or more other models.

```toml
[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"

[models.smart]
provider   = "openai"
identifier = "gpt-4o"
```

`provider` references one of the names you defined under `[providers.<name>]`. `identifier` is
whatever string the provider expects in its API request's `model` field.

The model layer exists so that agents can refer to a stable name (`fast`, `smart`) and swap the
underlying API model without touching every agent. If OpenAI renames a model, you edit one
identifier; every agent using that name picks up the change.

### A model's own `style`

A provider's `style` is the default for its models, and a model can set its own. One endpoint can
serve two APIs: a gateway may answer Anthropic's Messages API for its Claude models and Chat
Completions for the rest. That is one provider, with the Claude models set apart:

```toml
[providers.gateway]
style    = "chat-completions"       # the default for every model on it
base-url = "https://gateway.example/v1"
api-key  = "${GATEWAY_API_KEY}"

[models.fast]
provider   = "gateway"
identifier = "gpt-4o-mini"          # chat-completions, from the provider

[models.sonnet]
provider   = "gateway"
identifier = "claude-sonnet-4-6"
style      = "messages"             # this model only
max-tokens = 16384
```

A model's `style` changes the protocol and nothing else: the request still goes to the
provider's `base-url` with its `api-key`, and the provider's timeouts, retry budget and
`role-alternation` still apply. One `base-url` ending in `/v1` serves all three styles:
`chat-completions` appends `/chat/completions` to it and `responses` appends `/responses`, while
`messages` trims the `/v1` and appends `/v1/messages`. The model's `style` takes the values a
provider's does, including the deprecated `anthropic`, except the deprecated `openai`, which a
provider alone takes.

### Aliases

That hop is spent on the wire identifier, which leaves two things it cannot express: a name for a
*name*, and a name for a *set of equivalents*. An `alias` entry covers both.

```toml
# A name for a name. `opus-5` stays pinned for reproducing a result while
# `opus` floats to whatever you consider current.
[models.opus]
alias = "opus-5"

# A name for a set of equivalents: the same weights sold by three vendors,
# in preference order.
[models.smart]
alias = ["opus-5-bedrock", "opus-5-anthropic", "opus-5-azure"]
```

An alias is a model. It sits in the same table, and anything that takes a model name takes it:
`--model`, `default-model`, `[agents.<name>].model`, and a subagent's `model` argument. Aliases
may name aliases; the graph flattens depth-first in config order, keeping the first occurrence of
a repeated name. A cycle is rejected when the config loads.

An entry sets `alias` **or** the provider-shape fields, never both. See
[Reference -> config](../reference/config.md) for the full rules.

#### Which candidate gets picked

When an alias names several models, outrig picks the first one **this build can actually reach**:
its provider is defined, its style is one the binary has a client for, and its `api-key` variable
is set and non-empty. The choice is made once, when the session starts, and the banner prints the
hop it took:

```text
[outrig] agent:             coding (model: smart -> opus-5-anthropic / provider: anthropic / ...)
```

That is what lets one committed config serve a laptop with `ANTHROPIC_API_KEY` set and a CI runner
holding a Bedrock role, without editing `default-model` per machine or keeping divergent configs.

Be clear about what this choice is. Building a remote client performs no network I/O, so
selection answers **"am I configured for this"** and not **"is this endpoint up"**. If every
candidate is unreachable, the session fails at startup naming each one and why it was skipped.

Which endpoint is *working* is settled at runtime instead, by failover -- see
[Failover between candidates](#failover-between-candidates).

#### Failover between candidates

Selection picks a candidate before the session starts, which cannot know that a vendor will
rate-limit an hour later. So when an alias names more than one candidate, the order is also a
runtime fallback: a model call that fails against candidate one is retried against candidate two,
and outrig says so as it happens.

```text
[outrig] model opus-5-bedrock failed (HTTP 429 Too Many Requests); trying opus-5-anthropic
```

A move happens when a candidate's own retry loop has given up -- so everything under
[Transient failures](#transient-failures) is tried against that endpoint *first*, and failover is
what happens after. It also covers failures no retry would fix: a revoked key answers `401`, which
is final for that vendor but says nothing about the next one, so the chain tries it rather than
ending the session.

When every candidate has failed, what happens next depends on *why*. The message names each
candidate with its own reason either way:

* **At least one failed recoverably** -- a rate limit, an unreachable host, a response that could
  not be used -- and the **round** ends. In `outrig run`, if that was the round's first model call
  nothing was appended to the history, and sending the prompt again retries it; a later call keeps
  the tool calls the round already ran, and `continue` picks up from them (see
  [`outrig run`](../usage/run.md)). One vendor rate-limiting while another's key is revoked lands
  here too: the rate limit is the reason that can lift on its own, so it is worth waiting out.
* **Every one was terminal** -- a revoked key answering `401` at all three vendors, say -- and in
  `outrig run` the **session** ends, exactly as that failure ends it for a single model. No resend
  can satisfy a prompt whose credentials are refused everywhere, and advising one would loop
  forever. `outrig run-new` ends the round in both cases and keeps the session, its error saying
  whether another message could help.

Two properties worth knowing:

* **The whole chain is bounded by one `retry-budget-secs`, not one per candidate.** Three
  candidates at the ten-minute default is a half-hour wait against a total outage, most of it spent
  on endpoints already known to be down, so the budget is shared rather than repeated. The value
  is the one on the **first selectable candidate's** provider; `retry-budget-secs` on any
  later candidate's provider is not consulted. A chain spanning providers that disagree has no
  single right answer, and the head of a preference order is the defensible one -- so a `0` there
  disables retries for every candidate, and reordering the alias can change which budget governs.
* **Every model call starts again at the head of the list**, unless the alias says otherwise.
  The order is a preference, so one rate-limit window does not demote candidate one for the rest
  of the session. An alias whose head keeps failing pays for it on every call, though, which is
  what `selection = "sticky"` is for: see [Staying on a member](#staying-on-a-member).

A move happens *between* model calls, never around a whole round, so tool calls the round already
ran are not re-executed -- a round that fails on its fifth model call has already run the tool
calls from the first four, and those stay done.

The cost is that one reply can be half one model's work. That is why a move prints, why the banner
lists the fallbacks a session may reach before it starts, and why a
[subagent's transcript](subagents.md) records which models answered a round that left the first
candidate.

The history travels with the chain, with one exception: an Anthropic candidate is sent only the
reasoning Anthropic issued itself. It refuses anyone else's -- a local model's, or an OpenAI-style
endpoint's `reasoning_content` -- so the turns another candidate answered reach it as their text
and tool calls alone. A `responses` candidate is sent only reasoning that carries its
`encrypted_content`, which is what it issued; the same goes for it.

`outrig run-new` fails over the same way, with three differences. A call that moves is sent a
conversation chosen for the window of the model it moves to, since each model's `context-window`
is its own, so a smaller model is sent less. A candidate that refuses a call for what it carried
-- a reply ending in `content_filter` or `refusal`, or an HTTP 400 that names its content policy --
is first sent the call once more without the results it was refused for (see [Transient
failures](#transient-failures)), and only that failing too moves the call on. And when every
candidate has failed, the **round** ends whatever the reasons, keeping any Python it ran, and the
session goes on.

#### Staying on a member

An alias row may set `selection = "sticky"`, which `outrig run-new` honors and `outrig run`
ignores, saying so at startup. Each agent's calls then start at the member that last answered
one, rather than at the head:

```toml
[models.smart]
alias     = ["opus-5-bedrock", "opus-5-anthropic", "opus-5-azure"]
selection = "sticky"   # head, the default, or sticky
strikes   = 1          # sticky only; the default
```

A call moves on only when a member fails in a way the next member may not share, and how it
failed decides:

* **An outage** -- a server error, a refused or dropped connection, a timeout, a `200` with no
  reply that could be used -- moves the call once the member's retries are spent.
* **A rate limit** is retried against the member first, honoring `Retry-After`, within the retry
  budget. A budget spent so is a strike, and the call moves only on the `strikes`-th call in a
  row; before that it ends on the member, and the round is tried again there. An answer clears
  the strikes.
* **A call too large for the member's window** is passed over to the next member that holds it,
  as under `head`, and the agent's calls start where they did: the member did not fail.
* **A refused key** (`401`, `403`), **a reply the provider ended for its content**, and **any other
  failure** end the call on the member. Another member would not fix the content, and moving past
  a broken key would hide it for as long as the session lasts. The round ends; when an earlier
  member of the same call failed in a way that may lift, it is tried again, starting where the
  agent's calls start.

The member that answers a call that moved is where the agent's calls start from then on, and a
`model.selection.moved` event says so. When every member after it fails, a call goes on from the
head, so none is skipped; it never moves back toward the head any other way. The retry budget is
still the head's provider's, wherever a call starts.

Where calls start is each agent's own. A child launched on its parent's alias starts where its
parent's calls start, and moves on its own after. An exported conversation saves the member by
name in its continuation metadata, and an agent attached to it on a sticky alias starts there,
wherever that member now stands in the order -- or at the head, with a `model.selection.restored`
event saying it fell back, when no member has that name. An agent attached on an alias under
`head`, or on a model named directly, keeps what was saved without applying it.

## `[agents.<name>]`

An agent ties a model to a system preamble and (optionally) a default image. Agents are
optional: `outrig run` with neither `--agent` nor `default-agent` runs the model directly,
with no preamble and no agent-level knobs.

```toml
[agents.coding]
# model omitted -> falls back to top-level default-model
image       = "coding"
preamble    = "You are a careful coding assistant. Repo is at /workspace."
temperature = 0.2
tool-call-max = 300
tool-result-max = 1048576

[agents.review]
model    = "smart"      # explicit override of default-model
preamble = "You are a meticulous code reviewer. Be specific about line numbers."
```

`model` is optional. If set, it must reference one of the names you defined under
`[models.<name>]`; if omitted, the agent inherits the top-level `default-model` (typically
declared in `~/.outrig/config.toml`). `image` is optional too: if set, `outrig run --agent
<name>` defaults to that image-config. `preamble` is the system prompt the agent operates
under -- the place to encode role, scope, voice. It is optional as well: an agent with no
`preamble` runs with no system prompt.

`temperature` and `max-tokens` live on the agent because the same underlying model is often used
with different sampling for different tasks (e.g. low temperature for code, higher for
brainstorming). `max-tokens` may also be set on the model, which covers every agent pointed at
it; the agent's value wins where both are set. That matters for Anthropic models, whose API
requires a ceiling on every request -- see [Native Anthropic](#native-anthropic-style--messages).
`context-window` lives only on the model, because a window belongs to the model a provider
serves: it tells `outrig run-new` how much of a conversation one call can carry. See
[Remote-provider models](../reference/config.md#remote-provider-models).

`tool-call-max` also lives on the agent when a role needs longer tool loops. If unset, the agent
uses the top-level `tool-call-max`, then the compiled-in default of `50`. The max is per round,
so a follow-up prompt starts a fresh count while keeping conversation history.
`tool-result-max` works the same way for oversized MCP output: an agent can inherit the
top-level max or set its own byte max when a role regularly reads larger files or logs.

### `default-model` at the top level

Most users have one preferred model and reuse it across repos. Set it once globally:

```toml
# ~/.outrig/config.toml
default-model = "fast"
```

Now any agent that omits `model` picks it up automatically. Per-repo overrides still work --
write `default-model = "smart"` at the top of a repo config and that repo's agents fall back to
`"smart"` instead. Per-agent overrides still work too: `agents.<a>.model = "smart"` wins
over both defaults.

## Pointing at OpenAI-compatible endpoints

Anything that speaks the OpenAI Chat Completions wire format works as a `style = "chat-completions"`
provider:

```toml
[providers.together]
style    = "chat-completions"
base-url = "https://api.together.xyz/v1"
api-key  = "${TOGETHER_API_KEY}"

[providers.openrouter]
style    = "chat-completions"
base-url = "https://openrouter.ai/api/v1"
api-key  = "${OPENROUTER_API_KEY}"

[providers.local-ollama]
style    = "chat-completions"
base-url = "http://localhost:11434/v1"
api-key  = "${OLLAMA_API_KEY}"   # set to anything; some servers ignore the header
```

```toml
[models.tg-llama]
provider   = "together"
identifier = "meta-llama/Llama-3.3-70B-Instruct-Turbo"

[models.or-claude]
provider   = "openrouter"
identifier = "anthropic/claude-sonnet-4-6"
```

The agent loop is unchanged -- it's still tool calls in OpenAI's format, just routed somewhere
else.

Reasoning an endpoint returns beside its reply -- in `reasoning_content`, or OpenRouter's
`reasoning` -- goes back to it on that turn's assistant message in later requests. A turn that
produced nothing but reasoning, which the model ended on its own, stays in the conversation but
is left out of later requests, since a chat message needs text or a call; the prompts on either
side of it go as one user message, so the conversation keeps alternating between user and
assistant. One cut off at the output-token ceiling while reasoning fails the round instead, with
an error that names `max-tokens` as the remedy.

A gateway that requires the user's and the model's turns to alternate -- a Bedrock-backed Claude
behind an OpenAI-compatible gateway is known to -- refuses a request in which one role follows
itself. `outrig run` never sends one, since whole rounds alternate on their own; the shortened
conversation `outrig run-new` sends can, and every round then fails the same way until the pair
leaves it. Set `role-alternation = "strict"` on the provider's row, and `run-new` sends it a
conversation that alternates by construction, leaving out the turns that would not: a turn
promoted without the rest of its round, and a round that ended on tool results once the next
round opens. Promote whole rounds on such a provider. See
[`role-alternation`](../reference/config.md#style--chat-completions) for the key and
[`outrig run-new`](../reference/cli.md#outrig-run-new) for what is left out.

### Local models

A model running on your own machine is reached the same way: serve it with a local server that
speaks the OpenAI wire format, and point a `style = "chat-completions"` provider at its `localhost`
`base-url`, in your global config like any other provider. Start the model however that tool
wants -- note the tool-calling flags, which outrig's agent loop needs and none of these servers
turn on by default:

```sh
ollama serve                 # then: ollama pull qwen3:4b
# or: vllm serve Qwen/Qwen3-4B --enable-auto-tool-choice --tool-call-parser hermes
# or: llama-server -m ./qwen3-4b-q4.gguf --port 8080 --jinja
```

```toml
[providers.local]
style    = "chat-completions"
base-url = "http://127.0.0.1:11434/v1"   # Ollama's default; vLLM 8000, llama-server 8080
api-key  = "${OLLAMA_API_KEY}"           # see the note below

[models.local-fast]
provider   = "local"
identifier = "qwen3:4b"                  # whatever name the server serves it under
```

Three wrinkles worth knowing before you hit them:

- **The model must support tool calling.** outrig's loop needs the model to emit tool calls in
  the provider's native format, and not every local model does. Ollama's `phi3` has no `tools`
  capability and rejects outright a request that carries any; vLLM emits no tool calls at all
  without `--enable-auto-tool-choice --tool-call-parser <parser>`; `llama-server` needs
  `--jinja` to apply the template that produces them. Pick a tool-capable model (`qwen3`,
  `llama3.1`, `mistral-nemo`) and pass those flags -- see [Tool calling](#tool-calling) for the
  symptom and a one-shot test. A session with no MCP servers and subagents disabled sends no
  tools at all, so a model without the capability still answers plain prompts there; it just
  cannot run an agent.
- **`api-key` is still required**, and must still use the `"${VAR}"` form -- outrig refuses a
  literal. Local servers generally ignore the value, so export any non-empty placeholder
  (`export OLLAMA_API_KEY=unused`). An unset or empty variable makes the model unselectable,
  which is a deliberate rule and not a bug: see [API keys](#api-keys-are-env-var-only).
- **Device placement is the server's.** GPU selection, layer offload, and quantization are the
  server's own flags (`CUDA_VISIBLE_DEVICES`, `--n-gpu-layers`, and friends); outrig has no
  knob for any of them.

Given a tool-capable model, a local model is a model like any other: the tool loop, subagents,
the tool-call and tool-result limits, and aliases and failover all apply, including naming the
local model as one candidate of an alias beside a hosted one. What a local server does not give
you is isolation from the rest of the machine: each request is serialized and crosses a socket,
however briefly. outrig makes no claim that a question stays inside its own process.

**Coming from `style = "mistralrs"`.** outrig 0.2 could also run a model in its own process,
behind the `local-llm` build feature. That backend was removed in 0.3. A config that still sets
any of the six weight keys (`model-id`, `model-path`, `model-file`, `revision`, `context-length`,
`device`) or the top-level `model-cache-root` loads, with a warning for each, and a
`style = "mistralrs"` provider is set aside with a warning in the global config -- leaving its
models without one -- and refused anywhere else. Replace the bare provider and its weight-bearing
rows with the pair above, the provider in your global config even if the old one sat in a repo
config. The six keys have no
counterpart on purpose -- the server owns all of them, which is the point of the move.
`context-window` is not `context-length` renamed: it configures nothing on the server, and only
tells `outrig run-new` the limit the server already has. The
`[models.<name>]` key is yours: keep whatever the old row was called and every `model = ...`
reference to it keeps working. Only the row's contents change.

## Responses (`style = "responses"`)

OpenAI's Responses API is `POST {base-url}/responses`, authenticated with a bearer token.
OpenAI recommends it for new projects and some of its models need it to call tools; Ollama
(0.13.3 and later) and LM Studio (0.3.29 and later) serve it at `/v1/responses` as well. The
row takes the keys `chat-completions` does, and `base-url` is written the same way, with the
`/v1`: outrig appends `/responses`.

```toml
[providers.openai-responses]
style    = "responses"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"
```

Every call sends the whole conversation, cut to the model's allowance as for any style, with
`store: false`: the provider keeps nothing, and outrig never sets `previous_response_id` or
`conversation`, so a chain can move the same conversation to another provider. The system prompt
goes in `instructions`, and the call's output ceiling in `max_output_tokens`. Reasoning comes
back in the reply as items, and `store: false` means each is replayed with its
`encrypted_content`; a call sends only those. Hosted tools -- web search, file search, the code
interpreter, remote MCP -- are not used.

## Native Anthropic (`style = "messages"`)

`style = "messages"` talks to Anthropic's own Messages API rather than to an
OpenAI-compatible translation of it. Requests go to `{base-url}/v1/messages` and carry the
`x-api-key` header; tools are advertised in Anthropic's `input_schema` shape, the model
answers with `tool_use` blocks, and outrig sends each result back as a `tool_result` block.
The deprecated `style = "anthropic"` is still read as `"messages"`, with a warning.

```toml
[providers.anthropic]
style    = "messages"
base-url = "https://api.anthropic.com"
api-key  = "${ANTHROPIC_API_KEY}"

[models.sonnet]
provider   = "anthropic"
identifier = "claude-sonnet-4-6"
max-tokens = 16384
```

`base-url` is the API root; outrig appends `/v1/messages` itself. Both this endpoint and an
OpenAI-compatible bridge to Claude (the `openrouter` provider above, with an
`anthropic/claude-*` identifier) work, and they are genuinely different paths: the bridge
translates to and from chat-completions on someone else's server, while this one is the
native protocol end to end. Prefer the native style when you hold an Anthropic key. A gateway
that answers both for its Claude models stays one provider: set `style = "messages"` on those
models (see [A model's own `style`](#a-models-own-style)).

The one thing it asks of you is `max-tokens`. The Messages API requires an output-token
ceiling on every request, so outrig always sends one: yours if you set it on the model
(covering every agent that uses it) or on the agent, otherwise the published ceiling for a
Claude identifier it recognizes, otherwise a fallback of 32768. That last case -- an older
model, a proxy's own naming, or simply a model newer than the pinned rig release -- says so
once on stderr rather than picking a number quietly. Where outrig knows the published
ceiling, it is a cap as well as a default: a larger value of your own is lowered to it,
because the API refuses an over-ceiling request outright. See
[`max-tokens` in the config reference](../reference/config.md#anthropic-models) for the
tiers in full.

Prefer setting the ceiling yourself. The fallback keeps a first run working; it does not
know your model. It errs high deliberately, because a model whose real limit is lower
rejects the request and names that limit, whereas a ceiling set too low truncates replies
mid-sentence with nothing logged.

`outrig run-new` and the library loop ask Anthropic to cache the prompt on every request. One
marker at the top level of the request moves to its end, so between history cuts a call reads
back what the call before it wrote and pays full price for only its newest turn. `outrig run`
asks too, with a marker on the last message block instead of at the top level. Two more, on the
last tool definition and the last block of the system prompt, keep the part every call shares
cached whatever happens to the conversation after it. The cache lasts five minutes from its last
use, so a pause longer than that starts the next call cold. A write costs 1.25 times plain
input, and a read a tenth of it or less. A prompt shorter than the model's minimum, between 512
and 4,096 tokens depending on the model, is sent uncached, and Anthropic reports no error.
`model.attempt` records what a request read and wrote as `cached_input_tokens` and
`cache_creation_input_tokens`; see
[Integration audit](../reference/events.md#integration-audit). No setting turns it off, so an
endpoint at `base-url` that refuses a top-level `cache_control` answers `400` to every call
from `run-new` or the library loop.

A full history in `run-new` and the library loop is cut in steps and only grows between cuts.
After a cut changes the conversation prefix, the next call writes that prefix again; the tool
and system breakpoints still cover the unchanged static prefix.

Claude Opus 5.5, Sonnet 5.5 and Fable 5.1 bind each thinking block to everything sent before it,
and an account created on or after 2026-08-31 gets a `400` for a call that sends one back after
that changed -- as a cut of a full history, a round's window moving on, or a promotion does. So
`run-new` and the library loop leave out the thinking of the first turn whose earlier context
changed, and of every turn after it, for good; the thinking before it, and of every turn produced
since, still goes. Each request also asks the API to drop any block that is stale all the same,
as a backstop: `"thinking": {"type": "adaptive", "block_binding": {"prefix_mismatch_behavior":
"drop_block"}}`, under the `thinking-binding-controls-2026-08-01` beta header. That sets thinking
to `adaptive` explicitly, which turns it on for a model that runs without it unless asked, such
as Claude Opus 4.8. A model or endpoint that refuses it -- Claude Haiku 4.5, or an endpoint at
`base-url` that does not know the beta -- is sent the call again without the field or the
header, and every later call to it goes without, with a warning on stderr.

Everything else is shared with the other remote styles: `request-timeout-secs`,
`retry-budget-secs`, `role-alternation`, tool-call limits, tool-result truncation, conversation
history, and subagents all behave identically. Model calls are non-streaming, as for
`chat-completions`.

## Transient failures

A rate limit is not a bug, and neither is a gateway that briefly falls over. Both are
routine on a shared endpoint, so outrig treats them as a wait rather than a failure.

An LLM call that comes back `408`, `425`, `429`, or a `5xx` -- or that answers and then
stops, timing out or losing its connection mid-request -- is retried until it succeeds or
the retry budget runs out. The budget is `retry-budget-secs` on the provider, falling back
to the top-level value and then to ten minutes. Everything else, including the rest of the
`4xx` family, is final on the first try: a `401` will not become a `200` on the second
attempt. So is a redirect: outrig follows none, so neither your key nor the conversation reaches
the address it names. And so is a call the HTTP client refuses to make, such as one to a URL it
cannot send to, because each replay is refused the same way.

A call that never reaches the endpoint at all is retried on a much shorter leash. A refused
connection, an unresolvable host, or a TLS mismatch usually means the address is wrong
rather than busy, and a wrong address does not come right in ten minutes -- so while no
attempt has got bytes back, the loop is bounded by 30 seconds instead. That is still long
enough to ride out a gateway that is restarting, which is the case worth waiting for. The
short bound is fixed and not configurable, unlike `retry-budget-secs`; it is a property of
how long a restart takes rather than a preference. Setting `retry-budget-secs` below it, or
to `0`, still wins: the loop always takes whichever bound is shorter.

Getting connected is bounded on its own, at ten seconds per attempt, which is what makes
that leash real. A host that answers a connection attempt with silence rather than a refusal
-- a firewall dropping packets, say -- would otherwise hold one attempt open for the whole
`request-timeout-secs` and reach the short bound only afterwards. Note what this does *not*
bound: once connected, waiting for the response is `request-timeout-secs`' business and
nothing else's, because a non-streaming completion answers only when the model has finished,
so a long wait for the first byte is what a long reasoning reply looks like from outside.

Both budgets bound the *retrying* and not an attempt already in flight, which is the same
rule `retry-budget-secs` has always followed. An attempt is never cancelled by the clock
running out; the loop simply declines to start another. So an address that never answers is
settled in about 30 seconds and at worst 40 -- the bound, plus one last connection attempt
that had already begun. A `retry-budget-secs` shorter than ten seconds does not shorten the
connection cap either; it just buys no retries.

The distinction is per request, not per round, and it latches: once a call has produced a
response, the full budget applies for the rest of that request. A call that connects, gets
a `503`, and then cannot reconnect for its retry is a provider having a bad minute -- not an
address that was never right -- and it keeps the full budget. The practical effect of the
split is that a typo in `base-url`'s host ends the round in seconds, naming the connection
failure, rather than after ten minutes of retry lines. A `base-url` that is not an `http://`
or `https://` URL does not get that far: the config is refused when it loads, naming the key.

When the server says how long to wait, outrig waits that long. This is the reason the retry
lives in outrig's own HTTP client rather than around the model call: a `Retry-After` header
is gone by the time a failure has become a provider error, and a rate limiter's own number is
better than any curve we could guess. Absent one, the wait is exponential backoff from a
second, doubling to a 30-second ceiling and jittered so that several agents sharing an
endpoint do not all come back at the same instant.

A provider can also fail while appearing to succeed: a `200 OK` whose body carries no usable
content. There is nothing for outrig to say and nothing to act on, so that response is
retried too -- twice, then given up on. This retry cannot live in the HTTP client, which sees
a `200` and calls it a success; it wraps the model call instead. It shares the full budget,
so `retry-budget-secs = 0` switches off both layers -- and the short connect bound never
applies here, since a `200 OK` is by definition an endpoint that answered. It is capped by
that count as well: an unusable response comes back in milliseconds, so the budget alone
would spend ten minutes on dozens of tries where a hiccup wants two.

One empty reply is not a failure. When the provider says the model stopped of its own accord --
a finish reason of `stop` (OpenAI-style) or `end_turn` (Anthropic) -- a reply with nothing in it
is a model with nothing to add, most often right after the agent sent the user a message. It is
not retried: the round ends with an empty reply and no error, keeps the Python it ran, and adds
nothing to the conversation for the empty turn. A reply that is empty because it was cut short,
such as `length`, is still retried and then fails the round. A reply the provider ended with
`content_filter` or `refusal` is also a failure, even with reasoning or the start of an answer in
it: the provider ended it, not the model, so it is no turn the model finished, and it is left out
of the conversation. The legacy loop retries these refusals too; `run-new` does not resend the
same request for them, as described below.
The event log's `model.attempt` records the finish reason either way, and the error of a reply
OutRig could not use leads with it -- `finish reason content_filter: ...` -- in each retry line,
each move to the next model, and the round's failure.

`outrig run-new` does one more thing with a reply the provider ended because it refused what the
call carried, with `content_filter` or `refusal`. It does not retry the same request: the call is
sent once more, with a note in place of each result of the turn it answers -- the one thing that
call carried no earlier one had. The note says why, and that the results are whole in
`runtime.history`, so the model neither works blind nor runs the same code again to see them. If
that call is answered, every later call is sent the note in their place too; otherwise nothing is
left out, and the round fails naming the finish reason. Without this, every later call would carry
the refused result and could be refused the same way.

Some providers refuse the request itself instead, with an HTTP 400 whose error `code` is
`content_filter`, `content_policy_violation` or `cyber_policy`. `run-new` treats that the same way,
with the code as the finish reason. It finds the provider's code where LiteLLM keeps it, and takes
any error LiteLLM calls a `ContentPolicyViolationError` as one.

Both retries happen beneath a single model call, which is what keeps them safe. A round is a
model -> tool -> model loop, and retrying the *round* would re-run container tool calls that
already happened. Tools run between model calls, never inside one, so replaying either an
HTTP request or a model call replays exactly that and nothing observable.

In `outrig run`, every line above is printed by a layer beneath the agent, so when the call
belongs to a subagent it carries that subagent's label, in the column its tool-call traces use:

```text
[outrig]   [audit] model opus-5-bedrock failed (HTTP 429 Too Many Requests); trying opus-5-anthropic
```

Without it a fan-out's retries and chain moves arrive among the parent's traces naming no one.
The primary agent's lines are unlabeled, as they have always been.

If the budget or the attempts do run out, the round ends and the REPL prompts again. The
conversation keeps the tool calls the round had already run, with their results, and is
otherwise untouched -- see [`outrig run`](../usage/run.md). The session, and its containers,
stay up.

## Other Rig provider styles

> **TODO: Incomplete** -- v0 wires `"chat-completions"`, `"responses"`, and `"messages"`. The
> other styles Rig ships adapters for (Cohere, Gemini, and friends) are not exposed yet, and
> neither are the Anthropic-specific extras -- citations and configurable API versions.

## Tool calling

outrig's agent loop relies on the model emitting tool calls in the provider's native format
(e.g. OpenAI's `tool_calls` field). Models that don't support tool calling won't work -- the
agent will appear to "see" tools in its prompt but never invoke them.

If you're using an OpenAI-compatible endpoint, verify the underlying model supports
tool/function calling before pointing outrig at it. A quick test: run a one-shot prompt asking
the model to "list files in /workspace" and watch for `[outrig] tool call: fs__list_directory(...)`
on stderr. No tool-call line means no tool calling.

## API keys are env-var-only

`api-key = "${VAR}"` is the **only** accepted form for the API key. outrig refuses any other
value -- a literal key, a missing `${...}` wrapper, anything. A repo config holding one fails to
load; in the global config the provider holding one is left out, with a warning that names the
provider but not the value. Either way the value is never sent. This guarantees:

- No config file holds key material, so none of them can leak it.
- Keys never end up in `outrig logs` output, in tracing diagnostics, or in session metadata on
  disk.
- Rotating a key is a shell change, not a file edit.

The reference is resolved on the machine running outrig, and the provider's `base-url` says
where the result is sent. That pairing is the operator's to make, so a provider that carries an
`api-key` may be declared only in the global config: a committed `.agents/outrig/config.toml`
cannot name your key, and so cannot redirect it. (The repo file sits inside the read-write
workspace, where the agent could edit it for the next session.)

Different shells (different accounts, different rate limits) just point `api-key` at different
env-var names:

```toml
[providers.cheap]
style    = "chat-completions"
base-url = "https://api.together.xyz/v1"
api-key  = "${TOGETHER_API_KEY}"

[providers.expensive]
style    = "responses"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"
```

## Where things live: global vs repo

| Layer                 | Global (`~/.outrig/config.toml`) | Repo (`.agents/outrig/config.toml`) |
|-----------------------|----------------------------------|-------------------------------------|
| `[providers.<name>]`  | home for every provider          | not allowed                         |
| `[models.<name>]`     | typical home (reused names)      | allowed for repo-specific models    |
| `[agents.<name>]`     | rare                             | typical home                        |
| `[workspace]`         | rare (machine-wide paths)        | typical home                        |
| `[images.<name>]`     | rare (reused across repos)       | typical home                        |
| `default-model`       | typical home                     | optional override                   |
| `default-agent`       | rare                             | optional                            |
| `default-image`       | rare                             | required for `outrig run`           |

If a name is defined in both, the repo wins -- override by redefining. Providers are the one
map with a repo-side restriction: every provider carries an `api-key`, so a provider is always
the global file's, `base-url` included, and a repo `[models.<name>]` names it. A repo config
that declares a provider is rejected at load. A repo model may set its own `style`: whatever the
style, the key goes only to the global provider's `base-url`.

`[workspace]` is the one block that does not merge by name. Its `host-path` and `container-path`
merge per key, so a global `container-path` stays in effect until a repo declares its own, and
`workspace.mounts` from both files are appended rather than replaced -- global entries first. A
relative path in either file resolves against the directory of the file that declared it. See
[Reference -> Config](../reference/config.md#resolution-which-file-wins).

## See also

- [Quickstart](../quickstart.md) -- shows `outrig init` writing the repo config and
  invoking `outrig config init` for the global one.
- [Reference -> Config](../reference/config.md) -- every key in `[providers]`, `[models]`,
  `[agents]`.
- [Rig documentation](https://docs.rs/rig-core) -- what each provider style Rig ships supports.
