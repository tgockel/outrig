//! `outrig config init` -- interactive writer for the global config.
//!
//! Walks the user through providers, models, and `default-model`, then writes
//! a parseable + validated TOML file to the resolved global-config path. The
//! file refuses to clobber an existing one without `--force`. Atomic writes go
//! through staged temp files so an interrupted prompt never leaves a half-written
//! config behind; non-forced writes publish without replacing an existing file.
//!
//! `run` constructs real terminal I/O; `run_with` is the test seam that takes
//! an arbitrary `PromptSource` and target path.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::error::{OutrigError, Result};
use crate::hf::{self, HfTreeFetcher};
use crate::init::prompt::{self, Field, PromptSource};
use crate::paths::{global_config_path, lock_config_write, write_atomic, write_atomic_noclobber};
use outrig::config::{AnthropicOptions, ApiKeyRef, Config, LlmProvider, Model, OpenAiOptions};

/// Public entry: resolve the path, pick a `PromptSource` via
/// `prompt::auto()` (dialoguer on a TTY, line-based on piped stdin), and
/// delegate to `run_with`. `global_override` plumbs the top-level
/// `--global-config` flag into the same resolver [`global_config_path`]
/// uses elsewhere; with no flag and no home to put the file in, that is an
/// error.
pub async fn run(force: bool, global_override: Option<&Path>) -> Result<()> {
    let path = global_config_path(global_override)?;
    eprintln!("[outrig] writing global config to {}", path.display());
    let mut prompt = prompt::auto();
    let mut hf = hf::auto();
    run_with(force, &path, &mut prompt, &mut hf).await?;
    eprintln!("[outrig] wrote {}", path.display());
    Ok(())
}

/// Drives the interactive flow against an arbitrary `PromptSource`. The flow
/// short-circuits on existing files when `force == false` so an accidental
/// re-run doesn't burn through prompts before bailing. `hf` is the
/// HuggingFace tree-listing client used to discover GGUF files for
/// mistralrs `model-id` configs; tests pass a stub.
pub async fn run_with(
    force: bool,
    path: &Path,
    prompt: &mut impl PromptSource,
    hf: &mut impl HfTreeFetcher,
) -> Result<()> {
    if path.exists() && !force {
        return Err(OutrigError::Configuration(format!(
            "{} already exists; pass --force to overwrite.",
            path.display()
        ))
        .into());
    }

    let mut providers = prompt_providers(prompt).await?;
    let models = prompt_models(prompt, &mut providers, hf).await?;
    let default_model = prompt_default_model(prompt, &models).await?;

    let toml_text = render(default_model.as_deref(), &providers, &models)?;
    // With no repo root: a global config serves every repo, so no one root is
    // the one to check its paths against. Nothing the prompts above accept
    // fails this -- each answer a load would refuse is asked for again where it
    // was given -- so it keeps the module doc true rather than catching a typo.
    Config::load_from_str(&toml_text)?.validate(None)?;
    // Also coordinate when --global-config explicitly names a repo config.
    let _lock = lock_config_write(path)?;
    if force {
        write_atomic(path, &toml_text)?;
    } else {
        write_atomic_noclobber(path, &toml_text)?;
    }
    Ok(())
}

// ---- prompt-flow helpers --------------------------------------------------

// The order is the recommendation. `mistralrs` stays offered because a build
// with `--features local-llm` can still serve it and init should be able to
// describe a config that build can run -- but it is last and it says it is
// deprecated, so a user meeting this list for the first time is not steered
// onto a backend that is scheduled to be removed. The openai row already names
// the recommended replacement path (Ollama, vLLM) for exactly this case.
const STYLES: &[(&str, &str)] = &[
    (
        "openai",
        "OpenAI Chat Completions wire format. Works with OpenAI, OpenRouter, vLLM, Ollama.",
    ),
    (
        "anthropic",
        "Anthropic's native Messages wire format. Talks to Claude directly.",
    ),
    (
        "mistralrs",
        "DEPRECATED (will be removed): in-process LLM via the mistralrs crate. \
         Prefer 'openai' pointed at a local Ollama/vLLM/llama.cpp server.",
    ),
];

const STYLE_FIELD: Field = Field {
    name: "Pick a provider style",
    description: "Which wire format / runtime this provider speaks.",
    options: STYLES,
    doc_link: "doc/concepts/llm-providers.md",
};

const PROVIDER_NAME_FIELD: Field = Field {
    name: "Provider name",
    description: "Used as the [providers.<name>] key and referenced from models.",
    options: &[],
    doc_link: "doc/reference/config.md",
};

const BASE_URL_FIELD: Field = Field {
    name: "Base URL",
    description: "HTTPS endpoint for the OpenAI-compatible API.",
    options: &[],
    doc_link: "doc/concepts/llm-providers.md",
};

const ANTHROPIC_BASE_URL_FIELD: Field = Field {
    name: "Base URL",
    description: "HTTPS endpoint speaking Anthropic's native Messages API. \
                  The official one is https://api.anthropic.com.",
    options: &[],
    doc_link: "doc/concepts/llm-providers.md",
};

const API_KEY_ENV_FIELD: Field = Field {
    name: "API key environment variable",
    description: "Name of the env var that holds the API key, such as OPENAI_API_KEY -- \
                  not the key itself. Stored as ${VAR}; typing it as ${VAR} works too.",
    options: &[],
    doc_link: "doc/reference/config.md",
};

const ADD_PROVIDER_FIELD: Field = Field {
    name: "Add another provider?",
    description: "Whether to define one more [providers.<name>] entry.",
    options: &[],
    doc_link: "doc/reference/config.md",
};

const AUTO_DOWNLOAD_FIELD: Field = Field {
    name: "Use auto-download by model ID?",
    description: "Yes: pull weights from HuggingFace by repo ID. No: load a local GGUF file by path.",
    options: &[],
    doc_link: "doc/concepts/in-process-llm.md",
};

const MODEL_ID_FIELD: Field = Field {
    name: "HuggingFace model-id",
    description: "Repo identifier, e.g. microsoft/Phi-3-mini-4k-instruct-gguf.",
    options: &[],
    doc_link: "doc/concepts/in-process-llm.md",
};

const REVISION_FIELD: Field = Field {
    name: "revision (blank for `main`)",
    description: "Git ref on the HuggingFace repo to pin. Defaults to `main`.",
    options: &[],
    doc_link: "doc/concepts/in-process-llm.md",
};

// The base is in `name`, not only `description`: neither prompt backend shows
// a free-text field's description until the user types `?`, and a relative
// path read from the wrong directory is the mistake this prompt invites.
const MODEL_PATH_FIELD: Field = Field {
    name: "Local model-path (absolute, or relative to the repo root)",
    description: "Filesystem path to a GGUF file. A relative path is read from the root of \
                  the repo outrig runs against, which is not necessarily this directory. A \
                  global config serves every repo, so prefer an absolute path there.",
    options: &[],
    doc_link: "doc/concepts/in-process-llm.md#from-a-local-path",
};

// As with `MODEL_PATH_FIELD`, the shape of the answer is in `name`: a
// quantization kept in a directory of its own is named with the directory,
// and a bare filename for one fails only when the download is attempted.
const MODEL_FILE_FIELD: Field = Field {
    name: "GGUF model-file (path inside the HF repo)",
    description: "Path of the GGUF file inside the HF repo, directory included, e.g. \
                  qwen2.5-coder-1.5b-instruct-q4_k_m.gguf or \
                  Q4_K_M/model-Q4_K_M.gguf. Used to pick one quantization out of a \
                  multi-file repo.",
    options: &[],
    doc_link: "doc/concepts/in-process-llm.md",
};

const MODEL_FILE_PICK_FIELD: Field = Field {
    name: "Pick GGUF file(s) from the repo",
    description: "Comma-separated numbers (e.g. `1,3`) or paths as listed. A \
                  quantization split across shards (model-00001-of-00003.gguf, \
                  ...) is one row: picking it, by number, by its row, or by any \
                  one of its shards, takes every shard. The default is the first \
                  file that is a whole model by itself, else the first complete \
                  split set.",
    options: &[],
    doc_link: "doc/concepts/in-process-llm.md",
};

const CONTEXT_LENGTH_FIELD: Field = Field {
    name: "context-length (blank for the model's default)",
    description: "Override the model's default context window. Integer.",
    options: &[],
    doc_link: "doc/concepts/in-process-llm.md",
};

const DEFINE_MODEL_FIELD: Field = Field {
    name: "Define a model now?",
    description: "Whether to add a [models.<name>] entry to the new config.",
    options: &[],
    doc_link: "doc/reference/config.md",
};

const MODEL_NAME_FIELD: Field = Field {
    name: "Model name",
    description: "Used as the [models.<name>] key and referenced from agents.",
    options: &[],
    doc_link: "doc/reference/config.md",
};

const MODEL_IDENTIFIER_FIELD: Field = Field {
    name: "Model identifier",
    description: "Identifier passed to the provider API (e.g. gpt-4o-mini).",
    options: &[],
    doc_link: "doc/reference/config.md",
};

const MODEL_MAX_TOKENS_FIELD: Field = Field {
    name: "max-tokens for this model",
    description: "Output-token ceiling per turn. Anthropic requires one on \
                  every request, and outrig knows the published ceiling only \
                  for current Claude identifiers -- any other one falls back \
                  to a conservative default without this. An agent's own \
                  max-tokens still wins. Enter `-` to omit.",
    options: &[],
    doc_link: "doc/reference/config.md",
};

const MODEL_PROVIDER_FIELD: Field = Field {
    name: "Provider for this model",
    description: "An LLM provider is a backend that hosts the model -- e.g. \
                  OpenAI, OpenRouter, vLLM, or a local mistralrs runtime. \
                  Each carries its own connection details (URL, API key, \
                  etc.). Name an existing [providers.<name>] entry. When \
                  writing the global config, a new name offers to define \
                  one; a repo config only references global providers, \
                  since providers carry API keys.",
    options: &[],
    doc_link: "doc/concepts/llm-providers.md",
};

const ADD_NEW_PROVIDER_FIELD: Field = Field {
    name: "Add this provider now?",
    description: "Yes: walk through the provider style + connection prompts \
                  to define a new [providers.<name>] entry under the name \
                  you just typed. No: re-enter the provider name.",
    options: &[],
    doc_link: "doc/concepts/llm-providers.md",
};

const ADD_MODEL_FIELD: Field = Field {
    name: "Add another model?",
    description: "Whether to define one more [models.<name>] entry.",
    options: &[],
    doc_link: "doc/reference/config.md",
};

const USE_DEFAULT_FIELD: Field = Field {
    name: "Use this model as default-model?",
    description: "Sets the top-level `default-model` so agents without an explicit model use it.",
    options: &[],
    doc_link: "doc/reference/config.md",
};

const DEFAULT_MODEL_FIELD: Field = Field {
    name: "Default model name",
    description: "Name of an existing model to set as `default-model`. Enter `-` for none.",
    options: &[],
    doc_link: "doc/reference/config.md",
};

/// Slice of every `Field` declared in this module, for `prompt_doc_sync.rs`.
#[cfg_attr(not(feature = "internal-test-api"), allow(dead_code))]
pub const DOC_SYNC_FIELDS: &[&Field] = &[
    &STYLE_FIELD,
    &PROVIDER_NAME_FIELD,
    &BASE_URL_FIELD,
    &ANTHROPIC_BASE_URL_FIELD,
    &API_KEY_ENV_FIELD,
    &ADD_PROVIDER_FIELD,
    &AUTO_DOWNLOAD_FIELD,
    &MODEL_ID_FIELD,
    &REVISION_FIELD,
    &MODEL_PATH_FIELD,
    &MODEL_FILE_FIELD,
    &MODEL_FILE_PICK_FIELD,
    &CONTEXT_LENGTH_FIELD,
    &DEFINE_MODEL_FIELD,
    &MODEL_NAME_FIELD,
    &MODEL_IDENTIFIER_FIELD,
    &MODEL_MAX_TOKENS_FIELD,
    &MODEL_PROVIDER_FIELD,
    &ADD_NEW_PROVIDER_FIELD,
    &ADD_MODEL_FIELD,
    &USE_DEFAULT_FIELD,
    &DEFAULT_MODEL_FIELD,
];

async fn prompt_providers(prompt: &mut impl PromptSource) -> Result<BTreeMap<String, LlmProvider>> {
    let mut out = BTreeMap::new();
    loop {
        let style_idx = prompt.ask_select(&STYLE_FIELD, 0).await?;
        let style = STYLES[style_idx].0;
        let name = ask_unused_name(prompt, &PROVIDER_NAME_FIELD, style, &out, "provider").await?;
        let provider = prompt_provider_body(prompt, &name, style).await?;
        out.insert(name, provider);

        if !prompt.ask_bool(&ADD_PROVIDER_FIELD, false).await? {
            break;
        }
    }
    Ok(out)
}

/// Walks just the style-specific prompts for a single provider whose name
/// is already known. Used inline by `prompt_models_loop` when the user
/// references a provider that doesn't exist yet -- we already have the
/// name (what they typed at the model's provider prompt) and only need to
/// ask the style + connection details.
pub(crate) async fn prompt_new_provider_for_name(
    prompt: &mut impl PromptSource,
    name: &str,
) -> Result<LlmProvider> {
    let style_idx = prompt.ask_select(&STYLE_FIELD, 0).await?;
    let style = STYLES[style_idx].0;
    prompt_provider_body(prompt, name, style).await
}

async fn prompt_provider_body(
    prompt: &mut impl PromptSource,
    name: &str,
    style: &str,
) -> Result<LlmProvider> {
    match style {
        "openai" => prompt_openai_provider(prompt, name).await,
        "anthropic" => prompt_anthropic_provider(prompt, name).await,
        "mistralrs" => Ok(LlmProvider::Mistralrs {}),
        other => Err(OutrigError::Configuration(format!("unknown provider style: {other}")).into()),
    }
}

async fn prompt_openai_provider(prompt: &mut impl PromptSource, name: &str) -> Result<LlmProvider> {
    let base_url = ask_base_url(prompt, &BASE_URL_FIELD, "https://api.openai.com/v1", name).await?;
    let api_key = ask_api_key_env(prompt, "OPENAI_API_KEY").await?;
    Ok(LlmProvider::openai(
        base_url,
        api_key,
        OpenAiOptions::new(),
    ))
}

async fn prompt_anthropic_provider(
    prompt: &mut impl PromptSource,
    name: &str,
) -> Result<LlmProvider> {
    // The bare official endpoint: rig appends `/v1/messages` itself, and
    // normalizes a `/v1` suffix away if one is typed anyway.
    let base_url = ask_base_url(
        prompt,
        &ANTHROPIC_BASE_URL_FIELD,
        "https://api.anthropic.com",
        name,
    )
    .await?;
    let api_key = ask_api_key_env(prompt, "ANTHROPIC_API_KEY").await?;
    Ok(LlmProvider::anthropic(
        base_url,
        api_key,
        AnthropicOptions::new(),
    ))
}

/// Asks `field` for provider `name`'s `base-url` until the rule a load holds it
/// to accepts the answer, printing the validator's message before each repeat;
/// that message names the key and never quotes the value, which can carry
/// credentials. The probe holds an openai provider whatever the style: the rule
/// is one arm for both remote styles, and the api-key the probe carries, which
/// the next prompt asks for, is not looked at.
async fn ask_base_url(
    prompt: &mut impl PromptSource,
    field: &Field,
    default: &str,
    name: &str,
) -> Result<String> {
    let mut probe = Config::default();
    let api_key = ApiKeyRef::parse("${OPENAI_API_KEY}")?;
    loop {
        let answer = prompt.ask_string(field, default).await?;
        let provider = LlmProvider::openai(answer.clone(), api_key.clone(), OpenAiOptions::new());
        probe.providers.insert(name.to_string(), provider);
        match probe.validate(None) {
            Ok(()) => return Ok(answer),
            Err(e) => eprintln!("[outrig] {e}"),
        }
    }
}

/// Asks for the name of the env var that holds an API key until the answer is
/// one, given bare or as the `${VAR}` it is stored as. The refusal never
/// repeats the answer: the likeliest wrong one is the key itself, pasted in.
async fn ask_api_key_env(prompt: &mut impl PromptSource, default: &str) -> Result<ApiKeyRef> {
    loop {
        let answer = prompt.ask_string(&API_KEY_ENV_FIELD, default).await?;
        let api_key = ApiKeyRef::parse(&answer)
            .or_else(|_| ApiKeyRef::parse(&format!("${{{answer}}}")))
            .ok();
        if let Some(api_key) = api_key {
            return Ok(api_key);
        }
        eprintln!(
            "[outrig] that is not an env var name: upper-case letters, digits, and `_`, not \
             starting with a digit, such as OPENAI_API_KEY. Give the name of the variable that \
             holds the key, not the key itself."
        );
    }
}

async fn prompt_models(
    prompt: &mut impl PromptSource,
    providers: &mut BTreeMap<String, LlmProvider>,
    hf: &mut impl HfTreeFetcher,
) -> Result<BTreeMap<String, Model>> {
    if !prompt.ask_bool(&DEFINE_MODEL_FIELD, true).await? {
        return Ok(BTreeMap::new());
    }
    let (models, new_providers) = prompt_models_loop(prompt, providers, hf, true).await?;
    providers.extend(new_providers);
    Ok(models)
}

/// The model-add loop without the outer `Define a model now?` gate.
/// Returns `(models, new_providers)` -- providers added inline when the user
/// names one that doesn't exist yet. Only the global flow passes
/// `allow_new_providers`: a provider carries an API key, which a repo config
/// may not declare (`Config::validate_as_repo`), so the repo flow re-asks
/// until an existing name is given and its map comes back empty.
pub(crate) async fn prompt_models_loop(
    prompt: &mut impl PromptSource,
    existing_providers: &BTreeMap<String, LlmProvider>,
    hf: &mut impl HfTreeFetcher,
    allow_new_providers: bool,
) -> Result<(BTreeMap<String, Model>, BTreeMap<String, LlmProvider>)> {
    let mut out = BTreeMap::new();
    let mut new_providers: BTreeMap<String, LlmProvider> = BTreeMap::new();

    loop {
        let name = ask_unused_name(prompt, &MODEL_NAME_FIELD, "fast", &out, "model").await?;

        // Print providers defined so far (existing + any added inline) so
        // the user has the list at hand for the next prompt.
        let provider_names: Vec<&str> = existing_providers
            .keys()
            .chain(new_providers.keys())
            .map(String::as_str)
            .collect();
        if !provider_names.is_empty() {
            eprintln!("[outrig] providers defined: {}", provider_names.join(", "));
        }

        let suggestion = provider_names
            .first()
            .copied()
            .unwrap_or("openai")
            .to_string();
        let provider_name = loop {
            let answer = prompt
                .ask_string(&MODEL_PROVIDER_FIELD, &suggestion)
                .await?;
            if existing_providers.contains_key(&answer) || new_providers.contains_key(&answer) {
                break answer;
            }
            if !allow_new_providers {
                eprintln!(
                    "[outrig] no provider named `{answer}`. Providers carry API keys and \
                     belong in your global config; add `{answer}` there first, or pick one \
                     of: {}",
                    provider_names.join(", ")
                );
                continue;
            }
            eprintln!("[outrig] no provider named `{answer}` yet.");
            if prompt.ask_bool(&ADD_NEW_PROVIDER_FIELD, true).await? {
                let provider = prompt_new_provider_for_name(prompt, &answer).await?;
                new_providers.insert(answer.clone(), provider);
                break answer;
            }
        };
        let provider = existing_providers
            .get(&provider_name)
            .or_else(|| new_providers.get(&provider_name))
            .expect("validated above");
        // Only the local provider needs the weights walk-through. Every remote
        // one names its model with an identifier, so that arm is the fallback
        // rather than a dead `_ =>`: a provider added to the enum later gets a
        // usable prompt instead of an error. Anthropic gets its own arm on top
        // of that, for the ceiling its API insists on.
        let model = match provider {
            LlmProvider::Mistralrs { .. } => {
                prompt_mistralrs_model(prompt, hf, provider_name).await?
            }
            LlmProvider::Anthropic { .. } => prompt_anthropic_model(prompt, provider_name).await?,
            _ => {
                let identifier = prompt
                    .ask_string(&MODEL_IDENTIFIER_FIELD, "gpt-4o-mini")
                    .await?;
                let mut model = Model::new(provider_name);
                model.identifier = Some(identifier);
                model
            }
        };
        out.insert(name, model);
        if !prompt.ask_bool(&ADD_MODEL_FIELD, false).await? {
            break;
        }
    }
    Ok((out, new_providers))
}

/// An Anthropic model: the identifier, plus the output-token ceiling its API
/// requires on every request. The default matches the published ceiling for
/// the Claude 4 family, so accepting it never lowers one outrig would have
/// sent anyway -- and an identifier outrig has no published ceiling for gets a
/// number chosen for it here rather than the conservative fallback
/// `build_agent` would otherwise apply.
async fn prompt_anthropic_model(
    prompt: &mut impl PromptSource,
    provider_name: String,
) -> Result<Model> {
    let identifier = prompt
        .ask_string(&MODEL_IDENTIFIER_FIELD, "claude-sonnet-4-6")
        .await?;
    let max_tokens =
        ask_optional_u32(prompt, &MODEL_MAX_TOKENS_FIELD, "64000", "max-tokens", 1).await?;
    let mut model = Model::new(provider_name);
    model.identifier = Some(identifier);
    model.max_tokens = max_tokens;
    Ok(model)
}

/// Ask for an optional non-negative integer: blank leaves the key unset, and
/// anything unparseable is asked for again after a line naming `knob`.
async fn ask_optional_u32(
    prompt: &mut impl PromptSource,
    field: &Field,
    default: &str,
    knob: &str,
    min: u32,
) -> Result<Option<u32>> {
    loop {
        let answer = prompt.ask_string(field, default).await?;
        // A non-empty default means Enter yields that default, not a blank
        // line, so a blank-line sentinel alone can't reach "omit" here. `-`
        // is always reachable regardless of the default; an empty answer
        // (reachable when the default itself is blank, e.g. context-length)
        // is accepted the same way for backward compatibility.
        if answer.is_empty() || answer == "-" {
            return Ok(None);
        }
        match answer.parse::<u32>() {
            Ok(n) if n >= min => return Ok(Some(n)),
            _ if min > 0 => {
                eprintln!("[outrig] {knob} must be an integer of at least {min}; got `{answer}`")
            }
            _ => eprintln!("[outrig] {knob} must be a non-negative integer; got `{answer}`"),
        }
    }
}

async fn prompt_mistralrs_model(
    prompt: &mut impl PromptSource,
    hf: &mut impl HfTreeFetcher,
    provider_name: String,
) -> Result<Model> {
    let auto_download = prompt.ask_bool(&AUTO_DOWNLOAD_FIELD, true).await?;
    let (model_id, model_file, model_path, revision) = if auto_download {
        let id = ask_required(prompt, &MODEL_ID_FIELD).await?;
        let rev = blank_to_none(prompt.ask_string(&REVISION_FIELD, "").await?);
        let file = resolve_model_file(prompt, hf, &id, rev.as_deref()).await?;
        (Some(id), Some(file), None, rev)
    } else {
        let path = ask_required(prompt, &MODEL_PATH_FIELD).await?;
        (None, None, Some(PathBuf::from(path)), None)
    };
    let context_length =
        ask_optional_u32(prompt, &CONTEXT_LENGTH_FIELD, "", "context-length", 0).await?;
    let mut model = Model::new(provider_name);
    model.model_id = model_id;
    model.model_path = model_path;
    model.model_file = model_file;
    model.revision = revision;
    model.context_length = context_length;
    Ok(model)
}

/// Discover GGUF files in `model_id` via `hf` and pick one or more. The
/// listing is grouped into rows -- a file that is a whole model by itself,
/// or all the shards of one split quantization -- so a single pick can never
/// leave a set incomplete. On a successful query: 1 complete row ->
/// auto-pick (status line, no prompt), many -> render a numbered list (with
/// sizes) and prompt for a comma-separated choice (numbers or paths),
/// defaulting to the first whole-model file, else the first complete split
/// set. A listing with no complete row takes the free-form prompt. No file, or any HF error (offline, build without `local-llm`,
/// transient outage), falls back to the free-form `MODEL_FILE_FIELD` text
/// prompt so the flow still completes -- the listing is a convenience, and
/// a user who knows the path can still give it.
///
/// A split set picks as several files: mistralrs's GGUF loader takes the
/// whole list.
async fn resolve_model_file(
    prompt: &mut impl PromptSource,
    hf: &mut impl HfTreeFetcher,
    model_id: &str,
    revision: Option<&str>,
) -> Result<Vec<String>> {
    let files = match hf.list_files(model_id, revision).await {
        Ok(siblings) => crate::hf::filter_gguf(siblings),
        Err(e) => {
            let why = format!("could not list files in {model_id:?} ({e})");
            return ask_model_file(prompt, &why).await;
        }
    };
    if files.is_empty() {
        let why = format!(
            "no .gguf file anywhere in {model_id:?} at revision {:?}",
            revision.unwrap_or("main")
        );
        return ask_model_file(prompt, &why).await;
    }

    let rows = group_pick_rows(&files);
    if !rows.iter().any(|r| r.complete) {
        // Every row is a split set missing shards, so nothing listed can load
        // and the picker would have no answer to accept.
        let why = format!(
            "every split set in {model_id:?} at revision {:?} is missing shards in the \
             listing, so none can load",
            revision.unwrap_or("main")
        );
        return ask_model_file(prompt, &why).await;
    }
    if let [only] = rows.as_slice()
        && only.complete
    {
        eprintln!(
            "[outrig] found one GGUF in {model_id:?}: {}; using it",
            only.label
        );
        return Ok(only.paths.clone());
    }
    eprintln!(
        "[outrig] {} GGUF files in {model_id:?}, {} to pick from:",
        files.len(),
        rows.len()
    );
    let idx_w = (rows.len() as f64).log10().floor() as usize + 1;
    for (i, row) in rows.iter().enumerate() {
        eprintln!("  {:>idx_w$}: {}", i + 1, row.label);
    }
    // Enter takes the first file that is a whole model by itself, else the
    // first split set the repo lists in full. A directory such as `BF16/` can
    // sort ahead of a repo's root files, so the first row is often a set; the
    // single file next to it is the lighter choice.
    let default = rows
        .iter()
        .find(|r| !r.is_set && r.complete)
        .or_else(|| rows.iter().find(|r| r.complete))
        .map(|r| r.key.as_str())
        .expect("a complete row exists");
    loop {
        let answer = prompt.ask_string(&MODEL_FILE_PICK_FIELD, default).await?;
        let picks = match answer.trim() {
            "" => default,
            picks => picks,
        };
        match parse_pick_input(picks, &rows) {
            Ok(picked) => return Ok(picked),
            Err(PickError::Unknown(bad)) => eprintln!(
                "[outrig] {bad:?} is not a number 1..={} or a path in the list",
                rows.len()
            ),
            Err(PickError::Incomplete(row)) => eprintln!(
                "[outrig] {} has {} of its {} shards in the repo, so it cannot load; \
                 pick another row",
                row.key,
                row.paths.len(),
                row.shards
            ),
        }
    }
}

/// One choice in the GGUF picker: a file that is a whole model by itself, or
/// every shard of one split quantization.
#[derive(Debug)]
struct PickRow {
    /// The name a user can type to pick the row: the path of a file, or the
    /// shard pattern of a set.
    key: String,
    /// What the listing shows: the path and size of a file, or the shard
    /// pattern, shard count, and total size of a set.
    label: String,
    /// The paths the row selects, in shard order.
    paths: Vec<String>,
    /// Whether this row is a split set.
    is_set: bool,
    /// How many shards a split set claims to have; 1 for a file.
    shards: u32,
    /// Whether `paths` is the whole model: always for a file, and for a set
    /// when the repo lists every one of its shards.
    complete: bool,
}

/// Group sorted `files` into picker rows, in the order each row first appears.
fn group_pick_rows(files: &[crate::hf::HfFile]) -> Vec<PickRow> {
    // A set's shards share a prefix and suffix; `(prefix, suffix)` tells sets apart.
    struct Set<'a> {
        prefix: &'a str,
        suffix: &'a str,
        members: Vec<(u32, &'a crate::hf::HfFile)>,
        count: u32,
    }
    enum Slot<'a> {
        File(&'a crate::hf::HfFile),
        Set(Set<'a>),
    }
    let mut slots: Vec<Slot> = Vec::new();
    for file in files {
        let Some(shard) = crate::hf::split_shard(&file.path) else {
            slots.push(Slot::File(file));
            continue;
        };
        let existing = slots.iter_mut().find_map(|slot| match slot {
            Slot::Set(set) if set.prefix == shard.prefix && set.suffix == shard.suffix => {
                Some(set)
            }
            _ => None,
        });
        match existing {
            Some(set) => set.members.push((shard.index, file)),
            None => slots.push(Slot::Set(Set {
                prefix: shard.prefix,
                suffix: shard.suffix,
                members: vec![(shard.index, file)],
                count: shard.count,
            })),
        }
    }
    slots
        .into_iter()
        .map(|slot| match slot {
            Slot::File(file) => PickRow {
                key: file.path.clone(),
                label: format_file_label(&file.path, file.size),
                paths: vec![file.path.clone()],
                is_set: false,
                shards: 1,
                complete: true,
            },
            Slot::Set(mut set) => {
                set.members.sort_by_key(|(index, _)| *index);
                let complete = set.members.len() as u32 == set.count
                    && set
                        .members
                        .iter()
                        .zip(1..)
                        .all(|((index, _), want)| *index == want);
                let size = set
                    .members
                    .iter()
                    .map(|(_, f)| f.size)
                    .sum::<Option<u64>>();
                let pattern = format!("{}*{}", set.prefix, set.suffix);
                let named = if complete {
                    pattern.clone()
                } else {
                    format!("{pattern} -- {} of {} shards", set.members.len(), set.count)
                };
                PickRow {
                    label: format_file_label(&named, size),
                    key: pattern,
                    paths: set.members.iter().map(|(_, f)| f.path.clone()).collect(),
                    is_set: true,
                    shards: set.count,
                    complete,
                }
            }
        })
        .collect()
}

/// The free-form `model-file` prompt, for when the listing offers nothing
/// to pick from; `why` says what it found instead.
async fn ask_model_file(prompt: &mut impl PromptSource, why: &str) -> Result<Vec<String>> {
    eprintln!("[outrig] {why}; enter the model-file manually.");
    ask_required(prompt, &MODEL_FILE_FIELD)
        .await
        .map(|s| vec![s])
}

/// Render one row of the picker: name plus a parenthesized
/// human-readable size when known. Centralized so the auto-pick status
/// line and the multi-line picker share a format.
fn format_file_label(name: &str, size: Option<u64>) -> String {
    match size {
        Some(bytes) => format!("{name}  ({})", crate::hf::format_size(bytes)),
        None => name.to_string(),
    }
}

/// Why a picker answer was refused.
#[derive(Debug)]
enum PickError<'a> {
    /// A token names no row.
    Unknown(String),
    /// A token names a split set the repo lists only some shards of.
    Incomplete(&'a PickRow),
}

/// Parse a comma-separated picker answer against `rows`. Each token is a
/// 1-based row number, a row's name (a file's path or a set's shard
/// pattern), or the path of any one file in a row -- so naming one shard
/// of a set takes the whole set. Whitespace around tokens is ignored.
/// Returns the unique paths in the order the user specified. Returns the
/// first unrecognized token, or the first set that cannot load.
fn parse_pick_input<'a>(
    input: &str,
    rows: &'a [PickRow],
) -> std::result::Result<Vec<String>, PickError<'a>> {
    let mut out: Vec<String> = Vec::new();
    for tok in input.split(',') {
        let t = tok.trim();
        if t.is_empty() {
            continue;
        }
        let row = match t.parse::<usize>() {
            Ok(n) if (1..=rows.len()).contains(&n) => &rows[n - 1],
            _ => rows
                .iter()
                .find(|r| r.key == t || r.paths.iter().any(|p| p == t))
                .ok_or_else(|| PickError::Unknown(t.to_string()))?,
        };
        if !row.complete {
            return Err(PickError::Incomplete(row));
        }
        for path in &row.paths {
            if !out.contains(path) {
                out.push(path.clone());
            }
        }
    }
    if out.is_empty() {
        return Err(PickError::Unknown(input.trim().to_string()));
    }
    Ok(out)
}

pub(crate) async fn prompt_default_model(
    prompt: &mut impl PromptSource,
    models: &BTreeMap<String, Model>,
) -> Result<Option<String>> {
    match models.len() {
        0 => Ok(None),
        1 => {
            let only = models.keys().next().expect("len==1");
            if prompt.ask_bool(&USE_DEFAULT_FIELD, true).await? {
                Ok(Some(only.clone()))
            } else {
                Ok(None)
            }
        }
        _ => loop {
            // BTreeMap iteration order is alphabetical, which is fine as a
            // suggestion -- the user picks freely from the validated set.
            let suggestion = models.keys().next().expect("len>1");
            let answer = prompt
                .ask_string(&DEFAULT_MODEL_FIELD, suggestion.as_str())
                .await?;
            // A real model name wins over the sentinels below: `-` is a
            // legal model name (bare TOML keys allow it), so a model
            // actually named `-` stays reachable by typing or accepting it
            // as a suggestion. Only once it names nothing does `-` (or, for
            // backward compatibility, a blank answer) mean "none".
            if models.contains_key(&answer) {
                return Ok(Some(answer));
            }
            if answer.is_empty() || answer == "-" {
                return Ok(None);
            }
            eprintln!(
                "[outrig] no model named `{answer}`; defined: {}",
                models.keys().cloned().collect::<Vec<_>>().join(", ")
            );
        },
    }
}

// ---- rendering + atomic write --------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct GlobalOut<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    default_model: Option<&'a str>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    providers: &'a BTreeMap<String, LlmProvider>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    models: &'a BTreeMap<String, Model>,
}

fn render(
    default_model: Option<&str>,
    providers: &BTreeMap<String, LlmProvider>,
    models: &BTreeMap<String, Model>,
) -> Result<String> {
    let view = GlobalOut {
        default_model,
        providers,
        models,
    };
    toml::to_string_pretty(&view)
        .map_err(|e| OutrigError::Configuration(format!("rendering global config: {e}")).into())
}

fn blank_to_none(s: String) -> Option<String> {
    if s.is_empty() { None } else { Some(s) }
}

/// `ask_string` wrapper that re-prompts on empty input. Used for fields
/// where empty is not a meaningful answer (e.g. a HuggingFace model id).
async fn ask_required(prompt: &mut impl PromptSource, field: &Field) -> Result<String> {
    loop {
        let answer = prompt.ask_string(field, "").await?;
        if !answer.is_empty() {
            return Ok(answer);
        }
        eprintln!("[outrig] this field requires a value");
    }
}

/// Asks `field` for a name `taken` holds no entry under, asking again after a
/// line naming the clash: the caller inserts the answer, and a taken name
/// would replace the earlier entry's answers without a word. The suggestion
/// is `base`, or the first of `base-2`, `base-3`, ... still free, so Enter
/// always gives a name of its own.
async fn ask_unused_name<V>(
    prompt: &mut impl PromptSource,
    field: &Field,
    base: &str,
    taken: &BTreeMap<String, V>,
    kind: &str,
) -> Result<String> {
    let suggestion = std::iter::once(base.to_string())
        .chain((2..).map(|n| format!("{base}-{n}")))
        .find(|name| !taken.contains_key(name))
        .expect("an unbounded sequence of names holds a free one");
    loop {
        let answer = prompt.ask_string(field, &suggestion).await?;
        if !taken.contains_key(&answer) {
            return Ok(answer);
        }
        eprintln!(
            "[outrig] a {kind} named `{answer}` is already defined; defined: {}",
            taken.keys().cloned().collect::<Vec<_>>().join(", ")
        );
    }
}

#[cfg(test)]
mod picker_help_tests {
    use super::*;
    use crate::init::prompt::format_field_help;

    #[test]
    fn style_help_carries_every_blurb_and_the_deprecation() {
        let help = format_field_help(&STYLE_FIELD);
        for (_, blurb) in STYLES {
            assert!(help.contains(blurb), "missing {blurb:?}");
        }
        assert!(!STYLE_FIELD.description.contains("mistralrs"));
        assert!(help.contains("DEPRECATED"));
    }
}
