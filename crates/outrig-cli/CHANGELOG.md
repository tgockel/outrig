# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

- Render continuation lifecycle events and first-round resume notices in a dedicated session-report
  section, with full recorded restore outcomes and checkpoint identity links between sibling
  session reports (#769). Hosted reports describe related sessions without exposing their pages.
  Verify destination checkpoint sections before linking and flag stale reports for regeneration.
  Cache sibling checkpoint matches across hosted reloads, invalidating them when logs change.

- Leave an absent temporary fallback root absent for session commands. Keep `ls` and orphan
  cleanup working when the temporary directory is not writable, while still refusing unsafe
  existing roots and requiring root creation for launches (#639).

- Check the temporary session-root fallback before use, without consulting it when an explicit
  root is selected. Allocate session directories with mode `0700` (#639).

- List each session's checkpoints in `outrig ls` and `outrig logs`, with numeric sequence,
  staging time, and recorded publication outcome (#768). `logs --checkpoint <sequence>` prints
  the inspection manifest without saved files or conversations. New directory checkpoints keep
  these facts in a separate manifest; older checkpoints show unknown unrecorded facts. Damaged
  manifests are reported without hiding other checkpoints or sessions. Inspection read/write
  failures warn without changing staging, publication, acknowledgement, or recovery outcomes.
  Reject records whose ids differ from their store entry names before discovering checkpoints.
  Require checkpoints to name the known owning session, rejecting foreign copies in listings
  and selection while preserving record-free `--session-dir` inspection.
  Select the known owner's exact staged directory without reading same-sequence siblings.
  Enforce record-to-entry ID matching on exact lookup as well as listing.

- Generate primary-view sidecars for `image add`'s curated filesystem and git MCP servers
  instead of installing their packages/runtimes in the primary image (#288). Reuse matching
  repo-local sidecar configs and protect conflicting files, global image/MCP dependencies, and
  user image-library projects even with `--force`. Both `image add` and `init` check the selected
  global config and its image library before scaffolding sidecars. Refuse selected sidecars before writing when the embedded launcher is
  unavailable. Design examples and MCP suggestions describe the same recipes; standalone
  `image init` remains in-image.

- Fix resource daemon bootstrap lifetime checks before admission and between mounts. Failed startup
  cannot resume mounting after controller timeout; earlier mounts still require explicit cleanup.

- Add the private host resource-daemon entry point and gated production-service FUSE coverage;
  ordinary resource launches and human/agent resource commands remain unavailable.

- Close resource-admission gaps around protected nested filesystems and owner-supplied MCP
  sidecars. Inspect regular-file mountpoints without admitting them as source roots, reserve
  binding-aware workspace destinations, and stamp relative repository loads with absolute origins.

- Define read-only resource declarations, global-only agent source policy, sidecar visibility,
  and library-owned descriptor admission/catalog contracts (#1173). Launches fail explicitly
  until the serving runtime lands; `run`, `run-legacy` and `mcp` permanently refuse resources
  before image/container work, naming the declaring file. Policy alone does not block launch.

- `outrig mcp` and `outrig mcp self` move to rmcp 3.17, and their clients may notice it:
  - A session over `--listen` is no longer closed five minutes into a call that has said nothing
    meanwhile, or while its client only listens for events.
  - The cache fields of `tools/list` go only to a client speaking protocol revision `2026-07-28` or
    later, the first to have them. `outrig mcp` sends an older client a tool's structured content
    as text when it is not an object, which older revisions require.
  - A `tools/call` whose `arguments` is `null` is refused. Left out, it still means none.
  - A request of more than 16 MiB over stdio is refused with an error. Over `--listen` the bound is
    4 MiB, as before.
  - A server behind `outrig mcp` or `outrig run` that writes `"error": null` beside each result,
    which JSON-RPC forbids, no longer starts: rmcp drops such an answer.

- Explain the static keepalive and preserved setup entrypoints in Dockerfile validation
  warnings (#289); CMD is still overridden for primary and exec-stdio containers.

- Protect dangling library-project symlink targets before they become trusted projects.
  Keep user-build and standalone validation cancellation responsive with stalled stderr,
  await validation cleanup, and report image-store failures as unavailable rather than missing.

- Index per-user image projects beside the global config; add `image init --user`,
  `image build --user`, and `image ls`, with content-hash caching and sidecar defaults (#291).

- Keep `run-new`'s terminal event subscription explicitly operator-audience. The session renderer
  shows redaction metadata in embedder-written recordings and identifies the projection evidence
  in its facts, without treating absence of redaction as proof of an operator recording.

### Added

- `outrig run` and `outrig mcp` startup banners name the repo-side and global config files
  read and the resolved primary read-write workspace mount (#414). Attached containers explicitly
  report that their mounts have not been inspected.

- An opt-in `resource-proof` build feature and local rootless-Podman probe for the proposed
  resource backend (#1172). It exercises daemon ownership, revocation, namespace health checks,
  real-session/entrypoint-sidecar access, and cleanup without enabling resources in ordinary
  launches. Require durable creator registration and a checked start grant before session startup,
  so a supervisor killed before journaling cannot leave a creator that overtakes recovery.
  Restricted AppArmor-host acceptance remains open.

- Slow container starts explain the possible first-run `--userns=keep-id` or inherited-mapping
  layer copy after 30 seconds and report elapsed time every 30 seconds, without adding a timeout.
  Covers primary containers and legacy sidecar startup, including primary-view sidecars; fast
  starts keep their existing output. `run-new` reports only during the primary's creation/start
  call, not payload preparation or post-start setup. Its MCP sidecars start outside that heartbeat
  and retain the existing `mcp-connect-budget-secs` limit (#284).

- `config init` and `init` ask for a model's `max-tokens` for every provider style.
  Non-Anthropic styles default to blank (omit the key); Anthropic keeps its `128000`
  default. An agent's own override still wins (#282).

- `run-new --resume <checkpoint-directory>` validates a published checkpoint before starting
  resources, restores into a fresh interpreter, and opens on the reset/reconciliation notice.
  New saves use the new session's directory; existing differing workspace files are kept.

- `[plugins.host-exec]` with a nonempty `allow` list exposes `host_exec.run` to `run-new` agents.

- `run-new` includes global `[mcp.<name>]` servers even with repository-defined images, and
  reports when an image server shadows one.


- `run-new` shows coalesced TODO-list changes in the conversation (child changes in detail),
  the primary's in-progress item in the status line, and `/plans` for every agent's lists and
  lifecycle. Host reads recover the status after event loss; `/plans` also works in line mode
  with inert text and distinct expected/reported outputs. Flatten model-chosen list IDs in
  headings and recover live execution boundaries so event loss does not disable coalescing
  (#1112).

- `run-new` shutdown reports list each agent's TODO lists with their last revisions and item
  counts by declared status, including plans retained after release (#1111).

- `run-new` question dialogs offer Ctrl-E to edit a suggested choice into a free-text answer
  when Other is allowed. Multi-select keeps ticked choices alongside the text; Esc or Ctrl-B
  discards the edit (#1126).

- `run-new` question dialogs use a terminal-height budget of their own, leaving conversation
  visible. Clipped dialogs show the visible row range in the title and a PgUp/PgDn hint;
  both disappear when the question fits (#1123).

- `run-new` question dialogs have a separating rule, bold questions, dim indented details,
  and reversed focused choices. Asked questions keep the same hierarchy in scrollback,
  including with `NO_COLOR` (#1122).

- `[plugins.github]` gives `run-new` agents a synchronous GitHub API client on the host,
  using `GH_TOKEN`, `GITHUB_TOKEN`, or `gh auth token`. It supports `GH_HOST`, describes the
  workspace's origin repository, pins pure-Python dependencies, and wraps endpoint operations
  so credentials and HTTP request objects cannot be read through the binding. Missing credentials
  fail startup with setup instructions (#936).

- `[plugins.<name>]` enables an OutRig-supplied binding recipe in `run-new`, with the same
  repository approval and host-path rules as hand-written bindings. Unknown names and options
  fail at load. The registry was introduced in #934.

- `[host] python` and `run-new --python` accept bare names such as `python3`, searched on the
  host's `PATH`. Slash-bearing values retain their explicit-path rules and venv symlinks;
  bindings reuse one resolved executable for their version probe, pip and factory process.

- Factory bindings in `run-new` use global `[host] python`, allowing libraries with compiled
  dependencies. Requirements remain wheels-only and their installs stay on the host, even for
  pure sets. `--python` still overrides only the host program, not its sessions' bindings; the
  static default is unchanged (#935).

- `run-new --python <path>` and global `[host] python` select a host program's interpreter,
  including a virtual environment with compiled libraries. CPython >=3.12,<3.14 is checked before
  the script runs. The default static payload, agent interpreter and factory bindings are
  unchanged (#862).

- `run-new` shows the full asker chain when a child's question is escalated to the owner,
  in both screen and line modes (#1070).

- `run-new` answers questions in a modal terminal dialog, with keyboard choice selection,
  free text and declines, draft-preserving deferral, Esc/Ctrl-Q set-aside and recall, and
  question/answer entries in scrollback. Line mode keeps its explicit `/answer` interface (#1071).

- `run-new` prints typed questions on stderr (or the screen) and accepts explicit `/answer`
  lines, including multi-select, declines, and the not-relevant preset (#1069).

- **Embedded host environment references** in MCP `env`, URL `headers`, `build-args`,
  and `--env`: `"Bearer ${TOKEN}"` and `"a-${X}-b-${Y}"` now join literal text with
  host variables (or session `Secrets`), expanded once. Every reference is subject to
  repository `env-allow` and the existing credential protections. **Compatibility:**
  embedded `${UPPER_CASE}` text that used to be literal now expands, and fails if unset
  or unlisted. Use `$${` to write a literal `${`. Malformed references such as `${lower}`
  or `${X` are now refused at load; `api-key` stays whole-value-only.

- **`run-new` shows intermediate model text in the terminal conversation.** Subdued `Thinking`
  blocks use the same Markdown rendering as agent messages and remain in scrollback and Ctrl-O
  detail without `-v`. User-channel messages stay visually distinct, the status line stays compact,
  and round completion no longer repeats the final text. Child model text and execution logs keep
  their existing filtering and verbosity paths.

- **`outrig mcp` fronts URL-backed servers.** URL declarations are no longer skipped; their
  tools share the namespaced proxy surface over stdio or `--listen`. Repository URLs require
  the same remembered approval as `run-new`; an unapproved or failed URL aborts startup.
  `show-merged` includes URL declarations without dialing them. (#774)

- **Agent messages render as terminal Markdown in `run-new`'s interactive screen.** Both the
  conversation and detail view show emphasis, inline code, compact headings, lists, quotes, and
  links with their destinations. Code blocks preserve whitespace and mark soft-wrapped
  continuations with a different gutter. User input and tool output stay literal; recorded
  messages and redirected output are unchanged. (#1042)

- **Threaded waits name the call, not just `to_thread`.** The `run-new` status line and
  session renderer use an unnamed task's recorded call, cut to 40 characters. Named tasks
  keep their names; the rendered detail shows the whole call for both. (#1019)

- **`run-new` dials a configuration's `url` MCP entries.** An `[images.<name>.mcp]` entry with a
  `url` -- and `headers`, `trust-anchor`, `trust`, `allow-stateless` -- is a streamable-HTTP
  server the host dials; see the library's changelog. One a repository's config declares is shown
  at the terminal, its URL and its headers by name, and starts only on a yes, remembered as a
  binding's approval is. `outrig run` and `outrig mcp` start no `url` entry: they print one
  warning naming those they leave out.

- **`run-new`'s agent gets an MCP tool's result as data.** A call returns the server's content
  blocks in order and its structured content, for the agent's Python to filter, and raises for
  a result the server marks as an error: see the library's changelog. A server listing a tool
  whose schema is malformed starts without that tool, and its startup line names it --
  `[outrig] MCP service fs: ready, 2 tools; left out, not decoded: "bad": ...`. The new top-level
  `service-result-max-bytes` bounds a result agent code is handed, 64 MiB by default.

- **`run-new` starts the configuration's MCP servers, as services.** The image's
  `[images.<name>.mcp]` servers, the sidecars they name and its `org.outrig.mcp` label start with
  the session, and agent code calls each as `outrig.bindings[name]`; startup prints one line per
  server -- `[outrig] MCP service fs: ready, 12 tools`, or why it did not start -- in place of
  `run-new starts no MCP servers`, and the session goes on with those that are ready. A server
  holding a `${VAR}` placed in the session's own container does not start: it would be readable
  from agent Python. The new top-level `mcp-connect-budget-secs` bounds each server's start: see
  the library's changelog.

- **`run-new` stops at the agent's model-request limit.** With `model-request-limit` set, the
  round that reaches it closes on `(round ended: model-request-limit (N) reached: ...)`, and a line
  typed afterwards is answered with the same stop rather than a round, since `run-new` has no
  command to lift it: see the library's changelog. `outrig run` warns at startup that it ignores
  `model-request-limit` and `model-request-warnings`.

- **The status line says what Python awaits.** While the running submission's code is in a
  `runtime.wait` the session has recorded, `run-new`'s line reads `awaiting ci_run, review ·
  execution 4 · 12m03s` in place of `Python running`: `the first of` for `FIRST_COMPLETED`, a
  task nobody named as its coroutine (`watch_ci`, not `Task-7`), a handle as its child
  (`c1 'reviewer'`), a typed call as its function (`review_section()`),
  `and N more` past two names, and the time a timeout has left. The detail view gets a line as a
  wait starts and one as it ends. After a gap in the events the line drops the wait and reads the
  session's open waits to restore it. `scripts/render-session.py` notes each execution's waits
  under it, and a "Waiting now" section names, per agent, the waits open at the end of the record,
  which a `--host` page reloads as the record grows. (#697)
- **A model's own `style` in `outrig run`.** A `[models.<name>]` row's `style` overrides its
  provider's, so one provider can serve models over different APIs: see the library's changelog.
  The banner names the style the model is called with.
- **`style = "responses"` in `outrig config init` and `outrig run`.** The picker offers it beside
  `chat-completions` and `messages`, and a `responses` provider runs a model against
  `{base-url}/responses`: see the library's changelog for what a call sends.
- **`outrig run-new`, a preview session whose agent acts by writing Python.** The model's one
  tool runs source in a persistent interpreter inside the session's container, so names it binds
  carry from one message to the next. The image needs no Python. Each submission is shown on
  stderr as it starts running. What you type is a message on the agent's `user` channel rather
  than a prompt: the model is told how many wait, and its code reads them. A line typed while a
  round runs is queued for it, and says so, rather than waiting for the round to end. One typed
  while the agent's Python waits in `runtime.wait` ends that wait, not the work it was waiting on,
  and the model reads it in the same round. stdout
  carries only what the agent sends on the channel, a send from code that outlived its round
  included; the model's own text goes to stderr. A round closes on a line naming the tasks its
  code left running, `(still running: ci_run)`, beside why a limit stopped it, so a returned prompt
  is not taken for work done, and a turn that held only reasoning shows the reasoning. `/quit`,
  the end of input, and a second Ctrl-C at the prompt close the session to new work, give Python
  still running five seconds, stop the container, print what the stop found, and exit 0 when
  everything stopped with every outcome known, 2 when some Python was cut off, and 3 when the stop
  could not be confirmed. If the interpreter exits, the conversation fails -- a write to a
  stdout or stderr whose reader went away, say -- or the session's record cannot be written, the
  session ends with status 1, or 3 if its stop could not be confirmed; a failure's error is
  printed after the report either way. With stdout and stderr on one pipe, as in `2>&1`, a message
  is written whole, and the closing line and the report come before or after it; a pipe nobody
  reads delays what is printed and not the stop, and the exit waits five seconds for the report.
  It starts no MCP server
  and no sidecar, since the model could not call them and a server in the primary container would
  sit beside the interpreter as the same user, holding its resolved secrets. Its session is
  recorded like `run`'s, in a container named
  `outrig-<sid>` and labeled `org.outrig.session=<sid>`, so `outrig clean` finds one an abrupt
  exit left behind. It takes `--agent`, `--model`, `--image` (a configured image-config only),
  and `--session-dir`, which as for `run` names an empty directory or one it creates. It refuses
  what `run` refuses: a workspace no config declared that is the home directory, one above it, or
  one holding the global config, and a repo config's mount of either. An image build on a cache
  miss shows as it runs, and a typed line that is not UTF-8 is read with U+FFFD in place of each
  bad sequence rather than ending input. Ctrl-C while its
  Python runs stops that Python -- cancelled, or interrupted if it has stopped yielding -- and the
  model reads how it ended; a second Ctrl-C stops waiting for it, and a Ctrl-C at the prompt then
  stops the Python it left running, counting as the first of the two that exit. With no Python
  running, Ctrl-C ends the round, and unlike `run`'s, the conversation before it is kept. Each
  model call is sent the session's first two rounds, the six before the current one, and the
  current one; the agent's Python holds the whole conversation in `runtime.history`, and
  `runtime.context.promote` sends a turn again until `runtime.context.demote`. Each call is held
  to the model's context window, `[models.<name>].context-window` or an assumed 128,000 tokens,
  leaving out what does not fit; a turn too large to send on its own ends its round, naming it,
  and later rounds go on without it. A failing provider is retried and an alias fails over as in
  `run`, a call that moves being sent what fits the next model's window; when every model has
  failed, the round ends with each one's reason, and the session goes on. Its error says to send
  another message when a failure could clear, such as a rate limit that outlasted the retry
  budget, and says that doing so fails the same way when none could, such as a key every model
  refuses. Python that spins without yielding is interrupted
  after about half a minute on its own. Python that allocates past its memory ceiling, half of
  what the container can see, gets a `MemoryError` the model reads rather than ending the session;
  programs it starts inherit the ceiling, and can raise their own. The agent's Python imports
  modules from the workspace, and `pip install` from it adds pure-Python packages that import at
  once; a package with compiled parts cannot load, and the error says so.
- **On a terminal, `outrig run-new` shows the conversation and keeps the agent's working aside.**
  With stdin and stdout both the terminal, what you send and what the agent sends you print into
  the terminal's scrollback, and below them a status line says what the session is doing -- the
  model working -- the latest thing it said, once it has said anything -- Python running and
  for how long, a retry, the model a call moved from and why, your messages the agent has yet to
  read, the tokens spent -- above an input box with line editing, in-memory recall, Alt-Enter for
  a new line, and a paste sent as one message. The model's own text, each submission and what it
  printed, retries, a child agent's failed round, and log lines open in a view of their own on
  Ctrl-O, or print in the conversation with `-v`; an event of a kind it has no view of shows
  what says why it failed, such as a traceback, whole. Ctrl-C clears what is typed before it
  interrupts anything; Ctrl-Z suspends; SIGTERM and SIGHUP put the terminal back before they end
  the process, as they did before. Piped or redirected stdin or stdout, another terminal, or
  `TERM=dumb` keep the plain lines `run-new` has always written, which also carry what the screen
  puts in the conversation, such as why a bindings process exited, or that a model refused a call
  for what it carried and it is sent again with a note in place of the results it was refused for.
- **`[models.<name>].context-window`**, the model's whole context window in tokens, which
  `run-new` holds each model call to. It configures nothing on the provider's side, and `run`
  ignores it, saying so in one line at startup.
- **`[providers.<name>].role-alternation = "strict"`**, for a provider that refuses a request in
  which one role follows itself, as a Bedrock-backed Claude behind an OpenAI-compatible gateway
  does. `run-new` then sends it a conversation that alternates, leaving out a turn promoted
  without the rest of its round and a round that ended on tool results, which the line that
  opens a round counts and the event log names; without the key, every round failed the same
  way while the pair stayed in view, and the error now says to set it. `run` ignores it. Fixed
  in `outrig`; see that crate's changelog. (#472)
- **`[events] mode = "record"`**, which has `run-new` record what its agent did in
  `<session_dir>/logs/events.jsonl`: each model call and the conversation it was sent, each
  submission and how it ended, each message on the channel, the tokens each round used and the
  model that answered each call, each request sent and each retry and failover, and the
  session's own state, ending with what its stop found. The file is readable by its owner only,
  and the agent never waits for it; a warning at exit counts any events it could not take, and
  each shows as a jump in the file's ids. Off by default, with no flag yet, and `run` ignores it,
  saying so in one line at startup. When the global config sets the mode, that value stands; a
  repository's applies only when the global config says nothing.
  `doc/reference/events.md` lists every event, and `uv run --script scripts/render-session.py
  <session>` renders a recording to one HTML page, written beside it as `report.html`; it takes
  a session id as `outrig logs` does, or a session directory. Its `--host [[HOST]:[PORT]]`
  serves that page until Ctrl-C instead of writing it, printing the URL it bound -- the loopback
  on a port the kernel picks unless the argument says otherwise -- and building the page again
  for each request, so a reload follows a session still being written. Every field of an event
  is on the page: one its row does not otherwise show is a collapsed part named for it. A failed
  model request says so, with its error open and the finish reason the provider named.
- **`run-new` hosts `[bindings.<name>]`.** Each declared binding's packages are installed, and one
  process on the host that holds every binding is started before the agent's interpreter
  (`installing binding packages`, `starting bindings`); the agent is told each name and description,
  and the process is stopped with everything it started as the session closes. A binding the
  repository's config declares is shown whole, with a `[y/N]` question, before anything is
  installed; a yes is remembered for that exact declaration in that repository, and an edit asks
  again. With no terminal on stdin, `run-new` says which binding it skipped and how to approve it,
  and the session runs without it. A `[[workspace.mounts]]` entry may now leave `container-path`
  unset, to mount the directory at its host path.
- **The agent's Python calls its bindings.** Each binding is bound under its name and used as its
  library documents -- `repo.head.commit.hexsha` -- each read or call holding the agent's event
  loop until the host answers, and every request is checked on the host and, with
  `[events] mode = "record"`, recorded as `hosted.received`, `hosted.dispatched` and
  `hosted.ended`. At `/quit`, calls into bindings are given the same five seconds as Python,
  then the bindings process is stopped, and the stop names each call that ended after the close
  (`call 4 to binding repo: unknown (killed)`); a call cut off makes the exit status 2, as cut-off
  Python does. A call made after the close raises `outrig.Closed`. If the bindings process dies,
  the session goes on without its bindings, and a call to one raises an error saying how the
  process ended.
- **`outrig run-legacy`**, the interactive agent session `outrig run` starts, with the same flags,
  so a script can name the MCP-tool agent explicitly before `run` moves to the Python one.
- **`outrig run-new <script.py> [args...]`, a preview: a Python program on the host.** The script
  runs as `__main__` under the Python OutRig carries, as `python3 <script> [args...]` would run
  it: every argument after the script is its own, `--help` and OutRig's flag names included, and
  its working directory, environment, streams and exit status are its own. It imports the
  standard library, `outrig`, and modules beside the script, and nothing from the working
  directory, `PYTHONPATH` or the user site. Starting it starts no container and calls no model.
  The configuration is loaded once, from the invocation's directory, and `outrig.config()` is a
  read-only view of its models, aliases, providers and defaults with no key in it. The session
  flags are refused before the script, naming the flag. `SIGINT` and `SIGTERM` are forwarded to
  the program's process group, and the program and what it started end if `outrig` dies. The
  program does not read the terminal: a read from it fails with `EIO`. The exit status is the
  program's, or 128 plus the signal that ended it. `outrig run` is unchanged, and a script given to
  it, or to `run-legacy`, is a usage error that names `run-new`.
- **A program's sessions: `outrig.Session`.** A program `outrig run-new` runs enters a session with no
  agent of its own, in the image `default-image` names or the built-in default, its directory
  under the session root (`--session-root` applies). `outrig run-new --grace <secs>`, before the
  script, and `[host] grace-secs` set how long the program has to end after the first forwarded
  signal, 5 by default; past it, or at a second signal, its group gets `SIGTERM` and then
  `SIGKILL`, not counting time spent shutting down a session the program asked to shut down.
  Each session the program leaves open, `outrig` shuts down and reports on stderr under a line
  naming it, and exits once each has stopped: with the program's status, or 3 when one is not
  proven stopped.
- **Child agents in `run-new`.** The agent's Python can launch child agents with
  `runtime.spawn`, give them work, and await their typed results (see `outrig`'s changelog). Four
  keys bound them, at the top level or under `[agents.<name>]`: `children-max`,
  `model-concurrency-max`, `requests-max`, and `token-budget`, which caps the tokens every agent of
  the session spends, the main agent's included, and is unset by default. A value outside a key's
  range fails the config's load, naming the key and the range. `run` ignores them, with a line at
  startup for each one set. The REPL shows only the main agent's submissions; a child's code is in
  the event log, under the child's own subject. The page `scripts/render-session.py` renders keeps
  the main agent's model, max tokens and instructions as a child starts, and lists each agent's
  instructions under its subject.
- **`[agents.<name>].repo-instructions` in `run-new`.** The agent's system prompt ends with the
  workspace's `AGENTS.md`, or else `.agents/AGENTS.md`, unless the key is `"none"` (see `outrig`'s
  changelog). `run` ignores the key, with a line at startup when the session's agent sets it.
  (#672)
- **`run-new` serves the repository's skills, then the user's.** `.agents/skills` in the
  repository and `~/.agents/skills` are the session's skill sources, in that order (see `outrig`'s
  changelog): the agent is told each skill by name and description, reads a skill's instructions
  with `outrig.skills.read`, and imports its code as `outrig_skills.<name>`, fetched as it is used
  and never mounted. A skill in both is served from the repository, and the user's copy is
  reported as shadowed as the session starts, as each skill left out is, with why. The
  repository's `.agents/skills` may be a link inside the repository, never one out of it.
- **`run-new` takes `/name` for a skill.** A line `/name text` naming one of the session's skills
  reaches the agent as a directive naming the skill, which asks it to run the skill with
  `outrig.skills.invoke` (see `outrig`'s changelog); no line typed after it reaches the agent
  first. `/help` lists `/<skill> [text]` when the session has skills. `/help` and `/quit` stay
  `run-new`'s own, and a skill named for one of them is said as the session starts; any other
  `/word` is still an unknown command.

### Changed

- `outrig config init` and `outrig init` now offer `responses` first for new OpenAI providers.
  Both `responses` and `chat-completions` suggest the provider name `openai`; existing configs
  are unchanged (#828).

- `run-new` uses an agent-supplied question name when present, adding a suffix on collision.
  `/answer` and line-mode output support JSON-quoted names containing spaces or punctuation;
  unnamed questions retain random IDs.

- `run-new` questions use opaque IDs such as `q-7k3f` in dialogs, scrollback, and line mode.
  `/answer q-7k3f ...` answers that question; numeric request handles are no longer question
  labels. Dialogs still show their position among open questions (#1124).

- Updated the agent stack from Rig 0.45 to 0.47 (locked to 0.47.2), retaining the existing
  retry, failover, reasoning-replay, prompt-caching, and output-token limits. Rig now contains
  tool-handler panics as tool errors, so a subagent can recover instead of losing its task.

- **The docs describe both agent loops.** MCP is one way an agent acts, beside writing Python:
  the trust-model page, retitled "Trust Model", covers the container boundary for both, with the
  rule that an agent cannot grow its own environment; `outrig mcp self` lists it under that title,
  at the same `concepts/mcp-trust-model` key. New pages:
  [Python Runtime](../../doc/concepts/python-runtime.md),
  [Hosted Objects](../../doc/concepts/hosted-objects.md),
  [Host programs](../../doc/usage/host-programs.md), moved out of the `outrig run` page, and
  [Python API](../../doc/reference/python.md), every name the `outrig` package gives a host
  program with its `help()` text. [Reference -> CLI](../../doc/reference/cli.md) says which of
  `run`, `run-legacy` and `run-new` to type.

- **`style = "openai"` is `style = "chat-completions"`** in `outrig config init`, the configs
  `outrig init` writes, the startup banner and the docs. The old spelling still loads, as the new
  one, with a warning that names it; `outrig mcp`'s `validate_config` reports it as
  `deprecated_config_value`.
- **`style = "anthropic"` is `style = "messages"`** in `outrig config init`, the configs
  `outrig init` writes, the startup banner and the docs. The old spelling still loads, as the new
  one, with a warning that names it, on a provider and on a model alike.
- **`outrig discard` and `outrig clean` remove a session's whole directory.** 0.2.2 removed only
  `session.json`, `logs/` and `outrig-enter`, and kept a directory holding anything else, because
  a `--session-dir` once took any existing directory. It takes only a new or empty one now, so
  what else is there is the session's too -- the `report.html` `scripts/render-session.py` writes
  beside the record, which 0.2.2 kept. A session started before 0.2.2 in a directory that already
  held other files loses them with it.

- **`outrig run` asks for prompt caching on a model with `style = "messages"`.** Each request
  carries a `cache_control` marker on the last tool definition, on the last system block, and on
  the last block of the last user message -- the one that moves as the history grows -- so a call
  reads back what the one before it wrote instead of paying full price for the whole history. All
  three use the default five-minute TTL. A prompt shorter than the model's minimum is sent
  uncached, and a read shows as `cached_input_tokens` on `model.attempt`. No setting turns it off,
  so an endpoint behind `base-url` that refuses `cache_control` answers `400` to every call.
  `run-new` and the library loop do not ask yet: they wait for a history that only grows between
  cuts. (#669)

- **The agent loop runs on rig 0.45** (`rig-core` 0.40 before), through the `rig` facade over
  `rig-core`, `rig-agent`, `rig-reqwest` and `rig-http`, and the minimum supported Rust is 1.97.1.
  What `outrig run` shows of the move:
  - The published ceiling of an Anthropic identifier is rig's catalog's, which lists more models
    and newer numbers: `claude-sonnet-4-6` is 128,000 tokens where rig 0.40 said 64,000, so a
    model row without `max-tokens` sends that and a larger configured value is lowered to it.
    `outrig config-init` offers 128000 as the default `max-tokens` to match.
  - A reply cut off at the output ceiling that holds reasoning and nothing else fails the turn,
    with rig's error naming `max_tokens` as the remedy, where it used to be recovered and
    reported as a reasoning-only turn. A reply the model ended itself after thinking still is.
  - On an OpenAI-compatible endpoint, a reasoning-only turn the model ended stays in the
    conversation but is left out of later requests, since a chat message needs text or a call;
    the prompts on either side of it go as one user message. It used to go as an assistant
    message with empty text.
  - `usage.input_tokens` on `model.attempt` counts cached input on every provider. Anthropic
    reports what its cache read and wrote apart from `input_tokens`, and rig now adds them in;
    `cached_input_tokens` is still reported beside it.
  - Anthropic's thinking-binding beta (`thinking.block_binding = drop_block`) is asked for the
    models rig's catalog says bind their signed thinking to the conversation -- `claude-sonnet-5-5`,
    `claude-opus-5` and later, `claude-fable-5-1` -- rather than for every Anthropic model. An
    endpoint that refuses it is still sent the call again without it.
  - A tool call OutRig declined to run -- the repeat breaker, the tool-call cap -- reaches the
    model as a failed call, as rig marks every skipped call; its text is unchanged.
  - A tool call naming no tool is answered with a note naming the tools, and the turn goes on,
    as before; the other calls of its batch are answered as not run, which is rig's rule for a
    batch with an invalid call in it, where they used to run. A call whose arguments are no JSON
    object is answered with a note saying so, and still counts against the tool-call cap and a
    subagent's repeat breaker, and carries a parent's steer when it is the batch's last.

### Removed

- **The in-process LLM backend: the `local-llm` Cargo feature and `style = "mistralrs"`**,
  together with the `cuda` and `metal` features that picked a backend for it, the six
  `[models.<name>]` weight keys (`model-id`, `model-path`, `model-file`, `revision`,
  `context-length`, `device`), the top-level `model-cache-root`, `outrig run --device`, and
  `outrig init`'s weight-source prompts and HuggingFace file picker. All of it was deprecated in
  0.2.0, the release that carried the warning.

  A config that still sets any of those keys loads, each one named in a warning and set aside, as
  0.2.2 sets aside any key it does not know. A `style = "mistralrs"` provider is set aside with a
  warning from the global config, leaving a model that names it without a provider, and refused
  in any other file. Since every remaining style carries an `api-key`, which 0.2.2 keeps to the
  global config, a repo config can declare no provider at all. `--device` is an unknown
  argument, and `--features local-llm` is a Cargo error. With the only streaming backend gone,
  every reply prints when its turn finishes.

  Run local models under an OpenAI-compatible server -- [Ollama](https://ollama.com), vLLM, or
  `llama.cpp`'s server -- and point a `style = "openai"` provider at its `localhost`
  `base-url`. The recipe, including the tool-calling flags each server needs, is in
  [Local models](../../doc/concepts/llm-providers.md#local-models).

  What goes with it is a property outrig used to claim: that a question to a local model never
  leaves the outrig process. A local server serializes each request across a socket. The
  deprecation retracted the argument that this mattered; the removal takes away the last thing
  that provided it. The default build is unchanged, since the backend was never in it; the
  lockfile loses the several hundred crates that only `--features local-llm` pulled in.

### Fixed

- `run-new` question dialogs distinguish single-choice radio markers from multi-select checkboxes.
  Key hints match the active form: no Space toggle for single choices, no choice shortcuts in
  text fields, and no next-question hint without another answerable question (#1125).

- A contained host-tool panic counts toward a subagent's repeated-failure breaker and carries
  accepted parent steers on its result into the next model call. Terminal dispatch failures
  still end the run rather than becoming model-visible tool failures.

- `render-session.py` no longer links a rejected `submit_python` call to an execution run by
  a sibling with the same source. Rejected calls show their error instead; older logs without
  tool-result error flags keep their existing matching (#801).

- Release terminal question bodies while retaining IDs for late-answer diagnostics, and drain
  answer acknowledgements at EOF so a final piped refusal is not lost.

- Header expansion failures now report only the header name and resolution error, never
  a template's literal credential text. Repository template allowlist checks use membership
  sets rather than scanning previously missing names, preserving source-order diagnostics
  without quadratic work for large templates.

- **Host-program sessions receive skills.** `run-new <script.py>` serves repository skills
  before user skills, just like interactive `run-new`, and reports shadowed copies. (#698)

- **One startup warning for settings only `run-new` reads.** `outrig run` lists all applicable
  settings in one warning, including model context windows, rather than warning once per key.
  (#767)

- **A session directory cannot contain the session root.** `run`, `run-new`, and `mcp` refuse
  such an explicit directory before creating anything, even when the root does not exist yet.
  Preflight follows dangling symlink targets too, including ones that directory creation activates,
  so aliases neither hide containment nor make a disjoint directory look nested.
  `discard` and `clean` also refuse to delete directories containing the resolved root, so
  layouts from older versions cannot take other sessions' records and logs with them. (#910)

- **Every symlink hop in the global config path is protected.** Default workspaces and
  repo-declared read-write mounts cannot cover an intermediate link in a chain or a dangling
  link's target directories. Path resolution follows links one component at a time and refuses
  symlink loops instead of silently accepting an incomplete reach check. (#608, #649)

- **`outrig run-new`'s status line says what is unread, and that a round failed.** The count of
  the user's messages the agent has not read read `2 waiting for the agent`, which named neither
  messages nor reading and, beside `ready`, read as a contradiction; it now reads `2 messages
  unread by the agent`, and `unread messages: unknown` after a gap in the events. An idle session
  whose last round ended on an error reads `last round failed` in place of `ready` until the next
  round starts, so a session that never got an answer does not look idle and well; why it failed
  stays on the error line printed into the conversation. The note for a line typed while the agent
  works reads `[outrig] queued; the agent has 1 message unread`. A child agent's failed round
  leaves the line alone, as its rounds are its own. (#849)
- **A child agent is shown by its name as well as its id in `outrig run-new`.** Its rows read
  `city_fact (c3)`, from the name its `agent.spawned` gave it, and the bare `c3` when that event
  was missed. `events.jsonl` is unchanged.
- **`outrig run-new` follows no redirect from a provider**, as `outrig run` does since 0.2.3.
  reqwest kept `x-api-key`, the header Anthropic's wire carries the key in, on a request a
  redirect sent to another origin, and a `307` or `308` sent the conversation there again. A call
  answered with a redirect fails as one answered with any other status that is not a success
  does.
- **`outrig run-new` takes the session-directory fixes 0.2.3 made to `outrig run`.** Its session
  id is claimed under the session root before anything starts -- by a `--session-dir`'s link, or
  by the session's own directory -- and drawn again when another session holds it, so two launches
  that draw one id no longer share a directory (#382). A reservation that fails leaves no entry
  under the root and the `--session-dir` as it was, so a retry can use it (#431), and a
  `--session-dir` at or under the session root is refused (#429). The session is live to
  `outrig clean` and `outrig discard` from the moment its directory is reserved, where before its
  record was written they could remove it (#366). A mount a repo config declares is bound from the
  path checked before the start, and checked again once the image is ready (#604); the container
  still shows it where the config put it, so a binding handed that path names files the agent can
  open. A `:` that the workspace or a mount resolves through is refused before podman would split
  on it (#365).
- **`outrig run-new` takes the workspace fixes 0.2.4 made to `outrig run`.** A workspace no
  config declared is mounted from the canonical path the home and global-config guards checked,
  and checked again once the image is ready, so a symlink swapped in after the guards cannot move
  it (#621). A global config with more than one hard link is warned about, since the guards
  compare pathnames and a link inside the workspace would slip past them (#622). Its startup
  notes no longer panic on a stderr whose reader has gone (#907).
- **A signal during a cold image build no longer leaves buildah's working containers behind.**
  0.2.2's signal teardown for `outrig run` and `outrig mcp` dropped a build in progress, which asks
  buildah to stop and gives it ten seconds to remove the working containers its `RUN` stages made;
  outrig then exited inside that grace, killing buildah part way and leaving them for
  `outrig clean --build-containers`. A signal during the primary or a sidecar image's build now
  waits for buildah's own cleanup before teardown goes on, and a second SIGINT or SIGTERM still cuts
  it short.
- **Restoring the terminal no longer waits on one that has stopped reading.** A session ended at the
  line editor's prompt -- by SIGTERM, SIGHUP, or its container dying -- restores the terminal with a
  blocking write to it. With output paused by `Ctrl-S`, and stdout and stderr sent elsewhere, that
  write held SIGINT's handler and the session's teardown until the terminal read again. The write is
  now non-blocking, best effort, and comes after the handler is back.
- **A SIGTERM or SIGHUP ends `outrig run-new` through its teardown, as it does `outrig run`.**
  Both were at their default disposition for the whole of `run-new`, so a `kill`, a CI timeout or
  a closed terminal killed outrig where it stood: the container ran on under conmon, and the
  record kept no `ended_at`, which made `outrig discard` refuse it as running and `outrig clean`
  skip it. Either signal now ends the session as `/quit` does, wherever it lands -- during
  startup, during a round, at the prompt -- stopping the session, printing the report, finalizing
  the record with `143` or `129`, and exiting with the same; a stop not proven still outranks it
  with `3`. On a terminal the screen puts the terminal back first, so the closing report is
  written below the conversation rather than drawn over. SIGINT is unchanged: it is the
  conversation's own once the conversation begins. A signal does not wait for output a stopped
  terminal or pipe has not taken, nor for the answer to the question about a binding a repository
  declared, and a write that fails as the session closes does not change the status it exits with.
  A signal that cancels a start whose cleanup is not proven exits `3`, not its own status. A build cancelled
  before it created its temporary image owes the removal of nothing, and does not count as one
  that failed.
- **`outrig run-new <script.py>` holds a repository's config to the mount rules the other
  commands apply.** A repo config declaring a `[workspace] host-path`, a `[[workspace.mounts]]`
  entry or a sidecar mount that is the home directory, or that is read-write over the global
  config, was loaded and handed to the program as `outrig.config()`. A program that mounts what
  the configuration names -- which is what the view is there for -- would have given the
  session's agent the operator's own files, and through the global config a provider at any
  `base-url` with any `${VAR}` as its key, or a wider `[network]`, for the next run. Such a
  config is now refused before the program starts, naming the file that declared it, with the
  wording `run`, `mcp` and the interactive `run-new` use. The same entry in the global config is
  the operator's own choice and still runs. A workspace outrig would pick itself is not asked
  about here: a program's sessions mount neither it nor the configuration's mounts, and
  `outrig.config()` does not show an undeclared one. (#646)
- **A SIGHUP reaches a host program as the SIGTERM it asks for.** `outrig run-new <script.py>`
  forwarded SIGINT and SIGTERM to the program's process group but left SIGHUP at its default, so a
  closed terminal ended outrig along with the engine that stops the sessions the program left
  open. It is now forwarded as a SIGTERM, starting the same grace.
- **`outrig run` reads a Responses reply's finish reason.** 0.2.3 taught the retry line and the
  final error to lead with the reason the provider's reply named -- `finish reason
  content_filter: ...` -- read from Chat Completions' `choices[0].finish_reason` or Anthropic's
  `stop_reason`. A model called over `/responses`, the style this line added, names it in
  neither: the reply's `status` carries it, and an `incomplete` one's
  `incomplete_details.reason`. So a `responses` body outrig could make no turn of named no reason
  at all, one cut at the ceiling read as rig's `length` rather than the provider's
  `max_output_tokens`, and a turn that showed nothing named none. That dialect is read now, as
  the library's retry layer reads it. (#743)

### Deprecated

- **`style = "openai"`** loads as `chat-completions` with a warning. A later release will remove
  the spelling.
- **`style = "anthropic"`** loads as `messages` with a warning, on a provider and on a model
  alike. A later release will remove the spelling.

## [0.2.4](https://github.com/tgockel/outrig/releases/tag/outrig-cli-v0.2.4) - 2026-12-02

The fourth patch release since 0.2.0, all fixes. Several refuse what used to go ahead. `run` and
`mcp` refuse a session directory, a session registry entry, or a session path reached through a
symlink that lies in an image's build context, before anything is built (#909, #919, #920, #921).
Session containers now run under podman's `--init`, so the host needs a working init binary, and a
workspace or mount covering `/run/podman-init` is refused (#941). `init`, `image init` and
`image add` keep a file that appears while they prompt and report the conflict instead of replacing
it (#793, #966, #1085, #1086), and `image add` aborts if the repo config changed meanwhile, even
with `--force` (#1087). `discard` keeps a session whose state podman cannot report (#877).
`outrig build` now cancels on SIGINT, SIGTERM and SIGHUP and removes its temporary tag (#990).
`mcp --listen unix:<path>` takes a `<path>.lock` beside the socket (#928), and a global config with
a hard link draws a warning (#622). Build cache keys now cover hard links and the routes `COPY`
takes through symlinked directories, so some images rebuild once after upgrading. One known issue
remains: at the line editor, a byte that is not UTF-8 ends the session (#516). Piped and redirected
input is unaffected.

### Fixed

- `image add` now aborts without publishing either file if the repo config changed during its
  prompts, even with `--force`. Config writers coordinate comparison and publication with a
  private per-config sibling lock; contention reports a retry error instead of blocking. Bare
  config filenames, filesystem-equivalent spellings, and write/search-only directories are
  supported. External editors are checked but do not honor the lock. Locks support exclusive
  hard-link publication where no-replace rename flags are unavailable, recover verified orphan
  staging aliases after a publisher exits, and preserve correct read-only ignore files. Generated
  repo ignore rules keep locks out of commits. (#1087)

- `image add` without `--force` now preserves a Dockerfile created during its prompts
  and reports the conflict without changing the repo config. (#1086)

- `init` and the `image add` bootstrap now preserve a repo config created during their
  prompts and report the conflict without suggesting `--force`, which never rewrites a
  repo config. (#1085)

- `init` create-only writes now report the already-exists conflict when a file appears at
  the destination, even if its metadata cannot be adopted. (#962)

- `image init` without `--force` now preserves a `Dockerfile` or `image.toml` created
  after its initial conflict check, reporting the conflict instead of replacing the entry. (#966)

- Path-based `discard` now recognizes relative session registrations whose target directory
  is already missing, while preserving the original link target for removal revalidation. (#1012)

- Remaining direct cleanup queries in the `run` and `mcp` smoke tests now use the checked
  Podman helper, so failed queries cannot pass as successful container cleanup. (#1008)

- Session startup prepares absent, unignored session-root and explicit-session parent directories
  before computing a build tag, without making an explicit directory nonempty by creating its
  registry prematurely. Logical external prefixes traversed through `..` are also prepared
  before keying without creating contents inside the explicit directory.
  First launches no longer reject their own cache misses. (#1002)

- Direct `outrig build`, including `--all`, now cancels on SIGINT, SIGTERM, and SIGHUP
  through the build cleanup path, allowing buildah to unwind and removing the temporary
  tag instead of exiting without running destructors. Runtime shutdown no longer waits
  for abandoned blocking hashing reads after cancellation. A live stderr reader that stops
  draining no longer blocks signal cancellation, child cleanup, or exit. (#990)

- `build` now drops failed stderr diagnostics instead of panicking before an image build or pull.
  Headers, cache-hit notices, and completion lines are written best-effort. (#986)

- Substring `logs` and `discard` lookups now use the store-resolved session directory, so
  stale relative paths in records cannot misdirect logs or bypass the live-owner check. (#976)

- Path-based `discard` now removes relative session registrations that point to the discarded
  directory, without unlinking registrations when removal fails or is refused. (#972)

- E2e container-cleanup checks now fail with Podman stderr when `podman ps` cannot query the
  container store, rather than mistaking a failed query for an empty store. (#970)

- Generated Debian images with the filesystem MCP server but no Node toolchain now install
  checked Node 24 rather than the distro's Node 18, which cannot run the current server. (#1001)

- Registry-entry build-context errors now advise moving `--session-root` or ignoring
  its file-shaped entries, rather than suggesting the ineffective `--session-dir` remedy. (#919)

- `run` and `mcp` refuse an unignored session registry entry inside the build
  context, even when `--session-dir` points outside it. The error names the entry
  before the image is keyed or built and before a session record is created. (#919)

- `run` and `mcp` no longer panic when stderr rejects a workspace note, startup
  banner, warning, or final error (for example, a broken pipe or `/dev/full`).
  Failed diagnostics are dropped without changing the command's exit status. (#907)

- **`discard` now preserves sessions when Podman cannot determine their running state.**
  Engine-query failures abort before removal instead of deleting the record, logs, and launcher
  of a potentially running session. (#877)

- `clean` now checks the store-resolved session directory for a live launch, both
  before the preview and before removal. Records with a stale relative `session_dir`
  no longer lose their files when cleaned from another working directory. (#876)

- `image init` now refuses dangling `Dockerfile` and `image.toml` symlinks unless
  `--force` is set, and reports existence-probe errors instead of treating the paths
  as absent. (#812)

- `image init` now exclusively creates its optional README, preserving a README that appears
  after the existence check, even with `--force`. This also works on shared filesystems without
  no-replace rename or hard links. (#811)

- Non-forced global config initialization now refuses a config created while the wizard
  is prompting instead of silently replacing it. `--force` still permits overwrites. (#793)

- Concurrent `mcp --listen unix:<path>` starts now serialize socket startup with a
  persistent `<path>.lock` advisory lock. A start can no longer mistake another
  start's bound-but-not-listening socket for a stale entry, or clear its fresh
  socket while both replace a stale one. Contention waits asynchronously for up
  to five seconds and is interrupted by session-ending signals; timeout or
  unsupported locking refuses startup. New lock files receive owner read/write
  permissions before atomic publication, so restrictive umasks and crashes during
  initialization do not prevent restarts. Existing lock-file collisions are
  refused without changing their permissions. (#928)

- **A sidecar's repo-declared mounts and workspace view are checked again right before its
  container is created.** The guards pin each repo-declared mount to the canonical path they
  validated (#604), and re-resolve the pinned paths just before the primary container starts --
  but a sidecar binds later than that: an automatic one after its own image work, which is a
  cold build's worth of minutes, and a `/sidecar add` one whenever the session asks. A
  concurrent session's agent with the repo could replace a pinned source directory with a link
  to the operator's home (or to a directory covering the global config) in that window and have
  the sidecar bind it. Each sidecar now rechecks what it is about to bind -- the mounts its own
  block declared, plus the workspace when it has a view onto it -- and a source replaced since
  the check refuses the sidecar instead of mounting it. (#732, #903)

- **An MCP server that crashes at startup with an empty stderr log is no longer reported as a
  server that said nothing.** Fixed in `outrig` (#727). `mcp server "probe" ... stderr
  (<session_dir>/logs/probe.stderr): (empty)` for a server started with `podman exec -i` could
  mean either that the server printed nothing or that podman dropped what it printed on its way
  out (#422), and nothing in the error told the two apart. Such an error now carries a `note:`
  line saying the stderr may not be everything the server wrote, so the empty log is not read as
  a silent server. Entrypoint-stdio servers, whose container log is read for exactly that text,
  are unchanged.

- **`discard` and `clean` no longer remove a session in the moment its launch publishes its
  record.** A launch wrote `session.json` before taking the claim that marks its directory as
  live, so a `discard --yes` or `clean` that read the directory in between found a record with no
  owner and no container, and removed the record and logs of a session that was starting. The
  claim is now taken after the `--session-dir` checks and before the record is written, and a
  write that fails gives it back. (#655)

- **A stopping `outrig mcp` no longer unlinks the socket of the server that replaced it.** A
  Unix-socket server stopped accepting at once but removed its socket only after its open requests
  drained, up to 5 s later. A second `outrig mcp` started for the same path in that window cleared
  the refusing socket as stale and bound its own, which the first then unlinked on exit, leaving
  the new server running and unreachable. The socket's name now goes with the listener, before the
  drain, and is removed only while it still names the socket this server bound. (#911)

- **A cold `outrig run` no longer builds, discards, and refuses a session whose directory lies
  in its own build context.** An explicit `--session-dir`, or an auto-allocated one under
  `--session-root`, left unignored inside an `[images.<name>]` build's context meant the session's
  own writes (`session.json`, `logs/`, and under `-v` a live transcript) landed in what the image's
  cache key hashes, so the build was discarded as changed every time and the retry failed the same
  way. `setup` now refuses the run before anything is hashed or built, naming the directory. (#909)

- **A steer a failed round could not deliver now reaches the subagent transcript.** A round that
  fails folds every steer no tool result carried into the subagent's history, so the round the
  parent starts next sends them to the model -- but nothing wrote them to `subagent-<name>.log`,
  and #386's `--- steer ---` block covers only the ones a round delivered. Reading the transcript
  afterwards showed the next round act on a parent message no line named, the symptom #386
  reported, and a `outrig__subagent_send` the parent never followed up on appeared nowhere at all.
  Each one is now a `--- pending steer ---` block, in the order the parent sent them, between the
  failed round's outcome and the next round's prompt -- the order the model reads them in, and a
  kind of its own so they are not read as having been delivered. A round that does not fail writes
  the transcript it did before. (#708)

- **A global config with a hard link now gets a warning.** The global-config guards compare
  pathnames, so a second name for the file inside a read-write workspace or mount is invisible to
  them, and a write through it (`>>`) rewrites the global config. Finding the aliases would take a
  filesystem walk and refusing would have to apply to every session, so a session that mounts
  now warns on stderr when the file's link count is above 1, and the config reference and workspace
  page say the file must be single-link. (#622)

- **A default workspace is mounted as the path the guards checked.** The home-directory and
  global-config guards canonicalized an undeclared workspace and threw the result away; Podman was
  later handed the spelled path (`<root>/.`) and resolved it again at start, after image work that
  can take minutes. A concurrent session's agent that could write a parent of the workspace could
  swap in a symlink to the global config's directory (or `$HOME`) in between and have it mounted
  read-write. The canonical path is now what is bound, and is checked again right before the
  container starts: a component replaced after the check refuses the launch. (#621)

- **The global-config guard now sees the directories a symlink's target passes through.** The
  #605 rule resolved each name of the global config's path with one `canonicalize`, so a link that
  pointed at another link was seen as a single hop: with `links/cfg -> mid/hop -> real`, a
  read-write repo mount of `mid` was accepted, and an agent could replace `hop` to redirect the
  path. A link whose target did not exist yet (`dang/cfg -> future/dir`) was kept as written, so a
  mount of `future` was accepted and an agent could create the config there. The path is now
  walked one name at a time, a link's target spliced in front of the names still to come and each
  name looked up like one the path spells. A path that passes through more than 40 links (the
  kernel's limit) is refused rather than guessed at. `outrig discard --session-dir` shares the
  walk. (#608)

## [0.2.3](https://github.com/tgockel/outrig/releases/tag/outrig-cli-v0.2.3) - 2026-11-09

The third patch release since 0.2.0, nearly all fixes. Several refuse input that used to be
accepted: `--config` on a subcommand other than `run`, `mcp` and `build`; a `view = "primary"`
sidecar that sets `no-new-privileges = false` or drops a capability the launcher needs; an `env` or
`build-args` key podman would misread; and a mount path containing `:`. `outrig mcp --listen`
refuses a request whose `Origin` is not its own (a client that sends none is unaffected), and
`--listen unix:<path>` refuses a socket another instance is serving. A relative `--volume` path is
read from the current directory, not the repo root, and the `image add` bootstrap defaults to no
outside a git repository. `outrig clean` and `outrig discard` look again before removing a
session's record. A build without the musl target keeps the default image's `fs` and `shell`
servers when the host has a static C library (#868). One known issue remains: at the line editor, a
byte that is not UTF-8 ends the session (#516). Piped and redirected input is unaffected.

### Changed

- **The built-in default image-config keeps its `view = "primary"` servers on a build without
  the musl target.** Such a build used to have no `outrig-enter` launcher, so `fs` fell back to a
  read-write bind mount of the workspace and `shell` was dropped. The `outrig` crate now builds
  the launcher statically for the build machine's own target when the musl target is missing, so
  both servers run as they do on a musl build, and they degrade only when that build fails too.
  The note printed then links https://tgockel.github.io/outrig/usage/no-musl.html rather than a
  `doc/` path an installed binary does not have. (#868)

### Fixed

- **A panic out of a session's root future no longer hangs `outrig` on stdin, ignoring SIGINT and
  SIGTERM.** `block_on_session` shuts its runtime down with `shutdown_background()` rather than
  an ordinary drop, because a REPL's or a stdio MCP transport's blocking stdin read can still be
  in flight and `Runtime::drop` waits for it with no timeout. That call ran only on the return
  path: a panic unwinding out of the session future skipped it and dropped the `Runtime` the
  ordinary way, so the process sat on the blocking read after the panic was reported, and tokio's
  signal handlers, installed but orphaned once the runtime they report to was gone, no longer
  ended it either -- only the other end of the pipe closing, or SIGKILL, did. The runtime now
  lives in a guard whose `Drop` calls `shutdown_background()`, so the unwind path gets the same
  treatment as the return path and the process exits promptly either way. No reachable panic site
  is known yet; this closes the gap before one is found. (#517)
- **`outrig image add`'s bootstrap no longer reads a `--global-config` that vanished while its
  "Configure outrig in this directory now?" prompt was up as an empty config.**
  `resolve_or_bootstrap` checked an explicit path once, before that prompt, and read the file
  after -- so a file removed in the window the prompt paces was read as missing and silently
  treated as an empty global config, same as #342's unconfigured case, and the wizard wrote a
  repo config whose agent has no model without saying why. The explicit path is now re-resolved a
  second time, right before the bootstrap reads it, so a file gone by then is refused with the
  same "--global-config <path> does not exist" error as one missing from the start; a path
  already missing before the prompt is still refused ahead of it, so a scripted run with nothing
  scripted for that prompt fails on the missing file rather than hanging on the question. `run`,
  `mcp`, `build`, and the session commands check and read the file in one pass with no prompt
  between, so they were never exposed. (#505)
- **`outrig clean` and `outrig discard` no longer delete the record of a session whose container
  started while the `[y/N]` prompt was open.** Both commands decided what was removable from a
  single liveness check taken before the prompt -- `owner_is_live` for the session's directory, or
  its container among a `podman ps -a` taken at the same time -- and removed unconditionally once
  the user answered, however long that took. A container started in that window (by `podman
  start`, or another tool) went unnoticed, and its record, `logs/`, and `outrig-enter` were
  deleted and reported as an ordinary removal, though the docs and `clean`'s own module comment
  said this never happens. Both commands now look again immediately before each record's removal:
  `clean` keeps the record and reports it the way a session the preview itself caught is kept,
  without failing the sweep; `discard` refuses with the same error it already gives before its
  prompt. The second look narrows the window between the check and the removal to the time
  between that look and the removal itself; it cannot close it. `clean`'s stray-container
  sweep is scoped the same way: a sidecar labeled with a session the second look retained is
  no longer carried into the `podman rm` batch that sweeps the containers of records
  actually removed this run. (#869)
- **`outrig clean` no longer stops and deletes a stray container that started while its prompt
  was open.** It chose strays from a `podman ps -a` taken before the prompt and then removed them
  with `podman rm -f`, which kills a running container, so one revived in that window was lost and
  reported as an ordinary removal. The removal is no longer forced: podman refuses a running
  container when it acts, and `clean` reports `kept container <name>: it is running or paused`
  and still exits `0`; a paused container counts as live. A removal that fails for another reason
  now prints podman's explanation. (#482)
- **`outrig clean`, `outrig ls`, `outrig logs`, and `outrig discard` no longer exit 0 having
  silently dropped their last line.** Each writes through tokio's `stdout`/`stderr`, which hands
  every write to a blocking-pool thread and returns before it lands; the command's own runtime
  shuts down right after its future resolves, and shutdown runs only the blocking pool's
  *mandatory* tasks, dropping a write no worker thread has picked up yet. On a loaded host that
  write could be the "no stopped sessions..." notice, a stray-container report, or the last row
  of a listing piped elsewhere. Each command now flushes its stdout and stderr before returning,
  on both the success and the error path. (#759)
- **The `config init` GGUF picker selects a split quantization as one row.** It listed every
  shard of a `*-00001-of-0000N.gguf` set separately, so choosing a set meant naming each one,
  and a pick that missed a shard validated, downloaded the rest, and failed at load because
  mistralrs refuses a set whose file count differs from its `split.count`. The listing now has
  one row per split set, and a number, the row's shard pattern, or any one shard's path takes
  every shard. A repo whose every quantization is split now has a default, the first set it
  lists in full; a set the repo lists only some shards of is marked as such and refused at the
  prompt. (#458)
- **Lines written while the `>` prompt is up no longer garble it.** The session watcher's
  container-death notice, `tracing` records, a background subagent's tool-call traces and
  failures, retry and failover notices, and the other stderr lines raised from outside the line
  editor landed on the row the editor believed it owned, so the next refresh painted from the
  wrong screen and the displayed prompt stopped matching the text about to be sent. They now go
  through one channel that writes at once when no prompt is up -- so ordering against a streamed
  reply is unchanged -- and holds them while one is, writing them when the read ends. A
  test pins that the modules which can run during a prompt write through it. (#439)
- **The repo-config walk no longer treats a config it cannot `stat` as absent.** A
  `.agents/outrig/config.toml` under a directory without search permission for the invoking
  user made `is_file()` false, the same as a missing file, so the walk went on past it: `run`
  and `mcp` took a config further up the tree (or none, with the current directory as the
  workspace), and `build` reported that no config exists. The walk now stops and names the
  config it could not examine and why, as `--config` has since #496; a directory or other
  non-file entry at that path still does not end the walk. (#829)
- **`image add` no longer risks overwriting `default-image` on a race in that same walk.** It
  decided whether to set `default-image` from a preliminary walk of its own, separate from the
  one `resolve_or_bootstrap` made moments later to actually resolve the root; a `stat` outcome
  that changed between the two could leave them disagreeing, so an existing repo's config was
  overwritten as though it had just been bootstrapped. `resolve_or_bootstrap` now reports
  whether its own call is the one that wrote the config, and that is what `image add` acts on,
  so there is only one walk to disagree with itself. (#829)
- **`outrig run` no longer prints rig's `INFO` lines between the prompt and the reply.** The
  default log filter was `info` for every target, so each turn printed rig-core's
  `Current conversation Turns`, `execute_tool`, and `Agent run finished` lines on stderr. The
  default is now `info,rig_core=warn`; `OUTRIG_LOG` and `RUST_LOG` still override it, so
  `OUTRIG_LOG=debug` shows them again.
- **Keys typed while a cancelled session tears down reach the shell afterwards.** When the
  primary container died (or a SIGTERM/SIGHUP ended the session) with the `>` prompt up, the
  line editor's read was left parked on the terminal until outrig exited, so whatever was typed
  during teardown -- seconds, while containers stop -- was taken by a thread that would never
  act on it. That read is now ended as the prompt is dropped, without taking a byte, and the
  input stays queued for the shell you return to. (#437)

- **`--session-dir` no longer leaves an orphaned record when it can't be
  registered.** `outrig run --session-dir <dir>` wrote `<dir>/session.json` and then
  linked `<session-root>/<sid>` to it; a root that could not be linked into -- not
  writable, or an id already taken there -- left the write in place anyway. The record
  stayed where `ls`, `clean`, and `discard <id>` could not find it, unfinalized, and a
  retry into the same directory was refused because of it, with nothing saying
  `discard --session-dir <dir>` was the way out. `create` now undoes the write when the
  link fails, so the directory is left as it was found and a retry succeeds once
  whatever blocked the link is fixed. (#431)

- **`--config` reports a file it cannot examine as what it is.** A `--config` path whose
  `stat` failed for any reason -- a directory without search permission, say -- was called
  "not an existing file", which sends the user looking for a file that is there. That message
  now stays for a path that is absent or not a regular file; any other failure reads
  `--config <path> cannot be read: <cause>`. (#496)

- **A `--session-dir` inside the session root no longer lists twice or breaks `clean`.**
  `outrig run --session-dir <session-root>/x` wrote the record into `x` and linked
  `<session-root>/<sid>` to it, so the root held two entries for one record: `outrig ls`
  showed it twice, a substring of its id was "ambiguous" with itself, and `outrig clean`
  removed it and then failed stat-ing the second row, exiting 1 before its container and
  build-container sweeps ran. `--session-dir` now refuses a path at or under the session
  root, naming it; `outrig ls`/`logs`/`discard`/`clean` read a plain directory a root-level
  link resolves to as the one session it is, for a record written this way before the fix.
  (#429)

- **A config file outrig refuses is named in the error.** `error: TOML parse error at line 2,
  column 14` left the reader to work out which file the excerpt came from, with the global
  config and a repo (or `--config`) file both in play; it now reads `error: ci/outrig.toml:
  TOML parse error ...`, as each load warning already named its file. The repo-only rules,
  which say "repo config", name the file that broke them too. The config reference says so.
  (#413)

- **A subcommand that does not read `--config` now refuses it instead of ignoring it.** The
  flag is global, so `init`, `config init`, `image add`, `image init`, `image build`,
  `image inspect`, `design prompt`, `mcp self`, `ls`, `logs`, `discard`, and `clean` all
  accepted it and carried on as if it were absent -- `outrig --config ci/outrig.toml image
  add foo` wrote `[images.foo]` into the repo's own `.agents/outrig/config.toml`, and the
  next `outrig --config ci/outrig.toml build --image foo` read `ci/outrig.toml` and reported
  no such image. Each now stops before prompting or writing, naming itself and saying that
  only `run`, `mcp`, and `build` read the repo config. `doc/reference/cli.md` no longer calls
  `--config` accepted by every subcommand. (#412)

- **`outrig run` names the provider's finish reason for a reply it cannot use.** A reply
  ended with `content_filter` and no content used to read only "Response contained no
  message or tool call (empty)" in the retry line and the final error, which looked the same
  as a broken endpoint. Both now lead with `finish reason content_filter:` (or `length`,
  `refusal`, ...) when the body names one. (#742)

- **The `image add` bootstrap no longer defaults to configuring a directory that is not in a git
  repository.** Enter at "Configure outrig in this directory now?" in `$HOME` wrote
  `host-path = "."` there, so every later `outrig run` below it mounted the home directory
  read-write. The prompt now names the directory that becomes the workspace and defaults to no
  unless a `.git` is in it or above it. (#408)

- **`outrig image init` preserves an existing README, even with `--force`.** A project
  README no longer blocks scaffolding or gets replaced by the template. `--force` only
  regenerates `Dockerfile` and `image.toml`; a missing README is still created. (#406)

- **`outrig init`, `config init`, and `image add` read plain lines on `TERM=dumb`, `cons25`,
  and `emacs`**, as `outrig run` already did, instead of opening dialoguer's arrow-key
  pickers. Both now share one list of such terminals. The line-based pickers accept `none`
  to clear a default, so "MCP servers" can still be left empty there. (#438)
- **Files the wizards write now follow the umask, and `--force` keeps an existing file's
  mode.** `config.toml`, `Dockerfile`, `image.toml`, and `README.md` were always created
  `0600`, so a group-shared checkout could not read them, and a forced rewrite reset a `0644`
  file to `0600` (which also changed the Dockerfile's image cache key). (#405)
- **An interrupted `outrig init` no longer leaves a `default-image` naming an image that was
  never scaffolded.** The bootstrapped repo config used to carry `default-image` from the end
  of phase 2, so Ctrl-C or EOF at "Base image" left `outrig run` failing with `default-image
  ... does not match any [images.<name>]`. The key is now written by `image add`, in the same
  write as the first image's block and Dockerfile. (#404)
- **`outrig init --force` now rewrites an existing global config, as the docs always said it
  did.** Phase 1 (`~/.outrig/config.toml`) used to skip and log "using existing global
  config" regardless of `--force`; only the nested `config init`/`image add` calls honored
  it. `--force` now rewrites phase 1 the same way it already rewrites phase 3 (the
  image-config loop). Phase 2 (the repo config) is unaffected -- it still has no safe
  "rewrite" semantic, since the file may hold tuned `[images.*]` blocks `init` knows
  nothing about -- and the docs are corrected to say so plainly rather than claim every
  nested write is forced. (#403)
- **A `view = "primary"` server's capabilities can no longer come back through a setuid binary,
  and a `cap-drop` its launcher needs is refused when the config is read.** `outrig-enter` becomes
  the session's uid/gid before it execs the server, and now sets `no_new_privs` there as well, so
  `su`, `mount` or any other setuid-root or file-capability binary the server starts gains neither
  the uid nor `CAP_SYS_ADMIN`/`CAP_SYS_PTRACE`, whatever the sidecar's `[security]` block says.
  That makes `no-new-privileges = false` on a `view = "primary"` sidecar meaningless, so it is
  refused. A `cap-drop` of `SYS_ADMIN`, `SYS_PTRACE`, `SYS_CHROOT`, `SETUID`, `SETGID` or `ALL` on
  one is refused too, naming the capability: it used to start the sidecar and fail in the launcher,
  with a `setns` hint that blamed the wrong capability. (#398)
- **An image built while its context changed is no longer saved under the old key.** The cache key
  is hashed before `buildah build` starts, and buildah reads the context as each `COPY` runs, so a
  file saved during an earlier `RUN` landed in an image tagged with the key of the content before
  the edit, and restoring that content later was served the edited image. The key is now hashed
  again when the build ends; if it moved, the build is discarded and nothing is tagged. `outrig
  build` fails with `image "<name>": its Dockerfile or build context changed while it was
  building`, and a session or sidecar that needed the image ends before its container starts.
  Running the command again keys the edited content. (#392)
- **The network interceptor attaches to the primary before its process runs.** An image that sets
  an `ENTRYPOINT` -- which `containers.md` asks nobody to do, and which podman gives `sleep
  infinity` as its arguments -- ran it the moment the primary started, and a session attached the
  interceptor to the primary last: after its user bootstrap, after every sidecar's image had been
  ensured, a cold build included, and after every sidecar had started. Whatever that entrypoint
  sent in that time was outside audit mode's record of every connection and filter mode's policy.
  With `--network audit` or `--network filter` the primary is now created and initialized, the
  interceptor started and attached to it, and only then is it started; `starting network
  <mode> interceptor` prints inside `starting container`, before `container ready`, and the
  sidecars are attached afterwards as before. A network mode or attach that cannot be honored now
  ends the session before the user bootstrap, the MCP label read, or any sidecar start. The
  default mode is unchanged. A sidecar whose servers are `podman exec`'d is not held, and still
  starts before it is attached. (#395)
- **A repo-declared mount is bound at the path the guard checked.** The guard that refuses a repo
  config mounting the home directory or the global config canonicalized each host path to compare
  it, then threw the result away; Podman re-resolved the original spelling after image
  preparation, so a session that could write the repo could swap a symlink in that window. The
  checked canonical path is now what is mounted, and it is looked at again just before the
  container starts, which refuses a launch whose path was replaced meanwhile. A path that resolves to a name that is not
  valid UTF-8 is refused, since the bind would render it as a different directory. (#604)
- **A subagent whose task panics no longer leaves its parent waiting forever.** The round loop
  never returns, so a panic inside it is the one way a subagent's task ends on its own, and tokio
  contains a panic without telling anyone. The subagent stayed registered as running with its
  channel still open: `outrig__get_result` and `outrig__wait_results` blocked until Ctrl-C, while
  `outrig__subagent_send` already refused the same subagent as no longer running. The task now
  catches the panic and moves the subagent into an ended state that wakes whoever is waiting and
  reads as an error every time it is asked, naming the remedy: release it and launch a new one. A
  report it made before the panic is still read first, and `outrig__subagent_send` refuses it at
  once. The panic is traced on stderr under the subagent's label and recorded in its transcript.
  A subagent that release or shutdown aborts is not reported as ended. (#385)
- **Two launches that draw the same session id no longer share a directory.** A session's
  directory was made with `create_dir_all`, which succeeds on one that exists, so a launch whose
  id another launch already held wrote its `session.json` over that launch's -- one in 65,536
  for each pair started in the same second. Its `podman run --name outrig-<id>` then failed on
  the name, and ending that launch stamped `exit_code: 1` and an `ended_at` onto the record of
  the session that was still running. An id held by a `--session-dir` link did the same through
  the link, which `create_dir_all` follows: the record replaced was the one in the user's own
  directory. The directory is now created exclusively, which is the claim on the id, and a
  launch that finds it taken draws another. Ids also carry eight random hex digits instead of
  four, which is what separates two launches no directory can tell apart: under different
  `--session-root`s, which share podman's container names, one same-second pair in four billion
  now draws the same id rather than one in 65,536. Sessions already on disk keep their
  four-digit ids and read as before. A `--session-dir` launch is not drawn for again: its record
  is in its directory by the time the link under the root finds the id taken, so it still fails
  there (#431), and eight digits make that as rare. (#382)
- **`validate_config` holds a fragment to the rules of the file it is for.** The tool ran only
  the checks a *merged* config is held to, which is the half that cannot tell which file
  declared what -- so a repo fragment setting `session-root`, `model-cache-root`, a `[network]`
  policy key, `[repo].env-allow`, or a provider carrying an `api-key` came back `valid: true`
  even though `outrig run` refuses that file at load. An AI authoring a config over `outrig mcp
  self` got the error only after the user had installed what the tool approved, and in the place
  least able to explain it. The fragment is now checked as a repo config by default -- the file
  this surface exists to help write, and where an `[images.<name>]` block goes -- and a
  global-only key is refused with `code: "repo_config_invalid"`, the loader's own message naming
  the key, and a note that `scope = "global"` is how to check it as the global config instead.
  `scope` skips exactly those repo-only rules and nothing else, so an image block, which is
  valid in either file, validates the same whichever way it is sent. `validate_image_toml`,
  which takes a whole `image.toml` and has no scope to pick, no longer shares the argument type
  and refuses a `scope` it would have ignored.
- **A connection that fails while reading a `200` body no longer ends a turn as unrecovered.**
  `RetryingHttpClient` only retried a failure `send()` itself raised -- a reset mid-body or a
  request timeout while the body was still arriving surfaced instead from the lazy body rig
  polls afterwards, outside the retry loop entirely, as a single unretried `HttpError`. Because
  that class is exactly the one the retry loop is supposed to exhaust before giving up, the
  REPL reported "LLM endpoint failed and did not recover" for a failure that had, in fact,
  never been retried at all. The loop now reads the body itself before handing it to rig, so a
  failure partway through it is retried the same as any other transient one, on the same budget
  and backoff. (#379)
- **`outrig mcp --listen unix:<path>` refuses a socket another instance is serving, and creates
  its own `0600`.** The path was cleared unconditionally: a second `outrig mcp` on the same
  socket unlinked the first one's name and bound its own, leaving that instance running and
  holding its container with nothing able to reach it, while its clients were silently rehomed
  onto the second. outrig now connects to an existing socket first -- a refused connection is a
  socket whose process is gone, and that one is still cleared; a connection that succeeds is a
  live server, and the command fails naming the path. A socket this user cannot probe at all is
  refused too, because the alternative is cutting off a server that may well be running. The
  socket is also published `0600` rather than `0777 & ~umask`, which under the common umask of
  `002` handed every member of the user's group a route to the container's tools, where the
  docs call filesystem permissions the access boundary. The mode is set on the socket before
  `bind` gives it a name, so the name never exists under a wider one. The probe is nonblocking:
  a listener that has stopped accepting with a full backlog answers a blocking connect with
  neither success nor refusal, which would have wedged startup on the runtime thread with the
  container already up and signals unable to advance teardown. The mode is applied through an
  inode pinned with `O_NOFOLLOW`, never by name, so a socket entry replaced in a directory
  another user can write is refused rather than followed into a `chmod` of an unrelated
  file. (#374)
- **`ls`, `logs`, `discard`, and `clean` survive a global config that does not load.** These
  four need exactly one key from it, `session-root`, and read no repo config at all -- but a
  TOML syntax error anywhere in that one machine-wide file, or a value the loader refuses rather
  than sets aside, failed the command over something sessions do not depend on, so a global
  config mid-edit cost the user every session command. They now fall back to reading that key
  alone, warn on stderr that only it was taken and that `outrig run` still refuses the file, and
  carry on. The fallback never invents a root: it takes only a `session-root` the damaged file
  states outright -- one plain string, nothing the parser had to repair, and the file's only
  mention of the key -- and a file whose text cannot be declaring the key falls back to the
  default. Anything in
  between fails the command as before, because a root that is not the operator's would have
  `clean` sweep a directory holding no records, where every container outrig labeled reads as a
  stray. `run`, `mcp`, and `build` are unchanged and still refuse the file. (#384)
- **A mid-round steer now reaches the subagent transcript.** `outrig__subagent_send` to a
  running subagent rides to the model on its next tool result, and the round's history keeps
  it there -- but nothing wrote it to `subagent-<name>.log` on its own, so reading the
  transcript afterwards showed the round act on a message no line named: it would answer, call
  a different tool, or abandon its task mid-stream with no visible cause. Each steer the round
  actually delivered is now recorded as its own `--- steer ---` block, in delivery order,
  right before the round's reply -- one a failed turn took the delivery back on is not recorded
  as read, the same way it is not delivered. (#386)
- **A subagent's model-layer stderr lines carry its label.** Everything a subagent's round
  printed *above* the model was labeled already, but the lines from beneath it were not: a
  retry, a move to the next candidate of an alias chain, and the report for a turn that
  produced no text and no tool call all reached stderr naming no one. With two subagents in
  flight, a reasoning-only turn in one printed `[outrig] the model produced no text...` among
  the parent's traces, attributable to nothing. Those lines now carry the subagent's path in
  the column its tool-call traces use -- `[outrig]   [parent-a/audit] ...` -- because the label
  is scoped to the turn rather than stored on the model, which the in-process registry shares
  between every agent naming that row. The primary agent's lines are unchanged. (#381)
- **`outrig mcp --listen` validates the `Origin` header.** The MCP transport spec says a
  server MUST check it; rmcp's default allowlist is empty, which *disables* the check rather
  than failing closed, so every origin was accepted. Nothing turned that into a drive-by tool
  call today -- rmcp requires `Content-Type: application/json` on POST, which puts a CORS
  preflight in front that the service answers with 405 -- but one upstream change to CORS or
  content-type handling would have made a loopback listener a page's route to `shell__exec`.
  A loopback listener now accepts only the origins that name itself, port included, and
  refuses every other with `403`, another local port among them: a page on
  `http://localhost:3000` is as cross-origin as one on the internet. A non-loopback bind or a
  Unix socket is reached under a name outrig cannot know, so it recognizes no origin as its
  own and refuses every one. A request carrying no `Origin` is served in all cases, which is
  what every non-browser client sends, so editors, CLIs, and scripts are unaffected. (#372)
- **A `[sidecars.<sc>.security]` error names the sidecar, and a whitespace-only `image-name` is
  refused at load.** A security rule that failed in a sidecar block reported it as ``image
  "sidecars.tools": ...``, pointing at an `[images.<name>]` block that does not exist; it now
  reads ``sidecar "tools": ...``. An `image-name` of nothing but blanks also used to pass
  validation and fail later at launch as podman's `image not known`, where a sidecar's `image`
  was already refused; both are now refused when the config is read, naming the key. (#378)
- **An `env` or `build-args` key podman would misread is refused when the config is read, and
  `--env` refuses one as it parses.** podman and buildah split each entry at its first `=`, so
  `env = { "A=B" = "c" }` set `A` to `B=c`, and an empty key reached podman as `--env =x` and
  failed the first MCP connect with the engine's message rather than the config's. `run`, `mcp`,
  and `build` now refuse a key that is not `^[A-Za-z_][A-Za-z0-9_]*$` while validating, naming
  the image, the server, the key, and the file that declared it; `--env KEY=VALUE` and
  `--env SERVER:KEY=VALUE` refuse one in argument parsing, as they already refused an empty key.
  The value still keeps its own `=` -- the split is at the first one, and only the key is held
  to the grammar -- and a lower-case key is fine: it names a variable inside the container,
  not in your environment. An image's `org.outrig.mcp` label and a standalone `image.toml` are
  held to the same rule, so `outrig image build` refuses a key before stamping it. (#369)
- **`outrig ls` lines its columns up around a name that is not plain ASCII.** Column widths were
  measured in bytes while the padding that applied them counted `char`s, so a multi-byte
  image-config name threw the table off twice over. An `IMAGE` cell is the key of an
  `[images.<name>]` block, and for an `image-name` config that key is only a label held to no
  grammar -- any UTF-8 the user wrote. Because the widest cell sets the column, one such name
  misaligned every *other* row as well, not just its own. Widths are now counted in terminal
  display columns and the padding is applied in the same unit, so a double-width character (any
  CJK name, an emoji) costs the two columns it occupies rather than one or three. The `EXIT` cell
  of a symlinked row is padded the same way, so the `-> <target>` suffixes line up under each
  other. A cell wider than its column still pushes its own row out rather than being cut. (#371)
- **`outrig mcp --attach` proxies the servers its container's image declares, not the ones its
  tag now declares.** The primary's `org.outrig.mcp` label was read by image tag, and a tag is a
  pointer: a pull of a re-pushed `registry/x:latest` re-points it while the container someone
  started from the old image goes on running it. Attaching after such a pull merged the new
  image's servers into a container that cannot run them -- commands it does not have, and `env`
  held only to the new image's declarations -- which surfaced as servers failing to start, or
  worse, as a different tool set than the session believed it had. The label is now read off the
  image the container is running, by the engine's id for it. A fresh `outrig run`/`outrig mcp`
  has a much narrower window for the same race and takes the same path. Repo-local build images
  are named by a content hash and were never affected, and the image a session reports is still
  the tag it asked for. (#370)
- **A relative `--volume` host path is read from the directory you ran outrig in.** It was
  resolved against the repo root -- the directory holding `.agents/outrig/` -- because a mount
  built from the flag carries no config file to resolve against, and the launch path falls back
  to the repo root for such an entry. A shell reads a relative path from the current directory,
  so `outrig run --volume data:/data` issued from a subdirectory of a repo mounted the repo's
  `data/` when the user meant the subdirectory's: silently the wrong directory when both exist,
  and a refusal naming a path nobody typed when only the intended one does. The flag now
  resolves against the current directory, before the mount rules are checked, so the existence
  check and every diagnostic speak of the directory the flag means. Absolute paths are
  unaffected, a leading `~` is still your home directory, and a `[[workspace.mounts]]` entry in
  a config file still resolves against the file that declared it. (#367)
- **A config mount path containing `:` is refused when the config is read, not by podman at
  launch.** `workspace.host-path`, `workspace.container-path`, and either half of a
  `[[workspace.mounts]]` or `[sidecars.<sc>.mounts]` entry render into podman's
  `-v <host>:<container>:<options>`, so a `:` in a path made a fourth field podman rejected
  when it created the container -- after the image was built or pulled, naming neither the key
  nor the file. `run`, `mcp`, and `build` now refuse it while validating, naming the path and
  the file that declared it. A path that spells none but *resolves* through a directory whose
  name has one -- the repo root, or the directory of the declaring file -- is refused as the
  session starts instead, by the same launches that mount: `outrig mcp --attach` borrows a
  running container and serializes no mount, so it still works from such a directory. A host
  directory whose name contains `:` cannot be mounted: podman's `-v` offers no way to escape
  one. (#365)
- **`outrig clean` and `outrig discard` no longer remove a session whose image is still
  building.** Both decided a session was live by looking up the container named in its record,
  and that container does not exist until the image is built and started -- minutes, for a cold
  build. Until then the record looked like a finished session that never got an `ended_at`, so
  `outrig discard <id>` removed it, and so did an `outrig clean` whose `--older-than` reached
  its start time, pulling `session.json` and `logs/` out from under a launch that was still
  running. Both now also ask whether a live process is holding the session directory: the
  launching process claims it as it writes the record and releases the claim only once teardown
  has finalized it, so a session is protected for the whole of its life, from before its
  container exists to after its last container is stopped. The claim is a lock on the directory,
  held by an open file descriptor and nothing on disk, so it leaves no fourth name in the
  session directory and the kernel releases it however the process dies, SIGKILL included. A
  record left unfinalized by a killed launch therefore stays removable, as before. On a
  filesystem that does not support these locks -- some network mounts -- no claim is taken and
  neither command's behavior changes. (#366)
- **A released subagent's last transcript record cannot land under its relaunch's header.**
  Records were written through `tokio::fs`, which hands the bytes to a blocking thread and leaves
  only `flush` to wait for them. Releasing a subagent aborts its task, which dropped that wait and
  not the write, so a name launched again in the same registry before the write landed appended
  its header to the same `subagent-<name>.log` first, and the released subagent's record read as
  the relaunch's. Nothing is known to have triggered this: it takes a release and a same-name
  relaunch while the write is still waiting for a thread, and only the transcript was affected,
  not what the parent reads. Each record is now written in the call that issues it, so a release
  cannot separate the two. (#307)
- **`outrig clean` leaves a stray container whose creation time it cannot read.** The stray sweep
  gave such a container the Unix epoch for a creation time, so it counted as older than any
  `--older-than` and `podman rm -f` removed it, even one created a second ago. A creation time it
  cannot read is a `Created` that is missing, is neither an integer nor an RFC 3339 string, or is
  at or before the epoch; podman writes an unset time as Go's zero time, `-62135596800`. No
  supported podman is known to report one for its own containers, so nothing is known to have
  triggered this. Such a container is now left alone and listed under
  `skipped labeled containers with no creation time`, as `--build-containers` already treats a
  working container. A `Created` that is an RFC 3339 string is now read as that time instead of
  as 1970. (#276)

## [0.2.2](https://github.com/tgockel/outrig/releases/tag/outrig-cli-v0.2.2) - 2026-10-20

The second patch release since 0.2.0. Most of it is fixes, and the `outrig run` prompt becomes a
line editor on a terminal (see **Added**). Several fixes refuse a config that used to load,
because it could give an agent your credentials or write access to the global config. A repo
config, or an image's `org.outrig.mcp` label, may reference only the host variables the global
config's `[repo] env-allow` lists, and that list is empty by default. A repo config may not
declare a provider that carries an `api-key`. A workspace outrig picks may not contain the global
config, and the walk up from the current directory takes only a config you own. A container no
longer inherits the host's proxy variables, and a `--global-config` path that does not exist is
an error. One known issue: at the line editor, a byte that is not UTF-8 ends the session (#516).
Piped and redirected input is unaffected.

### Added

- **`outrig clean --unreadable` removes session records outrig cannot read.** Without it, `clean`
  (even with `--yes`) leaves such a record and names it. Aged by the start time in the directory
  name; an entry whose name is not a session id is never removed, nor is a record cut off before
  it names its container (an attach session borrows one), which `discard` removes.
- **The `outrig run` banner names the endpoint.** A `[outrig] base-url:` row follows the
  `agent:`/`model:` line for an `openai` or `anthropic` provider, so where the session's key goes
  is on screen before the first turn; the provider *style* on the line above reads the same for
  any two endpoints speaking one wire format. Credentials embedded in the URL
  (`https://user:secret@proxy.example`) print as `***@`. An in-process `mistralrs` model prints
  no such row.
- **The `outrig run` prompt is a line editor.** On an interactive terminal it has readline-style
  editing -- `Ctrl-A`/`Ctrl-E`, `Ctrl-W`, `Ctrl-K`, word motion -- and `Up`/`Down` recall of the
  prompts typed earlier in the session, with `Ctrl-R` to search them. Recall is in memory for the
  length of the session: **outrig writes no history file**, so nothing typed at the prompt is
  persisted. `/reset` still clears conversation history and does not touch prompt recall.

  The prompt and the echo of what is typed now go to the controlling terminal rather than to
  stderr. That is what keeps `outrig run > out.txt` capturing only the model's replies, and it
  additionally means `outrig run 2> err.txt` no longer swallows the prompt.

  Two behavior changes to know about. A multi-line paste now arrives as **one** prompt with the
  line breaks intact, where it previously became one turn per line. And `Ctrl-C` at the prompt
  discards the typed line rather than raising a signal; a second `Ctrl-C` with nothing entered in
  between still exits, and `Ctrl-C` during a turn is unchanged.

  Scripted use is unchanged: piped stdin, a redirected file, a terminal on stdin other than the
  one you are typing at, and `TERM` set to `dumb`, `cons25`, or `emacs` all keep the previous
  line-at-a-time reader. `RUST_LOG=debug` does not record what you type: the editor's own debug
  output stays at `warn` unless the filter names `rustyline`. See
  [Line editing and history](../../doc/usage/run.md#line-editing-and-history).
- **`call-timeout-secs` and `mcp-call-timeout-secs` set how long a tool call may run.** A
  `tools/call` that outlives its deadline is cancelled at the server and comes back to the model
  as a timeout error; the session goes on. The deadline is the server's own `call-timeout-secs`
  (on the table form of an `[images.<name>.mcp]` entry, or in an image's `org.outrig.mcp`
  label), else the top-level `mcp-call-timeout-secs` (either config file; repo wins), else 600
  seconds. Both accept 1 to 3600. Raise it on a server whose tools run builds or test suites. A
  primary-hosted entry's key is part of the image's stamped label, so changing it rebuilds a
  repo-built image, as changing its `env` does. See
  [What if a server hangs?](../../doc/concepts/mcp-servers.md#what-if-a-server-hangs) (#338).

### Changed

- **The network docs state two limits of a hostname rule.** A hostname `deny` does not stop a
  container that reaches an address by literal IP and announces no name, and a hostname `allow`
  grants the address its name resolved to, so any other site served from it. Both were always
  so; nothing in the policy changed. See
  [What a hostname rule matches](../../doc/reference/config.md#what-a-hostname-rule-matches).
  (#362)

- **A config key outrig does not know is a warning, not an error.** A global config shared with
  a newer outrig -- the 0.3 line's `[events]`, a model's `context-window`, a provider's
  `role-alternation` -- stopped every command that reads config, `run`, `mcp`, `build`, `ls`,
  `logs`, `discard`, `clean`, and `init` among them, at ``unknown field `events` ``. Each now
  prints ``[outrig] warning: <file>:<line>: unknown key `events`, ignored`` on stderr and goes
  on, whichever config file the key is in. In the global config a value outrig cannot read -- a
  wrong type, an unknown `style`, a missing required key -- is skipped the same way, with the
  smallest entry holding it (one mount of a mount list, but never one element of an argv); in a
  repo or `--config` file it is still an error, which names a misspelled required key. A warning
  comes before any validation error it explains: a misspelled `provider` is warned about, then
  its model is refused for having none. Still errors: anything in `[network]` or a `security`
  table, a TOML syntax error, and an unquoted dotted name such as `[models.opus-4.7]`. `outrig
  mcp self`'s `validate_config` returns the warnings in a new `warnings` array. (#507)

- **A cache miss during `outrig run` and `outrig mcp` startup shows the build as it happens.**
  `[outrig] ensuring image <tag>` used to be followed by silence for as long as `buildah build`
  took, which on a first run looked like a hang. The build's output (or the `podman pull` for an
  `image-name` config) now streams to stderr as `[buildah]` / `[podman]` lines between
  `ensuring image` and `image ready`, without `--verbose`; `-v` still adds the command lines and
  `container.log`, and each line appears once. Sidecar images report `ensuring sidecar image
  <name>` / `sidecar image ready: <tag> (..)` and are ensured one at a time so two builds never
  interleave, while their label reads stay concurrent. stdout is untouched, so `outrig mcp`'s
  JSON-RPC channel is unaffected, and a failed build no longer repeats its output inside the
  error. (#478)

### Fixed

- **An image's `org.outrig.mcp` label may reference only the host variables the global config
  allows.** A server a label declares can put `${VAR}` in its `env`, and any variable in your
  environment resolved: the label comes from a Dockerfile in the repo, which the agent can edit,
  or from an image the repo names, and the `[repo] env-allow` list that holds a repo config file
  did not see it. `outrig run` and `outrig mcp`, `mcp show-merged` included, now refuse a label
  entry that references a variable the list omits when the session starts, naming the server, the
  `env` key, the variable and the image. That is before any sidecar starts or any server runs, so
  the variable is never read. It covers the primary image's label and each named sidecar's,
  whoever named the image: your global config and `--image` too. A server your config declares by
  name still replaces the label's whole entry, so a repo-built image -- whose label `outrig build`
  stamps with a copy of every config entry -- starts as before. If an image of your own
  references a variable, such as one built by `outrig image build` from an `image.toml` with
  `${DB_TOKEN}`, list it once:

  ```toml
  [repo]
  env-allow = ["DB_TOKEN"]
  ```

  `--env` values and the live test of `outrig image build` are not held to the list. Fixed in
  `outrig`; see that crate's changelog. (#624)
- **A repo config file may reference only the host variables the global config allows.**
  `outrig run`, `outrig mcp`, and `outrig build` refuse a `${VAR}` in `build-args` or in an MCP
  server's `env` that `.agents/outrig/config.toml`, or a `--config` file, declares, naming the
  image, the key, the variable and the file, unless the variable is listed in the new
  global-only `[repo] env-allow` of `~/.outrig/config.toml` or a `--global-config` file. Before,
  any variable in your environment resolved, so a cloned repo -- or one whose config the agent
  edited during the previous session -- could hand `GITHUB_TOKEN` or a cloud credential to a build
  of its own Dockerfile or to a server command it chose. The list is empty by default, so a repo
  that references a variable needs it added once:

  ```toml
  [repo]
  env-allow = ["GITHUB_TOKEN"]
  ```

  A variable on the list is the repo's to route, so list only what you would hand to everyone who
  can change that repo's config, the agent included. `--env` values, the images in your own global
  config, and literal values are not held to the list. A global `env-allow` that is misspelled or
  not a list is set aside with a warning, printed before the refusal it causes. Fixed in `outrig`;
  see that crate's changelog. (#444)
- **A workspace outrig picks can no longer contain the global config.** With no config declaring
  `[workspace] host-path`, the workspace is the repo root, or the current directory when there is
  no repo config, and it is mounted read-write. Only the home-directory rule (#411) judged it, so
  `outrig run` or `outrig mcp` from a directory that held the global config file, was its
  directory (`cd ~/.outrig`), or held a directory its path is looked up through, such as a
  symlink, let the agent rewrite the provider `api-key`, `[network]` policy, and `session-root`
  the next session loads. Such a session is now refused before anything starts, naming the
  directory, why, and what chose the workspace. A workspace the global config declares, and
  `--volume`, are unchanged. A global config kept inside a project (a dotfiles repo, or an
  `XDG_CONFIG_HOME` under the project) has to move out of it, or declare `host-path` in the
  global config (#609).
- **`outrig run` and `outrig mcp` report the MCP configuration step at startup again.** Nothing
  was printed between `container user ready` and `MCP <server>: initializing`, though that stretch
  reads the images' `org.outrig.mcp` labels, ensures sidecar images, and builds the placement
  plan, so a malformed label, two labels claiming one server name, a sidecar image that would not
  build, or an `--env SERVER:...` naming an undeclared server printed its error directly under
  `container user ready`, as if the user bootstrap had failed. The step is bracketed by
  `reading and merging MCP configuration` and `MCP configuration ready: <n> servers (<elapsed>)`
  again, as `doc/usage/run.md` shows, and the page's other stale startup lines (`resolving agent
  and image-config`) now match what is printed (#269).
- **A subagent's transcript now says which model answered when a model alias failed over.** The
  transcript header, the launch trace, and the tool result name the alias's first candidate, so a
  subagent whose calls moved to a later candidate (head rate-limited, down, or refusing its key)
  was attributed to a model that wrote none of it, with no trace of the move but stderr. Each round
  that a later candidate answered now writes an `--- answered by ---` block naming every model that
  answered a call in it, in alias order; the header still names where the subagent started. A
  subagent that never left its first candidate, or a launch under a single model, is unchanged
  (#265).
- **A repo mount can no longer cover a directory the global config's path passes through
  read-write.** The #445 rule compared a mount with where that path resolves today, but the next
  session resolves it again, so an agent that could write a directory in it could redirect it: by
  replacing a symlink there, or by creating a missing component that a `..` after it had popped
  (`XDG_CONFIG_HOME=/t/a/absent/../../conf` with `/t/a` mounted), and `config.toml` was then read
  wherever the agent chose. A read-write repo mount covering such a directory is refused, naming
  it and the path (#605).
- **A repo config can no longer mount your home directory or the global config read-write.** A
  repo `[workspace] host-path`, `[[workspace.mounts]]`, or sidecar mount covering `$HOME` (or an ancestor), or a
  read-write one covering the global config file or its directory, is refused, naming the file
  that declared it. Such a mount would let an agent rewrite the global config -- providers,
  `[network]`, `session-root` -- for the next session. Mounts declared in the global config and
  `--volume` are unchanged. A repo that declared `host-path = "~"` now needs it in the global
  config (#445).
- **A glibc `view = "primary"` sidecar no longer loads the primary's `/etc/ld.so.preload`.** Fixed
  in `outrig` (#268). glibc's loader reads that file on every start, and inside the primary's mount
  namespace it was the primary's: a library it listed was loaded into the sidecar's server, and one
  built for a newer glibc than the sidecar's stopped the server from starting. For a payload whose
  loader is not musl's, the launcher now masks the file with `/dev/null`: the primary keeps it, and
  the server, and everything the server starts, sees it empty, until the primary replaces the file
  after the start, which takes the mask with it. A musl or static payload is unchanged. See
  [Primary filesystem view](../../doc/concepts/mcp-servers.md#primary-filesystem-view) and the
  `outrig` changelog.
- **A local model's cut-off turn names its finish reason and ceiling.** With `local-llm`, a turn
  that produced no text and no tool call -- in practice a reasoning model cut off at `max-tokens`
  inside its `<think>` block -- was reported without the line a remote turn gets, so it was told
  only that such a cut-off "usually" means the output-token ceiling, not which one. It now gets
  that line first: `[outrig] the model produced no text and no tool call this turn (provider
  finish reason: "length"); the request carried max-tokens = 256.`, or "the request carried no
  max-tokens, so the provider's own default applied" when none was set. A local row in a model
  alias chain is reported the same way (#459).
- **A session record that does not parse can be removed, and no longer blames the configuration.**
  `outrig discard <sid>` and `discard --session-dir` remove it after the usual confirmation,
  which says why it is unreadable, and the refusal elsewhere reads `session record <path> is
  unreadable: ...` instead of `error: configuration: ...` (#261).
- **A `--session-dir` link whose directory is gone is no longer invisible.** `outrig ls` reports
  it, `outrig discard <sid>` and `discard --session-dir <gone-dir>` remove it, and `outrig clean`
  removes one older than the cutoff. `outrig logs <sid>` says the directory is gone instead of
  claiming no session matches. `outrig discard --session-dir` also now removes the
  `<session-root>/<sid>` link it leaves behind, which means it resolves the session root like
  `discard <sid>` does (#260, #278).
- **`outrig clean --older-than` rejects a non-ASCII unit instead of panicking.** A value ending in
  a character wider than one byte (`7д`, `7日`, `é`) split the string inside that character and
  panicked (`end byte index 2 is not a char boundary`), exiting `101`, where every other bad
  duration is a usage error that exits `2`. It is now that usage error: `7д` and `7日` get
  `duration unit must be one of s, m, h, or d`, and a lone `é` gets the same too-short message a
  lone `d` does. (#364)

- **`model-cache-root` is where a `model-id` GGUF is downloaded.** With `--features local-llm`, a
  `style = "mistralrs"` model that named a Hugging Face repo with `model-id` was fetched into
  Hugging Face's own cache -- `$HF_HUB_CACHE`, else `$HF_HOME/hub`, else
  `~/.cache/huggingface/hub` -- whatever `model-cache-root` said. mistralrs-core 0.8.1 replaces the
  cache it is handed with that one whenever a home directory resolves, so the key never worked:
  pointing it at a large volume still filled the home directory, and clearing
  `~/.cache/outrig/models` freed nothing. outrig now downloads the `model-file` entries itself, into
  `model-cache-root`, and hands mistralrs the directory they landed in, as it does for a
  `model-path`. The repo's `generation_config.json`, which names stop tokens a GGUF may not (Llama
  3's `<|eom_id|>`), comes with them when the repo has one. All of it comes from the commit the
  revision is at when the download starts, so a branch that advances mid-download cannot split a
  model between two snapshots.

  Three things change with it. A model already in the Hugging Face cache is downloaded again, once,
  into `model-cache-root`; the old copy is neither read nor removed, unless the key points at that
  cache (`model-cache-root = "~/.cache/huggingface/hub"`). The directory needs a filesystem that
  supports symbolic links, which the Hugging Face cache layout uses. And a model already in the
  cache is used as it is: `generation_config.json` is fetched only along with a download, so a model
  that another tool cached without it stays without it, and a cached model loads with no network.
  mistralrs also pulled a repo's `chat_template.json`, `preprocessor_config.json` and
  `processor_config.json` when it had them; they are not fetched, as a GGUF carries its own chat
  template and the `model-path` form never had them. A token is read as before, from `HF_TOKEN`,
  `HF_HUB_TOKEN`, or the file that `huggingface-cli login` writes. (#423)

- **A subagent's cut-off-report warning names the ceiling that was sent (#258).** The line
  quoted the configured `max-tokens`, which on an `anthropic` provider is not always what the
  request carried: a value above the identifier's published ceiling is lowered to it, an unset
  one becomes that ceiling or outrig's 32768 fallback, and each candidate of an alias chain sends
  its own. The warning now names the number sent, drops "raise it" where no setting can, and for
  a chain lists every candidate's ceiling.
- **Terminal pickers show each option's description.** On a TTY the `config init` and
  `image add` pickers (provider style, base image, toolchains, MCP servers) listed option
  values only; the help block -- description, one line per option, doc link -- now prints above
  the picker, as `?` does on piped stdin. `?` is still not a help command inside a terminal picker.

- **An unreachable LLM endpoint names why.** A refused connection, a failed DNS lookup, and a
  TLS mismatch all printed `connection error: error sending request for url (...)`; the retry
  line, the end-of-turn line, and an alias chain's `trying <next>` and `tried:` lines now end
  with the underlying cause (`Connection refused`, `failed to lookup address information`, ...).
  A transport failure inside a chain reads as it does outside one.

- **A `node` toolchain whose NodeSource setup failed no longer builds.** On a Debian-family
  base the toolchain ran NodeSource's `setup_24.x` and then `apt-get install nodejs`, and that
  script exits 0 whatever goes wrong in it: it reports each error it handles through
  `handle_error "$?"` after an `if !`, where `$?` is 0. When a step failed after it had refreshed
  the package indexes -- a signing key that would not download, say -- the install took the
  distro's own `nodejs`, Node 18 with no `npm`, and the build succeeded and was cached. Nothing
  said so until something in the image ran `node` or `npm`. The step now fails the build, naming
  the Node it found, unless `node` is the major its `setup_N.x` URL names and `npm` runs; that
  major is set once, as `node_major` at the top of the step. A Dockerfile generated earlier
  keeps its old lines; replace its `# node toolchain` section with the one `image add` writes
  now. (#565)

- **A sidecar whose entrypoint exits at once reports why.** Fixed in `outrig` (#422). An
  entrypoint-stdio server that printed a line and exited within milliseconds -- `outrig-enter`
  naming the program a `view = "primary"` sidecar's image lacks, a server rejecting its arguments
  -- failed the session with `stderr (<session_dir>/logs/<server>.stderr): (empty)`, because
  `podman start --attach` had dropped the line. The container is now created with a log of its
  own, and a start that fails with nothing in the stderr file gets the container's stderr copied
  into it, so the error and `outrig logs <server>` show it. See the `outrig` changelog for the
  mechanism. These containers no longer log to the host's default driver (`journald` on most
  systemd hosts); `podman logs` works while one runs. Under SELinux nothing changes.

- **`outrig image add` installs Node 24, not Node 20.** The `node` toolchain on a Debian-family
  base ran NodeSource's `setup_20.x`, and the curated `node` base was `node:20-bookworm-slim`;
  Node 20 reached end-of-life on 2026-04-30. Both are now Node 24, the active LTS, and the base
  variant is `Node24BookwormSlim`. The help text said the toolchain came from "the base image's
  package manager" in one place and "NodeSource" in another; it now says NodeSource, with `apk`
  on Alpine. `outrig design prompt`'s Node example uses `node:24-bookworm-slim`. A Dockerfile
  generated earlier keeps its old lines; replace its `# node toolchain` section (or a
  `FROM node:20-bookworm-slim` line) with what `image add` writes now.
- **A local model keeps its reasoning across a tool call.** The in-process `mistralrs` adapter
  dropped a reasoning step when it replayed history, so a chat template that renders in-progress
  reasoning (Qwen3's) gave the model each tool result back without the plan that asked for it.
  The replayed assistant message now carries it as a `reasoning_content` string; whether the
  template renders it is the template's call.
- **A subagent whose report stands is no longer told to send an error over it.** When a subagent
  had reported with `outrig__set_result` and then tried a longer report that was cut off at the
  output-token ceiling, the first two retry asks offered, then demanded, a one-sentence
  `status: "error"`. A compliant model sent it, it fit, and it replaced the report in the inbox:
  the parent read "did not fit" and never saw the findings. While the report stands, the asks now
  say so and ask for a shorter revision or for the subagent to stop. A parent that sent a message
  after the report still gets the short-error ask, since the report does not answer it. (#521)
- **`outrig clean --build-containers` no longer stops when a build elsewhere removes a working
  container mid-listing.** buildah lists working containers in two steps -- every container, then
  each one's directory -- so a container removed between them failed the whole listing with
  `Error: reading build containers: container not known`, and the sweep ended on that error.
  `podman ps -a --external`, the sweep's other listing, fails the same way, with
  `Error: determining buildah container for container <id>: container not known`. A build on the
  machine finishing or being cancelled while the sweep lists is enough, which is the situation
  the `--older-than` cutoff exists for. Each listing is now taken again when it fails with
  `container not known`, up to five attempts in all; the container that vanished is not in the
  next one. Any other failure, and the same one five times running, is still an error. (#418)

- **`outrig mcp --listen` finishes shutting down while an HTTP request body is incomplete.**
  Fixed in `outrig-cli` (#433). A signal now waits up to five seconds for in-flight requests,
  then abandons them and tears the session down; a second signal skips the wait. A client that
  stalled mid-body used to hold shutdown open indefinitely, leaving the container running and
  the session record unfinalized.
- **Two launches started at once with one `--session-dir` no longer both register.** Fixed in
  `outrig-cli` (#430). Of two `outrig run` or `outrig mcp` processes given the same directory at
  the same moment, one now claims it and the other is refused, saying another session claimed it;
  the first keeps its record. Both used to pass the check that the directory was empty, so the
  second `session.json` replaced the first: `outrig ls` listed the survivor twice and the other
  not at all, and `outrig discard` of the lost id removed the survivor's directory and link.
  A same-second collision between two *auto-allocated* session ids is a separate case (#382).

- **`--network audit` and `--network filter`, or the same `[network] mode`, refuse a container
  that holds `NET_ADMIN`.** Fixed in `outrig` (#363). An image-config or sidecar with
  `cap-add = ["NET_ADMIN"]` (or `ALL` without `NET_ADMIN` in `cap-drop`) used to start under
  interception, where a root process in it could delete the redirect table and the policy with it.
  The session now fails at `starting network audit interceptor` -- before any MCP server launches
  -- with an error naming `cap-add`, and a sidecar follows its `on-failure`: `warn` drops it,
  `abort` ends the session. `cap-add = ["SYS_ADMIN"]`, which the nested-runtime recipe uses, is
  unaffected. To keep `NET_ADMIN`, run with `--network default`. See
  [`[network]`](../../doc/reference/config.md#network).

- **Under `--network filter` and a deny default, a container resolves only the names an `allow`
  hostname entry could match, and every lookup is in `network.jsonl`.** Fixed in `outrig` (#361).
  Name lookups, which the interceptor forwarded to the host's resolvers whatever the policy, are
  now decided by it: a name no `allow` hostname entry matches is answered REFUSED without any
  resolver being asked, so nothing about it leaves the host. That includes a name that used to
  resolve only because it fell in an allowed address or CIDR, which now needs an `allow` entry of
  its own; `allow = ["*"]` still opens every name. Under an allow default, a name a hostname
  `deny` entry matches stops resolving rather than being denied at connect. Each lookup, answered
  or refused, writes a `network.jsonl` record with `proto` `udp`, `service` `dns`, and the name
  in `outrig.host`, in `--network audit` too. See
  [Name lookups](../../doc/reference/config.md#name-lookups).

- **An empty or relative `XDG_CONFIG_HOME` no longer moves the global config into the working
  directory.** The variable was used as written, so `XDG_CONFIG_HOME= outrig run` read
  `./outrig/config.toml` as the global config and `XDG_CONFIG_HOME=conf` read
  `./conf/outrig/config.toml`. Provider keys, `session-root`, and the `[network]` policy then
  changed with the directory outrig was started in, and a checked-out repo holding such a file
  could declare what only the global config may: a provider with an `api-key` and a `base-url`
  of its choosing, which a repo config is refused. Both values are now ignored, as the XDG Base
  Directory Specification says, and the global config is `~/.outrig/config.toml`. A home
  directory that is missing or not absolute is ignored the same way; with no other location
  there is no default global config, where there used to be `<cwd>/.outrig/config.toml`.
  `outrig run`, `mcp`, `build`, `image add`, and the session commands then go on without one,
  and `outrig init` and `outrig config init`, which have nowhere to write it, stop and ask for
  `--global-config`. See [Global flags](../../doc/reference/cli.md#global-flags). (#368)

- **That a dynamically linked `view = "primary"` payload cannot re-execute itself is now
  documented.** It runs through the sidecar's own loader, so its `/proc/self/exe` is the loader
  and its `argv[0]` is a graft path the kernel cannot run by name. A server that starts a copy of
  itself -- Node `child_process.fork()`, Python `multiprocessing` or `subprocess` with
  `sys.executable`, Go `os.Executable()`, Rust `current_exe()` -- fails, and obliquely: `ENOENT`
  for a file that is there. A static payload can still execute the literal path `/proc/self/exe`;
  its `argv[0]` and the path `current_exe()` reads back do not work. Behavior is unchanged, since
  the primary's rootfs is where the kernel looks for the loader and the view cannot move it; a
  server that needs more belongs in a sidecar with `workspace`, not `view = "primary"`.
  See [Primary filesystem view](../../doc/concepts/mcp-servers.md#primary-filesystem-view).
  (#358)

- **A base image's unreadable `org.outrig.mcp` label no longer fails `outrig build` and `outrig run`
  naming a tag that is gone.** An image-config whose Dockerfile inherits an `org.outrig.mcp` label
  outrig cannot decode -- invalid JSON, a placement key, `args`, an invalid name, an empty
  command -- fails after buildah has built it, and the error named a temporary
  `<name>:outrig-tmp-...` tag that is removed before the message is printed. It now reads
  `image "coding" embedded config: ...` and ends with a `help:` line: put
  `LABEL org.outrig.mcp='{}'` after the Dockerfile's `FROM` to replace the label with an empty
  one, or set a corrected value. The build still fails; only what it says changed. See
  [MCP servers](../../doc/concepts/mcp-servers.md#embedding-mcp-config-in-the-image). (#356)

- **A sidecar whose raw image ref is not local is refused by name, with the fix.** A
  `[sidecars.<sc>] image` -- or an inline `image` on an MCP entry -- that is not an
  `[images.<name>]` and was never pulled failed with `--image "<ref>" did not match any
  [images.<name>]`, a flag the run never took. The error now names where the ref was written,
  `image "<ref>" (from [sidecars.tools]) is not an [images.<name>] ...`, and says to
  `podman pull <ref>` it first, since outrig never pulls a raw ref. `outrig run --image` reads the
  same way, `(from --image)`. See [Sidecar containers](../../doc/concepts/containers.md#sidecar-containers). (#355)

- **A subagent launched after `/sidecar add` has the sidecar's tools.** `/sidecar add` gave its
  tools to the primary agent alone: every subagent launched afterwards, at any depth, ran with the
  tools the session started with, so one asked to use the new server reported it could not while
  `/tools` listed it. A launch now takes the session's tools as they stand, sidecar tools
  included. A subagent already running keeps the tools it was launched with; release it and
  launch it again to give it the new ones. See
  [Subagents](../../doc/concepts/subagents.md). (#351)

- **A subagent's report outlasts a revision that does not fit.** When a subagent reported with
  `outrig__set_result` and later in the round tried a longer report that was cut off at the
  output-token ceiling three times, outrig gave up on it by publishing `subagent hit its output
  token limit while writing its report, so nothing was recorded` over the report that fit. A
  parent that read after that was told nothing was recorded, and the report was gone from the
  inbox and from the transcript's outcome. The report now stands, and the give-up is noted beside
  it, on stderr and in the subagent's transcript. A parent that sent a message after the report
  reads the report if it had not, then, once the round ends, that the answer did not fit. (#350)

- **A panic a task survives no longer removes the session's containers.** outrig's panic hook
  removed every container the process had started on any panic -- including one in a subagent
  round, an MCP connection, or the sidecar watcher, which `outrig run` and `outrig mcp` carry on
  from -- so the session would have gone on against containers that were gone. Only a panic
  that ends outrig sweeps them now. No panic that reaches this is known; the path is closed
  rather than a crash fixed. (#349)

- **A line of piped or redirected input that is not valid UTF-8 no longer ends `outrig run`.**
  One byte that was not UTF-8 failed the read with `error: stream did not contain valid UTF-8`,
  exit 1, and the containers were torn down, so `outrig run < prompts.txt` with a single Latin-1
  byte never ran the prompts after it. The line is now sent with U+FFFD in place of each bad
  sequence, and the session goes on. The line editor, which reads when stdin is the terminal you
  are typing at, is not covered: the `rustyline` release it is built on fails the read at the
  first byte that is not UTF-8, from an `Alt` key that sets the eighth bit or a paste from a
  Latin-1 source, and the session ends with an error. Redirect stdin to send such input. See
  [Line editing and history](../../doc/usage/run.md#line-editing-and-history). (#344, #516)

- **`outrig config init` asks again for an answer the config would refuse.** An API key variable
  that was not a variable name -- `openai_api_key`, `${OPENAI_API_KEY}` as the prompt's help
  suggested, or the key itself pasted in -- a `max-tokens` or `context-length` that was not a
  number, or a `Base URL` that was not an `http://` or `https://` URL ended the wizard with
  nothing written, and every earlier answer had to be given again. A pasted key was printed back
  in the error. Each is now asked for again after a line saying why, and the API key's line never
  repeats the answer. `${VAR}` is taken as typed, beside the bare name. The `max-tokens` and
  `context-length` prompts in `outrig init`'s repo phase ask again the same way. (#347)

- **`outrig config init` no longer drops a provider or model whose name repeats.** Each name
  prompt suggested the same default every time -- the style for a provider, `fast` for a model
  -- so a second `openai` provider or a second model left at that default replaced the first,
  and nothing said so. With a model lost, the default-model prompt then asked about the one
  model left. A name already given in the run is now asked for again, after a line naming the
  ones defined, and the suggestion moves on to the first free `<name>-2`, `<name>-3`, ... The
  model prompts in `outrig init`'s repo phase do the same; a repo model may still share a
  global model's name, which it overrides. (#346)

- **A request the HTTP client will not send is final at once.** A `base-url` with a typo'd scheme,
  such as `htps://`, loaded, and every LLM call was then retried for the whole
  `retry-budget-secs` -- ten minutes by default, not the 30 seconds an endpoint that never answers
  gets -- before the turn ended. A redirect loop that reached reqwest's limit of ten hops was
  retried the same way. Both now fail on the first attempt and end `outrig run` as a `401` does,
  since no resend can satisfy them; a failover chain moves to its next model at once. A
  `base-url` that is not an `http://` or `https://` URL is also refused when the config loads,
  with an error naming the key. That check is fixed in `outrig` (#343).

- **A `--global-config` that does not exist is an error.** A path the flag named with nothing
  there was read as an empty global config, so a typo surfaced as some other failure, or as none:
  `outrig run` reported the agent's `model` as naming no `[models.<name>]`, and a global
  `[network] mode = "filter"` was dropped without a word, so the session started with Podman's
  default networking. Every command that reads the global config now stops with an error naming
  the path: `outrig run`, `outrig mcp`, and `outrig build`; `outrig image add` when it bootstraps
  a repo config; and `ls`, `logs`, `discard`, and `clean` when they look up the session root,
  which `--session-root` or `--session-dir` skips. Only the default location may be missing. If
  you passed a nonexistent path to run without a global config, pass `--global-config /dev/null`
  instead, or point `XDG_CONFIG_HOME` at an empty directory. `outrig init` and `outrig config
  init` write the file the flag names, so it need not exist for them (#342).

- **Ctrl-C cancels a slash command.** Nothing heard a Ctrl-C while a slash command ran, so a
  `/sidecar add` waiting on an image build or on a server that never answers `initialize` held
  the session until it ended on its own -- two minutes, for a server stuck in `initialize`.
  Ctrl-C now cancels the command, prints `[outrig] interrupted`, and returns to the prompt, as it
  does for a turn; a second Ctrl-C exits. An interrupted add is undone like a failed one: its
  container is removed, the containers already running keep their network interception, and the
  add can be run again. SIGTERM or SIGHUP during an add's network attach also no longer drops
  the session's interceptor ahead of teardown, which then had nothing to shut down. (#345)

- **The host's proxy, password included, no longer reaches the agent.** podman copied
  `HTTPS_PROXY`, `http_proxy`, `NO_PROXY`, and the other proxy variables from outrig's
  environment into every container -- the primary of `outrig run` and `outrig mcp`, every
  sidecar, and `outrig image build`'s validation container -- so a proxy URL such as
  `http://user:secret@proxy:3128` was readable by every tool the agent ran. None of them reaches
  a container now. Behind a proxy, name it on the MCP servers that need it, with
  `env = { HTTPS_PROXY = "${HTTPS_PROXY}" }` or `outrig run --env 'HTTPS_PROXY=${HTTPS_PROXY}'`;
  a server that reached the network only through the copied proxy has none until you do. Fixed
  in `outrig` (#455).

- **A bootstrap helper that dies before replying says why.** If the forked helper that writes
  the runtime user into a container was killed before replying (the OOM killer, a signal),
  startup failed with `bootstrapping the runtime user failed at fork: Success (os error 0)`. It
  now fails at `receive the helper's reply` and names the signal, e.g. `namespace helper was
  killed by SIGKILL before reporting a status`. Fixed in `outrig` (#357).

- **`outrig init` asks again for a workspace path a load would refuse, and writes no repo config
  the next load would refuse.** The repo phase -- which `outrig image add` also runs in a repo with
  no config -- wrote `host-path` and `container-path` as typed, so a directory that doesn't
  exist, or a relative or `/` container path, was written, reported done, and refused only by
  the next `outrig run` or `outrig build`. Each is now asked for again, after a line saying what
  is wrong. The finished file is then read the way the next `outrig run` will read it, merged
  over the global config, and nothing is written if that would fail: the error names both files
  and the reason, such as a global `default-model` that names no model. Two things count as
  settled: the image-config `image add` writes next, whatever names it, and the agent's `model`
  when no model is defined anywhere, which `init` already says it writes without. `outrig config
  init` validates the global config it writes, too (#348).

- **A `[workspace] container-path` that is relative or `/` is refused when the config loads.** A
  relative one loaded, and `outrig run` failed only when podman created the container, after the
  image build, with podman's `invalid container path` error, which names neither the key nor the
  file. `/` was taken, and the repo then covered the image's whole root filesystem. `outrig run`,
  `outrig mcp`, and `outrig build` now refuse both at load, as they already refused them on an
  extra mount, with an error naming the key and the value. Fixed in `outrig` (#341).

- **A name a container sends in more than one piece is still read.** Under `--network audit` or
  `filter`, the interceptor read a connection's opening bytes once, so a TLS `ClientHello` or
  HTTP request head that arrived in pieces lost its name: a `deny` entry only that name matched
  let the connection through, and its `network.jsonl` record showed `service` `"-"` and no host
  -- or, for a `Host:` line cut short, just the part of the name that had arrived. The
  interceptor now reads until the record or the head is complete, for at most 750 ms after its
  first bytes, before it decides or forwards anything. A client whose first bytes begin a request
  head it never finishes, such as an inline `GET key` to Redis, now waits up to those 750 ms.
  Fixed in `outrig` (#353).

- **A misspelled key in an `[images.<name>.mcp]` table entry is named.** Every other table
  refused unknown keys, but this one dropped them without a word: `enviroment = { ... }` started
  the server with no environment, and a misspelled `command` beside `sidecar` or `image` quietly
  ran the container's ENTRYPOINT as the server instead. A config file's load now warns about the
  misspelled key by name, as it does in every table (#507), and an image's `org.outrig.mcp` label
  or a standalone image's `image.toml` fails at the key and lists the keys an entry accepts.
  `get_config_schema` now says so. Fixed in `outrig` (#340).

- **An MCP server whose `tools/list` pages never end fails startup at once.** A server that kept
  handing back a `nextCursor` -- the one it was sent, a cycle of them, or a fresh one forever --
  held `outrig run`, `outrig mcp`, and `outrig image build`'s live test for the full 120-second
  `tools/list` bound while its listing grew. A cursor an earlier page already sent, or a listing
  still paging after 1,000 pages, now fails startup straight away with the server's stderr in
  the error. Fixed in `outrig` (#339).

- **With the host's resolver down, a container's lookups fail instead of hanging.** Under
  `--network audit` or `filter`, a lookup no host resolver answered got no reply at all, so every
  name a tool looked up waited out its resolver library's own timeouts and retries before failing.
  It is now answered SERVFAIL, at once when the resolver refuses (systemd-resolved stopped, say),
  and `outrig` warns about the first one in each container. A host `/etc/resolv.conf` listing an
  IPv6 nameserver first on a kernel booted with `ipv6.disable=1` failed every lookup; that
  resolver is now passed over. Fixed in `outrig` (#354).

- **An MCP server that never answers no longer holds a session forever.** A server that took
  stdin and never spoke MCP -- `fs = ["cat"]` was enough -- kept `outrig run`, `outrig mcp`, and
  `outrig image build`'s live test at `MCP <name>: initializing` until interrupted, and a tool
  that blocked held its turn the same way. `initialize` and `tools/list` now fail after 120
  seconds each, with the server's exit status and stderr in the error, and a tool call after its
  deadline (above). A call Ctrl-C abandons mid-turn, and a call an `outrig mcp` client cancels,
  are now cancelled at the backing server with `notifications/cancelled` instead of left
  running; the server may still finish the work, since cancellation is advisory (#338).

- **The session root is the global config's, from every directory.** `outrig ls`, `logs`, `discard`,
  and `clean` read `session-root` from the repo config found from the working directory, unvalidated
  and as written. A relative value named a different root from each directory, `~` was a directory
  literally named `~`, and a value `outrig run` refused as not absolute was obeyed. `run` and `mcp`
  let a repo value win as well, so a committed config chose where this machine writes records, where
  `clean` and `discard` delete, and which containers `clean` takes for strays. `session-root` and
  `model-cache-root` are now global-only: a repo config that sets either is rejected at load with an
  error naming the key. In the global config a relative value resolves against that file's
  directory, and a leading `~` is your home directory. The session commands read only the global
  config, so they answer the same from any directory, no longer fail beneath another user's
  `.agents/outrig/config.toml`, and ignore `--config`. To migrate, move the key to the global
  config; records under a root a repo chose stay reachable with `--session-root`. `model-cache-root`
  is deprecated along with `style = "mistralrs"`, and a repo config that sets it fails to load too
  (#336).

- **A repo config may not declare a provider that carries an `api-key`.** `outrig run`,
  `outrig mcp`, and `outrig build` refuse a `.agents/outrig/config.toml`, or a `--config` file,
  that declares an `openai` or `anthropic` provider, naming the provider and the variable. A repo
  entry used to replace the global provider of the same name wholesale, so a cloned repo -- or
  one whose config the agent edited during the previous session -- could send the operator's key
  to a `base-url` of its choosing, and the banner showed nothing different. The repo phase of
  `outrig init` and the `outrig image add` bootstrap no longer offer to define a provider: a
  model there names one from the global config, and an unknown name is asked again. Move any
  remote provider a repo config declares to `~/.outrig/config.toml` or a `--global-config` file;
  the repo's models keep naming it. Fixed in `outrig`; see that crate's changelog.
- **Ctrl-C during a turn no longer takes the session's tools with it.** The terminal sends
  `SIGINT` to its whole foreground process group, and every `podman exec` transport to an MCP
  server was in outrig's group. The podman client exited on it, so after `[outrig] interrupted`
  every tool call failed with `Transport closed` until the session ended. These transports now
  run in a process group of their own, so the next prompt can call tools again, as
  [Interrupting and exiting](../../doc/usage/run.md#interrupting-and-exiting) describes. The same
  applies to the `podman start --attach` clients of entrypoint-stdio sidecars and to the
  `podman events` watcher. A Ctrl-C used to end that watcher, which silently stopped sidecars
  being reaped when the primary died. Ctrl-C still reaches one-shot commands such as a
  `buildah build`.
- **Ctrl-C during `outrig image build`'s validation removes the validation container.** The
  command left SIGINT at its default, so a Ctrl-C killed outrig before anything could clean up.
  The container it had started to test the image kept running `sleep infinity` until it was
  removed by hand, and `outrig clean` skips a running container. A server that never answers
  `initialize` is the usual reason to press Ctrl-C there. SIGINT, SIGTERM, and SIGHUP now stop the
  probe and remove the container before outrig exits with `130`, `143`, or `129`. The build step
  is unchanged: there buildah gets the Ctrl-C itself and removes its own working containers.
- **`outrig` raises its soft open-file limit to the hard limit when it starts.** The soft limit is
  commonly 1024. Under `--network audit` or `filter` each connection a container makes holds two
  of outrig's descriptors, so a few busy containers could exhaust the limit together. LLM calls
  and `podman exec` pipes then failed with the container's connections. The library's
  per-container cap of 256 connections keeps one container from doing this alone; the higher
  limit covers several. A limit that cannot be raised is left as it was.
- **Every `5xx` from an LLM endpoint is retried, as documented.** Only `500`, `502`, `503`, and
  `504` were. Any other `5xx` -- Anthropic's `529` "overloaded", Cloudflare's `520`-`527` in
  front of a proxied endpoint -- ended `outrig run` on its first occurrence and tore the session
  down. These are now retried within `retry-budget-secs` like the rest. If the endpoint never
  recovers, the turn ends with the usual notice and the conversation is kept. A failover chain
  also counts these failures as recoverable now.
- **`outrig__wait_results` no longer waits on a subagent you already collected that is idle.**
  Its description told the model that a collected name came back again immediately. In fact a
  collected name counted only once the subagent reported again, and an idle subagent reports again
  only after `outrig__subagent_send`, which the parent cannot call while it waits. So the natural
  pattern -- wait for one, read it, wait on every name again -- blocked until Ctrl-C, since the
  default `min_count` needed every name. Such a subagent is now left out of the wait: it does not
  count toward `min_count` and is not listed, and a call naming only such subagents fails with an
  error that says to send them more work. One still working after its result was collected is
  waited on as before. The description now says so.
- **The walk up from the current directory takes only a config you own.** It took the first
  `.agents/outrig/config.toml` above the working directory, whoever had written it. So on a
  shared host, a config another user planted in `/tmp` or a group-writable directory became the
  config of every `run`, `mcp`, `build`, `image add`, `ls`, `logs`, `discard`, and `clean` below
  it that had none of its own. It could mount your home read-write, run MCP commands as you,
  resolve build-args from your environment, and send your API key to a host of its choosing. A
  config found by the walk is now refused, with an error naming it, unless you own it, the
  `.agents/` and `outrig/` directories above it, and the directory they sit in; symlinks are
  judged as themselves. As with git's refusal of another user's repository, this is an error
  rather than a fall back to a config-less run. `--config` names a file on purpose and is not
  refused. `run` and `mcp` now name the config file they read, and the workspace they mount,
  before anything is built or started.
- **A signal ends `outrig run` and `outrig mcp` through teardown.** A Ctrl-C before the REPL's
  first prompt, or a SIGTERM or SIGHUP at any time -- `kill <pid>`, a closed terminal, a service
  manager or CI timeout -- killed outrig outright. The containers ran on, and the record never
  ended, so `outrig discard` refused it as still running and `outrig clean` skipped it, leaving
  `podman rm -f` as the only way out. `outrig mcp` did the same during startup, and while serving
  it ignored SIGHUP. Both now stop what the session started, finalize its record, and exit with
  128 plus the signal number: `130`, `143`, or `129`, which the record keeps too. `outrig mcp`
  still exits `0` on a signal once it is serving. A SIGINT or SIGTERM while containers are being
  stopped ends the wait, and the rest are force-removed in the background.
- **A session that ends with stdin still open exits once it is torn down.** `outrig mcp` over
  stdio, stopped by a signal while its client held the pipe open, and `outrig run` left by a
  second Ctrl-C at the prompt both finished teardown and then waited -- for the client to close
  the pipe, or for someone to press Enter. The read in flight on stdin no longer holds the exit.
- **`outrig discard` and `outrig clean` remove only what outrig wrote.** `--session-dir` took any
  existing directory, and discard and clean later removed it recursively with the session, so
  `--session-dir .` in a checkout, or a directory of notes, went with it. `--session-dir` now has
  to be empty or not exist yet -- outrig creates it -- and one that holds anything, even a
  `.gitkeep`, is refused. Removal deletes `session.json`, `logs/`, and `outrig-enter`, then the
  directory only if that empties it; a directory that holds anything else stays, and the command
  names what it kept. That covers sessions already written into such a directory, except that a
  `logs/` the directory had before the session goes with the session's logs. And `discard
  --session-dir` given a session's link under the session root removes the directory the link
  names; it removed only the link, and reported the directory removed.
- **`host.containers.internal` reaches the host under `--network audit` and `filter` on podman
  5.** A tool reaching a service on the host by that name, or `host.docker.internal`, timed out
  after 20 seconds once interception was on, and the connection was recorded as allowed with zero
  bytes. Podman 5's pasta maps the alias to `169.254.1.2`, an address only the container
  understands, and the interceptor now dials it where pasta would. Its record still names
  `169.254.1.2`, so a filter entry for the host names that address; see the `[network]` reference.
  Fixed in `outrig`; see that crate's changelog.
- **A local model loaded by `model-path` answers prompts.** The model loaded, and then every
  request to it failed with `ModelNotFound("<file name>")`, including a subagent's and a local
  fallback's in an alias chain. The request named the GGUF file, and mistralrs had registered the
  model under its directory. A request now names no model, and the engine, which holds only that
  one, routes it there. A `model-id` model was unaffected.

## [0.2.1](https://github.com/tgockel/outrig/releases/tag/outrig-cli-v0.2.1) - 2026-10-04

The first patch release since 0.2.0: fixes, and one change to the MCP revision `outrig mcp`
negotiates. Two of the fixes are worth knowing before upgrading. A session whose default
workspace would be your home directory, or a directory above it, now refuses to start rather than
mount it read-write; declare `[workspace] host-path` to mount it on purpose. And every build image
whose context is in a git repository gets a new cache key, so each rebuilds once.

### Changed

- **`outrig mcp` and `outrig mcp self` answer an `initialize` asking for `2026-07-28` in
  `2025-11-25`.** That revision replaced the handshake with per-request metadata, so an
  `initialize` cannot grant it; the MCP SDK enforces that since the move to rmcp 3.4. A client
  speaking `2026-07-28` names it in every request's `_meta` and is answered in it. A revision
  named that way that outrig does not serve is refused with an error listing the ones it does.

### Fixed

- **`--network filter` with `default = "deny"` let any UDP tool through.** The interceptor's
  redirects carry TCP and DNS; a datagram of any other kind -- QUIC and so HTTP/3, ICMP, anything
  else -- left by podman's default route, unfiltered and unrecorded. It is now dropped in the
  kernel under a deny default, and the sending tool fails at once with "Operation not permitted".
  Fixed in `outrig`; see that crate's changelog for what the chain accepts. A dropped datagram
  still writes no `network.jsonl` record; recording them is #419.
- **A `${VAR}` build-arg or MCP `env` value stays out of outrig's output and `ps`.** A config's
  `build-args` or `env` entry, or an `--env [SERVER:]KEY=${VAR}`, was resolved before podman or
  buildah was called and printed as its value wherever the command was. A failed `outrig build`
  or entrypoint-sidecar create put it on stderr with no flag given -- in CI, into the job log.
  `-v` wrote it to `container.log` and the terminal, `RUST_LOG=debug` traced it, and every
  exec-stdio server's `podman exec` carried it on a command line any local user could read for
  the whole session. Each is now shown as `KEY=${VAR}`, and podman and buildah get the value
  through their environment instead. A key they read themselves, such as `HOME`, `TMPDIR`, or
  `HTTPS_PROXY`, keeps its value on their command line, except a proxy variable referencing the
  variable of its own name; the config reference's MCP `env` value syntax lists them. buildah
  still records a build-arg's value in the image's history.
- **A workspace outrig picks by default is never your home directory.** With no config declaring
  `[workspace] host-path`, the workspace is the repo root, and nothing checked what that was.
  `outrig run` or `outrig mcp` from `~` with no repo config, an MCP client that started outrig in
  `/`, or a stray `~/.agents/outrig/config.toml` above the working directory mounted the home
  directory, or one above it, read-write at `/workspace`, with `~/.ssh` and `~/.gnupg` inside.
  Such a session now refuses to start, naming the directory and whether a repo config or the
  current directory chose it. Declaring `host-path`, such as `"~"`, still mounts it on purpose, as
  `--volume` does.
- **`--config` reads the file it names.** `outrig run`, `outrig mcp`, and `outrig build` took the
  directory three levels above the path as the repo and read that repo's
  `.agents/outrig/config.toml`, never the named file. The two agree only for a path that already
  ends that way. Any other was ignored without a word: the command ran on whatever config sat
  three levels up, or none, and for `run` and `mcp` that directory -- for an absolute path, an
  ancestor such as your home directory -- was mounted read-write as the workspace. The named file
  is now the one read. One at `<repo>/.agents/outrig/config.toml` still means that repo; any other
  is read for the repo found from the current directory, as without the flag, and its relative
  paths resolve beside it, as a `--global-config` file's do. A `--config` that is not an existing
  file is now an error wherever the flag is read, where `run` and `mcp` started config-less and
  `ls`, `logs`, `discard`, and `clean` went on without it.
- **A tool result that is JSON reaches the model as the tool returned it.** rig, which runs the
  agent loop, read every tool result for structure. One that was a JSON object with a top-level
  `response` key reached the model as that value alone, with nothing to say the rest was missing:
  a WireMock stub mapping read through the `fs` server came through without the `request` it
  matches, and an Ollama reply without the `done_reason` that says it was cut off. One carrying an
  image -- in a `parts` list, or shaped as one -- was sent as that image. An OpenAI-style provider
  cannot be sent an image there, nor the native Anthropic one an image given by URL, so the
  request failed to build and `outrig run` ended, or a subagent's round failed. Every tool result
  now reaches the model as the text the tool returned.
- **A subagent round that ends early says so under the subagent's name, without advice meant for
  your own turn.** When a subagent's round hit its tool-call max or the repeat breaker, or a model
  call in it failed for good, stderr got the lines printed when the primary's turn ends early,
  with no label: `[outrig] <reason>; ending turn`, then advice to send the prompt again or
  `/quit`, to send `continue`, or to `/reset`. That advice acts on the primary's conversation:
  `/reset` cleared the primary's history, and resending reran the primary's turn. The reason now
  carries the subagent's label, as its tool calls do, and the advice is left out, since what a
  subagent does next is its parent's call.
- **A follow-up sent to a busy subagent after it reported gets an answer.** `outrig__subagent_send`
  to a subagent whose round had already called `outrig__set_result` reached its model on the next
  tool result, but the round still counted the earlier report as its answer. When the subagent
  then ended the round without reporting again, `outrig__get_result` for a parent that had read
  the report waited until interrupted, and `outrig__wait_results` never listed the subagent. The
  parent now reads `subagent stopped without calling outrig__set_result`, as it does for a
  follow-up that started a round of its own; a parent that had not read the report yet gets the
  report first.
- **A subagent's report outlasts a failure later in its round.** When a subagent reported with
  `outrig__set_result` and a model call after that failed for good -- a rate limit or outage that
  outlasted `retry-budget-secs`, every candidate in an alias chain failing, a response outrig
  could not use, a request the endpoint refused -- `round failed: <reason>` was published over
  the report. A parent that read once the round was over was told the round failed, and the report
  was gone from the inbox and from the transcript's outcome; one that read sooner got the report,
  then the failure. The report now stands, and the failure is noted beside it, on stderr and in
  the subagent's transcript. A message the parent sent after the report is still answered with
  the failure, since the report could not have answered it.
- **A turn that produced only reasoning reaches the next request on an OpenAI-style provider.**
  With `style = "openai"`, a turn whose reply was nothing but reasoning, such as one cut off at
  the output-token ceiling, stayed in the conversation but was left out of every later request,
  a subagent's later rounds included. The prompts on either side of it reached the model as two
  user messages in a row: the model answered without knowing it had taken that turn, and an
  endpoint that requires alternating roles refused the next prompt with a `400` that ended
  `outrig run`. The turn is now sent as an assistant reply with no text and its reasoning in
  `reasoning_content`, as reasoning beside text already was. The advice printed after such a turn
  no longer asks you to restate what you need rather than refer back to it; it says instead that
  the model may not see the reasoning printed above it.
- **A message sent to a busy subagent no longer fails its round.** `outrig__subagent_send` to a
  subagent partway through a round put the message between the subagent's latest tool call and
  that call's result, which OpenAI and Anthropic refuse. Every model call but a round's first
  follows a tool call, so nearly every such message failed the round: the parent read
  `round failed`, and the subagent's history lost the round's work. The message now reaches the
  subagent appended to its next tool results, and stays there in its history.
- **A subagent result a turn read but did not keep can be read again.** `outrig__get_result` moves
  the parent's read position past the result it returns as it runs, but the result reaches the
  conversation only when the turn keeps it. Ctrl-C while another tool call made alongside the read
  was still running dropped the result with that call -- and a subagent round that ended in an
  error dropped every call it made -- but the read position stayed moved, so the next
  `outrig__get_result` for a subagent with nothing newer to report blocked until interrupted, and
  `outrig__wait_results` never listed it. A read the turn does not keep now moves the read position
  back, and the next read returns that result; one the conversation keeps stays consumed.
- **A turn that fails after running a tool call keeps the call and its result.** When a model
  call failed for good -- a rate limit or outage that outlasted `retry-budget-secs`, every
  candidate in an alias chain failing, a response outrig could not use -- the turn ended with the
  conversation as it stood before the prompt, and outrig advised sending the prompt again. Past
  the turn's first model call, that conversation was missing tool calls that had already run, so
  the resend could run them a second time: a file written twice, a command run again. Ctrl-C
  mid-turn dropped them the same way. The tool calls whose results had gone back to the model now
  stay in the conversation with those results, and outrig advises sending another prompt (e.g.
  "continue") instead. A failure on a turn's first model call still leaves the conversation
  unchanged. A subagent round that fails this way keeps its tool calls for the round its parent
  starts next.
- **A local reply cut off inside a multi-byte character warns that it may be incomplete.** With
  `local-llm`, a turn whose `max-tokens` ceiling landed partway through a character such as an
  emoji ended as if it had finished. mistralrs-core 0.8.1 drops that turn's last chunk, and with
  it the finish reason, the cut character, and any text it was still holding back, which is the
  whole reply when it opened like a tool call. When the cut came before anything was sent, the
  empty stream was reported as an error that ended `outrig run`. outrig now warns on stderr that
  the reply may be incomplete, keeps what did arrive, and ends only the turn. The missing text
  cannot be recovered.
- **Subagents sharing a name keep separate transcripts.** A name is unique only among one agent's
  subagents, so two subagents could each launch an `audit`, and a subagent could give a child its
  own name, but every subagent wrote `logs/subagent-<name>.log`. Same-named subagents appended to
  one file, their prompts and outcomes mixed with nothing to tell them apart. A subagent launched
  by another subagent now writes into a directory named for its parent, such as
  `logs/subagent-parent-a/subagent-audit.log`; the primary's subagents keep their file names. Each
  launch starts its transcript with a header naming the subagent's whole path, such as
  `=== subagent parent-a/audit ===`, including a launch that named no model, which used to write
  no header. `outrig logs <session>` lists the nested transcripts too.
- **`--config .agents/outrig/config.toml` takes `.` as the repo root**, as its `./`-prefixed
  spelling always did. A relative path of exactly three components derived the empty path
  instead, so a bare `model-path = "local.gguf"` validated clean and then reached the mistralrs
  loader with an empty directory, which it looks up on Hugging Face rather than opening.
- **`outrig config init` says what a relative `model-path` is relative to.** The local-path
  prompt now reads `Local model-path (absolute, or relative to the repo root)`, and its `?` help
  recommends an absolute path for the global config, which serves every repo. An answer relative
  to the directory `config init` ran in wrote a config that failed validation naming a file that
  exists. The answer is still stored as typed.
- **A subagent's children inherit its model, not its parent's.** A subagent launched with
  `model = "fast"` gave any child that named no model the model of the agent that launched *it*,
  with that model's provider and `max-tokens`, and its own `outrig__subagent` schema offered that
  model as "yours". Both now follow the model the subagent itself runs under.
- **A vetoed built-in default names the block that vetoed it.** With no image named, a repo
  declaring `[images.outrig-default-fs]` or `[images.outrig-default-shell]` ended startup with
  an error blaming a `[sidecars.<name>]` block, contradicting the note just above it. The error
  now names the declared block, the same one the note names, and says it leaves no
  `[images.outrig-default]` to fall back to.
- **Ctrl-C during a turn keeps the conversation.** Interrupting a prompt in `outrig run` emptied
  the session's history, so every later prompt reached the model with no earlier context, and
  nothing said so. The conversation as it stood before the interrupted prompt now survives, as
  the docs always promised; a turn interrupted before it finished is still not added to it.
- **A local model's reasoning-only turn is reported as reasoning.** With `local-llm`, a model
  whose chat template marks out its reasoning, as a `<think>` block does, lost that reasoning on
  the way in. A turn that produced nothing else, such as one cut off at `max-tokens` mid-thought,
  was reported to the user and to a subagent's parent as having produced no content at all. It
  is now reported as hidden reasoning, most likely cut off at the output-token ceiling, with the
  reasoning printed after it on stderr. Reasoning is still not streamed, so stdout carries only
  the reply.
- **An Anthropic model is sent back only the reasoning it issued.** An alias chain keeps one
  history across its candidates, so a turn another candidate answered stays in it. Reasoning in
  such a turn, like an OpenAI-style endpoint's `reasoning_content`, reached the Anthropic API as a
  `thinking` block with no signature, which it refuses. After one move, a chain headed by an
  Anthropic model failed at its head on every later call and stayed on its fallback. Reasoning
  Anthropic did not issue, a local model's included, is now left out of what it is sent; text,
  tool calls, and Anthropic's own thinking are sent as before.
- **The GGUF picker lists files in a repo's subdirectories.** With `local-llm`, the picker that
  `outrig config init` and `outrig init` offer after a Hugging Face `model-id` listed only the
  repo's top level, so a quantization kept in a directory of its own was never offered. A repo
  holding only those, like `unsloth/DeepSeek-R1-GGUF`, was refused as holding no `.gguf` files,
  and setup ended there without writing a config. The picker now lists the whole repo and writes
  each pick's path inside it, directory included. Enter takes the first file that is a whole
  model by itself: never one shard of a split quantization, which would download in full and
  then fail to load, and nothing at all when the repo holds only shards. A listing with no
  `.gguf` file now drops to the manual `model-file` prompt instead of ending setup. A revision
  containing `/`, like the `refs/pr/N` Hugging Face gives a pull request, now lists too; it used
  to fail and fall back to that prompt.
- **`outrig mcp --listen` no longer strands a client whose `initialize` asks for a revision
  outside the served list.** The request was routed by the revision it asked for, so one sorting
  at or after `2026-07-28` took the stateless path and got no `Mcp-Session-Id`, yet was answered
  in `2025-11-25`, a revision that needs one. Its next request was refused with `422`. Every
  `initialize` now opens a session.
- **A message sent to a subagent as it finishes a round reaches it.** `outrig__subagent_send`
  answered `injected into the round in flight` for a subagent whose round had already made its
  last model call, and the message never reached the model. The subagent went idle, and the
  message surfaced only if a later round ran, attached to that round's work. It now runs as a
  round of its own, in the order it was sent, behind any message already waiting. If the round
  failed instead, the message is kept for the parent's next prompt.
- **A subagent with a round waiting no longer reads as stopped.** A subagent whose round ended
  without `outrig__set_result`, and that was already sent another message, went idle between
  the two rounds. `outrig__get_result` or `outrig__wait_results` in that gap, such as one made
  straight after the send, answered with how the old round stopped instead of waiting for the
  new one. A subagent now stays working while a round is waiting, and a message sent to an idle
  one ends that stop at once.
- **A subagent the repeat breaker stopped can still be redirected.** The breaker ends a
  subagent's round once the same tool call has failed four times in a row, and it left that
  fourth call without a result in the subagent's history. OpenAI and Anthropic reject a history
  in that shape, so every later round on the subagent failed, including one started by
  `outrig__subagent_send`, until the subagent was released. The fourth call now gets its result,
  with a note that the round ended there, before the round stops.
- **A run refused for an unknown `--env` server no longer lists as running.** `outrig run` and
  `outrig mcp` refused a `--env SERVER:KEY=VALUE` whose `SERVER` the image does not declare only
  after writing the session record and starting the container, and then exited without
  finalizing the record: `outrig ls` showed the failed run with no exit code and a duration that
  kept growing, and its containers were left to a detached removal. The name is now checked as
  soon as the MCP table is merged, before any sidecar starts, and the refusal ends the session
  like any other startup failure: exit code 1, containers stopped, and a container borrowed with
  `--attach` left running. `outrig mcp show-merged`, which ignored such a name, now refuses it.
- **The `rust` toolchain `outrig image add` generates works as you.** The generated Dockerfile
  installed rustup into root's home and put only `/root/.cargo/bin` on `PATH`, but outrig execs
  nothing as root: every exec gets your UID and `HOME=/home/<user>`. `/root` is `0700`, so
  `cargo` was `Permission denied`, and where it could be reached, rustup looked for its
  toolchains under that `HOME` and reported that it could not choose a version of cargo to run.
  The image built cleanly either way. The toolchain now installs where the official `rust` images
  put it, with `RUSTUP_HOME=/usr/local/rustup` and `CARGO_HOME=/usr/local/cargo` both writable,
  so cargo can fill its registry cache as you. It is also the `minimal` profile plus `rustfmt`
  and `clippy`, the components `image add` lists, where it was the `default` profile: the image
  no longer carries the offline docs `rustup doc` opens, about 0.9 GB. `outrig init`, which runs
  `image add`, gets the same toolchain. `outrig design prompt` shows it in both Rust examples, and
  its rules now say to install tools outside root's home. A Dockerfile generated earlier keeps its
  old lines; replace its `# rust toolchain` section with the one in `doc/usage/image.md`.
- **`outrig image add` takes an inline `images` table.** A repo config spelling `images` as an
  inline table, `images = { base = { ... } }`, which outrig loads like any other, made `image add`
  panic after it had written the new Dockerfile. The config was left without the block, and the
  Dockerfile then refused a plain retry, while `--force` panicked the same way. `outrig init`,
  which runs `image add`, did too. The inline table is now rewritten as a standard `[images]`
  table holding the same entries, with the new `[images.<name>]` block after it; comments between
  the entries of a multi-line inline table are not kept. An `images` that is not a table at all,
  such as `images = "legacy"` or `[[images]]`, is refused before the first prompt, where it
  panicked too. Nothing is written until every prompt is answered, and a config that can't be
  written leaves the Dockerfile unwritten too.
- **`outrig image add` refuses a name it can't build.** The name was used as given, while the
  block it writes is held to the build-image rule when the config loads. `outrig image add
  RustDev` wrote a Dockerfile and an `[images.RustDev]` block that `outrig build` and `outrig run`
  then refused, and every image-config in the file stopped loading with it. A name like `../x` or
  `/tmp/x` put the Dockerfile outside `.agents/outrig/images/`. The name must now be one the image
  can be built under: lowercase letters and digits, separated by one `.`, one or two `_`, or a run
  of `-`. One passed as `<name>` that isn't is refused before the first prompt, even with
  `--force`, and nothing is written. One typed at the prompt, `outrig init`'s included, is asked
  for again. Either way the error is the one loading a config with that block gives, and says
  what is wrong with the name. The prompt's `?` help used to advertise a rule that allowed
  uppercase. A repo folder whose name holds a letter outside ASCII now suggests `standard` rather
  than a name Enter could never get past.
- **`outrig image init` refuses a name its image can't be tagged with.** The directory name
  becomes the image's ref, which podman requires be lowercase, yet `RustDev` passed, and
  `outrig image build` then failed to tag the image. The name now follows the same rule as `image
  add`'s. That also admits names the old rule refused, such as `rust.dev` or `2024-tools`; the
  generated README quotes a dotted name in its `[images."rust.dev"]` header. A name of 64 hex
  digits is refused, whatever it starts with: the ref carries no tag, and podman reads it as an
  image ID.
- **The `go` toolchain `outrig image add` generates runs on AArch64.** The generated Dockerfile
  downloaded Go's x86-64 archive on every machine, and an archive unpacks whatever it holds: on
  an AArch64 host the image built cleanly, and `go` then failed with `exec format error` the
  first time anything ran it. The archive is now chosen at build time for the architecture the
  image is built on, x86-64 or AArch64, and checked against its published SHA-256 before it is
  unpacked; on any other architecture the build fails naming it. The toolchain is also
  Go 1.27.1, where it was 1.22.0, which Go stopped supporting in February 2025. `outrig init`,
  which runs `image add`, gets the same toolchain. `doc/concepts/containers.md` and the rules
  `outrig design prompt` gives now say to download a prebuilt binary for the image's
  architecture. A Dockerfile generated earlier keeps its old lines; replace its `# go toolchain`
  section with the one `image add` writes now.
- **`outrig mcp self` refuses `--env`, `--network`, and `--volume`.** It started with any of them
  and ignored them, so a client configuration carrying one looked correct, and an `--env` every
  other `outrig mcp` path refuses as malformed was taken too. Each now exits with an error naming
  the option to remove, as `--image`, `--session-dir`, `--attach`, and `--listen` already did.
- **`outrig image add <name>` in a fresh repo makes `<name>` its `default-image`.** Where no
  `.agents/outrig/config.toml` exists yet, `image add` first sets one up through `outrig init`'s
  prompts, which asked for an image-config name of their own and wrote it as `default-image`;
  the image-config itself was scaffolded under `<name>`. Accepting the suggested
  `<repo-folder>-standard` left a `default-image` naming no image-config, so `outrig build` and
  `outrig run` refused the config. Given a `<name>`, the setup now writes it as `default-image`
  without asking for one; given none, it asks, and the answer names both. A repo that already
  has a config keeps its `default-image`.
- **A `[workspace] host-path` that doesn't exist is refused when the config loads.** A typo in
  it validated, and `outrig run` failed only at `podman run`, with podman's `statfs` error, which
  names the resolved path but neither the key nor the file. `outrig run`, `outrig mcp`, and
  `outrig build` now refuse it at load, as they already refused an extra mount's missing
  `host-path`, with an error naming the value as written and the config file that declared it.
  A `host-path` that names a file rather than a directory is refused the same way. The default
  `.` is checked too, as the repo root, so `--config <root>/.agents/outrig/config.toml` with a
  `<root>` that doesn't exist now stops at load rather than at `podman run`.
- **A `~` at the start of a config path is your home directory.** The sidecar example in the
  config reference and the containers page mounts `host-path = "~/.cache/example"`, and a config
  holding it could never load: `~` was taken as a directory of that name beside the config, and
  the error said `"~/.cache/example" does not exist` even when it did. `~` alone, or as the first
  component of a path, now stands for your home directory in `dockerfile`, `context`,
  `model-path`, and every `host-path`, from either config file, and in `--volume` and a
  standalone `image.toml`'s `[build]` paths. `~user/...` is not expanded, and neither is
  `${VAR}`.

## [0.2.0](https://github.com/tgockel/outrig/releases/tag/outrig-cli-v0.2.0) - 2026-09-23

The first release since 0.1.0. Everything below is measured against **0.1.0**, and
**Migrating from 0.1** is the ordered list of what a 0.1 config or command line has to change
-- including the two breaks that announce themselves nowhere.

### Migrating from 0.1

Everything a 0.1 config or command line has to change, by name. Most announce themselves --
the config fails to parse, fails to validate, or the session says so on stderr. Two do not and
want checking by hand: a `[sidecars.<sc>]` block that no `[mcp]` entry names now simply does
not start, with nothing said about it, and an agent that omits `preamble` stops sending the
sentence 0.1 supplied on its behalf.

- **Toolchain and platform.** The minimum supported Rust version (MSRV) is 1.88, up from
  1.87. outrig builds for Linux on x86-64 and AArch64 only; any other target stops at a
  `compile_error!` rather than failing somewhere in the container plumbing, and on Windows the
  supported arrangement is WSL2. podman 4.3 or newer is required at run time. Building
  `view = "primary"` sidecars additionally needs the matching `<arch>-unknown-linux-musl`
  target installed -- without it the built-in default degrades rather than failing, with `fs`
  falling back to a read-write bind mount of the workspace and `shell` unavailable.

- **`outrig design` is `outrig design prompt`.** The bare form was never a command and exits
  with a usage error.

- **Sidecars are declared at the top level** as `[sidecars.<sc>]` rather than inside an
  image-config, and one starts only when some `[images.<name>.mcp]` entry names it. Declaring
  a block instantiates nothing on its own, which retires two shapes: a sidecar hosting no MCP
  servers at all, and one whose servers came only from its own image's `org.outrig.mcp` label.

- **An agent that omits `preamble` sends no system prompt.** 0.1 substituted a fixed sentence
  that appeared in no config and could not be turned off -- `You are a careful assistant whose
  tools run inside a sandboxed container.` Paste it into `preamble` to keep it. Agents that
  set `preamble` are unaffected, and so are subagents.

- **An alias fails over mid-turn.** A `[models.<name>]` entry naming other models is no longer
  fixed to one endpoint at startup: a failing request moves to the next candidate under a
  budget shared across the chain. If you relied on a name resolving to exactly one endpoint,
  declare it with a single target, which takes the pre-failover path unchanged.

- **A repo config may declare only `mode` under `[network]`.** `default`, `allow`, and `deny`
  in a repo file are a validation error. The rule predates this release, but it was applied by
  scanning the config text and a differently formatted table could slip past it; it now reads
  the parsed value, so a repo policy that previously went through is refused. A `[network]`
  table with no `mode` inherits the global mode instead of resetting it to `default`.

- **`style = "mistralrs"` is deprecated, not removed**, along with the `local-llm`, `cuda`, and
  `metal` features, the six `[models.<name>]` weight keys, `model-cache-root`, and
  `outrig run --device`. Everything still parses, validates, and runs. Two things do change:
  a provider block carrying a key this style never read -- `base-url`, `request-timeout-secs`,
  `retry-budget-secs`, or an outright typo -- now fails to load instead of being discarded,
  and a relative `[models.<name>].model-path` is opened against the repo root rather than the
  process's working directory, so one written in a *global* config follows whichever repo is
  current. Give that one an absolute path. The replacement is an OpenAI-compatible server on
  `localhost` behind a `style = "openai"` provider.

Config file names and locations are unchanged, and no key not listed here changed spelling.

### Added

- **`outrig clean --session <id>`**, which narrows both sweeps to one session. Only that
  session's record is considered for removal, and only containers labeled
  `org.outrig.session=<id>` are stray candidates. The sweep is machine-wide without it, and a
  stray is defined by the *absence* of a record -- so a container whose record lives under a
  different `--session-root` (another checkout, a parallel CI job) has no record the sweep can
  see and is removed as a stray. The default is unchanged.

- **`[<...>.security]` accepts `unmask`**, so a session container can host a container runtime
  of its own. `outrig run` carries the key from the selected image-config onto the primary and
  from each `[sidecars.<sc>.security]` block onto that sidecar. Combined with
  `cap-add = ["SYS_ADMIN"]` and `devices = ["/dev/fuse", "/dev/net/tun"]`, `unmask = ["/proc/*"]`
  is what lets an agent build an image or run a throwaway container inside its own session --
  see [Nested container runtimes](../../doc/concepts/containers.md#nested-container-runtimes),
  which also retracts the `newuidmap` rationale that page previously gave for
  `no-new-privileges`.

- **`[models.<name>]` entries can be aliases**, so `--model`, `default-model`,
  `[agents.<name>].model`, and a subagent's `model` argument all accept a name that stands
  for one other model or for an ordered set of provider-equivalent ones. The session picks
  the first candidate this build can reach -- provider defined, style compiled in, `api-key`
  variable set and non-empty -- which is what lets one committed config serve a laptop with
  `ANTHROPIC_API_KEY` and a CI runner holding a Bedrock role.

  Selection happens at startup and answers "am I configured for this" rather than "is this
  endpoint up": building a remote client does no network I/O, so nothing here can tell a
  rate-limited endpoint from a healthy one. Whether an endpoint answers is settled per
  request instead, by the chain failover below. An alias none of whose candidates this build
  is configured for ends the session listing every candidate and the distinct reason each was
  skipped.

  Attribution follows the name: the banner, the subagent launch trace, the subagent tool
  result, and the transcript header all render `alias -> concrete` when a hop was taken. A
  direct model name prints byte-for-byte what it printed before.

  `--device` is refused for an alias spanning more than one candidate -- it selects hardware
  for one in-process model, and an alias may span styles. A single-target alias takes it.

- **An alias fails over mid-turn.** A request that fails against one candidate moves to the
  next from inside the same model call, so the turn continues rather than ending. The move is
  announced on stderr (`[outrig] model <a> failed (<reason>); trying <b>`), and a chain with
  nothing left reports every candidate and the distinct reason each failed -- ending the turn
  if any of those reasons was recoverable, and the session only if all of them were terminal.

  Three properties govern what it costs. The retry budget is **shared across the chain**: one
  deadline is armed per model call and every candidate's retry loop is bounded by what remains
  of it, so three candidates cannot each spend a full `retry-budget-secs` against one outage.
  A fresh request **restarts at the head** of the chain, because the list is a preference order
  and a single rate-limit window should not quietly demote it for the rest of the session. And
  **completed tool calls are never replayed**: tools run between model calls and never inside
  one, so moving candidates within a call re-runs nothing that already happened in a container.

  A chain of one takes the pre-failover path byte for byte -- same retry stack, same errors,
  same output. The banner lists the fallbacks up front, so the ordering is visible before a
  turn needs it.

  The chain's `retry-budget-secs` comes from the first *remote* candidate's provider, which is
  not always the first candidate: the lookup skips `style = "mistralrs"` rows, because an
  in-process provider has no such key and rejects one. So a local-first alias takes its budget
  from the first OpenAI- or Anthropic-style row after the local ones, and writing
  `retry-budget-secs` onto the local provider to influence the chain does not configure it --
  it fails to load.

- **Subagents.** An agent can launch another agent in the same session through the built-in
  `outrig__subagent` tool, which occupies a reserved `outrig__` namespace alongside the
  documentation tools rather than coming from any MCP server. A subagent gets its own turn
  loop and reports back through a `set_result` protocol fragment composed into its preamble.
  `subagent-depth-max` bounds how deep the nesting goes and `subagent-width-max` how many one
  agent may hold at once; the launching agent may name the `model` its subagent runs under,
  and a release list naming an unknown subagent is rejected whole rather than half-applied.

- **A built-in default image-config**, so a session that names no image no longer fails.
  `--image`, `agents.<n>.image`, and `default-image` gain a fourth rung below them, which
  makes `outrig run` work in a repo with no `.agents/outrig/config.toml` at all -- a global
  config that resolves a model is all it needs. The two errors it replaces
  (`no --image or default-image configured` and its three-rung sibling) are gone. What gets
  injected is ordinary config, at the bottom of the precedence order:

      [images.outrig-default]
      image-name = "docker.io/library/buildpack-deps:bookworm-scm"

        [images.outrig-default.mcp]
        fs    = { sidecar = "outrig-default-fs" }
        shell = { sidecar = "outrig-default-shell" }

  `buildpack-deps:bookworm-scm` is the smallest `docker.io/library` image with `git`, `curl`,
  and `ca-certificates` that sets no `ENTRYPOINT` and bakes in no user. Both servers run as
  `view = "primary"` sidecars, so the commands `shell` spawns resolve in the primary's
  filesystem -- which is why the primary is the container that needs `git`. `fs` is pulled
  from `docker.io/mcp/filesystem:latest`; `shell` is built from a Dockerfile outrig writes
  into the user cache directory, never into your repo. All three are reachable by name from
  both `--image` and `outrig build`, so the first-run cost can be paid deliberately:
  `outrig build --image outrig-default`, then `--image outrig-default-fs`, then
  `--image outrig-default-shell`.

  `outrig-default`, `outrig-default-fs`, and `outrig-default-shell` are reserved names.
  Declaring any one of them shadows the built-in entirely -- injection is all-or-nothing,
  since a half-injected set is a broken config -- and outrig says which file took the name.
  `outrig build --all` skips the built-in: it means the image-configs you declared.
  `default-image = "outrig-default"` remains an error, because that key is validated before
  the built-in is injected; you never need to write it.

  Without the `outrig-enter` launcher (a build with no `<arch>-unknown-linux-musl` target)
  the built-in degrades instead of failing: `fs` switches to `workspace = "rw"`, giving the
  same file tools over a bind mount, and `shell` is dropped. A bind-mounted shell would see
  none of the primary's toolchain, so reporting a different environment than the one you have
  is worse than reporting none.

- **outrig's own documentation tools in a built-in-default session.** The eight tools
  `outrig mcp self` serves -- `outrig__list_docs`, `outrig__get_doc`,
  `outrig__get_config_schema`, `outrig__list_base_images`,
  `outrig__list_mcp_server_suggestions`, `outrig__validate_dockerfile`,
  `outrig__validate_config`, `outrig__validate_image_toml` -- are offered to the agent
  directly, beside `outrig__subagent`. They are pure host-side functions over embedded data,
  so there is nothing to install in an image. They appear **only** when the session fell
  through to the built-in default, which is exactly the user who has not written a config
  yet; a configured repo's tool list is unchanged. `outrig mcp self` is untouched and remains
  the surface for external authoring tools.

- **`args` for entrypoint-stdio MCP servers**, on an `[images.<name>.mcp]` entry or on the
  sidecar block it names, so an off-the-shelf image that takes its configuration positionally
  (`docker.io/mcp/filesystem` and most of the MCP catalog) runs from config alone:

      [images.coding.mcp]
      fs = { image = "docker.io/mcp/filesystem:latest", args = ["/workspace"] }

- **A named sidecar can be an entrypoint host** -- omit `command` on the entry naming it and
  that container's ENTRYPOINT is the server, which is how such a server gets a workspace view,
  mounts, or its own security policy.

- **Agents can run against Anthropic's native Messages API** by selecting a
  `style = "anthropic"` provider. Turns take the same non-streaming path as `openai`, with
  the MCP tool loop, tool-call cap, tool-result truncation, conversation history,
  sidecar-added tools, and subagents all unchanged; only the wire format differs. The banner
  reports `provider: anthropic`.

  Anthropic requires an output-token ceiling on every request, and outrig always sends one:
  `max-tokens` from the agent or the model if set, otherwise the published ceiling for a
  Claude identifier it recognizes, otherwise a fallback of `32768` announced once on stderr.
  That last tier covers an older model, a proxy's own naming, and any Claude newer than the
  pinned rig release; it errs high on purpose, since a model whose real limit is lower rejects
  the request and names that limit, whereas too low a ceiling truncates replies with nothing
  logged. `outrig config init` offers `anthropic` as a provider style -- defaulting to
  `https://api.anthropic.com` and `ANTHROPIC_API_KEY` -- and prompts for `max-tokens`
  alongside the model identifier, so a generated config carries an explicit ceiling anyway.

  Where a missing ceiling does still surface as an error, outrig words it itself rather than
  passing through the provider's `` `max_tokens` must be set for Anthropic ``: the key in
  config is `max-tokens`, under `[models.<name>]` or `[agents.<name>]`, and the message says
  so.

- **`retry-budget-secs`**, at the top level and on any remote provider, bounds how long a
  transiently-failing LLM call keeps retrying. Defaults to `600`; `0` disables retries; the
  ceiling is `3600`. A provider's own value wins over the top-level one, which wins over the
  default -- rate limits belong to the endpoint, so per-provider is usually the right place.

- **MCP sidecar containers** -- an `[images.<name>.mcp]` entry can declare `sidecar = "<sc>"`
  to run the server in a sidecar declared at the top level as `[sidecars.<sc>]`, or an inline
  `image` to give it a dedicated anonymous one. A declared sidecar carries its own image,
  workspace access, mounts, and security; a referenced `start = "auto"` sidecar comes up with
  the session, and `start = "manual"` waits for `/sidecar add`. Declaring a block starts
  nothing on its own -- see **Changed**.
- **Entrypoint-stdio servers** -- an `image` with no `command` runs that image's `ENTRYPOINT`
  as the MCP server, so off-the-shelf MCP images work without repo-side command knowledge.
  The `--env` overlay applies to them at container-create time.
- **`/sidecar` in the REPL** -- `/sidecar list` shows the declared sidecars and their status;
  `/sidecar add <name>` starts a `start = "manual"` sidecar mid-session, and its tools join
  the running agent.

### Changed

- **The `outrig__subagent` tool no longer advertises a model whose `api-key` variable is
  unset or empty.** The schema's `enum` and the alias selector are now one predicate, so a
  name is offered exactly when a launch could reach it. Previously an unset key was
  advertised and failed at launch. An alias is offered when *any* of its candidates is
  reachable, which is what lets `alias = ["opus-local", "opus-anthropic"]` stay launchable
  in a build without `--features local-llm` where naming `opus-local` directly would not be.

- **An endpoint that never answered gets a much shorter leash.** While every attempt against a
  candidate has failed to connect -- nothing has come back from it at all -- the retry loop is
  bounded at 30 seconds rather than by the whole `retry-budget-secs`, and each attempt's
  connect phase is capped at 10. A misconfigured `base-url` or an unreachable host now reports
  in well under a minute instead of spending the full budget on a socket that was never going
  to open. The short bound lifts the moment the endpoint answers anything, an error included,
  because at that point the failure is the provider's and the configured budget is the right
  one. It is also what makes an alias chain cheap to walk past a dead candidate.

- **A dropped future no longer leaves its subprocess running.** Interrupting a session used to
  leave podman and buildah children behind to finish on their own, so a cancelled build could
  still be writing layers after the command that asked for it returned. Cancellation now
  reaches the subprocess, and a command cut short reports `OutrigError::Canceled` naming the
  program and argv rather than an exit status it never collected.

- **A repo config may declare `mode` under `[network]`, and nothing else.** `default`, `allow`,
  and `deny` in a repo file are a validation error naming the key. The rule is not new, but it
  used to be applied by scanning the config text, which a differently formatted table could
  slip past; it now reads the parsed value, so a policy that a repo file previously smuggled
  through is refused. A `[network]` table that declares no `mode` also inherits the global one
  instead of resetting it to `default`.

- **The MCP SDK moved to rmcp 3.1**, two majors on from the 1.x this project shipped in 0.1.0;
  the intermediate 2.x step is folded into it. The revisions `outrig mcp` and `outrig mcp self`
  advertise are an explicit list of outrig's own rather than whatever the SDK knows, so an SDK
  bump cannot silently move the ceiling out from under a client; see **Fixed**.

- **`validate_dockerfile` now flags `ENTRYPOINT` rather than a missing `CMD`** (`outrig mcp
  self` and the `rig` self tool). OutRig appends `sleep infinity` after the image reference, so
  the container's command comes from OutRig and the image's `CMD` is overridden -- a Dockerfile
  that sets a different one, or none at all, was never the problem the old warnings described.
  The `cmd_missing` warning is gone, `cmd_may_exit` becomes `cmd_ignored` and says the `CMD` has
  no effect rather than that the container may exit, and a new `entrypoint_takes_args` warning
  covers the instruction that does break a primary image: podman appends trailing arguments to
  an exec-form `ENTRYPOINT` instead of replacing it, so such an image runs
  `<entrypoint> sleep infinity`. The documentation and `outrig design prompt` carried the same
  mistake and are corrected to match.

- **`outrig run` no longer needs an agent.** With neither `--agent` nor `default-agent`, the
  session starts against `--model` (or `default-model`) and `--image` (or `default-image`) and
  sends no preamble -- the same shape `outrig mcp` has always had, now with an LLM attached.
  Every agent-level knob falls through to its top-level default, subagents stay enabled, and
  the banner leads with `model:` in place of the usual `agent:` line. Declaring
  `[agents.<name>]` is still how you attach a preamble or per-agent limits; it is just no
  longer the price of admission. A `default-agent` that names nothing remains an error.

- **Breaking (config):** sidecars are declared at the top level as `[sidecars.<sc>]`, not
  `[images.<name>.sidecars.<sc>]`. Move the blocks up a level; the keys are unchanged. The old
  form is now an unknown-field parse error. One block can be shared by several image-configs,
  and the global config can declare sidecars a repo references.
- **Breaking (config):** a sidecar starts only when an `[images.<name>.mcp]` entry names it.
  Declaring a block no longer starts it -- with blocks shared and global, it cannot.

- **Breaking (config): an agent that omits `preamble` now sends no system prompt.** outrig used
  to fill the gap with a fixed sentence ("You are a careful assistant whose tools run inside a
  sandboxed container."), which appeared nowhere in config and could not be turned off. Unset
  now means unset, so an agent that was relying on that text needs to spell it out. Agents that set
  `preamble` are unaffected. Subagents are unaffected too -- their preamble is composed from the
  `set_result` protocol fragment plus whatever the parent passes.

- **Transient LLM failures are retried against a time budget, and honor `Retry-After`.**
  Retrying used to mean two attempts roughly a second apart with the server's own guidance
  ignored, which is not enough for a rate limit measured in minutes. outrig now retries until
  `retry-budget-secs` runs out, waiting exactly as long as a `Retry-After` header asks (both
  delta-seconds and HTTP-date forms, clamped at 300s) and falling back to jittered exponential
  backoff otherwise. Each retry prints the wait and the budget spent so far. The retried set is
  unchanged: `408`, `425`, `429`, `5xx`, timeouts, and connection errors.

  Reading the header meant moving the retry into outrig's own `http_client` implementation:
  rig's error type keeps a status and a body and drops every header, so nothing above that
  layer can see it. Retries still replay exactly one HTTP request, so no already-executed
  container tool call is repeated.

  A side effect worth having: the old wrapper cloned the whole `CompletionRequest` -- chat
  history, every tool definition and its JSON schema -- on *every* model call, including the
  overwhelmingly common one that succeeds first try. Replaying at the HTTP layer clones a
  header map and bumps a refcount on the serialized body instead.

- Upgraded the LLM/agent stack: `rig-core` 0.39 -> 0.40, plus routine dependency bumps
  (anyhow, ignore, jiff, rand, toml). rig 0.40's `max_turns` now
  counts total model calls rather than tool-call rounds; outrig compensates so the per-turn
  tool-call limit behaves as before.
- Egress policy and the audit log cover every sidecar container, not just the primary.
- `outrig clean` reads one `podman ps -a` instead of a `podman inspect` per aged session, and
  coalesces stray-container removal into a single `podman rm -f`.
- Slash commands run through one dispatcher. `/help` output is unchanged, but two edge cases
  of the old exact-match arms are gone: a trailing-space `/quit ` now executes, and
  tab-separated `/sidecar` arguments parse.

### Deprecated

- **The `local-llm` Cargo feature and the `style = "mistralrs"` provider**, along with the
  `cuda` and `metal` features that select a backend for them, the six `[models.<name>]` weight
  keys (`model-id`, `model-path`, `model-file`, `revision`, `context-length`, `device`), the
  top-level `model-cache-root`, and `outrig run --device`. They will be removed in a future
  release -- not this one. This release *carries* the deprecation: the style parses, validates
  and runs as it always has, and the two defects it had been shipping are fixed rather than
  left standing for a surface on its way out. The earliest a removal can land is the release
  after the one that first puts this warning in users' hands.

  **Nothing changes today.** A build with `--features local-llm` still runs in-process models,
  every config still parses and validates, and no key changed spelling. What changed is that
  outrig now says the feature is going away, at three moments: `cargo build --features
  local-llm` emits a build warning, loading an in-process model prints a one-line warning per
  model, and the error a default build already raised for `style = "mistralrs"` now names the
  deprecation and the replacement alongside the `--features local-llm` flag that still works.

  Run local models under an OpenAI-compatible server -- [Ollama](https://ollama.com), vLLM, or
  `llama.cpp`'s server -- and point a `style = "openai"` provider at its `localhost`
  `base-url`. Migration, before and after, is in
  [Local models](../../doc/concepts/llm-providers.md#local-models).

  Two consequences worth stating plainly. Running a local model well is a problem with good
  dedicated tools, and outrig was a worse place to solve it: the backend roughly triples the
  dependency count, and outrig's config duplicated weight, quantization, and device knobs those
  servers expose better. And outrig is **giving up a property it claimed** -- that a question
  never crosses a process boundary. A localhost server does serialize payloads over a socket.
  That trade is deliberate, and the documentation retracts the argument it made against
  localhost servers rather than quietly dropping it; the unimplemented egress filter, tool-use
  filter, and prompt-injection scanner that were the stated consumers of the property will have
  to answer the question on their own terms.

### Removed

- **The `OUTRIG_BOOTSTRAP` environment variable**, along with the `podman exec` user-bootstrap
  fallback it selected. The runtime user is written into the container from the host, and that
  is now the only path.
- **The `user_bootstrap_package_missing` warning** from `validate_dockerfile` (`mcp self` and
  the `rig` self tool). It advised installing `passwd`/`shadow` on hosts that would fall back
  to `useradd`/`groupadd`; with no fallback there is no such host. The tool no longer runs a
  `podman info` probe to decide, so it answers without touching podman at all.

- **Breaking (library):** this crate's internals are no longer a public path. `builtin_tool`,
  `cli`, `config_init`, `error`, `hf`, `image_setup`, `init`, `llm`, `mcp_self`, `repl`,
  `rig_tool`, `session`, `session_tool`, and `subagent` were `pub` only so the integration tests
  in `tests/` could reach them, which the crate's own module doc has always said. They are now
  crate-private unless the `internal-test-api` feature is on, which only those tests enable.
  `CliError`, `LlmResolveError`, `ResolvedProvider`, `ResolvedAgent`, `MistralrsWeights`,
  `RigAgent`, and `resolve_agent_with_overrides` were the growth points this closes -- all of
  them gained fields, variants, or parameters during `0.2`.

  The published surface is now `outrig_cli::run() -> ExitCode`, which runs the CLI and returns
  its exit code. Nothing else is covered by SemVer. Depend on the `outrig` crate for a supported
  Rust API; **the `outrig` command-line interface itself is unaffected.**

### Fixed

- **The session watcher reaped sidecars by container name.** When the primary container dies
  out from under outrig, the watcher removes that session's sidecars -- and it asked podman for
  them by name. Sidecars die at the same moment the primary does and `--rm` frees a name on the
  spot, so a removal resolving a name a moment later could reach whatever had taken it. Each
  sidecar now carries an `org.outrig.instance` label, unique per container and per session, and
  the reap selects on that. A failed reap is now reported rather than discarded, the way
  `outrig clean` reports one. (`outrig clean`'s own stray sweep still removes by name, and
  still has to: a stray's session is over, so nothing is left holding the label it was
  started with.)

- **`outrig clean` reported removing stray containers it had not removed.** The sweep coalesces
  its removals into one `podman rm -f <name>...`, and printed `removed container <name>` for
  every name in the batch on the strength of that one exit status. podman exits zero having
  skipped a container another process is tearing down at the same moment, so the line was a
  claim about the batch rather than about the container -- and it was self-perpetuating: the
  container clean said it had removed joined the next sweep's batch and was skipped again.

  Each name's outcome now comes from re-reading the container list. A name the batch skipped is
  retried on its own, which removes it; one that is still there afterwards is reported as
  `could not remove container <name>` and makes `outrig clean` exit **1** instead of 0, so a
  script checking the status no longer reads a partial sweep as a complete one. The batch
  remains the common path and the per-name retry runs only when something survived it.

- **`--network audit` recorded nothing and `--network filter` refused nothing** on hosts with
  nft 1.0.9, which is what Ubuntu 24.04 ships. The interceptor's redirect table was created
  empty, so no container traffic ever reached it. Fixed in `outrig`; see that crate's
  changelog for what the script does now and why no unit test could have caught it.

- **`style = "mistralrs"` rejects unknown keys**, closing the one hole in this schema's
  "unknown keys are an error" rule. The provider was a serde *unit* variant, so
  `deny_unknown_fields` had no field set to check against, and every key written on one of
  these blocks -- `retry-budget-secs`, `request-timeout-secs`, `base-url`, an outright typo --
  parsed clean and was discarded. Aiming a remote-only setting at an in-process provider
  through TOML was the last surviving way to have one vanish rather than be refused; the
  Rust-side spelling had already gone.

  The provider table is unchanged -- `style` and nothing else -- so the only configs this stops
  loading are ones that were carrying a key outrig never read.

- **A relative `[models.<name>].model-path` is opened against the repo root**, which is the base
  it has always been *validated* against. The resolver copied the row's text into the runtime
  weights unjoined and the mistralrs loader opened it relative to the process's working
  directory, so a config that validated clean named a different file -- usually no file --
  whenever `outrig` was started from anywhere but the repo root. Both halves now go through one
  library call, `Model::resolved_model_path`.

  This stays the one path in the schema that is repo-relative rather than relative to the file
  that declared it. A *global* `[models.<name>]` with a relative `model-path` therefore follows
  whichever repo is current; give that one an absolute path.

- **A hostname allow-rule grants only against a bound destination.** Under `mode = "filter"`
  with `default = "deny"`, a rule like `allow = ["allowed.example:443"]` was matched against
  the name the *client itself* announced in `Host:` or SNI as well as against the address the
  connection was going to. The client half is attacker-controlled, so a container could open a
  connection to an unrelated address, claim to be `allowed.example`, and be bridged to it --
  the enforcement half of the interceptor did not hold the property it advertised, and
  `SECURITY.md` names failure to enforce a host:port policy as in scope.

  A name now authorizes a destination only when this attachment's own DNS listener validated
  it for that address. What the client claims is kept apart from what was resolved and is
  consulted on the deny list only: a claim may cost a client its own connection and may never
  buy it one. The `ip` and `cidr` allow forms lost the same client-asserted disjunct.

  The bindings behind it are per attachment rather than session-global, so one container's
  lookup no longer grants another authority over an address; they are keyed address to name to
  expiry, so shared hosting keeps every name rather than the latest lookup erasing the rest;
  their TTLs come from the answering record, clamped to between 30 seconds and an hour; and
  the table is capped. DNS answers are validated before they bind -- right resolver,
  transaction id, question, and QR bit -- addresses are attributed through the CNAME chain to
  the name that was queried, and decoded names are checked, since a wire label may legally
  contain a `.` and an unchecked one could forge a parent domain.

- **A provider response outrig cannot use ends the turn, not the session.** A reply that
  decodes into nothing outrig can turn into a turn is retried a couple of times and then
  reported as `the model returned a response outrig could not use (<detail>)`, leaving the
  history untouched so the prompt can simply be sent again. This is a different class from the
  rate-limited or unreachable provider the retry stack already handled -- that one is a
  transport or status failure, this one is a well-formed response with an unusable body
  -- and it used to take the whole session down.

- **A turn that produced only reasoning is reported rather than swallowed.** A response with
  no text and no tool calls, but with reasoning content, reached the user as pure silence: the
  agent layer concatenates the final turn's text parts, which is the empty string here, and
  the REPL printed nothing at all. A minute of billed generation was indistinguishable from
  outrig ignoring the prompt. The structured turn is now salvaged and shown, the streaming
  path is covered too, and a turn that genuinely finished with nothing to display says so and
  names the finish reason and any ceiling in force.

- **A session record outlives the schema that wrote it.** `outrig ls` failed outright with
  `missing field image_config_name` against any session started before that field was renamed,
  and `clean`, `logs`, and `discard` broke identically because all four read the same listing.
  The field is now optional and accepts its old name, so an old record keeps its real value
  rather than degrading to a blank. A `session.json` that still cannot be read costs its own
  row and a report instead of the whole command: `ls` distinguishes an empty session root from
  one where nothing parsed and exits 0 either way, `clean` counts an unparsable entry as
  surviving rather than treating its container as record-less and force-removing it, and
  naming one broken session by id still fails, because that is a request for that session.

- **A subagent launched under another model takes that model's `max-tokens`.** The launching
  agent's ceiling used to be copied onto the subagent whatever model it named, so an expensive
  parent delegating to a cheap one sent a ceiling the cheap model refuses -- and every turn of
  that subagent failed, not merely long ones. That is precisely the case the `model` argument
  exists for: cheap models generally serve fewer output tokens than expensive ones. The ceiling
  now follows the model, resolved the way any other turn resolves it
  (`[agents.<name>].max-tokens`, else the named model's `[models.<name>].max-tokens`).
  `temperature`, `tool-call-max`, and `tool-result-max` still come from the launching agent --
  those are agent knobs, where an output-token ceiling is a model one. A launch that names no
  model is unchanged.

  Relatedly, the stderr line that names the ceiling when `set_result` is cut off used to print
  the *parent's* number for such a subagent, which was never the one in effect.

- **A configured `max-tokens` above an Anthropic model's published ceiling is lowered to it**
  rather than sent and refused. The Messages API rejects an over-ceiling request outright, so the
  whole turn failed where a capped one runs. Only applies to identifiers outrig recognizes a
  ceiling for; for the rest the configured value still travels whole, since there is nothing to
  cap against and guessing would be wrong for exactly the newest models.

- **A rate-limited or unreachable provider ends the turn, not the session.** A transient
  failure that outlived the retries used to escape the REPL loop, tear down the containers,
  and exit `1` with the conversation lost -- so a two-second rate limit cost the whole session.
  It now prints what happened and returns you to the `>` prompt with history unchanged, to
  resend when the window clears. Genuine faults -- a bad API key, a malformed config -- still
  exit `1`. A subagent round that hits this still reaches its parent as a failed round.

- **`outrig mcp` and `outrig mcp self` list their tools again to a client speaking protocol
  revision `2026-07-28`.** That revision requires `ttlMs` and `cacheScope` on every list
  result, both servers omitted them, and the client's answer to a malformed `tools/list` is to
  retry a few times and then give up -- so the session came up clean, reported the servers
  ready, and offered the agent nothing to call. A client on an older revision was unaffected,
  which is what made this look like a client bug rather than outrig's.

  The two servers scope their answers differently. `mcp self` is `public`: its tool set is
  compiled into the binary, identical for every user of a given outrig, and any intermediary
  may cache it. `mcp` is `private`: the list is the union of one session's backing servers.
  Both declare a five-minute window. Both also advertise an explicit list of revisions they
  serve, so a client asking for something newer is negotiated down instead of being answered in
  a revision outrig has never spoken.

  Both also stop answering `resources/list`, `prompts/list`, and `resources/templates/list`,
  which they never had a resource or a prompt to put in. rmcp replied to all three from default
  handler bodies with an empty success -- a surface neither server advertises, malformed on
  `2026-07-28` in the same way `tools/list` was. They now return method-not-found.

## [0.1.0](https://github.com/tgockel/outrig/releases/tag/outrig-cli-v0.1.0) - 2026-06-26

### Added

- **Standalone image projects** -- `outrig image init` scaffolds a project whose build
  output is a reusable container image, `outrig image build` builds and verifies it, and
  `outrig image inspect` (local and `--remote`) reads its OCI labels without pulling
  layers or starting a container. Image config is stamped into labels rather than a baked
  file, and repo-local build images are named after their `[images.<name>]` config.
- **Design helper** -- `outrig design prompt --standalone` generates an AI-assisted prompt
  for standalone image projects.
- **Session management** -- `outrig clean` bulk-removes stopped session records with a
  30-day default retention window, preview/confirm, and `--older-than` / `--yes` controls.
- **Run ergonomics** -- a `run --model <NAME>` override, config-less `run`/`mcp` backed by
  the global config plus an explicit `--image`, and raw local image refs accepted for
  `--image`.
- **Resilient LLM calls** -- transient endpoint failures (request timeouts, dropped
  connections, HTTP 408/429/5xx) are retried with bounded exponential backoff, and the
  OpenAI provider's `request-timeout-secs` is now actually applied.
- Renamed the in-process model build feature from `mistralrs` to `local-llm`.

### Fixed

- Show the final image tag after a build.
- Render prompt help links as the published mdBook URLs while keeping local `doc/...`
  metadata for sync checks.
- Skip agent/model/provider validation during image builds.
- Repair e2e suite rot.

### Changed

- Split the workspace into the `outrig` library and the `outrig-cli` binary; each crate
  ships its own crates.io README.
- Renamed the `[container]` config table to `[image]` and the tool-call/result `cap`
  limits to `max`.
