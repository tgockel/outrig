# outrig

Run an LLM agent's tools inside a [podman](https://podman.io/)-managed container. This is the
library crate. It does two things:

- **Containers and their tools.** It acquires a container image, starts the container, connects
  the MCP servers running inside it, and hands you a typed surface for listing and calling their
  tools. The entry point is [`Outrig::launch`].
- **An agent that acts by writing Python** ([`harness`]). A session holds a container, a Python
  interpreter in it, and an agent whose one tool runs Python there. Your program starts it,
  drives its rounds, watches its events, and stops it with a report that says whether everything
  it started has stopped. A session can host bindings -- objects a process on the host holds for
  the agent, such as a GitPython `Repo` -- which the agent's Python uses under their names as their
  libraries document, each request checked on the host and recorded; they start before the
  interpreter and stop with the session, and one a repository's config declares only once its
  operator approves it. `outrig run-new` is built on it and nothing else of the loop. A Python
  program on the host, run by [`harness::HostProgram`], owns sessions with no agent of their own
  through `outrig.Session`, drives the agent classes it constructs in them, whose replies it
  decodes into its own classes, and serves their agents objects it holds with
  `session.inject` -- live objects, each operation on one run in the program and recorded as a
  binding's is -- and whatever sessions it leaves open the engine stops and reports. A session
  serves skills -- a `SKILL.md` of instructions and, optionally, Python -- from the
  [`harness::SkillSource`]s it is given, each skill's files fetched from the host as the
  agent's code imports or reads them, with nothing mounted for them; a user's `/name`, sent with
  [`harness::UserChannel::send_directive`], asks the agent to run one, which its code does with
  `outrig.skills.invoke`. [`harness::HostProgram::skill_source`] supplies ordered sources to
  every session a host program enters; library callers get no implicit sources. The CLI supplies
  `.agents/skills` in the repository and then `~/.agents/skills` for both interactive sessions and
  host programs, with the repository's copy winning a shared name.

The `outrig` command-line tool lives in the companion
[`outrig-cli`](https://crates.io/crates/outrig-cli) crate.

Every session's container gets OutRig's own static CPython, mounted read-only at
`/outrig/python`, so the image needs no Python of its own. The interpreter is part of the build:
`build.rs` downloads a pinned `python-build-standalone` release once per machine, verifies its
SHA-256, and embeds it, and the first launch unpacks it under `$XDG_CACHE_HOME/outrig/python`.
For a build with no network, set `OUTRIG_PYTHON_ARCHIVE` to a copy of the archive; without either,
the build warns and every launch fails with a message saying so. The same build fetches and
embeds the pinned RPyC wheel that carries hosted-object requests between the interpreter and the
bindings process; `OUTRIG_RPYC_WHEEL` names a local copy of it for a build with no network.
OutRig reserves `/outrig` inside the container, so neither the workspace nor a mount may be
placed there. OutRig's own Python package, `outrig`, is part of the build too, and every session
mounts it read-only at `/outrig/lib`; a session's bindings mount their packages read-only under
`/outrig/bindings`, and a session with bindings, or a host program's, mounts RPyC at
`/outrig/rpyc`.

## Example

```rust,no_run
# async fn example() -> Result<(), Box<dyn std::error::Error>> {
use outrig::config::McpServerSpec;
use outrig::{LaunchSpec, Outrig};
use std::collections::BTreeMap;

// Describe the MCP servers to run inside the container.
let mut mcp = BTreeMap::new();
mcp.insert(
    "fs".into(),
    McpServerSpec::Short(vec!["mcp-server-filesystem".into(), "/workspace".into()]),
);

// Launch a container from an existing image and connect every MCP server.
let spec = LaunchSpec::from_image("my-image:latest", mcp, "/tmp/outrig-logs".into());
let outrig = Outrig::launch(&spec).await?;

// Enumerate the tools every connected server advertises.
for tool in outrig.tools() {
    println!("{}/{}: {}", tool.server, tool.name, tool.description);
}

// Dispatch a single `tools/call`.
let result = outrig
    .call_tool("fs", "list_directory", serde_json::json!({ "path": "/workspace" }))
    .await?;
// `result.content` is the server's blocks in order; `render_text` is the
// single-string view a language model is given.
println!("{}", result.render_text());

// Stop every server, then the container.
outrig.shutdown().await?;
# Ok(())
# }
```

`LaunchSpec` also has `LaunchSpec::build` (build an image from a `Dockerfile`) and
`LaunchSpec::from_config` (drive it from a parsed config), plus builder methods for mounts,
capability profiles, network policy, embedded MCP handling, and the session id its containers
are named and labeled for. By default, OutRig merges MCP servers from an image's
`org.outrig.mcp` label with the launch spec. A `${VAR}` in a label entry's `env` is read from the
launching process's environment, so `Outrig::launch` refuses one the spec does not list:
`LaunchSpec::with_embedded_mcp_env_allow` names the variables a label may reference, and
`LaunchSpec::from_config` takes them from the config's `[repo].env-allow`. Library callers that
want the launch spec's MCP map to be authoritative can opt out of the label:

```rust,no_run
# use outrig::{EmbeddedMcpPolicy, LaunchSpec};
# use std::collections::BTreeMap;
let spec = LaunchSpec::from_image("my-image:latest", BTreeMap::new(), "/tmp/outrig-logs".into())
    .with_embedded_mcp_policy(EmbeddedMcpPolicy::Ignore);
```

## Running an agent

[Embedding OutRig](https://tgockel.github.io/outrig/usage/embedding.html) walks the Rust owner's
lifecycle from construction through stopping or resuming; the constructed-root example below is
also compiled here as a doctest.

```rust,no_run
# async fn example(config: outrig::config::Config) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
use outrig::harness::{DEFAULT_DRAIN, RoundOutcome, SessionBuilder, SessionError, Verdict};

// Everything the session needs from outside, given before it starts: here, each `${VAR}` its
// model's key names is read from this program's own store rather than the environment.
let mut builder = SessionBuilder::new(config, Some("coding"), None)
    .secrets(|var: &str| (var == "ANTHROPIC_API_KEY").then(|| "sk-...".to_string()));
let mut events = builder.subscribe();
let mut session = builder.start().await?;

// The user reaches the agent through its channel; a round runs on what waits there. A session
// started with `no_primary` has neither.
let user = session.user_channel().ok_or(SessionError::NoPrimary)?;
user.send("summarize the README").await?;
if let RoundOutcome::Ended(end) = session.round().await? {
    println!("{}", end.reply);
}

// Stop it: nothing new is admitted, what runs gets a few seconds, then the container stops.
session.close_admission();
let report = session.shutdown(DEFAULT_DRAIN).await;
assert_eq!(report.verdict(), Verdict::Clean);
# let _ = events.try_recv();
# Ok(())
# }
```

A session started with `no_primary` has no agent of its own: it is what each `outrig.Session` a
Python program run by `outrig run-new <script.py>` enters, the program driving the agents in it.
Without a constructed root it resolves no agent model at startup, and has no rounds and no
`user` channel; facilities can still require secrets. its container, interpreter and bindings, its admission, its events and its
shutdown report are the same as a session's with a primary agent:

```rust,no_run
# async fn example(config: outrig::config::Config) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
use outrig::harness::{DEFAULT_DRAIN, SessionBuilder, SessionError};

let mut builder = SessionBuilder::new(config, None, None).no_primary();
let mut events = builder.subscribe();
let mut session = builder.start().await?;
assert!(session.user_channel().is_none());
assert!(matches!(session.round().await, Err(SessionError::NoPrimary)));

session.close_admission();
let report = session.shutdown(DEFAULT_DRAIN).await;
println!("{:?}", report.verdict());
# let _ = events.try_recv();
# Ok(())
# }
```

A session's owner gives it application code -- the Python package its agent classes are in --
with `SessionBuilder::application`: a directory, or the bytes of a tar of one that the owner's
binary carries, or a pure-Python wheel, as a file or as its bytes. The session copies it to a
snapshot named for its digest, mounts that read-only in the container ahead of the workspace,
installs the pure-Python packages it `requires`, and imports the modules it names before any
kernel opens; one that does not import fails the start, naming it. `Session::application` says
which code the session runs:

```rust,no_run
# async fn example(config: outrig::config::Config) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
use outrig::harness::{ApplicationSpec, SessionBuilder};

let spec = ApplicationSpec::directory("python/src")
    .imports(["review.agents"])
    .label("review 1.4");
let session = SessionBuilder::new(config, None, None)
    .no_primary()
    .application(spec)
    .start()
    .await?;
let code = session.application().expect("the session's application code");
println!("{} ({:?})", code.digest, code.label);
# Ok(())
# }
```

A session with no primary agent runs the application's own agent instead: its owner constructs a
root from a class the application code holds, in a kernel of its own, where the instance is
`self`. The arguments are data, as JSON, or the session's facilities by the names they were bound
under -- a service `SessionBuilder::serve` bound, a binding -- and never an object of the owner's.
What comes back is a `RootHandle`, never the Python object: `ready()` once the root's orienting
round has ended, or what its launch met instead -- a constructor that raised, with its traceback,
included; `release()`; and, for each method the class marks `@outrig.agent`, `request()`, whose
outcome is the reply as JSON text the root's kernel checked against the method's return type, for
the owner to deserialize into a type of its own. The root's rounds open through its own runner, on
its orienting round and on each request, and never through `Session::round`:

```rust,no_run
# async fn example(config: outrig::config::Config, application: outrig::harness::ApplicationSpec,
#     task: std::sync::Arc<dyn outrig::harness::Service>)
#     -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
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
# Ok(())
# }
```

`SessionBuilder::construct` constructs the root as the session starts, failing the start when it
cannot be, and `SessionBuilder::check` resolves its model and keys before any container exists;
`Session::constructed` is its handle, and `Session::root` finds any root by its instance id.

The handle also says what the root is doing, and why it is at rest, read from the session's own
record of its agents rather than from its events, so a subscription that drops events, or none at
all, changes nothing it reads. `status()` gives an `AgentState` -- a round running; `Unavailable`,
with the provider's failure, since when and when the root tries again; `Idle`; `Refused`, for a
round the provider would not answer for what it carried; `Failed`, once its model can answer
nothing more; `Released`, `Cancelled` or `Terminated` -- numbered by a sequence that
`changed(seq)` and `next_stop(seq)` wait past. The status's `last`, and `rounds()` for up to
sixteen, give each round's closing text and why it was cut short, which OutRig delivers to no one:

```rust,no_run
# async fn example(root: outrig::harness::RootHandle) -> Result<(), outrig::harness::RootError> {
use outrig::harness::AgentState;

let seq = root.status().seq;
let request = root.request("review", serde_json::json!("src/main.py"))?;
let stop = root.next_stop(seq).await;
match stop.state {
    AgentState::Unavailable { next_attempt, .. } => println!("trying again at {next_attempt:?}"),
    AgentState::Idle { .. } => println!("{}", request.outcome().await?),
    other => println!("at rest: {other:?}"),
}
# Ok(())
# }
```

`Session::roster()` lists every agent of the session at one moment, from the same record, read in
one hold of its lock: it lags any change by that lock at most and waits on nothing. Each row gives
the agent's id; its `kind` -- the primary, a root with its class, a request child with its class
when it is an instance's, or a work child; its name; its `parent`, the owner or an agent's id, and
its depth; its model as named; and, for a child, its `state` -- the stop read's `AgentState`, or
`Releasing` between its release and its kernel's end, or `Wedged` once its kernel did not end --
its `last_stop`, and the requests made of it that have not ended, `unread`, `queued` and `taken`.
A child is listed from its launch until its kernel is gone, which is what `children-max` counts.
The primary agent's rounds are its owner's to drive, so its row has no state. Taken once
admission has closed, what the roster lists outstanding is in the shutdown report's `requests`:

```rust,no_run
# fn example(session: &outrig::harness::Session) {
use outrig::harness::{AgentState, RosterState};

for row in session.roster().agents {
    match &row.state {
        Some(RosterState::Agent(AgentState::Unavailable { next_attempt, .. })) => {
            println!("{}: trying again at {next_attempt:?}", row.id)
        }
        Some(state) => println!("{}: {state:?}, holding {:?}", row.id, row.outstanding),
        None => println!("{}: the primary agent", row.id),
    }
}
# }
```

An agent's conversation outlives its session in a form of OutRig's own, `harness::history`'s
`Conversation`, which serializes as JSON with no type of the provider library in it.
`Session::export_history(agent)` returns one agent's -- every turn under its id, its promotions,
what each of its calls was sent and its count of model requests -- once nothing of it runs, and is
refused naming what does. The owner keeps the ones it wants and attaches each where it creates
the agent that goes on from it: `SessionBuilder::history` for a primary agent,
`ConstructSpec::history` for a root. Its turns are that agent's before its first round, nothing of
them runs again, and each call is sent what its own model wrote of them, and every model's text,
calls and results:

```rust,no_run
# async fn example(
#     session: &outrig::harness::Session,
#     root: &outrig::harness::RootHandle,
#     later: &outrig::harness::Session,
# ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
use outrig::harness::ConstructSpec;
use outrig::harness::history::Conversation;

let saved = serde_json::to_string(&session.export_history(root.agent().expect("launched"))?)?;
// ... in a later session, with the same application:
let conversation: Conversation = Conversation::from_json(serde_json::from_str(&saved)?)?;
let spec = ConstructSpec::new("review.agents:Reviewer", "fast").history(conversation);
let resumed = later.construct(spec).await?;
resumed.ready().await?;
# Ok(())
# }
```

The application supplies what the root is told of its task and OutRig composes the instructions:
the class's docstring, then the `outrig.Section(title, text)`s its optional
`__outrig_instructions__(self)` returns, which Python calls once as the constructor call finishes
and may read `self` in, each under its title as returned; then the arguments, `self`, the
facilities, the channels and the session's skills. A section past its bound -- 16 KiB, 32 KiB in
all, a title of 64 characters -- or a hook that raises fails the construction. The first round
opens on a line that says the program that owns the session constructed the root and, when its
class contributed sections, that its task is in them; `agent.instance.started` lists each
section's title and length.

An agent receives the application's messages, and sends its own, on an external channel: one the
owner declares with `SessionBuilder::channel`, giving its `ChannelDefinition` -- what crosses it
each way, how many items it holds unread, whether an arrival wakes the agent -- and the
`ChannelBackend` at its far end, the application's own messaging. OutRig calls the backend's `send`
for each item the agent sends, which returns in the agent once the backend has taken it or raises
saying why not, and its `consumed` for each item the agent's code receives, never for one merely
queued. The owner pushes items with `Session::channel(name)`'s `deliver`; the definition's own
items wait from the start, so a root the builder constructs finds its first message waiting as its
first round opens and receives it as it receives every later one. The agent that holds the
channel is the one whose facility dict names it:

```rust,no_run
# async fn example(config: outrig::config::Config, spec: outrig::harness::ApplicationSpec,
#     backend: std::sync::Arc<dyn outrig::harness::ChannelBackend>)
#     -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
use std::collections::BTreeMap;

use outrig::harness::{
    Argument, ChannelDefinition, ConstructSpec, Facility, Inbound, SessionBuilder,
};
use serde_json::json;

let question = Inbound::message("m-1", "alice", json!("What does this project do?"));
let session = SessionBuilder::new(config, None, None)
    .no_primary()
    .application(spec)
    .channel(
        ChannelDefinition::new("inbox")
            .description("Messages from the task's user.")
            .deliver(question),
        backend,
    )
    .construct(ConstructSpec::new("review.agents:Worker", "fast").arg(
        "facilities",
        Argument::Facilities(BTreeMap::from([("inbox".into(), Facility::channel("inbox"))])),
    ))
    .start()
    .await?;
let inbox = session.channel("inbox").expect("declared");
let later = Inbound::message("m-2", "alice", json!("And how is it tested?"));
let delivered = inbox.deliver(later).await?;
println!("delivered as {}", delivered.delivery());
# Ok(())
# }
```

Each channel gives its backend at most eight calls at once, counting sends, notices and
withdrawals together. Even channels sharing a backend have separate call slots. Each call has
30 seconds to answer by default; `ChannelDefinition::call_timeout(Duration)` changes that
channel's timeout, independently of skill sources. Waiting for a call slot does not spend the
timeout. Choose it to allow the backend's durable writes to finish: a send that times out is
`uncertain`, not known to be safe to retry. Notices are retried; a withdrawal that times out
leaves its request uncertain. The session's close drain may cut a call short regardless of its
timeout. The eight-call cap stays fixed; changing a slow store's timeout does not increase its
concurrency.

## Preparing recovery state

Agent Python selects files and copied data with `runtime.continuation.designate`, removes
entries with `.withdraw`, and reads the session-wide, attributed selection with `.designated`.
Only workspace and declared mount paths are accepted; unsupported data and special files are
refused atomically. Launch and selection share the same absolute mount sources, resolving relative/parent spellings
with filesystem semantics and folding destinations as the runtime does. Ambiguous symlink/parent spellings are refused, not redirected. This is selection, not capture: nothing scans the workspace or Git status.

`Session::designated()` reads that selection on the host. `Session::prepare(PrepareOptions)`
asks the primary, or every root without a primary, to review it in recorded, request-exempt
rounds. `PreparationKind::Save` says this interpreter continues; `Sleep` announces its replacement
in a later session. Both tell the agent to finish its own writers to selected state. Saves
refresh by default; `refresh = false` reuses only an unchanged, successfully reviewed selection,
including reviewed none. Proactive designation is not a completed review. Sleep preparation always
refreshes. An owner can separately bypass preparation entirely with
`SaveOptions::preparation = None`, as the CLI does. Data is copied at designation time, so reuse
can retain old values.

The result is `Fact<Preparation>`: a missing result on deadline/close is not completed
preparation. Each returned `rounds` entry also reports any failure to obtain the agent's reply.
A queued/running round runs on and records its result when it ends; a later cut must
check that no round or writer remains. A stopped round is unavailable, not a completed review.
Integers outside `-2**63` through `2**64 - 1`, JSON nesting beyond 64 levels, and surrogate code
points are refused without rounding or replacement. Refusal diagnostics retain at most 64
1 KiB reasons per window and report additional calls as `refusals_omitted`. Preparation does not
pause, capture, store or stop the session; `save`, `sleep` and `resume` perform those separate
operations. Completed-review eligibility is separate from
selection mutation time and is revoked by selection changes or a failed refresh. Openings use
bounded summaries and point to `.designated()` for the complete list. Source descriptors pinned
before launch and container-observed identities prevent replacement paths from being mistaken
for the bound files; a later cut must still revalidate mappings.

Preparation qualifies a specific `Designation::revision`, not whatever state happens to exist
when the model stops. Concurrent changes need a participating agent's foreground snapshot read;
background tasks and nonparticipating children cannot certify their own updates. The runtime
acknowledges the returned revision, and review completion checks it under the same lock as
mutation. Uncovered changes leave `reviewed_at` unset and force another round on explicit reuse.
A later cut must still match the current revision and independently verify writers and mappings.

## Assessing a live session

`Session::assess(AssessOptions::default()).await` reads a roster and bounded runtime facts without
opening a model round or saving anything. A fact whose loop or writer did not answer is marked
unavailable or timed out. Set `options.hook` to ask an agent class's optional `assess` method for
application context, or `options.consult` to pay for a separate advisory model round. A host
program calls `await session.assess(hook=True, consult=True)` for the same snapshot and advice.
Neither form is a decision to shut down or resume the session.

## The container facade beside `harness`

An application can run an engine of its own over the container facade beside one over `harness`,
in one process. These items keep their 0.2 signatures and behavior on `version/0.3.x` -- in its
pre-releases, the 0.3.0 release, and the 0.3.x releases after it -- until the first application to
embed `harness` has retired the engine it runs over them:

- `Outrig::launch`, `tools`, `call_tool`, `exec_capture` and `shutdown`;
- `image::{ensure_image, compute_tag, compute_tag_for, probe_pulled, probe_cached,
  read_image_env}`;
- `LaunchSpec`, with `with_mount`, `with_mounts`, `with_sidecar` and `with_embedded_mcp_policy`;
- `SidecarSpec`, `MountSpec`, `EmbeddedMcpPolicy`, `McpToolResult`, `ToolHandle` and
  `CapabilityProfile`;
- `OutrigError::{Io, McpStartupFailed, Process}`.

A change to one is announced in this crate's `CHANGELOG.md`, with a migration note, before it
lands, and a removal follows a `#[deprecated]` attribute by at least one tagged release: that is
the notice an application pinned to a git revision gets. The repository's `public-api.txt` records
every public item, and CI fails when the surface and that record differ, so a change to one shows
in review.

A container launched with `Outrig::launch` and a `harness::Session` do not touch each other: each
mints its own session id and names its container for it, each writes its own log directory, and
stopping one stops only its own containers. To run both from one image, ensure it once and give
both the tag `image::ensure_image` returns -- `LaunchSpec::from_image(tag, ..)` for the facade, and
`harness::container_spec(.., Some(&tag), ..)` for a session's `SessionBuilder::container`.
`LaunchSpec::from_config` over a `dockerfile` image block builds the image under the block's name
instead, which is a second image.

## Explicit resource-service integration

`resources::ResourceManager` is an opt-in host-side seam for an audited, read-only FUSE service.
It requires a trusted daemon launcher and an explicit cleanup owner; preparation does not authorize
mounts, and dropping it never unmounts beneath consumers. Ordinary `Outrig` and `SessionBuilder`
resource launches remain refused until lifecycle/recovery integration lands. See
[Dynamic read-only resources](https://tgockel.github.io/outrig/concepts/resources.html) for the
bootstrap contract, budgets, audit failure semantics, and gated kernel tests.

## Documentation

Full docs render as an mdbook at <https://tgockel.github.io/outrig/>. Source lives in the
[repository](https://github.com/tgockel/outrig).

## License

Licensed under the Apache License, Version 2.0.
