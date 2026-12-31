# outrig-cli

`outrig-cli` provides the `outrig` command: it runs an LLM agent on your host and keeps what the
agent does inside a [podman](https://podman.io/)-managed container -- the MCP servers whose tools
it calls under `outrig run`, or the Python it writes under `outrig run-new`, a preview -- so tools
like filesystem and shell access stay inside the sandbox you define. The agent layer is the
[Rig](https://github.com/0xPlaygrounds/rig) crate; outrig's job is to run Rig in the host process
and give it a container-isolated tool set.

To run agent sessions from your own Rust program, or to use only the container and MCP machinery,
depend on the [`outrig`](https://crates.io/crates/outrig) library crate instead.

## Install

```sh
$ cargo install outrig-cli
```

This installs the `outrig` binary.

## At a glance

You define the sandbox in your repository: a `Dockerfile` for the container and an
`.agents/outrig/config.toml` describing which MCP servers run inside it and which LLM the agent
talks to. Then you run `outrig run` and talk to the agent over a stdin/stdout REPL:

```sh
$ outrig run
[outrig] agent: coding (model: fast / provider: openai / gpt-4o-mini)
[outrig] container outrig-20260502T103412-3f2a98ac started
[outrig] mcp servers: fs, shell
> what's in this repo?
This repo is a Rust project named "outrig". The top level contains Cargo.toml,
src/, and doc/. src/ has lib.rs and main.rs...
> ^D
[outrig] session 20260502T103412-3f2a98ac ended
```

## Commands

```sh
outrig init               # set up global config and scaffold an image config
outrig config init        # configure global settings interactively
outrig run                # start an interactive agent session
outrig run-legacy         # the same interactive session
outrig run-new            # preview: a session whose agent acts by writing Python
outrig run-new worker.py  # preview: run a Python program on the host
outrig run-new --resume /path/to/session/continuation/1  # resume a published checkpoint
outrig mcp                # serve the configured MCP servers as one MCP over stdio
outrig design prompt      # generate AI-assisted design prompts
outrig build              # build (or cache-hit) the session image
outrig image add          # scaffold a new image config in the repo
outrig image init|build   # create / build a standalone image project
outrig image inspect      # read an image's OCI labels without starting it
outrig ls|logs|discard|clean   # inspect and prune sessions
outrig logs <sid> --checkpoint 1  # inspect a checkpoint, without its saved payload
```

`run-new --resume` starts a new interpreter from a published checkpoint directory. It restores
selected files and history and opens with a reset notice; it never replays previous executions.
Existing workspace files with different content are kept and reported. Supply bindings and services
again for fresh authority. A missing or damaged checkpoint fails before a container starts.
For host programs, use `outrig.Session(resume=package_or_checkpoint, reconciliation={"facts": [...]})`;
checkpoint identities also require the owner's `storage` adapter.

## Documentation

Full docs render as an mdbook at <https://tgockel.github.io/outrig/>. Source lives in the
[repository](https://github.com/tgockel/outrig).

## License

Licensed under the Apache License, Version 2.0.
