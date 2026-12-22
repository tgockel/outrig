# 0003-70 -- The docs describe what the phase added

## Context

`0003-38` writes the reader's account of the system `0003-01` through `0003-37` built: the Python
runtime, hosted objects, skills, typed agents, agent classes, host programs, and MCP demoted from
the way an agent acts to one integration surface among others. The planning round of 2026-10-28
appended `0003-39` through `0003-68` after it, from the requirements of the first application to
embed the harness (`plan/phase/0003-python/README.md`, "Tasks"), and kept `0003-38` where it was:
a thirty-task insertion is not the kind the five earlier renumberings were for, and the first
account should not wait on it. Each appended task documents its own addition as it lands --
its config keys in `doc/reference/config.md`, its events in `doc/reference/events.md`, its rows in
`lifecycle.md`'s close table, its `SECURITY.md` bullet where it grants something -- per
`next-task/SKILL.md`. What none of them owns is the account across them: what a Rust owner does
with a Session from construction to resume, what a facility is to the model and to the operator,
how a channel, a service and an MCP service differ to an agent that reaches all three, and what a
save is and is not.

Three pages `0003-38` writes or rewrites are changed again by the appended tasks and need a
second pass rather than a patch each: `doc/concepts/mcp-servers.md` and `doc/concepts/
mcp-trust-model.md`, which `0003-38` makes say MCP is one surface among others and `0003-54`
through `0003-57` then give the Session's own placements and a presenter; the Python-runtime
concepts page, whose account of agent classes `0003-41`, `0003-42` and `0003-45` change
(construction before attachment, facilities, the instance as `self`); and the host-programs
usage page, beside which a Rust embedder now needs its own.

Note that eight `doc/` pages are symlinks into `crates/outrig-cli/src/mcp_self/docs/`: five under
`concepts/` (`containers`, `mcp-servers`, `mcp-trust-model`, `subagents`, `workspace`),
`reference/config.md`, `usage/ai-assisted-design.md` and `usage/image.md`. Editing them edits
shipped tool output, and a link from one of them to a page outside that set is an absolute
`https://tgockel.github.io/outrig/` URL (`every_internal_link_resolves_to_a_registered_page`), as
`0003-38` records.

## Goal

Someone reading the docs finds the system that exists after `0003-68`: what an embedder can do
from Rust, what an agent is given and sees, how messages, services and MCP services reach it,
what a save holds and a resume restores, and which key, event and command belongs to each.

## Deliverables

- **A usage page for Rust embedders**, `doc/usage/embedding.md`, beside the host-programs page:
  `SessionBuilder` with application code, facilities, services, channels and MCP declarations;
  constructing the primary and holding its handle (`0003-46`); the stop read, the per-round facts
  and the roster (`0003-48`, `0003-49`); the model-request limit and its reset (`0003-50`); save,
  sleep and resume with a storage adapter (`0003-58` through `0003-65`); and what the owner must
  never infer from the stream. `crates/outrig/README.md` gains a short example of the same, which
  compiles as a doctest since `lib.rs` includes the README.
- **The concepts pages brought to the appended system.** The Python-runtime page: construction
  before attachment, the facility dict and what a child is told of, the instance as `self`, the
  `task` alias, helpers against requests, contributions. `doc/concepts/mcp-servers.md` and
  `mcp-trust-model.md`: the Session's placements, the rule that a credentialed server is never
  primary-view, exact names, structured results, the three dispatch states, and that reconnect
  replays nothing. The hosted-objects page: a service beside a hosted object, with the same grant
  rule and the same events.
- **A concepts page for continuation**, `doc/concepts/continuation.md`: the pause against the
  close; what a save holds and never holds; designation and why nothing is captured by scan;
  the cut and its writers; save against sleep; the resume notice and what "the world may be ahead
  of the save" means; the format's version and its compatibility rule; and the CLI's `--resume`.
- **A concepts page for channels**, or a section of the runtime page (fork 1): the user channel
  as one external channel; plain against request kinds; wake policy; what accepted, refused and
  uncertain mean to the agent; that a round's end is not task completion and idle is the owner's
  signal.
- **The config reference for every key the appended tasks added**, in `doc/reference/config.md`:
  application code, facilities, services, external channels, MCP declarations and policy, the
  model-request limit, `selection` on an alias, the continuation keys, and the table of which
  settings apply to an owner-constructed root and which never do, extended from `0003-38`'s
  table for host programs.
- **`doc/reference/events.md` extended with every event type the appended tasks added**, checked
  against the emitting sites, with the producer record first (`0003-66`), the correlation rule
  (`0003-67`) and the audience each field belongs to (`0003-68`); and `doc/reference/cli.md` with
  `--resume` and any REPL command the continuation tasks add.
- **A `SECURITY.md` consistency check** against `plan/phase/0003-python/security.md` and the
  appended pages: what application code grants, that a facility dict is a view and not a grant,
  what a service grants, that a credentialed MCP server is never primary-view, and that a save
  holds message bodies and designated files and is the owner's to protect.
- Any `TODO: Incomplete` marker whose behavior is now real, dropped -- and any that is still
  honest, kept.

## Acceptance

- `python3 scripts/audit-doc-style.py` exits 0.
- **No page describes a mechanism as planned that `0003-68` has landed, and none as landed that a
  task left out.** Checked by reading each appended task's `## Decisions`.
- Every relative link resolves, the self-docs MCP server still serves the edited pages, and the
  symlink test passes.
- **Every config key the appended tasks added appears in `doc/reference/config.md`**, checked
  against `Config`'s fields rather than against memory.
- **Every event `type` the code emits appears in `doc/reference/events.md`**, checked against the
  emitting sites; the renderer's fixture sweep agrees.
- `cargo rustdoc -p outrig --lib -- -D warnings` passes and the README example compiles.
- `SECURITY.md` agrees with `security.md` and the appended pages on every point they changed,
  checked by reading.
- `cargo test --workspace` passes.

## Design forks

1. **One concepts page for channels, or a section of the Python-runtime page -- Open.** Start
   with a section, as `0003-38`'s fork 1 starts with one runtime page, and split only if it stops
   being readable.
2. **Whether the Rust embedding page and `crates/outrig/README.md` share one example -- Recommended:
   yes**, the README's being the shorter cut of the page's, so the doctest keeps the page honest.

## Dependencies

- **Hard: `0003-38`.** The first account, which this one extends rather than rewrites.
- **Hard: `0003-47`, `0003-50`, `0003-53`, `0003-57`, `0003-59`, `0003-65`, `0003-68`.** The last
  task of each cluster, so every subject documented here exists.
- **Soft: every task from `0003-39` to `0003-68`**, each of which drops its own markers. This one
  is done last.

## See also

- `plan/done/phase/0003-python/tasks/0003-38-docs-describe-what-exists.md` -- the first pass, and the symlink note.
- `plan/phase/0003-python/README.md` -- the appended deliverables and the third milestone.
- `crates/outrig-cli/src/mcp_self/docs.rs` -- the `include_str!` sites and the symlink test.


## Decisions

- Keep channels as a section of the runtime page: the distinction between messages, requests and
  callable facilities belongs beside waiting and rounds. Move the already-landed detailed recovery
  sections to `doc/concepts/continuation.md`, with a new conceptual overview and compatibility
  account; retain forwarding sections for the runtime page's previous anchors. Move service
  detail beside hosted objects, preserving its runtime anchor too. This removes duplication rather
  than adding a second independent API description.
- The Rust embedding guide and library README share the constructed-root example verbatim. The
  README's hidden async wrapper makes it a doctest; `scripts/documentation-test.py` checks that
  the guide's example stays identical. The guide distinguishes the owner-driven built-in primary
  from an application root whose runner drives its rounds.
- Config coverage is against `Config`, `ContinuationConfig`, `Model`, `Agent` and `McpServerSpec` fields. Application
  code, facilities, Rust services, external backends and storage are owner API values, not TOML
  tables; document that explicitly rather than inventing keys. A Rust owner opts into cadence with
  `save_cadence`; `[continuation]` is wired by the CLI, not read automatically by the builder.
- Preparation reuse and preparation bypass are different. `PrepareOptions::refresh = false` reuses
  a successfully reviewed selection; `SaveOptions::preparation = None` and Python `prepare=False`
  bypass review altogether. CLI `/save` and `/sleep` take the latter path. Correct the earlier
  unqualified claim that every sleep asks, while retaining the stronger rule for sleep preparation.
- Preserve the seven incomplete markers: legacy MCP health/restart, known-server suggestions,
  provider styles/Anthropic extras, noninteractive config/init, config sharing and legacy multiline input
  remain outside the implemented surface. Remove the README's stale claim that capture/storage/
  stopping are not implemented. Add the missing CLI `--resume` entry and its script-mode refusal.
- Event kinds and audience classifications already landed with their individual tasks. Put the
  producer/version account first and link the owner's control-plane reads rather than re-listing
  fields in another guide. Keep bundled self-docs links to new pages absolute and leave the eight
  symlinks intact. SECURITY gains checkpoint sensitivity and current-mount restore authority.
- `/simplify` is not installed in this session. Review reuse, correctness and readability directly;
  the existing renderer sweep and self-docs tests remain the event/link gates, with a small new
  CI documentation test for config-field coverage, navigation and shared-example drift.


## Acceptance evidence

- Style: `python3 scripts/audit-doc-style.py` reports Width, Links and Spelling OK.
- Implemented versus deferred: review the completed task decisions and the owner/builder, root,
  channels, services/MCP, history/cut/save/resume and event sources. Keep the documented deferrals
  for host-program facilities/backends and legacy-only features. Review found and corrected the
  cadence wiring and preparation-bypass distinction; the selected-root resume rule was corrected
  in the follow-up review below.
- Links and shipped docs: `DocumentationTests.test_all_relative_file_links_resolve` checks bare
  and dot-relative links; `test_new_pages_are_in_the_book` checks navigation. The existing
  `mcp_self::docs::tests::every_internal_link_resolves_to_a_registered_page`,
  `every_embedded_page_is_what_doc_resolves_to` and `get_doc_returns_markdown` cover bundled pages
  and symlinks. All eight symlinks remain symlinks.
- Config: `DocumentationTests.test_config_fields_are_documented` derives keys from `Config`,
  `ContinuationConfig`, `Model` and `Agent`; `test_mcp_transport_fields_are_documented` covers
  the nested MCP declaration. No owner-only API is presented as an invented config table.
- Events: all 124 typed `Payload` kinds appear in the reference; all source `Payload::` emitting
  variants map to that catalog. The renderer's `test_the_sweep_covers_every_event_there_is` and
  full 130-test suite pass, including projection and correlation coverage. The fixture remains
  the existing single event-kind gate, not a second copied list.
- Rust documentation: `cargo rustdoc -p outrig --lib -- -D warnings` passes. The README is included
  by `lib.rs`; `cargo test -p outrig --doc` compiles its examples, and the new
  `test_embedding_example_is_compiled_by_the_readme` guards the shared guide body.
- Security: read against the phase security design and the appended decisions. Application code
  is container code, facility maps are views, services and bindings are session grants, credentialed
  MCP is excluded from primary views, and checkpoint storage is the owner's sensitive record.
  Saved host paths grant no restore authority and uncertain effects are never replayed.
- Generated Python reference: `python3 scripts/python-api-reference.py` passes unchanged.
- Clippy and formatting: `cargo clippy --all-targets -- -D warnings` and
  `cargo fmt -- --check` pass. Cargo reports existing manifest unused-dependency warnings.
- The first default-concurrency workspace run passed 2,849 library tests but hit the timing-sensitive
  `owner::tests::a_failed_start_holds_the_grace_of_a_program_that_gives_up_on_it`; its isolated rerun
  passes. The bounded rerun passed the full library suite (2,850 tests, 11 ignored), then failed the CLI's
  `paths::tests::config_lock_supports_write_search_only_directory`: the environment still grants
  read access after the test removes it. The identical test fails on unchanged HEAD `51476531`
  in a detached `/tmp` worktree; that worktree was removed. The remaining CLI suites run with
  only this assertion excluded, rather than weakening its production test.

- Final verification: `cargo test --workspace -- --test-threads=16
  --skip config_lock_supports_write_search_only_directory` passes, including CLI integration tests,
  the self-docs server and all 13 library doctests. The earlier comparison reused build artifacts
  containing its temporary manifest path; rebuilding the two workspace packages cleared that
  test-only path failure before this final run. No test or production behavior was weakened.
- The task exhausts the numbered queue. Filing it does not independently certify the phase's
  live-environment exit criteria; leave the phase README in `plan/phase/` for that review and
  leave follow-ups in `plan/next/` until the owner grooms them.

- The owner approved the documentation pass and staging, including the recorded baseline test
  exclusion. The commit is left to the owner because this container has no signing identity.


## Review corrections

The initial documentation commit was rejected in follow-up review for three inaccurate exclusions.
The implementation is unchanged; the corrected account distinguishes:

- **Session policy from root model resolution.** A builder's explicitly named agent survives
  `no_primary()` in `child_setup`. `Session::new` uses `Config::limits(agent)` for the shared
  ledger and children. Agent-first overrides therefore govern token budget, concurrency, request
  counts and model-request allowance/warnings. `ConstructSpec` can override the latter two for its
  root. The class's instructions and explicit model are separate; root model resolution does not
  apply the agent's preamble or model-request settings such as `max-tokens`. Correct both config
  applicability paragraphs and the embedding guide.
- **Channel endpoints from descriptive facility listings.** `outrig.bindings` includes a channel
  under the facility dict's mapping key, while `runtime.channels` uses its declared channel name.
  Only `runtime.facilities` omits its description. Correct the runtime and embedding pages; the
  regression uses different mapping and declaration names to exercise the distinction.
- **Eligible roots from retained histories.** Resume filters histories by the manifest's `root_id`
  before checking for an ambiguous root. A checkpoint can retain a released root's history and
  select its sole resident replacement. With no selected id, multiple eligible roots are refused;
  an id with no eligible history also fails. Correct continuation and embedding, without implying
  that a resume recreates the released roots.

Regression coverage added:

- `agent::root_tests::owner_root_limits_keep_the_builder_profile_and_spec_overrides`: a no-primary
  named builder gives its root the profile's 400-request allowance instead of the top-level 40,
  profile warning thresholds and shared token budget; a second root's spec overrides its allowance
  and warnings.
- `agent::external_tests::owner_root_channel_lookup_includes_bindings_but_not_facility_briefs`:
  the root resolves an aliased channel through `outrig.bindings`, gets the same endpoint through
  `runtime.channels` by declared name, and sees no descriptive facility entry.
- `harness::resume::tests::owner_root_history_selection_allows_retained_released_roots`: a selected
  replacement resumes with both histories retained, while ambiguous or missing selection fails.

Review verification: all three new regressions pass. The full workspace suite passes with
`--test-threads=8 --skip config_lock_supports_write_search_only_directory`, retaining only the
previously demonstrated environment exclusion. A concurrent attempt also hit the existing
architecture-loader test's `ExecutableFileBusy`; it passed alone and in the final full run.
Clippy with warnings denied, formatting, rustdoc with warnings denied, the doc-style audit,
the five documentation checks and generated Python-reference check pass. No production behavior
or public API was changed; the Rust additions are regression tests only.
