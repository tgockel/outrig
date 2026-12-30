# `outrig image`

`outrig image` groups commands for the container images an agent works in.
`outrig image add` scaffolds a repo-local image-config (a named Dockerfile + MCP-server
bundle); `outrig image init` scaffolds a standalone image project whose build output is a
reusable image, `outrig image build` builds and validates that project, and
`outrig image inspect` reads an image's declared labels locally by default, or from a
registry with `--remote`. `outrig image ls` lists the visible image-configs. `image rm` is
reserved for later.

## Per-user image library

A standalone project under `<global-config-directory>/images/<name>/` is visible by name in
every repo. The default root is `~/.outrig/images/`, or `$XDG_CONFIG_HOME/outrig/images/` when
`XDG_CONFIG_HOME` is absolute. `--global-config /p/x.toml` selects `/p/images/` instead; it does
not also search your home directory. Only immediate child directories with an `image.toml`
are indexed. The directory name, not `[image].ref`, is the image-config name.

```sh
outrig image init --user git-tools
# Edit the new Dockerfile and image.toml to install and declare your Git server.
outrig image build --user git-tools
outrig image build --user                 # pre-warm every usable library project
outrig image ls
outrig run --image git-tools
```

Library names also work in `default-image`, `agents.<name>.image`, and
`sidecars.<name>.image`. You need no `[images.<name>]` block. A global or repo block of the same
name replaces the whole library entry and warns with both source paths. A malformed project
warns and is skipped, rather than breaking sessions that do not use it.

Library builds use `<name>:<content-hash>`, sharing cache hits across repositories. Changes to
the Dockerfile, build context, or stamped metadata invalidate the tag. `image build --user`
skips cached images; `--no-cache` rebuilds, and `--no-test` skips the live MCP probe on a build.
Signals can cancel progress output even when stderr is full and its reader remains open.
Validation still waits for its container to stop before exiting.
It does not accept `--tag`. Ordinary `image build <dir>` still uses the stable `[image].ref`.
`outrig build --all` builds only config-file entries, not library projects or the built-in.

### Sidecar defaults

An optional `[sidecar]` in `image.toml` supplies run defaults when the project is used as a
sidecar:

```toml
[image]
ref = "git-tools"

[sidecar]
workspace = "ro"

[mcp]
git = { command = ["mcp-server-git", "--repository", "/workspace"] }
```

A consuming repository can then write:

```toml
[sidecars.git]
image = "git-tools"

[images.coding.mcp.git]
sidecar = "git"
command = ["mcp-server-git", "--repository", "/workspace"]
```

A commandless `git = { sidecar = "git" }` still runs the image's ENTRYPOINT. It does not
look up the project's same-named `[mcp]` entry. Declare `command` for an exec-stdio server,
as above; library discovery does not change this distinction.

The block accepts `args`, `workspace`, `view`, `mounts`, and `security`, with the same rules as
`[sidecars.<name>]`. It cannot set `image`, `start`, or `on-failure`. A consuming sidecar's own
keys override defaults individually, including explicit `workspace = "none"`, `args = []`, and
`mounts = []`; a declared `security` block replaces that default block. Relative mount paths
in the project resolve beside its `image.toml`. Saving and reloading configuration preserves
both omitted defaults and explicitly empty overrides, including an empty `security` block.

A local library project is operator configuration, like the global config. Builds record the
whole block in `org.outrig.sidecar`. Reading that label from an image honors **only `workspace`
and `args`**: `mounts`, `view`, and `security` are reported by `image inspect`, never granted by
an image. Inspecting a label does not start a container or apply any defaults.

## `outrig image ls`

Lists every visible image-config with its name, source (repo, global, library, or built-in),
shape (build or pull), and local cache state. It never builds or pulls. Only a store response
that the image is absent means `missing`; storage, connection, and other engine failures leave
the entry visible with an `unavailable` cache state. `--config` and
`--global-config` select the same configuration as a session.

## `outrig image add`

`outrig image add` scaffolds a new image-config. It writes a Dockerfile under
`.agents/outrig/images/<name>/Dockerfile` and appends matching `[images.<name>]` and
`[images.<name>.mcp]` blocks to your repo's `config.toml`.

Run it any time you want to add an image-config -- e.g., a `planning` config alongside the
`<repo>-standard` one [`outrig init`](https://tgockel.github.io/outrig/usage/init.html) creates by
default. `init` calls `image add` in a loop for the first (and any further) image-configs
you create during initial setup.

### Bootstrapping a fresh repo

If you run `outrig image add` in a directory without an `.agents/outrig/config.toml`
(neither here nor in any parent), outrig prompts before scaffolding:

```
[outrig] no .agents/outrig/config.toml found in /path/to/repo or any parent.
[outrig] the config would go in /path/to/repo, which is then mounted read-write as the workspace.
? Configure outrig in this directory now? [Y/n]:
```

The directory you are in becomes the workspace (`host-path = "."`), and the config applies to
every `outrig run` below it. So the prompt defaults to yes only inside a git repository (a `.git`
in the directory or one above it). Anywhere else, such as your home directory, it says so and
defaults to no (`[y/N]`); type `y` to bootstrap there anyway.

Answering `y` walks the same repo-config prompts that
[`outrig init`](https://tgockel.github.io/outrig/usage/init.html) uses (models, default agent,
preamble, image-config name, workspace), then continues with the `image add` flow for the
image-config you named. Given a `<name>`, it skips the image-config name prompt: `<name>` is
both the image-config `image add` scaffolds and the new config's `default-image`.

If bootstrap stops after writing the repo config but before adding the image, re-run
`outrig image add` (or `outrig init`). The first image added to a repo with no images and
no `default-image` becomes its default, including on a re-run. A repo with existing images
or an explicit `default-image` keeps its current selection.

Answering `n` exits with the same error a strict `find` would have produced -- run
`outrig init` later when you're ready.

### Synopsis

```
outrig image add [<name>] [--force]
```

| Argument / flag | Default  | Description                                                 |
|-----------------|----------|-------------------------------------------------------------|
| `<name>`        | prompted | Image-config name (becomes `[images.<name>]`).              |
| `--force`       | off      | Overwrite existing Dockerfile/config entries for this name. |

The name keys the `[images.<name>]` block, names the Dockerfile's directory, and becomes the
repository of the image built from it, so it must be lowercase letters and digits, separated by
one `.`, one or two `_`, or a run of `-` (e.g. `rust-dev`; see
[Reference -> Config](../reference/config.md#validation-rules)). A `<name>` that isn't is refused
before the first prompt, even with `--force`, and nothing is written; one typed at the prompt is
asked for again.

### Run it

Every prompt shows the default in `[default: ...]`; press Enter to accept it. Type `?` and
Enter at any text or yes/no prompt, or at a picker on piped stdin, for an explanation of what's
being asked plus the available options; on a terminal, pickers print their options'
descriptions before they open and do not treat `?` as help. Where a picker has a default you
do not want, such as `fs` under "MCP servers", type `none` on the line-based form (piped stdin,
or a `TERM` of `dumb`, `cons25`, or `emacs`) to select nothing.
The default image-config name is `<repo-folder>-standard` (kebab-cased), so the example
below assumes a `hello-outrig` repo. A folder name with a letter outside ASCII, which no image
name can hold, suggests `standard` instead.

```sh
$ cd hello-outrig
$ outrig image add
? Image-config name [default: hello-outrig-standard]:
? Base image [default: debian:bookworm-slim]:
? Language toolchains [default: ]: rust, node
? MCP servers [default: fs]:

[outrig] wrote .agents/outrig/images/hello-outrig-standard/Dockerfile
[outrig] added [images.hello-outrig-standard] block to .agents/outrig/config.toml
[outrig] added [images.hello-outrig-standard.mcp] entries: fs

Next: try `outrig build` to verify the image builds, then `outrig run`.
```

The prompts are intentionally limited -- the goal is a known-good starting point you can edit
by hand, not an exhaustive Dockerfile generator.

### Help at any prompt

```
? Language toolchains [default: ]: ?

  Pick zero or more language toolchains to install in the image. The Dockerfile
  template adds the corresponding install steps; you can edit the file afterwards.

  rust    rustup + stable toolchain (cargo, rustfmt, clippy).
  node    Node 24 LTS via NodeSource (apk on Alpine).
  python  CPython 3.12 with pip and venv.
  go      Go 1.27.
  none    Just the base image -- nothing extra installed.

  See: https://tgockel.github.io/outrig/usage/image.html#known-toolchains

? Language toolchains [default: ]:
```

### Known toolchains

The toolchain prompt offers curated options that cover the common cases:

| Choice   | What gets installed                                               |
|----------|-------------------------------------------------------------------|
| `rust`   | `rustup` + the stable toolchain, `cargo`, `rustfmt`, `clippy`.    |
| `node`   | Node 24 LTS via NodeSource; `apk` on Alpine.                      |
| `python` | CPython 3.12 with `pip` and `venv`.                               |
| `go`     | Go 1.27.                                                          |
| `none`   | Just the base image.                                              |

You can pick more than one. The Dockerfile is a starting point -- edit it freely afterwards.

### Known MCP servers

- **`fs`** -- a `view = "primary"` sidecar from `docker.io/mcp/filesystem:latest`, with
  `args = ["/workspace"]`. A shared `[images.mcp-filesystem]` pull config makes OutRig fetch it.
- **`git`** -- a `view = "primary"` sidecar built from
  `.agents/outrig/images/mcp-git/Dockerfile`, with `args = ["--repository", "/workspace"]`.
  The wrapper pins `mcp-server-git` and its MCP SDK and names the Python interpreter in its
  ENTRYPOINT: `outrig-enter` requires an ELF executable, not a `#!` console script.
  The server uses the primary image's `git` binary, installed by every curated base template.

`fs` is the default. Neither recipe installs MCP packages or their runtimes in the primary
image. Both see the primary's filesystem, not just a separate workspace mount. Named sidecar
image-configs are important: a raw registry reference in `image` does not pull it.

These recipes require the embedded `outrig-enter` launcher. Generation checks this build's
capability and refuses selected sidecars before writing image files or changing the config when
it is missing. Use a launcher-enabled OutRig build (install the matching
`<arch>-unknown-linux-musl` Rust target before building) or select no MCP servers. There is no
automatic fallback to in-image package installs. Existing in-image configurations keep working;
`image init` still installs its MCP server inside its standalone, labeled image.

Add `git` for repo-aware tools, or wire up additional servers by editing the
`[images.<name>.mcp]` block directly -- see [Concepts -> MCP Servers](../concepts/mcp-servers.md).
A shell MCP server is the usual next tool for coding image-configs; choose an image or install
its package in the primary and declare its command. The curated list is not exhaustive.

### When templates do not fit

The prompt flow is intentionally small. If you need an image with a database, internal SDK,
unlisted MCP server, or other custom package set, use
[`outrig mcp self`](ai-assisted-design.md). It gives an MCP-capable AI tool the OutRig docs,
config schema, suggested tools, and advisory validators so it can propose a Dockerfile and
matching `[images.<name>]` block without being limited to the built-in template menu.

### What gets written

`.agents/outrig/images/hello-outrig-standard/Dockerfile`:

```Dockerfile
FROM docker.io/library/debian:bookworm-slim

RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      ca-certificates curl git build-essential \
 && rm -rf /var/lib/apt/lists/*

# rust toolchain
ENV RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:$PATH
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
       | sh -s -- -y --no-modify-path --default-toolchain stable \
                  --profile minimal --component rustfmt,clippy \
 && chmod -R a+w "$RUSTUP_HOME" "$CARGO_HOME"

# node toolchain
RUN node_major=24 \
 && curl -fsSL "https://deb.nodesource.com/setup_$node_major.x" | bash - \
 && apt-get install -y --no-install-recommends nodejs \
 && rm -rf /var/lib/apt/lists/* \
 && case "$(node --version)" in \
      "v$node_major".*) ;; \
      *) echo "node toolchain: expected Node $node_major, found $(node --version)" >&2; exit 1 ;; \
    esac \
 && npm --version

WORKDIR /workspace
CMD ["sleep", "infinity"]
```

The Dockerfile is generic -- no `USER` directive, no hard-coded UID, and nothing installed for
user management. outrig sets up a user matching your host UID/GID at run time, writing the
entries into the container from the host (see
[Concepts -> Workspace](../concepts/workspace.md#uidgid-runtime-user-mapping)).

That user is not root, so the `rust` toolchain installs under `/usr/local`, as the official `rust`
images do, with `RUSTUP_HOME` and `CARGO_HOME` set and left writable (see
[Concepts -> Containers](../concepts/containers.md#dont-set-up-a-user-in-the-dockerfile)): cargo
keeps its registry cache in `CARGO_HOME`, and rustup installs any toolchain a project's
`rust-toolchain.toml` pins into `RUSTUP_HOME`. To add to either -- `rustup component add`,
`cargo install` -- extend that `RUN` ahead of its `chmod`; a `RUN` of its own leaves what it adds
writable by root alone.

The filesystem MCP runtime stays in its sidecar. Select `node` only when the project needs
a Node toolchain in the primary image.

The `node` toolchain checks its own result. NodeSource's setup script exits 0 even when one of
its steps failed, and `apt-get install nodejs` then takes the distro's Node 18, which has no
`npm`; the build passes and the image is cached. So the `RUN` ends by requiring `node` to report
the major its `setup_N.x` URL names -- set once, as `node_major` -- and `npm` to run, and fails
the build otherwise.

Appended to `.agents/outrig/config.toml`:

```toml
[images.mcp-filesystem]
image-name = "docker.io/mcp/filesystem:latest"

[images.hello-outrig-standard]
dockerfile = ".agents/outrig/images/hello-outrig-standard/Dockerfile"
context    = ".agents/outrig/images/hello-outrig-standard"

  [images.hello-outrig-standard.mcp]
  fs = { image = "mcp-filesystem", view = "primary", args = ["/workspace"] }
```

Selecting `git` also writes its wrapper Dockerfile and adds:

```toml
[images.mcp-git]
dockerfile = ".agents/outrig/images/mcp-git/Dockerfile"
context = ".agents/outrig/images/mcp-git"

[images.hello-outrig-standard.mcp.git]
image = "mcp-git"
view = "primary"
args = ["--repository", "/workspace"]
```

Repo-local sidecar configs and the git wrapper are reused only when they match the recipe.
Before writing, `image add` and `init` also read the selected global config (`--global-config`,
otherwise the XDG/HOME default). A selected shared name defined or used there is refused,
including a matching-looking recipe: a repo entry would shadow the operator's image or redirect
a global MCP server, and global MCP dependency validation can reject that ownership change.
The same check protects usable projects in the selected user's image library, including their
sidecar defaults. The library is beside the selected global config, even when the default config
file does not exist; an explicit `--global-config` does not also inspect the default library.
Configure that sidecar manually or deselect it; `--force` does not bypass these checks.
A conflicting config or wrapper is refused, even with `--force`, so adding another primary
cannot change an existing one's servers. Rename the conflicting entry/file or configure the
sidecar manually. The names `mcp-filesystem` and `mcp-git` are always reserved for shared sidecars,
regardless of the MCP selection or `--force`; do not use them for the primary.

If your config spells `images` as an inline table, `images = { base = { ... } }`, `image add`
first rewrites it as a standard `[images]` table holding the same entries, since the new blocks
can't nest inside an inline one. The table lands after your top-level keys. Comments above the
`images` line and at its end move to the `[images]` header; comments between the entries of a
multi-line inline table are not kept. An `images` that isn't a table at all, such as
`images = "legacy"` or `[[images]]`, is refused before the first prompt, even with `--force`, and
nothing is written.

### Re-running

Without `--force`, outrig refuses if either the Dockerfile path or the config block already
exists for that name:

```
$ outrig image add hello-outrig-standard
error: .agents/outrig/images/hello-outrig-standard/Dockerfile
       already exists; pass --force to overwrite.
```

With `--force`, the Dockerfile is replaced and the `[images.<name>]` block is rewritten in
place (preserving surrounding TOML).

Nothing is written until every prompt is answered. All files are staged before any is
published, so a staging failure (including a config path replaced by a directory) leaves the
Dockerfiles untouched. If publishing fails after a Dockerfile lands, that file may remain
without a config block; a retry may need `--force` to replace the primary Dockerfile. A matching
sidecar wrapper is reused on retry.

If the repo config changed during the prompts, `image add` aborts before publishing either file,
even with `--force`. Retry to use the updated config. Outrig config writers coordinate the final
comparison and publication with an advisory sibling-file lock. External editors do not honor that
lock: their edits are detected by the final comparison, but an edit racing after it can still be
lost.

Config writers keep a private `.<filename>.outrig.lock` file beside each config. Leave it in place
so writers coordinate on the same inode. Repo setup adds `.*.outrig.lock` to
`.agents/outrig/.gitignore` before creating a repo lock, so commits and clones do not carry it.
Contention reports a retry error instead of waiting indefinitely. The lock file requires no
directory read permission. Lock publication falls back to exclusive hard links on filesystems
that do not support no-replace rename flags. The lock record permits recovery of a verified
orphan staging alias after a publisher exits, without replacing the final lock inode. Unrelated
hard links and invalid lock records are refused.

## outrig image init

`outrig image init` scaffolds a *standalone* image project: a self-contained directory whose
build output is a reusable container image. Unlike `image add`, it writes no repo config --
it scaffolds the following files and touches nothing else:

- `Dockerfile` -- a Debian-slim image with the filesystem MCP server, ending in the customary
  `CMD ["sleep", "infinity"]`. It installs the tool binaries; it does not copy OutRig config.
- `image.toml` -- the standalone image authoring config: `[image].ref` plus a `[mcp]` table.
  `outrig image build` validates this file and stamps the `[mcp]` table into the image's OCI
  labels, which outrig reads back at session startup and merges with any repo
  `[images.<name>.mcp]`.
- `README.md` -- how to build the image and reference it from a repo. Created only if absent;
  an existing README is always preserved, even with `--force`.

The command is noninteractive -- there are no prompts. The project name (used as `[image].ref`)
defaults to the target directory's name.

### Synopsis

```
outrig image init [<dir>] [--force]
outrig image init --user <name> [--force]
```

| Argument / flag | Default     | Description                                         |
|-----------------|-------------|-----------------------------------------------------|
| `<dir>`         | current dir | Project directory; its name becomes the image ref.  |
| `--force`       | off         | Overwrite `Dockerfile` and `image.toml` if present. |

The directory name becomes the image's ref, so it follows the same rule as an `image add` name:
lowercase letters and digits, separated by one `.`, one or two `_`, or a run of `-` (e.g.
`rust-dev`), though not 64 hex digits, which podman reads as an image ID. A target that resolves
to no usable name is rejected; `.` and the no-argument form use the current directory's name.

### What gets written

```sh
$ outrig image init rust-dev
[outrig] wrote rust-dev/Dockerfile
[outrig] wrote rust-dev/image.toml
[outrig] wrote rust-dev/README.md
[outrig] next: build this image with `outrig image build`
```

`rust-dev/image.toml`:

```toml
[image]
ref = "rust-dev"

[mcp]
fs = { command = ["mcp-server-filesystem", "/workspace"] }
```

`[build]` is omitted, so the build defaults to the sibling `Dockerfile` with context `.`.

### Consuming the image from a repo

Once built, reference the image from a repo's `config.toml` with `image-name`. Because the
MCP server declarations are stamped into image labels, the consuming block needs no
`[images.<name>.mcp]`:

```toml
[images.rust-dev]
image-name = "rust-dev"
```

That authoring split is the key difference from `image add`: repo-local blocks keep their
`[images.<name>.mcp]` entries in `config.toml` and stamp them into cache image labels when built;
standalone projects carry the declarations in `image.toml` so the image can be consumed elsewhere
without repo-local MCP config. See
[Concepts -> Containers](../concepts/containers.md#using-a-pre-built-image) for the
`image-name` shape.

A `${VAR}` in a `[mcp]` entry's `env` is read from the machine that runs the image, not the one
that built it, and only if that machine's global config lists the variable in
[`[repo]` `env-allow`](../reference/config.md#repo): a session refuses an image whose label
references an unlisted one, naming the server, the key, the variable, and the image.
`outrig image build` does not hold the `image.toml` it is pointed at -- you chose that directory,
and the live test runs its servers with their references resolved.

### Re-running

Without `--force`, `init` refuses if `Dockerfile` or `image.toml` already exists, naming
the conflicts before writing anything:

```
$ outrig image init rust-dev
error: rust-dev/Dockerfile, rust-dev/image.toml
       already present; pass --force to overwrite.
```

`--force` regenerates `Dockerfile` and `image.toml`. An existing `README.md` is kept and
reported as `keeping existing`, so a hand-written README never blocks initialization or gets
replaced. If it is absent, `init` creates the template README, with or without `--force`.
Everything else in the directory is left untouched.

## outrig image build

`outrig image build` builds a standalone image project (the output of `outrig image init`) and
validates that the result is a working OutRig toolset image. It is the standalone-project
counterpart to [`outrig build`](https://tgockel.github.io/outrig/usage/build.html), which builds
repo-local image-configs.

It reads the project's `image.toml`, serializes it into OCI labels, builds the declared
`Dockerfile` with buildah, and tags the result with the `[image].ref` from `image.toml` --
stamping those labels onto the image. Then it always validates the built image, and -- unless
`--no-test` -- live-tests every MCP server the image declares.

### Synopsis

```
outrig image build [<dir>] [--tag <ref>] [--no-test] [--no-cache]
outrig image build --user [<name>] [--no-test] [--no-cache]
```

| Argument / flag | Default       | Description                                           |
|-----------------|---------------|-------------------------------------------------------|
| `<dir>`         | current dir   | Project directory holding `image.toml`.               |
| `--tag <ref>`   | `[image].ref` | Build tag override; does not edit `image.toml`.       |
| `--no-test`     | off           | Skip the live MCP test; still validates `image.toml`. |
| `--no-cache`    | off           | Force a clean build; passed through to buildah.       |

### What it does

```sh
$ outrig image build rust-dev
[outrig] building image rust-dev
[outrig]   dockerfile: Dockerfile
[outrig]   context:    .
... buildah build output ...
[outrig] image ready
[outrig] image config validated (1 mcp server)
[outrig] mcp fs: initialized (12 tools)
[outrig] image ok
```

After the build, outrig reads the stamped `org.outrig.mcp` label back off the built image and
validates it (every server name well-formed, every command non-empty, every `call-timeout-secs`
between 1 and 3600). By default it then starts
the image, and for each declared MCP server initializes it and calls `tools/list`, reporting the
tool count per server. The image is built locally; nothing is pushed.

Ctrl-C (or SIGTERM, or SIGHUP) once the image is built stops and removes that validation
container before outrig exits, with `130`, `143`, or `129`. A server that never answers its
`initialize` no longer needs it: the test gives up on it after 120 seconds, and on a
`tools/list` after another 120. During the build itself, Ctrl-C reaches buildah
directly, which removes the working containers it created; see
[Cancelling a build](https://tgockel.github.io/outrig/usage/build.html#cancelling-a-build).

### Failure modes

The command exits nonzero -- printing `error: ...` -- in these cases:

- **`image.toml` missing, malformed, or missing required fields** (no `[image].ref`, an empty or
  invalid `[mcp]` table, a partial `[build]`): caught before the build runs.
- **The stamped `org.outrig.mcp` label is missing or malformed**: read back off the built image
  and validated after the build, even with `--no-test`.
- **A declared MCP server cannot initialize or return `tools/list`**, including one that does
  not answer either within 120 seconds: caught during the live test. `--no-test` skips this
  check (the per-server stderr is captured in the error message).

### `--no-test`

`--no-test` skips *only* the live MCP server test. The stamped `org.outrig.mcp` label is still
read back from the built image and validated, so a missing or malformed config still fails. Use
it to verify a build quickly, or in environments where starting the servers is not wanted.

### `--tag` and `--no-cache`

`--tag <ref>` tags the build output as `<ref>` for that invocation instead of the `[image].ref`
in `image.toml`; the file is never rewritten. Short refs are passed to buildah verbatim, so both
`rust-dev` and `rust-dev:0.1.0` work.

Unlike repo-local `outrig build` -- which tags `<image-config-name>:<content-hash>` and skips
the build on a cache hit -- a standalone build tags a stable, caller-named ref with no content
hash, so there is no project-level cache to skip: `--no-cache` only forwards `--no-cache` to
buildah to force a clean build.

The build itself runs into a temporary `outrig-tmp-*` tag and is renamed to `<ref>` once it
succeeds, so a cancelled or failed build cannot leave a half-built image under the name you
asked for -- which may already belong to something else. The rename adds a name to an image
that already exists; no layer is copied. A cancelled build is asked to stop rather than killed,
so buildah removes the per-stage working containers it made; see
[Concepts -> Containers](../concepts/containers.md).

## outrig image inspect

`outrig image inspect` prints the OutRig config labels declared by an image. It is read-only:
local mode checks the local image store and reads labels with `podman image inspect`; remote mode
uses `skopeo inspect` against a registry. Neither mode pulls image layers, creates a container, or
starts an MCP server. Live initialization and `tools/list` checks belong to
[`outrig image build`](#outrig-image-build).

### Synopsis

```
outrig image inspect [--remote] <ref>
```

| Argument   | Description                                   |
|------------|-----------------------------------------------|
| `<ref>`    | Image ref to inspect. Never pulled.           |
| `--remote` | Read registry metadata with `skopeo inspect`. |

### Output

The command writes only the inspect result to stdout. Diagnostics and errors go to stderr.

```sh
$ outrig image inspect rust-dev
image: rust-dev
description: Rust tooling
version: 0.1.0
tags: ["rust","build"]
mcp:
  fs:
    command: ["mcp-server-filesystem","/workspace"]
  db:
    command: ["db-mcp"]
    env:
      TOKEN: "${DB_TOKEN}"
```

`description`, `version`, `tags`, and `sidecar` appear only when the image carries those labels.
If the image has no `org.outrig.mcp` label, inspect still prints the image ref and any metadata it
finds, then omits the `mcp:` section.

Repo-local images built by `outrig build`, `outrig run`, or `outrig mcp` are stamped with an
`org.outrig.mcp` label on cache misses. For those `<image-config-name>:<hash>` refs, inspect shows
the merged MCP declarations from inherited/Dockerfile labels plus `[images.<name>.mcp]`, without
starting a container. Standalone images may additionally show `description`, `version`, and
`tags`.

Use `--remote` when the ref is in a registry and you want the labels without pulling it:

```sh
outrig image inspect --remote ghcr.io/acme/rust-dev:latest
```

Remote inspection requires `skopeo` on `PATH`. Authentication uses the normal container
credentials that `skopeo` reads, such as credentials created by `skopeo login`, `podman login`,
`buildah login`, or `docker login`.

### Failure modes

The command exits nonzero -- printing `error: ...` -- in these cases:

- **The image is not present locally**: inspect reports a local-only not-found error and does not
  attempt a pull.
- **`--remote` is used but `skopeo` is not installed**: inspect reports the missing runtime
  dependency.
- **The registry request fails**: `skopeo` errors, including missing credentials or denied access,
  are reported with the command and stderr tail.
- **The remote ref uses an unsupported transport**: use a plain registry ref or `docker://<ref>`.
- **A declared OutRig label is malformed**: invalid `org.outrig.tags`, `org.outrig.sidecar`,
  or `org.outrig.mcp` values
  fail before anything is started.

## See also

- [outrig init](https://tgockel.github.io/outrig/usage/init.html) -- runs `image add` in a loop as
  the last step of initial setup.
- [Concepts -> Containers](../concepts/containers.md) -- Dockerfile conventions and named
  image-configs.
- [Concepts -> MCP Servers](../concepts/mcp-servers.md) -- the MCP servers `image add`
  scaffolds.
- [AI-assisted design](ai-assisted-design.md) -- design a custom image-config with
  `outrig mcp self`.
- [Reference -> Config](../reference/config.md) -- the `[images.<name>]` schema.
