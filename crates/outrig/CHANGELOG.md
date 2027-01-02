# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

- Record per-step elapsed times in `continuation.resumed` and report their sum in the session
  assessment as `last_restoration`. Fresh sessions have no measurement (#771).

- Keep owned mount snapshots valid after covered writers delete or replace selected roots, while
  retaining mounted-source and container-view checks. Route direct selections without opening
  them before writer holds, index snapshot validation and honor cancellation during hashing, and
  transport Python capture bytes as bounded base64 off the owner loops (#770).

- Add Rust and Python owner capture adapters per mount, with explicit snapshot guarantees and
  exact writer coverage. Save/sleep capture each selected mount once, validate owned snapshot
  trees, and record guarantees separately from quiescence. Uncovered writers and unfinished
  calls retain their existing refusal/degradation rules (#770).

- Name Rust impl symbols for their implementing type, not the trait or namespace. Follow
  qualified and absolute paths, ignore nested `for` binders and where clauses, and retain
  full type selections for reference, array, tuple, and function-pointer targets (#688).

- Keep complete Rust const/static initializer spans through the outer semicolon in `outrig.code`.
  Balance leading impl generics before selecting a symbol name, and skip the optional `mut`
  qualifier on statics, including declarations whose names appear on later lines (#688).

- Keep Rust const-generic braces out of `outrig.code` body detection. Search invalid UTF-8
  through the same replacement-text matcher across backends, make bytes-path continuations
  reopenable, and escape filename controls without altering returned paths (#688).

- Recognize Rust raw byte and C strings and multiline Markdown setext headings in `outrig.code`.
  Align CRLF search anchors across backends, validate regexes on empty selections, preserve
  non-UTF-8 path identities while escaping their display, and show all symbols when their
  rows and footer fit the byte budget (#688).

- Keep `outrig.code` views within UTF-8 byte budgets and return only displayed lines from
  `block`. Share file selection and binary detection between search backends. Correct Rust
  signature and nested-comment scanning, TOML comment handling, and Markdown setext headings
  after fenced code (#688).

- Add `outrig.code` for bounded, line-numbered file ranges, searches, enclosing definitions, and
  lexical symbols, with lazy source spans and ripgrep or pure-Python search backends (#688).

- End accepted work rounds before assigning queued submissions, without a trailing model request.
  Attribute persistent-call and skill-invocation usage at attempt dispatch and wait for in-flight
  usage before publishing their final totals. Refresh the generated Python API reference (#687).

- Add `@outrig.agent(persistent=True)` for calls that reuse one child, its namespace, and history.
  Calls serialize on the existing submission queue; `await fn.release()` or `async with fn`
  releases the child explicitly, while failed or cancelled calls leave it resident (#687).

- Add checked, non-creating lookup of the temporary session root so callers can inspect an
  absent store without write access to its parent (#639).

- Reject dataclass names that would overwrite `runtime` or `asyncio` in a child, as well as
  keywords, dunder names, and invalid identifiers. Submissions, request channels, and agent
  declarations report the offending class before sending anything (#664). Prefix generated request
  class names beginning with `__` with `Agent`, retaining collision checks so private agent classes
  remain usable.

- Refuse unsafe temporary session roots and symlinked, non-regular, or foreign-owned event
  and network logs. Create fallback roots and allocated session directories privately; never
  repair a foreign-owned or group/other-writable fallback (#639).

- Fix the resource service's musl procfs check, bootstrap cancellation, union directory shadowing,
  and stale directory handles. Keep source validation and final descriptor closes outside the
  serving lock, and persist explicitly bounded oversized refusals without disabling a healthy audit.

- Add an explicitly launched, audited read-only resource service with pinned source transfer,
  bounded union state, generation revocation, and namespace health probes. Ordinary resource
  launches remain refused pending lifecycle/recovery integration.

- Close resource-admission gaps around protected nested filesystems and owner-supplied MCP
  sidecars. Inspect regular-file mountpoints without admitting them as source roots, reserve
  binding-aware workspace destinations, and stamp relative repository loads with absolute origins.

- Define read-only resource declarations, global-only agent source policy, sidecar visibility,
  and library-owned descriptor admission/catalog contracts (#1173). Launches fail explicitly
  until the serving runtime lands; `run`, `run-legacy` and `mcp` permanently refuse resources
  before image/container work, naming the declaring file. Policy alone does not block launch.

- Keep offline primary-view sidecars working when Podman omits `/etc/resolv.conf` under
  `netns = "none"`. Check source and destination absence independently: leave a missing primary
  destination absent even if the sidecar supplies a resolver, or privately mask an existing
  primary resolver when the sidecar has none. Never import the primary's DNS configuration or
  create mount points in its filesystem (#491).

- Preserve a primary-view sidecar's own resolver in its private mount namespace, including
  when it overrides an intercepted session to Default mode. Keep the primary's resolver
  unchanged, and preserve the sidecar's loopback listener when it is intercepted (#491).

- Add library-only per-sidecar network policies with `SidecarSpec::with_network_filter` and
  `with_network_mode` (#491). Unset sidecars inherit the session policy; explicit Default or
  Audit replaces it. Interception starts lazily for the first container that needs it, including
  a sidecar added to a Default-mode session. Policies and DNS bindings are per attachment; the
  audit log stays shared and container-attributed. Filtered sidecars are held until attachment,
  before their entrypoint runs. Store overrides indirectly to keep sidecar placements compact
  without changing `McpPlacement::Sidecar(SidecarSpec)`. TOML policy ownership is unchanged.

- Keep optional NFLOG auditing from blocking network enforcement when the kernel lacks the
  independent nftables log expression. Validate support without publishing a table, count
  observations lost to a stalled audit writer without blocking packet reception, and distinguish
  UDP-Lite and DCCP flows by their ports (#419).

- Record non-redirected UDP, ICMP, and other IP flows in `network.jsonl` via NFLOG (#419),
  including deny-default drops and allow-default/audit traffic. Records use the attachment's
  DNS bindings and bounded five-second idle deduplication. Kernels without NFLOG retain the
  existing filtering behavior and warn about the audit gap; UDP policy mediation is unchanged.

- **rmcp 3.17.0 or newer is required**, up from 3.4.1. rmcp is public here through
  `mcp_proxy::ProxyServer`. It holds servers and clients closer to the protocol:
  - A server that answers `initialize` with a protocol revision rmcp does not know fails to start,
    where the client used to go on with it.
  - A message with both a `result` and an `error` is dropped, an `error` of `null` included, which
    JSON-RPC forbids beside a result. A server that writes one in every answer fails to start, as
    one that does not answer `initialize`.
  - A `tools/call` result of `_meta` and nothing else is an unexpected response, and no longer an
    empty result.
  - `ProxyServer` sends `ttlMs` and `cacheScope` only to a client speaking `2026-07-28` or later. A
    client on an older revision, whose structured content must be an object, is sent any other as
    text, and no `outputSchema` for it.
  - `ProxyServer` refuses a `tools/call` whose `arguments` is `null`. Left out, it still means none.

- Add a Rust embedding guide covering root construction, facilities, channels, stop/roster reads
  and continuation. Share its root example with the compiled README, separate continuation and
  service concepts from the runtime page, and document owner API declarations versus config keys.
  Clarify checkpoint protection, preparation bypass, event evidence and the CLI resume path.

- Session progress distinguishes the primary's container creation/start call from the broader
  container setup step. `ContainerStarting` and `ContainerStartEnded` bracket that call, including
  failure, so slow-start diagnostics exclude preparation, interception, inspection, and bootstrap
  (#284).

- Preserve sidecar declaration intent through TOML and JSON serialization, including
  explicit empty/default overrides. Add a local-image probe that distinguishes absence
  from operational engine failures.

- Add standalone `[sidecar]` metadata and project-backed `ImageConfig` construction.
  Image labels may supply workspace access and arguments, never mounts, view, or security (#291).

- Warn when a primary-view sidecar image or its actual ELF payload differs from the embedded
  launcher's architecture, naming both before loader or library errors. Also diagnose a primary
  image that differs from embedded Python. Matching architectures stay quiet, and emulated
  payloads are not refused or forced to a different platform (#285). Restrict the logged image
  inspection to architecture and config so history containing resolved build arguments does not
  reach verbose stderr or the session transcript.

- Use a static `outrig-pause` keepalive for primary and exec-stdio images without an
  `ENTRYPOINT`, so they need no `sleep` binary (#289). Preserve setup entrypoints and the
  no-musl `sleep infinity` fallback. The helper exits on SIGTERM under Podman’s reaping init.
  Create its host directory with mode `0700` even under a shared-group umask, and fall back
  to the image's sleep if `/tmp` is noexec or helper staging fails (including full or unwritable
  storage). Check the soft file-size limit before writing so an undersized `RLIMIT_FSIZE`
  selects the fallback instead of terminating the embedding process with `SIGXFSZ`. Keep
  image-inspection and mount-validation errors fatal. Read entrypoint policy and image ID
  together and launch that immutable ID so a concurrent retag cannot bypass a setup wrapper.

- Classify every event payload field and project subscriptions by audience. `subscribe()` and
  host `Session.events()` default to embedder; `subscribe_as(Audience::Operator)` and
  `outrig.Session(audience="operator")` opt into host evidence. `subscribe_with` takes capacity,
  audience and an optional kinds filter; excluded kinds never count as missed. Withheld fields
  keep their absent shape and are named by `Event::redacted` / `data.redacted`. The operator's
  file keeps its unredacted payloads. Projection never scrubs content or changes the owner's
  shutdown report.

- Correlate submissions with their provider tool-call ids in `exec.submitted.call` and
  `exec.refused.call`; refusals now record `source` too. Child `round.started.requests` names
  the requests it opened on, and `message.received.execid` records the interpreter's claimed
  receiving execution. The session renderer prefers exact call ids, labels source-text and
  interpreter-claim joins, and shows refused source.
- Carry an owner's opaque durable task identity with `SessionBuilder::task` and
  `outrig.Session(task=...)`, bounded to 256 UTF-8 bytes. `session.producer.task` and the
  producer value expose it (or `null`), and the renderer shows it in session facts. Session-local
  ids remain separate. The event reference documents each id's provenance, the three meanings
  of attempt, and the rule for new event families.

- Open every session's stream with `session.producer`, naming OutRig's crate version and the
  payload schema (`harness::event::SCHEMA`). `Session::producer()` and a host program's frozen
  `session.producer` expose the same facts without reading events. The renderer shows these facts,
  record ids and compatibility notices, with unknown event detail bounded to 4 KiB.

- Give open work explicit continuation-cut dispositions. Sleep suspends durable external requests
  before closing, preserves unread user deliveries and uncollected accepted replies, and releases
  idle or limit-reached children while retaining their histories as records. Resume reattaches
  durable request identities without reposting work. `SessionSuspended` and `RootError::Suspended`
  distinguish these terminal ends from closing; degraded cuts retain uncertain call receipts.
  Suspension and release remain effective if staging or publication fails.

- Resume checkpoints in fresh sessions with imported history, selected files/data and an explicit
  reconciliation notice. Keep differing workspace files by default, use the owner's current trusted
  application code, and bind resources afresh rather than replaying saved executions.

- The `host-exec` plugin exposes an allowlisted, bounded host subprocess interface as `host_exec`.
  Repository allowlist changes require fresh binding approval; stdin is redacted from hosted call
  previews. Granting a program grants its full host authority.

- External channels refuse JSON keys containing lone Unicode surrogates before sending, including
  nested and dataclass keys; rejected replies can be retried without losing their request.

- Global `[mcp.<name>]` servers now join configured `run-new` sessions, including those using
  repository images. Image servers shadow them; global URL entries require no approval.


The container facade keeps the surface 0.2.1 published. Its items -- `Outrig::launch` and the
calls on it, `image`'s functions, `LaunchSpec` and the types it takes -- keep their signatures and
behavior on `version/0.3.x` until the first application to embed `harness` has retired the engine
it runs over them, with a change announced here before it lands and a removal deprecated at least
one tagged release first. A facade's container and a `harness::Session` run in one process
without touching each other, from one ensured image. [The container facade beside
`harness`](README.md#the-container-facade-beside-harness) lists the items and says how.
`outrig::process` is private, as it was in 0.2.1; `outrig::Transcript`, which it defines, and
`OutrigError::Process` are unchanged, and nothing re-exports the module.

### Fixed

- A provider's content-policy refusal sent as an HTTP 400, such as OpenAI's `cyber_policy`, is
  handled as a reply ended with `content_filter` is: the call is sent once more without the latest
  turn's results, its class is `content-policy`, and `model.attempt` records the code as its
  `finish_reason`. The round used to fail at once, saying to start a new session, though the
  session could go on (#1208).

- Retain newly resolved backend recovery references through restored-request completion and holder
  release, including resolutions that finish after local termination. Release checkpoints no longer
  revert to the original save's obsolete or missing ticket.

- Prevent restored-result release, close and notification races from stranding checkpoint
  obligations. Preserve an already-accepted outcome when its holder is released, record explicit
  local release dispositions, and keep closed restored work from reopening during attachment.
- Maintain channel receipt prefixes incrementally and index restoration/reconciliation lookups,
  avoiding quadratic work as acknowledged delivery history grows.

- Preserve sparse external-channel progress across redelivery and repeated checkpoints. Refuse
  cuts with unobserved restored results or pending required root history, and return a retryable
  not-ready error for settlements before the fresh holder installs its handles.
- Keep resumed round instructions and announcements alongside the reset, including retained-state
  shaping, and carry historical unfinished-call warnings through later saves.
- Write checkpoint ancestry as a flat JSON array so repeated continuations do not exceed JSON
  nesting limits. Existing nested checkpoints remain readable; older readers cannot read newly
  written nonempty ancestry. The linked Rust checkpoint fields are unchanged.

- Keep archived plan endings available to correct older projections exposed by later history
  windows, without rewriting earlier request prefixes. Accept owning-kernel plan writes during
  root construction and publish their staged projection before the first model call. Order
  terminal-item detail across lists by agent-wide writes rather than list-local revisions (#1110).

### Added

- Every model call carries the owning agent's active TODO lists under retained key
  `planner/lists`, published atomically with accepted plan writes. A deterministic projection
  drops optional detail toward a soft 2 KiB target with explicit omission counts; active/blocked
  declarations stay whole, even above the target. Archiving the last active list ends the block.
  Oversized mandatory plans can exceed a model's window and produce a named prompt-overflow
  diagnostic rather than silently losing intent (#1110).

- `Session::reader()` returns a cloneable `SessionReader` for roster and plan reads while a
  round runs. Its execution snapshots include occupied slots and an allocation watermark for
  recovering execution boundaries after event loss. Plan snapshots retain launch names after
  release (#1112).

- Agents record TODO lists through `runtime.plans`, with awaited, host-acknowledged create,
  add, update, remove, and archive operations. Items have stable ids, statuses, acceptance
  criteria, and inert expected/reported outputs. Bounded per-agent records retain archived
  lists and released agents' lists; reads use immutable acknowledged snapshots. Child agents
  start empty (#1109).
- Parents read `child.plans` and agent-class instances' `.plans` synchronously from the child's
  acknowledged interpreter copy, without a message or round, including after release. Rust owners
  read `Session::plans()` / `Session::plan(agent)` from the host record. Each accepted write emits
  `plan.changed` with the whole bounded list; shutdown reports include final per-list revisions
  and item counts. Declared item statuses stay separate from observed lifecycle (#1111).

- Host producers can retain bounded, agent-local state beside history. Calls carry each accepted
  revision through cuts and candidate changes without rewriting earlier request prefixes;
  `model.call` manifests and conversation exports record instance positions and revisions.
  Oversized publications are refused atomically, and prompt overflow names the retained keys.
  Retained-state rounds bound oversized opening announcements with an explicit notice, reserving
  recovery room even in the minimum supported window; no-block openings are unchanged.

- `Session::save` coordinates a reversible round-boundary pause, writer checks, selected-byte
  capture and immutable package staging through an owner-supplied `Storage` trait. Python owners
  pass `storage=` to `outrig.Session` and use `save` and `read_package` over the same protocol.
  Clean cuts refuse unproven writers and open work; degraded cuts explicitly name uncertainty.
  The terminal close still supersedes a pause and never reopens. Staging is not publication.

- Agents explicitly select recovery files and copied data through
  `runtime.continuation.designate`, `withdraw`, and `designated`, shared session-wide with
  attribution. `Session::prepare` opens recorded, request-exempt preparation rounds, distinguishing
  sleep from a save that leaves the interpreter running. Saves review selections by default;
  owners can explicitly reuse a standing selection. Paths are restricted to user mounts,
  unsupported data is refused atomically, and `continuation.designated` reports selections and
  refusals with explicit diagnostic-overflow counts. Data refuses integers outside the exact
  i64/u64 range, excessive JSON nesting and surrogate code points rather than rounding,
  replacing or stranding a call. Stopped rounds do not count as completed reviews, and failed
  root construction retires queued preparation. Launch and selection use the same resolved
  mount sources and folded destinations; ambiguous symlink/parent spellings are refused.
  Selection mutations do not count as completed reviews: explicit reuse needs an unchanged,
  successfully reviewed selection. Concurrent changes require a participating agent to receive
  their revision in foreground review code; late, background and unacknowledged reads do not
  certify a newer state. Preparation summaries are bounded, and mount-source pins
  plus container observations refuse mappings after source replacement or retargeting.
  This prepares state only; capture, storage and resume are not implemented yet.

- **Assess a session before deciding whether to interrupt it.** `Session::assess` returns a
  stamped roster and bounded reads of loop tasks, channel counts, child requests, in-flight
  executions and hosted/MCP calls, and known writers; a blocked loop is timed out rather than
  guessed at. The Python owner can call `await session.assess(...)` for the same facts. An
  optional `outrig.Agent.assess` hook supplies application context, and `consult` spends one
  advisory model round on the primary or each root without preparing or saving anything.
  Consultation rounds do not advance the request-warning baseline or count as attempts on a
  child's requests. Closing admission returns unread facts as unavailable and discards advice
  while a consultation already opened runs on.


- **An alias's calls can stay on the member that answered.** `selection = "sticky"` on a
  `[models.<name>]` alias row (`config::Selection`, `Model::selection`; `head` stays the default)
  starts each agent's model calls at the member that last answered one rather than at the head.
  A call moves on only for a failure the next member may not share -- an outage, a call too large
  for the member, or a rate limit that outlasted the retry budget on `strikes` calls in a row
  (`Model::strikes`, default 1) -- and ends on the member for a refused key, a reply refused for
  its content, or anything else; it goes on from the head past the last member, and the member
  that answers is where the agent's calls start from then on. Each failure has a
  `harness::FailureClass`: `model.failover` gains `class`, and the stop read's `Unavailable` and
  `Failed` carry it as `class` beside the request's text, now `error`. Where calls start is each
  agent's: a child launched on its parent's alias starts at its parent's member, `Session::model()`
  and the roster's new `AgentRow::member` name it, and `model.selection.moved` records each move.
  An export saves it as `Continuation::selection` (`history::ModelSelection`: `alias`, `member`,
  `order`, `policy`), and an agent attached to it on a sticky alias starts at the member of that
  name, or the head when none has it; `model.selection.restored` says which. `selection` or
  `strikes` on a provider row, `strikes` on an alias that is not sticky, and `strikes = 0` fail
  the load. `outrig run` ignores the key and says so.

- `[plugins.github]` gives `run-new` agents a synchronous GitHub API client on the host,
  using `GH_TOKEN`, `GITHUB_TOKEN`, or `gh auth token`. It supports `GH_HOST`, describes the
  workspace's origin repository, pins pure-Python dependencies, and wraps endpoint operations
  so credentials and HTTP request objects cannot be read through the binding. Missing credentials
  fail startup with setup instructions (#936).

- `[plugins.<name>]` enables a built-in binding recipe, lowered with its config source into the
  ordinary binding approval and execution path. Unknown names and options fail at load; plugins
  cannot shadow hand-written or embedder bindings. `plugins::binding` and `plugins::names` expose
  the registry to embedders. The registry was introduced in #934.

- `[host] python` and `run-new --python` accept bare names such as `python3`, searched on the
  host's `PATH`. Slash-bearing values retain their explicit-path rules and venv symlinks;
  bindings reuse one resolved executable for their version probe, pip and factory process.

- Factory bindings honor global `[host] python`, with the host program's CPython 3.12/3.13
  version check. Its pip installs wheels including compiled dependencies into interpreter-keyed
  caches. All such installs remain host-only, even pure sets; binding descriptions explain how
  to catch unavailable library exceptions as `rpyc.core.vinegar.GenericException`. The static
  interpreter and pure-only default are unchanged (#935).

- `run-new --python <path>` and global `[host] python` select a host program's interpreter,
  including a virtual environment with compiled libraries. CPython >=3.12,<3.14 is checked before
  the script runs. The default static payload, agent interpreter and factory bindings are
  unchanged (#862).

- **An agent's conversation outlives its session.** `harness::history::Conversation` is one
  agent's conversation in a versioned form of OutRig's own, serialized as JSON with no type of the
  provider library in it: its turns under their ids, each message a role and its parts -- text,
  tool calls and results, and opaque parts typed by the provider style and kind that made them
  (signed, redacted, unsigned and encrypted reasoning, a provider's own items) with their
  provenance -- its promotions, what each of its model calls was sent, its usage, and its
  count of model requests. `Session::export_history(agent)` returns it once nothing of the agent
  runs, refused with the new `SessionError::Busy` naming the round or the execution that does.
  `SessionBuilder::history` attaches one to the primary and `ConstructSpec::history` to a root,
  checked before anything starts (`SessionError::History`, `history::ImportError`, naming the
  version, or the turn and field): the agent holds its turns before its first round, mirrored into
  `runtime.history` and `runtime.context.promoted`, its rounds numbered on and its count of model
  requests going on from the conversation's, and nothing of it runs again. A host program does
  the same with `await outrig.Session.export_history(agent)` and `outrig.Agent(...,
  history=...)`. New events: `history.exported` and `history.imported`, which counts what the
  agent's first model cannot be sent.
- Child questions route to `runtime.questions` on the parent, with explicit answers, declines,
  escalation to the owner, forwarding to question-answering children, cancellation across hops,
  attribution chains, and session-report hop rendering (#1070).

- Typed owner questions: `runtime.ask`, `Question`, `Choice`, and `Answer`; structured background
  and file references, independent handles, validation and limits, Rust and Python owner APIs, lifecycle
  events, and question rendering in the session report (#1069).

- **Embedded host environment references** in MCP `env`, URL `headers`, `build-args`,
  and `--env`: `"Bearer ${TOKEN}"` and `"a-${X}-b-${Y}"` now join literal text with
  host variables (or session `Secrets`), expanded once. Every reference is subject to
  repository `env-allow` and the existing credential protections. **Compatibility:**
  embedded `${UPPER_CASE}` text that used to be literal now expands, and fails if unset
  or unlisted. Use `$${` to write a literal `${`. Malformed references such as `${lower}`
  or `${X` are now refused at load; `api-key` stays whole-value-only.
  `EnvValue::from_raw` is now fallible and `EnvValue::Template` carries parsed templates;
  `references()` and `has_references()` expose their credential classification.

- **`runtime.facilities` names the agent's description mapping.** It lists hosted bindings,
  services, and plain objects without calling them; channels remain in `runtime.channels`.
  `runtime.bindings` remains a compatibility alias. Agent orientation and help prefer the new
  name; `outrig.bindings[name]` is unchanged. (#775)

- **The MCP proxy can connect URL declarations.** `mcp_proxy::connect_url_client` reuses
  Session header resolution, trust settings, transport, and remembered repository approval
  without creating an interpreter. The proxy dispatches URL and stdio clients alike. (#774)

- **Host programs can supply skills.** `HostProgram::skill_source` shares ordered sources with
  every session the program enters, with per-session discovery and shadowing diagnostics. (#698)

- **Child-round retries are recorded.** `agent.round.retry` names the failed round, wait,
  failure and model request before the runner backs off, and says whether the round's code
  ran, so its work stands rather than reopening with the same opening. The round number
  follows each attempt even when an invalid tool call committed a turn without running code. (#764)

- **Threaded waits say what they run.** Wait events carry a task's `call`, a bounded,
  inert description of an `asyncio.to_thread` call, retained when it finishes. Older logs
  without it remain readable. Long-work examples now name their tasks. (#1019)

- **An MCP service may be a server at a URL.** `McpServiceSpec::url`, `outrig.McpUrl` and a
  configuration's `url` entry declare a streamable-HTTP server the host dials, in no container of
  the session's. Each request carries the declaration's `headers` -- each `${VAR}` resolved once,
  through the session's secrets, and shown nowhere -- and, for one the owner declared, the owner's
  identity headers (`mcp_identity`); a configured one never carries them. Its client trusts the
  system's roots and a `TrustAnchor` beside them, or with `McpTrust::Only` in their place, and
  follows no redirect. HTTP failures are classified: 401 and 403, at `initialize` or the listing,
  `refused`; a certificate the client does not trust and a 404 at `initialize` `misconfigured`; a
  failed connection, 408, 429 and 5xx retried, whatever the body. A reconnect is a new HTTP session,
  and an event stream broken, or not opened, past resuming disconnects the service for the next call
  to reconnect; the close ends it, `McpStopHow::Disconnected`. A URL service is no writer, and a
  pause holds its calls with nothing to freeze. A URL carrying a user name or password, another
  scheme, or a header -- declared, or one of the owner's identity headers -- naming an identity
  header or one HTTP or the MCP transport sets itself, `Mcp-Param-*` included, is `misconfigured`;
  plain `http` to a host that is not loopback starts, and `mcp.service.started` gains `detail` to
  say so. `McpPlacementKind::Url`.
- **A repository's `url` entry needs approval.** It starts only once the `Approver` approves that
  exact entry in that repository -- shown with its URL and its headers by name, never a value,
  and remembered as a binding's approval is -- and is `McpServiceOutcome::Unapproved` otherwise.
  `ApprovalRequest` gains `subject`, an `ApprovalSubject`: `Binding` or `McpUrl`. In the
  configuration, `[images.<name>.mcp]` entries gain `url`, `headers`, `trust-anchor`, `trust` and
  `allow-stateless`; a `${VAR}` in a repo config's `headers` is held to `[repo] env-allow`, an
  `org.outrig.mcp` label refuses them, and `container::sidecar::Placement` gains `Url`. `outrig
  run` and `outrig mcp` start no `url` entry, and say which they leave out.
- **An MCP call has three dispatch states.** Every MCP call that returns no result says where it
  ended, decided by position, never guessed from what failed: `not_dispatched` (refused or
  cancelled before it was sent), `may_have_dispatched` (handed to the transport, no answer read:
  the transport failed, the deadline passed, the call was interrupted, stopped or cut off by the
  close) or `response_received` (the server answered). `McpDispatchState` gains `NotDispatched`
  and `MayHaveDispatched`, and `service.call.ended` carries `state` for every MCP ending and
  `failure`, the `McpFailureKind`. In agent Python, `outrig.McpError` gains `failure` and a
  class per state -- `NotDispatched` (with `UnknownTool`, `InvalidArguments`,
  `ServiceUnavailable`, `AdmissionClosed`, `Paused`), `MayHaveDispatched` and `ResponseReceived`
  (with `ProtocolError` and `ToolError`). A call past its deadline, interrupted, stopped or cut
  off by the close sends its server `notifications/cancelled` and returns at once, `unknown`,
  rather than after the service policy's grace. An error the server answers is `raised` with the
  category its JSON-RPC code says: `invalid_arguments`, `not_found` or `failed`.
- **A service may say it does not know.** `ServiceErrorCategory::Unknown`: a service returning
  it ends its call `unknown`, never `raised`, as an abandoned call does.
- **A failed MCP transport is connected again for later calls.** A transport failure marks the
  service disconnected (`mcp.service.disconnected`); the next call, or `reconnect()` in agent
  Python, places it again with the values resolved at the start, within the connect budget,
  relists it (`mcp.service.reconnected`, then `service.described`), and only then makes the new
  call. Nothing of the failed call is sent again. A reconnect that fails refuses its call with the
  new `ServiceReason::Unavailable` and is tried again by the next, up to
  `McpPolicy::reconnect_max` (3) a session; none is made once admission closes. A sidecar whose
  container is gone is started again.
- **The calls that may have reached a server are reported.** `McpServices::uncertain()` and
  `ShutdownReport::mcp_uncertain` (`McpUncertainCall`: call, service, tool, agent, failure,
  reason) list every MCP call that ended may have dispatched in the session, and one makes the
  verdict `StoppedWithUnknown`. The Python `ShutdownReport` mirrors it.
- **An MCP service's tools are Python objects, its results data.** A placed MCP server's object
  is an `outrig.McpService`: a method per tool by its exact name, `tool(name)` giving one with the
  descriptor its server listed, `tools` listing them, and a call returning an `outrig.McpResult`
  -- the server's content blocks in order (`McpText`, `McpImage`, `McpAudio`, `McpResource`,
  `McpResourceLink`, `McpOther` for a kind this build does not model), its structured content,
  its `_meta`, `is_error`, and `text`, the lossy view `McpToolResult::render_text` gives. A
  result the server marks as an error raises `outrig.ToolError`, and any other failure
  `outrig.McpError`, both `outrig.ServiceError`s. `relist()` lists the tools again under the next
  generation, a held method or tool keeping the name it was resolved by, and a server's
  `tools/list_changed` marks the service `stale` and relists nothing. A tool whose descriptor
  does not decode -- an `inputSchema` that is not an object -- is left out of a session's listing
  rather than costing the server, and `McpServiceOutcome::Ready` names each in `undecoded`
  (`McpUndecodedTool`); `McpClient::list_tools` still fails the listing, now naming the tool.
  `ServiceDescription` gains `extras`, which the MCP service fills with its placement.
  `service.call.received` and `service.call.ended` carry `tool`, `listing` and, on the end,
  `state`, `is_error`, `blocks` and `structured` for an MCP call (`McpCallReceived`,
  `McpCallEnded`, `McpDispatchState`); `mcp.service.started` carries `undecoded`; and
  `mcp.service.relisted` and `mcp.service.list.changed` are new. A service's result bound is the
  new top-level `service-result-max-bytes` when the owner sets no `ServicePolicy`.
- **A session places MCP servers as services.** `SessionBuilder::mcp(name, McpServiceSpec)` --
  `McpServiceSpec::command`, `sidecar(SidecarSpec)` or `primary_view(image)`, each with `env`
  values a literal or a `${VAR}` the session's `Secrets` resolve once -- starts a server with the
  session, beside its interpreter, and binds it as a service of kind `mcp`: agent code reaches it
  as `outrig.bindings[name]`, a method per tool by its exact name, each call the service table's.
  `container_spec` carries the configuration's `[images.<name>.mcp]` servers, the sidecar blocks
  they name and the image's `org.outrig.mcp` label to the session in its `LaunchSpec`, which the
  launch still starts nothing of, so `outrig run-new` and a host program's session start them; a
  configured name holding `-` is bound with `_` where that is free. A server holding a credential
  -- a `${VAR}` in its `env` -- is never placed in the session's container or a primary view: it
  is `misconfigured` and does not start; nor is a configured sidecar block named as an owner's
  sidecar, `mcp-<name>`, placed in its stead. A transient failure is tried again within
  `McpPolicy::connect_budget` (`SessionBuilder::mcp_policy`, or the new top-level
  `mcp-connect-budget-secs`, default 120), and each start ends in an `McpServiceOutcome` --
  `Ready`, `Unavailable`, `Refused`, `Misconfigured` or `Unclassified`, the last four with a
  redacted `McpStartupCause` -- which `Session::mcp().outcomes()` returns; the session starts with
  the ready ones. `Session::mcp()` is also the control a cut quiesces a writer with: `writers()`,
  `quiesce(service, Quiesce::Pause | PauseHolding | Stop, wait)` returning a `QuiesceOutcome`, and
  `resume(service)`, a container a configuration's block shares quiesced for every server it
  hosts. A paused service's call is refused `paused` (`ServiceReason::Paused`), or held for a
  cut's pause; a stop tells its calls to stop (`ServiceReason::Stopped`). The close stops each
  server's container and `ShutdownReport::mcp_services` lists each (`McpServiceStop`). Events
  `mcp.service.started`, `retry`, `failed`, `paused`, `resumed` and `stopped`. A host program
  declares the same as `outrig.Session(mcp=[outrig.McpCommand | McpSidecar | McpPrimaryView],
  mcp_policy=outrig.McpPolicy(...), mcp_identity={...})` and reads `session.mcp`; an
  `McpSidecar`'s `workspace` is the session's `cwd`, a read-only session mount inside it staying
  read-only, and a connect budget, the program's or the builder's, is held to
  `mcp-connect-budget-secs`'s 1 to 3600 seconds; `SessionBuilder::mcp_identity` holds the owner's
  identity headers for the URL services to come.
- **A startup failure carries its classification beside its cause.** `McpStartupFailure` gains
  `kind`, an `McpFailureKind`, and `classified`, an `McpSessionError`, from a classifier over every
  variant of rmcp's `ClientInitializeError`; `source` is as it was, and documented as the SDK's
  error, not a surface to downcast. `McpFailureKind` is `Serialize`, and
  `ResolvedEnvValue::resolve_with` resolves a value through a `Secrets`, with
  `EnvValueError::Unresolved` for one it has none for.
- **A wheel as application code.** `ApplicationSpec::wheel` takes a `.whl` file and
  `ApplicationSpec::wheel_bytes` its bytes, and a host program's `outrig.Application` takes a
  path ending `.whl` as it takes a directory. The wheel's members are read under a directory's
  bounds before any is inflated and laid out as an installer lays out a pure-Python wheel, its
  `.dist-info` kept for `importlib.metadata`. A wheel whose tags name an ABI or a platform is
  refused as `not-pure-python`, as is one holding an extension module. Its `Requires-Dist` is
  not read; `requires` stays the one declaration. The digest covers the `.dist-info`. (#777)
- **An uncertain send is resolved by its identity, and the session keeps a registry of its
  channels.** `ChannelBackend` gains three required methods, each answering from the backend's
  durable record: `resolve_send(Query)`, what became of an item whose send was uncertain, as a
  `SendAnswer`; `resolve_withdrawal(Query)`, what became of an outbound request's withdrawal that
  `withdrawn` did not answer, as a `WithdrawAnswer`, an error leaving it uncertain; and
  `positions(Positions)`, which hands it a channel's consumed and acknowledged watermarks and its
  unread items, each an `InboundItem` with both ids and the backend's reference, for a cut to
  call. A send answered uncertain, or past its call timeout, is asked about once before its
  sender is told, so one the backend stored is `accepted` and was sent once; the holder's code asks
  again with `await runtime.channels[name].resolve(item)`, or `resolve(h.id, "withdrawal")` on an
  outbound request channel, which returns an `outrig.Resolution` and moves the request's handle as
  it says. OutRig never sends an item again. `send` returns the item's id, on the user channel as
  on an external one. `Session::channels()` returns a `ChannelSnapshot` per channel, read under
  one lock from host state: its descriptor (with `ChannelDefinition::reference`), the items unread
  and consumed but unacknowledged, the two watermarks, the inbound requests received and
  unanswered (`ReceivedRequest`), the outbound ones outstanding with an `OutboundState`
  (`OutstandingRequest`), the messages whose send is uncertain (`UncertainItem`), and each
  holder's sends in its latest 16 rounds (`SentInRound`). Each message still uncertain when
  admission closes is listed in `ChannelClose::uncertain` (`UncertainAtClose`) with the first
  answer since that says what became of it, the drain asking once of each no answer has settled;
  it leaves the verdict as it is. New event: `channel.item.resolved`.
- **Inbound request liveness on an owner-driven primary.** `Session::round` now nudges and warns
  about inbound external requests left unanswered, then host-cancels requests unchanged by the
  warning round and notifies their backends. Owners drive the rule by calling until `NothingNew`;
  failed or dropped rounds do not spend a warning, and plain messages remain exempt. (#772)

- **A request crosses an external channel.** `ChannelDefinition::kind(ChannelKind::Request(
  Direction::Inbound | Direction::Outbound))` declares a request channel, each request owing one
  reply. Inbound, the owner pushes `Inbound::request(item, sender, body)`, answered
  `Delivered::Queued` with a `DeliveryId::Request` -- the session's `AgentRequestId` for it -- and
  the holder's code takes a `RequestDelivery` with `receive()` and answers it with `reply` or
  `fail`. It is a request of its holder's: the same `agent.request.*` events, with `sender` the
  backend's identity, and the same rule as a child's -- a holder whose rounds leave it unanswered is
  warned, then the request is cancelled. Every end -- replied, failed, cancelled by the owner
  (`Channel::cancel`), the host or the channel's close, closed, released -- and every reply refused
  after it reaches the new `ChannelBackend::settled` once, as a `Settled` notice with a
  `Settlement`, retried in order with the consumed notices until acknowledged. Outbound, the
  holder's `request(body)` returns a handle at once, `sending` until the backend's `send` takes it
  -- `Outbound::request` naming it -- then `waiting`; the owner ends it with `Channel::settle`
  (`Settle::Reply`, `Fail` or `Cancel`), a reply built into the reply type in the holder's kernel
  and one that does not fit ending it failed, which the backend is told; a settle after its end is
  refused (`SettleError::Ended`). `h.cancel()` asks the new `ChannelBackend::withdrawn`, whose
  `WithdrawAnswer` settles the handle -- withdrawn, or the reply or failure already recorded -- and
  whose silence leaves it `uncertain`; a holder's release or the session's close withdraws what it
  held, `WithdrawEnd::Released`, and no request is withdrawn twice. An outbound request that ends
  while its send is with the backend is told or withdrawn once the send is answered, and only if the
  backend took it. The bound counts requests open, and a channel's close cancels them. A backend
  runs at most eight calls at once per channel, its notices and withdrawals counted with its sends.
  `DeliveryId` replaces the `MessageId` in `Delivered`, and `Position` gains `Settled`. New events:
  `channel.request.sent`, `channel.request.ended`, `channel.request.refused` and `channel.settled`;
  `channel.attached` carries the `direction`, and `agent.request.cancelled` says `by` whom --
  `sender`, `owner`, `host` or `peer`. `ChannelClose::requests` lists each request that ended at the
  close, with whether its backend acknowledged being told.
- **An external channel has a backend.** `SessionBuilder::channel(definition, backend)` declares
  a channel whose far end is the owner's own messaging: a `ChannelDefinition` -- its name, a
  `Contract` each way (`Text`, untyped `Json`, a `Typed` `module:Name` from the application code,
  or `Nothing`), a bound of up to 256 items unread, a `Wake` policy (`Wake`, `Announce` or
  `Silent`), a description, a call timeout, and initial items -- and an `Arc<dyn
  ChannelBackend>`, whose async `send` answers each item an agent sends `Accepted`, `NotAccepted`
  or `Uncertain`, and whose `consumed` is told of each item an agent's code receives. One agent
  holds the channel as `runtime.channels[name]`: the agent whose facility dict names it with
  `Facility::channel`, or the primary agent the harness builds; a second dict naming it fails
  that launch. `Session::channel(name)` hands the owner a `Channel` that pushes items with
  `deliver` -- answered `Queued` with the delivery id, `Repeat` for an item id already taken, or a
  `DeliverError` such as `Full` -- `close`s the channel when its peer is gone, waits for `room`,
  and reads the `holder`. The window exists from the start, so what is pushed before any agent
  holds it waits for the agent that does, announced in its first round. In the agent, `send`
  returns once the backend accepted, and raises `outrig.SendNotAccepted`, `outrig.SendUncertain`
  (with the item's id), `outrig.SendRefused` or `outrig.ChannelClosed`; the host checks every send
  against the channel's sending contract before the backend sees it. A typed body is checked on
  arrival and built as it is received; an item's `correlation` reaches the agent as
  `delivery.correlation`, and its backend `reference` comes back in its `Consumed` notice. An arrival opens a round for a resting root, and is
  never warned about or cancelled. New events: `channel.attached`, `channel.consumed`,
  `channel.closed` and `channel.item.outcome`; `message.*` carry `backend` as the far end and a
  `sender`, and `skill.directive.received` its `channel`. `ShutdownReport::channels` lists what
  each channel was left holding at the close, and a send left `uncertain` makes the verdict
  `StoppedWithUnknown`. `RoundFacts::sends` now lists a round's sends, `RoundSend::items` as the
  `MessageId`s the backend was given.
- **An agent has a model-request limit.** `model-request-limit`, at the top level or in
  `[agents.<name>]`, holds each agent of a `run-new` session -- the main agent, and every child,
  each from zero -- to that many model requests: a request is counted once, as a provider first
  answers it, however many retries or moves to another of an alias's models it took, and one no
  provider answered is never counted, so an outage spends nothing. At the limit an agent's round
  ends before its next request with `RoundStop::ModelRequestLimit { spent, limit }`, completed and
  not failed, its names, history and running Python intact. The main agent opens no round until
  the limit is lifted, `Session::round` answering with that stop and what waits staying unread. A
  child ends what it holds, and what is sent to it, with the end `limit`
  (`RequestEnd::Limit`; `outrig.AgentLimitReached` naming the child, its limit and its count), its
  `status` reads `limit-reached`, it stays resident, counted by `children-max`, and no warning
  round is spent on it; an orienting round that cannot open makes `ready()` raise it.
  `model-request-warnings` lists counts remaining at which the model is warned, once each, in
  the next tool result it reads -- after any delivery announcement -- or its next round's
  opening. The owner reads each agent's `ModelRequests { spent, limit, warnings, warned }` with
  `Session::model_requests(agent)` and `RootHandle::model_requests()`, and lifts the limit with
  `reset_model_requests(limit)` or `raise_model_request_limit(limit)` on either, as a host
  program does with `outrig.Session.reset_model_requests(agent)` and
  `raise_model_request_limit(agent, limit)`. Only the owner can: a line from the interpreter can
  claim any agent, so no agent's code -- a parent's included -- lifts a limit. The model is told
  of each change once. A child's own limit is `runtime.spawn(..., model_requests=n)`, or
  `(n, warnings)`, and the same keyword on an agent class's constructor;
  `ConstructSpec::model_request_limit` and `model_request_warnings` give a root its own. The stop
  read gains `AgentState::LimitReached { spent, limit, round }`, which the roster shows; new
  events `model.limit.warned`, `model.limit.reached` and `model.limit.reset`; a reset after the
  close is refused, `SessionError::NoAgent` for an id the session does not hold. Either key on a
  `[models.<name>]` row fails the load. `outrig run` ignores both and says so.
- **The owner reads a root's stop.** `RootHandle::status()` returns a `Status`: an `AgentState`
  -- `Launching` until its first round opens, `Running { round }`, and at rest `Unavailable {
  error, class, since, next_attempt, round, attempt }` while a model call that may clear is
  retried, `Idle { round }`, `Refused { round, attempt }`, `Failed { error, class, round, attempt
  }`, `Released`,
  `Cancelled` (released before its first round, or never launched) or `Terminated` -- with
  `seq`, the change that made it so, and `last`, the facts of the latest round that ended with a
  reply. `changed(seq)` waits for the next change past `seq`, `next_stop(seq)` for the root to be
  at rest in a state it came to after `seq`, and `rounds()` gives up to sixteen rounds'
  `RoundFacts`: `round`, `reply`, `stopped`, `reasoning`, and `sends`, which stays empty until
  external channels land (`any_send()`). Rounds and attempts are the numbers `model.round.*` and
  `model.attempt` carry; `error` is the failed request's `model.attempt` error, and `class` the
  `FailureClass` of the failure the call met last. The reads come
  from the session's registry of its agents, which a child's runner moves under its lock, and
  never from events or the interpreter; no event is added. A child's round the provider refused
  for what it carried -- `content_filter` or `refusal`, refused again when sent without the
  turn's results -- is no longer opened again five times and then taken for a broken model: no
  round opens until a request it holds arrives or ends -- taking one in the refused round is no
  change -- and its requests stay open.
- **The owner reads the session's roster.** `Session::roster()` returns a `Roster`: `seq`, the
  session's count of changes to its agents' states at the read, and an `AgentRow` per agent in
  the tree's order -- `id`, `kind` (`Primary`, `Root { class }`, `Request { class }` or `Work`),
  `name`, `parent` (`Parent::Owner` or `Parent::Agent(id)`), `depth`, `model` as named, `member`,
  for an agent on an alias, the member its next model call starts at, and, for a
  child, `state` (a `RosterState`: the stop read's `AgentState`, `Releasing` between a release and
  its kernel's end, or `Wedged`), `last_stop`, the latest state at rest, and `outstanding` --
  `unread`, `queued` and `taken`, every request made of it that has not ended, a work child's
  waiting submissions included. A child is listed from its launch until its kernel is gone, as
  `children-max` counts it -- one a failed constructor launched and that outlives its root comes
  after the tree -- and the primary agent, whose rounds its owner drives, has no state. The
  roster is read in one hold of the registry's lock, awaits nothing, and adds no event. The
  shutdown report's `requests` now also lists a request the host heard of only after admission
  closed, which the close ends `closed`, so a roster taken after the close lists nothing
  outstanding that the report does not; one whose end the interpreter's close told of before the
  request itself now ends as it said, where it stayed open and the report called it
  `terminated`.
- **An agent class contributes sections to its child's instructions.** `outrig.Section(title,
  text)`, a frozen dataclass, is what the optional `__outrig_instructions__(self)` of an
  `outrig.Agent` subclass returns an iterable of. OutRig calls it once, in the constructor call --
  after `__init__`, `__outrig_attach__` and the checks attachment makes, so `self.facilities` reads
  as the child's will, and before the launch is scheduled -- in the constructing kernel, in the
  root's own kernel for a root the session's owner constructs, and in the program for a host
  program's class, whose sections cross with its declaration. A title is 1 to 64 characters, a
  text at most 16 KiB and every title and text together at most 32 KiB, in UTF-8. A hook that
  raises, a return that is not `Section`s and a section past a bound each raise from the
  constructor call -- `TypeError`, or `ValueError` naming the section -- launch nothing and call
  no model; for an owner's root they fail the construction as `agent.construct.failed` `raised`.
  The child's instructions are composed once, as it launches, in a fixed order: how it acts and
  what it is, its docstring as written, each section under its title as returned, its inputs,
  `self`, the facilities it was given, its channels and how to answer, the session's skills for a
  root the owner constructed, and what every agent is told last, with the rule for a binding.
  Nothing of the instance is read that the hook does not return: no attribute, no property, no
  `repr`. A root is told that the program that owns the session constructed it and that no user
  reaches it -- not that an agent's code launched it -- and that its `self` is the instance that
  program constructed; one whose class contributed sections is also told that its task is in its
  instructions and that its first round is where it begins. Any instance's first round opens on a
  line that now announces what already waits, by channel and count, after its lead. A root that
  declares no request channel is told so, and nothing of answering. `agent.instance.started`
  gains `contributions`, each `{title, length}` with `length` the text's bytes;
  `harness::event::ContributionBrief` is its Rust type.
- **An owner constructs the root in its kernel.** `Session::construct(ConstructSpec)`, on a session
  started with `no_primary`, constructs an `outrig.Agent` subclass the session's application code
  holds -- named `module:qualname`, called with keyword `Argument`s, each data as JSON (decoded
  strictly into a dataclass the spec names, or not) or the session's facilities by their bound names
  (`Facility::service`, `Facility::binding`, singly or as a dict) -- in a kernel of its own, on its
  own loop, where `__init__`, `__outrig_attach__` and the attachment run and the instance is `self`,
  beside the arguments `ConstructSpec::alias` names. It runs on the spec's model, which no
  `[agents.<name>]` profile, `default-agent` or profile preamble changes. The owner holds a
  `RootHandle`: `ready()`, settled as the root's orienting round ends or with a `RootError` -- the
  construction's, with its code and traceback, an unknown model, `children-max`, the close, a
  release --; `release()`; `channels()`, each a `RequestChannel` with its schema text; and
  `request(channel, json)`, a `RequestHandle` whose `outcome()` is the reply as JSON text the root's
  kernel checked against the declared type -- text, so an integer keeps its size -- a reply that
  does not fit sent back and one past its attempts ending `RootError::Rejected`, and one past the
  1 MiB a reply's line may hold, fitting or not, sent back counting no attempt -- and whose
  `cancel()` withdraws it. A release runs to its end whether or not its caller waits, and a root
  whose construction nobody waits for any more is released. A class with no request channel is
  constructed as a root, and still refused as a kernel's child. A construction that fails ends its
  kernel, releases what its constructor launched, frees its place, calls no model and records
  `agent.construct.failed`; one the close comes to is given up, `closing`. `Session::root(id)` finds
  a root by its instance id.
  `SessionBuilder::construct` constructs one as the session starts, failing the start with
  `SessionError::Construct` when it cannot, and `check()` resolves its model and keys first;
  `Session::constructed` is its handle. A session with a primary agent constructs none:
  `SessionError::Primary`. The root's rounds open through its own runner, and `Session::round` stays
  `NoPrimary`. What a construction prints reaches the root with its first result:
  `event::Background::id` is `None` for it.
- **A Rust service is a Python object.** `SessionBuilder::serve(name, Arc<dyn Service>)` binds a
  `Service` -- `describe()`, giving a `ServiceDescription` whose `MethodDescription`s each name a
  method exactly with a JSON Schema for its arguments, and `call(method, args, cx)`, answering by
  value -- for agent Python to call with no bindings process and no RPyC. Every kernel gets an
  object of a class generated from the description, a subclass of `outrig.Service`: a method per
  described one with its signature and docstring rendered from the schema, `call(name, arguments,
  timeout=)`, `method(name)` and `methods` by exact name, the global of its name where free and
  `outrig.bindings[name]`, listed by `runtime.bindings` as `kind` `service`; a dict an agent class
  is constructed with may hold one, `outrig.facility(name)` included, and the child's calls are its
  own. The host checks each call's arguments against the method's schema (with `jsonschema`, draft
  2020-12, comparing numbers exactly and loading nothing outside the schema), refusing them naming
  the first failing JSON path; holds it to a deadline that `timeout=` may lower; tells it to stop
  through `CallContext::cancelled` at the deadline, when its caller is interrupted, or when the
  session's drain ends; and abandons one still running a grace later as `unknown`. A result larger
  than `ServicePolicy::result_max` is refused. `ServicePolicy` (`SessionBuilder::service_policy`)
  sets the deadline (600 s), the grace (5 s), the result's bound (16 MiB) and whether events preview
  arguments and results (off). A call that returns no result raises `outrig.ServiceError` with its
  `outcome`, `category`, `reason` and `path`. Each call is published as `service.call.received`,
  `service.call.dispatched`, `service.call.cancel.sent` and `service.call.ended`, each service as
  `service.bound` and `service.described` (`Payload::Service*`, `ServiceCallId`, `ServiceKind`,
  `ServiceOutcome`, `ServiceReason`, `ServiceChanges`), and one that ended after the close in
  `ShutdownReport::services` (`ServiceCall`), an `unknown` one making the verdict
  `StoppedWithUnknown`. Agents are told each service beside the bindings, with the rule that a long
  call hands back a ticket. `FacilityKind::Service` is new.
- **Application code is provisioned before construction.** `SessionBuilder::application` takes
  an `ApplicationSpec` -- a directory (`ApplicationSpec::directory`) or the bytes of a tar of one
  (`ApplicationSpec::archive`), with the `requires` it imports and the `imports` to run at start,
  and a `label` of the owner's -- and a host program gives one with
  `outrig.Session(application=outrig.Application(path, requires=(), imports=()))`. The code is
  read on the host with no Python run, held to a skill directory's bounds, refused when it holds
  a link or a compiled extension module, and copied to a snapshot under
  `~/.cache/outrig/applications/<digest>`, which the container mounts read-only at
  `/outrig/app/<digest>`; the interpreter puts it on `sys.path` before the workspace. Its
  `requires` installs as a binding's does, pure-Python wheels only. The modules it names are
  imported on a thread of the interpreter's own before any kernel opens, and one that raises
  (`import-failed`), is nowhere (`module-missing`), reaches compiled code
  (`native-extension-unavailable`) or takes more than 30 seconds fails the start, naming it and
  ending with its traceback. `application.provisioned` and `application.imported` record each
  step (`Payload::ApplicationProvisioned`, `Payload::ApplicationImported`), and
  `Session::application` gives the `ApplicationIdentity` -- digest, label, requirement set -- a
  save will compare. A requirement that is not a specifier is now refused as "`requires` names
  distributions resolved from an index", without saying "a binding's", and a skill file over
  8 MiB as larger than "a file this source serves may be".
- **A long `runtime.wait` says what it waits on.** Once an agent's code has been suspended in
  `runtime.wait` for a second, the interpreter tells the host what it waits on -- a task by its
  name and coroutine, a handle by its request and child, a typed call by its function, a skill's
  invocation, any other future by its type -- and, when it ends, how: it returned, its timeout
  passed, a message arrived, or an exception ended it. The session records both under the waiting
  agent's subject as `exec.wait.started` and `exec.wait.ended` (`Payload::ExecWaitStarted`,
  `Payload::ExecWaitEnded`, with `Awaited`, `ReturnWhen`, and `WaitEnd`). `Session::waits` gives
  a `Waits` handle whose `open()` lists every wait still open, the primary's and each child's, as
  `OpenWait`s, from another task while a round runs; it reads what the interpreter has said and
  never waits on it. Described from types and fields alone, so none of the agent's code runs for
  it. A wait that ends within the second records nothing. (#697)
- **A wait names the handle `asyncio.ensure_future` wrapped.** A task nobody named whose only
  work is `asyncio.ensure_future` of a handle or a skill's invocation is listed in
  `exec.wait.started` and `exec.wait.ended` as that handle or invocation, as it is when the
  code gives `runtime.wait` the handle itself, and no longer as asyncio's own
  `ensure_future.<locals>._wrap_awaitable`; a task with a name of its own keeps it. The
  docstrings of `runtime.wait`, `child.submit` and `child.channels[name].request` now say that
  a handle goes into `runtime.wait` as it is. (#914)
- **A model's own `style`.** `[models.<name>].style` overrides its provider's `style` for that
  model, so an endpoint that serves some models over Chat Completions and others over Anthropic's
  Messages API or the Responses API is one provider, its `style` the default. The request still
  goes to the provider's `base-url` with its key. A repo config's model may set it; an alias may
  not, as it may not set `max-tokens`. Every rule that depends on a style follows the model's, and
  `outrig.config()` reports each model's style beside its provider's. No request to a provider
  follows a redirect, so whichever header a style puts the key in, it reaches no other address.
  New: `ApiStyle`, `Model::style` and `Model::effective_style`. (#796)
- **`style = "responses"`, a provider that speaks OpenAI's Responses API.** A call posts to
  `{base-url}/responses` with the whole conversation as `input`, the output ceiling as
  `max_output_tokens`, and `store: false`; it never sets `previous_response_id`. The row takes the
  keys `chat-completions` does. A reasoning item goes back, with its `encrypted_content`, only to
  the `[models.<name>]` row that issued it, so an alias chain that moves between rows sends none a
  candidate cannot use. New: `LlmProvider::Responses`, `LlmProvider::responses` and
  `ResponsesOptions`.
- **`harness`, an agent session that acts by writing Python.** A `SessionBuilder` takes
  everything a session needs from outside before it starts: the `Config`, the agent and model, the
  container as a `LaunchSpec`, a `Secrets` resolver for the keys its model calls need, event
  subscriptions, whether to record `events.jsonl`, and a progress callback. `start` resolves the
  model, as `outrig run` does, launches the container, starts a Python interpreter in it, and
  returns the `Session`; `Session::start` does the same from a `Config` alone, with every
  default. `Session::round` drives one round, and returns a `RoundOutcome`: whether a round ran,
  the reply, why a limit stopped it, the reasoning of a turn that held only that, and the tasks its
  code left running, by name. The model's only tool submits source to that interpreter, so names
  it binds persist from round to round. Errors are a `SessionError` whose text is OutRig's own: no
  type of rig's crosses the surface. A round that fails after running Python keeps what it ran in
  the conversation, because nothing is rolled back, and its error says to send another message
  rather than repeat one. So does a round whose future is dropped, such as by a Ctrl-C,
  at the moment it is dropped -- including the calls of an unfinished batch that had returned.
  Every other call in that batch is answered with a note that it had not returned or had not
  started, since a provider refuses a call without its result. A failure that cannot clear, such
  as a key every model of an alias refuses, says so in place of advising a message that would
  fail the same way, and names a new session as the remedy; one that may, such as a rate limit
  that outlasted the retry budget, still says to send another.

  The user reaches the agent through its `user` channel, not through the prompt.
  `Session::user_channel` returns its `UserChannel`, whose `send` queues text for the agent and
  whose `receive` yields what the agent's code sends back -- including from a task still running
  after its round ended. `round` takes no prompt: it tells the model how many messages wait,
  never what they say, and returns `RoundOutcome::NothingNew` without calling the model when
  nothing new has arrived. A message arriving mid-round is announced at the head of the next tool
  result, and one a failed round announced is announced again. In the interpreter,
  `runtime.channels["user"]`
  offers `receive()`, which returns a `Delivery` with `.body`, `.sender`, and `.received_at`;
  `send(text)`; and `pending()`. A channel's contract is checked against the serializable subset
  when it is made, a channel holds 256 unread messages and refuses the next, and a message is at
  most 1 MiB. The agent's sends run at most 16 ahead of `UserChannel::receive`, and past that its
  code waits, so a caller receives while a round runs. `UserChannel::receive_waiting` takes what
  the agent has already sent without waiting for more, for a caller about to leave; it never
  waits, not even behind a `receive` outstanding on a clone.

  `runtime.wait(fs, *, timeout=None, return_when=ALL_COMPLETED)` is `asyncio.wait` that also
  watches the agent's channels. It returns `(done, pending)` when `return_when` is met or the
  timeout passes, and a timeout cancels nothing and raises no `TimeoutError`; a task that failed
  comes back in `done`. While a message waits unread on any channel it raises
  `runtime.MessageAvailable` instead -- a `BaseException`, so `except Exception` does not catch
  it -- and leaves the message queued and the operations running. Cancelling the code that waits
  does not cancel them either, where a task that code awaited directly is cancelled with it.

  The agent can find out what it has and what it can run. `runtime.names()` returns every name
  its code has bound, with the type of each value, read without calling `repr()` or anything else
  the agent wrote. `help(x)` is Python's, cut at 8 KiB with a note on asking for less, and
  `help()` prints a short guide instead of starting pydoc's interactive utility.
  `runtime.python` says what the interpreter can import and where code that needs more can run.
  Modules in the workspace import, after the standard library. Plain `pip install` adds
  pure-Python packages: `pip` is the interpreter's own, it installs into an environment of the
  interpreter's under the container user's home, which no other Python in the image reads, and
  the package imports without a restart. Compiled code cannot load in the static interpreter,
  and a failed import says so -- naming the compiled file, or for a module found nowhere, saying
  that `pip install` works for pure-Python packages only -- along with the image's own Python as
  the place to run such code. So does a failed `pip install` of a package that lists compiled
  wheels, which pip builds from source because none fits this interpreter: the output ends with a
  note that the package has compiled parts and where they can run, instead of leaving only a
  build error about dependencies. A package that lists the same wheels but builds to pure Python,
  such as MarkupSafe, installs as before, and the image's own `python3 -m pip` is unchanged.

  The conversation is kept whole, and each model call is sent part of it. `round` commits each
  turn -- one model call and the tool results it asked for -- as it completes, so a round that
  fails or is dropped has already kept every turn before it. Each turn is mirrored into the
  interpreter, where `runtime.history.turns` holds it as a frozen `Turn` with `id`, `round`,
  `prompt`, `text`, and `calls`, each a `Call` with `source` and `result`. The agent's code can
  scan it there at no cost in context. A model call is chosen the conversation's first two rounds,
  the six before the current one, the current one, and each turn the agent named with
  `runtime.context.promote(...)`, in its original place, until `runtime.context.demote(...)`. A
  promotion or demotion made while code runs reaches the round's next model call, and the line
  that opens a round says how many earlier turns its first call leaves out. A turn the round
  ended during has `Turn.incomplete` set. Past an eighth of the memory ceiling, the interpreter
  says once on stderr how much the conversation holds.

  Each model call is held to the model's context window, from `Model::context_window`, or what
  the model's provider reports when the session starts and the row sets none -- `max_input_tokens`
  from Anthropic's Models API, or from a LiteLLM proxy's `model/info` -- or else an assumed
  128,000 tokens with a warning that says why the provider reported none, less the reply's
  ceiling and the system prompt, by an estimate made before the call. The provider is asked
  once a session for each such model, a child's included, by one request that is bounded, not
  retried and follows no redirect, and a failure never fails the start. `model.call`'s `budget.window_source` records
  whether the window was `configured`, `provider`, or `assumed` (#788). The estimate is a token
  per three ASCII bytes and is scaled by
  what the model's provider has reported: the ratio of the input tokens its latest answered call
  was reported at to that call's estimate, never below the estimate itself, so a tokenizer that
  counts more than it, as Claude Opus 5's does by about a tenth, does not leave a call over the
  window. Each model of an alias has its own, and `model.call`'s `budget.estimate_scale` records
  it. A prompt the scale would refuse but the estimate alone admits is carried with the reply's
  ceiling lowered instead, as `budget.reserve` and `budget.max_tokens` record. What does not fit
  is left out in a fixed order -- the window's first and recent rounds, from their oldest turn,
  then promotions, then the round's earlier turns, and last the turn that opens each first round
  and the current one, where the agent read what the user asked -- and the turn a call answers
  never is. (#667) When that turn alone does not fit, the call is not made: the round
  ends, keeping it, with a reason naming the turn, and the next round leaves it out. A view that
  does not fit is cut to half the room beside the turn a call answers, in that order, and each later
  call of the round is sent what the cut kept and every turn since, until that does not fit either,
  so each request begins as the one before it did and a provider's prompt cache can match it; a new
  round, a promotion, or a demotion chooses afresh, and `model.call`'s `cut` names the call that
  cut. (#666) A call to an `anthropic` model leaves out the thinking of the first turn whose earlier
  context a call changed, and of every turn after it, for good, since the API refuses a thinking
  block sent back after that; the thinking before it, and of turns produced since, still goes. It
  also asks the API to drop such a block all the same (`drop_block`, under the
  `thinking-binding-controls-2026-08-01` beta), and an endpoint that refuses that is sent the call
  again without it, as every later one to it goes. (#750) A provider's refusal of a call whose
  shortened history put one role after itself says so, and names that provider row's
  `role-alternation` as the remedy.

  Each model call retries a provider's transient failures -- a `408`, `425`, `429`, or any `5xx`
  (Anthropic's `529` and Cloudflare's `520`-`527` among them), honoring `Retry-After`, a dropped
  connection, a response rig cannot use -- within `retry-budget-secs`, as `outrig run` does, and
  says so through `tracing`. A failed connection's line names its cause -- a refused connect, a
  failed lookup, a TLS mismatch -- in a retry, a move to another model, and a failed round. A
  request that cannot succeed as sent, such as a redirect loop, is not retried. Nor is a reply
  with nothing in it that the provider says the model ended of its own accord, with the finish
  reason `stop` or `end_turn`: that is a model with nothing to add, most often right after it sent
  the user a message, so the round ends with an empty reply, keeping what it ran, rather than
  failing. A reply that ended for any other reason, or none, or that holds anything the agent
  cannot use, such as a refusal, is still retried, and its error leads with the finish reason the
  provider named, as in `finish reason content_filter: ...`, so each retry, each move to another
  model and the round's failure say why it ended rather than only that it was empty. A reply that
  is empty because the provider refused what the call carried, `content_filter` or `refusal`, is
  sent to that model once more, past its retries, with a notice in place of each result of the
  turn the call answers -- the one thing no earlier call carried -- saying why, and that the
  results are whole in `runtime.history`. Answered, every later call is sent the notice in their
  place, so one result the provider will not read no longer refuses every later call of the
  session; refused again, nothing is left out, and the call fails or moves on as any other. A
  `model.withheld` event records the re-send, and `model.call`'s `refused` names each turn sent so
  and the notice, so a call still rebuilds from the log. (#722) A reply the agent could use,
  reasoning or the start of an answer, that the provider ended with `content_filter` or `refusal`
  is no turn the model ended, and is treated as the empty one is: retried, sent once more without
  the results, and left out of the conversation. It had been read as the model finishing, and such
  rounds ended a child's request as though the child had stopped, though it never chose to. (#755)
  A work child's submission cancelled for its rounds ending without completing it raises a
  `RequestCancelled` whose `__cause__` is an `AgentRequestFailed` saying how a model call ended a
  round, when one did after the round's code ran, so a parent can tell a provider that refused the
  replies from a child that gave up; `agent.request.ended` records the same text as `cause`.
  (#756) An alias naming
  several models resolves to each this build can reach, in order, and a call that still fails moves
  to the next, starting again at the first on every call. Each model a call goes to is sent a view
  assembled for its own window, and carries its own reply ceiling, so a turn too large for the first
  model's window goes to the next whose window holds it, and the round ends as above only when none
  does. A call to an Anthropic model leaves out reasoning another provider wrote, which has no
  signature for Anthropic to take it back with. When every model has failed, the round fails with
  each one's reason, keeping what it ran, as any failed round does.

  The system prompt opens with a short orientation: the one tool is the only way to act, how the
  user's messages arrive, that `receive()` waits when none is waiting, how to answer them, and
  that stopping is how to wait for the next, how `runtime.wait` differs from `asyncio.wait` and
  to wait on long work with it and a `timeout=`, what each model call is sent of the
  conversation and where the rest is, the working directory is the workspace, `pip install` adds
  pure-Python packages and nothing compiled loads, and `help(runtime)` describes the rest. The
  agent's configured `preamble` follows it.

  `SessionBuilder::check` runs `start`'s model resolution, keys included, without starting
  anything, so a caller can fail before pulling an image. `model`, `python_version`,
  `container_name`, and `id` report what a started session runs on.

  `Session::interrupter` returns a function another task can call while a round runs -- what
  Ctrl-C does. The first call cancels the Python the round is waiting on, and interrupts it too if
  its event loop has stopped turning; the model reads how it ended and the round goes on, with the
  turn's later calls not run. A second call stops waiting for it. With no call waiting on Python
  it returns `None` and does nothing. `Session::stop_held`, between rounds, stops Python left
  holding the interpreter with nothing waiting on it -- after a second call, or a dropped round --
  with a cancel and an interrupt, and says so; how it ended reaches the model with the next call.
  Separately, code that keeps its event loop from turning while a CPU stays busy is taken for a
  runaway after about half a minute and interrupted without anyone asking, while code waiting on a
  subprocess, a sleep, or a read is left to finish. That holds for as long as the code keeps the
  interpreter, whether or not a call still waits on it: one the model's call gave up on is
  interrupted too, and a later submission refused behind it is told what the last check found, at
  once, rather than after a check of its own. The interpreter's `podman exec` client runs in a
  process group of its own, so the terminal's Ctrl-C does not end it.

  The interpreter lowers its own `RLIMIT_DATA` soft limit at start, to half the memory the
  container can see: its cgroup's limit, or `MemTotal`. Python that allocates past it gets a
  `MemoryError` the model reads, instead of the kernel killing the interpreter, and freeing what
  it held makes the interpreter usable again. The ceiling is the whole interpreter's rather than
  one agent's. Every program the Python starts inherits it, and since the hard limit is left as it
  was, one that needs more can raise its own.

  **Stopping.** `Session::close_admission` -- or a `Closer`, which another task holds while a
  round runs -- closes the session to new work at once: a later round is refused with
  `SessionError::Closed`, and a round already running runs on, each submission it makes refused
  with the reason as its result, which the model reads. The interpreter exiting closes it too.
  `Session::shutdown(deadline)` lets what is running finish until the deadline
  (`DEFAULT_DRAIN`, five seconds, is what `outrig run-new` passes), interrupts what is left, and
  stops the container, then returns a `ShutdownReport`: what closed the session, whether
  everything is proven stopped, how each execution running at the close ended -- `ok`, `error`,
  or `unknown` -- and how its events were delivered, with a `verdict`. Nothing in it waits on a
  subscriber.

  **Events.** Each subscription, made on the builder, receives the session's events as values, in
  order, numbered from 1 (`harness::event`); one that falls behind loses its oldest and is told how
  many, and never slows the session. Their payloads are the event log's, field for field, and the
  session's own state -- starting, idle, round running, executing, closing, reported -- is among
  them. Every model call has a `CallId` and every request sent for it an `AttemptId`; each request
  is recorded once as `model.attempt`, and a round's total is the sum over its attempts. One that
  failed before an answer carries a `null` usage, and each names the `finish_reason` its response
  gave, `null` when it named none. A `200` that cannot be made a completion of --
  an Anthropic message with no content, an OpenAI reply with no choices -- is billed all the same,
  so its attempt carries the usage its body reported beside its error, and every total counts it.
  The history and event types are `#[non_exhaustive]`, so a later field or kind is not a break.

  **Keys.** `config::Secrets` resolves a session's `${VAR}` keys: `EnvSecrets` reads the process
  environment, as before, and any `Fn(&str) -> Option<String>` is one, so sessions in one process
  can each use their own key without touching the environment. `ApiKeyRef::resolve_with` resolves
  through one, and `ApiKeyError::Unresolved` is a resolver that had no value.

  The API may change on the `version/0.3.x` line until the 0.3.0 release fixes it.

- **`[providers.<name>].role-alternation`, `"relaxed"` or `"strict"`**, on both provider styles,
  with `OpenAiOptions::with_role_alternation` and `AnthropicOptions::with_role_alternation`. A
  `"strict"` provider refuses a request in which one role follows itself, as a Bedrock-backed
  Claude behind an OpenAI-compatible gateway does, where OpenAI's API accepts it and Anthropic's
  merges it. A harness session sends such a provider a conversation that alternates by
  construction:
  a turn promoted without the rest of its round is withheld where it would follow the model's
  own reply, and a round that ended on tool results is withheld whole once the next round opens.
  Each `model.call` event lists the turns `withheld`. Unset, nothing changes. (#472)
- **`Model::context_window`, `[models.<name>].context-window` in config**: the model's whole
  context window in tokens, a request and its reply together, as its provider publishes it. It
  configures nothing on the provider's side; a harness session holds each model call to it. An
  alias
  row refuses it like `max-tokens`, and a `max-tokens` at or above it is refused when an agent is
  resolved. `outrig run` ignores it.

- **An agent event log: `[events] mode = "record"`, `EventsConfig`, and `EventsMode`.** With the
  mode on, `outrig run-new` has its session write what its agent does to `events.jsonl` in the
  session's log directory (`SessionBuilder::record_events`), created readable by its owner only.
  A log that already holds a recording fails the start instead, so no two events share an
  identity.
  Each line is a CloudEvents 1.0 event whose `data` is OutRig's: each model call's manifest and
  the turns it carried, in rig's message JSON, so the file alone rebuilds what every call sent;
  each submission and how it ended; each message on the `user` channel, with its body; what each
  round used in tokens, as the provider reported it, and which model answered each call; each
  retry, and each move to another of an alias's models; and what the host did -- interrupts,
  cancels, failed liveness checks, executions it stopped waiting for, `MemoryError`s, and output
  no execution wrote. `doc/reference/events.md` is the schema, with the rule each event is
  recorded under. The file is one subscriber of the session's events, and nothing in the session
  waits for it: a writer that falls behind leaves events waiting in its subscription, up to
  4,096, and loses the oldest past that, which shows as a jump in the file's ids. The session's
  shutdown finishes the file, waiting at most two seconds, and its report says how many events
  the file lost and why; a session dropped without it finishes the file in the background.
  `merge` keeps the global config's mode when it declares one: a repository's applies only when
  the global config is silent, so a cloned project can neither start nor stop the user's
  recording.
  The mode merges like `[network].mode`, and `outrig run` ignores it.

- **`LaunchSpec::with_session_id` names the session.** The primary is named `outrig-<id>` and
  labeled `org.outrig.session=<id>`, a sidecar `outrig-<id>-<name>` with the same label, the event
  log's `source` is `/outrig/session/<id>`, and the network audit's session id is `<id>`. An id
  podman cannot name -- empty, or outside ASCII letters, digits, `_`, `.`, and `-` -- fails
  `launch` before it builds or unpacks anything. Without one, `launch` mints an id of the shape
  `outrig run` uses, as it always has. `outrig run-new` passes its session id, so its container is
  `outrig-<sid>` and `outrig clean` can find one an abrupt exit left behind (#469).

- **A thread the agent's code starts, and an item it gives a thread pool, are billed to the
  execution that started them**, as a task and `asyncio.to_thread` already were. What they
  print, the children they run, a callback and the report of one that raises, and the report of
  an exception a thread did not catch land in that execution's result, or in its background once
  it has reported. A pool's
  own threads carry no execution, so two executions sharing one each see only their own items.
  A thread started with `_thread.start_new_thread` and a pool's `initializer` still reach the
  interpreter's stderr, recorded as `output.unattributed` (#474).

- **`os.system` in the interpreter is interruptible, and its output is billed to its
  execution.** libc's `system()` ignores SIGINT for the whole process while it waits, so an
  interrupt sent then -- the user's Ctrl-C included -- was discarded, for every agent in the
  process. `os.system` is now a `subprocess.run(cmd, shell=True)` that returns the same wait
  status: an interrupt ends the execution with `KeyboardInterrupt`, and what the command prints
  lands in the execution's result like any other child's (#463).

- **Bindings: an object a process on the host holds for a session's agent.** `[bindings.<name>]`
  in config (`Config::bindings`, `Binding`, `FactoryValue`) and `SessionBuilder::bind` with a
  `BindingSpec` declare one: a description, pure-Python `requires`, a `module:callable` factory,
  literal `args` and `kwargs` in which `{ path = "..." }` is an absolute host path resolved
  against the repository's root (`SessionBuilder::repo_root`, made absolute when the session
  starts), its `..` left for the host to resolve, and `serialize` for a library that is not
  thread-safe. A session installs each requirement set once and starts one process on the host,
  before the interpreter, that holds every binding -- in the workspace's host directory, with
  the owner's environment less every variable the config names through `${VAR}`, or exactly the
  one `SessionBuilder::bindings_env` gives, shared by every binding, and with the bindings'
  packages on its import path in the bindings' order, so where two hold different versions of
  one package each imports the first one's, as the container does. It tells the agent each name
  and description in its orientation and in `runtime.bindings`, and stops the process's group
  after the drain, reported in `ShutdownReport::bindings` and `session.report` as a
  `BindingStop` naming the bindings it held; a group not proven empty, or a process not reaped
  within two seconds of `SIGKILL`, means not proven stopped, and the shutdown goes on to the
  container. A factory that raises fails the start, naming the binding and the exception, and
  leaves nothing of the process running. A binding a repository's config declares starts only
  once an `Approver` (`SessionBuilder::approver`, given an `ApprovalRequest`, answering an
  `Approval`) approves that exact declaration in that repository; the approval is remembered
  under the user's state directory by a digest of both, and any edit asks again. Without one, or
  when nobody can be asked, the binding does not start, the session runs without it, and a
  `binding.refused` event says why. With any binding, the workspace and every mount appear in the
  container at their host paths, and each binding's packages are mounted read-only under
  `/outrig/bindings/`. `Step::Packages` and `Step::Bindings` report the two new start steps.
  `[bindings]` is held to every key and value even in the global config, which otherwise sets
  aside what it cannot use: a binding is code the host runs, and one short an argument or no
  longer serialized would run something other than what the file declares.

- **Agent code calls its bindings, and every call is recorded.** Each binding is bound under its
  name in every kernel -- the primary and every one opened later -- as RPyC's proxy of its root,
  fetched at the first use, where the name is free: an input, or a builtin such as `print`, keeps
  what it is, and `outrig.bindings[name]` reaches the binding there. Agent code uses it as the
  library documents: each read, call or
  iteration step is a request that holds the calling thread, and with it the kernel's event loop,
  until the host answers; `asyncio.to_thread` keeps the loop turning. A read the binding refuses is
  an `AttributeError`, a missing or refused read is one request, and a coroutine function is refused
  as a callback before anything is sent. The inventory lists no binding; the runtime keeps its own
  reference, so rebinding the name changes nothing it uses. Requests cross through a relay in the
  session, one queue bounded in bytes to the process holding the bindings: a request that does not
  fit is refused whole, raising in its caller. The queue counts what each line holds, not what a
  frame's label claims; a frame declared past 128 MiB or whose parts outrun its label closes its
  connection, and an agent holds at most 64 connections to a binding and 1,024 requests that have
  not ended. The process is sent the number each request is held under, and a frame it reads as
  anything but that request closes its connection and ends the request `refused`; one left unread
  when its connection closes ends `cancelled`, `disconnected`; and it refuses a boundary request
  that carries no such number. Every request the process's checks see is recorded in the stream,
  under a `RequestId`: `hosted.received` before anything is decided about it, with its `Operation`,
  member, host-side type and a bounded preview of each argument -- an object named by its type and a
  reference number, never by its `repr`, and each read from the host's side, not asked of the
  object, so one that makes up the attributes it lacks, as `addict.Dict` does, is handed out like
  any other; `hosted.dispatched` before its target runs, which the
  process waits for; and `hosted.ended` with a `HostedOutcome` -- `returned`, `raised` with the type
  and the host's traceback text, `refused`, `cancelled`, or `unknown` -- and a `HostedReason`.
  Bookkeeping is recorded only when refused. A callback a library makes is `hosted.callback`, and a
  request made inside one names its parent. Under `serialize` such a request runs at once when the
  library called the callback on the thread running the call it belongs to, and is refused at once,
  saying why, when it called it from a thread of its own, since the call holds the binding's turn
  and may be waiting for that thread; the callback can catch the refusal. An interrupt ends the
  caller's wait; a call already
  running runs on, and its outcome notes the interrupt, while one still waiting for its binding's
  turn or for a connection is `cancelled` -- a callback's own call too, and not the call the
  callback runs inside. One that arrives while the answer is being read is raised
  as the call ends, and one that finds an argument's own code running as the request is built -- a
  path's `__fspath__` -- or the code that rebuilds a host exception -- a class's
  `__init_subclass__` -- or that boxes the exception a callback raised -- a property it reads -- is
  raised there. One left for a call whose callback then makes a hosted call is raised as that call,
  which is not sent. An exception a callback raised that cannot be boxed that way is answered to the
  host as a `RuntimeError` saying which exception it was and what failed, so the host's call of the
  callback ends and its binding's turn goes on, and the connection stays open.

  `close_admission` closes the relay in the same state change as the gate, and returns at once: a
  request not yet forwarded is refused, admission closed, and its caller gets an `outrig.Closed`;
  one forwarded is the binding's to finish, and the drain waits for it; and the process refuses a
  request read after the close reaches it, and cancels one still waiting for its turn. Shutdown
  drains hosted calls with executions, then stops the bindings process, and a call it cut off is
  `unknown` -- also when a program the library forked out of the process's group holds its output
  open, which the shutdown waits five seconds for. `ShutdownReport::hosted` and `session.report`'s
  `hosted` list each request that ended after the close, as a `HostedCall`, and an `unknown` one
  makes the verdict `StoppedWithUnknown`. If the bindings process dies, the session goes on without
  its bindings: `binding.exited` records how it ended, as `BindingStop::exited` does, each call it
  was running is `unknown`, and a later call raises an error that says so. The vendored RPyC is
  mounted read-only at `/outrig/rpyc` in a session with bindings, where the interpreter imports it.

- **`import outrig` in every kernel, and strict decoding into declared types.** OutRig's own
  Python package is mounted read-only at `/outrig/lib` in every session and imported by the
  interpreter ahead of the workspace, so a module of the agent's -- which has no `runtime` global
  -- reaches it too. `outrig.runtime` is the runtime of the execution reading it, decided at each
  read, so a module imported once serves every kernel, and a `threading.Thread` or a
  `to_thread` worker the execution started reads the execution's own; where no execution's
  context reaches, it raises a `RuntimeError` that says how to carry one. `outrig.bindings[name]`
  is the calling kernel's proxy of a binding, whatever its global of that name now holds, and a
  `KeyError` for a name the session has not bound. `outrig.schema` declares a type with
  `declare(T)`, which refuses at once a type outside the serializable subset -- now with
  `Literal` of str, int and bool values, and `Annotated` around any type -- naming the field. The
  `Schema` it returns decodes a JSON value strictly into `T`: an unknown key, a missing required
  key -- one whose type allows null included -- and `null` where the type has no `None` are each
  a problem, reported with its JSON path in a `DecodeError`, a path or message past 1,024
  characters shortened in its middle; a field left out takes only its dataclass default.
  `doc(text)` and `alias(name)` in a field's `Annotated` are its description and its JSON key, and
  `text()` renders the JSON Schema with every `doc()` text verbatim.
  Channel contracts take the same types, and a dataclass sent on a channel now crosses as its
  fields' values under their keys, where before the send raised.
- **`harness::HostProgram`: a trusted Python program on the host, as `outrig run-new <script.py>`
  runs one.** `HostProgram::new(config, script)`, with `args` and `repo_root`, starts the script
  as `__main__` under the payload's interpreter, isolated, with `outrig` and the script's
  directory on `sys.path`; it inherits this process's working directory, environment and stdio.
  It is a supervised child, as the bindings process is: a process group of its own, and the
  parent-death signal, so it and what it started end with this process. A script that cannot be
  opened as a file fails `start` before anything is unpacked. `RunningProgram::interrupt` and
  `terminate` send `SIGINT` and `SIGTERM` to its group -- nothing here installs a signal handler
  -- and `wait` returns a `ProgramExit`, whose `code` is the program's status or 128 plus the
  signal that ended it. The program reaches the engine over two inherited pipes that nothing it
  starts inherits: `outrig.config()` there is a frozen view of the `Config` -- each model's
  provider, effective identifier and declared window, each alias's candidates in order, each
  provider's style and base URL, `default-model`, the resolved workspace, the configured mounts
  and the events mode -- holding no key and no `${VAR}`. In a kernel, `outrig.config` is
  absent.
- **A host program owns sessions, and the engine stops what it leaves open.** In a program
  `HostProgram` runs, `async with outrig.Session(mounts=..., cwd=..., grace=...)` has the
  engine start a session with no primary agent from the program's `Config`: the image
  `default-image` names, ensured as `outrig run-new` ensures one, the configured factory bindings
  (a repository's refused, for want of an approver), and `events.jsonl` in
  `<session-root>/<id>/logs` under `[events] mode = "record"`. Making one starts nothing, and
  checks its `grace`, an hour at most. Each of its `mounts`, an `outrig.Mount(host_path,
  access="read-only")` or a path, appears in the container at its host path, so a path names the
  same file in the program and in agent code; `cwd`, a directory inside one, is where agent code
  runs. The configuration's `[workspace]` and `[[workspace.mounts]]` are the interactive
  session's and are not mounted; `outrig.config()` shows both. Its paths are checked before
  anything starts. Entering it sets
  `outrig.current_session()`; `session.events()` yields `outrig.Event` records and
  `outrig.Missed` counts, losing the oldest rather than slowing the session; `await
  session.close_admission()` returns once the gate is closed; and the exit shuts the session down,
  sets `session.shutdown_report`, a frozen mirror of `ShutdownReport` with its `verdict`, and
  raises `outrig.ShutdownException` in the program's task when the stop is not proven, an
  exception of the body kept as its `__context__`. Every control is acknowledged only once the
  engine applied it. The program and the engine greet each other with the protocol's version
  first, and a program that speaks another is refused before its script runs.

  A session the program leaves open -- it returns, raises, is killed, or ignores a signal past its
  grace -- the engine shuts down with `DEFAULT_DRAIN`; one it was still starting has its start
  interrupted where it stood. `RunningProgram::wait` returns once each has stopped, and
  `ProgramExit::left_open` lists them, as a `LeftOpen` with its `SessionEnd`: the report of one
  shut down, or whether what an interrupted start had made is proven stopped; a start that
  failed, or that the program gave up on, is listed only when that is not proven.
  `ProgramExit::code` is 3 when one is not. `RunningProgram::interrupt` and `terminate` now also
  start the program's grace, `HostProgram::grace` or `[host] grace-secs` (`Config::host`,
  `HostConfig`, default 5, at most 3600): past it, or at a second signal, the program's group is
  stopped -- `SIGTERM`, five seconds, `SIGKILL` -- and a further signal sends `SIGKILL` at once.
  Time the engine spends on a shutdown the program asked for, or cleaning up after an entry it
  gave up on, does not count. `ProgramExit` is no longer `Copy` or `Eq`.
- **A start interrupted part way has its cleanup waited for.** Each step of a session's start
  already armed the removal of what it creates before creating it; the engine now tracks each
  removal a dropped start hands over, a supervised process group dropped before it was stopped until
  it is proven empty, blocking work a dropped future leaves running, and a child process a dropped
  future owned until it is reaped -- a `buildah build` asked to stop, once it has removed its
  working containers -- and waits for all of it before it says the start is stopped. `Abandonable`
  is that wait for any caller about to exit: poll it in place of a future, and `abandon` it to drop
  the future and wait, a little longer than a stopped build's grace at most, for what that set
  going. A binding's package install that nothing awaits any more stops pip and removes its stage.
  `ConfigValidationError::WorkspaceMountHostDuplicate` refuses a host directory mounted twice in one
  session.
- **A session with no primary agent: `SessionBuilder::no_primary`.** It resolves no model and asks
  its `Secrets` resolver for nothing as it starts, and has no rounds: `Session::round` returns
  `SessionError::NoPrimary`, and `Session::user_channel`, `Session::interrupter` and
  `Session::model` return `None`, which is why each now returns an `Option`. Its container,
  interpreter and bindings, its admission, its events and its `ShutdownReport` are what a session
  with a primary has. It is `idle` from `starting` until `closing`, publishes no `agent.started`
  or `agent.stopped`, and its report lists no executions. `check` still resolves a model the
  builder names, and an agent it names must still be configured, since it chooses the container's
  image. The interpreter now starts with no kernel and builds one for each agent the
  session opens, the primary's on its main thread, so a session with none has no hidden one.
- **Child agents: an agent's code launches them, and awaits their typed results.**
  `await runtime.spawn(name, prompt=..., model=None, inputs=None, requests=None)` launches a child
  as a kernel of the session's interpreter, with its own namespace, model and rounds, which the
  engine drives. A work child takes submissions, `child.submit(inputs, result=T, attempts=3)`, one
  at a time with the rest queued, and answers each with `await runtime.complete(value)`, or ends
  one it cannot complete with `await runtime.fail(message)`. A request
  child, `requests={"fizz": outrig.Request(str, Thing, doc=...)}`, answers requests sent with
  `child.channels["fizz"].request(body)` by `await delivery.reply(value)` or `await
  delivery.fail(message)`. Each returns a handle at once: `await handle` gives an instance of the
  declared type or raises an `outrig.AgentError` -- `CompletionRejected`, `AgentReleased`,
  `AgentRequestFailed`, `RequestCancelled`, `AgentLimitReached`, `BudgetExhausted`,
  `SessionClosing` -- and `done()`, `result()`, `cancel()`, `status`, an `outrig.Status`,
  `future`, and a submission's `progress` answer without waiting; `runtime.wait` takes handles.
  What one agent gives another is a deep copy, checked against its declared type where it is
  sent, and an answer that fails its check raises in the child with each problem's path and
  counts one attempt. `await runtime.release(children)` releases children and everything below
  them, all of a batch or none of it; a child whose code never yields is reported wedged, and a
  spawn heard after its agent was released launches nothing. A spawn or a submission that would
  take more than 1 MiB to tell the engine of raises `ValueError`, sending nothing. A child has no
  user channel, and inherits its parent's tool limits but not its preamble. Every `Delivery` now
  carries an `id`.

  The engine opens a child's round when what it holds -- the requests waiting unread, and those
  it took and has not answered -- has changed since the last round opened on it, and holds
  something: a request to an idle child starts a round, a child that answered anything gets the
  next, and a request it took and left unanswered gets a round naming it. A round that leaves
  that state as it was is followed by a warning round, and when the warning round changes nothing
  either, every request the child holds is cancelled: its sender's handle raises
  `RequestCancelled`, saying the child ended its rounds without answering it, and
  `agent.request.cancelled` carries the engine's `reason`, which a sender's own cancel leaves
  `None`. A child is idle only when it holds nothing, so a request is either being worked on or
  cancelled, and `CompletionRejected` means only answers that failed their check past the attempt
  limit. A child's round whose model call fails is tried again after a wait -- as it was, when its
  code never ran, and otherwise on what is open then, so work its code finished is not given again
  -- unless the failure cannot clear, a refused key say, which fails what the child holds.
  `Config` and `Agent` gain four limits, set at the top level or under
  `[agents.<name>]`: `children_max` (64 by default, 1 to 1024) children resident at once,
  `model_concurrency_max` (8, 1 to 128) model requests in flight across the session, each holding
  its place until what it used is counted, and `requests_max` (256, 1 to 4096) unsettled requests
  per child, each refusing at once with `AgentLimitReached` rather than waiting; and
  `token_budget`, unset by default, over every agent's model calls, the main agent's included,
  checked as each request is sent, retries included, past which a child's open work ends
  `BudgetExhausted` and the main agent's round stops with a reason naming `token-budget`.
  `ConfigValidationError::LimitOutOfRange` names a key outside its range. A spawn from an agent at
  `subagent-depth-max` is refused.

  A child's events carry its own subject, `agent/c1`. New events record each launch, each
  request's steps, releases and wedged children: `agent.spawned`, `agent.request.sent`,
  `.received`, `.replied`, `.invalid`, `.progress`, `.failed`, `.cancelled`, `.settled` and
  `.refused`, `agent.released`, and `agent.wedged`. The round events gain `descendants` and
  `total`, the attempts and spend of the children a round launched, and `model.round.usage`
  records what they spent after the round ended. `ShutdownReport::requests` lists each request
  open at the close as a `RequestOutcome`.
- **`@outrig.agent` declares an `async def` as typed agent work.** Its parameters are the
  inputs, its docstring the child's instructions, and its return annotation the type of the
  result; every type is checked at the declaration through `outrig.schema`, and a function
  with no docstring, an unannotated parameter, `*args` or `**kwargs` is refused with
  `TypeError` naming it. The body is never run and never read, so a function declared in a
  submission is declared as one in a module is. Calling it binds and checks the arguments,
  launches a fresh work child whose prompt is the docstring -- never passed through
  `str.format`, so its braces stay braces and no argument's text is put into it -- gives the
  child the arguments as a submission, and returns the handle at once: `await
  analyze_code(section)` gives the result decoded strictly, or raises an `outrig.AgentError`;
  `h = analyze_code(section)` keeps the handle, and `asyncio.gather` over calls runs them in
  parallel under the session's limits. A call nobody awaits still runs. The child is released
  however the call settles, and the call settles once the child is gone, so a call past
  `children-max` fails `AgentLimitReached` at once and the next call after a release has room.
  The release does not cut the child's round: a work child's round ends before the model call
  that would follow its accepted submission, when nothing else waits, so the call that completed
  it is committed as it returned and no model call is sent to speak after it. A release gives a
  round still running two seconds to end that way, and a round whose model call outlasts them is
  dropped, as `model.round.dropped` records. (#685)
  `validate=` names a pure function called in the caller with the decoded result and the
  arguments by name, returning a list of problems; each answer runs it once, and its problems
  reach the child as decoding problems do, under the same attempt limit; one that raises ends
  the call with its exception and counts no attempt. `model=` names a configured model or
  alias, and an unknown name fails the call with the configured names listed.
  `inspect.iscoroutinefunction` is false of a declared function, and `help()` on it says that
  a call returns a handle and the body is not run. Two events bracket each call under the
  child's subject: `agent.call.started`, with the declaration's `module`, `qualname` and a
  `digest` of the source that declared it, and `agent.call.ended`, with the outcome and the
  child's usage, after the `agent.released` that ended the child.
- **`outrig.Agent` declares an agent class, whose instance is one long-lived child.** A
  subclass's docstring is the first part of the child's instructions, and each `async def` it
  marks `@outrig.agent` is a request channel of that name: the method's docstring describes it,
  its parameters make the request -- one carries its value, several a frozen dataclass
  `<Class><Method>Message` the class holds -- and its return annotation is the reply's type. The
  body is never run. Every rule is checked as the class is made, alike in a module and in a
  submission, and a class that breaks one raises `TypeError` naming the member: a missing
  docstring, `model=` or `validate=` on a method, an unannotated parameter, `*args`, a channel
  named `user` or after one of `outrig.Agent`'s own members, a channel under `staticmethod` or
  `classmethod`, a subclass changing a channel's signature, two classes of one name among its
  types; `@outrig.agent` in another class's body is refused the same way.
  `FooAgent(**inputs, model=...)` runs the class's `__init__` to its end, then its optional
  `__outrig_attach__` hook, which OutRig calls without `super()`, and only then checks its inputs
  and returns, launching the child in the background with the inputs bound in it: a constructor
  or hook that raises launches nothing and spends no model round, and a subclass `__init__` that
  skips `super().__init__` raises `TypeError`. The class's metaclass derives from `abc.ABCMeta`,
  so abstract methods hold. The child's first round, opened as it launches, is for getting ready,
  and `await foo.ready()` waits for it. A call checks its arguments, sends the
  request, and returns its handle at once, as a request on a child's channel does: one made before
  the child exists is held, counted against `requests-max`, and sent once the child exists. What
  the launch meets -- an unknown model, `subagent-depth-max`, `children-max`, the session
  closing -- raises at `ready()` and at each request, never in the constructor. The child keeps
  its names and conversation from one request to the next, and has the instance as `self`: the
  object its parent holds, whose attributes are what `__init__` stored and whose ordinary methods
  run in whichever agent calls them, while a request method called on `self` there raises
  `TypeError`. Holding `self`, the child keeps the instance from being collected while it lives,
  so release is explicit: `await foo.release()` ends it and everything it launched, settling what
  is open on it `AgentReleased`; `async with` waits for `ready()` and releases on exit; one a
  child made ends with that child; and the session's close releases every one alive. Five events
  record each instance under its child's subject: `agent.instance.started`, whose `self` says
  whether the child has the instance as `self`, `.ready`, `.released` with how and the child's
  usage, `.collected` for a host program's instance, and `.handle.collected` for a handle dropped
  before its request ended.
- **An agent class is given its facilities: `FooAgent(**inputs, facilities={"files": repo})`.**
  The instance keeps a copy of the dict as `foo.facilities`, a read-only property, and its child's
  view follows that mapping: its instructions list each entry by name and kind and no other
  binding, each entry is a global of its name where the name is free, `outrig.bindings[name]`
  reaches each and raises `KeyError` for a session binding the mapping does not name, and
  `runtime.bindings` lists the mapping as it stands, each `Binding` gaining `kind`. As the
  instance is attached, a binding's proxy in the dict becomes a reference to its binding,
  `outrig.Facility`, which `outrig.facility(name)` also makes; it resolves at each use to the
  calling kernel's own proxy, so a child's calls go over its own connections and are attributed
  to it, through any number of constructors. A plain object is the object itself, its calls
  plain Python and not evented; a proxy of a sub-object, a coroutine and a generator are refused,
  naming the entry, as are names an input or a bound class already takes, `outrig` and `self`.
  A child made without a dict -- by `runtime.spawn`, a typed call, or a constructor given none --
  sees a copy of its parent's mapping, or every binding under the main agent. The mapping is the
  agent's to change, read as it stands; its globals and instructions are made once. `agent.spawned`
  and `agent.instance.started` carry `facilities`, each `{name, kind, target, type}`, or `null`
  for the session's view. What an agent can reach is the session's either way. A host program's
  `facilities=` raises `NotImplementedError`.
- **A host program drives an agent class.** In a program `HostProgram` runs, an `outrig.Agent`
  subclass constructed on a running event loop inside an `outrig.Session`'s block -- or with
  `session=` naming one, a keyword every constructor now takes and a kernel's refuses -- launches
  a child of that session at depth 1 whose parent is the program, the subject `owner` in its
  events. It is held to the limits every child is, `children-max`, `requests-max`,
  `model-concurrency-max` and the token budget among them, and runs on `model=` or else
  `default-model`: no `[agents.<name>]` table, `default-agent` or preamble applies. The class
  reaches the child as data -- its docstring, each channel's description, and each request and
  reply type as a description of its fields, their types, their `doc()` and `alias()` markers and
  their defaults, a `default_factory` as the value it makes -- from which the child's kernel makes
  the classes again, so no code of the program's crosses. A call returns a handle of the
  program's loop at once: awaitable, with `future` for `asyncio.wait`, `result()`, `done()`,
  `status`, and `cancel()`, which returns once the request has ended. Each reply comes back as
  JSON and is decoded in the program into its own class; what the decoding finds goes back to the
  child's `reply`, which raises it, and the child's interpreter decides how the request ends, so a
  reply racing a cancel or the close has one outcome. The instance stays in the program, and its
  child has no `self`: one the program drops unreleased is released as it is collected, the
  session's exit releases each instance still alive, and `ShutdownReport.requests` in the Python
  mirror, new, lists the requests open at the close. Every request the program sends is answered,
  and each it made ends, however the interpreter ends. The owner protocol is version 2, with lines
  of up to 1 MiB.
- **A host program serves its own objects to a session's agents: `session.inject(name, obj,
  serialize=False)`.** Synchronous, before the session's entry or after, it returns `None` once
  every agent can reach the object -- `outrig.bindings[name]` in every kernel, and the global `name`
  where the name is free -- in the kernels that exist and in every one built later. The object stays
  in the program, which serves each operation agent code makes of its proxy on a thread per
  connection, never on its event loop, through the serving module `binding.py` now wraps, with the
  checks, admission, drain and `hosted.*` events a configured binding's requests have;
  `serialize=True` runs one call at a time. A name that is not an identifier, a keyword, `runtime`,
  `asyncio`, `outrig`, a dunder, one already injected or one the configuration declares a binding of
  raises `ValueError` -- or, injected before entry, fails the entry -- and an injection while the
  session starts, or once it is closed to new work, `RuntimeError`. An agent's orientation lists a
  live object by its type's qualified name and its docstring's first line, read from the class with
  nothing of the object run, and an agent already running is told of one in its next tool result.
  `Payload::BindingInjected`, `binding.injected`, records each. A live call still running when the
  session ends runs on in the program: it ends `unknown` with `HostedReason::StillRunning`, the stop
  is not proven, and the program's exit raises `outrig.ShutdownException`; a program that dies takes
  its calls with it, `unknown`, `killed`, and agent code waiting on one is told at once. A program's
  session mounts RPyC whenever the build carries it, and the program serves with that copy whatever
  `rpyc` it imports itself. The owner protocol is version 3: `inject` registers a live object, and
  `rpc`, `event`, `published` and `control` lines, each naming its session, carry the serving of its
  live objects both ways.
- **Skills: `SkillSource`, `DirectorySource` and `SessionBuilder::skill_source`.** A skill is a
  directory holding a `SKILL.md` -- Agent Skills frontmatter, then instructions -- and, optionally,
  a `skill.py`. A session serves the skills of the sources it is given, in order: the first that
  holds a name serves it, and each later copy is reported as shadowed. As the session starts, each
  skill's frontmatter, and the `# /// script` block (PEP 723) its `skill.py` opens with before its
  first statement, are read on the host with no Python run; one whose metadata is wrong is left
  out, and what was found is the `skill.discovered` event. The primary agent's instructions list
  the skills by name and description, up to 50 of them or 12 KiB, and a child's list none. In the
  interpreter a skill imports as the package `outrig_skills.<name>`, its hyphens underscores,
  whose files cross the interpreter's pipe as they are imported or read through
  `importlib.resources`: nothing is mounted for them, and the skill's directory is never on
  `sys.path`, so its own `json.py` shadows nothing. Importing its package checks the
  `requires-python` and `dependencies` it declares, and installs nothing; each failure of those
  checks is an `outrig.skills.SkillError` whose `code` says why. What a skill's own code raises
  while it is imported is raised as it was, and its report says when compiled code is why. A
  skill whose files change after its package was imported, or while one is read, is refused as
  `skill-changed`, and `outrig.skills.reload(name)` imports it again, leaving every other
  skill's modules as they were; `outrig.skills.read(name)` returns its instructions and
  `outrig.skills.catalog()` lists every skill. Each import is a `skill.imported` event, with the
  digest of the files it was made from and a failed one's code: `import-failed`, or
  `native-extension-unavailable` when compiled code is why. `DirectorySource` follows no link
  below its root, serves nothing hidden, at most 1,024 entries per skill and 8 MiB per file, and
  holds its root open from its first listing; `DirectorySource::within` keeps a repository's root
  inside the repository. A source's operation runs on a thread of its own, so one that never
  returns holds up no runtime's shutdown, and a diagnostic escapes the control characters it
  quotes.
- **Skill directives and `outrig.skills.invoke`: `UserChannel::send_directive`, and the events
  `skill.directive.received`, `skill.invocation.started` and `skill.invocation.finished`.**
  `send_directive(skill, line)` sends a `/name` the user typed: the agent's delivery of it names
  the skill as `.skill`, which is `None` on every other message, and its body is the line, or, for
  a skill with no `skill.py`, the skill's instructions followed by the line. The preamble tells the
  primary agent that such a message asks it to run the skill. In agent code,
  `outrig.skills.invoke(name, text)` returns an `Invocation` -- a handle with `id`, `await`,
  `future`, `done()`, `result()` and `cancel()`, which `runtime.wait` takes -- and calls the
  entry its `skill.py` names, `main` by default, with parameters a child agent reads from `text`:
  a typed call on the calling agent's model, whose result is the skill's parameter class,
  `outrig.skills.params(name)`, or an `outrig.skills.Clarification`, which `invoke` raises as
  `SkillNeedsClarification` carrying a question for the user. `invoke(name, params=...)` takes the
  class's instance instead and asks no model. The class is derived from the entry's signature, one
  field per parameter but those `[tool.outrig.skill] bind` fills, each with the help
  `[tool.outrig.skill.parameters]` gives it; a bound parameter gets the session's binding,
  whatever the agent's own variable holds. What a skill cannot be invoked with is refused before
  anything runs, as a `SkillError` whose `code` is `signature-unsupported`, `entry-not-found`,
  `missing-binding`, `skill-changed` or `unknown-skill`, and `outrig.skills.reload` of a skill an
  invocation is running is refused as `skill-busy`. The invocation's id is on
  `agent.call.started`, `agent.call.ended` and `hosted.received` for the calls made inside it,
  as `invocation`; `agent.call.ended` also carries `value`, a preview of the accepted result.
  `skill.invocation.finished` carries the usage of every child made inside the invocation.
- **`Payload::ModelText`, the text of a model's reply as its call returns.** Its event kind is
  `model.text`. A reply with no text, only tool calls or reasoning, records none, so a round whose
  model talks while it works records each thing it said, not only the closing reply.
- **`[agents.<name>].repo-instructions`, `"agents-md"` or `"none"`, and `RepoInstructions`.** A
  harness session's primary agent has its repository's instructions for agents at the end of its
  system prompt, after the orientation and the agent's `preamble`: `AGENTS.md` at the
  workspace's root, else `.agents/AGENTS.md`, whichever exists first. They are read inside the
  container, at the workspace's container path, as the session starts, so the prompt carries what
  the agent would see by reading the file; the read is not one of the agent's executions. Up to
  32,768 bytes are carried, cut on a character boundary, and a longer file ends with a note
  naming it and its size. A file with nothing in it is passed over for the next place; one that
  is not UTF-8 or cannot be read loads nothing, with a warning. `"none"` leaves them out, and a
  workspace with neither file, or a session with no workspace, is unchanged. The text is in the
  `preamble` of the agent's `model.instructions` event and counts against the model's context
  window. A child agent is not given them. `outrig run` ignores the key. (#672)

### Changed

- Questions accept an optional `name`, recommended in kebab-case but not restricted to it.
  Names become display IDs with collision suffixes across live sessions; omitted or blank
  names keep random IDs. Names and assigned IDs survive delegation and late refusals.

- Question events use opaque string IDs such as `q-7k3f` instead of numeric request handles,
  including delegated hop IDs. `Outbound::question_id` supplies the display ID to question
  backends; `request` remains the settlement handle. IDs are reserved across live sessions in
  one process and retained until the session ends (#1124).

- Updated the agent stack from Rig 0.45 to 0.47 (locked to 0.47.2), retaining the existing
  retry, failover, reasoning-replay, prompt-caching, and output-token limits. Rig now contains
  tool-handler panics as tool errors rather than unwinding the agent loop.

- **Breaking (events): `turn.committed` and `model.call`'s `opening` carry OutRig's own form of a
  message** (`harness::history::Message`), in place of rig's JSON, which changed with each rig
  release: `{role, parts}`, each part tagged by `type`, a reply naming its `origin`. The session
  renderer reads both, so a log written before still renders.
- **A model is sent the reasoning of the model that wrote it, and no other's.** rig sends another
  model's reasoning as plain text in the model's own turn, so a Chat Completions model no longer
  takes every provider's reasoning, and a move between two models of one style, such as two
  Anthropic models of an alias, no longer sends one's thinking to the other. Nor does thinking
  written before an Anthropic endpoint refused `drop_block` go to the calls after, which rig
  makes through a provider of another name. Each part a call leaves out is named in
  `model.call`'s `left_out` with a `reason` (`event::Omission`).
- **A host program's lines may be 256 MiB**, where they were 1 MiB, so a conversation of
  thousands of turns can be attached in one.
- **A service's result past the bound ends `returned`.** The service did the work, so
  `service.call.ended` records `outcome: returned` with the reason `result_too_large`, where it
  recorded `refused`, and agent code's `outrig.ServiceError` says the same; `refused` now always
  means the service was never called. `ServicePolicy::result_max` defaults to 64 MiB, where it
  was 16 MiB, the bound on the other direction's lines: a result's cost is the interpreter's
  memory, which every agent shares, and 64 MiB of small JSON objects decodes to about 700 MiB.

- **A schema with `additionalProperties` takes other arguments by name.** A service method whose
  `params` sets `additionalProperties` to anything but `false` renders `**arguments` after its
  named parameters, and what it takes reaches the service beside them.

- **Agent calls and requests end.** The preview events `agent.call.settled` and
  `agent.request.settled` are now `agent.call.ended` and `agent.request.ended`, with payload
  variants `Payload::AgentCallEnded` and `Payload::AgentRequestEnded`. An answer to a request
  that already ended raises `outrig.RequestEnded`, formerly `outrig.RequestSettled`. Event
  fields and terminal outcomes are unchanged; event consumers and Python callers must use
  the new names.

- **A round's stop is a `RoundStop`, not a text.** `RoundEnd::stopped`, `RoundFacts::stopped` and
  `model.round.completed`'s `stopped` carry `harness::RoundStop` -- `ToolCallMax { max }`,
  `TokenBudget { budget }`, `NoRoom { reason }`, `ModelRequestLimit { spent, limit }`,
  `Accepted { submission }` or `Released` -- whose `Display` is the text they carried before, and
  which the event records as an object with its `kind`, so an owner reads why a round stopped
  without parsing it.
- **The interpreter program is a file of the `outrig` package.** A session's `python3` ran it
  from a `-c` argument, which Linux caps at 128 KiB and which it had grown to within 5% of. It is
  now `outrig/_interpreter.py` in the package every session mounts at `/outrig/lib`, run by its
  path, and the package's digest covers it, so a kernel runs the program its build carries.
  `/outrig/lib` stays where it was on `sys.path`, and the program's own directory is not on it. A
  traceback through the program's code names that file and quotes its lines, where it named
  `<interpreter>`. `import outrig._interpreter` raises `ImportError`, since the program is not a
  module, and a `multiprocessing` child started by `spawn` or `forkserver` runs none of it, as
  before.
- **Every public item of `harness` has rustdoc**, the payload fields of `harness::event` and
  what `harness` re-exports included, and `missing_docs` warns on one added without. The crate's
  front page shows a session started with `SessionBuilder::no_primary`.

- **A decorated call's child is briefed as that call.** Its instructions name the call
  (`city_fact(country: str) -> Fact`), hold the docstring and the result type's schema, and speak
  of one submission; its opening names the submission and inputs only. No child is told it has no
  user channel.
- **`RemoteModelMissingIdentifier` names the style the model is called with**, its own or its
  provider's, and its message says `style=` where it said `provider style=`.
- **Breaking: `style = "openai"` is `style = "chat-completions"`.** The style is named for its
  protocol now that a second OpenAI request format is a style. The Rust names follow:
  `LlmProvider::OpenAi` is `LlmProvider::ChatCompletions`, `LlmProvider::openai` is
  `LlmProvider::chat_completions`, and `OpenAiOptions` is `ChatCompletionsOptions`.
  `LlmProvider::style` returns `"chat-completions"`, and the unknown-style error lists
  `chat-completions`, `responses` and `messages`.
- **Breaking: `style = "anthropic"` is `style = "messages"`.** `style` names the protocol each
  model on a provider is called with, and the protocol is Anthropic's Messages API, not only
  Anthropic's own endpoint: a model on a gateway reaches it the same way (#796). The Rust names
  follow: `ApiStyle::Anthropic` is `ApiStyle::Messages`, `LlmProvider::Anthropic` is
  `LlmProvider::Messages`, `LlmProvider::anthropic` is `LlmProvider::messages`, and
  `AnthropicOptions` is `MessagesOptions`. `outrig config init` and the startup banner say
  `messages`, and a model row's own `style` takes the same values a provider's does.
- **The agent loop runs on rig 0.45** (`rig-core` 0.40 before), through the `rig` facade over
  `rig-core`, `rig-agent`, `rig-reqwest` and `rig-http`, and the minimum supported Rust is 1.97.1.
  No type of rig's crosses the public API, as before. What a session's record and its rounds show
  of the move:
  - `turn.committed.messages` is rig's JSON, and its shape changed: every content item is tagged
    by `type`, a tool call's id and a result's `call` are objects, and a model's turn carries the
    `origin` that wrote it and the `stop` it ended on. `scripts/render-session.py` renders both
    shapes. See `doc/reference/events.md`.
  - `usage.input_tokens` counts cached input on every provider. Anthropic reports what its cache
    read and wrote apart from `input_tokens`, and rig now adds them in, as OpenAI's own count
    does; `cached_input_tokens` is still reported beside it, and `total_tokens` is unchanged.
  - The published ceiling of an Anthropic identifier is rig's catalog's, which lists more models
    and newer numbers: `claude-sonnet-4-6` is 128,000 tokens where rig 0.40 said 64,000, so a
    model row without `max-tokens` sends that, and a larger configured value is lowered to it.
  - A reply cut off at the output ceiling that holds reasoning and nothing else fails the round,
    with rig's error naming `max_tokens` as the remedy, where it used to end the round with the
    reasoning as `RoundOutcome`'s. A reply the model ended itself after thinking still does.
  - A reply an OpenAI-style provider answered in `refusal` with a normal stop is the model's
    reply, where it used to be retried as unusable.
  - Anthropic's thinking-binding beta (`thinking.block_binding = drop_block`) is asked for the
    models rig's catalog says bind their signed thinking to the conversation -- `claude-sonnet-5-5`,
    `claude-opus-5` and later, `claude-fable-5-1` -- rather than for every Anthropic model. An
    endpoint that refuses it is still sent the call again without it.
  - A round's opening after a turn's results goes in the same user message as those results on
    Anthropic's wire, since rig sends adjacent user messages as one; on OpenAI's wire the results
    are `tool` messages the opening follows, as before.
  - A tool call naming no tool is answered with a note naming the tools, and the round goes on,
    as before; the other calls of its batch are answered as not run, which is rig's rule for a
    batch with an invalid call in it, where they used to run. A call whose arguments are no JSON
    object is answered with a note saying so, and still counts against the round's tool-call cap.

- **`Abandonable::abandon` returns whether the cleanup it waited for is proven done.** It returns
  `Result<(), Vec<String>>`, the reasons being one per piece that failed or was still running when
  the wait ended, so a caller can tell a stopped start from one not known to be stopped.
- **`[[workspace.mounts]].container-path` is optional, and defaults to the resolved
  `host-path`.** `MountConfig::container_path` is replaced by `declared_container_path`, which
  is `None` when the config left it unset, and `resolved_container_path(repo_root)`. A session
  with a binding requires every mount at its host path; a declared one that differs, and a
  `workspace.container-path` that differs, is a `ConfigValidationError::BindingContainerPath`
  naming the key. At the start, a container path that resolves on the host to the directory
  mounted there counts as its host path.

- **`Outrig::launch` labels its primary `org.outrig.session=<id>`**, with the id its name carries.
  The sidecars it starts already carried it; the primary did not, so `outrig clean` could not
  find a library session's primary once no record named it. A machine-wide `clean` now lists a
  library session's running primary as a stray with no record, and removes a stopped one older
  than the cutoff, which `--rm` leaves behind only when its own cleanup failed.

- **`outrig` depends on `rig-core` and `reqwest`**, privately: no type of either appears in the
  public API. Through their `rustls` features the library now links `aws-lc-sys`, whose build
  needs a C compiler for the target. `outrig-cli` already did, so a build of the binary needs
  nothing new. A cross-check of the library alone does: for `x86_64-unknown-linux-musl`, point
  `CC_x86_64_unknown_linux_musl` at `musl-gcc` (from `musl-tools`).

- **Every `Outrig::launch` mounts OutRig's static CPython** read-only at `/outrig/python`. The
  interpreter is embedded in the build: `build.rs` downloads a pinned `python-build-standalone`
  release, refuses it unless its SHA-256 matches and its interpreter is a static ELF64 for the
  target, and caches the download under `$XDG_CACHE_HOME/outrig/downloads`. The first launch on a
  machine unpacks it under `$XDG_CACHE_HOME/outrig/python`, and a cache on a `noexec` filesystem
  is refused with a message naming `XDG_CACHE_HOME`. There is no opt-out: on this line a session
  is a Python session. Its threads, child interpreters' included, get an 8 MiB default stack, so
  deep recursion on one raises `RecursionError` rather than crashing with `SIGSEGV` (#464).
- **Building `outrig` needs network once, or `OUTRIG_PYTHON_ARCHIVE`.** A build that cannot fetch
  the archive warns and embeds nothing (`OUTRIG_REQUIRE_PYTHON=1` makes that an error), and every
  `Outrig::launch` in the result fails with `OutrigError::Configuration` saying why. The embedded
  archive adds about 36 MB to a binary that links the crate.
- **The build also embeds RPyC 6.0.2**, the library that carries requests between the agent's
  interpreter and the libraries hosted in a process on the host. `build.rs` fetches the pinned
  wheel, verifies its SHA-256, and embeds its members as a tar; the first use unpacks them under
  `$XDG_CACHE_HOME/outrig/wheels`. `OUTRIG_RPYC_WHEEL` names a local copy for a build with no
  network, and a build that cannot fetch it degrades as one without the Python payload does.
- **`/outrig` is reserved inside the container.** `Outrig::launch` refuses a workspace or mount
  whose container path is `/outrig` or under it, with `OutrigError::Configuration`.

- **`resolve_mcp_env` returns `ResolvedEnvValue`s, and `resolve_mcp_env_values` and
  `EnvValue::resolve` are gone.** The old `resolve_mcp_env` and `EnvValue::resolve` each handed
  back a value resolved from a `${VAR}` reference as a plain string, which `with_env` passes on
  podman's command line -- readable by every local user through `/proc/<pid>/cmdline` while
  podman runs -- and shows as written in the `Process`, `Canceled`, and `Spawn` errors, the `-v`
  transcript, and the `outrig::process` debug trace. `resolve_mcp_env` now returns what
  `resolve_mcp_env_values` did, so a call to the latter only needs renaming. Hand the result to
  `ContainerCreateOptions::with_resolved_env` or `ExecOptions::with_resolved_env`, which pass
  such a value by name and show it as `KEY=${VAR}`. `ResolvedEnvValue::resolve` replaces
  `EnvValue::resolve`: it takes the `EnvValue` by value, and `value()` reads the result.
  `with_env` still takes plain strings, passed and shown as written, for values the caller
  chose. Nothing outrig runs itself changes: its own paths have kept each reference since 0.2.1.

- **Breaking: `env` on `ExecOptions` and `ContainerCreateOptions` holds `ResolvedEnvValue`s.** The
  field was a `BTreeMap<String, String>` with the references `with_resolved_env` had resolved kept
  in a table beside it, so a caller who copied `options.env` into `with_env` -- to exec in a
  sidecar with the environment it was created with, say -- left the table behind. The value then
  went on podman's command line, readable through `/proc/<pid>/cmdline`, and into the `Process`,
  `Canceled`, and `Spawn` errors, the `-v` transcript, and the `outrig::process` debug trace.
  The entry now carries its reference, so a copy keeps it and the table is gone.

  To migrate, a read of `options.env["K"]` becomes `options.env["K"].value()`, and
  `env.insert(k, v)` becomes `env.insert(k, ResolvedEnvValue::literal(v))`. A
  `with_env(options.env.clone())` no longer compiles; it becomes
  `with_resolved_env(options.env.clone())`, the form that keeps a reference passed by name and
  shown as `KEY=${VAR}`. `ResolvedEnvValue::literal` is new: it never claims a reference, so a
  string shaped like `${VAR}` stays text. `with_env` still takes plain strings and passes and
  shows each as written.
  An entry a caller replaces in `env` is whatever its new `ResolvedEnvValue` says.

- **`ConfigValidationError::BuildImageNameInvalid` carries the `BuildImageNameError` it reports,
  and is `#[non_exhaustive]`.** The variant gained a `reason` field, so 0.2's one-field shape
  no longer matches or constructs. Match it with `BuildImageNameInvalid { image, reason, .. }`
  and read `reason` for the cause, instead of calling `check_build_image_name(&image)` again. To
  build one, use `ConfigValidationError::build_image_name_invalid(image, reason)`, since a
  struct literal for a non-exhaustive variant only compiles in this crate. The message is the
  same text as before, now built from `reason` with no second check. `reason` is a field and not
  a `source()`, as its text is already in the message.

- **`OutrigError::McpService` is `McpCallToolFailed { name, source }`, and names the server.** A
  failed `tools/call` reported `mcp service: Transport closed`, with nothing to say which server
  it came from, where `McpToolsListFailed` has always carried the name. The variant is renamed
  and gains the `name` field, and is `#[non_exhaustive]`. A pattern on `McpService(e)` becomes
  `McpCallToolFailed { source: e, .. }`, and `name` is the server's local name. The message is now
  `mcp server "fs" tools/call failed: Transport closed`. The `outrig mcp` proxy's tool result,
  which prepended `backing server `fs` call failed:` to say what the error did not, now reads
  `outrig: ` followed by that message, so the server is named once.

- **Breaking: `ImageConfig` has no public field.** `image_name`, `build_args`, `security` and `mcp`
  join `dockerfile` and `context` behind accessors, so no sequence of setter calls leaves a config
  that `ImageConfig::source` rejects. `image_name` was the way in: assigning it on a build-source
  config left the name and both paths set, and `LaunchSpec::from_config`, `compute_tag_for`,
  `ensure_image_for` and `ensure_tagged_image_for` then panicked inside the library.

  To migrate, an `image.image_name` read becomes `image.image_name()`, an `Option<&str>`, and a
  write becomes `image.set_image_name(name)`, which 0.2.2 added. Each of `build_args`, `security`
  and `mcp` becomes a getter, `x()`, and an in-place writer, `x_mut()`:
  `image.mcp_mut().insert(..)`, or `*image.security_mut() = security`. The TOML and JSON Schema
  keys are unchanged.

### Removed

- **`style = "mistralrs"` and the config surface behind it**, deprecated in 0.2.0:
  `LlmProvider::Mistralrs`, `MistralrsDeviceSpec` and `MistralrsDeviceParseError`, the six
  `Model` weight fields (`model_id`, `model_path`, `model_file`, `revision`, `context_length`,
  `device`) and `Model::resolved_model_path`, `Config::model_cache_root`, and the nine
  `ConfigValidationError` variants that policed them (`Mistralrs*` x7,
  `RemoteModelHasMistralrsField`, `ModelCacheRootNotAbsolute`). Every type involved is
  `#[non_exhaustive]`, but code naming a removed item stops compiling.

  A config that still carries any of it loads, as one written for any other outrig does: each
  weight key and `model-cache-root` is a key this build does not know, set aside with a
  `ConfigWarning`. A `style = "mistralrs"` provider is a value it cannot use, which the global
  config sets aside with a warning, leaving any model that names it without a provider, and any
  other file refuses with `OutrigError::Config`. A strict parse of the types, `toml::from_str`
  included, still refuses all of it.

  With it goes the one provider a repo config could declare. Every remaining style carries an
  `api-key`, which 0.2.2 keeps to the global config, so a repo config declares none and
  `Config::validate_as_repo` refuses any with `ConfigValidationError::RepoProviderApiKey`.

  Run local models under an OpenAI-compatible server and point a `style = "openai"` provider at
  its `localhost` `base-url` -- see
  [Local models](../../doc/concepts/llm-providers.md#local-models).

### Deprecated

- **`style = "openai"`** is still read, as `chat-completions`, with a `ConfigWarningKind::Deprecated`
  warning that names the new value. A later release will remove the spelling. Without it a 0.2.x
  global config would lose its `openai` provider and every model on it.
- **`style = "anthropic"`** is still read, as `messages`, with a `ConfigWarningKind::Deprecated`
  warning that names the new value, on a provider and on a model alike. A later release will
  remove the spelling.

### Fixed

- Retained state survives refusal resends and persisted result withholding. Imported instances
  remain inert, separately counted overlays in later call manifests, so re-exports reconstruct
  calls on both sides of attachment. Replacing an uncommitted opening retires its overlays
  without charging stale state to the next round's mandatory prompt.

- Repeated question names advance a shared suffix cursor instead of rescanning earlier
  reservations. Explicit suffix collisions are still checked, and cursor state is released
  with the last reservation for its normalized name.

- Question events retain explicit links to numeric transport requests: `request` on asks and
  `hop_request` on delegated hops. Forwarded requests remain correlatable even when their target
  defers publication. The interpreter's channel callback holds its channel table weakly, so
  session teardown releases the table and question-ID reservations.

- Interrupts end a child kernel's skill import waiting on the host, discard late answers, and
  allow a fresh import to retry, while preserving execution ownership. Retire requests before
  their final interrupt check so an arriving answer cannot silently discard an interrupt. Allow
  GC finalizers to make nested requests during retirement without deadlocking, including when
  the nested wait is interrupted (#699).

- A trailing bare Python expression nested past the recursion limit now compiles and echoes its
  value, just as the same expression assigned to a name runs (#680).

- Forced child-question terminations bound diagnostic previews without rejecting settlement;
  oversized provider failures keep their typed error and full cause on the asker's handle (#1070).

- Child questions suspend and resume work without consuming a stale warning or retaining a running
  status while idle. Publish settlements atomically before waking either endpoint, preserve delegated
  cancellation/release errors, reject oversized answers before committing them, and prevent an
  asker released during construction from publishing a new question (#1070).

- Keep question exception inspection non-observing: standard `asyncio.wait` with
  `FIRST_EXCEPTION` leaves unread notices intact until await/result acknowledges the decline.

- Fix question-handle waits and observation, validate custom backend withdrawal replies and
  authorize recovery by the actual asker. Preserve host settlement receipts through cancellation
  and reclaim withdrawn questions that were never received.

- Header expansion failures now report only the header name and resolution error, never
  a template's literal credential text. Repository template allowlist checks use membership
  sets rather than scanning previously missing names, preserving source-order diagnostics
  without quadratic work for large templates.

- **Late-usage events are documented as inactive.** `model.usage.replaced` and
  `model.usage.refused` are defined and their ledger behavior is tested, but neither is
  currently published: model calls are non-streaming and no provider billing callback
  reports late usage. (#763)

- The library agent retries connection failures while reading a successful response body,
  honoring `Retry-After` and the full retry budget before failing over. Incomplete bodies are
  recorded as failed attempts, and complete responses retain their usage accounting (#676).

- `Container::stop` counts a container removed while it ran as stopped. An entrypoint sidecar
  whose server had just exited could be removed by its `--rm` between podman looking it up and
  stopping it, and podman then reported it missing past `--ignore`, which left a session not
  proven stopped. A stop by id, which the engine never hands out twice, reads missing as gone.

- Content-policy refusals (`content_filter` and `refusal`) no longer spend unusable-response
  retries resending the same request. They remain recorded failures for the failover chain
  to handle, whether the refused reply is empty, contains text, or cannot be decoded (#766).

- Anthropic requests from the library loop (`run-new`, host programs and `harness`) now ask
  for five-minute prompt caching: a moving top-level marker and breakpoints on the last tool
  definition and system block. Calls between history cuts can read back the preceding call's
  prefix instead of paying full input price for it (#751).

- Request children, including agent class instances, are told to end their round to wait for the
  next request, rather than block in `receive()` on one channel while another has work waiting.
  Their instructions explain that receives wait only on their own channel and distinguish
  waiting for requests from waiting for tasks they started. A child's `submit_python` description
  names its owner's release or the session's close, not a user's Ctrl-C. (#856)

- An agent class instance cannot hang its first round on an empty request-channel `receive()`,
  leaving its owner waiting forever at `ready()` or `async with` entry. The receive now raises
  with instructions to end the round; queued requests still work. The opening message explains
  that the first round is for preparation and ending it signals readiness.

- **A failed round's error says what became of your messages.** The advice it carried was written
  from the agent's side -- "The messages it was told of are still waiting; send another to try
  again" -- where "it" was the agent and "told of" meant the model had been told how many messages
  waited, not what they said, so the sentence never said that the messages were unread, that they
  stay queued, or that sending any message starts another round. All four forms now speak to the
  person who sent them, and none says "round" or "told of": a call that failed before any Python
  ran says `a model call failed: <cause>. Nothing ran and the agent has not read your messages,
  which are still queued. Send any message to try again`; one that failed after Python ran says
  what ran is kept in the conversation and to send a message that continues rather than a copy of
  an earlier one, which would ask for that work again; and a failure that does not clear -- a key
  every model refuses -- says that sending another message fails the same way until the cause is
  fixed, and to fix what the error names and then start a new session. The text reaches a `run-new`
  user as `[outrig] error: ...` and is the `error` of `model.round.failed`. A child's parent, which
  can neither fix a key nor start a session, is told the cause of a terminal failure without that
  advice. (#848)

- **A call the provider rejects as over its input limit is sent again smaller.** A gateway or
  provider whose own limit is below the model row's `context-window` -- a LiteLLM proxy capping a
  model at 200,000 tokens in front of a row set to 1,000,000 -- rejected a call that fit the
  window with a `400`, which ended the round in `model.round.failed` and left the agent idle with
  nothing in the session to send less. Now a `400` whose body says the request was over the
  limit (what rig reads as a context overflow -- OpenAI's `context_length_exceeded`, a `413`, and
  the phrasings it knows -- plus LiteLLM's `ContextWindowExceededError` and Anthropic's "exceed
  context limit")
  holds that model to a window below the request rejected -- the limit the body names when it
  does, otherwise a quarter below the request -- for the rest of the session, with the reply's
  reserve and its `max_tokens` at most a quarter of it, and the call is assembled again for it,
  cut where it has to be, and sent, at most three times for one call before the rejection ends
  the round as before. The resend is recorded as a `model.call` whose `budget.window_source` is
  the new `rejected`. (#833)

- **A child whose rounds keep failing before its code runs stops after five, and fails what it
  holds.** Such a round was opened again with what it opened with, for as long as the session
  lived: the wait between rounds was capped at 60 s, the count of rounds never was, and the
  conversation keeps nothing of a round that failed, so each one sent the provider the same
  request. One a provider refuses on every attempt -- an empty reply with finish reason
  `content_filter` -- cost a round a minute, and the parent heard nothing. In one session a
  single child ran 603 rounds over 5.8 hours on a view that never changed, about 82M input
  tokens, and four others did the same. Now the fifth round in a row to fail ends the child's
  model as one that can answer nothing, as a key its provider refuses does: what the child holds
  open, and anything sent to it after, ends `failed` with the error named, finish reason
  included, and no call is made again. A round that runs ends the count. A request the host
  ends before its child has read it -- for this, a key the provider refuses, or a spent budget --
  is also taken out of the child's queue, where its copy had stayed for a child that would never
  read it, so a parent that goes on sending leaves nothing behind. A provider outage that
  outlasts the five rounds, about 30 s of waiting plus each call's own retries, ends the child
  the same way, where it used to wait the outage out. (#757)

- **`help(runtime)` in a child names only what that child has.** A work child's runtime carried a
  two-line docstring deferring to `help(Runtime)`, and `Runtime` is bound in no kernel, so
  following it raised `NameError`; the text deferred to described `runtime.channels["user"]`,
  which no child has. Each kind of agent now has a runtime class with a docstring of its own, the
  shared text around one paragraph that names that agent's channels: the primary's user channel,
  a work child's `complete` and `progress`, and a request child's own channels, which says it has
  no `complete`. Request children get `RequestRuntime`, where they used to share the primary's
  `Runtime`. A runtime also takes `__slots__`, which keeps `__dict__` and `__weakref__` -- a
  tenth of the 8 KiB `help` bound, and of no use to the agent -- off the page, so all three fit
  whole as `0003-10` decided `help(runtime)` should. (#686)

## [0.2.4](https://github.com/tgockel/outrig/releases/tag/outrig-v0.2.4) - 2026-12-02

The fourth patch release since 0.2.0, nearly all fixes. Every change to the public surface is
additive, and no requirement moves: `image::with_build_cleanup` (#990),
`image::refuse_session_dir_in_build_context` and
`image::refuse_session_registry_entry_in_build_context` with three new
`OutrigError::Session*InBuildContext` variants (#909, #919, #921), and
`McpStartupFailure::stderr_may_be_lost` (#727). Several fixes change what a consumer sees without
asking. Session containers now run under podman's `--init`, so the engine host needs a working init
binary, and a bind covering `/run/podman-init` is refused (#941). `NetworkInterceptor::attach`
refuses a borrowed container whose bounding set holds `CAP_NET_ADMIN` (#887), and `Container::pid()`
errors once its container has exited (#630). A running-state probe that cannot query podman returns
the error rather than reporting the container stopped (#877). A build whose context was edited and
put back while it ran is refused as `BuildContextChanged` (#734). Build cache keys now cover hard
links and the routes `COPY` takes through symlinked directories, so some contexts rebuild once after
upgrading. The rest are fixes, each described below.

### Added

- `image::with_build_cleanup` lets a command wait for graceful build-process stops after
  its cancellation race resolves, before shutting down its Tokio runtime. (#990)

### Fixed

- Build cache keys now refuse incomplete optional intermediate-directory walks when the root
  remains searchable. Named children can still be copied through an unlistable directory, so a
  fixed marker could reuse a stale image after edits. Unsearchable optional roots retain the
  terminal-only COPY accommodation. (#1127)

- Build cache keys and stamps now also walk the directory selected when a copied symlink is an
  intermediate path component. Nested links retain the written COPY route even when physical
  traversal before `..` selects a different directory than terminal resolution. Session admission
  checks these routes too. Inaccessible optional referents are stamped without aborting a build,
  and positive route-sensitivity scans are reused along the proven directory paths. (#1118)

- Build cache keys and stamps now cover the file `COPY` reads through a symlinked directory.
  A relative link inside the directory is resolved from the route `COPY` named as well as from
  its physical location, so an edit to an ignored target of either route changes the key, and
  so does which of the two targets exists. (#1102)

- Git-listed symlinks to ignored directories now include the referent's hard-link topology in
  build cache keys, preventing reuse of images built from independent file copies. Partners
  outside the referent do not affect its topology, and keys remain stable across checkouts. (#956)

- Intermediate symlinks in copied context paths now resolve before `..` is applied,
  while terminal link targets are still cleaned against their textual parents. The cache key
  and build stamps cover the file `COPY` actually reads under ignored directories, including
  paths with repeated terminal-link lookups. (#1031)

- Session directories equal to a build context root now offer only relocation, since ignore
  rules cannot exclude the root even in a Git-owned context. (#1033)

- Session paths excluded by missing skip-worktree `.gitignore` files are admitted inside
  build contexts, matching the context hasher while preserving literal-path handling and
  file-shaped registry-entry checks. Tracked entries that expose directory creation or
  session-output shape changes, including deleted tracked ancestors, are refused before metadata
  publication. Ancestors above a subdirectory context do not veto safe session writes. Both
  on-disk and indexed ignore rules retain their owning repository's boundaries; indexed exemptions
  use only ignore sources loaded by the context's Git file listing. Admission's cached, ignore,
  and source probes use the entered hasher trees' effective Git routing, including relative
  worktree, Git-directory, and index paths. Cached ancestor checks retain outer-tree inputs while
  gitlinks and real embedded repositories delegate safely. Whole-tree vetoes observed while
  temporary probe directories exist remain binding after cleanup. Overlapping directory routes
  from unmerged indexes must each exclude session writes; unchecked gitlinks do not grant
  exemptions. (#1026)

- Session-path build-context refusals outside Git now offer only relocation, rather than
  ineffective `.gitignore` advice. Git contexts retain their ignore remedies. (#1022)

- Directory swaps on the path of a copied symlink are now detected even under ignored
  directories or `.git`, preventing a restored context from caching the replacement image
  under the original key. Adding or removing an entry directly in a traversed directory
  also refuses the build; unrelated ignored descendants remain unstamped. (#1016)

- An unignored `sessions/` directory stays in the build cache key when its new, ignored
  children make Git report the directory as excluded; auto sessions no longer trigger a
  false `BuildContextChanged` before building. The ignored-directory check also honors absent
  skip-worktree ignore rules without scanning the full index per directory or modifying the
  active split index. Literal wildcard-looking directories use a disposable worktree so
  indexed ignore-source paths cannot suppress Git's exact-path answer. Nonregular ignore
  sources, unreadable ancestor rules, and relative excludes/config paths retain Git's original
  behavior; inaccessible ignore files outside the context's candidate ancestors are not probed.
  (#1002)

- Streamed engine tracing runs on blocking workers, preserving output backpressure without
  blocking the async executor that must drive build cancellation. (#990)

- Startup failures no longer claim an entrypoint-stdio MCP server was silent when its stderr
  may have scrolled out of the container log's 64 KiB recovery window. (#945)

- A rejected nft redirect transaction no longer reports an incomplete network attach rollback
  when its table was never created. By-name cleanup accepts confirmed absence, while failed
  listings and tables still present remain cleanup errors. Cancelling this shell-based cleanup
  kills its entire process group rather than leaving an nft child running. (#925)

- Ignored session paths reached through an admitted build-context symlink are now refused
  before hashing or building. The error names both the session path and the symlink, including
  links through nested repositories or ignored referents. Unwritten dangling children and
  unrelated unresolvable referents remain allowed, including descendants of file-shaped log
  outputs. (#921)

- Session paths inside entirely ignored build contexts are now refused before building,
  including nested repositories where the cache key falls back to hashing the whole tree.
  These refusals explain why an existing ignore rule is ineffective and advise moving the path
  outside the context or retaining a non-ignored input in the affected tree. (#920)

- The session build-context guard now supports file-shaped registry entries, without treating
  directory-only ignore rules as excluding symlinks. Its errors advise moving `--session-root` or
  ignoring those entries, rather than suggesting the ineffective `--session-dir` remedy. (#919)

- **Canceled builds retain their cleanup retries after the CLI exits.** The detached
  working-container and temporary-tag removals retry in order in their own process,
  with bounded per-removal budgets and no backoff for an already absent target.
  Transient shell-spawn failures remain retryable, and each cleanup attempt gets
  its own process-group watchdog deadline. (#916)

- **Network interception now refuses borrowed containers with bounding-only `CAP_NET_ADMIN`.**
  Both effective and bounding capabilities are inspected, preventing a non-root process from
  regaining the capability through a setuid-root helper and removing the redirect rules. (#887)

- **Oversized IPv6 DNS answers now give IPv4 clients a TCP-retry signal.** When a
  resolver's UDP answer exceeds the client's IP-family datagram limit, the interceptor
  returns a matching header and question with TC set instead of silently losing the
  reply. The discarded answer installs no name bindings. (#885)

- **Running-state probes now propagate Podman query failures.** Only an explicit missing
  container is treated as absent; engine errors and malformed responses no longer report
  a stopped container. (#877)

- **A poisoned network audit log now warns owners with earlier recoverable write failures.**
  If another owner's failed rollback poisons the shared writer, later refused records carry
  the integrity warning alongside the original write error, without double-counting losses.
  (#832)

- **A failed transcript write no longer silences live build or pull output.** If the `-v`
  transcript cannot be written (for example, because the disk is full), later lines still
  reach stderr, including through the transcript's mirror. The warning remains once per
  stream, and the command's own result is unchanged. (#787)

- **Git build-context cache keys no longer rehash subtrees through ancestor symlinks.**
  Ordinary directory descent shares cycle detection and content hashes with symlink
  resolution, so nested links to parent directories read each file only once per listing
  pass. Payload edits still invalidate the cache; contexts with directory cycles may rebuild
  once because their keys change. Acyclic contexts retain their keys. (#747)

- **Git build-context cache keys now distinguish hard links from independent copies.**
  Replacing identical regular files with a hard-linked pair invalidates the image cache,
  including pairs split across nested repositories, submodules, or subtrees hashed whole.
  Breaking the pair restores the original key; links to paths outside the keyed context
  have no effect, and inode numbers are not hashed. (#746)

- **Session containers now reap orphaned exec workloads.** Primary containers (including
  network-held startup) and exec-stdio sidecars use Podman's `--init`, normally catatonit, as
  PID 1 instead of `sleep infinity` alone. Orphaned children are reaped rather than accumulating
  as zombies until the container's PID limit prevents further work. The engine host must have
  a working init binary; a missing or incompatible one fails startup with Podman's error.
  Workspace and extra binds covering `/run/podman-init` (including all of `/run` and its
  common `/var/run` alias) are refused before normal or network-held launch, with an error
  naming the mount and directing users to mount only the needed subdirectory instead.
  Immediate SIGKILL teardown and entrypoint-stdio sidecars are unchanged. (#941)

- **A build whose label commit lost a reused layer to a concurrent build now tries the commit
  again.** containers/storage reuses a layer already in the store rather than writing an identical
  one -- two builds of the same content, each committing the same empty top layer, is the ordinary
  way to reach that -- and creates the image record naming it afterwards, outside the same lock. A
  removal landing in between leaves the record pointing at a layer the store no longer has, and
  buildah fails the commit with `creating image "<id>": layer not known`. The removals outrig
  issues are of exactly that shape: every build ends by removing its temporary tag, so two
  `outrig build`s sharing a store can do this to each other, and six e2e tests sharing one did.
  The commit is now reissued up to twice, 250 ms apart and doubling, when buildah refuses it that
  way -- the layer it tried to reuse is gone by then, so the next attempt creates its own, and the
  working container a failed `commit --rm` leaves where it was makes the retry the same command
  against the same container. Every attempt re-probes the target tag first, so a build that loses
  #393's race during a backoff skips its commit rather than re-pointing the tag over the winner's
  image, and its working container is removed instead of committed; a forced rebuild (`no-cache`)
  skips that probe on every attempt, as it already did on the first. Every other commit failure
  still fails the build on the first attempt. (#728)

- **An exec-stdio MCP server whose startup fails with an empty stderr file now says the output
  may have been dropped.** podman can return the exit status of a process that exits within
  milliseconds without the stderr it wrote (#422), and a `podman exec` session keeps no container
  log, so #422's recovery -- which refills `<server>.stderr` from that log -- has nothing to read
  for one of these. The failure arrived as an exit status beside `(empty)`, which reads as a
  server that said nothing at all. `McpStartupFailure` now carries `stderr_may_be_lost`, set when
  the transport exited, the tail is empty, and nothing could account for the silence, and its
  `Display` adds a `note:` line saying the file may not be everything the server wrote. An
  entrypoint-stdio server is unaffected: its container log is read first, and a log holding no
  stderr confirms the silence, so no note is added. Where that log is missing -- an SELinux host,
  a log path podman and conmon cannot be given -- the note is added for the same reason an exec'd
  server gets it. (#727)

- **A build whose context was edited and put back while buildah ran is no longer saved under
  the original key.** buildah reads the context at each `COPY`, and the check after the build
  compared only the key hashed before it with the one hashed after, so an edit made during an
  early `RUN`, taken by the `COPY`, and undone before the end -- a `git stash` and `git stash
  pop`, a branch switched away and back -- left an image holding the edit tagged as the original
  content. The inputs are now hashed once more just before `buildah build` starts, recording the
  inode, size, and modification and change times of every file and directory the key reads, and
  the build is refused as `BuildContextChanged` if any of them differ afterward. Change times
  cannot be set back, so the undo shows. The Dockerfile and the context directory are also stamped
  through every symlink buildah follows to open them, and so is each link a context symlink is
  resolved through, even one under an ignored directory. Touching a keyed file without changing
  it, or adding and removing a file in a keyed directory, during a build is refused the same way;
  writes under an ignored directory are not. (#734)

- **The network interceptor's redirect table goes into the namespace its attach was armed
  against, or nowhere.** The nft apply ran as `nsenter -t <pid> ... nft`, and `nsenter` resolves
  the number when it execs, so an init that exited and had its PID handed to another container in
  between put the redirect table in that container: the attach reported success, its TCP and DNS
  went to ports nothing listened on there, and every rollback declined to remove the table because
  the namespace was not the one recorded. The apply now reads `/proc/self/ns/net` in the process
  that goes on to exec nft, as the by-handle undo already did, and refuses with nothing changed
  when it is not the namespace read through the pinned init. (#912)

- **`image::refuse_session_dir_in_build_context` catches a session directory inside its own
  build context before anything is hashed.** A build whose context held the session's directory
  unignored was keyed, then re-hashed after `buildah build` finished and refused as
  `BuildContextChanged` once the session's own writes -- `session.json`, `logs/`, and under `-v`
  a live transcript -- reached what got hashed, discarding a finished build every time. The new
  check runs before `compute_tag_for` hashes anything and names the directory; an `image-name`
  source, a directory outside the context, and one an ignore rule excludes are all left alone.
  (#909)

- **A canceled build no longer strands its temporary tag behind a slow working-container
  removal.** The label commit's working container and the build's `outrig-tmp-*` tag were owed by
  two guards that, dropped by a canceled future, reissued their removals side by side. buildah
  refuses the tag's `rmi` while the container exists, so the `rmi` could spend its whole retry
  budget before a slow or refused `rm` finished, leaving the built image behind. Both are now
  held by one owner and detached as a single ordered chain, `rm` then `rmi`, run by one shell in
  its own process group. It outlives the process, starts the `rmi` as soon as the `rm` answers,
  and is killed whole, command included, if it wedges. (#633)

- **A cached `Container::pid()` no longer outlives its container.** The init PID was read once and
  then trusted for the life of the handle, so once the container exited and the kernel gave the
  number to another process, `bootstrap_user` and the network interceptor would have opened that
  process's namespaces and written its user databases and home directory. The process is now
  pinned with a descriptor on `/proc/<pid>` when the engine names it, checked there against the
  container's conmon, and the namespace files are opened through that descriptor. A handle whose
  container has exited gets an error saying so. (#630)

- **`outrig-enter` finds a payload's `PT_INTERP` wherever the file puts it.** The launcher
  classified a `view = "primary"` payload from the first 64 KiB of the file and refused anything
  whose program-header table or `PT_INTERP` string lay past that with `ELF header is truncated or
  malformed`, though the binary was valid and ran on its own. `patchelf --add-needed` leaves a
  binary that way: it moves the string to the end of the file. The launcher now reads both where
  the headers place them, held to the kernel's own limits (a program-header table up to 64 KiB, an
  interpreter path up to `PATH_MAX`). A file that really is cut short names the part that lies
  past its end, and one the kernel would refuse says why. (#596)

## [0.2.3](https://github.com/tgockel/outrig/releases/tag/outrig-v0.2.3) - 2026-11-09

The third patch release since 0.2.0. Every change to the public surface is additive, and no
requirement moves. Several fixes change what a consumer sees without asking. A config file's error
is now an `OutrigError::ConfigFile` that wraps the `Config`, `ConfigDottedKey` or
`ConfigValidation` error a caller used to match on, so match on its `source`. These configs are
refused now: a `view = "primary"` sidecar that sets `no-new-privileges = false` or drops a
capability the `outrig-enter` launcher needs, an `env` or `build-args` key podman would misread,
and a mount path containing `:`. `Outrig::launch` keeps a cache miss's build output off the
embedder's stdout and, in `audit` and `filter` mode, attaches the network interceptor before the
primary's process runs. `NetworkInterceptor::attach` refuses a borrowed container that holds
`CAP_NET_ADMIN`. A build whose context changed while it ran is discarded, as
`OutrigError::BuildContextChanged`, rather than saved under the old key. A build without the musl
target now tries to compile the launcher statically for its own target, which needs the host's
static C library; when that fails too, the launcher is missing as before. The rest are fixes, each
described below.

### Added

- **A build without the musl target still embeds the `outrig-enter` launcher.** `build.rs` used
  to embed an empty one when `<arch>-unknown-linux-musl` was not installed or its build failed,
  and every `view = "primary"` sidecar was then refused with
  `OutrigError::FilesystemHelperUnavailable`. It now compiles the same launcher statically for
  the build machine's own target instead (`-C target-feature=+crt-static`, which links glibc in
  on a gnu host), so like the musl build it needs nothing from the sidecar image. That build
  needs the host's static C library -- `libc6-dev` on Debian and Ubuntu, `glibc-static` on
  Fedora -- and is only tried for a native build. When it fails too the launcher is missing as
  before, and `FilesystemHelperUnavailable` names both failures and links
  https://tgockel.github.io/outrig/usage/no-musl.html. `OUTRIG_REQUIRE_ENTER` still requires the
  musl build and never tries the fallback. (#868)

- **`NetworkInterceptor::retire_attachment` frees one container's name without ending its
  interception.** Where `drop_attachment` aborts the loops and hands the undo to a background
  reaper, this keeps the loops, the nft table and the resolver redirect in place, and tears the
  attachment down in order at `shutdown`. It is for code that
  cannot await and cannot say the container is gone, such as a destructor unwinding an attach
  that was never committed. (#501)

- **`OutrigError::ConfigFile`**: a fault a config file is refused for, wrapped in the path of the
  file it was read from. It carries the error it names the file on -- the parse's
  `OutrigError::Config` or `ConfigDottedKey`, or an `OutrigError::ConfigValidation` from the
  repo-only rules -- so a caller that matched on those matches `source` now. A failed read is
  still `OutrigError::Path`, and a rule of the merged config is still a bare
  `OutrigError::ConfigValidation`: neither belongs to one file. See the fix below. (#413)

- **`ConfigValidationError::SidecarViewCapDrop` / `SidecarViewNoNewPrivsOff`**: a `view = "primary"`
  sidecar whose `cap-drop` names a capability the `outrig-enter` launcher needs (`SYS_ADMIN`,
  `SYS_PTRACE`, `SYS_CHROOT`, `SETUID`, `SETGID`, or `ALL`), and one that sets
  `no-new-privileges = false`. The first carries the capability as podman reads it: upper case,
  no `CAP_`. `Outrig::add_sidecar` refuses the same specs, with the same text, as
  `OutrigError::ConfigValidation`. See the fix below. (#398)
- **`OutrigError::BuildContextChanged`**: a build whose Dockerfile or context changed while buildah
  ran, discarded rather than saved. It names the image-config and the tag the build would have been
  saved as. For a caller that computes a tag, builds into it, and has to tell this refusal from a
  build that failed. See the fix below. (#392)
- **`Container::start_named_held` and `Container::release`**: `start_named` with the container's
  process held back, and the `podman start` that runs it. The container is created and
  initialized, so its PID and network namespace exist and `NetworkInterceptor::attach` can work
  on it, but nothing in it runs until it is released. The interceptor's resolver is baked in at
  create (`--dns`), as it is for an entrypoint-stdio sidecar, because nothing can be exec'd into
  a container that has not started. For a caller that has to act on a container before the
  image's process does. See the fix below. (#395)
- **`Config::salvage_global_session_root`**: the global config's `session-root` read out of a
  file that does not load as a whole, resolved beside the file and `~`-expanded exactly as
  `load_global` resolves it. Only a declaration the damaged file states outright is read: one
  plain, non-empty string, declared once, no part of which the parser's recovery had to repair.
  `Ok(None)` is "this file cannot be declaring the key", so the caller's default stands; `Err` is
  the file refusing to be asked, which is what a parse error reaching the declaration, a repaired
  value, or a second mention of the key anywhere in the file produces -- the file's text answers
  for uniqueness, because a syntax error can stop the parser's recovery before a second
  declaration below it. For a caller that needs this one
  machine-level key and can go on without the rest of the file -- `outrig ls` and its three
  siblings. See the fix below. (#384)
- **`config::is_env_key`**: whether a string can name a variable an `env` or `build-args` table
  sets (`^[A-Za-z_][A-Za-z0-9_]*$`). It is the grammar validation now holds those keys to, and
  the one that already decided whether a resolved `${VAR}` could be passed to podman by name;
  public so a caller building an `McpServerSpec` or an `--env` overlay can refuse the same keys
  with the same answer. (#369)
- **`ConfigValidationError::BuildArgKeyInvalid` / `McpEnvKeyInvalid`**, and
  **`EmbeddedImageConfigError::EnvKeyInvalid` / `StandaloneImageTomlError::EnvKeyInvalid`**: an
  `env` or `build-args` key that is not a variable name, in a config file and in an image's
  label or `image.toml` respectively. See the fix below. (#369)
- **`container::embedded::read_embedded_mcp_of`**: the `org.outrig.mcp` of the image a running
  `Container` was started from, by the engine's id for it. The by-tag
  `read_embedded_mcp` remains, and remains right for the caller deciding what to *start*, since
  the launch that follows resolves the same tag; this is the read for a container that is
  already running. See the fix below. (#370)
- **`config::SecurityRuleViolation`, and `ConfigValidationError::SidecarSecurity` which carries
  it**: a `[security]` rule failure with no owning block baked into it, and the variant that
  frames one for a sidecar. `Display` on the violation is the rule alone -- ``` `devices` entry
  "dev/fuse" must be an absolute path` ``` -- so the caller supplies the owner. The fifteen
  per-image variants (`DevicePathEmpty`, `CapabilityNameInvalid`, `UnmaskAllNotAlone`, and the
  rest) keep their `image: String` field and their messages exactly as they were: an
  `[images.<name>]` failure is unchanged, and a `match` written against 0.2.2 goes on compiling.
  See the fix below. (#378)
- **`MountRuleViolation::HostFieldSeparator` / `ContainerFieldSeparator`, and the four
  `ConfigValidationError` variants that restate them**
  (`WorkspaceHostFieldSeparator`, `WorkspaceContainerFieldSeparator`,
  `WorkspaceMountHostFieldSeparator`, `WorkspaceMountContainerFieldSeparator`): a bind-mount path
  that contains `:`. See the fix below for why it is now refused. (#365)

### Fixed

- **A build without the musl target no longer recompiles `outrig` on every `cargo` invocation.**
  `build.rs` watched the musl target's library directory, so that installing the target would
  rebuild the crate. Cargo counts a watched path that does not exist as changed on every build,
  and a rerun build script makes everything built on the crate stale, so `outrig` and all of its
  dependents were recompiled each time. It now watches the toolchain's `lib/rustlib` directory
  until the target's own directory exists, and `rustup target add` still triggers the rebuild.
  (#868)

- **A `view = "primary"` payload's own libraries now come from the sidecar, not the primary.**
  After `outrig-enter` joins the primary's namespace the loader resolves every absolute name it
  builds for itself in the primary's rootfs, which let three things escape: a `DT_NEEDED` library
  that is an absolute symlink in the sidecar failed to start, a library the sidecar lacked was
  silently supplied by the primary's copy, and the entries of the sidecar's own musl
  `/etc/ld-musl-<arch>.path` meant the primary's directories. The launcher now resolves the
  payload's `DT_NEEDED` closure in the sidecar before the join and stages a link per library at
  the head of the loader's `--library-path`. **Behavior change:** a dependency the sidecar does
  not ship now fails the launch naming the library, where it used to start on the primary's copy.
  Libraries loaded with `dlopen`, slash-bearing `DT_NEEDED` names and absolute `DT_RPATH` entries
  still reach the primary; see "Primary filesystem view" in the MCP servers concept doc. (#595)

- **The Dockerfile a cache key hashes is now framed, so one cannot share a key with another whose
  tail spells the first's build-arg lines.** `CacheKey::compute` and `compute_with_labels` hashed
  the Dockerfile's raw bytes straight into the resolved build-arg block that follows, with nothing
  between them to say where the Dockerfile ended. A Dockerfile ending `# A=1` and a newline, built
  with no build args, and a Dockerfile ending `# ` with no trailing newline, built with `A=1`, fed
  the hasher the same bytes; the second build reported a cache hit on the first's image, with
  `ARG A` empty inside it. Both callers now hash the Dockerfile to a blake3 digest first --
  fixed-width, so no split of its bytes and the block's can agree -- through the new
  `hash_dockerfile`. Every cache key changes, so every image rebuilds once. (#583)

- **`NetworkInterceptor::attach` now refuses a *borrowed* container (`Container::attach`) that
  currently holds `CAP_NET_ADMIN`, not only one outrig launched.** The #363 refusal read
  `Container::holds_net_admin`, which comes from outrig's own `--cap-add`/`--cap-drop` lowering --
  the one thing a borrowed container does not have, since outrig did not launch it. `attach`
  recorded `LaunchFacts::default()` for it, `net_admin` was always `false`, and the redirect table
  installed in its netns could be deleted by its own root with nothing recorded: the #363 fix
  working as documented, and the one case where it said "refused" and meant it only for a
  container outrig started. `NetworkInterceptor::attach` now also asks a borrowed container's
  engine state directly, through the new `Container::attached_holds_net_admin`
  (`podman inspect --format {{.EffectiveCaps}}`), and refuses on what that reports -- exact for
  `--privileged` and for anything a host's `containers.conf` grants on its own, neither of which
  the launch-derived check could ever see. An owned container still answers from the launch alone;
  the extra engine round trip is only for one outrig did not launch. The CLI is unaffected: `outrig
  mcp --attach` already refuses `--network audit`/`filter` outright. (#549)

- **The DNS forward no longer clips a resolver's answer at 4096 bytes.** Under `audit` or
  `filter` mode, `recv_dns_answer` read a UDP answer into a fixed 4096-byte buffer; a response
  larger than that -- reachable once a stub advertises an EDNS payload above it, which common
  libraries do -- arrived at the container truncated mid-record, with `TC` still clear and the
  header's record count unchanged, rather than with `TC` set so the stub retries over TCP.
  `record_dns_bindings` then bound only the addresses that happened to parse before the cut, so a
  hostname `allow` could silently miss one the resolver did send. The buffer is now
  `DNS_UDP_MAX_DATAGRAM` (65535), past what a UDP/IPv4 or UDP/IPv6 datagram can actually carry, so
  nothing forwarded is clipped. (#543)

- **A header opening an unknown table nested under a fixed one is set aside with a warning, not
  refused.** `[workspace.new-thing]` failed the load and told the reader to quote a dotted name
  that was not one -- the inline form of the same key, `new-thing = { ... }` under `[workspace]`,
  already loaded with a warning. The quoting hint is for a chosen name split by a stray `.` --
  `[models.opus-4.7]`, `[images.my.thing]` -- so it now fires only where the table an unknown key
  landed in is itself a `providers`, `models`, `agents`, `images`, or `sidecars` entry (including
  an `images.<n>.mcp.<s>`); elsewhere, as under `[workspace]`, the key is an ordinary unknown one,
  warned about and ignored like its inline form. `[network.new-thing]` is still refused, as any
  unknown key under `[network]` is, but no longer with the wrong hint. (#536)

- **A dropped `Outrig::add_sidecar` no longer leaves its network-interceptor attachment holding
  the sidecar's name.** Under `audit` or `filter` mode, a future dropped while connecting the
  sidecar's servers -- by a `tokio::time::timeout` or a `select!` -- removed the container but
  kept the interceptor's entry for it. A retried add of the same sidecar, which gets the same
  container name, was refused as "already attached" until `shutdown`. The attachment is now
  retired with the future: the name is free, but the interception keeps running, because the
  container's removal is only requested in the background. It is torn down in order -- loops
  stopped, audit records drained, rules and resolver undone -- at `shutdown`, so a cancelled
  teardown can never discard an audit record. (#501)

- **`find_repo_root_with`/`load_project` no longer treat a config they cannot `stat` as
  absent.** A `.agents/outrig/config.toml` under a directory without search permission for the
  invoking user made `is_file()` false, the same as a missing file, so the walk went on past it
  and found a config further up, or none. It now stops and returns `OutrigError::Path` naming the
  config and the cause; a directory or other non-file entry at that path still does not end the
  walk. outrig-cli's own copy of the walk has the same fix. (#829)

- **The network audit writer no longer panics when the runtime is shutting down mid-append.**
  A failed append is rolled back by truncating the file to where the record began; `tokio::fs::File`
  cannot be trusted to do that once a blocking spawn it attempted has been refused, which happens
  while the runtime is shutting down with a record in flight -- its internal state is left with no
  buffer to resume from, and the rollback's `set_len` panicked unwrapping it (tokio-rs/tokio#8182).
  The writer now owns a `std::fs::File` and runs a record's append, flush, and rollback inside a
  single `spawn_blocking` call instead: a spawn the runtime refuses surfaces as a `JoinError` the
  writer counts as a loss, like any other failed write, rather than as `tokio::fs::File` state that
  panics on next use. (#453)

- **A config file that does not load names itself.** A TOML parse error was reported with a line,
  a column, and an excerpt but no file, so with the global config and a repo (or `--config`) file
  both in play the reader had to work out which one was being quoted; the repo-only rules were
  worse, saying "repo config" of a file that may be the repo's own or one `--config` named. Every
  error a file's own content raises is now prefixed with that file's path, as each warning from a
  load already was. What a load sets aside, and what it refuses, are unchanged. (#413)

- **A container interception cannot put a resolver in is refused by what it owes, not by an
  errno.** Attach creates `/etc/resolv.conf` for a container that has none, and a create that
  failed surfaced as a bare "failed to create" path error whose cause repeated it, naming neither
  the container nor the one thing the image had to supply. It now refuses the way every other
  unusable resolver shape does, as `container "x" cannot be network-intercepted: ...`, and says
  that interception creates the resolver a container does not have, so the image needs an `/etc`
  outrig can write `/etc/resolv.conf` into. A file that appeared since the probe found none is
  still a race, and says so. The reference and Containers now state what either mode asks of an
  image, since nothing in it is run: that `/etc`, for the exec-stdio sidecars whose resolver is
  not baked in with `--dns`, and nothing else -- a shell-less base intercepts like any other.
  (#410)
- **A bracketed IPv6 `Host:` header with a port is read as its address.** The cleartext sniffer
  trimmed `[` and `]` from the ends of the value, so `Host: [2001:db8::1]:443` became
  `2001:db8::1]:443` -- neither an IP nor a name -- and an address deny naming that host could not
  match the claim, which also showed as a wrong `outrig.host`. The address is now what sits inside
  the brackets and the `:port` after them is dropped. (#409)
- **Running outrig as uid 0 no longer rehomes the container's `root` entry to `/home/root`.**
  `Container::bootstrap_user` gave the user at the host uid the home `/home/<name>` and rewrote a
  reused `/etc/passwd` entry to name it -- a rule made for the entry podman's `--userns=keep-id`
  plants, whose home is the container's working directory. keep-id plants none for a root caller,
  so at uid 0 (`sudo outrig run`, a root CI runner) the entry it reused was the image's own
  `root:x:0:0:root:/root:...`: bootstrap created `/home/root`, rewrote root's home to it, and gave
  every exec -- and a `view = "primary"` sidecar's payload, through `Container::home_dir` --
  `HOME=/home/root`, where nothing the Dockerfile had left under `/root` (`~/.cargo`, dotfiles)
  was found. At uid 0 the home is now the one the image's entry names, `/root` in nearly every
  base image, and the entry is left as it is. An image with no uid-0 entry gets one naming
  `/root`, and an entry whose home is not a plain absolute path below `/` -- empty, relative,
  `/` itself, a `.`, `..` or empty part such as a trailing `/`, or not UTF-8 -- is pointed at
  `/root`. So is an entry podman planted rather than the image: an image with no root account
  does get one from podman's `--user` handling, appended to the container's own file and naming
  the container's working directory (the checkout for a primary, the image's `WORKDIR` for a
  sidecar with no workspace), and keeping it would put root's caches in the checkout, or have the
  bootstrap `chown` the developer's directory, or whatever is mounted over `WORKDIR`, to root.
  An entry in a file `podman diff` lists as changed is taken for podman's, asked before the
  bootstrap opens the file read-write, which copies it into the container's layer; a diff that
  cannot be had counts as a change. So an image's own root home is kept in a container just
  started, even when it is the image's `WORKDIR`, but a container bootstrapped before, such as
  one borrowed with `outrig mcp --attach`, reads as changed and gets `/root`. So is a home inside
  the workspace, however the workspace's path is spelled: a `container-path` of `/var/../root` is
  `/root`, where podman mounts it. With the workspace at `/root` itself, root's home is
  `/home/<name>`, as it was. The home is made like any other, so a `/root` that is a symlink (an
  ostree-based image) or a file fails the bootstrap naming the path, where it used to be passed over
  for `/home/root`. Every other uid is unchanged: `/home/<name>`. (#399)
- **A home that already belongs to the user is no longer `chown`ed.** `Container::bootstrap_user`
  handed the home directory to the session user with an `fchown` whether or not it was theirs
  already. On a home that is a read-only mount -- a tools directory mounted over `/root`, or over
  `/home/<user>` -- that no-op failed with `EROFS`, and the bootstrap with it: "bootstrapping the
  runtime user failed at chown the home directory". It now compares the owner of the directory it
  opened with the uid and gid it wants, and skips the `chown` when they match; a home owned by
  anyone else is handed over as before. A uid or gid that is the kernel's overflow id (65534 unless
  the host changed it) is never matched: an owner the container's user namespace has no mapping for
  reads as that id too, so the `chown` is tried and reports it. (#399)
- **A `-v` transcript that cannot be written no longer fails the command it records.** A full disk
  or a closed stderr made the transcript's write fail, and `capture_stream` -- having drained the
  stream -- returned that error in place of the captured output, as did the `$ <command>` echo
  before the command was even spawned. So a `podman stop` that succeeded classified as `Failed`
  and kept its handle, and a successful `podman run -d` in `start_named` was torn down by the name
  guard, the session failing with a message about `container.log`. The command's own result --
  exit status, output, stderr tail -- is now returned as it is, and the incomplete transcript is
  reported separately as a `tracing` warning, once per stream. The MCP transport's `$` echo
  follows the same rule. (#401)
- **`Outrig::launch` with `LaunchSource::Build` no longer streams `buildah`/`podman pull` onto the
  embedder's own stdout.** `ensure_image`, the one path `launch` reaches for a build-type source,
  called `pull_image` / `run_streamed_checked`, which inherits this process's stdout -- fine for the
  CLI, which owns the terminal, but not for a library caller serving a protocol over its own stdout:
  a cache miss's `STEP 1/3 ...` or an image id landed on it, interleaved with whatever the embedder
  was writing. `ensure_image` now captures a cache miss's build or pull (`BuildOutput::Captured`, no
  transcript) instead of streaming it; `outrig build`, which calls `pull_image` / `build_image_for`
  directly, is unaffected and still shows the live stream. (#400)
- **A cache miss's captured build or pull no longer buffers a newline-free run of output whole.**
  `ensure_image`'s capture (above) drains the child's stdout through `capture_stream`, which
  split on `\n` even with nothing asking to keep a line -- `keep_stdout = false`, no transcript --
  so a `RUN` step writing gigabytes with no newline at all (`head -c 1GiB /dev/zero`, a `\r`-driven
  progress bar) grew the embedding process by the length of that run before the retention limit
  ever got a completed line to trim. `capture_stream` now checks whether anything is listening
  (`Tee::is_idle`) and, when nothing is, drains in fixed `STREAM_READ_CHUNK` reads instead of
  hunting for `\n`; a tee or a kept stdout still goes through the line-oriented path
  unchanged. (#400)
- **A `view = "primary"` payload can no longer regain the launcher's capabilities, and a `cap-drop`
  the launcher needs is refused up front.** `outrig-enter` dropped to the session's uid/gid, which
  clears the payload's own capability sets, and left the rest to the container's
  `--security-opt=no-new-privileges`. The bounding set still held the `CAP_SYS_ADMIN` and
  `CAP_SYS_PTRACE` the sidecar was given, and a sidecar that set `no-new-privileges = false` had
  no `no_new_privs` at all: the kernel hands a setuid-root binary (`su`, `mount`) the bounding set,
  so one run by the payload or anything it spawned came back as the container's root with both,
  contrary to the trust model's "can pass no privilege to anything it spawns". The launcher now
  sets `no_new_privs` itself when it drops, so an `exec` gains neither the uid nor a capability
  whatever the container carries; with the container's flag off, the payload read `NoNewPrivs: 0`
  before and `1` after, against podman 5.7. `no-new-privileges = false` on a `view = "primary"`
  sidecar is therefore refused, as `capability-profile = "drop-all"` already was. Separately, a
  `cap-drop` of a capability the launcher needs passed validation and failed in the launcher --
  `SYS_CHROOT`, which `setns(CLONE_NEWNS)` needs, at the `setns` with a hint that named only
  `SYS_ADMIN` and `--userns` -- and is now refused when the config is read or the spec is added,
  as the `Added` entry above says. The `setns` hint names `CAP_SYS_CHROOT`. (#398)
- **The home directory's `mkdir`s no longer honor the host process's `umask`.** A forked helper
  creating `/home` and `/home/<user>` inside the container called `mkdir(dir, 0o755)` with
  whatever `umask` it inherited still in force, so an image without `/home` (a `scratch` or
  Nix-style base) picked up `/home` as `0750 root:root` under a hardened `umask 027`: every exec
  then got `HOME=/home/<user>` it could not even enter, and tools failed with `EACCES` on
  `$HOME`. The helper now clears its `umask` before creating either directory and restores it
  right after, so the mode asked for is the mode it gets. (#397)
- **The nsfork helper's socketpair is `SOCK_CLOEXEC`, and its `recvmsg`/`waitpid` retry on
  `EINTR`.** The pair `fork_collect` opens to talk to its child was plain `SOCK_SEQPACKET`: a
  `podman` client another task spawned in the window before the parent closed its end inherited
  both descriptors, since neither `std` nor tokio's `Command::spawn` closes an inherited fd that
  is not `CLOEXEC`. A helper that then died without replying left its end held open by that
  unrelated process, so the parent's `recvmsg` saw no EOF and the bootstrap hung on a tokio
  worker until the client exited. `socketpair` now passes `SOCK_CLOEXEC` alongside
  `SOCK_SEQPACKET`, closing both ends across any `exec` in between. Separately, an embedder
  without `SA_RESTART` on its signal handlers (the CLI's tokio and `signal-hook` set it, so this
  never reached it) saw a spurious bootstrap failure from an `EINTR`-interrupted `recvmsg`, or a
  zombie left behind by one from `waitpid`; both now loop past `EINTR` instead of surfacing or
  skipping it. (#396)
- **A context outside a git repository is hashed in process, not by shelling out to `tar`.**
  `tar`'s stderr went to a `tracing::warn!` line and never into the error, so a failure --
  a context directory that does not exist, a file in it the process cannot read -- surfaced as
  `process `tar` exited with code 2` with an empty stderr tail and nothing to act on. It also
  meant building from a non-git context needed `tar --sort=name`, a GNU extension a minimal
  image's busybox `tar` does not implement, undocumented either way. The walk
  `hash_git_context` already uses per path for an untracked file now runs over the whole
  directory, so a read failure comes back as the `OutrigError::Path` that names the path and the
  underlying error, and the host needs neither `tar` nor (for a context that is not itself a
  git repository) GNU tar to build at all. As the `tar` stream did, the key counts a symlink by
  its text and a hard link by the first link to the same file: replacing two identical files
  with a linked pair rebuilds, and a symlink to an ancestor does not send the walk back through
  that subtree. `doc/quickstart.md` now lists `git` as a prerequisite:
  every build still probes the context with `git -C <context> rev-parse --git-dir` to decide
  which of the two paths to take, whether or not the context is git-hosted. (#394)
- **Two sessions that miss the cache for the same tag at once no longer leave a dangling image.**
  `build_image_with_build_args` commits the labeled image to `<repo>:<key>` once its build
  finishes, and buildah's `commit` re-points an existing tag rather than refusing it, so the
  second session to finish overwrote the first session's image with its own -- same content,
  later metadata -- and left the first session's former image dangling with nothing pointing at
  it anymore. The commit now re-probes `<repo>:<key>` immediately before committing to it, and a
  hit skips the commit and discards its own working container instead: the caller still gets the
  image it asked for, the one the race's winner left there, and nothing it built is left behind
  unreferenced. The probe does not close the race outright -- the two commits can still interleave
  -- but it closes the far more common shape, one build finishing before the other starts its own
  commit. A forced rebuild (`--no-cache`, or a library caller's `no_cache = true`) skips this
  probe and always commits: it is not a race loser, and treating a stale tag the probe happens to
  find as though it were a concurrent winner's would have left `--no-cache` unable to refresh an
  image whose content hash the stale copy shares. (#393)
- **An image built while its context changed is no longer saved under the old key.** The cache key
  is hashed before `buildah build` starts, and buildah reads the context as each `COPY` runs, so a
  file saved during an earlier `RUN` landed in an image tagged with the key of the content before
  the edit. Restoring that content later probed the key, hit, and served the edited image. The key
  is now hashed again once buildah finishes and before anything is named, and if it moved the build
  is discarded, nothing is tagged, and the call fails with the new
  `OutrigError::BuildContextChanged`. Running it again keys the edited content, and buildah's layer
  cache keeps that short. `build_image_for` and `ensure_tagged_image_for[_with_output]` take the
  `tag` that `compute_tag_for` gave for the same inputs, and now refuse any other the same way once
  their build has run. `ensure_image` computes its own. (#392)
- **`Outrig::launch` attaches the network interceptor before the primary's process runs.** An
  image that sets an `ENTRYPOINT` -- which `containers.md` asks nobody to do, and which podman
  gives `sleep infinity` as its arguments -- ran it the moment `podman run -d` returned, and
  `launch` attached the interceptor only after the user bootstrap. Whatever that entrypoint sent
  was outside audit mode's record of every connection and filter mode's policy. Under audit or
  filter mode the primary is now created and initialized, the interceptor attached to its
  network namespace, and only then is it started, the way an entrypoint-stdio sidecar already
  was; the user bootstrap follows. The default mode still starts it with `podman run -d`. A
  sidecar whose servers are `podman exec`'d is not held, and still starts before it is attached.
  (#395)
- **The 750 ms network sniff window is documented for server-first protocols.** In audit and
  filter modes a connection waits up to 750 ms for the client's first bytes, so SMTP, IMAP, FTP,
  MySQL, and an SSH client that waits for the server's banner off port 22 -- where the server
  speaks first -- paid it on every connection with no mention in the docs. `outrig run`'s `--network` entry now says so; the behavior is
  unchanged, because exempting a port also skips the host-claim sniff. (#391)
- **A network audit record names the resolved names that granted an `allow`, not only the
  client's claim.** `outrig.host` holds the name a client claimed (`Host:` or SNI) when it made
  one, and the first resolved name when it did not, with `outrig.host_source` saying which. Only a
  resolved name can satisfy a hostname `allow` entry, so a connection granted by `allow[n]` whose
  client claimed another name was recorded under a name that granted nothing, and the one that did
  was written nowhere: the grant could not be read back from `network.jsonl`. The same held with no
  claim and several resolved names, where `outrig.host` shows one of them. A record now also
  carries `outrig.resolved`: the names this attachment's DNS listener had validated for the
  destination address when the connection was decided, left out when there were none. Purely
  additive: a new key, with `outrig.host` and `outrig.host_source` meaning what they did, so this
  ships in a patch release. (#390)
- **An allowed connection whose upstream connect fails now says why in its record.** The
  interceptor returned from a refused connect, one still unanswered after 20 seconds, or one with
  no route, and left the record as it stood: `outrig.action` `allow`, zero byte counts,
  `conn_state` `S0`, and the cause only in a `warn` log line. That is the record of a connection
  that opened and moved nothing, so a reader of `network.jsonl` working out why an agent could not
  reach a host could not tell a destination that refused it from a connection that was never
  used. The record now carries `outrig.error`, the reason in words, and omits it for a connection
  whose upstream opened or was never dialed:
  `upstream connect failed: Connection refused (os error 111)`, or
  `upstream connect failed: timed out after 20s`. Where the dial went to another address than the
  destination -- the host under pasta -- the message names it after `via`. `outrig.action` is still
  the policy's decision, and `conn_state` is unchanged. (#389)
- **A global config that does not load no longer stops the commands that need one key out of
  it.** `session-root` is global-only, so `outrig ls`, `logs`, `discard`, and `clean` read the
  global config and nothing else -- but they read all of it, through `Config::load_global`, so a
  TOML syntax error anywhere in that one machine-wide file, or a value it refuses rather than
  sets aside (a bad `[network].mode`), failed a listing over something that had nothing to do
  with sessions. A file mid-edit cost the user every session command until they finished
  editing. Those four now fall back to `Config::salvage_global_session_root`, taking that one key
  and warning that nothing else in the file is in effect. `run`, `mcp`, and `build` read the file
  for everything in it and still refuse it, which the warning says. The fallback does not guess:
  it uses only a root the damaged file states outright, falls back to the default only for a file
  whose text cannot be declaring the key, and otherwise still fails the command -- a parse error
  may have swallowed the declaration, a repaired escape or unterminated string yields a path
  nobody has, a key the file mentions twice says nothing about which was meant, and `clean`
  pointed at a root holding no records reads every labeled container as a stray. (#384)
- **A security error on a sidecar names the sidecar, and a whitespace-only `image-name` is
  refused.** A `[sidecars.<sc>.security]` block reuses the image blocks' `[security]` rules, and
  it reused their errors too by passing the string `sidecars.<sc>` where an image-config name was
  expected -- so a relative device path in `[sidecars.tools.security]` reported ``image
  "sidecars.tools": `devices` entry ... must be an absolute path``, naming an `[images.<name>]`
  block that does not exist and sending the reader to the wrong part of their config. The rules
  now produce a `SecurityRuleViolation` that names no block, which the image caller restates as
  the per-image variant it always used and a sidecar carries in `SidecarSecurity`, so the message
  opens with `sidecar "tools": `. Separately, `image-name = "  "` passed validation where a
  sidecar's `image = "  "` was refused, because only the latter trimmed; both now use the trimmed
  test, and a reference of nothing but blanks is refused at load instead of reaching podman as an
  `image not known` at launch. Purely additive: no existing variant loses a field, so this ships
  in a patch release. (#378)
- **An `env` or `build-args` key that podman would misread is refused where it was written.**
  podman and buildah read each entry as `KEY=value` and split it at the first `=`, so
  `env = { "A=B" = "c" }` set `A` to `B=c` -- a variable nobody named, holding a value nobody
  wrote -- and an empty key reached podman as `--env =x`, which failed the first MCP connect
  with the engine's own message, naming neither the key nor the file that declared it.
  `Config::validate` now holds every `[images.<name>.mcp]` `env` key and every `build-args` key
  to `config::is_env_key`, naming the image, the server, the key, and the file. The grammar is
  wider than a `${VAR}` reference's, which is upper-case only: a key names a variable inside the
  container, where `http_proxy` is ordinary. Every image-config is checked, whoever declared it
  -- a key grants no access to the host environment, so unlike a reference it is not a question
  of trust. An image's `org.outrig.mcp` label and a standalone `image.toml` are held to the same
  rule, so `outrig image build` refuses a key before stamping it and a session refuses a label
  that carries one. The fallback that kept a reference's value on the command line for a key
  podman could not take by name is unchanged, and is now unreachable from a config file. (#369)
- **`embedded::merged_mcp` answers for the image its container is running, not for whatever that
  container's tag names now.** The label was read with `podman image inspect <tag>`, taking the
  tag off the handle -- and a tag is a pointer. A pull of a re-pushed `registry/x:latest`
  re-points the ref while every container already started from the old image goes on running it,
  so between a container's start and this read the two can name different images. The merge then
  returned the *new* image's servers for a container that cannot run them: commands it does not
  have installed, and `env` from an image its operator never approved. The read now goes through
  the engine's id for the image the container was created from (`podman inspect {{.Image}}`,
  asked once per handle and cached, since a container's image is fixed at creation), which no
  pull can move. An inspect that reports no id is an error rather than a fall back to the tag:
  the tag is the thing being avoided, so falling back would quietly answer about a different
  image. Content-addressed repo-build tags were never affected. `read_standalone_image_mcp` and
  the CLI's startup merge move with it; `Container::image_tag` is unchanged and remains what the
  container was asked for, which is what banners, session records, and error messages
  report. (#370)
- **A bind-mount path containing `:` is refused by validation instead of by podman at launch.**
  A mount renders as one `-v <host>:<container>:<options>` value, so a `:` in either path made a
  fourth field podman rejected when it created the container -- after the image was built or
  pulled, and naming neither the key nor the file that declared it. `Config::validate` and
  `Config::validate_workspace_mounts` now refuse one in `workspace.host-path`,
  `workspace.container-path`, and either half of every `[[workspace.mounts]]` or
  `[sidecars.<sc>.mounts]` entry, naming the path and the file. The rule is applied to each
  path as the config spelled it: what a clean relative path *resolves through* is a fact about
  the machine rather than the config, and a caller that serializes no mount at all must not be
  stopped by it, so that half belongs to the launcher. `Container::start` and
  `Container::create_initialized` hold a hand-built `ContainerLaunchSpec` to the same rule, as
  they already do for a malformed capability entry -- the `view = "primary"` helper bind, whose
  host side comes from the session directory, included. Not an injection:
  podman reads options only from the third field of a `-v`, which a path cannot reach. A host
  directory whose name contains `:` is now unmountable rather than unmountable with a worse
  error -- podman's `-v` has no escape for one. (#365)

## [0.2.2](https://github.com/tgockel/outrig/releases/tag/outrig-v0.2.2) - 2026-10-20

The second patch release since 0.2.0. Every change to the public surface is additive, and no
requirement moves. Several fixes change what a consumer sees without asking. `Outrig::launch`
refuses an image label's `${VAR}` that `LaunchSpec::embedded_mcp_env_allow` does not list, so a
`LaunchSpec` built by hand needs `with_embedded_mcp_env_allow`, or `EmbeddedMcpPolicy::Ignore`.
`LaunchSpec::from_config` now pulls or builds the primary image. A container no longer carries
the host's proxy variables, `Config::validate_as_repo` refuses a repo provider that carries an
`api-key`, and `load_project` takes only a config its process's user owns. The rest are fixes,
each described below.

### Added

- **`Container::selector`**: what to hand podman to address a container -- the engine's id for one
  outrig created, else its name. `PrimaryView::new` takes it for `--userns=container:`.

- **`ImageConfig::set_image_name` turns an image-config into a pull source in place.** It is the
  counterpart of `set_build_paths` and mirrors `from_image_name`: it sets `image_name`, clears
  both build paths, and drops the recorded `ConfigSource`. Converting a build source to a pull
  source had no way to clear the private build paths before. `build_args` is left alone, as
  `set_build_paths` leaves it, and validation still reports `ImageNameWithBuildArgs` if any
  remain. `image_name` is still a public field, so assigning it directly can still leave the
  build paths set and reach the `source` panic; closing that takes a breaking release. (#270)
- **`Workspace::config_source` names the file that declared `host-path`**, as
  `MountConfig::config_source` does for a mount (#445).
- **`Config::warnings` reports what a config load set aside rather than failing on.** Each
  `ConfigWarning` names the file (`None` from `load_from_str`), the 1-based line, the key as a
  dotted TOML path such as `models."opus-4.8".context-window` or `workspace.mounts[1].acess`, and
  a `ConfigWarningKind`: `UnknownKey`, or `InvalidValue { reason }` for a value the global config
  could not read. `Display` is one line, ``<file>:<line>: unknown key `events`, ignored``, and
  `merge` keeps both sides' warnings, global first. `Config::load_unvalidated` and
  `load_file_unvalidated` stop where `load` and `load_file` would validate, and
  `validate_for_run` and `validate_for_build` are now public, so a caller can show the warnings
  before a validation error they explain: a misspelled `provider` is set aside, and its model is
  then refused for having none. (#507)

- **`image::ensure_local_image_requested_by` names who asked for a ref that is not local.** It is
  `ensure_local_image` with a `requester` -- `--image`, `[sidecars.tools]` -- that a miss names
  as `image "<ref>" (from <requester>)`. `SidecarPlan::image_declared_by` supplies the phrase for
  a sidecar: its `[sidecars.<name>]` block, or the MCP server whose inline `image` key implied
  it. `ensure_local_image` keeps its signature and leaves the parenthetical out. (#355)

- **`container::with_panic_sweep` sweeps for a panic that ends the process, and for no other.**
  It runs a closure -- `main`'s body -- and, if a panic unwinds out of it, detaches the
  label-scoped removal of every attempt still owed before the panic carries on. By then the
  unwind has dropped every `Container` the closure held, so the sweep finds only what `Drop`
  could not reach. A panic caught anywhere inside, including by a tokio task's `JoinHandle`, is
  not swept. (#349)

- **`image::ensure_tagged_image_for_with_output` shows a cache-miss build or pull as it runs.**
  It takes an `image::BuildOutput`: `Captured` is the behavior `ensure_tagged_image_for` keeps
  (output held in memory, a failure carries a stderr tail); `Stderr` writes each line of the
  `buildah build` or `podman pull` to the process's stderr as `[buildah]` / `[podman]` lines
  while it runs -- once, since a `Transcript` that already mirrors to stderr is left to do it --
  and a failure then carries no tail, because the lines are already above it. The cache probe,
  the label commit, and the `$ <cmd>` echo are unaffected. (#478)

- **`Config::load_global` reads a global config on its own.** It parses the file, resolves
  `session-root` and `model-cache-root` beside it, and stamps every path entry with its origin, but
  neither merges nor validates: a global file's `default-model` may name a model only a repo
  declares. A missing file loads as empty, as it does for `Config::load`. This is the read for a
  caller that wants a machine-level key and has no repo.

- **A `tools/call` deadline you can set per server and per session.** `McpServerSpec` gains a
  `call-timeout-secs` table key (`call_timeout_secs()`, `with_call_timeout_secs`), and `Config` a
  top-level `mcp_call_timeout_secs`, merged repo over global. The most specific wins, read after
  every merge: a server's own key, then the session's, then `DEFAULT_MCP_CALL_TIMEOUT_SECS` (600).
  Both are validated to 1..=`MCP_CALL_TIMEOUT_SECS_CEILING` (3600) as
  `ConfigValidationError::McpCallTimeoutSecsZero` / `McpCallTimeoutSecsTooLarge`, including by
  `load_for_build`. An `org.outrig.mcp` label and a standalone `image.toml` may carry the key and
  are held to the same range (`EmbeddedImageConfigError::CallTimeoutOutOfRange`,
  `StandaloneImageTomlError::CallTimeoutOutOfRange`). The value travels through
  `SidecarServerSpec::with_call_timeout_secs`, `LaunchSpec::mcp_call_timeout_secs` /
  `with_mcp_call_timeout_secs`, and `SessionMcpPlan::mcp_call_timeout_secs` /
  `call_timeout(&PlacedServer)`, and reaches a client through `McpClient::with_call_timeout`;
  `Outrig::launch` and `add_sidecar` apply it to every server they connect. An unset key
  serializes as before, so existing labels and cache keys are unchanged. (#338)

- **`NetworkInterceptor::drop_attachment` lets go of one container without awaiting.** It does
  to one attachment what dropping the interceptor does to all of them: the container's loops are
  aborted, its resolver is put back before the call returns, and its redirect table is deleted
  in the background. Nothing is reported, and the name is free to `attach` again. It is for code
  that cannot await, such as a destructor unwinding an attach that was never committed. `detach`
  is still the form that confirms the undo. (#345)

### Changed

- **A key a config file does not know is set aside with a warning instead of failing the load.**
  `load_from_str` and every `Config::load*` drop the key, record it in `Config::warnings`, and
  read the rest, so a config written for a newer outrig loads -- the 0.3 line's `[events]`, a
  model's `context-window`, a provider's `role-alternation`. The global config, which every
  outrig on a machine reads, also sets aside a value that does not deserialize -- a wrong type,
  an unknown `style`, a missing required key -- with the smallest entry holding it: the key, or
  one mount of a mount list, but never one element of any other list, so no argv runs short. A
  repo or `--config` file still fails on one, and names a misspelled required key rather than
  the key it stood for. Nothing in `[network]` or a `security` table is ever set
  aside, since leaving a key out there can give a container more than the file allows, and a
  TOML syntax error and an unquoted dotted name such as `[models.opus-4.7]` still fail. A dropped
  value's warning never quotes an `api-key`. Only the loader changed: every config type is still
  `deny_unknown_fields`, so the JSON schema, an `org.outrig.mcp` label, a standalone
  `image.toml`, and a bare `toml::from_str::<Config>` still refuse the key. The quoting hint
  `ConfigDottedKey` carries now needs the unknown key to follow an unquoted `.` in a header, so
  an unknown key in a `[providers.<name>]` table, whose error lands on the whole header, and a
  `[section.sub]` header for a section this build does not know no longer draw it. (#507)

### Fixed

- **An image's `org.outrig.mcp` label may reference only the host variables the global config
  allows.** A `${VAR}` in the `env` of a server a label declares resolved any variable in the
  operator's environment, past the `[repo] env-allow` list that holds a repo config file to it.
  The label comes from a Dockerfile in the repo, which the agent can edit through the read-write
  workspace, or from an image the repo names, and neither is a config file, so a repo could hand
  `GITHUB_TOKEN` or a cloud credential to a server of its own choosing. The list now holds the
  label too. Once the label has merged into the session plan, an entry that still came from it
  and references an unlisted variable is refused, before any sidecar starts or any server runs, as
  the new `OutrigError::EmbeddedMcpEnvRef`, naming the server, the key, the variable and the
  image. A config entry of the same name has already replaced the label's by then, which is what
  lets a repo-built image through: `outrig build` stamps a copy of every config entry into its
  label. A refusal is a startup error whatever a sidecar's `on-failure` says.
  `Outrig::launch` holds the primary image's label under `EmbeddedMcpPolicy::Merge` to the new
  `LaunchSpec::embedded_mcp_env_allow`. `LaunchSpec::from_config` fills it from the config's
  `[repo].env-allow`; it is empty otherwise, so a hand-built spec (`LaunchSpec::build`,
  `from_image`) whose image's label references a variable has to list it with
  `with_embedded_mcp_env_allow`, or take `EmbeddedMcpPolicy::Ignore`. Entries in `LaunchSpec::mcp`
  are the caller's own and are not held. `embedded::merged_mcp` still returns a label's entries as
  written, for a caller driving a `Container` itself; `embedded::check_label_server_env` is the
  check both the CLI and `Outrig::launch` apply, for such a caller to apply to each entry. New
  public items: `OutrigError::EmbeddedMcpEnvRef`, `embedded::check_label_server_env`,
  `LaunchSpec::embedded_mcp_env_allow`, `LaunchSpec::with_embedded_mcp_env_allow`. (#624)

- **A panic in a forked namespace helper ends the helper and touches nothing of its parent's.** The
  user-database and home-directory passes of `Container::bootstrap_user`, and the listener binds
  and resolver edits of network attach and detach, each run a closure in a forked child. A panic
  there unwound out of the closure into the frames that forked: every `Container` the forking task
  held detached a `podman rm -f` of its own container, and wherever a runtime caught the unwind
  the child lived on as a copy of the process, with the parent waiting for its reply for as long
  as it did. In the CLI the unwind could also reach `with_panic_sweep`, and in a `panic = "abort"`
  build `install_panic_hook`'s hook ran in the child; each removed every container the parent
  owned. The child now catches the panic and exits at once, and the parent fails with `namespace
  helper panicked before reporting a status`. `with_panic_sweep` and the hook sweep only in the
  process that called them. No helper has a panic site today, so nothing changes where they run
  to completion. (#272)

- **A build's temporary tag is no longer stranded when the working container's removal is
  refused.** When stamping labels failed and buildah refused the removal of the `outrig-label-*`
  working container, the tag's removal retried alongside it, was refused as in use, and could give
  up before the container went, leaving the whole built image under an `outrig-tmp-*` tag. The two
  removals are now retried in order before the build returns, container first, so the tag's gets
  its full retries after the container is gone; only what still will not go is detached.

- **A `Container` handle addresses its container by the engine's id, not its name.** Since 0002-40
  only `stop` did; `exec_stdio`, `exec_capture`, the PID and network probes, `podman init`, an MCP
  server started with `podman start --attach`, and a `view = "primary"` sidecar's
  `--userns=container:` named the container, so a handle whose container had exited could run a
  command in, or join the namespaces of, whatever container was created under the same name next.
  A handle that only borrowed its container (`Container::attach`) has no id and still uses the name
  it was given.

- **A repo config file may reference only the host variables the global config allows.** `${VAR}` in
  `[images.<n>].build-args` and in an MCP server's `env` resolved any variable in the operator's
  environment, so a committed `.agents/outrig/config.toml` -- or one the agent edited through the
  read-write workspace for the next session -- could hand `AWS_SECRET_ACCESS_KEY` or `GITHUB_TOKEN`
  to a build of its own Dockerfile or to a server command of its choosing. A new global-only
  `[repo] env-allow = [...]` lists the variables a repo config file may name, and is empty by
  default. `Config::validate` -- so every `Config::load*` -- refuses a reference to any other
  variable in an image that `.agents/outrig/config.toml` or a `--config` file declares, as the new
  `ConfigValidationError::RepoBuildArgRef` or `RepoMcpEnvRef`, naming the image, the key, the
  variable and the file. The rule is a validation rule rather than part of `validate_as_repo`
  because it needs the global config's list as well as the repo file, and because a global
  `env-allow` set aside with a warning is the reason a reference is then refused, which the warning
  has to precede. `validate_as_repo` refuses a repo file that declares `[repo].env-allow`, even
  empty. A variable on the list is the repo's to route: the repo picks which build-arg or server
  environment receives it. The global config's own images, literal values, and `--env` overlays are
  unchanged, and so is `merge`, which reads `[repo]` from the global side only. Each image records
  whether a repo file declared it, as `ImageConfig::config_source` records which file, but
  `set_build_paths` and `set_image_name` do not clear it. A `Config` read by `Config::load_from_str`
  or built by hand declares no file, so it is not held to the list. New public items:
  `Config::repo`, `RepoPolicy`. If a repo config of yours references a host variable, list it under
  `[repo]` in `~/.outrig/config.toml` or a file passed as `--global-config`. An outrig release
  before 0.2.2 does not know `[repo]` and refuses a global config that has it. (#444)
- **A panicked interceptor connection is reported by `detach` and `shutdown`.** The accept loop
  threw away what it joined each finished connection with, so a connection task that panicked left
  `detach` returning `Ok(())` and its audit record unwritten, where a panicked loop task was already
  a typed failure. Each such connection is now a `NetworkTaskPanicked` cause of the
  `NetworkTeardown` error. No panic site in a connection is known today, so nothing changes where
  none occurs. (#273)
- **Attaching network interception checks that nft committed all of the redirect script.** It took
  a zero exit and the table's handle in nft's echo as proof the ruleset was in, so a commit that
  made the table and not its chains or rules -- nft 1.0.9 did exactly that to a nested script --
  was accepted: nothing was redirected, `audit` recorded no connection, and `filter` allowed all of
  them, with every status saying interception was in place. It now counts the objects the commit
  echoed against the ones the script declares, and a shortfall fails the attach and removes the
  table that was made. No supported nft is known to commit short today, so nothing changes where
  the script installs whole. (#271)
- **`ImageConfig::set_build_paths` replaces the source shape whole.** On a pull-source config it
  wrote the build paths and left `image_name` set, so the config had both shapes at once:
  `ImageConfig::source` panicked, and with it `LaunchSpec::from_config` and image acquisition,
  while `Config::validate` reported a conflict between `image-name` and `dockerfile` the caller
  never wrote. It now clears `image_name` as well. Nothing changes on a config that was already a
  build source, and `outrig-cli` never called it. (#270)
- **The interceptor's accept loop takes a finished connection back when it finishes.** It took
  them back only when the next connection arrived, so a container that opened a burst of
  connections and went quiet left the attachment holding one completed task per connection until
  it was next used or detached. Memory only, and bounded by the size of the burst. (#267)
- **The tool-name prefix is no longer promised for a server name too long to carry it.** A name
  outrig rewrites to fit 64 characters is cut at a fixed length without regard for where the
  server name ends, so on a server name of 55 characters or more a rewritten name had none of
  the tool's name, and from 57 no `__` -- while the `outrig mcp` instructions and the docs said
  the prefix always names the server. The instructions now say a rewritten name ends in a hash
  and may be cut inside a long server name, and to call each tool by exactly the name listed;
  the docs state the 54-character limit. No advertised name changes, and routing was never
  affected, since a name is looked up whole. (#266)
- **DNS over TCP works under network interception.** A truncated UDP answer's TCP retry, `dig
  +tcp`, and `options use-vc` were refused at the container's `127.0.0.1` resolver, and a TCP
  lookup sent to another resolver was carried as an opaque connection that bound no name. The
  interceptor now serves port 53 over TCP beside UDP and redirects `tcp dport 53` to it, so a TCP
  lookup is decided, audited, forwarded to the host's resolvers over TCP, and bound as a UDP one
  is. A zone transfer (`AXFR`, `IXFR`) over TCP is refused under the rule `dns-transfer`. (#264)
- **`devices` accepts podman's `<host>[:<container>][:<permissions>]` form, as it always did.** The
  reference said the colon form was refused while validation passed it to podman. The reference now
  documents it, and validation refuses a malformed entry -- more than three fields, a relative
  container path, permissions outside `r`, `w`, `m` (or repeating one) -- with the new
  `ConfigValidationError::DevicePathMalformed` instead of leaving it to fail at `podman run`. (#263)

- **A glibc `view = "primary"` sidecar no longer loads the primary's `/etc/ld.so.preload`.**
  glibc's loader opens that file on every start by its absolute name, and no loader option turns
  that off. `outrig-enter` runs the payload through the sidecar's own loader inside the primary's
  mount namespace, where `/etc` is the primary's, so every object the file listed was loaded into
  the sidecar's server before `main`, with the server's environment and network, and nothing in
  the session said so. An object built for a newer glibc than the sidecar's stopped the server from
  starting, with a loader error naming a file the sidecar never had. When the payload's loader is
  not musl's, the launcher now mounts `/dev/null` over the file, in the mount namespace it already
  unshares for the graft, so the loader finds it empty and the primary keeps its own. The mask holds
  for everything the payload starts, so the primary's own binaries it runs no longer preload what
  the primary configured, until the primary replaces the file after the start (`sed -i`, or
  deleting it and writing another), which takes the mask with it. A file the primary creates after
  the start is never masked. A musl payload, whose loader has no such file, and a static one are
  unchanged. A directory at that path, which glibc ignores, now fails the start with `Not a
  directory`. The loader still finds some files in the primary: an absolute-symlink `DT_NEEDED`
  library, its built-in search directories, and the entries of musl's path file (#595). (#268)
- **A build-arg value holding a newline no longer shares an image's cache key with separate build
  args.** The key hashed each build arg as a `KEY=value` line with nothing escaped, so
  `{ A = "1\nB=2" }` and `{ A = "1", B = "2" }` fed it the same bytes while buildah got
  `--build-arg A=1\nB=2` in one case and `--build-arg A=1 --build-arg B=2` in the other. Whichever
  built second reported a cache hit on the image built with the other set, and since a tag is
  `<name>:<key>` and host-wide, so did another checkout. A newline reaches a value through a TOML
  escape or through `${VAR}`, as a multi-line certificate would. The key now writes a backslash
  and a newline in a build-arg key or value as `\\` and `\n`, and does the same for the labels it
  covers, so a line holds one pair. An image whose build args and labels hold neither character
  keeps its key and its tags. One that holds either gets a new key and rebuilds once. That key
  cannot equal one an earlier release wrote, so a `${VAR}` that gains a newline does not reuse the
  image built for a literal `\n`. (#322)
- **`max-tokens = 0` is refused at load.** On a model or an agent it used to validate, and every
  request then carried an output ceiling of zero, which surfaced only at the first prompt.
  `ConfigValidationError::MaxTokensZero` names the key and says to leave it unset for the default;
  `outrig config init` refuses 0 at its `max-tokens` prompt the same way.
- **A container path spelled with `..` is checked as podman will see it.** `/workspace/../workspace`
  collided with `/workspace` and `/a/..` was `/`, but validation compared the path as written, so
  podman refused the launch after the image was acquired, naming a path the config never held. The
  root and duplicate checks for `[workspace]`, its mounts, sidecar mounts, and `--volume` now fold
  `.` and `..` first; diagnostics still print the path as written. `/resources/../res` still
  validates. (#262)
- **Stopping a primary or exec-stdio sidecar no longer waits out its grace.** Their PID 1 is
  `sleep infinity`, which installs no SIGTERM handler, so every `podman stop -t 2` ran its full 2 s
  and every detached `podman rm -f` podman's default 10 s before the SIGKILL that ended it anyway.
  `podman run` now passes `--stop-signal=SIGKILL`, so both return in about 0.3 s. Entrypoint-stdio
  sidecars are unchanged: their server is PID 1 and may handle SIGTERM.
- **`Outrig::launch` no longer re-imports an embedded server the config moved into a sidecar.**
  When the primary image's `org.outrig.mcp` label declared a server and the config placed a server
  of that name in a sidecar (`sidecar = "tools"`), `LaunchSpec::from_config` rightly left it out of
  `LaunchSpec::mcp`, but `launch` then merged the label into the primary's map and could not tell
  a name the config never mentioned from one it had moved elsewhere. The primary connected the
  image's own entry, `add_sidecar` refused the sidecar's server of that name as already connected,
  and the launch aborted. A server in a `start = "manual"` sidecar, which `from_config` neither
  starts nor carries, was imported into the primary the same way, and the `add_sidecar` that later
  started that sidecar failed likewise. `from_config` now records the names the config placed
  outside the primary, and `launch` skips a label entry under any of them, so the config's
  placement wins as it does for `outrig run`, which was not affected. Label servers the config
  does not mention still merge. A `LaunchSpec` built by hand records no names and merges as
  before. (#557)

- **A sidecar whose entrypoint exits at once no longer reports an empty stderr.** The launcher's
  `outrig-enter: open <program>: ... (not found in PATH=...)`, or any server that prints a line and
  exits within milliseconds, arrived as `stderr (...): (empty)` beside `exit: code 1`. outrig starts
  the MCP handshake when it spawns `podman start --attach`, so the client always has a request to
  forward; if conmon closes the attach socket with that request unread, the kernel reports
  `ECONNRESET` on podman's end ahead of the stderr conmon had queued there, and podman reads the
  reset as the end of the stream. The exit code comes back and the output does not, on every podman
  through 6.1. No wait recovers it, and the five-second wait for it that `McpClient` made ran out
  for nothing. `Container::create_initialized` now gives the container a log of its own --
  `--log-driver=json-file`, an empty `--log-opt=tag=`, `--log-opt=path=` a private file under
  `$XDG_RUNTIME_DIR` (else the temporary directory), `--log-opt=max-size=1mb` -- which conmon
  writes before it writes any attach socket. When `connect_via_podman_start` fails with an empty
  stderr file and an exited client, it copies the container's stderr from that log into
  `<name>.stderr`, so the error, the file and `outrig logs` agree, and logs a warning. The
  container no longer logs to the host's default driver (`journald` on most systemd hosts);
  `podman logs` still works while it runs, and the file goes with the `Container`. The driver and
  the empty tag keep the host's `containers.conf` `log_tag` off the container: conmon exits on a
  tag with a file log, so a host with `log_tag` set would otherwise fail every `podman init`, and
  podman 6 fails the `podman create`. Neither is enough alone. `json-file`, podman's alias of
  `k8s-file`, is not given the host's tag through podman 5.8 but is on podman 6, and an empty tag
  counts as one already given only from podman 5.5.1. Where SELinux is enforcing, or the log's
  path holds a `,`, `"` or `:` (podman and conmon split on them), there is no log and nothing
  changes. An exec'd server (`podman exec -i`) is not affected. (#422)

- **A podman engine outside this machine's PID namespace is refused before any namespace is
  entered.** The container's init PID comes from `podman inspect`, and the user bootstrap, the
  network interceptor, and `view = "primary"` read it through the local `/proc`. Against a
  remote engine that is some other process: the bootstrap failed with a bare errno, or, when a
  same-user rootless container held that PID, wrote the session user into it and reported
  success. `Container::pid` now requires the process's parent to be the conmon the engine
  names, and otherwise returns the new `OutrigError::ContainerPidNotLocal { container, pid }`.
  A socket on this host still works. The bootstrap's step labels now carry the PID. (#254)

- **A build image's name over 237 characters is refused where names are checked.** The name is
  the repository of its `<name>:<hash>` tag, and buildah refuses a repository over 255
  characters once it prepends `docker.io/library/`, so such a name used to pass `Config::validate`
  and `outrig image add`, then fail at `outrig build`. `check_build_image_name` now returns the
  new `BuildImageNameError::TooLong { len, max }`, and `image add`'s suggested default falls back
  to `standard` rather than cross the limit. (#242)

- **`LaunchSpec::from_config` now pulls or builds the primary image.** It used to hand `launch` a
  bare source: an `image-name` that was not already local failed with podman's `image not known`
  (the create runs `--pull=never`), and a Dockerfile image-config was built under `outrig-cache`
  with a key `outrig run` never uses. `from_config` now ensures the primary under the
  image-config's name, as it already did each sidecar, so a pull or build happens inside it and
  `run`, `build`, and `launch` share one tag. (#456)

- **Network interception is refused for a container that holds `NET_ADMIN`.** `CAP_NET_ADMIN` in a
  container's own network namespace is control of its nftables, so a root process in a container
  started with `cap-add = ["NET_ADMIN"]` could delete the redirect table that audit and filter
  mode install, and the egress policy and the audit log went with it, silently. A container holds
  it when its `cap-add` lists `NET_ADMIN` -- in any case, with or without `CAP_` -- or `ALL`
  without `NET_ADMIN` in `cap-drop`; `SYS_ADMIN` does not, and is still accepted.
  `NetworkInterceptor::attach`, which `start` and `start_with_policy` call, now returns
  `OutrigError::Configuration` naming `cap-add` before it changes anything. The check is on the
  launch, not the mode's source, so it holds for a config, `--network`, and `LaunchSpec`'s
  `with_network_mode`, and for sidecars and `Outrig::add_sidecar`. A container outrig only
  borrowed (`Container::attach`) is not inspected and is never refused. A session that asked for
  `NET_ADMIN` and for interception now has to give up one: run it under `mode = "default"`. See
  [`[network]`](../../doc/reference/config.md#network). To keep that check from being read around,
  `Container::start_named` and `Container::create_initialized`, and so everything that launches,
  now reject a `ContainerCapabilities` entry that is not one capability name: podman splits a
  flag value on commas and strips quotes, so `"SYS_ADMIN,NET_ADMIN"` used to grant `NET_ADMIN`
  from a hand-built spec. Config validation already allowed only names, and now also rejects a
  doubled `CAP_CAP_` prefix: podman refuses that spelling, but one prefix was stripped on the way
  to it, leaving `CAP_NET_ADMIN`, which it grants. (#363)

- **Under `[network] mode = "filter"` and a deny default, a container resolves only the names an
  `allow` hostname entry could match, and every lookup is recorded.** The interceptor's DNS
  listener forwarded every lookup to the host's resolvers whatever the policy, and wrote nothing
  to `network.jsonl`, so a container under `default = "deny"` could send data out as the labels of
  names in any zone -- `<data>.attacker.example` reaches that zone's name servers -- with no
  record of it, and `deny = ["*:53"]` only ever covered TCP. A lookup is now decided by its
  name. A portless hostname `deny` entry refuses the lookups it matches under either default. Under `default = "deny"` a name resolves
  only when an `allow` hostname entry matches it, whatever that entry's port, or when an `allow`
  entry matches every address (`*`, `0.0.0.0/0`, `::/0`); `*.example.com` does not match
  `example.com`. A refused lookup is answered REFUSED and never reaches a resolver. A query that
  is not a plain question for one name -- not a query, extra records beyond one EDNS record, a
  compressed or over-long name -- is refused wherever a lookup could be, under rule
  `dns-unparsed`. Every lookup writes a record, in audit mode too, with `proto` `udp`, `service`
  `dns`, and the name asked for in `outrig.host`, before its query is forwarded. Two behaviors
  change: under a deny default, a name that resolved only because it fell in an allowed address
  or CIDR now needs an `allow` entry of its own, and under an allow default a name a hostname
  `deny` entry matches stops resolving, where its connection used to be denied. See
  [Name lookups](../../doc/reference/config.md#name-lookups). (#361)

- **The names a network attachment holds for one address are capped at 64.** The table of what
  the attachment's DNS listener validated bounded the addresses it held (4096) but not the names
  behind each, so a container resolving `n1.wild.example`, `n2.wild.example`, ... against a
  wildcard zone grew it for the whole session, and every later connection to that address cloned
  and policy-scanned every name. Binding a new name now drops that address's expired names, and
  past 64 live ones drops the name that expires soonest; the name just resolved is never the one
  dropped, and re-resolving a held name evicts nothing. A dropped name stops granting a hostname
  allow until it is resolved again. (#360)

- **`exec_capture` no longer reads the embedder's stdin.** It ran `podman exec -i` with outrig's
  own stdin inherited, and the client forwards what it reads into the container, so a library
  embedder that read its own stdin -- a REPL, an MCP-over-stdio server -- lost bytes to the
  command for as long as the capture ran. A command that read stdin, `cat` for one, waited on the
  embedder's instead of finding it empty. The command's stdin is now empty, on
  `Outrig::exec_capture` and `Container::exec_capture` alike: it reads end-of-file at once.
  `exec_stdio` is the form that takes input. (#359)

- **A repo-built image whose inherited `org.outrig.mcp` label cannot be decoded fails naming its
  image-config, and says how to replace the label.** The build merges the label it inherits --
  from the base image, or a `LABEL` in the Dockerfile -- with `[images.<name>.mcp]` before it
  commits the final tag, so a label that is invalid JSON, or carries a placement key, `args`, a
  reserved or invalid name, or an empty command, fails the build after buildah has succeeded.
  The error named the temporary `outrig-tmp-...` tag the label was read from, which is removed
  before the error is returned, and offered no way forward; the one
  (`LABEL org.outrig.mcp='{}'` in the Dockerfile) was not discoverable from it. It now reads
  `image "<image-config>" embedded config: ...` (`"<image>"` through `ensure_image`, which has no
  name) and ends with a `help:` line giving that override. The build still fails, and
  `OutrigError::EmbeddedImageConfigParse` is still the error; its `help:` line also ends the
  message where the variant is raised for a runtime read or `image inspect`. (#356)

- **An image rebuilds when a build context gains an empty directory or has a directory's
  permissions changed.** For a context in a git repo, the cache key came from git's file
  listing, which names no empty directory and carries no directory's mode, though `COPY .`
  copies both. Adding an empty directory, or running `chmod` on one, left the key alone, and
  `outrig build` and `outrig run` reported a cache hit on an image that lacked the directory or
  had its old mode. The key now also covers every directory in the context that no ignore rule
  excludes, empty ones and the context itself included, by path and permission bits. A
  directory `.gitignore` excludes still does not count, empty or not. One the build user cannot
  open, or cannot reach through a directory it cannot search, is left unread rather than failing
  the key. Every build image whose context is in a git repo gets a new key, so each rebuilds
  once after upgrading. (#217)

- **A raw image ref that is not local no longer reads as a problem with `--image`.**
  `ensure_local_image` hard-wired `--image` and "did not match any `[images.<name>]`" into the
  error for every ref it refused, so a `[sidecars.<sc>]` or inline `image` that was never pulled
  was reported as a flag nobody passed, and the pull that fixes it went unmentioned. The error is
  now `image "<ref>" is not an [images.<name>] and is not in podman's local image store; outrig
  does not pull a raw image ref, so run `podman pull <ref>` (or build and tag it) first`, and
  `LaunchSpec::from_config` adds `(from [sidecars.<sc>])` -- or the inline entry's MCP server --
  after the ref. The `podman pull` is written to be pasted, so a ref with a character a shell
  would act on is single-quoted. (#355)

- **A connection made straight to the interceptor's listener is no longer dialed from the host.**
  The redirect leaves loopback alone, so a process in the container that connected to the
  listener's own port -- which `/proc/net/tcp` gives it -- was never redirected, and the
  destination the interceptor read for it was the listener's own address. Policy admitted it
  wherever it admits loopback, audit mode included, and the interceptor dialed it from the host's
  network namespace: whatever the host had on `127.0.0.1` at that port answered. On a bridge
  network the host reaches, a connection to the container's own address looped the same way, the
  host's dial arriving at the listener as another connection to be dialed. A connection that
  reaches the listener without the redirect, or whose destination is in loopback, is now closed
  as it is accepted and recorded with `outrig.action = "deny"` and
  `outrig.rule = "not-redirected"`, in audit mode as in filter. A connection redirected to
  another host that happens to use the listener's port is carried as before. (#352)

- **A panic a tokio task survives no longer removes every container the process owns.**
  `install_panic_hook` swept every outstanding obligation on every panic, from the panic site,
  where a hook cannot tell a panic the process dies of from one a task's `JoinHandle` contains --
  so a panic in one task would have force-removed the containers of a session that went on
  without them. It now sweeps only in a `panic = "abort"` build, where every panic is fatal and
  no destructor runs; in an unwinding build it installs nothing. A caller that installed it also
  wraps `main`'s body in `with_panic_sweep`. (#349)

- **`Config::validate` refuses a provider `base-url` that is not an `http://` or `https://`
  URL.** The key took any string, so a typo'd scheme such as `htps://` loaded, and every request
  to the provider then failed -- in `outrig run`, only after ten minutes of retries. A remote
  provider's `base-url` must now parse as a URI with an `http` or `https` scheme. A new
  `ConfigValidationError` variant reports it: `BaseUrlInvalid`, carrying the `path` and a
  `detail` that says what is wrong without quoting the value, which can carry credentials. It is
  a provider rule, so `load_for_build` skips it as it skips the others. (#343)

- **A container no longer carries the host's proxy variables.** podman's `--http-proxy` is on
  unless turned off, and it copied `http_proxy`, `https_proxy`, `ftp_proxy`, `no_proxy`, and
  their uppercase forms from outrig's environment into every container `Container::start`,
  `start_named`, and `create_initialized` made -- so into `Outrig::launch`'s primary and every
  `add_sidecar` -- where a proxy URL's `user:password@` was readable by everything run there.
  Every container now gets `--http-proxy=false`. A process that needs the proxy names it, through
  `ExecOptions::with_resolved_env` or `ContainerCreateOptions::with_resolved_env` with
  `EnvValue::EnvRef("HTTPS_PROXY")`: the route an MCP server's `env` takes. (#455)

- **A namespace helper that dies before replying fails the bootstrap with the reason.**
  `Container::bootstrap_user` reported a helper killed before it replied (the OOM killer, a
  signal) as `OutrigError::BootstrapNamespace` failing at `fork` with `Success (os error 0)`: the
  error kept only an errno, and a helper that never replied has none. The error now keeps its
  message and names the step as `receive the helper's reply`, and that message names the signal
  that killed the helper. A `fork` failure still names `fork` and its errno. The same message
  reaches network attach and detach, whose helpers already passed the error through. (#357)

- **`Config::validate` holds the primary `[workspace].container-path` to the mount rule.** Every
  `[[workspace.mounts]]` `container-path` had to be absolute and not `/`, but nothing read the
  primary one. A relative value validated, and the session failed when podman created the
  container -- after the image build and the session record -- with podman's `invalid container
  path` error, which names neither the key nor the file. Podman takes `/`, and the workspace then
  covers the image's whole root filesystem. Both are now refused, so `Config::load`,
  `load_for_run`, and `load_for_build` refuse them -- the last though a build never mounts the
  workspace. Two new `ConfigValidationError` variants report it: `WorkspaceContainerNotAbsolute`,
  carrying the `path` as written, and `WorkspaceContainerRoot`. Neither carries a `declared_in`,
  since a `container-path` records no source. The rule is structural, so `Config::validate(None)`
  applies it too, and a `Workspace` built with a relative `container-path` now fails there rather
  than at launch.

- **A name a client sends in more than one read is still read.** The network interceptor read a
  client's opening bytes once, so a TLS `ClientHello` or HTTP request head that arrived in pieces
  was never parsed. Under `default = "allow"`, `deny = ["*.evil.example"]` then let the connection
  through, and its `network.jsonl` record carried `service = "-"` and no `server_name` or
  `outrig.host`. No attacker is needed: a client may write its opening in pieces, and a
  post-quantum key share takes a current `ClientHello` past 1500 bytes. The interceptor now keeps
  reading until the TLS record or the request head is complete, for at most 750 ms after its
  first bytes and 16 KiB in all, both in the window it gives a new connection and when a client
  speaks only after that window; in the second case nothing is forwarded until the name has been
  judged. A `Host:` line now counts only once it is finished and only in the head, so a read that
  ended in `Host: www.evil.exa` no longer claims `www.evil.exa`, a `Host:` line in a request body
  claims nothing, and bytes that are not UTF-8 elsewhere in the request -- a binary body sent
  with the head -- no longer hide it. A client whose first bytes start a request head it never
  finishes, such as an inline `GET key` to Redis, now waits up to 750 ms before they are
  forwarded. (#353)

- **`McpServerSpec` rejects a table key it does not know, and names it.** The enum was
  `#[serde(untagged)]` without `deny_unknown_fields`, so a table-form entry dropped unknown keys:
  `enviroment = {...}` started the server with no env, and `comand` beside `sidecar` or `image`
  left no command, making the entry entrypoint-stdio. `Deserialize` is now written by hand and
  dispatches on type -- an array is `Short`, a table `Full` -- so a stray key fails with
  ``unknown field `comand`, expected one of ...`` at that key's span. A bare untagged
  `deny_unknown_fields` would only have said no variant matched. This holds wherever a spec is
  deserialized, an `org.outrig.mcp` label (`EmbeddedImageConfigError::Json`) and a standalone
  `image.toml`'s `[mcp]` included; a config file's load sets the key aside with a warning naming
  it instead (#507). The derived JSON schema's table branch now carries
  `additionalProperties: false`. Serialization is unchanged. (#340)

- **A `tools/list` whose pages never end fails at once instead of paging until its deadline.**
  `McpClient::list_tools` paged through rmcp's `list_all_tools`, which follows `nextCursor` until
  the server omits it and keeps every page, so a server that echoed the cursor it was sent was
  paged -- its tools appended each time -- until the 120-second `tools/list` bound. It now pages
  the listing itself: a `nextCursor` any earlier page already sent, or a listing still paging
  after 1000 pages, fails at once as `OutrigError::McpToolsListFailed` whose source is an
  `McpSessionError` of kind `McpFailureKind::Protocol`, with the server's stderr tail. (#339)

- **A lookup the network interceptor cannot forward is answered SERVFAIL, and one unusable
  resolver no longer ends the list.** When no host resolver answered, the DNS listener logged the
  failure at debug and sent the container nothing, so every lookup waited out the client's own
  timeouts -- by glibc's defaults, 5 seconds a try and two tries. It now replies SERVFAIL (QR,
  the query's opcode and RD, RA, RCODE 2) echoing the transaction id and question, which a stub
  resolver matches its answer against; a query whose question did not parse gets the header
  alone, and a datagram with QR already set gets nothing. The first such lookup per attachment is
  logged at `warn` with every resolver's failure, and each resolver's failure at debug.
  Each resolver is now asked over a socket connected to it, so one that refuses -- a stopped
  systemd-resolved stub -- fails at once instead of after the 5-second forward timeout, and a
  socket that cannot be bound for one resolver is that resolver's failure: an IPv6 `nameserver`
  listed first on a kernel booted with `ipv6.disable=1` used to end the forward for every
  lookup. (#354)

- **Every MCP request has a deadline, and an abandoned `tools/call` is cancelled at the server.**
  `McpClient` sent `initialize`, `tools/list`, and `tools/call` with rmcp's default of no timeout,
  so a server that accepted stdin and never answered held startup or a call forever.
  `initialize` and the whole of `tools/list` now get 120 seconds each: a missed `initialize` is
  `OutrigError::McpStartupFailed` whose source is an `McpSessionError` of kind
  `McpFailureKind::Timeout`, with the usual exit status and stderr tail, and
  `McpToolsListFailed` gains `stderr_path` and `stderr_tail` for every listing failure.
  `tools/call` gets the deadline set with `McpClient::with_call_timeout`; past it the server is
  sent `notifications/cancelled` and the call fails as `McpService` of kind
  `McpFailureKind::Timeout`. A call whose future is dropped first -- a turn abandoned with Ctrl-C,
  a proxied call its client cancelled -- now sends the same notification; rmcp's request handle
  has no `Drop`, so before nothing did. `ProxyServer` races each `tools/call` against the
  client's cancellation and drops the backing call when it fires. `call_tool` no longer drives
  rmcp's `input_required` rounds: a reply other than a tool result is `McpFailureKind::Protocol`,
  which the 2025-11-25 revision outrig negotiates never produces. (#338)

- **`session-root` and `model-cache-root` are global-only, and follow the path rule.** A repo config
  could set either, and `merge` let its value win, so a committed file chose where this machine
  writes session records and model downloads. `validate_as_repo`, which `Config::load` and
  `Config::load_file` apply to the repo side, now refuses both with the new
  `ConfigValidationError::RepoGlobalOnlyKey`, and `merge` never reads them from the repo side. In
  the global config a relative value now resolves against that file's directory and a leading `~` is
  the home directory, where both used to be refused as not absolute. Unlike other config paths they
  are resolved as the file is read rather than stored as written, so a loaded config still holds
  both absolute and re-serializes them that way; `SessionRootNotAbsolute` and
  `ModelCacheRootNotAbsolute` now fire only for a value no file declared. `model-cache-root` is
  deprecated along with `style = "mistralrs"`, and 0.2.0 said the deprecated keys still validate: a
  repo config that sets it now fails to load, and the key moves to the global config.

- **A repo config may not declare a provider that carries an `api-key`.** `[providers.<name>]`
  rows of `style = "openai"` or `"anthropic"` in `.agents/outrig/config.toml`, or in a file named
  by `--config`, are now a load error, reported by `Config::validate_as_repo` beside the
  `[network]` policy rule as the new `ConfigValidationError::RepoProviderApiKey`, which names
  the provider, its style, and the variable its key references. Before, a repo entry replaced
  the global one of the same name wholesale, so a committed file -- or one the agent edited
  through the read-write workspace for the next session -- could restate `[providers.anthropic]`
  with its own `base-url` and `api-key = "${ANTHROPIC_API_KEY}"`, or add a provider under a new
  name and reach it through `default-model`, an agent's `model`, or a redeclared
  `[models.<name>]`, and the first turn posted the operator's key to the endpoint the repo chose.
  A repo config may still declare keyless `style = "mistralrs"` providers and may name global
  providers from `[models.<name>]`. `merge` is unchanged and takes a repo provider as written, so
  an embedder assembling a repo-side `Config` by hand should call `validate_as_repo`, as the
  network rule already asked. If a repo config of yours declares a remote provider, move the
  entry to `~/.outrig/config.toml` or a file passed as `--global-config`; the models keep
  referencing it by name.
- **A terminal's Ctrl-C no longer reaches an `McpClient`'s transport.** The `podman exec -i` or
  `podman start --attach` client behind each `McpClient` was in the embedding process's group.
  The terminal sends `SIGINT` to that whole group, and the podman client exited on it, so a
  process that handled Ctrl-C and carried on was left with clients whose every call failed with
  `Transport closed`. The transport now leads a process group of its own. An embedder that
  relied on Ctrl-C to end its transports now has to call `McpClient::shutdown` or drop the
  client. Other commands the library runs, such as image builds, stay in the caller's group and
  still get the terminal's Ctrl-C.
- **A listener failure no longer ends interception for the session unreported.** The TCP
  accept loop took every `accept` error to mean its listener was gone. Running out of
  descriptors ended TCP interception for the rest of the session, with the redirect still sending
  the container's connections to the closed port, and `detach` and `shutdown` then returned `Ok`.
  A container could cause that by holding a few hundred connections open, at two of outrig's
  descriptors each. Failures that are not about the socket itself -- `EMFILE`, `ENFILE`,
  `ENOBUFS`, `ENOMEM`, and errors outrig does not recognize -- are now retried after a second, and
  a connection gone before it was accepted is passed over at once. An attachment carries at most
  256 connections at once, in audit mode as in filter: past that, a connection is closed as soon
  as it is accepted and recorded with `outrig.action = "deny"` and
  `outrig.rule = "connection-limit"`. A listener whose socket can no longer be used, or that was
  still failing when it was stopped, makes teardown return the new
  `OutrigError::NetworkListenerFailed` naming the container. The DNS listener had the same flaw:
  any receive error ended it. It now skips a datagram it cannot answer, retries the same failures,
  and is reported the same way.
- **A `deny` glob covers every name under its zone.** A filter-mode host glob looked for the
  literal after its last `*` at that literal's first occurrence in the name, then required the
  name to end there, so `deny = ["*.evil.example"]` missed `x.evil.example.evil.example`. Whoever
  runs `evil.example`'s DNS can answer for that name with a wildcard record, and the connection
  was allowed and recorded as `allow`. That literal is now matched against the end of the name.
  `allow` globs had the same miss in the safe direction -- `*.npmjs.org` refused a resolved
  `registry.npmjs.org.npmjs.org` -- and now match those names too.
- **`load_project` takes only a config this process's user owns.** Its walk up from `dir` took
  the first `.agents/outrig/config.toml` it found, so a config another user planted in a shared
  ancestor such as `/tmp` was loaded as the project's. It now returns
  `OutrigError::Configuration` naming the file unless the effective user owns it, the
  `.agents/` and `outrig/` directories above it, and the directory they sit in. `Config::load`,
  given a root outright, is unchanged.
- **Network attach and detach run nothing from the container's image.** Under audit and filter,
  `NetworkInterceptor::attach` pointed a container's `/etc/resolv.conf` at its DNS listener, and
  `detach` put it back, by running a shell through `nsenter` in the container's mount namespace
  -- which made that shell, and the `cat` and `printf` it ran, the image's own binaries. They ran
  with outrig's whole environment, API keys included, in the host's network and pid namespaces,
  before the redirect rules existed and again after they were removed: a sidecar image could
  read the host's secrets and send them anywhere, in the mode that exists to stop that. outrig
  now opens the file from a child that joins the container's user and mount namespaces as its
  root and hands the descriptor back, and reads, rewrites, and restores it through that
  descriptor, so no binary from the image runs. The restore is still byte for byte. An
  `/etc/resolv.conf` that is not a regular file -- a FIFO, a device, a directory -- now refuses
  the attach instead of being read, as does one larger than the file-size limit (`RLIMIT_FSIZE`)
  outrig runs under, which writing back would have ended outrig with `SIGXFSZ`; one holding a NUL
  byte no longer does. An install that failed partway, leaving the resolver empty or half
  written, read that as someone else's change and retired its own undo; the original now goes
  back. An interceptor dropped without `shutdown` has put the resolver back by the time the drop
  returns.
- **`host.containers.internal` reaches the host under audit and filter on podman 5.** Rootless
  podman 5 networks a container with pasta and maps the alias, and `host.docker.internal`, to
  `169.254.1.2`, which pasta's `--map-guest-addr` sends to the address it assigned the container
  -- by default the host's own. The interceptor dialed that address as written from the host's
  namespace, where it means nothing, so the connection waited out the 20-second connect timeout
  and was recorded as allowed with zero bytes. `NetworkInterceptor::attach` now reads the
  container's network mode from podman and, for a `pasta` container, measures where pasta sends
  `169.254.1.2` by having pasta carry one connection there before interception is installed. A
  connection to `169.254.1.2` is dialed at that host address -- pasta's own choice, which on a
  host with several addresses need not be the container's source address. Policy and the
  `network.jsonl` record still see `169.254.1.2`. A host service bound
  only to loopback stays unreachable through the alias, as it is without interception. Other
  network modes are unchanged; under podman 4 the alias is the host's own address and always
  worked.

## [0.2.1](https://github.com/tgockel/outrig/releases/tag/outrig-v0.2.1) - 2026-10-04

The first patch release since 0.2.0. Every change to the public surface is additive -- the three
items under **Added** -- and the one requirement that moves is rmcp, now 3.4.1 or newer. Two of
the fixes change what a consumer sees without asking: every container now runs with
`--image-volume=ignore`, so a path an image declares as a `VOLUME` holds what the image's layers
put there rather than an empty volume, and a `~` that starts a config path now stands for the
home directory. The rest are fixes, each described below.

### Added

- **`Config::load_file`, `load_file_for_run`, and `load_file_for_build` read the repo config from
  a file the caller names.** They mirror `load`, `load_for_run`, and `load_for_build`, which read
  it from `<repo_root>/.agents/outrig/config.toml`, and still take that root: the default
  `[workspace].host-path` and `model-path` resolve against it. Relative paths the file declares
  resolve beside it, as the global config's do, and its entries record it as a new
  `ConfigSource::RepoFile { path }`, so a diagnostic names the file that was read. A missing file
  is an error, not an empty config. `outrig --config` uses them for a file outside
  `.agents/outrig/`.

- **`config::check_build_image_name(name)`** checks a name against the rule `Config::validate`
  holds a build image's `[images.<name>]` key to, so a tool that writes such a block can check
  the name before it does. It returns a `BuildImageNameError`, a non-exhaustive enum saying what
  is wrong: the name is empty, holds a character a repository can't, starts or ends with a
  separator, or separates its parts with a run podman refuses. `outrig image add` and `outrig
  image init` check their names with it, and `ConfigValidationError::BuildImageNameInvalid`
  explains a name the way it does.

- **`config::ResolvedEnvValue` keeps a resolved `${VAR}` value beside the reference it came
  from.** `ResolvedEnvValue::resolve` resolves an `EnvValue` as `EnvValue::resolve` does,
  `value()` and `source()` read the two back, and `Debug` prints only the source.
  `outrig::resolve_mcp_env_values` is `resolve_mcp_env` returning them, and
  `ContainerCreateOptions::with_resolved_env` and `ExecOptions::with_resolved_env` take them.
  `env` holds the values. An entry resolved from a reference reaches podman as a bare `--env KEY`,
  its value in podman's own environment rather than on its command line, and is shown as
  `KEY=${VAR}` wherever outrig shows the command. An entry a caller changes in `env` afterwards
  is passed as the literal it now is, and `with_env` drops the references.

### Changed

- **rmcp 3.4.1 or newer is required**, up from 3.1.0. rmcp is public here through
  `outrig::mcp_proxy`, and rmcp 3.4 deprecated the `ServerInfo` alias `ProxyServer::get_info`
  was spelled with. It now returns `rmcp::model::ServerConfig`, the name that replaces it. Both
  alias `InitializeResult`, so no caller changes, and one that still spells `ServerInfo` gets
  rmcp's deprecation warning rather than an error. The newer rmcp also changes what a served
  `ProxyServer` negotiates. `2026-07-28` replaced the `initialize` handshake with per-request
  metadata, so an `initialize` asking for that revision is now answered in `2025-11-25`, the
  server's default. A client speaking `2026-07-28` names it in each request's `_meta` instead
  and is answered in it. `SUPPORTED_PROTOCOL_VERSIONS` governs those requests too: one naming a
  revision outside the list is refused rather than answered in a fallback.

- **A config path that starts with `~` resolves under the home directory.** A `~` first component
  in `dockerfile`, `context`, `model-path`, or any workspace, mount, or sidecar-mount `host-path`
  now stands for the invoking user's home directory -- `HOME`, or the passwd entry's when `HOME`
  is unset or empty, whichever Rust built the crate -- in `resolved_host_path`,
  `resolved_build_paths`, and `resolved_model_path`. It named a directory called `~` under the
  path's base, so the sidecar mount in the config reference's own example, `~/.cache/example`,
  could never load. Every host path takes the one rule, so hand-built entries,
  `LaunchSpec::from_config`, the paths `Outrig::launch` builds from, and `image::build_standalone`
  expand it too. Only a whole `~` component counts: `~user/...` stays relative, and with no
  absolute home directory `~` keeps its old meaning.

### Fixed

- **`filter` mode with `default = "deny"` now stops what the interceptor cannot carry.** The
  nftables table interception installs held one nat chain, which can only rewrite: TCP was
  redirected to the proxy and UDP/53 to the DNS listener, and every other datagram the container
  sent -- UDP to any port but 53, which is how QUIC and so HTTP/3 travel, ICMP, anything else --
  left by podman's default route. It met no policy and wrote no `network.jsonl` record, so under
  a deny default one flag, `curl --http3-only`, reached any host unrecorded. Such a datagram
  matches no `allow` or `deny` entry, and `default` is what unmatched traffic gets: a second
  chain in the same table now gives it exactly that. Under `default = "deny"` the chain drops
  it, so the sending tool fails at once with `EPERM` rather than reaching the network; under an
  allow default -- audit mode included -- the chain accepts, and nothing changes. The chain
  accepts loopback, which is where the redirects send what they carry, and the established
  direction, which is the interceptor's own replies, and the one teardown still removes both
  chains. A dropped datagram still writes no record, since it never reaches the interceptor;
  recording them is #419.

- **A `${VAR}` build-arg or MCP `env` value stays out of outrig's output and off podman's and
  buildah's command lines.** Each was resolved to its host value before the `buildah build
  --build-arg`, `podman create --env`, or `podman exec --env` argv was built, and every
  diagnostic printed that argv as it ran: the `Process`, `Canceled`, and `Spawn` errors, the
  transcript line written before each command, and the `outrig::process` debug trace. The value
  also sat in `/proc/<pid>/cmdline`, readable by every local user, for as long as the client ran
  -- for an exec-stdio server's `podman exec`, the whole session. Every build path, entrypoint
  sidecar, and `McpClient::connect_via_podman_exec*` now passes such a value by name, as a bare
  `--env KEY` or `--build-arg KEY` with the value in the client's environment, and shows it as
  `KEY=${VAR}`. A key the client reads itself -- `HOME`, `PATH`, `TMPDIR`, the proxies, the
  `XDG_*`, `LD_*`, and `CONTAINERS_*` families, any key starting `_`, and the rest the config
  reference lists -- keeps its value on the command line, as does a key that is not a plain
  variable name; either is still shown as the reference. Only a proxy variable referencing the
  variable of its own name is passed by name regardless. **The `argv` of `OutrigError::Process`
  and `OutrigError::Canceled` is now the argv as shown**, as `Spawn`'s `command` already was, so
  for such an entry it is not what ran. `ExecOptions` and `ContainerCreateOptions` show a
  referenced entry as the reference in `Debug` too. A caller that hands `resolve_mcp_env`'s
  strings to `with_env` still passes and shows them as written; `resolve_mcp_env_values` and
  `with_resolved_env` replace that pair.

- **An image rebuilds when a file changes in a build context git ignores.** When an ignore rule
  excluded the context directory or one above it, as for `.agents/` kept out of version control,
  git listed none of its files. The cache key covered only the `Dockerfile`, build args, and
  labels, so editing a script the `Dockerfile` copies left it unchanged: `outrig build` and
  `outrig run` reported a cache hit on an image built from the old content, and two checkouts of
  such a context shared a tag. A file force-added there narrowed the key to the tracked files
  instead. Wherever ignore rules match every file in a context, as they do there or as `private/*`
  does for a context of `private`, every file now counts, tracked or not, by path, permission
  bits, and content. Editor and build leftovers count there too, so a change to one rebuilds.

- **`Config::validate` checks the primary `[workspace].host-path` on disk.** Given a repo root,
  it held every `[[workspace.mounts]]` and `[sidecars.<sc>.mounts]` `host-path` to an existing
  directory but read nothing of `[workspace].host-path`. A typo there validated, and the session
  failed at `podman run`, with podman's `statfs` error naming the resolved path but neither the
  key nor the file. That `host-path` is now held to the same rule, resolved the same way, so
  `Config::load`, `load_for_run`, and `load_for_build` refuse it -- the last as it refuses a bad
  mount, though a build never mounts the workspace. Two new `ConfigValidationError` variants
  report it, `WorkspaceHostMissing` and `WorkspaceHostNotDirectory`, each carrying the `path` as
  written and, as `declared_in`, the file that declared it. `declared_in` is `None` for the
  built-in `.` and for a value set through `Workspace::new` or `Workspace::set_host_path`.
  `Config::validate(None)` still checks nothing on disk, so a caller that validates before
  creating its workspace directory is unaffected.

- **A finished session leaves no volumes behind.** Podman made an anonymous volume for each
  `VOLUME` a container's image declares, and an entrypoint-stdio sidecar's were never removed.
  When its server exited, the `podman start --attach` client was what acted on `--rm`, and
  podman, through 5.7 at least, removes the container on that path without its volumes. Each
  volume left behind held one of podman's `num_locks`, 2048 by default, until launches on the
  host failed with `allocating lock for new volume: ... exceeded num_locks`. A sidecar built on
  `docker.io/searxng/searxng`, which declares two, leaked two per session. A primary leaked its
  volumes only when outrig force-removed it. Every container now runs with
  `--image-volume=ignore`, so podman makes no volume at all: the path holds what the image's
  layers put there, and writes to it land in the container's own layer, which `--rm` already
  removes. A declared path the layers never create is now absent, where podman mounted an empty
  volume over it, so an image whose program expects the directory has to create it. Upgrading
  does not remove volumes already leaked. They are anonymous and name no container, so
  `podman volume prune`, which removes every volume no container uses, is what clears them.

- **An image rebuilds when an uncommitted file in its build context changes.** When the context
  was in a git repo, the cache key hashed only the files git tracks, yet buildah is handed the
  whole directory. A file not yet committed -- a helper script beside a freshly scaffolded
  `Dockerfile` -- could be copied into the image without counting toward its tag. Editing it
  left the key unchanged, so `outrig build` and `outrig run` reported a cache hit on an image
  built from the old content, and two contexts that differed only in such files shared a tag.
  The key now covers every file in the context that `.gitignore` does not exclude, committed or
  not, by path, permission bits, and content, so a rename or a `chmod +x` rebuilds too. A
  symlink also counts by what `COPY` would copy through it, resolved inside the context the way
  buildah resolves it. A tracked file deleted without `git rm`, a symlink to a directory, or a
  submodule in the context used to fail the key computation outright. The first is now hashed as
  absent, and a submodule or nested repository is hashed by the same rule in its own
  repository. A file `.gitignore` excludes still does not count when copied by its own path,
  unless the context itself is ignored or every file in it is. Every build image whose context
  is in a git repo gets a new key, so each rebuilds once after upgrading.

- **`audit`/`filter` interception now covers IPv6.** The nftables redirect matched TCP of either
  family, but the interceptor listened on IPv4 only. So every IPv6 connection from the container
  was refused: it was not in `network.jsonl`, and a filter policy never saw it. The IPv6 literal
  and CIDR entries `[network]` documents could never match anything. Rootless podman gives
  containers an IPv6 route by default, and resolvers prefer IPv6 when there is one, so ordinary
  tools hit this first. The TCP and DNS listeners now take both families on one socket each. That
  also holds their ports in IPv6, so another process in the container can no longer bind the
  IPv6 side and receive redirected connections itself. An IPv4 connection is still recorded under
  its IPv4 `id.orig_h`. A kernel with no IPv6 support at all gets IPv4-only listeners, as before.

- **A lookup sent to any resolver but the installed one is now answered.** Interception rewrites
  the container's resolver to `127.0.0.1`, but a tool that names its own server (`dig @8.8.8.8`,
  or a runtime with a built-in resolver list) has its query redirected to the DNS listener. The
  answer went back from the container's own address rather than the one the query was redirected
  to, so the client discarded it and the lookup timed out. Answers now leave from the address
  each query arrived at, for IPv4 and IPv6 alike.

- **Intercepted DNS no longer falls back to a hard-coded public resolver.** When the host's
  `/etc/resolv.conf` was missing, unreadable, or named no nameserver, the `audit`/`filter`
  DNS listener forwarded every lookup to Cloudflare at `1.1.1.1:53`, without saying so anywhere.
  It did this even when systemd-resolved's `/run/systemd/resolve/resolv.conf` named a usable
  upstream, which had already been read and was then thrown away. That upstream is now used
  whenever `/etc/resolv.conf` names nothing. If neither file names a resolver, attaching fails
  with a `Configuration` error that says what each file held, so a host that had been resolving
  through Cloudflare now fails `audit`/`filter` setup instead.

- **Intercepted DNS follows systemd-resolved's split-DNS routing.** When the host's
  `/etc/resolv.conf` named only loopback addresses -- on a systemd-resolved host, its stub at
  `127.0.0.53` -- the `audit`/`filter` DNS listener passed over them and forwarded every lookup
  straight to the servers in `/run/systemd/resolve/resolv.conf`. That file is a flat list that
  leaves out every link that is not a default route, such as a VPN serving only its own domains,
  so a container's lookup of a name only the VPN serves went to the LAN's resolver, which could
  not answer it and learned the name all the same. The listener now forwards to whatever
  `/etc/resolv.conf` names, a loopback stub included, so resolved routes each container lookup
  as it routes the host's own, including through a VPN that connects mid-session, which the
  list read at attach never saw. One consequence: a bare single-label name such as `nas` that
  the LAN's resolver used to answer can now reach resolved as it is, since the resolver
  interception installs names none of the host's search domains, and resolved does not look such
  a name up over DNS by default. Such a name has to be given in full.

- **One slow DNS lookup no longer stalls the container's others.** The interceptor's DNS
  listener forwarded one query at a time and did not read the next until the current one was
  answered or had waited out its 5s timeout at every host resolver. So one name a resolver was
  slow to answer held up every lookup from every process in that container, a large enough burst
  behind it overflowed the socket and was silently dropped, and in `filter` mode a stalled
  lookup recorded no binding, so a connection the policy allows could be denied. Each lookup is
  now forwarded in its own task, up to 64 at once per attachment. Past that the listener stops
  reading until one finishes. A detach abandons whatever is still in flight, as before.

- **The runtime-user bootstrap refuses a home that is not a directory.** If the image already
  had `/home/<user>` as a regular file, a FIFO, or a symlink, `Container::bootstrap_user` took
  the existing path as done, `chown`ed it -- through the symlink, onto its target, which could
  be a file in the bind-mounted workspace -- and reported the user ready, so every later exec
  ran with a `HOME` it could not use. The home directory is now opened as a directory without
  following a final symlink and `chown`ed through that descriptor, and anything else fails the
  bootstrap with `BootstrapNamespace`, whose `step` now names the home path. This is stricter
  than `mkdir -p` in one place: a symlink to a directory at `/home/<user>` is refused too. A
  symlinked `/home` still works.

- **`getpwuid()` now names the same home as `$HOME`.** When `/etc/passwd` already had an entry
  at the host uid, `Container::bootstrap_user` reused its name but never read its home, and
  created and exported `/home/<name>` regardless. That is the default path: `--userns=keep-id`
  plants an entry before bootstrap runs, with the container's working directory as its home --
  `/workspace` for a primary. So `$HOME` was right, but `~<name>`, `su -`, `sudo`, and anything
  else that asks NSS got the user's checkout, and per-user state written that way landed in the
  repo. A reused entry's home field is now rewritten to `/home/<name>` when it names something
  else, including a six-field entry with no shell, whose last field glibc reads as the home.
  Nothing else in the entry changes. The file is truncated at the entry and it and the lines
  after it appended back, so it keeps its inode, owner, and mode. That is not atomic, so it is
  done only in a container the bootstrap's own handle started. A container from
  `Container::attach` (`outrig mcp --attach`) may already be running other processes, and its
  entry is left as it was.

- **The runtime-user bootstrap refuses a reused name that is not a directory name.** A name
  taken from the image's `/etc/passwd` became `/home/<name>` unchecked, so an entry named `..`
  had bootstrap `chown` the container's `/` to the session user, `../etc` did the same to
  `/etc`, and `a/b` created a root-owned `/home/a` on the way. A name of `.` or `..`, or one
  containing `/`, now fails the bootstrap with `BootstrapNamespace` naming the entry, before
  anything is created or written. A host user name that sanitizes to `.` or `..` falls back to
  `u<uid>`, as an empty one already did.

- **A refused image cleanup no longer disarms its retry.** A build removed its temporary
  `outrig-tmp-*` tag, and a failed label-stamping pass its `outrig-label-*` working container,
  then released the guard that owed the removal whether or not buildah had done it. A removal
  refused for a transient reason -- a lock, a busy image -- left the resource behind with nothing
  coming for it, and a temporary tag stays tagged, so pruning never collects it. The guard now
  stays armed unless the removal worked or buildah reports the target as not there, and a
  refusal is logged as a warning and reissued in the background under the guard's usual bounded
  retries. The build's own result is returned either way.

- **A build image's name is held to the separators podman accepts.** The name becomes the
  repository of the image's tag, and the rule let any run of `.`, `_`, and `-` separate its
  parts. `a..b`, `a._b`, `a-.b`, and `a___b` validated, and `outrig build` and `outrig run` then
  failed when buildah refused the tag as an "invalid reference format". Parts are now separated
  by one `.`, one or two `_`, or a run of `-`, as in podman's reference grammar. A name this
  newly refuses could never have been built. The error now names what is wrong -- the character
  or the separator -- rather than restating the whole rule.

- **The filesystem-view helper builds with Rust 1.99.** The `outrig-enter` launcher declares the
  libc functions it calls itself, and declared `open` without the `...` that ends its C
  prototype. The standard library calls `open` too, so Rust 1.99 refuses that declaration by
  default, and the build script's compile of the launcher failed. The build went on with only a
  cargo warning, and every `view = "primary"` sidecar then failed to start with "this outrig was
  built without the filesystem-view helper". `open` is now declared variadic, as in C.

## [0.2.0](https://github.com/tgockel/outrig/releases/tag/outrig-v0.2.0) - 2026-09-23

The first release since 0.1.0. It breaks the public Rust surface in most of the ways a 0.1
consumer will notice, so everything below is measured against **0.1.0** and **Migrating from
0.1** is the ordered list of work. Read it before the entries: three of the breaks it names
are compiler-silent, and a consumer who updates, compiles clean, and stops there will be
wrong about all three.

### Migrating from 0.1

Every break a 0.1 consumer hits, by name, so that the list can be worked through rather than
reconstructed from the entries below.

Most are source breaks, and the compiler finds those for you. Three are not, and they are the
ones to read first, because a consumer can update, compile clean, and still be wrong:
**referenced-sidecars-only** changes which sidecars a config starts, **advertised tool names**
changes the strings a cached tool list holds, and **the implicit preamble** changes what an
agent that omits `preamble` sends. Four more are compile breaks with a silent half, where
fixing the signature does not settle the behavior: `LaunchSpec::from_config` (what the session
enforces), `ExecOptions` (where an exec with no workdir runs), `Model::source` (it panics
rather than failing to compile), and `Workspace::set_container_path` (which provenance
survives).

**There is no stable binary ABI, and this release does not introduce one.** The crate produces
ordinary `rlib` and metadata artifacts. It exposes no `cdylib`, no stable `extern "C"` entry
points, no `#[repr(C)]` types, and no fixed symbol layer. Public type layouts moved here and
downstream crates rebuild against the new ones, as Cargo does for any dependency. Nothing in
outrig claims ABI compatibility across versions, and nothing should be built on the assumption
that it does.

- **Toolchain and platform.** The minimum supported Rust version (MSRV) is 1.88, up from
  1.87. outrig builds for Linux on x86-64 and AArch64 only -- its container plumbing calls
  `setns(2)` and `CLONE_NEW*` unconditionally, so any other target stops at a `compile_error!`
  in `lib.rs` rather than failing later. podman 4.3 or newer is required at run time, and the
  matching `<arch>-unknown-linux-musl` target is needed to build `view = "primary"` sidecars.

- **rmcp 1.x -> 3.1**, two major versions. rmcp types are public only where an item exists to
  participate in rmcp's own machinery -- implementing one of its traits, or handing a value
  straight back to it. What survives is eleven items, all under `outrig::mcp_proxy`:
  `ProxyServer`'s dispatch and listing methods, its `ServerHandler` impl, and
  `SUPPORTED_PROTOCOL_VERSIONS`. For those, an rmcp major is an outrig major. Everywhere a
  value carried something outrig reports in its own right, the type is now outrig's:
  `OutrigError::McpService` and `McpToolsListFailed::source` carry `McpSessionError` with an
  `McpFailureKind` (`Transport`, `Protocol`, `Timeout`, `Canceled`, `Other`) and a rendered
  `message`, so match on the kind rather than on rmcp's `ServiceError`. Delete any arm for
  `OutrigError::McpServerInitialize` and any `?` relying on `From<ServerInitializeError>`;
  both are gone, and a caller that drives `serve_server` itself holds rmcp's error directly.
  One coupling is knowingly left: `McpStartupFailure::source` is a boxed `dyn Error` that in
  practice holds rmcp's `ClientInitializeError`, so no signature breaks across an rmcp major
  but a downcast onto that type starts returning `None`.

- **`#[non_exhaustive]` on 92 public types and 45 variants** -- two separate consequences.
  *Construction*: a `#[non_exhaustive]` struct cannot be built with a struct expression from
  outside this crate, and that **includes functional update**, so `..Default::default()` is
  not a workaround. Use the type's `new()` plus its `with_*` methods, or `Default::default()`
  followed by assignment to the fields that are still public. *Matching*: every `match` on an
  outrig public enum needs a `_ =>` arm, and a sealed struct variant needs `..` in its pattern
  even when you bind every field it has today. A sealed variant is unconstructible from
  outside forever, which is why the ones that were previously built downstream -- notably
  `McpServerSpec::Full` and `LlmProvider::OpenAi` -- gained constructors in the same change.

- **`BackingClient` is sealed.** A downstream `impl BackingClient for MyType` no longer
  compiles and has no replacement. Drive `ProxyServer` with `Arc<McpClient>`; a blanket impl
  covers `Arc<T>`, so a `Vec<Arc<McpClient>>` needs no upcast. `error::IoPathExt` is sealed
  the same way -- calling `path_ctx` is unaffected, implementing the trait is not.

- **`ImageTag` is opaque.** It was `pub struct ImageTag(pub String)`. Replace `ImageTag(s)`
  with `ImageTag::new(s)` or `s.into()`, and `tag.0` with `tag.as_str()` when borrowing or
  `tag.into_string()` when you need the `String` itself.

- **Remote providers are constructed through an options struct.**
  `LlmProvider::openai(base_url, api_key, options)` and the new
  `LlmProvider::anthropic(base_url, api_key, options)` take `OpenAiOptions` and
  `AnthropicOptions`; each carries `request_timeout_secs` and the retry configuration that
  used to hang off the enum. `LlmProvider::with_retry_budget_secs` is gone -- it was a silent
  no-op on the in-process variant, which had nowhere to record it. The no-override spelling is
  `OpenAiOptions::new()`. They are deliberately two types rather than one shared one, so
  either provider can grow a setting the other has no meaning for. `request-timeout-secs` is
  now range-checked, and `retry-budget-secs` defaults to 600 with `0` meaning no retries.

- **`LlmProvider::Mistralrs` is a braced variant**, `Mistralrs {}`. Patterns become
  `LlmProvider::Mistralrs { .. }`. It is deliberately *not* `#[non_exhaustive]`, so it stays
  constructible from outside.

- **`Model::provider` is `Option<String>`**, because a row names a provider or other models
  and never both. `Model::new(provider)` and `Model::alias([..])` construct one, and
  `Model::source()` returns a `ModelSourceRef` saying which it is. `source()` **panics on a
  hand-built `Config` that has not been validated** -- it is total only after
  `Config::validate`. Read `provider` and `alias` directly if you must stay total.
  `Model::resolved_model_path(repo_root)` is the one place a relative `model-path` gets its
  base, and that base is the repo root rather than the declaring file.

- **`ExecOptions` replaces the `env` parameter.** `exec_stdio(&argv, &env_map)` becomes
  `exec_stdio(&argv, &ExecOptions::new().with_env(env_map))`, and `exec_capture` joins it with
  the same shape. `with_workdir` sets `--workdir`. Note what an *unset* workdir means: a
  workspace-backed launch sets the working directory on the run, so an exec with no workdir
  lands in the workspace -- on the host-mounted checkout -- not in the image's `WORKDIR`. A
  relative or destructive command needs `with_workdir` unless that is what you meant.
  `Container::create_initialized` took the same treatment, trading seven positional parameters
  for `ContainerCreateOptions::new(image, launch, name)` plus `with_*`.

- **Config paths that carry provenance are private, behind accessor pairs.** `Workspace` has
  `host_path()` / `container_path()` for the effective value -- what was declared, else the
  built-in default -- and `declared_host_path()` / `declared_container_path()` for whether the
  config said anything at all; `set_host_path` and `set_container_path` write them. Only
  `set_host_path` clears the recorded `ConfigSource`, because only the host path is resolved
  against the file that declared it: a hand-set one belongs to no file and resolves against
  the `repo_root` argument instead. `set_container_path` leaves that provenance intact, so
  changing the container path of a workspace loaded from the global config keeps its relative
  `host-path` resolving against the global config's directory. The same rule reaches
  `MountConfig` (all three fields, plus `config_source()` and `resolved_host_path()`),
  `ImageConfig` (`dockerfile()` / `context()`, written together by one `set_build_paths`,
  because a config with one of the pair set is not a shape that exists), and `NetworkConfig`
  (`mode()` / `declared_mode()` / `set_mode`, `policy()` / `set_policy`). The TOML keys are
  unchanged; this is a Rust-source break only.

- **The mount errors reshaped.** `MountRuleViolation` and the five
  `ConfigValidationError::WorkspaceMount*` variants are sealed struct variants, each carrying
  `declared_in: Option<PathBuf>` so an error can name the file to go and edit. Add `..` to
  those patterns. The largest single break is that `WorkspaceMountContainerRoot` stops being a
  unit variant -- it is the case with no path in its message at all, which is exactly why it
  needed the clause. `declared_in` is `None` for a hand-built `MountConfig`, and no repo-config
  fallback is substituted: naming a file that never mentioned the mount would be a fabrication.

- **The bootstrap helper is gone.** `container::direct_bootstrap_supported` was public and has
  no replacement -- it answered whether a host would need `useradd`/`groupadd` inside the
  image, and there is no longer a yes case, because the runtime user is written into the
  container from the host through its own namespaces. The `OUTRIG_BOOTSTRAP` environment
  variable went with it and is inert. `Container::bootstrap_user` is unchanged.

- **`LaunchSpec::from_image_config` is gone; `LaunchSpec::from_config` replaces it**, and the
  shapes differ in three ways at once. 0.1's
  `from_image_config(&image_config, &workspace, repo_root, log_dir) -> Self` was synchronous
  and infallible and took the two config fragments it needed. The replacement is
  `from_config(&config, image_name, repo_root, log_dir).await?` -- `async`, returning
  `Result`, and taking the whole `Config` plus the name of the image-config to lower, since it
  now resolves sidecars and the network block as well. Naming an image-config the config does
  not declare is the error case that makes it fallible.

  **Check the network behavior while you are rewriting the call.** A previous build wrote
  `NetworkSpec::default()` and never read `config.network`, so an embedder whose config
  declared `mode = "audit"` or `mode = "filter"` with an allow list got a session with no
  interceptor attached, and nothing said so. Assume an earlier build enforced nothing here,
  whatever the config said -- including if you arrived through a 0.2 release candidate, where
  `from_config` already existed and the compiler will flag nothing.
  `Config::validate_as_repo` is the new check that a repo-side config declares only `mode`;
  `merge` is infallible and will drop a repo policy rather than report it, so an embedder
  assembling one by hand should call it.

- **Top-level sidecars instantiate by reference.** `[sidecars.<sc>]` is declared once at the
  top level and started only when some `[mcp]` entry names it. Declaring a block instantiates
  nothing, which retires a sidecar that hosts no MCP servers and one whose servers came only
  from its image's `org.outrig.mcp` label. `McpServerSpec::entrypoint_in_sidecar` completes the
  set, so the four placements the TOML can describe are the four an embedder can construct.

- **`McpToolResult::content_text` is `render_text()`**, a method rather than a field, and
  deliberately under a different name: a method spelled like the old field would let a call
  site keep compiling while its meaning changed from "the result" to "one view of the result".
  The rendering is byte-identical for text-only results. A result is now an ordered
  `Vec<McpContent>` beside `structured_content` and `_meta`, and `McpTool` carries the whole
  upstream descriptor.

- **Advertised tool names carry a hash suffix whenever outrig had to change them**, not only
  when they were too long. Anything holding a cached tool list must refresh it. The common case
  is untouched -- `fs__read_file` and `outrig__subagent` are byte-for-byte what they were --
  but a server name ending in `_` or containing `__`, an upstream name outside the permitted
  character set, and every already-suffixed name all move.

- **The implicit preamble is gone**, for embedders reading agent config: an `Agent` that omits
  `preamble` now means no system prompt, where 0.1 substituted a fixed sentence.

- **`style = "mistralrs"` is deprecated but operational.** `LlmProvider::Mistralrs`,
  `MistralrsDeviceSpec`, the six `Model` weight fields, `Config::model_cache_root`, and the
  nine `ConfigValidationError` variants policing them will be removed in a future release --
  not this one. Nothing is removed here and no key changed spelling. Point a `style = "openai"`
  provider at an OpenAI-compatible server on `localhost` instead.

### Added

- **`image::read_image_env(tag, transcript)`** returns a local image's declared `Config.Env`
  as a `KEY` -> `value` map. It is the same `podman image inspect` read `read_image_labels`
  and `read_image_entrypoint_cmd` already make, one field over, and it starts no container.
  An embedder layering its own environment over a per-repository image's `PATH` -- what a
  `view = "primary"` sidecar needs, since it keeps its own image's environment -- no longer
  has to shell out to podman for that one value. The map rather than the raw `KEY=value`
  list is the point: precedence is what the caller is computing. An entry without `=` is
  skipped, and a repeated key takes its last entry.

- **`Model::resolved_model_path(repo_root)`** returns `model_path` made absolute, and is the
  single place the base for a relative one is chosen. `Config::validate` and the CLI's model
  resolution both call it; they used to join the same value independently, against the repo
  root and against the process's working directory respectively, and agreed only when `outrig`
  happened to be invoked from the repo root.

  The base is the repo root rather than the declaring file's directory, which makes
  `[models.<name>].model-path` the one exception to the rule `ConfigSource` states for every
  other config-declared path. `Model` therefore gains no `ConfigSource` and no accessor break.
  The consequence to know: a global `[models.<name>]` with a relative `model-path` resolves it
  under whichever repo is current, so name an absolute path there.

- **MCP tool results carry the protocol's data.** `McpToolResult` is an ordered
  `Vec<McpContent>` -- text, images, audio, embedded resources, resource links -- beside
  `structured_content` and result-level `_meta`, and `McpTool` carries the whole upstream
  descriptor: `title`, `output_schema`, `annotations`, `icons`, `_meta`. `ToolHandle` grows the
  same fields. A 0.2.x consumer may depend on a tool result reaching it, and reaching a client
  connected to `outrig mcp`, with every block in order and nothing but `resultType` normalized.

  **Breaking: `McpToolResult::content_text` the field is gone**, replaced by
  `McpToolResult::render_text()`. It had been the only result model there was, so a consumer
  who shipped against it would have built around a rendering; keeping both a stored string and
  the blocks it was rendered from is two sources of truth that can disagree. The rendering
  itself is unchanged -- same placeholders, same newline joins -- so a transcript recorded
  against 0.1 reads the same. `McpToolResult::ok` and `::error` still build a single text
  block; `McpToolResult::from_content` takes the list.

  The types are outrig's, not the MCP SDK's. That is the boundary this crate holds to: SDK
  types appear in the public API only where an item exists to participate in the SDK's own
  machinery -- `ProxyServer`'s `ServerHandler` impl and the two `RequestContext`-free halves of
  it, plus `SUPPORTED_PROTOCOL_VERSIONS`, which is returned from one. For those, an SDK major
  is an outrig major. Anything outrig reports in its own right is outrig-typed, so an SDK
  upgrade does not reach a caller who only ever handled a tool result.

  A content kind the SDK knows and this build does not is kept as the JSON it arrived as and
  forwarded unchanged, rather than being flattened to a placeholder. A kind the SDK itself does
  not know never arrives: it fails to decode one layer below outrig.

  `resultType` is deliberately not relayed: `ProxyServer` answers `complete`, because `task`
  and `input_required` promise follow-up methods it does not implement.

- **`mcp_proxy::SUPPORTED_PROTOCOL_VERSIONS`**, the ordered list of MCP protocol revisions
  outrig's servers are known to serve correctly, and
  `ProxyServer::supported_protocol_versions` returning it. Both exist so the ceiling on what
  `initialize` may agree to is outrig's own rather than whichever revisions the SDK happens to
  know; see **Fixed** for what the inherited one cost.

- **`OutrigError::Canceled`**, carrying the program and argv of a command that a caller's
  stop signal ended before it finished. Distinct from `Process` (the command ran and exited
  badly) and from `Spawn` (it never started). Receiving it means the child is already dead
  *and* already reaped -- the cooperative path waits for that before it returns.

- **`OutrigError::SidecarNotUnwound`**, carrying a `SidecarUnwindFailure` with the sidecar, why
  it was being torn down, and what tearing it down could not finish.
  `SidecarUnwindFailure::new` builds one from outside the crate, which the CLI needs for the
  sidecars it starts itself. A sidecar whose servers
  fail to start is detached and stopped; when that also fails, a live container is left
  carrying interception no attachment owns, and the caller used to see only the startup error.

- **`Container::stop_or_keep`**, `stop` that hands the container back when it did not stop:
  `None` means it is gone and the handle with it, `Some` carries both the failure and the
  handle. For a caller compensating for an earlier failure, where a container that would not
  stop is still running and dropping the handle removes the last chance to try again in an
  orderly way. The disposition is in the signature so that keeping it is not something a call
  site can forget -- it was forgotten in three of them.

  Both forms now report a stop or a removal that did not work, where every outcome but a
  timeout used to read as success and a timeout read as a completed stop: podman refusing the
  removal left the handle disposed and untracked with nothing retrying it, and a removal that
  never answered was reported as "gone" about a container whose state was unknown. Anything but
  a confirmed removal hands the container back. A filter matching nothing -- what `--rm` having
  already done the work looks like -- is still a success.

  The stop now names the container podman made rather than the name it was asked for. A handle
  kept for a retry can outlive its name -- the container goes away, the name is free, something
  else takes it -- and a retry aimed at the name would stop that one. Removals have been scoped
  to the creating attempt since names were first guarded, on the grounds that a name is a
  request and not a claim; stops had not been.

  That id is the full hex podman prints from the `create` that made the container, and nothing
  else is accepted as one: a wrapper script or an engine with another output format would
  otherwise hand back a *container selector* that every later stop would name. A creation whose
  output carries no id fails while the attempt-label guard is still armed, so what was made is
  removed rather than kept under a handle that cannot name it.

  The stop itself is bounded now. `-t` is how long podman waits for the *container's* processes
  before killing them and says nothing about the client asking for it, so a wedged client or an
  engine that never answered used to hold `stop` for the rest of the session -- on the path of
  every sidecar compensation and every shutdown. It gets the grace the container is owed plus a
  floor for the client, and a timeout hands the container back. That sum saturates: `Duration`
  addition panics on overflow, so a caller passing `Duration::MAX` -- or anything within the
  floor of it -- used to bring the process down before any cleanup ran.

- **`error::superseded_by_a_confirmed_stop`**, which takes a failure and the thing it was
  attached for and returns what is still worth telling a caller once the container has been
  confirmed stopped. A `NetworkAttachNotUndone` says a container may still be carrying
  interception nothing owns; stopping it ends that claim, and handing the error on anyway
  reports obligations against something that no longer exists. Public because the CLI unwinds
  its own sidecars and needs the same rule.

- **`OutrigError::NetworkAuditUnwritten`**, carrying a container, how many of its audit
  records could not be written, the first failure, and -- when the log may hold a partial
  record -- what stopped the writer proving otherwise. A writer that had to be stopped
  reports one of these per attachment whose records it was still holding, with that
  attachment's own count. Both, not one in place of the other:
  they say which record was lost, and whether the file can still be trusted. A count rather
  than an entry per record: a container that can open connections can make the sink fail as
  often as it likes,
  so an outage such as `ENOSPC` would otherwise grow host memory, and the teardown error, for
  as long as it lasted.

- **`OutrigError::NetworkAttachNotUndone`**, carrying a `NetworkAttachFailure` with the
  container, the failure that stopped the attach, and everything undoing it could not put back.
  An attach that fails and is fully undone still returns the plain cause -- the container is as
  it was and the call can be retried. This is the other case, and it is a different thing to be
  told, because the container may still be carrying interception that no attachment owns. The
  residue stays armed for the destructor to reissue, so it is a report rather than the last word.

- **`OutrigError::NetworkConnectionsUnfinished`**, carrying the grace that expired. Distinct
  from `NetworkTasksAborted`, which says an attachment's accept and DNS loops had to be
  stopped: this says a *connection* was still running after that, so a bridge may still be
  moving bytes for a container the caller has been told is detached. Both windows can expire in
  one teardown.

- **`OutrigError::NetworkTeardown`**, carrying a `NetworkTeardownFailure` of
  `NetworkTeardownCause`s -- one per obligation a detach could not discharge, each naming its
  container and boxing the error that stopped it. Detaching runs several independent
  obligations, and one failing is no reason to skip the others, so teardown collects rather
  than short-circuits. `NetworkTasksAborted` and `NetworkTaskPanicked` carry what used to be
  prose: a task that had to be aborted after its grace, and one that panicked.

- **`Config::validate_as_repo`**, the rules that apply to a repo config file rather than to a
  merged one. Today there is one: `[network]`'s `default`, `allow`, and `deny` describe the
  machine's egress and belong to the operator, so a repo config may declare `mode` and
  nothing else. `Config::load` applies it to the repo file it reads; an embedder assembling a
  repo-side `Config` by hand should call it too, because `merge` is infallible and drops a
  repo policy rather than reporting it. The new `ConfigValidationError::RepoNetworkPolicy`
  carries the offending key.

  The rule previously lived in a raw-TOML text scan, so it applied only to configs that came
  from files and could be defeated by formatting; it now reads the parsed value. Keeping its
  fidelity is why every policy key is an `Option` and not a bare value -- a bare
  `NetworkAction` or `Vec` cannot tell an absent key from an explicit `default = "deny"` or
  `allow = []`, so moving off the text without them would have quietly started accepting the
  spellings the scan rejected. `outrig` no longer depends on `toml_edit`; the two text scans
  were its only users.

- **`McpServerSpec::entrypoint_in_sidecar`**, the constructor for an entrypoint-stdio server
  hosted by a sidecar declared under `[sidecars.<sc>]` -- no `command`, because that container's
  own ENTRYPOINT is the server. The config path has always expressed it as
  `fs = { sidecar = "tools" }`, and the library had no way to build it: `exec` always sets a
  command, `entrypoint` always sets the *anonymous* sidecar's `image`, and stacking
  `with_sidecar` on the latter is the `McpPlacementConflict` validation exists to reject. The
  four placements the TOML can describe are now the four an embedder can construct.

  It is the counterpart of `entrypoint`, which gives the server a dedicated anonymous sidecar
  instead, and it is subject to the same rules the parsed form is -- `sidecar` must name a
  declared block, `args` may be declared on the block or the entry but not both. Outrig's own
  built-in default config is exactly this shape, so parity here is not hypothetical: it was
  reached by parsing TOML because the library could not be asked.

- **`[<...>.security]` gains an `unmask` key**, an ordered list of paths excluded from podman's
  default masking, lowered one `--security-opt=unmask=<path>` per entry beside the existing
  `--device` loop. It rides `ContainerSecurity`, `SecuritySpec`, and `ContainerLaunchSpec`, so
  images and sidecars declare it the same way and both `podman run` and `podman create` carry
  it. Default empty: no existing launch changes.

  This is the key that makes a **nested container runtime** possible at all. The kernel's
  "fully visible" rule for procfs (`mount_too_revealing` in `fs/namespace.c`) lets a process in
  a non-initial user namespace mount a fresh `procfs` only while the `/proc` already in its
  mount namespace is unobstructed. Podman's default hardening mounts read-only tmpfs over
  `/proc/acpi`, `/proc/scsi`, and friends, and those mounts are created by a more privileged
  namespace and locked -- so no capability the container can hold will remove them, and an
  inner `podman run` dies at creation with ``crun: mount `proc` to `proc`: Operation not
  permitted``. Measured against podman 5.7 on Linux 7.0, the working recipe is
  `unmask = ["/proc/*"]`, `cap-add = ["SYS_ADMIN"]` (inner-namespace capabilities are bounded
  by the outer set), and `devices = ["/dev/fuse", "/dev/net/tun"]` -- the second device for
  `pasta`, podman 5's default rootless network backend, which an earlier published recipe
  for this omitted.

  Entries reach podman verbatim, so `unmask = ["ALL"]` stays expressible without an image that
  asked for `/proc/*` being silently widened into it. Seven `ConfigValidationError` variants
  come with it, and every one of them exists because the alternative is silence rather than a
  failure: `UnmaskPathEmpty`; `UnmaskPathRelative` (absolute paths and `ALL` only);
  `UnmaskPathListSeparator`, since podman splits an unmask value on `:` and a colon-joined
  entry would expand back into several at launch; `UnmaskPathDuplicate`; `UnmaskPathBadGlob`,
  because podman answers a malformed pattern with a log line and a container whose path is
  still masked; and `UnmaskAllNotCanonical` / `UnmaskAllNotAlone`, because podman lifts the
  *read-only* paths -- the ones that make `/sys/fs/cgroup` writable -- only when `ALL` is
  spelled in exact uppercase and comes first. Lowercase `all` and `["/proc/*", "ALL"]` both
  still clear the masked paths, so they look like a full unmask and are not one. outrig
  rejects them rather than reordering a caller's list behind their back.

  **This retracts the `newuidmap` rationale previously given for `no-new-privileges`.** That
  rationale said a nested rootless podman needs `newuidmap`, a setuid binary, so `no_new_privs`
  must be cleared for it. Under `--userns=keep-id` that never happens: the primary's user
  namespace is owned by the host user, so its owner is inside-UID 1000 rather than 0, and the
  kernel grants
  capabilities in a namespace only to a process whose effective UID *is* the owner -- so
  reaching euid 0 through `newuidmap` gains nothing and fails. With no `/etc/subuid` entry
  podman takes its rootless single-mapping path instead, creating the namespace with a plain
  `unshare` and never calling `newuidmap` at all. That is the path the recipe above runs on,
  with `--security-opt=no-new-privileges` still applied. Adding `/etc/subuid` and
  `/etc/subgid` entries actively breaks nesting by pushing podman back onto the `newuidmap`
  path. The key itself is unchanged and still useful for images that do carry setuid tooling;
  only its stated motivation was wrong.

- **A `[models.<name>]` entry can name other models instead of a provider.** The new `alias`
  key takes one model name (`alias = "opus-5"`) or an ordered list of them
  (`alias = ["opus-5-bedrock", "opus-5-anthropic"]`), and both spellings deserialize through
  the same helper `model-file` already uses. `Model::alias` joins `Model::new` as a
  constructor, `Model::source` returns the new `ModelSourceRef` discriminating the two shapes,
  and `Config::model_candidates` flattens an alias graph to the ordered list of concrete model
  names it stands for.

  An alias *is* a model: it lives in the same table, under one namespace and one lookup, so
  everything that already accepts a model name accepts it unchanged. A separate
  `[model-aliases]` table would have needed a documented precedence rule for a name declared
  in both; inside one table that collision cannot be expressed, so the rule does not need to
  exist.

  Six `ConfigValidationError` variants come with it -- `ModelSourceMissing`,
  `ModelSourceConflict`, `ModelAliasEmpty`, `UnknownModelAliasTarget`, `ModelAliasCycle`, and
  `ModelAliasTooDeep`, the last bounding traversal depth at `MODEL_ALIAS_DEPTH_MAX` (32) so a
  long chain reports a bad config instead of exhausting the stack. The enum is
  `#[non_exhaustive]`, so all six are additive. Unlike the other model rules,
  these are checked on every validation path including `outrig build`'s: they establish an
  entry's *shape* rather than resolve a cross-reference, and until `provider` became optional
  serde's own "missing field" enforced half of it everywhere.

  `Config::model_candidates` is the first method on `Config` that is neither `load*` nor
  `validate*`. It is public because both crates walk this graph -- validation checks it, and
  the binary's resolver selects from it -- and two traversals that had to agree on ordering
  and on cycle handling would be two chances to disagree.

- **Anthropic's native Messages API is a provider style.** `style = "anthropic"` on a
  `[providers.<name>]` block reaches Claude directly -- `POST {base-url}/v1/messages` with
  `x-api-key` auth, tools advertised as `input_schema`, and `tool_use` / `tool_result` content
  blocks -- rather than through an OpenAI-compatible bridge. It takes the same `base-url`,
  `api-key`, and `request-timeout-secs` fields as `style = "openai"`, and the same timeout,
  transient-retry, tool-call, history, and subagent behavior applies. `base-url` is the API
  root (`https://api.anthropic.com`); a trailing `/v1`, `/messages`, or `/v1/messages` is
  trimmed if present. Reaching Claude through a bridge is still an `openai` provider pointed
  at that bridge, and both remain supported.

  `LlmProvider::Anthropic` and its `LlmProvider::anthropic(..)` constructor arrive together
  with the `#[non_exhaustive]` sweep below, so a match with a catch-all arm keeps compiling.

- **`retry-budget-secs`,** as `Config::retry_budget_secs` and a field on the `OpenAi` and
  `Anthropic` variants of `LlmProvider`, bounding how long a transiently-failing LLM call
  keeps retrying. `DEFAULT_RETRY_BUDGET_SECS` is `600` and `RETRY_BUDGET_SECS_CEILING` is
  `3600`; `0` disables retries. A provider's own value wins over the top-level one, which
  wins over the default. Over-ceiling values are rejected with the new
  `ConfigValidationError::RetryBudgetSecsTooLarge`.

  Set it with `OpenAiOptions::with_retry_budget_secs(..)` or
  `AnthropicOptions::with_retry_budget_secs(..)`. The options struct is also what replaces the
  positional timeout argument to `LlmProvider::openai(..)` / `::anthropic(..)`, detailed under
  **Changed**. `LlmProvider`, its `OpenAi` and `Anthropic` variants, and `Config` are
  `#[non_exhaustive]`; `Mistralrs {}` deliberately is not, so it stays constructible.

- **`LlmProvider::style()`,** the `style` tag a provider serializes as. It lives next to the
  serde attributes that define those tags, so a diagnostic or a label can name a style
  without retyping the string somewhere it can drift out of agreement with what the config
  file actually accepts.

- **`[models.<name>].max-tokens`,** the output-token ceiling for turns run against that
  model. `[agents.<name>].max-tokens` still wins where it is set; the model value covers
  every agent that uses it and is `None` by default, so nothing changes for a config that
  does not set it.

  It exists because Anthropic requires `max_tokens` on every request and the ceiling is a
  property of the model, not of the role using it. outrig sends the published ceiling for
  the Claude identifiers it recognizes; any other identifier now has somewhere to declare
  one other than every agent that names it. Setting neither is no longer an error: an
  Anthropic model outrig has no published ceiling for falls back to 32768 and says so once
  on stderr, naming the tables the ceiling belongs in. The fallback errs high on purpose --
  a model whose real limit is lower rejects the request and names that limit, whereas a
  ceiling set too low truncates replies with nothing logged.

- **Relative config paths resolve against the file that declared them.** A path in
  `~/.outrig/config.toml` (or a `--global-config` file) is now relative to that file's own
  directory rather than to the repo root. The practical effect is that a global
  `[images.<name>]` can finally use the build shape: its `dockerfile` and `context` live beside
  the global config and resolve identically from any repo on the machine. Before this, such a
  block parsed and validated as legal but was joined onto the current repo root, so it either
  failed with `DockerfileMissing` or -- worse -- silently picked up a same-named path inside the
  repo. The same fix covers `host-path` in `[[workspace.mounts]]` and `[sidecars.<sc>.mounts]`,
  which matters most for workspace mounts: global and repo mount lists are *concatenated*, so a
  single base directory could never have been right for every element of the result.

  Repo-declared paths are unchanged in every case, and absolute paths were never affected. An
  entry that never went through `Config::load` -- anything hand-built from the library API --
  records no source and keeps resolving against the `repo_root` it is passed.

  The provenance is carried, not discarded after use: `ConfigSource` is public, with
  `base_dir()` for the directory paths resolve against and `config_path()` for the file to name
  in a diagnostic. `ImageConfig::config_source()`, `ImageConfig::base_dir()`,
  `ImageConfig::resolved_build_paths()`, `MountConfig::config_source()`,
  `MountConfig::resolved_host_path()`, and `Workspace::resolved_host_path()` expose it.

  `ConfigValidationError::DockerfileMissing` and `ContextMissing` gained a
  `declared_in: Option<PathBuf>` field, so a global entry's failure no longer reads as a repo
  problem. Both variants were already `#[non_exhaustive]`, so this is additive. It is an
  `Option` rather than a defaulted path because a filename in an error message is a claim: an
  entry built by hand and validated directly has no declaring file, and the message omits the
  `(declared in ...)` clause entirely rather than naming a config that never mentioned it.

- **The library API reaches every sidecar placement.** A hand-built `SidecarSpec` can now host
  an entrypoint-stdio server -- one with no `command`, whose container's `ENTRYPOINT` is the
  server -- with `SidecarSpec::with_entrypoint_server(name, args)`, and can run it against the
  primary container's filesystem view with `with_view(SidecarView::Primary)`. Both
  `Outrig::add_sidecar` and `LaunchSpec::with_sidecar` accept them, so an embedding program
  reaches the same tool
  topology as `outrig run` -- including serving an off-the-shelf MCP image over the primary's
  own tree. `SidecarSpec::with_server_spec(name, server)` is the general form the other
  `with_*server` methods are shorthands for, for a server that needs both a transport and an
  environment.

  `view = "primary"` from the library is the same posture change it is from the CLI
  (`CAP_SYS_ADMIN` and `CAP_SYS_PTRACE` in the primary's user namespace), and a build without
  the `<arch>-unknown-linux-musl` helper fails before any container is created, naming the
  missing artifact. The helper is materialized into the `LaunchSpec`'s log directory.

  The placement rules are no longer duplicated: a hand-built spec that sets `view = "primary"`
  alongside workspace access, or hosts an entrypoint server next to another server, is rejected
  by the same code and with the same message as the equivalent `[sidecars.<sc>]` block.
- **`Outrig::exec_stdio` and `Outrig::exec_capture`** run a command in the *primary* container
  as the session's runtime user -- the first streaming, the second returning a
  `std::process::Output` with a non-zero exit reported as data rather than an error. The
  primary `Container` stays private, so an embedder cannot stop a container the session owns.
- **MCP sidecar containers** -- an MCP server can run in its own container alongside the
  primary. `LaunchSpec::with_sidecar` declares sidecars at launch (abort-only: any failure
  tears down everything already started), and `Outrig::add_sidecar` starts one mid-session,
  returning the new tool handles so callers need not diff `tools()`. `SidecarSpec` and
  `SidecarServerSpec` are the builder types -- a raw podman image ref used verbatim, plus
  workspace access, mounts, security, and servers.
- **Config-driven sidecar placement** -- `LaunchSpec::from_config(&Config, image_name,
  repo_root, log_dir)` translates an image config's `[mcp]` map into the primary MCP map plus
  resolved `SidecarSpec`s, resolving a sidecar's image against sibling `[images.<name>]`
  blocks. It replaces `LaunchSpec::from_image_config`; see **Removed**.
- **Entrypoint-stdio MCP servers** -- an image whose `ENTRYPOINT` is itself the server (an
  inline image with no command) is supported, so off-the-shelf MCP images work with no
  repo-side command knowledge. Launch splits into `podman create` + `podman init` +
  `podman start`, which lets the network interceptor attach to the held process before the
  server's first packet.
- **Sidecars that share the primary's filesystem view** -- `view = "primary"` runs a sidecar's
  server against the primary container's own tree, via the embedded `outrig-enter` launcher,
  so a server needs no bind mount and cannot disagree with the primary about paths. It is
  entrypoint-stdio only, requires the `<arch>-unknown-linux-musl` helper at build time, and
  costs `CAP_SYS_ADMIN`/`CAP_SYS_PTRACE` in the primary's user namespace.
  `OutrigError::FilesystemHelperUnavailable` names the missing artifact, and the build-time
  reason it was not produced, when the helper is absent.

  The launcher holds those capabilities only until the graft is in place: it clears its
  supplementary groups and becomes the session's uid/gid immediately before exec'ing the
  payload, which drops the permitted, effective and ambient sets with the uid transition. So a
  server placed this way is indistinguishable from an exec-stdio one in what it may do and what
  it may own -- in particular, what it writes into the workspace comes back owned by the
  invoking user. A server needing root over the primary's filesystem is not supported.
- **Device passthrough and a no-new-privileges opt-out** -- `[image.security]` carries
  `devices` and `no-new-privileges`, surfaced as `ContainerSecurity`. `no_new_privileges`
  defaults to `true`, so the default posture is unchanged from 0.1.0.
- **The container's runtime user is written from the host** -- the session user is grafted
  into the container's `/etc/passwd` and `/etc/group` without executing anything inside it,
  so a bootstrap no longer depends on the image shipping `useradd`.
- **`subagent-depth-max` and `subagent-width-max`** bound how deeply subagents nest and how
  many one agent may hold at once. Both are top-level `Config` keys with an
  `[agents.<name>]` override; the defaults are 3 and 8.
- **Every podman/buildah command line is logged at debug level**, so a session can be
  reconstructed from a trace without reproducing it.
- **Arguments for entrypoint-stdio MCP servers** -- an `args` key on `[images.<name>.mcp]`
  entries and on `[sidecars.<sc>]` blocks supplies the container's trailing argv,
  so images that take their configuration positionally (`docker.io/mcp/filesystem` and most of
  the MCP catalog) can be named and run without spelling out their internal layout as an
  exec-stdio `command`.
- **Named sidecars can be entrypoint hosts** -- a `[sidecars.<sc>]` block whose
  one MCP entry omits `command` runs that image's `ENTRYPOINT` as the server, which is how an
  entrypoint-stdio server gets a workspace view, mounts, or its own security policy. Such a
  block hosts exactly one server and must be `start = "auto"`.
- `SidecarSpec`, `SidecarServerSpec`, `SidecarWorkspaceAccess`, `SidecarView`, and
  `resolve_mcp_env` are exported from the crate root.

### Changed

- **`LlmProvider::Mistralrs` is a braced variant**, `Mistralrs {}`, rather than a unit one.
  That is a source break with a one-token migration: a pattern becomes
  `LlmProvider::Mistralrs { .. }` and a construction becomes `LlmProvider::Mistralrs {}`. The
  variant is deliberately **not** `#[non_exhaustive]`, unlike its two siblings, so it stays
  constructible outside this crate and needs no constructor function of its own.

  It buys the one thing a unit variant could not have: `deny_unknown_fields` on the
  internally-tagged enum now has a field set -- an empty one -- to check a `[providers.<name>]`
  block against, so a key written on a `style = "mistralrs"` provider is refused instead of
  silently discarded. It is a pre-0.2.0 break on purpose; after the freeze the same change
  costs a major version, and the surface it repairs is one every other style already had.

- **Breaking: an advertised tool name carries a hash suffix whenever outrig had to change
  it**, not only when it was too long. `sanitize_tool_name` used to apply its blake3 suffix on
  the length path alone, so `("fs", "read/file")` and `("fs", "read file")` both became
  `fs__read_file` and the second one took down `ProxyServer::build` -- and with it the
  session's entire tool list. Both now get a suffix: `fs__read_file_5d2270` and
  `fs__read_file_4e31b7`.

  The rule is one rule: a composition is returned byte-identical when it satisfies
  `^[a-zA-Z0-9_-]{1,64}$` *and* splits back into its pair, meaning its first `__` is the
  separator. Everything else -- a replaced character, an over-long name, a server name that
  itself ends in `_` or contains `__` -- is truncated to fit and suffixed.

  The common case is untouched, so `fs__read_file` and `outrig__subagent` are byte-for-byte
  what they were. Three classes do move, and anything holding a cached tool list should
  refresh it: a tool whose upstream name was never in the character set; *every* tool on a
  server whose own name ends in `_` or contains `__`, which `^[a-zA-Z][a-zA-Z0-9_-]*$` allows
  and which now fails the separator test, so `fs___read_file` becomes `fs___read_file_76c554`
  with no character replaced; and every name that was already truncated and suffixed, because
  the new preimage re-keys it -- `("fs", "x" * 120)` moves from `..._2e60f8` to `..._780fcd`.

  The suffix's preimage is now the length-delimited *pair* rather than `<server>__<tool>`.
  That concatenation is not self-delimiting when either side may contain `_`, so `("a", "_b")`
  and `("a_", "b")` shared a preimage and the suffix could not tell them apart.

  What this can promise is collision *resistance*, not collision freedom: an unbounded pair of
  Unicode strings does not inject into 64 characters. Two unsuffixed names never collide -- that
  form is injective -- but two suffixed ones can, and a suffixed name can land on an unsuffixed
  one with no collision involved at all, when a tool's own name already ends the way a suffix
  does. `ProxyServer::build` no longer fails on either. It re-derives one side's name at a wider
  suffix until it is free and logs both tools' identities, so a clash costs a longer name rather
  than every tool in the session.

  Which side moves is chosen from the two `(server, tool)` identities, not from the order
  `tools/list` returned them in. `tools/list` promises no order, so awarding the contested name
  by arrival would let a restarted backing server rebind it to the other tool -- and a client
  replaying a cached name would then reach a different backend and get a plausible answer
  instead of an error. Listing order is unchanged and still the caller's.

- **Breaking: every config path that carries provenance is now private, behind an accessor
  pair.** `MountConfig::host_path` becomes `host_path()` / `set_host_path`, and
  `ImageConfig::dockerfile` and `context` become `dockerfile()` / `context()` and a single
  `set_build_paths(dockerfile, context)`. `MountConfig::container_path` and `access` move to
  `container_path()` / `set_container_path` and `access()` / `set_access` along with them, so
  the struct reads one way rather than two. `MountConfig::new`, `ImageConfig::from_dockerfile`
  and `ImageConfig::from_image_name` are unchanged.

  These paths are each paired with a `ConfigSource` recorded at load -- the directory a
  relative value resolves against. A public field let a caller replace the value and leave the
  pairing behind, after which the new value resolved against the directory of a file that never
  contained it: a bind mount of the wrong host tree, read-write if the mount says so. The
  setters clear the source, because a hand-set value belongs to no config file and resolves
  against the `repo_root` argument like any other. `Workspace::set_host_path` takes the same
  treatment in the entry below; this is the rest of the rule.

  `set_build_paths` replaces the pair in one call rather than offering a setter per path,
  because one source backs both: clearing it for `dockerfile` alone would rebase `context` from
  the declaring file's directory to the repo root, which is the same bug one field over.
  `ImageConfig::source` already requires the two to be set together.

  The TOML and JSON Schema keys are unchanged -- `host-path`, `container-path`, `access`,
  `dockerfile`, and `context` all still parse, serialize, and appear in the schema published
  through `get_config_schema`. Privatization is a source break for Rust callers only.

- **`NetworkInterceptor::shutdown` returns `Result<()>`.** It previously returned `()` and
  reached `tracing::warn!` with everything that went wrong, so a session could report a clean
  shutdown having failed to remove a container's redirect rules. `detach` kept its signature
  and gained the same honesty: it used to return `Ok(())` unconditionally. The CLI and
  `Outrig::shutdown` log the failure and carry on stopping containers, which is what they
  already did for a sidecar that would not stop.

- **A dropped future no longer leaves its subprocess running.** Every process outrig spawns
  is now owned: dropping the future that holds it -- which is what `tokio::time::timeout`
  and any cancelled task do -- delivers `SIGKILL` **synchronously**, before the drop
  returns, and the reap happens as soon as the runtime is next driven, with no further
  caller involvement. That is the bound; it is measured in single-digit milliseconds in the
  suite, and it is deliberately not an *instant* reap, because `Drop` cannot await and so
  nothing can promise one. A caller that drops a future and then blocks its runtime thread
  will see the process dead but not yet reaped.

  Previously nothing was killed at all: tokio does not kill on drop by default, so a
  cancelled `Container::start`, `exec_capture`, or image build orphaned its podman or
  buildah client. `Container::start` was the worst of them -- no `Container` value exists
  until the run returns, so `Drop for Container` could not compensate.

  Engine-side resources are covered too, which killing a client does not do on its own: a
  cancelled create removes the container it made, a cancelled build removes its temporary
  tag, and a cancelled label-stamping pass removes its buildah working container. All three
  are owned by a scope guard armed *before* the command that creates them, so no instant
  exists at which the resource can be in the engine with nothing responsible for it.

  The container case removes by a **per-attempt label**, not by name: each attempt stamps a
  fresh `org.outrig.attempt` value on the container it asks podman to create, and the guard
  removes by that label. A name is a request, not a claim -- `--name N` fails when N is
  already in use, and that is an ordinary outcome -- so a name-based cleanup on that path
  would destroy a container the call never created. A create that collided made nothing
  carrying the label, so the distinction falls out of the mechanism, and a cleanup still in
  flight cannot reach a same-name container the caller has since started. Labels are applied
  at creation, so there is no interval in which the container exists unidentified.

  A caller cannot set `org.outrig.attempt` itself: it is refused before anything is spawned,
  since podman takes the last `--label` for a key and a duplicate would quietly disable the
  cleanup. outrig also emits its own after the caller's, so neither half has to hold alone.

  Removing by label needs `podman rm --filter`, which arrived in **podman 4.3** -- now the
  documented floor in the quickstart's prerequisites.

- **`Container::exec_stdio`'s child is kill-on-drop.** The signature is unchanged; the
  behavior is not. Dropping the returned `tokio::process::Child` now SIGKILLs the `podman
  exec` client instead of orphaning it. **The reap is the holder's** -- outrig does not
  supervise a child it has handed away -- and, as before, killing the client does not stop
  the process running *inside* the container, which conmon supervises in its own
  namespaces. This is the one deliberate exception to the ownership guarantee above, and it
  is now written down in the rustdoc rather than left implicit.

- **`Container::stop` returns with its `podman rm -f` client confirmed gone.** The removal
  gets `max(grace, 30 seconds)` -- the floor keeps a zero `grace`, which legitimately means
  "do not wait for the container's processes", from reducing the removal to no attempt at
  all, and is set far enough out to separate a client that will never return from one that is
  merely slow on a loaded engine. The bound is applied cooperatively, so the client is killed
  *and reaped* before `stop` returns rather than merely abandoned, and if the budget is spent
  the removal is handed to the supervisor rather than dropped. `stop` is the last thing to touch the
  container name, and a podman client still holding it is how the next run under that name
  fails.

- **A `McpClient` that cannot start its transport reports `Spawn`, not `Io`.** Routing that
  spawn through the shared chokepoint gave it the same labelling as every other: the program
  name, the full argv, and -- for a missing binary -- the pointer at the prerequisites. It
  used to surface as a bare `io::Error`.

- **Detached cleanup commands no longer leave zombies.** `container::force_remove_detached`
  and the interceptor's `Drop`-path nft delete both spawn a command and cannot await it.
  They now hand the reap to a single supervisor thread, so a long-lived embedder accumulates
  one fewer defunct process per cleanup. That thread polls rather than waiting on one child
  at a time, and there is one of it per process rather than one per cleanup, so neither a
  burst of cancellations nor a wedged `podman rm` costs threads or delays anything else.
  Behavior is otherwise unchanged: both are still synchronous, still need no tokio runtime,
  and are still safe to call from a destructor or a panic hook.

- **Breaking: `NetworkConfig`'s four fields are accessors, not public fields.** All four
  are private `Option`s now. Read the
  effective mode -- what was declared, else `default` -- with `mode()`, ask what a config
  actually wrote with `declared_mode()`, and write it with `set_mode()`. The policy keys are
  reached as a unit: `policy()` for the effective `NetworkPolicy`, unchanged and already the
  type every consumer takes, and `set_policy()` to write all three. `impl Default` and the
  hand-written `PartialEq` are gone with the fields, both replaced by derives.

  The `Option` is what a per-key merge and a per-file trust rule both need: `NetworkMode`
  cannot tell an absent key from one written out to the value the default happens to have,
  `NetworkAction` cannot tell an absent `default` from an explicit `default = "deny"`, and
  `Vec` cannot tell an absent `allow` from an explicit `allow = []`. The **Fixed** entries
  below all turn on exactly that distinction. `None` now *is* "the config did not declare
  this", carried by the type through serde like every other key, rather than by a
  `#[serde(skip)]` bit only the file loader could set.

  Making a public field private is a break `#[non_exhaustive]` does not cover, so it is free
  before the 0.2.0 freeze and costs a major version after -- the same trade the `Workspace`
  accessors took, and for the same reason.

- **`merge` cannot apply a repo config's network policy, whatever built that config.** It
  reads the repo's declared mode and nothing else, so the operator-owned policy is safe by
  construction rather than by a check that has to run. The signature stays infallible.

- **Breaking: the MCP SDK's error types are off the public surface.** `OutrigError::McpService`
  and `OutrigError::McpToolsListFailed::source` carried `rmcp::service::ServiceError`, so an SDK
  major was a break on every fallible call in the crate -- `tools/list` and `tools/call` reach a
  caller through `error::Result` like everything else does. Both now carry
  `error::McpSessionError`: an `error::McpFailureKind` -- `Transport`, `Protocol`, `Timeout`,
  `Canceled`, `Other` -- beside the SDK's own rendering, kept verbatim as `message`.

  A caller that printed the error sees no change; the wording and the prefixes are what they
  were. A caller that matched the SDK's enum branches on `kind` instead and gets a
  classification that survives an SDK upgrade. The mapping needs a wildcard, because the SDK's
  enum is `#[non_exhaustive]`, so a variant a future SDK adds reads as `Other` until the mapping
  is revisited -- an obligation that now rides along with the one
  `mcp_proxy::SUPPORTED_PROTOCOL_VERSIONS` already carries on every SDK bump.

  This finishes the boundary the tool-result entry above states. The SDK remains on the surface
  in exactly eleven places, every one of them under `mcp_proxy`: `ProxyServer`'s `ServerHandler`
  impl, the two `RequestContext`-free halves of it, and `SUPPORTED_PROTOCOL_VERSIONS`. Each
  exists to participate in the SDK's own machinery, and **an SDK major is an outrig major for
  those -- and, now, for nothing else that this crate's signatures name.**

  One opt-in coupling survives and is worth knowing about rather than discovering:
  `McpStartupFailure::source` is a `Box<dyn Error + Send + Sync>` that in practice holds the
  SDK's client-handshake error. Nothing in a signature says so, so an SDK major does not break a
  build -- but a consumer who downcasts it is depending on the SDK's major, and gets a silent
  `None` rather than an error when that moves. Reading it, or its rendering, costs nothing.

- **Breaking: `error::IoPathExt` is sealed.** It is the internal helper that turns a
  context-free `io::Error` into `OutrigError::Path`, and it has exactly one receiver,
  `Result<T, io::Error>`. Nothing outside this crate plausibly implemented an IO-error context
  helper, and sealing it means a second required method is an addition rather than a break.
  Calling `path_ctx` is unaffected.

- **Breaking: `LlmProvider::openai` and `LlmProvider::anthropic` now take an options
  struct**, `OpenAiOptions` and `AnthropicOptions` respectively, instead of a positional
  `request_timeout_secs`. Both structs also carry `retry_budget_secs`, so
  `LlmProvider::with_retry_budget_secs` is removed -- a retry budget can no longer be handed to
  the in-process `Mistralrs` variant, which had nowhere to record it and discarded it in
  silence. Migrate a constructor with no overrides by replacing its third argument with
  `OpenAiOptions::new()` or `AnthropicOptions::new()`, and one that set a timeout with
  `OpenAiOptions::new().with_request_timeout_secs(secs)`; `with_retry_budget_secs(secs)` on
  either options type replaces the removed `LlmProvider` method. The structs are
  `#[non_exhaustive]`, so later connection settings can be added without changing the
  constructor signatures again -- which also means the `with_*` setters, not the public fields,
  are how a downstream crate builds one.

- **Breaking: `Model::provider` is now `Option<String>`.** A model entry has two mutually
  exclusive shapes -- a provider that serves it, or an `alias` naming other models -- so the
  field that identifies the first cannot be required. This follows `ImageConfig` exactly,
  which has carried `image-name` XOR `dockerfile`+`context` in one table since 0.1: every
  field `Option`, exactly-one-shape enforced by validation, and a discriminated accessor
  (`ImageConfig::source`, now joined by `Model::source`) as the way readers ask which shape
  they got.

  `Model::new(provider)` is unchanged and still the way to build a provider-shape model, so
  the common construction path does not move. Readers of the field take a one-line migration:
  `model.provider` becomes `model.provider.as_deref()` compared against `Some("...")`, or a
  `match model.source()` where the shape matters.

  Taken now rather than deferred because it is a field *type* change, which the
  `#[non_exhaustive]` sweep does not make additive the way it does field and variant
  additions. It rides the breaking changes already in this section rather than forcing a new
  one; after 0.2.0 it would have had to wait for the next major.

  One consequence worth stating: `Model` carries `deny_unknown_fields`, so a config using
  `alias` is rejected outright by an older outrig rather than degrading. That is the correct
  behavior, and it makes a shared repo config with an alias in it a breaking change for
  collaborators who have not upgraded.

- **Breaking: an exec can name the directory it runs in, and the four exec methods now take an
  `ExecOptions` instead of a bare environment map.** `Outrig::exec_stdio`, `Outrig::exec_capture`,
  and the two `Container` methods behind them previously took `(&[String], &BTreeMap<String,
  String>)` and had no way to say where the command should run. They now take `(&[String],
  &ExecOptions)`, where `ExecOptions::with_workdir` becomes `--workdir <path>` on the
  `podman exec` and `ExecOptions::with_env` carries what the map used to. Omitting the directory
  emits no flag, so an exec that does not ask for one issues the `podman exec` it always has.

  Note what "no flag" actually means, because the docs got this wrong at first and it is
  load-bearing: the exec inherits the container's configured working directory, which is the
  image's `WORKDIR` only when nothing overrode it. A workspace-backed session sets `-w` to the
  workspace's container path on the run, so an unset exec runs *in the workspace*, on the
  mounted checkout. Set the directory explicitly if a relative or destructive command must not
  land there.

  Without this a caller wanting a build to run in the checkout had three bad options: wrap the
  command in `sh -c 'cd ... && ...'`, which defeats the argv form that exists so a shell-less
  image stays usable and pushes quoting onto the caller; set `PWD`, which changes the variable
  without moving the process, so `getcwd` never notices; or require every path to be absolute,
  which does not help a tool that resolves relative paths itself.

  The environment moved inside the struct rather than staying a third parameter.
  `ContainerCreateOptions` already holds its `env` that way, so keeping it out here would have
  meant env is in the bag on create and beside it on exec; a timeout and a tty flag are the
  foreseeable next knobs and would all land inside. Rust has no default arguments, so leaving
  `env` in place would have broken every call site anyway without buying source compatibility.
  `ExecOptions` is `#[non_exhaustive]`, so those later fields are additive. It lives in
  `outrig::container` next to `ContainerCreateOptions` and is re-exported at the crate root,
  since `Outrig`'s methods name it.

  A directory the container does not have stays podman's error to report. It surfaces the way
  any failing exec does -- a non-zero `Output::status` with podman's message, which names the
  path, on stderr -- not as an `Err`. Validating existence up front would cost an extra exec on
  every call to pre-empt a case podman already handles.

- **Breaking: `Workspace::host_path` and `Workspace::container_path` are accessors, not public
  fields.** Both are private `Option<PathBuf>` now. Read the effective value -- what was declared,
  else the built-in default -- with `host_path()` / `container_path()`, and ask what a config
  actually wrote with `declared_host_path()` / `declared_container_path()`; `set_host_path` and
  `set_container_path` write them. The *hand-written* `impl Default for Workspace` is gone with
  the fields; the trait is not. `Workspace` derives it, and the derived value means something the
  hand-written one did not: it declares neither path, where the old one declared `.` and
  `/workspace`. That distinction is load-bearing rather than cosmetic -- a `Workspace` declaring
  nothing inherits both fields on merge, which is what stops a repo file with no `[workspace]`
  table from shadowing a global one that had it. `Workspace::new(host, container)` is unchanged
  and remains the way to build one that declares both.

  The `Option` is what per-key merge needs: `PathBuf` cannot tell an absent key from one written
  out to the value the default happens to have, and the merge fix below turns on exactly that
  distinction. Leaving the fields public would then have let a caller replace a `host-path` while
  leaving behind the `ConfigSource` it is paired with, resolving the substitute against a
  directory it never came from -- and the primary mount is read-write. The setters clear that
  provenance; only a *declared* path carries any, since the built-in `.` belongs to no file.

  Making a public field private is a break `#[non_exhaustive]` does not cover, so it is free
  before the 0.2.0 freeze and costs a major version after -- the same trade the `Model::provider`
  entry above takes.

- **Breaking: `request-timeout-secs` is now range-checked**, closing an asymmetry with its
  sibling `retry-budget-secs`, which has validated against `RETRY_BUDGET_SECS_CEILING` since it
  landed. A remote provider's `request-timeout-secs` must be between `1` and the new
  `REQUEST_TIMEOUT_SECS_CEILING` (`3600`, the same hour as the budget's ceiling); both bounds
  are inclusive. Breaking because a config 0.1 accepted -- any `u64` at all -- can now be
  rejected at load; the two new error variants are themselves additive.

  `0` is rejected rather than treated as "no timeout". Checked against the pinned reqwest
  0.13.4, `Duration::ZERO` is an *immediate* timeout: the builder stores it, it becomes a
  `tokio::time::sleep` that is ready on first poll, and the request fails before it can be
  answered. So `request-timeout-secs = 0` was a config that parsed, validated, and then could
  not work. Note this differs from `retry-budget-secs = 0`, which means "do not retry" and
  remains legal -- one key counts attempts, the other bounds a single one.

  Two `ConfigValidationError` variants carry it: `RequestTimeoutSecsTooLarge { path, value,
  max }` and `RequestTimeoutSecsZero { path, max }`. The enum is `#[non_exhaustive]`, so both
  are additive.

  The bound applies per provider, which is the only place the key exists -- unlike
  `retry-budget-secs` there is no top-level default to check. Adding one is additive and is
  filed as follow-up work rather than folded in here. It is also checked only on the paths that
  can reach an HTTP client: `outrig build` skips the `[providers]` block wholesale, as it does
  for every LLM-side rule, so a build still succeeds against a config `outrig run` would reject.

- **Breaking: a mount validation error names the config file that declared the mount**, the way
  an image path error does. Global and repo `[[workspace.mounts]]` lists are
  *concatenated*, so a bare relative path in a diagnostic is ambiguous between two files:
  `workspace mount host-path "shared" does not exist` reads as a repo problem even when
  `shared` was only ever meant to be found beside `~/.outrig/config.toml`. The message now ends
  with `(declared in "/home/you/.outrig/config.toml")`, and an entry with no recorded source --
  every hand-built `MountConfig` -- renders no clause at all rather than an empty one.

  Every variant of `MountRuleViolation` changed shape to carry it. The five were tuple variants
  and are now struct variants: `HostMissing { path, declared_in }`,
  `HostNotDirectory { path, declared_in }`, `ContainerNotAbsolute { path, declared_in }`,
  `ContainerDuplicate { path, declared_in }`, and `ContainerRoot { declared_in }`, which was a
  unit variant. The five `ConfigValidationError::WorkspaceMount*` variants gained the same
  field, `WorkspaceMountContainerRoot` likewise ceasing to be a unit variant.
  `ConfigValidationError::SidecarMount` is unchanged and needed no change -- it wraps the
  violation whole, so the clause arrives through the violation's own rendering.

  The container-path rules carry it too, though they judge the value rather than look for a
  directory on disk: the clause answers which file to go edit, which is the same question for
  every rule, and `ContainerRoot`'s message carries no path at all, so the declaring file is
  the only handle it offers. On a duplicate, the named file is the one that declared the
  *rejected* entry -- the later of the two, and the one to edit -- rather than both sides of
  the collision.

  All ten reshaped variants are now `#[non_exhaustive]`, so the next field they take is
  additive. That makes the pattern in a `match` need a trailing `..`; these are return-only
  error variants, so sealing them removes no construction path.

- **Breaking:** the `rmcp` MCP SDK moved from 1.x to **3.1**, so consumers of this library
  link against rmcp 3.x. Two migrations are folded into this one step. rmcp 2.x replaced the
  `Annotated<RawContent>` content model with a flat `ContentBlock`, which the proxy and client
  now build on; rmcp 3.x then changed `ServerHandler::call_tool` to return `CallToolResponse`
  (the `Complete` / `InputRequired` / `Task` enum) rather than `CallToolResult`, and gave
  `ListToolsResult` three further fields that block struct-literal construction.

  `ProxyServer::dispatch_call` still hands back a `CallToolResult`, so a caller driving the
  dispatch path directly is unaffected by the second change. Peers negotiating a protocol
  version older than `2026-07-28` see the same bytes as before.
- **Breaking:** the minimum supported Rust version is **1.88**, up from 1.87, matching rmcp
  3.1.0's own declared MSRV.
- **Breaking:** the crate builds on Linux only, and a non-Linux target now fails with an
  explicit `compile_error!` naming the reason. `network`, `nsfork`, and
  `container::namespace` call `setns` and `CLONE_NEW*` with nothing between them and the
  crate root, so an Apple or Windows target never resolved; it previously surfaced as an
  avalanche of unresolved-import errors instead of one message. Supported architectures are
  x86-64 and AArch64.
- The network interceptor spans N containers rather than one: a single policy and audit log
  covers the primary and every sidecar, with traffic attributed to the container that produced
  it.
- The session watcher is a single `podman events` stream per session, replacing one
  `podman wait` child per container.
- Sidecar bring-up fans out -- distinct images are ensured and label-inspected concurrently and
  only once each, then containers start concurrently. Label-collision errors stay deterministic.
- **A `view = "primary"` sidecar's server runs as the session user**, not as the sidecar
  image's `USER`; see the placement's entry under **Added**. Servers that expect to write to
  root-owned paths in the primary -- or to the image's `HOME`, typically `/root` -- are
  refused.
- **Breaking:** the three provider-specific `ConfigValidationError` variants are now named
  for what they check rather than for one style, and the two remote ones carry the style
  they are reporting on: `OpenAiModelMissingIdentifier { model }` becomes
  `RemoteModelMissingIdentifier { model, style }`, `OpenAiModelHasMistralrsField` becomes
  `RemoteModelHasMistralrsField { model, style, field }`, and `MistralrsModelHasOpenAiField`
  becomes `MistralrsModelHasRemoteField`. Both remote variants are now `#[non_exhaustive]`,
  so a third remote style will not break them again.

  The rendered messages for `openai` models are unchanged; an `anthropic` model now reports
  `(provider style=anthropic)` instead of claiming to be an openai one.
- **Breaking:** every public struct and enum that stays public is now `#[non_exhaustive]`, so
  adding a field or a variant stops being a breaking change. Downstream crates can no longer
  build these types with a struct literal -- including with `..Default::default()`, which the
  attribute blocks along with every other struct expression -- and `match` on a public enum now
  needs a catch-all arm.

  Two construction paths replace the literal, and this release ships both. Types whose fields
  are all optional gained or kept `Default`, and their `pub` fields stay assignable:
  `let mut cfg = Config::default(); cfg.default_image = Some(name);`. Types with a required
  field gained a constructor naming exactly that field -- `ImageConfig::from_dockerfile` /
  `from_image_name`, `SidecarConfig::new`, `Model::new`, `Workspace::new`, `MountConfig::new`,
  `MountSpec::new`, `WorkspaceSpec::new`, `CapabilitySpec::new`,
  `ContainerWorkspace::new`, `ContainerMount::new`, `ContainerCapabilities::new`,
  `PrimaryView::new`, `McpTool::new`, and `McpToolResult::ok` / `error`. Types that only ever
  come back out of the library -- `ToolHandle`, `ContainerInspect`, `ImageBuildOutcome`,
  `McpStartupFailure`, the `sidecar` planning types, the `embedded` parse results, and every
  error enum -- get the attribute alone, since nothing outside builds them.

  Two enum variants are sealed the same way and so grew constructors of their own, since a
  sealed variant is otherwise unconstructible from outside: `McpServerSpec::Full` is now reached
  through `McpServerSpec::exec` / `entrypoint` plus `with_env` / `with_sidecar` / `with_args` /
  `with_view`, and `LlmProvider::OpenAi` through `LlmProvider::openai`. `McpServerSpec::Short`
  is unaffected. Variant-level sealing is otherwise limited to what is known to churn: every
  field-bearing `OutrigError` variant, `ImageSourceRef`'s two, and
  `ConfigValidationError::{DockerfileMissing, ContextMissing}`. Patterns that bind a sealed
  variant's fields need a trailing `..`.

  Nothing was removed and no signature changed; the surface diff is the attribute plus the new
  constructors. Three additions exist so a caller need not match a sealed enum at all:
  `McpServerSpec::command` / `env` borrow what only `normalize` used to clone,
  `Placement::sidecar_name` answers the one question callers asked `Placement` for, and
  `SidecarView::as_str` gives the wire name. `From<&ContainerSecurity> for ContainerCapabilities`
  is also new: that mapping now has to live here, because a future security knob can only be
  wired through inside this crate.
- **Breaking:** `mcp_proxy::BackingClient` is sealed and can no longer be implemented outside
  this crate. Nothing about *using* `ProxyServer` changes; only an external `impl BackingClient`
  is affected, and the only known one was this repo's own test fake, now a crate-internal
  module. Sealing is what lets the trait gain a method later without a break.
  `ProxyServer::list_tools_inner` and `dispatch_call` stay public: they are the
  `RequestContext`-free half of the dispatch path, useful to a caller driving the proxy without
  an rmcp server.
- **Breaking:** `ImageTag`'s tuple field is private. `ImageTag::new` (taking anything
  `Into<String>`) and `From<String>` construct one; `as_str` borrows the reference and
  `into_string` takes it by value, replacing `.0` reads and moves respectively. `Display` is
  unchanged and still covers the common read path. The field was the last thing freezing the
  tag's representation into the contract -- `ApiKeyRef` has always been opaque this way.
- `McpServerSpec::Full` gained `sidecar`, `image`, `args`, and `view` fields alongside its
  existing `command` and `env`, carrying the placement of a server that runs in a sidecar.
  The variant is sealed by the sweep above, so it is built through `McpServerSpec::exec` /
  `entrypoint` plus the `with_*` methods rather than as a literal.

### Deprecated

- **`style = "mistralrs"` and the config surface behind it**: `LlmProvider::Mistralrs`,
  `MistralrsDeviceSpec` and `MistralrsDeviceParseError`, the six `Model` weight fields
  (`model_id`, `model_path`, `model_file`, `revision`, `context_length`, `device`),
  `Config::model_cache_root`, and the nine `ConfigValidationError` variants that police them.
  They will be removed in a future release -- not this one.

  This is the library half of the deprecation `outrig-cli` announces for the config surface;
  every item above lives here, so both crates record it. Nothing is
  removed, no key changed spelling, and a config naming this style still parses and validates.
  Run local models under an OpenAI-compatible server and point a `style = "openai"` provider at
  its `localhost` `base-url`; the migration is in
  [Local models](../../doc/concepts/llm-providers.md#local-models).

### Removed

- **Breaking: `OutrigError::McpServerInitialize`, and the `From<ServerInitializeError>` that
  built it.** The library never produced either. An initialize failure happens while *serving*
  MCP, and the library does not serve: a consumer driving `mcp_proxy::ProxyServer` calls the
  SDK's `serve_server` itself and already holds the SDK's error. The variant existed so that
  `outrig-cli`'s `?` would compile, and it has moved there, onto a type that is not published
  surface. Nothing in this crate could return it, so no `match` on `OutrigError` loses an arm it
  could reach.

- **The `podman exec` user-bootstrap fallback, and the `OUTRIG_BOOTSTRAP` environment
  variable.** The runtime user is now written into the container from the host,
  through the container's own namespaces; the older `getent` / `groupadd` / `useradd`
  chain remained only for hosts that cannot enter those namespaces, which means a podman
  service on another machine. OutRig does not support that topology -- the built-in default
  image-config alone declares two `view = "primary"` sidecars, which cannot work against a
  remote engine -- so the fallback kept one subsystem limping where nothing else would run.

  **Breaking:** `container::direct_bootstrap_supported` was public and is gone. It answered
  "will this host need `useradd`/`groupadd` in the image", a question that no longer has a
  yes case. `Container::bootstrap_user` is unchanged, and its failures are unchanged in
  kind -- only in that a namespace-entry failure is now reported rather than absorbed.

- **Breaking:** the `McpToolResult::content_text` field, replaced by the
  `McpToolResult::render_text()` method. The rendering is byte-identical for a text-only
  result, so the migration is mechanical -- but it is deliberately a method under a different
  name rather than a renamed field, because a call site that kept compiling would have had its
  meaning move from "the result" to "one view of the result". The blocks it was rendered from
  are the result now; see the entry under **Added**.

- **Breaking:** three label-plumbing helpers left `container::embedded` --
  `mcp_config_to_labels`, `merged_mcp_config_to_labels`, and `merge_mcp`. They served the
  crate's own build and launch paths, never a caller: each takes the internal shape of a
  half-resolved MCP table, and none had a consumer outside this crate.
  `standalone_config_to_labels` and `parse_standalone_image_labels` remain for building and
  reading a standalone image's labels.
- **Breaking:** `LaunchSpec::from_image_config`, which copied an image config's `[mcp]` map
  verbatim and left placement-bearing entries to fail at launch. Use `LaunchSpec::from_config`,
  which performs the translation faithfully.

These are the only reachability `0.2.0` removes. The rest of the surface is now settled
deliberately: `config`, `container`, `error`, `image`, `mcp_proxy`, and `network` are all
supported API, so a caller can drive containers, images, and egress policy directly rather than
only through the `Outrig` facade.

### Fixed

- **The panic-hook sweep could remove a container outrig never created.** The last-resort
  cleanup layer tracked container *names* and swept them with `podman rm -f <name>`. A name
  is a request, not a claim: `podman run --name N` failing because N is already in use is an
  ordinary outcome, so a panic arriving between the name being reserved and the start guard
  dropping force-removed whatever held N -- another session, a stray, a container made by
  hand. Every other cleanup layer had already moved to the per-attempt `org.outrig.attempt`
  label; the sweep now replays that same removal and holds no name it could remove by.

  The registry it sweeps is also keyed by the attempt token rather than by the name. It was a
  set of names, so two starts asking for one name collapsed into one entry and whichever
  finished first discharged the other's obligation -- leaving a container outrig had made with
  no last-resort cleanup behind it. Two attempts are now two obligations.

  This is reachable without a name collision. `start` passes `--rm`, so after a stop whose
  removal timed out the container is likely gone and its name free, and a panic in that window
  swept whatever had since taken the name.

- **The network interceptor installed no rules at all on nft 1.0.9**, which is what Ubuntu
  24.04 ships. The redirect script was one `create table inet <t> { chain output { ... } }`;
  nft parses that, exits zero, creates the table, and silently drops the nested block. The
  result was a table with no chain in it, so nothing was redirected to the interceptor: in
  `audit` mode no connection was ever recorded, and in `filter` mode every connection was
  allowed, including the ones a `default = deny` policy exists to refuse. `attach` and
  `detach` both reported success throughout.

  The script is now a flat sequence -- `create table`, then `add chain`, then one `add rule`
  per rule -- which installs the same ruleset and keeps both properties `create` was chosen
  for: it still fails rather than merging if a table of that name already exists, and `nft -f`
  is a single transaction either way, so a failure leaves nothing behind.

  Nothing in the unit suite could see this. `nft_rules` was checked by asserting the generated
  text *contained* each rule, which both forms satisfy, and no test ran nft. It surfaced the
  first time the `e2e` suite was executed against a live engine rather than compiled: seven of
  the eight `network_interceptor` tests failed, every one of them waiting for an audit record
  that was never going to arrive. That suite now runs in CI on every pull request, on x86-64
  and AArch64.

- **A hostname rule grants only against a bound destination.** `CompiledNetworkEntry::matches`
  accepted a hostname pattern when *either* the destination address matched or the name the
  client announced in `Host:` or SNI did. The second disjunct is supplied by the party being
  filtered, so under `mode = "filter"` with `default = "deny"` and
  `allow = ["allowed.example:443"]`, a container could open a connection to an unrelated
  address, announce `allowed.example`, and be bridged to it. `SECURITY.md` names failure to
  enforce a host:port policy as in scope, so the enforcement half of the interceptor did not
  hold the property it claimed. The `ip` and `cidr` allow forms carried the same disjunct and
  lost it too.

  What a client claims and what was resolved for it are now separate values that cannot be
  recombined by accident: the deny list is walked with the client's assertion and the allow
  list without it, so the rule -- a claim may cost a client its own connection and may never
  buy it one -- is one line of code rather than a convention to be remembered.

  Name-to-address bindings replaced the session-global cache behind this. They are created per
  attachment, so one container's lookup no longer grants another authority over an address;
  they are keyed address to name to expiry, so shared hosting keeps every name rather than the
  latest lookup erasing the rest; their TTLs come from the answering record, clamped to between
  30 seconds and an hour; and the table is capped. A DNS answer is validated before it binds
  anything -- it has to arrive from the resolver the query went to and echo the transaction id,
  question, and QR bit, and the receive loop waits out its whole timeout rather than taking the
  first packet to land on the ephemeral port. Truncated and error responses are still forwarded
  for the container's stub resolver to retry, but authorize nothing. Addresses are attributed
  by record owner through the CNAME chain and always bind under the queried name, so an
  authority for one name cannot mint a binding for another by aliasing to it. Decoded names are
  validated, which the allow-side property depends on: a wire label is a counted byte string
  and may legally contain a `.`, so an unchecked one could otherwise forge a parent domain.

- **`LaunchSpec::from_config` applies the `[network]` block it is handed.** Neither 0.1's
  `from_image_config` nor `from_config` as it stood during the 0.2 candidates read
  `config.network`: both lowered `[workspace]`, `[security]`, the image source, MCP placement,
  and sidecars, and then wrote `NetworkSpec::default()`. A library caller whose config
  declared `mode = "audit"` or `mode = "filter"` with an allow list got a session with no
  interceptor attached, so the auditing or filtering they configured was not running and
  nothing reported that. Anyone embedding outrig through `from_config` should assume a previous
  build enforced nothing here, whatever their config said.

  The lowering is `impl From<&NetworkConfig> for NetworkSpec`, beside the existing
  `ContainerSecurity` conversions and for the same reason: both types are `#[non_exhaustive]`,
  so a caller's own copy of the mapping would keep compiling while dropping a key added later.
  It reads the effective mode, and carries the merged global policy only in `filter` mode --
  a spec holding rules in `default` or `audit` would arm itself the moment a caller assigned to
  the public `mode` field, and the interceptor supplies audit's own allow-everything policy
  anyway. There is still no equivalent of the CLI's `--network` override; the builders
  `with_network_mode` and `with_network_filter` remain the way to change the mode after
  lowering.

- **A failed or interrupted `NetworkInterceptor::attach` leaves the container as it found it.**
  `attach` rewrote the container's `/etc/resolv.conf` to point at its DNS listener and only
  then applied the nft redirect table, so a failure in between left a *running* container
  resolving to a loopback port with nothing behind it -- DNS dead, silently, and an error
  returned that said nothing about it. Cancellation was worse: dropping the future anywhere
  between the first rewrite and the `attachments` insert left both the resolver and the table
  owned by nothing at all, since nothing had yet recorded that either was owed.

  The resolver is read before it is written, and every change is armed for undo before it is
  made. The undo list is one value that *moves*: built on `attach`'s own stack, moved into the
  `Attachment` on success, moved on into teardown. There is no release step and so no window
  between "the change is made" and "something owns its inverse" -- a move cannot be interrupted
  by a cancellation, which is what makes the property structural rather than a rule about where
  an `.await` may go. On any awaited path the undos run awaited and their failures are
  reported; on any unawaited one, `Drop` hands each to `supervise::detach_cleanup`, which is
  synchronous and runtime-free and therefore still completes when the runtime the caller was
  running on is being torn down underneath it -- the case an embedder, which owns that runtime,
  is most likely to produce.

  `nft -f` commits a file as one kernel transaction, so the table a failed apply would have
  created never exists, and the undo for it is idempotent besides. A container that has already
  exited is asked about through `/proc/<pid>/ns/net`: it took its namespace, its table and its
  `/etc` with it, so nothing is owed and nothing is reported.

  What teardown removes is the table it created. The apply runs with `--echo --handle`, so the
  kernel reports the handle it assigned in the same transaction that created the table, and the
  undo is narrowed to `nft list table inet <name> ; delete table inet handle <n>` -- one
  invocation, so one transaction, and therefore a check rather than a race. A handle is never
  reissued, so a table deleted and recreated under outrig's name by anything else with
  `NET_ADMIN` in the namespace no longer answers to it. That is the only selector the removal
  carries: nftables numbers table handles per network namespace and never reissues one, so
  within a namespace a handle names the table that transaction created or it names nothing.
  Which namespace is a separate question, and one outrig now answers before issuing any undo --
  it records the namespace instance behind `/proc/<pid>/ns/net` before it arms anything, and a
  pid that has since been handed to another container reads the same as one whose process is
  gone. The removal carries that check into the namespace with it, asking `/proc/self/ns/net`
  once it is inside rather than trusting an answer from before `nsenter` resolved the pid.

  This requires nft 0.9.0 or later for `--echo`, which is no newer than the `create table`
  outrig already depends on. Ownership comes from that transaction and from nowhere else: an
  apply whose echo cannot be read -- no echo, output that is not UTF-8, a format that moved --
  fails the attach and removes nothing: a name stops being this attach's the moment the
  transaction that created it commits and makes it visible, so a removal that can only name its
  target is not one to issue, then or later. The table is reported to the caller as left in
  place, which is what makes it recoverable by hand.

- **`detach` ends every connection it started, and says so.** The accept loop spawned each
  bridged connection and dropped the handle, and no cancellation token reached it, so `detach`
  cancelled two loops, deleted the nft table and returned while connections went on moving
  bytes and appending audit records for a container the interceptor had declared detached.
  Connections are now held in a `JoinSet` the accept loop owns and does not return without
  draining, and the whole of each one runs under its attachment's token -- so the sniff read, a
  stalled upstream connect, the replayed opening bytes and a mid-stream copy are all covered by
  the same cancellation. A connection that is cut is still recorded, before `detach` returns
  rather than after. The DNS loop's forwarding await is cancellable for the same reason; it
  could previously hold that loop for `DNS_TIMEOUT` per resolver, well past the grace teardown
  allows, so a detach racing an in-flight lookup reported a failure that had not happened.

  Termination is cancel, a grace, abort, then an unconditional join. It previously wrapped each
  `JoinHandle` in a `tokio::time::timeout` and dropped the expired result, which *detaches* a
  task rather than ending it -- so a wedged loop was reported as joined -- and spent the whole
  grace per task rather than across them. Finished connections are taken back out of the
  carrier as they complete, so an attachment that serves a long session does not accumulate one
  handle per connection it has ever served.

- **`detach` restores the resolver it replaced**, so attach and detach are a genuine inverse
  pair rather than a one-way door. The bytes ride back as the restoring command's own argument
  rather than quoted into a shell script, so a resolver containing anything at all comes back
  exactly. A container with no resolver file gets none back, which is a state to restore and
  not an error, and one whose resolver was baked in at `podman create --dns` is the deliberate
  exception: nothing was rewritten, so nothing is restored.

- **A non-zero `nft delete` is no longer read as success.** The teardown path used
  `try_capture_logged`, which does not check exit status.

- **The resolver is mutated by a process outrig owns, not by `podman exec`.** `podman exec`
  starts the writer under conmon, so killing the client -- which is all a dropped future can do
  -- leaves it running. Measured against podman 4.9.3: a `podman exec` whose client was killed
  went on to complete its write two seconds later, which a rollback racing it loses, leaving the
  container pointing at a listener that was never installed. The read, the install and the
  restore now run through `nsenter -t <pid> -U -m`, which execs the shell directly, so killing
  it kills the writer. The same check under `nsenter` left the write undone.

- **An attach will not adopt an nft table it did not create.** A plain `table` block merges
  into an existing table rather than failing -- measured, a second apply took the chain count
  from one to two and exited zero -- so a stale table from a crashed run of the same session,
  or an operator's own, used to be merged into on the way in and deleted whole on the way out.
  The table name now carries a per-attach random tail, so a table by that name is one this
  attach created; `create table`, which fails rather than merging, backs it up. A preflight
  check was not enough on its own, because another actor in the same namespace can create the
  name between the check and the apply.

- **An undo will not act on a namespace it was not aimed at.** These commands name a namespace
  by pid and the kernel hands pids out again, so an undo delayed past its container's exit --
  by a slow command ahead of it in the chain, or a destructor firing late -- could write one
  container's resolver into whatever holds that pid now. The resolver undos fire only if the
  file still holds what this attach installed, which also means they will not clobber a
  resolver something else legitimately changed. What it looks for is a marker carrying the
  attach's own table name, written into the installed resolver as a comment, so a pid reused by
  *another* outrig container does not satisfy it. The check is plain shell: the obvious
  spelling used `cmp`, which a minimal image need not ship, and a missing one exits 127 --
  which `|| exit 0` reads as "not ours", skipping the undo while `detach` reports success. The
  nft delete needs no such guard: its table name is unique to the attach, so there is nothing
  to find in a stranger's namespace. What the undo compares is the whole installed text, not
  just the marker in it, so a resolver something has legitimately changed since is left
  alone rather than reverted -- including one that differs only in a terminal newline, which
  needs a sentinel inside the comparison because command substitution strips them, and the
  file's own byte count is checked alongside its text, since shells differ on what they do
  with an embedded NUL. A resolver
  that cannot be *read* fails the undo rather than retiring it, since an unreadable file and
  one belonging to someone else are not the same
  thing; an absent one is checked separately, because that is the case that genuinely owes
  nothing.

- **The commands a destructor hands over run in order.** `supervise::detach_cleanup_chain`
  takes an ordered list and starts each command only once the one before it has ended, where
  submitting them one at a time spawned independent children that raced. The redirect has to
  go before the resolver that was pointed at it, or the container is left resolving through a
  rule aimed at a listener that is gone. They are sequenced, not conditional: a command that
  fails does not cancel the rest of its chain.

- **Resolver states that could not be put back are refused before anything is changed.** A
  resolver that is a symbolic link to a file that does not exist reads as absent, so installing
  would follow the link and create its target while the undo would remove the link. A resolver
  containing a NUL byte, or larger than 64 KiB, cannot be carried in the argument the restore
  puts it back with -- `execve` refuses the first outright and caps the second. Each is now an
  error from `attach` before the resolver is touched, rather than an undo discovered to be
  unrunnable after it.

- **An audit record is written whole or not at all.** The log has one writer, a task that owns
  the file; producers queue a record over a bounded channel and wait for it to be written, so
  no caller's cancellation reaches the bytes and a stalled log applies backpressure rather than
  growing. Teardown drains the writer rather than treating a joined connection as proof its
  record landed. A write that fails partway is rolled back to where the file ended before it,
  because `write_all` is a retry loop and not an atomic commit -- a leftover prefix would make
  every record appended after it unparseable, costing the file rather than the record. That
  rollback truncates, so the writer claims the file with an exclusive `flock` for its lifetime
  and a second interceptor pointed at the same log is refused rather than allowed to have its
  records destroyed by the first.

  "Written" means in the file and readable, not synced: the acknowledgement a producer waits
  for does not survive the host losing power, and nothing here promises that it would.

- **An audit record that could not be written is reported.** `detach` treats a connection's
  task returning as proof its record landed, which was only true if a failed write was kept
  rather than logged and dropped. The sink retains them, stamped with their container, and
  teardown collects them once the tasks are joined.

- **A repo `[network].mode` set programmatically or by direct serde is now honored.** Only
  `Config::load_from_str` could mark a `[network]` block as declared -- it re-parsed the
  file's raw text to do it -- so an embedder who built a repo `Config` in memory with
  `mode = "audit"`, or deserialized one with `toml::from_str`, merged to `default`: no
  interception at all, and nothing to indicate the setting had been dropped. The
  declaration-blind `PartialEq` meant the two configs compared equal, so a test could not
  have caught it by comparison either.

- **A bare `[network]` table no longer disables a global filter.** The declaration test was
  "does the file contain a `[network]` table", so a repo config consisting of nothing but the
  table header counted as declaring a mode and overwrote the global one with
  `NetworkMode::Default`, the least restrictive mode. A table that declares no `mode` now
  declares nothing and inherits. A repo that means to opt out still writes `mode = "default"`
  explicitly, which is honored as before.

- **`[network].mode` survives a serialize/reparse round trip.** `NetworkConfig::is_default`
  compared through the declaration-blind `PartialEq`, so a config that wrote `mode = "default"`
  was byte-identical to one that wrote no `[network]` block and got dropped by
  `skip_serializing_if` -- losing an explicit opt-out on the way back out.

- **`tools/list` carries the cache metadata protocol revision `2026-07-28` requires.** That
  revision adopted SEP-2549, which makes `ttlMs` and `cacheScope` mandatory on list results.
  `ListToolsResult::with_all_items` leaves both `None`, and both are
  `skip_serializing_if = "Option::is_none"`, so neither ever reached the wire and a conforming
  client rejected the response outright -- not a short tool list but no tools at all, every
  backing server unreachable through a proxy that had started perfectly. The proxy now answers
  `ttlMs = 300000` and `cacheScope = private`: private because the union is specific to one
  session's config, image-config, and `--env` overrides, and five minutes because although the
  table is frozen at `ProxyServer::build` time and no `listChanged` capability is advertised --
  so a far longer window would still be truthful -- a config edit or a rebuilt image ought to
  be picked up by the next session.

  No outrig source had to change for this to start happening. `supported_protocol_versions`
  defaults to every revision the SDK can name, so upgrading rmcp to 3.1 moved the ceiling
  onto `2026-07-28` underneath a server that did not satisfy it. `ProxyServer` now overrides
  the method with `SUPPORTED_PROTOCOL_VERSIONS`, and a client asking for a revision outside
  that list is answered with the server's own default -- `2025-11-25` today -- rather than in
  one outrig has never served. That is a fallback, not a step down: a request older than
  anything listed is answered in a newer revision, not an older one. Adding an
  entry there is an assertion that the servers meet that revision's requirements, which makes
  it a deliberate step on an rmcp upgrade instead of a silent one.

- **`resources/list`, `prompts/list`, and `resources/templates/list` say method-not-found**
  instead of answering. `ProxyServer` advertises `tools` only, but advertised capabilities do
  not gate dispatch: rmcp answered all three from default handler bodies with an empty,
  successful result. That claimed a surface the proxy does not have, and from `2026-07-28` the
  default result was malformed in exactly the way `tools/list` was -- `resultType` present,
  `ttlMs` and `cacheScope` absent. A capability-respecting client never asked, which is why this
  went unnoticed; the three methods now return `-32601`, matching the capability set.

- **A global `[workspace]` block is no longer thrown away.** `host-path` and `container-path` in
  `~/.outrig/config.toml` were parsed, validated, merged, and then discarded in silence: merge
  took the repo's `Workspace` whole and combined only `mounts`, and `Workspace` is
  `#[serde(default)]`, so a repo config with no `[workspace]` table at all still contributed a
  default that beat the global every time. A machine-wide `container-path = "/src"` reached
  nothing. The reference called this "repo-owned as a block", which reads as *repo overrides
  global when both are set* rather than *global is unreachable*, and the two descriptions diverge
  in precisely the case someone writing that stanza expects to work.

  The two primary fields now merge per key -- a repo declaration wins, then a global one, then
  the built-in default -- which is what every other top-level scalar already does, and it lets a
  repo override one field without forfeiting the other. Extra `workspace.mounts` keep their
  existing asymmetric merge, global entries first and then repo, which was already deliberate.
  `Config::load` resolves the global config path to an absolute one before reading it, so a
  `host-path` a global config declared relatively resolves against the directory that file
  actually lives in. `[workspace]` is now the one block that merges per key rather than by name.

- **A `view = "primary"` sidecar on a Debian/glibc base no longer dies on SIGSEGV with an
  empty stderr.** The visible failure was `mcp server "..." failed to start: connection
  closed: initialize response` with `exit: code 139` and nothing to read, which is as close to
  no diagnosis as a failure gets.

  `setns(CLONE_NEWNS)` moves the launcher's *root directory*, not only its mounts, so an
  absolute symlink met under the graft afterwards resolves in the primary's rootfs rather than
  the sidecar's. Debian's `/lib64/ld-linux-x86-64.so.2` is such a link where Ubuntu's is
  relative, so `outrig-enter` exec'd the *primary's* dynamic loader and handed it the
  *sidecar's* `libc.so.6` off `--library-path`. ld.so and libc.so.6 are one version-locked
  unit; the mismatched pair corrupts itself during early startup, before either can write to
  fd 2. Against a musl primary the same escape merely `ENOENT`s -- the identical defect, with
  a legible message.

  `outrig-enter` now resolves every path the exec will later open *by name* -- the program,
  its `PT_INTERP` interpreter, and each `--library-path` entry -- while the sidecar's own
  rootfs is still `/`, so a path that survives to the exec means the same thing on both sides
  of the namespace join. The interpreter is also confirmed present at that point, since a
  missing one is legible before the setns and a segfault after it. Two smaller consequences:
  loader search directories the image does not have are dropped rather than passed dead, and a
  dynamically linked `PROGRAM` named by a relative path is refused rather than exec'd as the
  nonsense `/mnt./server`. Statically linked payloads are untouched -- they exec from a
  descriptor and resolve nothing after the setns, which is why they were never affected.

- A `view = "primary"` sidecar whose image declares an `ENTRYPOINT` no longer fails to start,
  in either of the two ways it used to. An **absolute** program was looked for under the graft
  twice: `build_primary_view_argv` prefixed it, and `outrig-enter` applies the graft itself when
  handing the path to the loader, having opened the program before joining the primary's
  namespace while the sidecar's own rootfs is still at `/`. The program is now passed bare and
  every other image-declared element keeps its prefix. A **relative** program
  (`["node", "/app/dist/index.js"]`, which is `docker.io/mcp/filesystem:latest`) was never
  resolved at all, because the launcher did a literal `open` rather than an `execvp`-style
  search; it is now searched along the launcher's own `PATH`, and a failed search reports where
  it looked.
- A `view = "primary"` payload gets a `HOME` it can write (`/home/<name>`, the same path every
  exec-stdio server gets) rather than inheriting the image's, typically a root-owned `/root`.
  The visible symptom was tooling that reads per-user config through `HOME` failing oddly --
  libgit2 treats an unstattable `core.excludesFile` as a hard error, so `cargo` subcommands
  failed while others succeeded.
- A `view = "primary"` payload sees its own `/proc`. `outrig-enter` joins the primary's mount
  namespace only, so the inherited procfs was an instance of the primary's PID namespace with
  no entry for the payload: `/proc/self` resolved to nothing and every rustup shim failed with
  "no /proc/self/exe available". The launcher now unshares its mount namespace unconditionally
  and mounts a fresh `proc` over the inherited one, which also stops the payload from seeing
  the primary's process list.
- The library builds for `*-unknown-linux-musl`. `nsfork` assigned `usize` into
  `msghdr.msg_controllen` and `cmsghdr.cmsg_len`, which musl types as `socklen_t` and glibc as
  `size_t`; the fields are now written and read through inference so both libcs work.
- `Container::stop` passes `--ignore`, so an entrypoint sidecar that has already self-reaped no
  longer fails session teardown.
- A malformed `org.outrig.mcp` label on a repo-built image fails during the build rather than at
  session start.

## [0.1.0](https://github.com/tgockel/outrig/releases/tag/outrig-v0.1.0) - 2026-06-26

### Added

- **Standalone toolset images** -- build a reusable OutRig image from a project's
  `image.toml`: `outrig image build` builds the declared Dockerfile and verifies the
  result, embedded `image.toml` is validated, and the MCP config is stamped into OCI
  labels (replacing the baked `/etc/outrig/image.toml` file). Built images are tagged
  after their `[images.<name>]` config, and repo-local build images carry the same
  `org.outrig.mcp` declaration that startup reads.
- **Image introspection** -- `outrig image inspect <ref>` reads OCI labels from the local
  store, and `outrig image inspect --remote <ref>` reads them from a registry via
  `skopeo` -- both without pulling layers or starting a container.
- **Embedded-MCP policy** -- `LaunchSpec` carries an `EmbeddedMcpPolicy`: `Merge` (the
  backward-compatible default) overlays the launch spec onto the image's embedded MCP
  map, while `Ignore` treats the provided map as authoritative and skips
  `org.outrig.mcp`.
- **Flexible launch inputs** -- `run`/`mcp` work without a repository config (falling back
  to the global config plus an explicit `--image`), an `--image` that matches no config
  block is used as a raw local Podman ref, and `outrig run` accepts a `--model` override.

### Fixed

- Skip agent/model/provider validation during image builds -- building an image never
  instantiates a model, so a dangling `default-model` no longer blocks it.
- Repair e2e suite rot.

### Changed

- Split the workspace into the `outrig` library and the `outrig-cli` binary, narrowed the
  runtime crate surface, and hid internal runtime modules.
- Centralized dependency versions in the workspace and declared features per crate; each
  crate now ships its own crates.io README.
- Renamed the `[container]` config table to `[image]` and the tool-call/result `cap`
  limits to `max`.
