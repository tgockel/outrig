# Hosted Objects

> Preview. Bindings belong to the system [Python Runtime](python-runtime.md) describes: the
> agents of `outrig run-new`, of a [host program](../usage/host-programs.md)'s sessions, and of
> the `outrig` library's `harness`. `outrig run` ignores them.

A **binding** is an object a process on the host holds for a session's agents, which their Python
uses under a name: a GitPython `Repo` as `repo`, say. The object stays on the host and acts there,
with the host user's authority. The agent's code holds a proxy of it, and each thing the code does
with the proxy -- an attribute read, a call, one step of an iteration -- is a request the host
runs and the session publishes as events. A binding is how an agent in the container reaches what
is only on the host: the repository's remotes, your credentials, a service your program holds.

## Factory bindings and live objects

A binding's object comes from one of two places:

- **A factory binding** is declared in the configuration, as a
  [`[bindings.<name>]`](../reference/config.md#bindingsname) table, or by a Rust program that
  embeds OutRig, with `SessionBuilder::bind`. It names the packages its library needs
  and a `module:callable` factory with literal arguments. OutRig installs the packages, starts one
  process on the host that holds every factory binding of the session -- before the agent's
  interpreter starts -- calls each factory there, and stops that process, with every program it
  started, when the session ends.
- **A live object** is one a [host program](../usage/host-programs.md#live-objects) already holds
  and gives its session with `session.inject(name, obj)`. It stays in the program's process,
  which serves every request for it, to every agent of the session, including agents made later.

Nothing is bound by default. A Rust program that embeds OutRig can also serve objects written in
Rust, with `SessionBuilder::serve`; those are not bindings, and have no process and no proxy:
see [Services](#services).

## Plugins are bindings

A plugin is a binding OutRig knows how to build, enabled by a
[`[plugins.<name>]`](../reference/config.md#pluginsname) table instead of a hand-written recipe.
OutRig supplies the description, pinned packages and factory from its own registry, and then
treats the result as an ordinary binding. This release ships the `github` plugin.

Enabling one grants what that binding grants: its factory runs on the host as you, and the agent
can use the object it returns with your authority. It is not restricted by the container's network
policy. Choose a plugin for the authority its object exposes, just as you would choose a library
and factory for a binding.

A repository's switch needs your approval of the full recipe before anything starts. Approval is
remembered for that recipe in that repository, not merely for the plugin's name: a release that
changes the recipe asks again. A global switch, or an embedder supplying the recipe through
`SessionBuilder::bind`, needs no approval. Plugins share bindings' names, process, ordering and
mount rules, and appear in `runtime.bindings` with their recipe's description.

### Host execution

```toml
[plugins.host-exec]
allow = ["git"]
```

`host_exec.run(["git", "rev-parse", "HEAD"])` runs in the host bindings process as the host user,
with its environment (including GPG and SSH agent sockets). It returns `argv`, `returncode`,
`stdout`, `stderr`, `stdout_truncated`, and `stderr_truncated`. Output is UTF-8 with replacement;
each stream retains at most 64 KiB. `input=` supplies text to stdin without appearing in hosted
call argument previews. `cwd=` defaults to the host workspace and cannot resolve outside it.
`timeout=` defaults to 30 seconds and cannot exceed 120; expiry kills the process group and
raises `TimeoutError`. An unlisted program raises `PermissionError`. No shell, environment
replacement, streaming, or interactive process interface is provided. Program names resolve on
the host's `PATH` when the binding starts; a missing program prevents startup. Session shutdown
also kills running command groups when a session is dropped before a clean stop. If the binding
crashes, OutRig signals only groups whose original leader identity it can still verify; it warns
rather than risk signaling an unrelated host group when that identity has disappeared.

**Allowing a program grants whatever that program can be told to do.** `git` can run hooks,
filters, `core.fsmonitor`, aliases, and `-c core.sshCommand=...` from a repository the agent
controls. Allowing `git` is allowing the agent to run code on the host; this is not confinement.
A repository's allowlist is part of the binding's approval recipe, and changing it asks again.
Global plugin configuration needs no approval, as with other bindings. `outrig run` ignores
bindings and this plugin.

## GitHub

```toml
[plugins.github]
```

The `github` object calls GitHub's API on the host with your token, selected from `GH_TOKEN`,
`GITHUB_TOKEN`, then `gh auth token`, in that order. Set a variable on the host or run
`gh auth login` there before starting the session. With no token, the binding fails at startup,
before the agent's first round; it does not serve an object whose every call fails. As with
other bindings, a failed factory ends the session's start.

`GH_HOST` selects an Enterprise host. A data-residency tenant such as `octocorp.ghe.com` uses
`https://api.octocorp.ghe.com`; Enterprise Server hosts use `https://<host>/api/v3`. Unset or
`github.com` uses `https://api.github.com`. An explicit HTTP(S) URL is used as the API base as
written, including its path, for a proxy or a local mock. The `gh` fallback inherits `GH_HOST`.
The factory reads the workspace's `origin` on the host and tells the agent its `owner/repo`,
without URL credentials. That repository supplies default `owner` and `repo` arguments; a call
can override them. Missing or unrecognized origins leave those arguments required.

Agent code uses synchronous [ghapi](https://ghapi.fast.ai/) endpoint groups:

```python
issues = github.issues.list_for_repo(state="open", per_page=20)
for issue in issues:
    print(issue["number"], issue["title"])
created = github.issues.create(title="A bug", body="Steps to reproduce...")
print(created["html_url"])
```

`help(github)` lists groups and the origin repository, and `help(github.issues.create)` describes
an operation's parameters. Calls return decoded JSON data, not ghapi's client objects; HTTP
failures raise `RuntimeError` without a request or response object. The plugin exposes endpoint
groups only: no client internals, arbitrary-URL calls, convenience methods, raw responses,
streaming or header overrides (`raw_`, `stream`, `headers_`). Route arguments cannot contain
`.` or `..` path segments, which could escape an API prefix; slash-bearing paths and refs remain
valid. This prevents public attributes of
the client, its operations or its responses from revealing authorization headers. Credentials
stay in the bindings process, not the recipe, environment or mounts sent to the container.
The client and its transitive dependencies are pinned pure-Python wheels, so the default static
interpreter needs no other Python on the host. The token's permissions are the plugin's authority;
use a token scoped to the repositories and operations you intend to grant.

## Where agent code finds one

In every kernel, a binding is the global of its name, where that name is free: a variable the
agent's code bound, an input of the same name, and a builtin such as `print` keep what they are.
`outrig.bindings[name]` is the binding whatever that global holds now, and is how a module's code,
which has no such global, reaches one. `runtime.facilities` lists each binding's name, description
and host-side type, from what the session said when it started, so reading it sends no request.

An agent class given [facilities](python-runtime.md#facilities) sees those instead: each under
the name its dict gave it, a binding as that kernel's own proxy, and no other binding, by
`runtime.facilities`, its globals or `outrig.bindings`. So do the children it makes without a dict
of their own. Every kernel can still reach every binding; the dict decides what an agent is told.

The agent is told each binding's name and description in its instructions, and a live object by
its type's qualified name and the first line of its class's docstring. An agent already running
when a live object is injected is told of it in its next tool result. Describing an object runs
none of its code: no `repr()`, no property.

## A call blocks its caller

A binding is used as its library documents: `repo.head.commit.hexsha` is plain Python, three
requests to the host and a value back. Each request holds the thread that made it until the host
answers, and the kernel's event loop with it: while a call runs, the agent's tasks do not run, no
message is delivered, and `runtime.wait` returns on nothing. Other agents' kernels run on.

`await asyncio.to_thread(repo.git.fetch, "origin")` runs a call on a worker thread and keeps the
loop turning, and a long one is best a task the agent waits on with `runtime.wait` and a timeout.
A Ctrl-C ends the caller's wait; a call already running on the host runs on, and its outcome notes
the interrupt.

A library that is not thread-safe is declared with `serialize = true`, or injected with
`serialize=True`, and its calls then run one at a time, every kernel's included.

## What crosses

Arguments, from agent code to the host:

- `None`, `bool`, `int`, `float`, `complex`, `str`, `bytes`, and tuples, frozensets and slices of
  these cross by value.
- A `list`, `dict`, `set` or path is copied, once, in the agent's execution, and arrives as a
  builtin `list`, `dict`, `set`, or the `str` its path is.
- A subclass of one of these crosses as its base value: an `IntEnum` member as its `int`, a named
  tuple as a `tuple`.
- A proxy the binding handed out goes back as the host's own object, when it belongs to the
  calling kernel.
- A callable becomes a callback the host can only call, during the call it was passed to. A
  coroutine function is refused, since the host would never await what it returns.
- Anything else -- a generator, a dataclass instance, any other object -- is refused before it is
  sent, since the host would otherwise hold a reference that runs agent code inside the library's
  call. `list(generator)` is what works.

Results, from the host: values of the by-value types come back as values, and everything else,
lists and dicts included, as another proxy, so iterating a returned list is a request per item. A
proxy is not the object: `type()` and identity differ, `repr`, `str`, `hash` and `dir` each ask the
host, and `isinstance` holds against the library's classes only where the container can import
them -- by default, a binding's pure-Python packages are mounted read-only under
`/outrig/bindings/` for that.

Refused on the host whatever the code sends: a private or dunder name outside a short safe list
(`__iter__`, `__len__`, `__getitem__`, the operators, and a few more), which arrives as an
`AttributeError`; a frame or traceback; pickled data; `format` on a `str`; and a target the
binding never handed out. A binding's object cannot be a child agent's input or a message on a
channel either: those carry data. An exception the host raises crosses as its type, its arguments
and its public attributes, so `except git.GitCommandError` catches it when `git` imports locally;
the host's traceback is in
the session's events, not in what the agent reads.

## Choosing the bindings' Python

By default the bindings process runs OutRig's static CPython, and `requires` accepts only
pure-Python wheels. To bind a library with compiled dependencies, such as PyGithub or an SDK
using pydantic v2, select a virtual environment's Python in your **global** configuration:

```toml
[host]
python = "/home/me/.venvs/bindings/bin/python"

[bindings.github]
description = "GitHub client on the host"
requires = ["PyGithub==2.10.0"]
factory = "github:Github"
```

A bare name such as `python = "python3"` searches the host's `PATH`; a value containing `/` is
an explicit path. OutRig resolves the executable once, preserving symlinks, and reuses it for the
probe, pip and factories even if the binding's environment has a different `PATH`.

Use CPython >=3.12,<3.14 with pip installed. OutRig checks its version at session start and uses
it with `-I` to install wheels and hold the bindings. The virtual environment's site-packages are
available too. Source distributions are still refused: nothing is built on the host. The cache
is separate from the static payload's, keyed by requirements and interpreter version, platform,
machine, ABI and libc; changing the index or upgrading an unpinned package requires removing its
cache
entry. This setting selects both host programs and factory bindings, but not the agent's
interpreter.
`run-new --python` overrides it for the host program alone. The bindings' requirement directories
come before the selected environment's site-packages, after OutRig's package and its vendored
RPyC, with the standard library first.

**None of this Python's requirement directories is mounted in the container**, even if a set is
pure Python. Resolving markers on another interpreter and importing host-built packages in static
CPython are not a compatibility guarantee. All factory bindings in the session follow this rule,
and their descriptions tell the agent. Proxies still support calls, attributes, iteration and
`help()`. Do not rely on importing their library classes for `isinstance` or `except`.

Built-in exceptions still arrive as their built-in types. If the container cannot import the
host exception's class, it arrives as a subclass of **`rpyc.core.vinegar.GenericException`**,
carrying the host's exception name, arguments and public attributes. Agent code can catch it
without importing the host library:

```python
from rpyc.core.vinegar import GenericException

try:
    github.get_repo("owner/missing-repository").full_name
except GenericException as error:
    print(type(error).__module__, type(error).__name__, error.args)
```

`except Exception` catches both unavailable library exceptions and ordinary built-in exceptions.
If the library was independently installed and imports in the container, its exception class can
be caught there as usual; this does not make its version match the host's. The host traceback is
recorded in the session's events, not disclosed in the exception delivered to agent code.

## The same paths on both sides

When a session has a binding, the workspace and every configured mount appear in the container at
their host paths, so a path the agent's code writes and a path the library reads name the same
file; a configured `container-path` that differs is a config error. A host program's mounts are
always at their host paths. The agent therefore sees host paths, and the host's directory layout
is not a secret from it.

A mount's access limits the container and nothing else. A binding acts on the host, so it can
write a directory the container has only read-only: the mount does not reach the host side.

## The host user's authority

The bindings process runs on the host, as you, in the workspace's host directory, with your
environment less every variable OutRig's configuration names through `${VAR}` -- its provider
keys, build arguments and MCP server environments. One process holds every factory binding of a
session, so every binding's library runs with that one environment, and a credential meant for one
is readable by another. A live object acts with the authority of the program that injected it.

Whatever a binding's library does on the host is part of what the binding grants, including what
the call does not show. With GitPython:

- Host `git` runs programs a repository names -- hooks on commit and push, `core.fsmonitor`, filter
  and diff drivers -- and `.git/` is in the workspace, which the agent can write. So a commit
  through the binding can run a hook the agent wrote, as you.
- `repo.git.execute([...])` runs any command.
- Your `ssh-agent` signs with every key it holds, for anything the binding runs; it cannot export
  a key.
- Your credential helpers return the secrets they hold, to whatever asks them.
- Your environment is readable by any program the library runs.
- OutRig's own files are yours too: the global configuration, the record of approved bindings,
  and the package cache. A binding through which the agent can run host programs is one through
  which it can change what later sessions are granted.

None of this is policed. For a consequential action, bind a narrow object you own rather than the
library that performs it: one whose methods name the effect -- `publish_commit(repo_id, oid,
destination)` -- resolve their identifiers through configuration you wrote, and check the state
they act on when they run. Binding the library itself is a decision to grant your authority with
the session's events as the record.

## The binding is the grant

Having a binding is permission to use it. Every request agent code makes of one runs, with nothing
asked, and every request is published as events on the session's stream:

- `hosted.received` -- as it arrives, before anything is decided: the operation, the member, the
  host-side type, and a preview of each argument, an object of the host's named by its type and a
  number, never by its `repr`.
- `hosted.dispatched` -- before its target runs.
- `hosted.ended` -- how it ended: `returned`, `raised` with the host's traceback, `refused`,
  `cancelled`, or `unknown`, with a reason.
- `hosted.callback` -- each call the library made of a callback.

The events are a record only where something keeps them: `outrig run-new` writes them to
`events.jsonl` under [`[events] mode = "record"`](../reference/config.md#events), a host program
reads them from `session.events()`, and an embedder from its subscriptions. The
[event log](../reference/events.md) lists their fields. No permission finer than the binding
exists in this release.

## A repository's binding needs your approval

A factory is code the host runs as you when the session starts, and a repository's configuration
is content a cloned project brings and the agent can edit through the workspace. So a binding the
repository's config declares starts only once you approve that exact declaration in that
repository: `outrig run-new` shows it whole and asks, and remembers a yes by a digest of the
declaration and the repository's root, so any edit asks again. With no terminal to ask on, the
binding does not start, the session runs without it, and a `binding.refused` event says why. A
binding in your global config, or one an embedder or a host program gives, needs no approval: it
comes from you. A host program's session asks nobody: a repository's binding starts there only if
you approved its exact declaration in that repository before, and is refused otherwise.
[Config -> `[bindings.<name>]`](../reference/config.md#bindingsname) has the details.

The agent cannot add a binding. A binding comes from the configuration, an embedder, or a host
program's `inject`, and no operation agent code can call creates one: the
[Trust Model](mcp-trust-model.md) rule that an agent cannot grow its own environment covers
bindings. It governs what the agent can add, not what a granted binding can do.

## When a binding stops

A factory binding lives as long as its session. When the session closes to new work, a request not
yet sent to the host is refused, raising `outrig.Closed` in its caller, and one already sent is
the binding's to finish. The shutdown waits for those with the agents' executions, then stops the
bindings process -- `SIGTERM` to its process group, a grace, `SIGKILL` -- and reports each call it
cut off as `unknown`: it may have acted. If the bindings process dies while the session runs, the
session goes on without its bindings: the calls it was running end `unknown`, `binding.exited`
says how it ended, and a later call raises an error that says so.

A live object's call still running when its session ends runs on in the program, since nothing can
end a thread: its record ends `unknown`, `still_running`, and the session is not proven stopped. A
program that dies takes its calls with it, and agent code waiting on one is told at once.

## Services

A Rust program that embeds OutRig can serve the agents objects of its own, written in Rust, with
`SessionBuilder::serve(name, service)`. A **service** describes its methods -- each by an exact
name, with a JSON Schema for its arguments -- and answers a call of one by value: JSON in, JSON
out. Nothing of it is in the container, and no process runs for it. Each kernel gets an object of
a class made from the description, a subclass of `outrig.Service`, one method per described one,
its signature and docstring rendered from the schema:

```python
issue = tracker.file_issue("Flaky test", labels=["ci"])   # {"id": 42, "url": "..."}
help(tracker)                                              # its methods, from the schema
```

The object is the global of the service's name where that name is free, and
`outrig.bindings[name]` always; `runtime.facilities` lists it with `kind` `service`, and the agent's
instructions name it beside the bindings.

- **Names.** `tracker.call("file-issue", {"title": "..."})` calls a method by its exact name,
  `tracker.method(name)` gives one, and `tracker.methods` lists them. A method's attribute is its
  name with `-` as `_`, and a trailing `_` for a keyword or a name the class already uses; two
  names that would meet one attribute leave it to neither, and reading it says so. A schema that
  sets `additionalProperties` takes any other argument by name too, as `**arguments`.
- **Checked on the host.** The host checks a call's arguments against the method's schema before
  the service sees them, and refuses those that do not match, naming the first failing JSON path.
  A schema the checker cannot compile leaves its method unchecked, and `service.bound` says so.
- **A call blocks its caller**, as a binding's does: the kernel's event loop waits with it, and
  `await asyncio.to_thread(tracker.file_issue, "...")` keeps it turning.
- **A deadline.** A call has ten minutes, unless the owner's `ServicePolicy` or the service sets
  another; `timeout=` on `call` shortens it, and one past it raises `ValueError`. At the deadline,
  on Ctrl-C, or when the session's drain ends, the service is told to stop. One still running a
  grace later -- five seconds -- is abandoned, and its outcome is unknown: what it did may stand,
  and nothing calls it again.
- **What a call raises.** A call that returns no result raises `outrig.ServiceError`: `outcome`
  is `refused` (never made), `returned` with the category `result_too_large` (made, and its
  result larger than the policy lets one be -- 64 MiB by default, or the configuration's
  `service-result-max-bytes`), `raised` (the service said it failed, with its `category`),
  `cancelled` or `unknown`, and `category`, `reason`, `path` and `message` say the rest. A call
  whose line would be longer than the host reads, 16 MiB, raises `ValueError` and sends nothing.

A method that starts long work should return at once, with a ticket: the call returns a value,
the owner delivers the completion on a channel -- the user channel, say -- and the agent waits
for it with `runtime.wait`, holding no call meanwhile. A call that waits inside the service holds
its caller's thread, and at the close the session's drain.

An MCP server the session places is a service of its own kind: an `outrig.McpService`, a method
per tool by the tool's exact name, whose calls return an `outrig.McpResult` -- the server's
content blocks in order, its structured content, its `_meta` -- rather than JSON data, and raise
`outrig.ToolError` for a result the server marks as an error. `tool(name)`, `tools`, `relist()`
and `stale` are what an MCP server has and a Rust service does not; see
[MCP Servers](mcp-servers.md#in-a-session-mcp-services).

Like a hosted call, each service call is admitted, attributed and recorded on the host. Its
family is `service.call.*`, rather than a binding's `hosted.*`, with the agent that made it, and one
that ended
after the close is in `session.report`'s `services`. Its arguments and result are not recorded
unless the owner's policy says to. Binding a service is a grant, as binding a library is: every
method it describes is callable by every agent of the session, and a service that should do less
describes less.

## See also

- [Config -> `[bindings.<name>]`](../reference/config.md#bindingsname) -- declaring a factory
  binding.
- [Host programs -> Live objects](../usage/host-programs.md#live-objects) -- injecting one.
- [Python Runtime](python-runtime.md) -- the agents that use them.
- [Trust Model](mcp-trust-model.md) -- the container boundary, and what stays outside it.
- [`SECURITY.md`](https://github.com/tgockel/outrig/blob/trunk/SECURITY.md) -- what is in scope
  as a vulnerability, and what is a boundary by design.
