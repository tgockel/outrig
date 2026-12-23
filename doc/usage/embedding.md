# Embedding OutRig

The Rust `outrig::harness` API owns a session: its container, interpreter, agents, facilities,
channels, event stream and shutdown. This is the same engine as `outrig run-new`. The lower-level
`Outrig::launch` container facade remains available independently; it is not a session's agent
loop. A Python program on the host uses a different owner surface, described in
[Host programs](host-programs.md).

## Choose who drives the agent

- **Built-in primary:** `SessionBuilder::new(config, agent, model)` starts the configured
  primary. Send text through `session.user_channel()` and call `session.round().await` on queued
  messages. Its rounds are driven by the owner, not by a background root runner.
- **Application root:** add `no_primary()`, provision application code, and construct a class
  from it. `SessionBuilder::construct` constructs during startup; `Session::construct` does so
  later. Each returns access to a `RootHandle`; its runner opens its own orienting and request
  rounds. Do not call `Session::round` to drive it: a no-primary session has neither that loop nor
  a built-in user channel. More than one owner-constructed root may live in a session. Resume
  uses the checkpoint's selected `root_id`; histories retained for released roots remain records.
  Without a selected id, multiple eligible owner roots are ambiguous and refused. Resume never
  reconstructs the whole live tree.

An application root may be the main agent of your program without being the built-in primary.
Agent profiles and their preambles do not select that root's class, instructions or model.
A profile explicitly named on the builder still supplies session limits, including the shared
token budget and the root's default model-request allowance, even under `no_primary()`.
An owner-constructed class can also declare no request method: its contributed instructions can
start work in its orienting round, and external channels can bring later work. `request()` only
addresses declared request methods; ordinary Python helpers are not remote owner calls.

## Construct, request, stop

Suppose the application's `review.agents:Reviewer` accepts a `task` service and declares an
`@outrig.agent` method `review(path: str)`. The service is the owner's `Arc<dyn Service>`; the
application is an `ApplicationSpec`, for example
`ApplicationSpec::directory("python/src").imports(["review.agents"])`. The module imports before
construction. The root sees its instance as `self`; the explicit alias below also makes its
`task` constructor argument available as a global.

The following body is shared with the library README's compiled doctest. It assumes `config`,
`application` and `task` are supplied by the owner and runs inside an async function returning
`Result<(), Box<dyn std::error::Error + Send + Sync>>`.

```rust,no_run
use outrig::harness::{
    Argument, ConstructSpec, DEFAULT_DRAIN, Facility, SessionBuilder,
};
use serde_json::json;

let mut builder = SessionBuilder::new(config, None, None)
    .no_primary()
    .application(application)
    .serve("task", task)
    .construct(
        ConstructSpec::new("review.agents:Reviewer", "fast")
            .arg("task", Argument::Facility(Facility::service("task")))
            .alias("task"),
    );
builder.check()?;
let mut events = builder.subscribe();
let session = builder.start().await?;
let root = session.constructed().expect("builder constructed the root");
root.ready().await?;
let reply = root.request("review", json!("src/main.py"))?.outcome().await?;
println!("{reply}"); // Checked against the Python method's return type, encoded as JSON.

root.release().await;
session.close_admission();
let report = session.shutdown(DEFAULT_DRAIN).await;
println!("{:?}", report.verdict()); // Cleanup proof is separate from the request's result.
let _ = events.try_recv(); // In a UI, drain this independently; do not drive state from it.
```

`check()` resolves the configured model and keys without starting a container. Startup then
provisions application code and facilities and constructs the root in its kernel; constructor
failures report their traceback. `ready()` waits for the orienting round, not for arbitrary
background work or the application's task to finish. A request's `outcome()` is its checked reply
as JSON text or a typed `RootError`, not the root's closing commentary.

Application code is a read-only snapshot of a directory, archive or pure-Python wheel, imported
before kernels open. Its identity is available from `session.application()`. It runs inside the
container, holds no host credential and grants no isolation from other Python in that interpreter.
See [Application code](../concepts/python-runtime.md#application-code).

Always close admission and inspect `ShutdownReport`, including on application failure. A returned
request is not proof of cleanup; a clean shutdown is not proof the application's task succeeded.
The example shows the success path; a production owner should arrange cleanup on its error and
cancellation paths too, rather than relying on dropping the session as its shutdown report.

## Supply capabilities before startup

The builder declares the session's grant. A root's facilities mapping chooses what it is told
about, not what other agents are prevented from reaching.

- `bind(name, BindingSpec)` starts a hosted Python object; `bindings_env` supplies its host
  environment. Repository declarations still require operator approval. A binding can return
  live proxies, and its library's reachable operations are part of the grant.
- `serve(name, Arc<dyn Service>)` supplies Rust methods with JSON schemas. Calls cross by value;
  `service_policy` bounds deadlines and results. Long operations should return a ticket and
  deliver completion through a channel instead of holding the caller's thread.
- `channel(ChannelDefinition, Arc<dyn ChannelBackend>)` supplies a plain or directional request
  channel, with contracts, unread/outstanding bounds and a wake policy. Use
  `Session::channel(name)` for delivery and settlement. Backends must make consumed and settled
  notifications idempotent: those notices retry. Sends and withdrawals are not automatically
  repeated; uncertain outcomes require resolution by id.
- `mcp(name, McpServiceSpec)` supplies an MCP server beside configured declarations.
  `McpServiceSpec::command`, `sidecar`, `primary_view` and `url` select placement; `mcp_policy`
  bounds startup/reconnect and `mcp_identity` adds owner identity headers only to owner-declared
  URL services. A credentialed server is never command- or primary-view-placed. MCP reconnect
  repairs the connection for later calls, never replays the failed tool call.
- `skill_source` supplies explicit ordered skill sources. Library callers have no implicit
  repository or home-directory sources. `secrets` supplies the owner's resolver rather than
  relying on environment lookup.

For example, to give a root a specific view, add a channel before `start`:

```rust
builder = builder.channel(
    ChannelDefinition::new("updates").description("Progress and owner messages"),
    backend,
);
```

Then construct with `Argument::Facilities` under the `facilities` keyword:

```rust
ConstructSpec::new("review.agents:Reviewer", "fast")
    .arg("task", Argument::Facility(Facility::service("task")))
    .arg("facilities", Argument::Facilities(BTreeMap::from([
        ("task".into(), Facility::service("task")),
        ("updates".into(), Facility::channel("updates")),
    ])))
```

These fragments use `ChannelDefinition`, `Argument`, `ConstructSpec` and `Facility` from
`outrig::harness`, and `std::collections::BTreeMap`. The constructor must pass `facilities` to
`super().__init__`. The channel appears in `runtime.channels` and is also reachable through
`outrig.bindings["updates"]`, its mapping key; it is excluded from the descriptive
`runtime.facilities` view. It has one holder and, unlike a service reference, is not inherited by
children. A facility map does not make a per-agent sandbox. See
[Channels](../concepts/python-runtime.md#external-channels),
[Hosted Objects](../concepts/hosted-objects.md#services) and
[MCP services](../concepts/mcp-servers.md#in-a-session-mcp-services).

Application code, services, channels and storage are owner API values, not missing TOML tables.
The [configuration applicability reference](../reference/config.md#owner-constructed-roots)
separates their builder methods from actual config keys.

## Read stops, not commentary

`root.status()` is a current registry read with a monotonic `seq`. `changed(seq)` waits for a
newer state; `next_stop(seq)` waits for a newer state at rest, including unavailability and
failure, not just success. Capture the sequence before submitting work if that is the change you
want to observe. A snapshot can already be superseded when your code acts on it.

- `Idle` means the root holds no work requiring another round. It is the owner's idle signal,
  not a claim that every Python task or remote effect completed.
- `Unavailable` includes the provider failure and next retry time. A temporary outage is not a
  failed application request; the runner can retry later.
- `Refused` means the provider would not answer that round. Requests can remain open until work
  changes or the owner cancels them; it is not an empty successful response.
- `LimitReached`, `Failed`, `Released`, `Cancelled` and `Terminated` have distinct causes. Read
  the request handle for that request's result, independently of the agent's state.

`status().last` and `root.rounds()` retain closing text, the structured `RoundStop`, and per-round
facts such as external sends (the latest sixteen rounds). A send is not the round's reply and
acceptance is not proof of a user reading it. `session.roster()` reads every resident agent's id,
kind, parent, model, state, last stop and outstanding counts together. Releasing and wedged
children stay listed until their kernels are gone. The owner-driven primary has no runner state.
These reads work with no event subscriber and do not become stale because a subscriber lagged.

## Bound model requests

`model-request-limit` and `model-request-warnings` come from the builder's explicitly named agent
profile first, then the top level, then defaults. `no_primary()` does not discard that profile's
session limits or shared `token-budget`. With no builder agent, the top level supplies them. A root
can override its allowance and warnings with `ConstructSpec::model_request_limit` and
`model_request_warnings`; these take positive `NonZeroU32` values. Every provider-answered request
spends one, including retry/fallback answers and repair calls. The count lasts across rounds and
resumes; it is not `tool-call-max` or a token budget. At the limit the agent stops before another
request and outstanding work ends with a limit error. A warning is information, not permission to
exceed the limit.

Only the owner resets or raises it: `root.reset_model_requests(None)` resets the spent count
while keeping the limit; supplying a new limit also replaces it.
`root.raise_model_request_limit(limit)` changes the limit without forgiving spent requests.
The session has corresponding methods taking the agent id. Resuming execution does not revive
requests already ended by a limit; submit new work deliberately. Agent Python cannot reset its
own or a child's allowance. See [Limits](../concepts/python-runtime.md#limits).

## Save, sleep and resume

Supply `SessionBuilder::storage(Arc<dyn Storage>)` before startup. The adapter implements `stage`
and `read` for immutable packages, `publish` for durable acknowledgement, and `acknowledged` for
queries about an exact checkpoint. Staging alone is not success. Publication must be idempotent
and monotonic along a checkpoint lineage; the owner fences competing sibling sessions. Protect
these packages as sensitive data, including message bodies and designated file bytes.

1. Optionally call `session.assess(AssessOptions::default()).await` for bounded runtime facts.
   Hook or model consultation is advisory and opt-in, not permission to stop.
2. `session.save(SaveOptions::default()).await` prepares, cuts and stages, then releases the
   pause. Inspect `status`, `staged`, `blockers` and `checkpoint`; if `publication` exists, await
   its `outcome()` for `Committed`, `Failed` or `Uncertain`. Query uncertainty through storage,
   never infer acknowledgement from events. Explicit no-preparation saves use the standing
   designation; they do not scan for dirty files or refresh copied data.
3. `session.sleep(options).await` consumes the session. `SleepOutcome::Stopped` returns a
   checkpoint, publication outcome and independent shutdown report. `NotStaged` returns the
   open session and cut result; `Paused` returns a `PausedSession` if publication did not
   acknowledge. Its `continue_session()` releases the hold or `stop()` forces shutdown.
   Neither path rolls back preparation, suspension or child release.
4. Build a new session with `resume(source, reconciliation)`, the storage adapter and current
   application, facilities and mounts. A source is a package or checkpoint; OutRig verifies it
   before use. The owner supplies authoritative newer facts with their sources. The first round
   reads a reset notice, and `session.resumed()` exposes the outcome. Conflicting current files
   are kept by default; explicit `ResumeOptions::overwrite` permits replacement.

Only designated files and copied data are promised. Old variables, processes, live objects and
local child handles are not restored; outstanding external requests reconcile by durable id,
never by replay. Changed application code is reported, not silently treated as the old code.
See [Continuation](../concepts/continuation.md) for the cut's writers, open-work dispositions,
formats and the limits of recovery. The CLI uses the same mechanism with
`outrig run-new --resume <checkpoint-directory>`.

## What the event stream cannot establish

Subscribe before starting to observe startup. The first record is `session.producer`, with the
binary and payload-schema versions; `SessionBuilder::task` optionally gives it the owner's
opaque cross-session identity. Events have session-local ids, and subscriptions can lose old
records or filter kinds. `Received::Missed` reports loss, not application failure.

The default subscription is the embedder projection; operator fields are named in `redacted`.
Neither projection is promised secret-free. Join ids only within their documented scopes; an
interpreter-reported execution context is diagnostic, not host-attested causality. Never use a
missing event as proof nothing happened, a closing text as task completion, `service.call.ended`
as proof of remote rollback, or a staged/publication event as the storage adapter's durable
acknowledgement. Use request outcomes, stop/roster reads, backend records, storage answers and the
direct shutdown report for those decisions. See [Events](../reference/events.md).

## Per-sidecar network policy

The `Outrig::launch` facade takes the primary's network mode and policy from `LaunchSpec`.
A `SidecarSpec` with no network setting inherits those values, including when it is added later
through `Outrig::add_sidecar`. A library caller can replace them for just that sidecar:

```rust,no_run
use outrig::{NetworkPolicy, SidecarSpec};

let public_egress = NetworkPolicy::builder()
    .allow_host("*")
    .deny_host("10.0.0.0/8")
    .deny_host("172.16.0.0/12")
    .deny_host("192.168.0.0/16")
    .deny_host("169.254.0.0/16")
    .deny_host("100.64.0.0/10")
    .deny_host("fc00::/7")
    .deny_host("fe80::/10")
    .build()?;
let web = SidecarSpec::from_image("web", "my-web-server:latest")
    .with_network_filter(public_egress);
```

This example blocks private, link-local, and CGNAT destinations; it is not an exhaustive list of
special-use addresses. Loopback inside each container remains exempt from interception. The
builder's deny default still drops non-TCP traffic other than intercepted DNS in the kernel.

Use `with_network_mode(NetworkMode::Default)` to leave a sidecar unintercepted, or `Audit` to
allow and record its traffic without applying saved filter rules. An override replaces, rather
than merges with, the session policy. Selecting `Filter` alone requires a policy previously set
on that sidecar; it does not borrow the session's rules. Set `sidecar.network = None` to restore
inheritance.

A Default-mode primary stays unintercepted even if a sidecar is filtered. The session checks for
host `nft` and `nsenter` and opens `network.jsonl` only when its first intercepted container is
prepared. Intercepted containers share the audit file, with records naming their container, but
not policies or DNS bindings. This also applies to sidecars added after launch.

These overrides are library-only. TOML sidecars still inherit `[network]`; there is no
`[sidecars.<name>.network]` table. Filter rules remain global-config-only, and repository policy
restrictions are unchanged. The lower-level `NetworkInterceptor::attach_with_policy` selects a
policy per attachment; `attach` keeps using the policy supplied at interceptor construction.
