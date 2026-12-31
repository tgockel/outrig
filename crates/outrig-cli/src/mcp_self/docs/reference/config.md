# Config Reference

outrig reads two TOML files:

- **Global config** -- user/machine-level. Default location: `~/.outrig/config.toml` (or
  `<XDG_CONFIG_HOME>/outrig/config.toml` if `XDG_CONFIG_HOME` is set to an absolute path). Holds
  `[providers.<name>]` and (typically) `[models.<name>]` since those reference API keys and
  model identifiers that belong to the user, not to any one repo. It is also where
  [`[repo]`](#repo) lives, which says which host environment variables a repo config may
  reference.
- **Repo config** at `.agents/outrig/config.toml` -- repository-level, committed to source
  control. Holds `[workspace]`, `[images.<name>]`, `[agents.<name>]`, and any repo-specific
  models, which may name the global providers. A repo config may not declare a provider, since
  every provider carries an `api-key`: the file sits inside the read-write workspace, so an agent
  could edit it for the next session, and a key names a secret in the operator's environment.
  For the same reason it may reference a host variable in `build-args` or an MCP `env` only if
  the global config lists it in [`[repo]`](#repo) `env-allow`.

Both files use the same schema. Names declared in either are visible everywhere; if a name
appears in both files, the **repo entry wins**, except where
[Resolution](#resolution-which-file-wins) says the global one stands: `[network]`'s policy and
`[events] mode`. Outrig keys are **kebab-case**; only inner-map
keys whose values map to environment variables (Dockerfile build-args, MCP `env` blocks) keep
their as-written form. A key outrig does not know is ignored with a warning rather than refused;
see [What a load sets aside](#what-a-load-sets-aside).

This page covers both agent loops, and uses `outrig run-new`'s words where they differ: a
**round** is one prompt and the agent's work on it, which `outrig run` calls a turn, and a
**turn** is one model call and the tool calls it asked for. See
[Vocabulary](https://tgockel.github.io/outrig/concepts/python-runtime.html#vocabulary).

## Library image names

The CLI also indexes `<directory of the resolved global config>/images/*/image.toml`.
Each directory name is a build-shape image-config, usable in `--image`, `default-image`,
`agents.<name>.image`, and `sidecars.<name>.image`. Precedence is library < global < repo;
replacement is by whole image entry, with a warning when a config file shadows a project.
Broken projects warn and are skipped. Library indexing does not change `Config::load*` for
library embedders.

A project's optional `[sidecar]` supplies `args`, `workspace`, `view`, `mounts`, and `security`
defaults to named sidecars using it. Explicit consuming keys win, including empty lists and
`workspace = "none"`; `security` overrides the whole default security block. Relative build
and inherited mount paths resolve against the project directory. Local project defaults have
the global config's trust; image labels can supply only `workspace` and `args`, never mounts,
security, or primary-view access. See [the image library](../usage/image.md#per-user-image-library)
for commands and examples.

## Top level

```toml
# repo config (.agents/outrig/config.toml):
default-image = "coding"
default-agent = "coding"

# global config (~/.outrig/config.toml):
default-model         = "fast"
session-root          = "/var/lib/outrig/sessions"    # optional; defaults to XDG data dir
tool-call-max         = 100                           # optional; defaults to 50
tool-result-max       = 262144                        # optional; defaults to 256 KiB
subagent-depth-max    = 3                             # optional; defaults to 3
subagent-width-max    = 8                             # optional; defaults to 8
children-max          = 64                            # optional; defaults to 64
model-concurrency-max = 8                             # optional; defaults to 8
requests-max          = 256                           # optional; defaults to 256
token-budget          = 20000000                      # optional; no cap when unset
model-request-limit   = 200                           # optional; no limit when unset
model-request-warnings = [20, 1]                      # optional; no warning when unset
request-timeout-secs  = 600                           # optional; defaults to 600
retry-budget-secs     = 600                           # optional; defaults to 600
mcp-call-timeout-secs = 600                           # optional; defaults to 600
mcp-connect-budget-secs = 120                         # optional; defaults to 120
service-result-max-bytes = 67108864                   # optional; defaults to 64 MiB

[network]
mode = "default"                                      # optional: default, audit, or filter
default = "deny"                                      # optional for filter mode
allow = ["github.com:443", "*.npmjs.org"]             # optional; global only
deny  = ["*:22"]                                      # optional; global only

[events]
mode = "off"                                          # optional: off or record

[host]
grace-secs = 5                                        # optional; defaults to 5

[repo]
env-allow = ["GITHUB_TOKEN"]                          # optional; global only
```

| Key                       | Type    | Required               | Where  | Description              |
|---------------------------|---------|------------------------|--------|--------------------------|
| `default-image`           | string  | no                     | repo   | Default `--image`.       |
| `default-agent`           | string  | no                     | repo   | Default `--agent`.       |
| `default-model`           | string  | if agent omits `model` | global | Fallback model name.     |
| `session-root`            | path    | no                     | global | Sessions root dir.       |
| `tool-call-max`           | integer | no                     | global | Tool calls per round.    |
| `tool-result-max`         | integer | no                     | global | Per-tool-result byte max.|
| `subagent-depth-max`      | integer | no                     | global | Max subagent nesting.    |
| `subagent-width-max`      | integer | no                     | global | Max live subagents/agent.|
| `children-max`            | integer | no                     | global | Max children (`run-new`).|
| `model-concurrency-max`   | integer | no                     | global | Model requests in flight.|
| `requests-max`            | integer | no                     | global | Unsettled requests/child.|
| `token-budget`            | integer | no                     | global | Session token cap.       |
| `model-request-limit`     | integer | no                     | global | Model requests per agent.|
| `model-request-warnings`  | array   | no                     | global | Counts warned at.        |
| `request-timeout-secs`    | integer | no                     | global | LLM HTTP timeout (secs). |
| `retry-budget-secs`       | integer | no                     | global | LLM retry budget (secs). |
| `mcp-call-timeout-secs`   | integer | no                     | either | MCP tools/call deadline. |
| `mcp-connect-budget-secs` | integer | no                     | either | MCP start budget (secs). |
| `service-result-max-bytes`| integer | no                     | either | Service result byte max. |
| `network.mode`            | string  | no                     | either | Network mode.            |
| `network.default`         | string  | no                     | global | Filter fallback action.  |
| `network.allow`           | array   | no                     | global | Filter allow entries.    |
| `network.deny`            | array   | no                     | global | Filter deny entries.     |
| `events.mode`             | string  | no                     | either | Agent event log.         |
| `host.grace-secs`         | integer | no                     | either | Host program grace (s).  |
| `repo.env-allow`          | array   | no                     | global | Variables a repo may use.|

`default-agent` is optional. With neither `--agent` nor `default-agent`, `outrig run` starts
with no agent: no preamble is sent, every knob comes from the top level, and the image cascade
is `--image`, then `default-image`, then outrig's
[built-in default](#the-built-in-default-image-config). A model must still resolve from
`--model` or `default-model` -- that is the one thing an agentless session cannot do without.

`default-image` and `default-agent` belong in the repo config -- image-configs and agents are
project-scoped. `default-model`, `tool-call-max`, and the subagent limits belong in the global
config since they're user/machine-level. `tool-result-max` usually belongs there too, although
repo or agent config can tighten it for a noisy project.
`request-timeout-secs` and `retry-budget-secs` are defaults for every remote provider; a
`[providers.<name>]` row that sets its own value overrides the corresponding default. Both can
be set in either config file, with the repo value winning. Endpoint-specific timeouts and retry
budgets are usually better placed on the provider row.
`mcp-call-timeout-secs` is how long an MCP `tools/call` may run before outrig stops waiting for
it and hands the model a timeout in place of a result -- 1 to 3600, default 600. It is the
default for every server in the session, sidecars and image-label servers included; a server's
own [`call-timeout-secs`](#imagesnamemcp) overrides it, and in either file the repo value wins.
The server is sent `notifications/cancelled`, which is advisory: it may or may not act on it, so
a timed-out call may still have done its work.
`mcp-connect-budget-secs` is how long a session -- `outrig run-new`'s, or a host program's --
gives each MCP server it places to start: every attempt, each bounded at two minutes, and every
wait between them, together -- 1 to 3600, default 120. A failure that may pass is tried again
within it; past it the server is `unavailable`, and the session starts without it (see
[MCP Servers](../concepts/mcp-servers.md#in-a-session-mcp-services)). `outrig run` does not read
it: it tries each server once. In either file the repo value wins.
`service-result-max-bytes` is the largest result, in bytes of JSON, a session's service call --
an MCP service's tool included -- hands agent Python -- 1024 to 4294967296, default 67108864
(64 MiB). A larger result is not handed over: the call raises, naming the size and the limit,
and is recorded as returned, since the service did the work. The bound is the interpreter's,
which reads a result whole into the memory every agent shares; what a model sees of it is what
agent code prints. `outrig run` does not read it. In either file the repo value wins.
`session-root` is global-only: it chooses where this machine writes session records, and so
where `outrig clean` and `outrig discard` delete. A repo config that sets it is rejected at
load.
`[network].mode` can live in either file; when both set it, the repo value wins for that repo.
A `[network]` table that declares no `mode` declares nothing, so it inherits. Network policy
keys (`default`, `allow`, and `deny`) are global-only because they describe the machine's
egress policy, not a project preference; a repo config that sets one is rejected at load.
`[events].mode` can live in either file too, but when the global config sets it, that value
stands. `[host].python` is global-only: it selects a host executable.
`[host].grace-secs` can live in either file, and the repo value wins, as for the
top-level keys.
`[repo].env-allow` is global-only too: it says which host variables a repo config's `${VAR}`
references, and an image label's, may name, so a repo file cannot answer for itself. A repo
config that declares it is rejected at load. See [`[repo]`](#repo).

`session-root` defaults to `<XDG_DATA_HOME>/outrig/sessions/` (typically
`~/.local/share/outrig/sessions/`). A relative value resolves against the global config's
directory, and a leading `~` is your home directory -- see [path resolution](#path-resolution).
Since only the global config can set it, `outrig run` and the session commands (`ls`, `logs`,
`discard`, `clean`) find the same root from any directory, inside a repo or not. The CLI flag
`--session-root <path>` overrides both the config value and the default; `--session-dir <path>`
(on `outrig run`/`logs`/`discard`) instead points at one specific session directory. See
[Sessions](https://tgockel.github.io/outrig/usage/sessions.html).

Because those four commands need `session-root` and nothing else in the file, a global config
that fails to load does not stop them: outrig re-reads it for that one key, warns that nothing
else it sets is in effect, and carries on. `run`, `run-new`, `mcp`, and `build` read the whole
file and still refuse it. That degraded read takes only a root the damaged file states outright
-- one plain string, nothing the parser had to repair, and declared once as the file's *text*
has it, since a syntax error can stop the parser's recovery before a second declaration below
it. If the file might be declaring a root and no such value can be read, the session commands
stop too, rather than fall back to one the operator did not choose. See the
[CLI reference](https://tgockel.github.io/outrig/reference/cli.html).

`tool-call-max` is the default maximum number of tool calls in one round: one prompt and the
agent's work on it, which `outrig run` calls a turn. The compiled-in default is `50`; config may
set any value from `1` through `2000`.
`[agents.<name>].tool-call-max` overrides the top-level value for one agent, and
`outrig run --max-tool-calls <n>` overrides both for one invocation.

`tool-result-max` is the default maximum byte size for one MCP tool result before it is added to
the LLM-visible conversation history, in `outrig run`; a session's agents, which call tools from
Python, are held to `service-result-max-bytes` instead. The compiled-in default is `262144`
bytes (256 KiB); config may set any value from `1024` through `16777216` bytes.
`[agents.<name>].tool-result-max` overrides the top-level value for one agent, and
`outrig run --max-tool-result-bytes <n>` overrides both for one invocation. Results larger than
the max are truncated at a UTF-8 boundary and end with an `[outrig: tool result truncated]`
marker that reports the original size and max. The cap applies to the *rendered* text --
the single string the model is given, which is what a non-text content block contributes a
bracketed placeholder to -- not to the server's content blocks, which reach a client
connected to `outrig mcp` whole.

`subagent-depth-max` bounds how deeply subagents may nest. The primary agent you talk to is the
root at depth 1; an agent at depth `D` may launch subagents (which live at depth `D+1`) only
while `D` is under the limit. So `1` disables subagents entirely, `2` allows a single layer, and
the default `3` allows two. The compiled-in default is `3`; config may set any value from `1`
through `16`. `[agents.<name>].subagent-depth-max` overrides the top-level value for one agent.
The separate `[agents.<name>].subagents` toggle still applies: `false` withholds the launch
tools regardless of depth.

`subagent-width-max` bounds how many live subagents one launching agent may hold at once. The
compiled-in default is `8`; config may set any value from `1` through `16`.
`[agents.<name>].subagent-width-max` overrides the top-level value for one agent. The cap is per
launching agent, so a subagent's own budget is independent of its parent's. A subagent stays live
after it finishes, so `outrig__subagent_release` is what frees a slot.

`children-max`, `model-concurrency-max`, `requests-max`, `token-budget`, `model-request-limit`,
and `model-request-warnings` bound the child agents `outrig run-new`'s Python agents launch with
`runtime.spawn`, and that session's model calls. `outrig run` reads none of them, and says so as
it starts; its subagents keep `subagent-width-max`, which `run-new` does not read.
`subagent-depth-max` applies to both: a `run-new` agent at the limit cannot spawn. Each of the six
can be set at the top level or in an `[agents.<name>]` block, whose value wins for a session that
agent runs, and each is read when the session starts.

`children-max` is how many children one session holds at once -- launching, working, idle, or
wedged, since each is a thread and its memory in the interpreter. The compiled-in default is
`64`; config may set any value from `1` through `1024`. A launch past it fails at once with
`outrig.AgentLimitReached` rather than waiting, and releasing a child frees its place once its
kernel is gone.

Neither `children-max` nor `model-concurrency-max` bounds the CPU or memory a child's code uses
once it is running: they bound how many children exist and how many model requests are in
flight, and every agent's code shares the interpreter's one memory ceiling.

`model-concurrency-max` is how many model requests a session has in flight at once, every agent's
together, the main agent's included. The compiled-in default is `8`; config may set any value
from `1` through `128`. A request past it waits its turn, in order. A request holds its place from
when it is sent until what its response used has been counted, and never while an agent's code
runs, so a parent waiting on a child holds none.

`requests-max` is how many requests one child may hold unsettled: submissions running or queued,
and requests unread or received and not yet answered. The compiled-in default is `256`; config
may set any value from `1` through `4096`. A `submit()` or `request()` past it fails at once with
`outrig.AgentLimitReached`, and an answer, a cancel, or the child's release frees a place.

`token-budget` caps the tokens a `run-new` session's model calls spend in all, every agent's
together and the main agent's included, counted as the `total_tokens` each provider reports.
Unset, nothing caps them; config may set any value from `1`. Once it is spent, no agent makes
another model call: a child's open work fails with `outrig.BudgetExhausted`, and the main agent's
round ends saying the budget is spent. Each request is checked as it is sent, once it has its
place, so a retry of one whose response spent the budget is not sent. Requests already in flight
when it runs out are counted as they finish, so the total can pass the budget by what they used.

`model-request-limit` is how many model requests each agent of a `run-new` session may make: the
main agent, and each child, each counting its own from zero, a child's not added to its parent's.
A request is counted once, when a provider first answers it, however many retries or moves to
another model of an alias it took; one no provider answered -- an outage past the retry budget --
is not counted. Unset, no agent has one; config may set any value from `1`. At the limit, the
agent's round ends before its next model request, with the limit as its stop: nothing is rolled
back, and Python the round started keeps running. The main agent opens no round until the count
is reset or the limit raised; `run-new` prints the stop, and has no command to lift it. A child
ends what it holds with `outrig.AgentLimitReached`, and what is sent to it, until the session's
owner resets its count or raises its limit, and stays resident meanwhile; no agent's code can
lift it. A child launched with `model_requests=` has that limit instead ([Python Runtime ->
Limits](https://tgockel.github.io/outrig/concepts/python-runtime.html#limits)).

`model-request-warnings` lists counts remaining, each at least `1`, at which an agent's model is
warned that its limit approaches: once each, as the count remaining first falls to it, in the next
tool result the model reads or its next round's opening, whichever comes first. A reset or a raise
re-arms each one below the count then remaining. Unset, no warning is given. Either key on a
`[models.<name>]` row is refused rather than ignored, since there it would limit nothing.

## `[network]`

Network interception is disabled by default:

```toml
[network]
mode = "default"
```

TOML config applies one policy to the primary and every sidecar. Rust library callers can override
a sidecar's policy; see
[Embedding](https://tgockel.github.io/outrig/usage/embedding.html#per-sidecar-network-policy).
No sidecar network table is accepted in TOML, and filter rules remain global-config-only.

Accepted modes:

- `default`: use Podman's configured default networking, do not install the interceptor, and do
  not write `logs/network.jsonl`.
- `audit`: allow all outbound session-container traffic, short of the per-container connection
  limit below, but write Zeek `conn.log`-style records to `<session_dir>/logs/network.jsonl`:
  one per TCP connection, one per name lookup, and one per non-redirected flow (see below).
- `filter`: install the same interceptor as audit mode, write the same audit log, and enforce
  global allow/deny policy before opening upstream TCP connections and before answering a name
  lookup (see [Name lookups](#name-lookups)). Traffic the interceptor cannot carry -- UDP to any
  port but 53, ICMP, anything else -- follows `default` directly.

Audit and filter mode require host `nft` and `nsenter` plus permission to enter the rootless podman
container's user/network namespaces. It rewrites the session container's `/etc/resolv.conf` to send
DNS to the per-session in-namespace DNS listener, installs nftables redirection for outbound TCP and
port 53 over both IPv4 and IPv6, and removes the nftables table during teardown. A lookup a tool
sends to some other resolver address, such as `dig @8.8.8.8`, is redirected to the same listener and
answered from the address it was sent to. That holds over TCP as well as UDP: the stub's retry after
a truncated answer, `dig +tcp`, and `use-vc` are answered as a UDP lookup is, forwarded to the
host's resolvers over TCP. The listener forwards each lookup on its own, up to 64 at once per
container, so one name a host resolver is slow to answer does not hold up the container's other
lookups. TCP connections are carried up to 256 at once per container, in either mode: each holds two
of outrig's open files, and the limit keeps one container from taking all of them. A connection past
it is closed as soon as it is accepted and recorded with `outrig.action = "deny"` and `outrig.rule =
"connection-limit"`. For the same reason `outrig` raises its own soft open-file limit to the hard
limit when it starts. A connection that reaches the interceptor's own listener without having been
redirected to it, such as a process in the container connecting straight to the listener's port, is
closed as soon as it is accepted and recorded with `outrig.action = "deny"` and `outrig.rule =
"not-redirected"`, in either mode. If either mode is requested and setup fails, the session fails
before MCP servers launch.

Nothing from the image runs. The only program either mode enters into a container is the host's
`nft`, and only into its network namespace; the resolver rewrite is outrig's own code acting on a
descriptor a forked child opens inside the container's user and mount namespaces. So an image
with no shell intercepts like any other. What a container does have to supply is the existing,
writable `/etc` the user bootstrap already asks of it (see
[Containers](../concepts/containers.md#dont-set-up-a-user-in-the-dockerfile)), and even that only
where the resolver was not baked in
at create time: the primary under either mode, and every entrypoint-stdio sidecar, is created
with `--dns` naming the listener, so no file of theirs is touched, while a sidecar whose servers
are `podman exec`'d into it has its `/etc/resolv.conf` rewritten at attach and put back at
detach. A resolver that cannot be read, written, or created -- a dangling symlink, something
that is not a regular file, no `/etc` to create it in -- fails the attach with a refusal naming
the container and what it needs.

Either mode refuses a container that holds `NET_ADMIN`. `CAP_NET_ADMIN` in a container's own
network namespace is control of its nftables, so a root process in that container could delete the
redirect table and leave no record. A container holds it when its `cap-add` lists `NET_ADMIN` --
`CAP_NET_ADMIN` and `net_admin` mean the same -- or lists `ALL` without `NET_ADMIN` in `cap-drop`;
no `capability-profile` adds it. The refusal applies whether the mode came from the config or from
`--network`, and the error names `cap-add`. The primary fails the session before MCP servers
launch, a sidecar follows its `on-failure` (`warn` drops it, `abort` ends the session), and
`Outrig::launch` and `Outrig::add_sidecar` return the error. `SYS_ADMIN` is not refused: it does
not let a container change its netfilter, so the nested-runtime recipe in
[Containers](../concepts/containers.md) runs under either mode. A container that needs
`NET_ADMIN` runs under `mode = "default"`, or `--network default`, which installs nothing to
remove. A container outrig did not start (`Container::attach`) has no launch for the check above
to read, so `podman inspect` is asked for both its effective and bounding capabilities. Either
set containing `CAP_NET_ADMIN` is refused, including a bounding-only capability that a non-root
process could regain through a setuid-root helper. This also catches `--privileged` and anything
a host's `containers.conf` grants on its own.

Lookups are forwarded to the host's own resolvers: the `nameserver` entries in the host's
`/etc/resolv.conf`, in order. Forwarding happens in the host's network namespace, so a loopback
entry answers just as it does for the host. On a host using systemd-resolved, that entry is its
stub, `127.0.0.53`, and resolved routes each container lookup as it routes the host's own: a
name in a VPN's routing domain goes to the VPN's server. A bare single-label name such as `nas`
can reach resolved as it is, since the resolver interception installs names none of the host's
search domains, and resolved does not look such a name up over DNS by default -- name such a
host in full. When `/etc/resolv.conf` is missing or names no nameserver, the listener uses the
upstream servers systemd-resolved lists in `/run/systemd/resolve/resolv.conf` instead. If
neither file names a resolver, setup fails rather than choosing one on the host's behalf.

Each lookup goes to those resolvers one at a time until one answers. One the host cannot reach at
all, such as an IPv6 server on a kernel booted without IPv6, is passed over at once, and so is one
that refuses the lookup; one that stays silent is passed over after 5 seconds. A lookup none of
them answers is answered SERVFAIL rather than not at all, so the tool that asked is told the
lookup failed -- at once, when every resolver refused -- and `outrig` warns about the first such
lookup in each container.

Filter policy lives in the global config only:

```toml
[network]
mode    = "filter"
default = "deny"              # optional; absent means "deny" in filter mode
allow   = ["github.com:443", "*.npmjs.org", "10.0.0.0/8"]
deny    = ["*:22", { host = "169.254.169.254", port = 80 }]
```

`allow` and `deny` entries can be compact strings or inline tables. The string `"host"` maps
to `{ host = "host" }`; `"host:443"` maps to `{ host = "host", port = 443 }`; `"*:22"` maps
to `{ host = "*", port = 22 }`; `"[2001:db8::1]:443"` maps to an IPv6 host plus port; and
CIDRs such as `"10.0.0.0/8"` or `"2001:db8::/32"` match IP destinations. Inline tables use
`{ host = "...", port = 443 }`, with `port` optional.

Filter evaluation checks `deny` entries first, then `allow` entries, then `default`. Denied
connections are closed immediately and still write an audit record with
`outrig.action = "deny"`, `outrig.rule`, and zero byte counts. `mode = "filter"` requires at
least one `allow` or `deny` entry, even when `default = "allow"`. What a hostname entry can
match, and so stop, is bounded: see [What a hostname rule matches](#what-a-hostname-rule-matches).

`allow` and `deny` entries match TCP connections, which the interceptor carries and can name a host
for. Anything else the container sends -- UDP to any port but 53, which is how QUIC and so HTTP/3
travel, ICMP, any other transport -- matches no entry and takes `default` directly. Under `default =
"deny"` the kernel drops it, by a rule in the same nftables table: the sending tool fails at once
with "Operation not permitted" rather than reaching the network. Under `default = "allow"`, and in
audit mode, it leaves by podman's default route. Name lookups, which are over UDP or TCP port 53,
are decided by the name asked for instead; see below. Traffic between processes in the container
over loopback is carried either way.

When the kernel supports NFLOG (`CONFIG_NETFILTER_NETLINK_LOG`) and the nftables log expression
(`CONFIG_NFT_LOG`), the same table copies non-redirected packets to an observer socket in the
container's network namespace. `network.jsonl`
records the first packet of each flow, keyed by source/destination addresses, ports, and IP
protocol. A burst is one record; five seconds without a packet starts a new observation. Each
attachment remembers at most 4096 flows, evicting the least recently seen, so a busy container can
produce extra records rather than grow memory without bound. Allow-default flows remain visible
after receiving replies. Loopback traffic and the TCP/DNS listeners' replies are not duplicated.

These records carry `proto` (`udp`, `icmp`, `sctp`, `gre`, `esp`, `ah`, or `unknown` for other IP
protocols), `conn_state = "S0"`, `outrig.rule = "default"`, and the kernel verdict as
`outrig.action` (`deny` or `allow`). `outrig.host` and `outrig.resolved` come only from that
attachment's live DNS bindings. Ports are zero for protocols without ports. Duration and byte
counts are zero: an observation does not establish delivery, count a whole flow, or mediate UDP
in userspace. Noninitial fragments are not separate flows; malformed headers and IPv6 extension
chains whose transport header lies beyond the copied 512-byte prefix cannot be decoded.

If the NFLOG socket cannot be configured, or a check-only nftables transaction cannot validate the
log expression, OutRig warns that non-redirected traffic will be missing from the log, closes the
observer, and installs the same filtering rules without logging. The check publishes no table;
failures of the actual enforcement transaction remain fatal. This does not weaken a deny default.

The observer does not wait for the shared audit writer: it hands observations to its bounded queue
without blocking reception or deduplication. A full or closed queue counts each refused observation
as lost and reports the attachment's losses at teardown, rather than merging packets from separate
idle windows while waiting for disk. A receive failure after setup, including a kernel buffer
overrun, is reported as an `nflog` listener failure at teardown.

### Name lookups

A name the container looks up travels to whoever serves its zone, so a lookup is a way out of the
container like a connection is. The interceptor's DNS listener decides each one by policy and
records it. A lookup carries no port, so an entry's port counts neither for nor against it.

- A `deny` entry that names a host and has no port refuses the lookups it matches, under either
  default. A `deny` entry with a port, or one that is an address or a CIDR, refuses none.
- Under `default = "allow"`, every other lookup is answered.
- Under `default = "deny"`, a lookup is answered only when an `allow` hostname entry matches the
  name, whatever its port: `github.com:443` opens the lookup of `github.com`. `*.npmjs.org` does
  not match `npmjs.org`, so list the apex too. An `allow` entry that is an address or a CIDR
  opens no lookup -- it grants connections to that address, and a name is not one -- unless it
  matches every address (`*`, `0.0.0.0/0`, `::/0`), which opens every lookup.
- A query that is not a plain question for one name is not decided by its name: an answer, an
  opcode other than QUERY, extra records beyond one EDNS record, a compressed name, or one
  longer than 253 bytes. It is refused wherever some lookup could be -- under `default = "deny"`,
  and wherever a `deny` entry names a host without a port -- and answered as before elsewhere.

A refused lookup is answered REFUSED without any resolver being asked, so nothing about the name
leaves the host. The tool that asked sees the lookup fail: glibc tries again before giving up,
and musl waits out its own timeout. Under `default = "deny"` a reverse lookup, or the lookup of
a name no `allow` entry names, fails the same way.

Every lookup writes a `network.jsonl` record, answered or refused, before the query is sent to a
resolver. It is a record for service `dns`, `udp` or `tcp` as the lookup was made, its `outrig.host`
is the name asked for (with `outrig.host_source` `asserted`, since the container chose it), and
`outrig.action` and `outrig.rule` say what was decided and by which entry; a query that is not a
plain question is refused under `outrig.rule` `dns-unparsed`. A zone transfer (`AXFR` or `IXFR`)
over TCP is refused under `dns-transfer`: its answer is several messages, which the listener does
not carry. Its other fields are those of a connection's record.

An allowed name can still carry data. `allow = ["*.example.com"]` lets the container look up
`<data>.example.com`, which reaches the name servers of example.com, and the same entry grants
connections to every host under it, so name only zones you would trust with either. An EDNS
record a query carries is forwarded to the host's resolver whole. A lookup is decided by its
name alone, over TCP as over UDP, so an entry for port 53 -- `deny = ["*:53"]` -- does not govern
it; no connection to port 53 is made that a destination could decide.

> **Changed in 0.2.2.** Before this release every lookup was answered, whatever the policy.
> Under `default = "deny"`, a name that resolved only because it fell in an allowed address or
> CIDR now needs an `allow` entry of its own, or the container has to connect by address. Under
> `default = "allow"`, a name a hostname `deny` entry matches is no longer resolved; its
> connection used to be denied, and now the denial is recorded as the lookup.

### What a hostname rule matches

A hostname entry in `allow` grants only against a destination outrig itself resolved to that
name. The evidence is the container's own DNS lookup: the interceptor answers the query,
validates the response, and binds the addresses that response attributes to the queried name.
A binding lasts as long as the answering record's TTL, clamped to between 30 seconds and one
hour -- the floor keeps a TTL-0 answer usable by the connection that prompted it, and the
ceiling stops a generous TTL from pinning a name for the whole session. Bindings belong to the
container that earned them and are shared with nothing else in the session.

The name a client writes into a TLS `ClientHello` or an HTTP `Host:` header is a claim, not
evidence. It can match a `deny` entry -- a forged name there costs that client only its own
connection -- but it never matches an `allow` entry. Under the policy below, a container that
connects straight to `203.0.113.66:443` and announces `allowed.example` is denied, and the same
container is allowed once it has resolved `allowed.example` to that address through the
interceptor:

```toml
[network]
mode    = "filter"
default = "deny"
allow   = ["allowed.example:443"]
```

A hostname `allow` entry with no binding simply does not match. Evaluation continues with the
remaining entries and then `default`; the entry is never turned into a deny, so
`default = "allow"` keeps meaning what it says.

Consequences worth planning for:

- A container that reaches an address without asking the interceptor's resolver -- a baked
  `/etc/hosts` entry, a hardcoded address, DNS over HTTPS -- earns no binding, so
  hostname `allow` entries do not cover it. Address and CIDR entries still do.
- `host.containers.internal` and `host.docker.internal`, which reach the host, are such
  `/etc/hosts` entries, so an entry naming them never matches; name their address instead. Under
  podman 5's default rootless network, pasta, that is `169.254.1.2`, an address that means the
  host only inside the container -- so `"169.254.1.2:8080"` allows one host port, and a deny
  covering `169.254.0.0/16` covers the host too. Under podman 4 it is the host's own address.
  Either way the connection reaches what it would with interception off, which excludes a host
  service listening only on loopback, and its record names the address the container asked for.
- A host glob with no letter in it (`*`, `10.0.*`, `192.168.*`) describes addresses rather than
  names: it is matched against the destination address and never against a resolved name, so a
  registrable hostname that happens to match it (`10.0.attacker.example` against `10.0.*`)
  grants nothing. `allow = ["*"]` and `deny = ["*:22"]` mean exactly what they always did.
- A hostname `deny` entry is advisory against a client that does not cooperate. A container that
  reaches an address without a lookup here, and announces no name, leaves it nothing to match:
  under `default = "allow"`, `deny = ["evil.example"]` lets a connection to that address by
  literal IP through. A portless entry also refuses the lookup (see
  [Name lookups](#name-lookups)), which shuts the interceptor's own resolver and no other path.
  Only an address, a CIDR, an address glob (`203.0.113.0/24`, `*:22`), or `default = "deny"`
  binds such a client.
- A hostname `allow` entry grants the address its name resolved to, not the site. Under the
  policy above, a container that has looked up `allowed.example` can connect to that address and
  announce `other.example`, a name served from the same address by a CDN or shared host, and is
  allowed for as long as the binding lasts. Only `deny` entries weigh the announced name; nothing
  checks it against the entry that earned the allow.

Client-asserted names are still recorded. An audit record carries the best known name in
`outrig.host` and says where it came from in `outrig.host_source`, which is `resolved` for a
name the interceptor validated and `asserted` for one the client claimed. Because only a
resolved name can satisfy an `allow` entry, `outrig.resolved` lists every name the interceptor
had validated for the destination address when the connection was decided. Where `outrig.host`
shows the client's claim, the name that earned the grant is one of them. It is left out when
there were none.

> **Changed in 0.2.0.** Before this release a client-supplied `Host:` or SNI satisfied a
> hostname `allow` entry on its own, so an allowlist permitted more than it appeared to. The
> same allowlist is narrower now. A container whose name resolution does not go through the
> interceptor may need address or CIDR entries to keep working.

`outrig run --network default|audit|filter` and `outrig mcp --network default|audit|filter`
override this setting for one fresh session. `--network audit` and `--network filter` are
rejected with `outrig mcp --attach` because borrowed containers are not retrofitted with a new
interceptor.

## `[continuation]`

Automatic saves are off by default. `rounds` is a positive integer number of completed primary
rounds between saves; `minutes` is a positive number of minutes between save opportunities.
Either or both may be set. They use OutRig's ordinary save, reuse the standing designation
without another preparation round, and publish through the same adapter as `/save`. A save
triggered by a long-running round may be delayed while its cut waits for unfinished execution;
the assessment's `cadence` fact names its last attempt, whether it was delayed and its publication
outcome. `last_save` names the latest adapter-acknowledged checkpoint, not a staged package.
`last_restoration` is the sum of this session's measured resume steps (`{secs, nanos}`), or `null`
if it did not resume. It excludes later root construction and model rounds; it is not a forecast.
Between rounds no model call is started solely to meet a timer; the time trigger is checked at the
next completed round. The repo's keys override the global keys individually.

```toml
[continuation]
rounds = 2
minutes = 10
```

## `[events]`

Whether `outrig run-new` records what its agent did. Off by default:

```toml
[events]
mode = "off"
```

- `off`: record nothing, and write no file.
- `record`: write every event the agent produces to `<session_dir>/logs/events.jsonl`, readable by
  its owner only. The
  [event log reference](https://tgockel.github.io/outrig/reference/events.html) lists what that
  holds -- including what you type to the agent and what it sends back, and each model call's
  conversation.

The mode can live in either file. When the global config sets it, that value stands; a repo's
applies only when the global config says nothing. The record is your own of your own session,
so a cloned project can neither start recording it nor stop it. `outrig run` reads the key and
records nothing, and with `record` set it says so at startup. There is no command-line flag for
it yet.

## `[host]`

Host-side Python settings for `run-new` programs and factory bindings:

```toml
[host]
grace-secs = 5
# Global configuration only, optional:
python = "/home/me/.venvs/outrig/bin/python"
```

- `grace-secs`: how many seconds the program has to end on its own after the first `SIGINT` or
  `SIGTERM` that `outrig` forwards to it. Past it, or at a second signal, `outrig` stops the
  program's process group: `SIGTERM`, then `SIGKILL` five seconds later. Time spent shutting down
  a session the program asked to shut down does not count. `0` stops the group at the first
  signal; at most `3600`. `outrig run-new --grace <secs>` overrides it for one invocation. See
  [Host programs](https://tgockel.github.io/outrig/usage/host-programs.html#signals-and-the-grace).

- `python`: the executable name or path for host programs **and factory bindings**, global
  configuration
  only; a repository cannot select a host executable. `run-new --python <path>` overrides it for
  the host program alone, not its sessions' bindings. A bare name such as `python3` searches the
  host's `PATH` at launch. Values containing `/` are explicit paths: relative config paths resolve
  against the global file's directory, and a leading `~/` expands. Resolution preserves symlinks
  and bindings reuse the chosen executable for their probe, pip and factory process, regardless
  of the factory environment's `PATH`. Requires **CPython >=3.12,<3.14**, checked before
  binding requirements are installed or factories run, using the host program's version policy.
  With no setting, the static payload and pure-Python-only binding installs are unchanged.
  The selected Python runs with `-I`: its virtual environment's site-packages are available,
  including compiled modules, but `PYTHONPATH` and the user site are not. The operator maintains
  its version and pip. OutRig installs nothing for the host program; binding `requires` install
  with that Python's pip, wheels only, into a cache keyed by requirements and interpreter version,
  platform, machine, ABI and libc. Source builds remain disabled. Engine packages and requirement
  sets precede the environment's site-packages, after the standard library.
  These installs are **host-only**, even for pure sets: none is mounted in the container, and the
  agent is told how to use proxies and catch unavailable library exceptions. The agent's static
  interpreter is unchanged. See [Hosted Objects -> Choosing the bindings' Python](
  https://tgockel.github.io/outrig/concepts/hosted-objects.html#choosing-the-bindings-python) and
  [Host programs -> Choosing Python](
  https://tgockel.github.io/outrig/usage/host-programs.html#choosing-python).

### What a host program's session reads

A session a [host program](https://tgockel.github.io/outrig/usage/host-programs.html) enters with
`outrig.Session` is built from the configuration `outrig run-new <script.py>` loaded. The program
has no agent of its own and chooses its own mounts, so not all of it applies.

These apply:

- `default-image` and its `[images.<name>]` block: the image the session runs in, with its
  `security`; with no `default-image`, outrig's
  [built-in default](#the-built-in-default-image-config).
- `[network]`: the session's network policy, as for `outrig run-new`.
- `[bindings.<name>]`: each factory binding starts. One a repository's config declares starts
  only if its exact declaration was approved in that repository before, at an `outrig run-new`
  prompt, say: the program's session asks nobody, so it refuses one not yet approved.
- `[events]`: with `mode = "record"`, the session's events go to `logs/events.jsonl` in its
  directory under `session-root`.
- `[models.<name>]`, `[providers.<name>]` and `default-model`: what an agent class the program
  constructs runs on -- its `model=`, else `default-model`.
- The top-level `children-max`, `model-concurrency-max`, `requests-max`, `token-budget`,
  `model-request-limit`, `model-request-warnings`, `subagent-depth-max`, `tool-call-max`,
  `tool-result-max`, `retry-budget-secs`, `mcp-call-timeout-secs`, `mcp-connect-budget-secs`
  and `service-result-max-bytes`.
- `[images.<name>.mcp]`, the `[sidecars.<sc>]` blocks they name, and the image's
  `org.outrig.mcp` label under `[repo] env-allow`: each server starts with the session as a
  service, as for `outrig run-new` (see
  [MCP Servers](../concepts/mcp-servers.md#in-a-session-mcp-services)), beside those the program
  declares with `outrig.Session(mcp=...)`.
- `[host]`: the program's own grace and the Python its sessions' factory bindings use.

These do not:

- `[workspace]` and `[[workspace.mounts]]` are not mounted. `outrig.config()` shows them, and a
  program that wants them passes them to `outrig.Session(mounts=...)`.
- `[agents.<name>]`, `default-agent` and an agent's `preamble` select nothing for an agent class:
  its docstring is its instructions, and its model is `model=` or `default-model`.

### Owner-constructed roots

A Rust owner uses `SessionBuilder::new(config, None, None).no_primary()` and constructs a class
with `ConstructSpec`. A root's model is the explicit model or alias passed to that spec, resolved
through `[models.<name>]` and `[providers.<name>]`. Alias `selection = "head"` or `"sticky"`
applies to it. Its instructions come from the class and its contributions, not an agent's
preamble. The builder does not implicitly select `default-agent`; a profile explicitly passed
to the builder still supplies session limits, even with `no_primary()`.

Unlike a Python host program's `mounts=`, an ordinary Rust builder uses the configuration's
workspace and mounts, unless the owner supplies a `LaunchSpec` with `container`. Passing an agent
name to the builder can still select the container image and the session-limit overrides even
with `no_primary`; it does not select the constructed root's class or model. See
[Embedding OutRig](https://tgockel.github.io/outrig/usage/embedding.html).

For a root created this way:

- **Session resources apply:** `default-image`, `[images.<name>]`, `[workspace]`, `[network]`,
  `[bindings.<name>]`, `[host] python` for factory bindings, global `[mcp.<name>]`, image MCP
  entries and their sidecars. Builder values
  can replace the container or add declarations. Repository approval and `[repo] env-allow`
  rules remain in force; the program is responsible for supplying an approver when needed.
- **Session limits are agent-first:** for `children-max`, `model-concurrency-max`, `requests-max`,
  `subagent-depth-max`, `token-budget`, `model-request-limit` and `model-request-warnings`, a
  profile explicitly named on the builder overrides the top level, then defaults apply. With
  `None` as the builder's agent, only the top level and defaults apply. `ConstructSpec` can
  override the model-request limit and warning thresholds again for its root. For example, a
  top-level limit of `40` and a named agent's limit of `400` give the root `400` unless its spec
  overrides it. That agent's `token-budget` also governs the session's shared ledger.
- **Root model resolution is separate:** it uses `ConstructSpec`'s model, without the builder's
  agent profile. Top-level `tool-call-max` and `tool-result-max` apply to that resolution, as do
  model/provider settings and the service/MCP bounds below.
- **Owner policy is explicit:** `[events]` configures CLI recording; a Rust owner subscribes and
  calls `record_events()` when it wants a file. `[continuation]` supplies the CLI's cadence; a
  Rust owner explicitly calls `save_cadence` and supplies storage. Cadence is checked on
  completed primary rounds, not a timer that drives an otherwise idle root.
- **Not root instructions or model settings:** an agent's `preamble`, `model`, `temperature` and
  `max-tokens` do not configure the constructed root's model request. This does not exclude the
  session-limit overrides above. `default-model` remains a fallback for host-program classes,
  not a replacement for `ConstructSpec`'s explicit model.

### Owner API declarations, not TOML keys

There are no `[application]`, `[facilities]`, `[services]` or `[channels]` tables in `Config`.
These are values the trusted owner supplies before construction, not repository-selected host
implementations:

- **Application code:** Rust `SessionBuilder::application(ApplicationSpec)`; Python
  `outrig.Session(application=outrig.Application(...))`.
- **Facilities:** a constructor's `facilities=` dict, or Rust `Argument::Facilities` naming
  `Facility::binding`, `service` and `channel`. It controls the agent's view, not its grant.
  Python host-program instances still refuse `facilities=`.
- **Services:** Rust `SessionBuilder::serve` and `service_policy`; the shared config bound is
  `service-result-max-bytes`. Bindings use `[bindings.<name>]` or the owner's `bind`/`inject`.
- **External channels:** Rust `SessionBuilder::channel(ChannelDefinition, backend)` supplies
  contracts, kind, bound, wake policy and backend call timeout. No config table or Python-host
  backend registration is implemented.
- **MCP:** config uses global `[mcp.<name>]` or `[images.<name>.mcp]`, with sidecars and per-server
  transport options. Rust also has `mcp`, `mcp_policy` and `mcp_identity`; Python has `mcp=` and
  `mcp_identity=`. `mcp-call-timeout-secs`, `mcp-connect-budget-secs` and
  `service-result-max-bytes` are config bounds, not arbitrary service declarations.
- **Continuation:** `[continuation] rounds` and `minutes` are the only cadence keys. Storage,
  designation, save/sleep options and resume reconciliation are owner/runtime APIs; the CLI
  supplies its directory adapter and `--resume`. There is no config key granting a saved host
  path or capturing every workspace file.

## `[repo]`

Global config only. `[repo]` says what a repo may take from your machine, through its config or
through the labels of the images it builds or names. Today that is one key, `env-allow`:

```toml
[repo]
env-allow = ["GITHUB_TOKEN", "HTTPS_PROXY"]    # optional; default: none
```

A `${VAR}` reference in a repo config's `build-args` or in an MCP server's `env` is resolved from
the host environment, and the value goes to code the repo controls: a build of its own
Dockerfile, or a server command it chose. The repo config sits inside the read-write workspace,
so it may be committed hostile, or edited by the agent for the next session. A repo config file
may therefore name only the variables `env-allow` lists, and the list is empty by default:

- **A reference to a variable that is not listed is refused when the config loads** -- by
  `outrig run`, `outrig run-new`, `outrig mcp`, and `outrig build` alike, before anything is
  built or started, and before the variable is read. The error names the image, the build-arg or
  the server and its `env` key, the variable, and the file that declared it, and says to list the
  variable here.
- **A literal needs no entry.** Neither does anything you wrote or typed yourself: `--env` values
  on the command line, and the `build-args` and `env` of images declared in the global config,
  which may reference any variable.
- **Every image a repo config file declares is checked**, used or not, because loading does not
  know which one a session will select. A `--config` file is a repo config for this rule, so a
  profile of your own loaded that way needs its variables listed here too.
- **An image's label is held to it too.** The `org.outrig.mcp` label is not a config file, but it
  is text the image's author wrote -- a Dockerfile in the repo, which the agent can edit, or an
  image the repo names -- and a `${VAR}` in a server's `env` there is resolved from your
  environment just the same. Once the label has merged in, a reference to a variable that is not
  listed is refused when the session starts, by `outrig run`, `outrig mcp`, and
  `outrig mcp show-merged` alike. The error names the server, the `env` key, the variable, and
  the image, and it comes before any sidecar starts or any server runs, so the variable is never
  read. This covers the primary image's label and each named sidecar's, whoever named the image:
  your global config and `--image` too. A server your config declares by name replaces the
  label's entry whole and follows the rules above instead. An image of your own that references
  a variable -- an `outrig image build` image whose `image.toml` has `${DB_TOKEN}` -- needs it
  listed here to start. `outrig image build` itself is not held: it runs the servers of a
  directory you chose.
- **One list covers all of these places** -- build-args, MCP `env`, and a label's `env` -- and
  applies to every repo this machine runs. An entry is an exact variable name,
  `^[A-Z_][A-Z0-9_]*$` as in a `${VAR}` reference. There are no patterns.

**A variable on the list is the repo's to route.** The repo decides which build-arg or server
environment receives it, in its config or in a label it controls, and the Dockerfile `RUN` step
or MCP server that gets it can do anything the container may with it: print it, write it into the
workspace, or send it wherever the session's [network policy](#network) lets traffic out. A
build-arg is also recorded in the image's history (`podman history --no-trunc`). List a variable
only if you would hand it to everyone who can change that repo's config or the images it builds
or names, the agent included.

A repo config may not declare `env-allow`, even as an empty list, any more than it may set
`session-root` or the `[network]` policy keys: it would be answering for itself. The load
rejects the file and names the key.

The global config is read leniently (see [What a load sets aside](#what-a-load-sets-aside)), so
an `env-allow` that is misspelled, is not a list, or holds an entry that is not a variable name
is set aside with a warning instead of stopping every repo on the machine. That leaves the list
empty and every reference refused, an image label's included: a mistake here narrows what a repo
may read and never widens it. The warning is printed before the refusal it causes.

## `[providers.<name>]`

A provider tells outrig how to reach a model: an endpoint that speaks a known wire format. Every
style carries an `api-key`, which names a variable in the operator's environment, so providers
belong to the global config: a repo config that declares one is rejected at load, whatever name
it uses, and its models name the global config's providers. The accepted `style` values are
`"chat-completions"`, `"responses"`, and `"messages"`. Which other fields are valid depends on
`style`. `"openai"`, the 0.2.x spelling of `"chat-completions"`, and `"anthropic"`, the earlier
spelling of `"messages"`, are still read as their replacements, each with a warning that names
the new value; a later release will remove both. A provider's `style` is the
default for the models on it, and a model can set its own: see
[Remote-provider models](#remote-provider-models).

A local model is an ordinary `style = "chat-completions"` provider pointed at a server on
`localhost` (Ollama, vLLM, `llama.cpp`) -- see
[Local models](https://tgockel.github.io/outrig/concepts/llm-providers.html#local-models).
The in-process `style = "mistralrs"` was removed in 0.3. A global config that still declares one
loads with that provider [set aside](#what-a-load-sets-aside) and a warning, and any other file
that declares one is refused.

### `style = "chat-completions"`

```toml
[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"

[providers.local-ollama]
style    = "chat-completions"
base-url = "http://localhost:11434/v1"
api-key  = "${OLLAMA_API_KEY}"
```

| Key                    | Type         | Required | Default | Description                      |
|------------------------|--------------|----------|---------|----------------------------------|
| `style`                | string       | yes      | --      | Always `"chat-completions"`.     |
| `base-url`             | string (URL) | yes      | --      | HTTPS endpoint for the provider. |
| `api-key`              | string       | yes      | --      | Env-var reference, see below.    |
| `request-timeout-secs` | integer      | no       | `600`   | HTTP timeout for LLM calls.      |
| `retry-budget-secs`    | integer      | no       | `600`   | Transient-retry budget, seconds. |
| `role-alternation`     | string       | no       | --      | Strict alternation, see below.   |

`request-timeout-secs` bounds each individual attempt, and defaults high enough not to cut
off long reasoning completions. It must be between `1` and `3600` seconds; `0` is rejected,
because it is an *immediate* timeout rather than a disabled one and every request would fail
before it could be answered. `retry-budget-secs` bounds *all* the attempts together: an
LLM request that fails transiently is retried until it succeeds or the budget runs out, then
ends the round without ending the session. Which failures count as transient, how the wait is
chosen, and how `Retry-After` is honored are described in
[LLM providers](https://tgockel.github.io/outrig/concepts/llm-providers.html#transient-failures);
this page is
the reference for the keys themselves.

Two things about the budget that belong here, because they are about the keys:

- It is **wall clock from the first attempt**, including time each attempt spends in flight,
  not only time spent sleeping. That matters when it is set near `request-timeout-secs`: one
  attempt that runs the timeout out spends the whole budget and buys no retries. It does not
  matter for a rate limit, which comes back in milliseconds.
- `0` disables retries -- the first failure is final. Useful for scripted runs that would
  rather fail fast than wait.
- It is not the only bound on a call that never reaches the endpoint. While no attempt has
  got bytes back -- a refused connection, an unresolvable host, a TLS mismatch -- the loop
  stops after 30 seconds instead, on the reasoning that a wrong address does not come right
  in ten minutes. Getting connected is separately capped at ten seconds per attempt, so a
  host that drops packets rather than refusing them cannot hold an attempt open for the
  whole `request-timeout-secs` first. Both are fixed and have no key; the loop takes
  whichever of the two budgets is shorter, so setting this one below it, or to `0`, still
  wins -- for the *retrying*. Neither budget cancels an attempt already in flight, so a
  value below ten seconds does not shorten the connection cap, and an unreachable address
  is settled in about 30 seconds rather than exactly 30. Neither bounds the wait for a
  response once connected -- that is `request-timeout-secs`, and it is why that default is
  high.
- It is not the only bound on the second retry layer. A provider that answers with a body
  outrig cannot use gets at most two retries whatever the budget says, because such a
  response comes back immediately and the budget alone would spend itself on dozens of them.
  `0` still switches that layer off along with everything else.

`role-alternation` says whether the provider requires the user's and the model's turns to
alternate in every request. Unset, or `"relaxed"`, is a provider that merges or accepts two
messages of one role in a row, which OpenAI's API and Anthropic's both do. `"strict"` is one that
refuses them -- a Bedrock-backed Claude behind an OpenAI-compatible gateway is known to -- and
makes `outrig run-new` send it a conversation that alternates by construction. The conversation
`run-new` sends is a part of the whole, and a cut can put one role after itself: a turn brought
back without the rest of its round opens on the model's call right after the model's own reply,
and a round that ended on tool results is followed by the next round's opening. With `"strict"`,
the first is left out, and the second is left out whole once the next round opens, since each of
its turns ends on results. What is left out stays in `runtime.history`, the line that opens a
round counts it, and the event log names it. When a provider refuses a call that carried such a
pair, the error says to set this key. It configures nothing on the provider's side, and `run`,
which sends whole rounds, ignores it. See
[`outrig run-new`](https://tgockel.github.io/outrig/reference/cli.html#outrig-run-new) for
what a shortened conversation looks like to a provider.

### `style = "responses"`

OpenAI's Responses API: requests go to `{base-url}/responses` and authenticate with a bearer
token. OpenAI recommends it for new projects and some of its models need it to call tools;
Ollama (0.13.3 and later) and LM Studio (0.3.29 and later) serve it at `/v1/responses` too.
`base-url` follows the `chat-completions` convention, `https://api.openai.com/v1`: outrig
appends `/responses`.

```toml
[providers.openai-responses]
style    = "responses"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"
```

| Key                    | Type         | Required | Default | Description                      |
|------------------------|--------------|----------|---------|----------------------------------|
| `style`                | string       | yes      | --      | Always `"responses"`.            |
| `base-url`             | string (URL) | yes      | --      | HTTPS endpoint for the provider. |
| `api-key`              | string       | yes      | --      | Env-var reference, see below.    |
| `request-timeout-secs` | integer      | no       | `600`   | HTTP timeout for LLM calls.      |
| `retry-budget-secs`    | integer      | no       | `600`   | Transient-retry budget, seconds. |
| `role-alternation`     | string       | no       | --      | Strict alternation, see below.   |

Timeout, transient-retry, and `role-alternation` behavior match `style = "chat-completions"`
exactly. Every call sends the whole conversation, cut to the model's allowance, and `store:
false`: OpenAI keeps nothing, and outrig never sets `previous_response_id` or `conversation`.
The system prompt goes in `instructions`. The ceiling a call carries is sent as
`max_output_tokens`. A reasoning item in a reply goes back, with its `encrypted_content`, to the
model row that wrote it; one a call would carry to any other row is left out. Hosted tools
(web search, file search, code interpreter, remote MCP) are not used.

### `style = "messages"`

Anthropic's native Messages API: requests go to `{base-url}/v1/messages` and authenticate
with the `x-api-key` header. Use this to reach Claude directly. Reaching Claude through an
OpenAI-compatible bridge (OpenRouter and friends) is a `style = "chat-completions"` provider pointed
at that bridge instead -- both work, and they are different rows.

```toml
[providers.anthropic]
style    = "messages"
base-url = "https://api.anthropic.com"
api-key  = "${ANTHROPIC_API_KEY}"
```

| Key                    | Type         | Required | Default | Description                         |
|------------------------|--------------|----------|---------|-------------------------------------|
| `style`                | string       | yes      | --      | Must be `"messages"` for this row.  |
| `base-url`             | string (URL) | yes      | --      | HTTPS endpoint for the provider.    |
| `api-key`              | string       | yes      | --      | Env-var reference, see below.       |
| `request-timeout-secs` | integer      | no       | `600`   | HTTP timeout for LLM calls.         |
| `retry-budget-secs`    | integer      | no       | `600`   | Transient-retry budget, seconds.    |
| `role-alternation`     | string       | no       | --      | Strict alternation, see below.      |

`base-url` is the API root, without the `/v1/messages` path -- outrig appends that. A
trailing `/v1`, `/messages`, or `/v1/messages` is trimmed if you write one anyway, so
`https://api.anthropic.com` and `https://api.anthropic.com/v1` behave identically. That is what
lets a gateway's `base-url`, written with the `/v1` that `chat-completions` needs, serve a model
of either style. Timeout, transient-retry, and `role-alternation` behavior match
`style = "chat-completions"` exactly.

Anthropic requires an output-token ceiling on every request. outrig knows one for the model
identifiers it recognizes; any other identifier needs `max-tokens` on the model or the
agent, or the first model call fails saying so. See
[anthropic models](#anthropic-models).

### `api-key` syntax

`api-key` **must** use the env-var-substitution form `"${VAR_NAME}"` -- exactly that, nothing
else. outrig refuses any other value, including a plain string that happens to look like an API
key. This keeps actual key material out of config files unconditionally:

```toml
api-key = "${OPENAI_API_KEY}"   # OK -- outrig reads $OPENAI_API_KEY at run time
api-key = "sk-..."              # ERROR -- looks like a literal key, refused
api-key = "$OPENAI_API_KEY"     # ERROR -- braces required
api-key = "OPENAI_API_KEY"      # ERROR -- ${...} required
```

The variable name must match `^[A-Z_][A-Z0-9_]*$`. If the named environment variable is unset
when outrig needs the key, outrig fails with a pointed error.

A provider that carries an `api-key` is accepted only from the global config (or the file named
by `--global-config`). The reference is resolved on the host, and the provider's `base-url`
says where the host process sends the result; a repo config that could pair the two would
decide where the operator's secret goes. `outrig run`, `outrig mcp`, and `outrig build` all
refuse a repo config -- `.agents/outrig/config.toml` or a `--config` file -- that declares one,
naming the provider and the variable. A repo config's model may still name a global provider,
and set its own `style`: whatever the style, the key goes only to that provider's `base-url`.
No request to a provider follows a redirect, so the key reaches no other address: a call
answered with one fails, as it does on any status that is not a success.

See [Concepts -> LLM Providers](https://tgockel.github.io/outrig/concepts/llm-providers.html).

## `[models.<name>]`

A model entry has two shapes, and sets exactly one of them:

- **A provider shape** -- `provider` plus the `identifier` that provider's API knows the
  model by.
- **An alias shape** -- `alias`, naming one or more other models. No provider-shape field
  is allowed alongside it.

### Alias models

An `alias` gives one name to another model, or to an ordered set of provider-equivalent
ones.

```toml
# One name for one model. Repoint this line and every agent naming `opus`
# follows, with no other edit.
[models.opus]
alias = "opus-5"

# One name for a set of equivalents, in preference order.
[models.smart]
alias = ["opus-5-bedrock", "opus-5-anthropic", "opus-5-azure"]

# Aliases may name aliases. This flattens to opus-5-bedrock,
# opus-5-anthropic, opus-5-azure, haiku-5.
[models.default]
alias = ["smart", "haiku-5"]

# Calls stay on the member that last answered.
[models.steady]
alias     = ["opus-5-bedrock", "opus-5-anthropic"]
selection = "sticky"
strikes   = 2
```

| Key         | Type    | Required | Default | Description                                         |
|-------------|---------|----------|---------|-----------------------------------------------------|
| `alias`     | str/arr | yes      | --      | Other model names, in preference order.             |
| `selection` | str     | no       | `head`  | Where each call starts: `head` or `sticky`.         |
| `strikes`   | int     | no       | 1       | `sticky` only: rate limits in a row before a move.  |

An alias **is** a model. It lives in the same table, and every place that accepts a model
name accepts it unchanged: `--model`, `default-model`, `[agents.<name>].model`, and the
`outrig__subagent` tool's `model` argument.

An alias resolves by flattening depth-first in config order, keeping the first occurrence
of a repeated name. OutRig then picks the **first candidate this build could actually
reach**: its provider exists, its style is one this build has a client for, and its
`api-key` variable is set and non-empty. That is what lets one committed config serve a
laptop with `ANTHROPIC_API_KEY` and a CI runner with a Bedrock role.

Selection happens once, when the session starts, and answers *"am I configured for
this"* -- **not** *"is this endpoint up"*. An alias with no reachable candidate fails the
session, naming each candidate and why it was skipped.

The order is a runtime fallback as well. A model call that fails against one candidate --
after that endpoint's own retries are spent, or immediately on a failure no retry fixes,
such as a `401` -- moves to the next, and prints that it did. Where the next call starts is
the alias's `selection`:

- `head`, the default: every call starts again at the head of the list, so one rate-limit
  window does not demote the preferred vendor for the rest of the session.
- `sticky`: in `outrig run-new`, an agent's calls start at the member that last answered one.
  A call moves on only for a failure another member may not share -- a server error, a refused
  or dropped connection, a timeout, a `200` with no usable reply, a call too large for the
  member's window, or a `429` that outlasted the retry budget on `strikes` calls in a row --
  and the member that answers it is where the agent's calls start from then on. A refused key
  (`401`, `403`), a reply the provider ended for its content, and any other failure end the
  call on that member instead, so a broken key is reported rather than hidden behind the next
  member. A call that reaches the last member goes on from the head, so none is skipped, and
  nothing else moves calls back toward the head. A call passed over for its size leaves where
  calls start as it was.

Under `sticky`, each move is a `model.selection.moved` event. An exported conversation saves
the member by name, and an agent attached to it on a sticky alias starts there, wherever the
member now stands in the order -- or at the head, when no member has that name. A child agent
launched on its parent's alias starts where its parent's calls start, and moves on its own
after. `outrig run` ignores the key, starting every call at the head, and says so at startup.

The whole chain is bounded by one `retry-budget-secs` rather than one per candidate, and
the value used is the one on the **first selectable candidate's** provider -- a
`retry-budget-secs` set on any later candidate's provider is not consulted, under `sticky`
as under `head`. So a `0` there disables retries for the whole chain, and reordering an
alias can change which budget governs it.

When every candidate has failed the report names each one's reason, and what ends depends
on why. If at least one failed recoverably -- a rate limit, an unusable response -- `outrig run`'s
**turn** ends, keeping any tool calls it had already run, and can be continued, or sent
again if it failed on its first call. If every one was terminal, such as a `401` at each
vendor, the **session** ends, exactly as that failure ends it for a single model: no resend
can satisfy credentials that are refused everywhere. `outrig run-new` ends the round either
way, and its session goes on.

A single-target alias is pure renaming, so it keeps its target's own errors -- an unset key
still names the variable rather than becoming one line of a list.

Two spelling notes. `alias = "opus-5"` and `alias = ["opus-5"]` are the same config; a
round-trip through OutRig rewrites the first as the second. And an OutRig older than this
feature refused every key it did not know, so it
rejects a config using `alias` outright rather than degrading -- worth knowing before putting
one in a shared repo config.

### Remote-provider models

Models on a remote provider -- `style = "chat-completions"`, `style = "responses"`, or
`style = "messages"` -- name their model with an `identifier`.

```toml
[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"

[models.smart]
provider   = "openai"
identifier = "gpt-4o"
```

| Key              | Type    | Required | Default | Description                               |
|------------------|---------|----------|---------|-------------------------------------------|
| `provider`       | string  | yes\*    | --      | Name of an entry in `[providers.<name>]`. |
| `identifier`     | string  | yes      | --      | Model id passed to the provider API.      |
| `style`          | string  | no       | --      | Overrides the provider's `style`.         |
| `max-tokens`     | integer | no       | --      | Output-token ceiling per call, see below. |
| `context-window` | integer | no       | --      | The model's whole window in tokens.       |

\* Required unless the entry sets `alias` instead, which forbids every field in this table
-- `style`, `max-tokens` and `context-window` included.

`style` is the API a model is called with, in place of its provider's: `"chat-completions"`,
`"responses"`, or `"messages"`, the values a provider's takes. The deprecated `"anthropic"` is
read here too, as `"messages"`, with a warning; the deprecated `"openai"` is a provider's
spelling only, and a model refuses it. Unset, the model is called with its provider's
`style`. The request still goes to the provider's `base-url` with its `api-key`, under its
`request-timeout-secs`, `retry-budget-secs`, and `role-alternation`; the path, the auth header,
and the wire format follow the model's style. So one endpoint that serves two APIs is one
provider:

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

Every rule below that depends on a style -- the ceiling an Anthropic request must carry, where
the provider is asked for a window -- follows the style the model is called with. A repo
config's model may set `style` on a global provider: the key still goes only to that provider's
`base-url`.

`max-tokens` on a model is the fallback for every agent that uses it;
`[agents.<name>].max-tokens` wins where it is set. Leaving both unset lets the provider
decide -- which is fine for OpenAI-compatible endpoints, and is what the next section is
about for Anthropic. A value must be at least 1: `0` leaves no room to answer and is refused at
load, on a model and on an agent alike.

Note the spelling. In config it is `max-tokens`, like every other key; `max_tokens` is an
unknown key, ignored with a warning. The underscored form is what the provider API calls it, so
it is what appears in a raw error coming back from one.

`context-window` is the model's whole context window in tokens -- a request and its reply
together -- as the provider publishes it. It configures nothing on the provider's side; it tells
`outrig run-new` how much one model call can carry. Each call sets aside the reply's ceiling
(`max-tokens`, or the lower one the provider holds it to) and carries the system prompt and as
much of the conversation as fits in the rest. What fits is estimated before the call, and the
estimate is scaled by what the model's provider has reported for the requests it has answered, so
one that counts more tokens than the estimate does is held to less. The first call to a model is
held to the estimate alone. If the scale would refuse a call's prompt that the estimate alone admits
-- a very large system prompt in a window that held it by a small margin -- the reply gives way: the
ceiling the call sends is lowered to what the request leaves, never below 1,024 tokens, so the call
is made and its answer corrects the scale.
Unset, `run-new` asks the model's provider for it, once a session, as the session starts, and
holds each call to the window it reports. The question is one `GET` against the provider's
`base-url`, with the provider's own key, that is not retried and is given 10 seconds, at the
route of the style the model is called with:

- `style = "messages"`: `{base-url}/v1/models/{identifier}`, and its `max_input_tokens`.
- `style = "chat-completions"` or `style = "responses"`: `{base-url}/model/info`, which a LiteLLM
  proxy answers, and the `model_info.max_input_tokens` of the entry whose `model_name` is the
  `identifier` -- the smallest, when a proxy lists the name once for each deployment behind it.
  A server without the route does not answer it.

A row that sets `context-window` is not asked. An alias's models, and the children an agent
launches, are asked about the same way, and a model is asked about once however many agents run
on it. When the provider answers with no window -- a `404`, a refusal, a redirect (which is not
followed, so the key goes only to the provider), a page that is not JSON, a field that is `null`, no
answer in time -- `run-new` assumes a 128,000-token window and warns once at startup, naming why
the provider gave none; the session starts all the same. Either way it
sets aside at most a quarter of the window for the reply, which a reported window does not
change, and it never infers a window from `identifier`. An assumed window sends a model with a
larger one less than it could take until its row says so, and a model with a smaller one can
still refuse a request as too long. Each `model.call` event says which it was in
`budget.window_source`. A `max-tokens` at or above `context-window` is
refused when the session starts. Under an alias each model is held to its own window: a call
that moves to the next model is sent what fits that model's. `outrig run` ignores the key, and
says so at startup: one line naming the models that set it, which only `outrig run-new` reads.

#### anthropic models

```toml
[models.sonnet]
provider   = "anthropic"
identifier = "claude-sonnet-4-6"

[models.older]
provider   = "anthropic"
identifier = "claude-3-5-sonnet-20241022"
max-tokens = 8192
```

The Messages API rejects a request with no `max_tokens`, so outrig has to send one. Three
tiers decide which, highest priority first:

1. `[agents.<name>].max-tokens`, then `[models.<name>].max-tokens`.
2. The published ceiling for a Claude identifier outrig recognizes, from rig's model catalog:
   128000 for `claude-sonnet-4-6`, `claude-opus-4-6` and every later family; 64000 for
   `claude-sonnet-4` and `4-5`, `claude-opus-4-5`, and `claude-haiku-4-5`; 32000 for
   `claude-opus-4` and `4-1`.
3. Otherwise a fallback of **32768**, announced once on stderr:

   ```text
   [outrig] claude-3-5-sonnet-20241022 has no published output-token ceiling in this
            build, so turns are capped at 32768. Set [models.older].max-tokens (or
            [agents.coding].max-tokens) to choose your own.
   ```

Tier 2 is also a cap, not only a default: a tier-1 value *above* the published ceiling is
lowered to it. The API refuses an over-ceiling request outright, so the whole model call fails
rather than being cut short, and the published number is the only one that runs. This
applies where outrig recognizes the identifier; for one it does not, there is no ceiling to
cap against and the configured value travels whole.

Tier 3 is a floor under the failure, not a recommendation -- prefer setting the ceiling
yourself, as `[models.older]` does above. The recognized set in tier 2 is whatever the
pinned rig release knows, so an identifier newer than that release lands in tier 3 even
though it is current -- and, for the same reason, is not capped.

32768 is chosen to fail in the direction you can see. A model whose real limit is *lower*
-- the 3.x families cap at 8192 or 4096 -- rejects the request outright, naming its own
limit, and one config line fixes it. A ceiling set too low instead cuts replies off
mid-sentence with nothing logged, which is much harder to recognize as a config problem.
`outrig config init` and `outrig init` prompt for `max-tokens` after each model's identifier,
for every provider style. Messages (Anthropic) models default to `128000`; other styles default
to blank, leaving the key unset so the provider chooses its ceiling. Enter `-` to omit the key
for any style. The walks do not ask for an agent-level override.

## `[agents.<name>]`

An agent is the runnable unit: a model plus a system prompt, optionally bound to an image-config
so `outrig run --agent <name>` knows which sandbox to use.

The whole table is optional. A run that names no agent behaves as an entry with no keys set:
no preamble, no image hint, every limit from the top level. Declare agents when you want a
preamble or a per-agent knob; skip them to run a model against a sandbox and nothing more.

```toml
[agents.coding]
# model omitted -> falls back to top-level default-model
image = "coding"
preamble  = "You are a careful coding assistant. Repo is at /workspace."
temperature = 0.2
max-tokens  = 4096
tool-call-max = 300
tool-result-max = 1048576

[agents.review]
model    = "smart"        # explicit override of default-model
preamble = "You are a meticulous code reviewer..."
```

- `model` (string, optional, default: `default-model`): name of an entry in
  `[models.<name>]`.
- `preamble` (string, optional, default: none): system prompt for this agent. If it is
  omitted, requests carry no system prompt.
- `repo-instructions` (string, optional, default: `"agents-md"`): whether the system prompt also
  carries the repository's own instructions for agents, after `preamble`. `"agents-md"` loads
  `AGENTS.md` at the workspace's root or else `.agents/AGENTS.md`, whichever exists first, and
  adds nothing for a workspace with neither. `"none"` leaves the repository's files out.
  `run-new` reads the file inside the container, at the workspace's container path, once as the
  session starts, so the prompt carries what the agent would see by reading the file itself.
  It carries the first 32,768 bytes, cut on a character boundary, and when the file is longer
  it ends with a note naming the file and its size. The text counts against every call's
  context window, so set `"none"` for an agent whose model has little room. A file with
  nothing in it is passed over for the next place; one that is not UTF-8 or cannot be read
  loads nothing, and a warning on the host says so. A child agent is never given the file: its
  parent writes its prompt. `outrig run` ignores the key and says so at startup.
- `image` (string, optional, default: `default-image`): default image-config
  to launch.
- `temperature` (float, optional, default: provider default): sampling temperature.
- `max-tokens` (integer, at least 1, optional, default: the model's `max-tokens`, else the
  provider default): output token max per model call. Worth setting in one place or the other for an
  Anthropic model whose identifier outrig does not recognize, which otherwise runs on a
  fallback ceiling -- see [anthropic models](#anthropic-models).
- `tool-call-max` (integer, optional, default: top-level value or `50`): tool calls per round.
- `tool-result-max` (integer, optional, default: top-level value or `262144`): bytes per result.
- `subagents` (bool, optional, default: `true`): whether this agent may launch subagents. When
  `false`, the `outrig__` subagent tools are not registered at all, so the agent's tool list and
  context cost are unchanged from a build without the feature.
- `subagent-depth-max` (integer, optional, default: top-level value or `3`): how deeply this
  agent's subagents may nest. See the top-level `subagent-depth-max`.
- `subagent-width-max` (integer, optional, default: top-level value or `8`): how many live
  subagents this agent may launch. See the top-level `subagent-width-max`.
- `children-max`, `model-concurrency-max`, `requests-max`, `token-budget`, `model-request-limit`
  (integers, optional, default: the top-level value) and `model-request-warnings` (array of
  integers, optional, default: the top-level value): the limits a `run-new` session this agent
  runs is held to. See the top-level keys.

If `model` is omitted, outrig falls back to the top-level `default-model`; an error if neither is
set, except `outrig run --model <name>` may supply the selected agent's model for that run. When
`outrig run --agent <a>` runs, the chosen image-config is `--image` if given, otherwise
`agents.<a>.image` if set, otherwise `default-image`, otherwise outrig's
[built-in default](#the-built-in-default-image-config). A run with no agent drops the middle
rung: `--image` if given, otherwise `default-image`, otherwise the built-in.
`tool-call-max` is per round -- `outrig run`'s turn -- not per session; each new prompt starts a
fresh count.
`tool-result-max` is per result and applies equally to successful MCP results and MCP error
messages. It also caps what `outrig__get_result` hands back from a subagent.

`subagents` is on by default. A subagent shares this agent's container, MCP tools and limits, but
not its preamble or context, and may name a different `[models.<name>]` at launch -- see
[Concepts -> Subagents](../concepts/subagents.md). Turn it off for agents that should stay
single-threaded, or to save the context the five tool schemas occupy. A subagent may itself
launch subagents up to `subagent-depth-max`; each launching agent only sees the subagents it
launched.

## `[workspace]`

```toml
[workspace]
host-path      = "."
container-path = "/workspace"

[[workspace.mounts]]
host-path      = "../shared-docs"
container-path = "/resources/shared-docs"

[[workspace.mounts]]
host-path      = "/var/tmp/outrig-cache"
container-path = "/resources/cache"
access         = "read-write"
```

- `host-path` (path, optional, default: `"."`): primary workspace host path, an
  existing directory. A relative value resolves against the directory of the
  file that declared it -- see [path resolution](#path-resolution).
- `container-path` (path, optional, default: `"/workspace"`): where the primary
  workspace is mounted in the container, an absolute path other than `/`. In a session with a
  [binding](#bindingsname), the workspace is mounted at its host path instead, and a declared
  `container-path` must be that path.
- `workspace.mounts` (array, optional, default: `[]`): extra directory bind-mounts.
- `mounts[*].host-path` (path, required): host directory to mount. Relative paths
  resolve against the directory of the file that declared the entry -- see
  [path resolution](#path-resolution). Global and repo mounts are concatenated,
  so one list can hold entries with different base directories.
- `mounts[*].container-path` (path, optional, default: the resolved `host-path`): absolute
  in-container mount point. Left unset, the directory appears in the container where it is on
  the host. In a session with a [binding](#bindingsname) it must be left unset or be that
  path.
- `mounts[*].access` (string, optional, default: `"read-only"`): either
  `"read-only"` or `"read-write"`.

No path here may contain `:`, which is how podman separates the fields of a bind mount -- see
[Validation rules](#validation-rules).

A repo config may not declare a `host-path` (primary, extra, or sidecar mount) that covers your home
directory or one above it, or -- read-write -- the global config file, its directory, or a
directory its path passes through (a symlink or missing component there could be swapped to
redirect it): the repo config sits inside the workspace, so an agent could otherwise rewrite the
global config for the next session. Declare such a mount in the global config if you mean it. A
workspace no config declares is held to the same two rules.

Those rules compare pathnames, so they cannot see a second name for the global config: a hard link
to it inside a read-write mount, through which a write (`>>`) rewrites the file. Keep the global
config a single-link file. A session warns on stderr when its link count is above 1; it does not
search for the other names or refuse to start.

The primary workspace bind-mount is always read-write and uses `--userns=keep-id` so files
written inside the container appear with your host UID/GID. Extra mounts default to read-only;
set `access = "read-write"` only for directories the agent should be able to modify. See
[Concepts -> Workspace](../concepts/workspace.md).

## `[[workspace.resources]]` and `[resource-policy]`

The declarations and library admission contracts are available; the serving runtime is not yet
available. `run-new` and library launches currently refuse nonempty resources rather than ignore
them. `run`, `run-legacy`, and `mcp` (including `--attach`) permanently refuse them, naming the
file that declares the first slot, before any image or container work. A global declaration thus
stops those commands in every repository. A `[resource-policy]` alone stops none of them.

```toml
[[workspace.resources]]
name = "context"
container-path = "/resources/context"
sources = ["../briefs"]

[sidecars.reader]
image = "reader-image"
resources = ["context"]
```

- `name` (string, required): ASCII letter followed by ASCII letters, digits, `_` or `-`, at most
  64 characters. Names are unique session-wide, not paths.
- `container-path` (path, required): absolute, non-root, without `:`, and outside `/outrig`.
  Normalized ancestor/descendant overlaps with the workspace, static mounts or other resources
  are errors. A sidecar's resource destinations must not overlap its static mounts either.
- `sources` (array of paths, optional, default: `[]`): initial read-only directory grants, ordered
  lowest priority first. Relative resource paths resolve beside the declaring file, including
  `.agents/outrig/config.toml`; hand-built specs require an explicit absolute resolution base.
- Global and repository slots concatenate, global first. Duplicate names or destinations are
  errors, not overrides. In-memory provenance survives merging but not serialization.
- Every slot is visible in the primary. A sidecar's `resources` list defaults empty; each name
  must be declared and appear only once. It does not start the sidecar. A `view = "primary"`
  sidecar inherits the primary's resources and must not declare a list, even an empty one.

Only the global configuration may declare policy, even an empty table:

```toml
[resource-policy]
agent-roots = ["/srv/reference"]
```

`agent-roots` defaults empty. Entries must be absolute directories without `..`; the library pins
these objects before admitting agent additions. Repository policy is rejected before merge, and
image labels cannot declare resources or policy. Configured seeds and human additions are distinct
from agent grants. Agent removal applies only to agent-added grants, session-wide, not per child.
No requester field supplied by an agent can turn a request into an operator's request.

The library applies repository read-only source guards and protected-state exclusions, not just
the CLI. Session directories, mountpoint parents, logs and runtime registry paths must be outside
all container-visible host trees. Source traversal is descriptor-relative, rejects symlinks and
nested mounts, and serves only regular files and directories. Renaming a pinned source is not a
new grant to whatever replaces its old pathname. See [Dynamic read-only resources][resources]
for union, revocation and runtime integration contracts.

[resources]: https://tgockel.github.io/outrig/concepts/resources.html

## `[bindings.<name>]`

> `outrig run-new` and the library's `harness` only; `outrig run` ignores bindings.

A binding is an object a process on the host holds for the agent, presented to its Python under
`<name>`. One process holds every binding of a session: OutRig installs each binding's packages,
starts the process before the agent's interpreter, calls each factory there in order, tells the
agent each name and description, and stops the process -- with every program it started -- when
the session ends. Nothing is bound by default.

```toml
[bindings.repo]
description = "The project's Git repository, on the host, with your remotes and credentials."
requires    = ["GitPython==3.2.0"]
factory     = "git:Repo"
args        = [{ path = "." }]
serialize   = true
```

- `description` (string, required): shown to the model beside the name.
- `requires` (array of strings, optional, default: `[]`): requirement specifiers -- a name,
  extras, a version specifier, markers, never a path, a URL or a pip option -- installed with
  the embedded Python's pip into `~/.cache/outrig/bindings/<hash>/`, once per set. Only
  pure-Python wheels install by default. With `[host] python`, its pip installs compiled wheels
  too, keyed additionally by interpreter version and platform, and none of the set is mounted
  in the container.
- `factory` (string, required): the callable that builds the object, as `module:callable`.
- `args` (array, optional, default: `[]`) and `kwargs` (table, optional, default: `{}`): literal
  values passed to the factory. A table holding `path` -- `{ path = "..." }`, and nothing else
  -- is a path, which reaches the factory as an absolute host path, its `..` left for the host
  to resolve; any other string is a string. A datetime, a NaN or an infinity cannot be passed.
- `serialize` (boolean, optional, default: `false`): `true` when the library is not
  thread-safe. The binding then runs one call at a time across all its connections, every
  kernel's included.

`<name>` is the global the agent's code reaches the binding under, so it is one Python can spell
and the interpreter has not taken: ASCII letters, digits and `_`, not starting with a digit, and
not a keyword; and not `runtime`, `asyncio`, `outrig`, or a name that begins and ends with `__`.
A config that names a binding otherwise is refused at load, naming it.

The agent's Python reaches a binding under its name and uses it as its library documents:
`repo.head.commit` asks the host for `repo.head`, then for its `commit`, and gives back a value or
another such object, waiting for each answer. Each request is checked on the host, where a
private name -- one that starts with `_` -- is refused, and, with
[`[events] mode = "record"`](#events), recorded with what it asked and how it ended (see the
[event log reference](https://tgockel.github.io/outrig/reference/events.html)).

The bindings' process runs on the host, as you, in the workspace's host directory, with your
environment less every variable the config names through `${VAR}` (each `api-key`,
`build-args` value and MCP `env` value), which are OutRig's own secrets. Every binding's
library runs with that one environment. What a library does on the host is part of what its
binding grants; see `SECURITY.md`.

**A repository's binding needs your approval.** A factory is code the host runs as you at
session start, and a repository's config is content a cloned project brings and the agent can
write. So a binding declared in the repo config -- or in a `--config` file, which takes its
place -- starts only once you approve that exact declaration in that repository. `run-new`
shows it whole and asks once; the approval is remembered under
`$XDG_STATE_HOME/outrig/approved-bindings/` (or `~/.local/state/outrig/approved-bindings/`),
by a digest of the declaration and the repository's root, so any edit asks again. With no
terminal to ask on, the binding does not start, and the session runs without it. A binding in
the global config needs no approval. A repo config's MCP [`url` entry](#imagesnamemcp) is asked
about and remembered the same way.

**Same paths.** When a session has a binding, the workspace and every
[`[[workspace.mounts]]`](#workspace) entry appear in the container at their host paths, so a
path the agent writes and a path the library reads name the same file. A `container-path` that
differs is a config error. Each binding's packages are mounted read-only in the container
under `/outrig/bindings/` and put on the interpreter's import path, so the library can be
imported there too -- as a local copy, which knows nothing of the host's object -- and its
exception classes catch what a call to the binding raised. A library may need more to import:
GitPython looks for a `git` program as it is imported, which an image without one lacks, unless
`GIT_PYTHON_REFRESH=quiet` is set first.

Bindings are ordered: the global config's, then the repo config's, then those the library's
`bind` adds, by name within each. That is the order the agent is told of them in, the order
their factories are called in, and the order their packages go on the import path of the
container and of the bindings' process alike: where two bindings' packages hold different
versions of one package, both sides import the first binding's.

## `[plugins.<name>]`

A plugin table enables a binding whose recipe OutRig ships. This release ships `github` (an
empty table) and `host-exec` (requires a nonempty `allow = ["git"]` list of bare program names).
The `host-exec` binding appears to agents as `host_exec`. See
[Hosted Objects](https://tgockel.github.io/outrig/concepts/hosted-objects.html#host-execution)
for its process, output, timeout, and host authority rules.
Unknown plugin names fail at load, with the available names listed; unknown options also fail,
even in the global config. Omitting `[plugins]` enables nothing.

A plugin lowers to an ordinary [`[bindings.<name>]`](#bindingsname) declaration: its description,
pinned requirements, factory and arguments come from OutRig's registry. Its object is available
under that name and listed in `runtime.bindings`, just like a hand-written binding. Factories live
in OutRig's Python package; they need no local-path requirement.

Global and repository entries merge by name, with the repository's whole table replacing the
global one, including its source. A repository-enabled plugin needs approval of the **complete
lowered recipe** before its packages are installed or its factory runs. An unchanged recipe is
asked about once per repository; a release that changes the recipe asks again. A global entry
needs no approval. A plugin and a `[bindings.<name>]` entry of the same name are refused, as is a
collision with an embedder's `SessionBuilder::bind`.

Bindings and enabled plugins are ordered together by name within each source: global first,
repository next, then bindings given in code. They follow the same host-Python and mount rules.
Embedders can obtain a recipe with `outrig::plugins::binding(name)` and pass it to
`SessionBuilder::bind`; `outrig::plugins::names()` lists this build's plugins.

A plugin is not an extra sandbox. See
[Hosted Objects](https://tgockel.github.io/outrig/concepts/hosted-objects.html#plugins-are-bindings)
for what enabling one grants.

## `[images.<name>]`

You declare one or more image-configs. The selected one becomes the agent's environment.
Each block takes exactly one of two shapes:

### Build-from-Dockerfile (existing form)

```toml
[images.coding]
dockerfile = ".agents/outrig/images/coding/Dockerfile"
context    = ".agents/outrig/images/coding"
build-args = { NODE_VERSION = "20" }
```

For a build-from-Dockerfile image, the block name becomes the built image's repository (the
image is tagged `<name>:<content-hash>`). The content hash includes Dockerfile/context content,
resolved build args, and the OutRig labels derived from `[images.<name>.mcp]`, so MCP config
changes produce a new inspectable cache tag. Use a repo-specific, lowercase name (e.g.
`outrig-standard`, not `standard`) so `podman images` makes clear which repo it came from. The
name must be a valid container image repository component -- see the validation rules below.

- `dockerfile` (path, required\*): path to the Dockerfile, relative to the directory of the
  file that declared the block -- see [path resolution](#path-resolution). For a repo
  image-config that is the repo root; for one declared in the global config it is that file's
  own directory.
- `context` (path, required\*): path to the build context, same rule.
- `build-args` (table str->str, optional, default: `{}`): extra Dockerfile `ARG`s.
  Keys are ARG names. Values may embed `${VAR}` references among literal text, resolved
  from the host environment at `outrig build` time. A reference reaches buildah by name and
  outrig shows it only as the reference, as the
  [MCP `env` value syntax](#mcp-env-value-syntax) below describes for podman. buildah itself
  records every build-arg a `RUN` step sees, value included, in the image's history
  (`podman history --no-trunc`), so a build-arg does not keep a secret out of the image.
  In a repo config a reference may name only a variable the global config lists in
  [`[repo]`](#repo) `env-allow`; one you declare in the global config may name any.

### Use-existing-image (new form)

```toml
[images.scratch]
image-name = "docker.io/library/ubuntu:24.04"
```

- `image-name` (string, required\*): image reference passed to `podman pull` / `podman run`.
  Accepts any ref form podman supports: `name:tag`, `registry/name:tag`, `name@sha256:...`.

\* Exactly one of the two shapes must be set. Setting `image-name` alongside `dockerfile`,
`context`, or `build-args` is an error. Setting neither is also an error.

### The built-in default image-config

When nothing names an image -- no `--image`, no `agents.<n>.image`, no `default-image` --
outrig supplies one of its own rather than failing. This is what makes `outrig run` work in a
repo with no `.agents/outrig/config.toml` at all. It is ordinary config, injected into the
merged result at the bottom of the precedence order:

```toml
[images.outrig-default]
image-name = "docker.io/library/buildpack-deps:bookworm-scm"

  [images.outrig-default.mcp]
  fs    = { sidecar = "outrig-default-fs" }
  shell = { sidecar = "outrig-default-shell" }

[images.outrig-default-fs]
image-name = "docker.io/mcp/filesystem:latest"

[images.outrig-default-shell]
# Built from a Dockerfile outrig writes into your user cache directory
# (`~/.cache/outrig/builtin-images/`), never into your repo.

[sidecars.outrig-default-fs]
image = "outrig-default-fs"
view  = "primary"
args  = ["/workspace"]

[sidecars.outrig-default-shell]
image = "outrig-default-shell"
view  = "primary"
```

`buildpack-deps:bookworm-scm` is the smallest official image that carries `git`, `curl`, and
`ca-certificates` while setting no `ENTRYPOINT` and baking in no user. OutRig supplies its
own keepalive (or `sleep infinity` without the musl helper) and writes the runtime user's
`/etc/passwd` entry at start. Because both
servers run with `view = "primary"`, the commands they spawn resolve in *this* container's
filesystem, which is why the primary is the one that needs `git`.

The first run pulls two images and builds one. Each is reachable by name from `outrig build`
and from `--image`, so that cost can be paid deliberately -- one command per part:

```sh
$ outrig build --image outrig-default          # pulls buildpack-deps
$ outrig build --image outrig-default-fs       # pulls the filesystem server
$ outrig build --image outrig-default-shell    # builds the shell server
```

**Reserved names.** `outrig-default`, `outrig-default-fs`, and `outrig-default-shell` are
reserved as `[images.<name>]`; the latter two are also reserved as `[sidecars.<name>]`. Your
config wins: declare any one of them and outrig injects *none* of the built-in and says so.
Injection is all-or-nothing because a half-injected set is a broken config -- your
`[images.outrig-default]` beside outrig's `[sidecars.outrig-default-fs]` would leave that
block's `args` unreachable, which is a hard error for every command in the repo.

**Without the `outrig-enter` launcher.** `view = "primary"` needs the launcher, which outrig
builds for the `<arch>-unknown-linux-musl` target or, without that target, statically for the
build machine's own target. Only when neither build works is it missing, and then the built-in
degrades rather than failing: `fs` switches to `workspace = "rw"`, giving the same
file tools over a bind mount, and `shell` is dropped. A shell has no honest degraded form --
a bind-mounted sidecar sees none of the primary's toolchain, so it would report a different
environment than the one you have.

**Pinning the built-in.** Set `default-image = "outrig-default"` or an agent's
`image = "outrig-default"` to select it explicitly. A declared `[images.outrig-default]`
still shadows the built-in.

Notes:

- `outrig image add` writes its output under `.agents/outrig/images/<name>/`. You can
  put Dockerfiles anywhere you want by editing these paths; the `.agents/outrig/images/`
  default just keeps outrig-specific files together.
- Inner keys of `build-args` are user-defined Dockerfile `ARG` names; they're left as written
  since they map to env-var-style identifiers.
- outrig does **not** inject UID/GID build-args. Host UID/GID are mapped to the container at
  run time, not baked into the image. See
  [Concepts -> Workspace](../concepts/workspace.md#uidgid-runtime-user-mapping).

### `[images.<name>.security]`

Optional runtime security controls for the selected container:

```toml
[images.coding.security]
capability-profile = "no-net-raw"
cap-drop = ["MKNOD", "SETFCAP"]
cap-add  = ["NET_BIND_SERVICE"]
no-new-privileges = false
devices  = ["/dev/fuse"]
unmask   = ["/proc/*"]
```

- `capability-profile` (string, optional, default: `"default"`): named Linux capability
  profile. Accepted values are:
  - `"default"`: preserve podman's default capability set and emit no capability flags unless
    `cap-drop` or `cap-add` is set.
  - `"no-net-raw"`: emit `--cap-drop=NET_RAW`.
  - `"drop-all"`: emit `--cap-drop=ALL`.
- `cap-drop` (array, optional, default: `[]`): extra Linux capabilities to drop.
- `cap-add` (array, optional, default: `[]`): Linux capabilities to add after profile and
  explicit drops are rendered.
- `no-new-privileges` (bool, optional, default: `true`): emit
  `--security-opt=no-new-privileges`. Setting it to `false` restores setuid escalation inside
  the container, letting any setuid-root binary in the image be used; see
  [Containers](../concepts/containers.md#devices-and-privilege-escalation) for the tradeoff.
  A nested container runtime does **not** need this cleared -- see
  [Nested container runtimes](../concepts/containers.md#nested-container-runtimes).
- `devices` (array, optional, default: `[]`): host device nodes to pass through, emitted as
  one `--device=<entry>` per entry in declaration order. An entry is podman's own form,
  `<host-path>[:<container-path>][:<permissions>]`: a bare absolute path passes the node
  through, `<container-path>` (absolute) puts it at another name, and `<permissions>` is some of
  `r`, `w`, `m`. Rootless podman does not enforce `<permissions>` -- `:r` left the node writable
  -- so do not rely on it.
- `unmask` (array, optional, default: `[]`): paths to exclude from podman's default masking,
  emitted as one `--security-opt=unmask=<path>` per entry in declaration order. Entries are
  absolute paths with `filepath.Match` glob syntax, and reach podman verbatim -- asking for
  `/proc/*` never widens into `ALL`. The one non-path value is `ALL`, podman's "mask nothing"
  token, which must be spelled in exact uppercase and must be the list's only entry; see the
  validation rules below for why. This turns a hardening flag off; see
  [Containers](../concepts/containers.md#devices-and-privilege-escalation) for what it
  re-exposes.

Capability names may be written as `NET_RAW` or `CAP_NET_RAW`; outrig normalizes to the
podman form without the `CAP_` prefix. This section does not configure seccomp, AppArmor,
SELinux, read-only roots, mount policy, or network egress filtering.

### `[mcp.<name>]` (global only)

An operator can declare servers that join **every `run-new` session**, even when a repository
replaces the global image-config. The entry syntax is the same as
[`[images.<name>.mcp]`](#imagesnamemcp), but only `url` and sidecar placements (`image` or
`sidecar`, with an entrypoint) are allowed. `command` and `view = "primary"` are rejected at
load: a global server cannot depend on the selected primary image. A repository config's
`[mcp]` is rejected, including an empty table.

```toml
[mcp.github]
url = "https://api.githubcopilot.com/mcp/"
headers = { Authorization = "${GITHUB_MCP_AUTH}" }
```

Global entries use the operator's environment without `[repo] env-allow`, and URL entries do
not ask for approval. The selected image-config and primary image label win over a global entry
of the same name; `run-new` reports the shadowed global server at startup. A repository cannot
replace a named sidecar or image used to host a global server: doing so would pass the
operator's credentials to repository-controlled code, so the config fails to load. `outrig run`
and `outrig mcp` do not start these servers. Host-program sessions built from a loaded config use
them as well; sessions built without a config do not. If a global entrypoint and an image server
name the same sidecar, the session checks the combined host after reading the primary image label:
a label may shadow the global entry; otherwise both servers are reported as incompatible rather
than silently dropping one.

### `[images.<name>.mcp]`

Map of MCP server entries, **keyed on server name**. Each entry is one of two shapes, told
apart by type -- an array is the short form, a table the full form. A full-form entry with a
`url` is a server the host dials rather than one run in a container:

```toml
[images.coding.mcp]
# Short form -- array of strings, becomes { command = [...] }
shell = ["bash", "-lc", "exec shell-mcp-command"]

# Full form -- table with command + optional env
fs = { command = ["mcp-server-filesystem", "/workspace"] }
build = { command = ["cargo-mcp"], env = { CARGO_HOME = "/workspace/.cargo" } }
tests = { command = ["test-mcp"], call-timeout-secs = 1800 }

# Full form with a placement key -- runs in a sidecar container
lint = { command = ["mcp-lint", "--stdio"], sidecar = "tools" }
grep = { command = ["mcp-grep"], image = "ghcr.io/example/mcp-grep:1" }

# entrypoint-stdio -- no command; the container's ENTRYPOINT is the server. In a repo config,
# FETCH_TOKEN has to be listed in the global config's [repo] env-allow.
fetch = { image = "ghcr.io/example/mcp-fetch:2", env = { TOKEN = "${FETCH_TOKEN}" } }
serve = { image = "docker.io/mcp/filesystem:latest", args = ["/workspace"] }

# url -- a streamable-HTTP server the host dials. `run-new` and a host program's session start
# it, once you approve it when a repo config declares it; `outrig run` does not.
docs = { url = "https://docs.example.com/mcp", headers = { X-Token = "${DOCS_TOKEN}" } }
```

`shell-mcp-command` is a placeholder. Replace it with the shell MCP server you install in the
image, or declare any other MCP command that should run inside the container.

- `command` (array of strings, required unless using the short form or the entrypoint-stdio
  form): argv of the MCP server.
- `env` (table str->str, optional, default: `{}`): env vars set on the `podman exec`
  invocation -- or, for entrypoint-stdio servers, baked in via `podman create --env`, which
  stores them in the container's config, visible to `podman inspect` on the host. A value
  containing `${VAR}` references reaches podman by name rather than on its command line; see the
  [value syntax](#mcp-env-value-syntax). In a repo config, or in an image's `org.outrig.mcp`
  label, a reference may name only a variable the global config lists in [`[repo]`](#repo)
  `env-allow`.
- `sidecar` (string, optional): run this server in the named
  [`[sidecars.<sc>]`](#sidecarssc) container instead of the primary.
  With `command`, the server is exec-stdio in that container; *without* `command`, that
  container's ENTRYPOINT is the server (entrypoint-stdio).
- `image` (string, optional): give this server a dedicated anonymous sidecar created from this
  image ref (resolved like the sidecar `image` key). Mutually exclusive with `sidecar`. With
  `command`, the server is exec-stdio in that sidecar; *without* `command`, the image's
  ENTRYPOINT is the server (entrypoint-stdio). The container's lifetime equals the server's:
  its exit surfaces as tool errors while the session continues.
- `args` (array of strings, optional, default: `[]`): positional arguments for an
  entrypoint-stdio server, appended after the image ref on `podman create`. Requires `sidecar`
  or `image` and rejects `command`, which is already a full argv. The same key exists on
  [`[sidecars.<sc>]`](#sidecarssc); declaring it in both places for one
  container is an error rather than a merge.

  podman *appends* trailing arguments to an exec-form `ENTRYPOINT` and *replaces* `CMD`. So
  `args` is for images whose server is an `ENTRYPOINT`: for an image that puts its server in
  `CMD` instead, `args` replaces that `CMD` and the server never starts.

- `view` (string, optional, default: `"none"`): `"none"` or `"primary"`, with the meaning and
  the exclusions documented on [`[sidecars.<sc>]`](#sidecarssc). Legal here only on the inline
  entrypoint form -- it needs `image` and rejects `command`, because the anonymous sidecar it
  configures is the one `image` creates:

  ```toml
  [images.dev.mcp]
  fs = { image = "docker.io/mcp/filesystem:latest", view = "primary", args = ["/workspace"] }
  ```

  The `args` written here and the elements the sidecar image declares end up meaning different
  paths -- see [Concepts -> MCP Servers](../concepts/mcp-servers.md#primary-filesystem-view).

- `url` (string, optional): a streamable-HTTP endpoint, `http` or `https`, which the host dials
  -- from its own network, in no container of the session's -- in place of a server run in a
  container. It takes `headers`, `trust-anchor`, `trust`, `allow-stateless` and
  `call-timeout-secs`, and no `command`, `env`, `sidecar`, `image`, `args` or `view`; those four
  keys are refused on an entry without it. A URL with a user name or password in it is refused
  when the session starts, as is a scheme other than `http` or `https`: a credential goes in
  `headers`. Plain `http` to a host that is not loopback starts, and says so in its
  `mcp.service.started` event. A `url` entry in a repo config starts only once you approve that
  exact entry in that repository, as a repository's [binding](#bindingsname) does -- shown with
  its headers by name, never a value -- and one nobody approved is
  `unapproved`; the global config's needs none. `outrig run` and `outrig mcp` start no `url` entry
  and say which they leave out. See
  [Concepts -> MCP Servers](../concepts/mcp-servers.md#in-a-session-mcp-services).
- `headers` (table str->str, optional, default: `{}`): what each request to `url` carries, each
  value a literal or a template such as `"Bearer ${TOKEN}"`, using the
  [`env` value syntax](#mcp-env-value-syntax), resolved once when the session
  starts and shown nowhere. In a repo config a reference may name only a variable the global
  config lists in [`[repo]`](#repo) `env-allow`, as in `env`. A header HTTP or the protocol sets
  itself -- `Accept`, `Content-Type`, `Host`, `Mcp-Session-Id`, `Mcp-Protocol-Version` and the
  like -- or one the session's owner stamps as an identity header is refused.
- `trust-anchor` (path, optional): a PEM certificate authority, one certificate or several, that
  `url`'s client trusts. A relative path resolves from the repository root for a discovered
  repo config, the declaring file's directory for a global or explicitly named config file,
  or the standalone image project's directory.
- `trust` (string, optional, default: `"with-system-roots"`): `"with-system-roots"` trusts
  `trust-anchor` beside the system's roots; `"only"` trusts it in their place, and needs one.
- `allow-stateless` (boolean, optional, default: `true`): whether a server that issues no
  session is taken.
- `call-timeout-secs` (integer, optional, default: the top-level
  [`mcp-call-timeout-secs`](#top-level), else `600`): how long one `tools/call` to this
  server may run, 1 to 3600. Past it outrig sends the server `notifications/cancelled` -- which
  asks it to stop and does not prove it did -- and the model gets a timeout error in place of a
  result. Any transport, any placement. For a server
  whose tools run builds or test suites; `initialize` and `tools/list` are not affected -- they
  have a fixed 120-second bound each.

Any other key in a full-form entry is [set aside with a warning](#what-a-load-sets-aside), as
it is in every other table. Read that warning before the session goes on: an entry whose
`command` is misspelled has none, so beside `sidecar` or `image` it runs as an entrypoint-stdio
server. In an `org.outrig.mcp` label or an `image.toml` `[mcp]` table the key is still an error.

Notes:

- The first element of `command` must be on `$PATH` inside the container, or absolute.
- The map key (e.g. `fs`, `shell`, `build`) is the server name. It must match
  `^[a-zA-Z][a-zA-Z0-9_-]*$` and be unique within an image-config.
- The server name appears in `outrig logs <session> <server>` and as the prefix on the tools
  the server advertises (`<server>__<tool>`). The rule bounds no length, but a tool name outrig
  has to rewrite to fit 64 characters keeps the prefix only for a name of 54 characters or
  fewer -- see
  [Concepts -> MCP Servers](../concepts/mcp-servers.md#long-server-names).
- Each `env` value may embed `${VAR}` references among literal text, resolved from the host
  environment at MCP startup and shown only as written -- see the value syntax below. A reference in
  a repo config file is refused at load, and one in an image
  label when the session starts, unless the global config's [`[repo]`](#repo) `env-allow` lists
  the variable.
- Images can provide the same table via their `org.outrig.mcp` OCI label (placement keys and
  `url` and its keys are repo-config-only and rejected in labels; `call-timeout-secs` is
  allowed). Repo config entries
  override image entries by server name, wholesale -- a label's `call-timeout-secs` does not
  survive a config entry of the same name that omits it; see
  [Concepts -> MCP Servers](../concepts/mcp-servers.md#embedding-mcp-config-in-the-image).
- Build-from-Dockerfile repo images are stamped with the merged `org.outrig.mcp` label on cache
  misses, so `outrig image inspect <name>:<content-hash>` can show their declared repo-local MCP
  entries without starting a container. The label is part of the image's cache key, so changing
  a primary-hosted entry's `env` or `call-timeout-secs` rebuilds the image.

## `[sidecars.<sc>]`

Named sidecar containers hosting MCP servers away from the primary; see
[Concepts -> Containers](../concepts/containers.md#sidecar-containers). The block key `<sc>`
is the sidecar name; it embeds in the container name (`outrig-<sid>-<sc>`) and must match
`^[A-Za-z0-9][A-Za-z0-9_-]*$`.

Top-level and referenced by name, like `[models.<n>]` or `[providers.<n>]`, so any number of
image-configs can share one block. A session starts the blocks its image-config's `[mcp]`
entries name and only those -- declaring a block instantiates nothing on its own.

```toml
[sidecars.tools]
image      = "mcp-tools"
workspace  = "ro"
start      = "auto"
on-failure = "warn"

[[sidecars.tools.mounts]]
host-path      = "~/.cache/example"
container-path = "/cache"
access         = "read-write"

[sidecars.tools.security]
capability-profile = "no-net-raw"
```

- `image` (string, required): resolved exactly like `--image` -- an `[images.<name>]` config
  name first, else a raw podman ref that must be present locally.
- `args` (array of strings, optional, default: `[]`): positional arguments for the image's
  `ENTRYPOINT`, used only when this block is an *entrypoint host* -- see below. Same semantics
  and the same podman `ENTRYPOINT`/`CMD` rule as the `args` key on
  [`[images.<name>.mcp]`](#imagesnamemcp); setting it in both places is an error.
- `workspace` (string, optional, default: `"none"`): `"none"`, `"ro"`, or `"rw"`. Mounts the
  session workspace at the primary's container path with that access.
- `view` (string, optional, default: `"none"`): `"none"` or `"primary"`. `"primary"` runs the
  sidecar against the *primary container's* filesystem view -- its rootfs and every mount, at
  the primary's paths -- via the `outrig-enter` launcher, so an off-the-shelf MCP image serves
  the primary's files without the primary image carrying that tool. Entrypoint-stdio only, and
  mutually exclusive with `workspace` (the view already holds the workspace), with
  `capability-profile = "drop-all"` and any `cap-drop` of `ALL`, `SYS_ADMIN`, `SYS_PTRACE`,
  `SYS_CHROOT`, `SETUID` or `SETGID` (the launcher needs all five), and with
  `no-new-privileges = false` (the launcher puts the payload under `no_new_privs` itself, so the
  key could not do what it says). It grants `CAP_SYS_ADMIN` and `CAP_SYS_PTRACE` in the primary's
  user namespace -- a real posture change; see [Trust Model](../concepts/mcp-trust-model.md) and
  `SECURITY.md`. The same key exists on the inline [`[images.<name>.mcp]`](#imagesnamemcp)
  one-liner form.
- `start` (string, optional, default: `"auto"`): `"auto"` starts with the session; `"manual"`
  declares a sidecar that starts only when asked -- `/sidecar add <name>` in the REPL, or
  `Outrig::add_sidecar` / `LaunchSpec::with_sidecar` from the library API. Until then its
  servers are skipped with a notice. Not available on an entrypoint host, whose container
  lifetime is its server's.
- `on-failure` (string, optional, default: `"abort"`): how a start/bootstrap/connect failure of
  this sidecar is handled at session start. `"abort"` fails the session; `"warn"` logs, skips
  the sidecar and its servers, and continues.
- `mounts` (array of tables, optional): same shape and validation as
  [`[[workspace.mounts]]`](#workspace), including
  [path resolution](#path-resolution) -- a relative `host-path` resolves against
  the directory of the file that declared the sidecar block.
- `security` (table, optional): same keys as [`[images.<name>.security]`](#imagesnamesecurity).

A block is an **entrypoint host** when the one `[images.<name>.mcp]` entry naming it omits
`command` -- the container process *is* the server, rather than a shell to `podman exec` into:

```toml
[sidecars.tools]
image     = "docker.io/mcp/filesystem:latest"
args      = ["/workspace"]
workspace = "ro"

[images.coding.mcp]
fs = { sidecar = "tools" }
```

Container lifetime equals server lifetime, so such a block hosts exactly one server and cannot
be `start = "manual"`. It also skips the in-container user bootstrap -- there is no `podman
exec` window before the entrypoint runs -- so the image's own `USER` applies to `workspace` and
`mounts`.

#### MCP `env` value syntax

Each entry on the right-hand side of an `env` table is one of:

```toml
build = { command = ["cargo-mcp"], env = {
  CARGO_HOME = "/workspace/.cargo",  # literal -- forwarded to podman as-is
  GH_TOKEN   = "${GITHUB_TOKEN}",    # reference -- resolved from host env at MCP startup
  DATABASE_URL = "postgres://app:${DB_PASSWORD}@db/app", # embedded reference
  STILL_LIT  = "$${X}",             # literal ${X} -- escaped reference opener
} }
```

The key on the left is held to `^[A-Za-z_][A-Za-z0-9_]*$`, which is the wider of the two
grammars on this line: a key names a variable *inside* the container, where `http_proxy` is
ordinary, while a `${VAR}` reference names one in your own environment. podman and buildah read
each entry as `KEY=value` and split it at the first `=`, so a key holding one -- `"A=B" = "c"`
-- would set `A` to `B=c`, and an empty key is refused by the engine itself; both are refused
when the config loads, naming the key and the file. The same rule holds a `build-args` key, an
`org.outrig.mcp` label's `env` key, a standalone `image.toml`'s, and a `--env` key you type.

Values may contain any number of `${VAR}` references among literal text, where `VAR` matches
`^[A-Z_][A-Z0-9_]*$`. `$${` writes a literal `${`; a value with no reference opener is unchanged.
A malformed opener (for example `${lower}`, `${X`, or `${X:-default}`) is refused when loaded.
Defaults, alternatives, and nested references are not supported. `api-key` remains a whole-value
reference only.

Each reference is resolved once and the pieces joined; a variable's value is never expanded again.
Variables are read **on the host**, or from a host program's session `Secrets`, never inside the
container. For example, `PATH = "/opt/bin:${PATH}"` puts the **host's** `PATH` into the container,
not the container's existing `PATH`. If a variable is unset, startup fails naming the variable,
the server, and the env key. `build-args`, URL `headers`, and `--env` use the same value syntax.

In a repo config file a reference is first held to the global config's [`[repo]`](#repo)
`env-allow`: every variable in a value must be listed; unlisted names are refused when the config
loads, whether or
not it is set. A reference in an image's `org.outrig.mcp` label is held to it too, when the
session starts and the label has merged in. A literal is not a reference and needs no entry, and
neither does a value you type with `--env`.

A reference's value stays out of what outrig prints and off podman's command line, which any
local user can read with `ps` for as long as the command runs -- for an exec-stdio server, the
whole session. outrig's errors, the `--verbose` transcript (`container.log` and the terminal),
and the `RUST_LOG=debug` log all show the entry as `GH_TOKEN=${GITHUB_TOKEN}`, the way the
config wrote it. podman is given a bare `--env GH_TOKEN`, with the value in podman's own
environment, which only your user can read, and copies it into the container from there.
`build-args` reach buildah the same way, as a bare `--build-arg`.

The exception is a key podman or buildah would read from that environment themselves, where
setting it would change what they do. Such a key keeps its value on the command line, though
outrig still shows it as the reference:

- process and locale: `HOME`, `PATH`, `TMPDIR`, `USER`, `LOGNAME`, `SHELL`, `TERM`, `TZ`,
  `TZDIR`, `LANG`, `LANGUAGE`, `SUDO_USER`, `container`, and any key starting `LC_`, `LD_`,
  `XDG_`, or `CLICOLOR`
- proxies: any key ending `_PROXY`, in either case
- the Go runtime and its TLS roots: `GODEBUG`, `GOGC`, `GOMAXPROCS`, `GOMEMLIMIT`,
  `GOTRACEBACK`, `SSL_CERT_FILE`, `SSL_CERT_DIR`
- systemd and D-Bus: `NOTIFY_SOCKET`, `INVOCATION_ID`, `JOURNAL_STREAM`, and any key starting
  `LISTEN_`, `WATCHDOG_`, or `DBUS_`
- the containers stack: `REGISTRY_AUTH_FILE`, `REGISTRIES_CONFIG_PATH`, `GNUPGHOME`,
  `SSH_AUTH_SOCK`, `SOURCE_DATE_EPOCH`, `BUILD_REGISTRY_SOURCES`, `CI_DESIRED_DATABASE`,
  `SUPPRESS_BOLTDB_WARNING`, `DISABLE_HC_SYSTEMD`, `LOGLEVEL`, `OPT`, `MOBY_DISABLE_PIGZ`,
  `BBOLT_VERIFY`, `BURNTSUSHI_TOML_110`, and any key starting `CONTAINER_`, `CONTAINERS_`,
  `STORAGE_`, `BUILDAH_`, `PODMAN_`, `DOCKER_`, `CNI_`, or `OCICRYPT_`
- internal markers: any key starting `_`, such as `_PODMAN_PAUSE` or `_CONTAINERS_*`

The list covers what podman 4.9 and 5.7 and buildah 1.33 and 1.42 read, including the libraries
they are built from.

A proxy key that references the variable of its own name, such as
`HTTPS_PROXY = "${HTTPS_PROXY}"`, is passed by name all the same: podman and buildah already
have that value and read proxies as they find them. This exception requires an unchanged
whole-value reference, not a template such as `"prefix-${HTTPS_PROXY}"`. No other key on the list
is,
even
self-referenced, because the engine may rewrite its own copy first -- buildah makes a relative
`TMPDIR` absolute. To keep a secret off it, give the secret a key outside these -- a key is
yours to choose, and the server reads whichever name you set.

outrig cannot redact what the server, or a build step, prints itself.

See [Concepts -> MCP Servers](../concepts/mcp-servers.md).

## Resolution: which file wins

The global `[mcp]` table is kept separately from images, so it survives a repository
replacing a global image-config. A repository may not declare a top-level `[mcp]`; an image
server (config or label) shadows a same-named global server in the session.

Both files are loaded; entries are merged by name. Repo entries win over global entries. A name
defined only once is straightforward; a name defined in both means the repo's definition is
used in full (no per-key merging).

```
~/.outrig/config.toml             .agents/outrig/config.toml         effective
[providers.openai]                                                   global value
[models.fast]                     [models.fast]                      repo overrides
                                  [models.review]                    repo only
```

Two maps have a repo-side restriction. A repo config may declare no provider, since every
provider carries an `api-key`, so every provider in the effective config is one the global file
declared, `base-url` included; a repo `[models.<name>]` names a global provider the way `fast`
does above. And an image a repo config declares may reference a host variable, in
`build-args` or an MCP `env`, only if the global config's [`[repo]`](#repo) `env-allow` lists
it. A repo image replaces a global one of the same name whole, references included, so the
restriction follows whichever file's entry wins: the references in an image you declare in the
global config are yours, and are not held to the list. A server an image's label declares is
held to it wherever the image was declared, since the label is the image author's text; the
entry your config declares for the server by name replaces the label's, and follows the rule
above.

`outrig run` walks the chain at startup: agent -> model (explicit or `default-model`) -> provider
-> resolved api-key from env. Anything that fails to resolve is an error printed to stderr
before the REPL starts.

`[workspace]` primary fields merge per key. A repo `host-path` or `container-path` overrides
the corresponding global value; when the repo is silent, the global value remains in effect.
If neither file declares a key, its built-in default (`.` or `/workspace`) applies. Extra
`workspace.mounts` are combined instead of replaced: global mounts are kept first, followed by
repo mounts. Duplicate final `container-path` values are rejected during validation.

`[sidecars.<sc>]` merges by name like the other top-level maps, so a repo image-config can
reference a sidecar the user declared globally.

`[bindings.<name>]` merges by name too. A repo binding that replaces a global one of the same
name is the repository's, and needs your approval like any other.

`[network].mode` merges per key like `[workspace]`'s primary fields: a repo `mode` overrides
the global one, and when the repo is silent -- whether it omits `[network]` entirely or writes
the table without a `mode` -- the global mode remains in effect. If neither file declares it,
the built-in `default` applies. This matters when global config enables audit or filter mode
and a repo explicitly sets `mode = "default"`, which is the only way a repo turns interception
off. Network policy keys are global-only: a repo config that sets `network.default`,
`network.allow`, or `network.deny` is rejected at load, and no repo value can reach the
effective policy even if it carries one.

### Path resolution

A relative path is resolved against the directory of the config file that declared it, not
against whichever repo is current. Provenance is recorded per entry before the merge, so a
concatenated `workspace.mounts` list can hold entries with different base directories.
A bare `[host] python` executable name is not a relative path: it searches the host's `PATH` at
launch; use a slash, such as `./python3`, for an explicit relative path.

| Declared in                  | Relative paths resolve against         |
|------------------------------|----------------------------------------|
| `.agents/outrig/config.toml` | the repo root                          |
| `--config <path>`            | `<path>`'s parent directory            |
| `~/.outrig/config.toml`      | that file's directory (`~/.outrig/`)   |
| `--global-config <path>`     | `<path>`'s parent directory            |
| `--volume` (no file at all)  | the current directory                  |

A `--config` path that ends in `.agents/outrig/config.toml` is that repo's own config and takes the
first row; any other takes the second. See
[Reference -> CLI](https://tgockel.github.io/outrig/reference/cli.html#global-flags).

The last row is not a config file: `outrig run --volume` and `outrig mcp --volume` add a mount
that no file declared, and the base that gives a typed path its meaning is the directory it was
typed in -- the one the shell itself would resolve it against. The repo root is not that
directory for a `--volume` passed from a subdirectory of the repo.

A binding's `{ path = "..." }` arguments are the one exception: a relative one always
resolves against the repository's root, whichever file declared it, so a global binding's
`{ path = "." }` names the project each session works on rather than the directory holding
the global config.

Absolute paths are used as-is and ignore the rule entirely. This applies to
`[images.<name>].dockerfile` and `.context`, to `[workspace].host-path`, to `host-path` in
both `[[workspace.mounts]]` and `[sidecars.<sc>.mounts]`, and to `session-root`. Because
`[workspace]` merges per key, a `host-path` inherited from the global file resolves beside that
file, not from the repo root. `session-root` is global-only, so it always resolves beside the
global config.

A path whose first component is `~` starts from your home directory instead: `~` alone is the
home directory, and `~/.cache/example` a directory inside it. Like an absolute path, it means the
same place whichever file declares it. The `~` has to be the whole first component, so
`~alice/src` is an ordinary relative path, and `./~/src` reaches a directory really named `~`.
Nothing else is expanded: the `${VAR}` form that `api-key`, `build-args`, and MCP `env` accept is
literal in a path. Your home directory is `$HOME`, or your passwd entry's when `HOME` is unset or
empty; without either, `~` is an ordinary directory name too.

Provenance is recorded, not written back. A merged config is a flattened snapshot: re-serializing
one emits each inherited path as the literal text its source file used, without the base
directory that text was resolved against. Writing that snapshot out and loading it as a repo
config therefore re-reads relative inherited paths against the repo root. Outrig never does
this -- the merge result is used in memory and discarded -- but a tool that round-trips a loaded
config through disk should resolve paths first, or keep the two files separate. `session-root`
is the exception: having one possible base, it is resolved as it is read, so a loaded config
holds it absolute and re-serializes it that way.

The practical effect is that a global `[images.<name>]` can use the build shape: its Dockerfile
and context live beside `~/.outrig/config.toml` and are found from any repo on the machine.

Because provenance is recorded per entry, a diagnostic about a config-declared path names the
file that declared it, as a trailing `(declared in "<path>")`. Every image,
`[workspace].host-path`, and mount rule carries it -- including the mount rules that judge the
value rather than look for a directory, since the question it answers is which file to go edit.
The reported path stays the raw config value rather than the resolved one:

```
workspace mount host-path "shared" does not exist (declared in "/home/you/.outrig/config.toml")
```

An entry built through the library API rather than loaded from a file records no source, and
its diagnostics carry no clause.

## Full examples

### Global `~/.outrig/config.toml`

```toml
default-model      = "fast"
session-root       = "/var/lib/outrig/sessions" # optional; default = XDG data dir
tool-call-max      = 100                         # optional; default = 50
tool-result-max    = 262144                      # optional; default = 256 KiB
subagent-depth-max = 3                           # optional; default = 3
subagent-width-max = 8                           # optional; default = 8
children-max       = 64                          # optional; default = 64
model-concurrency-max = 8                        # optional; default = 8
requests-max       = 256                         # optional; default = 256
token-budget       = 20000000                    # optional; no cap when unset
model-request-limit = 200                        # optional; no limit when unset
model-request-warnings = [20, 1]                 # optional; no warning when unset
retry-budget-secs  = 600                         # optional; default = 600
mcp-call-timeout-secs = 600                      # optional; default = 600
mcp-connect-budget-secs = 120                    # optional; default = 120
service-result-max-bytes = 67108864              # optional; default = 64 MiB

[network]
mode = "default"                                 # optional; default, audit, or filter
default = "deny"                                 # optional for filter mode
allow = ["github.com:443", "*.npmjs.org"]        # optional; global only
deny  = ["*:22"]                                 # optional; global only

[repo]
env-allow = ["GITHUB_TOKEN"]                     # optional; global only

[providers.openai]
style    = "chat-completions"
base-url = "https://api.openai.com/v1"
api-key  = "${OPENAI_API_KEY}"

[providers.anthropic]
style    = "messages"
base-url = "https://api.anthropic.com"
api-key  = "${ANTHROPIC_API_KEY}"

[providers.local]
# a model served on this machine, by Ollama here; see LLM providers -> Local models
style    = "chat-completions"
base-url = "http://127.0.0.1:11434/v1"
api-key  = "${OLLAMA_API_KEY}"

[models.fast]
provider   = "openai"
identifier = "gpt-4o-mini"

[models.smart]
provider   = "openai"
identifier = "gpt-4o"

[models.claude]
provider   = "anthropic"
identifier = "claude-sonnet-4-6"
max-tokens = 16384

[models.local-fast]
provider   = "local"
identifier = "qwen3:4b"
```

### Repo `.agents/outrig/config.toml`

```toml
default-image = "coding"
default-agent = "coding"

[network]
mode = "audit"   # the only `[network]` key a repo config may set

# No `[providers.<name>]` -- a provider with an `api-key` belongs in the global config; the
# agents below name the global models.

[workspace]
host-path      = "."
container-path = "/workspace"

[[workspace.mounts]]
host-path      = "../shared-docs"
container-path = "/resources/shared-docs"

[[workspace.mounts]]
host-path      = "/var/tmp/outrig-cache"
container-path = "/resources/cache"
access         = "read-write"

[agents.coding]
# model omitted -> uses global default-model = "fast"
image       = "coding"
preamble    = "You are a careful coding assistant. Repo is at /workspace."
temperature = 0.2
tool-call-max = 300
tool-result-max = 1048576

[agents.review]
model    = "smart"        # explicit override
preamble = "You are a meticulous code reviewer."

[images.coding]
dockerfile = ".agents/outrig/images/coding/Dockerfile"
context    = ".agents/outrig/images/coding"
build-args = { NODE_VERSION = "20" }

  [images.coding.security]
  capability-profile = "no-net-raw"
  cap-drop = ["MKNOD", "SETFCAP"]
  cap-add  = ["NET_BIND_SERVICE"]

  [images.coding.mcp]
  fs    = { command = ["mcp-server-filesystem", "/workspace"] }
  shell = ["bash", "-lc", "exec shell-mcp-command"]
  build = { command = ["cargo-mcp"], env = { CARGO_HOME = "/workspace/.cargo" } }
  tests = { command = ["test-mcp"], call-timeout-secs = 1800 }
```

## What a load sets aside

Every outrig on a machine reads the same global config, so a file written for a newer outrig
should not stop an older one. A load sets aside what it cannot use, prints a warning on stderr
for each thing it set aside, and goes on:

```text
[outrig] warning: /home/you/.outrig/config.toml:5: unknown key `telemetry`, ignored
```

- **An unknown key** is ignored, in the global config, the repo config, or a `--config` file:
  a typo, or a key a newer outrig reads. An unknown table is one warning, not one per key in it.
- **A value outrig cannot read, in the global config**, is dropped with the smallest entry that
  holds it: a wrong type, an unknown variant such as a newer provider `style`, or a missing
  required key. That is the key itself, or one mount of a `workspace.mounts` or
  `sidecars.<sc>.mounts` list; a bad element of any other list drops the whole key, so no argv
  runs short an argument. When what is left of a table cannot stand alone -- a provider without
  its `style` -- the table goes too, with a warning of its own. A model whose `style` goes stays,
  and is called with its provider's. In a repo config or a `--config` file the same value is an
  error, and when a misspelled required key is what an entry lacks, the error names the
  misspelling.

Validation then runs on what is left, so an entry something else needed is still an error --
printed after the warning that explains it. A misspelled `provider` is warned about, and then
its model is refused for having no provider. Likewise an `env-allow` that is set aside leaves
the [`[repo]`](#repo) list empty, so a repo config's references, and an image label's, are
refused, after the warning that says why. Some things are never set aside:

- anything in `[network]`, `[images.<name>.security]`, or `[sidecars.<sc>.security]`, where
  leaving a key out could give a container more access than the file asks for;
- anything in `[bindings]` or `[plugins]`, where leaving a key or value out would have the host
  build an object other than the one the file declares;
- a TOML syntax error, which leaves nothing to read;
- a table header with an unquoted `.` in a name, such as `[models.opus-4.7]`, which is refused
  with a hint to quote it: `[models."opus-4.7"]`.

`outrig mcp self`'s `validate_config` tool returns the same warnings beside its errors. It
checks a fragment as a repo config unless it is passed `scope = "global"`, so the global-only
keys below are refused in the file that may not set them. An `org.outrig.mcp` image label and an
`image.toml`, which no config load reads, still refuse an unknown key.

What a file *is* refused for names that file, as a warning does. A load reads up to two of them
-- the global config, and the repo config or a `--config` file -- and the fault is described in
words that fit either one, so the file comes first:

```text
error: ci/outrig.toml: TOML parse error at line 2, column 14
  |
2 | [images.named
  |              ^
unclosed table, expected `]`
```

The same holds for a rule only the repo side is held to, such as `ci/outrig.toml: repo config
may set [network].mode only; [network].default belongs in global config`. A rule of the merged
config -- a model naming a provider neither file declares -- names no file: both halves are
equally answerable for it.

## Validation rules

`outrig run` and `outrig mcp` use the full validation path. `outrig build` validates every
image-config in the merged config but does not require agent/model/provider wiring to resolve.

- `default-image` must name an existing `[images.<name>]` block.
- `default-agent` must name an existing `[agents.<name>]` block. Absence is fine; a name that
  matches nothing is not.
- Every `agents.<name>.model` (if set) must name an existing `[models.<name>]`. If `model` is
  omitted, `default-model` must be set and must name an existing `[models.<name>]`.
- Every `models.<name>.provider` must name an existing `[providers.<name>]`.
- Every `[models.<name>]` must set exactly one of `provider` or `alias`. Setting neither, or
  setting `alias` alongside any provider-shape field (including `style`, `max-tokens` and
  `context-window`), is an error naming every offending key. Unlike the other model rules,
  this one and the three below are checked on **every** path, `outrig build` included -- they
  establish the entry's shape rather than resolve a cross-reference.
- Every `alias` must name at least one model; `alias = []` is an error.
- Every name in an `alias` must name an existing `[models.<name>]`.
- Alias entries must not form a cycle. The error names the cycle, e.g. `a -> b -> a`.
- An `alias` chain may be at most 32 hops deep. A graph that deep is a mistake rather than a
  configuration, and the limit is what makes it report as one.
- `selection` and `strikes` belong to an alias row: either on a provider row is an error naming
  the key. `strikes` needs `selection = "sticky"` and must be at least 1. Checked on every path,
  as the shape rule above is.
- Every `agents.<name>.image` (if set) must name an existing `[images.<name>]`.
- Every `providers.<name>.style` and `models.<name>.style` must be one of
  `{"chat-completions", "responses", "messages"}`. Either may also be the deprecated
  `"anthropic"`, which loads as `"messages"` with a warning, and a provider's may also be the
  deprecated `"openai"`, which loads as `"chat-completions"` with a warning. Other styles are
  reserved for future Rig adapters and listed as TODO in the providers concept page.
- Every `providers.<name>.api-key` (on a remote style) must match
  `^\$\{[A-Z_][A-Z0-9_]*\}$`.
- Every `providers.<name>.base-url` (on a remote style) must be an `http://` or `https://` URL.
  The error says what is wrong -- no scheme, another scheme, no parse -- without quoting the
  value, which may carry credentials. `outrig build` does not check it.
- Every `[models.<name>]` whose provider has a remote style must set `identifier`. The error
  names the style the model is called with: its own, else its provider's.
- `tool-call-max`, if set at the top level or on an agent, must be between `1` and `2000`.
- `tool-result-max`, if set at the top level or on an agent, must be between `1024` and
  `16777216` bytes.
- `subagent-depth-max`, if set at the top level or on an agent, must be between `1` and `16`
  (`1` disables subagents).
- `subagent-width-max`, if set at the top level or on an agent, must be between `1` and `16`.
- `children-max`, `model-concurrency-max`, and `requests-max`, if set at the top level or on an
  agent, must be between `1` and `1024`, `128`, and `4096` respectively.
- `token-budget`, if set at the top level or on an agent, must be at least `1`.
- `model-request-limit`, and each of `model-request-warnings`, if set at the top level or on an
  agent, must be at least `1`. Either on a `[models.<name>]` row fails the load.
- `[host] grace-secs`, if set, must be at most `3600`.
- `retry-budget-secs`, if set at the top level or on a remote provider, must be at most `3600`
  seconds. `0` is legal and disables retries.
- `request-timeout-secs`, if set at the top level or on a remote provider, must be between `1`
  and `3600` seconds.
  Unlike `retry-budget-secs`, `0` is **not** legal: it is an immediate timeout rather than a
  disabled one, so every request would fail before it could be answered.
- `mcp-call-timeout-secs` at the top level and `call-timeout-secs` on an MCP entry, if set,
  must be between `1` and `3600` seconds. `0` is not legal, for the same reason as
  `request-timeout-secs`. `outrig build` checks both too.
- `mcp-connect-budget-secs`, if set, must be between `1` and `3600` seconds.
- `service-result-max-bytes`, if set, must be between `1024` and `4294967296` bytes.
- `[network].mode`, if set, must be `default`, `audit`, or `filter`. `filter` additionally
  requires at least one global `allow` or `deny` entry.
- A repo config may set `[network].mode` only; `[network].default`, `[network].allow`, and
  `[network].deny` are rejected there.
- A repo config may declare no provider: a `chat-completions`, `responses`, or `messages`
  provider in `.agents/outrig/config.toml`, or in a `--config` file, is rejected there, naming the
  provider and the variable its key references. A repo model may name a global provider and set
  its own `style`.
- `[repo].env-allow` may be set only in the global config; a repo config that declares it, even
  as `env-allow = []`, is rejected there. Each entry must be a variable name, matching
  `^[A-Z_][A-Z0-9_]*$`; in the global config a bad entry sets the whole key aside with a warning.
- Every `${VAR}` in the `build-args` or an MCP `env` of an image that `.agents/outrig/config.toml`,
  or a `--config` file, declares must name a variable the global config's `[repo].env-allow`
  lists. The load is refused otherwise, naming the image, the build-arg or the server and its
  `env` key, the variable, and the file. Images the global config declares, literal values, and
  `--env` values are not held to the list.
- Every `${VAR}` in the `env` of a server an image's `org.outrig.mcp` label declares must name a
  variable the global config's `[repo].env-allow` lists, whoever declared the image. It is the
  session start that is refused, naming the server, the `env` key, the variable, and the image,
  because the label is read off the image rather than from a config file. A server the config
  declares by name replaces the label's entry whole and is not held here, and `outrig image
  build` does not hold the `image.toml` it is pointed at.
- Every `env` key on an MCP entry and every `build-args` key must match
  `^[A-Za-z_][A-Za-z0-9_]*$`. podman and buildah read each entry as `KEY=value`, so a key
  holding `=` sets a shorter name with the rest of itself at the head of the value, and an
  empty key is refused by the engine as it runs -- after the image is acquired, naming neither
  the key nor the file. Every image-config is checked, whoever declared it: a key grants no
  access to your environment, so unlike a `${VAR}` reference it is not a question of trust.
  The same grammar holds an `org.outrig.mcp` label's `env` key and a standalone `image.toml`'s
  -- `outrig image build` refuses one before stamping the label, and a session refuses a label
  that carries one -- and a `--env KEY=VALUE` you type, refused by argument parsing.
- Every server name in `[images.<name>.mcp]` must match `^[a-zA-Z][a-zA-Z0-9_-]*$` and be
  unique within its image-config.
- Every `command` array must be non-empty.
- `sidecar` and `image` are mutually exclusive on an MCP entry, `sidecar` must name a declared
  `[sidecars.<sc>]` block, `image` must not be empty, and an `image` entry's server name must
  not collide with a sidecar name (it occupies that name).
- `args` on an MCP entry requires `sidecar` or `image`, and is rejected next to `command`.
- `args` on `[sidecars.<sc>]` requires that some image-config host an entrypoint-stdio server
  in that block, and the same container's arguments must not also be declared on the MCP entry.
- An entrypoint host hosts exactly one MCP server and must be `start = "auto"`.
- `args` is rejected in an `org.outrig.mcp` label and in standalone `image.toml`, alongside the
  placement keys: labels declare exec-stdio servers, whose arguments belong in `command`.
- `call-timeout-secs` in an `org.outrig.mcp` label or a standalone `image.toml` is held to the
  same `1` to `3600` range: `outrig image build` refuses it before stamping the label, and a
  session refuses a label that carries one out of range.
- `dockerfile` and `context` must exist on disk, resolved against the declaring file's directory,
  or your home directory for a leading `~` (build path only). The error names both the path as
  written and the file that declared it.
- Each `[images.<name>]` must set exactly one of: `image-name`, or `dockerfile` + `context`.
  Setting both shapes, neither, `image-name` with `build-args`, or only one of
  `dockerfile`/`context` without the other is an error.
- `image-name` must not be empty or whitespace-only. A reference that is nothing but blanks
  names no image, and left to podman it fails at launch as `image not known`, naming neither
  the key nor the file; a sidecar's `image` has always been held to the trimmed test, and now
  both are.
- A build-from-Dockerfile `[images.<name>]` block key must be a valid container image
  repository component -- lowercase letters and digits, separated by one `.`, one or two `_`,
  or a run of `-` (`^[a-z0-9]+(([._]|__|-+)[a-z0-9]+)*$`), the separators podman accepts -- and
  at most 237 characters, because it becomes the built image's repository and buildah refuses
  one over 255 once it prepends `docker.io/library/`. Image-name configs are exempt: their block
  key is just a label.
- Every `[security]` rule below holds for a `[sidecars.<sc>.security]` block as well as an
  `[images.<name>.security]` one -- a sidecar reuses the whole block. A sidecar's failure is
  reported against the sidecar, `sidecar "tools": `devices` entry ... must be an absolute
  path`, rather than against an image config named `sidecars.tools`, which does not exist.
- Every `[images.<name>.security].capability-profile`, if set, must be one of
  `default`, `no-net-raw`, or `drop-all`.
- Every capability name in `cap-drop` or `cap-add` must be non-empty and match
  `^[A-Z0-9_]+$` after optional `CAP_` stripping.
- Capability names must not be duplicated within `cap-drop` or within `cap-add`, after
  optional `CAP_` stripping.
- The same normalized capability name must not appear in both `cap-drop` and `cap-add`.
- Every `[images.<name>.security].devices` entry must be non-empty and shaped as podman parses
  it: `<host-path>[:<container-path>][:<permissions>]`, at most three fields, the host and
  container path absolute or empty (meaning the host path), `<permissions>` each of `r`, `w`, `m`
  at most once, or empty (podman allows that for a device directory and refuses it for a single
  node, so validation leaves it to podman). `:` is accepted here but not in `unmask` because
  podman splits an `unmask` value into several paths, while the colons of a `--device` value
  separate the parts of one device.
  Whether the node exists is not checked -- validation may run on a machine that is not the
  launch host, so podman reports a missing node at launch instead.
- Device paths must not be duplicated within one `devices` list.
- Every `[images.<name>.security].unmask` entry must be non-empty and either an absolute path
  or the literal `ALL`.
- `ALL` must be spelled in exact uppercase, and must be the only entry in the list. Measured
  against podman 5.7, both near-misses fail silently: lowercase `all` still clears the masked
  paths -- so `/proc/acpi` looks unmasked -- while leaving the read-only ones, so
  `/sys/fs/cgroup` stays read-only. `["/proc/*", "ALL"]` does the same, because podman lifts
  the read-only paths only when `ALL` comes first. outrig rejects both rather than silently
  reordering the list; every other entry is redundant beside `ALL` anyway.
- Every non-`ALL` entry must be a well-formed `filepath.Match` glob -- no unterminated `[`
  class, no dangling `\` escape. Podman logs a pattern syntax error for a malformed one and
  creates the container with the path still masked, so an unchecked typo would go quiet at
  launch and resurface later as an unrelated-looking failure.
- No `unmask` entry may contain `:`. Podman splits an unmask value on it, so a colon-joined
  entry would be several paths wearing one entry's clothes; declare one path per entry.
- Unmask paths must not be duplicated within one `unmask` list.
- `session-root` may be set only in the global config. A relative value resolves against that
  file's directory, and a leading `~` is your home directory; outrig creates it if missing.
- `workspace.host-path` and every `workspace.mounts[*].host-path`, if validated with a repo root,
  must exist and be a directory. Relative host paths resolve against the declaring file's
  directory, and a leading `~` is your home directory; an undeclared `workspace.host-path` is
  `.`, the repo root.
- `workspace.container-path` and every `workspace.mounts[*].container-path` must be absolute and
  must not be `/`; a mount's left unset is its resolved host path.
- No bind-mount path may contain `:` -- `workspace.host-path`, `workspace.container-path`, and
  both halves of every `workspace.mounts[*]` and `[sidecars.<sc>.mounts][*]` entry. Podman reads
  a bind mount as `<host>:<container>[:<options>]`, so a path carrying one becomes a fourth
  field it refuses at launch, after the image is acquired and naming neither the key nor the
  file. This rule is about the path as written. A relative path that spells no `:` but resolves
  through a directory whose name has one is refused when a session starts, not here: it is a
  fact about this machine, and attaching to an existing container (`outrig mcp --attach`)
  mounts nothing and is unaffected. There is no escape for one in either case; a host directory
  whose name contains `:` cannot be mounted.
- Extra workspace mount `container-path` values must be unique, including no collision with the
  primary workspace `container-path` -- its host path, when the config declares a binding.
  Container paths are compared after folding `.` and `..`, so `/workspace/../workspace`
  duplicates `/workspace` and `/a/..` is `/`.
- Every `[bindings.<name>]` name must be a Python identifier of ASCII letters, digits and `_`,
  not starting with a digit, and not a Python keyword. `runtime`, `asyncio`, `outrig` and
  `__dunder__` names are taken in every kernel and rejected too.
- Every `bindings.<name>.factory` must be `module:callable`, the module a dotted path.
- Every `bindings.<name>.description` must not be empty.
- Every `bindings.<name>.requires` entry must be a requirement specifier: not a path, an archive
  name, a URL, a direct reference or a pip option.
- A binding's `serialize`, if set, must be a boolean.
- With any binding declared, a `workspace.container-path` or `workspace.mounts[*].container-path`
  that is declared must be its resolved host path. The error names the key.
- Every `workspace.mounts[*].access`, if set, must be either `read-only` or `read-write`.
- An unknown key, at any level, is ignored with a warning rather than rejected, except in
  `[network]`, `[bindings]` and the `security` tables; see
  [What a load sets aside](#what-a-load-sets-aside).

## See also

- [Concepts](https://tgockel.github.io/outrig/concepts/index.html) -- narrative explanations of what
  these keys mean.
- [Reference -> CLI](https://tgockel.github.io/outrig/reference/cli.html) -- flags that override or
  interact with config.
