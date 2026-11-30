//! Repo-config phase of `outrig init`, plus the bootstrap fallback used
//! by `outrig image add` when run in an uninitialized repo.
//!
//! Two public entry points share one private writer:
//! - [`ensure`] is what `outrig init` calls: idempotent: write the config
//!   if missing, log + skip if present.
//! - [`resolve_or_bootstrap`] is what `outrig image add` calls before
//!   dispatching: walk up to find an existing `.agents/outrig/config.toml`,
//!   and on `NoRepoConfig` prompt the user to bootstrap one against `cwd`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config_init;
use crate::error::{OutrigError, Result};
use crate::hf::HfTreeFetcher;
use crate::image_setup::add as image_add;
use crate::init::prompt::{Field, PromptSource};
use crate::paths::{
    find_repo_root_from, ignore_repo_config_locks, load_global_or_empty, lock_config_write,
    repo_config_path, report_config_warnings, resolve_global_config, write_atomic_if_absent,
};
use outrig::config::{Agent, Config, ImageConfig, LlmProvider, Model, Workspace, merge};

/// Idempotent. Returns `Some(image_name)` when this call wrote the
/// repo config (the user named an image during the bootstrap), or
/// `None` when the file already existed and was left alone. Callers
/// thread the name into the subsequent `image_setup::add::run_with` so the
/// image-name prompt doesn't fire twice.
pub async fn ensure(
    repo_root: &Path,
    global_path: &Path,
    prompt: &mut impl PromptSource,
    hf: &mut impl HfTreeFetcher,
) -> Result<Option<String>> {
    let cfg_path = repo_config_path(repo_root);
    if cfg_path.exists() {
        eprintln!(
            "[outrig] using existing repo config at {}",
            cfg_path.display()
        );
        return Ok(None);
    }
    eprintln!(
        "[outrig] no repo config at {} -- let's create one.",
        cfg_path.display()
    );
    let name = write_repo_config(repo_root, Some(global_path), None, prompt, hf).await?;
    Ok(Some(name))
}

/// Resolve the repo root for `outrig image add`. Walks up via
/// [`find_repo_root_from`]; on [`OutrigError::NoRepoConfig`] prompts
/// the user, and on yes bootstraps the repo config against `cwd` and
/// returns `cwd`. On no, re-raises `NoRepoConfig` so the exit code and
/// error string match the previous behavior for scripts that test the
/// unconfigured case.
/// `name` is the image `image add` was given, if any. One it can't build
/// is refused before anything is asked or written; otherwise the
/// bootstrap hands it to `image add` as `default-image` rather than asking for one.
/// Returns the resolved repo root paired with `name` (or, when that is
/// `None` and the bootstrap ran, the name it asked for), and whether this
/// call is the one that wrote the config: the caller's own signal for
/// whether to set `default-image` on a fresh bootstrap, rather than a
/// separate walk whose `stat` could disagree with the root it resolved.
/// An empty repo config can also recover on a later call.
///
/// [`resolve_global_config`] is called twice around the "configure now?"
/// prompt, not once before it: an explicit `--global-config` that is
/// already gone is refused before the prompt fires, so a script with
/// nothing scripted for it fails on the missing file rather than hanging
/// on the question; the second call, right before the bootstrap reads the
/// file, catches one removed during the wait a user paces rather than
/// handing the bootstrap a path that read empty (#505).
pub async fn resolve_or_bootstrap(
    cwd: &Path,
    global_override: Option<&Path>,
    name: Option<String>,
    prompt: &mut impl PromptSource,
    hf: &mut impl HfTreeFetcher,
) -> Result<(PathBuf, Option<String>, bool)> {
    // Ahead of the bootstrap, which would walk a fresh repo through its
    // prompts and write the name as its `default-image`.
    if let Some(name) = &name {
        image_add::check_name(name).map_err(OutrigError::from)?;
    }
    match find_repo_root_from(cwd) {
        Ok(root) => Ok((root, name, false)),
        Err(OutrigError::NoRepoConfig) => {
            // Fails fast, ahead of the prompt below, when an explicit
            // `--global-config` is already missing.
            resolve_global_config(global_override)?;
            eprintln!(
                "[outrig] no .agents/outrig/config.toml found in {} or any parent.",
                cwd.display()
            );
            // The directory becomes the read-write workspace (`host-path = "."`),
            // so say so, and decline by default where nothing marks it a project:
            // Enter in `$HOME` must not hand the whole home directory to every
            // later `outrig run` that walks up to this config.
            let in_git = in_git_repo(cwd);
            eprintln!(
                "[outrig] the config would go in {}, which is then mounted read-write \
                 as the workspace.",
                cwd.display()
            );
            if !in_git {
                eprintln!(
                    "[outrig] {} is not inside a git repository, so this defaults to no.",
                    cwd.display()
                );
            }
            if !prompt.ask_bool(&CONFIGURE_NOW_FIELD, in_git).await? {
                eprintln!("[outrig] skipping; run `outrig init` later to set up.");
                return Err(OutrigError::NoRepoConfig.into());
            }
            // Re-resolved here, at the read itself: the prompt above waits on
            // the user's own pace, so an explicit `--global-config` checked
            // only before it could vanish in the meantime and be read as an
            // empty config instead of refused (#505).
            let global_path = resolve_global_config(global_override)?;
            let name = write_repo_config(cwd, global_path.as_deref(), name, prompt, hf).await?;
            Ok((cwd.to_path_buf(), Some(name), true))
        }
        Err(other) => Err(other.into()),
    }
}

/// Whether `dir`, or a directory above it, holds a `.git` (a directory, or
/// the file a worktree or submodule has). Only a hint that `dir` is a project
/// rather than, say, a home directory.
fn in_git_repo(dir: &Path) -> bool {
    dir.ancestors().any(|d| d.join(".git").exists())
}

/// Walks the three repo-config sections (image / model / agent),
/// builds a [`Config`], serializes to TOML, and writes atomically via
/// [`write_atomic_if_absent`] once [`check_loads`] finds the next load would take
/// it; when that finds otherwise, nothing is written. Section headers
/// signal each transition so the prompts don't bleed together. A given
/// `image_name` is not asked for. Neither is written here: the `image add`
/// that follows writes the name as `default-image`, with the image's block,
/// so an interrupt before it leaves no config naming a missing image.
/// Returns the name for it.
async fn write_repo_config(
    repo_root: &Path,
    global_path: Option<&Path>,
    image_name: Option<String>,
    prompt: &mut impl PromptSource,
    hf: &mut impl HfTreeFetcher,
) -> Result<String> {
    eprintln!();
    eprintln!("Configuring models");
    let global = load_global_summary(global_path)?;
    let model_choices = ask_repo_models(prompt, &global, hf).await?;

    // Agent before image: the image section then flows directly
    // into `image_setup::add`'s base/toolchains/MCP prompts without an
    // agent-section interruption.
    eprintln!();
    eprintln!("Configuring your first agent");
    let agent_name = prompt
        .ask_string(&AGENT_NAME_FIELD, DEFAULT_AGENT_NAME)
        .await?;
    // If neither the global nor the repo sets a default-model, the agent
    // *must* pin its own to produce a config that validates. Otherwise
    // the agent inherits whichever default is set.
    let agent_model = ask_agent_model(prompt, &global, &model_choices).await?;
    let preamble = prompt
        .ask_string(&PREAMBLE_FIELD, "You are a careful coding assistant.")
        .await?;

    eprintln!();
    eprintln!("Configuring your first image");
    let image_name = match image_name {
        Some(name) => name,
        None => image_add::ask_name(prompt, repo_root).await?,
    };
    let workspace = ask_workspace(prompt, repo_root).await?;

    // The agent `ask_agent_model` said is written without a model, when no
    // model exists anywhere; settled before `render` consumes both.
    let modelless_agent = (model_choices.models.is_empty() && global.models.is_empty())
        .then(|| agent_name.clone());
    let toml_text = render(
        agent_name,
        agent_model,
        workspace,
        model_choices,
        preamble,
    )?;
    let cfg_path = repo_config_path(repo_root);
    check_loads(
        &toml_text,
        repo_root,
        global_path,
        &image_name,
        modelless_agent.as_deref(),
    )
    .map_err(|e| {
        let merged_with = global_path.unwrap_or(Path::new("no global config"));
        OutrigError::Configuration(format!(
            "not writing {}: merged with {}, it would not load: {e}",
            cfg_path.display(),
            merged_with.display()
        ))
    })?;
    ignore_repo_config_locks(repo_root)?;
    let lock = lock_config_write(&cfg_path)?;
    if !write_atomic_if_absent(&cfg_path, &toml_text)? {
        return Err(OutrigError::Configuration(format!(
            "{} already exists; leaving the repo config unchanged.",
            cfg_path.display()
        ))
        .into());
    }
    drop(lock);
    eprintln!();
    eprintln!("[outrig] wrote {}", cfg_path.display());
    Ok(image_name)
}

/// Asks for the workspace's two paths, each until the rules a load holds
/// them to accept it, so a mistyped one is asked for again here rather than
/// refused by the next `outrig run`. Each check can fail only the answer it
/// follows: the probe holds the workspace and nothing else, and the
/// `container-path` check runs without a repo root, so the `host-path`
/// already taken is not looked for on disk again. With the global config in
/// the probe, a fault no answer can fix would be asked about forever. The
/// defaults always pass -- `.` is the repo root, and `/workspace` is
/// absolute.
async fn ask_workspace(prompt: &mut impl PromptSource, repo_root: &Path) -> Result<Workspace> {
    let default = Workspace::default();
    let mut probe = Config::default();
    loop {
        let host_path = prompt
            .ask_string(&HOST_PATH_FIELD, &default.host_path().to_string_lossy())
            .await?;
        probe.workspace.set_host_path(host_path);
        match probe.validate(Some(repo_root)) {
            Ok(()) => break,
            Err(e) => eprintln!("[outrig] {e}"),
        }
    }
    loop {
        let container_path = prompt
            .ask_string(
                &CONTAINER_PATH_FIELD,
                &default.container_path().to_string_lossy(),
            )
            .await?;
        probe.workspace.set_container_path(container_path);
        match probe.validate(None) {
            Ok(()) => return Ok(probe.workspace),
            Err(e) => eprintln!("[outrig] {e}"),
        }
    }
}

/// Snapshot of the parts of the global config we surface in the model
/// section. Providers come along so the repo-model loop can validate
/// `provider = "<name>"` references against what's actually defined.
#[derive(Default)]
struct GlobalSummary {
    providers: BTreeMap<String, LlmProvider>,
    models: Vec<String>,
    default_model: Option<String>,
}

/// Best-effort load of the global config. A missing file, or no global config
/// at all, yields an empty summary (the user will be prompted to run `outrig
/// config init`); what the load sets aside is reported as it would be for
/// `outrig run`, and an error propagates so a corrupt config surfaces
/// immediately.
fn load_global_summary(global_path: Option<&Path>) -> Result<GlobalSummary> {
    let cfg = load_global_or_empty(global_path)?;
    report_config_warnings(&cfg);
    // Only rows a validated load would accept. `load_global` parses without
    // validating, and since `provider` became optional a broken row survives
    // parsing -- offering one as a choice would write a repo `default-model`
    // that the next load rejects outright. `model_candidates` enforces the
    // whole model contract, shape included: a row that is neither shape or
    // that carries a provider-shape field alongside `alias` fails it, as does
    // an empty, dangling, cyclic, or over-deep graph, and so does an alias
    // whose target is itself malformed.
    let models: Vec<String> = cfg
        .models
        .keys()
        .filter(|name| cfg.model_candidates(name).is_ok())
        .cloned()
        .collect();
    // A default naming a row that did not survive is worse than no default: it
    // would be inherited silently and fail at the next load. Dropping it makes
    // the prompt ask, which is the honest outcome.
    let default_model = cfg
        .default_model
        .filter(|name| models.iter().any(|kept| kept == name));
    Ok(GlobalSummary {
        providers: cfg.providers,
        models,
        default_model,
    })
}

/// Surface what the global config offers, then on yes walk the repo-model
/// definition loop (reusing `config::init`'s prompt sequence) plus the
/// default-model selection. Returns the new repo-local models and the
/// repo-level `default-model` to embed in the rendered config; an empty
/// map / `None` means "inherit everything from global".
async fn ask_repo_models(
    prompt: &mut impl PromptSource,
    summary: &GlobalSummary,
    hf: &mut impl HfTreeFetcher,
) -> Result<RepoModelChoices> {
    if summary.providers.is_empty() {
        eprintln!(
            "[outrig] no providers defined in your global config -- run \
             `outrig config init` first; without a provider this agent \
             can't reach an LLM."
        );
        return Ok(RepoModelChoices::default());
    }

    let listing = if summary.models.is_empty() {
        "(none)".to_string()
    } else {
        summary.models.join(", ")
    };
    match &summary.default_model {
        Some(d) => {
            eprintln!("[outrig] models available in your global config: {listing} (default: {d})")
        }
        None => eprintln!("[outrig] models available in your global config: {listing}"),
    }

    if prompt.ask_bool(&CONFIGURE_REPO_MODELS_FIELD, true).await? {
        // No new providers here: a provider carries an API key, and a repo
        // config may not declare one (`Config::validate_as_repo`), so a name
        // the global config lacks is re-asked rather than defined.
        let (models, _no_new_providers) =
            config_init::prompt_models_loop(prompt, &summary.providers, hf, false).await?;
        let default = config_init::prompt_default_model(prompt, &models).await?;
        return Ok(RepoModelChoices {
            models,
            default_model: default,
        });
    }

    // User declined to define repo-specific models. Offer to pin one of
    // the global models as the repo's default-model anyway -- skipping
    // the prompt would leave a config with no `default-model` when the
    // global also has none, which fails validation.
    let default = ask_repo_default_model_from_global(prompt, summary).await?;
    Ok(RepoModelChoices {
        models: BTreeMap::new(),
        default_model: default,
    })
}

/// Offered after the user declined to define repo-specific models. The
/// gate's default flips with whether a global default already exists --
/// if it does, inheriting is the natural choice (default N); if not,
/// picking is needed to avoid a broken config (default Y).
async fn ask_repo_default_model_from_global(
    prompt: &mut impl PromptSource,
    summary: &GlobalSummary,
) -> Result<Option<String>> {
    if summary.models.is_empty() {
        return Ok(None);
    }
    let prompt_default = summary.default_model.is_none();
    if !prompt
        .ask_bool(&REPO_DEFAULT_MODEL_FIELD, prompt_default)
        .await?
    {
        return Ok(None);
    }
    Ok(Some(pick_global_model(prompt, summary).await?))
}

/// Forces the agent to pin its own `model` when there's no default-model
/// set anywhere -- otherwise the merged config fails the
/// `agent omits 'model' and no top-level 'default-model' is set`
/// validation rule. When a default is set somewhere, returns `None` so
/// the agent inherits.
async fn ask_agent_model(
    prompt: &mut impl PromptSource,
    summary: &GlobalSummary,
    repo: &RepoModelChoices,
) -> Result<Option<String>> {
    if repo.default_model.is_some() || summary.default_model.is_some() {
        return Ok(None);
    }
    // Models the agent could reference: repo-defined first, then global.
    let mut available: Vec<&str> = repo.models.keys().map(String::as_str).collect();
    available.extend(summary.models.iter().map(String::as_str));
    if available.is_empty() {
        eprintln!(
            "[outrig] no models defined anywhere -- the agent will be \
             written without a model and the config won't run until \
             you add one."
        );
        return Ok(None);
    }
    eprintln!(
        "[outrig] no default-model is set globally or in this repo; \
         this agent needs an explicit model."
    );
    eprintln!("[outrig] models available: {}", available.join(", "));
    let suggestion = available[0].to_string();
    loop {
        let answer = prompt.ask_string(&AGENT_MODEL_FIELD, &suggestion).await?;
        if available.iter().any(|m| *m == answer) {
            return Ok(Some(answer));
        }
        eprintln!(
            "[outrig] no model named `{answer}`; available: {}",
            available.join(", ")
        );
    }
}

/// Prompts for a global model name, validating against `summary.models`.
/// Used by both the post-N "set repo default-model?" path and any other
/// caller that needs the user to pick from already-configured models.
async fn pick_global_model(
    prompt: &mut impl PromptSource,
    summary: &GlobalSummary,
) -> Result<String> {
    let listing = summary.models.join(", ");
    let suggestion = summary
        .default_model
        .as_deref()
        .unwrap_or(&summary.models[0])
        .to_string();
    loop {
        let answer = prompt.ask_string(&PICK_MODEL_FIELD, &suggestion).await?;
        if summary.models.iter().any(|m| m == &answer) {
            return Ok(answer);
        }
        eprintln!("[outrig] no model named `{answer}`; available: {listing}");
    }
}

/// Outcome of the model section: any new repo-local models the user
/// defined, plus the chosen repo `default-model` if any. Never providers:
/// those carry API keys and a repo config may not declare one.
#[derive(Default)]
struct RepoModelChoices {
    models: BTreeMap<String, Model>,
    default_model: Option<String>,
}

/// Default agent name used in the bootstrap prompt. A simple constant --
/// agents are named by role, not by repo, so the same default works
/// regardless of where you run from.
pub(crate) const DEFAULT_AGENT_NAME: &str = "coder";

fn render(
    agent_name: String,
    agent_model: Option<String>,
    workspace: Workspace,
    model_choices: RepoModelChoices,
    preamble: String,
) -> Result<String> {
    let mut agent = Agent::default();
    agent.model = agent_model;
    agent.preamble = Some(preamble);
    let mut agents = BTreeMap::new();
    agents.insert(agent_name.clone(), agent);

    let mut cfg = Config::default();
    cfg.default_agent = Some(agent_name);
    cfg.default_model = model_choices.default_model;
    cfg.workspace = workspace;
    cfg.models = model_choices.models;
    cfg.agents = agents;
    toml::to_string_pretty(&cfg)
        .map_err(|e| OutrigError::Configuration(format!("rendering repo config: {e}")).into())
}

/// Whether the next load would take `text`, asked before it is written: the
/// steps [`Config::load`] takes -- parse, the repo-file rules, merge over the
/// global config at `global_path` (an empty one with none), validate against
/// `repo_root` -- run on the rendered text. Unlike a load, nothing is stamped
/// with its source, and nothing needs to be: an unstamped `host-path` resolves
/// against `repo_root` as a repo-stamped one does, and the wizard writes no
/// image or mount paths.
///
/// Two things are knowingly unresolved here, and the check takes them as
/// settled. `pending_image` is the image the `image add` after this writes,
/// so a stand-in takes its place: whatever names it -- `default-image`, or a
/// global agent's `image` -- resolves, while a reference to any other image
/// no config declares is still refused. And `modelless_agent`, the agent
/// written without a model when no model exists anywhere, has none to use,
/// which [`ask_agent_model`] has said; it is left out with the
/// `default-agent` that names it, so any of the global config's own agents
/// still answer for theirs.
fn check_loads(
    text: &str,
    repo_root: &Path,
    global_path: Option<&Path>,
    pending_image: &str,
    modelless_agent: Option<&str>,
) -> outrig::error::Result<()> {
    let repo = Config::load_from_str(text)?;
    repo.validate_as_repo()?;
    let mut merged = merge(load_global_or_empty(global_path)?, repo);
    merged.images.insert(
        pending_image.to_string(),
        ImageConfig::from_image_name(pending_image),
    );
    // Written by the `image add` after this, beside the image's block.
    merged.default_image = Some(pending_image.to_string());
    if let Some(agent) = modelless_agent {
        merged.agents.remove(agent);
        merged.default_agent = None;
    }
    merged.validate(Some(repo_root))
}

// ---- prompt fields --------------------------------------------------------

const CONFIGURE_NOW_FIELD: Field = Field {
    name: "Configure outrig in this directory now?",
    description: "Yes walks the same prompts as `outrig init` (workspace, model, \
                  agent) and writes .agents/outrig/config.toml here, then \
                  continues with `image add`. This directory becomes the \
                  read-write workspace, so the default is no outside a git \
                  repository. No exits without changes.",
    options: &[],
    doc_link: "doc/usage/init.md",
};

const HOST_PATH_FIELD: Field = Field {
    name: "Workspace host-path",
    description: "Path on the host that gets bind-mounted into the container: an \
                  existing directory, resolved relative to the repo root.",
    options: &[],
    doc_link: "doc/concepts/workspace.md",
};

const CONTAINER_PATH_FIELD: Field = Field {
    name: "Workspace container-path",
    description: "Path inside the container where the host workspace is mounted: \
                  absolute, and not /.",
    options: &[],
    doc_link: "doc/concepts/workspace.md",
};

const AGENT_NAME_FIELD: Field = Field {
    name: "Agent name",
    description: "Names the agent you're creating now. Becomes the \
                  [agents.<name>] key and is also set as default-agent.",
    options: &[],
    doc_link: "doc/reference/config.md",
};

const CONFIGURE_REPO_MODELS_FIELD: Field = Field {
    name: "Would you like to configure LLM models specific to this repo?",
    description: "Yes: define one or more [models.<name>] entries in the repo \
                  config (using the global providers) and optionally set one \
                  as the repo default-model. No: inherit the global models \
                  and default-model.",
    options: &[],
    doc_link: "doc/concepts/llm-providers.md",
};

const REPO_DEFAULT_MODEL_FIELD: Field = Field {
    name: "Set a default-model for this repo?",
    description: "Yes: pin one of the global models as the repo's \
                  `default-model`. No: inherit the global default-model \
                  if one is set, or fall back to per-agent model selection.",
    options: &[],
    doc_link: "doc/reference/config.md",
};

const PICK_MODEL_FIELD: Field = Field {
    name: "Default model",
    description: "Pick one of the models from your global config to set as \
                  the repo-level default-model.",
    options: &[],
    doc_link: "doc/reference/config.md",
};

const AGENT_MODEL_FIELD: Field = Field {
    name: "Model for this agent",
    description: "No default-model is configured globally or at the repo \
                  level, so this agent needs an explicit `model`. Pick one \
                  of the models available in scope.",
    options: &[],
    doc_link: "doc/reference/config.md",
};

const PREAMBLE_FIELD: Field = Field {
    name: "Preamble (one line, edit later)",
    description: "System prompt prepended to every conversation with this agent.",
    options: &[],
    doc_link: "doc/reference/config.md",
};

/// Slice of every `Field` declared in this module, for `prompt_doc_sync.rs`.
#[cfg_attr(not(feature = "internal-test-api"), allow(dead_code))]
pub const DOC_SYNC_FIELDS: &[&Field] = &[
    &CONFIGURE_NOW_FIELD,
    &HOST_PATH_FIELD,
    &CONTAINER_PATH_FIELD,
    &AGENT_NAME_FIELD,
    &CONFIGURE_REPO_MODELS_FIELD,
    &REPO_DEFAULT_MODEL_FIELD,
    &PICK_MODEL_FIELD,
    &AGENT_MODEL_FIELD,
    &PREAMBLE_FIELD,
];

#[cfg(test)]
mod tests {
    use super::*;

    fn summary_of(body: &str) -> GlobalSummary {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, body).expect("write");
        load_global_summary(Some(&path)).expect("parses")
    }

    /// `load_global_summary` parses without validating, so every model rule has
    /// to be re-applied here or init offers a choice that writes a repo config
    /// the next load rejects. The filter delegates to `model_candidates`, which
    /// carries the whole contract -- shape included.
    #[test]
    fn only_models_a_validated_load_would_accept_are_offered() {
        let summary = summary_of(
            r#"
[providers.p]
style    = "openai"
base-url = "https://example.invalid/v1"
api-key  = "${OUTRIG_TEST_INIT_KEY}"

[models.good]
provider   = "p"
identifier = "gpt-4o"

[models.good-alias]
alias = "good"

# Every one of these parses and none of them loads.
[models.shapeless]
identifier = "gpt-4o"

[models.alias-with-identifier]
alias      = "good"
identifier = "gpt-4o"

[models.alias-with-max-tokens]
alias      = "good"
max-tokens = 4096

[models.empty-alias]
alias = []

[models.dangling]
alias = "ghost"

[models.cycle-a]
alias = "cycle-b"

[models.cycle-b]
alias = "cycle-a"

[models.onto-shapeless]
alias = "shapeless"
"#,
        );
        assert_eq!(summary.models, vec!["good", "good-alias"]);
    }

    /// A default naming a row that did not survive would be inherited silently
    /// and fail at the next load, so it is dropped rather than carried.
    #[test]
    fn a_default_model_that_did_not_survive_is_dropped() {
        let kept = summary_of(
            r#"
default-model = "good"

[providers.p]
style    = "openai"
base-url = "https://example.invalid/v1"
api-key  = "${OUTRIG_TEST_INIT_KEY}"

[models.good]
provider   = "p"
identifier = "gpt-4o"
"#,
        );
        assert_eq!(kept.default_model.as_deref(), Some("good"));

        let dropped = summary_of(
            r#"
default-model = "broken"

[models.broken]
alias = "ghost"
"#,
        );
        assert_eq!(dropped.default_model, None);
        assert!(dropped.models.is_empty());
    }
}
