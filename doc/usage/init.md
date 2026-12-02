# `outrig init`

`outrig init` is the one-shot setup for a new repo. It's a thin orchestrator over two more
focused commands plus one inline repo-config phase:

1. If `~/.outrig/config.toml` is missing, run [`outrig config init`](config.md#outrig-config-init).
2. Create `.agents/outrig/` and `.agents/outrig/config.toml` if absent.
3. Offer to call [`outrig image add`](image.md#outrig-image-add) in a loop.

Each phase is idempotent. Re-running `outrig init` on a fully-set-up repo does nothing for
the first two phases; the image-config loop is always offered (you may want to add another
image-config later).

## Synopsis

```
outrig init [--force]
```

| Flag      | Default | Description                                                                |
|-----------|---------|----------------------------------------------------------------------------|
| `--force` | off     | Overwrite an existing global config; see "Re-running" below.              |

## Run it

```sh
$ cd hello-outrig
$ outrig init
```

If `~/.outrig/config.toml` doesn't exist, outrig walks you through providers and models first
-- the same flow as `outrig config init`, inlined here so first-time users finish in one
session. Every prompt shows the default in `[default: ...]`; press Enter to accept it. Type
`?` and Enter at any text or yes/no prompt for an explanation of what's being asked; pickers
print their options' descriptions before they open.

```
[outrig] no global config found at ~/.outrig/config.toml -- let's create one.

? Pick a provider style [default: chat-completions]:
? Provider name (used in models) [default: openai]:
? Base URL [default: https://api.openai.com/v1]:
? API key environment variable [default: OPENAI_API_KEY]:
? Define a model now? [Y/n]:
? Model name (used in agents) [default: fast]:
? Model identifier [default: gpt-4o-mini]:
? Provider for this model [default: openai]:
? Use this model as default-model? [Y/n]:

[outrig] wrote ~/.outrig/config.toml
```

If the global config already exists, that step is skipped unless `--force` is given:

```
[outrig] using existing global config at ~/.outrig/config.toml
```

With `--force`, it is rewritten instead -- the same providers/models prompts run again,
and the old file's contents are discarded:

```
[outrig] --force: overwriting existing global config at ~/.outrig/config.toml
```

Then the repo half:

```
[outrig] no repo config at .agents/outrig/config.toml -- let's create one.

Configuring models
[outrig] models available in your global config: fast (default: fast)
? Would you like to configure LLM models specific to this repo? [Y/n]:
? Model name [default: fast]:
? Provider for this model [default: openai]:
? Model identifier [default: gpt-4o-mini]:
? Add another model? [y/N]:
? Use this model as default-model? [Y/n]:

Configuring your first agent
? Agent name [default: coder]:
? Preamble (one line, edit later) [default: You are a careful coding assistant.]:

Configuring your first image
? Image-config name [default: hello-outrig-standard]:
? Workspace host-path [default: .]:
? Workspace container-path [default: /workspace]:

[outrig] wrote .agents/outrig/config.toml
```

The default agent name is `coder` (a role-based constant). The default
image-config name is `<repo-folder>-standard` (kebab-cased), so the image-config carries
the repo's identity while the agent carries its role. A folder name with a letter outside
ASCII suggests `standard` instead. The image-config name becomes the repository of the image
built from it, so a name typed here that can't be one is asked for again; see
[`outrig image add`](image.md#outrig-image-add) for the rule.

The workspace answers are held to the rules a config load applies: `host-path` must name an
existing directory, resolved against the repo root, and `container-path` must be absolute and not
`/`. An answer that breaks one is asked for again, after a line saying which.

The model section reads your global `~/.outrig/config.toml` and lists the available models.
Answering "yes" walks the same model-definition prompts as `outrig config init`, except the
new `[models.<name>]` entries land in the repo config (referencing the global providers).
A provider name the global config lacks is asked again rather than defined: a provider
carries an API key, and a repo config may not declare one. You can then optionally pin one
of the new models as the repo's `default-model`. "No" inherits everything from the global
config.

If your global config has no providers, the section instead prints a hint to run
`outrig config init` and skips the prompt -- the agent can't run without a provider.

If you answer "no" to defining repo-specific models, outrig still offers to pin one of
the global models as the repo's `default-model`. The default flips: when your global
config has a `default-model`, declining makes sense (inherit it, default `[y/N]`); when
it doesn't, picking is needed to avoid a config with no resolvable model (default
`[Y/n]`).

If no `default-model` is set anywhere -- globally or at the repo level -- the agent
prompt forces an explicit `model` selection. With no model defined anywhere there is
nothing to pick: outrig says so and writes the agent without a `model`, and `outrig run`
refuses the config until you add one.

Finally the image-config loop:

```
? Add an image-config now? [Y/n]:

  ... (calls `outrig image add` -- see that page for the full prompt sequence)

? Add another image-config? [y/N]:
```

Press Ctrl-C at any prompt to stop; partial files are not written until all answers are
gathered. The repo config is written once its own answers are in, and the first
image-config's answers come after it: `default-image` is written with that image's block, so
stopping in between leaves a config that names no image. Run `outrig init` or
`outrig image add` again to scaffold one; if the repo still has no images or
`default-image`, the first successful image add also selects it as the default.

## What gets written

A minimal `.agents/outrig/config.toml` (image-configs, and the `default-image` naming the
first one, are filled in by `image add`):

```toml
default-agent     = "coder"

[workspace]
host-path      = "."
container-path = "/workspace"

[agents.coder]
# inherits default-model from the global config
preamble = "You are a careful coding assistant."
```

Before writing the file, outrig reads it the way the next `outrig run` will: merged over your
global config and validated. If that would fail, nothing is written, and the error says why --
a global `default-model` that names no model, for one. Two things count as settled: the
image-config `image add` writes next, which `default-image` -- or an agent in your global
config -- will name, and the agent's `model` when no model is defined anywhere, as above.

The global `~/.outrig/config.toml` is written by
[`outrig config init`](config.md#outrig-config-init); the per-image Dockerfile and
`[images.<name>]` block come from
[`outrig image add`](image.md#outrig-image-add).

## Re-running

Without `--force`, `outrig init` skips work that's already done:

- Global config present -> skip the `config init` phase.
- Repo `config.toml` present -> skip the repo-config phase.
- Image-config loop -> always offered, since adding more image-configs later is the expected
  workflow.

`--force` only reaches the global-config phase and the image loop:

- Global config present -> rewritten from scratch (same prompts as a fresh run).
- Repo `config.toml` present -> still skipped. There's no safe "rewrite" semantic for it:
  the file may hold tuned `[images.*]` blocks this orchestrator knows nothing about, and
  a blind overwrite would discard them. Delete it yourself to redo this phase.
- Image-config loop -> each `image add` call runs with `--force`, so a name that collides
  with an existing `[images.<name>]` block or Dockerfile is overwritten instead of refused.

To force only the repo-config phase, there's no targeted command -- it's inline to `init`.
To rewrite only the global config or only one image-config, use the narrower commands
instead: `outrig config init --force` or `outrig image add <name> --force`.

> **TODO: Incomplete** -- non-interactive mode (`outrig init --provider openai --model fast
> ...`) is deferred.

## See also

- [outrig config init](config.md#outrig-config-init) -- the global-config phase, runnable on
  its own.
- [outrig image add](image.md#outrig-image-add) -- scaffolds an image-config;
  `init` calls it in a loop.
- [Concepts -> LLM Providers](../concepts/llm-providers.md) -- what providers, models, and
  agents are and how they compose.
- [Reference -> Config](../reference/config.md) -- every key in both config files.
