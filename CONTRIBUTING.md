# Contributing

## Local checks

Install the musl target matching your architecture once before building:

```sh
rustup target add x86_64-unknown-linux-musl   # or aarch64-unknown-linux-musl
```

`crates/outrig/build.rs` compiles the `outrig-enter` launcher for it, which is the build CI tests
and the release checklist requires. Without the target it warns and builds the launcher
statically for your machine's own target instead, which works the same but needs your static C
library (`libc6-dev` on Debian and Ubuntu, `glibc-static` on Fedora). Only when both fail does it
embed an empty artifact, and then every `view = "primary"` sidecar fails at session start,
including the three this repo's own `.agents/outrig/config.toml` declares. See
[Building without the musl target](doc/usage/no-musl.md). Development happens on Linux: macOS
and native Windows are not supported, and WSL2 is an ordinary Linux build.

The same build script downloads the static CPython every session mounts -- about 36 MB, once per
machine, into `~/.cache/outrig/downloads` -- verifies it against a pinned SHA-256, and embeds it.
Nothing needs doing for that beyond network access on the first build. To build offline, set
`OUTRIG_PYTHON_ARCHIVE` to a copy of the archive the build names; without either, the build warns
and every session fails to start until one succeeds. CI sets `OUTRIG_REQUIRE_PYTHON=1`, which
makes that warning an error.

CI runs the unit suite and `mdbook build` on every push and PR. Run the same checks locally
before opening a PR:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

One unit test needs conntrack:
`network::tests::a_direct_connection_to_the_listener_is_refused_not_dialed` reads
`SO_ORIGINAL_DST` on a loopback connection, which a rootless container -- including the one
this repo's own agent runs in -- cannot answer. There it returns early with a line on stderr
rather than failing. CI sets `OUTRIG_TEST_REQUIRE_CONNTRACK=1`, which makes it panic
instead; set it locally when the environment is supposed to have conntrack and the skip would
hide a real break.

## Public-API snapshots

`crates/outrig/public-api.txt` and `crates/outrig-cli/public-api.txt` are generated records of
each crate's published surface, and CI fails when either has drifted from the code:

```sh
python3 scripts/check-public-api.py --install-missing
```

It needs **Python 3.11 or newer** (it reads the pins with `tomllib`), which is newer than
`scripts/audit-doc-style.py` asks for -- on Ubuntu 22.04 reach for a `python3.11` rather than
the default `python3`. It is kept out of the block above because the first run installs a
pinned nightly and a pinned `cargo-public-api` into a cache directory, which takes a few
minutes; without `--install-missing` the script reports what is absent instead of downloading
anything. Both
pins live in `[workspace.metadata.public-api]` in the root `Cargo.toml`, and the exit code
separates the two ways this fails -- 1 when the surface differs, 2 when the tooling does.

The check does not forbid changing the API. After an intentional surface change, regenerate
with `python3 scripts/check-public-api.py --write` and let the regenerated snapshot travel in
the same commit: that diff is the review material.

## The Python API reference

`doc/reference/python.md` is rendered from the docstrings of the `outrig` package in
`crates/outrig/src/python/outrig/`, and CI fails when the page and the docstrings differ:

```sh
python3 scripts/python-api-reference.py           # check
python3 scripts/python-api-reference.py --write   # render the page again
```

Run it with `--write` after changing a docstring the page carries. A name newly exported from
`outrig/__init__.py` fails the check until the script's `SECTIONS` or `KERNEL_ONLY` gives it a
place on the page.

## The session renderer

`scripts/render-session.py` turns a session's event log into a page a browser opens, and the log
holds model-written and user-typed text. Its tests run it through `uv`, the way a person does, and
assert that nothing in the record reaches the page as markup:

```sh
uv run --script scripts/render-session-test.py
```

They need only [uv](https://docs.astral.sh/uv/). Run them after changing the renderer, and after
adding or renaming an event in `crates/outrig/src/harness/event.rs`: one test fails until the
renderer's fixture covers every event the log can hold. The cases for `--host`, which serves the
page instead of writing it, bind loopback ports and fetch over HTTP; they stop what they start.

## Packaging

What gets published is not what `cargo test` builds. `crates/outrig/build.rs` compiles the
`outrig-enter` launcher out of the crate's own sources at build time and degrades any failure --
including sources that are not in the archive, which its static fallback build cannot compile
either -- to a cargo warning and an empty artifact. A published crate missing
`src/container/enter/launcher.rs` would therefore build green and then fail every
`view = "primary"` sidecar at session start.

CI's `package` job closes that by packaging both crates with `OUTRIG_REQUIRE_ENTER=1`, which
makes a missing musl build a build error, against the packaged archive rather than the working
tree:

```sh
OUTRIG_REQUIRE_ENTER=1 cargo package --locked -p outrig -p outrig-cli
```

Unlike an ordinary build it needs the `<arch>-unknown-linux-musl` target installed: the variable
rules out the fallback.

## End-to-end tests

Tests gated behind `#[cfg(feature = "e2e")]` exercise real podman containers. CI runs them,
on every pull request, against the podman and buildah the GitHub runner images already ship --
the `live-e2e` job, one row on `ubuntu-24.04` and one on `ubuntu-24.04-arm`, both issuing:

```sh
cargo test --workspace --locked --features outrig/e2e,outrig-cli/e2e
```

Run the same command yourself. Both crates declare `e2e`, so the feature has to be named per
package or one crate's suite silently stays out. Prefix it with `OUTRIG_REQUIRE_ENTER=1` to
match CI: without it a build with no musl target tests the static fallback launcher instead,
and one where that fails too runs the `view = "primary"` tests against no launcher, so they
fail as a missing helper rather than as a missing musl target.

Prerequisites: rootless `podman` + `buildah` on `PATH`, plus `nft` and `nsenter` for the
network-interceptor tests. The two run-time tests have different requirements:

- `quickstart_mocked` (always runs under `--features e2e`) needs only podman/buildah. It
  drives `outrig init -> build -> run` end-to-end against a hand-rolled mock OpenAI
  server, so no API key or network egress is required for the LLM leg. Expect ~30-60 s
  with a warm image cache; the first cold run can take several minutes for `buildah` to
  pull and assemble the default Debian-based image.
- `quickstart_real_api` is opt-in. Run it with both `OUTRIG_E2E_REAL_API=1` and a real
  `OPENAI_API_KEY` exported to exercise the live OpenAI endpoint. The cost is negligible
  (~$0.01 of `gpt-4o-mini` per run); the test retries the run leg up to twice to absorb
  LLM non-determinism.
- The remaining e2e tests (`run_smoke`, `image_add_buildable`, `image_build_smoke`,
  `container_lifecycle`, etc.) only need podman/buildah.

## Documentation

Docs live in `doc/` and render as an mdbook:

```sh
cargo install mdbook mdbook-mermaid --locked
mdbook serve   # live preview on http://localhost:3000
mdbook build   # static HTML in target/book/
```

CI also runs [lychee](https://lychee.cli.rs) against the markdown sources to catch broken
intra-doc links (`lychee --offline 'doc/**/*.md' README.md CONTRIBUTING.md`).

## Workflow

The implementation queue lives in [`plan/todo/`](plan/todo/README.md); design docs live in
[`doc/`](doc/README.md). The harness conventions for advancing the queue are described in
[`.claude/CLAUDE.md`](.claude/CLAUDE.md).

## Releasing

Cutting a release (tagging and publishing to crates.io) is documented in
[`RELEASING.md`](RELEASING.md).
